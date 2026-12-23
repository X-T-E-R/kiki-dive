//! Durable session supervisor core: bounded replay ring, atomic `0600` scene
//! checkpoints, and owner-only Unix domain socket local reattach.
//!
//! Strictly memory-safe (zero raw-pointer blocks; inherits `#![forbid]` from
//! `src/synergy/mod.rs`) and free of UI or transport leaf imports. Peer
//! credential checks delegate to `crate::pty_shell::peer_uid`.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::synergy::{SYNERGY_SCHEMA_VERSION, SessionRecoverySnapshot, bento};

/// Default per-pane FIFO replay ring buffer size (`512 KiB`).
pub const DEFAULT_RING_BYTES: usize = 512 * 1024;
/// Hard upper bound on any per-pane replay ring buffer (`512 KiB`).
pub const MAX_RING_BYTES: usize = DEFAULT_RING_BYTES;
/// Schema version for persisted [`SceneCheckpoint`] envelopes.
pub const CHECKPOINT_SCHEMA_VERSION: u32 = 1;
/// Hard cap on serialized checkpoint file bytes (`2 MiB`).
pub const MAX_CHECKPOINT_BYTES: usize = 2 * 1024 * 1024;
/// Maximum workspaces stored in a single scene checkpoint.
pub const MAX_CHECKPOINT_WORKSPACES: usize = 64;
/// Maximum pages stored per workspace checkpoint.
pub const MAX_CHECKPOINT_PAGES_PER_WORKSPACE: usize = 64;
/// Maximum panes stored per page checkpoint.
pub const MAX_CHECKPOINT_PANES_PER_PAGE: usize = 256;
/// Maximum detached goal daemons recorded per scene checkpoint.
pub const MAX_CHECKPOINT_DAEMONS: usize = 64;
/// Maximum framed JSON message bytes accepted on the local UDS socket (`1 MiB`).
pub const MAX_UDS_MESSAGE_BYTES: usize = 1024 * 1024;
/// Maximum decoded input write bytes accepted in a single UDS `write` call (`64 KiB`).
pub const MAX_UDS_WRITE_BYTES: usize = 64 * 1024;
/// Historical key prefix written into `headless_last_sequence` by the retired
/// `/goal` daemon supervisor; stripped from live headless resume cursors.
pub const RETIRED_GOAL_CURSOR_PREFIX: &str = "goal:";

/// Returns `true` when `key` belongs to the retired `goal:<target>` namespace.
pub fn is_retired_goal_cursor_key(key: &str) -> bool {
    key.starts_with(RETIRED_GOAL_CURSOR_PREFIX)
}

/// Cursor domain 1: monotonic byte-stream offset in a durable PTY [`OutputRing`].
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct PtyByteCursor(pub u64);

impl PtyByteCursor {
    pub const fn new(offset: u64) -> Self {
        Self(offset)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }

    pub const fn advance_to(self, next: Self) -> Self {
        if next.0 > self.0 { next } else { self }
    }
}

/// Cursor domain 2: monotonic LF-JSONL event sequence for a live headless agent.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct HeadlessEventSeq(pub u64);

impl HeadlessEventSeq {
    pub const fn new(seq: u64) -> Self {
        Self(seq)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Return the next unseen sequence cursor (`seq + 1`), or `None` on overflow.
    pub const fn next_from_sequence(self) -> Option<u64> {
        self.0.checked_add(1)
    }

    pub const fn advance_to(self, next: Self) -> Self {
        if next.0 > self.0 { next } else { self }
    }
}

/// Cursor domain 3: read-only historical counter decoded from retired
/// `goal_daemons` / `goal:<target>` checkpoints. Never resumed or re-executed.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RetiredGoalCursor {
    pub key: String,
    pub target: String,
    pub attempts_used: u64,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors emitted by durable ring, checkpoint, and UDS operations.
#[derive(Debug, Error)]
pub enum DurableError {
    #[error("unsupported checkpoint schema version {found} (expected {expected})")]
    SchemaVersion { found: u32, expected: u32 },
    #[error("checkpoint size {found} bytes exceeds maximum {max} bytes")]
    CheckpointTooLarge { found: usize, max: usize },
    #[error("UDS message size {found} bytes exceeds maximum {max} bytes")]
    MessageTooLarge { found: usize, max: usize },
    #[error("checkpoint checksum mismatch (file corrupted or tampered)")]
    ChecksumMismatch,
    #[error("insecure permissions {mode:#o} on `{path}`")]
    InsecurePermissions { path: PathBuf, mode: u32 },
    #[error("unexpected owner uid {owner_uid} on `{path}` (expected {expected_uid})")]
    UnauthorizedOwner {
        path: PathBuf,
        owner_uid: u32,
        expected_uid: u32,
    },
    #[error("rejected UDS peer uid {peer_uid} (expected {expected_uid})")]
    UnauthorizedPeer { peer_uid: u32, expected_uid: u32 },
    #[error("refusing to operate on symbolic link `{0}`")]
    SymlinkRefused(PathBuf),
    #[error("expected regular file at `{0}`")]
    NotRegularFile(PathBuf),
    #[error("expected directory at `{0}`")]
    NotDirectory(PathBuf),
    #[error("expected Unix domain socket at `{0}`")]
    NotSocket(PathBuf),
    #[error("Unix domain socket `{0}` is already active")]
    SocketInUse(PathBuf),
    #[error("invalid checkpoint: {0}")]
    InvalidCheckpoint(String),
    #[error(transparent)]
    InvalidLayout(#[from] bento::BentoError),
    #[error("JSON error: {0}")]
    Json(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("unsupported on this platform: {0}")]
    Unsupported(String),
}

/// Snapshot slice returned by [`OutputRing::snapshot`] or [`OutputRing::read_since`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RingSnapshot {
    pub bytes: Vec<u8>,
    pub seq: u64,
    pub base_seq: u64,
    pub dropped_bytes: u64,
    pub truncated: bool,
}

/// Bounded FIFO replay ring buffer for a single pane's PTY output stream.
///
/// Storage grows lazily up to `capacity` (clamped at [`MAX_RING_BYTES`]) so
/// idle panes avoid eager `512 KiB` allocations.
#[derive(Clone, Debug)]
pub struct OutputRing {
    buf: VecDeque<u8>,
    capacity: usize,
    seq: u64,
    dropped_bytes: u64,
}

impl Default for OutputRing {
    fn default() -> Self {
        Self::new(DEFAULT_RING_BYTES)
    }
}

impl OutputRing {
    /// Construct a ring capped at `capacity.min(MAX_RING_BYTES)`.
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            capacity: capacity.min(MAX_RING_BYTES),
            seq: 0,
            dropped_bytes: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Monotonic cumulative byte offset of the next byte to be pushed.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Typed PTY byte-stream cursor at the head of the ring.
    pub fn byte_cursor(&self) -> PtyByteCursor {
        PtyByteCursor::new(self.seq)
    }

    /// Earliest byte offset still retained inside the ring.
    pub fn base_seq(&self) -> u64 {
        self.seq.saturating_sub(self.buf.len() as u64)
    }

    /// Typed PTY byte-stream cursor at the oldest retained byte in the ring.
    pub fn base_byte_cursor(&self) -> PtyByteCursor {
        PtyByteCursor::new(self.base_seq())
    }

    /// Total bytes evicted or dropped since ring creation.
    pub fn dropped_bytes(&self) -> u64 {
        self.dropped_bytes
    }

    /// Append bytes in FIFO order, evicting oldest bytes if over capacity.
    /// Returns the updated sequence cursor.
    pub fn push(&mut self, bytes: &[u8]) -> u64 {
        if bytes.is_empty() {
            return self.seq;
        }
        self.seq = self.seq.saturating_add(bytes.len() as u64);
        if self.capacity == 0 {
            self.dropped_bytes = self.dropped_bytes.saturating_add(bytes.len() as u64);
            return self.seq;
        }
        if bytes.len() >= self.capacity {
            let skipped = bytes.len() - self.capacity;
            self.dropped_bytes = self
                .dropped_bytes
                .saturating_add(self.buf.len() as u64)
                .saturating_add(skipped as u64);
            self.buf.clear();
            self.buf.extend(&bytes[skipped..]);
            return self.seq;
        }
        let overflow = (self.buf.len() + bytes.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.dropped_bytes = self.dropped_bytes.saturating_add(overflow as u64);
        }
        self.buf.extend(bytes);
        self.seq
    }

    /// Return the full retained ring contents and sequence metadata.
    pub fn snapshot(&self) -> RingSnapshot {
        let mut bytes = Vec::with_capacity(self.buf.len());
        let (front, back) = self.buf.as_slices();
        bytes.extend_from_slice(front);
        bytes.extend_from_slice(back);
        RingSnapshot {
            bytes,
            seq: self.seq,
            base_seq: self.base_seq(),
            dropped_bytes: self.dropped_bytes,
            truncated: self.dropped_bytes > 0,
        }
    }

    /// Return bytes pushed after `since_seq`, reporting truncation if `since_seq`
    /// predates the oldest retained offset.
    pub fn read_since(&self, since_seq: u64) -> RingSnapshot {
        let base_seq = self.base_seq();
        if since_seq >= self.seq {
            return RingSnapshot {
                bytes: Vec::new(),
                seq: self.seq,
                base_seq,
                dropped_bytes: self.dropped_bytes,
                truncated: false,
            };
        }
        let truncated = since_seq < base_seq;
        let skip = since_seq.saturating_sub(base_seq) as usize;
        let remaining = self.buf.len().saturating_sub(skip);
        let mut bytes = Vec::with_capacity(remaining);
        for &byte in self.buf.iter().skip(skip) {
            bytes.push(byte);
        }
        RingSnapshot {
            bytes,
            seq: self.seq,
            base_seq,
            dropped_bytes: self.dropped_bytes,
            truncated,
        }
    }
    /// Typed variant of [`Self::read_since`] accepting a [`PtyByteCursor`].
    pub fn read_since_cursor(&self, since: PtyByteCursor) -> RingSnapshot {
        self.read_since(since.as_u64())
    }
}

/// Active pane state stored inside a [`PageCheckpoint`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneCheckpoint {
    pub pane_id: String,
    pub pty_id: String,
    pub cwd: String,
    #[serde(default)]
    pub ring_seq: u64,
}

impl PaneCheckpoint {
    /// Read the pane's durable PTY byte-stream cursor.
    pub const fn byte_cursor(&self) -> PtyByteCursor {
        PtyByteCursor::new(self.ring_seq)
    }

    /// Update the pane's durable PTY byte-stream cursor monotonically.
    pub fn advance_byte_cursor(&mut self, cursor: PtyByteCursor) {
        self.ring_seq = self.byte_cursor().advance_to(cursor).as_u64();
    }
}

/// L2 page checkpoint holding a `BentoLayoutSpec` v1 and its active panes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageCheckpoint {
    pub page_id: String,
    pub cwd: String,
    pub layout: bento::BentoLayoutSpec,
    #[serde(default)]
    pub panes: Vec<PaneCheckpoint>,
}

/// L1 workspace checkpoint grouping L2 pages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCheckpoint {
    pub workspace_id: String,
    pub active_page_id: String,
    #[serde(default)]
    pub pages: Vec<PageCheckpoint>,
}

/// Recovery metadata for a detached `/goal` daemon recorded in [`SceneCheckpoint`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalDaemonCheckpoint {
    pub target: String,
    #[serde(default)]
    pub goal_id: String,
    pub session_path: String,
    pub status: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub pid_alive: bool,
    #[serde(default)]
    pub attempts_used: u32,
    #[serde(default)]
    pub receipt_count: usize,
    #[serde(default)]
    pub latest_receipt_status: Option<String>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// Durable scene checkpoint covering L1/L2 workspaces, `BentoLayoutSpec` v1,
/// active pane PTY IDs + CWDs, headless agent `last_sequence` watermarks, and
/// detached `/goal` supervisor records.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneCheckpoint {
    pub schema_version: u32,
    pub active_workspace_id: String,
    #[serde(default)]
    pub workspaces: Vec<WorkspaceCheckpoint>,
    #[serde(default)]
    pub headless_last_sequence: BTreeMap<String, u64>,
    #[serde(default)]
    pub goal_daemons: Vec<GoalDaemonCheckpoint>,
    pub updated_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointEnvelope {
    schema_version: u32,
    sha256: String,
    checkpoint: SceneCheckpoint,
}

impl SceneCheckpoint {
    pub fn new(
        active_workspace_id: impl Into<String>,
        workspaces: Vec<WorkspaceCheckpoint>,
        updated_ms: u64,
    ) -> Self {
        Self {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            active_workspace_id: active_workspace_id.into(),
            workspaces,
            headless_last_sequence: BTreeMap::new(),
            goal_daemons: Vec::new(),
            updated_ms,
        }
    }

    /// Validate schema version, cardinality bounds, IDs, uniqueness, and all
    /// embedded `BentoLayoutSpec` v1 trees.
    pub fn validate(&self) -> Result<(), DurableError> {
        if self.schema_version != CHECKPOINT_SCHEMA_VERSION {
            return Err(DurableError::SchemaVersion {
                found: self.schema_version,
                expected: CHECKPOINT_SCHEMA_VERSION,
            });
        }
        if self.workspaces.len() > MAX_CHECKPOINT_WORKSPACES {
            return Err(DurableError::InvalidCheckpoint(format!(
                "workspace count {} exceeds maximum {MAX_CHECKPOINT_WORKSPACES}",
                self.workspaces.len()
            )));
        }
        if self.goal_daemons.len() > MAX_CHECKPOINT_DAEMONS {
            return Err(DurableError::InvalidCheckpoint(format!(
                "goal daemon count {} exceeds maximum {MAX_CHECKPOINT_DAEMONS}",
                self.goal_daemons.len()
            )));
        }
        let mut ws_ids = BTreeSet::new();
        for workspace in &self.workspaces {
            validate_id(&workspace.workspace_id, "workspace_id")?;
            if !ws_ids.insert(workspace.workspace_id.as_str()) {
                return Err(DurableError::InvalidCheckpoint(format!(
                    "duplicate workspace_id `{}`",
                    workspace.workspace_id
                )));
            }
            if workspace.pages.len() > MAX_CHECKPOINT_PAGES_PER_WORKSPACE {
                return Err(DurableError::InvalidCheckpoint(format!(
                    "page count {} in workspace `{}` exceeds maximum {MAX_CHECKPOINT_PAGES_PER_WORKSPACE}",
                    workspace.pages.len(),
                    workspace.workspace_id
                )));
            }
            let mut page_ids = BTreeSet::new();
            for page in &workspace.pages {
                validate_id(&page.page_id, "page_id")?;
                validate_no_nul(&page.cwd, "page.cwd")?;
                if !page_ids.insert(page.page_id.as_str()) {
                    return Err(DurableError::InvalidCheckpoint(format!(
                        "duplicate page_id `{}` in workspace `{}`",
                        page.page_id, workspace.workspace_id
                    )));
                }
                page.layout.validate()?;
                if page.panes.len() > MAX_CHECKPOINT_PANES_PER_PAGE {
                    return Err(DurableError::InvalidCheckpoint(format!(
                        "pane count {} in page `{}` exceeds maximum {MAX_CHECKPOINT_PANES_PER_PAGE}",
                        page.panes.len(),
                        page.page_id
                    )));
                }
                let mut pane_ids = BTreeSet::new();
                let mut pty_ids = BTreeSet::new();
                for pane in &page.panes {
                    validate_id(&pane.pane_id, "pane_id")?;
                    validate_id(&pane.pty_id, "pty_id")?;
                    validate_no_nul(&pane.cwd, "pane.cwd")?;
                    if !pane_ids.insert(pane.pane_id.as_str()) {
                        return Err(DurableError::InvalidCheckpoint(format!(
                            "duplicate pane_id `{}` in page `{}`",
                            pane.pane_id, page.page_id
                        )));
                    }
                    if !pty_ids.insert(pane.pty_id.as_str()) {
                        return Err(DurableError::InvalidCheckpoint(format!(
                            "duplicate pty_id `{}` in page `{}`",
                            pane.pty_id, page.page_id
                        )));
                    }
                }
            }
            if !workspace.pages.is_empty() && !page_ids.contains(workspace.active_page_id.as_str())
            {
                return Err(DurableError::InvalidCheckpoint(format!(
                    "active_page_id `{}` missing in workspace `{}`",
                    workspace.active_page_id, workspace.workspace_id
                )));
            }
        }
        if !self.workspaces.is_empty() && !ws_ids.contains(self.active_workspace_id.as_str()) {
            return Err(DurableError::InvalidCheckpoint(format!(
                "active_workspace_id `{}` missing in workspaces",
                self.active_workspace_id
            )));
        }
        for key in self.headless_last_sequence.keys() {
            validate_id(key, "headless_last_sequence key")?;
        }
        let mut daemon_keys = BTreeSet::new();
        for daemon in &self.goal_daemons {
            validate_id(&daemon.target, "goal_daemon.target")?;
            validate_no_nul(&daemon.session_path, "goal_daemon.session_path")?;
            validate_id(&daemon.status, "goal_daemon.status")?;
            if !daemon_keys.insert((daemon.target.as_str(), daemon.session_path.as_str())) {
                return Err(DurableError::InvalidCheckpoint(format!(
                    "duplicate goal daemon `{}` for `{}`",
                    daemon.target, daemon.session_path
                )));
            }
        }
        Ok(())
    }

    /// Return PTY byte-stream cursors keyed by `pty_id` (cursor domain 1).
    pub fn pty_byte_cursors(&self) -> BTreeMap<String, PtyByteCursor> {
        let mut cursors = BTreeMap::new();
        for workspace in &self.workspaces {
            for page in &workspace.pages {
                for pane in &page.panes {
                    cursors
                        .entry(pane.pty_id.clone())
                        .and_modify(|cur: &mut PtyByteCursor| {
                            *cur = cur.advance_to(pane.byte_cursor());
                        })
                        .or_insert_with(|| pane.byte_cursor());
                }
            }
        }
        cursors
    }

    /// Return live headless event-sequence cursors (cursor domain 2), strictly
    /// stripping/excluding any retired `goal:<target>` keys so recovery NEVER
    /// issues a headless resume request for retired goal work.
    pub fn live_headless_cursors(&self) -> BTreeMap<String, HeadlessEventSeq> {
        self.headless_last_sequence
            .iter()
            .filter(|(key, _)| !is_retired_goal_cursor_key(key))
            .map(|(key, &seq)| (key.clone(), HeadlessEventSeq::new(seq)))
            .collect()
    }

    /// Return read-only historical retired goal cursors (cursor domain 3) from
    /// legacy `goal:<target>` keys and `goal_daemons` records without scheduling
    /// any resume or re-execution.
    pub fn retired_goal_cursors(&self) -> Vec<RetiredGoalCursor> {
        let mut by_target: BTreeMap<String, u64> = BTreeMap::new();
        for (key, &attempts) in &self.headless_last_sequence {
            if let Some(target) = key.strip_prefix(RETIRED_GOAL_CURSOR_PREFIX) {
                by_target
                    .entry(target.to_owned())
                    .and_modify(|cur| *cur = (*cur).max(attempts))
                    .or_insert(attempts);
            }
        }
        for daemon in &self.goal_daemons {
            let attempts = u64::from(daemon.attempts_used);
            by_target
                .entry(daemon.target.clone())
                .and_modify(|cur| *cur = (*cur).max(attempts))
                .or_insert(attempts);
        }
        by_target
            .into_iter()
            .map(|(target, attempts_used)| RetiredGoalCursor {
                key: format!("{RETIRED_GOAL_CURSOR_PREFIX}{target}"),
                target,
                attempts_used,
            })
            .collect()
    }

    /// Record or advance a live headless agent event sequence cursor.
    /// Rejects retired `goal:<target>` keys fail-closed.
    pub fn record_headless_seq(
        &mut self,
        agent_id: impl Into<String>,
        seq: HeadlessEventSeq,
    ) -> Result<(), DurableError> {
        let agent_id = agent_id.into();
        validate_id(&agent_id, "headless_last_sequence key")?;
        if is_retired_goal_cursor_key(&agent_id) {
            return Err(DurableError::InvalidCheckpoint(format!(
                "refusing to record retired goal cursor `{agent_id}` as live headless stream"
            )));
        }
        self.headless_last_sequence
            .entry(agent_id)
            .and_modify(|current| *current = (*current).max(seq.as_u64()))
            .or_insert(seq.as_u64());
        self.updated_ms = self.updated_ms.max(now_ms());
        Ok(())
    }

    /// Remove any legacy `goal:<target>` entries from `headless_last_sequence`
    /// while leaving historical `goal_daemons` audit records intact.
    pub fn strip_retired_goal_cursors(&mut self) -> usize {
        let before = self.headless_last_sequence.len();
        self.headless_last_sequence
            .retain(|key, _| !is_retired_goal_cursor_key(key));
        before.saturating_sub(self.headless_last_sequence.len())
    }

    /// Preserve a historical `goal_daemons` compatibility record without
    /// inserting retired `goal:<target>` counters into `headless_last_sequence`.
    pub fn upsert_goal_daemon(&mut self, entry: GoalDaemonCheckpoint) {
        if let Some(existing) = self
            .goal_daemons
            .iter_mut()
            .find(|item| item.target == entry.target && item.session_path == entry.session_path)
        {
            *existing = entry;
        } else {
            self.goal_daemons.push(entry);
        }
        self.updated_ms = self.updated_ms.max(now_ms());
    }

    /// Project the active workspace/page into a [`SessionRecoverySnapshot`],
    /// carrying ONLY live headless agent cursors (retired `goal:*` keys excluded).
    pub fn to_recovery_snapshot(&self) -> Option<SessionRecoverySnapshot> {
        let workspace = self
            .workspaces
            .iter()
            .find(|ws| ws.workspace_id == self.active_workspace_id)?;
        let page = workspace
            .pages
            .iter()
            .find(|page| page.page_id == workspace.active_page_id)?;
        let headless_sequences = self
            .live_headless_cursors()
            .into_iter()
            .map(|(agent_id, seq)| (agent_id, seq.as_u64()))
            .collect();
        Some(SessionRecoverySnapshot {
            schema_version: SYNERGY_SCHEMA_VERSION,
            workspace_id: workspace.workspace_id.clone(),
            page_id: page.page_id.clone(),
            host_id: None,
            cwd: page.cwd.clone(),
            layout: page.layout.clone(),
            pty_ids: page.panes.iter().map(|pane| pane.pty_id.clone()).collect(),
            headless_sequences,
            scrollback_tail: BTreeMap::new(),
            updated_ms: self.updated_ms,
        })
    }

    /// Merge a validated [`SessionRecoverySnapshot`] into this checkpoint,
    /// advancing live headless sequence watermarks monotonically and ignoring
    /// any retired `goal:<target>` keys.
    pub fn apply_recovery_snapshot(
        &mut self,
        snapshot: &SessionRecoverySnapshot,
    ) -> Result<(), DurableError> {
        snapshot.validate()?;
        for (agent_id, &seq) in &snapshot.headless_sequences {
            if is_retired_goal_cursor_key(agent_id) {
                continue;
            }
            self.headless_last_sequence
                .entry(agent_id.clone())
                .and_modify(|current| *current = (*current).max(seq))
                .or_insert(seq);
        }
        let workspace = if let Some(existing) = self
            .workspaces
            .iter_mut()
            .find(|ws| ws.workspace_id == snapshot.workspace_id)
        {
            existing
        } else {
            self.workspaces.push(WorkspaceCheckpoint {
                workspace_id: snapshot.workspace_id.clone(),
                active_page_id: snapshot.page_id.clone(),
                pages: Vec::new(),
            });
            self.workspaces.last_mut().expect("just pushed workspace")
        };
        workspace.active_page_id = snapshot.page_id.clone();
        if let Some(page) = workspace
            .pages
            .iter_mut()
            .find(|page| page.page_id == snapshot.page_id)
        {
            page.cwd = snapshot.cwd.clone();
            page.layout = snapshot.layout.clone();
        } else {
            let panes = snapshot
                .pty_ids
                .iter()
                .enumerate()
                .map(|(index, pty_id)| PaneCheckpoint {
                    pane_id: format!("pane-{index}"),
                    pty_id: pty_id.clone(),
                    cwd: snapshot.cwd.clone(),
                    ring_seq: 0,
                })
                .collect();
            workspace.pages.push(PageCheckpoint {
                page_id: snapshot.page_id.clone(),
                cwd: snapshot.cwd.clone(),
                layout: snapshot.layout.clone(),
                panes,
            });
        }
        self.active_workspace_id = snapshot.workspace_id.clone();
        self.updated_ms = self.updated_ms.max(snapshot.updated_ms);
        self.validate()
    }
}

fn validate_id(value: &str, field: &str) -> Result<(), DurableError> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(DurableError::InvalidCheckpoint(format!(
            "{field} must be non-empty and free of control characters"
        )));
    }
    Ok(())
}

fn validate_no_nul(value: &str, field: &str) -> Result<(), DurableError> {
    if value.contains('\0') {
        return Err(DurableError::InvalidCheckpoint(format!(
            "{field} must not contain NUL bytes"
        )));
    }
    Ok(())
}

fn checkpoint_sha256_hex(checkpoint: &SceneCheckpoint) -> Result<String, DurableError> {
    let canonical =
        serde_json::to_vec(checkpoint).map_err(|error| DurableError::Json(error.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(&canonical)))
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let a = left.as_bytes();
    let b = right.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Ensure `dir` exists as a real owner-only `0700` directory (rejects symlinks,
/// foreign ownership, and group/other permission bits on Unix).
pub fn ensure_private_dir(dir: &Path) -> Result<(), DurableError> {
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cur = dir;
    loop {
        match fs::symlink_metadata(cur) {
            Ok(meta) => {
                if cur == dir {
                    if meta.file_type().is_symlink() {
                        return Err(DurableError::SymlinkRefused(dir.to_path_buf()));
                    }
                    if !meta.is_dir() {
                        return Err(DurableError::NotDirectory(dir.to_path_buf()));
                    }
                }
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(cur.to_path_buf());
                match cur.parent() {
                    Some(next) if !next.as_os_str().is_empty() && next != cur => cur = next,
                    _ => break,
                }
            }
            Err(error) => return Err(error.into()),
        }
    }

    for path in missing.into_iter().rev() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        let created = match builder.create(&path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error.into()),
        };
        #[cfg(unix)]
        verify_private_dir_unix(&path, created)?;
        #[cfg(not(unix))]
        let _ = created;
    }

    #[cfg(unix)]
    verify_private_dir_unix(dir, false)?;
    Ok(())
}

#[cfg(unix)]
fn verify_private_dir_unix(dir: &Path, enforce_mode: bool) -> Result<(), DurableError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() {
        return Err(DurableError::SymlinkRefused(dir.to_path_buf()));
    }
    if !meta.is_dir() {
        return Err(DurableError::NotDirectory(dir.to_path_buf()));
    }
    let expected_uid = crate::pty_shell::current_euid();
    if meta.uid() != expected_uid {
        return Err(DurableError::UnauthorizedOwner {
            path: dir.to_path_buf(),
            owner_uid: meta.uid(),
            expected_uid,
        });
    }
    if enforce_mode {
        let mut perms = meta.permissions();
        if perms.mode() & 0o777 != 0o700 {
            perms.set_mode(0o700);
            fs::set_permissions(dir, perms)?;
        }
        let refreshed = fs::symlink_metadata(dir)?;
        if refreshed.file_type().is_symlink() {
            return Err(DurableError::SymlinkRefused(dir.to_path_buf()));
        }
        if !refreshed.is_dir() {
            return Err(DurableError::NotDirectory(dir.to_path_buf()));
        }
        if refreshed.uid() != expected_uid {
            return Err(DurableError::UnauthorizedOwner {
                path: dir.to_path_buf(),
                owner_uid: refreshed.uid(),
                expected_uid,
            });
        }
        let mode = refreshed.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(DurableError::InsecurePermissions {
                path: dir.to_path_buf(),
                mode,
            });
        }
    } else {
        let mode = meta.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(DurableError::InsecurePermissions {
                path: dir.to_path_buf(),
                mode,
            });
        }
    }
    Ok(())
}

/// Atomically persist `checkpoint` to `path` with `0600` mode, `fsync`, rename,
/// and parent directory sync, wrapped in a SHA-256 integrity envelope.
pub fn save_checkpoint(path: &Path, checkpoint: &SceneCheckpoint) -> Result<(), DurableError> {
    checkpoint.validate()?;
    let sha256 = checkpoint_sha256_hex(checkpoint)?;
    let envelope = CheckpointEnvelope {
        schema_version: CHECKPOINT_SCHEMA_VERSION,
        sha256,
        checkpoint: checkpoint.clone(),
    };
    let bytes =
        serde_json::to_vec(&envelope).map_err(|error| DurableError::Json(error.to_string()))?;
    if bytes.len() > MAX_CHECKPOINT_BYTES {
        return Err(DurableError::CheckpointTooLarge {
            found: bytes.len(),
            max: MAX_CHECKPOINT_BYTES,
        });
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_private_dir(parent)?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(DurableError::SymlinkRefused(path.to_path_buf()));
        }
        if !meta.is_file() {
            return Err(DurableError::NotRegularFile(path.to_path_buf()));
        }
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| DurableError::InvalidCheckpoint("checkpoint path has no filename".into()))?;
    let nonce = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}-{nonce}",
        std::process::id(),
        now_ms()
    ));
    let write_result = (|| -> Result<(), DurableError> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path)?;
        file.write_all(&bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = file.metadata()?.permissions();
            if perms.mode() & 0o777 != 0o600 {
                perms.set_mode(0o600);
                file.set_permissions(perms)?;
            }
        }
        file.sync_all()?;
        drop(file);
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            return Err(DurableError::SymlinkRefused(path.to_path_buf()));
        }
        fs::rename(&temp_path, path)?;
        #[cfg(unix)]
        if let Ok(dir_handle) = File::open(parent) {
            let _ = dir_handle.sync_all();
        }
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

/// Load and strictly validate a `0600` checkpoint envelope from `path`.
///
/// Rejects symlinks, non-regular files, wrong owner UID, group/other mode bits,
/// oversize payloads (including concurrent file growth), unknown JSON fields,
/// schema version mismatches, and SHA-256 tampering.
pub fn load_checkpoint(path: &Path) -> Result<SceneCheckpoint, DurableError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(DurableError::SymlinkRefused(path.to_path_buf()));
    }
    if !meta.is_file() {
        return Err(DurableError::NotRegularFile(path.to_path_buf()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let expected_uid = crate::pty_shell::current_euid();
        if meta.uid() != expected_uid {
            return Err(DurableError::UnauthorizedOwner {
                path: path.to_path_buf(),
                owner_uid: meta.uid(),
                expected_uid,
            });
        }
        let mode = meta.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(DurableError::InsecurePermissions {
                path: path.to_path_buf(),
                mode,
            });
        }
    }
    if meta.len() > MAX_CHECKPOINT_BYTES as u64 {
        return Err(DurableError::CheckpointTooLarge {
            found: meta.len().min(usize::MAX as u64) as usize,
            max: MAX_CHECKPOINT_BYTES,
        });
    }
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take((MAX_CHECKPOINT_BYTES as u64) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_CHECKPOINT_BYTES {
        return Err(DurableError::CheckpointTooLarge {
            found: bytes.len(),
            max: MAX_CHECKPOINT_BYTES,
        });
    }
    let envelope: CheckpointEnvelope =
        serde_json::from_slice(&bytes).map_err(|error| DurableError::Json(error.to_string()))?;
    if envelope.schema_version != CHECKPOINT_SCHEMA_VERSION {
        return Err(DurableError::SchemaVersion {
            found: envelope.schema_version,
            expected: CHECKPOINT_SCHEMA_VERSION,
        });
    }
    let expected_sha = checkpoint_sha256_hex(&envelope.checkpoint)?;
    if !constant_time_eq(&envelope.sha256, &expected_sha) {
        return Err(DurableError::ChecksumMismatch);
    }
    envelope.checkpoint.validate()?;
    Ok(envelope.checkpoint)
}

/// Public pane summary returned by UDS `list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurablePaneInfo {
    pub pane_id: String,
    pub pty_id: String,
    pub cwd: String,
    pub rows: u16,
    pub cols: u16,
    pub alive: bool,
    pub seq: u64,
    pub base_seq: u64,
    pub dropped_bytes: u64,
    pub attached_clients: usize,
}

/// Client request envelope over the owner-only local UDS control socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum DurableRequest {
    Attach {
        pane_id: String,
        #[serde(default)]
        since_seq: Option<u64>,
    },
    Write {
        pane_id: String,
        data_b64: String,
    },
    Resize {
        pane_id: String,
        rows: u16,
        cols: u16,
    },
    Detach {
        pane_id: String,
        client_id: String,
    },
    List,
    Checkpoint,
}

/// Server response envelope over the owner-only local UDS control socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum DurableResponse {
    Attached {
        pane_id: String,
        client_id: String,
        pty_id: String,
        seq: u64,
        base_seq: u64,
        dropped_bytes: u64,
        truncated: bool,
        data_b64: String,
    },
    Ok {
        op: String,
        #[serde(default)]
        written: Option<usize>,
    },
    PaneList {
        panes: Vec<DurablePaneInfo>,
    },
    CheckpointSaved {
        path: String,
        updated_ms: u64,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Control hook bridging `DurableRegistry` to live PTY write/resize handlers
/// without coupling `src/synergy/` to concrete terminal or transport leaves.
pub trait DurablePaneControl: Send {
    fn write_pane(&mut self, pane_id: &str, bytes: &[u8]) -> Result<(), String>;
    fn resize_pane(&mut self, pane_id: &str, rows: u16, cols: u16) -> Result<(), String>;
}

/// Default no-op controller useful for tests or ring/checkpoint-only hosts.
#[derive(Debug, Default)]
pub struct NoopPaneControl;

impl DurablePaneControl for NoopPaneControl {
    fn write_pane(&mut self, _pane_id: &str, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }

    fn resize_pane(&mut self, _pane_id: &str, _rows: u16, _cols: u16) -> Result<(), String> {
        Ok(())
    }
}

struct ManagedPane {
    pane_id: String,
    pty_id: String,
    cwd: String,
    rows: u16,
    cols: u16,
    alive: bool,
    ring: OutputRing,
    attached_clients: BTreeSet<String>,
}

/// Shared state for panes, replay rings, client attachments, and checkpoints.
pub struct DurableRegistry {
    panes: BTreeMap<String, ManagedPane>,
    checkpoint: Option<SceneCheckpoint>,
    checkpoint_path: Option<PathBuf>,
    next_client_seq: u64,
}

impl Default for DurableRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DurableRegistry {
    pub fn new() -> Self {
        Self {
            panes: BTreeMap::new(),
            checkpoint: None,
            checkpoint_path: None,
            next_client_seq: 1,
        }
    }

    pub fn set_checkpoint_store(&mut self, path: PathBuf, checkpoint: SceneCheckpoint) {
        self.checkpoint_path = Some(path);
        self.checkpoint = Some(checkpoint);
    }

    pub fn checkpoint(&self) -> Option<&SceneCheckpoint> {
        self.checkpoint.as_ref()
    }

    pub fn register_pane(
        &mut self,
        pane_id: impl Into<String>,
        pty_id: impl Into<String>,
        cwd: impl Into<String>,
        rows: u16,
        cols: u16,
    ) {
        let pane_id = pane_id.into();
        self.panes.insert(
            pane_id.clone(),
            ManagedPane {
                pane_id,
                pty_id: pty_id.into(),
                cwd: cwd.into(),
                rows,
                cols,
                alive: true,
                ring: OutputRing::default(),
                attached_clients: BTreeSet::new(),
            },
        );
    }

    pub fn push_output(&mut self, pane_id: &str, bytes: &[u8]) -> Option<u64> {
        self.panes
            .get_mut(pane_id)
            .map(|pane| pane.ring.push(bytes))
    }

    pub fn set_pane_alive(&mut self, pane_id: &str, alive: bool) {
        if let Some(pane) = self.panes.get_mut(pane_id) {
            pane.alive = alive;
        }
    }

    /// Execute one validated control request against the registry and hooks.
    pub fn handle_request(
        &mut self,
        request: DurableRequest,
        control: &mut dyn DurablePaneControl,
    ) -> DurableResponse {
        match request {
            DurableRequest::Attach { pane_id, since_seq } => {
                let Some(pane) = self.panes.get_mut(&pane_id) else {
                    return err_response("not_found", format!("unknown pane `{pane_id}`"));
                };
                let client_id = format!("client-{}", self.next_client_seq);
                self.next_client_seq = self.next_client_seq.saturating_add(1);
                pane.attached_clients.insert(client_id.clone());
                let snap = match since_seq {
                    Some(seq) => pane.ring.read_since(seq),
                    None => pane.ring.snapshot(),
                };
                DurableResponse::Attached {
                    pane_id: pane.pane_id.clone(),
                    client_id,
                    pty_id: pane.pty_id.clone(),
                    seq: snap.seq,
                    base_seq: snap.base_seq,
                    dropped_bytes: snap.dropped_bytes,
                    truncated: snap.truncated,
                    data_b64: BASE64_STANDARD.encode(&snap.bytes),
                }
            }
            DurableRequest::Write { pane_id, data_b64 } => {
                let Some(pane) = self.panes.get(&pane_id) else {
                    return err_response("not_found", format!("unknown pane `{pane_id}`"));
                };
                if !pane.alive {
                    return err_response("exited", format!("pane `{pane_id}` has exited"));
                }
                let decoded = match BASE64_STANDARD.decode(data_b64.as_bytes()) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        return err_response("invalid_input", format!("bad base64: {error}"));
                    }
                };
                if decoded.len() > MAX_UDS_WRITE_BYTES {
                    return err_response(
                        "too_large",
                        format!("write exceeds {MAX_UDS_WRITE_BYTES} bytes"),
                    );
                }
                if let Err(error) = control.write_pane(&pane_id, &decoded) {
                    return err_response("write_failed", error);
                }
                DurableResponse::Ok {
                    op: "write".into(),
                    written: Some(decoded.len()),
                }
            }
            DurableRequest::Resize {
                pane_id,
                rows,
                cols,
            } => {
                if rows == 0 || cols == 0 {
                    return err_response("invalid_input", "rows and cols must be > 0");
                }
                let Some(pane) = self.panes.get_mut(&pane_id) else {
                    return err_response("not_found", format!("unknown pane `{pane_id}`"));
                };
                if let Err(error) = control.resize_pane(&pane_id, rows, cols) {
                    return err_response("resize_failed", error);
                }
                pane.rows = rows;
                pane.cols = cols;
                DurableResponse::Ok {
                    op: "resize".into(),
                    written: None,
                }
            }
            DurableRequest::Detach { pane_id, client_id } => {
                let Some(pane) = self.panes.get_mut(&pane_id) else {
                    return err_response("not_found", format!("unknown pane `{pane_id}`"));
                };
                pane.attached_clients.remove(&client_id);
                DurableResponse::Ok {
                    op: "detach".into(),
                    written: None,
                }
            }
            DurableRequest::List => {
                let panes = self
                    .panes
                    .values()
                    .map(|pane| DurablePaneInfo {
                        pane_id: pane.pane_id.clone(),
                        pty_id: pane.pty_id.clone(),
                        cwd: pane.cwd.clone(),
                        rows: pane.rows,
                        cols: pane.cols,
                        alive: pane.alive,
                        seq: pane.ring.seq(),
                        base_seq: pane.ring.base_seq(),
                        dropped_bytes: pane.ring.dropped_bytes(),
                        attached_clients: pane.attached_clients.len(),
                    })
                    .collect();
                DurableResponse::PaneList { panes }
            }
            DurableRequest::Checkpoint => {
                let (Some(path), Some(checkpoint)) =
                    (self.checkpoint_path.clone(), self.checkpoint.as_mut())
                else {
                    return err_response("unconfigured", "checkpoint store is not configured");
                };
                // Sync active pane ring cursors into the checkpoint before saving.
                for ws in &mut checkpoint.workspaces {
                    for page in &mut ws.pages {
                        for pane in &mut page.panes {
                            if let Some(live) = self.panes.get(&pane.pane_id) {
                                pane.ring_seq = live.ring.seq();
                                pane.pty_id = live.pty_id.clone();
                                pane.cwd = live.cwd.clone();
                            }
                        }
                    }
                }
                checkpoint.updated_ms = now_ms();
                if let Err(error) = save_checkpoint(&path, checkpoint) {
                    return err_response("checkpoint_failed", error.to_string());
                }
                DurableResponse::CheckpointSaved {
                    path: path.display().to_string(),
                    updated_ms: checkpoint.updated_ms,
                }
            }
        }
    }
}

fn err_response(code: &str, message: impl Into<String>) -> DurableResponse {
    DurableResponse::Error {
        code: code.to_owned(),
        message: message.into(),
    }
}

#[cfg(unix)]
pub use uds::{DurableUdsClient, DurableUdsHandle, DurableUdsServer};

#[cfg(unix)]
mod uds {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        os::{
            fd::AsRawFd,
            unix::{
                fs::{FileTypeExt, MetadataExt, PermissionsExt},
                net::{UnixListener, UnixStream},
            },
        },
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(5);
    const ACCEPT_POLL: Duration = Duration::from_millis(10);

    fn read_bounded_line(stream: &UnixStream, max_bytes: usize) -> Result<Vec<u8>, DurableError> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut buf = Vec::new();
        let read = (&mut reader)
            .take((max_bytes as u64) + 1)
            .read_until(b'\n', &mut buf)?;
        if read == 0 {
            return Err(DurableError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "UDS peer closed connection",
            )));
        }
        if buf.len() > max_bytes {
            return Err(DurableError::MessageTooLarge {
                found: buf.len(),
                max: max_bytes,
            });
        }
        if buf.ends_with(b"\n") {
            buf.pop();
        }
        Ok(buf)
    }

    fn write_bounded_line(stream: &mut UnixStream, bytes: &[u8]) -> Result<(), DurableError> {
        if bytes.len() + 1 > MAX_UDS_MESSAGE_BYTES {
            return Err(DurableError::MessageTooLarge {
                found: bytes.len() + 1,
                max: MAX_UDS_MESSAGE_BYTES,
            });
        }
        stream.write_all(bytes)?;
        stream.write_all(b"\n")?;
        stream.flush()?;
        Ok(())
    }

    fn verify_socket_file(path: &Path) -> Result<(), DurableError> {
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(DurableError::SymlinkRefused(path.to_path_buf()));
        }
        if !meta.file_type().is_socket() {
            return Err(DurableError::NotSocket(path.to_path_buf()));
        }
        let expected_uid = crate::pty_shell::current_euid();
        if meta.uid() != expected_uid {
            return Err(DurableError::UnauthorizedOwner {
                path: path.to_path_buf(),
                owner_uid: meta.uid(),
                expected_uid,
            });
        }
        let mode = meta.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(DurableError::InsecurePermissions {
                path: path.to_path_buf(),
                mode,
            });
        }
        Ok(())
    }

    fn verify_peer_uid(stream: &UnixStream) -> Result<(), DurableError> {
        let expected_uid = crate::pty_shell::current_euid();
        let peer_uid = crate::pty_shell::peer_uid(stream.as_raw_fd())?;
        if peer_uid != expected_uid {
            return Err(DurableError::UnauthorizedPeer {
                peer_uid,
                expected_uid,
            });
        }
        Ok(())
    }

    /// Owner-only `0600` Unix domain socket listener hosted inside a `0700` dir.
    pub struct DurableUdsServer {
        listener: UnixListener,
        socket_path: PathBuf,
        registry: Arc<Mutex<DurableRegistry>>,
    }

    impl DurableUdsServer {
        /// Bind a `0600` listener at `socket_path` inside a strict `0700` directory.
        pub fn bind(
            socket_path: &Path,
            registry: Arc<Mutex<DurableRegistry>>,
        ) -> Result<Self, DurableError> {
            let parent = socket_path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .ok_or_else(|| {
                    DurableError::InvalidCheckpoint("socket path has no parent dir".into())
                })?;
            ensure_private_dir(parent)?;
            if let Ok(meta) = fs::symlink_metadata(socket_path) {
                if meta.file_type().is_symlink() {
                    return Err(DurableError::SymlinkRefused(socket_path.to_path_buf()));
                }
                if !meta.file_type().is_socket() {
                    return Err(DurableError::NotSocket(socket_path.to_path_buf()));
                }
                let expected_uid = crate::pty_shell::current_euid();
                if meta.uid() != expected_uid {
                    return Err(DurableError::UnauthorizedOwner {
                        path: socket_path.to_path_buf(),
                        owner_uid: meta.uid(),
                        expected_uid,
                    });
                }
                if UnixStream::connect(socket_path).is_ok() {
                    return Err(DurableError::SocketInUse(socket_path.to_path_buf()));
                }
                fs::remove_file(socket_path)?;
            }
            let listener = UnixListener::bind(socket_path)?;
            let mut perms = fs::symlink_metadata(socket_path)?.permissions();
            perms.set_mode(0o600);
            fs::set_permissions(socket_path, perms)?;
            verify_socket_file(socket_path)?;
            listener.set_nonblocking(true)?;
            Ok(Self {
                listener,
                socket_path: socket_path.to_path_buf(),
                registry,
            })
        }

        pub fn socket_path(&self) -> &Path {
            &self.socket_path
        }

        /// Wait up to `timeout` for a single peer connection, verify peer UID,
        /// process one framed request, and write the response.
        pub fn serve_one(
            &self,
            control: &mut dyn DurablePaneControl,
            timeout: Duration,
        ) -> Result<bool, DurableError> {
            let deadline = Instant::now() + timeout;
            let (mut stream, _) = loop {
                match self.listener.accept() {
                    Ok(pair) => break pair,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Ok(false);
                        }
                        thread::sleep(ACCEPT_POLL);
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            stream.set_nonblocking(false)?;
            stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT))?;
            stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT))?;
            verify_peer_uid(&stream)?;
            let raw = read_bounded_line(&stream, MAX_UDS_MESSAGE_BYTES)?;
            let request: DurableRequest = match serde_json::from_slice(&raw) {
                Ok(req) => req,
                Err(error) => {
                    let resp = err_response("invalid_json", error.to_string());
                    let payload = serde_json::to_vec(&resp)
                        .map_err(|err| DurableError::Json(err.to_string()))?;
                    write_bounded_line(&mut stream, &payload)?;
                    return Ok(true);
                }
            };
            let response = {
                let Ok(mut reg) = self.registry.lock() else {
                    let resp = err_response("internal", "registry lock unavailable");
                    let payload = serde_json::to_vec(&resp)
                        .map_err(|err| DurableError::Json(err.to_string()))?;
                    write_bounded_line(&mut stream, &payload)?;
                    return Ok(true);
                };
                reg.handle_request(request, control)
            };
            let payload = serde_json::to_vec(&response)
                .map_err(|error| DurableError::Json(error.to_string()))?;
            write_bounded_line(&mut stream, &payload)?;
            Ok(true)
        }

        /// Spawn a background accept loop stopped cleanly when the handle drops.
        pub fn spawn(self, mut control: Box<dyn DurablePaneControl>) -> DurableUdsHandle {
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = Arc::clone(&stop);
            let socket_path = self.socket_path.clone();
            let thread = thread::spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    let _ = self.serve_one(control.as_mut(), ACCEPT_POLL);
                }
            });
            DurableUdsHandle {
                socket_path,
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for DurableUdsServer {
        fn drop(&mut self) {
            if let Ok(meta) = fs::symlink_metadata(&self.socket_path)
                && meta.file_type().is_socket()
                && meta.uid() == crate::pty_shell::current_euid()
            {
                let _ = fs::remove_file(&self.socket_path);
            }
        }
    }

    /// Background handle owning a spawned [`DurableUdsServer`] thread.
    pub struct DurableUdsHandle {
        socket_path: PathBuf,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl DurableUdsHandle {
        pub fn socket_path(&self) -> &Path {
            &self.socket_path
        }

        pub fn shutdown(mut self) {
            self.stop_and_join();
        }

        fn stop_and_join(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for DurableUdsHandle {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }

    /// Owner-verifying client for [`DurableUdsServer`].
    pub struct DurableUdsClient;

    impl DurableUdsClient {
        pub fn send_request(
            socket_path: &Path,
            request: &DurableRequest,
        ) -> Result<DurableResponse, DurableError> {
            verify_socket_file(socket_path)?;
            let mut stream = UnixStream::connect(socket_path)?;
            stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT))?;
            stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT))?;
            verify_peer_uid(&stream)?;
            let payload = serde_json::to_vec(request)
                .map_err(|error| DurableError::Json(error.to_string()))?;
            write_bounded_line(&mut stream, &payload)?;
            let raw = read_bounded_line(&stream, MAX_UDS_MESSAGE_BYTES)?;
            serde_json::from_slice(&raw).map_err(|error| DurableError::Json(error.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synergy::bento::{BentoLayoutSpec, PresetKind};

    fn sample_checkpoint() -> SceneCheckpoint {
        let mut cp = SceneCheckpoint::new(
            "ws-alpha",
            vec![WorkspaceCheckpoint {
                workspace_id: "ws-alpha".into(),
                active_page_id: "page-main".into(),
                pages: vec![PageCheckpoint {
                    page_id: "page-main".into(),
                    cwd: "/tmp/project".into(),
                    layout: BentoLayoutSpec::preset_default(PresetKind::Goal),
                    panes: vec![PaneCheckpoint {
                        pane_id: "pane-0".into(),
                        pty_id: "pty-abc".into(),
                        cwd: "/tmp/project".into(),
                        ring_seq: 42,
                    }],
                }],
            }],
            1_700_000_000_000,
        );
        cp.headless_last_sequence.insert("agent-1".into(), 19);
        cp
    }

    #[test]
    fn output_ring_enforces_fifo_cap_and_reports_truncation() {
        let mut ring = OutputRing::new(8);
        assert_eq!(ring.push(b"12345"), 5);
        assert_eq!(ring.snapshot().bytes, b"12345");
        assert_eq!(ring.push(b"67890"), 10);
        let snap = ring.snapshot();
        assert_eq!(snap.bytes, b"34567890");
        assert_eq!(snap.seq, 10);
        assert_eq!(snap.base_seq, 2);
        assert_eq!(snap.dropped_bytes, 2);
        assert!(snap.truncated);

        // Incremental catch-up inside window stays exact and non-truncated.
        let delta = ring.read_since(6);
        assert_eq!(delta.bytes, b"7890");
        assert!(!delta.truncated);

        // Cursor before base_seq reports truncation and replays retained tail.
        let stale = ring.read_since(0);
        assert_eq!(stale.bytes, b"34567890");
        assert!(stale.truncated);

        // Single push larger than ring retains only the final `capacity` bytes.
        assert_eq!(ring.push(b"ABCDEFGHIJKLM"), 23);
        let after_big = ring.snapshot();
        assert_eq!(after_big.bytes, b"FGHIJKLM");
        assert_eq!(after_big.base_seq, 15);
        assert_eq!(after_big.dropped_bytes, 2 + 8 + 5);
    }

    #[test]
    fn output_ring_clamps_to_512_kib_max() {
        let ring = OutputRing::new(DEFAULT_RING_BYTES * 4);
        assert_eq!(ring.capacity(), DEFAULT_RING_BYTES);
    }

    #[test]
    fn checkpoint_atomic_round_trip_and_tamper_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("scene.json");
        let cp = sample_checkpoint();
        save_checkpoint(&path, &cp).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = fs::symlink_metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        let loaded = load_checkpoint(&path).unwrap();
        assert_eq!(loaded, cp);

        // Tamper a single value inside the JSON payload -> checksum mismatch.
        let raw = fs::read_to_string(&path).unwrap();
        let tampered = raw.replace("/tmp/project", "/tmp/evil");
        assert_ne!(raw, tampered);
        fs::write(&path, tampered).unwrap();
        assert!(matches!(
            load_checkpoint(&path),
            Err(DurableError::ChecksumMismatch)
        ));

        // Unknown field -> rejected fail-closed.
        let injected = raw.replace("\"checkpoint\":{", "\"extra\":1,\"checkpoint\":{");
        fs::write(&path, injected).unwrap();
        assert!(matches!(load_checkpoint(&path), Err(DurableError::Json(_))));

        // Loose permissions -> rejected on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            save_checkpoint(&path, &cp).unwrap();
            let mut perms = fs::symlink_metadata(&path).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&path, perms).unwrap();
            assert!(matches!(
                load_checkpoint(&path),
                Err(DurableError::InsecurePermissions { .. })
            ));
        }

        // Oversize file -> rejected before full read.
        let big = dir.path().join("oversize.json");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&big).unwrap();
        file.set_len((MAX_CHECKPOINT_BYTES as u64) + 1).unwrap();
        drop(file);
        assert!(matches!(
            load_checkpoint(&big),
            Err(DurableError::CheckpointTooLarge { .. })
        ));

        // Symlink destination -> rejected on both load and save.
        #[cfg(unix)]
        {
            let link = dir.path().join("state").join("link.json");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(matches!(
                load_checkpoint(&link),
                Err(DurableError::SymlinkRefused(_))
            ));
            assert!(matches!(
                save_checkpoint(&link, &cp),
                Err(DurableError::SymlinkRefused(_))
            ));
        }
    }

    #[test]
    fn recovery_snapshot_merge_keeps_monotonic_watermarks() {
        let mut cp = sample_checkpoint();
        let mut snap = cp.to_recovery_snapshot().unwrap();
        snap.headless_sequences.insert("agent-1".into(), 5);
        snap.headless_sequences.insert("agent-2".into(), 7);
        snap.updated_ms += 100;
        cp.apply_recovery_snapshot(&snap).unwrap();
        assert_eq!(cp.headless_last_sequence.get("agent-1"), Some(&19));
        assert_eq!(cp.headless_last_sequence.get("agent-2"), Some(&7));
    }

    #[test]
    fn durable_cursor_domains_separate_pty_headless_and_strip_retired_goals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("historical.json");

        // Build a historical checkpoint carrying all three cursor domains:
        // 1. PTY byte cursor (`pty-abc` at byte 42)
        // 2. Live headless agent cursor (`agent-1` at event seq 19)
        // 3. Historical retired `goal:<target>` watermark + `goal_daemons` entry
        let mut cp = sample_checkpoint();
        cp.headless_last_sequence
            .insert("goal:legacy-fix".into(), 5);
        cp.upsert_goal_daemon(GoalDaemonCheckpoint {
            target: "legacy-fix".into(),
            goal_id: "g-1".into(),
            session_path: "/tmp/legacy.jsonl".into(),
            status: "completed".into(),
            pid: None,
            pid_alive: false,
            attempts_used: 5,
            receipt_count: 2,
            latest_receipt_status: Some("green".into()),
            updated_at_ms: 1_700_000_000_001,
        });
        cp.upsert_goal_daemon(GoalDaemonCheckpoint {
            target: "daemon-only".into(),
            goal_id: "g-2".into(),
            session_path: "/tmp/daemon.jsonl".into(),
            status: "stopped".into(),
            pid: None,
            pid_alive: false,
            attempts_used: 3,
            receipt_count: 1,
            latest_receipt_status: None,
            updated_at_ms: 1_700_000_000_002,
        });

        // Historical checkpoint still saves, loads, and passes SHA-256 verification.
        save_checkpoint(&path, &cp).unwrap();
        let loaded = load_checkpoint(&path).unwrap();
        assert_eq!(loaded, cp);
        assert_eq!(loaded.goal_daemons.len(), 2);

        // Domain 1: PTY byte cursors remain cleanly typed as PtyByteCursor.
        let pty_cursors = loaded.pty_byte_cursors();
        assert_eq!(pty_cursors.get("pty-abc"), Some(&PtyByteCursor::new(42)));

        // Domain 2: live_headless_cursors() strictly excludes retired `goal:*` keys.
        let live = loaded.live_headless_cursors();
        assert_eq!(live.len(), 1);
        assert_eq!(live.get("agent-1"), Some(&HeadlessEventSeq::new(19)));
        assert!(!live.contains_key("goal:legacy-fix"));
        assert!(!live.contains_key("goal:daemon-only"));

        // Domain 3: retired_goal_cursors() retains read-only audit records.
        let retired = loaded.retired_goal_cursors();
        assert_eq!(
            retired,
            vec![
                RetiredGoalCursor {
                    key: "goal:daemon-only".into(),
                    target: "daemon-only".into(),
                    attempts_used: 3,
                },
                RetiredGoalCursor {
                    key: "goal:legacy-fix".into(),
                    target: "legacy-fix".into(),
                    attempts_used: 5,
                },
            ]
        );

        // Recovery snapshot NEVER emits a headless resume for retired `goal:*` keys.
        let rec = loaded.to_recovery_snapshot().unwrap();
        assert_eq!(rec.headless_sequences.len(), 1);
        assert_eq!(rec.headless_sequences.get("agent-1"), Some(&19));
        assert!(
            rec.headless_sequences
                .keys()
                .all(|k| !is_retired_goal_cursor_key(k))
        );

        // Recording a retired `goal:*` key into live headless cursors fails closed.
        let mut clean = loaded;
        assert!(matches!(
            clean.record_headless_seq("goal:nope", HeadlessEventSeq::new(1)),
            Err(DurableError::InvalidCheckpoint(_))
        ));
        clean
            .record_headless_seq("agent-1", HeadlessEventSeq::new(25))
            .unwrap();
        assert_eq!(
            clean.live_headless_cursors().get("agent-1"),
            Some(&HeadlessEventSeq::new(25))
        );

        // Explicit stripping drops legacy `goal:*` from headless_last_sequence
        // while keeping `goal_daemons` decode-compatible.
        assert_eq!(clean.strip_retired_goal_cursors(), 1);
        assert!(!clean.headless_last_sequence.contains_key("goal:legacy-fix"));
        assert_eq!(clean.goal_daemons.len(), 2);

        // Applying a snapshot that somehow carries a `goal:*` key skips it.
        let mut contaminated = rec;
        contaminated
            .headless_sequences
            .insert("goal:injected".into(), 99);
        clean.apply_recovery_snapshot(&contaminated).unwrap();
        assert!(!clean.headless_last_sequence.contains_key("goal:injected"));
    }

    #[cfg(unix)]
    #[test]
    fn uds_server_enforces_0700_0600_and_supports_attach_write_resize_checkpoint_detach() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct RecordedCalls {
            writes: Vec<(String, Vec<u8>)>,
            resizes: Vec<(String, u16, u16)>,
        }

        struct RecordingControl(Arc<Mutex<RecordedCalls>>);

        impl DurablePaneControl for RecordingControl {
            fn write_pane(&mut self, pane_id: &str, bytes: &[u8]) -> Result<(), String> {
                self.0
                    .lock()
                    .unwrap()
                    .writes
                    .push((pane_id.to_owned(), bytes.to_vec()));
                Ok(())
            }
            fn resize_pane(&mut self, pane_id: &str, rows: u16, cols: u16) -> Result<(), String> {
                self.0
                    .lock()
                    .unwrap()
                    .resizes
                    .push((pane_id.to_owned(), rows, cols));
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let sock_dir = dir.path().join("run");
        let sock_path = sock_dir.join("durable.sock");
        let cp_path = dir.path().join("state").join("scene.json");

        let mut reg = DurableRegistry::new();
        reg.register_pane("pane-0", "pty-abc", "/tmp/project", 24, 80);
        reg.push_output("pane-0", b"hello durable");
        reg.set_checkpoint_store(cp_path.clone(), sample_checkpoint());
        let reg = Arc::new(Mutex::new(reg));

        let server = DurableUdsServer::bind(&sock_path, Arc::clone(&reg)).unwrap();
        assert_eq!(
            fs::symlink_metadata(&sock_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(&sock_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let recorded = Arc::new(Mutex::new(RecordedCalls::default()));
        let handle = server.spawn(Box::new(RecordingControl(Arc::clone(&recorded))));

        let listed = DurableUdsClient::send_request(&sock_path, &DurableRequest::List).unwrap();
        match listed {
            DurableResponse::PaneList { panes } => {
                assert_eq!(panes.len(), 1);
                assert_eq!(panes[0].seq, 13);
            }
            other => panic!("unexpected list response: {other:?}"),
        }

        let attached = DurableUdsClient::send_request(
            &sock_path,
            &DurableRequest::Attach {
                pane_id: "pane-0".into(),
                since_seq: None,
            },
        )
        .unwrap();
        let client_id = match attached {
            DurableResponse::Attached {
                client_id,
                seq,
                data_b64,
                ..
            } => {
                assert_eq!(seq, 13);
                assert_eq!(BASE64_STANDARD.decode(data_b64).unwrap(), b"hello durable");
                client_id
            }
            other => panic!("unexpected attach response: {other:?}"),
        };

        let written = DurableUdsClient::send_request(
            &sock_path,
            &DurableRequest::Write {
                pane_id: "pane-0".into(),
                data_b64: BASE64_STANDARD.encode(b"ls\r"),
            },
        )
        .unwrap();
        assert!(matches!(
            written,
            DurableResponse::Ok {
                written: Some(3),
                ..
            }
        ));

        let resized = DurableUdsClient::send_request(
            &sock_path,
            &DurableRequest::Resize {
                pane_id: "pane-0".into(),
                rows: 40,
                cols: 120,
            },
        )
        .unwrap();
        assert!(matches!(resized, DurableResponse::Ok { .. }));

        let saved =
            DurableUdsClient::send_request(&sock_path, &DurableRequest::Checkpoint).unwrap();
        assert!(matches!(saved, DurableResponse::CheckpointSaved { .. }));
        let reloaded = load_checkpoint(&cp_path).unwrap();
        assert_eq!(reloaded.workspaces[0].pages[0].panes[0].ring_seq, 13);

        let detached = DurableUdsClient::send_request(
            &sock_path,
            &DurableRequest::Detach {
                pane_id: "pane-0".into(),
                client_id,
            },
        )
        .unwrap();
        assert!(matches!(detached, DurableResponse::Ok { .. }));

        handle.shutdown();
        assert!(!sock_path.exists());
        {
            let calls = recorded.lock().unwrap();
            assert_eq!(calls.writes, vec![("pane-0".to_owned(), b"ls\r".to_vec())]);
            assert_eq!(calls.resizes, vec![("pane-0".to_owned(), 40, 120)]);
        }

        // Loose parent dir perms must be refused fail-closed.
        let loose_dir = dir.path().join("loose");
        fs::create_dir(&loose_dir).unwrap();
        let mut perms = fs::symlink_metadata(&loose_dir).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&loose_dir, perms).unwrap();
        let result = DurableUdsServer::bind(&loose_dir.join("s.sock"), Arc::clone(&reg));
        assert!(matches!(
            result,
            Err(DurableError::InsecurePermissions { .. })
        ));

        let cp_result = save_checkpoint(&loose_dir.join("cp.json"), &sample_checkpoint());
        assert!(matches!(
            cp_result,
            Err(DurableError::InsecurePermissions { .. })
        ));
    }
}
