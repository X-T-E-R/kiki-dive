//! Read-only history replay handler migrated from
//! `ReplayHistory -> find_history_steps_at -> start_visual_replay`.
//!
//! The handler owns no input backend and accepts no desktop handle: replay can
//! only draw a recorded trace through [`ReplayOverlaySink`]. Continuing the
//! task afterwards is guarded by [`ContinuationGuard`], which rejects any
//! continuation that reuses the replayed frame.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::Notify;

use cua_contract::ExecutionReceipt;
use deskdive::control::SessionState;
use deskdive::models::brain::Usage;
use deskdive::overlay::Overlay;
use deskdive::telemetry::history::HistorySteps;
use deskdive::telemetry::{JsonlLedger, TelemetryEvent, TelemetrySink, UsageRecord};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use deskdive::telemetry::replay::{
    ContinuationGuard, FreshObservation, ReadOnlyReplayPlan, ReplayError, ReplayPendingState,
    ReplayTraceMetadata,
};

/// Stable schema version for persisted B1 task evidence records.
pub const B1_EVIDENCE_SCHEMA_VERSION: u32 = 1;

/// Coordinates a command uses to reach the single E1 execution service.
///
/// Local launch and attach share this decision. Neither path creates a second
/// writable desktop owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum E1ClientRoute {
    /// A resident E1 service answered the status probe; attach to it.
    AttachToResident,
    /// No resident service answered; start the daemon and attach to it.
    StartResidentThenAttach,
}

/// Decide how a client command reaches E1.
#[must_use]
pub fn route_to_e1_service(service_reachable: bool) -> E1ClientRoute {
    if service_reachable {
        E1ClientRoute::AttachToResident
    } else {
        E1ClientRoute::StartResidentThenAttach
    }
}

/// Request to replay one recorded session trace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayRequest {
    pub session_id: Uuid,
    #[serde(default)]
    pub timestamp_ms: Option<u64>,
    /// Frame the replay was observed from, when known.
    #[serde(default)]
    pub frame_id: Option<u64>,
    /// Override the delivered prefix derived from the recorded steps.
    #[serde(default)]
    pub delivered_prefix: Option<u32>,
    /// Override the pending state derived from the recorded steps.
    #[serde(default)]
    pub pending_state: Option<ReplayPendingState>,
}

impl ReplayRequest {
    #[must_use]
    pub fn new(session_id: Uuid) -> Self {
        Self {
            session_id,
            timestamp_ms: None,
            frame_id: None,
            delivered_prefix: None,
            pending_state: None,
        }
    }

    #[must_use]
    pub fn at_timestamp(mut self, timestamp_ms: Option<u64>) -> Self {
        self.timestamp_ms = timestamp_ms;
        self
    }

    #[must_use]
    pub fn from_frame(mut self, frame_id: Option<u64>) -> Self {
        self.frame_id = frame_id;
        self
    }
}

/// Drawing sink used by the read-only replay handler.
///
/// Implementations can only render a recorded trace. The absence of any input
/// or control method is what guarantees zero keyboard/mouse writes during
/// replay.
pub trait ReplayOverlaySink: Send + Sync {
    fn start_visual_replay(&self, steps: HistorySteps) -> BoxFuture<'_, Result<(), ReplayError>>;

    /// Wait until the active visual replay finishes its last step or is cancelled.
    fn wait_visual_replay(&self) -> BoxFuture<'_, Result<(), ReplayError>> {
        Box::pin(async { Ok(()) })
    }

    fn cancel_visual_replay(&self) {}
}

impl ReplayOverlaySink for Arc<dyn Overlay> {
    fn start_visual_replay(&self, steps: HistorySteps) -> BoxFuture<'_, Result<(), ReplayError>> {
        let overlay = Arc::clone(self);
        Box::pin(async move {
            Overlay::start_visual_replay(&*overlay, steps)
                .await
                .map_err(|error| ReplayError::OverlayUnavailable(error.to_string()))
        })
    }

    fn wait_visual_replay(&self) -> BoxFuture<'_, Result<(), ReplayError>> {
        let overlay = Arc::clone(self);
        Box::pin(async move {
            Overlay::wait_visual_replay(&*overlay)
                .await
                .map_err(|error| ReplayError::OverlayUnavailable(error.to_string()))
        })
    }

    fn cancel_visual_replay(&self) {
        Overlay::cancel_visual_replay(&**self);
    }
}

/// Cooperative cancellation signal for a running visual replay.
///
/// The signal only cancels the read-only drawing wait; it never grants input
/// authority and the produced guard still requires a fresh observation.
#[derive(Clone, Default)]
pub struct ReplayCancel {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl ReplayCancel {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Resolves once [`ReplayCancel::cancel`] has been called.
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// Result of a read-only replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReplayOutcome {
    pub plan: ReadOnlyReplayPlan,
    pub guard: ContinuationGuard,
    /// Always zero: replay has no input backend.
    pub input_writes: u32,
    /// True only when the visual replay reached its last frame without cancel.
    pub completed: bool,
    /// Wall-clock milliseconds spent waiting for the visual replay.
    pub elapsed_ms: u64,
}

/// Current wall-clock time in milliseconds since the Unix epoch.
#[must_use]
pub fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// Whether a session may start a read-only visual replay.
#[must_use]
pub fn replay_allowed_in(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Ready | SessionState::Listening | SessionState::Paused
    )
}

/// Replay recorded history read-only.
///
/// Mirrors the migrated daemon handler: busy sessions are rejected, missing
/// history returns [`ReplayError::HistoryNotFound`], and the overlay is only
/// asked to render the recorded steps.
pub async fn handle_replay_history(
    ledger: &JsonlLedger,
    overlay: &dyn ReplayOverlaySink,
    session_state: SessionState,
    request: ReplayRequest,
) -> Result<ReplayOutcome, ReplayError> {
    handle_replay_history_with_cancel(ledger, overlay, session_state, request, None).await
}

/// Same as [`handle_replay_history`], optionally stopping early on `cancel`.
///
/// The caller gets `completed == false` when cancellation ended the visual
/// wait before the final frame; the returned guard still requires a fresh
/// observation because replay never grants write authority.
pub async fn handle_replay_history_with_cancel(
    ledger: &JsonlLedger,
    overlay: &dyn ReplayOverlaySink,
    session_state: SessionState,
    request: ReplayRequest,
    cancel: Option<&ReplayCancel>,
) -> Result<ReplayOutcome, ReplayError> {
    if !replay_allowed_in(session_state) {
        return Err(ReplayError::SessionBusy {
            state: session_state,
        });
    }
    let plan = ReadOnlyReplayPlan::from_ledger(
        ledger,
        request.session_id,
        request.timestamp_ms,
        request.frame_id,
        request.delivered_prefix,
        request.pending_state,
    )?;
    let steps = plan.history_steps()?;
    overlay.start_visual_replay(steps).await?;
    let started = Instant::now();
    let mut completed = true;
    match cancel {
        None => overlay.wait_visual_replay().await?,
        Some(cancel) => {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    completed = false;
                    overlay.cancel_visual_replay();
                    // Release the backend replay waiter before returning.
                    overlay.wait_visual_replay().await?;
                }
                result = overlay.wait_visual_replay() => result?,
            }
        }
    }
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let plan = plan.finish_at(wall_clock_ms());
    let guard = plan.continuation_guard();
    Ok(ReplayOutcome {
        plan,
        guard,
        input_writes: 0,
        completed,
        elapsed_ms,
    })
}

/// File name of the persistent continuation guard inside the run directory.
pub const REPLAY_GUARD_FILE: &str = "replay-guard.json";

/// Persist the continuation guard so a later `run` must present a fresh
/// observation before acting on the replayed session.
pub fn save_replay_guard(dir: &Path, guard: &ContinuationGuard) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = dir.join(REPLAY_GUARD_FILE);
    let mut bytes = serde_json::to_vec_pretty(guard).map_err(io::Error::other)?;
    bytes.push(b'\n');
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing guard directory"))?;
    let temporary = parent.join(format!(".{REPLAY_GUARD_FILE}.tmp-{}", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        let mut file = options.open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temporary, &path)?;
    Ok(path)
}

/// Load a persisted continuation guard, if one is active.
///
/// Corrupt or schema-drifted guard files warn and degrade to `Ok(None)` instead
/// of permanently blocking normal task startup.
pub fn load_replay_guard(dir: &Path) -> io::Result<Option<ContinuationGuard>> {
    let path = dir.join(REPLAY_GUARD_FILE);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match serde_json::from_str::<ContinuationGuard>(&raw) {
        Ok(guard) => Ok(Some(guard)),
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "Ignoring unreadable or outdated replay continuation guard"
            );
            Ok(None)
        }
    }
}

/// Remove the persisted guard after a fresh observation authorized continuation.
pub fn clear_replay_guard(dir: &Path) -> io::Result<()> {
    let path = dir.join(REPLAY_GUARD_FILE);
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Model route captured for one B1 task run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct B1ModelRoute {
    pub role: String,
    pub provider: String,
    pub model: String,
}

/// Read-only replay evidence captured for one B1 task run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct B1ReplayEvent {
    pub session_id: Uuid,
    pub frame_id: Option<u64>,
    pub replay_source_frame_id: Option<u64>,
    pub delivered_prefix: u32,
    pub pending_state: ReplayPendingState,
    pub step_count: usize,
    pub requires_fresh_observation_to_continue: bool,
    pub write_authority_granted: bool,
    pub input_writes: u32,
}

/// Evidence record for one task: model route, cost, real action receipt (only
/// when E1 actually executed an action) and optional read-only replay evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct B1TaskEvidence {
    pub schema_version: u32,
    pub task_id: Uuid,
    pub session_id: Uuid,
    pub timestamp_ms: u64,
    pub model_route: B1ModelRoute,
    pub cost_micro_usd: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_receipt: Option<ExecutionReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<B1ReplayEvent>,
}

/// Inputs for recording one B1 task run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct B1TaskRun {
    pub task_id: Uuid,
    pub timestamp_ms: u64,
    pub model_route: B1ModelRoute,
    pub cost_micro_usd: u64,
    pub action_receipt: Option<ExecutionReceipt>,
    pub replay: ReplayRequest,
    /// Provider-reported token usage for this task.
    pub usage: Usage,
}

impl B1TaskRun {
    /// Build a run record whose replay coordinates come from one session.
    #[must_use]
    pub fn new(
        task_id: Uuid,
        timestamp_ms: u64,
        model_route: B1ModelRoute,
        cost_micro_usd: u64,
        action_receipt: impl Into<Option<ExecutionReceipt>>,
        session_id: Uuid,
    ) -> Self {
        Self {
            task_id,
            timestamp_ms,
            model_route,
            cost_micro_usd,
            action_receipt: action_receipt.into(),
            replay: ReplayRequest::new(session_id),
            usage: Usage::default(),
        }
    }

    /// Attach the provider-reported token usage for this run.
    #[must_use]
    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = usage;
        self
    }
}

fn day_for(timestamp_ms: u64) -> String {
    const DAY_MS: u64 = 86_400_000;
    let days = timestamp_ms / DAY_MS + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let ordinal = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * ordinal + 2) / 153;
    let day = ordinal - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn evidence_path(ledger: &JsonlLedger, timestamp_ms: u64) -> io::Result<PathBuf> {
    let day = day_for(timestamp_ms);
    if day.len() != 10 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid evidence date",
        ));
    }
    Ok(ledger
        .base_dir()
        .join(format!("b1-tasks-{day}.jsonl")))
}

static EVIDENCE_LOCK: Mutex<()> = Mutex::new(());

fn append_evidence_line(ledger: &JsonlLedger, evidence: &B1TaskEvidence) -> io::Result<()> {
    let path = evidence_path(ledger, evidence.timestamp_ms)?;
    let mut line = serde_json::to_vec(evidence)?;
    line.push(b'\n');
    let _guard = EVIDENCE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if path.is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid evidence file",
        ));
    }
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.create(true).read(true).append(true).open(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    // Isolate a partial last line without rewriting earlier bytes.
    if file.metadata()?.len() > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            line.insert(0, b'\n');
        }
    }
    file.write_all(&line)?;
    file.flush()
}

/// Record one B1 task run: perform the read-only replay, persist the evidence
/// row, and append the model cost to the usage ledger.
pub async fn record_b1_task_run(
    ledger: &JsonlLedger,
    overlay: &dyn ReplayOverlaySink,
    session_state: SessionState,
    run: B1TaskRun,
) -> Result<B1TaskEvidence, ReplayError> {
    let outcome =
        handle_replay_history(ledger, overlay, session_state, run.replay.clone()).await?;
    let metadata = outcome.plan.metadata();
    let evidence = B1TaskEvidence {
        schema_version: B1_EVIDENCE_SCHEMA_VERSION,
        task_id: run.task_id,
        session_id: metadata.session_id,
        timestamp_ms: run.timestamp_ms,
        model_route: run.model_route,
        cost_micro_usd: run.cost_micro_usd,
        action_receipt: run.action_receipt,
        replay: Some(B1ReplayEvent {
            session_id: metadata.session_id,
            frame_id: metadata.frame_id,
            replay_source_frame_id: outcome.guard.replay_source_frame_id(),
            delivered_prefix: metadata.delivered_prefix,
            pending_state: metadata.pending_state,
            step_count: metadata.step_count(),
            requires_fresh_observation_to_continue: outcome
                .plan
                .requires_fresh_observation_to_continue(),
            write_authority_granted: outcome.plan.write_authority_granted(),
            input_writes: outcome.input_writes,
        }),
    };
    append_evidence_line(ledger, &evidence).map_err(ReplayError::Evidence)?;
    record_usage(
        ledger,
        evidence.timestamp_ms,
        &evidence.model_route,
        evidence.cost_micro_usd,
        run.usage,
    )
    .map_err(ReplayError::Evidence)?;
    Ok(evidence)
}

/// Append the real model cost and token usage to the usage ledger.
pub fn record_usage(
    ledger: &JsonlLedger,
    timestamp_ms: u64,
    model_route: &B1ModelRoute,
    cost_micro_usd: u64,
    usage: Usage,
) -> io::Result<()> {
    let mut record = UsageRecord::from_brain_usage(
        timestamp_ms,
        model_route.role.clone(),
        model_route.provider.clone(),
        model_route.model.clone(),
        usage,
        0,
        0,
    );
    record.micro_usd = Some(cost_micro_usd);
    ledger.record(TelemetryEvent::Usage(record))
}

/// Persist one B1 evidence row immediately, independent of any visual replay.
pub fn append_b1_evidence(ledger: &JsonlLedger, evidence: &B1TaskEvidence) -> io::Result<()> {
    append_evidence_line(ledger, evidence)
}

/// Attach the read-only replay event to an already persisted task evidence row.
pub fn update_b1_evidence(ledger: &JsonlLedger, evidence: &B1TaskEvidence) -> io::Result<()> {
    let path = evidence_path(ledger, evidence.timestamp_ms)?;
    let mut line = serde_json::to_vec(evidence)?;
    line.push(b'\n');
    let _guard = EVIDENCE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let existing = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            drop(_guard);
            return append_evidence_line(ledger, evidence);
        }
        Err(error) => return Err(error),
    };
    let mut rebuilt = Vec::new();
    let mut replaced = false;
    for raw in existing.lines() {
        if raw.trim().is_empty() {
            continue;
        }
        let matches_task = serde_json::from_str::<B1TaskEvidence>(raw)
            .is_ok_and(|row| row.task_id == evidence.task_id);
        if matches_task {
            rebuilt.extend_from_slice(&line);
            replaced = true;
        } else {
            rebuilt.extend_from_slice(raw.as_bytes());
            rebuilt.push(b'\n');
        }
    }
    if !replaced {
        rebuilt.extend_from_slice(&line);
    }
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Missing evidence directory")
    })?;
    let temporary = parent.join(format!(".b1-tasks.tmp-{}", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        let mut file = options.open(&temporary)?;
        file.write_all(&rebuilt)?;
        file.sync_all()?;
    }
    fs::rename(&temporary, &path)
}

/// Read every persisted B1 evidence row back in file order.
pub fn read_b1_task_evidence(ledger: &JsonlLedger) -> io::Result<Vec<B1TaskEvidence>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(ledger.base_dir())? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(day) = name
            .strip_prefix("b1-tasks-")
            .and_then(|rest| rest.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if day.len() != 10 {
            continue;
        }
        let file_type = entry.file_type()?;
        if file_type.is_file() && !file_type.is_symlink() {
            paths.push((day.to_owned(), entry.path()));
        }
    }
    paths.sort_unstable();
    let mut rows = Vec::new();
    let mut skipped = 0usize;
    for (_, path) in paths {
        for line in fs::read_to_string(path)?.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<B1TaskEvidence>(line) {
                Ok(row) => rows.push(row),
                Err(_) => skipped += 1,
            }
        }
    }
    if skipped > 0 {
        tracing::warn!(kind = "b1-evidence", skipped, "Skipped invalid evidence records");
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replay_and_evidence_schemas_accept_unknown_future_fields() {
        let sid = Uuid::new_v4();
        let req_json = json!({
            "session_id": sid,
            "future_flag": true,
            "schema_hint": "v2"
        });
        let parsed_req: ReplayRequest =
            serde_json::from_value(req_json).expect("ReplayRequest ignores unknown fields");
        assert_eq!(parsed_req.session_id, sid);

        let ev_json = json!({
            "schema_version": 1,
            "task_id": Uuid::new_v4(),
            "session_id": sid,
            "timestamp_ms": 1_700_000_000_000u64,
            "model_route": {
                "role": "brain",
                "provider": "openai",
                "model": "gpt-test",
                "extra_route_field": 123
            },
            "cost_micro_usd": 42,
            "replay": {
                "session_id": sid,
                "frame_id": 7,
                "replay_source_frame_id": 7,
                "delivered_prefix": 1,
                "pending_state": "none",
                "step_count": 1,
                "requires_fresh_observation_to_continue": false,
                "write_authority_granted": false,
                "input_writes": 0,
                "extra_replay_field": "ok"
            },
            "future_metadata": { "note": "forward-compatible" }
        });
        let parsed_ev: B1TaskEvidence =
            serde_json::from_value(ev_json).expect("B1TaskEvidence ignores unknown fields");
        assert_eq!(parsed_ev.cost_micro_usd, 42);
    }

    #[test]
    fn load_replay_guard_ignores_corrupt_guard_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join(REPLAY_GUARD_FILE), "{not-valid-json").expect("write corrupt");
        assert_eq!(
            load_replay_guard(dir.path()).expect("corrupt guard should not brick startup"),
            None
        );
    }
}

