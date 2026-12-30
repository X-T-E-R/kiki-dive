//! Neutral session journal reading, writer-liveness probing, and cleanup support.
//!
//! Keeps `kiki-desktop-core/src/session_trace` decoupled from `zenpi::session::SessionStore`
//! so existing `brain-session-*.jsonl` history stays readable and safely cleanable
//! regardless of whether the `zenpi` turn-engine feature is compiled in.

#[cfg(not(feature = "zenpi"))]
use std::fs::{self, File, OpenOptions};
#[cfg(not(feature = "zenpi"))]
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Session journal schema version aligned with `zenpi::session::SESSION_VERSION`.
pub const SESSION_VERSION: u32 = 1;
/// Maximum single JSONL record size aligned with `zenpi::session::MAX_SESSION_RECORD_BYTES`.
pub const MAX_SESSION_RECORD_BYTES: usize = 16 * 1024 * 1024;
/// Maximum recovered session file size aligned with `zenpi::session::MAX_SESSION_BYTES`.
pub const MAX_SESSION_BYTES: usize = 256 * 1024 * 1024;

/// Persisted header of a chat session journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionJournalHeader {
    pub version: u32,
    pub session_id: String,
    pub created_at_ms: u64,
    pub cwd: String,
}

/// One decoded record from a chat session journal.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionJournalRecord {
    pub sequence: u64,
    pub kind: String,
    value: Value,
}

impl SessionJournalRecord {
    #[must_use]
    pub fn value(&self) -> &Value {
        &self.value
    }
}

/// Read-only view of an existing chat session journal.
#[derive(Clone, Debug)]
pub struct SessionJournalReader {
    header: SessionJournalHeader,
    records: Vec<SessionJournalRecord>,
    valid_header: bool,
}

impl SessionJournalReader {
    /// Sidecar lock file path (`<journal_path>.lock`) used for OS-enforced
    /// cross-process writer liveness without locking the `.jsonl` file itself.
    #[must_use]
    pub fn writer_lock_path(path: &Path) -> PathBuf {
        #[cfg(feature = "zenpi")]
        {
            zenpi::session::SessionStore::writer_lock_path(path)
        }
        #[cfg(not(feature = "zenpi"))]
        {
            let mut os = path.as_os_str().to_os_string();
            os.push(".lock");
            PathBuf::from(os)
        }
    }

    /// Returns `true` if any live writable session handle (in this process or
    /// another OS process) currently holds a shared lock on `<path>.lock`.
    #[must_use]
    pub fn is_active_writer(path: impl AsRef<Path>, session_id: &str) -> bool {
        #[cfg(feature = "zenpi")]
        {
            zenpi::session::SessionStore::is_active_writer(path, session_id)
        }
        #[cfg(not(feature = "zenpi"))]
        {
            let _ = session_id;
            let lock_path = Self::writer_lock_path(path.as_ref());
            let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
                Err(err) => return err.raw_os_error() == Some(32),
            };
            match file.try_lock() {
                Ok(()) => false,
                Err(fs::TryLockError::WouldBlock) => true,
                Err(fs::TryLockError::Error(_)) => false,
            }
        }
    }

    /// Read and validate only the persisted `kind: "session"` header of an
    /// existing journal without mutating the file.
    pub fn read_persisted_header(
        path: impl AsRef<Path>,
    ) -> Result<Option<SessionJournalHeader>, String> {
        #[cfg(feature = "zenpi")]
        {
            zenpi::session::SessionStore::read_persisted_header(path)
                .map(|opt| {
                    opt.map(|h| SessionJournalHeader {
                        version: h.version,
                        session_id: h.session_id,
                        created_at_ms: h.created_at_ms,
                        cwd: h.cwd,
                    })
                })
                .map_err(|err| err.to_string())
        }
        #[cfg(not(feature = "zenpi"))]
        {
            read_persisted_header_neutral(path.as_ref())
        }
    }

    /// Open an existing session journal read-only without creating or mutating it.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self, String> {
        #[cfg(feature = "zenpi")]
        {
            let store = zenpi::session::SessionStore::open_existing(path)
                .map_err(|err| err.to_string())?;
            let h = store.header();
            let header = SessionJournalHeader {
                version: h.version,
                session_id: h.session_id.clone(),
                created_at_ms: h.created_at_ms,
                cwd: h.cwd.clone(),
            };
            let records = store
                .records()
                .iter()
                .map(|rec| SessionJournalRecord {
                    sequence: rec.sequence,
                    kind: rec.kind.clone(),
                    value: rec.value().clone(),
                })
                .collect();
            let valid_header = store.has_valid_header();
            Ok(Self {
                header,
                records,
                valid_header,
            })
        }
        #[cfg(not(feature = "zenpi"))]
        {
            open_existing_neutral(path.as_ref())
        }
    }

    #[must_use]
    pub fn has_valid_header(&self) -> bool {
        self.valid_header
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.header.session_id
    }

    #[must_use]
    pub fn header(&self) -> &SessionJournalHeader {
        &self.header
    }

    #[must_use]
    pub fn records(&self) -> &[SessionJournalRecord] {
        &self.records
    }
}

/// Role of a persisted conversation turn (available only when a writable engine is compiled).
#[cfg(feature = "zenpi")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalTurnRole {
    User,
    Assistant,
    Tool,
}

/// Neutral turn record used when creating or appending to session journals via `zenpi`.
#[cfg(feature = "zenpi")]
#[derive(Clone, Debug, PartialEq)]
pub struct JournalTurn {
    pub id: String,
    pub parent_id: Option<String>,
    pub role: JournalTurnRole,
    pub content: String,
    pub metadata: Option<Value>,
}

#[cfg(feature = "zenpi")]
impl JournalTurn {
    #[must_use]
    pub fn new(id: impl Into<String>, role: JournalTurnRole, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            parent_id: None,
            role,
            content: content.into(),
            metadata: None,
        }
    }

    #[must_use]
    pub fn with_parent(
        id: impl Into<String>,
        parent_id: impl Into<String>,
        role: JournalTurnRole,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            parent_id: Some(parent_id.into()),
            role,
            content: content.into(),
            metadata: None,
        }
    }
}

/// Operation kind recorded in session journal lifecycle events.
#[cfg(feature = "zenpi")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalOperationKind {
    Provider,
    Tool,
    Compaction,
}

/// Terminal outcome for an operation lifecycle record.
#[cfg(feature = "zenpi")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalOperationOutcome {
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

/// Operation metadata for `begin_operation` lifecycle records.
#[cfg(feature = "zenpi")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalOperation {
    pub operation_id: String,
    pub kind: JournalOperationKind,
    pub turn_id: String,
    pub retry_requires_confirmation: bool,
}

/// Writable session journal handle delegating directly to `zenpi::session::SessionStore`.
/// Compiled only when `feature = "zenpi"` is enabled; no-engine builds are read-only.
#[cfg(feature = "zenpi")]
pub struct SessionJournalWriter {
    inner: zenpi::session::SessionStore,
}

#[cfg(feature = "zenpi")]
impl SessionJournalWriter {
    #[must_use]
    pub fn writer_lock_path(path: &Path) -> PathBuf {
        SessionJournalReader::writer_lock_path(path)
    }

    #[must_use]
    pub fn is_active_writer(path: impl AsRef<Path>, session_id: &str) -> bool {
        SessionJournalReader::is_active_writer(path, session_id)
    }

    pub fn open_existing(path: impl AsRef<Path>) -> Result<SessionJournalReader, String> {
        SessionJournalReader::open_existing(path)
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let store = zenpi::session::SessionStore::open(path).map_err(|err| err.to_string())?;
        Ok(Self { inner: store })
    }

    pub fn open_existing_writable(path: impl AsRef<Path>) -> Result<Self, String> {
        let store = zenpi::session::SessionStore::open_existing_writable(path)
            .map_err(|err| err.to_string())?;
        Ok(Self { inner: store })
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        self.inner.session_id()
    }

    #[must_use]
    pub fn records(&self) -> Vec<SessionJournalRecord> {
        self.inner
            .records()
            .iter()
            .map(|rec| SessionJournalRecord {
                sequence: rec.sequence,
                kind: rec.kind.clone(),
                value: rec.value().clone(),
            })
            .collect()
    }

    pub fn append_turn(&mut self, turn: JournalTurn) -> Result<(), String> {
        let role = match turn.role {
            JournalTurnRole::User => zenpi::core::TurnRole::User,
            JournalTurnRole::Assistant => zenpi::core::TurnRole::Assistant,
            JournalTurnRole::Tool => zenpi::core::TurnRole::Tool,
        };
        let mut zturn = match turn.parent_id {
            Some(parent) => zenpi::core::Turn::with_parent(turn.id, parent, role, turn.content),
            None => zenpi::core::Turn::new(turn.id, role, turn.content),
        };
        zturn.metadata = turn.metadata;
        self.inner
            .append_turn(zturn)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    pub fn append_event(&mut self, event: Value) -> Result<(), String> {
        self.inner
            .append_event(event)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    pub fn begin_operation(&mut self, op: &JournalOperation) -> Result<(), String> {
        let kind = match op.kind {
            JournalOperationKind::Provider => zenpi::session::OperationKind::Provider,
            JournalOperationKind::Tool => zenpi::session::OperationKind::Tool,
            JournalOperationKind::Compaction => zenpi::session::OperationKind::Compaction,
        };
        self.inner
            .begin_operation(&zenpi::session::InterruptedOperation {
                operation_id: op.operation_id.clone(),
                kind,
                turn_id: op.turn_id.clone(),
                retry_requires_confirmation: op.retry_requires_confirmation,
            })
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    pub fn finish_operation(
        &mut self,
        operation_id: &str,
        outcome: JournalOperationOutcome,
    ) -> Result<(), String> {
        let zoutcome = match outcome {
            JournalOperationOutcome::Succeeded => zenpi::session::OperationOutcome::Succeeded,
            JournalOperationOutcome::Failed => zenpi::session::OperationOutcome::Failed,
            JournalOperationOutcome::Cancelled => zenpi::session::OperationOutcome::Cancelled,
            JournalOperationOutcome::Interrupted => zenpi::session::OperationOutcome::Interrupted,
        };
        self.inner
            .finish_operation(operation_id, zoutcome)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}

#[cfg(not(feature = "zenpi"))]
fn validate_regular_file(path: &Path) -> Result<Option<fs::Metadata>, String> {
    if path.as_os_str().is_empty() {
        return Err("session path is empty".to_owned());
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("session path is a symbolic link: {}", path.display()));
            }
            if meta.is_dir() {
                return Err(format!("session path points to a directory: {}", path.display()));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

#[cfg(not(feature = "zenpi"))]
fn parse_header_value(value: &Value) -> Option<SessionJournalHeader> {
    let kind = value.get("kind").and_then(Value::as_str)?;
    if kind != "session" && kind != "header" {
        return None;
    }
    let version = u32::try_from(value.get("version")?.as_u64()?).ok()?;
    if version != SESSION_VERSION {
        return None;
    }
    let session_id = value.get("session_id")?.as_str()?.to_owned();
    let created_at_ms = value.get("created_at_ms")?.as_u64()?;
    let cwd = value.get("cwd")?.as_str()?.to_owned();
    Some(SessionJournalHeader {
        version,
        session_id,
        created_at_ms,
        cwd,
    })
}

#[cfg(not(feature = "zenpi"))]
fn read_persisted_header_neutral(path: &Path) -> Result<Option<SessionJournalHeader>, String> {
    let Some(meta) = validate_regular_file(path)? else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let file = File::open(path).map_err(|err| err.to_string())?;
    let mut reader = io::BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line).map_err(|err| err.to_string())?;
        if read == 0 {
            return Ok(None);
        }
        if line.len() > MAX_SESSION_RECORD_BYTES {
            return Ok(None);
        }
        let trimmed = line.strip_suffix(b"\n").unwrap_or(&line);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        if trimmed.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(trimmed) else {
            continue;
        };
        if let Some(version) = value.get("schema_version").and_then(Value::as_u64)
            && version != u64::from(SESSION_VERSION)
        {
            continue;
        }
        if let Some(seq) = value.get("seq").and_then(Value::as_u64)
            && seq != 0
        {
            continue;
        }
        return Ok(parse_header_value(&value));
    }
}

#[cfg(not(feature = "zenpi"))]
fn open_existing_neutral(path: &Path) -> Result<SessionJournalReader, String> {
    let Some(meta) = validate_regular_file(path)? else {
        return Err("inspection source is not an existing session file".to_owned());
    };
    if !meta.is_file() {
        return Err("inspection source is not an existing session file".to_owned());
    }
    if meta.len() > MAX_SESSION_BYTES as u64 {
        return Err(format!(
            "session exceeds the {MAX_SESSION_BYTES} byte startup limit (found {} bytes)",
            meta.len()
        ));
    }
    let file = File::open(path).map_err(|err| err.to_string())?;
    let mut reader = io::BufReader::new(file);
    let mut records = Vec::new();
    let mut header: Option<SessionJournalHeader> = None;
    let mut line = Vec::new();
    let mut last_seq: Option<u64> = None;
    let mut next_seq: u64 = 0;

    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line).map_err(|err| err.to_string())?;
        if read == 0 {
            break;
        }
        if line.len() > MAX_SESSION_RECORD_BYTES {
            continue;
        }
        let trimmed = line.strip_suffix(b"\n").unwrap_or(&line);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        if trimmed.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(trimmed) else {
            continue;
        };
        if let Some(version) = value.get("schema_version").and_then(Value::as_u64)
            && version != u64::from(SESSION_VERSION)
        {
            continue;
        }
        if let Some(expected) = header.as_ref().map(|item| item.session_id.as_str())
            && value
                .get("session_id")
                .and_then(Value::as_str)
                .is_some_and(|actual| actual != expected)
        {
            continue;
        }
        let seq_field = value.get("seq").and_then(Value::as_u64);
        if let Some(seq) = seq_field
            && last_seq.is_some_and(|last| seq <= last)
        {
            continue;
        }
        let Some(kind) = value.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let is_header_kind = kind == "session" || kind == "header";
        if header.is_none() && !is_header_kind {
            continue;
        }
        let record_sequence = seq_field.unwrap_or(next_seq);
        let Some(following_sequence) = record_sequence.checked_add(1) else {
            continue;
        };
        let accepted = match kind {
            "session" | "header" => {
                if header.is_some() {
                    false
                } else if let Some(parsed) = parse_header_value(&value) {
                    header = Some(parsed);
                    true
                } else {
                    false
                }
            }
            "turn" => value.get("turn").is_some_and(Value::is_object),
            "event" => value.get("event").is_some(),
            "handoff" | "handoff_record" => value.get("handoff").is_some_and(Value::is_object),
            "runtime_intent" => value.get("intent").is_some_and(Value::is_object),
            _ => false,
        };
        if accepted {
            last_seq = Some(record_sequence);
            next_seq = following_sequence;
            records.push(SessionJournalRecord {
                sequence: record_sequence,
                kind: kind.to_owned(),
                value,
            });
        }
    }

    let valid_header = header.is_some();
    let header = header.unwrap_or_else(|| SessionJournalHeader {
        version: SESSION_VERSION,
        session_id: String::new(),
        created_at_ms: 0,
        cwd: String::new(),
    });
    Ok(SessionJournalReader {
        header,
        records,
        valid_header,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL_ZENPI_FIXTURE: &str = include_str!("../fixtures/real_zenpi_session.jsonl");

    #[test]
    fn session_history_constants_match_zenpi_limits() {
        assert_eq!(SESSION_VERSION, 1);
        assert_eq!(MAX_SESSION_RECORD_BYTES, 16 * 1024 * 1024);
        assert_eq!(MAX_SESSION_BYTES, 256 * 1024 * 1024);
        #[cfg(feature = "zenpi")]
        {
            assert_eq!(SESSION_VERSION, zenpi::session::SESSION_VERSION);
            assert_eq!(
                MAX_SESSION_RECORD_BYTES,
                zenpi::session::MAX_SESSION_RECORD_BYTES
            );
            assert_eq!(MAX_SESSION_BYTES, zenpi::session::MAX_SESSION_BYTES);
        }
    }

    #[test]
    fn real_zenpi_fixture_parses_identically_in_both_feature_modes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("brain-session-fixture.jsonl");
        std::fs::write(&path, REAL_ZENPI_FIXTURE).expect("write fixture");

        let header = SessionJournalReader::read_persisted_header(&path)
            .expect("read header")
            .expect("valid header");
        assert_eq!(header.version, 1);
        assert_eq!(header.session_id, "session-zenpi-w4z-fixture");
        assert_eq!(header.created_at_ms, 1_767_000_000_000);
        assert_eq!(header.cwd, "C:/Workspace/demo");

        let reader = SessionJournalReader::open_existing(&path).expect("open existing");
        assert!(reader.has_valid_header());
        assert_eq!(reader.header(), &header);
        assert_eq!(reader.session_id(), "session-zenpi-w4z-fixture");

        // Verify clean fixture plus crash-recovery on a torn trailing line.
        let torn_path = dir.path().join("brain-session-fixture-torn.jsonl");
        let mut with_torn = REAL_ZENPI_FIXTURE.to_owned();
        with_torn.push_str(
            r#"{"kind":"event","schema_version":1,"seq":7,"session_id":"session-zenpi-w4z-fixture","event":{"type":"torn""#,
        );
        std::fs::write(&torn_path, with_torn).expect("write torn fixture");
        let torn_reader =
            SessionJournalReader::open_existing(&torn_path).expect("open torn fixture");
        assert!(torn_reader.has_valid_header());
        assert_eq!(torn_reader.records().len(), 7);

        let summary: Vec<(u64, &str)> = reader
            .records()
            .iter()
            .map(|rec| (rec.sequence, rec.kind.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (0, "session"),
                (1, "turn"),
                (2, "event"),
                (3, "event"),
                (4, "event"),
                (5, "event"),
                (6, "turn"),
            ]
        );

        // Verify real Zenpi operation_started fields (`operation_kind` + `idempotency_key`).
        let op_started = reader.records()[2]
            .value()
            .get("event")
            .expect("operation_started event");
        assert_eq!(op_started["type"], "operation_started");
        assert_eq!(op_started["operation_id"], "provider-1");
        assert_eq!(op_started["operation_kind"], "provider");
        assert_eq!(op_started["idempotency_key"], "provider-1");

        // Verify tool_call & tool_result & operation_finished & assistant turn.
        assert_eq!(reader.records()[3].value()["event"]["type"], "tool_call");
        assert_eq!(reader.records()[4].value()["event"]["type"], "tool_result");
        assert_eq!(
            reader.records()[5].value()["event"]["outcome"],
            "succeeded"
        );
        assert_eq!(
            reader.records()[6].value()["turn"]["content"],
            "Desktop is ready."
        );

        #[cfg(feature = "zenpi")]
        {
            let store = zenpi::session::SessionStore::open_existing(&path)
                .expect("zenpi SessionStore open_existing");
            assert_eq!(store.records().len(), reader.records().len());
            for (zrec, nrec) in store.records().iter().zip(reader.records().iter()) {
                assert_eq!(zrec.sequence, nrec.sequence);
                assert_eq!(zrec.kind, nrec.kind);
                assert_eq!(&zrec.value(), nrec.value());
            }
        }
    }

    #[test]
    fn session_reader_accepts_record_above_old_4mib_cap_within_16mib_zenpi_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("brain-session-large-record.jsonl");
        let big_payload = "x".repeat(5 * 1024 * 1024);
        let mut content = String::new();
        // Header emitted in real Zenpi v1 schema.
        content.push_str(
            r#"{"created_at_ms":1767000000000,"cwd":"C:/Workspace/demo","kind":"session","schema_version":1,"seq":0,"session_id":"session-large-record","timestamp":"2025-12-29T00:00:00.000Z","timestamp_ms":1767000000000,"version":1}"#,
        );
        content.push('\n');
        let event_line = serde_json::json!({
            "schema_version": 1,
            "session_id": "session-large-record",
            "seq": 1,
            "timestamp_ms": 1_767_000_000_100_u64,
            "timestamp": "2025-12-29T00:00:00.100Z",
            "kind": "event",
            "event": {
                "type": "tool_result",
                "call_id": "call-big",
                "tool": "desktop_observe",
                "ok": true,
                "output": { "payload": big_payload }
            }
        });
        content.push_str(&serde_json::to_string(&event_line).expect("serialize big event"));
        content.push('\n');
        std::fs::write(&path, content).expect("write big session");

        let reader = SessionJournalReader::open_existing(&path).expect("open 5 MiB record");
        assert!(reader.has_valid_header());
        assert_eq!(reader.records().len(), 2);
        assert_eq!(
            reader.records()[1].value()["event"]["output"]["payload"]
                .as_str()
                .expect("payload")
                .len(),
            5 * 1024 * 1024
        );
    }

    #[cfg(feature = "zenpi")]
    #[test]
    fn zenpi_writer_emits_same_schema_as_committed_fixture() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("brain-session-live.jsonl");
        let mut writer = SessionJournalWriter::open(&path).expect("open");
        writer
            .append_turn(JournalTurn::new(
                "turn-u1",
                JournalTurnRole::User,
                "Check desktop status",
            ))
            .expect("append user");
        writer
            .begin_operation(&JournalOperation {
                operation_id: "provider-1".to_owned(),
                kind: JournalOperationKind::Provider,
                turn_id: "turn-a1".to_owned(),
                retry_requires_confirmation: false,
            })
            .expect("begin op");
        writer
            .append_event(serde_json::json!({
                "type": "tool_call",
                "call_id": "call-1",
                "tool": "desktop_observe",
                "arguments": { "mode": "full" }
            }))
            .expect("tool_call");
        writer
            .append_event(serde_json::json!({
                "type": "tool_result",
                "call_id": "call-1",
                "tool": "desktop_observe",
                "ok": true,
                "output": { "ok": true }
            }))
            .expect("tool_result");
        writer
            .finish_operation("provider-1", JournalOperationOutcome::Succeeded)
            .expect("finish op");
        let mut assistant = JournalTurn::with_parent(
            "turn-a1",
            "turn-u1",
            JournalTurnRole::Assistant,
            "Desktop is ready.",
        );
        assistant.metadata = Some(serde_json::json!({
            "model": "deepseek-chat",
            "finish_reason": "stop",
            "usage": { "input_tokens": 120, "output_tokens": 18 }
        }));
        writer.append_turn(assistant).expect("append assistant");
        drop(writer);

        let live = SessionJournalReader::open_existing(&path).expect("open live");
        let fixture_path = dir.path().join("brain-session-fixture.jsonl");
        std::fs::write(&fixture_path, REAL_ZENPI_FIXTURE).expect("write fixture");
        let fixture = SessionJournalReader::open_existing(&fixture_path).expect("open fixture");

        assert_eq!(live.header().version, fixture.header().version);
        assert_eq!(live.records().len(), fixture.records().len());
        for (lrec, frec) in live.records().iter().zip(fixture.records().iter()) {
            assert_eq!(lrec.sequence, frec.sequence);
            assert_eq!(lrec.kind, frec.kind);
            let lkeys: std::collections::BTreeSet<&str> = lrec
                .value()
                .as_object()
                .expect("object")
                .keys()
                .map(String::as_str)
                .collect();
            let fkeys: std::collections::BTreeSet<&str> = frec
                .value()
                .as_object()
                .expect("object")
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(lkeys, fkeys, "top-level schema mismatch at seq {}", lrec.sequence);
            if lrec.kind == "event" {
                let le = lrec.value()["event"].as_object().expect("event obj");
                let fe = frec.value()["event"].as_object().expect("event obj");
                let le_keys: std::collections::BTreeSet<&str> =
                    le.keys().map(String::as_str).collect();
                let fe_keys: std::collections::BTreeSet<&str> =
                    fe.keys().map(String::as_str).collect();
                assert_eq!(le_keys, fe_keys, "event schema mismatch at seq {}", lrec.sequence);
            }
        }
    }
}
