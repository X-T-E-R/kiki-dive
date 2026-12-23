//! `HeadlessAgentBridge` v1 contract, 2,000+ agent host registry index, and
//! bounded declarative filter/sort AST.
//!
//! Strictly terminal-independent and transport-independent: inherits
//! `#![forbid(unsafe_code)]` from `crate::synergy` with zero UI or transport leaf deps.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::approval::ApprovalDecision;
use crate::protocol::PROTOCOL_VERSION;
use crate::synergy::agent_graph::{
    AGENT_GRAPH_SCHEMA_VERSION, AgentEdgeDto, AgentEdgeKind, AgentGraphSnapshot, AgentKind,
    AgentNodeDto, AgentStatus, MAX_GRAPH_EDGES, MAX_GRAPH_NODES,
};

pub const HEADLESS_BRIDGE_VERSION: u32 = 1;
pub const MAX_BRIDGE_PREVIEW_LINES: usize = 64;
pub const MAX_BRIDGE_COMMAND_LOG: usize = 256;
pub const MAX_QUERY_DEPTH: usize = 8;
pub const MAX_QUERY_NODES: usize = 64;
pub const MAX_QUERY_IN_VALUES: usize = 32;
pub const MAX_QUERY_SORT_FIELDS: usize = 8;
pub const MAX_QUERY_LABEL_CHARS: usize = 32;

/// Unified 5-state calm attention taxonomy (`Blocked=4 > DoneUnseen=3 > Working=2 > IdleSeen=1 > Unknown=0`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum AttentionState {
    #[default]
    Unknown = 0,
    IdleSeen = 1,
    Working = 2,
    DoneUnseen = 3,
    Blocked = 4,
}

impl AttentionState {
    pub const fn priority(self) -> u8 {
        self as u8
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::DoneUnseen => "done",
            Self::Working => "working",
            Self::IdleSeen => "idle",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "blocked" => Some(Self::Blocked),
            "done" | "done_unseen" => Some(Self::DoneUnseen),
            "working" | "running" => Some(Self::Working),
            "idle" | "idle_seen" => Some(Self::IdleSeen),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    pub const fn from_status(status: AgentStatus, seen: bool) -> Self {
        match status {
            AgentStatus::WaitingApproval | AgentStatus::Red => Self::Blocked,
            AgentStatus::Running => Self::Working,
            AgentStatus::Green | AgentStatus::Idle if seen => Self::IdleSeen,
            AgentStatus::Green | AgentStatus::Idle => Self::DoneUnseen,
            AgentStatus::Disconnected => Self::Unknown,
        }
    }
}

/// Global attention counts maintained incrementally across all indexed agents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionCounts {
    pub total: usize,
    pub blocked: usize,
    pub done_unseen: usize,
    pub working: usize,
    pub idle_seen: usize,
    pub unknown: usize,
}

impl AttentionCounts {
    fn slot_mut(&mut self, state: AttentionState) -> &mut usize {
        match state {
            AttentionState::Blocked => &mut self.blocked,
            AttentionState::DoneUnseen => &mut self.done_unseen,
            AttentionState::Working => &mut self.working,
            AttentionState::IdleSeen => &mut self.idle_seen,
            AttentionState::Unknown => &mut self.unknown,
        }
    }

    fn increment(&mut self, state: AttentionState) {
        self.total = self.total.saturating_add(1);
        let slot = self.slot_mut(state);
        *slot = slot.saturating_add(1);
    }

    fn decrement(&mut self, state: AttentionState) {
        self.total = self.total.saturating_sub(1);
        let slot = self.slot_mut(state);
        *slot = slot.saturating_sub(1);
    }

    fn transition(&mut self, from: AttentionState, to: AttentionState) {
        if from != to {
            self.decrement(from);
            self.increment(to);
        }
    }
}

/// Lifecycle phase of a bridged headless agent connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BridgeLifecyclePhase {
    #[default]
    Discovered,
    Connected,
    Negotiated,
    Bound,
    Resuming,
    Streaming,
    Disconnected,
    Reconnecting,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum QueryValidationError {
    #[error("query filter depth {depth} exceeds maximum {max}")]
    MaxDepthExceeded { depth: usize, max: usize },
    #[error("query filter node count {nodes} exceeds maximum {max}")]
    MaxNodesExceeded { nodes: usize, max: usize },
    #[error("query `in` list length {count} exceeds maximum {max}")]
    MaxInValuesExceeded { count: usize, max: usize },
    #[error("query sort field count {count} exceeds maximum {max}")]
    MaxSortFieldsExceeded { count: usize, max: usize },
    #[error("query label length {len} exceeds maximum {max} chars")]
    LabelTooLong { len: usize, max: usize },
    #[error("invalid query value `{value}` for field `{field:?}`")]
    InvalidValue { field: AgentField, value: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BridgeError {
    #[error("agent `{0}` is not registered in bridge")]
    AgentNotFound(String),
    #[error("agent `{agent_id}` cannot perform `{action}` in phase `{phase:?}`")]
    InvalidState {
        agent_id: String,
        phase: BridgeLifecyclePhase,
        action: &'static str,
    },
    #[error("invalid bridge request: {0}")]
    InvalidRequest(String),
    #[error("approval `{request_id}` not pending for agent `{agent_id}`")]
    ApprovalNotFound {
        agent_id: String,
        request_id: String,
    },
    #[error("stale approval preview for `{request_id}` (expected `{expected}`, got `{provided}`)")]
    StaleApprovalDigest {
        request_id: String,
        expected: String,
        provided: String,
    },
    #[error(transparent)]
    QueryValidation(#[from] QueryValidationError),
    #[error("JSON serialization error: {0}")]
    Json(String),
    #[error("bridge transport error: {0}")]
    Transport(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SteerRequest {
    pub agent_id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalReply {
    pub request_id: String,
    pub digest: String,
    pub decision: ApprovalDecision,
    #[serde(default)]
    pub remember: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelRequest {
    pub agent_id: String,
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeRequest {
    pub agent_id: String,
    pub from_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingBridgeApproval {
    pub request_id: String,
    pub digest: String,
    pub tool: String,
    pub summary: String,
    #[serde(default)]
    pub stale_preview: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPreviewSnapshot {
    pub agent_id: String,
    pub phase: BridgeLifecyclePhase,
    pub status: AgentStatus,
    pub attention: AttentionState,
    pub last_sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn_id: Option<String>,
    #[serde(default)]
    pub recent_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_approval: Option<PendingBridgeApproval>,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeAttachment {
    pub agent_id: String,
    pub attachment_id: String,
    pub phase: BridgeLifecyclePhase,
    pub last_sequence: u64,
    pub negotiated_protocol_version: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeCommandReceipt {
    pub agent_id: String,
    pub command_type: String,
    pub wire_jsonl: String,
    pub phase: BridgeLifecyclePhase,
}

fn validate_wire_id(value: &str, field: &str) -> Result<(), BridgeError> {
    if value.trim().is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err(BridgeError::InvalidRequest(format!(
            "{field} must be non-empty, <= 128 bytes, and free of control chars"
        )));
    }
    Ok(())
}

fn validate_opt_id(value: Option<&str>, field: &str) -> Result<(), BridgeError> {
    value.map_or(Ok(()), |id| validate_wire_id(id, field))
}

fn validate_no_nul(value: &str, field: &str) -> Result<(), BridgeError> {
    if value.contains('\0') {
        return Err(BridgeError::InvalidRequest(format!(
            "{field} must not contain NUL bytes"
        )));
    }
    Ok(())
}

fn encode_jsonl_wire<T: Serialize>(frame: &T) -> Result<String, BridgeError> {
    let mut line = serde_json::to_string(frame).map_err(|e| BridgeError::Json(e.to_string()))?;
    line.push('\n');
    Ok(line)
}

#[derive(Serialize)]
struct ResumeWire<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    from_sequence: u64,
}

#[derive(Serialize)]
struct SteerWire<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_turn_id: Option<&'a str>,
}

#[derive(Serialize)]
struct ApprovalWire<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    approval_id: &'a str,
    digest: &'a str,
    decision: ApprovalDecision,
    remember: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
}

#[derive(Serialize)]
struct CancelWire<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    target_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

/// Build an LF-JSONL `resume` command frame: `{"type":"resume","from_sequence":N}\n`.
pub fn build_resume_jsonl(
    from_sequence: u64,
    request_id: Option<&str>,
) -> Result<String, BridgeError> {
    validate_opt_id(request_id, "request_id")?;
    encode_jsonl_wire(&ResumeWire {
        kind: "resume",
        id: request_id,
        from_sequence,
    })
}

/// Build an LF-JSONL `steer` command frame compatible with `crate::protocol::StdioRequest`.
pub fn build_steer_jsonl(req: &SteerRequest) -> Result<String, BridgeError> {
    validate_wire_id(&req.agent_id, "agent_id")?;
    validate_opt_id(req.request_id.as_deref(), "request_id")?;
    validate_opt_id(req.expected_turn_id.as_deref(), "expected_turn_id")?;
    if req.text.trim().is_empty() {
        return Err(BridgeError::InvalidRequest("steer text is empty".into()));
    }
    validate_no_nul(&req.text, "steer text")?;
    encode_jsonl_wire(&SteerWire {
        kind: "steer",
        id: req.request_id.as_deref(),
        text: &req.text,
        expected_turn_id: req.expected_turn_id.as_deref(),
    })
}

/// Build an LF-JSONL `approval` frame carrying `id`, `approval_id`, `digest`, `decision`, `remember`, and `note`.
pub fn build_approval_jsonl(reply: &ApprovalReply) -> Result<String, BridgeError> {
    validate_wire_id(&reply.request_id, "request_id")?;
    validate_wire_id(&reply.digest, "digest")?;
    if let Some(note) = &reply.note {
        validate_no_nul(note, "approval note")?;
    }
    encode_jsonl_wire(&ApprovalWire {
        kind: "approval",
        id: &reply.request_id,
        approval_id: &reply.request_id,
        digest: &reply.digest,
        decision: reply.decision,
        remember: reply.remember,
        note: reply.note.as_deref(),
        message: reply.note.as_deref(),
    })
}

/// Build an LF-JSONL `cancel` command frame compatible with `crate::protocol::StdioRequest`.
pub fn build_cancel_jsonl(req: &CancelRequest) -> Result<String, BridgeError> {
    validate_wire_id(&req.agent_id, "agent_id")?;
    validate_wire_id(&req.target_id, "target_id")?;
    validate_opt_id(req.request_id.as_deref(), "request_id")?;
    if let Some(reason) = &req.reason {
        validate_no_nul(reason, "cancel reason")?;
    }
    encode_jsonl_wire(&CancelWire {
        kind: "cancel",
        id: req.request_id.as_deref(),
        target_id: &req.target_id,
        reason: req.reason.as_deref(),
    })
}

/// Transport-agnostic sink delivering LF-JSONL command lines to a live agent.
pub trait BridgeTransport: Send {
    fn send_jsonl(&mut self, agent_id: &str, line: &str) -> Result<(), BridgeError>;
}

/// Bounded in-memory transport sink recording sent frames for local runtimes & tests.
#[derive(Debug, Default)]
pub struct InMemoryBridgeTransport {
    frames: VecDeque<(String, String)>,
    max_frames: usize,
}

impl InMemoryBridgeTransport {
    pub fn new(max_frames: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            max_frames: max_frames.max(1),
        }
    }

    pub fn frames(&self) -> impl Iterator<Item = (&str, &str)> {
        self.frames.iter().map(|(a, l)| (a.as_str(), l.as_str()))
    }

    pub fn take_frames(&mut self) -> Vec<(String, String)> {
        self.frames.drain(..).collect()
    }
}

impl BridgeTransport for InMemoryBridgeTransport {
    fn send_jsonl(&mut self, agent_id: &str, line: &str) -> Result<(), BridgeError> {
        let cap = self.max_frames.max(MAX_BRIDGE_COMMAND_LOG);
        if self.frames.len() >= cap {
            self.frames.pop_front();
        }
        self.frames
            .push_back((agent_id.to_owned(), line.to_owned()));
        Ok(())
    }
}

/// Abstract v1 control contract for peeking, attaching, steering, approving,
/// cancelling, and resuming headless agents without transport coupling.
pub trait AgentBridge: Send {
    fn peek(&self, agent_id: &str) -> Result<AgentPreviewSnapshot, BridgeError>;
    fn attach(&mut self, agent_id: &str) -> Result<BridgeAttachment, BridgeError>;
    fn detach(&mut self, agent_id: &str) -> Result<(), BridgeError>;
    fn steer(&mut self, req: SteerRequest) -> Result<BridgeCommandReceipt, BridgeError>;
    fn approve(
        &mut self,
        agent_id: &str,
        reply: ApprovalReply,
    ) -> Result<BridgeCommandReceipt, BridgeError>;
    fn cancel(&mut self, req: CancelRequest) -> Result<BridgeCommandReceipt, BridgeError>;
    fn resume(&mut self, req: ResumeRequest) -> Result<BridgeCommandReceipt, BridgeError>;
}

#[derive(Debug, Clone)]
struct BridgedAgentState {
    agent_id: String,
    phase: BridgeLifecyclePhase,
    status: AgentStatus,
    seen: bool,
    last_sequence: u64,
    negotiated_protocol_version: u16,
    active_turn_id: Option<String>,
    session_ref: Option<String>,
    attachment_id: Option<String>,
    preview_lines: VecDeque<String>,
    pending_approval: Option<PendingBridgeApproval>,
    command_log: VecDeque<String>,
    updated_ms: u64,
}

impl BridgedAgentState {
    fn record_command(&mut self, line: &str) {
        if self.command_log.len() >= MAX_BRIDGE_COMMAND_LOG {
            self.command_log.pop_front();
        }
        self.command_log.push_back(line.to_owned());
    }
}

/// Bounded local/in-memory [`HeadlessAgentBridge`] v1 controller.
pub struct HeadlessAgentBridge {
    sessions: HashMap<String, BridgedAgentState>,
    transport: Box<dyn BridgeTransport>,
    next_attachment_seq: u64,
}

impl Default for HeadlessAgentBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessAgentBridge {
    pub fn new() -> Self {
        Self::with_transport(Box::new(InMemoryBridgeTransport::new(
            MAX_BRIDGE_COMMAND_LOG * 4,
        )))
    }

    pub fn with_transport(transport: Box<dyn BridgeTransport>) -> Self {
        Self {
            sessions: HashMap::new(),
            transport,
            next_attachment_seq: 1,
        }
    }

    pub fn register_agent(
        &mut self,
        agent_id: impl Into<String>,
        status: AgentStatus,
        session_ref: Option<String>,
        updated_ms: u64,
    ) {
        let agent_id = agent_id.into();
        let entry = self
            .sessions
            .entry(agent_id.clone())
            .or_insert_with(|| BridgedAgentState {
                agent_id,
                phase: BridgeLifecyclePhase::Discovered,
                status,
                seen: matches!(status, AgentStatus::Idle),
                last_sequence: 0,
                negotiated_protocol_version: PROTOCOL_VERSION,
                active_turn_id: None,
                session_ref: session_ref.clone(),
                attachment_id: None,
                preview_lines: VecDeque::new(),
                pending_approval: None,
                command_log: VecDeque::new(),
                updated_ms,
            });
        entry.status = status;
        if session_ref.is_some() {
            entry.session_ref = session_ref;
        }
        entry.updated_ms = entry.updated_ms.max(updated_ms);
    }

    pub fn set_phase(
        &mut self,
        agent_id: &str,
        phase: BridgeLifecyclePhase,
    ) -> Result<(), BridgeError> {
        let session = self.session_mut(agent_id)?;
        session.phase = phase;
        if matches!(
            phase,
            BridgeLifecyclePhase::Disconnected | BridgeLifecyclePhase::Reconnecting
        ) {
            session.status = AgentStatus::Disconnected;
        }
        Ok(())
    }

    pub fn record_stream_event(
        &mut self,
        agent_id: &str,
        sequence: u64,
        line: impl Into<String>,
        turn_id: Option<String>,
        updated_ms: u64,
    ) -> Result<(), BridgeError> {
        let session = self.session_mut(agent_id)?;
        session.last_sequence = session.last_sequence.max(sequence);
        if session.preview_lines.len() >= MAX_BRIDGE_PREVIEW_LINES {
            session.preview_lines.pop_front();
        }
        session.preview_lines.push_back(line.into());
        if turn_id.is_some() {
            session.active_turn_id = turn_id;
        }
        if matches!(
            session.phase,
            BridgeLifecyclePhase::Bound | BridgeLifecyclePhase::Resuming
        ) {
            session.phase = BridgeLifecyclePhase::Streaming;
        }
        session.updated_ms = session.updated_ms.max(updated_ms);
        Ok(())
    }

    pub fn set_pending_approval(
        &mut self,
        agent_id: &str,
        approval: PendingBridgeApproval,
    ) -> Result<(), BridgeError> {
        let session = self.session_mut(agent_id)?;
        session.pending_approval = Some(approval);
        session.status = AgentStatus::WaitingApproval;
        session.seen = false;
        Ok(())
    }

    pub fn command_log(&self, agent_id: &str) -> Option<Vec<String>> {
        self.sessions
            .get(agent_id)
            .map(|s| s.command_log.iter().cloned().collect())
    }

    pub fn phase(&self, agent_id: &str) -> Option<BridgeLifecyclePhase> {
        self.sessions.get(agent_id).map(|s| s.phase)
    }

    pub fn mark_seen(&mut self, agent_id: &str) -> bool {
        self.sessions
            .get_mut(agent_id)
            .map(|s| s.seen = true)
            .is_some()
    }

    fn session(&self, agent_id: &str) -> Result<&BridgedAgentState, BridgeError> {
        self.sessions
            .get(agent_id)
            .ok_or_else(|| BridgeError::AgentNotFound(agent_id.to_owned()))
    }

    fn session_mut(&mut self, agent_id: &str) -> Result<&mut BridgedAgentState, BridgeError> {
        self.sessions
            .get_mut(agent_id)
            .ok_or_else(|| BridgeError::AgentNotFound(agent_id.to_owned()))
    }

    fn dispatch_command(
        &mut self,
        agent_id: &str,
        action: &'static str,
        wire_jsonl: String,
        require_live: bool,
        after: impl FnOnce(&mut BridgedAgentState),
    ) -> Result<BridgeCommandReceipt, BridgeError> {
        let session = self.session(agent_id)?;
        if require_live
            && matches!(
                session.phase,
                BridgeLifecyclePhase::Disconnected | BridgeLifecyclePhase::Reconnecting
            )
        {
            return Err(BridgeError::InvalidState {
                agent_id: session.agent_id.clone(),
                phase: session.phase,
                action,
            });
        }
        self.transport.send_jsonl(agent_id, &wire_jsonl)?;
        let session = self.session_mut(agent_id)?;
        session.record_command(&wire_jsonl);
        after(session);
        Ok(BridgeCommandReceipt {
            agent_id: agent_id.to_owned(),
            command_type: action.to_owned(),
            wire_jsonl,
            phase: session.phase,
        })
    }
}

impl AgentBridge for HeadlessAgentBridge {
    fn peek(&self, agent_id: &str) -> Result<AgentPreviewSnapshot, BridgeError> {
        let s = self.session(agent_id)?;
        Ok(AgentPreviewSnapshot {
            agent_id: s.agent_id.clone(),
            phase: s.phase,
            status: s.status,
            attention: AttentionState::from_status(s.status, s.seen),
            last_sequence: s.last_sequence,
            active_turn_id: s.active_turn_id.clone(),
            recent_lines: s.preview_lines.iter().cloned().collect(),
            pending_approval: s.pending_approval.clone(),
            updated_ms: s.updated_ms,
        })
    }

    fn attach(&mut self, agent_id: &str) -> Result<BridgeAttachment, BridgeError> {
        let next_seq = self.next_attachment_seq;
        let s = self.session_mut(agent_id)?;
        let attachment_id = if let Some(existing) = &s.attachment_id {
            existing.clone()
        } else {
            let id = format!("att-{next_seq}");
            s.attachment_id = Some(id.clone());
            self.next_attachment_seq = next_seq.saturating_add(1);
            id
        };
        let s = self.session_mut(agent_id)?;
        if !matches!(
            s.phase,
            BridgeLifecyclePhase::Bound
                | BridgeLifecyclePhase::Resuming
                | BridgeLifecyclePhase::Streaming
        ) {
            s.phase = BridgeLifecyclePhase::Bound;
            if s.status == AgentStatus::Disconnected {
                s.status = AgentStatus::Idle;
            }
        }
        s.seen = true;
        Ok(BridgeAttachment {
            agent_id: s.agent_id.clone(),
            attachment_id,
            phase: s.phase,
            last_sequence: s.last_sequence,
            negotiated_protocol_version: s.negotiated_protocol_version,
            session_ref: s.session_ref.clone(),
        })
    }

    fn detach(&mut self, agent_id: &str) -> Result<(), BridgeError> {
        let s = self.session_mut(agent_id)?;
        s.attachment_id = None;
        s.phase = BridgeLifecyclePhase::Disconnected;
        Ok(())
    }

    fn steer(&mut self, req: SteerRequest) -> Result<BridgeCommandReceipt, BridgeError> {
        let wire = build_steer_jsonl(&req)?;
        self.dispatch_command(&req.agent_id, "steer", wire, true, |s| {
            s.status = AgentStatus::Running;
        })
    }

    fn approve(
        &mut self,
        agent_id: &str,
        reply: ApprovalReply,
    ) -> Result<BridgeCommandReceipt, BridgeError> {
        let wire = build_approval_jsonl(&reply)?;
        let pending = self
            .session(agent_id)?
            .pending_approval
            .as_ref()
            .filter(|p| p.request_id == reply.request_id)
            .ok_or_else(|| BridgeError::ApprovalNotFound {
                agent_id: agent_id.to_owned(),
                request_id: reply.request_id.clone(),
            })?;
        if pending.stale_preview || pending.digest != reply.digest {
            return Err(BridgeError::StaleApprovalDigest {
                request_id: reply.request_id,
                expected: pending.digest.clone(),
                provided: reply.digest,
            });
        }
        let next_status = match reply.decision {
            ApprovalDecision::Allow => AgentStatus::Running,
            ApprovalDecision::Deny => AgentStatus::Idle,
        };
        self.dispatch_command(agent_id, "approval", wire, true, |s| {
            s.pending_approval = None;
            s.status = next_status;
        })
    }

    fn cancel(&mut self, req: CancelRequest) -> Result<BridgeCommandReceipt, BridgeError> {
        let wire = build_cancel_jsonl(&req)?;
        self.dispatch_command(&req.agent_id, "cancel", wire, true, |s| {
            s.pending_approval = None;
            s.status = AgentStatus::Idle;
        })
    }

    fn resume(&mut self, req: ResumeRequest) -> Result<BridgeCommandReceipt, BridgeError> {
        validate_wire_id(&req.agent_id, "agent_id")?;
        let wire = build_resume_jsonl(req.from_sequence, req.request_id.as_deref())?;
        self.dispatch_command(&req.agent_id, "resume", wire, false, |s| {
            s.phase = BridgeLifecyclePhase::Resuming;
            if req.from_sequence > 0 {
                s.last_sequence = s.last_sequence.max(req.from_sequence - 1);
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Bounded Filter / Sort AST (`herdr` §4.1 clean-room projection contract)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentField {
    Status,
    WorkspaceId,
    Host,
    Kind,
    Seen,
    Attention,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentViewContext {
    CurrentWorkspaceId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentFilterValue {
    Bool(bool),
    Context { context: AgentViewContext },
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AgentFilterExpr {
    All {
        items: Vec<AgentFilterExpr>,
    },
    Any {
        items: Vec<AgentFilterExpr>,
    },
    Not {
        item: Box<AgentFilterExpr>,
    },
    Eq {
        field: AgentField,
        value: AgentFilterValue,
    },
    In {
        field: AgentField,
        values: Vec<AgentFilterValue>,
    },
    Exists {
        field: AgentField,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortField {
    Attention,
    StateChangeSeq,
    Status,
    WorkspaceId,
    Host,
    Kind,
    Seen,
    Label,
    AgentId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SortSpec {
    pub field: SortField,
    pub direction: SortDirection,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentQueryContext {
    pub current_workspace_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentViewQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<AgentFilterExpr>,
    #[serde(default)]
    pub sort: Vec<SortSpec>,
}

impl AgentViewQuery {
    pub fn validate(&self) -> Result<(), QueryValidationError> {
        if let Some(label) = &self.label
            && label.chars().count() > MAX_QUERY_LABEL_CHARS
        {
            return Err(QueryValidationError::LabelTooLong {
                len: label.chars().count(),
                max: MAX_QUERY_LABEL_CHARS,
            });
        }
        if self.sort.len() > MAX_QUERY_SORT_FIELDS {
            return Err(QueryValidationError::MaxSortFieldsExceeded {
                count: self.sort.len(),
                max: MAX_QUERY_SORT_FIELDS,
            });
        }
        if let Some(expr) = &self.filter {
            validate_filter_expr(expr, 1, &mut 0)?;
        }
        Ok(())
    }

    pub fn matches(&self, entry: &AgentRegistryEntry, context: &AgentQueryContext) -> bool {
        self.filter
            .as_ref()
            .is_none_or(|expr| eval_filter_expr(expr, entry, context))
    }
}

fn validate_filter_value(
    field: AgentField,
    value: &AgentFilterValue,
) -> Result<(), QueryValidationError> {
    let valid = match (field, value) {
        (AgentField::Seen, AgentFilterValue::Bool(_)) => true,
        (AgentField::Seen, AgentFilterValue::Text(t)) => matches!(t.as_str(), "true" | "false"),
        (
            AgentField::WorkspaceId,
            AgentFilterValue::Context {
                context: AgentViewContext::CurrentWorkspaceId,
            },
        ) => true,
        (AgentField::Status, AgentFilterValue::Text(t)) => parse_agent_status(t).is_some(),
        (AgentField::Kind, AgentFilterValue::Text(t)) => parse_agent_kind(t).is_some(),
        (AgentField::Attention, AgentFilterValue::Text(t)) => AttentionState::parse(t).is_some(),
        (AgentField::WorkspaceId | AgentField::Host, AgentFilterValue::Text(_)) => true,
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(QueryValidationError::InvalidValue {
            field,
            value: format!("{value:?}"),
        })
    }
}

fn validate_filter_expr(
    expr: &AgentFilterExpr,
    depth: usize,
    nodes: &mut usize,
) -> Result<(), QueryValidationError> {
    if depth > MAX_QUERY_DEPTH {
        return Err(QueryValidationError::MaxDepthExceeded {
            depth,
            max: MAX_QUERY_DEPTH,
        });
    }
    *nodes += 1;
    if *nodes > MAX_QUERY_NODES {
        return Err(QueryValidationError::MaxNodesExceeded {
            nodes: *nodes,
            max: MAX_QUERY_NODES,
        });
    }
    match expr {
        AgentFilterExpr::All { items } | AgentFilterExpr::Any { items } => {
            for child in items {
                validate_filter_expr(child, depth + 1, nodes)?;
            }
        }
        AgentFilterExpr::Not { item } => validate_filter_expr(item, depth + 1, nodes)?,
        AgentFilterExpr::Eq { field, value } => validate_filter_value(*field, value)?,
        AgentFilterExpr::In { field, values } => {
            if values.len() > MAX_QUERY_IN_VALUES {
                return Err(QueryValidationError::MaxInValuesExceeded {
                    count: values.len(),
                    max: MAX_QUERY_IN_VALUES,
                });
            }
            for value in values {
                validate_filter_value(*field, value)?;
            }
        }
        AgentFilterExpr::Exists { .. } => {}
    }
    Ok(())
}

fn eval_filter_expr(
    expr: &AgentFilterExpr,
    entry: &AgentRegistryEntry,
    context: &AgentQueryContext,
) -> bool {
    match expr {
        AgentFilterExpr::All { items } => items.iter().all(|c| eval_filter_expr(c, entry, context)),
        AgentFilterExpr::Any { items } => items.iter().any(|c| eval_filter_expr(c, entry, context)),
        AgentFilterExpr::Not { item } => !eval_filter_expr(item, entry, context),
        AgentFilterExpr::Eq { field, value } => field_matches(*field, value, entry, context),
        AgentFilterExpr::In { field, values } => values
            .iter()
            .any(|v| field_matches(*field, v, entry, context)),
        AgentFilterExpr::Exists { field } => match field {
            AgentField::WorkspaceId => !entry.workspace_id.is_empty(),
            AgentField::Host => !entry.node.host.is_empty(),
            _ => true,
        },
    }
}

fn field_matches(
    field: AgentField,
    value: &AgentFilterValue,
    entry: &AgentRegistryEntry,
    context: &AgentQueryContext,
) -> bool {
    match (field, value) {
        (AgentField::Status, AgentFilterValue::Text(t)) => {
            parse_agent_status(t) == Some(entry.node.status)
        }
        (AgentField::WorkspaceId, AgentFilterValue::Text(t)) => entry.workspace_id == *t,
        (
            AgentField::WorkspaceId,
            AgentFilterValue::Context {
                context: AgentViewContext::CurrentWorkspaceId,
            },
        ) => context
            .current_workspace_id
            .as_deref()
            .is_some_and(|cur| entry.workspace_id == cur),
        (AgentField::Host, AgentFilterValue::Text(t)) => entry.node.host == *t,
        (AgentField::Kind, AgentFilterValue::Text(t)) => {
            parse_agent_kind(t) == Some(entry.node.kind)
        }
        (AgentField::Seen, AgentFilterValue::Bool(b)) => entry.is_seen() == *b,
        (AgentField::Seen, AgentFilterValue::Text(t)) => {
            matches!(
                (t.as_str(), entry.is_seen()),
                ("true", true) | ("false", false)
            )
        }
        (AgentField::Attention, AgentFilterValue::Text(t)) => {
            AttentionState::parse(t) == Some(entry.attention())
        }
        _ => false,
    }
}

fn parse_agent_status(text: &str) -> Option<AgentStatus> {
    match text.trim().to_ascii_lowercase().as_str() {
        "running" => Some(AgentStatus::Running),
        "idle" => Some(AgentStatus::Idle),
        "waiting_approval" => Some(AgentStatus::WaitingApproval),
        "green" => Some(AgentStatus::Green),
        "red" => Some(AgentStatus::Red),
        "disconnected" => Some(AgentStatus::Disconnected),
        _ => None,
    }
}

fn parse_agent_kind(text: &str) -> Option<AgentKind> {
    match text.trim().to_ascii_lowercase().as_str() {
        "zenpi_headless" => Some(AgentKind::ZenpiHeadless),
        "zenterm_job" => Some(AgentKind::ZentermJob),
        "claude" => Some(AgentKind::Claude),
        "codex" => Some(AgentKind::Codex),
        "shell" => Some(AgentKind::Shell),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 2,000+ Agent Host Registry Index & Bounded Window Projection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRegistryEntry {
    pub node: AgentNodeDto,
    pub workspace_id: String,
    pub last_state_change_seq: u64,
    pub completion_seq: u64,
    pub seen_completion_seq: u64,
    pub last_event_seq: u64,
}

impl AgentRegistryEntry {
    pub const fn is_seen(&self) -> bool {
        self.completion_seq <= self.seen_completion_seq
    }

    pub const fn attention(&self) -> AttentionState {
        AttentionState::from_status(self.node.status, self.is_seen())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWindowProjection {
    pub snapshot: AgentGraphSnapshot,
    pub offset: usize,
    pub limit: usize,
    pub total_agents: usize,
    pub filtered_agents: usize,
    pub truncated: bool,
    pub cross_window_edges: usize,
    pub has_cross_window_edges: bool,
    pub global_attention: AttentionCounts,
}

/// Host-side registry indexing 2,000+ live agents with O(1) lookup, incremental
/// global attention counters, workspace groupings, and bounded window projections.
#[derive(Debug, Clone, Default)]
pub struct AgentRegistry {
    records: HashMap<String, AgentRegistryEntry>,
    workspaces: BTreeMap<String, BTreeSet<String>>,
    edges: BTreeMap<(String, String, AgentEdgeKind), AgentEdgeDto>,
    counts: AttentionCounts,
    next_state_change_seq: u64,
}

impl AgentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, agent_id: &str) -> Option<&AgentRegistryEntry> {
        self.records.get(agent_id)
    }

    pub fn attention_counts(&self) -> AttentionCounts {
        self.counts
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_state_change_seq = self.next_state_change_seq.saturating_add(1);
        self.next_state_change_seq
    }

    pub fn upsert_agent(
        &mut self,
        workspace_id: impl Into<String>,
        node: AgentNodeDto,
    ) -> &AgentRegistryEntry {
        self.upsert_agent_internal(workspace_id.into(), node, None)
    }

    pub fn upsert_agent_with_seen(
        &mut self,
        workspace_id: impl Into<String>,
        node: AgentNodeDto,
        seen: bool,
    ) -> &AgentRegistryEntry {
        self.upsert_agent_internal(workspace_id.into(), node, Some(seen))
    }

    fn upsert_agent_internal(
        &mut self,
        workspace_id: String,
        node: AgentNodeDto,
        explicit_seen: Option<bool>,
    ) -> &AgentRegistryEntry {
        let id = node.id.clone();
        if let Some(prev) = self.records.get(&id).cloned() {
            let mut last_seq = prev.last_state_change_seq;
            let mut comp_seq = prev.completion_seq;
            let mut seen_seq = prev.seen_completion_seq;
            if node.status != prev.node.status {
                last_seq = self.bump_seq();
                if matches!(node.status, AgentStatus::Green | AgentStatus::Idle)
                    && matches!(
                        prev.node.status,
                        AgentStatus::Running | AgentStatus::WaitingApproval | AgentStatus::Red
                    )
                {
                    comp_seq = last_seq;
                }
            }
            if let Some(seen) = explicit_seen {
                if seen {
                    seen_seq = comp_seq.max(seen_seq);
                } else {
                    if comp_seq == 0 {
                        last_seq = self.bump_seq();
                        comp_seq = last_seq;
                    }
                    seen_seq = comp_seq.saturating_sub(1);
                }
            }
            if prev.workspace_id != workspace_id {
                self.remove_from_workspace(&prev.workspace_id, &id);
                self.workspaces
                    .entry(workspace_id.clone())
                    .or_default()
                    .insert(id.clone());
            }
            let entry = AgentRegistryEntry {
                node,
                workspace_id,
                last_state_change_seq: last_seq,
                completion_seq: comp_seq,
                seen_completion_seq: seen_seq,
                last_event_seq: prev.last_event_seq,
            };
            self.counts.transition(prev.attention(), entry.attention());
            self.records.insert(id.clone(), entry);
        } else {
            let seq = self.bump_seq();
            let (completion_seq, seen_completion_seq) = match explicit_seen {
                Some(true) => (seq, seq),
                Some(false) => (seq, 0),
                None if node.status == AgentStatus::Green => (seq, 0),
                None => (0, 0),
            };
            let entry = AgentRegistryEntry {
                node,
                workspace_id: workspace_id.clone(),
                last_state_change_seq: seq,
                completion_seq,
                seen_completion_seq,
                last_event_seq: 0,
            };
            self.counts.increment(entry.attention());
            self.workspaces
                .entry(workspace_id)
                .or_default()
                .insert(id.clone());
            self.records.insert(id.clone(), entry);
        }
        self.records.get(&id).expect("just inserted")
    }

    fn remove_from_workspace(&mut self, workspace_id: &str, agent_id: &str) {
        if let Some(set) = self.workspaces.get_mut(workspace_id) {
            set.remove(agent_id);
            if set.is_empty() {
                self.workspaces.remove(workspace_id);
            }
        }
    }

    pub fn record_event_seq(&mut self, agent_id: &str, event_seq: u64) -> bool {
        self.records
            .get_mut(agent_id)
            .map(|e| e.last_event_seq = e.last_event_seq.max(event_seq))
            .is_some()
    }

    pub fn mark_seen(&mut self, agent_id: &str) -> bool {
        let Some(entry) = self.records.get_mut(agent_id) else {
            return false;
        };
        let prev = entry.attention();
        entry.seen_completion_seq = entry.completion_seq.max(entry.seen_completion_seq);
        let next = entry.attention();
        self.counts.transition(prev, next);
        true
    }

    pub fn mark_unseen(&mut self, agent_id: &str) -> bool {
        let needs_seq = self.records.get(agent_id).map(|e| e.completion_seq == 0);
        let Some(needs_seq) = needs_seq else {
            return false;
        };
        let seq = needs_seq.then(|| self.bump_seq());
        let entry = self.records.get_mut(agent_id).expect("checked");
        let prev = entry.attention();
        if let Some(seq) = seq {
            entry.last_state_change_seq = seq;
            entry.completion_seq = seq;
        }
        entry.seen_completion_seq = entry.completion_seq.saturating_sub(1);
        let next = entry.attention();
        self.counts.transition(prev, next);
        true
    }

    pub fn remove_agent(&mut self, agent_id: &str) -> Option<AgentRegistryEntry> {
        let removed = self.records.remove(agent_id)?;
        self.counts.decrement(removed.attention());
        self.remove_from_workspace(&removed.workspace_id, agent_id);
        self.edges
            .retain(|(from, to, _), _| from != agent_id && to != agent_id);
        Some(removed)
    }

    pub fn upsert_edge(&mut self, edge: AgentEdgeDto) {
        if edge.from.is_empty() || edge.to.is_empty() || edge.from == edge.to {
            return;
        }
        let key = (edge.from.clone(), edge.to.clone(), edge.kind);
        self.edges
            .entry(key)
            .and_modify(|prev| {
                prev.pending_messages = prev.pending_messages.max(edge.pending_messages);
                if prev.label.is_empty() && !edge.label.is_empty() {
                    prev.label = edge.label.clone();
                }
            })
            .or_insert(edge);
    }

    pub fn workspace_ids(&self) -> Vec<&str> {
        self.workspaces.keys().map(String::as_str).collect()
    }

    pub fn agents_in_workspace(&self, workspace_id: &str) -> Vec<&AgentRegistryEntry> {
        let mut entries: Vec<&AgentRegistryEntry> = self
            .workspaces
            .get(workspace_id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.records.get(id))
            .collect();
        entries.sort_by(|a, b| default_attention_cmp(a, b));
        entries
    }

    pub fn workspace_attention(&self, workspace_id: &str) -> AttentionState {
        self.workspaces
            .get(workspace_id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.records.get(id))
            .map(AgentRegistryEntry::attention)
            .max()
            .unwrap_or(AttentionState::Unknown)
    }

    pub fn query(
        &self,
        query: &AgentViewQuery,
        context: &AgentQueryContext,
    ) -> Result<Vec<&AgentRegistryEntry>, QueryValidationError> {
        query.validate()?;
        let mut matched: Vec<&AgentRegistryEntry> = self
            .records
            .values()
            .filter(|e| query.matches(e, context))
            .collect();
        matched.sort_by(|a, b| {
            for spec in &query.sort {
                let ord = compare_by_sort_field(a, b, spec.field);
                let ord = match spec.direction {
                    SortDirection::Asc => ord,
                    SortDirection::Desc => ord.reverse(),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            default_attention_cmp(a, b)
        });
        Ok(matched)
    }

    pub fn project_window(
        &self,
        project_root: &str,
        generated_ms: u64,
        offset: usize,
        limit: usize,
    ) -> AgentWindowProjection {
        self.project_window_with_query(
            project_root,
            generated_ms,
            &AgentViewQuery::default(),
            &AgentQueryContext::default(),
            offset,
            limit,
        )
        .expect("default query is always valid")
    }

    pub fn project_window_with_query(
        &self,
        project_root: &str,
        generated_ms: u64,
        query: &AgentViewQuery,
        context: &AgentQueryContext,
        offset: usize,
        limit: usize,
    ) -> Result<AgentWindowProjection, QueryValidationError> {
        let matched = self.query(query, context)?;
        let total_agents = self.records.len();
        let filtered_agents = matched.len();
        let effective_limit = limit.min(MAX_GRAPH_NODES);
        let mut window_ids = BTreeSet::new();
        let mut agents = Vec::new();
        for entry in matched.into_iter().skip(offset).take(effective_limit) {
            window_ids.insert(entry.node.id.as_str());
            agents.push(entry.node.clone());
        }
        let mut edges = Vec::new();
        let mut cross_window_edges = 0usize;
        for edge in self.edges.values() {
            let from_in = window_ids.contains(edge.from.as_str());
            let to_in = window_ids.contains(edge.to.as_str());
            if from_in && to_in {
                if edges.len() < MAX_GRAPH_EDGES {
                    edges.push(edge.clone());
                }
            } else if from_in || to_in {
                cross_window_edges = cross_window_edges.saturating_add(1);
            }
        }
        Ok(AgentWindowProjection {
            truncated: agents.len() < filtered_agents,
            snapshot: AgentGraphSnapshot {
                schema_version: AGENT_GRAPH_SCHEMA_VERSION,
                project_root: project_root.to_owned(),
                generated_ms,
                agents,
                edges,
            },
            offset,
            limit: effective_limit,
            total_agents,
            filtered_agents,
            cross_window_edges,
            has_cross_window_edges: cross_window_edges > 0,
            global_attention: self.counts,
        })
    }
}

fn default_attention_cmp(a: &AgentRegistryEntry, b: &AgentRegistryEntry) -> Ordering {
    b.attention()
        .priority()
        .cmp(&a.attention().priority())
        .then_with(|| b.last_state_change_seq.cmp(&a.last_state_change_seq))
        .then_with(|| a.node.id.cmp(&b.node.id))
}

fn compare_by_sort_field(
    a: &AgentRegistryEntry,
    b: &AgentRegistryEntry,
    field: SortField,
) -> Ordering {
    match field {
        SortField::Attention => a.attention().priority().cmp(&b.attention().priority()),
        SortField::StateChangeSeq => a.last_state_change_seq.cmp(&b.last_state_change_seq),
        SortField::Status => a.node.status.as_str().cmp(b.node.status.as_str()),
        SortField::WorkspaceId => a.workspace_id.cmp(&b.workspace_id),
        SortField::Host => a.node.host.cmp(&b.node.host),
        SortField::Kind => a.node.kind.as_str().cmp(b.node.kind.as_str()),
        SortField::Seen => a.is_seen().cmp(&b.is_seen()),
        SortField::Label => a.node.label.cmp(&b.node.label),
        SortField::AgentId => a.node.id.cmp(&b.node.id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Command, StdioRequest};
    use crate::synergy::agent_graph::{AgentRuntimeMode, parse_agent_graph_bytes, to_json_bytes};

    fn make_node(id: &str, host: &str, kind: AgentKind, status: AgentStatus) -> AgentNodeDto {
        AgentNodeDto {
            id: id.into(),
            label: id.into(),
            kind,
            runtime_mode: AgentRuntimeMode::Headless,
            host: host.into(),
            cwd: "/workspace".into(),
            worktree: "main".into(),
            status,
            attention: u32::from(matches!(
                status,
                AgentStatus::WaitingApproval | AgentStatus::Red
            )),
            heartbeat_ms: 100,
            session_ref: Some(format!("sess-{id}")),
            ..Default::default()
        }
    }

    fn parse_cmd(jsonl: &str) -> Command {
        serde_json::from_str::<StdioRequest>(jsonl.trim())
            .unwrap()
            .into_command()
            .unwrap()
    }

    #[test]
    fn headless_agent_bridge_end_to_end_lifecycle_and_wire_protocol_parity() {
        let mut bridge = HeadlessAgentBridge::new();
        bridge.register_agent(
            "agent-1",
            AgentStatus::Running,
            Some("sess-1".into()),
            1_000,
        );
        assert_eq!(
            bridge.phase("agent-1"),
            Some(BridgeLifecyclePhase::Discovered)
        );
        assert_eq!(
            bridge.peek("agent-1").unwrap().attention,
            AttentionState::Working
        );

        let att = bridge.attach("agent-1").unwrap();
        assert_eq!(
            (att.phase, att.negotiated_protocol_version),
            (BridgeLifecyclePhase::Bound, PROTOCOL_VERSION)
        );
        bridge
            .record_stream_event(
                "agent-1",
                41,
                "running tests...",
                Some("turn-1".into()),
                1_010,
            )
            .unwrap();
        assert_eq!(
            bridge.phase("agent-1"),
            Some(BridgeLifecyclePhase::Streaming)
        );

        let steer = bridge
            .steer(SteerRequest {
                agent_id: "agent-1".into(),
                text: "focus on bridge tests".into(),
                expected_turn_id: Some("turn-1".into()),
                request_id: Some("req-steer-1".into()),
            })
            .unwrap();
        assert!(steer.wire_jsonl.ends_with('\n'));
        assert_eq!(
            parse_cmd(&steer.wire_jsonl),
            Command::Steer {
                text: "focus on bridge tests".into(),
                expected_turn_id: Some("turn-1".into())
            }
        );

        bridge
            .set_pending_approval(
                "agent-1",
                PendingBridgeApproval {
                    request_id: "apr-9".into(),
                    digest: "deadbeef01".into(),
                    tool: "edit_file".into(),
                    summary: "patch bridge.rs".into(),
                    stale_preview: false,
                },
            )
            .unwrap();
        assert_eq!(
            bridge.peek("agent-1").unwrap().attention,
            AttentionState::Blocked
        );
        assert!(matches!(
            bridge.approve(
                "agent-1",
                ApprovalReply {
                    request_id: "apr-9".into(),
                    digest: "wrong".into(),
                    decision: ApprovalDecision::Allow,
                    remember: false,
                    note: None,
                }
            ),
            Err(BridgeError::StaleApprovalDigest { .. })
        ));
        let ok_ap = bridge
            .approve(
                "agent-1",
                ApprovalReply {
                    request_id: "apr-9".into(),
                    digest: "deadbeef01".into(),
                    decision: ApprovalDecision::Deny,
                    remember: false,
                    note: Some("wait for review".into()),
                },
            )
            .unwrap();
        assert_eq!(
            parse_cmd(&ok_ap.wire_jsonl),
            Command::Approve {
                approval_id: "apr-9".into(),
                decision: ApprovalDecision::Deny,
                remember: false
            }
        );
        assert!(ok_ap.wire_jsonl.contains("\"note\":\"wait for review\""));

        let cancel = bridge
            .cancel(CancelRequest {
                agent_id: "agent-1".into(),
                target_id: "turn-1".into(),
                request_id: Some("req-cancel-1".into()),
                reason: Some("operator abort".into()),
            })
            .unwrap();
        assert_eq!(
            parse_cmd(&cancel.wire_jsonl),
            Command::Cancel {
                target_id: "turn-1".into()
            }
        );

        bridge
            .set_phase("agent-1", BridgeLifecyclePhase::Disconnected)
            .unwrap();
        assert!(matches!(
            bridge.steer(SteerRequest {
                agent_id: "agent-1".into(),
                text: "ping".into(),
                expected_turn_id: None,
                request_id: None
            }),
            Err(BridgeError::InvalidState { .. })
        ));

        let resume = bridge
            .resume(ResumeRequest {
                agent_id: "agent-1".into(),
                from_sequence: 42,
                request_id: None,
            })
            .unwrap();
        assert_eq!(
            resume.wire_jsonl,
            "{\"type\":\"resume\",\"from_sequence\":42}\n"
        );
        assert_eq!(resume.phase, BridgeLifecyclePhase::Resuming);
        assert_eq!(
            parse_cmd(&build_resume_jsonl(42, Some("req-resume-1")).unwrap()),
            Command::Resume {
                path: None,
                from_sequence: Some(42)
            }
        );
        bridge
            .record_stream_event("agent-1", 42, "resumed!", None, 1_020)
            .unwrap();
        assert_eq!(
            bridge.phase("agent-1"),
            Some(BridgeLifecyclePhase::Streaming)
        );
        assert_eq!(bridge.command_log("agent-1").unwrap().len(), 4);
    }

    #[test]
    fn agent_registry_indexes_2400_agents_tracks_seen_and_projects_bounded_windows() {
        let mut reg = AgentRegistry::new();
        for i in 0..2_400_usize {
            let status = [
                AgentStatus::WaitingApproval,
                AgentStatus::Green,
                AgentStatus::Running,
                AgentStatus::Idle,
                AgentStatus::Disconnected,
            ][i % 5];
            let host = if i % 4 == 0 { "gpu-1" } else { "local" };
            reg.upsert_agent(
                format!("ws-{}", i % 8),
                make_node(
                    &format!("ag-{i:04}"),
                    host,
                    AgentKind::ZenpiHeadless,
                    status,
                ),
            );
        }
        assert_eq!(reg.len(), 2_400);
        assert!(reg.get("ag-2399").is_some());
        let c = reg.attention_counts();
        assert_eq!(
            (
                c.total,
                c.blocked,
                c.done_unseen,
                c.working,
                c.idle_seen,
                c.unknown
            ),
            (2_400, 480, 480, 480, 480, 480)
        );

        assert_eq!(
            reg.get("ag-0001").unwrap().attention(),
            AttentionState::DoneUnseen
        );
        assert!(reg.mark_seen("ag-0001"));
        assert_eq!(
            reg.get("ag-0001").unwrap().attention(),
            AttentionState::IdleSeen
        );
        assert_eq!(
            (
                reg.attention_counts().done_unseen,
                reg.attention_counts().idle_seen
            ),
            (479, 481)
        );

        reg.upsert_agent(
            "ws-2",
            make_node(
                "ag-0002",
                "local",
                AgentKind::ZenpiHeadless,
                AgentStatus::Green,
            ),
        );
        assert_eq!(
            reg.get("ag-0002").unwrap().attention(),
            AttentionState::DoneUnseen
        );
        assert_eq!(
            (
                reg.attention_counts().done_unseen,
                reg.attention_counts().working
            ),
            (480, 479)
        );

        reg.upsert_edge(AgentEdgeDto {
            from: "ag-2395".into(),
            to: "ag-2390".into(),
            kind: AgentEdgeKind::Spawn,
            ..Default::default()
        });
        reg.upsert_edge(AgentEdgeDto {
            from: "ag-2395".into(),
            to: "ag-0004".into(),
            kind: AgentEdgeKind::Handoff,
            pending_messages: 1,
            ..Default::default()
        });

        let win0 = reg.project_window("/repo", 9_999, 0, 200);
        assert_eq!(
            (
                win0.total_agents,
                win0.filtered_agents,
                win0.snapshot.agents.len()
            ),
            (2_400, 2_400, 200)
        );
        assert!(win0.truncated && win0.has_cross_window_edges);
        assert_eq!(
            (
                win0.snapshot.agents[0].id.as_str(),
                win0.snapshot.edges.len(),
                win0.cross_window_edges
            ),
            ("ag-2395", 1, 1)
        );

        let clamped = reg.project_window("/repo", 9_999, 0, 5_000);
        assert_eq!(clamped.snapshot.agents.len(), MAX_GRAPH_NODES);
        assert_eq!(
            parse_agent_graph_bytes(&to_json_bytes(&clamped.snapshot).unwrap()).unwrap(),
            clamped.snapshot
        );

        let tail = reg.project_window("/repo", 9_999, 2_200, 250);
        assert_eq!(tail.snapshot.agents.len(), 200);
        assert!(tail.snapshot.agents.iter().any(|a| a.id == "ag-0004"));
    }

    #[test]
    fn bounded_filter_sort_ast_evaluates_and_enforces_hard_limits() {
        let mut reg = AgentRegistry::new();
        reg.upsert_agent(
            "ws-a",
            make_node(
                "a1",
                "gpu-1",
                AgentKind::ZenpiHeadless,
                AgentStatus::WaitingApproval,
            ),
        );
        reg.upsert_agent_with_seen(
            "ws-a",
            make_node("a2", "gpu-1", AgentKind::Claude, AgentStatus::Green),
            false,
        );
        reg.upsert_agent_with_seen(
            "ws-b",
            make_node("b1", "local", AgentKind::Codex, AgentStatus::Idle),
            true,
        );

        let query = AgentViewQuery {
            label: Some("needs-review".into()),
            filter: Some(AgentFilterExpr::All {
                items: vec![
                    AgentFilterExpr::Eq {
                        field: AgentField::WorkspaceId,
                        value: AgentFilterValue::Context {
                            context: AgentViewContext::CurrentWorkspaceId,
                        },
                    },
                    AgentFilterExpr::In {
                        field: AgentField::Attention,
                        values: vec![
                            AgentFilterValue::Text("blocked".into()),
                            AgentFilterValue::Text("done".into()),
                        ],
                    },
                    AgentFilterExpr::Not {
                        item: Box::new(AgentFilterExpr::Eq {
                            field: AgentField::Host,
                            value: AgentFilterValue::Text("local".into()),
                        }),
                    },
                ],
            }),
            sort: vec![SortSpec {
                field: SortField::AgentId,
                direction: SortDirection::Asc,
            }],
        };
        let ctx = AgentQueryContext {
            current_workspace_id: Some("ws-a".into()),
        };
        let proj = reg
            .project_window_with_query("/repo", 1, &query, &ctx, 0, 50)
            .unwrap();
        let ids: Vec<&str> = proj.snapshot.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(
            (proj.total_agents, proj.filtered_agents, proj.truncated),
            (3, 2, false)
        );
        assert_eq!(ids, vec!["a1", "a2"]);

        let unseen = AgentViewQuery {
            filter: Some(AgentFilterExpr::Eq {
                field: AgentField::Seen,
                value: AgentFilterValue::Bool(false),
            }),
            ..Default::default()
        };
        assert_eq!(
            reg.query(&unseen, &ctx)
                .unwrap()
                .iter()
                .map(|e| e.node.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a2"]
        );
        assert_eq!(
            (
                reg.workspace_attention("ws-a"),
                reg.workspace_attention("ws-b")
            ),
            (AttentionState::Blocked, AttentionState::IdleSeen)
        );

        let mut deep = AgentFilterExpr::Exists {
            field: AgentField::Host,
        };
        for _ in 0..MAX_QUERY_DEPTH {
            deep = AgentFilterExpr::Not {
                item: Box::new(deep),
            };
        }
        assert!(matches!(
            AgentViewQuery {
                filter: Some(deep),
                ..Default::default()
            }
            .validate(),
            Err(QueryValidationError::MaxDepthExceeded { .. })
        ));
        let wide = AgentFilterExpr::All {
            items: (0..MAX_QUERY_NODES)
                .map(|_| AgentFilterExpr::Exists {
                    field: AgentField::Host,
                })
                .collect(),
        };
        assert!(matches!(
            AgentViewQuery {
                filter: Some(wide),
                ..Default::default()
            }
            .validate(),
            Err(QueryValidationError::MaxNodesExceeded { .. })
        ));
        let big_in = AgentFilterExpr::In {
            field: AgentField::Host,
            values: (0..=MAX_QUERY_IN_VALUES)
                .map(|i| AgentFilterValue::Text(format!("h-{i}")))
                .collect(),
        };
        assert!(matches!(
            AgentViewQuery {
                filter: Some(big_in),
                ..Default::default()
            }
            .validate(),
            Err(QueryValidationError::MaxInValuesExceeded { .. })
        ));
        let big_sort = AgentViewQuery {
            sort: vec![
                SortSpec {
                    field: SortField::Attention,
                    direction: SortDirection::Desc
                };
                MAX_QUERY_SORT_FIELDS + 1
            ],
            ..Default::default()
        };
        assert!(matches!(
            big_sort.validate(),
            Err(QueryValidationError::MaxSortFieldsExceeded { .. })
        ));
        let bad_ctx = AgentViewQuery {
            filter: Some(AgentFilterExpr::Eq {
                field: AgentField::Host,
                value: AgentFilterValue::Context {
                    context: AgentViewContext::CurrentWorkspaceId,
                },
            }),
            ..Default::default()
        };
        assert!(matches!(
            bad_ctx.validate(),
            Err(QueryValidationError::InvalidValue { .. })
        ));
    }
}
