//! SQLite persistence for Skydive task state, history, and the encrypted RTC
//! reservation (`PRAGMA user_version = 4`).
//!
//! Tables: `state`, `tasks`, `history_session`, `history_items`,
//! `rtc_reservation`. Task-state mutations are applied with strict optimistic
//! concurrency against `state_revision` (`revision_conflict`) and state-level
//! validation failures surface as `task_state_conflict`.
//!
//! The `rtc_reservation` payload is sealed with Windows DPAPI
//! (`CryptProtectData` / `CryptUnprotectData`, entropy
//! `Skydive WebRTC reservation v1`) on Windows. Non-Windows builds fall back to
//! a clearly marked plaintext envelope stored in the user's private app-data
//! SQLite file, documented on [`seal_reservation_payload`].

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};
use thiserror::Error;

use super::protocol::{
    HistoryItemRecord, HistorySession, MAX_ATTACHMENT_UPDATE_BYTES, MAX_EVENT_BYTES,
    MAX_SNAPSHOT_BYTES, TaskState, TaskStateMutation, TaskStateSnapshot, TaskStateTask,
    is_valid_history_item_ref, new_event_id,
};

/// Current SQLite schema version.
pub const SCHEMA_USER_VERSION: i32 = 4;
/// DPAPI application entropy for the reservation blob.
pub const RTC_RESERVATION_ENTROPY: &[u8] = b"Skydive WebRTC reservation v1";
/// Marker prefix used by the documented non-Windows plaintext fallback.
pub const RESERVATION_PLAIN_MARKER: &[u8] = b"cpr-skydive-reservation-plain-v1:";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS state (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    revision INTEGER NOT NULL,
    last_update_id TEXT,
    snapshot_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY,
    state TEXT NOT NULL,
    revision INTEGER NOT NULL,
    task_json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS history_session (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    id TEXT NOT NULL,
    number INTEGER NOT NULL,
    resume INTEGER NOT NULL,
    retention_days INTEGER NOT NULL,
    remaining_items INTEGER NOT NULL,
    last_item_sequence INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS history_items (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    created INTEGER NOT NULL,
    expires_at INTEGER,
    revision INTEGER NOT NULL,
    record_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rtc_reservation (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    id TEXT NOT NULL,
    encrypted BLOB NOT NULL,
    updated_at INTEGER NOT NULL
);
"#;

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum StateStoreError {
    #[error("SQLite error: {0}")]
    Sqlite(String),
    #[error("unsupported Skydive state schema version {0} (expected {SCHEMA_USER_VERSION})")]
    UnsupportedSchema(i32),
    #[error("revision_conflict: base revision {base_revision} does not match current revision {current_revision}")]
    RevisionConflict {
        base_revision: u64,
        current_revision: u64,
    },
    #[error("task_state_conflict: {update_id}: {message}")]
    TaskStateConflict { update_id: String, message: String },
    #[error("invalid Skydive history session: {0}")]
    InvalidHistorySession(String),
    #[error("Skydive history retention_days must be 14 or 30 (got {0})")]
    InvalidRetention(u32),
    #[error("invalid Skydive history item: {0}")]
    InvalidHistoryItem(String),
    #[error("Skydive history event exceeds 64 KiB (got {0} bytes)")]
    HistoryEventTooLarge(usize),
    #[error("History attachments exceed the 32 MiB update limit (got {0} bytes)")]
    AttachmentUpdateTooLarge(usize),
    #[error("Skydive task snapshot exceeds the 7 MiB limit (got {0} bytes)")]
    SnapshotTooLarge(usize),
    #[error("invalid rtc reservation: {0}")]
    InvalidReservation(String),
    #[error("rtc reservation crypto error: {0}")]
    Crypto(String),
}

impl StateStoreError {
    /// Stable error code for `revision_conflict` / `task_state_conflict`.
    #[must_use]
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::RevisionConflict { .. } => Some("revision_conflict"),
            Self::TaskStateConflict { .. } => Some("task_state_conflict"),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for StateStoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.to_string())
    }
}

/// Decrypted RTC reservation payload loaded from SQLite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtcReservationRecord {
    pub id: String,
    pub payload: Vec<u8>,
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Validates the combined attachment update size limit (32 MiB).
pub fn validate_attachment_update_size(total_bytes: usize) -> Result<(), StateStoreError> {
    if total_bytes > MAX_ATTACHMENT_UPDATE_BYTES {
        return Err(StateStoreError::AttachmentUpdateTooLarge(total_bytes));
    }
    Ok(())
}

/// Validates a single history event payload against the 64 KiB cap.
pub fn validate_history_event_size(payload_bytes: usize) -> Result<(), StateStoreError> {
    if payload_bytes > MAX_EVENT_BYTES {
        return Err(StateStoreError::HistoryEventTooLarge(payload_bytes));
    }
    Ok(())
}

/// Encrypts a reservation payload.
///
/// On Windows the payload is protected with DPAPI (`CryptProtectData`) using
/// the application entropy `Skydive WebRTC reservation v1`, so only the same
/// Windows user account can decrypt it. On non-Windows targets no OS keystore
/// binding exists in the dependency set, so the payload is stored with an
/// explicit `cpr-skydive-reservation-plain-v1:` marker inside the per-user
/// app-data SQLite file and relies on that file's permissions.
pub fn seal_reservation_payload(plain: &[u8]) -> Result<Vec<u8>, StateStoreError> {
    if plain.is_empty() {
        return Err(StateStoreError::InvalidReservation(
            "reservation payload is empty".to_owned(),
        ));
    }
    #[cfg(windows)]
    {
        dpapi_protect(plain)
    }
    #[cfg(not(windows))]
    {
        let mut sealed = Vec::with_capacity(RESERVATION_PLAIN_MARKER.len() + plain.len());
        sealed.extend_from_slice(RESERVATION_PLAIN_MARKER);
        sealed.extend_from_slice(plain);
        Ok(sealed)
    }
}

/// Reverses [`seal_reservation_payload`].
pub fn unseal_reservation_payload(sealed: &[u8]) -> Result<Vec<u8>, StateStoreError> {
    if sealed.is_empty() {
        return Err(StateStoreError::InvalidReservation(
            "reservation blob is empty".to_owned(),
        ));
    }
    #[cfg(windows)]
    {
        dpapi_unprotect(sealed)
    }
    #[cfg(not(windows))]
    {
        sealed
            .strip_prefix(RESERVATION_PLAIN_MARKER)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| {
                StateStoreError::InvalidReservation(
                    "non-Windows reservation blob is missing the plaintext marker".to_owned(),
                )
            })
    }
}

#[cfg(windows)]
fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>, StateStoreError> {
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptProtectData};

    let length = u32::try_from(plain.len())
        .map_err(|_| StateStoreError::InvalidReservation("payload too large".to_owned()))?;
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(RTC_RESERVATION_ENTROPY.len()).unwrap_or(u32::MAX),
        pbData: RTC_RESERVATION_ENTROPY.as_ptr().cast_mut(),
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: length,
        pbData: plain.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: `input` and `entropy` point to live buffers for the whole call;
    // `CryptProtectData` allocates `output.pbData` which is copied and freed
    // with `LocalFree` below. No prompt struct or reserved pointer is passed.
    let ok = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            &entropy,
            std::ptr::null(),
            std::ptr::null(),
            0,
            &mut output,
        )
    };
    if ok == 0 || output.pbData.is_null() {
        // SAFETY: `GetLastError` reads the calling thread's last-error code.
        let code = unsafe { GetLastError() };
        return Err(StateStoreError::Crypto(format!(
            "CryptProtectData failed (GetLastError={code})"
        )));
    }
    // SAFETY: `CryptProtectData` succeeded and returned a valid `cbData`-byte
    // allocation at `pbData`.
    let sealed = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    // SAFETY: `output.pbData` is an HLOCAL allocation owned by this call and
    // must be released with `LocalFree`.
    unsafe {
        LocalFree(output.pbData.cast());
    }
    Ok(sealed)
}

#[cfg(windows)]
fn dpapi_unprotect(sealed: &[u8]) -> Result<Vec<u8>, StateStoreError> {
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptUnprotectData};

    let length = u32::try_from(sealed.len())
        .map_err(|_| StateStoreError::InvalidReservation("blob too large".to_owned()))?;
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(RTC_RESERVATION_ENTROPY.len()).unwrap_or(u32::MAX),
        pbData: RTC_RESERVATION_ENTROPY.as_ptr().cast_mut(),
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: length,
        pbData: sealed.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: `input` and `entropy` point to live buffers for the whole call;
    // `CryptUnprotectData` allocates `output.pbData` which is copied and freed
    // with `LocalFree` below. No description pointer or prompt struct is used.
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            &entropy,
            std::ptr::null(),
            std::ptr::null(),
            0,
            &mut output,
        )
    };
    if ok == 0 || output.pbData.is_null() {
        // SAFETY: `GetLastError` reads the calling thread's last-error code.
        let code = unsafe { GetLastError() };
        return Err(StateStoreError::Crypto(format!(
            "CryptUnprotectData failed (GetLastError={code})"
        )));
    }
    // SAFETY: `CryptUnprotectData` succeeded and returned a valid `cbData`-byte
    // allocation at `pbData`.
    let plain = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    // SAFETY: `output.pbData` is an HLOCAL allocation owned by this call and
    // must be released with `LocalFree`.
    unsafe {
        LocalFree(output.pbData.cast());
    }
    Ok(plain)
}

/// SQLite-backed Skydive task state, history, and reservation store.
pub struct SkydiveStateStore {
    conn: Connection,
}

impl SkydiveStateStore {
    /// Opens (and migrates) a store at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StateStoreError> {
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    /// Opens an in-memory store (tests and ephemeral sessions).
    pub fn open_in_memory() -> Result<Self, StateStoreError> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self, StateStoreError> {
        let version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_USER_VERSION {
            return Err(StateStoreError::UnsupportedSchema(version));
        }
        conn.execute_batch(SCHEMA_SQL)?;
        conn.pragma_update(None, "user_version", SCHEMA_USER_VERSION)?;
        Ok(Self { conn })
    }

    /// Reads `PRAGMA user_version`.
    pub fn schema_version(&self) -> Result<i32, StateStoreError> {
        self.conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(StateStoreError::from)
    }

    /// Lists the schema tables (used by contract verification).
    pub fn table_names(&self) -> Result<Vec<String>, StateStoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut names = Vec::new();
        for row in rows {
            names.push(row?);
        }
        Ok(names)
    }

    /// Loads the persisted snapshot, or `None` when no state row exists.
    pub fn load_snapshot(&self) -> Result<Option<TaskStateSnapshot>, StateStoreError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT snapshot_json FROM state WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(json) => {
                let snapshot: TaskStateSnapshot = serde_json::from_str(&json)
                    .map_err(|err| StateStoreError::Sqlite(format!("corrupt state snapshot: {err}")))?;
                Ok(Some(snapshot))
            }
            None => Ok(None),
        }
    }

    /// Saves a complete snapshot (seeding or replacing persisted state).
    pub fn save_snapshot(&mut self, snapshot: &TaskStateSnapshot) -> Result<(), StateStoreError> {
        let json = serde_json::to_string(snapshot)
            .map_err(|err| StateStoreError::Sqlite(err.to_string()))?;
        if json.len() > MAX_SNAPSHOT_BYTES {
            return Err(StateStoreError::SnapshotTooLarge(json.len()));
        }
        self.write_snapshot_locked(snapshot, &json)
    }

    fn write_snapshot_locked(
        &mut self,
        snapshot: &TaskStateSnapshot,
        snapshot_json: &str,
    ) -> Result<(), StateStoreError> {
        let timestamp = now_unix_ms();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO state (singleton, revision, last_update_id, snapshot_json, updated_at)
             VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT(singleton) DO UPDATE SET
                 revision = excluded.revision,
                 last_update_id = excluded.last_update_id,
                 snapshot_json = excluded.snapshot_json,
                 updated_at = excluded.updated_at",
            params![
                snapshot.revision as i64,
                snapshot.last_update_id,
                snapshot_json,
                timestamp,
            ],
        )?;
        tx.execute("DELETE FROM tasks", [])?;
        for task in &snapshot.tasks {
            let task_json = serde_json::to_string(task)
                .map_err(|err| StateStoreError::Sqlite(err.to_string()))?;
            tx.execute(
                "INSERT INTO tasks (id, state, revision, task_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    task.id,
                    task.state.as_str(),
                    snapshot.revision as i64,
                    task_json,
                    timestamp,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Applies a state mutation with strict base-revision concurrency checking.
    ///
    /// Returns the new snapshot (with `revision = base_revision + 1`).
    pub fn apply_mutation(
        &mut self,
        mutation: &TaskStateMutation,
    ) -> Result<TaskStateSnapshot, StateStoreError> {
        if mutation.update_id.trim().is_empty() {
            return Err(StateStoreError::TaskStateConflict {
                update_id: mutation.update_id.clone(),
                message: "state mutation is missing update_id".to_owned(),
            });
        }
        for task in &mutation.upsert_tasks {
            if task.id.trim().is_empty() {
                return Err(StateStoreError::TaskStateConflict {
                    update_id: mutation.update_id.clone(),
                    message: "task id must not be empty".to_owned(),
                });
            }
        }
        let current = self
            .load_snapshot()?
            .unwrap_or_else(TaskStateSnapshot::default);
        if current.last_update_id.as_deref() == Some(mutation.update_id.as_str()) {
            return Err(StateStoreError::TaskStateConflict {
                update_id: mutation.update_id.clone(),
                message: "duplicate state mutation update_id".to_owned(),
            });
        }
        if mutation.base_revision != current.revision {
            return Err(StateStoreError::RevisionConflict {
                base_revision: mutation.base_revision,
                current_revision: current.revision,
            });
        }

        let mut tasks: Vec<TaskStateTask> = current.tasks.clone();
        for upsert in &mutation.upsert_tasks {
            if let Some(existing) = tasks.iter_mut().find(|task| task.id == upsert.id) {
                *existing = upsert.clone();
            } else {
                tasks.push(upsert.clone());
            }
        }
        if !mutation.delete_task_ids.is_empty() {
            tasks.retain(|task| !mutation.delete_task_ids.contains(&task.id));
        }
        let mut next = TaskStateSnapshot {
            version: current.version,
            revision: current.revision.saturating_add(1),
            last_update_id: Some(mutation.update_id.clone()),
            next_task_id: mutation.next_task_id.or(current.next_task_id),
            tasks,
            files: current.files,
            items: current.items,
            deferred_tasks: current.deferred_tasks,
            deferred_files: current.deferred_files,
        };
        if next.version == 0 {
            next.version = 1;
        }
        let json = serde_json::to_string(&next)
            .map_err(|err| StateStoreError::Sqlite(err.to_string()))?;
        if json.len() > MAX_SNAPSHOT_BYTES {
            return Err(StateStoreError::TaskStateConflict {
                update_id: mutation.update_id.clone(),
                message: format!(
                    "task snapshot exceeds the 7 MiB limit ({} bytes)",
                    json.len()
                ),
            });
        }
        self.write_snapshot_locked(&next, &json)?;
        Ok(next)
    }

    /// Applies a task lifecycle transition (`activate` / `dismiss` / `finish`)
    /// against the stored state using one atomic mutation.
    ///
    /// - `activate`: the target task becomes `active`; any other active task is
    ///   demoted to `queued`.
    /// - `dismiss` / `finish`: the target task becomes `done`.
    pub fn apply_task_lifecycle(
        &mut self,
        task_id: &str,
        state: TaskState,
        title: Option<&str>,
        submission_id: Option<&str>,
    ) -> Result<TaskStateSnapshot, StateStoreError> {
        let task_id = task_id.trim();
        if task_id.is_empty() {
            return Err(StateStoreError::TaskStateConflict {
                update_id: String::new(),
                message: "task lifecycle command is missing task_id".to_owned(),
            });
        }
        let current = self
            .load_snapshot()?
            .unwrap_or_else(TaskStateSnapshot::default);
        let mut upserts = Vec::new();
        if state == TaskState::Active {
            for task in &current.tasks {
                if task.id != task_id && task.state == TaskState::Active {
                    let mut demoted = task.clone();
                    demoted.state = TaskState::Queued;
                    upserts.push(demoted);
                }
            }
        }
        let mut target = current
            .tasks
            .iter()
            .find(|task| task.id == task_id)
            .cloned()
            .unwrap_or_else(|| TaskStateTask::new(task_id, state));
        target.state = state;
        if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
            target.title = Some(title.to_owned());
        }
        if let Some(submission_id) = submission_id.filter(|id| !id.is_empty()) {
            target.submission_id = Some(submission_id.to_owned());
        }
        if state == TaskState::Active {
            target.activated = Some(Value::from(now_unix_ms()));
        } else if state == TaskState::Done {
            target.deactivated = Some(Value::from(now_unix_ms()));
        }
        if state == TaskState::Done && target.reason.is_none() {
            target.reason = Some("completed".to_owned());
        }
        upserts.push(target);
        let next_task_id = current.next_task_id.map(|next| {
            if current.tasks.iter().any(|task| task.id == task_id) {
                next
            } else {
                next.saturating_add(1)
            }
        });
        let mutation = TaskStateMutation {
            update_id: new_event_id(),
            base_revision: current.revision,
            origin_event_id: None,
            next_task_id,
            upsert_tasks: upserts,
            delete_task_ids: Vec::new(),
        };
        self.apply_mutation(&mutation)
    }

    /// Lists all tasks stored in the `tasks` table.
    pub fn stored_tasks(&self) -> Result<Vec<TaskStateTask>, StateStoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT task_json FROM tasks ORDER BY id")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut tasks = Vec::new();
        for row in rows {
            let json = row?;
            let task: TaskStateTask = serde_json::from_str(&json)
                .map_err(|err| StateStoreError::Sqlite(format!("corrupt task row: {err}")))?;
            tasks.push(task);
        }
        Ok(tasks)
    }

    /// Forgets finished tasks that ended before `cutoff_unix_ms` and returns how many.
    /// Unfinished tasks, and finished ones without an end time, are kept.
    pub fn prune_finished_tasks(&mut self, cutoff_unix_ms: i64) -> Result<usize, StateStoreError> {
        let Some(current) = self.load_snapshot()? else {
            return Ok(0);
        };
        let expired: Vec<String> = current
            .tasks
            .iter()
            .filter(|task| {
                task.state == TaskState::Done
                    && task
                        .deactivated
                        .as_ref()
                        .and_then(Value::as_i64)
                        .is_some_and(|ended| ended < cutoff_unix_ms)
            })
            .map(|task| task.id.clone())
            .collect();
        if expired.is_empty() {
            return Ok(0);
        }
        let count = expired.len();
        self.apply_mutation(&TaskStateMutation {
            update_id: new_event_id(),
            base_revision: current.revision,
            origin_event_id: None,
            next_task_id: current.next_task_id,
            upsert_tasks: Vec::new(),
            delete_task_ids: expired,
        })?;
        Ok(count)
    }

    /// Persists the history session after validating UUID and retention.
    pub fn save_history_session(
        &mut self,
        session: &HistorySession,
    ) -> Result<(), StateStoreError> {
        session.validate().map_err(|err| match err {
            super::protocol::ProtocolError::InvalidRetention(days) => {
                StateStoreError::InvalidRetention(days)
            }
            other => StateStoreError::InvalidHistorySession(other.to_string()),
        })?;
        self.conn.execute(
            "INSERT INTO history_session
                (singleton, id, number, resume, retention_days, remaining_items, last_item_sequence)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(singleton) DO UPDATE SET
                id = excluded.id,
                number = excluded.number,
                resume = excluded.resume,
                retention_days = excluded.retention_days,
                remaining_items = excluded.remaining_items,
                last_item_sequence = excluded.last_item_sequence",
            params![
                session.id,
                session.number as i64,
                i64::from(session.resume),
                session.retention_days as i64,
                session.remaining_items as i64,
                session.last_item_sequence as i64,
            ],
        )?;
        Ok(())
    }

    /// Loads the persisted history session.
    pub fn load_history_session(&self) -> Result<Option<HistorySession>, StateStoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, number, resume, retention_days, remaining_items, last_item_sequence
                 FROM history_session WHERE singleton = 1",
                [],
                |row| {
                    Ok(HistorySession {
                        id: row.get(0)?,
                        number: row.get::<_, i64>(1)? as u64,
                        resume: row.get::<_, i64>(2)? != 0,
                        retention_days: row.get::<_, i64>(3)? as u32,
                        remaining_items: row.get::<_, i64>(4)? as u64,
                        last_item_sequence: row.get::<_, i64>(5)? as u64,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Inserts or replaces one history item after validating size and id shape.
    pub fn append_history_item(&mut self, item: &HistoryItemRecord) -> Result<(), StateStoreError> {
        if !is_valid_history_item_ref(&item.id) {
            return Err(StateStoreError::InvalidHistoryItem(format!(
                "history item id {:?} does not match sessionN/windowM/itemNNNNNN",
                item.id
            )));
        }
        let record_json = serde_json::to_string(item)
            .map_err(|err| StateStoreError::Sqlite(err.to_string()))?;
        validate_history_event_size(record_json.len())?;
        self.conn.execute(
            "INSERT INTO history_items (id, kind, created, expires_at, revision, record_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                kind = excluded.kind,
                created = excluded.created,
                expires_at = excluded.expires_at,
                revision = excluded.revision,
                record_json = excluded.record_json",
            params![
                item.id,
                item.kind,
                item.created,
                item.expires_at,
                item.revision as i64,
                record_json,
            ],
        )?;
        Ok(())
    }

    /// Lists stored history items ordered by creation time then id.
    pub fn history_items(&self) -> Result<Vec<HistoryItemRecord>, StateStoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT record_json FROM history_items ORDER BY created, id")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut items = Vec::new();
        for row in rows {
            let json = row?;
            let item: HistoryItemRecord = serde_json::from_str(&json)
                .map_err(|err| StateStoreError::Sqlite(format!("corrupt history row: {err}")))?;
            items.push(item);
        }
        Ok(items)
    }

    /// Stores the RTC reservation payload encrypted at rest.
    pub fn store_rtc_reservation(
        &mut self,
        id: &str,
        payload: &[u8],
    ) -> Result<(), StateStoreError> {
        if id.trim().is_empty() {
            return Err(StateStoreError::InvalidReservation(
                "reservation id is empty".to_owned(),
            ));
        }
        let sealed = seal_reservation_payload(payload)?;
        self.conn.execute(
            "INSERT INTO rtc_reservation (singleton, id, encrypted, updated_at)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT(singleton) DO UPDATE SET
                id = excluded.id,
                encrypted = excluded.encrypted,
                updated_at = excluded.updated_at",
            params![id, sealed, now_unix_ms()],
        )?;
        Ok(())
    }

    /// Loads the raw sealed reservation blob without decrypting it.
    pub fn raw_rtc_reservation(
        &self,
    ) -> Result<Option<(String, Vec<u8>)>, StateStoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, encrypted FROM rtc_reservation WHERE singleton = 1",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?;
        Ok(row)
    }

    /// Loads and decrypts the stored RTC reservation payload.
    pub fn load_rtc_reservation(&self) -> Result<Option<RtcReservationRecord>, StateStoreError> {
        let Some((id, sealed)) = self.raw_rtc_reservation()? else {
            return Ok(None);
        };
        let payload = unseal_reservation_payload(&sealed)?;
        Ok(Some(RtcReservationRecord { id, payload }))
    }

    /// Removes the stored reservation.
    pub fn clear_rtc_reservation(&mut self) -> Result<(), StateStoreError> {
        self.conn
            .execute("DELETE FROM rtc_reservation WHERE singleton = 1", [])?;
        Ok(())
    }
}

/// Convenience: build a task snapshot for bootstrap payloads from a store.
pub fn snapshot_or_default(
    store: &SkydiveStateStore,
) -> Result<TaskStateSnapshot, StateStoreError> {
    Ok(store
        .load_snapshot()?
        .unwrap_or_else(TaskStateSnapshot::default))
}

/// Optional helper to build an empty files map (kept for callers that need a
/// typed JSON object value for snapshot extensions).
#[must_use]
pub fn empty_json_object() -> Value {
    Value::Object(Map::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_uses_user_version_4_and_required_tables() {
        let store = SkydiveStateStore::open_in_memory().expect("open store");
        assert_eq!(store.schema_version().expect("version"), 4);
        let tables = store.table_names().expect("tables");
        for required in [
            "state",
            "tasks",
            "history_session",
            "history_items",
            "rtc_reservation",
        ] {
            assert!(tables.iter().any(|name| name == required), "missing {required}");
        }
    }

    #[test]
    fn mutation_revision_conflict_and_lifecycle() {
        let mut store = SkydiveStateStore::open_in_memory().expect("open store");
        let initial = store
            .apply_task_lifecycle("task-1", TaskState::Active, Some("First"), None)
            .expect("activate");
        assert_eq!(initial.revision, 1);
        assert_eq!(initial.tasks.len(), 1);
        assert_eq!(initial.tasks[0].state, TaskState::Active);

        let second = store
            .apply_task_lifecycle("task-2", TaskState::Active, Some("Second"), Some("sub_1"))
            .expect("activate second");
        assert_eq!(second.revision, 2);
        let first = second.tasks.iter().find(|t| t.id == "task-1").expect("task-1");
        assert_eq!(first.state, TaskState::Queued);
        let second_task = second.tasks.iter().find(|t| t.id == "task-2").expect("task-2");
        assert_eq!(second_task.state, TaskState::Active);
        assert_eq!(second_task.submission_id.as_deref(), Some("sub_1"));

        let conflict = store
            .apply_mutation(&TaskStateMutation {
                update_id: "upd_stale".to_owned(),
                base_revision: 1,
                origin_event_id: None,
                next_task_id: None,
                upsert_tasks: vec![TaskStateTask::new("task-3", TaskState::Queued)],
                delete_task_ids: Vec::new(),
            })
            .expect_err("stale revision must conflict");
        assert_eq!(conflict.code(), Some("revision_conflict"));
        assert!(conflict.to_string().contains("revision_conflict"));
        assert!(matches!(
            conflict,
            StateStoreError::RevisionConflict {
                base_revision: 1,
                current_revision: 2
            }
        ));

        let done = store
            .apply_task_lifecycle("task-2", TaskState::Done, None, None)
            .expect("finish");
        assert_eq!(done.revision, 3);
        assert_eq!(
            done.tasks.iter().find(|t| t.id == "task-2").expect("task-2").state,
            TaskState::Done
        );

        let duplicate = store
            .apply_mutation(&TaskStateMutation {
                update_id: done.last_update_id.clone().unwrap_or_default(),
                base_revision: done.revision,
                origin_event_id: None,
                next_task_id: None,
                upsert_tasks: Vec::new(),
                delete_task_ids: Vec::new(),
            })
            .expect_err("duplicate update id conflicts");
        assert_eq!(duplicate.code(), Some("task_state_conflict"));
    }

    #[test]
    fn history_session_validates_uuid_and_retention() {
        let mut store = SkydiveStateStore::open_in_memory().expect("open store");
        let valid = HistorySession {
            id: "00000000-0000-4000-8000-000000000000".to_owned(),
            number: 1,
            resume: true,
            retention_days: 14,
            remaining_items: 0,
            last_item_sequence: 0,
        };
        store.save_history_session(&valid).expect("valid session");
        assert_eq!(store.load_history_session().expect("load"), Some(valid));

        let bad_uuid = HistorySession {
            id: "not-a-uuid".to_owned(),
            retention_days: 30,
            ..HistorySession {
                id: String::new(),
                number: 2,
                resume: false,
                retention_days: 30,
                remaining_items: 0,
                last_item_sequence: 0,
            }
        };
        assert!(store.save_history_session(&bad_uuid).is_err());

        let bad_retention = HistorySession {
            id: "00000000-0000-4000-8000-000000000000".to_owned(),
            number: 3,
            resume: false,
            retention_days: 7,
            remaining_items: 0,
            last_item_sequence: 0,
        };
        assert_eq!(
            store.save_history_session(&bad_retention),
            Err(StateStoreError::InvalidRetention(7))
        );
    }

    #[test]
    fn pruning_forgets_only_tasks_that_finished_before_the_cutoff() {
        let mut store = SkydiveStateStore::open_in_memory().expect("open store");
        for id in ["t-old", "t-running"] {
            store
                .apply_task_lifecycle(id, TaskState::Active, Some(id), None)
                .expect("activate");
        }
        store
            .apply_task_lifecycle("t-old", TaskState::Done, None, None)
            .expect("finish");
        let revision = store.load_snapshot().unwrap().unwrap().revision;

        assert_eq!(store.prune_finished_tasks(1), Ok(0));
        assert_eq!(store.load_snapshot().unwrap().unwrap().revision, revision);

        assert_eq!(store.prune_finished_tasks(now_unix_ms() + 1_000), Ok(1));
        let left: Vec<String> = store
            .stored_tasks()
            .expect("tasks")
            .into_iter()
            .map(|task| task.id)
            .collect();
        assert_eq!(left, ["t-running"]);
    }

    #[test]
    fn history_items_store_and_validate() {
        let mut store = SkydiveStateStore::open_in_memory().expect("open store");
        let item = HistoryItemRecord {
            id: "session1/window0/item000001".to_owned(),
            kind: "userText".to_owned(),
            created: 100,
            expires_at: Some(200),
            revision: 1,
            text: Some("hello".to_owned()),
            payload: None,
        };
        store.append_history_item(&item).expect("append");
        assert_eq!(store.history_items().expect("list"), vec![item]);
        let bad = HistoryItemRecord {
            id: "session0/window0/item000001".to_owned(),
            kind: "userText".to_owned(),
            created: 100,
            expires_at: None,
            revision: 1,
            text: None,
            payload: None,
        };
        assert!(store.append_history_item(&bad).is_err());
        assert!(validate_history_event_size(MAX_EVENT_BYTES + 1).is_err());
        assert!(validate_attachment_update_size(MAX_ATTACHMENT_UPDATE_BYTES + 1).is_err());
    }

    #[test]
    fn rtc_reservation_round_trips_and_is_encrypted_on_windows() {
        let mut store = SkydiveStateStore::open_in_memory().expect("open store");
        let payload = b"{\"sdp\":\"v=0 fake reservation payload\",\"session_id\":\"rtc_1\"}";
        store
            .store_rtc_reservation("reservation-1", payload)
            .expect("store");
        let loaded = store
            .load_rtc_reservation()
            .expect("load")
            .expect("present");
        assert_eq!(loaded.id, "reservation-1");
        assert_eq!(loaded.payload, payload);
        let (_, raw) = store.raw_rtc_reservation().expect("raw").expect("raw present");
        #[cfg(windows)]
        assert_ne!(raw.as_slice(), payload.as_slice(), "DPAPI must encrypt at rest");
        store.clear_rtc_reservation().expect("clear");
        assert_eq!(store.load_rtc_reservation().expect("load"), None);
    }
}
