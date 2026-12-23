//! DAG coordination for execution skills (ZS1-199).
//!
//! A worker owns exactly one DAG node and communicates with its parent,
//! grandparent, direct siblings and direct children through a shared,
//! file-locked JSON store. A node may only be closed when it is green and
//! every descendant is green; otherwise the worker stays alive and spawns
//! workers for the new work.
//!
//! The store is bounded: nodes, messages, per-node mailboxes, spawn depth and
//! fan-out are capped, and bodies are limited in bytes. Writers serialize on a
//! sidecar lock file and replace the store atomically (temp file + fsync +
//! rename + directory fsync), so a reader always sees a complete snapshot and a
//! crash mid-write leaves the previous store intact.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Environment that identifies the node a headless worker owns.
pub const DAG_NODE_ENV: &str = "ZENPI_DAG_NODE";
/// Environment that points at the shared store (default: `<cwd>/.zenpi/dag.json`).
pub const DAG_STORE_ENV: &str = "ZENPI_DAG_STORE";
/// Override for the worker binary spawned by `dag_spawn` (tests, hosts).
pub const DAG_WORKER_ENV: &str = "ZENPI_DAG_WORKER";
/// Explicitly advertise the `dag_*` tools in a process that is not a
/// DAG-spawned worker (`1`/`true`). Workers are detected by [`DAG_NODE_ENV`].
pub const DAG_TOOLS_ENV: &str = "ZENPI_DAG_TOOLS";
/// Explicit parent-to-child approval policy token (`inherit` | `require_approval`
/// | `authorized_auto`). Unset or unrecognized values fail closed to `inherit`
/// (never escalating child workers to `--auto`).
pub const DAG_CHILD_APPROVAL_ENV: &str = "ZENPI_DAG_CHILD_APPROVAL";
/// Set to `1` in spawned DAG child workers so embedded host delivery tools are
/// hard-stripped and refused regardless of arguments, prompts, or registry state.
pub const HOST_DELIVERY_DISABLED_ENV: &str = "ZENPI_HOST_DELIVERY_DISABLED";

/// Process-wide policy controlling how `dag_spawn` locates its headless worker
/// executable. Standalone `zenpi` defaults to `CurrentExe`; embedded hosts such
/// as `rust-cua.exe` call [`set_embedded_spawn_policy`] so `dag_spawn` never
/// accidentally launches the host GUI/daemon binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DagSpawnPolicy {
    /// Refuse `dag_spawn` unless an explicit `ZENPI_DAG_WORKER` override is set.
    Disabled,
    /// Always spawn this explicit headless worker binary.
    WorkerBinary(PathBuf),
    /// Default standalone CLI behavior: `ZENPI_DAG_WORKER` or `current_exe()`.
    CurrentExe,
}

static EMBEDDED_SPAWN_POLICY: Mutex<Option<DagSpawnPolicy>> = Mutex::new(None);

/// Configure the process-wide `dag_spawn` worker binary policy.
pub fn set_embedded_spawn_policy(policy: DagSpawnPolicy) {
    if let Ok(mut guard) = EMBEDDED_SPAWN_POLICY.lock() {
        *guard = Some(policy);
    }
}

/// Read the current `dag_spawn` worker binary policy.
pub fn embedded_spawn_policy() -> DagSpawnPolicy {
    EMBEDDED_SPAWN_POLICY
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or(DagSpawnPolicy::CurrentExe)
}

/// True when this process is a DAG child worker or has host delivery explicitly
/// disabled by environment. In either case `HostDelivery` and user-message tools
/// are stripped and denied at every boundary.
pub fn host_delivery_disabled() -> bool {
    current_node().is_some()
        || std::env::var(HOST_DELIVERY_DISABLED_ENV)
            .ok()
            .is_some_and(|v| {
                let trimmed = v.trim();
                !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
            })
}

fn is_host_control_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("RUST_CUA_")
        || upper.starts_with("CUA_")
        || upper.starts_with("KIKI_")
        || upper.starts_with("SKYDIVE_")
        || upper.starts_with("DELIVERY_")
        || upper == "ZENPI_HOST_DELIVERY_TOKEN"
}

/// Approval policy applied when spawning a headless DAG child worker.
///
/// Defaults to [`ChildApprovalPolicy::Inherit`], which never escalates a child
/// worker to `--auto`. `--auto` is emitted ONLY when explicitly authorized by
/// the parent via [`ChildApprovalPolicy::AuthorizedAuto`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildApprovalPolicy {
    /// Inherit safe non-escalating headless defaults (no `--auto`).
    #[default]
    Inherit,
    /// Require explicit host approval on side-effecting tool calls (no `--auto`).
    RequireApproval,
    /// Parent policy explicitly authorizes passing `--auto` to child workers.
    AuthorizedAuto,
}

impl ChildApprovalPolicy {
    /// Returns `true` iff `--auto` is explicitly authorized for child workers.
    pub const fn allows_auto(self) -> bool {
        matches!(self, Self::AuthorizedAuto)
    }

    /// Canonical wire/env token for this policy.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::RequireApproval => "require_approval",
            Self::AuthorizedAuto => "authorized_auto",
        }
    }

    /// Parse a policy token fail-closed: only `"authorized_auto"` opts into
    /// `--auto`; unknown/empty values fall back to safe [`Self::Inherit`].
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "authorized_auto" => Self::AuthorizedAuto,
            "require_approval" => Self::RequireApproval,
            _ => Self::Inherit,
        }
    }

    /// Read the explicit child approval policy from [`DAG_CHILD_APPROVAL_ENV`],
    /// defaulting fail-closed to [`Self::Inherit`].
    pub fn from_env() -> Self {
        std::env::var(DAG_CHILD_APPROVAL_ENV)
            .ok()
            .as_deref()
            .map(Self::parse)
            .unwrap_or_default()
    }
}

pub const MAX_DAG_NODES: usize = 8_192;
pub const MAX_DAG_MESSAGES: usize = 16_384;
pub const MAX_DAG_BODY_BYTES: usize = 4_096;
pub const MAX_DAG_STATUS_BYTES: usize = 64;
/// Unacked messages one node may hold before `send` to it fails.
pub const MAX_DAG_INBOX_MESSAGES: usize = 512;
/// Maximum parent-chain length of a spawned node (root = 0).
pub const MAX_DAG_SPAWN_DEPTH: usize = 3;
/// Maximum direct children per node. There is no per-node lease concept, so
/// fan-out is a fixed constant.
pub const MAX_DAG_FANOUT: usize = 8;
/// Default interactive UI-thread cap (4 MiB) when polling `.zenpi/dag.json`.
pub const MAX_DAG_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024;

/// Whether this process should advertise the `dag_*` tools: it is a
/// DAG-spawned worker (`ZENPI_DAG_NODE` set) or `ZENPI_DAG_TOOLS` is truthy.
pub fn dag_tools_enabled() -> bool {
    current_node().is_some()
        || std::env::var(DAG_TOOLS_ENV)
            .map(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false)
}

/// Longest prefix of `text` that fits in `max` bytes on a char boundary.
fn truncate_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn default_status() -> String {
    "open".to_owned()
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty()
        && id.len() <= 128
        && !id.chars().any(|character| character.is_control())
        && !id.contains(char::is_whitespace)
}

fn valid_status(status: &str) -> bool {
    matches!(status, "open" | "green" | "red")
}

/// One DAG node. `status` is `open`, `green` or `red`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DagNode {
    pub id: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub children: Vec<String>,
    #[serde(default = "default_status")]
    pub status: String,
    #[serde(default)]
    pub worker: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub updated_ms: u64,
    /// Last keep-alive from the owning worker (learn: heartbeat-based
    /// liveness lets a parent see a stale/idle worker without IPC).
    #[serde(default)]
    pub worker_heartbeat_ms: u64,
}

/// Typed neighbour relation used by tools and hosts (learn: codex/opencode
/// agents address neighbours by role, not by ad-hoc strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DagRelation {
    Parent,
    Grandparent,
    Sibling,
    Child,
    All,
}

impl DagRelation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Parent => "parent",
            Self::Grandparent => "grandparent",
            Self::Sibling => "sibling",
            Self::Child => "child",
            Self::All => "all",
        }
    }

    /// Map a local DAG neighbour relation to its cross-project graph edge kind.
    pub const fn edge_kind(self) -> crate::synergy::agent_graph::AgentEdgeKind {
        use crate::synergy::agent_graph::AgentEdgeKind;
        match self {
            Self::Parent | Self::Child => AgentEdgeKind::Spawn,
            Self::Grandparent => AgentEdgeKind::DependsOn,
            Self::Sibling => AgentEdgeKind::SharedGoal,
            Self::All => AgentEdgeKind::Handoff,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "parent" => Some(Self::Parent),
            "grandparent" => Some(Self::Grandparent),
            "sibling" | "siblings" => Some(Self::Sibling),
            "child" | "children" => Some(Self::Child),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// One mailbox message between two nodes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagMessage {
    #[serde(default)]
    pub id: u64,
    pub from: String,
    pub to: String,
    pub body: String,
    #[serde(default)]
    pub ts_ms: u64,
    /// Claim/ack semantics (learn: codex + opencode agents acknowledge work so
    /// a restarted reader gets unacked messages redelivered instead of losing
    /// them).
    #[serde(default)]
    pub claimed_by: Option<String>,
    #[serde(default)]
    pub claimed_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DagFile {
    #[serde(default)]
    nodes: BTreeMap<String, DagNode>,
    #[serde(default)]
    messages: Vec<DagMessage>,
    #[serde(default)]
    next_message_id: u64,
}

/// Observer view of the store: nodes and mailbox activity per node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DagSnapshot {
    pub nodes: Vec<DagNode>,
    pub mailbox: BTreeMap<String, MailboxCounts>,
}

/// Mailbox counters for one node. `last_ms` covers messages sent or received.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MailboxCounts {
    pub unread: usize,
    pub claimed: usize,
    pub last_ms: u64,
}

/// File-locked view of the shared DAG store.
#[derive(Debug, Clone)]
pub struct DagStore {
    path: PathBuf,
}

impl DagStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `ZENPI_DAG_STORE`, else `<cwd>/.zenpi/dag.json`.
    pub fn default_store() -> Self {
        if let Ok(path) = std::env::var(DAG_STORE_ENV) {
            let path = path.trim();
            if !path.is_empty() {
                return Self::at(path);
            }
        }
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::at(cwd.join(".zenpi").join("dag.json"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn ensure_parent(&self) -> Result<(), String> {
        let Some(parent) = self.path.parent() else {
            return Err("dag store has no parent directory".into());
        };
        fs::create_dir_all(parent).map_err(|error| format!("dag store dir: {error}"))
    }

    fn lock_path(&self) -> PathBuf {
        let mut name = self.path.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        self.path.with_file_name(name)
    }

    fn temp_path(&self) -> PathBuf {
        let mut name = self.path.file_name().unwrap_or_default().to_os_string();
        name.push(".tmp");
        self.path.with_file_name(name)
    }

    /// Snapshot read. Writers replace the store by rename, so the file read
    /// here is always a complete, previously committed state.
    fn read_locked(&self) -> Result<DagFile, String> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DagFile::default());
            }
            Err(error) => return Err(format!("dag store read: {error}")),
        };
        if text.trim().is_empty() {
            return Ok(DagFile::default());
        }
        serde_json::from_str(&text).map_err(|error| format!("dag store parse: {error}"))
    }

    /// Bounded lock-free read for UI observers: refuses stores above `max_bytes`
    /// before reading or parsing JSON.
    fn read_bounded(&self, max_bytes: u64) -> Result<DagFile, String> {
        match fs::metadata(&self.path) {
            Ok(metadata) if metadata.len() > max_bytes => {
                return Err(format!(
                    "dag store is {} bytes (limit {max_bytes})",
                    metadata.len()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DagFile::default());
            }
            Err(error) => return Err(format!("dag store read: {error}")),
        }
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DagFile::default());
            }
            Err(error) => return Err(format!("dag store read: {error}")),
        };
        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| format!("dag store read: {error}"))?;
        if (bytes.len() as u64) > max_bytes {
            return Err(format!(
                "dag store is {} bytes (limit {max_bytes})",
                bytes.len()
            ));
        }
        let text = String::from_utf8(bytes).map_err(|error| format!("dag store utf8: {error}"))?;
        if text.trim().is_empty() {
            return Ok(DagFile::default());
        }
        serde_json::from_str(&text).map_err(|error| format!("dag store parse: {error}"))
    }

    /// Locked read-modify-write with an atomic replace. The closure must keep
    /// the store bounded; an over-limit result is an error, never a silent
    /// drop.
    fn update<T>(
        &self,
        apply: impl FnOnce(&mut DagFile) -> Result<T, String>,
    ) -> Result<T, String> {
        self.ensure_parent()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.lock_path())
            .map_err(|error| format!("dag store lock open: {error}"))?;
        lock_exclusive(&lock)?;
        let result = self.update_held(apply);
        unlock(&lock);
        result
    }

    fn update_held<T>(
        &self,
        apply: impl FnOnce(&mut DagFile) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut state = self.read_locked()?;
        let before =
            serde_json::to_vec(&state).map_err(|error| format!("dag store encode: {error}"))?;
        let result = apply(&mut state)?;
        if state.messages.len() > MAX_DAG_MESSAGES || state.nodes.len() > MAX_DAG_NODES {
            return Err("dag store is full".into());
        }
        let bytes =
            serde_json::to_vec(&state).map_err(|error| format!("dag store encode: {error}"))?;
        // An update that changed nothing (an empty claim) writes nothing.
        if bytes == before {
            return Ok(result);
        }
        let temp = self.temp_path();
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)
            .map_err(|error| format!("dag store temp open: {error}"))?;
        file.write_all(&bytes)
            .map_err(|error| format!("dag store write: {error}"))?;
        fsync(&file).map_err(|error| format!("dag store fsync: {error}"))?;
        drop(file);
        fs::rename(&temp, &self.path).map_err(|error| format!("dag store rename: {error}"))?;
        sync_dir(self.path.parent());
        Ok(result)
    }

    pub fn nodes(&self) -> Result<Vec<DagNode>, String> {
        Ok(self.read_locked()?.nodes.into_values().collect())
    }

    /// One lock-free read for observers such as the TUI Dashboard / Trajectory:
    /// every node plus per-node mailbox counters. Larger stores are refused
    /// rather than parsed on an interactive thread.
    pub fn snapshot(&self, max_bytes: u64) -> Result<DagSnapshot, String> {
        let state = self.read_bounded(max_bytes)?;
        let mut mailbox: BTreeMap<String, MailboxCounts> = BTreeMap::new();
        for message in &state.messages {
            let inbox = mailbox.entry(message.to.clone()).or_default();
            if message.claimed_by.is_some() {
                inbox.claimed += 1;
            } else {
                inbox.unread += 1;
            }
            inbox.last_ms = inbox.last_ms.max(message.ts_ms);
            let outbox = mailbox.entry(message.from.clone()).or_default();
            outbox.last_ms = outbox.last_ms.max(message.ts_ms);
        }
        Ok(DagSnapshot {
            nodes: state.nodes.into_values().collect(),
            mailbox,
        })
    }

    pub fn node(&self, id: &str) -> Result<Option<DagNode>, String> {
        Ok(self.read_locked()?.nodes.get(id).cloned())
    }

    /// Create or re-parent a node. A missing parent is created as a root.
    pub fn upsert(&self, id: &str, parent: Option<&str>) -> Result<DagNode, String> {
        if !valid_id(id) {
            return Err("dag node id is invalid".into());
        }
        if let Some(parent) = parent
            && !valid_id(parent)
        {
            return Err("dag parent id is invalid".into());
        }
        self.update(|state| insert_node(state, id, parent))
    }

    /// Create a node for `dag_spawn`, enforcing the spawn bounds atomically:
    /// the new node's parent chain is at most [`MAX_DAG_SPAWN_DEPTH`] long and
    /// the parent has at most [`MAX_DAG_FANOUT`] children.
    pub fn spawn_child(&self, id: &str, parent: Option<&str>) -> Result<DagNode, String> {
        if !valid_id(id) {
            return Err("dag node id is invalid".into());
        }
        if let Some(parent) = parent
            && !valid_id(parent)
        {
            return Err("dag parent id is invalid".into());
        }
        self.update(|state| {
            if let Some(parent) = parent {
                let depth = chain_depth(state, parent)? + 1;
                if depth > MAX_DAG_SPAWN_DEPTH {
                    return Err(format!(
                        "dag spawn depth {depth} exceeds the limit of {MAX_DAG_SPAWN_DEPTH}"
                    ));
                }
                if let Some(node) = state.nodes.get(parent)
                    && !node.children.iter().any(|child| child == id)
                    && node.children.len() >= MAX_DAG_FANOUT
                {
                    return Err(format!(
                        "dag node {parent} already has {MAX_DAG_FANOUT} children (fan-out limit)"
                    ));
                }
            }
            insert_node(state, id, parent)
        })
    }

    pub fn set_status(
        &self,
        id: &str,
        status: &str,
        summary: Option<&str>,
    ) -> Result<DagNode, String> {
        if !valid_status(status) {
            return Err("dag status must be open, green or red".into());
        }
        self.update(|state| {
            let Some(node) = state.nodes.get_mut(id) else {
                return Err(format!("dag node not found: {id}"));
            };
            node.status = status.to_owned();
            if let Some(summary) = summary {
                let summary = summary.trim();
                node.summary = Some(truncate_bytes(summary, MAX_DAG_STATUS_BYTES).to_owned());
            }
            node.updated_ms = now_ms();
            Ok(node.clone())
        })
    }

    pub fn assign_worker(&self, id: &str, worker: &str) -> Result<(), String> {
        self.update(|state| {
            let Some(node) = state.nodes.get_mut(id) else {
                return Err(format!("dag node not found: {id}"));
            };
            node.worker = Some(worker.to_owned());
            node.updated_ms = now_ms();
            Ok(())
        })
    }

    /// Keep-alive from the owning worker. `dag_status`/`dag_recv` call it so a
    /// parent can see whether a node's worker is still alive.
    pub fn touch_worker(&self, id: &str) -> Result<(), String> {
        self.update(|state| {
            let Some(node) = state.nodes.get_mut(id) else {
                return Err(format!("dag node not found: {id}"));
            };
            node.worker_heartbeat_ms = now_ms();
            Ok(())
        })
    }

    /// Resolve a `to` target: a node id or one of `parent`, `grandparent`,
    /// `sibling`, `child`/`children`, `all` (parent + grandparent + direct
    /// siblings + direct children).
    pub fn recipients(&self, from: &str, to: &str) -> Result<Vec<String>, String> {
        let state = self.read_locked()?;
        if !state.nodes.contains_key(from) {
            return Err(format!("dag node not found: {from}"));
        }
        let node = state.nodes.get(from).expect("checked");
        let mut out = Vec::new();
        match to.trim() {
            "parent" => {
                if let Some(parent) = &node.parent {
                    out.push(parent.clone());
                }
            }
            "grandparent" => {
                if let Some(parent) = node.parent.as_ref().and_then(|id| state.nodes.get(id))
                    && let Some(grand) = &parent.parent
                {
                    out.push(grand.clone());
                }
            }
            "sibling" | "siblings" => {
                if let Some(parent) = node.parent.as_ref().and_then(|id| state.nodes.get(id)) {
                    out.extend(
                        parent
                            .children
                            .iter()
                            .filter(|child| child.as_str() != from)
                            .cloned(),
                    );
                }
            }
            "child" | "children" => out.extend(node.children.iter().cloned()),
            "all" => {
                if let Some(parent) = &node.parent {
                    out.push(parent.clone());
                    if let Some(grand) = state
                        .nodes
                        .get(parent)
                        .and_then(|parent| parent.parent.clone())
                    {
                        out.push(grand.clone());
                    }
                    if let Some(parent) = state.nodes.get(parent) {
                        out.extend(
                            parent
                                .children
                                .iter()
                                .filter(|child| child.as_str() != from)
                                .cloned(),
                        );
                    }
                }
                out.extend(node.children.iter().cloned());
            }
            other => {
                if !valid_id(other) {
                    return Err("dag message target is invalid".into());
                }
                out.push(other.to_owned());
            }
        }
        out.sort();
        out.dedup();
        out.retain(|target| target != from);
        Ok(out)
    }

    /// Append one bounded message to each resolved recipient.
    pub fn send(&self, from: &str, to: &str, body: &str) -> Result<Vec<String>, String> {
        let targets = self.recipients(from, to)?;
        let body = body.trim();
        if body.is_empty() {
            return Err("dag message body is empty".into());
        }
        if body.len() > MAX_DAG_BODY_BYTES {
            return Err(format!(
                "dag message body is {} bytes; the limit is {MAX_DAG_BODY_BYTES}",
                body.len()
            ));
        }
        self.update(|state| {
            if state.messages.len() + targets.len() > MAX_DAG_MESSAGES {
                return Err(format!(
                    "dag store is full ({MAX_DAG_MESSAGES} messages); ack messages before sending"
                ));
            }
            for target in &targets {
                let pending = state
                    .messages
                    .iter()
                    .filter(|message| &message.to == target)
                    .count();
                if pending >= MAX_DAG_INBOX_MESSAGES {
                    return Err(format!(
                        "dag mailbox for {target} is full ({MAX_DAG_INBOX_MESSAGES} messages)"
                    ));
                }
            }
            for target in &targets {
                state.next_message_id = state.next_message_id.max(
                    state
                        .messages
                        .iter()
                        .map(|message| message.id)
                        .max()
                        .unwrap_or(0),
                ) + 1;
                state.messages.push(DagMessage {
                    id: state.next_message_id,
                    from: from.to_owned(),
                    to: target.clone(),
                    body: body.to_owned(),
                    ts_ms: now_ms(),
                    claimed_by: None,
                    claimed_ms: 0,
                });
            }
            Ok(targets.clone())
        })
    }

    /// Claim unread messages for one node: new messages are marked claimed by
    /// the node and returned; messages already claimed by the same node (not
    /// yet acked) are redelivered. Callers ack with [`DagStore::ack`].
    pub fn claim_inbox(&self, node: &str) -> Result<Vec<DagMessage>, String> {
        self.update(|state| {
            let now = now_ms();
            let mut out = Vec::new();
            for message in &mut state.messages {
                if message.to != node {
                    continue;
                }
                match &message.claimed_by {
                    None => {
                        message.claimed_by = Some(node.to_owned());
                        message.claimed_ms = now;
                        out.push(message.clone());
                    }
                    Some(owner) if owner == node => out.push(message.clone()),
                    Some(_) => {}
                }
            }
            Ok(out)
        })
    }

    /// Acknowledge processed messages (only ones claimed by `node`).
    pub fn ack(&self, node: &str, ids: &[u64]) -> Result<usize, String> {
        self.update(|state| {
            let before = state.messages.len();
            state.messages.retain(|message| {
                !(ids.contains(&message.id) && message.claimed_by.as_deref() == Some(node))
            });
            Ok(before - state.messages.len())
        })
    }

    /// Claimed-but-unacked messages for one node.
    pub fn claimed_count(&self, node: &str) -> Result<usize, String> {
        Ok(self
            .read_locked()?
            .messages
            .iter()
            .filter(|message| message.claimed_by.as_deref() == Some(node))
            .count())
    }

    /// Unread messages for one node; `mark_read` consumes them.
    #[allow(dead_code)]
    pub fn inbox(&self, node: &str, mark_read: bool) -> Result<Vec<DagMessage>, String> {
        self.update(|state| {
            let mut out = Vec::new();
            for message in &mut state.messages {
                if message.to == node {
                    out.push(message.clone());
                }
            }
            if mark_read {
                state.messages.retain(|message| message.to != node);
            }
            Ok(out)
        })
    }

    pub fn unread_count(&self, node: &str) -> Result<usize, String> {
        Ok(self
            .read_locked()?
            .messages
            .iter()
            .filter(|message| message.to == node && message.claimed_by.is_none())
            .count())
    }

    /// Close gate: the node is green and every descendant is green. Returns
    /// the unfinished descendants when it is not closable.
    pub fn can_close(&self, id: &str) -> Result<(bool, Vec<String>), String> {
        let state = self.read_locked()?;
        let Some(node) = state.nodes.get(id) else {
            return Err(format!("dag node not found: {id}"));
        };
        let mut unfinished = Vec::new();
        if node.status != "green" {
            unfinished.push(id.to_owned());
        }
        let mut stack: Vec<String> = node.children.clone();
        let mut seen = 0usize;
        while let Some(child) = stack.pop() {
            seen += 1;
            if seen > MAX_DAG_NODES {
                break;
            }
            let Some(child_node) = state.nodes.get(&child) else {
                unfinished.push(child);
                continue;
            };
            if child_node.status != "green" {
                unfinished.push(child.clone());
            }
            stack.extend(child_node.children.iter().cloned());
        }
        unfinished.sort();
        unfinished.dedup();
        Ok((unfinished.is_empty(), unfinished))
    }

    /// Export the live store (nodes, parent/child spawn links, and mailbox
    /// handoffs) as a schema-v1 [`crate::synergy::agent_graph::AgentGraphSnapshot`].
    pub fn to_agent_graph_snapshot(
        &self,
        project_root: &Path,
    ) -> Result<crate::synergy::agent_graph::AgentGraphSnapshot, String> {
        let state = self.read_locked()?;
        let nodes: Vec<DagNode> = state.nodes.into_values().collect();
        let root_str = project_root.display().to_string();
        Ok(crate::synergy::agent_graph::from_dag_store(
            &nodes,
            &state.messages,
            &root_str,
            now_ms(),
        ))
    }

    /// Bounded variant of [`Self::to_agent_graph_snapshot`] for interactive UI
    /// polling: refuses stores larger than `max_bytes` before reading/parsing.
    pub fn to_agent_graph_snapshot_bounded(
        &self,
        project_root: &Path,
        generated_ms: u64,
        max_bytes: u64,
    ) -> Result<crate::synergy::agent_graph::AgentGraphSnapshot, String> {
        let state = self.read_bounded(max_bytes)?;
        let nodes: Vec<DagNode> = state.nodes.into_values().collect();
        let root_str = project_root.display().to_string();
        Ok(crate::synergy::agent_graph::from_dag_store(
            &nodes,
            &state.messages,
            &root_str,
            generated_ms,
        ))
    }
}

/// Insert or re-parent `id` inside an already locked state.
fn insert_node(state: &mut DagFile, id: &str, parent: Option<&str>) -> Result<DagNode, String> {
    if !state.nodes.contains_key(id) && state.nodes.len() >= MAX_DAG_NODES {
        return Err("dag store node limit exceeded".into());
    }
    if let Some(parent) = parent
        && !state.nodes.contains_key(parent)
        && state.nodes.len() >= MAX_DAG_NODES
    {
        return Err("dag store node limit exceeded".into());
    }
    if let Some(parent) = parent {
        let children = &mut state
            .nodes
            .entry(parent.to_owned())
            .or_insert_with(|| new_node(parent, None))
            .children;
        if !children.iter().any(|child| child == id) {
            children.push(id.to_owned());
        }
    }
    let node = state
        .nodes
        .entry(id.to_owned())
        .or_insert_with(|| new_node(id, parent));
    if parent.is_some() {
        node.parent = parent.map(str::to_owned);
    }
    node.updated_ms = now_ms();
    Ok(node.clone())
}

fn new_node(id: &str, parent: Option<&str>) -> DagNode {
    DagNode {
        id: id.to_owned(),
        parent: parent.map(str::to_owned),
        children: Vec::new(),
        status: default_status(),
        worker: None,
        summary: None,
        updated_ms: now_ms(),
        worker_heartbeat_ms: 0,
    }
}

/// Parent-chain length of `id` (a root or unknown node is 0). Cycles and
/// overlong chains are bounded and reported as errors.
fn chain_depth(state: &DagFile, id: &str) -> Result<usize, String> {
    let mut depth = 0usize;
    let mut cursor = state.nodes.get(id).and_then(|node| node.parent.clone());
    while let Some(parent) = cursor {
        depth += 1;
        if depth > MAX_DAG_NODES {
            return Err("dag parent chain is cyclic".into());
        }
        cursor = state
            .nodes
            .get(&parent)
            .and_then(|node| node.parent.clone());
    }
    Ok(depth)
}

/// Node identity of the current process (headless worker or owner).
pub fn current_node() -> Option<String> {
    std::env::var(DAG_NODE_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Spawned direct children held by this process, keyed by node id, with the
/// prompt sequence used for follow-up messages.
static SPAWNED: Mutex<Option<BTreeMap<String, SpawnedWorker>>> = Mutex::new(None);

struct SpawnedWorker {
    child: Child,
    sequence: u64,
}

/// Path to a spawned worker's LF-JSONL `stdout` log (`<session_dir>/<node>.log`).
pub fn worker_stdout_log_path(session_dir: &Path, node: &str) -> PathBuf {
    session_dir.join(format!("{node}.log"))
}

/// Path to a spawned worker's separate `stderr` diagnostic log
/// (`<session_dir>/<node>.stderr.log`) so `stdout` stays pure LF-JSONL.
pub fn worker_stderr_log_path(session_dir: &Path, node: &str) -> PathBuf {
    session_dir.join(format!("{node}.stderr.log"))
}

/// Build the argv passed to a spawned headless DAG child worker under `policy`.
/// `--auto` is ONLY emitted when `policy.allows_auto()` is explicitly true.
pub fn build_worker_args(session: &Path, policy: ChildApprovalPolicy) -> Vec<OsString> {
    let mut args = Vec::with_capacity(8);
    if policy.allows_auto() {
        args.push(OsString::from("--auto"));
    }
    args.push(OsString::from("--max-tool-iterations"));
    args.push(OsString::from("200"));
    args.push(OsString::from("--mode"));
    args.push(OsString::from("headless"));
    args.push(OsString::from("--session"));
    args.push(session.as_os_str().to_os_string());
    args
}

/// Spawn a headless worker for one new DAG node using the explicit inherited
/// approval policy (`ChildApprovalPolicy::from_env()`, defaulting non-escalating)
/// and keep its stdin open so `dag_send` can deliver follow-up work.
pub fn spawn_worker(
    store: &DagStore,
    node: &str,
    prompt: &str,
    session_dir: &Path,
) -> Result<u64, String> {
    spawn_worker_with_policy(
        store,
        node,
        prompt,
        session_dir,
        ChildApprovalPolicy::from_env(),
    )
}

/// Spawn a headless worker for one new DAG node under an explicit
/// [`ChildApprovalPolicy`], keeping child `stderr` strictly separated from
/// LF-JSONL `stdout`.
pub fn spawn_worker_with_policy(
    store: &DagStore,
    node: &str,
    prompt: &str,
    session_dir: &Path,
    policy: ChildApprovalPolicy,
) -> Result<u64, String> {
    let override_binary = std::env::var(DAG_WORKER_ENV).ok();
    let binary = resolve_worker_binary(override_binary.as_deref())?;
    spawn_worker_with_binary(store, node, prompt, session_dir, &binary, policy)
}

fn spawn_worker_with_binary(
    store: &DagStore,
    node: &str,
    prompt: &str,
    session_dir: &Path,
    binary: &Path,
    policy: ChildApprovalPolicy,
) -> Result<u64, String> {
    if !valid_id(node) {
        return Err("dag node id is invalid".into());
    }
    {
        // Reap finished children first; a node keeps at most one live worker.
        let mut guard = SPAWNED.lock().map_err(|_| "dag spawn registry poisoned")?;
        let registry = guard.get_or_insert_with(BTreeMap::new);
        reap_exited(registry);
        if registry.contains_key(node) {
            return Err(format!("dag node {node} already has a live worker"));
        }
    }
    fs::create_dir_all(session_dir).map_err(|error| format!("dag session dir: {error}"))?;
    let stdout_path = worker_stdout_log_path(session_dir, node);
    let stdout_log =
        File::create(&stdout_path).map_err(|error| format!("dag worker stdout log: {error}"))?;
    let stderr_path = worker_stderr_log_path(session_dir, node);
    let stderr_log =
        File::create(&stderr_path).map_err(|error| format!("dag worker stderr log: {error}"))?;
    let session = session_dir.join(format!("{node}.jsonl"));
    let args = build_worker_args(&session, policy);
    let mut command = Command::new(binary);
    command.args(&args).env_clear();
    for (key, value) in crate::security::child_environment() {
        if !is_host_control_env(&key) {
            command.env(key, value);
        }
    }
    command
        .env(DAG_NODE_ENV, node)
        .env(DAG_STORE_ENV, store.path())
        .env(DAG_CHILD_APPROVAL_ENV, policy.as_str())
        .env(HOST_DELIVERY_DISABLED_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::from(stdout_log))
        .stderr(Stdio::from(stderr_log));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::win_process::CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("dag worker spawn: {error}"))?;
    let pid = child.id();
    if let Err(error) = write_prompt(&mut child, node, 1, prompt) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let mut guard = SPAWNED.lock().map_err(|_| "dag spawn registry poisoned")?;
    let registry = guard.get_or_insert_with(BTreeMap::new);
    registry.insert(node.to_owned(), SpawnedWorker { child, sequence: 1 });
    Ok(u64::from(pid))
}

/// Worker binary for `dag_spawn`: the `ZENPI_DAG_WORKER` override when it is
/// non-empty, else the configured [`DagSpawnPolicy`] (which fails closed when
/// embedded hosts disable `dag_spawn` instead of spawning `current_exe()`).
pub fn resolve_worker_binary(override_binary: Option<&str>) -> Result<PathBuf, String> {
    if let Some(value) = override_binary
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(PathBuf::from(value));
    }
    match embedded_spawn_policy() {
        DagSpawnPolicy::Disabled => Err(
            "dag_spawn is disabled in this embedded host; configure an explicit worker binary before enabling spawn"
                .into(),
        ),
        DagSpawnPolicy::WorkerBinary(path) => Ok(path),
        DagSpawnPolicy::CurrentExe => {
            std::env::current_exe().map_err(|error| format!("dag worker binary: {error}"))
        }
    }
}

/// Remove and reap every spawned child that has already exited, so finished
/// workers never linger as zombies. Bounded by the registry size.
fn reap_exited(registry: &mut BTreeMap<String, SpawnedWorker>) {
    registry.retain(|_, worker| matches!(worker.child.try_wait(), Ok(None)));
}

/// Reap exited spawned workers now; returns how many are still running.
pub fn reap_workers() -> usize {
    let Ok(mut guard) = SPAWNED.lock() else {
        return 0;
    };
    let Some(registry) = guard.as_mut() else {
        return 0;
    };
    reap_exited(registry);
    registry.len()
}

fn write_prompt(child: &mut Child, node: &str, sequence: u64, prompt: &str) -> Result<(), String> {
    let Some(stdin) = child.stdin.as_mut() else {
        return Err("dag worker has no stdin".into());
    };
    let frame = json!({
        "type": "prompt",
        "id": format!("{node}-{sequence}"),
        "text": prompt,
    });
    let mut line = serde_json::to_string(&frame).map_err(|error| error.to_string())?;
    line.push('\n');
    stdin
        .write_all(line.as_bytes())
        .map_err(|error| format!("dag worker write: {error}"))?;
    stdin
        .flush()
        .map_err(|error| format!("dag worker flush: {error}"))
}

/// Deliver follow-up work to a direct child spawned by this process. Returns
/// false when the node was not spawned here (the message still lands in the
/// store mailbox).
pub fn send_to_worker(node: &str, prompt: &str) -> Result<bool, String> {
    let mut guard = SPAWNED.lock().map_err(|_| "dag spawn registry poisoned")?;
    let Some(registry) = guard.as_mut() else {
        return Ok(false);
    };
    reap_exited(registry);
    let Some(worker) = registry.get_mut(node) else {
        return Ok(false);
    };
    worker.sequence += 1;
    let sequence = worker.sequence;
    write_prompt(&mut worker.child, node, sequence, prompt)?;
    Ok(true)
}

pub fn spawned_nodes() -> Vec<String> {
    SPAWNED
        .lock()
        .ok()
        .and_then(|mut guard| {
            guard.as_mut().map(|registry| {
                reap_exited(registry);
                registry.keys().cloned().collect()
            })
        })
        .unwrap_or_default()
}

/// Bounded poll for the next unread message; cancellation-aware.
pub fn wait_for_message(
    store: &DagStore,
    node: &str,
    wait: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<DagMessage>, String> {
    let deadline = std::time::Instant::now() + wait.min(Duration::from_secs(30));
    // Waiters re-read only when the store file changed, and take the store
    // lock only to claim a message that is there (ZE-308): 2000 idle workers
    // cost one stat each per poll, not a locked rewrite and fsync.
    let mut seen = None;
    loop {
        if cancelled() {
            return Err("cancelled".into());
        }
        let stamp = fs::metadata(store.path())
            .ok()
            .map(|metadata| (metadata.len(), metadata.modified().ok()));
        if seen.as_ref() != Some(&stamp) {
            seen = Some(stamp);
            let pending = store.read_locked()?.messages.iter().any(|message| {
                message.to == node
                    && message
                        .claimed_by
                        .as_deref()
                        .is_none_or(|owner| owner == node)
            });
            if pending {
                let messages = store.claim_inbox(node)?;
                if !messages.is_empty() {
                    return Ok(messages);
                }
            }
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(Vec::new());
        }
        // 500 ms keeps 2000 idle waiters near 0.15 core; mail and cancel
        // latency stay under half a second.
        std::thread::sleep(Duration::from_millis(500).min(deadline - now));
    }
}

/// Snapshot for `dag_status`.
pub fn status_view(store: &DagStore, node: &str) -> Result<Value, String> {
    let state = store.read_locked()?;
    let Some(current) = state.nodes.get(node) else {
        return Err(format!("dag node not found: {node}"));
    };
    let (can_close, unfinished) = store.can_close(node)?;
    let children: Vec<Value> = current
        .children
        .iter()
        .map(|child| {
            let status = state
                .nodes
                .get(child)
                .map(|node| node.status.as_str())
                .unwrap_or("missing");
            json!({"id": child, "status": status})
        })
        .collect();
    let heartbeat = current.worker_heartbeat_ms;
    let idle_seconds = if heartbeat == 0 {
        None
    } else {
        Some(now_ms().saturating_sub(heartbeat) / 1000)
    };
    Ok(json!({
        "node": current.id,
        "parent": current.parent,
        "status": current.status,
        "children": children,
        "can_close": can_close,
        "unfinished": unfinished,
        "unread": store.unread_count(node)?,
        "claimed_unacked": store.claimed_count(node)?,
        "worker": current.worker,
        "worker_idle_seconds": idle_seconds,
        "relations": ["parent","grandparent","sibling","child","all"],
        "spawned_here": spawned_nodes().contains(&node.to_owned()),
    }))
}

#[cfg(unix)]
fn lock_exclusive(file: &File) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if result == 0 {
        Ok(())
    } else {
        Err("dag store lock failed".into())
    }
}

/// Persist a rename by syncing the containing directory (best effort on
/// platforms that cannot open directories).
#[cfg(unix)]
fn sync_dir(dir: Option<&Path>) {
    if let Some(dir) = dir
        && let Ok(handle) = File::open(dir)
    {
        let _ = fsync(&handle);
    }
}

#[cfg(not(unix))]
fn sync_dir(_: Option<&Path>) {}

/// POSIX `fsync`. `File::sync_all` is `F_FULLFSYNC` on Apple platforms, which
/// flushes the whole drive cache and stalls unrelated I/O (including exec of
/// freshly written workers) for seconds under load; plain `fsync` is the
/// durability contract the store needs.
#[cfg(unix)]
fn fsync(file: &File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn fsync(file: &File) -> std::io::Result<()> {
    file.sync_all()
}

#[cfg(unix)]
fn unlock(file: &File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

#[cfg(not(unix))]
fn lock_exclusive(file: &File) -> Result<(), String> {
    file.lock().map_err(|_| "dag store lock failed".to_owned())
}

#[cfg(not(unix))]
fn unlock(file: &File) {
    let _ = file.unlock();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_approval_policy_never_escalates_implicitly() {
        assert_eq!(ChildApprovalPolicy::default(), ChildApprovalPolicy::Inherit);
        assert!(!ChildApprovalPolicy::Inherit.allows_auto());
        assert!(!ChildApprovalPolicy::RequireApproval.allows_auto());
        assert!(ChildApprovalPolicy::AuthorizedAuto.allows_auto());

        // Unknown / loose tokens fail closed to safe Inherit.
        for token in ["", "1", "true", "auto", "yes", "never", "INHERIT"] {
            assert_eq!(
                ChildApprovalPolicy::parse(token),
                ChildApprovalPolicy::Inherit
            );
        }
        assert_eq!(
            ChildApprovalPolicy::parse("require_approval"),
            ChildApprovalPolicy::RequireApproval
        );
        assert_eq!(
            ChildApprovalPolicy::parse("authorized_auto"),
            ChildApprovalPolicy::AuthorizedAuto
        );

        let session = Path::new("/tmp/child.jsonl");
        let inherit_args = build_worker_args(session, ChildApprovalPolicy::Inherit);
        assert!(
            !inherit_args.iter().any(|arg| arg == "--auto"),
            "default policy must not emit --auto: {inherit_args:?}"
        );
        let strict_args = build_worker_args(session, ChildApprovalPolicy::RequireApproval);
        assert!(!strict_args.iter().any(|arg| arg == "--auto"));

        let auto_args = build_worker_args(session, ChildApprovalPolicy::AuthorizedAuto);
        assert_eq!(
            auto_args.first().map(OsString::as_os_str),
            Some(std::ffi::OsStr::new("--auto"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_worker_enforces_non_escalation_and_separates_stderr_from_jsonl_stdout() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("policy_stub.sh");
        // Emits argv as a JSON array on stdout and a diagnostic warning on stderr,
        // then echoes the initial LF-JSONL prompt line on stdout and exits.
        let script = r#"#!/bin/sh
echo "WARN_DIAGNOSTIC_STDERR:$*" >&2
printf '{"type":"argv","args":"%s","policy":"%s"}\n' "$*" "$ZENPI_DAG_CHILD_APPROVAL"
IFS= read -r line
printf '%s\n' "$line"
"#;
        fs::write(&stub, script).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

        let store = DagStore::at(dir.path().join("dag.json"));
        store.upsert("root", None).unwrap();
        let workers = dir.path().join("workers");

        // 1. Default non-escalating policy: no `--auto`, stderr strictly isolated.
        let safe_node = format!("safe-{}", std::process::id());
        spawn_worker_with_binary(
            &store,
            &safe_node,
            "check safe policy",
            &workers,
            &stub,
            ChildApprovalPolicy::Inherit,
        )
        .unwrap();

        let stdout_path = worker_stdout_log_path(&workers, &safe_node);
        let stderr_path = worker_stderr_log_path(&workers, &safe_node);
        let mut stdout_text = String::new();
        for _ in 0..200 {
            stdout_text = fs::read_to_string(&stdout_path).unwrap_or_default();
            if stdout_text.contains("check safe policy") {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let stderr_text = fs::read_to_string(&stderr_path).unwrap_or_default();
        assert!(
            stderr_text.contains("WARN_DIAGNOSTIC_STDERR:"),
            "expected diagnostic in separate stderr log: {stderr_text:?}"
        );
        assert!(
            !stdout_text.contains("WARN_DIAGNOSTIC_STDERR"),
            "stderr leaked into stdout LF-JSONL log: {stdout_text:?}"
        );
        // Every stdout line must remain valid JSONL and carry zero `--auto`.
        let lines: Vec<&str> = stdout_text.lines().collect();
        assert_eq!(lines.len(), 2, "unexpected stdout lines: {lines:?}");
        let argv_frame: Value = serde_json::from_str(lines[0]).unwrap();
        assert!(!argv_frame["args"].as_str().unwrap().contains("--auto"));
        assert_eq!(argv_frame["policy"].as_str(), Some("inherit"));
        let prompt_frame: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(prompt_frame["type"].as_str(), Some("prompt"));

        // 2. Explicitly authorized policy emits `--auto` while still separating stderr.
        let auto_node = format!("auto-{}", std::process::id());
        spawn_worker_with_binary(
            &store,
            &auto_node,
            "check authorized auto",
            &workers,
            &stub,
            ChildApprovalPolicy::AuthorizedAuto,
        )
        .unwrap();
        let auto_stdout_path = worker_stdout_log_path(&workers, &auto_node);
        let auto_stderr_path = worker_stderr_log_path(&workers, &auto_node);
        let mut auto_stdout = String::new();
        for _ in 0..200 {
            auto_stdout = fs::read_to_string(&auto_stdout_path).unwrap_or_default();
            if auto_stdout.contains("check authorized auto") {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let auto_stderr = fs::read_to_string(&auto_stderr_path).unwrap_or_default();
        assert!(auto_stderr.contains("WARN_DIAGNOSTIC_STDERR:"));
        assert!(!auto_stdout.contains("WARN_DIAGNOSTIC_STDERR"));
        let auto_lines: Vec<&str> = auto_stdout.lines().collect();
        assert_eq!(auto_lines.len(), 2);
        let auto_argv: Value = serde_json::from_str(auto_lines[0]).unwrap();
        assert!(auto_argv["args"].as_str().unwrap().contains("--auto"));
        assert_eq!(auto_argv["policy"].as_str(), Some("authorized_auto"));

        let _ = reap_workers();
    }

    #[test]
    fn snapshot_and_bounded_graph_respect_max_bytes_and_count_mailbox() {
        let dir = tempfile::tempdir().unwrap();
        let store = DagStore::at(dir.path().join("dag.json"));

        // Missing file returns empty snapshots cleanly.
        assert_eq!(
            store.snapshot(MAX_DAG_SNAPSHOT_BYTES).unwrap(),
            DagSnapshot::default()
        );
        let empty_graph = store
            .to_agent_graph_snapshot_bounded(dir.path(), 1234, MAX_DAG_SNAPSHOT_BYTES)
            .unwrap();
        assert_eq!(empty_graph.generated_ms, 1234);
        assert!(empty_graph.agents.is_empty());
        assert!(empty_graph.edges.is_empty());

        store.upsert("root", None).unwrap();
        store.upsert("child-a", Some("root")).unwrap();
        store.send("root", "child-a", "task 1").unwrap();
        let claimed = store.claim_inbox("child-a").unwrap();
        assert_eq!(claimed.len(), 1);
        store.send("root", "child-a", "task 2").unwrap();

        let snap = store.snapshot(MAX_DAG_SNAPSHOT_BYTES).unwrap();
        assert_eq!(snap.nodes.len(), 2);
        let child_box = snap.mailbox.get("child-a").copied().unwrap();
        assert_eq!((child_box.unread, child_box.claimed), (1, 1));
        assert!(child_box.last_ms > 0);
        assert!(snap.mailbox.get("root").unwrap().last_ms > 0);

        let graph = store
            .to_agent_graph_snapshot_bounded(dir.path(), 9999, MAX_DAG_SNAPSHOT_BYTES)
            .unwrap();
        assert_eq!(graph.generated_ms, 9999);
        assert_eq!(graph.agents.len(), 2);
        assert!(!graph.edges.is_empty());

        // Enforce strict byte cap before parsing oversized files.
        let tiny_limit = 16;
        let snap_err = store.snapshot(tiny_limit).unwrap_err();
        assert!(
            snap_err.contains("limit 16"),
            "unexpected error: {snap_err}"
        );
        let graph_err = store
            .to_agent_graph_snapshot_bounded(dir.path(), 9999, tiny_limit)
            .unwrap_err();
        assert!(
            graph_err.contains("limit 16"),
            "unexpected error: {graph_err}"
        );
    }
}
