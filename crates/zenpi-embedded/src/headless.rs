//! Strict stdin/stdout JSONL mode.
//!
//! Only this module owns wire I/O.  The core remains synchronous and
//! testable, while composed agents can connect with a pipe and receive one
//! correlated response per input line.

use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::{self, BufRead, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    b3::{HandoffRecord, unix_ms_to_rfc3339},
    backend::ProviderEvent,
    core::{Agent, AgentError, AgentEvent, ProcessResult, TurnInputRequest},
    project_workspace::{ProjectContext, ProjectOwnerPool},
    protocol::{Command, StdioEvent, StdioRequest, StdioResponse, encode_line, parse_line},
    session::{ReconnectJournal, SessionStore, SessionSummary, unix_time_ms},
};

const MAX_REPLAY_EVENTS: usize = 4096;
/// Keep terminal response replay bounded even when a long-lived client uses a
/// unique request ID for every turn.  Event replay and terminal replay have
/// separate budgets because terminal lines can contain a complete answer.
const MAX_REPLAY_TERMINALS: usize = 256;
const MAX_REPLAY_TERMINAL_BYTES: usize = 16 * 1024 * 1024;
/// Steers can arrive faster than the active worker can be cancelled and
/// reissued.  Refuse excess intents instead of retaining an unbounded FIFO.
const MAX_PENDING_STEERS: usize = 128;
/// A provider can produce progress faster than a composed client can drain
/// stdout. Keep each request mailbox bounded and report loss explicitly
/// rather than allowing a long-lived process to grow without limit.
const MAX_ASYNC_PROVIDER_EVENTS: usize = 4096;
const MAX_ASYNC_AGENT_EVENTS: usize = 4096;
/// Per-request aggregate limits for events waiting behind a slow stdout
/// consumer. Counts alone are insufficient because one provider delta or
/// agent error can contain substantially more data than thousands of normal
/// lifecycle markers.
const MAX_ASYNC_PROVIDER_BYTES: usize = 1024 * 1024;
const MAX_ASYNC_AGENT_BYTES: usize = 1024 * 1024;
/// An explicit shutdown is a cancellation request and gets only a short grace
/// period before the runner is stopped. Plain stdin EOF is different: it is
/// the normal completion signal for one-shot pipelines, so admitted work must
/// drain instead of being relabelled as cancelled.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(250);
/// Explicit paths accepted by host-side inspection commands are workspace
/// relative. Keep the same byte bound as the protocol path field even when a
/// caller reaches these helpers directly.
const MAX_WORKSPACE_PATH_BYTES: usize = 4096;
/// A domain listing is a terminal response, not a file transfer. Keep it well
/// below the replay/cache budget so one `/blueprint show` can always be
/// replayed by request ID.
const MAX_DOMAIN_VIEW_BYTES: usize = 512 * 1024;
/// Keep slash-session recovery useful without turning one response into a
/// transcript dump.  The cursor in the response lets callers request the
/// following page with another `/resume <sequence>` command.
const MAX_SLASH_RESUME_RECORDS: usize = 128;
const MAX_SLASH_RESUME_BYTES: usize = 128 * 1024;
const MAX_SLASH_RESUME_EVENT_BYTES: usize = 8 * 1024;
/// A GC response is an audit receipt, not a directory listing. Keep the
/// serialized owner result comfortably below the replay-cache line budget.
const MAX_SESSION_GC_RECEIPT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
struct TerminalRecord {
    fingerprint: String,
    line: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestIdAdmission {
    New,
    Replay,
    InFlightSame,
    Conflict,
    UnknownOutcome,
    ReplayExpired,
    LedgerFull,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ReconnectEntry {
    Owner {
        epoch: u64,
    },
    Reserved {
        id: String,
        fingerprint: String,
    },
    Released {
        id: String,
    },
    Terminal {
        id: String,
        fingerprint: String,
        line: String,
    },
    Event {
        sequence: u64,
        line: String,
    },
    Acknowledged {
        next_sequence: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReplayReport {
    first_available: Option<u64>,
    last_available: Option<u64>,
    replayed: usize,
    gap: bool,
}

#[derive(Default)]
struct ReplayState {
    emission_project: Option<ProjectContext>,
    request_projects: HashMap<String, ProjectContext>,
    events: std::collections::VecDeque<(u64, String)>,
    terminals: HashMap<String, TerminalRecord>,
    terminal_order: VecDeque<String>,
    terminal_bytes: usize,
    event_bytes: usize,
    /// Fingerprints reserved by admitted requests that have not reached a
    /// terminal response yet. Keeping this separate from `terminals` makes
    /// in-flight retries deterministic and side-effect free.
    in_flight: HashMap<String, String>,
    /// The first sequence no longer retained after FIFO eviction.
    replay_floor: Option<u64>,
    journal: Option<ReconnectJournal>,
    completed: HashMap<String, String>,
    /// FIFO of `completed` ids so the ledger stays bounded (ZE-303).
    completed_order: VecDeque<String>,
    /// WAL size right after the last compaction; the next one waits until the
    /// file doubles so live state near the threshold cannot rewrite per append.
    compacted_bytes: u64,
    unknown: HashMap<String, String>,
    owner_epoch: u64,
    next_sequence: u64,
    acknowledged: u64,
}

/// WAL size that triggers an online rewrite (ZE-303). `ZENPI_WAL_COMPACT_BYTES`
/// overrides it (read once), mainly so tests can exercise compaction.
fn wal_compact_threshold() -> u64 {
    static THRESHOLD: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("ZENPI_WAL_COMPACT_BYTES")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .filter(|bytes| *bytes >= 4096)
            .unwrap_or(32 * 1024 * 1024)
    })
}

/// Default bound on how long a host keeps draining admitted work after stdin
/// reaches EOF. One-shot pipelines (`printf … | zenpi --mode headless`) wait
/// for their turn; a wedged provider can no longer hold the process forever.
pub const DEFAULT_EOF_DRAIN: Duration = Duration::from_secs(600);
/// Environment override for [`DEFAULT_EOF_DRAIN`], in whole seconds.
pub const EOF_DRAIN_ENV: &str = "ZENPI_HEADLESS_EOF_DRAIN_SECS";
/// Bound on waiting for close hooks of an owner still held by a detached job.
const CLOSE_HOOK_DEADLINE: Duration = Duration::from_secs(10);

/// Lifecycle knobs of the asynchronous headless host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadlessOptions {
    /// After stdin EOF, admitted requests may finish for this long before the
    /// runtime is shut down (which cancels them with a terminal response).
    pub eof_drain: Duration,
}

impl Default for HeadlessOptions {
    fn default() -> Self {
        Self {
            eof_drain: DEFAULT_EOF_DRAIN,
        }
    }
}

impl HeadlessOptions {
    /// Defaults overridden by `ZENPI_HEADLESS_EOF_DRAIN_SECS` when it holds a
    /// whole number of seconds.
    pub fn from_env() -> Result<Self, String> {
        let mut options = Self::default();
        if let Some(raw) = std::env::var_os(EOF_DRAIN_ENV) {
            let seconds = raw
                .to_str()
                .and_then(|value| value.trim().parse::<u64>().ok())
                .ok_or_else(|| format!("{EOF_DRAIN_ENV} must be a whole number of seconds"))?;
            options.eof_drain = Duration::from_secs(seconds);
        }
        Ok(options)
    }
}

/// Set by the SIGTERM handler; the async host loop treats it as `shutdown`.
static TERMINATION_REQUESTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn termination_requested() -> bool {
    TERMINATION_REQUESTED.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(unix)]
extern "C" fn request_termination(_signal: libc::c_int) {
    // Only an atomic store: async-signal-safe.
    TERMINATION_REQUESTED.store(true, std::sync::atomic::Ordering::Release);
}

/// Make SIGTERM behave like a `shutdown` request for the process-wide headless
/// host: admitted work gets its terminal response, the transport WAL is
/// closed cleanly and the process exits 0. The handler is one-shot
/// (`SA_RESETHAND`), so a second SIGTERM still terminates immediately.
#[cfg(unix)]
pub fn install_termination_handler() -> io::Result<()> {
    let handler: extern "C" fn(libc::c_int) = request_termination;
    // SAFETY: an all-zero `sigaction` is a valid starting value; the mask is
    // then initialised by `sigemptyset`, and the installed handler only
    // performs an atomic store, which is async-signal-safe.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Signals are a Unix lifecycle; other platforms keep their default action.
#[cfg(not(unix))]
pub fn install_termination_handler() -> io::Result<()> {
    Ok(())
}

/// Open the transport WAL, retrying the transient `EWOULDBLOCK` that a forked
/// child can leave behind when it briefly inherits the owning descriptor
/// across `exec`. A genuine second owner still fails after the bounded budget.
fn open_reconnect_journal(
    session: &SessionStore,
) -> Result<(ReconnectJournal, Vec<serde_json::Value>), HeadlessError> {
    const MAX_ATTEMPTS: usize = 64;
    let mut delay = Duration::from_millis(1);
    for attempt in 0..MAX_ATTEMPTS {
        match ReconnectJournal::open(session) {
            Ok(opened) => return Ok(opened),
            Err(crate::session::SessionError::Locked) if attempt + 1 < MAX_ATTEMPTS => {
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(8));
            }
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("bounded retry loop always returns on its final attempt")
}

impl ReplayState {
    fn project_response(&self, mut response: StdioResponse) -> StdioResponse {
        if response.schema_version == 2 {
            response.project = response
                .id
                .as_ref()
                .and_then(|id| self.request_projects.get(id).cloned())
                .or_else(|| self.emission_project.clone());
        }
        response
    }
    fn open(session: &SessionStore) -> Result<Self, HeadlessError> {
        let mut state = Self::open_unseeded(session)?;
        for event in session
            .events()
            .iter()
            .filter(|event| event["type"] == "session_new_transition")
        {
            let Some(id) = event["request_id"].as_str() else {
                continue;
            };
            let Some(fingerprint) = event["fingerprint"].as_str() else {
                continue;
            };
            if state.completed.contains_key(id) {
                continue;
            }
            let version = event["version"].as_u64().unwrap_or(1) as u16;
            let mut response =
                StdioResponse::success(Some(id.to_owned()), "new", Some(event["data"].clone()))
                    .for_version(version);
            if version == 2 {
                response.project = Some(serde_json::from_value(event["project"].clone())?);
            }
            state.unknown.remove(id);
            state
                .in_flight
                .insert(id.to_owned(), fingerprint.to_owned());
            state.remember_terminal(id.to_owned(), encode_line(&response)?)?;
        }
        Ok(state)
    }

    fn open_unseeded(session: &SessionStore) -> Result<Self, HeadlessError> {
        let (journal, entries) = open_reconnect_journal(session)?;
        let mut state = Self::default();
        for entry in entries {
            match serde_json::from_value::<ReconnectEntry>(entry)? {
                ReconnectEntry::Owner { epoch } => state.owner_epoch = epoch,
                ReconnectEntry::Reserved { id, fingerprint } => {
                    state.in_flight.insert(id, fingerprint);
                }
                ReconnectEntry::Released { id } => {
                    state.in_flight.remove(&id);
                }
                ReconnectEntry::Terminal {
                    id,
                    fingerprint,
                    line,
                } => {
                    state.in_flight.insert(id.clone(), fingerprint);
                    state.cache_terminal(id, line);
                }
                ReconnectEntry::Event { sequence, line } => state.cache_event(sequence, line),
                ReconnectEntry::Acknowledged { next_sequence } => {
                    state.acknowledged = next_sequence
                }
            };
        }
        state.unknown = std::mem::take(&mut state.in_flight);
        state.owner_epoch = state
            .owner_epoch
            .checked_add(1)
            .ok_or_else(|| io::Error::other("reconnect owner epoch exhausted"))?;
        state.journal = Some(journal);
        state.persist(ReconnectEntry::Owner {
            epoch: state.owner_epoch,
        })?;
        state.compact_if_large()?;
        Ok(state)
    }

    fn persist(&mut self, entry: ReconnectEntry) -> Result<(), HeadlessError> {
        if let Some(journal) = &mut self.journal {
            journal.append(serde_json::to_value(entry)?)?;
        }
        self.compact_if_large()
    }

    /// Replayable stream events are written without fsync (redis AOF style):
    /// the next durable commit flushes them, so a crash can only lose events
    /// after the last reservation/terminal/ack, never an accepted outcome.
    fn persist_buffered(&mut self, entry: ReconnectEntry) -> Result<(), HeadlessError> {
        if let Some(journal) = &mut self.journal {
            journal.append_buffered(serde_json::to_value(entry)?)?;
        }
        self.compact_if_large()
    }

    /// ZE-303: rewrite the WAL from the retained in-memory state once it
    /// grows past the threshold, so a long-lived host never hits the cap.
    fn compact_if_large(&mut self) -> Result<(), HeadlessError> {
        if self.journal.as_ref().is_none_or(|journal| {
            journal.bytes() <= wal_compact_threshold().max(self.compacted_bytes.saturating_mul(2))
        }) {
            return Ok(());
        }
        let mut entries = vec![serde_json::to_value(ReconnectEntry::Owner {
            epoch: self.owner_epoch,
        })?];
        for id in &self.terminal_order {
            if let Some(record) = self.terminals.get(id) {
                entries.push(serde_json::to_value(ReconnectEntry::Terminal {
                    id: id.clone(),
                    fingerprint: record.fingerprint.clone(),
                    line: record.line.clone(),
                })?);
            }
        }
        for (id, fingerprint) in self.in_flight.iter().chain(self.unknown.iter()) {
            entries.push(serde_json::to_value(ReconnectEntry::Reserved {
                id: id.clone(),
                fingerprint: fingerprint.clone(),
            })?);
        }
        for (sequence, line) in &self.events {
            entries.push(serde_json::to_value(ReconnectEntry::Event {
                sequence: *sequence,
                line: line.clone(),
            })?);
        }
        entries.push(serde_json::to_value(ReconnectEntry::Acknowledged {
            next_sequence: self.acknowledged,
        })?);
        if let Some(journal) = &mut self.journal {
            journal.rewrite(entries)?;
            self.compacted_bytes = journal.bytes();
        }
        Ok(())
    }

    /// Release the file lock for a clean transport owner. The WAL remains
    /// durable so a later reconnect can replay terminal events.
    fn close(&mut self) -> Result<(), HeadlessError> {
        let Some(journal) = self.journal.take() else {
            return Ok(());
        };
        drop(journal);
        Ok(())
    }

    fn remember_event(&mut self, sequence: u64, line: String) -> Result<(), HeadlessError> {
        self.persist_buffered(ReconnectEntry::Event {
            sequence,
            line: line.clone(),
        })?;
        self.cache_event(sequence, line);
        Ok(())
    }

    fn cache_event(&mut self, sequence: u64, line: String) {
        const MAX_REPLAY_BYTES: usize = 16 * 1024 * 1024;
        if self.replay_floor.is_some_and(|floor| sequence < floor) {
            return;
        }
        self.next_sequence = self.next_sequence.max(sequence.saturating_add(1));
        if self.events.back().is_none_or(|(last, _)| sequence > *last) {
            self.event_bytes = self.event_bytes.saturating_add(line.len());
            self.events.push_back((sequence, line));
        } else if let Err(index) = self
            .events
            .binary_search_by_key(&sequence, |(existing, _)| *existing)
        {
            self.event_bytes = self.event_bytes.saturating_add(line.len());
            self.events.insert(index, (sequence, line));
        } else {
            return;
        }
        while self.events.len() > MAX_REPLAY_EVENTS || self.event_bytes > MAX_REPLAY_BYTES {
            if let Some((evicted_sequence, evicted)) = self.events.pop_front() {
                self.event_bytes = self.event_bytes.saturating_sub(evicted.len());
                let floor = evicted_sequence.saturating_add(1);
                self.replay_floor = Some(
                    self.replay_floor
                        .map_or(floor, |current| current.max(floor)),
                );
            } else {
                break;
            };
        }
    }

    fn replay_from<W: Write>(
        &self,
        from_sequence: u64,
        output: &mut W,
    ) -> io::Result<ReplayReport> {
        let first_available = self.events.front().map(|(sequence, _)| *sequence);
        let last_available = self.events.back().map(|(sequence, _)| *sequence);
        let mut gap = self.replay_floor.is_some_and(|floor| from_sequence < floor)
            || from_sequence > self.next_sequence;
        let mut replayed = 0;
        let mut expected = from_sequence;
        for (sequence, line) in self
            .events
            .iter()
            .filter(|(sequence, _)| *sequence >= from_sequence)
        {
            gap |= *sequence != expected;
            expected = sequence.saturating_add(1);
            output.write_all(line.as_bytes())?;
            replayed += 1;
        }
        gap |= expected < self.next_sequence;
        output.flush()?;
        Ok(ReplayReport {
            first_available,
            last_available,
            replayed,
            gap,
        })
    }

    fn admit(
        &mut self,
        request_id: Option<&str>,
        fingerprint: &str,
    ) -> Result<RequestIdAdmission, HeadlessError> {
        let Some(request_id) = request_id else {
            return Ok(RequestIdAdmission::New);
        };
        if let Some(record) = self.terminals.get(request_id) {
            return Ok(if record.fingerprint == fingerprint {
                RequestIdAdmission::Replay
            } else {
                RequestIdAdmission::Conflict
            });
        }
        if let Some(existing) = self.unknown.get(request_id) {
            return Ok(if existing == fingerprint {
                RequestIdAdmission::UnknownOutcome
            } else {
                RequestIdAdmission::Conflict
            });
        }
        if let Some(existing) = self.completed.get(request_id) {
            return Ok(if existing == fingerprint {
                RequestIdAdmission::ReplayExpired
            } else {
                RequestIdAdmission::Conflict
            });
        }
        if let Some(existing) = self.in_flight.get(request_id) {
            // A request that is still running has no terminal record to
            // compare against.  Treat every reuse as an in-flight duplicate
            // and keep the original reservation intact; once it completes,
            // the terminal fingerprint enforces payload conflict semantics.
            let _payload_matches = existing == fingerprint;
            return Ok(RequestIdAdmission::InFlightSame);
        }
        // Only unresolved requests bound admission; `completed` is pruned FIFO.
        if self.unknown.len() + self.in_flight.len() >= 16_384 {
            return Ok(RequestIdAdmission::LedgerFull);
        }
        self.persist(ReconnectEntry::Reserved {
            id: request_id.into(),
            fingerprint: fingerprint.into(),
        })?;
        self.in_flight
            .insert(request_id.to_owned(), fingerprint.to_owned());
        Ok(RequestIdAdmission::New)
    }

    fn cached_line(&self, request_id: &str) -> Option<&str> {
        self.terminals
            .get(request_id)
            .map(|record| record.line.as_str())
    }

    fn release(&mut self, request_id: Option<&str>) -> Result<(), HeadlessError> {
        if let Some(request_id) = request_id {
            self.persist(ReconnectEntry::Released {
                id: request_id.into(),
            })?;
            self.in_flight.remove(request_id);
            self.request_projects.remove(request_id);
        }
        Ok(())
    }

    /// Isolate replay and request-ID state when a host switches to a
    /// different session journal. Sequence numbers remain process-global so
    /// reconnecting clients can still detect that the old prefix is gone.
    /// Every admitted request stays reserved until its terminal response is
    /// cached. A different project can still have queued work when `/new`
    /// commits; dropping its reservation would let a retry overwrite both
    /// the original fingerprint and the project attached to its response.
    fn reset_for_session(
        &mut self,
        session: &SessionStore,
        request_id: Option<&str>,
        sequence_floor: u64,
    ) -> Result<(), HeadlessError> {
        if self.journal.as_ref().is_some_and(|journal| {
            fs::canonicalize(session.path()).ok().as_ref() == Some(&journal.session_path)
        }) {
            return Ok(());
        }
        let mut pending: Vec<_> = self.in_flight.iter().collect();
        // Reserve the transition itself first, then use a stable order for
        // the remaining bounded transport ledger.
        pending.sort_by_key(|(id, _)| (Some(id.as_str()) != request_id, id.as_str()));
        let mut next = Self::open_unseeded(session)?;
        for (id, fingerprint) in pending {
            match next.admit(Some(id), fingerprint)? {
                RequestIdAdmission::New => {}
                _ => {
                    return Err(io::Error::other(
                        "session switch request ID conflicts with target journal",
                    )
                    .into());
                }
            }
            if let Some(project) = self.request_projects.get(id) {
                next.request_projects.insert(id.clone(), project.clone());
            }
        }
        while let Some((seq, _)) = next.events.front() {
            if *seq >= sequence_floor {
                break;
            }
            if let Some((_, evicted)) = next.events.pop_front() {
                next.event_bytes = next.event_bytes.saturating_sub(evicted.len());
            }
        }
        next.replay_floor = Some(next.replay_floor.unwrap_or(0).max(sequence_floor));
        next.next_sequence = next.next_sequence.max(sequence_floor);
        next.emission_project = self.emission_project.clone();
        *self = next;
        Ok(())
    }

    fn remember_terminal(&mut self, request_id: String, line: String) -> Result<(), HeadlessError> {
        let fingerprint = self
            .in_flight
            .get(&request_id)
            .cloned()
            .or_else(|| self.completed.get(&request_id).cloned())
            .unwrap_or_default();
        self.persist(ReconnectEntry::Terminal {
            id: request_id.clone(),
            fingerprint,
            line: line.clone(),
        })?;
        self.cache_terminal(request_id, line);
        Ok(())
    }

    fn cache_terminal(&mut self, request_id: String, line: String) {
        // A retry of an existing ID replaces its cached line and refreshes
        // its position.  Keeping an explicit FIFO avoids relying on the
        // intentionally unordered `HashMap` iteration order when evicting.
        let fingerprint = self
            .in_flight
            .remove(&request_id)
            .or_else(|| {
                self.terminals
                    .get(&request_id)
                    .map(|record| record.fingerprint.clone())
            })
            .unwrap_or_default();
        if let Some(previous) = self.terminals.remove(&request_id) {
            self.terminal_bytes = self.terminal_bytes.saturating_sub(previous.line.len());
            self.terminal_order.retain(|id| id != &request_id);
        }
        self.terminal_bytes = self.terminal_bytes.saturating_add(line.len());
        if self
            .completed
            .insert(request_id.clone(), fingerprint.clone())
            .is_none()
        {
            self.completed_order.push_back(request_id.clone());
            const MAX_COMPLETED_IDS: usize = 16_384;
            while self.completed_order.len() > MAX_COMPLETED_IDS {
                if let Some(oldest) = self.completed_order.pop_front()
                    && !self.terminals.contains_key(&oldest)
                {
                    self.completed.remove(&oldest);
                }
            }
        }
        self.terminals
            .insert(request_id.clone(), TerminalRecord { fingerprint, line });
        self.terminal_order.push_back(request_id);
        while self.terminal_order.len() > MAX_REPLAY_TERMINALS
            || self.terminal_bytes > MAX_REPLAY_TERMINAL_BYTES
        {
            let Some(evicted) = self.terminal_order.pop_front() else {
                break;
            };
            if let Some(record) = self.terminals.remove(&evicted) {
                self.terminal_bytes = self.terminal_bytes.saturating_sub(record.line.len());
            }
        }
    }
}

/// Hash the normalized wire request, excluding the correlation ID itself.
/// IDs are map keys; payload changes under a reused ID must never be treated
/// as an idempotent retry. Alias spellings are normalized because they have
/// identical dispatch semantics.
fn request_fingerprint(request: &StdioRequest) -> Result<String, HeadlessError> {
    let mut normalized = request.clone();
    normalized.id = None;
    if normalized.kind == "slash" {
        normalized.kind = "command".to_owned();
    }
    if normalized.text.is_none() {
        normalized.text = normalized.message.clone();
    }
    normalized.message = None;
    if is_runtime_intent_request(request) {
        // Runtime intent identity predates the transport WAL and is shared by
        // the two supported wire projections and command/slash aliases.
        normalized.schema_version = crate::protocol::LEGACY_PROTOCOL_VERSION;
    }
    let bytes = serde_json::to_vec(&normalized)?;
    let mut digest = Sha256::new();
    digest.update(b"zenpi-headless-request-v1\0");
    digest.update(bytes);
    Ok(format!("{:x}", digest.finalize()))
}

fn is_runtime_intent_request(request: &StdioRequest) -> bool {
    matches!(request.clone().into_command(), Ok(Command::Slash { input })
        if crate::slash::is_historical_runtime_intent(&input))
}

fn replay_terminal_line(line: &str, version: u16) -> Result<String, HeadlessError> {
    let mut response: serde_json::Value = serde_json::from_str(line)?;
    if response["data"]["route"] != "runtime_intent" {
        return Ok(line.to_owned());
    }
    response["schema_version"] = json!(version);
    if response["data"].get("idempotent_replay").is_some() {
        response["data"]["idempotent_replay"] = json!(true);
        response["data"]["created"] = json!(false);
    }
    Ok(serde_json::to_string(&response)? + "\n")
}

#[derive(Debug, Error)]
pub enum HeadlessError {
    #[error("headless I/O: {0}")]
    Io(#[from] io::Error),
    #[error("headless encoding: {0}")]
    Encoding(#[from] serde_json::Error),
    #[error("headless agent: {0}")]
    Agent(#[from] AgentError),
    #[error("headless persistence: {0}")]
    Session(#[from] crate::session::SessionError),
    #[error("headless view model: {0}")]
    View(#[from] crate::view_model::ViewModelError),
}

/// Result of consuming one LF-delimited frame. The frame bytes themselves are
/// retained in the caller-provided buffer so the loop can reuse its capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    Eof,
    Data,
    TooLong,
}

/// Consume exactly one frame without allocating in proportion to an
/// overlong line. A final unterminated frame at EOF is valid JSONL input and
/// is returned as `Data`; an empty input at EOF returns `Eof`.
fn read_frame<R: BufRead>(input: &mut R, frame: &mut Vec<u8>) -> io::Result<Frame> {
    frame.clear();
    let mut saw_bytes = false;
    let mut too_long = false;
    let limit = crate::protocol::MAX_LINE_BYTES;

    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            if !saw_bytes {
                return Ok(Frame::Eof);
            }
            return Ok(if too_long {
                Frame::TooLong
            } else {
                Frame::Data
            });
        }
        saw_bytes = true;

        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let payload_len = newline.unwrap_or(chunk.len());
        if !too_long {
            // Retain one byte beyond the limit so the boundary check is
            // exact, then discard the rest while consuming the frame.
            let remaining = limit.saturating_add(1).saturating_sub(frame.len());
            let copy_len = payload_len.min(remaining);
            frame.extend_from_slice(&chunk[..copy_len]);
            if frame.len() > limit {
                too_long = true;
                frame.clear();
            }
        }

        let consumed = newline.map_or(chunk.len(), |index| index + 1);
        input.consume(consumed);
        if newline.is_some() {
            return Ok(if too_long {
                Frame::TooLong
            } else {
                Frame::Data
            });
        }
    }
}

/// Report a startup failure that happens before the host loop exists (for
/// example `session_locked`) as one protocol error frame on stdout.
pub fn write_startup_error(code: &str, message: &str) {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    let response = StdioResponse::error_with_code(None, "stdio", code, message)
        .for_version(crate::protocol::PROTOCOL_VERSION);
    if let Err(error) = write_response(&mut output, response) {
        eprintln!("zenpi: could not report {code} on stdout: {error}");
    }
}

/// Owned stdio entry point used by the binary. Input is read on a dedicated
/// thread while provider/tool work runs through the bounded runtime, so a
/// slow provider cannot stop headless clients from sending status or follow-up
/// commands.
pub fn run_stdio_owned(agent: Agent) -> Result<(), HeadlessError> {
    run_stdio_owned_with(agent, HeadlessOptions::default())
}

/// [`run_stdio_owned`] with explicit lifecycle options.
pub fn run_stdio_owned_with(agent: Agent, options: HeadlessOptions) -> Result<(), HeadlessError> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    run_async_stdio(agent, stdin, stdout, options)
}

/// Asynchronous transport over caller-owned streams. This is public so PTY
/// and reconnect tests can exercise the production scheduler without taking
/// process-global stdin/stdout.
pub fn run_async_streams<R: io::Read + Send + 'static, W: Write>(
    agent: Agent,
    input: R,
    output: W,
) -> Result<(), HeadlessError> {
    run_async_stdio(agent, input, output, HeadlessOptions::default())
}

/// [`run_async_streams`] with explicit lifecycle options.
pub fn run_async_streams_with<R: io::Read + Send + 'static, W: Write>(
    agent: Agent,
    input: R,
    output: W,
    options: HeadlessOptions,
) -> Result<(), HeadlessError> {
    run_async_stdio(agent, input, output, options)
}

struct AsyncWork {
    project: ProjectContext,
    id: Option<String>,
    command: &'static str,
    version: u16,
    events: Arc<Mutex<AsyncEventBuffer>>,
    turn_id: Arc<Mutex<Option<String>>>,
}

/// Runtime result shared by normal provider turns and explicit local shell
/// operations. Shell output is kept as JSON so the headless wire can expose
/// the complete supervised outcome without manufacturing a provider turn.
enum AsyncProcessResult {
    NewSession(crate::project_workspace::NewSessionCommit),
    Turn(ProcessResult),
    UserShell(serde_json::Value),
    ResourceControl(serde_json::Value),
}

/// Events produced by one background request are kept with that request.
/// The runtime may start a queued replacement before the host has consumed
/// the previous `Completed` event; storing only a global `Agent` event vector
/// would then correlate the replacement's lifecycle to the wrong request.
struct BufferedEvent<T> {
    event: T,
    serialized_bytes: usize,
    /// Position in the request's single production order. Provider deltas
    /// and agent/tool lifecycle events keep separate byte budgets, but are
    /// merged by this value so the wire shows them in causal order.
    order: u64,
}

/// One entry of a request mailbox, in the order the worker produced it.
enum MailboxEvent {
    Provider(ProviderEvent),
    Agent(AgentEvent),
}

/// Everything detached from a request mailbox by one drain.
struct MailboxDrain {
    events: Vec<MailboxEvent>,
    provider_dropped: DroppedEvents,
    agent_dropped: DroppedEvents,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DroppedEvents {
    count: u64,
    bytes: u64,
}

impl DroppedEvents {
    fn record(&mut self, bytes: usize) {
        self.count = self.count.saturating_add(1);
        self.bytes = self
            .bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    }

    fn is_empty(self) -> bool {
        self.count == 0
    }
}

/// ZE-300: the async host sleeps until a producer bumps this generation
/// (stdin line, runtime event, provider/agent event, approval, input reply)
/// instead of waking every 10 ms. Shared by every host in the process;
/// a wake meant for another host is only a spurious, harmless loop turn.
struct HostWake {
    generation: Mutex<u64>,
    changed: Condvar,
}

static HOST_WAKE: HostWake = HostWake {
    generation: Mutex::new(0),
    changed: Condvar::new(),
};

/// Longest idle sleep: the owner heartbeat and signal checks still run.
const HOST_IDLE_WAIT: Duration = Duration::from_secs(1);

fn wake_host() {
    let mut generation = HOST_WAKE
        .generation
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *generation = generation.wrapping_add(1);
    HOST_WAKE.changed.notify_all();
}

fn host_generation() -> u64 {
    *HOST_WAKE
        .generation
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// Sleep until the generation moves past `seen` or `timeout` elapses.
fn wait_host(seen: u64, timeout: Duration) {
    let generation = HOST_WAKE
        .generation
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _ = HOST_WAKE
        .changed
        .wait_timeout_while(generation, timeout, |current| *current == seen);
}

/// Take the next reader message, sleeping on the host wake when idle.
fn next_reader_message(
    line_rx: &mpsc::Receiver<ReaderMessage>,
    seen: u64,
) -> Result<ReaderMessage, mpsc::RecvTimeoutError> {
    match line_rx.try_recv() {
        Ok(message) => return Ok(message),
        Err(mpsc::TryRecvError::Disconnected) => return Err(mpsc::RecvTimeoutError::Disconnected),
        Err(mpsc::TryRecvError::Empty) => {}
    }
    wait_host(seen, HOST_IDLE_WAIT);
    line_rx.try_recv().map_err(|error| match error {
        mpsc::TryRecvError::Empty => mpsc::RecvTimeoutError::Timeout,
        mpsc::TryRecvError::Disconnected => mpsc::RecvTimeoutError::Disconnected,
    })
}

#[derive(Default)]
struct AsyncEventBuffer {
    provider: Vec<BufferedEvent<ProviderEvent>>,
    agent: Vec<BufferedEvent<AgentEvent>>,
    provider_bytes: usize,
    agent_bytes: usize,
    provider_dropped: DroppedEvents,
    agent_dropped: DroppedEvents,
    next_order: u64,
}

const EVENT_MAILBOX_POISONED: &str = "headless event mailbox mutex poisoned";

fn event_mailbox_headless_error() -> HeadlessError {
    HeadlessError::Io(io::Error::other(EVENT_MAILBOX_POISONED))
}

fn event_mailbox_agent_error() -> AgentError {
    AgentError::InvalidTurn(EVENT_MAILBOX_POISONED.into())
}

fn event_mailbox_backend_error() -> crate::backend::BackendError {
    crate::backend::BackendError::Transport(EVENT_MAILBOX_POISONED.into())
}

fn serialized_event_len<T: serde::Serialize>(event: &T) -> usize {
    #[derive(Default)]
    struct ByteCounter(usize);

    impl Write for ByteCounter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut counter = ByteCounter::default();
    // These two event enums and every nested value use derived serializers
    // that cannot fail with the counting writer. Treat an unexpected error as
    // an over-limit event rather than retaining an unaccounted value.
    serde_json::to_writer(&mut counter, event).map_or(usize::MAX, |()| counter.0)
}

fn is_admission_event(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::TurnAccepted { .. } | AgentEvent::TurnRejected { .. }
    )
}

fn is_priority_agent_event(event: &AgentEvent) -> bool {
    is_admission_event(event)
        || matches!(
            event,
            AgentEvent::ToolCall { .. } | AgentEvent::ToolResult { .. }
        )
}

impl AsyncEventBuffer {
    fn next_order(&mut self) -> u64 {
        let order = self.next_order;
        self.next_order = self.next_order.saturating_add(1);
        order
    }

    fn push_provider(&mut self, event: ProviderEvent) {
        self.push_provider_inner(event);
        wake_host();
    }

    fn push_agent(&mut self, event: AgentEvent) {
        self.push_agent_inner(event);
        wake_host();
    }

    fn push_provider_inner(&mut self, event: ProviderEvent) {
        let order = self.next_order();
        let serialized_bytes = serialized_event_len(&event);
        let next_bytes = self.provider_bytes.checked_add(serialized_bytes);
        if self.provider.len() < MAX_ASYNC_PROVIDER_EVENTS
            && next_bytes.is_some_and(|bytes| bytes <= MAX_ASYNC_PROVIDER_BYTES)
        {
            self.provider_bytes = next_bytes.unwrap_or(self.provider_bytes);
            self.provider.push(BufferedEvent {
                event,
                serialized_bytes,
                order,
            });
        } else {
            self.provider_dropped.record(serialized_bytes);
        }
    }

    fn push_agent_inner(&mut self, event: AgentEvent) {
        let order = self.next_order();
        let serialized_bytes = serialized_event_len(&event);
        if is_priority_agent_event(&event) {
            // Admission and tool lifecycle boundaries take priority over
            // replaceable progress. A slow consumer must not leave a tool
            // visibly running after its terminal event was discarded.
            // Admission is a correctness boundary, not best-effort progress.
            // If a flood has consumed the mailbox, evict ordinary lifecycle
            // events until this small, bounded marker fits. Never evict an
            // earlier TurnAccepted/TurnRejected marker.
            if serialized_bytes > MAX_ASYNC_AGENT_BYTES {
                self.agent_dropped.record(serialized_bytes);
                return;
            }
            loop {
                let fits_count = self.agent.len() < MAX_ASYNC_AGENT_EVENTS;
                let fits_bytes = self
                    .agent_bytes
                    .checked_add(serialized_bytes)
                    .is_some_and(|bytes| bytes <= MAX_ASYNC_AGENT_BYTES);
                if fits_count && fits_bytes {
                    self.agent_bytes = self
                        .agent_bytes
                        .checked_add(serialized_bytes)
                        .unwrap_or(self.agent_bytes);
                    self.agent.push(BufferedEvent {
                        event,
                        serialized_bytes,
                        order,
                    });
                    return;
                }

                let Some(eviction_index) = self.agent.iter().position(|buffered| {
                    if is_admission_event(&event) {
                        !is_admission_event(&buffered.event)
                    } else {
                        !is_priority_agent_event(&buffered.event)
                    }
                }) else {
                    // Valid core admission markers are tiny and bounded. This
                    // branch is only reachable after a pathological sequence
                    // of markers; report the loss rather than violating the
                    // byte/count bound.
                    self.agent_dropped.record(serialized_bytes);
                    return;
                };
                let evicted = self.agent.remove(eviction_index);
                self.agent_bytes = self.agent_bytes.saturating_sub(evicted.serialized_bytes);
                self.agent_dropped.record(evicted.serialized_bytes);
            }
        }

        let next_bytes = self.agent_bytes.checked_add(serialized_bytes);
        if self.agent.len() < MAX_ASYNC_AGENT_EVENTS
            && next_bytes.is_some_and(|bytes| bytes <= MAX_ASYNC_AGENT_BYTES)
        {
            self.agent_bytes = next_bytes.unwrap_or(self.agent_bytes);
            self.agent.push(BufferedEvent {
                event,
                serialized_bytes,
                order,
            });
        } else {
            self.agent_dropped.record(serialized_bytes);
        }
    }

    /// Detach every buffered event as one causally ordered sequence. Both
    /// queues are already sorted by production order (pushes append and
    /// eviction only removes), so a linear merge restores the interleaving
    /// in which the worker produced provider deltas and tool lifecycle.
    fn take_ordered(&mut self) -> MailboxDrain {
        let provider = std::mem::take(&mut self.provider);
        let agent = std::mem::take(&mut self.agent);
        self.provider_bytes = 0;
        self.agent_bytes = 0;
        let mut events = Vec::with_capacity(provider.len().saturating_add(agent.len()));
        let mut provider = provider.into_iter().peekable();
        let mut agent = agent.into_iter().peekable();
        loop {
            let take_provider = match (provider.peek(), agent.peek()) {
                (Some(next_provider), Some(next_agent)) => next_provider.order < next_agent.order,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            if take_provider {
                if let Some(buffered) = provider.next() {
                    events.push(MailboxEvent::Provider(buffered.event));
                }
            } else if let Some(buffered) = agent.next() {
                events.push(MailboxEvent::Agent(buffered.event));
            }
        }
        MailboxDrain {
            events,
            provider_dropped: std::mem::take(&mut self.provider_dropped),
            agent_dropped: std::mem::take(&mut self.agent_dropped),
        }
    }
}

/// A steer received while the active worker is still between runtime
/// admission and `Agent::submit`.  The runtime emits `Started` as soon as it
/// launches a job, but the agent turn ID is only known after the job acquires
/// the session lock.  Keeping the request here avoids converting that small
/// race window into a spurious `no_active_turn` response.
struct PendingSteer {
    owner: Arc<Mutex<Agent>>,
    project: ProjectContext,
    id: Option<String>,
    /// Wire command that admitted the steer (`steer`, or a `prompt` sent
    /// with `mode: "steer"`), echoed on every response for this request.
    command: &'static str,
    version: u16,
    text: String,
    expected_turn_id: Option<String>,
    target_job: crate::runtime::JobId,
    cancel_sent: bool,
    superseded_turn_id: Option<String>,
}

fn enqueue_pending_steer<W: Write>(
    pending_steers: &mut VecDeque<PendingSteer>,
    pending: PendingSteer,
    output: &mut W,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    if pending_steers.len() >= MAX_PENDING_STEERS {
        // This is a host-side admission failure, not a worker failure.  Keep
        // the JSONL session alive and let the caller retry with backpressure.
        write_runtime_rejection(
            output,
            pending.id,
            "steer",
            crate::runtime::SubmitError::QueueFull,
            pending.version,
            replay,
        )?;
    } else {
        pending_steers.push_back(pending);
    }
    Ok(())
}

/// Collect one bounded resource snapshot for a host command.  This helper is
/// intentionally provider-independent: a malformed or expensive workspace
/// walk must never acquire the agent lock or submit a model turn.
pub fn collect_resource_snapshot(
    path: Option<&str>,
) -> Result<crate::resources::ResourceSnapshot, crate::resources::ResourceError> {
    let cwd = std::env::current_dir().map_err(crate::resources::ResourceError::Io)?;
    collect_resource_snapshot_at(path, &cwd)
}
pub fn collect_resource_snapshot_at(
    path: Option<&str>,
    workspace: &Path,
) -> Result<crate::resources::ResourceSnapshot, crate::resources::ResourceError> {
    let root = match path {
        Some(path) => resolve_workspace_path_at(path, workspace)
            .map_err(|_| crate::resources::ResourceError::PathDenied(PathBuf::from(path)))?,
        None => workspace
            .canonicalize()
            .map_err(crate::resources::ResourceError::Io)?,
    };
    crate::resources::ResourceCollector::new(root)?.collect()
}

/// Score every `--mode headless` process (including the current one) against a
/// per-process CPU/RSS budget. This is the headless-facing entry point for the
/// resource gate: a denied verdict means at least one worker exceeded a ceiling
/// or the host could not measure it.
pub fn footprint_gate(
    budget: crate::resources::HeadlessFootprintBudget,
) -> Result<crate::resources::HeadlessFootprintSummary, crate::resources::ResourceError> {
    budget.validate()?;
    Ok(crate::resources::headless_gate(budget))
}

/// Measure the running process once against a fresh CPU/RSS baseline. Hosts
/// that collect repeatedly should prefer [`collect_resource_snapshot`], which
/// reuses the process-wide baseline so CPU is averaged over the process
/// lifetime rather than reset to zero on every sample.
pub fn own_footprint(
    phase: crate::resources::FootprintPhase,
) -> crate::resources::HeadlessProcessFootprint {
    crate::resources::HeadlessFootprintSampler::new().sample(phase)
}

fn owner_workspace(agent: Option<&Agent>) -> Result<PathBuf, SlashDispatchError> {
    let agent = agent.ok_or_else(|| SlashDispatchError {
        code: "agent_busy",
        message: "workspace inspection requires its project owner".into(),
    })?;
    Ok(agent
        .attachment_workspace_root()
        .unwrap_or_else(|| Path::new(&agent.session().header().cwd))
        .to_path_buf())
}

/// Resolve an explicit host inspection path beneath the process workspace.
/// This is intentionally stricter than the public tool path resolver: absolute
/// paths, parent traversal, and symlink components are rejected before any
/// file is opened. The returned path is canonical so a later collector can
/// enforce the same boundary even if the caller supplied `.` components.
fn resolve_workspace_path_at(raw: &str, workspace: &Path) -> Result<PathBuf, String> {
    if raw.trim().is_empty()
        || raw.len() > MAX_WORKSPACE_PATH_BYTES
        || raw.chars().any(char::is_control)
    {
        return Err("workspace path is empty, too long, or contains control characters".into());
    }
    let relative = Path::new(raw);
    if relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err("workspace path must be relative and stay inside the current workspace".into());
    }
    let workspace = workspace
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let candidate = workspace.join(relative);
    // Reject links in every existing component, including a final link. This
    // avoids silently accepting an alias that happens to point back inside the
    // workspace and makes the no-symlink policy deterministic.
    let mut cursor = workspace.clone();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        cursor.push(part);
        match fs::symlink_metadata(&cursor) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err("workspace path contains a symbolic link".into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.to_string()),
        }
    }
    let canonical = candidate
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if !canonical.starts_with(&workspace) {
        return Err("workspace path escapes the current workspace".into());
    }
    Ok(canonical)
}

/// Convert a resource snapshot to a protocol-safe value. Workspace inventory
/// is intentionally reported relative to the host rather than leaking the
/// process' absolute checkout path into JSONL logs.
pub fn serialized_resource_snapshot(
    snapshot: crate::resources::ResourceSnapshot,
) -> Result<serde_json::Value, serde_json::Error> {
    let mut value = serde_json::to_value(snapshot)?;
    if let Some(workspace) = value
        .get_mut("workspace")
        .and_then(serde_json::Value::as_object_mut)
    {
        workspace.insert("root".into(), serde_json::Value::String(".".into()));
    }
    Ok(value)
}

/// Return the sessions owned by the configured zenpi home. This is a
/// read-only projection for slash-command hosts; it does not create the
/// sessions directory and redacts absolute filesystem paths before crossing
/// the JSONL boundary.
pub fn list_session_summaries() -> Result<Vec<SessionSummary>, String> {
    let paths = crate::config::ConfigPaths::discover().map_err(|error| error.to_string())?;
    crate::session::list_sessions_with_fallback(&paths.sessions, paths.root.join("session.jsonl"))
        .map_err(|error| error.to_string())
}

/// Serialize a bounded, secret-free session listing for TUI/headless hosts.
pub fn session_list_view() -> Result<serde_json::Value, String> {
    let sessions = list_session_summaries()?;
    let values = sessions
        .iter()
        .map(serialized_session_summary)
        .collect::<Vec<_>>();
    Ok(json!({
        "command": "session",
        "route": "local",
        "accepted": true,
        "action": "list",
        "count": values.len(),
        "sessions": values,
    }))
}

pub fn session_search_view(query: &str) -> Result<serde_json::Value, String> {
    let paths = crate::config::ConfigPaths::discover().map_err(|error| error.to_string())?;
    session_search_view_in(&paths.sessions, query)
}

/// Search the owner-selected session directory. Hosts with a custom session
/// path must not silently fall back to the process-global config directory.
pub fn session_search_view_in(
    directory: &std::path::Path,
    query: &str,
) -> Result<serde_json::Value, String> {
    let hits =
        crate::session::search_sessions(directory, query, 32).map_err(|error| error.to_string())?;
    Ok(json!({
        "command": "session",
        "route": "local",
        "accepted": true,
        "action": "search",
        "query": query,
        "count": hits.len(),
        "matches": hits.iter().map(|hit| json!({
            "session": serialized_session_summary(&hit.summary),
            "matches": hit.matches,
            "snippets": hit.snippets,
        })).collect::<Vec<_>>(),
    }))
}

/// Translate a lower-left Arch master-session console submission (ZS1-148)
/// into the bounded command route the headless owner already understands.
///
/// The arch console is a conversation owned by the master session: a
/// `!command` becomes a [`crate::protocol::Command::UserShell`] request that the
/// existing host approval/shell owner executes, while any other text becomes a
/// [`crate::protocol::Command::Steer`] that joins the active master turn. This
/// helper never executes anything and therefore shares the exact bounded,
/// typed classification used by the TUI.
pub fn master_session_command(
    text: &str,
    expected_turn_id: Option<String>,
) -> Result<crate::protocol::Command, String> {
    match crate::tool_runtime::classify_master_session_input(text)
        .map_err(|error| error.to_string())?
    {
        crate::tool_runtime::MasterSessionCommand::Bash(command) => Ok(
            crate::protocol::Command::UserShell(crate::protocol::UserShellRequest {
                input: format!("!{command}"),
            }),
        ),
        crate::tool_runtime::MasterSessionCommand::Steer(text) => {
            Ok(crate::protocol::Command::Steer {
                text,
                expected_turn_id,
            })
        }
    }
}

/// Open an existing session for an idle agent. Unlike `Agent::resume_session`
/// this host-facing helper validates the target first, so a typo cannot create
/// a new journal and a symbolic-link target cannot redirect the final open
/// outside the caller's intended path.
pub fn open_session_path(agent: &mut Agent, raw_path: &str) -> Result<serde_json::Value, String> {
    open_session_path_with_commit(agent, raw_path, |_| Ok(()))
}

pub(crate) fn open_session_path_with_commit(
    agent: &mut Agent,
    raw_path: &str,
    commit: impl FnOnce(&crate::session::SessionStore) -> Result<(), crate::core::AgentError>,
) -> Result<serde_json::Value, String> {
    let path = validate_existing_session_path(raw_path)?;
    agent
        .resume_session_with_commit(path, commit)
        .map_err(|error| error.to_string())?;
    let summary = agent.snapshot().session;
    Ok(json!({
        "command": "session",
        "route": "local",
        "accepted": true,
        "action": "open",
        "session": serialized_session_summary(&summary),
    }))
}

/// Execute a durable session maintenance action without borrowing or
/// changing the active agent.  Fork/export/import deliberately take an
/// explicit source and destination so a typo cannot be interpreted as an
/// implicit active-session operation.  Sources must be clean, ordinary zenpi
/// journals; destinations must not already exist and are never overwritten.
/// All validation happens before a destination is opened or created.
pub fn session_maintenance_view(
    action: &crate::slash::SessionAction,
) -> Result<serde_json::Value, String> {
    use crate::slash::SessionAction;

    let (operation, source_raw, destination_raw) = match action {
        SessionAction::Fork {
            source,
            destination,
        } => ("fork", source.as_str(), destination.as_str()),
        SessionAction::Export {
            source,
            destination,
        } => ("export", source.as_str(), destination.as_str()),
        SessionAction::Import {
            source,
            destination,
        } => ("import", source.as_str(), destination.as_str()),
        _ => {
            return Err("session maintenance requires fork, export, or import".into());
        }
    };
    let source_path = validate_existing_session_path(source_raw)?;
    let source = SessionStore::open_existing(&source_path).map_err(|error| {
        format!("session {operation} source is not a readable journal: {error}")
    })?;
    validate_clean_session_source(&source, operation)?;
    let destination = validate_session_destination_path(destination_raw)?;

    // Keep the source immutable and let each structured SessionStore API own
    // its atomic copy/validation behavior. No shell, external diff, or model
    // call is involved in these local control-plane operations.
    let summary = match operation {
        "fork" => source
            .fork_to(&destination)
            .map(|store| store.summary())
            .map_err(|error| format!("session fork failed: {error}"))?,
        "export" => {
            source
                .export_to(&destination)
                .map_err(|error| format!("session export failed: {error}"))?;
            SessionStore::open_existing(&destination)
                .map_err(|error| format!("session export verification failed: {error}"))?
                .summary()
        }
        "import" => crate::session::import_session(&source_path, &destination)
            .map(|store| store.summary())
            .map_err(|error| format!("session import failed: {error}"))?,
        _ => unreachable!("operation was constrained above"),
    };

    Ok(json!({
        "command": "session",
        "route": "local",
        "accepted": true,
        "action": operation,
        "durable": true,
        "source": redact_session_path(&source_path.display().to_string()),
        "destination": redact_session_path(&destination.display().to_string()),
        "session": serialized_session_summary(&summary),
    }))
}

/// Execute the complete typed session lifecycle owner behind the shared slash
/// dispatcher.  The session module owns locking, identity and confirmation
/// checks; this adapter only resolves bounded host paths and projects a
/// secret-free receipt for TUI/headless callers.
pub fn session_lifecycle_view(
    action: &crate::slash::SessionAction,
    active_session: Option<&Path>,
) -> Result<serde_json::Value, String> {
    use crate::session::{
        SessionLifecycleReceipt as Receipt, SessionLifecycleRequest as Request,
        execute_session_lifecycle,
    };
    use crate::slash::SessionAction;

    if active_session.is_none()
        && !matches!(
            action,
            SessionAction::List
                | SessionAction::Search { .. }
                | SessionAction::Agents
                | SessionAction::Inspect { .. }
        )
    {
        return Err("session lifecycle mutation requires the active session owner".into());
    }
    let paths = crate::config::ConfigPaths::discover().map_err(|error| error.to_string())?;
    let request = match action {
        SessionAction::List => Request::List {
            directory: paths.sessions,
            include_archived: false,
        },
        SessionAction::Search { query } => return session_search_view(query),
        SessionAction::Agents => Request::Agents {
            directory: paths.sessions,
        },
        SessionAction::Inspect { path } => Request::Inspect {
            path: validate_existing_session_path(path)?,
        },
        SessionAction::ResumeLast => Request::ResumeLast {
            directory: paths.sessions,
        },
        SessionAction::Fork {
            source,
            destination,
        } => Request::Fork {
            source: validate_existing_session_path(source)?,
            destination: validate_session_destination_path(destination)?,
        },
        SessionAction::Export {
            source,
            destination,
        } => Request::Export {
            source: validate_existing_session_path(source)?,
            destination: validate_session_destination_path(destination)?,
        },
        SessionAction::Import {
            source,
            destination,
        } => Request::Import {
            source: validate_existing_session_path(source)?,
            destination: validate_session_destination_path(destination)?,
        },
        SessionAction::Migrate {
            source,
            destination,
        } => Request::Migrate {
            source: validate_existing_session_path(source)?,
            destination: validate_session_destination_path(destination)?,
        },
        SessionAction::Archive { path } => Request::Archive {
            path: validate_existing_session_path(path)?,
        },
        SessionAction::Unarchive { path } => Request::Unarchive {
            path: validate_existing_session_path(path)?,
        },
        SessionAction::Delete { path, confirmed } => Request::Delete {
            path: validate_existing_session_path(path)?,
            confirmed: *confirmed,
        },
        SessionAction::RetireMailbox { path, confirmed } => Request::RetireMailbox {
            path: validate_existing_session_path(path)?,
            confirmed: *confirmed,
        },
        SessionAction::Queue {
            source,
            recipient,
            request_id,
            payload,
            ttl_ms,
        } => Request::Queue {
            source: {
                let source_path = validate_existing_session_path(source)?;
                if active_session.is_none()
                    || !active_session.is_some_and(|active| same_path(active, &source_path))
                {
                    return Err("session queue source must be the active session owner".into());
                }
                source_path
            },
            recipient: validate_existing_session_path(recipient)?,
            request_id: request_id.clone(),
            payload: payload.clone(),
            ttl_ms: *ttl_ms,
        },
        SessionAction::Gc { policy } => Request::Gc {
            directory: paths.sessions,
            retain_newest: policy.retain_newest,
            older_than_ms: policy.older_than_seconds.saturating_mul(1_000),
            confirmed: policy.confirm,
        },
        SessionAction::New | SessionAction::Open { .. } => {
            return Err("session switch must use the active project session owner".into());
        }
    };
    let receipt = execute_session_lifecycle(request, active_session, unix_time_ms())
        .map_err(|error| error.to_string())?;
    let data = match receipt {
        Receipt::Catalog { sessions } => {
            let entries = sessions
                .iter()
                .map(|entry| {
                    let mut value = serialized_catalog_entry(entry);
                    if matches!(action, SessionAction::Agents) {
                        // A journal catalog is not live-owner evidence. Keep
                        // this explicit until a cross-process owner registry
                        // supplies a verified liveness projection.
                        value["owner_status"] = json!("unknown");
                        value["live_owner_verified"] = json!(false);
                    }
                    value
                })
                .collect::<Vec<_>>();
            json!({ "sessions": entries })
        }
        Receipt::Inspection { inspection } => json!({
            "session": serialized_session_summary(&inspection.summary),
            "turn_count": inspection.turns.len(),
            "event_count": inspection.events.len(),
            "recovery_warnings": inspection.recovery_warnings.len(),
        }),
        Receipt::Session { session } => json!({
            "session": serialized_catalog_entry(&session)
        }),
        Receipt::Deleted { path } => json!({
            "path": redact_session_path(&path.display().to_string())
        }),
        Receipt::Queued { message } => json!({
            "message_id": message.digest,
            "message": message,
            "execution_started": false,
        }),
        Receipt::GarbageCollected {
            removed,
            inspected,
            skipped_unowned,
        } => json!({
            "removed": removed.iter().map(|path| redact_session_path(&path.display().to_string())).collect::<Vec<_>>(),
            "inspected": inspected,
            "skipped_unowned": skipped_unowned,
        }),
    };
    let mut response = json!({
        "command": "session",
        "route": "local",
        "accepted": true,
        "action": session_action_name(action),
        "durable": true,
        "receipt": data,
    });
    // Keep the compatibility shape for callers that expect a top-level
    // catalog/session field while retaining the typed receipt projection.
    if let Some(object) = response.as_object_mut()
        && let Some(receipt_object) = data.as_object()
    {
        for key in ["sessions", "session", "message_id", "message", "removed"] {
            if let Some(value) = receipt_object.get(key) {
                object.insert(key.into(), value.clone());
            }
        }
    }
    let response = crate::security::redact_json(&response, &[]);
    if serde_json::to_vec(&response)
        .map_err(|error| error.to_string())?
        .len()
        > MAX_DOMAIN_VIEW_BYTES
    {
        return Err("session lifecycle receipt exceeds the bounded response limit".into());
    }
    Ok(response)
}

fn serialized_catalog_entry(entry: &crate::session::SessionCatalogEntry) -> serde_json::Value {
    let mut value = serialized_session_summary(&entry.summary);
    if let Some(object) = value.as_object_mut() {
        object.insert("archived".into(), json!(entry.archived));
        object.insert("last_activity_ms".into(), json!(entry.last_activity_ms));
    }
    value
}

fn same_path(left: &Path, right: &Path) -> bool {
    left.canonicalize().ok() == right.canonicalize().ok()
}

fn session_action_name(action: &crate::slash::SessionAction) -> &'static str {
    use crate::slash::SessionAction;
    match action {
        SessionAction::New => "new",
        SessionAction::List => "list",
        SessionAction::Search { .. } => "search",
        SessionAction::Agents => "agents",
        SessionAction::Inspect { .. } => "inspect",
        SessionAction::Open { .. } => "open",
        SessionAction::ResumeLast => "resume_last",
        SessionAction::Fork { .. } => "fork",
        SessionAction::Export { .. } => "export",
        SessionAction::Import { .. } => "import",
        SessionAction::Migrate { .. } => "migrate",
        SessionAction::Archive { .. } => "archive",
        SessionAction::Unarchive { .. } => "unarchive",
        SessionAction::Delete { .. } => "delete",
        SessionAction::RetireMailbox { .. } => "retire-mailbox",
        SessionAction::Queue { .. } => "queue",
        SessionAction::Gc { .. } => "gc",
    }
}

/// `/session resume-last` must replace the active agent, not merely open and
/// drop a temporary store. This helper is intentionally separate from the
/// immutable lifecycle receipt adapter above.
pub fn resume_last_session_view(agent: &mut Agent) -> Result<serde_json::Value, String> {
    resume_last_session_view_with_commit(agent, |_| Ok(()))
}

pub(crate) fn resume_last_session_view_with_commit(
    agent: &mut Agent,
    commit: impl FnOnce(&crate::session::SessionStore) -> Result<(), crate::core::AgentError>,
) -> Result<serde_json::Value, String> {
    if agent.phase() != crate::core::AgentPhase::Idle {
        return Err("session resume-last is available only while the agent is idle".into());
    }
    let paths = crate::config::ConfigPaths::discover().map_err(|error| error.to_string())?;
    let store =
        crate::session::resume_last_session(&paths.sessions).map_err(|error| error.to_string())?;
    let path = store.path().to_owned();
    agent
        .resume_session_with_commit(path, commit)
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "command": "session",
        "route": "local",
        "accepted": true,
        "action": "resume_last",
        "durable": true,
        "session": serialized_session_summary(&agent.snapshot().session),
    }))
}

/// Inspect or resolve recovery through the same owner in both transports.
pub fn recovery_view(
    agent: &mut Agent,
    action: &crate::slash::RecoveryAction,
) -> Result<serde_json::Value, String> {
    use crate::core::ToolRecoveryDecision;
    use crate::slash::RecoveryAction;

    if agent.phase() != crate::core::AgentPhase::Idle {
        return Err("recovery requires an idle session owner".into());
    }
    let resolution = match action {
        RecoveryAction::Inspect => None,
        RecoveryAction::Retry { operation_id } => Some((operation_id, ToolRecoveryDecision::Retry)),
        RecoveryAction::Abandon { operation_id } => {
            Some((operation_id, ToolRecoveryDecision::Abandon))
        }
        RecoveryAction::AbandonAll => None,
    };
    let mut batch_resolved: Vec<String> = Vec::new();
    let mut batch_failed: Vec<serde_json::Value> = Vec::new();
    if matches!(action, RecoveryAction::AbandonAll) {
        // A tool marker and a generic marker can refer to the same operation;
        // decide each operation once, tool first, and never stop the batch on
        // a single failure.
        let mut ids: Vec<String> = Vec::new();
        for id in agent
            .unknown_tool_outcomes()
            .iter()
            .map(|pending| pending.operation_id.clone())
            .chain(
                agent
                    .operation_recovery()
                    .iter()
                    .map(|pending| pending.operation_id.clone()),
            )
        {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        for id in ids {
            let result = (|| {
                if let Some(previous) = agent.session().events().iter().rev().find(|event| {
                    event["type"] == "tool_recovery_decided" && event["operation_id"] == id
                }) && previous["decision"] != json!(ToolRecoveryDecision::Abandon)
                {
                    return Err("recovery decision conflicts with durable decision".to_owned());
                }
                if agent
                    .unknown_tool_outcomes()
                    .iter()
                    .any(|pending| pending.operation_id == id)
                {
                    agent
                        .resolve_tool_outcome(&id, ToolRecoveryDecision::Abandon)
                        .map_err(|error| error.to_string())?;
                }
                if agent
                    .operation_recovery()
                    .iter()
                    .any(|pending| pending.operation_id == id)
                {
                    agent
                        .resolve_operation_recovery(&id, ToolRecoveryDecision::Abandon)
                        .map_err(|error| error.to_string())?;
                }
                Ok::<(), String>(())
            })();
            match result {
                Ok(()) => batch_resolved.push(id),
                Err(error) => batch_failed.push(json!({"operation_id": id, "error": error})),
            }
        }
    }
    if let Some((id, decision)) = resolution {
        if let Some(previous) =
            agent.session().events().iter().rev().find(|event| {
                event["type"] == "tool_recovery_decided" && event["operation_id"] == *id
            })
            && previous["decision"] != json!(decision)
        {
            return Err("recovery decision conflicts with durable decision".into());
        }
        if agent
            .unknown_tool_outcomes()
            .iter()
            .any(|pending| pending.operation_id == *id)
        {
            agent
                .resolve_tool_outcome(id, decision)
                .map_err(|error| error.to_string())?;
        }
        // Resolve generic markers too: they deliberately cannot be cleared by
        // merely acknowledging the startup warning or completing a tool reply.
        if agent
            .operation_recovery()
            .iter()
            .any(|pending| pending.operation_id == *id)
            || !agent.session().events().iter().any(|event| {
                event["type"] == "tool_recovery_decided" && event["operation_id"] == *id
            })
        {
            agent
                .resolve_operation_recovery(id, decision)
                .map_err(|error| error.to_string())?;
        }
    }
    let operations = agent.operation_recovery();
    let tools = agent.unknown_tool_outcomes();
    let pending_count = operations.len().saturating_add(tools.len());
    let value = json!({
        "command": "recovery", "route": "local", "accepted": true,
        "action": action, "execution_started": false, "automatic_retry": false,
        "pending_count": pending_count,
        "operations": operations.iter().take(64).collect::<Vec<_>>(),
        "tools": tools.iter().take(64).collect::<Vec<_>>(),
        "truncated": operations.len() > 64 || tools.len() > 64,
        "new_attempt_required": matches!(action, RecoveryAction::Retry { .. }),
        "resolved": batch_resolved,
        "failed": batch_failed,
    });
    Ok(crate::security::redact_json(&value, &[]))
}

/// Map the protocol mailbox request onto the shared session mailbox owner.
pub fn mailbox_slash_view(
    agent: &mut Agent,
    action: &crate::slash::MailboxAction,
) -> Result<serde_json::Value, String> {
    let request = match action {
        crate::slash::MailboxAction::Send {
            recipient_session_id,
            message_id,
            text,
            ttl_ms,
        } => crate::protocol::MailboxRequest::Send {
            recipient_session_id: recipient_session_id.clone(),
            message_id: message_id.clone(),
            text: text.clone(),
            ttl_ms: *ttl_ms,
        },
        crate::slash::MailboxAction::List {
            after_sequence,
            limit,
        } => crate::protocol::MailboxRequest::Receive {
            after_sequence: *after_sequence,
            limit: *limit,
        },
        crate::slash::MailboxAction::Acknowledge { message_id } => {
            crate::protocol::MailboxRequest::Acknowledge {
                message_id: message_id.clone(),
            }
        }
        crate::slash::MailboxAction::Claim { message_id } => {
            crate::protocol::MailboxRequest::Claim {
                message_id: message_id.clone(),
            }
        }
        crate::slash::MailboxAction::Complete {
            message_id,
            outcome,
            result,
        } => crate::protocol::MailboxRequest::Complete {
            message_id: message_id.clone(),
            outcome: *outcome,
            result: result.clone(),
        },
    };
    execute_mailbox(agent, &request)
        .map(|mut value| {
            if let Some(object) = value.as_object_mut() {
                object.insert("command".into(), json!("mailbox"));
                object.insert("route".into(), json!("local"));
                object.insert("accepted".into(), json!(true));
            }
            value
        })
        .map_err(|error| error.to_string())
}

/// Execute the explicitly confirmed session-retention owner for both TUI and
/// headless hosts. The active journal is excluded by identity, and the
/// session module performs the final ownership/symlink checks before removal.
pub fn session_gc_view(
    agent: &Agent,
    policy: &crate::slash::SessionGcPolicy,
) -> Result<serde_json::Value, String> {
    let paths = crate::config::ConfigPaths::discover().map_err(|error| error.to_string())?;
    session_gc_view_at(agent, policy, &paths.sessions)
}

/// Testable/embedded variant of [`session_gc_view`] with an explicit session
/// directory. Production hosts use the configured path above; embedders can
/// keep their own isolated home without mutating process-global environment.
pub fn session_gc_view_at(
    agent: &Agent,
    policy: &crate::slash::SessionGcPolicy,
    directory: &Path,
) -> Result<serde_json::Value, String> {
    if !policy.confirm {
        return Err("session gc requires explicit --yes confirmation".into());
    }
    if policy.retain_newest == 0 && policy.older_than_seconds == 0 {
        return Err("session gc requires a non-zero retention policy".into());
    }
    if policy.retain_newest > crate::slash::MAX_SESSION_GC_RETAIN_NEWEST
        || policy.older_than_seconds > crate::slash::MAX_SESSION_GC_AGE_SECONDS
    {
        return Err("session gc retention policy exceeds the bounded limit".into());
    }
    if agent.phase() != crate::core::AgentPhase::Idle {
        return Err("session gc is available only while the agent is idle".into());
    }
    let report = crate::session::garbage_collect_sessions_with_active(
        directory,
        crate::session::GarbageCollectionPolicy {
            retain_newest: policy.retain_newest,
            older_than_ms: policy.older_than_seconds.saturating_mul(1_000),
        },
        Some(agent.session().path()),
        unix_time_ms(),
    )
    .map_err(|error| error.to_string())?;
    let removed = report
        .removed
        .iter()
        .map(|path| bound_slash_text(&redact_session_path(&path.display().to_string()), 256))
        .collect::<Vec<_>>();
    let value = json!({
        "command": "session",
        "route": "local",
        "accepted": true,
        "action": "gc",
        "durable": true,
        "confirmed": true,
        "retention": {
            "retain_newest": policy.retain_newest,
            "older_than_seconds": policy.older_than_seconds,
        },
        "inspected": report.inspected,
        "skipped_unowned": report.skipped_unowned,
        "removed_count": report.removed.len(),
        "removed": removed,
    });
    let encoded = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
    if encoded.len() > MAX_SESSION_GC_RECEIPT_BYTES {
        return Err("session gc receipt exceeds the bounded response limit".into());
    }
    Ok(value)
}

fn validate_clean_session_source(source: &SessionStore, operation: &str) -> Result<(), String> {
    let valid_header = source
        .records()
        .first()
        .is_some_and(|record| record.kind == "session" && record.sequence == 0);
    if !valid_header || !source.recovery_warnings().is_empty() {
        return Err(format!(
            "session {operation} source must be a clean zenpi session journal"
        ));
    }
    Ok(())
}

fn validate_session_destination_path(raw_path: &str) -> Result<PathBuf, String> {
    if raw_path.trim().is_empty()
        || raw_path.len() > MAX_WORKSPACE_PATH_BYTES
        || raw_path.chars().any(char::is_control)
    {
        return Err(
            "session destination is empty, too long, or contains control characters".into(),
        );
    }
    let path = Path::new(raw_path);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("session destination must not contain parent traversal".into());
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err("session destination must not be a symbolic link".into())
        }
        Ok(_) => Err("session destination already exists".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path.to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// Replay a bounded suffix of the active durable journal for the local slash
/// owner.  Unlike the transport-level `resume` command (which replays an
/// in-memory event queue), this operation survives process restarts and writes
/// a `session_resumed` marker before reporting success.
pub fn resume_session_view(
    agent: &mut Agent,
    requested_sequence: Option<u64>,
) -> Result<serde_json::Value, String> {
    if agent.phase() == crate::core::AgentPhase::Closed {
        return Err("agent is closed".into());
    }
    if agent.phase() == crate::core::AgentPhase::Running {
        return Err("session replay is unavailable while the agent is busy".into());
    }
    let session = agent.session();
    let next_sequence = session.next_sequence();
    if requested_sequence.is_some_and(|sequence| sequence > next_sequence) {
        return Err(format!(
            "resume sequence is ahead of the session (next sequence is {next_sequence})"
        ));
    }
    let first_available = session.records().first().map(|record| record.sequence);
    let last_available = session.records().last().map(|record| record.sequence);
    let recovery_warnings = session
        .recovery_warnings()
        .iter()
        .take(32)
        .map(|warning| {
            json!({
                "line": warning.line,
                "reason": bound_slash_text(&warning.reason, 512),
            })
        })
        .collect::<Vec<_>>();
    let from_sequence = requested_sequence.unwrap_or_else(|| {
        last_available
            .or(first_available)
            .map(|last| last.saturating_sub(31))
            .unwrap_or(next_sequence)
    });
    let replay_gap = first_available.is_some_and(|first| from_sequence < first);
    let mut records = Vec::new();
    let mut retained_bytes = 0_usize;
    let mut truncated = false;
    for record in session
        .records()
        .iter()
        .filter(|record| record.sequence >= from_sequence)
    {
        if records.len() >= MAX_SLASH_RESUME_RECORDS {
            truncated = true;
            break;
        }
        let projected = project_session_record(record);
        let encoded_len = serde_json::to_vec(&projected)
            .map_err(|error| format!("resume projection failed: {error}"))?
            .len();
        if !records.is_empty()
            && retained_bytes.saturating_add(encoded_len) > MAX_SLASH_RESUME_BYTES
        {
            truncated = true;
            break;
        }
        retained_bytes = retained_bytes.saturating_add(encoded_len);
        records.push(projected);
    }
    if !truncated {
        truncated = session.records().iter().any(|record| {
            record.sequence >= from_sequence
                && record.sequence
                    > records
                        .last()
                        .and_then(|value| value.get("sequence"))
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(from_sequence)
        });
    }
    let replay_cursor = records
        .last()
        .and_then(|record| record.get("sequence"))
        .and_then(serde_json::Value::as_u64)
        .map_or(from_sequence, |sequence| sequence.saturating_add(1));
    let replayed = records.len();
    let recovered_operations = session
        .interrupted_operations()
        .into_iter()
        .map(|operation| {
            serde_json::json!({
                "operation_id": operation.operation_id,
                "kind": operation.kind,
                "turn_id": operation.turn_id,
                "retry_requires_confirmation": operation.retry_requires_confirmation,
            })
        })
        .collect::<Vec<_>>();
    // The marker is appended only after projection succeeds. A disk failure
    // therefore returns an error instead of claiming that recovery happened.
    let marker_sequence = agent.session().next_sequence();
    agent
        .session_mut()
        .append_event(json!({
            "type": "session_resumed",
            "operation": "resume",
            "trigger": "manual_slash",
            "requested_sequence": requested_sequence,
            "from_sequence": from_sequence,
            "replayed": replayed,
            "truncated": truncated,
            "replay_cursor": replay_cursor,
        }))
        .map_err(|error| format!("resume marker could not be persisted: {error}"))?;
    let next_sequence = agent.session().next_sequence();
    Ok(json!({
        "command": "resume",
        "route": "local",
        "accepted": true,
        // Keep the original slash response field while making the durable
        // journal interpretation explicit below.
        "sequence": requested_sequence,
        "durable": true,
        "requested_sequence": requested_sequence,
        "from_sequence": from_sequence,
        "first_available_sequence": first_available,
        "last_available_sequence": last_available,
        "replayed": replayed,
        "replay_gap": replay_gap,
        "truncated": truncated,
        "replay_cursor": replay_cursor,
        "next_sequence": next_sequence,
        "marker_sequence": marker_sequence,
        "recovery_warnings": recovery_warnings,
        "recovered_operations": recovered_operations,
        "records": records,
    }))
}

fn project_session_record(record: &crate::session::SessionRecord) -> serde_json::Value {
    match record.kind.as_str() {
        "session" => json!({
            "sequence": record.sequence,
            "kind": "session",
            "session_id": record.value().get("session_id"),
            "version": record.value().get("version"),
        }),
        "turn" => {
            let value = record.value();
            let turn = value.get("turn");
            let content = turn
                .and_then(|value| value.get("content"))
                .and_then(serde_json::Value::as_str)
                .map(|value| bound_slash_text(value, 4096));
            let original_len = turn
                .and_then(|value| value.get("content"))
                .and_then(serde_json::Value::as_str)
                .map_or(0, str::len);
            json!({
                "sequence": record.sequence,
                "kind": "turn",
                "id": turn.and_then(|value| value.get("id")),
                "parent_id": turn.and_then(|value| value.get("parent_id")),
                "role": turn.and_then(|value| value.get("role")),
                "content": content,
                "content_truncated": original_len > 4096,
            })
        }
        "event" => {
            let event = record.value().get("event").cloned().unwrap_or_default();
            let encoded_len = serde_json::to_vec(&event).map_or(0, |bytes| bytes.len());
            if encoded_len > MAX_SLASH_RESUME_EVENT_BYTES {
                json!({
                    "sequence": record.sequence,
                    "kind": "event",
                    "event_type": event.get("type").and_then(serde_json::Value::as_str),
                    "truncated": true,
                    "encoded_bytes": encoded_len,
                })
            } else {
                json!({
                    "sequence": record.sequence,
                    "kind": "event",
                    "event": event,
                })
            }
        }
        kind => json!({
            "sequence": record.sequence,
            "kind": kind,
            "redacted": true,
        }),
    }
}

/// Execute deterministic context compaction through the core owner and add a
/// small transport-neutral projection for TUI/headless callers.
pub fn compact_context_view(agent: &mut Agent) -> Result<serde_json::Value, String> {
    let report = agent
        .compact_context()
        .map_err(|error| format!("context compaction failed: {error}"))?;
    let mut value = serde_json::to_value(report)
        .map_err(|error| format!("context compaction response failed: {error}"))?;
    if let Some(object) = value.as_object_mut() {
        object.insert("command".into(), json!("compact"));
        object.insert("route".into(), json!("local"));
        object.insert("accepted".into(), json!(true));
        object.insert("durable".into(), json!(true));
        object.insert(
            "next_sequence".into(),
            json!(agent.session().next_sequence()),
        );
    }
    Ok(value)
}

fn serialized_session_summary(summary: &SessionSummary) -> serde_json::Value {
    json!({
        "path": redact_session_path(&summary.path),
        "session_id": summary.session_id,
        "created_at_ms": summary.created_at_ms,
        "turn_count": summary.turn_count,
        "handoff_count": summary.handoff_count,
        "handoff_record_count": summary.handoff_record_count,
        "runtime_intent_count": summary.runtime_intent_count,
        "event_count": summary.event_count,
        "recovery_warnings": summary.recovery_warnings,
        "next_seq": summary.next_seq,
    })
}

fn serialized_agent_snapshot(agent: &Agent) -> Result<serde_json::Value, serde_json::Error> {
    let mut snapshot = agent.snapshot();
    snapshot.session.path = redact_session_path(&snapshot.session.path);
    let mut value = serde_json::to_value(snapshot)?;
    // Declared in the existing status response rather than in a new startup
    // handshake: a client that has not seen a capability must not send the
    // command it gates, and an older server rejects the unknown command.
    value["capabilities"] = json!(crate::protocol::CAPABILITIES);
    Ok(value)
}

fn redact_session_path(raw: &str) -> String {
    let path = Path::new(raw);
    if let (Ok(cwd), Ok(canonical)) = (
        std::env::current_dir().and_then(|path| path.canonicalize()),
        path.canonicalize(),
    ) && let Ok(relative) = canonical.strip_prefix(cwd)
    {
        let rendered = relative.display().to_string();
        return if rendered.is_empty() {
            ".".into()
        } else {
            format!("./{rendered}")
        };
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| format!("<session:{name}>"))
        .unwrap_or_else(|| "<session>".into())
}

fn validate_existing_session_path(raw_path: &str) -> Result<PathBuf, String> {
    if raw_path.trim().is_empty()
        || raw_path.len() > MAX_WORKSPACE_PATH_BYTES
        || raw_path.chars().any(char::is_control)
    {
        return Err("session path is empty, too long, or contains control characters".into());
    }
    let path = Path::new(raw_path);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("session path must not contain parent traversal".into());
    }
    // Check the final component lexically. Parent directories may be platform
    // aliases (for example macOS `/var` -> `/private/var`); the session store
    // itself uses `O_NOFOLLOW` for the final open and rejects a final symlink.
    // Rejecting every ancestor here would make ordinary temporary/session paths
    // unusable on those systems.
    let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("session path is not a regular file".into());
    }
    path.canonicalize().map_err(|error| error.to_string())
}

/// The oldest prompt/steer job of `project` (the one currently owning the
/// turn) and its published turn ID, if the worker has submitted it yet.
fn active_turn_job(
    jobs: &HashMap<crate::runtime::JobId, AsyncWork>,
    project: &ProjectContext,
) -> Result<Option<(crate::runtime::JobId, Option<String>)>, HeadlessError> {
    let Some((job_id, work)) = jobs
        .iter()
        .filter(|(_, work)| {
            work.project.project_id == project.project_id
                && (work.command == "prompt" || work.command == "steer")
        })
        .min_by_key(|(job_id, _)| job_id.get())
    else {
        return Ok(None);
    };
    let turn_id = work
        .turn_id
        .lock()
        .map_err(|_| event_mailbox_headless_error())?
        .clone();
    Ok(Some((*job_id, turn_id)))
}

fn request_in_flight(
    id: Option<&str>,
    request_to_job: &HashMap<String, crate::runtime::JobId>,
    pending_steers: &VecDeque<PendingSteer>,
) -> bool {
    let Some(id) = id else {
        return false;
    };
    request_to_job.contains_key(id)
        || pending_steers
            .iter()
            .any(|pending| pending.id.as_deref() == Some(id))
}

fn cancel_pending_steers_for_job<W: Write>(
    pending_steers: &mut VecDeque<PendingSteer>,
    target_job: crate::runtime::JobId,
    output: &mut W,
    replay: &mut ReplayState,
) -> Result<usize, HeadlessError> {
    let mut retained = VecDeque::with_capacity(pending_steers.len());
    let mut cancelled = 0;
    while let Some(pending) = pending_steers.pop_front() {
        if pending.target_job == target_job {
            replay.emission_project = Some(pending.project.clone());
            write_cached_versioned_response(
                output,
                StdioResponse::error_with_code(
                    pending.id,
                    pending.command,
                    "request_cancelled",
                    "deferred steer was cancelled before reissue",
                ),
                pending.version,
                replay,
            )?;
            cancelled += 1;
        } else {
            retained.push_back(pending);
        }
    }
    *pending_steers = retained;
    Ok(cancelled)
}

fn cancel_pending_steer_by_id<W: Write>(
    pending_steers: &mut VecDeque<PendingSteer>,
    target_id: &str,
    output: &mut W,
    replay: &mut ReplayState,
) -> Result<bool, HeadlessError> {
    let Some(index) = pending_steers
        .iter()
        .position(|pending| pending.id.as_deref() == Some(target_id))
    else {
        return Ok(false);
    };
    let Some(pending) = pending_steers.remove(index) else {
        return Ok(false);
    };
    replay.emission_project = Some(pending.project.clone());
    write_cached_versioned_response(
        output,
        StdioResponse::error_with_code(
            pending.id,
            pending.command,
            "request_cancelled",
            "deferred steer was cancelled before reissue",
        ),
        pending.version,
        replay,
    )?;
    Ok(true)
}

fn runtime_error_details(reason: crate::runtime::SubmitError) -> (&'static str, &'static str) {
    match reason {
        crate::runtime::SubmitError::QueueFull => (
            "runtime_queue_full",
            "runtime rejected the request because its command queue is full",
        ),
        crate::runtime::SubmitError::Closed => (
            "runtime_closed",
            "runtime rejected the request because it is closed",
        ),
        crate::runtime::SubmitError::SpawnFailed => (
            "runtime_spawn_failed",
            "runtime could not start a job thread; retry",
        ),
    }
}

fn write_runtime_rejection<W: Write>(
    output: &mut W,
    id: Option<String>,
    command: &str,
    reason: crate::runtime::SubmitError,
    version: u16,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    let (code, message) = runtime_error_details(reason);
    let response =
        StdioResponse::error_with_code(id.clone(), command, code, message).for_version(version);
    if reason == crate::runtime::SubmitError::QueueFull {
        // Queue pressure is retryable. Do not turn a transient admission
        // failure into a cached terminal result for this request ID.
        let response = replay.project_response(response);
        replay.release(id.as_deref())?;
        write_response(output, response)
    } else {
        write_cached_response(output, response, replay)
    }
}

/// Emit a retryable control-plane failure and release the request ID
/// reservation made before dispatch. A caller may safely retry the same ID
/// after the transient condition clears.
fn write_retryable_response<W: Write>(
    output: &mut W,
    response: StdioResponse,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    let response = replay.project_response(response);
    replay.release(response.id.as_deref())?;
    write_response(output, response)
}

fn write_cached_versioned_response<W: Write>(
    output: &mut W,
    response: StdioResponse,
    version: u16,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    write_cached_response(output, response.for_version(version), replay)
}

// One value per admitted request, moved straight into the runner.
#[allow(clippy::large_enum_variant)]
enum AsyncTurn {
    NewSession(crate::project_workspace::NewSessionPlan),
    ToolOutput(crate::protocol::OutputRequest),
    Tree(crate::protocol::TreeRequest),
    ResourceControl(String),
    Standard(TurnInputRequest),
    UserShell(String),
    Reissue {
        message: String,
        superseded_turn_id: String,
    },
}

struct AsyncRequest {
    owner: Option<Arc<Mutex<Agent>>>,
    expected_session: Option<String>,
    turn: AsyncTurn,
    events: Arc<Mutex<AsyncEventBuffer>>,
    started_turn_id: Arc<Mutex<Option<String>>>,
}

type ProviderEventQueue = Arc<Mutex<AsyncEventBuffer>>;
type StartedTurn = Arc<Mutex<Option<String>>>;
type AsyncRequestParts = (AsyncRequest, ProviderEventQueue, StartedTurn);

impl AsyncRequest {
    fn with_owner(mut self, owner: &Arc<Mutex<Agent>>, project: &ProjectContext) -> Self {
        self.expected_session = Some(project.session_id.clone());
        self.owner = Some(Arc::clone(owner));
        self
    }

    fn new(request: TurnInputRequest) -> AsyncRequestParts {
        let events = Arc::new(Mutex::new(AsyncEventBuffer::default()));
        let started_turn_id = Arc::new(Mutex::new(None));
        (
            Self {
                owner: None,
                expected_session: None,
                turn: AsyncTurn::Standard(request),
                events: Arc::clone(&events),
                started_turn_id: Arc::clone(&started_turn_id),
            },
            events,
            started_turn_id,
        )
    }

    fn reissue(message: String, superseded_turn_id: String) -> AsyncRequestParts {
        let events = Arc::new(Mutex::new(AsyncEventBuffer::default()));
        let started_turn_id = Arc::new(Mutex::new(None));
        (
            Self {
                owner: None,
                expected_session: None,
                turn: AsyncTurn::Reissue {
                    message,
                    superseded_turn_id,
                },
                events: Arc::clone(&events),
                started_turn_id: Arc::clone(&started_turn_id),
            },
            events,
            started_turn_id,
        )
    }

    fn tool_output(request: crate::protocol::OutputRequest) -> AsyncRequestParts {
        let (mut job, events, started) = Self::new(TurnInputRequest::new(""));
        job.turn = AsyncTurn::ToolOutput(request);
        (job, events, started)
    }
    fn tree(request: crate::protocol::TreeRequest) -> AsyncRequestParts {
        let (mut job, events, started) = Self::new(TurnInputRequest::new(""));
        job.turn = AsyncTurn::Tree(request);
        (job, events, started)
    }

    fn resource_control(input: String) -> AsyncRequestParts {
        let (mut request, events, started) = Self::new(TurnInputRequest::new(""));
        request.turn = AsyncTurn::ResourceControl(input);
        (request, events, started)
    }

    fn user_shell(input: String) -> AsyncRequestParts {
        let events = Arc::new(Mutex::new(AsyncEventBuffer::default()));
        let started_turn_id = Arc::new(Mutex::new(None));
        (
            Self {
                owner: None,
                expected_session: None,
                turn: AsyncTurn::UserShell(input),
                events: Arc::clone(&events),
                started_turn_id: Arc::clone(&started_turn_id),
            },
            events,
            started_turn_id,
        )
    }
}

#[derive(Clone, Copy)]
enum EventMailboxStream {
    Provider,
    Agent,
}

impl EventMailboxStream {
    const fn name(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Agent => "agent",
        }
    }

    const fn max_events(self) -> usize {
        match self {
            Self::Provider => MAX_ASYNC_PROVIDER_EVENTS,
            Self::Agent => MAX_ASYNC_AGENT_EVENTS,
        }
    }

    const fn max_bytes(self) -> usize {
        match self {
            Self::Provider => MAX_ASYNC_PROVIDER_BYTES,
            Self::Agent => MAX_ASYNC_AGENT_BYTES,
        }
    }
}

fn write_dropped_event<W: Write>(
    output: &mut W,
    sequence: &mut u64,
    replay: &mut ReplayState,
    request_id: Option<String>,
    turn_id: Option<String>,
    stream: EventMailboxStream,
    dropped: DroppedEvents,
) -> Result<(), HeadlessError> {
    if dropped.is_empty() {
        return Ok(());
    }
    let value = serde_json::json!({
        "type": "event_dropped",
        "stream": stream.name(),
        "count": dropped.count,
        "bytes": dropped.bytes,
        "truncated": true,
        "limit_events": stream.max_events(),
        "limit_bytes": stream.max_bytes(),
    });
    let mut envelope = StdioEvent::new(*sequence, request_id, turn_id, value);
    envelope.project = replay.emission_project.clone();
    let current = *sequence;
    *sequence = sequence.saturating_add(1);
    let line = encode_line(&envelope)?;
    replay.remember_event(current, line.clone())?;
    output.write_all(line.as_bytes())?;
    Ok(())
}

fn drain_provider_events<W: Write>(
    jobs: &mut HashMap<crate::runtime::JobId, AsyncWork>,
    output: &mut W,
    sequence: &mut u64,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    // Runtime job IDs are allocated in admission order; iterate them in that
    // order rather than in HashMap order so concurrent requests interleave
    // deterministically on the wire.
    let mut ordered: Vec<_> = jobs.iter().collect();
    ordered.sort_unstable_by_key(|(job_id, _)| job_id.get());
    for (_, work) in ordered {
        drain_job_mailbox(work, output, sequence, replay)?;
    }
    output.flush()?;
    Ok(())
}

fn drain_approval_events<W: Write>(
    approval: Option<&crate::approval::ApprovalCoordinator>,
    jobs: &HashMap<crate::runtime::JobId, AsyncWork>,
    output: &mut W,
    sequence: &mut u64,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    let Some(approval) = approval else {
        return Ok(());
    };
    for request in approval.drain_pending() {
        // ApprovalRequest carries the durable turn ID. Match it to the
        // corresponding AsyncWork rather than relying on HashMap iteration;
        // queued requests may coexist with the active tool turn.
        let mut request_id = None;
        for work in jobs.values().filter(|work| {
            replay
                .emission_project
                .as_ref()
                .is_some_and(|project| work.project.project_id == project.project_id)
        }) {
            let work_turn_id = work
                .turn_id
                .lock()
                .map_err(|_| event_mailbox_headless_error())?;
            if work_turn_id.as_deref() == Some(request.turn_id.as_str()) {
                request_id = work.id.clone();
                break;
            }
        }
        let turn_id = Some(request.turn_id.clone());
        let arguments = serde_json::to_string(&request.arguments)?;
        let block = crate::view_model::ViewBlock::Approval {
            approval_id: request.request_id.clone(),
            tool: request.tool.clone(),
            arguments: arguments
                .chars()
                .take(crate::view_model::MAX_VIEW_TEXT_BYTES / 4)
                .collect(),
            state: crate::view_model::ApprovalState::Pending,
        };
        let value = serde_json::json!({
            "type": "approval_request",
            "approval": request,
            "block": block,
        });
        let current = *sequence;
        let view = crate::view_model::ViewEvent::with_context(
            current,
            request_id.clone(),
            turn_id.clone(),
            None,
            crate::view_model::ViewEventKind::ApprovalRequired {
                approval_id: request.request_id.clone(),
                tool: request.tool.clone(),
                arguments: arguments.clone(),
            },
        )?;
        let mut value = value;
        value
            .as_object_mut()
            .expect("approval event is an object")
            .insert("view".into(), serde_json::to_value(view)?);
        let mut envelope = StdioEvent::new(current, request_id, turn_id, value);
        envelope.project = replay.emission_project.clone();
        *sequence = sequence.saturating_add(1);
        let line = encode_line(&envelope)?;
        replay.remember_event(current, line.clone())?;
        output.write_all(line.as_bytes())?;
    }
    output.flush()?;
    Ok(())
}

/// Write one request's mailbox in production order. `ProviderEvent`
/// deliberately contains no turn ID; correlation is carried by the request
/// metadata captured when the submission was accepted.
fn drain_job_mailbox<W: Write>(
    work: &AsyncWork,
    output: &mut W,
    sequence: &mut u64,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    replay.emission_project = Some(work.project.clone());
    // Detach all buffered data before serializing or writing. Holding this
    // mutex across client I/O would let a slow consumer stall the worker.
    // Read the turn correlation under the publication lock: reading it first
    // could capture None and then drain events of a just-admitted turn.
    let (work_turn_id, drained) = match work.events.lock() {
        Ok(mut events) => {
            let turn_id = work
                .turn_id
                .lock()
                .map_err(|_| event_mailbox_headless_error())?
                .clone();
            (turn_id, events.take_ordered())
        }
        Err(_) => return Err(event_mailbox_headless_error()),
    };
    for event in drained.events {
        match event {
            MailboxEvent::Agent(event) => {
                write_agent_event_line(output, sequence, work.id.clone(), &event, Some(replay))?;
            }
            MailboxEvent::Provider(event) => write_provider_event_line(
                output,
                sequence,
                replay,
                work.id.clone(),
                work_turn_id.clone(),
                &event,
            )?,
        }
    }
    write_dropped_event(
        output,
        sequence,
        replay,
        work.id.clone(),
        work_turn_id.clone(),
        EventMailboxStream::Agent,
        drained.agent_dropped,
    )?;
    write_dropped_event(
        output,
        sequence,
        replay,
        work.id.clone(),
        work_turn_id,
        EventMailboxStream::Provider,
        drained.provider_dropped,
    )?;
    Ok(())
}

fn write_provider_event_line<W: Write>(
    output: &mut W,
    sequence: &mut u64,
    replay: &mut ReplayState,
    request_id: Option<String>,
    turn_id: Option<String>,
    event: &ProviderEvent,
) -> Result<(), HeadlessError> {
    let mut value = serde_json::to_value(event)?;
    if let Some(block) = provider_event_block(event)
        && let Some(object) = value.as_object_mut()
    {
        object.insert("block".into(), block);
    }
    let current = *sequence;
    let view = match crate::view_model::ViewEvent::from_provider_event(
        current,
        request_id.clone(),
        turn_id.as_deref(),
        None,
        event,
    ) {
        Ok(view) => ("view", serde_json::to_value(view)?),
        Err(error) => (
            "view_error",
            json!({"code":"view_model_error","message": error.to_string()}),
        ),
    };
    if let Some(object) = value.as_object_mut() {
        object.insert(view.0.into(), view.1);
    }
    let mut envelope = StdioEvent::new(current, request_id, turn_id, value);
    envelope.project = replay.emission_project.clone();
    *sequence = sequence.saturating_add(1);
    let line = encode_line(&envelope)?;
    replay.remember_event(current, line.clone())?;
    output.write_all(line.as_bytes())?;
    Ok(())
}

fn provider_event_block(event: &crate::backend::ProviderEvent) -> Option<serde_json::Value> {
    let block = match event {
        crate::backend::ProviderEvent::TextDone { text } => {
            crate::view_model::ViewBlock::Paragraph { text: text.clone() }
        }
        crate::backend::ProviderEvent::Refusal { text } => crate::view_model::ViewBlock::Error {
            code: Some("refusal".into()),
            message: text.clone(),
            retryable: false,
        },
        crate::backend::ProviderEvent::Failed { message, retryable } => {
            crate::view_model::ViewBlock::Error {
                code: Some("provider_failed".into()),
                message: message.clone(),
                retryable: *retryable,
            }
        }
        crate::backend::ProviderEvent::ToolCallDone { call } => {
            crate::view_model::ViewBlock::ToolStatus {
                call_id: call.id.clone(),
                name: call.name.clone(),
                status: crate::view_model::ToolStatus::Queued,
                output: None,
            }
        }
        _ => return None,
    };
    serde_json::to_value(block.redacted()).ok()
}

/// Project one scheduler transition onto the public JSONL event stream.
///
/// Provider and agent events describe work *inside* a turn, while the runtime
/// owns admission, queueing, and cancellation.  Dropping the latter made an
/// async client guess whether a request was queued, running, or had actually
/// observed its cancel command.  Keep the payload deliberately small and
/// replay it through the same bounded sequence ledger as every other event.
fn write_runtime_lifecycle_event<W: Write>(
    output: &mut W,
    sequence: &mut u64,
    replay: &mut ReplayState,
    work: &AsyncWork,
    event: serde_json::Value,
) -> Result<(), HeadlessError> {
    replay.emission_project = Some(work.project.clone());
    let turn_id = work
        .turn_id
        .lock()
        .map_err(|_| event_mailbox_headless_error())?
        .clone();
    let mut envelope = StdioEvent::new(*sequence, work.id.clone(), turn_id, event);
    envelope.project = replay.emission_project.clone();
    let current = *sequence;
    *sequence = sequence.saturating_add(1);
    let line = encode_line(&envelope)?;
    replay.remember_event(current, line.clone())?;
    output.write_all(line.as_bytes())?;
    output.flush()?;
    Ok(())
}

enum ReaderMessage {
    Line(String),
    TooLong,
    InvalidUtf8,
    Eof,
    Error(io::Error),
}

fn run_async_stdio<R: io::Read + Send + 'static, W: Write>(
    agent: Agent,
    input: R,
    mut output: W,
    options: HeadlessOptions,
) -> Result<(), HeadlessError> {
    let root_owner = Arc::new(Mutex::new(agent));
    let mut pool = ProjectOwnerPool::new(Arc::clone(&root_owner)).map_err(io::Error::other)?;
    pool.restore_checkpoint().map_err(io::Error::other)?;
    let mut shared = pool.active();
    let mut replay = {
        let mut agent = shared.lock().map_err(|_| event_mailbox_headless_error())?;
        let replay = match ReplayState::open(agent.session()) {
            Ok(replay) => replay,
            Err(HeadlessError::Session(crate::session::SessionError::Locked)) => {
                // Tell the client why the transport ends before any request
                // is read, using the stable machine-readable code.
                let error = crate::session::SessionError::Locked;
                write_response(
                    &mut output,
                    StdioResponse::error_with_code(None, "stdio", error.code(), error.to_string())
                        .for_version(crate::protocol::PROTOCOL_VERSION),
                )?;
                return Err(error.into());
            }
            Err(error) => return Err(error),
        };
        let workspace = fs::canonicalize(&agent.session().header().cwd)?;
        agent.register_live_owner(
            replay.owner_epoch,
            workspace.display().to_string(),
            unix_time_ms(),
        )?;
        replay
    };
    let mut event_sequence = replay.next_sequence;
    crate::runtime::set_event_hook(wake_host);
    let (line_tx, line_rx) = mpsc::sync_channel::<ReaderMessage>(32);
    thread::Builder::new()
        .name("zenpi-stdin-reader".into())
        .spawn(move || {
            let mut reader = io::BufReader::new(input);
            let mut frame = Vec::with_capacity(crate::protocol::MAX_LINE_BYTES.min(8 * 1024));
            loop {
                match read_frame(&mut reader, &mut frame) {
                    Ok(Frame::Eof) => {
                        let _ = line_tx.send(ReaderMessage::Eof);
                        wake_host();
                        break;
                    }
                    Ok(Frame::TooLong) => {
                        if line_tx.send(ReaderMessage::TooLong).is_err() {
                            break;
                        }
                        wake_host();
                    }
                    Ok(Frame::Data) => {
                        let message = match std::str::from_utf8(&frame) {
                            Ok(value) => ReaderMessage::Line(value.to_owned()),
                            Err(_) => ReaderMessage::InvalidUtf8,
                        };
                        if line_tx.send(message).is_err() {
                            break;
                        }
                        wake_host();
                    }
                    Err(error) => {
                        let _ = line_tx.send(ReaderMessage::Error(error));
                        wake_host();
                        break;
                    }
                }
            }
        })
        .map_err(|error| HeadlessError::Io(io::Error::other(error)))?;

    let mut approval = shared
        .lock()
        .ok()
        .and_then(|agent| agent.approval_coordinator());
    let worker_state = Arc::clone(&shared);
    let runner = crate::runtime::BackgroundRunner::spawn(
        move |request: AsyncRequest, token| -> Result<AsyncProcessResult, AgentError> {
            if token.is_cancelled() {
                return Err(AgentError::Backend(crate::backend::BackendError::Cancelled));
            }
            let mut agent = request
                .owner
                .as_ref()
                .unwrap_or(&worker_state)
                .lock()
                .map_err(|_| AgentError::InvalidTurn("agent lock poisoned".into()))?;
            if request
                .expected_session
                .as_deref()
                .is_some_and(|id| id != agent.session().session_id())
            {
                return Err(AgentError::InvalidTurn(
                    "request belongs to an old session".into(),
                ));
            }
            let events = Arc::clone(&request.events);
            let started_turn_id = Arc::clone(&request.started_turn_id);
            let mut sink = |event: ProviderEvent| {
                let mut pending = events.lock().map_err(|_| event_mailbox_backend_error())?;
                pending.push_provider(event);
                Ok(())
            };
            // Keep the agent lock until its events are copied into this
            // request's buffer.  A queued replacement may start before the
            // host consumes the previous runtime completion; draining the
            // global agent queue later would mis-correlate those events.
            let tool_events = Arc::clone(&events);
            let tool_sink = Arc::new(move |event| {
                if let Ok(mut pending) = tool_events.lock() {
                    pending.push_agent(event);
                }
            });
            let result = agent.with_live_tool_events(
                tool_sink,
                |agent| -> Result<AsyncProcessResult, AgentError> {
                    match request.turn {
                        AsyncTurn::NewSession(plan) => {
                            let result = plan.execute(agent, &|| token.is_cancelled());
                            if matches!(
                                &result,
                                Err(AgentError::Session(
                                    crate::session::SessionError::CandidateRetained(_)
                                ))
                            ) {
                                token.mark_completed();
                            }
                            Ok(AsyncProcessResult::NewSession(result?))
                        }
                        AsyncTurn::ToolOutput(request) => Ok(AsyncProcessResult::ResourceControl(
                            agent
                                .tool_output_control(request, &|| token.is_cancelled())
                                .map_err(|e| {
                                    AgentError::InvalidTurn(format!("{}: {e}", e.code()))
                                })?,
                        )),
                        AsyncTurn::Tree(request) => Ok(AsyncProcessResult::ResourceControl(
                            agent.tree_request(request, &|| token.is_cancelled())?,
                        )),
                        AsyncTurn::ResourceControl(input) => {
                            let value = crate::slash_actions::resource_control_value(
                                agent,
                                &input,
                                || token.is_cancelled(),
                            )?
                            .ok_or_else(|| {
                                AgentError::InvalidTurn("unknown resource control".into())
                            })?;
                            Ok(AsyncProcessResult::ResourceControl(value))
                        }
                        AsyncTurn::Standard(request) => {
                            let submission =
                                agent.submit_with_cancel(request, || token.is_cancelled())?;
                            let mut active = started_turn_id
                                .lock()
                                .map_err(|_| event_mailbox_agent_error())?;
                            *active = submission.turn_id().map(str::to_owned);
                            drop(active);
                            {
                                let mut pending =
                                    events.lock().map_err(|_| event_mailbox_agent_error())?;
                                for event in agent.take_events() {
                                    pending.push_agent(event);
                                }
                            }
                            let assistant = if submission.accepted() {
                                agent.run_active_turn_cancelable_with_events(
                                    || token.is_cancelled(),
                                    &mut sink,
                                )?
                            } else {
                                None
                            };
                            Ok(AsyncProcessResult::Turn(ProcessResult {
                                submission,
                                assistant,
                                #[cfg(feature = "remote")]
                                worker_history_evidence: None,
                            }))
                        }
                        AsyncTurn::Reissue {
                            message,
                            superseded_turn_id,
                        } => {
                            let submission = agent.start_steer_reissue_with_cancel(
                                message,
                                &superseded_turn_id,
                                || token.is_cancelled(),
                            )?;
                            let mut active = started_turn_id
                                .lock()
                                .map_err(|_| event_mailbox_agent_error())?;
                            *active = submission.turn_id().map(str::to_owned);
                            drop(active);
                            {
                                let mut pending =
                                    events.lock().map_err(|_| event_mailbox_agent_error())?;
                                for event in agent.take_events() {
                                    pending.push_agent(event);
                                }
                            }
                            let assistant = agent.run_active_turn_cancelable_with_events(
                                || token.is_cancelled(),
                                &mut sink,
                            )?;
                            Ok(AsyncProcessResult::Turn(ProcessResult {
                                submission,
                                assistant,
                                #[cfg(feature = "remote")]
                                worker_history_evidence: None,
                            }))
                        }
                        AsyncTurn::UserShell(input) => {
                            let result = agent
                                .run_user_shell_with_cancel(&input, || token.is_cancelled())?;
                            Ok(AsyncProcessResult::UserShell(result))
                        }
                    }
                },
            );
            {
                let mut pending = events.lock().map_err(|_| event_mailbox_agent_error())?;
                for event in agent.take_events() {
                    pending.push_agent(event);
                }
            }
            let result = result?;
            // `Agent::run_active_turn_cancelable_with_events` has already
            // crossed its durable completion boundary when it returns a
            // successful ProcessResult. Publish that boundary before handing
            // control back to the runtime: a late steer/shutdown may race
            // this tiny gap, but must not relabel a persisted answer as a
            // cancellation (or leave the journal and wire result divergent).
            token.mark_completed();
            Ok(result)
        },
        crate::runtime::RuntimeConfig::default(),
    );
    let mut jobs: HashMap<crate::runtime::JobId, AsyncWork> = HashMap::new();
    let mut request_to_job: HashMap<String, crate::runtime::JobId> = HashMap::new();
    let mut pending_steers = VecDeque::new();
    let mut pending_inputs = Vec::new();
    let mut input_port = shared
        .lock()
        .map_err(|_| event_mailbox_agent_error())?
        .input_port();
    let mut access: HashMap<String, _> = HashMap::new();
    let mut stopping = false;
    let mut explicit_shutdown = false;
    let mut stopping_since: Option<Instant> = None;
    let mut shutdown_sent = false;
    let mut pending_shutdown: Option<(Option<String>, String, u16)> = None;
    // An explicit shutdown (request or SIGTERM) cancels after a short grace;
    // EOF lets admitted work finish, bounded by the configured drain.
    let drain_deadline = |explicit: bool| {
        if explicit {
            SHUTDOWN_GRACE
        } else {
            options.eof_drain
        }
    };
    let loop_result = (|| -> Result<(), HeadlessError> {
        loop {
            // Read before draining so a wake that lands mid-drain is not lost.
            let seen_wake = host_generation();
            if termination_requested() && !explicit_shutdown && !shutdown_sent {
                // SIGTERM is an implicit `shutdown`: stop reading input,
                // cancel unanswerable approvals, give admitted work the
                // shutdown grace, then acknowledge once the runtime closed.
                // An EOF drain already in progress is upgraded to it.
                stopping = true;
                explicit_shutdown = true;
                pending_shutdown.get_or_insert_with(|| {
                    (None, "shutdown".into(), crate::protocol::PROTOCOL_VERSION)
                });
                stopping_since = Some(Instant::now());
            }
            shared = pool.active();
            access.retain(|id, _| pool.context(id).is_some());
            for (id, owner) in pool.owner_handles() {
                if let Ok(mut agent) = owner.try_lock() {
                    let now = unix_time_ms();
                    if !agent.heartbeat_live_owner(replay.owner_epoch, now) {
                        let cwd = pool
                            .context(&id)
                            .ok_or_else(|| io::Error::other("missing project context"))?
                            .cwd
                            .clone();
                        agent.register_live_owner(replay.owner_epoch, cwd, now)?;
                    }
                    pool.refresh_owner_context(&id, &agent);
                }
            }
            // Control handles are published when an owner is created, so a busy
            // owner stays answerable: taking its execution lock is not a
            // precondition for draining or answering its approval requests.
            for (id, control) in pool.control_handles() {
                access.insert(id, (control.input_port, control.approval));
            }
            let project = pool.active_context().clone();
            if let Some((port, coordinator)) = access.get(&project.project_id) {
                input_port = port.clone();
                approval = coordinator.clone();
            }
            drain_input_responses(&mut pending_inputs, &mut output, &mut replay)?;
            drain_provider_events(&mut jobs, &mut output, &mut event_sequence, &mut replay)?;
            for (id, (_, coordinator)) in &access {
                if let Some(context) = pool.context(id) {
                    replay.emission_project = Some(context.clone());
                    drain_approval_events(
                        coordinator.as_ref(),
                        &jobs,
                        &mut output,
                        &mut event_sequence,
                        &mut replay,
                    )?;
                }
            }
            // EOF is the normal one-shot drain boundary, but there is no
            // client left to answer a side-effect approval. Fail closed and
            // wake the worker instead of hanging the pipeline forever. The
            // core turns the denial into a durable tool result and may still
            // let the provider return a useful final explanation.
            if stopping {
                for (_, coordinator) in access.values() {
                    if let Some(coordinator) = coordinator {
                        if explicit_shutdown {
                            coordinator.emergency_cancel();
                        } else {
                            coordinator.cancel_all();
                        }
                    }
                }
            }
            while let Ok(event) = runner.try_next_event() {
                drain_input_responses(&mut pending_inputs, &mut output, &mut replay)?;
                if handle_runtime_event(
                    event,
                    &mut jobs,
                    &mut request_to_job,
                    &mut output,
                    &mut event_sequence,
                    &mut replay,
                    &mut pool,
                    &mut pending_steers,
                    &mut pending_inputs,
                    &mut pending_shutdown,
                    stopping,
                    shutdown_sent,
                )? {
                    return Ok(());
                }
            }
            // A shutdown request is a stop boundary for *new* input, but a
            // steer already admitted before that boundary still owns a
            // terminal response. Give it a bounded window to complete its
            // cancel/reissue promotion; once the grace period expires,
            // `promote_pending_steers` reports an explicit runtime_closed
            // error instead of silently dropping it.
            let steer_grace_elapsed = stopping_since
                .is_some_and(|started| started.elapsed() >= drain_deadline(explicit_shutdown));
            promote_pending_steers(
                &runner,
                &mut jobs,
                &mut request_to_job,
                &mut pending_steers,
                &mut output,
                &mut replay,
                stopping && steer_grace_elapsed,
            )?;
            if stopping {
                drain_provider_events(&mut jobs, &mut output, &mut event_sequence, &mut replay)?;
                // Shutdown is the cancellation boundary.  Sending it only
                // after `jobs` became empty would strand an active provider
                // forever: jobs can become empty only after the worker has
                // observed shutdown and emitted their terminal events.
                let grace_elapsed = stopping_since
                    .is_some_and(|started| started.elapsed() >= drain_deadline(explicit_shutdown));
                if !shutdown_sent
                    && ((jobs.is_empty() && pending_steers.is_empty()) || grace_elapsed)
                {
                    match runner.try_shutdown() {
                        Ok(())
                        | Err(
                            crate::runtime::SubmitError::Closed
                            | crate::runtime::SubmitError::SpawnFailed,
                        ) => {
                            shutdown_sent = true;
                        }
                        Err(crate::runtime::SubmitError::QueueFull) => {
                            // Retry after draining one event below; this also
                            // keeps a saturated bounded command/event pair
                            // from deadlocking shutdown.
                        }
                    }
                }
                match runner.recv_timeout(Duration::from_millis(10)) {
                    Ok(event) => {
                        drain_input_responses(&mut pending_inputs, &mut output, &mut replay)?;
                        if handle_runtime_event(
                            event,
                            &mut jobs,
                            &mut request_to_job,
                            &mut output,
                            &mut event_sequence,
                            &mut replay,
                            &mut pool,
                            &mut pending_steers,
                            &mut pending_inputs,
                            &mut pending_shutdown,
                            true,
                            shutdown_sent,
                        )? {
                            return Ok(());
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                }
                continue;
            }
            match next_reader_message(&line_rx, seen_wake) {
                Ok(ReaderMessage::Line(line)) => {
                    process_async_line(
                        line,
                        &shared,
                        &mut pool,
                        &project,
                        &input_port,
                        &mut pending_inputs,
                        approval.as_ref(),
                        &runner,
                        &mut jobs,
                        &mut request_to_job,
                        &mut pending_steers,
                        &mut pending_shutdown,
                        &mut output,
                        &mut event_sequence,
                        &mut replay,
                        &mut stopping,
                    )?;
                    if stopping {
                        explicit_shutdown = pending_shutdown.is_some();
                        stopping_since.get_or_insert_with(Instant::now);
                    }
                    let steer_grace_elapsed = stopping_since.is_some_and(|started| {
                        started.elapsed() >= drain_deadline(explicit_shutdown)
                    });
                    promote_pending_steers(
                        &runner,
                        &mut jobs,
                        &mut request_to_job,
                        &mut pending_steers,
                        &mut output,
                        &mut replay,
                        stopping && steer_grace_elapsed,
                    )?;
                }
                Ok(ReaderMessage::TooLong) => {
                    write_response(
                        &mut output,
                        StdioResponse::error_with_code(
                            None,
                            "invalid",
                            "line_too_long",
                            "input frame exceeds maximum size",
                        ),
                    )?;
                }
                Ok(ReaderMessage::InvalidUtf8) => {
                    write_response(
                        &mut output,
                        StdioResponse::error_with_code(
                            None,
                            "invalid",
                            "invalid_utf8",
                            "input frame is not valid UTF-8",
                        ),
                    )?;
                }
                Ok(ReaderMessage::Eof) => {
                    stopping = true;
                    stopping_since.get_or_insert_with(Instant::now);
                }
                Ok(ReaderMessage::Error(error)) => {
                    let (code, message) = if error.kind() == io::ErrorKind::InvalidData {
                        ("invalid_utf8", "input frame is not valid UTF-8".to_owned())
                    } else {
                        ("io_error", error.to_string())
                    };
                    write_response(
                        &mut output,
                        StdioResponse::error_with_code(None, "stdio", code, message),
                    )?;
                    stopping = true;
                    stopping_since.get_or_insert_with(Instant::now);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    stopping = true;
                    stopping_since.get_or_insert_with(Instant::now);
                }
            }
        }
    })();
    // Every exit path, including a write/read error, must join the runtime.
    // `shutdown_and_join` is deliberately able to drain a saturated event
    // queue and to handle a previously consumed `Closed` event.
    let join_result = runner.shutdown_and_join();
    // Joining the runtime may detach a non-cooperative job which still owns
    // its Agent lock. Release transport ownership without waiting on that
    // lock; finish the Agent's close hooks when the job relinquishes it.
    let close_result = (|| -> Result<(), HeadlessError> {
        if loop_result.is_ok() {
            replay.close()?;
        }
        let deferred = close_async_owners(
            std::iter::once(root_owner)
                .chain(pool.owner_handles().into_iter().map(|(_, owner)| owner)),
            replay.owner_epoch,
        )?;
        // The binary exits as soon as this host returns; wait (bounded) so
        // close hooks of an owner released late by a detached job still run.
        if let Some(done) = deferred
            && done.recv_timeout(CLOSE_HOOK_DEADLINE).is_err()
        {
            eprintln!(
                "zenpi: owner close hooks did not finish within {}s",
                CLOSE_HOOK_DEADLINE.as_secs()
            );
        }
        Ok(())
    })();
    match loop_result {
        Err(error) => {
            let _ = join_result;
            if let Err(close_error) = close_result {
                eprintln!("zenpi: owner cleanup failed after transport error: {close_error}");
            }
            Err(error)
        }
        Ok(()) => {
            join_result
                .map_err(|_| HeadlessError::Io(io::Error::other("runtime worker panicked")))?;
            close_result
        }
    }
}

/// Close every owner now when possible. Owners still locked by a detached job
/// are closed by one cleanup thread; the returned receiver yields once that
/// thread has run their close hooks.
fn close_async_owners(
    owners: impl IntoIterator<Item = Arc<Mutex<Agent>>>,
    owner_epoch: u64,
) -> Result<Option<mpsc::Receiver<()>>, HeadlessError> {
    let mut unique = Vec::new();
    for owner in owners {
        if !unique.iter().any(|other| Arc::ptr_eq(other, &owner)) {
            unique.push(owner);
        }
    }
    let mut deferred = Vec::new();
    let mut close_error = None;
    for owner in unique {
        match owner.try_lock() {
            Ok(mut agent) => {
                agent.unregister_live_owner(owner_epoch);
                if let Err(error) = agent.try_close() {
                    close_error.get_or_insert(HeadlessError::Agent(error));
                }
            }
            Err(std::sync::TryLockError::WouldBlock) => deferred.push(Arc::clone(&owner)),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                close_error.get_or_insert_with(|| {
                    HeadlessError::Io(io::Error::other("owner cleanup lock poisoned"))
                });
            }
        }
    }
    let mut cleanup_done = None;
    if !deferred.is_empty() {
        // At most one cleanup thread per host, using only captured owners.
        // The caller waits for it with a bound; an embedding that remains
        // alive past that bound still runs the final close hooks.
        let (done_tx, done_rx) = mpsc::channel();
        cleanup_done = Some(done_rx);
        thread::Builder::new()
            .name("zenpi-owner-cleanup".into())
            .spawn(move || {
                for owner in deferred {
                    match owner.lock() {
                        Ok(mut agent) => {
                            agent.unregister_live_owner(owner_epoch);
                            if let Err(error) = agent.try_close() {
                                eprintln!("zenpi: deferred owner cleanup failed: {error}");
                            }
                        }
                        Err(error) => {
                            eprintln!("zenpi: deferred owner cleanup lock failed: {error}")
                        }
                    }
                }
                let _ = done_tx.send(());
            })?;
    }
    close_error.map_or(Ok(cleanup_done), Err)
}

#[allow(clippy::too_many_arguments)]
fn handle_runtime_event<W: Write>(
    event: crate::runtime::RuntimeEvent<AsyncProcessResult, AgentError>,
    jobs: &mut HashMap<crate::runtime::JobId, AsyncWork>,
    request_to_job: &mut HashMap<String, crate::runtime::JobId>,
    output: &mut W,
    event_sequence: &mut u64,
    replay: &mut ReplayState,
    pool: &mut ProjectOwnerPool,
    pending_steers: &mut VecDeque<PendingSteer>,
    pending_inputs: &mut Vec<PendingInputResponse>,
    pending_shutdown: &mut Option<(Option<String>, String, u16)>,
    stopping: bool,
    shutdown_sent: bool,
) -> Result<bool, HeadlessError> {
    use crate::runtime::{JobOutcome, RuntimeEvent};
    match event {
        RuntimeEvent::Accepted { id, queued } => {
            let Some(work) = jobs.get(&id) else {
                return Ok(false);
            };
            write_runtime_lifecycle_event(
                output,
                event_sequence,
                replay,
                work,
                json!({
                    "type": "request_accepted",
                    "runtime_job_id": id.get(),
                    "queued": queued,
                }),
            )?;
            Ok(false)
        }
        RuntimeEvent::Started { id } => {
            let Some(work) = jobs.get(&id) else {
                return Ok(false);
            };
            write_runtime_lifecycle_event(
                output,
                event_sequence,
                replay,
                work,
                json!({
                    "type": "request_started",
                    "runtime_job_id": id.get(),
                }),
            )?;
            Ok(false)
        }
        RuntimeEvent::Queued { id, depth } => {
            let Some(work) = jobs.get(&id) else {
                return Ok(false);
            };
            write_runtime_lifecycle_event(
                output,
                event_sequence,
                replay,
                work,
                json!({
                    "type": "request_queued",
                    "runtime_job_id": id.get(),
                    "depth": depth,
                }),
            )?;
            Ok(false)
        }
        RuntimeEvent::CancelRequested { id } => {
            let Some(work) = jobs.get(&id) else {
                return Ok(false);
            };
            write_runtime_lifecycle_event(
                output,
                event_sequence,
                replay,
                work,
                json!({
                    "type": "cancel_requested",
                    "runtime_job_id": id.get(),
                }),
            )?;
            Ok(false)
        }
        RuntimeEvent::Completed { id, outcome } => {
            let Some(meta) = jobs.get(&id) else {
                return Ok(false);
            };
            // Preserve the turn ID for a steer that was received before the
            // worker could publish it.  The completed job is removed below,
            // so this is the last reliable place to capture the correlation.
            let completed_turn_id = meta
                .turn_id
                .lock()
                .map_err(|_| event_mailbox_headless_error())?
                .clone();
            for pending in pending_steers.iter_mut() {
                if pending.target_job == id && pending.superseded_turn_id.is_none() {
                    pending.superseded_turn_id = completed_turn_id.clone();
                }
            }
            let Some(meta) = jobs.remove(&id) else {
                // The host may have discarded a job after observing a
                // terminal event; never turn that benign race into a panic.
                return Ok(false);
            };
            replay.emission_project = Some(meta.project.clone());
            if let JobOutcome::Succeeded(AsyncProcessResult::NewSession(committed)) = &outcome {
                pool.accept_new_session(committed);
                replay.emission_project = Some(committed.context.clone());
                if let Some(id) = &meta.id {
                    replay
                        .request_projects
                        .insert(id.clone(), committed.context.clone());
                }
                let owner = pool
                    .owner(&committed.context.project_id)
                    .ok_or_else(|| io::Error::other("committed new session owner missing"))?;
                let agent = owner.lock().map_err(|_| event_mailbox_headless_error())?;
                replay.reset_for_session(agent.session(), meta.id.as_deref(), *event_sequence)
                    .map_err(|error| io::Error::other(format!("new session created and committed at {}; reconnect to recover receipt: {error}", committed.path.display())))?;
                *event_sequence = (*event_sequence).max(replay.next_sequence);
            }
            if let Some(request_id) = meta.id.as_ref() {
                request_to_job.remove(request_id);
            }
            // Drain the whole mailbox before writing the terminal response.
            // A client must be able to treat that response as a strict
            // completion boundary: once it is observed, no progress event
            // for the same request may still be waiting behind it. The
            // per-request mailbox (rather than the global Agent queue) keeps
            // queued jobs from being mis-correlated.
            drain_job_mailbox(&meta, output, event_sequence, replay)?;
            output.flush()?;
            match outcome {
                JobOutcome::Succeeded(result) => {
                    let data = match result {
                        AsyncProcessResult::NewSession(committed) => committed.data,
                        AsyncProcessResult::Turn(result) => json!({
                            "submission": result.submission,
                            "assistant": result.assistant,
                        }),
                        AsyncProcessResult::UserShell(result)
                        | AsyncProcessResult::ResourceControl(result) => result,
                    };
                    write_cached_response(
                        output,
                        StdioResponse::success(meta.id.clone(), meta.command, Some(data))
                            .for_version(meta.version),
                        replay,
                    )?;
                }
                JobOutcome::Failed(error) => write_cached_response(
                    output,
                    StdioResponse::error_with_code(
                        meta.id.clone(),
                        meta.command,
                        error.code(),
                        error.to_string(),
                    )
                    .for_version(meta.version),
                    replay,
                )?,
                JobOutcome::Cancelled => write_cached_response(
                    output,
                    StdioResponse::error_with_code(
                        meta.id.clone(),
                        meta.command,
                        "backend_cancelled",
                        "request was cancelled",
                    )
                    .for_version(meta.version),
                    replay,
                )?,
                JobOutcome::Panicked => write_cached_response(
                    output,
                    StdioResponse::error_with_code(
                        meta.id.clone(),
                        meta.command,
                        "runtime_panic",
                        "background request panicked",
                    )
                    .for_version(meta.version),
                    replay,
                )?,
            }
            Ok(false)
        }
        RuntimeEvent::Rejected { id, reason } => {
            let Some(meta) = jobs.remove(&id) else {
                return Ok(false);
            };
            if let Some(request_id) = meta.id.as_ref() {
                request_to_job.remove(request_id);
            }
            let (code, message) = match reason {
                crate::runtime::SubmitError::QueueFull => (
                    "runtime_queue_full",
                    "runtime rejected the request because its pending queue is full",
                ),
                crate::runtime::SubmitError::Closed => (
                    "runtime_closed",
                    "runtime rejected the request while shutting down",
                ),
                crate::runtime::SubmitError::SpawnFailed => (
                    "runtime_spawn_failed",
                    "runtime could not start a job thread; retry",
                ),
            };
            replay.emission_project = Some(meta.project.clone());
            let response =
                StdioResponse::error_with_code(meta.id.clone(), meta.command, code, message)
                    .for_version(meta.version);
            if reason == crate::runtime::SubmitError::QueueFull {
                write_retryable_response(output, response, replay)?;
            } else {
                write_cached_response(output, response, replay)?;
            }
            Ok(false)
        }
        RuntimeEvent::Closed => {
            close_input_responses(pending_inputs, output, replay)?;
            if let Some((id, command, version)) = pending_shutdown.take() {
                write_cached_versioned_response(
                    output,
                    StdioResponse::success(
                        id,
                        command,
                        Some(json!({"closing": true, "drained": true})),
                    ),
                    version,
                    replay,
                )?;
            }
            Ok(stopping && shutdown_sent && jobs.is_empty())
        }
    }
}

fn queue_slash_command(
    command: Command,
    session_id: &str,
    id: Option<&str>,
) -> Result<Command, crate::protocol::ProtocolError> {
    if let Command::Slash { input } = &command
        && let Some(request) = crate::slash_actions::output_control_request(
            session_id,
            id.unwrap_or("output-control"),
            input,
        )
        .map_err(|e| crate::protocol::ProtocolError::InvalidJson(e.to_string()))?
    {
        return Ok(Command::ToolOutput(request));
    }
    if let Command::Slash { input } = &command
        && let Some(request) = crate::slash_actions::tree_control_request(
            session_id,
            id.unwrap_or("tree-control"),
            input,
        )
        .map_err(|e| crate::protocol::ProtocolError::InvalidJson(e.to_string()))?
    {
        return Ok(Command::Tree(request));
    }
    if let Command::Slash { input } = &command
        && let Some(request) =
            crate::slash_actions::input_queue_control_request(session_id, id.unwrap_or(""), input)
                .map_err(|e| crate::protocol::ProtocolError::InvalidJson(e.to_string()))?
    {
        return Ok(Command::InputQueue(request));
    }
    Ok(command)
}

struct PendingInputResponse {
    project: ProjectContext,
    id: Option<String>,
    version: u16,
    ticket: crate::input_queue::InputTicket,
}
fn input_response(
    id: Option<String>,
    result: Result<crate::input_queue::InputQueueReply, String>,
) -> StdioResponse {
    match result {
        Ok(reply) => StdioResponse::success(id, "input_queue", Some(json!(reply))),
        Err(error) => StdioResponse::error_with_code(id, "input_queue", "input_queue_error", error),
    }
}
fn drain_input_responses<W: Write>(
    pending: &mut Vec<PendingInputResponse>,
    output: &mut W,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    let mut index = 0;
    while index < pending.len() {
        let result = match pending[index].ticket.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                index += 1;
                continue;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("input owner closed before receipt".into())
            }
        };
        let item = pending.remove(index);
        replay.emission_project = Some(item.project.clone());
        write_cached_versioned_response(
            output,
            input_response(item.id, result),
            item.version,
            replay,
        )?;
    }
    Ok(())
}

fn close_input_responses<W: Write>(
    pending: &mut Vec<PendingInputResponse>,
    output: &mut W,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    for item in pending.drain(..) {
        // This cancels only tickets not yet serviced. A detached owner may
        // already be applying one, so an unavailable receipt is not proof
        // that its durable queue mutation was cancelled.
        item.ticket.cancel();
        let response = match item.ticket.try_recv() {
            Ok(result) => input_response(item.id, result),
            Err(_) => StdioResponse::error_with_code(
                item.id,
                "input_queue",
                "input_queue_result_unknown",
                "runtime closed before the input receipt; the input may have been applied; inspect the input queue before retrying",
            ),
        };
        replay.emission_project = Some(item.project);
        write_cached_versioned_response(output, response, item.version, replay)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn process_async_line<W, F>(
    line: String,
    shared: &Arc<Mutex<Agent>>,
    pool: &mut ProjectOwnerPool,
    project: &ProjectContext,
    input_port: &crate::input_queue::InputPort,
    pending_inputs: &mut Vec<PendingInputResponse>,
    approval: Option<&crate::approval::ApprovalCoordinator>,
    runner: &crate::runtime::BackgroundRunner<AsyncRequest, AsyncProcessResult, AgentError, F>,
    jobs: &mut HashMap<crate::runtime::JobId, AsyncWork>,
    request_to_job: &mut HashMap<String, crate::runtime::JobId>,
    pending_steers: &mut VecDeque<PendingSteer>,
    pending_shutdown: &mut Option<(Option<String>, String, u16)>,
    output: &mut W,
    event_sequence: &mut u64,
    replay: &mut ReplayState,
    stopping: &mut bool,
) -> Result<(), HeadlessError>
where
    W: Write,
    F: Fn(
            AsyncRequest,
            crate::runtime::CancellationToken,
        ) -> Result<AsyncProcessResult, AgentError>
        + Send
        + Sync
        + 'static,
{
    replay.emission_project = Some(project.clone());
    if line.trim().is_empty() {
        return Ok(());
    }
    let request = match parse_line(line.trim_end_matches('\r')) {
        Ok(request) => request,
        Err(error) => {
            write_response(
                output,
                StdioResponse::error_with_code(None, "invalid", error.code(), error.to_string()),
            )?;
            return Ok(());
        }
    };
    let id = request.id().map(str::to_owned);
    let name = request.kind.clone();
    let request_version = request.schema_version;
    let fingerprint = request_fingerprint(&request)?;
    // Validate before consulting the cache. A reused ID must not let an
    // unsupported schema or malformed payload silently replay an old result.
    let parsed_command = request
        .clone()
        .into_command()
        .and_then(|command| queue_slash_command(command, &input_port.session_id(), id.as_deref()));
    match replay.admit(id.as_deref(), &fingerprint)? {
        RequestIdAdmission::Replay => {
            if let Some(request_id) = id.as_deref()
                && let Some(cached) = replay.cached_line(request_id)
            {
                output.write_all(replay_terminal_line(cached, request_version)?.as_bytes())?;
                output.flush()?;
                return Ok(());
            }
        }
        RequestIdAdmission::Conflict => {
            write_response(
                output,
                StdioResponse::error_with_code(
                    id,
                    name,
                    if is_runtime_intent_request(&request) {
                        "runtime_intent_conflict"
                    } else {
                        "request_id_conflict"
                    },
                    "request ID was already used for a different request",
                )
                .for_version(request_version),
            )?;
            return Ok(());
        }
        RequestIdAdmission::InFlightSame => {
            write_response(
                output,
                StdioResponse::error_with_code(
                    id,
                    name,
                    "duplicate_request_in_flight",
                    "request ID is already in flight",
                )
                .for_version(request_version),
            )?;
            return Ok(());
        }
        RequestIdAdmission::New => {}
        admission => {
            write_response(
                output,
                admission_error(id, name, admission).for_version(request_version),
            )?;
            return Ok(());
        }
    }
    if let Some(id) = &id {
        replay.request_projects.insert(id.clone(), project.clone());
    }
    let command = match parsed_command {
        Ok(command) => command,
        Err(error) => {
            write_cached_response(
                output,
                StdioResponse::error_with_code(id, name, error.code(), error.to_string())
                    .for_version(request_version),
                replay,
            )?;
            return Ok(());
        }
    };
    if request
        .project_id
        .as_deref()
        .is_some_and(|id| id != project.project_id)
    {
        write_cached_versioned_response(
            output,
            StdioResponse::error_with_code(
                id,
                name,
                "project_mismatch",
                "request project is not selected",
            ),
            request_version,
            replay,
        )?;
        return Ok(());
    }
    match command {
        Command::ToolOutput(request) => {
            if !jobs.is_empty() || !pending_inputs.is_empty() || !pending_steers.is_empty() {
                write_cached_versioned_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        "tool_output",
                        "output_busy",
                        "output control requires an idle owner",
                    ),
                    request_version,
                    replay,
                )?;
                return Ok(());
            }
            let (request, events, turn_id) = AsyncRequest::tool_output(request);
            let job = match runner.try_submit(request.with_owner(shared, project)) {
                Ok(job) => job,
                Err(error) => {
                    write_runtime_rejection(
                        output,
                        id,
                        "tool_output",
                        error,
                        request_version,
                        replay,
                    )?;
                    return Ok(());
                }
            };
            jobs.insert(
                job,
                AsyncWork {
                    id: id.clone(),
                    command: "tool_output",
                    project: project.clone(),
                    version: request_version,
                    events,
                    turn_id,
                },
            );
            if let Some(id) = id {
                request_to_job.insert(id, job);
            }
        }
        Command::Tree(request) => {
            if !jobs.is_empty() || !pending_inputs.is_empty() || !pending_steers.is_empty() {
                write_cached_versioned_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        "tree",
                        "tree_rejected",
                        "tree control requires an idle host with no queued work",
                    ),
                    request_version,
                    replay,
                )?;
                return Ok(());
            }
            if matches!(request.tree, crate::protocol::TreeAction::List { .. }) {
                let result = shared
                    .try_lock()
                    .map_err(|_| "tree control requires an idle owner".to_owned())
                    .and_then(|mut agent| {
                        agent
                            .tree_request(request, &|| false)
                            .map_err(|e| e.to_string())
                    });
                let response = match result {
                    Ok(value) => StdioResponse::success(id, "tree", Some(value)),
                    Err(error) => {
                        StdioResponse::error_with_code(id, "tree", "tree_rejected", error)
                    }
                };
                write_cached_versioned_response(output, response, request_version, replay)?;
            } else {
                let (request, events, turn_id) = AsyncRequest::tree(request);
                let job = match runner.try_submit(request.with_owner(shared, project)) {
                    Ok(job) => job,
                    Err(error) => {
                        write_runtime_rejection(
                            output,
                            id,
                            "tree",
                            error,
                            request_version,
                            replay,
                        )?;
                        return Ok(());
                    }
                };
                jobs.insert(
                    job,
                    AsyncWork {
                        id: id.clone(),
                        command: "tree",
                        project: project.clone(),
                        version: request_version,
                        events,
                        turn_id,
                    },
                );
                if let Some(id) = id {
                    request_to_job.insert(id, job);
                }
            }
        }
        Command::Project(control) => {
            use crate::protocol::ProjectControl;
            let result = match control {
                ProjectControl::List {} => Ok(false),
                ProjectControl::Open { cwd } => {
                    pool.open(cwd.as_deref().map(Path::new)).map(|outcome| {
                        matches!(outcome, crate::project_workspace::OpenOutcome::Cancelled)
                    })
                }
                ProjectControl::Select { id } => pool.select(&id).map(|()| false),
                ProjectControl::Close { id } => {
                    if jobs.values().any(|work| work.project.project_id == id)
                        || pending_steers
                            .iter()
                            .any(|work| work.project.project_id == id)
                        || pending_inputs
                            .iter()
                            .any(|work| work.project.project_id == id)
                    {
                        Err("project has admitted work; cancel or wait before closing".into())
                    } else {
                        pool.close(&id).map(|()| false)
                    }
                }
            };
            let response = match result {
                Ok(cancelled) => {
                    replay.emission_project = Some(pool.active_context().clone());
                    if let Some(id) = &id {
                        replay
                            .request_projects
                            .insert(id.clone(), pool.active_context().clone());
                    }
                    StdioResponse::success(
                        id,
                        name,
                        Some(json!({"workspace": pool.workspace(), "cancelled": cancelled})),
                    )
                }
                Err(error) => StdioResponse::error_with_code(id, name, "project_error", error),
            };
            write_cached_versioned_response(output, response, request_version, replay)?;
        }
        Command::InputQueue(request) => {
            let result = match shared.try_lock() {
                Ok(mut agent) => Some(
                    agent
                        .input_queue_request(request)
                        .map_err(|e| e.to_string()),
                ),
                Err(_) if pending_inputs.len() >= 32 => {
                    Some(Err("input ticket capacity exceeded".into()))
                }
                Err(_) => match input_port.submit(request) {
                    Ok(ticket) => {
                        pending_inputs.push(PendingInputResponse {
                            project: project.clone(),
                            id: id.clone(),
                            version: request_version,
                            ticket,
                        });
                        None
                    }
                    Err(error) => Some(Err(error)),
                },
            };
            if let Some(result) = result {
                write_cached_versioned_response(
                    output,
                    input_response(id, result),
                    request_version,
                    replay,
                )?;
            }
        }
        Command::Slash { input } => {
            if crate::slash::resource_input_candidate(&input)
                || crate::slash::resource_control(&input).is_some()
                || input.trim() == "/compact"
            {
                let control = crate::slash::resource_control(&input)
                    .or_else(|| (input.trim() == "/compact").then_some("compact"));
                let (request, events, started_turn_id) = if control.is_some() {
                    AsyncRequest::resource_control(input)
                } else {
                    AsyncRequest::new(TurnInputRequest::new(input))
                };
                let job_id = match runner.try_submit(request.with_owner(shared, project)) {
                    Ok(job_id) => job_id,
                    Err(error) => {
                        write_runtime_rejection(
                            output,
                            id,
                            name.as_str(),
                            error,
                            request_version,
                            replay,
                        )?;
                        return Ok(());
                    }
                };
                jobs.insert(
                    job_id,
                    AsyncWork {
                        project: project.clone(),
                        id: id.clone(),
                        command: control.unwrap_or("prompt"),
                        version: request_version,
                        events,
                        turn_id: started_turn_id,
                    },
                );
                if let Some(id) = id {
                    request_to_job.insert(id, job_id);
                }
                return Ok(());
            }
            let parsed = match crate::slash::route_input(&input) {
                Ok(crate::slash::InputRoute::Slash(command)) => command,
                Ok(crate::slash::InputRoute::Prompt(_)) => {
                    write_cached_response(
                        output,
                        StdioResponse::error_with_code(
                            id,
                            name,
                            "invalid_command",
                            "command input must begin with `/`",
                        )
                        .for_version(request_version),
                        replay,
                    )?;
                    return Ok(());
                }
                Ok(crate::slash::InputRoute::UserShell(input)) => {
                    let (request, events, started_turn_id) = AsyncRequest::user_shell(input);
                    let job_id = match runner.try_submit(request.with_owner(shared, project)) {
                        Ok(job_id) => job_id,
                        Err(error) => {
                            write_runtime_rejection(
                                output,
                                id,
                                name.as_str(),
                                error,
                                request_version,
                                replay,
                            )?;
                            return Ok(());
                        }
                    };
                    jobs.insert(
                        job_id,
                        AsyncWork {
                            project: project.clone(),
                            id: id.clone(),
                            command: "user_shell",
                            version: request_version,
                            events,
                            turn_id: started_turn_id,
                        },
                    );
                    if let Some(request_id) = id {
                        request_to_job.insert(request_id, job_id);
                    }
                    return Ok(());
                }
                Err(error) => {
                    let special = unsupported_session_maintenance_parse_error(&error);
                    let code = if matches!(error, crate::slash::SlashError::RetiredCommand(_)) {
                        "retired_command"
                    } else if special.is_some() {
                        "unsupported_command"
                    } else {
                        "command_error"
                    };
                    let message = special.unwrap_or_else(|| error.to_string());
                    write_cached_response(
                        output,
                        StdioResponse::error_with_code(id, name, code, message)
                            .for_version(request_version),
                        replay,
                    )?;
                    return Ok(());
                }
            };
            let command_name = parsed.name();
            if let crate::slash::SlashCommand::Approve {
                id: approval_id,
                decision,
            } = parsed
            {
                let (decision, remember) = match decision {
                    crate::slash::ApproveDecision::Once => {
                        (crate::approval::ApprovalDecision::Allow, false)
                    }
                    crate::slash::ApproveDecision::Always => {
                        (crate::approval::ApprovalDecision::Allow, true)
                    }
                    crate::slash::ApproveDecision::Deny => {
                        (crate::approval::ApprovalDecision::Deny, false)
                    }
                };
                let Some(approval) = approval else {
                    write_cached_versioned_response(
                        output,
                        StdioResponse::error_with_code(
                            id,
                            command_name,
                            "approval_unavailable",
                            "no tool registry or approval coordinator is configured",
                        ),
                        request_version,
                        replay,
                    )?;
                    return Ok(());
                };
                match approval.respond_with_request(crate::approval::ApprovalResponse {
                    request_id: approval_id.clone(),
                    decision,
                    remember,
                    message: None,
                }) {
                    Ok(request) => write_cached_versioned_response(
                        output,
                        StdioResponse::success(
                            id,
                            command_name,
                            Some(json!({
                                "command": "approve",
                                "route": "local",
                                "accepted": true,
                                "approval_id": approval_id,
                                "policy_digest": request.policy_digest,
                                "lease_id": request.lease_id,
                                "decision": decision,
                                "remember": remember,
                            })),
                        ),
                        request_version,
                        replay,
                    )?,
                    Err(error) => write_cached_versioned_response(
                        output,
                        StdioResponse::error_with_code(
                            id,
                            command_name,
                            "approval_error",
                            error.to_string(),
                        ),
                        request_version,
                        replay,
                    )?,
                }
                return Ok(());
            }
            if matches!(
                &parsed,
                crate::slash::SlashCommand::Session {
                    action: crate::slash::SessionAction::New
                }
            ) {
                let busy_reasons: Vec<&str> = [
                    jobs.values()
                        .any(|work| work.project.project_id == project.project_id)
                        .then_some("active request"),
                    pending_inputs
                        .iter()
                        .any(|work| work.project.project_id == project.project_id)
                        .then_some("pending inputs"),
                    pending_steers
                        .iter()
                        .any(|work| work.project.project_id == project.project_id)
                        .then_some("pending steers"),
                ]
                .into_iter()
                .flatten()
                .collect();
                let busy = !busy_reasons.is_empty();
                if busy {
                    write_retryable_response(
                        output,
                        StdioResponse::error_with_code(
                            id,
                            command_name,
                            "agent_busy",
                            format!("new session blocked by: {}", busy_reasons.join(", ")),
                        )
                        .for_version(request_version),
                        replay,
                    )?;
                    return Ok(());
                }
                let plan = match pool.new_session_plan(
                    &project.project_id,
                    id.clone(),
                    fingerprint.clone(),
                    request_version,
                ) {
                    Ok(plan) => plan,
                    Err(error) => {
                        write_cached_versioned_response(
                            output,
                            StdioResponse::error_with_code(
                                id,
                                command_name,
                                "session_new_failed",
                                error,
                            ),
                            request_version,
                            replay,
                        )?;
                        return Ok(());
                    }
                };
                let (mut request, events, turn_id) = AsyncRequest::new(TurnInputRequest::new(""));
                request.turn = AsyncTurn::NewSession(plan);
                let job_id = match runner.try_submit(request.with_owner(shared, project)) {
                    Ok(job_id) => job_id,
                    Err(error) => {
                        write_runtime_rejection(
                            output,
                            id,
                            command_name,
                            error,
                            request_version,
                            replay,
                        )?;
                        return Ok(());
                    }
                };
                jobs.insert(
                    job_id,
                    AsyncWork {
                        project: project.clone(),
                        id: id.clone(),
                        command: "new",
                        version: request_version,
                        events,
                        turn_id,
                    },
                );
                if let Some(id) = id {
                    request_to_job.insert(id, job_id);
                }
                return Ok(());
            }
            let session_open = matches!(
                &parsed,
                crate::slash::SlashCommand::Session {
                    action: crate::slash::SessionAction::Open { .. }
                        | crate::slash::SessionAction::ResumeLast
                }
            );
            if session_open && (!jobs.is_empty() || !pending_steers.is_empty()) {
                write_retryable_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        command_name,
                        "agent_busy",
                        "session cannot be opened while requests are queued or running",
                    )
                    .for_version(request_version),
                    replay,
                )?;
                return Ok(());
            }
            // Local inspection belongs to the admitted project even while its
            // Agent is locked by a provider turn. The pool's captured cwd is
            // available without borrowing that Agent or falling back to cwd.
            let execution = if let crate::slash::SlashCommand::Diff { path } = &parsed {
                crate::slash_actions::diff_value_at(&project.cwd, path.as_deref())
                    .map(|mut data| {
                        if let Some(object) = data.as_object_mut() {
                            object.insert("route".into(), json!("local"));
                            object.insert("accepted".into(), json!(true));
                        }
                        SlashExecution::Response(data)
                    })
                    .map_err(|error| SlashDispatchError {
                        code: "diff_error",
                        message: error.to_string(),
                    })
            } else {
                match shared.try_lock() {
                    Ok(mut agent) => {
                        let commit = |session: &crate::session::SessionStore| {
                            pool.commit_resumed_session(&project.project_id, session)
                                .map_err(crate::core::AgentError::InvalidTurn)
                        };
                        match &parsed {
                            crate::slash::SlashCommand::Session {
                                action: crate::slash::SessionAction::Open { path },
                            } => open_session_path_with_commit(&mut agent, path, commit)
                                .map(SlashExecution::Response)
                                .map_err(|message| SlashDispatchError {
                                    code: "session_open_failed",
                                    message,
                                }),
                            crate::slash::SlashCommand::Session {
                                action: crate::slash::SessionAction::ResumeLast,
                            } => resume_last_session_view_with_commit(&mut agent, commit)
                                .map(SlashExecution::Response)
                                .map_err(|message| SlashDispatchError {
                                    code: "session_resume_failed",
                                    message,
                                }),
                            _ => execute_headless_slash(Some(&mut agent), parsed),
                        }
                    }
                    Err(_) => execute_headless_slash(None, parsed),
                }
            };
            match execution {
                Ok(SlashExecution::Response(data)) => {
                    let response =
                        slash_execution_response(id.clone(), command_name, data, request_version);
                    if session_open && response.success {
                        request_to_job.clear();
                        let agent = shared.lock().map_err(|_| event_mailbox_headless_error())?;
                        pool.refresh_owner_control(&project.project_id, &agent);
                        replay.emission_project = pool.context(&project.project_id).cloned();
                        if let Some(id) = &id {
                            replay.request_projects.insert(
                                id.clone(),
                                pool.context(&project.project_id)
                                    .expect("resumed owner")
                                    .clone(),
                            );
                        }
                        replay.reset_for_session(
                            agent.session(),
                            id.as_deref(),
                            *event_sequence,
                        )?;
                        *event_sequence = (*event_sequence).max(replay.next_sequence);
                    }
                    write_cached_response(output, response, replay)?;
                }
                Ok(SlashExecution::Cancel) => {
                    let target = jobs
                        .iter()
                        // `jobs` also retains queued follow-ups. Job IDs are
                        // monotonic, so the smallest live prompt/steer is the
                        // runtime's active request; HashMap iteration order
                        // must never decide which request `/cancel` stops.
                        .filter(|(_, work)| {
                            work.project.project_id == project.project_id
                                && (work.command == "prompt" || work.command == "steer")
                        })
                        .min_by_key(|(job_id, _)| job_id.get())
                        .map(|(job_id, _)| *job_id);
                    if let Some(target) = target {
                        match runner.try_cancel(target) {
                            Ok(()) => {
                                if let Some(approval) = approval {
                                    approval.emergency_cancel();
                                }
                                let _ = cancel_pending_steers_for_job(
                                    pending_steers,
                                    target,
                                    output,
                                    replay,
                                )?;
                                write_cached_response(
                                    output,
                                    StdioResponse::success(
                                        id,
                                        command_name,
                                        Some(json!({"cancel_requested": true})),
                                    )
                                    .for_version(request_version),
                                    replay,
                                )?
                            }
                            Err(error) => {
                                let (code, message) = runtime_error_details(error);
                                write_retryable_response(
                                    output,
                                    StdioResponse::error_with_code(id, command_name, code, message)
                                        .for_version(request_version),
                                    replay,
                                )?
                            }
                        }
                    } else {
                        write_cached_versioned_response(
                            output,
                            StdioResponse::error_with_code(
                                id,
                                command_name,
                                "unknown_request",
                                "no active request to cancel",
                            ),
                            request_version,
                            replay,
                        )?;
                    }
                }
                Ok(SlashExecution::Exit) => {
                    // The shutdown acknowledgement is emitted after the
                    // outer loop has drained admitted work. Emitting it here
                    // would let a client close the pipe before the prompt's
                    // terminal response arrives.
                    pending_shutdown.replace((id, command_name.to_owned(), request_version));
                    *stopping = true;
                }
                Err(error) => {
                    let response =
                        StdioResponse::error_with_code(id, command_name, error.code, error.message)
                            .for_version(request_version);
                    if error.code == "agent_busy" {
                        write_retryable_response(output, response, replay)?;
                    } else {
                        write_cached_response(output, response, replay)?;
                    }
                }
            }
        }
        Command::Resources { path } => {
            match collect_resource_snapshot_at(path.as_deref(), Path::new(&project.cwd)) {
                Ok(snapshot) => write_cached_versioned_response(
                    output,
                    StdioResponse::success(id, name, Some(serialized_resource_snapshot(snapshot)?)),
                    request_version,
                    replay,
                )?,
                Err(error) => write_cached_versioned_response(
                    output,
                    StdioResponse::error_with_code(id, name, "resource_error", error.to_string()),
                    request_version,
                    replay,
                )?,
            }
        }
        Command::Prompt {
            text,
            mode,
            expected_turn_id,
            attachments,
        } => {
            if request_in_flight(id.as_deref(), request_to_job, pending_steers) {
                write_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "duplicate_request_in_flight",
                        "request ID is already in flight",
                    )
                    .for_version(request_version),
                )?;
                return Ok(());
            }
            // Decide `mode` and `expected_turn_id` at admission against the
            // host's own view of this project's turn work. Deferring the
            // check to `Agent::submit` would queue a `start_if_idle` behind
            // the busy turn and then start it once idle, which is exactly
            // what the caller asked not to happen.
            let active = active_turn_job(jobs, project)?;
            let busy = active.is_some()
                || pending_steers
                    .iter()
                    .any(|pending| pending.project.project_id == project.project_id);
            if mode == crate::protocol::TurnMode::StartIfIdle && busy {
                write_retryable_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "not_idle",
                        "start_if_idle was refused because a turn is active",
                    )
                    .for_version(request_version),
                    replay,
                )?;
                return Ok(());
            }
            if let (Some(expected), Some((_, Some(active_turn_id)))) =
                (expected_turn_id.as_deref(), active.as_ref())
                && expected != active_turn_id
            {
                write_retryable_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "expected_turn_mismatch",
                        "expected turn does not match the active request",
                    )
                    .for_version(request_version),
                    replay,
                )?;
                return Ok(());
            }
            if mode == crate::protocol::TurnMode::Steer
                && attachments.is_empty()
                && let Some((job_id, active_turn_id)) = active
            {
                // An explicit steer while a turn runs takes the same
                // cancel-and-reissue path as the `steer` command instead of
                // queueing behind the turn it was meant to redirect.
                enqueue_pending_steer(
                    pending_steers,
                    PendingSteer {
                        owner: Arc::clone(shared),
                        project: project.clone(),
                        id,
                        command: "prompt",
                        version: request_version,
                        text,
                        expected_turn_id,
                        target_job: job_id,
                        cancel_sent: false,
                        superseded_turn_id: active_turn_id,
                    },
                    output,
                    replay,
                )?;
                return Ok(());
            }
            let request = TurnInputRequest {
                message: text,
                expected_turn_id,
                mode,
                attachments,
            };
            let (request, events, started_turn_id) = AsyncRequest::new(request);
            let job_id = match runner.try_submit(request.with_owner(shared, project)) {
                Ok(job_id) => job_id,
                Err(error) => {
                    write_runtime_rejection(
                        output,
                        id,
                        name.as_str(),
                        error,
                        request_version,
                        replay,
                    )?;
                    return Ok(());
                }
            };
            jobs.insert(
                job_id,
                AsyncWork {
                    project: project.clone(),
                    id: id.clone(),
                    command: "prompt",
                    version: request_version,
                    events,
                    turn_id: started_turn_id,
                },
            );
            if let Some(request_id) = id.clone() {
                request_to_job.insert(request_id, job_id);
            }
        }
        Command::Steer {
            text,
            expected_turn_id,
        } => {
            if request_in_flight(id.as_deref(), request_to_job, pending_steers) {
                write_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "duplicate_request_in_flight",
                        "request ID is already in flight",
                    )
                    .for_version(request_version),
                )?;
                return Ok(());
            }
            let active = active_turn_job(jobs, project)?;
            if let Some((job_id, active_turn_id)) = active {
                if expected_turn_id.as_deref().is_some_and(|expected| {
                    active_turn_id
                        .as_deref()
                        .is_some_and(|active| expected != active)
                }) {
                    write_retryable_response(
                        output,
                        StdioResponse::error_with_code(
                            id,
                            name,
                            "expected_turn_mismatch",
                            "expected turn does not match the active request",
                        )
                        .for_version(request_version),
                        replay,
                    )?;
                    return Ok(());
                }
                // Defer cancellation and reissue until the original worker
                // has published its turn ID.  This closes the admission
                // race between `RuntimeEvent::Started` and `Agent::submit`.
                enqueue_pending_steer(
                    pending_steers,
                    PendingSteer {
                        owner: Arc::clone(shared),
                        project: project.clone(),
                        id,
                        command: "steer",
                        version: request_version,
                        text,
                        expected_turn_id,
                        target_job: job_id,
                        cancel_sent: false,
                        superseded_turn_id: active_turn_id,
                    },
                    output,
                    replay,
                )?;
                return Ok(());
            }
            {
                let request = TurnInputRequest {
                    message: text,
                    expected_turn_id,
                    mode: crate::protocol::TurnMode::Steer,
                    attachments: Vec::new(),
                };
                let (request, events, started_turn_id) = AsyncRequest::new(request);
                let job_id = match runner.try_submit(request.with_owner(shared, project)) {
                    Ok(job_id) => job_id,
                    Err(error) => {
                        write_runtime_rejection(
                            output,
                            id,
                            name.as_str(),
                            error,
                            request_version,
                            replay,
                        )?;
                        return Ok(());
                    }
                };
                jobs.insert(
                    job_id,
                    AsyncWork {
                        project: project.clone(),
                        id: id.clone(),
                        command: "steer",
                        version: request_version,
                        events,
                        turn_id: started_turn_id,
                    },
                );
                if let Some(request_id) = id {
                    request_to_job.insert(request_id, job_id);
                }
            }
        }
        Command::Cancel { target_id } => {
            let foreign = request_to_job
                .get(&target_id)
                .and_then(|id| jobs.get(id))
                .is_some_and(|work| work.project.project_id != project.project_id)
                || pending_steers.iter().any(|work| {
                    work.id.as_deref() == Some(target_id.as_str())
                        && work.project.project_id != project.project_id
                });
            if foreign {
                write_cached_versioned_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "project_mismatch",
                        "target request belongs to another project",
                    ),
                    request_version,
                    replay,
                )?;
                return Ok(());
            }

            if cancel_pending_steer_by_id(pending_steers, &target_id, output, replay)? {
                write_cached_versioned_response(
                    output,
                    StdioResponse::success(
                        id,
                        name,
                        Some(json!({
                            "target_id": target_id,
                            "cancel_requested": true,
                            "deferred": true,
                        })),
                    ),
                    request_version,
                    replay,
                )?;
                return Ok(());
            }
            let Some(job_id) = request_to_job.get(&target_id).copied() else {
                write_cached_versioned_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "unknown_request",
                        "target request is not running",
                    ),
                    request_version,
                    replay,
                )?;
                return Ok(());
            };
            match runner.try_cancel(job_id) {
                Ok(()) => {
                    let _ = cancel_pending_steers_for_job(pending_steers, job_id, output, replay)?;
                    write_cached_versioned_response(
                        output,
                        StdioResponse::success(
                            id.clone(),
                            name,
                            Some(json!({ "target_id": target_id, "cancel_requested": true })),
                        ),
                        request_version,
                        replay,
                    )?
                }
                Err(error) => {
                    write_runtime_rejection(
                        output,
                        id,
                        name.as_str(),
                        error,
                        request_version,
                        replay,
                    )?;
                }
            }
        }
        Command::Checkpoint(ref request) => match shared.try_lock() {
            Ok(agent) => write_cached_versioned_response(
                output,
                checkpoint_response(&agent, request, id, name, replay)?,
                request_version,
                replay,
            )?,
            Err(_) => write_retryable_response(
                output,
                StdioResponse::error_with_code(
                    id,
                    name,
                    "agent_busy",
                    "checkpoint inspection requires the session owner",
                )
                .for_version(request_version),
                replay,
            )?,
        },
        Command::Mailbox(ref request) => match shared.try_lock() {
            Ok(mut agent) => write_cached_versioned_response(
                output,
                mailbox_response(&mut agent, request, id, name),
                request_version,
                replay,
            )?,
            Err(_) => write_retryable_response(
                output,
                StdioResponse::error_with_code(
                    id,
                    name,
                    "agent_busy",
                    "mailbox command requires the session owner",
                )
                .for_version(request_version),
                replay,
            )?,
        },
        Command::UserShell(_) => {
            let input = match command {
                Command::UserShell(request) => request.input,
                _ => unreachable!(),
            };
            if request_in_flight(id.as_deref(), request_to_job, pending_steers) {
                write_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "duplicate_request_in_flight",
                        "request ID is already in flight",
                    )
                    .for_version(request_version),
                )?;
                return Ok(());
            }
            let (request, events, started_turn_id) = AsyncRequest::user_shell(input);
            let job_id = match runner.try_submit(request.with_owner(shared, project)) {
                Ok(job_id) => job_id,
                Err(error) => {
                    write_runtime_rejection(
                        output,
                        id,
                        name.as_str(),
                        error,
                        request_version,
                        replay,
                    )?;
                    return Ok(());
                }
            };
            jobs.insert(
                job_id,
                AsyncWork {
                    project: project.clone(),
                    id: id.clone(),
                    command: "user_shell",
                    version: request_version,
                    events,
                    turn_id: started_turn_id,
                },
            );
            if let Some(request_id) = id {
                request_to_job.insert(request_id, job_id);
            }
        }
        Command::Status => match shared.try_lock() {
            Ok(agent) => write_cached_versioned_response(
                output,
                StdioResponse::success(id, name, Some(serialized_agent_snapshot(&agent)?)),
                request_version,
                replay,
            )?,
            Err(_) => write_cached_versioned_response(
                output,
                StdioResponse::success(
                    id,
                    name,
                    Some(json!({
                        "phase": "running",
                        "busy": true,
                        "capabilities": crate::protocol::CAPABILITIES,
                    })),
                ),
                request_version,
                replay,
            )?,
        },
        Command::Shutdown => {
            if let Some(approval) = approval {
                approval.emergency_cancel();
            }
            // Shutdown is an explicit cancellation boundary. Report that the
            // close was accepted; the outer loop then drains every admitted
            // job to a terminal response before the process exits.
            // Keep the acknowledgement until `RuntimeEvent::Closed` so a
            // client can safely treat it as proof that all prior requests
            // have reached their terminal response.
            pending_shutdown.replace((id, name, request_version));
            *stopping = true;
        }
        Command::Approve {
            approval_id,
            decision,
            remember,
        } => {
            let Some(approval) = approval else {
                write_cached_versioned_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "approval_unavailable",
                        "no approval coordinator is configured",
                    ),
                    request_version,
                    replay,
                )?;
                return Ok(());
            };
            match approval.respond_with_request(crate::approval::ApprovalResponse {
                request_id: approval_id.clone(),
                decision,
                remember,
                message: None,
            }) {
                Ok(request) => write_cached_versioned_response(
                    output,
                    StdioResponse::success(
                        id,
                        name,
                        Some(
                            json!({"approval_id": approval_id, "accepted": true, "policy_digest": request.policy_digest, "lease_id": request.lease_id}),
                        ),
                    ),
                    request_version,
                    replay,
                )?,
                Err(error) => write_cached_versioned_response(
                    output,
                    StdioResponse::error_with_code(id, name, "approval_error", error.to_string()),
                    request_version,
                    replay,
                )?,
            }
        }
        Command::Resume {
            path: None,
            from_sequence: Some(from_sequence),
        } => {
            let report = replay.replay_from(from_sequence, output)?;
            let response = replay.project_response(
                StdioResponse::success(
                    id.clone(),
                    name,
                    Some(json!({
                        "from_sequence": from_sequence,
                        "replayed": report.replayed,
                        "replay_gap": report.gap,
                        "first_available_sequence": report.first_available,
                        "last_available_sequence": report.last_available,
                        "next_sequence": *event_sequence,
                    })),
                )
                .for_version(request_version),
            );
            write_response(output, response)?;
            // Resume is a read operation whose observable result includes
            // the event suffix written above. Do not cache only its summary
            // line: an identical retry must be able to request the suffix
            // again rather than receiving a misleading response-only replay.
            replay.release(id.as_deref())?;
        }
        Command::Resume {
            path: Some(path),
            from_sequence: None,
        } => {
            if !jobs.is_empty() || !pending_steers.is_empty() {
                write_retryable_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "agent_busy",
                        "session cannot be switched while a turn is running",
                    )
                    .for_version(request_version),
                    replay,
                )?;
                return Ok(());
            }
            let Some(mut agent) = shared.try_lock().ok() else {
                write_retryable_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "agent_busy",
                        "session cannot be switched while the agent is busy",
                    )
                    .for_version(request_version),
                    replay,
                )?;
                return Ok(());
            };
            let path = match validate_existing_session_path(&path) {
                Ok(path) => path,
                Err(message) => {
                    write_cached_versioned_response(
                        output,
                        StdioResponse::error_with_code(id, name, "session_path_denied", message)
                            .for_version(request_version),
                        request_version,
                        replay,
                    )?;
                    return Ok(());
                }
            };
            match agent.resume_session_with_commit(path, |session| {
                pool.commit_resumed_session(&project.project_id, session)
                    .map_err(crate::core::AgentError::InvalidTurn)
            }) {
                Ok(()) => {
                    agent.take_events();
                    pool.refresh_owner_control(&project.project_id, &agent);
                    replay.emission_project = Some(pool.active_context().clone());
                    if let Some(id) = &id {
                        replay
                            .request_projects
                            .insert(id.clone(), pool.active_context().clone());
                    }
                    request_to_job.clear();
                    replay.reset_for_session(agent.session(), id.as_deref(), *event_sequence)?;
                    *event_sequence = (*event_sequence).max(replay.next_sequence);
                    write_cached_versioned_response(
                        output,
                        StdioResponse::success(id, name, Some(serialized_agent_snapshot(&agent)?)),
                        request_version,
                        replay,
                    )?;
                }
                Err(error) => write_cached_versioned_response(
                    output,
                    StdioResponse::error_with_code(id, name, error.code(), error.to_string()),
                    request_version,
                    replay,
                )?,
            }
        }
        other @ (Command::Connection(_) | Command::Handoff { .. } | Command::Resume { .. }) => {
            match shared.try_lock() {
                Ok(mut agent) => {
                    handle_command(
                        &mut agent,
                        id,
                        other,
                        output,
                        event_sequence,
                        replay,
                        request_version,
                    )?;
                }
                Err(_) => write_retryable_response(
                    output,
                    StdioResponse::error_with_code(
                        id,
                        name,
                        "agent_busy",
                        "command cannot run while a turn owns the session",
                    )
                    .for_version(request_version),
                    replay,
                )?,
            }
        }
    }
    Ok(())
}

/// Turn deferred steer intents into a cancel/reissue pair once the original
/// job has a durable turn ID.  Cancellation and the replacement submission
/// use the same FIFO runtime channel, so the worker cannot start the reissue
/// before it has observed the cancellation request.  If either channel is
/// temporarily full the intent stays in this queue instead of being dropped
/// or surfacing a misleading `no_active_turn` error.
#[allow(clippy::too_many_arguments)]
fn promote_pending_steers<W, F>(
    runner: &crate::runtime::BackgroundRunner<AsyncRequest, AsyncProcessResult, AgentError, F>,
    jobs: &mut HashMap<crate::runtime::JobId, AsyncWork>,
    request_to_job: &mut HashMap<String, crate::runtime::JobId>,
    pending_steers: &mut VecDeque<PendingSteer>,
    output: &mut W,
    replay: &mut ReplayState,
    stopping: bool,
) -> Result<(), HeadlessError>
where
    W: Write,
    F: Fn(
            AsyncRequest,
            crate::runtime::CancellationToken,
        ) -> Result<AsyncProcessResult, AgentError>
        + Send
        + Sync
        + 'static,
{
    // Process only the requests present at entry.  A failed `try_submit` is
    // requeued for the next scheduler tick and must not spin indefinitely in
    // one call when the command channel remains full.
    let attempts = pending_steers.len();
    for _ in 0..attempts {
        let Some(mut pending) = pending_steers.pop_front() else {
            break;
        };
        replay.emission_project = Some(pending.project.clone());
        if stopping {
            write_cached_versioned_response(
                output,
                StdioResponse::error_with_code(
                    pending.id,
                    pending.command,
                    "runtime_closed",
                    "steer was discarded while shutting down",
                ),
                pending.version,
                replay,
            )?;
            continue;
        }

        let active_turn_id = jobs
            .get(&pending.target_job)
            .map(|work| {
                work.turn_id
                    .lock()
                    .map(|turn_id| turn_id.clone())
                    .map_err(|_| event_mailbox_headless_error())
            })
            .transpose()?
            .flatten();
        if let Some(turn_id) = active_turn_id {
            if pending
                .expected_turn_id
                .as_deref()
                .is_some_and(|expected| expected != turn_id)
            {
                write_cached_versioned_response(
                    output,
                    StdioResponse::error_with_code(
                        pending.id,
                        pending.command,
                        "expected_turn_mismatch",
                        "expected turn does not match the active request",
                    ),
                    pending.version,
                    replay,
                )?;
                continue;
            }
            pending.superseded_turn_id = Some(turn_id);
        }

        if jobs.contains_key(&pending.target_job) {
            // Do not cancel before the original admission publishes its
            // turn ID.  Cancelling in this narrow window can make the worker
            // return before `Agent::submit`, which would leave no durable
            // parent for a reissue.  The next scheduler tick retries after
            // the ID becomes visible.
            if pending.superseded_turn_id.is_none() {
                enqueue_pending_steer(pending_steers, pending, output, replay)?;
                continue;
            }
            if !pending.cancel_sent {
                match runner.try_cancel(pending.target_job) {
                    Ok(()) => pending.cancel_sent = true,
                    Err(crate::runtime::SubmitError::QueueFull) => {
                        enqueue_pending_steer(pending_steers, pending, output, replay)?;
                        continue;
                    }
                    Err(
                        crate::runtime::SubmitError::Closed
                        | crate::runtime::SubmitError::SpawnFailed,
                    ) => {
                        write_cached_versioned_response(
                            output,
                            StdioResponse::error_with_code(
                                pending.id,
                                pending.command,
                                "runtime_closed",
                                "runtime closed before steer cancellation was admitted",
                            ),
                            pending.version,
                            replay,
                        )?;
                        continue;
                    }
                }
            }
        }

        if let Some(superseded_turn_id) = pending.superseded_turn_id.clone() {
            let (request, events, started_turn_id) =
                AsyncRequest::reissue(pending.text.clone(), superseded_turn_id);
            match runner.try_submit(request.with_owner(&pending.owner, &pending.project)) {
                Ok(job_id) => {
                    jobs.insert(
                        job_id,
                        AsyncWork {
                            project: pending.project.clone(),
                            id: pending.id.clone(),
                            command: pending.command,
                            version: pending.version,
                            events,
                            turn_id: started_turn_id,
                        },
                    );
                    if let Some(request_id) = pending.id {
                        request_to_job.insert(request_id, job_id);
                    }
                }
                Err(crate::runtime::SubmitError::QueueFull) => {
                    // Keep the captured ID: the cancellation may already have
                    // been consumed by the worker while the command queue was
                    // full for the replacement request.
                    enqueue_pending_steer(pending_steers, pending, output, replay)?;
                }
                Err(
                    crate::runtime::SubmitError::Closed | crate::runtime::SubmitError::SpawnFailed,
                ) => {
                    write_cached_versioned_response(
                        output,
                        StdioResponse::error_with_code(
                            pending.id,
                            pending.command,
                            "runtime_closed",
                            "runtime closed before steer reissue was admitted",
                        ),
                        pending.version,
                        replay,
                    )?;
                }
            }
        } else {
            // If the original completed before its turn ID became visible,
            // retain explicit steer semantics. A steer must never silently
            // become a new prompt after the active turn has gone idle; the
            // agent will return a typed `no_active_turn` submission instead.
            let request = TurnInputRequest {
                message: pending.text.clone(),
                expected_turn_id: pending.expected_turn_id.clone(),
                mode: crate::protocol::TurnMode::Steer,
                attachments: Vec::new(),
            };
            let (request, events, started_turn_id) = AsyncRequest::new(request);
            match runner.try_submit(request.with_owner(&pending.owner, &pending.project)) {
                Ok(job_id) => {
                    jobs.insert(
                        job_id,
                        AsyncWork {
                            project: pending.project.clone(),
                            id: pending.id.clone(),
                            command: pending.command,
                            version: pending.version,
                            events,
                            turn_id: started_turn_id,
                        },
                    );
                    if let Some(request_id) = pending.id {
                        request_to_job.insert(request_id, job_id);
                    }
                }
                Err(crate::runtime::SubmitError::QueueFull) => {
                    enqueue_pending_steer(pending_steers, pending, output, replay)?;
                }
                Err(
                    crate::runtime::SubmitError::Closed | crate::runtime::SubmitError::SpawnFailed,
                ) => {
                    write_cached_versioned_response(
                        output,
                        StdioResponse::error_with_code(
                            pending.id,
                            pending.command,
                            "runtime_closed",
                            "runtime closed before steer was admitted",
                        ),
                        pending.version,
                        replay,
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
enum SlashExecution {
    Response(serde_json::Value),
    Cancel,
    Exit,
}

/// Turn a slash dispatcher projection into a terminal wire response. A
/// parsed-but-unowned command carries `accepted:false` in its local
/// projection; that is an operation failure, not a successful command. Keep
/// the action and owner message in the typed error while deliberately omitting
/// arbitrary arguments (which may contain filesystem paths or secrets).
fn slash_execution_response(
    id: Option<String>,
    command: impl Into<String>,
    data: serde_json::Value,
    version: u16,
) -> StdioResponse {
    let command = command.into();
    if data.get("accepted").and_then(serde_json::Value::as_bool) == Some(false)
        && data["request_accepted"] != true
    {
        let action = data
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("request");
        let message = data
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("command is not executable in this host");
        return StdioResponse::error_with_code(
            id,
            command.clone(),
            "unsupported_command",
            format!("{command} {action}: {message}"),
        )
        .for_version(version);
    }
    StdioResponse::success(id, command, Some(data)).for_version(version)
}

/// Preserve the control-plane classification used by older clients when a
/// session maintenance command is syntactically recognized but lacks the
/// explicit source/destination pair.  The parser remains strict (so a host
/// cannot accidentally mutate the active session), while the transport
/// reports this as an unowned/unsupported maintenance operation rather than
/// leaking a path-bearing parser diagnostic.
fn unsupported_session_maintenance_parse_error(error: &crate::slash::SlashError) -> Option<String> {
    match error {
        crate::slash::SlashError::MissingSessionPath { action }
            if matches!(*action, "fork" | "export" | "import") =>
        {
            Some(format!("session {action} requires source and destination"))
        }
        _ => None,
    }
}

#[derive(Debug)]
struct SlashDispatchError {
    code: &'static str,
    message: String,
}

fn headless_layout_action(
    action: crate::slash::LayoutAction,
) -> Result<SlashExecution, SlashDispatchError> {
    use crate::synergy::bento::TabId;
    let paths = crate::config::ConfigPaths::discover().map_err(|error| SlashDispatchError {
        code: "layout_error",
        message: error.to_string(),
    })?;
    let tab = match &action {
        crate::slash::LayoutAction::Show { tab }
        | crate::slash::LayoutAction::Preset { tab }
        | crate::slash::LayoutAction::Reset { tab } => tab.unwrap_or(TabId::Project),
        crate::slash::LayoutAction::Save => TabId::Project,
    };
    let mut model =
        crate::config::load_layout(&paths, None, tab).map_err(|error| SlashDispatchError {
            code: "layout_error",
            message: error.to_string(),
        })?;
    let changed = match action {
        crate::slash::LayoutAction::Show { .. } => false,
        crate::slash::LayoutAction::Preset { .. } | crate::slash::LayoutAction::Reset { .. } => {
            model.reset();
            crate::config::reset_layout(&paths, None, tab).map_err(|error| SlashDispatchError {
                code: "layout_error",
                message: error.to_string(),
            })?
        }
        crate::slash::LayoutAction::Save => crate::config::save_layout(&paths, None, &model)
            .map_err(|error| SlashDispatchError {
                code: "layout_error",
                message: error.to_string(),
            })?,
    };
    Ok(SlashExecution::Response(json!({
        "command": "layout", "route": "local", "accepted": true,
        "tab": tab, "changed": changed, "action": action,
        "layout": {"ratios": model.ratios, "focused": model.focused, "collapsed": model.collapsed}
    })))
}

fn headless_pane_action(
    action: crate::slash::PaneAction,
) -> Result<SlashExecution, SlashDispatchError> {
    use crate::synergy::bento::TabId;
    let paths = crate::config::ConfigPaths::discover().map_err(|error| SlashDispatchError {
        code: "pane_error",
        message: error.to_string(),
    })?;
    let tab = TabId::Project;
    let mut model =
        crate::config::load_layout(&paths, None, tab).map_err(|error| SlashDispatchError {
            code: "pane_error",
            message: error.to_string(),
        })?;
    let changed = match action {
        crate::slash::PaneAction::Show => false,
        crate::slash::PaneAction::Focus { pane } => {
            if !model
                .preset()
                .panes
                .iter()
                .any(|spec| spec.id == pane && !spec.optional)
            {
                return Err(SlashDispatchError {
                    code: "pane_unavailable",
                    message: format!("pane `{pane}` is unavailable"),
                });
            }
            model.set_focused(Some(pane));
            true
        }
        crate::slash::PaneAction::Collapse { pane } => {
            if !model
                .preset()
                .panes
                .iter()
                .any(|spec| spec.id == pane && !spec.optional)
            {
                return Err(SlashDispatchError {
                    code: "pane_unavailable",
                    message: format!("pane `{pane}` is unavailable"),
                });
            }
            model.set_collapsed(pane, true);
            true
        }
        crate::slash::PaneAction::Expand { pane } => {
            if !model
                .preset()
                .panes
                .iter()
                .any(|spec| spec.id == pane && !spec.optional)
            {
                return Err(SlashDispatchError {
                    code: "pane_unavailable",
                    message: format!("pane `{pane}` is unavailable"),
                });
            }
            model.set_collapsed(pane, false);
            true
        }
        crate::slash::PaneAction::Toggle { pane } => {
            if !model
                .preset()
                .panes
                .iter()
                .any(|spec| spec.id == pane && !spec.optional)
            {
                return Err(SlashDispatchError {
                    code: "pane_unavailable",
                    message: format!("pane `{pane}` is unavailable"),
                });
            }
            model.toggle_collapsed(pane);
            true
        }
    };
    if changed {
        crate::config::save_layout(&paths, None, &model).map_err(|error| SlashDispatchError {
            code: "pane_error",
            message: error.to_string(),
        })?;
    }
    Ok(SlashExecution::Response(json!({
        "command": "pane", "route": "local", "accepted": true,
        "tab": tab, "changed": changed, "action": action,
        "layout": {"focused": model.focused, "collapsed": model.collapsed}
    })))
}

/// Resolve a slash approval through the agent-owned coordinator.  This adapter
/// is shared with the TUI so both transports use the same durable, fail-closed
/// owner rather than acknowledging a parsed command without taking action.
pub fn respond_to_slash_approval(
    agent: &mut Agent,
    id: &str,
    decision: crate::slash::ApproveDecision,
) -> Result<serde_json::Value, String> {
    let (decision, remember) = match decision {
        crate::slash::ApproveDecision::Once => (crate::approval::ApprovalDecision::Allow, false),
        crate::slash::ApproveDecision::Always => (crate::approval::ApprovalDecision::Allow, true),
        crate::slash::ApproveDecision::Deny => (crate::approval::ApprovalDecision::Deny, false),
    };
    let request = agent
        .respond_to_approval(crate::approval::ApprovalResponse {
            request_id: id.to_owned(),
            decision,
            remember,
            message: None,
        })
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "command": "approve",
        "route": "local",
        "accepted": true,
        "approval_id": request.request_id,
        "turn_id": request.turn_id,
        "call_id": request.call_id,
        "tool": request.tool,
        "side_effect": request.side_effect,
        "policy_digest": request.policy_digest,
        "lease_id": request.lease_id,
        "decision": decision,
        "remember": remember,
    }))
}

/// User-facing `/approval` spelling for a configured policy mode. Modes that
/// `/approval` cannot select are reported by their policy name.
pub fn approval_mode_label(mode: crate::approval::ApprovalMode) -> String {
    use crate::approval::ApprovalMode as M;
    match mode {
        M::ReadOnly => "ask".into(),
        M::Always => "always".into(),
        M::Never => "never".into(),
        other => serde_json::to_value(other)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{other:?}")),
    }
}

/// Execute the transport-independent portion of a slash command.  Commands
/// that inspect mutable agent state require a lock; view/runtime acknowledgements
/// deliberately do not, so they remain usable while a provider turn is busy.
fn execute_headless_slash(
    agent: Option<&mut Agent>,
    command: crate::slash::SlashCommand,
) -> Result<SlashExecution, SlashDispatchError> {
    use crate::slash::SlashCommand;

    match command {
        SlashCommand::Project { action } => Ok(SlashExecution::Response(
            json!({ "command": "project", "action": action }),
        )),
        SlashCommand::Yolo { enabled } => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "yolo command cannot run while the agent is busy".into(),
                });
            };
            let mut policy = agent.configured_approval_policy().unwrap_or_default();
            // No argument toggles the current posture, as `/help yolo` says.
            let enabled = enabled.unwrap_or(policy.mode != crate::approval::ApprovalMode::Never);
            policy.mode = if enabled {
                crate::approval::ApprovalMode::Never
            } else {
                crate::approval::ApprovalMode::ReadOnly
            };
            agent.set_approval_policy(policy);
            Ok(SlashExecution::Response(
                json!({ "command": "yolo", "enabled": enabled }),
            ))
        }
        SlashCommand::Approval { mode } => {
            let mode = mode.map(|mode| mode.to_ascii_lowercase());
            if let Some(mode) = &mode
                && !matches!(mode.as_str(), "ask" | "always" | "never")
            {
                return Err(SlashDispatchError {
                    code: "invalid_approval_mode",
                    message: "approval mode must be ask, always, or never".into(),
                });
            }
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "approval command cannot run while the agent is busy".into(),
                });
            };
            let mut policy = agent.configured_approval_policy().unwrap_or_default();
            let Some(mode) = mode else {
                // Display only: an omitted mode never changes the policy.
                return Ok(SlashExecution::Response(json!({
                    "command": "approval",
                    "mode": approval_mode_label(policy.mode),
                    "policy_mode": policy.mode,
                    "changed": false,
                })));
            };
            policy.mode = match mode.as_str() {
                "ask" => crate::approval::ApprovalMode::ReadOnly,
                "always" => crate::approval::ApprovalMode::Always,
                _ => crate::approval::ApprovalMode::Never,
            };
            agent.set_approval_policy(policy);
            Ok(SlashExecution::Response(
                json!({ "command": "approval", "mode": mode, "changed": true }),
            ))
        }
        SlashCommand::Reasoning { level } => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "reasoning command cannot run while the agent is busy".into(),
                });
            };
            if let Some(level) = level {
                agent
                    .set_reasoning_effort((level != "default").then_some(level))
                    .map_err(|error| SlashDispatchError {
                        code: "reasoning_error",
                        message: error.to_string(),
                    })?;
            }
            let choices = agent
                .reasoning_choices()
                .map_err(|error| SlashDispatchError {
                    code: "reasoning_error",
                    message: error.to_string(),
                })?;
            Ok(SlashExecution::Response(json!({
                "command": "reasoning",
                "reasoning_effort": agent.reasoning_effort(),
                "choices": choices,
            })))
        }
        SlashCommand::Help { topic } => {
            let text = crate::slash::help(topic.as_deref()).ok_or_else(|| SlashDispatchError {
                code: "unknown_help_topic",
                message: "unknown help topic; use /help for available commands".into(),
            })?;
            Ok(SlashExecution::Response(json!({
                "command": "help",
                "text": text,
            })))
        }
        SlashCommand::Model { name } => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "model command cannot run while the agent is busy".into(),
                });
            };
            if let Some(name) = name {
                agent
                    .set_model(Some(name.clone()))
                    .map_err(|error| SlashDispatchError {
                        code: "model_error",
                        message: error.to_string(),
                    })?;
            }
            Ok(SlashExecution::Response(json!({
                "command": "model",
                "model": agent.snapshot().model,
            })))
        }
        SlashCommand::Models => {
            let agent = agent.ok_or_else(|| SlashDispatchError {
                code: "agent_required",
                message: "models requires an Agent".into(),
            })?;
            let value =
                crate::slash_actions::models_value(agent).map_err(|error| SlashDispatchError {
                    code: "model_catalog_error",
                    message: error.to_string(),
                })?;
            Ok(SlashExecution::Response(value))
        }
        SlashCommand::Doctor => {
            let value = crate::config::doctor_value(None).map_err(|error| SlashDispatchError {
                code: "doctor_error",
                message: error.to_string(),
            })?;
            Ok(SlashExecution::Response(value))
        }
        SlashCommand::Status => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "status snapshot is temporarily unavailable".into(),
                });
            };
            Ok(SlashExecution::Response(
                serialized_agent_snapshot(agent).map_err(|error| SlashDispatchError {
                    code: "serialization_error",
                    message: error.to_string(),
                })?,
            ))
        }
        SlashCommand::History { limit } => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "history is temporarily unavailable while the agent is busy".into(),
                });
            };
            let limit = limit.unwrap_or(20).clamp(1, 128);
            let turns = agent.history();
            let start = turns.len().saturating_sub(limit);
            let entries = turns[start..]
                .iter()
                .map(|turn| {
                    json!({
                        "id": turn.id,
                        "role": turn.role,
                        "content": bound_slash_text(&turn.content, 4096),
                    })
                })
                .collect::<Vec<_>>();
            Ok(SlashExecution::Response(json!({
                "command": "history",
                "entries": entries,
            })))
        }
        SlashCommand::Resources { path } => {
            match collect_resource_snapshot_at(path.as_deref(), &owner_workspace(agent.as_deref())?)
            {
                Ok(snapshot) => Ok(SlashExecution::Response(json!({
                    "command": "resources",
                    "accepted": true,
                    "snapshot": serialized_resource_snapshot(snapshot).map_err(|error| {
                        SlashDispatchError {
                            code: "serialization_error",
                            message: error.to_string(),
                        }
                    })?,
                }))),
                Err(error) => Err(SlashDispatchError {
                    code: "resource_error",
                    message: error.to_string(),
                }),
            }
        }
        SlashCommand::Layout { action } => headless_layout_action(action),
        SlashCommand::Pane { action } => headless_pane_action(action),
        SlashCommand::Dashboard => Ok(SlashExecution::Response(json!({
            "command": "dashboard",
            "tui_only": true,
        }))),
        SlashCommand::Ssh { action } => Ok(SlashExecution::Response(json!({
            "command": "ssh",
            "action": action.unwrap_or_else(|| "status".into()),
            "tui_only": true,
        }))),
        SlashCommand::Clear => Ok(SlashExecution::Response(json!({
            "command": "clear",
            "cleared": true,
            "durable_session": true,
        }))),
        SlashCommand::Trajectory => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "trajectory is temporarily unavailable while the agent is busy".into(),
                });
            };
            let history = agent
                .selected_history()
                .map_err(|error| SlashDispatchError {
                    code: "session_error",
                    message: error.to_string(),
                })?;
            let trajectory = crate::trajectory::Trajectory::from_turns(&history, None);
            Ok(SlashExecution::Response(trajectory.summary_json()))
        }
        SlashCommand::Cancel => Ok(SlashExecution::Cancel),
        SlashCommand::Exit => Ok(SlashExecution::Exit),
        SlashCommand::Session { action } => match action {
            crate::slash::SessionAction::New => Err(SlashDispatchError {
                code: "session_new_owner_required",
                message: "new session requires the asynchronous durable project owner".into(),
            }),
            crate::slash::SessionAction::List => session_lifecycle_view(
                &crate::slash::SessionAction::List,
                agent.as_deref().map(|value| value.session().path()),
            )
            .map(SlashExecution::Response)
            .map_err(|message| SlashDispatchError {
                code: "session_list_failed",
                message,
            }),
            crate::slash::SessionAction::Search { query } => {
                let directory = agent
                    .as_deref()
                    .and_then(|value| value.session().path().parent())
                    .ok_or_else(|| SlashDispatchError {
                        code: "session_search_owner",
                        message: "session search requires an active session owner".into(),
                    })?;
                session_search_view_in(directory, &query)
                    .map(SlashExecution::Response)
                    .map_err(|message| SlashDispatchError {
                        code: "session_search_failed",
                        message,
                    })
            }
            crate::slash::SessionAction::Open { path } => {
                let Some(agent) = agent else {
                    return Err(SlashDispatchError {
                        code: "agent_busy",
                        message: "session cannot be opened while the agent is busy".into(),
                    });
                };
                open_session_path(agent, &path)
                    .map(SlashExecution::Response)
                    .map_err(|message| SlashDispatchError {
                        code: "session_open_failed",
                        message,
                    })
            }
            crate::slash::SessionAction::ResumeLast => {
                let Some(agent) = agent else {
                    return Err(SlashDispatchError {
                        code: "agent_busy",
                        message: "session resume-last requires the session owner".into(),
                    });
                };
                resume_last_session_view(agent)
                    .map(SlashExecution::Response)
                    .map_err(|message| SlashDispatchError {
                        code: "session_resume_failed",
                        message,
                    })
            }
            action @ (crate::slash::SessionAction::Agents
            | crate::slash::SessionAction::Inspect { .. }
            | crate::slash::SessionAction::Fork { .. }
            | crate::slash::SessionAction::Export { .. }
            | crate::slash::SessionAction::Import { .. }
            | crate::slash::SessionAction::Migrate { .. }
            | crate::slash::SessionAction::Archive { .. }
            | crate::slash::SessionAction::Unarchive { .. }
            | crate::slash::SessionAction::Delete { .. }
            | crate::slash::SessionAction::RetireMailbox { .. }
            | crate::slash::SessionAction::Queue { .. }) => {
                let active_path = agent.as_deref().map(|value| value.session().path());
                session_lifecycle_view(&action, active_path)
                    .map(SlashExecution::Response)
                    .map_err(|message| SlashDispatchError {
                        code: "session_lifecycle_failed",
                        message,
                    })
            }
            crate::slash::SessionAction::Gc { policy } => {
                let Some(agent) = agent else {
                    return Err(SlashDispatchError {
                        code: "agent_busy",
                        message: "session gc is unavailable while the agent is busy".into(),
                    });
                };
                session_gc_view(agent, &policy)
                    .map(SlashExecution::Response)
                    .map_err(|message| SlashDispatchError {
                        code: "session_gc_failed",
                        message,
                    })
            }
        },
        SlashCommand::Recovery { action } => {
            let agent = agent.ok_or_else(|| SlashDispatchError {
                code: "agent_busy",
                message: "recovery requires the idle session owner".into(),
            })?;
            recovery_view(agent, &action)
                .map(SlashExecution::Response)
                .map_err(|message| SlashDispatchError {
                    code: "recovery_failed",
                    message,
                })
        }
        SlashCommand::Mailbox { action } => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "mailbox command requires the session owner".into(),
                });
            };
            mailbox_slash_view(agent, &action)
                .map(SlashExecution::Response)
                .map_err(|message| SlashDispatchError {
                    code: "mailbox_failed",
                    message,
                })
        }
        SlashCommand::Resume { sequence } => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "session replay is temporarily unavailable while the agent is busy"
                        .into(),
                });
            };
            resume_session_view(agent, sequence)
                .map(SlashExecution::Response)
                .map_err(|message| SlashDispatchError {
                    code: "resume_error",
                    message,
                })
        }
        SlashCommand::Compact => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message:
                        "context compaction is temporarily unavailable while the agent is busy"
                            .into(),
                });
            };
            compact_context_view(agent)
                .map(SlashExecution::Response)
                .map_err(|message| SlashDispatchError {
                    code: "compact_error",
                    message,
                })
        }
        SlashCommand::Diff { path } => {
            crate::slash_actions::diff_value_for_agent(agent.as_deref(), path.as_deref())
                .map(|mut data| {
                    if let Some(object) = data.as_object_mut() {
                        object.insert("route".into(), json!("local"));
                        object.insert("accepted".into(), json!(true));
                    }
                    SlashExecution::Response(data)
                })
                .map_err(|error| SlashDispatchError {
                    code: "diff_error",
                    message: error.to_string(),
                })
        }
        SlashCommand::Attach { path } => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "attachment staging is unavailable while the agent is busy".into(),
                });
            };
            crate::slash_actions::attach_value(agent, &path)
                .map(SlashExecution::Response)
                .map_err(|error| SlashDispatchError {
                    code: "attachment_error",
                    message: error.to_string(),
                })
        }
        SlashCommand::Approve { id, decision } => {
            let Some(agent) = agent else {
                return Err(SlashDispatchError {
                    code: "agent_busy",
                    message: "approval response is temporarily unavailable while the agent is busy"
                        .into(),
                });
            };
            respond_to_slash_approval(agent, &id, decision)
                .map(SlashExecution::Response)
                .map_err(|message| SlashDispatchError {
                    code: "approval_error",
                    message,
                })
        }
        SlashCommand::Worktree { action } => Ok(SlashExecution::Response(json!({
            "command": "worktree",
            "route": "local",
            "action": action,
            "message": "layer-2 worktree sub-tabs are owned by the interactive TUI host",
        }))),
    }
}

fn bound_slash_text(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

/// Answer one typed connection command.
///
/// The wire mapping is deliberately one-to-one with the outcome: an applied or
/// repeated command carries the committed snapshot, a rejection carries a
/// typed code and **no** data, and an uncertain commit says so instead of
/// claiming either.  Nothing here reads a token: `select` manages a non-secret
/// reference, and `status` reports the running selection.
fn connection_response(
    agent: &mut Agent,
    request: crate::protocol::ConnectionRequest,
) -> StdioResponse {
    use crate::protocol::{ConnectionAction, ConnectionRequest};
    let ConnectionRequest {
        id,
        session_id,
        connection,
        ..
    } = request;
    let id = Some(id);
    let owner = agent.owner_label().to_owned();
    // The session id is a read-only fence: a command addressed to another
    // session must not reach this owner.
    if session_id != agent.session().session_id() {
        return StdioResponse::error_with_code(
            id,
            "connection",
            "connection_stale",
            "this session is not the one addressed by the command",
        );
    }
    match connection {
        ConnectionAction::Status { .. } => {
            let selection = match agent.selection_state() {
                Ok(selection) => selection,
                Err(error) => {
                    return StdioResponse::error_with_code(
                        id,
                        "connection",
                        error.code(),
                        error.to_string(),
                    );
                }
            };
            StdioResponse::success(
                id,
                "connection",
                Some(json!({
                    "outcome": "status",
                    "owner": owner,
                    "session_id": agent.session().session_id(),
                    "selection_revision": agent.selection_revision(),
                    "selection": selection,
                    // A reason the owner cannot serve new inference right now;
                    // absent means nothing is blocked.
                    "blocked_reason": match agent.phase() {
                        crate::core::AgentPhase::Running => Some("a turn is running"),
                        crate::core::AgentPhase::Closed => Some("this owner is closed"),
                        crate::core::AgentPhase::Idle => None,
                    },
                })),
            )
        }
        ConnectionAction::Select {
            owner: _,
            profile,
            model,
            expected_selection_revision,
        } => {
            // The host builds the candidate; a headless client never supplies a
            // backend, only the profile and model it wants selected.
            let candidate = match crate::core::connection_candidate(&profile, model.as_deref()) {
                Ok(candidate) => candidate,
                Err(error) => {
                    return StdioResponse::error_with_code(
                        id,
                        "connection",
                        "connection_invalid",
                        error.to_string(),
                    );
                }
            };
            let candidate = crate::core::ConnectionSelection {
                owner_id: owner.clone(),
                profile: profile.clone(),
                model: model.clone(),
                expected_selection_revision: Some(expected_selection_revision),
                backend: candidate,
            };
            match agent.select_connection(candidate) {
                Ok(crate::core::ConnectionSelectionOutcome::Applied {
                    selection_revision,
                    snapshot,
                }) => StdioResponse::success(
                    id,
                    "connection",
                    Some(json!({
                        "outcome": "applied",
                        "owner": owner,
                        "session_id": agent.session().session_id(),
                        "selection_revision": selection_revision,
                        "selection": snapshot,
                    })),
                ),
                Ok(crate::core::ConnectionSelectionOutcome::Rejected { code, detail }) => {
                    StdioResponse::error_with_code(id, "connection", code.as_str(), detail)
                }
                Err(AgentError::Session(error)) => {
                    // An append that failed on I/O may or may not have landed,
                    // so this is the one case that is neither applied nor
                    // rejected; the owner keeps its old connection and a retry
                    // of the same ID only re-reads this answer.
                    StdioResponse::error_with_code(
                        id,
                        "connection",
                        "connection_commit_uncertain",
                        error.to_string(),
                    )
                }
                Err(error) => StdioResponse::error_with_code(
                    id,
                    "connection",
                    error.code(),
                    error.to_string(),
                ),
            }
        }
    }
}

/// Commands the async host answers inline under the session lock because
/// they neither start runtime work nor switch the owned session.
fn handle_command<W: Write>(
    agent: &mut Agent,
    id: Option<String>,
    command: Command,
    output: &mut W,
    event_sequence: &mut u64,
    replay: &mut ReplayState,
    request_version: u16,
) -> Result<(), HeadlessError> {
    let name = crate::protocol::command_name(&command);
    match command {
        Command::Connection(request) => {
            let response = connection_response(agent, request);
            write_cached_versioned_response(output, response, request_version, replay)?;
        }
        Command::Handoff {
            to,
            summary,
            artifacts,
        } => {
            let from = std::env::var("ZENPI_AGENT_ID").unwrap_or_else(|_| "zenpi".into());
            let now = unix_time_ms();
            let recipient = to.unwrap_or_else(|| "broadcast".into());
            let claim_id = id.clone().unwrap_or_else(|| format!("claim-{now}"));
            let handoff = HandoffRecord::new(
                from,
                recipient,
                claim_id,
                summary,
                artifacts,
                agent.session().session_id().to_owned(),
                unix_ms_to_rfc3339(now),
            );
            match handoff {
                Ok(handoff) => match agent.append_handoff_record(handoff.clone()) {
                    Ok(()) => {
                        // The handoff lifecycle marker belongs to this
                        // operation and must precede its acknowledgement.
                        write_events(agent, output, event_sequence, id.clone(), replay)?;
                        write_cached_versioned_response(
                            output,
                            StdioResponse::success(
                                id.clone(),
                                name,
                                Some(json!({"accepted": true, "handoff": handoff})),
                            ),
                            request_version,
                            replay,
                        )?;
                    }
                    Err(error) => {
                        // Drain any marker produced before a persistence
                        // failure, then expose the terminal error.
                        write_events(agent, output, event_sequence, id.clone(), replay)?;
                        write_cached_versioned_response(
                            output,
                            StdioResponse::error_with_code(
                                id,
                                name,
                                error.code(),
                                error.to_string(),
                            ),
                            request_version,
                            replay,
                        )?;
                    }
                },
                Err(error) => write_cached_versioned_response(
                    output,
                    StdioResponse::error_with_code(id, name, "handoff_error", error.to_string()),
                    request_version,
                    replay,
                )?,
            }
        }
        Command::Resume {
            path: None,
            from_sequence: None,
        } => write_cached_versioned_response(
            output,
            StdioResponse::success(id, name, Some(serialized_agent_snapshot(agent)?)),
            request_version,
            replay,
        )?,
        other => unreachable!(
            "async host dispatches {} before the inline owner",
            crate::protocol::command_name(&other)
        ),
    }
    Ok(())
}

/// The checkpoint cursor names the transcript journal. Transport replay has
/// its own namespace and is reported separately by the headless owner.
pub fn inspect_checkpoint(agent: &Agent) -> crate::protocol::CheckpointInspection {
    crate::protocol::CheckpointInspection {
        cursor: crate::protocol::CheckpointCursor {
            session_id: agent.session().session_id().to_owned(),
            next_sequence: agent.session().next_sequence(),
        },
        cursor_scope: crate::protocol::CheckpointCursorScope::SessionJournal,
        reconnect_supported: false,
        acknowledgement_supported: false,
    }
}

fn checkpoint_response(
    agent: &Agent,
    request: &crate::protocol::CheckpointRequest,
    id: Option<String>,
    name: impl Into<String>,
    replay: &mut ReplayState,
) -> Result<StdioResponse, HeadlessError> {
    use crate::protocol::CheckpointRequest;
    let name = name.into();
    let cursor = match request {
        CheckpointRequest::Inspect => None,
        CheckpointRequest::Acknowledge { cursor } | CheckpointRequest::Replay { cursor, .. } => {
            Some(cursor)
        }
    };
    if let Some(cursor) = cursor
        && (cursor.session_id != agent.session().session_id()
            || cursor.next_sequence > agent.session().next_sequence())
    {
        return Ok(StdioResponse::error_with_code(
            id,
            name,
            "checkpoint_cursor_invalid",
            "cursor belongs to another session or is ahead of the durable journal",
        ));
    }
    let data = match request {
        CheckpointRequest::Inspect => {
            let mut value = serde_json::to_value(inspect_checkpoint(agent))?;
            // A transcript-only view has no transport owner. Advertise these
            // capabilities only on the host holding the durable replay WAL.
            value["reconnect_supported"] = json!(replay.journal.is_some());
            value["acknowledgement_supported"] = json!(replay.journal.is_some());
            value["acknowledged_next_sequence"] = json!(replay.acknowledged);
            value["transport"] = json!({
                "cursor_scope": "outbound_events", "session_id": agent.session().session_id(),
                "next_sequence": replay.next_sequence, "owner_epoch": replay.owner_epoch,
                "first_available_sequence": replay.events.front().map(|(sequence, _)| sequence),
                "unknown_requests": replay.unknown.len(),
            });
            value
        }
        CheckpointRequest::Acknowledge { cursor } => {
            let acknowledged = replay.acknowledged.max(cursor.next_sequence);
            replay.persist(ReconnectEntry::Acknowledged {
                next_sequence: acknowledged,
            })?;
            replay.acknowledged = acknowledged;
            json!({ "cursor_scope": "session_journal", "session_id": cursor.session_id, "acknowledged_next_sequence": acknowledged })
        }
        CheckpointRequest::Replay { cursor, limit } => {
            let mut records = Vec::new();
            let mut bytes = 0;
            let mut next = cursor.next_sequence;
            let mut gap = false;
            for record in agent
                .session()
                .records()
                .iter()
                .filter(|record| record.sequence >= cursor.next_sequence)
            {
                if records.len() >= usize::from(*limit) {
                    break;
                }
                let size = serde_json::to_vec(record)?.len();
                if bytes + size > MAX_SLASH_RESUME_BYTES {
                    if records.is_empty() {
                        next = record.sequence.saturating_add(1);
                        gap = true;
                    }
                    break;
                }
                gap |= record.sequence != next;
                next = record.sequence.saturating_add(1);
                bytes += size;
                records.push(record);
            }
            gap |= next < agent.session().next_sequence() && records.is_empty();
            json!({
                "cursor_scope": "session_journal", "cursor": { "session_id": cursor.session_id, "next_sequence": next },
                "records": records, "replay_gap": gap, "has_more": next < agent.session().next_sequence(),
            })
        }
    };
    Ok(StdioResponse::success(id, name, Some(data)))
}

fn mailbox_response(
    agent: &mut Agent,
    request: &crate::protocol::MailboxRequest,
    id: Option<String>,
    name: impl Into<String>,
) -> StdioResponse {
    let name = name.into();
    match execute_mailbox(agent, request) {
        Ok(data) => StdioResponse::success(id, name, Some(data)),
        Err(error) => StdioResponse::error_with_code(id, name, "mailbox_error", error.to_string()),
    }
}

fn execute_mailbox(
    agent: &mut Agent,
    request: &crate::protocol::MailboxRequest,
) -> Result<serde_json::Value, crate::session::SessionError> {
    use crate::protocol::{MailboxOutcome, MailboxRequest};
    use crate::session::{MailboxAction, SessionError, SessionMailbox};
    let session = agent.session();
    let now = unix_time_ms();
    if let MailboxRequest::Send {
        recipient_session_id,
        message_id,
        text,
        ttl_ms,
    } = request
    {
        // Only clean journals registered beside the active session are
        // addressable. Neither a wire path nor a sender identity is trusted.
        let directory = session.path().parent().unwrap_or_else(|| Path::new("."));
        let matches: Vec<_> = crate::session::list_sessions(directory)?
            .into_iter()
            .filter(|summary| &summary.session_id == recipient_session_id)
            .collect();
        if matches.len() != 1 {
            return Err(SessionError::InvalidRecord(
                "recipient is missing or ambiguous in this session directory".into(),
            ));
        }
        let mailbox = SessionMailbox::open(&matches[0].path)?;
        let message = mailbox.enqueue(session, message_id, json!({"text": text}), *ttl_ms, now)?;
        return Ok(
            json!({"message_id": message.digest, "message": message, "execution_started": false}),
        );
    }
    let mailbox = SessionMailbox::open(session.path())?;
    if let MailboxRequest::Receive {
        after_sequence,
        limit,
    } = request
    {
        let page = mailbox.list(session, *after_sequence, usize::from(*limit).min(64), now)?;
        let messages: Vec<_> = page
            .messages
            .iter()
            .map(|message| json!({ "message_id": message.digest, "message": message }))
            .collect();
        return Ok(json!({"messages": messages, "next_sequence": page.next_sequence}));
    }
    let message_id = match request {
        MailboxRequest::Acknowledge { message_id }
        | MailboxRequest::Claim { message_id }
        | MailboxRequest::Complete { message_id, .. } => message_id,
        _ => unreachable!("send/receive already handled"),
    };
    let message = mailbox.find_message(session, message_id, now)?;
    if let MailboxRequest::Claim { .. } = request {
        let workspace = fs::canonicalize(&session.header().cwd)
            .map_err(SessionError::Io)?
            .display()
            .to_string();
        let updated = agent
            .claim_live_mailbox(&workspace, Some(&message.digest), now, 30_000)
            .map_err(|error| SessionError::InvalidRecord(error.to_string()))?
            .filter(|claimed| claimed.digest == message.digest)
            .ok_or_else(|| {
                SessionError::InvalidRecord("live owner could not claim mailbox request".into())
            })?;
        return Ok(json!({
            "message_id": updated.digest,
            "message": updated,
            "execution_started": false,
            "live_owner": true
        }));
    }
    if let MailboxRequest::Complete {
        outcome, result, ..
    } = request
    {
        let sender_path = crate::session::list_sessions(
            session.path().parent().unwrap_or_else(|| Path::new(".")),
        )?
        .into_iter()
        .find(|summary| summary.session_id == message.sender_session_id)
        .map(|summary| summary.path)
        .ok_or_else(|| SessionError::InvalidRecord("sender session is unavailable".into()))?;
        let sender = SessionStore::open_existing(sender_path)?;
        let workspace = fs::canonicalize(&session.header().cwd)
            .map_err(SessionError::Io)?
            .display()
            .to_string();
        let succeeded = matches!(outcome, MailboxOutcome::Succeeded);
        let payload = json!({"outcome": outcome, "result": result});
        let (updated, reply) = agent
            .finish_live_mailbox_with_reply(
                &sender,
                &workspace,
                &message.digest,
                payload,
                succeeded,
                now,
                30_000,
            )
            .map_err(|error| SessionError::InvalidRecord(error.to_string()))?;
        return Ok(json!({
            "message_id": updated.digest,
            "message": updated,
            "reply": reply,
            "execution_started": false,
            "live_owner": true
        }));
    }
    let action = match request {
        MailboxRequest::Acknowledge { .. } => MailboxAction::Acknowledge,
        MailboxRequest::Claim { .. } => MailboxAction::Claim {
            token: format!("headless-{}", message.digest),
        },
        MailboxRequest::Complete {
            outcome, result, ..
        } => {
            let token = message.claim_token.clone().ok_or_else(|| {
                SessionError::InvalidRecord("message must be claimed before completion".into())
            })?;
            let result = json!({"outcome": outcome, "result": result});
            match outcome {
                MailboxOutcome::Succeeded => MailboxAction::Complete { token, result },
                MailboxOutcome::Failed | MailboxOutcome::Abandoned => MailboxAction::Fail {
                    token,
                    error: result,
                },
            }
        }
        _ => unreachable!("send/receive already handled"),
    };
    let updated = mailbox.update(
        session,
        &message.sender_session_id,
        &message.request_id,
        action,
        now,
    )?;
    Ok(json!({"message_id": updated.digest, "message": updated, "execution_started": false}))
}

fn admission_error(
    id: Option<String>,
    command: String,
    admission: RequestIdAdmission,
) -> StdioResponse {
    let (code, message) = match admission {
        RequestIdAdmission::UnknownOutcome => (
            "unknown_outcome",
            "previous owner stopped without a durable result; execution was not retried; inspect effects and explicitly retry with a new ID or abandon",
        ),
        RequestIdAdmission::ReplayExpired => (
            "request_replay_expired",
            "request completed but its response left the bounded replay window; execution was not repeated",
        ),
        RequestIdAdmission::LedgerFull => (
            "request_ledger_full",
            "durable request ledger is full; execution was not admitted; start a new session",
        ),
        _ => unreachable!("normal admission is handled by the dispatcher"),
    };
    StdioResponse::error_with_code(id, command, code, message)
}

fn write_response<W: Write>(output: &mut W, response: StdioResponse) -> Result<(), HeadlessError> {
    let line = encode_line(&response)?;
    output.write_all(line.as_bytes())?;
    output.flush()?;
    Ok(())
}

fn write_cached_response<W: Write>(
    output: &mut W,
    response: StdioResponse,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    let response = replay.project_response(response);
    if let Some(id) = &response.id {
        replay.request_projects.remove(id);
    }
    let request_id = response.id.clone();
    let line = encode_line(&response)?;
    if let Some(request_id) = request_id {
        replay.remember_terminal(request_id, line.clone())?;
    }
    output.write_all(line.as_bytes())?;
    output.flush()?;
    Ok(())
}

fn write_events<W: Write>(
    agent: &mut Agent,
    output: &mut W,
    sequence: &mut u64,
    request_id: Option<String>,
    replay: &mut ReplayState,
) -> Result<(), HeadlessError> {
    write_buffered_events(
        output,
        sequence,
        request_id,
        agent.take_events(),
        Some(replay),
    )
}

fn write_buffered_events<W: Write>(
    output: &mut W,
    sequence: &mut u64,
    request_id: Option<String>,
    events: impl IntoIterator<Item = AgentEvent>,
    replay: Option<&mut ReplayState>,
) -> Result<(), HeadlessError> {
    let mut replay = replay;
    for event in events {
        write_agent_event_line(
            output,
            sequence,
            request_id.clone(),
            &event,
            replay.as_deref_mut(),
        )?;
    }
    output.flush()?;
    Ok(())
}

fn write_agent_event_line<W: Write>(
    output: &mut W,
    sequence: &mut u64,
    request_id: Option<String>,
    event: &AgentEvent,
    replay: Option<&mut ReplayState>,
) -> Result<(), HeadlessError> {
    let mut value = serde_json::to_value(event)?;
    if let Some(block) = agent_event_block(event)
        && let Some(object) = value.as_object_mut()
    {
        object.insert("block".into(), block);
    }
    let turn_id = value
        .get("turn_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let current = *sequence;
    let view = crate::view_model::ViewEvent::from_agent_event(current, request_id.clone(), event)?;
    value
        .as_object_mut()
        .expect("agent event is an object")
        .insert("view".into(), serde_json::to_value(view)?);
    let mut envelope = StdioEvent::new(current, request_id, turn_id, value);
    envelope.project = replay
        .as_ref()
        .and_then(|state| state.emission_project.clone());
    let line = encode_line(&envelope)?;
    *sequence = sequence.saturating_add(1);
    // Lifecycle events are replayable just like provider deltas. This keeps
    // resume suffixes complete after a reconnect.
    if let Some(replay) = replay {
        replay.remember_event(current, line.clone())?;
    }
    output.write_all(line.as_bytes())?;
    Ok(())
}

fn agent_event_block(event: &AgentEvent) -> Option<serde_json::Value> {
    let block = match event {
        AgentEvent::AssistantMessage { content, .. } => crate::view_model::ViewBlock::Paragraph {
            text: content.clone(),
        },
        AgentEvent::ToolCall { call_id, tool, .. } => crate::view_model::ViewBlock::ToolStatus {
            call_id: call_id.clone(),
            name: tool.clone(),
            status: crate::view_model::ToolStatus::Running,
            output: None,
        },
        AgentEvent::ToolProgress { progress, .. } => match progress.canonical_kind() {
            crate::view_model::ViewEventKind::Block { block } => block,
            _ => return None,
        },
        AgentEvent::ToolResult {
            call_id, success, ..
        } => crate::view_model::ViewBlock::ToolStatus {
            call_id: call_id.clone(),
            name: "tool".into(),
            status: if *success {
                crate::view_model::ToolStatus::Succeeded
            } else {
                crate::view_model::ToolStatus::Failed
            },
            output: None,
        },
        AgentEvent::Error { message } => crate::view_model::ViewBlock::Error {
            code: Some("agent_error".into()),
            message: message.clone(),
            retryable: false,
        },
        // ViewBlock has no warning variant; the code distinguishes severity
        // for JSONL consumers.
        AgentEvent::Warning { message } => crate::view_model::ViewBlock::Error {
            code: Some("agent_warning".into()),
            message: message.clone(),
            retryable: false,
        },
        _ => return None,
    };
    serde_json::to_value(block.redacted()).ok()
}

#[cfg(test)]
mod replay_session_tests {
    use super::*;

    #[test]
    fn session_reset_preserves_pending_identity_and_durable_terminal_replay() {
        let dir = tempfile::tempdir().unwrap();
        let old =
            SessionStore::open_in_workspace(dir.path().join("old.jsonl"), dir.path()).unwrap();
        let new =
            SessionStore::open_in_workspace(dir.path().join("new.jsonl"), dir.path()).unwrap();
        let project = ProjectContext {
            project_id: "project-a".into(),
            cwd: dir.path().display().to_string(),
            session_id: old.session_id().into(),
        };
        let mut replay = ReplayState::open(&old).unwrap();
        replay.admit(Some("old-completed"), "old-payload").unwrap();
        replay
            .remember_terminal("old-completed".into(), "old terminal\n".into())
            .unwrap();
        replay.admit(Some("queued-a"), "original-payload").unwrap();
        replay
            .request_projects
            .insert("queued-a".into(), project.clone());
        replay.admit(Some("new-b"), "new-payload").unwrap();
        replay.reset_for_session(&new, Some("new-b"), 42).unwrap();
        assert_eq!(
            replay.admit(Some("queued-a"), "changed-payload").unwrap(),
            RequestIdAdmission::InFlightSame
        );
        let response = replay.project_response(
            StdioResponse::success(Some("queued-a".into()), "prompt", None).for_version(2),
        );
        assert_eq!(response.project, Some(project));
        let line = encode_line(&response).unwrap();
        replay
            .remember_terminal("queued-a".into(), line.clone())
            .unwrap();
        replay.close().unwrap();
        let mut restored = ReplayState::open(&new).unwrap();
        assert_eq!(
            restored
                .admit(Some("queued-a"), "original-payload")
                .unwrap(),
            RequestIdAdmission::Replay
        );
        assert_eq!(
            restored.admit(Some("queued-a"), "changed-payload").unwrap(),
            RequestIdAdmission::Conflict
        );
        assert_eq!(restored.cached_line("queued-a"), Some(line.as_str()));
        assert_eq!(
            restored.admit(Some("new-b"), "new-payload").unwrap(),
            RequestIdAdmission::UnknownOutcome
        );
        // Completed IDs from the old session are not imported as pending work.
        assert_eq!(
            restored
                .admit(Some("old-completed"), "fresh-payload")
                .unwrap(),
            RequestIdAdmission::New
        );
    }

    #[test]
    fn session_reset_keeps_unfinished_foreign_request_unknown_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let old = SessionStore::open(dir.path().join("old.jsonl")).unwrap();
        let new = SessionStore::open(dir.path().join("new.jsonl")).unwrap();
        let mut replay = ReplayState::open(&old).unwrap();
        replay.admit(Some("unfinished-a"), "payload-a").unwrap();
        replay.reset_for_session(&new, None, 0).unwrap();
        replay.close().unwrap();
        let mut restored = ReplayState::open(&new).unwrap();
        assert_eq!(
            restored.admit(Some("unfinished-a"), "payload-a").unwrap(),
            RequestIdAdmission::UnknownOutcome
        );
        assert_eq!(
            restored.admit(Some("unfinished-a"), "different").unwrap(),
            RequestIdAdmission::Conflict
        );
    }

    #[test]
    fn conflicting_target_does_not_replace_the_live_source_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let old = SessionStore::open(dir.path().join("old.jsonl")).unwrap();
        let new = SessionStore::open(dir.path().join("new.jsonl")).unwrap();
        let mut target = ReplayState::open(&new).unwrap();
        target.admit(Some("queued-a"), "different").unwrap();
        target.close().unwrap();
        let mut replay = ReplayState::open(&old).unwrap();
        replay.admit(Some("queued-a"), "original").unwrap();
        assert!(replay.reset_for_session(&new, None, 0).is_err());
        assert_eq!(
            replay.in_flight.get("queued-a").map(String::as_str),
            Some("original")
        );
        assert_eq!(
            replay.journal.as_ref().unwrap().session_path,
            fs::canonicalize(old.path()).unwrap()
        );
    }

    #[test]
    fn replay_state_deduplicates_orders_and_detects_tail_and_reset_gaps() {
        let mut state = ReplayState::default();
        state.cache_event(0, "{\"seq\":0}\n".into());
        state.cache_event(2, "{\"seq\":2}\n".into());
        // Duplicate and out-of-order recovery entries keep strict ascending order.
        state.cache_event(2, "{\"seq\":2-dup}\n".into());
        state.cache_event(1, "{\"seq\":1}\n".into());
        state.cache_event(0, "{\"seq\":0-dup}\n".into());
        let mut out = Vec::new();
        let report = state.replay_from(0, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "{\"seq\":0}\n{\"seq\":1}\n{\"seq\":2}\n"
        );
        assert_eq!(report.replayed, 3);
        assert!(!report.gap);
        assert_eq!(report.first_available, Some(0));
        assert_eq!(report.last_available, Some(2));

        // Caught-up cursor has no gap; ahead cursor reports a gap.
        let mut out = Vec::new();
        let caught_up = state.replay_from(3, &mut out).unwrap();
        assert!(out.is_empty());
        assert_eq!(caught_up.replayed, 0);
        assert!(!caught_up.gap);
        let ahead = state.replay_from(4, &mut out).unwrap();
        assert!(ahead.gap);

        // Tail gap (missing sequence 3 before next_sequence 4) is reported.
        let mut tail_gap_state = ReplayState::default();
        tail_gap_state.cache_event(0, "{\"seq\":0}\n".into());
        tail_gap_state.next_sequence = 2;
        let mut out = Vec::new();
        let tail = tail_gap_state.replay_from(0, &mut out).unwrap();
        assert_eq!(tail.replayed, 1);
        assert!(tail.gap);

        // Events below replay_floor are ignored instead of appended out of order.
        state.replay_floor = Some(2);
        state.events.retain(|(seq, _)| *seq >= 2);
        state.cache_event(1, "{\"seq\":1-late}\n".into());
        let mut out = Vec::new();
        let floored = state.replay_from(2, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "{\"seq\":2}\n");
        assert_eq!(floored.replayed, 1);
        assert!(!floored.gap);
        let mut out = Vec::new();
        let below_floor = state.replay_from(1, &mut out).unwrap();
        assert!(below_floor.gap);

        // Session reset aligns next_sequence with replay_floor and drops stale pre-floor events.
        let dir = tempfile::tempdir().unwrap();
        let old = SessionStore::open(dir.path().join("old.jsonl")).unwrap();
        let new = SessionStore::open(dir.path().join("new.jsonl")).unwrap();
        let mut target = ReplayState::open(&new).unwrap();
        target
            .remember_event(0, "{\"seq\":\"stale-0\"}\n".into())
            .unwrap();
        target.close().unwrap();
        let mut switched = ReplayState::open(&old).unwrap();
        switched.reset_for_session(&new, None, 42).unwrap();
        assert_eq!(switched.next_sequence, 42);
        assert!(switched.events.is_empty());
        let mut out = Vec::new();
        assert!(switched.replay_from(41, &mut out).unwrap().gap);
        assert!(!switched.replay_from(42, &mut out).unwrap().gap);
        assert!(switched.replay_from(43, &mut out).unwrap().gap);
    }
}

#[cfg(test)]
mod async_event_buffer_tests {
    #[test]
    fn identified_request_ledger_never_fills_permanently() {
        // ZE-303: completed ids are pruned FIFO; only unresolved ones bound admission.
        let mut state = ReplayState::default();
        for index in 0..20_000 {
            let id = format!("s{index}");
            assert!(matches!(
                state.admit(Some(&id), "fp").unwrap(),
                RequestIdAdmission::New
            ));
            state.remember_terminal(id, "{}\n".into()).unwrap();
        }
        assert!(state.completed.len() <= 16_384 + MAX_REPLAY_TERMINALS);
        // The newest id still replays; a fresh id is still admitted.
        assert!(matches!(
            state.admit(Some("s19999"), "fp").unwrap(),
            RequestIdAdmission::Replay
        ));
        assert!(matches!(
            state.admit(Some("fresh"), "fp").unwrap(),
            RequestIdAdmission::New
        ));
    }

    use super::*;

    #[test]
    fn provider_failed_block_reports_the_error_retryability() {
        for retryable in [false, true] {
            let block = provider_event_block(&ProviderEvent::Failed {
                message: "context_length_exceeded".into(),
                retryable,
            })
            .unwrap();
            assert_eq!(block["retryable"], retryable, "{block}");
        }
    }

    fn agent_events(drained: MailboxDrain) -> (Vec<AgentEvent>, DroppedEvents) {
        let events = drained
            .events
            .into_iter()
            .filter_map(|event| match event {
                MailboxEvent::Agent(event) => Some(event),
                MailboxEvent::Provider(_) => None,
            })
            .collect();
        (events, drained.agent_dropped)
    }

    fn provider_events(drained: MailboxDrain) -> (Vec<ProviderEvent>, DroppedEvents) {
        let events = drained
            .events
            .into_iter()
            .filter_map(|event| match event {
                MailboxEvent::Provider(event) => Some(event),
                MailboxEvent::Agent(_) => None,
            })
            .collect();
        (events, drained.provider_dropped)
    }

    #[test]
    fn admission_still_takes_priority_over_a_full_tool_lifecycle_mailbox() {
        let mut buffer = AsyncEventBuffer::default();
        for index in 0..MAX_ASYNC_AGENT_EVENTS {
            buffer.push_agent(AgentEvent::ToolCall {
                turn_id: "turn".into(),
                call_id: format!("call-{index}"),
                tool: "run_command".into(),
            });
        }
        buffer.push_agent(AgentEvent::TurnAccepted {
            turn_id: "admitted".into(),
            mode: crate::protocol::TurnMode::StartIfIdle,
        });
        let (events, dropped) = agent_events(buffer.take_ordered());
        assert!(events.iter().any(|e| matches!(e,
            AgentEvent::TurnAccepted { turn_id, .. } if turn_id == "admitted")));
        assert!(dropped.count > 0);
    }

    #[test]
    fn agent_lifecycle_events_project_to_canonical_blocks() {
        let running = agent_event_block(&AgentEvent::ToolCall {
            turn_id: "turn".into(),
            call_id: "call".into(),
            tool: "read_file".into(),
        })
        .unwrap();
        assert_eq!(running["kind"], "tool_status");
        assert_eq!(running["status"], "running");
        let failed = agent_event_block(&AgentEvent::ToolResult {
            turn_id: "turn".into(),
            call_id: "call".into(),
            success: false,
        })
        .unwrap();
        assert_eq!(failed["status"], "failed");
    }

    #[test]
    fn oversized_provider_event_is_counted_but_never_retained() {
        let event = ProviderEvent::TextDelta {
            delta: "x".repeat(MAX_ASYNC_PROVIDER_BYTES),
        };
        let expected_bytes = serialized_event_len(&event);
        assert!(expected_bytes > MAX_ASYNC_PROVIDER_BYTES);

        let mut buffer = AsyncEventBuffer::default();
        buffer.push_provider(event);
        assert!(buffer.provider.is_empty());
        assert_eq!(buffer.provider_bytes, 0);

        let (events, dropped) = provider_events(buffer.take_ordered());
        assert!(events.is_empty());
        assert_eq!(
            dropped,
            DroppedEvents {
                count: 1,
                bytes: expected_bytes as u64,
            }
        );
        assert_eq!(buffer.provider_bytes, 0);
        assert_eq!(buffer.provider_dropped, DroppedEvents::default());
    }

    #[test]
    fn provider_byte_budget_and_take_reset_all_accounting() {
        let first = ProviderEvent::TextDelta {
            delta: "a".repeat(MAX_ASYNC_PROVIDER_BYTES / 2),
        };
        let second = ProviderEvent::TextDelta {
            delta: "b".repeat(MAX_ASYNC_PROVIDER_BYTES / 2),
        };
        let first_bytes = serialized_event_len(&first);
        let second_bytes = serialized_event_len(&second);
        assert!(first_bytes.saturating_add(second_bytes) > MAX_ASYNC_PROVIDER_BYTES);

        let mut buffer = AsyncEventBuffer::default();
        buffer.push_provider(first);
        buffer.push_provider(second);
        assert_eq!(buffer.provider.len(), 1);
        assert_eq!(buffer.provider_bytes, first_bytes);

        let (events, dropped) = provider_events(buffer.take_ordered());
        assert_eq!(events.len(), 1);
        assert_eq!(dropped.count, 1);
        assert_eq!(dropped.bytes, second_bytes as u64);
        assert!(buffer.provider.is_empty());
        assert_eq!(buffer.provider_bytes, 0);
        assert_eq!(buffer.provider_dropped, DroppedEvents::default());

        buffer.push_provider(ProviderEvent::Completed {
            response_id: None,
            model: None,
        });
        assert_eq!(provider_events(buffer.take_ordered()).0.len(), 1);
    }

    #[test]
    fn agent_admission_drain_and_oversize_drop_keep_exact_bytes() {
        let recovery = AgentEvent::Error {
            message: "recoverable".into(),
        };
        let accepted = AgentEvent::TurnAccepted {
            turn_id: "turn-byte-accounting".into(),
            mode: crate::protocol::TurnMode::StartIfIdle,
        };
        let recovery_bytes = serialized_event_len(&recovery);
        let accepted_bytes = serialized_event_len(&accepted);
        let mut buffer = AsyncEventBuffer::default();
        buffer.push_agent(recovery);
        buffer.push_agent(accepted);
        assert_eq!(buffer.agent_bytes, recovery_bytes + accepted_bytes);

        let admission = agent_events(buffer.take_ordered()).0;
        assert_eq!(admission.len(), 2);
        assert!(buffer.agent.is_empty());
        assert_eq!(buffer.agent_bytes, 0);

        let oversized = AgentEvent::Error {
            message: "z".repeat(MAX_ASYNC_AGENT_BYTES),
        };
        let oversized_bytes = serialized_event_len(&oversized);
        assert!(oversized_bytes > MAX_ASYNC_AGENT_BYTES);
        buffer.push_agent(oversized);
        assert!(buffer.agent.is_empty());
        assert_eq!(buffer.agent_bytes, 0);

        let (events, dropped) = agent_events(buffer.take_ordered());
        assert!(events.is_empty());
        assert_eq!(dropped.count, 1);
        assert_eq!(dropped.bytes, oversized_bytes as u64);
        assert_eq!(buffer.agent_dropped, DroppedEvents::default());
        assert_eq!(buffer.agent_bytes, 0);
    }

    #[test]
    fn admission_marker_survives_full_count_mailbox() {
        let filler = AgentEvent::Error {
            message: "filler".into(),
        };
        let accepted = AgentEvent::TurnAccepted {
            turn_id: "turn-priority-count".into(),
            mode: crate::protocol::TurnMode::StartIfIdle,
        };
        let mut buffer = AsyncEventBuffer::default();
        for _ in 0..MAX_ASYNC_AGENT_EVENTS {
            buffer.push_agent(filler.clone());
        }
        assert_eq!(buffer.agent.len(), MAX_ASYNC_AGENT_EVENTS);

        buffer.push_agent(accepted.clone());

        assert_eq!(buffer.agent.len(), MAX_ASYNC_AGENT_EVENTS);
        assert!(buffer.agent.iter().any(|event| event.event == accepted));
        assert_eq!(buffer.agent_dropped.count, 1);
        let admission = agent_events(buffer.take_ordered()).0;
        assert!(admission.iter().any(|event| event == &accepted));
    }

    #[test]
    fn admission_marker_survives_full_byte_mailbox() {
        let accepted = AgentEvent::TurnAccepted {
            turn_id: "turn-priority-bytes".into(),
            mode: crate::protocol::TurnMode::StartIfIdle,
        };
        let accepted_bytes = serialized_event_len(&accepted);
        // Leave the filler just below the aggregate limit, but not enough
        // room for the marker. The priority path must evict that ordinary
        // event and retain the admission boundary.
        let filler = AgentEvent::Error {
            message: "x".repeat(
                MAX_ASYNC_AGENT_BYTES
                    .saturating_sub(accepted_bytes)
                    .saturating_add(1),
            ),
        };
        let filler_bytes = serialized_event_len(&filler);
        assert!(filler_bytes <= MAX_ASYNC_AGENT_BYTES);
        assert!(filler_bytes.saturating_add(accepted_bytes) > MAX_ASYNC_AGENT_BYTES);

        let mut buffer = AsyncEventBuffer::default();
        buffer.push_agent(filler);
        assert_eq!(buffer.agent.len(), 1);
        buffer.push_agent(accepted.clone());

        assert_eq!(buffer.agent.len(), 1);
        assert!(buffer.agent.iter().any(|event| event.event == accepted));
        assert_eq!(buffer.agent_dropped.count, 1);
        assert_eq!(buffer.agent_dropped.bytes, filler_bytes as u64);
        assert!(
            agent_events(buffer.take_ordered())
                .0
                .iter()
                .any(|event| event == &accepted)
        );
    }

    #[test]
    fn mailbox_drains_provider_and_tool_events_in_production_order() {
        let mut buffer = AsyncEventBuffer::default();
        buffer.push_agent(AgentEvent::TurnAccepted {
            turn_id: "turn".into(),
            mode: crate::protocol::TurnMode::StartOrSteer,
        });
        buffer.push_provider(ProviderEvent::TextDelta {
            delta: "before".into(),
        });
        buffer.push_agent(AgentEvent::ToolCall {
            turn_id: "turn".into(),
            call_id: "call".into(),
            tool: "run_command".into(),
        });
        buffer.push_agent(AgentEvent::ToolResult {
            turn_id: "turn".into(),
            call_id: "call".into(),
            success: true,
        });
        buffer.push_provider(ProviderEvent::TextDelta {
            delta: "after".into(),
        });
        let labels: Vec<String> = buffer
            .take_ordered()
            .events
            .into_iter()
            .map(|event| match event {
                MailboxEvent::Provider(ProviderEvent::TextDelta { delta }) => delta,
                MailboxEvent::Provider(_) => "provider".into(),
                MailboxEvent::Agent(AgentEvent::TurnAccepted { .. }) => "accepted".into(),
                MailboxEvent::Agent(AgentEvent::ToolCall { .. }) => "call".into(),
                MailboxEvent::Agent(AgentEvent::ToolResult { .. }) => "result".into(),
                MailboxEvent::Agent(_) => "agent".into(),
            })
            .collect();
        assert_eq!(labels, ["accepted", "before", "call", "result", "after"]);
        assert!(buffer.provider.is_empty() && buffer.agent.is_empty());
        assert_eq!((buffer.provider_bytes, buffer.agent_bytes), (0, 0));
    }

    #[test]
    fn interleaved_admission_markers_are_drained_before_provider_events() {
        let first = AgentEvent::TurnAccepted {
            turn_id: "turn-first".into(),
            mode: crate::protocol::TurnMode::StartIfIdle,
        };
        let second = AgentEvent::TurnRejected {
            reason: crate::core::NotSubmittedReason::NotIdle,
        };
        let middle = AgentEvent::Error {
            message: "middle".into(),
        };
        let mut buffer = AsyncEventBuffer::default();
        buffer.push_agent(first.clone());
        buffer.push_agent(middle.clone());
        buffer.push_agent(second.clone());
        buffer.push_provider(ProviderEvent::TextDelta {
            delta: "after admission".into(),
        });

        let drained = buffer.take_ordered().events;
        assert!(matches!(
            drained.last(),
            Some(MailboxEvent::Provider(ProviderEvent::TextDelta { .. }))
        ));
        let drained = drained
            .into_iter()
            .filter_map(|event| match event {
                MailboxEvent::Agent(event) => Some(event),
                MailboxEvent::Provider(_) => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(drained, vec![first, middle, second]);
        assert!(buffer.agent.is_empty());
        assert_eq!(buffer.agent_bytes, 0);
    }

    #[test]
    fn historical_runtime_intent_request_fingerprint_stays_stable() {
        for text in [
            "/compete audit owners",
            "/loop start review",
            "/addloop start review",
            "/sync add feature",
            "/execute start BP-1",
            "/explore why sse stalls",
        ] {
            let v1 = parse_line(&format!(
                "{{\"schema_version\":1,\"type\":\"command\",\"id\":\"r1\",\"text\":{text:?}}}"
            ))
            .unwrap();
            let v2_slash = parse_line(&format!(
                "{{\"schema_version\":2,\"type\":\"slash\",\"id\":\"r2\",\"message\":{text:?}}}"
            ))
            .unwrap();
            assert_eq!(
                request_fingerprint(&v1).unwrap(),
                request_fingerprint(&v2_slash).unwrap(),
                "historical runtime-intent replay fingerprint drifted for {text}"
            );
        }
        let status_v1 =
            parse_line(r#"{"schema_version":1,"type":"command","id":"s1","text":"/status"}"#)
                .unwrap();
        let status_v2 =
            parse_line(r#"{"schema_version":2,"type":"command","id":"s2","text":"/status"}"#)
                .unwrap();
        assert_ne!(
            request_fingerprint(&status_v1).unwrap(),
            request_fingerprint(&status_v2).unwrap()
        );
    }
}
