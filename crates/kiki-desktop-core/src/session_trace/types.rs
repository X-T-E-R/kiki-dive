//! What the session record functions take and return.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListAgentSessionsParams {
    /// `"active"` (default), `"archived"`, or `"all"`.
    #[serde(default)]
    pub archived: Option<String>,
    /// Case-insensitive substring filter over title, preview, session_id, model, engine.
    #[serde(default)]
    pub query: Option<String>,
    /// Optional result cap (`None` or `Some(0)` returns all matching sessions).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionCounts {
    pub active: usize,
    pub archived: usize,
    pub total: usize,
}

/// How a session stands, by its latest turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// Something is writing its journal right now.
    Running,
    Completed,
    /// The user stopped it.
    Stopped,
    Error,
    /// The writer went away in the middle of something.
    Interrupted,
    /// The journal cannot be read; see [`SessionListItem::read_error`].
    Unreadable,
}

impl SessionStatus {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "进行中",
            Self::Completed => "已完成",
            Self::Stopped => "已停止",
            Self::Error => "执行出错",
            Self::Interrupted => "意外中断",
            Self::Unreadable => "无法读取",
        }
    }
}

/// How one action ended. Only [`ToolCallStatus::Error`] is a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Running,
    Succeeded,
    Error,
    /// The user stopped the task while it ran.
    Stopped,
    /// No result was ever recorded.
    Interrupted,
}

impl ToolCallStatus {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "进行中",
            Self::Succeeded => "已完成",
            Self::Error => "失败",
            Self::Stopped => "已中止",
            Self::Interrupted => "没有完成",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionListItem {
    pub session_id: String,
    pub file_name: String,
    pub file_path: String,
    /// `custom_title`, or `auto_title` without one.
    pub title: String,
    pub custom_title: Option<String>,
    /// Taken from the first thing the user asked.
    pub auto_title: String,
    pub preview_text: String,
    pub archived: bool,
    pub archived_at_ms: Option<u64>,
    pub pinned: bool,
    pub engine: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub status: SessionStatus,
    /// What could not be read, in words for the user. With a status other than
    /// [`SessionStatus::Unreadable`], the rest of the journal is shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_error: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub duration_ms: u64,
    /// How many times the user asked for something.
    pub turn_count: usize,
    pub tool_call_count: usize,
    pub image_count: usize,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub output_tokens: u64,
    pub file_bytes: u64,
    pub has_context_trace: bool,
    pub has_media: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionListResponse {
    pub sessions: Vec<SessionListItem>,
    pub counts: SessionCounts,
    pub run_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceToolSummary {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_summary: Option<String>,
    #[serde(default)]
    pub required_params: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextInjectionItem {
    pub index: usize,
    pub seq: u64,
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub body_captured: bool,
    #[serde(default)]
    pub truncated: bool,
    pub instructions_digest: Option<String>,
    pub system_prompt: Option<String>,
    pub tools_digest: Option<String>,
    pub tools: Vec<TraceToolSummary>,
    pub added_tools: Vec<String>,
    pub engine: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub context_turns: Option<usize>,
    pub shared_turns: Option<usize>,
    pub initial_observation: Option<Value>,
    /// True for the session's first context injection (`index == 0`).
    #[serde(rename = "isInitialContext", default)]
    pub is_initial_context: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MediaClickPoint {
    pub x: f64,
    pub y: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceMediaRef {
    pub media_id: String,
    pub rel_path: String,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub observation_id: Option<u64>,
    pub monitor_id: Option<String>,
    pub source: String,
    pub roi: Option<Value>,
    pub source_bounds: Option<Value>,
    pub turn_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub label: String,
    pub seq: u64,
    pub timestamp_ms: u64,
    pub available_on_disk: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist_error: Option<String>,
    /// Normalized click/drag target overlaid on pre-action frames.
    #[serde(rename = "clickPoint", default, skip_serializing_if = "Option::is_none")]
    pub click_point: Option<MediaClickPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClickPointOverlay {
    pub step_index: usize,
    pub op: String,
    pub x: f64,
    pub y: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_y: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub button: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TraceTokenUsage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TraceBlock {
    ContextInjection {
        id: String,
        seq: u64,
        timestamp_ms: u64,
        turn_id: Option<String>,
        injection_index: usize,
        body_captured: bool,
        #[serde(default)]
        truncated: bool,
        instructions_digest: Option<String>,
        tools_digest: Option<String>,
        tool_count: usize,
        added_tools: Vec<String>,
        engine: Option<String>,
        provider: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        context_turns: Option<usize>,
        shared_turns: Option<usize>,
        #[serde(rename = "isInitialContext", default)]
        is_initial_context: bool,
    },
    UserMessage {
        id: String,
        seq: u64,
        timestamp_ms: u64,
        turn_id: String,
        text: String,
        initial_observation: Option<Value>,
        initial_observation_summary: Option<String>,
        images: Vec<TraceMediaRef>,
    },
    Thinking {
        id: String,
        seq: u64,
        timestamp_ms: u64,
        turn_id: String,
        text: String,
        summary: String,
        reasoning_tokens: Option<u64>,
        duration_ms: Option<u64>,
        #[serde(default)]
        truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TraceTokenUsage>,
    },
    AssistantMessage {
        id: String,
        seq: u64,
        timestamp_ms: u64,
        turn_id: String,
        text: String,
        model: Option<String>,
        finish_reason: Option<String>,
        /// Why the reply ended early, when it did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_note: Option<String>,
        /// The reply was cut off at the length limit.
        #[serde(default)]
        truncated: bool,
        usage: Option<TraceTokenUsage>,
        ttft_ms: Option<u64>,
        elapsed_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        context_turns: Option<usize>,
        shared_turns: Option<usize>,
        has_tool_calls: bool,
    },
    ToolCall {
        id: String,
        seq: u64,
        timestamp_ms: u64,
        turn_id: String,
        call_id: String,
        tool_name: String,
        #[serde(rename = "summaryZh", default, skip_serializing_if = "Option::is_none")]
        summary_zh: Option<String>,
        arguments: Value,
        status: ToolCallStatus,
        is_error: bool,
        duration_ms: Option<u64>,
        output: Option<Value>,
        output_summary: Option<String>,
        authorization_decision: Option<String>,
        /// `authorization_decision` in words, when it is a known one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authorization_label: Option<String>,
        observation_id: Option<u64>,
        after_observation_id: Option<u64>,
        images: Vec<TraceMediaRef>,
        click_points: Vec<ClickPointOverlay>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TraceTokenUsage>,
    },
    VisionFrame {
        id: String,
        seq: u64,
        timestamp_ms: u64,
        turn_id: Option<String>,
        media: TraceMediaRef,
    },
    Notice {
        id: String,
        seq: u64,
        timestamp_ms: u64,
        turn_id: Option<String>,
        level: NoticeLevel,
        title: String,
        detail: Option<String>,
        event_type: String,
    },
}

impl TraceBlock {
    pub(super) fn seq(&self) -> u64 {
        match self {
            Self::ContextInjection { seq, .. }
            | Self::UserMessage { seq, .. }
            | Self::Thinking { seq, .. }
            | Self::AssistantMessage { seq, .. }
            | Self::ToolCall { seq, .. }
            | Self::VisionFrame { seq, .. }
            | Self::Notice { seq, .. } => *seq,
        }
    }

    pub(super) fn is_initial_context(&self) -> bool {
        matches!(
            self,
            Self::ContextInjection {
                injection_index: 0,
                ..
            }
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTraceDetail {
    pub summary: SessionListItem,
    pub context_injections: Vec<ContextInjectionItem>,
    pub timeline: Vec<TraceBlock>,
    pub media: Vec<TraceMediaRef>,
    pub raw_event_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMediaPayload {
    pub media_id: String,
    pub mime_type: String,
    pub data_url: String,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionSidecarMeta {
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_ms: Option<u64>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionMetaReceipt {
    pub session_id: String,
    pub archived: bool,
    pub archived_at_ms: Option<u64>,
    pub pinned: bool,
    pub custom_title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteSessionReceipt {
    pub deleted: bool,
    pub session_id: String,
}

/// The limits past which sessions are deleted. `0` turns a limit off. Pinned
/// and archived sessions are never deleted by them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionRetentionPolicyDto {
    pub enabled: bool,
    pub max_age_days: u32,
    pub max_sessions: usize,
    pub max_disk_mb: u64,
}

impl Default for SessionRetentionPolicyDto {
    fn default() -> Self {
        Self::from(&kiki_dive_runtime::config::SessionRetentionPolicy::default())
    }
}

impl From<&kiki_dive_runtime::config::SessionRetentionPolicy> for SessionRetentionPolicyDto {
    fn from(policy: &kiki_dive_runtime::config::SessionRetentionPolicy) -> Self {
        Self {
            enabled: policy.enabled,
            max_age_days: policy.max_age_days,
            max_sessions: policy.max_sessions,
            max_disk_mb: policy.max_disk_mb,
        }
    }
}

impl SessionRetentionPolicyDto {
    #[must_use]
    pub fn to_config(&self) -> kiki_dive_runtime::config::SessionRetentionPolicy {
        kiki_dive_runtime::config::SessionRetentionPolicy {
            enabled: self.enabled,
            max_age_days: self.max_age_days,
            max_sessions: self.max_sessions,
            max_disk_mb: self.max_disk_mb,
            protect_pinned: true,
        }
    }
}

/// What one cleanup pass deleted, or would delete in a dry run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionCleanupReport {
    pub dry_run: bool,
    pub deleted_sessions: usize,
    #[serde(default)]
    pub deleted_session_ids: Vec<String>,
    pub reclaimed_bytes: u64,
    pub skipped_pinned: usize,
    #[serde(default)]
    pub skipped_archived: usize,
    pub skipped_running: usize,
    /// Sessions whose journal could not be read. They are left alone.
    #[serde(default)]
    pub skipped_unreadable: usize,
    pub errors: Vec<String>,
}

/// Sessions to read again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionsChangedEvent {
    /// New ones, ones whose journal grew or ended, and ones the user renamed,
    /// archived or pinned.
    pub updated: Vec<String>,
    pub removed: Vec<String>,
}

impl SessionsChangedEvent {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.updated.is_empty() && self.removed.is_empty()
    }
}
