//! Persistent SQLite session/turn/submission/event/artifact index for Operator v2
//! (blueprint §三, §四, §六).
//!
//! Single-writer guarded via [`DesktopClaim::try_acquire`] on `<config_dir>/run/operator/`
//! (never sharing the local desktop actuation domain). Every DB operation uses a short
//! `TransactionBehavior::Immediate` transaction and must be called outside async job locks.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::control::DesktopClaim;
use crate::daemon::operator::{
    ActionDeliveryStatus, ArtifactKind, BindingReport, DEFAULT_OPERATOR_ARTIFACT_CHUNK_BYTES,
    DEFAULT_OPERATOR_ARTIFACT_TTL_MS, DeliveryMode, InspectCoverage,
    MAX_OPERATOR_ARTIFACT_CHUNK_BYTES, OperatorArtifactChunk, OperatorArtifactRegistration,
    OperatorBlocker, OperatorEngine, OperatorInspectPage, OperatorMode, OperatorReceipt,
    OperatorSessionListPage, OperatorSessionState, OperatorSessionSummary, OperatorStatus,
    OperatorTaskContract, OperatorTraceEvent, OperatorTraceEventInput, PendingHumanInput,
    QueuedTurnSummary, ResourceReservation, SubmissionDelivery, SubmissionDisposition,
    SubmissionRecordView, TargetBinding, TaskEvent, TaskState, TaskView,
};

const DEFAULT_LIST_LIMIT: usize = 32;
const DEFAULT_INSPECT_LIMIT: usize = 50;

/// Stored session metadata used by the daemon scheduler to continue or validate a session.
#[derive(Clone, Debug)]
pub struct StoredSessionRecord {
    pub session_id: Uuid,
    pub state: OperatorSessionState,
    pub engine: OperatorEngine,
    pub provider: Option<String>,
    pub model: String,
    pub reasoning_effort: Option<String>,
    pub target_summary: String,
    pub contract_template: OperatorTaskContract,
    pub journal_rel_path: Option<String>,
    pub journal_session_id: Option<String>,
    pub head_task_id: Option<Uuid>,
    pub active_task_id: Option<Uuid>,
    pub pending_input: Option<PendingHumanInput>,
    pub last_summary: Option<String>,
    pub last_receipt: Option<OperatorReceipt>,
    pub created_at_ms: u64,
    pub last_activity_ms: u64,
}

/// Stored queued turn ready for FIFO dequeuing after the active turn settles.
#[derive(Clone, Debug)]
pub struct StoredQueuedTurn {
    pub id: i64,
    pub session_id: Uuid,
    pub task_id: Uuid,
    pub submission_id: Uuid,
    pub contract: OperatorTaskContract,
    pub goal: String,
    pub mode: OperatorMode,
    pub created_at_ms: u64,
    pub frozen: bool,
    /// Write domain control epochs captured at enqueue time (H2).
    pub write_domain_epochs: Vec<(divekit_contract::PhysicalDomainKey, u64)>,
}

/// Stored turn record used to serve `status`, `wait`, and `handoff_from` across restarts.
#[derive(Clone, Debug)]
pub struct StoredTurnRecord {
    pub task_id: Uuid,
    pub session_id: Uuid,
    pub parent_task_id: Option<Uuid>,
    pub schema_version: u32,
    pub state: TaskState,
    pub rev: u64,
    pub contract: OperatorTaskContract,
    pub binding: Option<BindingReport>,
    pub resources: Vec<ResourceReservation>,
    pub receipt: Option<OperatorReceipt>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Submission lookup / idempotency outcome.
#[derive(Clone, Debug)]
pub enum SubmissionCheck {
    New,
    Replay(SubmissionRecordView),
    Conflict,
}

/// Atomic submission reservation outcome (R4-01).
#[derive(Clone, Debug)]
pub enum SubmissionReservation {
    Reserved,
    Replay(SubmissionRecordView),
    Conflict,
}

/// Atomic enqueue + submission reservation outcome (R4-01).
#[derive(Clone, Debug)]
pub enum EnqueueOutcome {
    Enqueued(usize),
    Replay(SubmissionRecordView),
    Conflict,
}

/// Error returned by [`OperatorStore`] operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorStoreError {
    pub code: &'static str,
    pub message: String,
}

impl OperatorStoreError {
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for OperatorStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for OperatorStoreError {}

/// Single-writer SQLite index backing Operator v2 sessions, turns, submissions,
/// sparse trace events, and chunked artifacts.
pub struct OperatorStore {
    root_dir: PathBuf,
    _claim: Option<DesktopClaim>,
    conn: Mutex<Connection>,
    store_epoch: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn parse_uuid(raw: &str) -> Result<Uuid, OperatorStoreError> {
    Uuid::parse_str(raw)
        .map_err(|e| OperatorStoreError::new("store_corrupt", format!("invalid uuid '{raw}': {e}")))
}

fn session_state_str(state: OperatorSessionState) -> &'static str {
    match state {
        OperatorSessionState::Idle => "idle",
        OperatorSessionState::Running => "running",
        OperatorSessionState::PausedHuman => "paused_human",
        OperatorSessionState::AwaitingInput => "awaiting_input",
    }
}

fn parse_session_state(raw: &str) -> OperatorSessionState {
    match raw {
        "running" => OperatorSessionState::Running,
        "paused_human" => OperatorSessionState::PausedHuman,
        "awaiting_input" => OperatorSessionState::AwaitingInput,
        _ => OperatorSessionState::Idle,
    }
}

fn engine_str(engine: OperatorEngine) -> &'static str {
    match engine {
        OperatorEngine::Byok => "byok",
        OperatorEngine::Skydive => "skydive",
    }
}

fn parse_engine(raw: &str) -> OperatorEngine {
    match raw {
        "skydive" => OperatorEngine::Skydive,
        _ => OperatorEngine::Byok,
    }
}

fn parse_task_state(raw: &str) -> TaskState {
    match raw {
        "running" => TaskState::Running,
        "cancelling" => TaskState::Cancelling,
        _ => TaskState::Finished,
    }
}

fn mode_str(mode: OperatorMode) -> &'static str {
    match mode {
        OperatorMode::Observe => "observe",
        OperatorMode::ReadOnly => "read_only",
        OperatorMode::Execute => "execute",
    }
}

fn parse_mode(raw: &str) -> OperatorMode {
    match raw {
        "observe" => OperatorMode::Observe,
        "execute" => OperatorMode::Execute,
        _ => OperatorMode::ReadOnly,
    }
}

fn delivery_mode_str(mode: DeliveryMode) -> &'static str {
    match mode {
        DeliveryMode::Queue => "queue",
        DeliveryMode::Steer => "steer",
    }
}

fn parse_delivery_mode(raw: &str) -> DeliveryMode {
    match raw {
        "steer" => DeliveryMode::Steer,
        _ => DeliveryMode::Queue,
    }
}

fn disposition_str(d: SubmissionDisposition) -> &'static str {
    match d {
        SubmissionDisposition::Started => "started",
        SubmissionDisposition::Queued => "queued",
        SubmissionDisposition::Steered => "steered",
        SubmissionDisposition::Rejected => "rejected",
    }
}

fn parse_disposition(raw: &str) -> SubmissionDisposition {
    match raw {
        "started" => SubmissionDisposition::Started,
        "queued" => SubmissionDisposition::Queued,
        "steered" => SubmissionDisposition::Steered,
        _ => SubmissionDisposition::Rejected,
    }
}

fn sub_delivery_str(d: SubmissionDelivery) -> &'static str {
    match d {
        SubmissionDelivery::Stored => "stored",
        SubmissionDelivery::Forwarded => "forwarded",
        SubmissionDelivery::Applied => "applied",
        SubmissionDelivery::Unknown => "unknown",
        SubmissionDelivery::Rejected => "rejected",
    }
}

fn parse_sub_delivery(raw: &str) -> SubmissionDelivery {
    match raw {
        "stored" => SubmissionDelivery::Stored,
        "forwarded" => SubmissionDelivery::Forwarded,
        "applied" => SubmissionDelivery::Applied,
        "unknown" => SubmissionDelivery::Unknown,
        _ => SubmissionDelivery::Rejected,
    }
}

fn action_delivery_str(d: ActionDeliveryStatus) -> &'static str {
    match d {
        ActionDeliveryStatus::NotDelivered => "not_delivered",
        ActionDeliveryStatus::DeliveredVerified => "delivered_verified",
        ActionDeliveryStatus::DeliveredUnverified => "delivered_unverified",
        ActionDeliveryStatus::DeliveryUncertain => "delivery_uncertain",
        ActionDeliveryStatus::Unknown => "unknown",
    }
}

fn parse_action_delivery(raw: &str) -> Option<ActionDeliveryStatus> {
    match raw {
        "not_delivered" => Some(ActionDeliveryStatus::NotDelivered),
        "delivered_verified" => Some(ActionDeliveryStatus::DeliveredVerified),
        "delivered_unverified" => Some(ActionDeliveryStatus::DeliveredUnverified),
        "delivery_uncertain" => Some(ActionDeliveryStatus::DeliveryUncertain),
        "unknown" => Some(ActionDeliveryStatus::Unknown),
        _ => None,
    }
}

fn artifact_kind_str(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Screenshot => "screenshot",
        ArtifactKind::File => "file",
        ArtifactKind::Report => "report",
    }
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    state TEXT NOT NULL,
    engine TEXT NOT NULL,
    provider TEXT,
    model TEXT NOT NULL,
    reasoning_effort TEXT,
    target_summary TEXT NOT NULL,
    contract_template_json TEXT NOT NULL,
    journal_rel_path TEXT,
    journal_session_id TEXT,
    head_task_id TEXT,
    active_task_id TEXT,
    pending_input_json TEXT,
    last_summary TEXT,
    last_receipt_json TEXT,
    created_at_ms INTEGER NOT NULL,
    last_activity_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS turns (
    task_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    parent_task_id TEXT,
    schema_version INTEGER NOT NULL,
    state TEXT NOT NULL,
    rev INTEGER NOT NULL,
    contract_json TEXT NOT NULL,
    binding_json TEXT,
    resources_json TEXT NOT NULL,
    receipt_json TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_turns_session ON turns(session_id, created_at_ms DESC);

CREATE TABLE IF NOT EXISTS queued_turns (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    task_id TEXT NOT NULL UNIQUE,
    submission_id TEXT NOT NULL,
    contract_json TEXT NOT NULL,
    goal TEXT NOT NULL,
    mode TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    frozen INTEGER NOT NULL DEFAULT 0,
    write_domain_epochs_json TEXT NOT NULL DEFAULT '[]'
);

CREATE INDEX IF NOT EXISTS idx_queued_session ON queued_turns(session_id, id ASC);

CREATE TABLE IF NOT EXISTS submissions (
    submission_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    delivery_mode TEXT NOT NULL,
    disposition TEXT NOT NULL,
    delivery TEXT NOT NULL,
    rev INTEGER,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    rev INTEGER NOT NULL,
    kind TEXT NOT NULL,
    timestamp_ms INTEGER NOT NULL,
    summary TEXT NOT NULL,
    tool TEXT,
    call_id TEXT,
    target TEXT,
    tile TEXT,
    observation_id TEXT,
    delivery TEXT,
    elapsed_ms INTEGER,
    artifact_ids_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_events_session ON events(session_id, seq ASC);
CREATE INDEX IF NOT EXISTS idx_events_task ON events(task_id, seq ASC);

CREATE TABLE IF NOT EXISTS artifacts (
    artifact_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    session_id TEXT,
    kind TEXT NOT NULL,
    target TEXT NOT NULL,
    source_path TEXT NOT NULL,
    mime TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    redact_text INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    PRIMARY KEY (task_id, artifact_id)
);
"#;

impl OperatorStore {
    /// Open (or create) `<config_dir>/run/operator/index.sqlite3` guarded by a single-writer
    /// [`DesktopClaim`] on `<config_dir>/run/operator/`, and run crash recovery on any
    /// unfinished turns left by an exited daemon.
    pub fn open_for_config_dir(config_dir: &Path) -> Result<Self, OperatorStoreError> {
        let op_dir = config_dir.join("run").join("operator");
        std::fs::create_dir_all(&op_dir).map_err(|e| {
            OperatorStoreError::new("store_unavailable", format!("create operator dir: {e}"))
        })?;
        let claim = DesktopClaim::try_acquire(&op_dir).map_err(|e| {
            OperatorStoreError::new(
                "store_locked",
                format!("another daemon holds the operator index: {e}"),
            )
        })?;
        let db_path = op_dir.join("index.sqlite3");
        let mut conn = Connection::open(&db_path).map_err(|e| {
            OperatorStoreError::new("store_unavailable", format!("open sqlite index: {e}"))
        })?;
        Self::init_connection(&mut conn)?;
        let store_epoch = Self::bump_epoch_and_recover(&mut conn)?;
        Ok(Self {
            root_dir: config_dir.to_path_buf(),
            _claim: Some(claim),
            conn: Mutex::new(conn),
            store_epoch,
        })
    }

    /// In-memory store for unit tests that have no config directory on disk.
    pub fn open_in_memory() -> Result<Self, OperatorStoreError> {
        let mut conn = Connection::open_in_memory().map_err(|e| {
            OperatorStoreError::new("store_unavailable", format!("open in-memory sqlite: {e}"))
        })?;
        Self::init_connection(&mut conn)?;
        let store_epoch = Self::bump_epoch_and_recover(&mut conn)?;
        Ok(Self {
            root_dir: std::env::temp_dir(),
            _claim: None,
            conn: Mutex::new(conn),
            store_epoch,
        })
    }

    #[must_use]
    pub fn store_epoch(&self) -> u64 {
        self.store_epoch
    }

    #[must_use]
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    fn init_connection(conn: &mut Connection) -> Result<(), OperatorStoreError> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", format!("sqlite pragma: {e}")))?;
        conn.execute_batch(SCHEMA_SQL).map_err(|e| {
            OperatorStoreError::new("store_unavailable", format!("sqlite schema: {e}"))
        })?;
        // Smooth additive migration for existing SQLite databases created before H2.
        let has_epoch_col = conn
            .prepare("PRAGMA table_info(queued_turns)")
            .and_then(|mut s| {
                let mut names = s.query_map([], |r| r.get::<_, String>(1))?;
                Ok(names.any(|n| n.as_deref() == Ok("write_domain_epochs_json")))
            })
            .map_err(|e| {
                OperatorStoreError::new("store_unavailable", format!("sqlite pragma table_info: {e}"))
            })?;
        if !has_epoch_col {
            conn.execute(
                "ALTER TABLE queued_turns ADD COLUMN write_domain_epochs_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )
            .map_err(|e| {
                OperatorStoreError::new("store_unavailable", format!("sqlite migrate queued_turns: {e}"))
            })?;
        }
        Ok(())
    }

    /// Crash-safe restart reconciliation (blueprint §四):
    /// - Increments `store_epoch` so stale cursors detect restart generation.
    /// - Marks any unfinished `running`/`cancelling` turns as `finished` with an
    ///   `interrupted` / `has_unknown_delivery=true` receipt (never auto-replaying actions).
    /// - Transitions `running` sessions back to `idle` and freezes unexecuted queued turns.
    fn bump_epoch_and_recover(conn: &mut Connection) -> Result<u64, OperatorStoreError> {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        let prev_epoch: u64 = tx
            .query_row(
                "SELECT value FROM meta WHERE key = 'store_epoch'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let next_epoch = prev_epoch.saturating_add(1);
        tx.execute(
            "INSERT INTO meta(key, value) VALUES('store_epoch', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![next_epoch.to_string()],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        let now = now_ms();

        // R4-17 & H7: FIRST settle ALL queued (never-started) turns to `Cancelled`
        // (`has_unknown_delivery = false`, `turns.state = 'finished'`) and clear `queued_turns`
        // BEFORE scanning remaining in-flight `running`/`cancelling` turns. This guarantees
        // queued follow-ups are never mislabelled as `interrupted` / `has_unknown_delivery=true`.
        let mut queued_sessions: Vec<String> = Vec::new();
        {
            let mut stmt = tx
                .prepare("SELECT DISTINCT session_id FROM queued_turns ORDER BY session_id ASC")
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            for row in rows {
                queued_sessions.push(
                    row.map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?,
                );
            }
        }
        for queued_sess_str in queued_sessions {
            let Ok(session_uuid) = Uuid::parse_str(&queued_sess_str) else {
                continue;
            };
            let _ = abort_queued_turns_in_tx(
                &tx,
                session_uuid,
                "daemon_restarted",
                "Queued turn cancelled after daemon restart before execution.",
                "Daemon restarted before this queued turn started; zero actions were executed.",
                now as i64,
            )?;
        }

        // SECOND, only genuinely in-flight `running`/`cancelling` turns remain in `turns`.
        let mut stale_turns: Vec<(String, String, u32, u64, String, String, Option<String>)> =
            Vec::new();
        {
            let mut stmt = tx
                .prepare(
                    "SELECT t.task_id, t.session_id, t.schema_version, t.rev,
                            COALESCE(s.engine, 'byok'), t.contract_json, t.binding_json
                     FROM turns t
                     LEFT JOIN sessions s ON s.session_id = t.session_id
                     WHERE t.state IN ('running', 'cancelling')",
                )
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, u32>(2)?,
                        row.get::<_, i64>(3)? as u64,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                })
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            for row in rows {
                stale_turns.push(
                    row.map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?,
                );
            }
        }

        for (
            task_id_str,
            session_id_str,
            schema_version,
            rev,
            engine_raw,
            contract_json,
            binding_json,
        ) in stale_turns
        {
            let Ok(task_uuid) = Uuid::parse_str(&task_id_str) else {
                continue;
            };
            let recovered_targets = serde_json::from_str::<OperatorTaskContract>(&contract_json)
                .ok()
                .map(|c| {
                    if let Some(ref surfaces) = c.surfaces {
                        surfaces
                            .tiles
                            .iter()
                            .map(|t| TargetBinding {
                                tile: Some(t.id.clone()),
                                target: t.tile_ref.clone(),
                            })
                            .collect::<Vec<_>>()
                    } else if let Some(target) = c.target.flatten().filter(|s| !s.trim().is_empty()) {
                        vec![TargetBinding { tile: None, target }]
                    } else {
                        Vec::new()
                    }
                })
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| {
                    vec![TargetBinding {
                        tile: None,
                        target: "unknown".to_owned(),
                    }]
                });
            let recovered_binding = binding_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<BindingReport>(s).ok());
            let receipt = OperatorReceipt {
                schema_version: if schema_version == 0 { 2 } else { schema_version },
                task_id: task_uuid,
                session_id: Some(session_id_str.clone()),
                engine: parse_engine(&engine_raw),
                targets: recovered_targets,
                rev,
                status: OperatorStatus::Blocked,
                completed: false,
                verified: false,
                summary: "Daemon restarted before turn settled; outcome is unknown (no actions were replayed).".to_owned(),
                verification_evidence: Vec::new(),
                blocker: Some(OperatorBlocker {
                    code: "interrupted".to_owned(),
                    detail: "Daemon exited while this turn was in flight; external effects may be uncertain.".to_owned(),
                    next_step: "Inspect target state read-only before issuing a follow-up contract.".to_owned(),
                    screenshot_path: None,
                }),
                artifacts: Vec::new(),
                side_finds: Vec::new(),
                actions_planned: 0,
                actions_executed: 0,
                cost_micro_usd: None,
                elapsed_ms: 0,
                warnings: vec!["recovered_after_daemon_restart".to_owned()],
                binding: recovered_binding,
                action_deliveries: Vec::new(),
                has_unknown_delivery: true,
            };
            let receipt_json = serde_json::to_string(&receipt)
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            tx.execute(
                "UPDATE turns SET state = 'finished', receipt_json = ?1, updated_at_ms = ?2 WHERE task_id = ?3",
                params![receipt_json, now as i64, task_id_str],
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            tx.execute(
                "UPDATE sessions
                 SET state = 'idle', active_task_id = NULL, last_summary = ?1, last_receipt_json = ?2, last_activity_ms = ?3
                 WHERE session_id = ?4 AND state = 'running'",
                params![receipt.summary, receipt_json, now as i64, session_id_str],
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            tx.execute(
                "INSERT INTO events(session_id, task_id, rev, kind, timestamp_ms, summary, artifact_ids_json)
                 VALUES(?1, ?2, ?3, 'interrupted', ?4, ?5, '[]')",
                params![
                    session_id_str,
                    task_id_str,
                    rev as i64,
                    now as i64,
                    "Turn marked interrupted/unknown after daemon restart."
                ],
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        }

        // Freeze any remaining active session pointer if its turn already vanished.
        tx.execute(
            "UPDATE sessions SET state = 'idle', active_task_id = NULL WHERE state = 'running'",
            [],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        Ok(next_epoch)
    }

    /// Resolve a stored relative journal path back to an absolute path under `root_dir`.
    #[must_use]
    pub fn resolve_journal_path(&self, rel_or_abs: &str) -> PathBuf {
        let p = PathBuf::from(rel_or_abs);
        if p.is_absolute() {
            p
        } else {
            self.root_dir.join(p)
        }
    }

    /// Store a journal path relative to `root_dir` whenever possible.
    fn relativize_journal_path(&self, path: &Path) -> String {
        if let Ok(rel) = path.strip_prefix(&self.root_dir) {
            rel.to_string_lossy().into_owned()
        } else {
            path.to_string_lossy().into_owned()
        }
    }

    /// Check whether `submission_id` was already recorded with the same or conflicting fingerprint.
    pub fn check_submission(
        &self,
        submission_id: Uuid,
        fingerprint: &str,
    ) -> Result<SubmissionCheck, OperatorStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<(String, String, String, String, String, String, Option<i64>, i64)> = conn
            .query_row(
                "SELECT session_id, task_id, fingerprint, delivery_mode, disposition, delivery, rev, created_at_ms
                 FROM submissions WHERE submission_id = ?1",
                params![submission_id.to_string()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        let Some((sess_s, task_s, fp, dm, disp, deliv, rev, created_ms)) = row else {
            return Ok(SubmissionCheck::New);
        };
        if fp != fingerprint {
            return Ok(SubmissionCheck::Conflict);
        }
        Ok(SubmissionCheck::Replay(SubmissionRecordView {
            submission_id,
            session_id: parse_uuid(&sess_s)?,
            task_id: parse_uuid(&task_s)?,
            delivery_mode: parse_delivery_mode(&dm),
            disposition: parse_disposition(&disp),
            delivery: parse_sub_delivery(&deliv),
            rev: rev.map(|v| v as u64),
            created_at_ms: created_ms as u64,
        }))
    }

    pub fn lookup_submission(
        &self,
        submission_id: Uuid,
    ) -> Result<Option<SubmissionRecordView>, OperatorStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<(String, String, String, String, String, Option<i64>, i64)> = conn
            .query_row(
                "SELECT session_id, task_id, delivery_mode, disposition, delivery, rev, created_at_ms
                 FROM submissions WHERE submission_id = ?1",
                params![submission_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let Some((sess_s, task_s, dm, disp, deliv, rev, created_ms)) = row else {
            return Ok(None);
        };
        Ok(Some(SubmissionRecordView {
            submission_id,
            session_id: parse_uuid(&sess_s)?,
            task_id: parse_uuid(&task_s)?,
            delivery_mode: parse_delivery_mode(&dm),
            disposition: parse_disposition(&disp),
            delivery: parse_sub_delivery(&deliv),
            rev: rev.map(|v| v as u64),
            created_at_ms: created_ms as u64,
        }))
    }

    /// Atomically reserve a `submission_id` inside a single `Immediate` SQLite transaction (R4-01).
    /// Returns `Reserved` on first insert, `Replay` if the same fingerprint already exists,
    /// or `Conflict` if a different payload already claimed this `submission_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn reserve_submission_atomic(
        &self,
        submission_id: Uuid,
        session_id: Uuid,
        task_id: Uuid,
        fingerprint: &str,
        delivery_mode: DeliveryMode,
        disposition: SubmissionDisposition,
        delivery: SubmissionDelivery,
        rev: Option<u64>,
    ) -> Result<SubmissionReservation, OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let existing: Option<(String, String, String, String, String, String, Option<i64>, i64)> = tx
            .query_row(
                "SELECT session_id, task_id, fingerprint, delivery_mode, disposition, delivery, rev, created_at_ms
                 FROM submissions WHERE submission_id = ?1",
                params![submission_id.to_string()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        if let Some((sess_s, task_s, fp, dm, disp, deliv, existing_rev, created_ms)) = existing {
            tx.commit()
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            if fp != fingerprint {
                return Ok(SubmissionReservation::Conflict);
            }
            return Ok(SubmissionReservation::Replay(SubmissionRecordView {
                submission_id,
                session_id: parse_uuid(&sess_s)?,
                task_id: parse_uuid(&task_s)?,
                delivery_mode: parse_delivery_mode(&dm),
                disposition: parse_disposition(&disp),
                delivery: parse_sub_delivery(&deliv),
                rev: existing_rev.map(|v| v as u64),
                created_at_ms: created_ms as u64,
            }));
        }

        tx.execute(
            "INSERT INTO submissions(submission_id, session_id, task_id, fingerprint, delivery_mode, disposition, delivery, rev, created_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                submission_id.to_string(),
                session_id.to_string(),
                task_id.to_string(),
                fingerprint,
                delivery_mode_str(delivery_mode),
                disposition_str(disposition),
                sub_delivery_str(delivery),
                rev.map(|v| v as i64),
                now_ms() as i64
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        Ok(SubmissionReservation::Reserved)
    }

    /// Release an unstarted submission reservation when pre-execution validation/arbitration fails
    /// before any side effects occurred. Only deletes if `fingerprint` matches.
    pub fn release_unstarted_submission(
        &self,
        submission_id: Uuid,
        fingerprint: &str,
    ) -> Result<(), OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.execute(
            "DELETE FROM submissions WHERE submission_id = ?1 AND fingerprint = ?2",
            params![submission_id.to_string(), fingerprint],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_submission(
        &self,
        submission_id: Uuid,
        session_id: Uuid,
        task_id: Uuid,
        fingerprint: &str,
        delivery_mode: DeliveryMode,
        disposition: SubmissionDisposition,
        delivery: SubmissionDelivery,
        rev: Option<u64>,
    ) -> Result<(), OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let existing_fp: Option<String> = tx
            .query_row(
                "SELECT fingerprint FROM submissions WHERE submission_id = ?1",
                params![submission_id.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        if let Some(fp) = existing_fp
            && fp != fingerprint
        {
            return Err(OperatorStoreError::new(
                "id_conflict",
                format!(
                    "submission_id {submission_id} was already used with a different request payload"
                ),
            ));
        }
        tx.execute(
            "INSERT INTO submissions(submission_id, session_id, task_id, fingerprint, delivery_mode, disposition, delivery, rev, created_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(submission_id) DO UPDATE SET
               disposition = excluded.disposition,
               delivery = excluded.delivery,
               rev = COALESCE(excluded.rev, submissions.rev)",
            params![
                submission_id.to_string(),
                session_id.to_string(),
                task_id.to_string(),
                fingerprint,
                delivery_mode_str(delivery_mode),
                disposition_str(disposition),
                sub_delivery_str(delivery),
                rev.map(|v| v as i64),
                now_ms() as i64
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    pub fn update_submission_delivery(
        &self,
        submission_id: Uuid,
        delivery: SubmissionDelivery,
    ) -> Result<(), OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.execute(
            "UPDATE submissions SET delivery = ?1 WHERE submission_id = ?2",
            params![sub_delivery_str(delivery), submission_id.to_string()],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    /// Create or update a session row and register a newly started turn atomically.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_session_and_start_turn(
        &self,
        session_id: Uuid,
        task_id: Uuid,
        parent_task_id: Option<Uuid>,
        engine: OperatorEngine,
        provider: Option<&str>,
        model: &str,
        reasoning_effort: Option<&str>,
        target_summary: &str,
        contract: &OperatorTaskContract,
        binding: Option<&BindingReport>,
        resources: &[ResourceReservation],
    ) -> Result<(), OperatorStoreError> {
        self.upsert_session_and_start_turn_with_submission(
            session_id,
            task_id,
            parent_task_id,
            engine,
            provider,
            model,
            reasoning_effort,
            target_summary,
            contract,
            binding,
            resources,
            None,
        )
    }

    /// Create or update a session row, register a newly started turn, and optionally record its
    /// `Started / Applied` submission row inside ONE atomic `Immediate` SQLite transaction
    /// (R4-01 & R4-02: prevents phantom `Started` rows before turn creation and eliminates
    /// post-spawn silent `record_submission` failures).
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_session_and_start_turn_with_submission(
        &self,
        session_id: Uuid,
        task_id: Uuid,
        parent_task_id: Option<Uuid>,
        engine: OperatorEngine,
        provider: Option<&str>,
        model: &str,
        reasoning_effort: Option<&str>,
        target_summary: &str,
        contract: &OperatorTaskContract,
        binding: Option<&BindingReport>,
        resources: &[ResourceReservation],
        submission: Option<(Uuid, &str, DeliveryMode)>,
    ) -> Result<(), OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let now = now_ms() as i64;
        let contract_json = serde_json::to_string(contract)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let binding_json = binding
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let resources_json = serde_json::to_string(resources)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        if let Some((submission_id, fingerprint, delivery_mode)) = submission {
            let existing_fp: Option<String> = tx
                .query_row(
                    "SELECT fingerprint FROM submissions WHERE submission_id = ?1",
                    params![submission_id.to_string()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            if let Some(fp) = existing_fp
                && fp != fingerprint
            {
                return Err(OperatorStoreError::new(
                    "id_conflict",
                    format!(
                        "submission_id {submission_id} was already used with a different request payload"
                    ),
                ));
            }
            tx.execute(
                "INSERT INTO submissions(submission_id, session_id, task_id, fingerprint, delivery_mode, disposition, delivery, rev, created_at_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)
                 ON CONFLICT(submission_id) DO UPDATE SET
                   disposition = excluded.disposition,
                   delivery = excluded.delivery,
                   rev = COALESCE(excluded.rev, submissions.rev)",
                params![
                    submission_id.to_string(),
                    session_id.to_string(),
                    task_id.to_string(),
                    fingerprint,
                    delivery_mode_str(delivery_mode),
                    disposition_str(SubmissionDisposition::Started),
                    sub_delivery_str(SubmissionDelivery::Applied),
                    now
                ],
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        }

        tx.execute(
            "INSERT INTO sessions(
                session_id, state, engine, provider, model, reasoning_effort,
                target_summary, contract_template_json, head_task_id, active_task_id,
                pending_input_json, created_at_ms, last_activity_ms
             ) VALUES(?1, 'running', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10, ?10)
             ON CONFLICT(session_id) DO UPDATE SET
                state = 'running',
                engine = excluded.engine,
                target_summary = excluded.target_summary,
                contract_template_json = excluded.contract_template_json,
                head_task_id = excluded.head_task_id,
                active_task_id = excluded.active_task_id,
                pending_input_json = NULL,
                last_activity_ms = excluded.last_activity_ms",
            params![
                session_id.to_string(),
                engine_str(engine),
                provider,
                model,
                reasoning_effort,
                target_summary,
                contract_json,
                task_id.to_string(),
                task_id.to_string(),
                now
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        tx.execute(
            "INSERT INTO turns(
                task_id, session_id, parent_task_id, schema_version, state, rev,
                contract_json, binding_json, resources_json, receipt_json,
                created_at_ms, updated_at_ms
             ) VALUES(?1, ?2, ?3, ?4, 'running', 0, ?5, ?6, ?7, NULL, ?8, ?8)
             ON CONFLICT(task_id) DO UPDATE SET
                state = 'running',
                contract_json = excluded.contract_json,
                binding_json = excluded.binding_json,
                resources_json = excluded.resources_json,
                updated_at_ms = excluded.updated_at_ms",
            params![
                task_id.to_string(),
                session_id.to_string(),
                parent_task_id.map(|u| u.to_string()),
                contract.schema_version as i64,
                contract_json,
                binding_json,
                resources_json,
                now
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    /// Persist the winning zenpi JSONL journal path + session_id bound during a BYOK turn.
    pub fn record_journal_binding(
        &self,
        session_id: Uuid,
        journal_path: &Path,
        journal_session_id: &str,
    ) -> Result<(), OperatorStoreError> {
        let rel = self.relativize_journal_path(journal_path);
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.execute(
            "UPDATE sessions
             SET journal_rel_path = ?1, journal_session_id = ?2, last_activity_ms = ?3
             WHERE session_id = ?4",
            params![rel, journal_session_id, now_ms() as i64, session_id.to_string()],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    /// Update a session's settled binding (after a successful same-connection model/effort change).
    pub fn update_session_binding(
        &self,
        session_id: Uuid,
        provider: Option<&str>,
        model: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<(), OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.execute(
            "UPDATE sessions
             SET provider = ?1, model = ?2, reasoning_effort = ?3, last_activity_ms = ?4
             WHERE session_id = ?5",
            params![
                provider,
                model,
                reasoning_effort,
                now_ms() as i64,
                session_id.to_string()
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    /// Settle a finished turn and transition its parent session state (`idle`, `paused_human`, or `awaiting_input`).
    pub fn settle_turn(
        &self,
        session_id: Uuid,
        task_id: Uuid,
        rev: u64,
        receipt: &OperatorReceipt,
        next_session_state: OperatorSessionState,
        pending_input: Option<&PendingHumanInput>,
        freeze_queued: bool,
    ) -> Result<(), OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let now = now_ms() as i64;
        let receipt_json = serde_json::to_string(receipt)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let binding_json = receipt
            .binding
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let pending_json = pending_input
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        let updated_rows = tx
            .execute(
                "UPDATE turns
                 SET state = 'finished', rev = ?1, receipt_json = ?2,
                     binding_json = COALESCE(?3, binding_json), updated_at_ms = ?4
                 WHERE task_id = ?5",
                params![rev as i64, receipt_json, binding_json, now, task_id.to_string()],
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        if updated_rows == 0 {
            tx.execute(
                "INSERT INTO turns (
                     task_id, session_id, parent_task_id, schema_version, state, rev,
                     contract_json, binding_json, resources_json, receipt_json,
                     created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, NULL, ?3, 'finished', ?4, '{}', ?5, '[]', ?6, ?7, ?7)",
                params![
                    task_id.to_string(),
                    session_id.to_string(),
                    receipt.schema_version as i64,
                    rev as i64,
                    binding_json,
                    receipt_json,
                    now,
                ],
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        }

        // Update effective session model/effort ONLY when this turn confirmed a binding
        // and did NOT fail a model/connection switch (blueprint §三: failure preserves prior model).
        let model_switch_failed = receipt
            .blocker
            .as_ref()
            .is_some_and(|b| b.code == "model_switch_failed");
        if !model_switch_failed
            && let Some(ref b) = receipt.binding
            && (b.confirmed.is_some() || receipt.status == OperatorStatus::Completed)
        {
            let eff_provider = b.resolved.provider.as_deref();
            let eff_model = b
                .confirmed
                .as_ref()
                .and_then(|c| c.model.as_deref())
                .filter(|m| !m.is_empty())
                .or_else(|| b.wire.model.as_deref().filter(|m| !m.is_empty()))
                .unwrap_or(b.resolved.model.as_str());
            let eff_effort = b
                .confirmed
                .as_ref()
                .and_then(|c| c.reasoning_effort.as_deref())
                .or(b.wire.reasoning_effort.as_deref())
                .or(b.resolved.reasoning_effort.as_deref());
            tx.execute(
                "UPDATE sessions
                 SET provider = COALESCE(?1, provider),
                     model = CASE WHEN ?2 != '' THEN ?2 ELSE model END,
                     reasoning_effort = COALESCE(?3, reasoning_effort)
                 WHERE session_id = ?4",
                params![eff_provider, eff_model, eff_effort, session_id.to_string()],
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        }

        tx.execute(
            "UPDATE sessions
             SET state = ?1,
                 active_task_id = NULL,
                 head_task_id = ?2,
                 pending_input_json = ?3,
                 last_summary = ?4,
                 last_receipt_json = ?5,
                 last_activity_ms = ?6
             WHERE session_id = ?7",
            params![
                session_state_str(next_session_state),
                task_id.to_string(),
                pending_json,
                receipt.summary,
                receipt_json,
                now,
                session_id.to_string()
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        if freeze_queued {
            let (blocker_code, summary, detail) = match next_session_state {
                OperatorSessionState::PausedHuman => (
                    "session_paused_human",
                    "Queued turn aborted because human takeover paused the session.",
                    "Predecessor turn entered paused_human; inspect the scene and re-submit once ready.",
                ),
                OperatorSessionState::AwaitingInput => (
                    "session_awaiting_input",
                    "Queued turn aborted because the session requires human input.",
                    "Predecessor turn entered awaiting_input; respond with reply_to before re-submitting follow-ups.",
                ),
                _ => (
                    "queue_aborted_by_predecessor",
                    "Queued turn aborted because predecessor turn was cancelled or stopped.",
                    "Predecessor turn ended without completing cleanly; confirm state before re-submitting.",
                ),
            };
            let _ = abort_queued_turns_in_tx(&tx, session_id, blocker_code, summary, detail, now)?;
        }

        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    /// Fallback durability settlement invoked ONLY when [`Self::settle_turn`] fails (e.g. a
    /// `turns.receipt_json` update error/trigger). Transitions `turns.state = 'finished'` WITHOUT
    /// touching `turns.receipt_json`, stores the failure-annotated receipt (preserving real
    /// execution facts) in `meta` (`fallback_receipt:<task_id>`) and `sessions.last_receipt_json`,
    /// clears `sessions.active_task_id`, and aborts queued turns if `freeze_queued` (R4-02).
    #[allow(clippy::too_many_arguments)]
    pub fn settle_turn_persistence_fallback(
        &self,
        session_id: Uuid,
        task_id: Uuid,
        rev: u64,
        receipt: &OperatorReceipt,
        next_session_state: OperatorSessionState,
        pending_input: Option<&PendingHumanInput>,
        freeze_queued: bool,
    ) -> Result<(), OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let now = now_ms() as i64;
        let receipt_json = serde_json::to_string(receipt)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let binding_json = receipt
            .binding
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let pending_json = pending_input
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        finish_turn_via_meta(&tx, task_id, rev, binding_json.as_deref(), &receipt_json, now)?;

        tx.execute(
            "UPDATE sessions
             SET state = ?1,
                 active_task_id = NULL,
                 head_task_id = ?2,
                 pending_input_json = ?3,
                 last_summary = ?4,
                 last_receipt_json = ?5,
                 last_activity_ms = ?6
             WHERE session_id = ?7",
            params![
                session_state_str(next_session_state),
                task_id.to_string(),
                pending_json,
                receipt.summary,
                receipt_json,
                now,
                session_id.to_string()
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        if freeze_queued {
            let _ = abort_queued_turns_in_tx(
                &tx,
                session_id,
                "settlement_persist_failed",
                "Queued turn aborted because predecessor turn ended without completing cleanly.",
                "Predecessor turn required freezing queued turns while primary receipt persistence failed.",
                now,
            )?;
        }

        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    /// Atomically commit a delivered steer's turn revision and submission delivery status in ONE
    /// `Immediate` SQLite transaction (R4-02).
    #[allow(clippy::too_many_arguments)]
    pub fn commit_steer_submission(
        &self,
        submission_id: Uuid,
        session_id: Uuid,
        task_id: Uuid,
        fingerprint: &str,
        delivery: SubmissionDelivery,
        rev: u64,
    ) -> Result<(), OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let now = now_ms() as i64;
        tx.execute(
            "UPDATE turns SET rev = ?1, updated_at_ms = ?2 WHERE task_id = ?3",
            params![rev as i64, now, task_id.to_string()],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.execute(
            "INSERT INTO submissions(submission_id, session_id, task_id, fingerprint, delivery_mode, disposition, delivery, rev, created_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(submission_id) DO UPDATE SET
               disposition = excluded.disposition,
               delivery = excluded.delivery,
               rev = COALESCE(excluded.rev, submissions.rev)",
            params![
                submission_id.to_string(),
                session_id.to_string(),
                task_id.to_string(),
                fingerprint,
                delivery_mode_str(DeliveryMode::Steer),
                disposition_str(SubmissionDisposition::Steered),
                sub_delivery_str(delivery),
                rev as i64,
                now
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    pub fn update_turn_rev(&self, task_id: Uuid, rev: u64) -> Result<(), OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.execute(
            "UPDATE turns SET rev = ?1, updated_at_ms = ?2 WHERE task_id = ?3",
            params![rev as i64, now_ms() as i64, task_id.to_string()],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    pub fn enqueue_turn(
        &self,
        session_id: Uuid,
        task_id: Uuid,
        submission_id: Uuid,
        contract: &OperatorTaskContract,
    ) -> Result<usize, OperatorStoreError> {
        self.enqueue_turn_with_epochs(session_id, task_id, submission_id, contract, &[])
    }

    pub fn enqueue_turn_with_epochs(
        &self,
        session_id: Uuid,
        task_id: Uuid,
        submission_id: Uuid,
        contract: &OperatorTaskContract,
        write_domain_epochs: &[(divekit_contract::PhysicalDomainKey, u64)],
    ) -> Result<usize, OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let now = now_ms() as i64;
        let contract_json = serde_json::to_string(contract)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let epochs_json = serde_json::to_string(write_domain_epochs)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.execute(
            "INSERT INTO queued_turns(session_id, task_id, submission_id, contract_json, goal, mode, created_at_ms, frozen, write_domain_epochs_json)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)",
            params![
                session_id.to_string(),
                task_id.to_string(),
                submission_id.to_string(),
                contract_json,
                contract.goal,
                mode_str(contract.mode),
                now,
                epochs_json
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        // Also register pre-allocated task_id in turns so `status`/`wait`/`cancel` can address it immediately.
        tx.execute(
            "INSERT INTO turns(
                task_id, session_id, parent_task_id, schema_version, state, rev,
                contract_json, binding_json, resources_json, receipt_json,
                created_at_ms, updated_at_ms
             ) VALUES(?1, ?2, NULL, ?3, 'running', 0, ?4, NULL, '[]', NULL, ?5, ?5)",
            params![
                task_id.to_string(),
                session_id.to_string(),
                contract.schema_version as i64,
                contract_json,
                now
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        let pos: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM queued_turns WHERE session_id = ?1 AND frozen = 0",
                params![session_id.to_string()],
                |r| r.get(0),
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        Ok(pos as usize)
    }

    /// Atomically reserve `submission_id`, enqueue a FIFO queued turn (with write-domain epochs),
    /// and pre-register its `turns` row inside a single `Immediate` SQLite transaction (R4-01 & H2).
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_turn_with_submission(
        &self,
        session_id: Uuid,
        task_id: Uuid,
        submission_id: Uuid,
        fingerprint: &str,
        contract: &OperatorTaskContract,
        resources: &[ResourceReservation],
        write_domain_epochs: &[(divekit_contract::PhysicalDomainKey, u64)],
    ) -> Result<EnqueueOutcome, OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let existing: Option<(String, String, String, String, String, String, Option<i64>, i64)> = tx
            .query_row(
                "SELECT session_id, task_id, fingerprint, delivery_mode, disposition, delivery, rev, created_at_ms
                 FROM submissions WHERE submission_id = ?1",
                params![submission_id.to_string()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        if let Some((sess_s, task_s, fp, dm, disp, deliv, existing_rev, created_ms)) = existing {
            tx.commit()
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            if fp != fingerprint {
                return Ok(EnqueueOutcome::Conflict);
            }
            return Ok(EnqueueOutcome::Replay(SubmissionRecordView {
                submission_id,
                session_id: parse_uuid(&sess_s)?,
                task_id: parse_uuid(&task_s)?,
                delivery_mode: parse_delivery_mode(&dm),
                disposition: parse_disposition(&disp),
                delivery: parse_sub_delivery(&deliv),
                rev: existing_rev.map(|v| v as u64),
                created_at_ms: created_ms as u64,
            }));
        }

        let now = now_ms() as i64;
        let contract_json = serde_json::to_string(contract)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let epochs_json = serde_json::to_string(write_domain_epochs)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let resources_json = serde_json::to_string(resources)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        tx.execute(
            "INSERT INTO submissions(submission_id, session_id, task_id, fingerprint, delivery_mode, disposition, delivery, rev, created_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)",
            params![
                submission_id.to_string(),
                session_id.to_string(),
                task_id.to_string(),
                fingerprint,
                delivery_mode_str(DeliveryMode::Queue),
                disposition_str(SubmissionDisposition::Queued),
                sub_delivery_str(SubmissionDelivery::Stored),
                now
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        tx.execute(
            "INSERT INTO queued_turns(session_id, task_id, submission_id, contract_json, goal, mode, created_at_ms, frozen, write_domain_epochs_json)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)",
            params![
                session_id.to_string(),
                task_id.to_string(),
                submission_id.to_string(),
                contract_json,
                contract.goal,
                mode_str(contract.mode),
                now,
                epochs_json
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        tx.execute(
            "INSERT INTO turns(
                task_id, session_id, parent_task_id, schema_version, state, rev,
                contract_json, binding_json, resources_json, receipt_json,
                created_at_ms, updated_at_ms
             ) VALUES(?1, ?2, NULL, ?3, 'running', 0, ?4, NULL, ?5, NULL, ?6, ?6)",
            params![
                task_id.to_string(),
                session_id.to_string(),
                contract.schema_version as i64,
                contract_json,
                resources_json,
                now
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        let pos: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM queued_turns WHERE session_id = ?1 AND frozen = 0",
                params![session_id.to_string()],
                |r| r.get(0),
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        Ok(EnqueueOutcome::Enqueued(pos as usize))
    }

    /// Pop the next non-frozen FIFO queued turn for `session_id`, if any.
    pub fn pop_next_queued_turn(
        &self,
        session_id: Uuid,
    ) -> Result<Option<StoredQueuedTurn>, OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let row: Option<(i64, String, String, String, String, String, i64, i64, String)> = tx
            .query_row(
                "SELECT id, task_id, submission_id, contract_json, goal, mode, created_at_ms, frozen,
                        COALESCE(write_domain_epochs_json, '[]')
                 FROM queued_turns
                 WHERE session_id = ?1 AND frozen = 0
                 ORDER BY id ASC LIMIT 1",
                params![session_id.to_string()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        let Some((
            id,
            task_s,
            sub_s,
            contract_json,
            goal,
            mode_s,
            created_ms,
            frozen_i,
            epochs_json,
        )) = row
        else {
            tx.commit()
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            return Ok(None);
        };
        tx.execute("DELETE FROM queued_turns WHERE id = ?1", params![id])
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        let contract: OperatorTaskContract = serde_json::from_str(&contract_json)
            .map_err(|e| OperatorStoreError::new("store_corrupt", e.to_string()))?;
        let write_domain_epochs = serde_json::from_str(&epochs_json).unwrap_or_default();
        Ok(Some(StoredQueuedTurn {
            id,
            session_id,
            task_id: parse_uuid(&task_s)?,
            submission_id: parse_uuid(&sub_s)?,
            contract,
            goal,
            mode: parse_mode(&mode_s),
            created_at_ms: created_ms as u64,
            frozen: frozen_i != 0,
            write_domain_epochs,
        }))
    }

    /// Abort and settle all remaining queued turns on `session_id` (used when cancelling an
    /// active turn or entering `paused_human`/`awaiting_input`), returning their `task_id`s.
    /// Each affected pre-allocated `turns` row is atomically settled to `Finished` + `Cancelled`
    /// and removed from active `queued_turns` so `wait` wakes immediately with zero ghost entries.
    pub fn freeze_queued_turns(&self, session_id: Uuid) -> Result<Vec<Uuid>, OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let now = now_ms() as i64;
        let ids = abort_queued_turns_in_tx(
            &tx,
            session_id,
            "queue_aborted_by_predecessor",
            "Queued turn aborted because predecessor turn was cancelled.",
            "Predecessor turn was cancelled before this queued turn could start; confirm state and re-submit if still needed.",
            now,
        )?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        Ok(ids)
    }

    /// Cancel one specific queued turn by `task_id` before it starts.
    pub fn cancel_queued_turn(
        &self,
        task_id: Uuid,
    ) -> Result<Option<(Uuid, OperatorReceipt)>, OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT q.session_id, COALESCE(s.engine, 'byok')
                 FROM queued_turns q
                 LEFT JOIN sessions s ON s.session_id = q.session_id
                 WHERE q.task_id = ?1",
                params![task_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let Some((sess_s, engine_s)) = row else {
            tx.commit()
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            return Ok(None);
        };
        let session_id = parse_uuid(&sess_s)?;
        let receipt = OperatorReceipt {
            schema_version: 2,
            task_id,
            session_id: Some(sess_s),
            engine: parse_engine(&engine_s),
            targets: Vec::new(),
            rev: 0,
            status: OperatorStatus::Cancelled,
            completed: false,
            verified: false,
            summary: "Queued turn cancelled before execution.".to_owned(),
            verification_evidence: Vec::new(),
            blocker: Some(OperatorBlocker {
                code: "caller_cancelled".to_owned(),
                detail: "Queued turn was cancelled prior to start.".to_owned(),
                next_step: "Submit a new turn when ready.".to_owned(),
                screenshot_path: None,
            }),
            artifacts: Vec::new(),
            side_finds: Vec::new(),
            actions_planned: 0,
            actions_executed: 0,
            cost_micro_usd: None,
            elapsed_ms: 0,
            warnings: Vec::new(),
            binding: None,
            action_deliveries: Vec::new(),
            has_unknown_delivery: false,
        };
        finish_queued_turn_in_tx(&tx, &receipt, now_ms() as i64)?;
        tx.execute(
            "DELETE FROM queued_turns WHERE task_id = ?1",
            params![task_id.to_string()],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        Ok(Some((session_id, receipt)))
    }

    pub fn load_session(
        &self,
        session_id: Uuid,
    ) -> Result<Option<StoredSessionRecord>, OperatorStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row = conn
            .query_row(
                "SELECT session_id, state, engine, provider, model, reasoning_effort,
                        target_summary, contract_template_json, journal_rel_path,
                        journal_session_id, head_task_id, active_task_id,
                        pending_input_json, last_summary, last_receipt_json,
                        created_at_ms, last_activity_ms
                 FROM sessions WHERE session_id = ?1",
                params![session_id.to_string()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, Option<String>>(11)?,
                        r.get::<_, Option<String>>(12)?,
                        r.get::<_, Option<String>>(13)?,
                        r.get::<_, Option<String>>(14)?,
                        r.get::<_, i64>(15)?,
                        r.get::<_, i64>(16)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        let Some((
            sid_s,
            state_s,
            eng_s,
            provider,
            model,
            effort,
            target_summary,
            tpl_json,
            journal_rel_path,
            journal_session_id,
            head_s,
            active_s,
            pending_json,
            last_summary,
            receipt_json,
            created_ms,
            last_act_ms,
        )) = row
        else {
            return Ok(None);
        };
        let contract_template: OperatorTaskContract = serde_json::from_str(&tpl_json)
            .map_err(|e| OperatorStoreError::new("store_corrupt", e.to_string()))?;
        let pending_input = pending_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| OperatorStoreError::new("store_corrupt", e.to_string()))?;
        let last_receipt = receipt_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| OperatorStoreError::new("store_corrupt", e.to_string()))?;
        Ok(Some(StoredSessionRecord {
            session_id: parse_uuid(&sid_s)?,
            state: parse_session_state(&state_s),
            engine: parse_engine(&eng_s),
            provider,
            model,
            reasoning_effort: effort,
            target_summary,
            contract_template,
            journal_rel_path,
            journal_session_id,
            head_task_id: head_s.as_deref().map(parse_uuid).transpose()?,
            active_task_id: active_s.as_deref().map(parse_uuid).transpose()?,
            pending_input,
            last_summary,
            last_receipt,
            created_at_ms: created_ms as u64,
            last_activity_ms: last_act_ms as u64,
        }))
    }

    pub fn load_session_summary(
        &self,
        session_id: Uuid,
    ) -> Result<Option<OperatorSessionSummary>, OperatorStoreError> {
        let Some(rec) = self.load_session(session_id)? else {
            return Ok(None);
        };
        let queued = self.list_queued_for_session(session_id)?;
        Ok(Some(Self::record_to_summary(rec, queued)))
    }

    fn record_to_summary(
        rec: StoredSessionRecord,
        queued: Vec<QueuedTurnSummary>,
    ) -> OperatorSessionSummary {
        OperatorSessionSummary {
            session_id: rec.session_id,
            state: rec.state,
            engine: rec.engine,
            provider: rec.provider,
            model: rec.model,
            reasoning_effort: rec.reasoning_effort,
            target_summary: rec.target_summary,
            head_task_id: rec.head_task_id,
            active_task_id: rec.active_task_id,
            pending_input: rec.pending_input,
            queued_count: queued.len(),
            queued,
            last_activity_ms: rec.last_activity_ms,
            last_summary: rec.last_summary,
            last_receipt: rec.last_receipt,
        }
    }

    fn list_queued_for_session(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<QueuedTurnSummary>, OperatorStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare(
                "SELECT task_id, submission_id, goal, mode, created_at_ms
                 FROM queued_turns
                 WHERE session_id = ?1
                 ORDER BY id ASC",
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id.to_string()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let mut out = Vec::new();
        for (idx, row) in rows.enumerate() {
            let (task_s, sub_s, goal, mode_s, created_ms) =
                row.map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            out.push(QueuedTurnSummary {
                task_id: parse_uuid(&task_s)?,
                submission_id: parse_uuid(&sub_s)?,
                goal,
                mode: parse_mode(&mode_s),
                position: idx + 1,
                created_at_ms: created_ms as u64,
            });
        }
        Ok(out)
    }

    pub fn list_sessions(
        &self,
        cursor: Option<&str>,
        limit: Option<usize>,
        active_only: bool,
    ) -> Result<OperatorSessionListPage, OperatorStoreError> {
        let offset = cursor
            .and_then(|c| c.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let page_size = limit.unwrap_or(DEFAULT_LIST_LIMIT).max(1);
        let session_ids: Vec<Uuid>;
        let total: usize;
        {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let where_clause = if active_only {
                "WHERE state IN ('running', 'paused_human', 'awaiting_input')"
            } else {
                ""
            };
            let count_sql = format!("SELECT COUNT(*) FROM sessions {where_clause}");
            total = conn
                .query_row(&count_sql, [], |r| r.get::<_, i64>(0))
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?
                as usize;
            let list_sql = format!(
                "SELECT session_id FROM sessions {where_clause}
                 ORDER BY last_activity_ms DESC, session_id ASC
                 LIMIT ?1 OFFSET ?2"
            );
            let mut stmt = conn
                .prepare(&list_sql)
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            let rows = stmt
                .query_map(params![page_size as i64, offset as i64], |r| {
                    r.get::<_, String>(0)
                })
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            let mut ids = Vec::new();
            for r in rows {
                let s =
                    r.map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
                ids.push(parse_uuid(&s)?);
            }
            session_ids = ids;
        }
        let mut sessions = Vec::with_capacity(session_ids.len());
        for sid in session_ids {
            if let Some(summary) = self.load_session_summary(sid)? {
                sessions.push(summary);
            }
        }
        let next_offset = offset + sessions.len();
        let has_more = next_offset < total;
        Ok(OperatorSessionListPage {
            sessions,
            next_cursor: has_more.then(|| next_offset.to_string()),
            has_more,
            total,
        })
    }

    pub fn load_turn(&self, task_id: Uuid) -> Result<Option<StoredTurnRecord>, OperatorStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let row = conn
            .query_row(
                "SELECT task_id, session_id, parent_task_id, schema_version, state, rev,
                        contract_json, binding_json, resources_json, receipt_json,
                        created_at_ms, updated_at_ms
                 FROM turns WHERE task_id = ?1",
                params![task_id.to_string()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, i64>(10)?,
                        r.get::<_, i64>(11)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        let Some((
            tid_s,
            sid_s,
            parent_s,
            sv,
            state_s,
            rev,
            contract_json,
            binding_json,
            resources_json,
            receipt_json,
            created_ms,
            updated_ms,
        )) = row
        else {
            return Ok(None);
        };
        let contract: OperatorTaskContract = serde_json::from_str(&contract_json)
            .map_err(|e| OperatorStoreError::new("store_corrupt", e.to_string()))?;
        let binding = binding_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| OperatorStoreError::new("store_corrupt", e.to_string()))?;
        let resources = serde_json::from_str(&resources_json)
            .map_err(|e| OperatorStoreError::new("store_corrupt", e.to_string()))?;
        let state = parse_task_state(&state_s);
        let mut receipt: Option<OperatorReceipt> = receipt_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| OperatorStoreError::new("store_corrupt", e.to_string()))?;
        if receipt.is_none() && state == TaskState::Finished {
            let fallback_json: Option<String> = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = ?1",
                    params![format!("fallback_receipt:{task_id}")],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            if let Some(raw) = fallback_json {
                receipt = Some(
                    serde_json::from_str(&raw)
                        .map_err(|e| OperatorStoreError::new("store_corrupt", e.to_string()))?,
                );
            }
        }

        Ok(Some(StoredTurnRecord {
            task_id: parse_uuid(&tid_s)?,
            session_id: parse_uuid(&sid_s)?,
            parent_task_id: parent_s.as_deref().map(parse_uuid).transpose()?,
            schema_version: sv as u32,
            state,
            rev: rev as u64,
            contract,
            binding,
            resources,
            receipt,
            created_at_ms: created_ms as u64,
            updated_at_ms: updated_ms as u64,
        }))
    }

    /// Reconstruct a [`TaskView`] directly from SQLite (survives >8 historical tasks & daemon restarts!).
    ///
    /// R4-18: Filters strictly to `kind = 'progress'` and projects 1-based per-task sequence numbers
    /// (`1..=N`) matching the hot in-memory `JobProgress` cursor space 1:1 so eviction or daemon
    /// restart never shifts cursor semantics or mixes in lifecycle/tool trace rows.
    pub fn load_task_view(
        &self,
        task_id: Uuid,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Result<Option<TaskView>, OperatorStoreError> {
        let Some(turn) = self.load_turn(task_id)? else {
            return Ok(None);
        };
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let max_rows = limit.unwrap_or(64).max(1);
        let last_seq: u64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE task_id = ?1 AND kind = 'progress'",
                params![task_id.to_string()],
                |r| r.get::<_, i64>(0),
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?
            as u64;
        if after_seq > last_seq {
            return Err(OperatorStoreError::new(
                "invalid_cursor",
                format!("after_seq {after_seq} exceeds last_seq {last_seq}"),
            ));
        }
        let mut stmt = conn
            .prepare(
                "SELECT timestamp_ms, summary
                 FROM events
                 WHERE task_id = ?1 AND kind = 'progress'
                 ORDER BY seq ASC
                 LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let rows = stmt
            .query_map(
                params![task_id.to_string(), max_rows as i64, after_seq as i64],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?)),
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let mut events = Vec::new();
        for (idx, r) in rows.enumerate() {
            let (timestamp_ms, message) =
                r.map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            events.push(TaskEvent {
                seq: after_seq.saturating_add(1).saturating_add(idx as u64),
                timestamp_ms,
                message,
            });
        }
        let next_cursor = events
            .last()
            .map(|e| e.seq)
            .unwrap_or(after_seq);
        let terminal_receipt = if turn.state == TaskState::Finished {
            turn.receipt
        } else {
            None
        };
        let binding = terminal_receipt
            .as_ref()
            .and_then(|r| r.binding.clone())
            .or(turn.binding);
        Ok(Some(TaskView {
            task_id: turn.task_id,
            state: turn.state,
            rev: turn.rev,
            events,
            next_cursor,
            last_seq,
            gap: false,
            receipt: terminal_receipt,
            binding,
            resources: turn.resources,
        }))
    }

    pub fn is_task_queued(&self, task_id: Uuid) -> Result<bool, OperatorStoreError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM queued_turns WHERE task_id = ?1 LIMIT 1",
                params![task_id.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        Ok(exists.is_some())
    }

    pub fn mark_turn_cancelling(&self, task_id: Uuid) -> Result<(), OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.execute(
            "UPDATE turns SET state = 'cancelling', updated_at_ms = ?1
             WHERE task_id = ?2 AND state = 'running'",
            params![now_ms() as i64, task_id.to_string()],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    /// Persist one durable trace event before notifying subscribers, returning its monotonic `seq`.
    pub fn append_event(
        &self,
        session_id: Uuid,
        input: &OperatorTraceEventInput,
    ) -> Result<OperatorTraceEvent, OperatorStoreError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let ts = now_ms();
        let artifact_ids_json = serde_json::to_string(&input.artifact_ids)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.execute(
            "INSERT INTO events(
                session_id, task_id, rev, kind, timestamp_ms, summary,
                tool, call_id, target, tile, observation_id, delivery,
                elapsed_ms, artifact_ids_json
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                session_id.to_string(),
                input.task_id.to_string(),
                input.rev as i64,
                input.kind,
                ts as i64,
                input.summary,
                input.tool.as_deref(),
                input.call_id.as_deref(),
                input.target.as_deref(),
                input.tile.as_deref(),
                input.observation_id.as_deref(),
                input.delivery.map(action_delivery_str),
                input.elapsed_ms.map(|v| v as i64),
                artifact_ids_json
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let seq = tx.last_insert_rowid() as u64;
        tx.execute(
            "UPDATE sessions SET last_activity_ms = ?1 WHERE session_id = ?2",
            params![ts as i64, session_id.to_string()],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;

        Ok(OperatorTraceEvent {
            seq,
            session_id,
            task_id: input.task_id,
            rev: input.rev,
            kind: input.kind.clone(),
            timestamp_ms: ts,
            summary: input.summary.clone(),
            tool: input.tool.clone(),
            call_id: input.call_id.clone(),
            target: input.target.clone(),
            tile: input.tile.clone(),
            observation_id: input.observation_id.clone(),
            delivery: input.delivery,
            elapsed_ms: input.elapsed_ms,
            artifact_ids: input.artifact_ids.clone(),
        })
    }

    /// Cursor-paged trace inspection for `control({ op: "inspect" })` (blueprint §六).
    /// Cursor format: `<epoch>:<after_seq>` (or bare `<after_seq>`).
    pub fn inspect_events(
        &self,
        session_id: Option<Uuid>,
        task_id: Option<Uuid>,
        cursor: Option<&str>,
        limit: Option<usize>,
    ) -> Result<OperatorInspectPage, OperatorStoreError> {
        let resolved_session_id = if let Some(sid) = session_id {
            sid
        } else if let Some(tid) = task_id {
            let Some(turn) = self.load_turn(tid)? else {
                return Err(OperatorStoreError::new(
                    "task_not_found",
                    format!("unknown operator task_id '{tid}'"),
                ));
            };
            turn.session_id
        } else {
            return Err(OperatorStoreError::new(
                "invalid_request",
                "inspect requires session_id or task_id",
            ));
        };

        let engine = self
            .load_session(resolved_session_id)?
            .map(|s| s.engine);

        let (cursor_epoch, after_seq) = match cursor.map(str::trim).filter(|c| !c.is_empty()) {
            Some(c) => {
                if let Some((ep, sq)) = c.split_once(':') {
                    let ep_num = ep.parse::<u64>().map_err(|_| {
                        OperatorStoreError::new("invalid_cursor", "malformed inspect cursor epoch")
                    })?;
                    let sq_num = sq.parse::<u64>().map_err(|_| {
                        OperatorStoreError::new("invalid_cursor", "malformed inspect cursor seq")
                    })?;
                    (Some(ep_num), sq_num)
                } else {
                    let sq_num = c.parse::<u64>().map_err(|_| {
                        OperatorStoreError::new("invalid_cursor", "malformed inspect cursor")
                    })?;
                    (None, sq_num)
                }
            }
            None => (None, 0),
        };

        let page_size = limit.unwrap_or(DEFAULT_INSPECT_LIMIT).max(1);
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());

        let (earliest_seq, latest_seq): (u64, u64) = if let Some(tid) = task_id {
            conn.query_row(
                "SELECT COALESCE(MIN(seq), 0), COALESCE(MAX(seq), 0) FROM events WHERE session_id = ?1 AND task_id = ?2",
                params![resolved_session_id.to_string(), tid.to_string()],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?
        } else {
            conn.query_row(
                "SELECT COALESCE(MIN(seq), 0), COALESCE(MAX(seq), 0) FROM events WHERE session_id = ?1",
                params![resolved_session_id.to_string()],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?
        };

        let gap = (after_seq > 0 && earliest_seq > 0 && after_seq + 1 < earliest_seq)
            || cursor_epoch.is_some_and(|e| e != self.store_epoch);

        let fetch_limit = (page_size + 1) as i64;
        let mut events = Vec::new();
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<OperatorTraceEvent> {
            let sid_s: String = r.get(1)?;
            let tid_s: String = r.get(2)?;
            let deliv_s: Option<String> = r.get(11)?;
            let art_json: String = r.get(13)?;
            let artifact_ids: Vec<String> =
                serde_json::from_str(&art_json).unwrap_or_default();
            Ok(OperatorTraceEvent {
                seq: r.get::<_, i64>(0)? as u64,
                session_id: Uuid::parse_str(&sid_s).unwrap_or(resolved_session_id),
                task_id: Uuid::parse_str(&tid_s).unwrap_or_default(),
                rev: r.get::<_, i64>(3)? as u64,
                kind: r.get(4)?,
                timestamp_ms: r.get::<_, i64>(5)? as u64,
                summary: r.get(6)?,
                tool: r.get(7)?,
                call_id: r.get(8)?,
                target: r.get(9)?,
                tile: r.get(10)?,
                observation_id: r.get(12)?,
                delivery: deliv_s.as_deref().and_then(parse_action_delivery),
                elapsed_ms: r.get::<_, Option<i64>>(14)?.map(|v| v as u64),
                artifact_ids,
            })
        };

        if let Some(tid) = task_id {
            let mut stmt = conn
                .prepare(
                    "SELECT seq, session_id, task_id, rev, kind, timestamp_ms, summary,
                            tool, call_id, target, tile, delivery, observation_id,
                            artifact_ids_json, elapsed_ms
                     FROM events
                     WHERE session_id = ?1 AND task_id = ?2 AND seq > ?3
                     ORDER BY seq ASC
                     LIMIT ?4",
                )
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            let rows = stmt
                .query_map(
                    params![
                        resolved_session_id.to_string(),
                        tid.to_string(),
                        after_seq as i64,
                        fetch_limit
                    ],
                    map_row,
                )
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            for r in rows {
                events.push(r.map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?);
            }
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT seq, session_id, task_id, rev, kind, timestamp_ms, summary,
                            tool, call_id, target, tile, delivery, observation_id,
                            artifact_ids_json, elapsed_ms
                     FROM events
                     WHERE session_id = ?1 AND seq > ?2
                     ORDER BY seq ASC
                     LIMIT ?3",
                )
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            let rows = stmt
                .query_map(
                    params![
                        resolved_session_id.to_string(),
                        after_seq as i64,
                        fetch_limit
                    ],
                    map_row,
                )
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            for r in rows {
                events.push(r.map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?);
            }
        }

        let has_more = events.len() > page_size;
        if has_more {
            events.truncate(page_size);
        }
        let next_cursor = events
            .last()
            .map(|e| format!("{}:{}", self.store_epoch, e.seq));

        let degraded_reason = match engine {
            Some(OperatorEngine::Skydive) => Some(
                "skydive_realtime_stream_emits_host_boundary_events_without_per_token_trace"
                    .to_owned(),
            ),
            _ => None,
        };

        Ok(OperatorInspectPage {
            session_id: resolved_session_id,
            task_id,
            events,
            next_cursor,
            has_more,
            coverage: InspectCoverage {
                earliest_seq,
                latest_seq,
                gap,
                store_epoch: self.store_epoch,
            },
            degraded_reason,
        })
    }

    /// Register one host-owned artifact (image or redacted text) bound strictly to `task_id`.
    /// Persists an immutable, already-redacted snapshot copy under `<root_dir>/artifacts/<task_id>/`
    /// and computes `sha256` and `size_bytes` ONCE at registration time so subsequent chunk reads
    /// are O(1) `seek + read` and never break when a live source file continues growing.
    pub fn register_artifact(
        &self,
        reg: &OperatorArtifactRegistration,
    ) -> Result<(), OperatorStoreError> {
        let raw_bytes = std::fs::read(&reg.source_path).map_err(|e| {
            OperatorStoreError::new(
                "artifact_unavailable",
                format!("could not read artifact source: {e}"),
            )
        })?;
        let delivered = if reg.redact_text {
            kiki_dive_contract::sanitize_preserving_whitespace(
                &String::from_utf8_lossy(&raw_bytes),
                true,
            )
            .into_bytes()
        } else {
            raw_bytes
        };
        let digest = sha256_hex(&delivered);
        let size = delivered.len() as u64;

        let artifacts_dir = self
            .root_dir
            .join("artifacts")
            .join(reg.task_id.simple().to_string());
        std::fs::create_dir_all(&artifacts_dir).map_err(|e| {
            OperatorStoreError::new(
                "artifact_unavailable",
                format!("could not create managed artifacts directory: {e}"),
            )
        })?;
        let safe_name: String = reg
            .artifact_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let short_hash = &digest[..12.min(digest.len())];
        let managed_path = artifacts_dir.join(format!(
            "{}_{}.bin",
            if safe_name.is_empty() {
                "art"
            } else {
                &safe_name
            },
            short_hash
        ));
        let tmp_path = artifacts_dir.join(format!(".tmp_{}.part", Uuid::new_v4().simple()));
        std::fs::write(&tmp_path, &delivered).map_err(|e| {
            OperatorStoreError::new(
                "artifact_unavailable",
                format!("could not write managed artifact snapshot: {e}"),
            )
        })?;
        if let Err(err) = std::fs::rename(&tmp_path, &managed_path) {
            // On Windows, replacing an existing destination file via rename can fail; copy+remove fallback.
            if let Err(copy_err) = std::fs::copy(&tmp_path, &managed_path) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(OperatorStoreError::new(
                    "artifact_unavailable",
                    format!("could not finalize managed artifact snapshot: {err}; {copy_err}"),
                ));
            }
            let _ = std::fs::remove_file(&tmp_path);
        }

        let now = now_ms();
        let expires = now.saturating_add(reg.ttl_ms.unwrap_or(DEFAULT_OPERATOR_ARTIFACT_TTL_MS));

        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.execute(
            "INSERT INTO artifacts(
                artifact_id, task_id, session_id, kind, target, source_path,
                mime, size_bytes, sha256, redact_text, created_at_ms, expires_at_ms
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(task_id, artifact_id) DO UPDATE SET
                source_path = excluded.source_path,
                mime = excluded.mime,
                size_bytes = excluded.size_bytes,
                sha256 = excluded.sha256,
                expires_at_ms = excluded.expires_at_ms",
            params![
                reg.artifact_id,
                reg.task_id.to_string(),
                reg.session_id.map(|s| s.to_string()),
                artifact_kind_str(reg.kind),
                reg.target,
                managed_path.to_string_lossy().into_owned(),
                reg.mime,
                size as i64,
                digest,
                if reg.redact_text { 1i64 } else { 0i64 },
                now as i64,
                expires as i64
            ],
        )
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        tx.commit()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))
    }

    /// Read one O(1) `seek + read` base64 chunk of an immutable artifact snapshot registered to `task_id`.
    /// Never re-reads the entire file, never re-runs regex redaction, and allows <= 4 MiB `image/*`
    /// artifacts to return in a single chunk (`eof: true`) when `offset == 0 && requested_length.is_none()`.
    pub fn read_artifact_chunk(
        &self,
        task_id: Uuid,
        artifact_id: &str,
        offset: u64,
        requested_length: Option<usize>,
    ) -> Result<OperatorArtifactChunk, OperatorStoreError> {
        let row: Option<(String, String, i64, String, i64)> = {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            conn.query_row(
                "SELECT source_path, mime, size_bytes, sha256, expires_at_ms
                 FROM artifacts
                 WHERE task_id = ?1 AND artifact_id = ?2",
                params![task_id.to_string(), artifact_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?
        };

        let Some((managed_path, mime, stored_size, stored_sha, expires_ms)) = row else {
            let exists_elsewhere: bool = {
                let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
                conn.query_row(
                    "SELECT 1 FROM artifacts WHERE artifact_id = ?1 LIMIT 1",
                    params![artifact_id],
                    |_| Ok(true),
                )
                .optional()
                .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?
                .unwrap_or(false)
            };
            return Err(if exists_elsewhere {
                OperatorStoreError::new(
                    "artifact_task_mismatch",
                    format!("artifact '{artifact_id}' does not belong to task '{task_id}'"),
                )
            } else {
                OperatorStoreError::new(
                    "artifact_not_found",
                    format!("artifact '{artifact_id}' was not found for task '{task_id}'"),
                )
            });
        };

        if now_ms() > expires_ms as u64 {
            return Err(OperatorStoreError::new(
                "artifact_expired",
                format!("artifact '{artifact_id}' retention period has expired"),
            ));
        }

        let total_size = stored_size.max(0) as u64;
        if offset > total_size {
            return Err(OperatorStoreError::new(
                "invalid_request",
                format!("offset {offset} exceeds artifact size {total_size}"),
            ));
        }

        let mut file = std::fs::File::open(&managed_path).map_err(|e| {
            OperatorStoreError::new(
                "artifact_unavailable",
                format!("stored artifact file could not be read: {e}"),
            )
        })?;
        let actual_len = file
            .metadata()
            .map_err(|e| {
                OperatorStoreError::new(
                    "artifact_unavailable",
                    format!("stored artifact metadata could not be read: {e}"),
                )
            })?
            .len();
        if actual_len != total_size {
            return Err(OperatorStoreError::new(
                "artifact_integrity_mismatch",
                format!("artifact '{artifact_id}' snapshot size no longer matches registered metadata"),
            ));
        }

        let default_chunk = if offset == 0
            && mime.starts_with("image/")
            && total_size <= MAX_OPERATOR_ARTIFACT_CHUNK_BYTES as u64
        {
            (total_size as usize).max(1)
        } else {
            DEFAULT_OPERATOR_ARTIFACT_CHUNK_BYTES
        };
        let chunk_len = requested_length
            .unwrap_or(default_chunk)
            .clamp(1, MAX_OPERATOR_ARTIFACT_CHUNK_BYTES);
        let remaining = (total_size - offset) as usize;
        let to_read = chunk_len.min(remaining);
        let mut buf = vec![0u8; to_read];
        if to_read > 0 {
            use std::io::{Read as _, Seek as _, SeekFrom};
            file.seek(SeekFrom::Start(offset)).map_err(|e| {
                OperatorStoreError::new(
                    "artifact_unavailable",
                    format!("stored artifact seek failed: {e}"),
                )
            })?;
            file.read_exact(&mut buf).map_err(|e| {
                OperatorStoreError::new(
                    "artifact_unavailable",
                    format!("stored artifact chunk read failed: {e}"),
                )
            })?;
        }
        let next_offset = offset + (to_read as u64);
        let eof = next_offset >= total_size;

        Ok(OperatorArtifactChunk {
            task_id,
            artifact_id: artifact_id.to_owned(),
            mime,
            size: total_size,
            offset,
            next_offset,
            eof,
            sha256: stored_sha,
            data_base64: base64::engine::general_purpose::STANDARD.encode(&buf),
        })
    }
}

fn finish_turn_via_meta(
    tx: &rusqlite::Transaction<'_>,
    task_id: Uuid,
    rev: u64,
    binding_json: Option<&str>,
    receipt_json: &str,
    now: i64,
) -> Result<(), OperatorStoreError> {
    tx.execute(
        "UPDATE turns SET state = 'finished', rev = ?1,
             binding_json = COALESCE(?2, binding_json), updated_at_ms = ?3
         WHERE task_id = ?4",
        params![rev as i64, binding_json, now, task_id.to_string()],
    )
    .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
    tx.execute(
        "INSERT INTO meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![format!("fallback_receipt:{task_id}"), receipt_json],
    )
    .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
    Ok(())
}

/// Queued cancellations must not change the session head or roll back its settlement.
fn finish_queued_turn_in_tx(
    tx: &rusqlite::Transaction<'_>,
    receipt: &OperatorReceipt,
    now: i64,
) -> Result<(), OperatorStoreError> {
    let task_id = receipt.task_id;
    let json = serde_json::to_string(receipt)
        .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
    match tx.execute(
        "UPDATE turns SET state = 'finished', receipt_json = ?1, updated_at_ms = ?2 WHERE task_id = ?3",
        params![json, now, task_id.to_string()],
    ) {
        Ok(0) => {
            tx.execute(
                "INSERT INTO turns(task_id, session_id, schema_version, state, rev, contract_json,
                                   resources_json, receipt_json, created_at_ms, updated_at_ms)
                 SELECT task_id, session_id, 2, 'finished', 0, contract_json, '[]', ?1, ?2, ?2
                 FROM queued_turns WHERE task_id = ?3",
                params![json, now, task_id.to_string()],
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        }
        Ok(_) => {}
        Err(err) => {
            tracing::error!(%task_id, %err, "persisting queued cancellation via fallback receipt");
            finish_turn_via_meta(tx, task_id, receipt.rev, None, &json, now)?;
        }
    }
    Ok(())
}

fn abort_queued_turns_in_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: Uuid,
    blocker_code: &str,
    summary: &str,
    detail: &str,
    now: i64,
) -> Result<Vec<Uuid>, OperatorStoreError> {
    let mut queued_rows = Vec::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT q.task_id, COALESCE(s.engine, 'byok')
                 FROM queued_turns q
                 LEFT JOIN sessions s ON s.session_id = q.session_id
                 WHERE q.session_id = ?1
                 ORDER BY q.id ASC",
            )
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id.to_string()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
        for row in rows {
            let (tid_s, engine_s) =
                row.map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
            queued_rows.push((parse_uuid(&tid_s)?, engine_s));
        }
    }

    let mut ids = Vec::with_capacity(queued_rows.len());
    for (tid, engine_s) in queued_rows {
        let receipt = OperatorReceipt {
            schema_version: 2,
            task_id: tid,
            session_id: Some(session_id.to_string()),
            engine: parse_engine(&engine_s),
            targets: Vec::new(),
            rev: 0,
            status: OperatorStatus::Cancelled,
            completed: false,
            verified: false,
            summary: summary.to_owned(),
            verification_evidence: Vec::new(),
            blocker: Some(OperatorBlocker {
                code: blocker_code.to_owned(),
                detail: detail.to_owned(),
                next_step: "Inspect current session state and re-submit when ready.".to_owned(),
                screenshot_path: None,
            }),
            artifacts: Vec::new(),
            side_finds: Vec::new(),
            actions_planned: 0,
            actions_executed: 0,
            cost_micro_usd: None,
            elapsed_ms: 0,
            warnings: Vec::new(),
            binding: None,
            action_deliveries: Vec::new(),
            has_unknown_delivery: false,
        };
        finish_queued_turn_in_tx(tx, &receipt, now)?;
        ids.push(tid);
    }

    tx.execute(
        "DELETE FROM queued_turns WHERE session_id = ?1",
        params![session_id.to_string()],
    )
    .map_err(|e| OperatorStoreError::new("store_unavailable", e.to_string()))?;
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::operator::{
        AcceptanceCriterion, CriterionWhen, EvidenceMode, OperatorEnginePreference,
    };

    fn test_contract(goal: &str, mode: OperatorMode, target: &str) -> OperatorTaskContract {
        OperatorTaskContract {
            schema_version: 2,
            goal: goal.to_owned(),
            mode,
            acceptance_criteria: vec![AcceptanceCriterion {
                id: "c1".into(),
                description: goal.to_owned(),
                tile: None,
                when: CriterionWhen::Final,
                check: None,
                wait_for: None,
            }],
            allowed_side_effects: if mode == OperatorMode::Execute {
                vec!["click".into()]
            } else {
                Vec::new()
            },
            forbidden_actions: Vec::new(),
            target: Some(Some(target.to_owned())),
            surfaces: None,
            engine: OperatorEnginePreference::Byok,
            provider: Some("openai".into()),
            model: Some("gpt-5".into()),
            reasoning_effort: None,
            context_mode: None,
            tools: None,
            skills: Vec::new(),
            budget: None,
            forbid_standalone_ego: false,
            caller_context: None,
            resume_from: None,
            evidence_mode: EvidenceMode::Metadata,
        }
    }

    #[test]
    fn r4_17_restart_recovery_separates_queued_cancelled_from_active_interrupted_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = Uuid::new_v4();
        let task_a = Uuid::new_v4();
        let task_b = Uuid::new_v4();
        let task_c = Uuid::new_v4();
        let sub_b = Uuid::new_v4();
        let sub_c = Uuid::new_v4();

        {
            let store = OperatorStore::open_for_config_dir(dir.path()).unwrap();
            let c_a = test_contract("active turn A", OperatorMode::Execute, "phone:A1");
            store
                .upsert_session_and_start_turn(
                    session_id,
                    task_a,
                    None,
                    OperatorEngine::Byok,
                    Some("openai"),
                    "gpt-5",
                    None,
                    "phone:A1",
                    &c_a,
                    None,
                    &[],
                )
                .unwrap();
            let c_b = test_contract("queued turn B", OperatorMode::Execute, "phone:A1");
            let c_c = test_contract("queued turn C", OperatorMode::ReadOnly, "phone:A1");
            assert!(matches!(
                store
                    .enqueue_turn_with_submission(session_id, task_b, sub_b, "fp_b", &c_b, &[], &[])
                    .unwrap(),
                EnqueueOutcome::Enqueued(1)
            ));
            assert!(matches!(
                store
                    .enqueue_turn_with_submission(session_id, task_c, sub_c, "fp_c", &c_c, &[], &[])
                    .unwrap(),
                EnqueueOutcome::Enqueued(2)
            ));
        }

        // Simulate daemon crash & cold restart by re-opening the same on-disk SQLite store.
        let reopened = OperatorStore::open_for_config_dir(dir.path()).unwrap();
        assert!(reopened.store_epoch() >= 2);
        assert!(!reopened.is_task_queued(task_b).unwrap());
        assert!(!reopened.is_task_queued(task_c).unwrap());

        let turn_a = reopened.load_turn(task_a).unwrap().expect("turn A persisted");
        assert_eq!(turn_a.state, TaskState::Finished);
        let r_a = turn_a.receipt.expect("turn A receipt");
        assert_eq!(r_a.status, OperatorStatus::Blocked);
        assert_eq!(r_a.blocker.as_ref().unwrap().code, "interrupted");
        assert!(
            r_a.has_unknown_delivery,
            "in-flight turn A must preserve has_unknown_delivery=true"
        );
        assert_eq!(r_a.targets.len(), 1);
        assert_eq!(r_a.targets[0].target, "phone:A1");

        for (label, tid) in [("queued B", task_b), ("queued C", task_c)] {
            let t = reopened.load_turn(tid).unwrap().expect(label);
            assert_eq!(t.state, TaskState::Finished, "{label} must finish");
            let r = t.receipt.expect("queued turn receipt");
            assert_eq!(
                r.status,
                OperatorStatus::Cancelled,
                "R4-17/H7: {label} must settle as Cancelled, NOT interrupted"
            );
            assert_eq!(
                r.blocker.as_ref().unwrap().code,
                "daemon_restarted",
                "{label} blocker must be daemon_restarted"
            );
            assert!(
                !r.has_unknown_delivery,
                "R4-17/H7: never-started {label} must have has_unknown_delivery=false"
            );
        }

        let sess = reopened.load_session_summary(session_id).unwrap().unwrap();
        assert_eq!(sess.state, OperatorSessionState::Idle);
        assert!(sess.queued.is_empty());
    }
}
