//! Local SQLite message & artifact store running on a dedicated blocking
//! worker thread (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §2).
//!
//! Single table owns admission, call-key deduplication, semantic progress
//! deduplication, reconnect window projection, crash recovery, and authorized
//! local-only artifact body retrieval. Transactions are short and never cross
//! `.await` points.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::mpsc::{self, SyncSender},
    thread,
};

use kiki_dive_contract::{
    ArtifactKind, DeliverySeverity, UserMessageItem, UserMessageWindow,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::oneshot;

/// Logical kind persisted for each admitted entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredEntryKind {
    Progress,
    Final,
    Alert,
    Artifact,
}

impl StoredEntryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Progress => "progress",
            Self::Final => "final",
            Self::Alert => "alert",
            Self::Artifact => "artifact",
        }
    }

    fn from_str(s: &str) -> Self {
        match s {
            "progress" => Self::Progress,
            "alert" => Self::Alert,
            "artifact" => Self::Artifact,
            _ => Self::Final,
        }
    }
}

/// Persisted display visibility state (only tracks what recovery requires).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistedVisibility {
    Held,
    /// Protected `audio_only` item admitted and awaiting audio completion;
    /// promotes once to `Visible` silently if the daemon restarts before playback finishes,
    /// or moves to `HistoryOnly` once audio completes cleanly.
    AudioPending,
    Visible,
    HistoryOnly,
}

impl PersistedVisibility {
    fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::AudioPending => "audio_pending",
            Self::Visible => "visible",
            Self::HistoryOnly => "history_only",
        }
    }

    fn from_str(s: &str) -> Self {
        match s {
            "held" => Self::Held,
            "audio_pending" => Self::AudioPending,
            "history_only" => Self::HistoryOnly,
            _ => Self::Visible,
        }
    }
}

/// Request submitted to the SQLite admission transaction.
#[derive(Clone, Debug)]
pub struct AdmitRequest {
    pub session_id: String,
    pub task_id: String,
    pub input_segment_id: String,
    pub call_key: String,
    pub fingerprint: i64,
    pub entry_kind: StoredEntryKind,
    pub continue_work: bool,
    pub severity: DeliverySeverity,
    pub title: Option<String>,
    pub artifact_kind: Option<ArtifactKind>,
    pub language: Option<String>,
    pub body: String,
    pub initial_visibility: PersistedVisibility,
    pub protected: bool,
    pub accepted_at_ms: u64,
    pub progress_dedupe_ms: u64,
    pub progress_min_interval_ms: u64,
}

/// Result of the atomic SQLite admission transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmitOutcome {
    Admitted { id: u64, wants_stop: bool },
    Replay { id: u64, wants_stop: bool },
    Deduplicated { id: u64 },
}

/// Full local-only artifact record returned exclusively over authorized Form B IPC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub session_id: String,
    pub id: String,
    pub title: String,
    pub kind: ArtifactKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub content: String,
    pub accepted_at_ms: u64,
}

/// History entry for local inspection (includes `history_only` records).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMessageRecord {
    pub session_id: String,
    pub id: String,
    pub kind: StoredEntryKind,
    pub visibility: PersistedVisibility,
    pub protected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub text_preview: String,
    pub accepted_at_ms: u64,
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("call_key reused with different normalized arguments")]
    IdConflict,
    #[error("delivery store queue full")]
    Busy,
    #[error("delivery store unavailable: {0}")]
    Unavailable(String),
}

enum StoreTarget {
    File(PathBuf),
    InMemory,
}

enum StoreCommand {
    LookupCallKey {
        session_id: String,
        call_key: String,
        fingerprint: i64,
        reply: oneshot::Sender<Result<Option<AdmitOutcome>, StoreError>>,
    },
    Admit {
        req: AdmitRequest,
        reply: oneshot::Sender<Result<AdmitOutcome, StoreError>>,
    },
    SetVisibility {
        session_id: String,
        id: u64,
        visibility: PersistedVisibility,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },
    GetVisibleWindow {
        session_id: String,
        max_items: usize,
        max_bytes: usize,
        reply: oneshot::Sender<Result<UserMessageWindow, StoreError>>,
    },
    GetArtifact {
        session_id: String,
        id: u64,
        reply: oneshot::Sender<Result<Option<ArtifactRecord>, StoreError>>,
    },
    ListHistory {
        session_id: String,
        before_id: Option<u64>,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<StoredMessageRecord>, StoreError>>,
    },
    RecoverAfterRestart {
        max_items: usize,
        max_bytes: usize,
        reply: oneshot::Sender<Result<BTreeMap<String, UserMessageWindow>, StoreError>>,
    },
    DeleteSession {
        session_id: String,
        reply: oneshot::Sender<Result<(), StoreError>>,
    },
    Shutdown,
}

/// Handle to the dedicated SQLite delivery store worker thread.
#[derive(Clone)]
pub struct DeliveryStore {
    tx: SyncSender<StoreCommand>,
}

impl DeliveryStore {
    /// Open or create a persistent SQLite delivery store at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::spawn(StoreTarget::File(path.as_ref().to_path_buf()), 128)
    }

    /// Open an isolated in-memory SQLite store for unit tests.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::spawn(StoreTarget::InMemory, 128)
    }

    /// Open with an explicit bounded command queue depth (used to test honest
    /// backpressure when the store worker is saturated).
    pub fn open_with_capacity(
        path: Option<&Path>,
        queue_capacity: usize,
    ) -> Result<Self, StoreError> {
        let target = match path {
            Some(p) => StoreTarget::File(p.to_path_buf()),
            None => StoreTarget::InMemory,
        };
        Self::spawn(target, queue_capacity.max(1))
    }

    fn spawn(target: StoreTarget, capacity: usize) -> Result<Self, StoreError> {
        let (tx, rx) = mpsc::sync_channel::<StoreCommand>(capacity);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), StoreError>>(1);
        thread::Builder::new()
            .name("kiki-dive-delivery-store".into())
            .spawn(move || {
                let conn = match open_connection(&target) {
                    Ok(c) => {
                        let _ = init_tx.send(Ok(()));
                        c
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };
                run_worker(conn, rx);
            })
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;

        init_rx
            .recv()
            .map_err(|e| StoreError::Unavailable(e.to_string()))??;
        Ok(Self { tx })
    }

    fn try_dispatch<R>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<R, StoreError>>) -> StoreCommand,
    ) -> Result<oneshot::Receiver<Result<R, StoreError>>, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        match self.tx.try_send(make(reply_tx)) {
            Ok(()) => Ok(reply_rx),
            Err(mpsc::TrySendError::Full(_)) => Err(StoreError::Busy),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                Err(StoreError::Unavailable("delivery store worker closed".into()))
            }
        }
    }

    /// Pre-check `(session_id, call_key)` idempotency BEFORE capacity rejection
    /// so retrying an already-accepted key always returns its original id even
    /// when the delivery queue is full, and mismatched args return `IdConflict`.
    pub async fn lookup_call_key(
        &self,
        session_id: String,
        call_key: String,
        fingerprint: i64,
    ) -> Result<Option<AdmitOutcome>, StoreError> {
        let rx = self.try_dispatch(|reply| StoreCommand::LookupCallKey {
            session_id,
            call_key,
            fingerprint,
            reply,
        })?;
        rx.await
            .map_err(|_| StoreError::Unavailable("store reply dropped".into()))?
    }

    pub async fn admit(&self, req: AdmitRequest) -> Result<AdmitOutcome, StoreError> {
        let rx = self.try_dispatch(|reply| StoreCommand::Admit { req, reply })?;
        rx.await
            .map_err(|_| StoreError::Unavailable("store reply dropped".into()))?
    }

    pub async fn set_visibility(
        &self,
        session_id: String,
        id: u64,
        visibility: PersistedVisibility,
    ) -> Result<(), StoreError> {
        let rx = self.try_dispatch(|reply| StoreCommand::SetVisibility {
            session_id,
            id,
            visibility,
            reply,
        })?;
        rx.await
            .map_err(|_| StoreError::Unavailable("store reply dropped".into()))?
    }

    pub async fn get_visible_window(
        &self,
        session_id: String,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<UserMessageWindow, StoreError> {
        let rx = self.try_dispatch(|reply| StoreCommand::GetVisibleWindow {
            session_id,
            max_items,
            max_bytes,
            reply,
        })?;
        rx.await
            .map_err(|_| StoreError::Unavailable("store reply dropped".into()))?
    }

    pub async fn get_artifact(
        &self,
        session_id: String,
        id: u64,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        let rx = self.try_dispatch(|reply| StoreCommand::GetArtifact {
            session_id,
            id,
            reply,
        })?;
        rx.await
            .map_err(|_| StoreError::Unavailable("store reply dropped".into()))?
    }

    pub async fn list_history(
        &self,
        session_id: String,
        limit: usize,
    ) -> Result<Vec<StoredMessageRecord>, StoreError> {
        self.list_history_before(session_id, None, limit).await
    }

    pub async fn list_history_before(
        &self,
        session_id: String,
        before_id: Option<u64>,
        limit: usize,
    ) -> Result<Vec<StoredMessageRecord>, StoreError> {
        let rx = self.try_dispatch(|reply| StoreCommand::ListHistory {
            session_id,
            before_id,
            limit,
            reply,
        })?;
        rx.await
            .map_err(|_| StoreError::Unavailable("store reply dropped".into()))?
    }

    /// Crash recovery on daemon startup:
    /// promotes unshown protected (`final`/`alert`/`artifact`) rows from `held`
    /// to `visible` and demotes unshown ordinary progress from `held` to
    /// `history_only`, returning per-session visible windows without replaying audio.
    pub async fn recover_after_restart(
        &self,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<BTreeMap<String, UserMessageWindow>, StoreError> {
        let rx = self.try_dispatch(|reply| StoreCommand::RecoverAfterRestart {
            max_items,
            max_bytes,
            reply,
        })?;
        rx.await
            .map_err(|_| StoreError::Unavailable("store reply dropped".into()))?
    }

    pub async fn delete_session(&self, session_id: String) -> Result<(), StoreError> {
        let rx = self.try_dispatch(|reply| StoreCommand::DeleteSession { session_id, reply })?;
        rx.await
            .map_err(|_| StoreError::Unavailable("store reply dropped".into()))?
    }

    pub fn shutdown(&self) {
        let _ = self.tx.try_send(StoreCommand::Shutdown);
    }
}

/// Stable 64-bit FNV-1a fingerprint matching `crate::control::idempotency`.
pub fn payload_fingerprint(parts: &[&[u8]]) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &byte in *part {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash as i64
}

fn open_connection(target: &StoreTarget) -> Result<Connection, StoreError> {
    let conn = match target {
        StoreTarget::File(path) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| StoreError::Unavailable(e.to_string()))?;
            }
            Connection::open(path).map_err(|e| StoreError::Unavailable(e.to_string()))?
        }
        StoreTarget::InMemory => {
            Connection::open_in_memory().map_err(|e| StoreError::Unavailable(e.to_string()))?
        }
    };

    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS delivery_sessions (
            session_id TEXT PRIMARY KEY,
            next_id INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS delivery_messages (
            session_id TEXT NOT NULL,
            id INTEGER NOT NULL,
            task_id TEXT NOT NULL,
            input_segment_id TEXT NOT NULL,
            call_key TEXT NOT NULL,
            fingerprint INTEGER NOT NULL,
            entry_kind TEXT NOT NULL,
            continue_work INTEGER NOT NULL,
            severity TEXT NOT NULL,
            title TEXT,
            artifact_kind TEXT,
            language TEXT,
            body TEXT NOT NULL,
            visibility TEXT NOT NULL,
            protected INTEGER NOT NULL,
            accepted_at_ms INTEGER NOT NULL,
            PRIMARY KEY (session_id, id),
            UNIQUE (session_id, call_key)
        );
        CREATE INDEX IF NOT EXISTS idx_delivery_segment
            ON delivery_messages (session_id, task_id, input_segment_id, entry_kind, id);
        CREATE TABLE IF NOT EXISTS delivery_call_keys (
            session_id TEXT NOT NULL,
            call_key TEXT NOT NULL,
            message_id INTEGER NOT NULL,
            fingerprint INTEGER NOT NULL,
            wants_stop INTEGER NOT NULL,
            PRIMARY KEY (session_id, call_key)
        );
        ",
    )
    .map_err(|e| StoreError::Unavailable(e.to_string()))?;
    Ok(conn)
}

fn run_worker(mut conn: Connection, rx: mpsc::Receiver<StoreCommand>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            StoreCommand::LookupCallKey {
                session_id,
                call_key,
                fingerprint,
                reply,
            } => {
                let _ = reply.send(handle_lookup_call_key(
                    &conn,
                    &session_id,
                    &call_key,
                    fingerprint,
                ));
            }
            StoreCommand::Admit { req, reply } => {
                let _ = reply.send(handle_admit(&mut conn, &req));
            }
            StoreCommand::SetVisibility {
                session_id,
                id,
                visibility,
                reply,
            } => {
                let _ = reply.send(handle_set_visibility(&conn, &session_id, id, visibility));
            }
            StoreCommand::GetVisibleWindow {
                session_id,
                max_items,
                max_bytes,
                reply,
            } => {
                let _ = reply.send(handle_visible_window(&conn, &session_id, max_items, max_bytes));
            }
            StoreCommand::GetArtifact {
                session_id,
                id,
                reply,
            } => {
                let _ = reply.send(handle_get_artifact(&conn, &session_id, id));
            }
            StoreCommand::ListHistory {
                session_id,
                before_id,
                limit,
                reply,
            } => {
                let _ = reply.send(handle_list_history(&conn, &session_id, before_id, limit));
            }
            StoreCommand::RecoverAfterRestart {
                max_items,
                max_bytes,
                reply,
            } => {
                let _ = reply.send(handle_recover(&mut conn, max_items, max_bytes));
            }
            StoreCommand::DeleteSession { session_id, reply } => {
                let _ = reply.send(handle_delete_session(&mut conn, &session_id));
            }
            StoreCommand::Shutdown => break,
        }
    }
}

fn handle_lookup_call_key(
    conn: &Connection,
    session_id: &str,
    call_key: &str,
    fingerprint: i64,
) -> Result<Option<AdmitOutcome>, StoreError> {
    if let Some((id, fp, ws)) = conn
        .query_row(
            "SELECT message_id, fingerprint, wants_stop
             FROM delivery_call_keys
             WHERE session_id = ?1 AND call_key = ?2",
            params![session_id, call_key],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        )
        .optional()
        .map_err(|e| StoreError::Unavailable(e.to_string()))?
    {
        return if fp == fingerprint {
            Ok(Some(AdmitOutcome::Replay {
                id: id as u64,
                wants_stop: ws != 0,
            }))
        } else {
            Err(StoreError::IdConflict)
        };
    }

    // Legacy fallback for rows persisted before `delivery_call_keys` existed.
    if let Some((id, fp, kind_str, cw)) = conn
        .query_row(
            "SELECT id, fingerprint, entry_kind, continue_work
             FROM delivery_messages
             WHERE session_id = ?1 AND call_key = ?2",
            params![session_id, call_key],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()
        .map_err(|e| StoreError::Unavailable(e.to_string()))?
    {
        return if fp == fingerprint {
            Ok(Some(AdmitOutcome::Replay {
                id: id as u64,
                wants_stop: kind_str != "artifact" && cw == 0,
            }))
        } else {
            Err(StoreError::IdConflict)
        };
    }

    Ok(None)
}

fn handle_admit(conn: &mut Connection, req: &AdmitRequest) -> Result<AdmitOutcome, StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    // 1. Call-key deduplication across both primary and coalesced call_keys.
    if let Some(outcome) =
        handle_lookup_call_key(&tx, &req.session_id, &req.call_key, req.fingerprint)?
    {
        tx.commit()
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        return Ok(outcome);
    }

    let severity_str = match req.severity {
        DeliverySeverity::Normal => "normal",
        DeliverySeverity::Alert => "alert",
    };

    // 2. Semantic progress deduplication & min-interval throttling within the
    //    same (session, task, input_segment). Coalesced call_keys are recorded
    //    in `delivery_call_keys` so later replays remain idempotent even past the window.
    if req.entry_kind == StoredEntryKind::Progress {
        if req.progress_dedupe_ms > 0 {
            let min_ts = req.accepted_at_ms.saturating_sub(req.progress_dedupe_ms);
            let dup_id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM delivery_messages
                     WHERE session_id = ?1
                       AND task_id = ?2
                       AND input_segment_id = ?3
                       AND entry_kind = 'progress'
                       AND body = ?4
                       AND accepted_at_ms >= ?5
                     ORDER BY id DESC LIMIT 1",
                    params![
                        req.session_id,
                        req.task_id,
                        req.input_segment_id,
                        req.body,
                        min_ts as i64
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| StoreError::Unavailable(e.to_string()))?;
            if let Some(id) = dup_id {
                tx.execute(
                    "INSERT INTO delivery_call_keys (session_id, call_key, message_id, fingerprint, wants_stop)
                     VALUES (?1, ?2, ?3, ?4, 0)",
                    params![req.session_id, req.call_key, id, req.fingerprint],
                )
                .map_err(|e| StoreError::Unavailable(e.to_string()))?;
                tx.commit()
                    .map_err(|e| StoreError::Unavailable(e.to_string()))?;
                return Ok(AdmitOutcome::Deduplicated { id: id as u64 });
            }
        }

        if req.progress_min_interval_ms > 0 {
            let min_ts = req.accepted_at_ms.saturating_sub(req.progress_min_interval_ms);
            let recent_id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM delivery_messages
                     WHERE session_id = ?1
                       AND task_id = ?2
                       AND input_segment_id = ?3
                       AND entry_kind = 'progress'
                       AND severity = ?4
                       AND body = ?5
                       AND accepted_at_ms >= ?6
                     ORDER BY id DESC LIMIT 1",
                    params![
                        req.session_id,
                        req.task_id,
                        req.input_segment_id,
                        severity_str,
                        req.body,
                        min_ts as i64
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| StoreError::Unavailable(e.to_string()))?;
            if let Some(id) = recent_id {
                tx.execute(
                    "INSERT INTO delivery_call_keys (session_id, call_key, message_id, fingerprint, wants_stop)
                     VALUES (?1, ?2, ?3, ?4, 0)",
                    params![req.session_id, req.call_key, id, req.fingerprint],
                )
                .map_err(|e| StoreError::Unavailable(e.to_string()))?;
                tx.commit()
                    .map_err(|e| StoreError::Unavailable(e.to_string()))?;
                return Ok(AdmitOutcome::Deduplicated { id: id as u64 });
            }
        }
    }

    // 3. Allocate monotonic per-session integer id.
    let next_id: i64 = tx
        .query_row(
            "SELECT next_id FROM delivery_sessions WHERE session_id = ?1",
            params![req.session_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| StoreError::Unavailable(e.to_string()))?
        .unwrap_or(1);

    tx.execute(
        "INSERT INTO delivery_sessions (session_id, next_id)
         VALUES (?1, ?2)
         ON CONFLICT(session_id) DO UPDATE SET next_id = excluded.next_id",
        params![req.session_id, next_id + 1],
    )
    .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    let artifact_kind_str = req.artifact_kind.map(|k| match k {
        ArtifactKind::Code => "code",
        ArtifactKind::Markdown => "markdown",
        ArtifactKind::Diff => "diff",
        ArtifactKind::Table => "table",
    });

    tx.execute(
        "INSERT INTO delivery_messages (
            session_id, id, task_id, input_segment_id, call_key, fingerprint,
            entry_kind, continue_work, severity, title, artifact_kind, language,
            body, visibility, protected, accepted_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            req.session_id,
            next_id,
            req.task_id,
            req.input_segment_id,
            req.call_key,
            req.fingerprint,
            req.entry_kind.as_str(),
            i64::from(req.continue_work),
            severity_str,
            req.title,
            artifact_kind_str,
            req.language,
            req.body,
            req.initial_visibility.as_str(),
            i64::from(req.protected),
            req.accepted_at_ms as i64,
        ],
    )
    .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    let wants_stop = req.entry_kind != StoredEntryKind::Artifact && !req.continue_work;
    tx.execute(
        "INSERT INTO delivery_call_keys (session_id, call_key, message_id, fingerprint, wants_stop)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            req.session_id,
            req.call_key,
            next_id,
            req.fingerprint,
            i64::from(wants_stop)
        ],
    )
    .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    tx.commit()
        .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    Ok(AdmitOutcome::Admitted {
        id: next_id as u64,
        wants_stop,
    })
}

fn handle_set_visibility(
    conn: &Connection,
    session_id: &str,
    id: u64,
    visibility: PersistedVisibility,
) -> Result<(), StoreError> {
    // Already-visible text never rolls back to held or history_only, and a
    // healthy completed `audio_only` item (already `history_only`) must NEVER
    // be promoted back to `visible` on a later mute or stop.
    let updated = match visibility {
        PersistedVisibility::Visible => conn.execute(
            "UPDATE delivery_messages SET visibility = 'visible'
             WHERE session_id = ?1 AND id = ?2 AND visibility IN ('held', 'audio_pending')",
            params![session_id, id as i64],
        ),
        PersistedVisibility::HistoryOnly => conn.execute(
            "UPDATE delivery_messages SET visibility = 'history_only'
             WHERE session_id = ?1 AND id = ?2 AND visibility IN ('held', 'audio_pending')",
            params![session_id, id as i64],
        ),
        PersistedVisibility::Held | PersistedVisibility::AudioPending => Ok(0),
    };
    updated.map_err(|e| StoreError::Unavailable(e.to_string()))?;
    Ok(())
}

fn handle_visible_window(
    conn: &Connection,
    session_id: &str,
    max_items: usize,
    max_bytes: usize,
) -> Result<UserMessageWindow, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, entry_kind, title, body
             FROM delivery_messages
             WHERE session_id = ?1 AND visibility = 'visible'
             ORDER BY id ASC",
        )
        .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    let rows = stmt
        .query_map(params![session_id], |row| {
            let id: i64 = row.get(0)?;
            let kind = StoredEntryKind::from_str(&row.get::<_, String>(1)?);
            let title: Option<String> = row.get(2)?;
            let body: String = row.get(3)?;
            let id_str = id.to_string();
            Ok(match kind {
                StoredEntryKind::Progress => UserMessageItem::Progress {
                    id: id_str,
                    text: body,
                },
                StoredEntryKind::Final => UserMessageItem::Final {
                    id: id_str,
                    text: body,
                },
                StoredEntryKind::Alert => UserMessageItem::Alert {
                    id: id_str,
                    text: body,
                },
                StoredEntryKind::Artifact => UserMessageItem::Artifact {
                    id: id_str,
                    title: title.unwrap_or_default(),
                },
            })
        })
        .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    let mut all = Vec::new();
    for row in rows {
        all.push(row.map_err(|e| StoreError::Unavailable(e.to_string()))?);
    }

    // Keep the most recent items fitting within max_items and max_bytes while
    // preserving ascending numeric id order.
    let mut kept = Vec::new();
    let mut total_bytes = 0usize;
    for item in all.into_iter().rev() {
        let item_bytes = item.projected_bytes();
        if kept.len() >= max_items {
            break;
        }
        if !kept.is_empty() && total_bytes.saturating_add(item_bytes) > max_bytes {
            break;
        }
        total_bytes = total_bytes.saturating_add(item_bytes);
        kept.push(item);
    }
    kept.reverse();
    Ok(UserMessageWindow { items: kept })
}

fn handle_get_artifact(
    conn: &Connection,
    session_id: &str,
    id: u64,
) -> Result<Option<ArtifactRecord>, StoreError> {
    conn.query_row(
        "SELECT title, artifact_kind, language, body, accepted_at_ms
         FROM delivery_messages
         WHERE session_id = ?1 AND id = ?2 AND entry_kind = 'artifact'",
        params![session_id, id as i64],
        |row| {
            let title: String = row.get::<_, Option<String>>(0)?.unwrap_or_default();
            let kind_str: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
            let kind = match kind_str.as_str() {
                "markdown" => ArtifactKind::Markdown,
                "diff" => ArtifactKind::Diff,
                "table" => ArtifactKind::Table,
                _ => ArtifactKind::Code,
            };
            Ok(ArtifactRecord {
                session_id: session_id.to_owned(),
                id: id.to_string(),
                title,
                kind,
                language: row.get(2)?,
                content: row.get(3)?,
                accepted_at_ms: row.get::<_, i64>(4)? as u64,
            })
        },
    )
    .optional()
    .map_err(|e| StoreError::Unavailable(e.to_string()))
}

fn handle_list_history(
    conn: &Connection,
    session_id: &str,
    before_id: Option<u64>,
    limit: usize,
) -> Result<Vec<StoredMessageRecord>, StoreError> {
    let limit = limit.clamp(1, 500) as i64;
    let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<StoredMessageRecord> {
        let id: i64 = row.get(0)?;
        let kind = StoredEntryKind::from_str(&row.get::<_, String>(1)?);
        let visibility = PersistedVisibility::from_str(&row.get::<_, String>(2)?);
        let protected: i64 = row.get(3)?;
        let title: Option<String> = row.get(4)?;
        let body: String = row.get(5)?;
        let accepted_at_ms: i64 = row.get(6)?;
        let text_preview = if kind == StoredEntryKind::Artifact {
            title.clone().unwrap_or_default()
        } else {
            body
        };
        Ok(StoredMessageRecord {
            session_id: session_id.to_owned(),
            id: id.to_string(),
            kind,
            visibility,
            protected: protected != 0,
            title,
            text_preview,
            accepted_at_ms: accepted_at_ms as u64,
        })
    };

    let mut out = Vec::new();
    if let Some(cursor) = before_id {
        let mut stmt = conn
            .prepare(
                "SELECT id, entry_kind, visibility, protected, title, body, accepted_at_ms
                 FROM delivery_messages
                 WHERE session_id = ?1 AND id < ?2
                 ORDER BY id DESC
                 LIMIT ?3",
            )
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id, cursor as i64, limit], map_row)
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        for row in rows {
            out.push(row.map_err(|e| StoreError::Unavailable(e.to_string()))?);
        }
    } else {
        let mut stmt = conn
            .prepare(
                "SELECT id, entry_kind, visibility, protected, title, body, accepted_at_ms
                 FROM delivery_messages
                 WHERE session_id = ?1
                 ORDER BY id DESC
                 LIMIT ?2",
            )
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id, limit], map_row)
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        for row in rows {
            out.push(row.map_err(|e| StoreError::Unavailable(e.to_string()))?);
        }
    }
    out.reverse();
    Ok(out)
}

fn handle_recover(
    conn: &mut Connection,
    max_items: usize,
    max_bytes: usize,
) -> Result<BTreeMap<String, UserMessageWindow>, StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    // Unshown / undelivered protected items (`final`, `alert`, `artifact`, including
    // crashed `audio_only` protected rows in `audio_pending`) promote once to `visible`
    // text silently without replaying audio. Healthy completed `audio_only` rows are
    // already `history_only` and are NOT re-popped.
    tx.execute(
        "UPDATE delivery_messages SET visibility = 'visible'
         WHERE protected = 1 AND visibility IN ('held', 'audio_pending')",
        [],
    )
    .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    // Unshown ordinary progress moves to history_only so it doesn't clutter recovery.
    tx.execute(
        "UPDATE delivery_messages SET visibility = 'history_only'
         WHERE protected = 0 AND visibility IN ('held', 'audio_pending')",
        [],
    )
    .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    let mut sessions = Vec::new();
    {
        let mut stmt = tx
            .prepare("SELECT session_id FROM delivery_sessions")
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        for r in rows {
            sessions.push(r.map_err(|e| StoreError::Unavailable(e.to_string()))?);
        }
    }

    tx.commit()
        .map_err(|e| StoreError::Unavailable(e.to_string()))?;

    let mut windows = BTreeMap::new();
    for sid in sessions {
        let win = handle_visible_window(conn, &sid, max_items, max_bytes)?;
        windows.insert(sid, win);
    }
    Ok(windows)
}

fn handle_delete_session(conn: &mut Connection, session_id: &str) -> Result<(), StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| StoreError::Unavailable(e.to_string()))?;
    tx.execute(
        "DELETE FROM delivery_call_keys WHERE session_id = ?1",
        params![session_id],
    )
    .map_err(|e| StoreError::Unavailable(e.to_string()))?;
    tx.execute(
        "DELETE FROM delivery_messages WHERE session_id = ?1",
        params![session_id],
    )
    .map_err(|e| StoreError::Unavailable(e.to_string()))?;
    tx.execute(
        "DELETE FROM delivery_sessions WHERE session_id = ?1",
        params![session_id],
    )
    .map_err(|e| StoreError::Unavailable(e.to_string()))?;
    tx.commit()
        .map_err(|e| StoreError::Unavailable(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_req(session: &str, call_key: &str, text: &str, kind: StoredEntryKind) -> AdmitRequest {
        let continue_work = kind == StoredEntryKind::Progress;
        let protected = kind != StoredEntryKind::Progress;
        let severity = if kind == StoredEntryKind::Alert {
            DeliverySeverity::Alert
        } else {
            DeliverySeverity::Normal
        };
        AdmitRequest {
            session_id: session.into(),
            task_id: "t1".into(),
            input_segment_id: "seg1".into(),
            call_key: call_key.into(),
            fingerprint: payload_fingerprint(&[text.as_bytes(), &[u8::from(continue_work)]]),
            entry_kind: kind,
            continue_work,
            severity,
            title: None,
            artifact_kind: None,
            language: None,
            body: text.into(),
            initial_visibility: PersistedVisibility::Held,
            protected,
            accepted_at_ms: 100,
            progress_dedupe_ms: 2_000,
            progress_min_interval_ms: 500,
        }
    }

    #[tokio::test]
    async fn sqlite_crash_recovery_promotes_protected_and_enforces_call_key_idempotency() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("delivery.sqlite3");

        {
            let store = DeliveryStore::open(&db_path).unwrap();
            // 1. Held progress + held final + artifact
            let r1 = store
                .admit(sample_req("s1", "k1", "step 1", StoredEntryKind::Progress))
                .await
                .unwrap();
            assert_eq!(r1, AdmitOutcome::Admitted { id: 1, wants_stop: false });

            // Replay same key + same args -> returns exact same id.
            let r1_dup = store
                .admit(sample_req("s1", "k1", "step 1", StoredEntryKind::Progress))
                .await
                .unwrap();
            assert_eq!(r1_dup, AdmitOutcome::Replay { id: 1, wants_stop: false });

            // Same key + different args -> IdConflict.
            let r1_conflict = store
                .admit(sample_req("s1", "k1", "different", StoredEntryKind::Progress))
                .await
                .unwrap_err();
            assert!(matches!(r1_conflict, StoreError::IdConflict));

            // Held final (simulates crash before first audio frame showed it)
            let r2 = store
                .admit(sample_req("s1", "k2", "final answer", StoredEntryKind::Final))
                .await
                .unwrap();
            assert_eq!(r2, AdmitOutcome::Admitted { id: 2, wants_stop: true });

            // Artifact (body stays local, only title enters visible window)
            let mut art = sample_req("s1", "k3", "fn main() {}", StoredEntryKind::Artifact);
            art.title = Some("patch.rs".into());
            art.artifact_kind = Some(ArtifactKind::Code);
            art.language = Some("rust".into());
            let r3 = store.admit(art).await.unwrap();
            assert_eq!(r3, AdmitOutcome::Admitted { id: 3, wants_stop: false });

            store.shutdown();
        }

        // Simulate daemon restart on same SQLite file.
        let reopened = DeliveryStore::open(&db_path).unwrap();
        let recovered = reopened.recover_after_restart(12, 16_384).await.unwrap();
        let win = recovered.get("s1").expect("session recovered");
        // Progress #1 demoted to history_only; Final #2 and Artifact #3 promoted to visible!
        assert_eq!(
            win.items,
            vec![
                UserMessageItem::Final {
                    id: "2".into(),
                    text: "final answer".into(),
                },
                UserMessageItem::Artifact {
                    id: "3".into(),
                    title: "patch.rs".into(),
                },
            ]
        );
        // Artifact body readable only via authorized local lookup.
        let body = reopened.get_artifact("s1".into(), 3).await.unwrap().unwrap();
        assert_eq!(body.content, "fn main() {}");
        assert_eq!(body.language.as_deref(), Some("rust"));
    }
}
