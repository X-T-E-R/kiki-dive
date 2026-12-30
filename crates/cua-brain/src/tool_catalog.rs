//! Single-source-of-truth Form B custom tool catalog (`DiveToolCatalog`),
//! typed message/artifact schemas, frozen capability views, and Skydive
//! schema-node projection (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §2, §5, §6).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use divekit_contract::ExecutionEpoch;
use kiki_dive_contract::{ArtifactKind, DeliverySeverity, EffectiveDelivery};
use futures::future::BoxFuture;
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Donor zenpi hard bounds (`Z/src/tools.rs:32-38,525-546`).
pub const MAX_TOOL_NAME_BYTES: usize = 64;
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 1_024;
pub const MAX_TOOL_SCHEMA_BYTES: usize = 65_536;
pub const MAX_TOOL_CALL_ID_BYTES: usize = 128;

/// Upstream Skydive Realtime v1 hard cap on `session.tools` array length.
pub const MAX_SKYDIVE_SESSION_TOOLS: usize = 8;

pub const TOOL_SEND_USER_MESSAGE: &str = "send_user_message";
pub const TOOL_SEND_ARTIFACT: &str = "send_artifact";
pub const TOOL_SURFACE_MANAGE: &str = "surface_manage";
pub const TOOL_SURFACE_INPUT: &str = "surface_input";

/// Scene-aware slot priority profile for Skydive's 8-tool wire budget (§6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkydiveToolProfile {
    /// Standard single/multi-display desktop profile (preserves original priority order).
    #[default]
    DesktopDefault,
    /// Multi-surface mosaic profile: keeps `surface_manage`, `surface_input`,
    /// and host delivery tools inside the 8-slot wire budget ahead of per-device tools.
    SurfaceMosaic,
}

/// Deterministic wire-slot priority order for Skydive `session.tools` projection.
///
/// Lower tuple values win slots first when more than [`MAX_SKYDIVE_SESSION_TOOLS`]
/// tools are enabled simultaneously.
#[must_use]
pub fn skydive_tool_priority(name: &str) -> (u8, usize, &str) {
    skydive_tool_priority_for_profile(name, SkydiveToolProfile::DesktopDefault)
}

/// Scene-aware deterministic wire-slot priority order (`SKYDIVE_UNIVERSAL_SURFACE_MAPPING_63A.md` §6).
#[must_use]
/// Tools that manipulate unbound phone/remote devices directly outside a
/// [`SkydiveToolProfile::SurfaceMosaic`] scene binding. Excluded from
/// `SurfaceMosaic` projection so unbound tools cannot fill spare wire slots
/// and bypass per-tile `mode=observe` or domain ordering (M7).
pub fn is_unbound_mosaic_device_tool(name: &str) -> bool {
    matches!(
        name,
        "phone_devices"
            | "phone_screenshot"
            | "phone_tap"
            | "phone_swipe"
            | "phone_text"
            | "phone_keyevent"
            | "remote_targets"
            | "remote_observe"
            | "remote_action"
            | "remote_inspect"
            | "remote_takeover"
    )
}

pub fn skydive_tool_priority_for_profile(
    name: &str,
    profile: SkydiveToolProfile,
) -> (u8, usize, &str) {
    if profile == SkydiveToolProfile::SurfaceMosaic {
        const M1: &[&str] = &[
            TOOL_SURFACE_MANAGE,
            TOOL_SURFACE_INPUT,
            TOOL_SEND_USER_MESSAGE,
            TOOL_SEND_ARTIFACT,
        ];
        const M2: &[&str] = &["ego_run", "ego_status"];
        const M3: &[&str] = &["list_displays", "switch_display"];
        const M4: &[&str] = &[
            "window_query",
            "focus_app",
            "bind_target_window",
            "remote_targets",
            "remote_observe",
            "remote_action",
            "remote_inspect",
            "remote_takeover",
        ];
        const M5: &[&str] = &[
            "phone_devices",
            "phone_screenshot",
            "phone_tap",
            "phone_swipe",
            "phone_text",
            "phone_keyevent",
        ];
        if let Some(pos) = M1.iter().position(|t| *t == name) {
            return (1, pos, name);
        }
        if let Some(pos) = M2.iter().position(|t| *t == name) {
            return (2, pos, name);
        }
        if let Some(pos) = M3.iter().position(|t| *t == name) {
            return (3, pos, name);
        }
        if let Some(pos) = M4.iter().position(|t| *t == name) {
            return (4, pos, name);
        }
        if let Some(pos) = M5.iter().position(|t| *t == name) {
            return (5, pos, name);
        }
        return (6, 0, name);
    }

    const P1: &[&str] = &[TOOL_SEND_USER_MESSAGE, TOOL_SEND_ARTIFACT];
    const P2: &[&str] = &[
        "list_displays",
        "switch_display",
        "window_query",
        "focus_app",
        "bind_target_window",
    ];
    const P3: &[&str] = &["ego_run", "ego_status"];
    const P4: &[&str] = &[
        "remote_targets",
        "remote_observe",
        "remote_action",
        "remote_inspect",
        "remote_takeover",
    ];
    const P5: &[&str] = &[
        "phone_devices",
        "phone_screenshot",
        "phone_tap",
        "phone_swipe",
        "phone_text",
        "phone_keyevent",
    ];

    if let Some(pos) = P1.iter().position(|t| *t == name) {
        return (1, pos, name);
    }
    if let Some(pos) = P2.iter().position(|t| *t == name) {
        return (2, pos, name);
    }
    if let Some(pos) = P3.iter().position(|t| *t == name) {
        return (3, pos, name);
    }
    if let Some(pos) = P4.iter().position(|t| *t == name) {
        return (4, pos, name);
    }
    if let Some(pos) = P5.iter().position(|t| *t == name) {
        return (5, pos, name);
    }
    (6, 0, name)
}

/// Concurrency contract for a catalog entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolConcurrency {
    #[default]
    Sequential,
    ParallelReadOnly,
}

/// Target protocol surface for freezing a tool view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChannel {
    Zenpi,
    Skydive,
    GeminiLive,
    QwenOmni,
}

/// Capability requirement bit for catalog filtering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCapability {
    HostDelivery,
    ShellExecution,
    ClipboardRead,
    ClipboardWrite,
    WindowQuery,
}

/// Authoritative host acceptance receipt returned by [`DeliveryPort`].
///
/// Only the trusted delivery port constructs this receipt after local SQLite
/// commit; model output strings and arbitrary tool JSON carry zero control
/// authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedDelivery {
    pub id: String,
    pub wants_stop: bool,
}

/// Structured host-side tool error mapped to §2 error codes at the boundary.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    #[error("not authorized: {0}")]
    NotAuthorized(String),
    #[error("delivery closed: {0}")]
    Closed(String),
    #[error("delivery queue full: {0}")]
    QueueFull(String),
    #[error("store unavailable: {0}")]
    StoreUnavailable(String),
    #[error("call id conflict: {0}")]
    IdConflict(String),
    #[error("unknown outcome: {0}")]
    UnknownOutcome(String),
    #[error("tool not declared in active view: {0}")]
    NotDeclared(String),
    #[error("tool registration conflict: {0}")]
    RegistrationConflict(String),
    #[error("internal tool error: {0}")]
    Internal(String),
}

impl ToolError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidArguments(_) => "invalid_arguments",
            Self::NotAuthorized(_) => "not_authorized",
            Self::Closed(_) => "closed",
            Self::QueueFull(_) => "queue_full",
            Self::StoreUnavailable(_) => "store_unavailable",
            Self::IdConflict(_) => "id_conflict",
            Self::UnknownOutcome(_) => "unknown_outcome",
            Self::NotDeclared(_) => "not_declared",
            Self::RegistrationConflict(_) => "registration_conflict",
            Self::Internal(_) => "internal",
        }
    }
}

/// Canonical arguments for `send_user_message` (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendUserMessageArgs {
    /// Non-empty UTF-8 text for the user. Newlines are preserved.
    pub text: String,
    /// Set true when more work follows; omitted means false (final delivery).
    #[serde(default)]
    pub continue_work: bool,
    /// Message severity (`normal` or `alert`). Defaults to `normal`.
    #[serde(default)]
    pub severity: DeliverySeverity,
}

impl SendUserMessageArgs {
    pub fn validate(&self, max_text_bytes: usize) -> Result<(), ToolError> {
        validate_non_empty_text("text", &self.text, max_text_bytes)
    }
}

/// Canonical arguments for `send_artifact` (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendArtifactArgs {
    /// Non-empty card title shown in the user message window.
    pub title: String,
    /// Structured artifact kind (`code`, `markdown`, `diff`, `table`).
    pub kind: ArtifactKind,
    /// Raw verbatim artifact content; indentation and line endings are preserved.
    pub content: String,
    /// Optional syntax language tag for `code` or `diff`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

impl SendArtifactArgs {
    pub fn validate(
        &self,
        max_title_bytes: usize,
        max_artifact_bytes: usize,
    ) -> Result<(), ToolError> {
        validate_non_empty_text("title", &self.title, max_title_bytes)?;
        validate_non_empty_text("content", &self.content, max_artifact_bytes)?;
        if let Some(lang) = &self.language {
            if lang.contains('\0') || lang.len() > 64 {
                return Err(ToolError::InvalidArguments(
                    "language must not contain NUL or exceed 64 bytes".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Resolves the effective byte budget for user message/artifact text.
///
/// - `0` means unlimited (`None`).
/// - Any positive byte budget `n` is respected verbatim (`Some(n)`) with no
///   non-monotonic jump between `4096` and `4097`.
#[must_use]
pub const fn effective_text_byte_limit(configured: usize) -> Option<usize> {
    if configured == 0 {
        None
    } else {
        Some(configured)
    }
}

fn validate_non_empty_text(
    field: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), ToolError> {
    if value.contains('\0') {
        return Err(ToolError::InvalidArguments(format!(
            "{field} must not contain NUL bytes"
        )));
    }
    if value.trim().is_empty() {
        return Err(ToolError::InvalidArguments(format!(
            "{field} must not be empty or whitespace-only"
        )));
    }
    if let Some(limit) = effective_text_byte_limit(max_bytes)
        && value.len() > limit
    {
        return Err(ToolError::InvalidArguments(format!(
            "{field} exceeds maximum byte budget ({} > {limit})",
            value.len()
        )));
    }
    Ok(())
}

/// Trusted host-side delivery port attached only to root sessions.
pub trait DeliveryPort: Send + Sync {
    fn submit_user_message<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: SendUserMessageArgs,
    ) -> BoxFuture<'a, Result<AcceptedDelivery, ToolError>>;

    fn submit_artifact<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: SendArtifactArgs,
    ) -> BoxFuture<'a, Result<AcceptedDelivery, ToolError>>;
}

/// Read-only host-constructed context passed into each tool invocation.
#[derive(Clone)]
pub struct InvocationScope {
    pub session_id: String,
    pub task_id: String,
    pub input_segment_id: String,
    pub call_key: String,
    pub channel: ToolChannel,
    pub epoch: ExecutionEpoch,
    pub is_root_session: bool,
    pub granted_capabilities: BTreeSet<ToolCapability>,
    pub delivery_config: EffectiveDelivery,
    pub cancellation: CancellationToken,
    pub delivery_port: Option<Arc<dyn DeliveryPort>>,
    /// One-shot host-private slot populated only by trusted delivery tools upon
    /// real admission success (for zenpi `ToolInvocation` turn-conclusion voting).
    delivery_receipt: Arc<Mutex<Option<AcceptedDelivery>>>,
    /// Optional live revocation callback checked immediately before execution.
    live_revoked: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl InvocationScope {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: impl Into<String>,
        task_id: impl Into<String>,
        input_segment_id: impl Into<String>,
        call_key: impl Into<String>,
        channel: ToolChannel,
        epoch: ExecutionEpoch,
        is_root_session: bool,
        granted_capabilities: BTreeSet<ToolCapability>,
        delivery_config: EffectiveDelivery,
        cancellation: CancellationToken,
        delivery_port: Option<Arc<dyn DeliveryPort>>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            task_id: task_id.into(),
            input_segment_id: input_segment_id.into(),
            call_key: call_key.into(),
            channel,
            epoch,
            is_root_session,
            granted_capabilities,
            delivery_config,
            cancellation,
            delivery_port,
            delivery_receipt: Arc::new(Mutex::new(None)),
            live_revoked: None,
        }
    }

    pub fn with_live_revocation_check(
        mut self,
        check: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        self.live_revoked = Some(check);
        self
    }

    pub fn is_revoked(&self) -> bool {
        self.cancellation.is_cancelled()
            || self.live_revoked.as_ref().is_some_and(|check| (check)())
    }

    pub fn has_capability(&self, cap: ToolCapability) -> bool {
        self.granted_capabilities.contains(&cap)
    }

    /// Host-internal write-once receipt recorder used only by trusted delivery tools.
    pub(crate) fn record_delivery_receipt(&self, receipt: AcceptedDelivery) {
        let mut slot = self
            .delivery_receipt
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(receipt);
        }
    }

    /// Read the authoritative delivery receipt produced by this invocation, if any.
    pub fn take_delivery_receipt(&self) -> Option<AcceptedDelivery> {
        self.delivery_receipt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }
}

/// Narrow executable contract for one Form B custom tool.
pub trait DiveTool: Send + Sync {
    /// Canonical `{ name, description, parameters }` JSON declaration.
    fn declaration(&self) -> &Value;

    fn invoke<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>>;
}

/// Catalog entry pairing a [`DiveTool`] with host capability & channel metadata.
pub struct ToolEntry {
    pub tool: Arc<dyn DiveTool>,
    pub required_capabilities: BTreeSet<ToolCapability>,
    pub supported_channels: BTreeSet<ToolChannel>,
    pub root_session_only: bool,
    pub concurrency: ToolConcurrency,
}

impl ToolEntry {
    pub fn name(&self) -> Result<&str, ToolError> {
        self.tool
            .declaration()
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| ToolError::InvalidArguments("tool declaration missing non-empty name".into()))
    }
}

/// Filter applied to [`DiveToolCatalog`] to construct a [`FrozenToolView`].
#[derive(Clone, Debug)]
pub struct ViewFilter {
    pub channel: ToolChannel,
    pub device_capabilities: BTreeSet<ToolCapability>,
    pub user_grants: BTreeSet<ToolCapability>,
    pub is_root_session: bool,
}

/// Single-source ordered registry of Form B custom tools.
#[derive(Default)]
pub struct DiveToolCatalog(BTreeMap<String, Arc<ToolEntry>>);

impl DiveToolCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a catalog pre-populated with the built-in `send_user_message` and
    /// `send_artifact` tools.
    pub fn with_builtin_delivery() -> Result<Self, ToolError> {
        let mut catalog = Self::new();
        catalog.register_all(vec![
            builtin_send_user_message_entry(),
            builtin_send_artifact_entry(),
        ])?;
        Ok(catalog)
    }

    fn validate_entry(entry: &ToolEntry) -> Result<String, ToolError> {
        let decl = entry.tool.declaration();
        let name = entry.name()?;
        if name.len() > MAX_TOOL_NAME_BYTES
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Err(ToolError::InvalidArguments(format!(
                "invalid tool name '{name}' (max {MAX_TOOL_NAME_BYTES} bytes, ASCII identifier)"
            )));
        }
        let desc = decl
            .get("description")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ToolError::InvalidArguments(format!("tool '{name}' missing string description"))
            })?;
        if desc.trim().is_empty() || desc.len() > MAX_TOOL_DESCRIPTION_BYTES {
            return Err(ToolError::InvalidArguments(format!(
                "tool '{name}' description must be 1..={MAX_TOOL_DESCRIPTION_BYTES} bytes"
            )));
        }
        let params = decl.get("parameters").ok_or_else(|| {
            ToolError::InvalidArguments(format!("tool '{name}' missing parameters schema"))
        })?;
        let schema_bytes = serde_json::to_vec(params)
            .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
        if schema_bytes.len() > MAX_TOOL_SCHEMA_BYTES {
            return Err(ToolError::InvalidArguments(format!(
                "tool '{name}' schema exceeds {MAX_TOOL_SCHEMA_BYTES} bytes"
            )));
        }
        Ok(name.to_owned())
    }

    /// Register one tool. Fails on duplicate name without overwriting.
    pub fn register(&mut self, entry: ToolEntry) -> Result<(), ToolError> {
        let name = Self::validate_entry(&entry)?;
        if self.0.contains_key(&name) {
            return Err(ToolError::RegistrationConflict(format!(
                "duplicate tool registration '{name}'"
            )));
        }
        self.0.insert(name, Arc::new(entry));
        Ok(())
    }

    /// Atomically register a batch of tools: any conflict or invalid entry
    /// rejects the entire batch without mutating the catalog.
    pub fn register_all(&mut self, entries: Vec<ToolEntry>) -> Result<(), ToolError> {
        let mut staged = BTreeMap::new();
        for entry in entries {
            let name = Self::validate_entry(&entry)?;
            if self.0.contains_key(&name) || staged.contains_key(&name) {
                return Err(ToolError::RegistrationConflict(format!(
                    "duplicate tool registration '{name}'"
                )));
            }
            staged.insert(name, Arc::new(entry));
        }
        self.0.extend(staged);
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }

    /// Freeze an immutable protocol/capability-filtered view:
    /// `device_capabilities ∩ user_grants ∩ caller_identity ∩ channel`.
    pub fn freeze_view(&self, filter: &ViewFilter) -> FrozenToolView {
        let mut entries = BTreeMap::new();
        for (name, entry) in &self.0 {
            if !entry.supported_channels.contains(&filter.channel) {
                continue;
            }
            if entry.root_session_only && !filter.is_root_session {
                continue;
            }
            let allowed = entry.required_capabilities.iter().all(|cap| {
                filter.device_capabilities.contains(cap) && filter.user_grants.contains(cap)
            });
            if !allowed {
                continue;
            }
            entries.insert(name.clone(), Arc::clone(entry));
        }
        FrozenToolView {
            channel: filter.channel,
            entries,
        }
    }
}

/// Immutable per-session/handshake view of declared tools.
#[derive(Clone)]
pub struct FrozenToolView {
    channel: ToolChannel,
    entries: BTreeMap<String, Arc<ToolEntry>>,
}

/// Result of projecting a [`FrozenToolView`] into Skydive `session.tools`.
#[derive(Clone, Debug, PartialEq)]
pub struct SkydiveToolProjection {
    pub tools: Vec<Value>,
    pub hidden: Vec<(String, String)>,
}

impl FrozenToolView {
    pub fn channel(&self) -> ToolChannel {
        self.channel
    }

    pub fn names(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    pub fn contains(&self, wire_name: &str) -> bool {
        self.entries.contains_key(wire_name)
    }

    pub fn declarations(&self) -> Vec<Value> {
        self.entries
            .values()
            .map(|entry| entry.tool.declaration().clone())
            .collect()
    }

    pub fn concurrency_of(&self, wire_name: &str) -> Option<ToolConcurrency> {
        self.entries.get(wire_name).map(|entry| entry.concurrency)
    }

    /// Narrow the frozen view to the intersection with server-confirmed tool names
    /// (e.g. `session.created.session.tools` in Skydive).
    pub fn intersect_confirmed<'a, I>(&self, confirmed_names: I) -> Self
    where
        I: IntoIterator<Item = &'a str>,
    {
        let confirmed: BTreeSet<&str> = confirmed_names.into_iter().collect();
        let entries = self
            .entries
            .iter()
            .filter(|(name, _)| confirmed.contains(name.as_str()))
            .map(|(name, entry)| (name.clone(), Arc::clone(entry)))
            .collect();
        Self {
            channel: self.channel,
            entries,
        }
    }

    /// Invoke a tool strictly by exact name from this frozen view, re-checking
    /// live revocation and capability grants immediately before execution.
    pub async fn invoke(
        &self,
        wire_name: &str,
        scope: &InvocationScope,
        args: Value,
    ) -> Result<Value, ToolError> {
        let entry = self
            .entries
            .get(wire_name)
            .ok_or_else(|| ToolError::NotDeclared(wire_name.to_owned()))?;
        if scope.is_revoked() {
            return Err(ToolError::Closed(
                "invocation rejected: session or capability revoked".into(),
            ));
        }
        if entry.root_session_only && !scope.is_root_session {
            return Err(ToolError::NotAuthorized(format!(
                "tool '{wire_name}' is restricted to root sessions"
            )));
        }
        for cap in &entry.required_capabilities {
            if !scope.has_capability(*cap) {
                return Err(ToolError::NotAuthorized(format!(
                    "missing required capability {cap:?} for tool '{wire_name}'"
                )));
            }
        }
        entry.tool.invoke(scope, args).await
    }

    /// Project this frozen view into flat Skydive `session.tools` declarations
    /// (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §6 line 352).
    ///
    /// - Preserves any property literally named `"enum"` while recognizing
    ///   JSON Schema `enum` keywords on schema nodes.
    /// - Folds `enum` literals (JSON-escaped in declaration order) into the node's
    ///   `description` without discarding its existing description.
    /// - Strips `additionalProperties: false`, `default`, `$schema`, `title`.
    /// - Hides tools with dynamic-map `additionalProperties: { ... }`, recursive
    ///   `$ref`, `oneOf`/`anyOf`/`allOf`, or nested object/array params when
    ///   `!allow_nested`, recording the reason in `hidden`.
    /// - Never drops `required` fields.
    /// - Enforces the upstream Skydive [`MAX_SKYDIVE_SESSION_TOOLS`] (8) wire cap
    ///   in deterministic [`skydive_tool_priority`] order, recording overflow tools
    ///   in `hidden`.
    pub fn project_for_skydive(&self, allow_nested: bool) -> SkydiveToolProjection {
        self.project_for_skydive_with_profile(allow_nested, SkydiveToolProfile::DesktopDefault)
    }

    /// Scene-aware Skydive projection honoring [`SkydiveToolProfile`] so mosaic
    /// sessions keep `surface_manage` + `surface_input` + delivery tools inside
    /// the 8-slot wire cap ahead of legacy per-device desktop/phone tools (§6).
    pub fn project_for_skydive_with_profile(
        &self,
        allow_nested: bool,
        profile: SkydiveToolProfile,
    ) -> SkydiveToolProjection {
        let mut candidates: Vec<(String, Value)> = Vec::new();
        let mut hidden = Vec::new();
        for (name, entry) in &self.entries {
            if profile == SkydiveToolProfile::SurfaceMosaic && is_unbound_mosaic_device_tool(name) {
                hidden.push((
                    name.clone(),
                    "superseded by surface_manage/surface_input in SurfaceMosaic mode".into(),
                ));
                continue;
            }
            let decl = entry.tool.declaration();
            let Some(description) = decl.get("description").and_then(Value::as_str) else {
                hidden.push((name.clone(), "missing description".into()));
                continue;
            };
            let Some(params) = decl.get("parameters") else {
                hidden.push((name.clone(), "missing parameters".into()));
                continue;
            };
            match project_skydive_schema_node(params, 0, allow_nested) {
                Ok(projected_params) => {
                    candidates.push((
                        name.clone(),
                        json!({
                            "type": "function",
                            "name": name,
                            "description": description,
                            "parameters": projected_params,
                        }),
                    ));
                }
                Err(reason) => {
                    hidden.push((name.clone(), reason));
                }
            }
        }
        candidates.sort_by(|(a, _), (b, _)| {
            skydive_tool_priority_for_profile(a, profile)
                .cmp(&skydive_tool_priority_for_profile(b, profile))
        });
        let mut tools = Vec::with_capacity(candidates.len().min(MAX_SKYDIVE_SESSION_TOOLS));
        for (idx, (name, tool)) in candidates.into_iter().enumerate() {
            if idx < MAX_SKYDIVE_SESSION_TOOLS {
                tools.push(tool);
            } else {
                hidden.push((
                    name,
                    format!(
                        "exceeded Skydive session.tools wire limit ({MAX_SKYDIVE_SESSION_TOOLS})"
                    ),
                ));
            }
        }
        SkydiveToolProjection { tools, hidden }
    }
}

fn project_skydive_schema_node(
    node: &Value,
    depth: usize,
    allow_nested: bool,
) -> Result<Value, String> {
    let Some(obj) = node.as_object() else {
        return Err("schema node must be a JSON object".into());
    };
    if obj.contains_key("$ref") {
        return Err("recursive or external $ref is not expressible in Skydive schema".into());
    }
    for combiner in ["oneOf", "anyOf", "allOf"] {
        if obj.contains_key(combiner) {
            return Err(format!("schema combiner '{combiner}' is unsupported in Skydive"));
        }
    }
    if let Some(ap) = obj.get("additionalProperties") {
        if ap.is_object() {
            return Err("dynamic map additionalProperties schema is unsupported in Skydive".into());
        }
    }

    // Handle `type: ["string", "null"]` nullable representation generated by schemars 1.x.
    let node_type = match obj.get("type") {
        Some(Value::String(t)) => Some(t.as_str()),
        Some(Value::Array(arr)) => {
            let non_null: Vec<&str> = arr
                .iter()
                .filter_map(Value::as_str)
                .filter(|t| *t != "null")
                .collect();
            if non_null.len() == 1 {
                Some(non_null[0])
            } else {
                return Err("multi-type union schema is unsupported in Skydive".into());
            }
        }
        None => None,
        Some(_) => return Err("invalid schema type field".into()),
    };

    if depth > 0 && !allow_nested && matches!(node_type, Some("object" | "array")) {
        return Err(format!(
            "nested {node_type:?} parameter requires explicit nested-profile capability"
        ));
    }

    let mut out = Map::new();
    if let Some(t) = node_type {
        out.insert("type".into(), Value::String(t.to_owned()));
    }

    // Upstream Skydive Realtime forbids `"description"` on root `parameters` (`depth == 0`);
    // only `type`, `properties`, and `required` are permitted at the root schema object.
    if depth > 0 {
        let mut desc = obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        // Fold schema-keyword `enum` literals into description (JSON-escaped, declaration order).
        if let Some(enum_vals) = obj.get("enum") {
            let Some(arr) = enum_vals.as_array() else {
                return Err("enum keyword must be an array".into());
            };
            if arr.is_empty() {
                return Err("enum keyword must not be empty".into());
            }
            let encoded: Vec<String> = arr
                .iter()
                .map(|v| serde_json::to_string(v).unwrap_or_else(|_| v.to_string()))
                .collect();
            let enum_note = format!("Allowed values: {}.", encoded.join(", "));
            if desc.is_empty() {
                desc = enum_note;
            } else {
                desc = format!("{desc} {enum_note}");
            }
        }

        if let Some(default_val) = obj.get("default") {
            let default_note = format!(
                "Default: {}.",
                serde_json::to_string(default_val).unwrap_or_else(|_| default_val.to_string())
            );
            if desc.is_empty() {
                desc = default_note;
            } else {
                desc = format!("{desc} {default_note}");
            }
        }

        if !desc.is_empty() {
            out.insert("description".into(), Value::String(desc));
        }
    }

    // Traverse `properties` map without touching property names (even if a property is literally named `"enum"`).
    if let Some(props) = obj.get("properties") {
        let Some(props_obj) = props.as_object() else {
            return Err("properties must be an object".into());
        };
        let mut projected_props = Map::new();
        for (prop_name, prop_schema) in props_obj {
            let projected_prop =
                project_skydive_schema_node(prop_schema, depth + 1, allow_nested)?;
            projected_props.insert(prop_name.clone(), projected_prop);
        }
        out.insert("properties".into(), Value::Object(projected_props));
    }

    if let Some(items) = obj.get("items") {
        let projected_items = project_skydive_schema_node(items, depth + 1, allow_nested)?;
        out.insert("items".into(), projected_items);
    }

    // Preserve `required` verbatim; never drop required fields.
    if let Some(req) = obj.get("required") {
        out.insert("required".into(), req.clone());
    }

    Ok(Value::Object(out))
}

/// Inline `$defs` / `definitions` local references produced by `schemars` so
/// canonical tool parameter schemas are self-contained and unambiguous.
///
/// Only schema nodes are stripped of `$defs` / `definitions` / `$schema` / `title`;
/// property-name maps (`properties`, `patternProperties`, `dependentSchemas`) keep
/// every business field name verbatim (including `title`, `description`, `enum`, `$defs`).
fn inline_local_defs(root: Value) -> Value {
    let defs = root
        .get("$defs")
        .or_else(|| root.get("definitions"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    fn resolve_schema_node(node: Value, defs: &Map<String, Value>, depth: usize) -> Value {
        if depth > 16 {
            return node;
        }
        match node {
            Value::Object(mut map) => {
                if let Some(Value::String(ref_path)) = map.get("$ref").cloned() {
                    let target_name = ref_path
                        .strip_prefix("#/$defs/")
                        .or_else(|| ref_path.strip_prefix("#/definitions/"));
                    if let Some(name) = target_name {
                        if let Some(target) = defs.get(name) {
                            let mut resolved = resolve_schema_node(target.clone(), defs, depth + 1);
                            // Preserve outer description/default annotations attached beside $ref.
                            if let Value::Object(ref mut resolved_map) = resolved {
                                for key in ["description", "default"] {
                                    if let Some(v) = map.get(key) {
                                        resolved_map.insert(key.to_owned(), v.clone());
                                    }
                                }
                            }
                            return resolved;
                        }
                    }
                }
                map.remove("$defs");
                map.remove("definitions");
                map.remove("$schema");
                map.remove("title");

                // Dictionary-of-subschemas keywords: preserve every business property key
                // and only recurse on each property's subschema value.
                for dict_key in ["properties", "patternProperties", "dependentSchemas"] {
                    if let Some(Value::Object(prop_map)) = map.get_mut(dict_key) {
                        for (_, prop_schema) in prop_map.iter_mut() {
                            let taken = std::mem::take(prop_schema);
                            *prop_schema = resolve_schema_node(taken, defs, depth + 1);
                        }
                    }
                }

                // Single-subschema keywords:
                for sub_key in [
                    "items",
                    "additionalItems",
                    "contains",
                    "additionalProperties",
                    "propertyNames",
                    "not",
                    "if",
                    "then",
                    "else",
                ] {
                    if let Some(val) = map.get_mut(sub_key) {
                        if val.is_object() {
                            let taken = std::mem::take(val);
                            *val = resolve_schema_node(taken, defs, depth + 1);
                        }
                    }
                }

                // Array-of-subschemas keywords:
                for arr_key in ["prefixItems", "allOf", "anyOf", "oneOf"] {
                    if let Some(Value::Array(items)) = map.get_mut(arr_key) {
                        for item in items.iter_mut() {
                            let taken = std::mem::take(item);
                            *item = resolve_schema_node(taken, defs, depth + 1);
                        }
                    }
                }

                Value::Object(map)
            }
            other => other,
        }
    }

    resolve_schema_node(root, &defs, 0)
}

fn canonical_parameters_schema<T: JsonSchema>() -> Value {
    let raw = serde_json::to_value(schema_for!(T)).unwrap_or_else(|_| json!({"type": "object"}));
    inline_local_defs(raw)
}

/// Built-in `send_user_message` tool backed by the trusted [`DeliveryPort`].
pub struct SendUserMessageTool {
    declaration: Value,
}

impl Default for SendUserMessageTool {
    fn default() -> Self {
        Self::new()
    }
}

impl SendUserMessageTool {
    pub fn new() -> Self {
        let parameters = canonical_parameters_schema::<SendUserMessageArgs>();
        let declaration = json!({
            "name": TOOL_SEND_USER_MESSAGE,
            "description": "Deliver a user-facing message. Set continue_work=true for progress updates; omit or set false for a final response.",
            "parameters": parameters,
        });
        Self { declaration }
    }
}

impl DiveTool for SendUserMessageTool {
    fn declaration(&self) -> &Value {
        &self.declaration
    }

    fn invoke<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            if !scope.is_root_session {
                return Err(ToolError::NotAuthorized(
                    "send_user_message is only permitted in root sessions".into(),
                ));
            }
            let parsed: SendUserMessageArgs = serde_json::from_value(args)
                .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
            parsed.validate(scope.delivery_config.max_text_bytes)?;
            let port = scope.delivery_port.as_ref().ok_or_else(|| {
                ToolError::NotAuthorized("no trusted delivery port attached to session".into())
            })?;
            let receipt = port.submit_user_message(scope, parsed).await?;
            let id = receipt.id.clone();
            scope.record_delivery_receipt(receipt);
            Ok(json!({
                "accepted": true,
                "id": id,
            }))
        })
    }
}

/// Built-in `send_artifact` companion tool backed by the trusted [`DeliveryPort`].
pub struct SendArtifactTool {
    declaration: Value,
}

impl Default for SendArtifactTool {
    fn default() -> Self {
        Self::new()
    }
}

impl SendArtifactTool {
    pub fn new() -> Self {
        let parameters = canonical_parameters_schema::<SendArtifactArgs>();
        let declaration = json!({
            "name": TOOL_SEND_ARTIFACT,
            "description": "Attach a copyable structured artifact card (code, markdown, diff, or table) without reading its body aloud or concluding the turn.",
            "parameters": parameters,
        });
        Self { declaration }
    }
}

impl DiveTool for SendArtifactTool {
    fn declaration(&self) -> &Value {
        &self.declaration
    }

    fn invoke<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            if !scope.is_root_session {
                return Err(ToolError::NotAuthorized(
                    "send_artifact is only permitted in root sessions".into(),
                ));
            }
            let parsed: SendArtifactArgs = serde_json::from_value(args)
                .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
            parsed.validate(
                scope.delivery_config.max_text_bytes,
                scope.delivery_config.max_artifact_bytes,
            )?;
            let port = scope.delivery_port.as_ref().ok_or_else(|| {
                ToolError::NotAuthorized("no trusted delivery port attached to session".into())
            })?;
            let receipt = port.submit_artifact(scope, parsed).await?;
            let id = receipt.id.clone();
            scope.record_delivery_receipt(receipt);
            Ok(json!({
                "accepted": true,
                "id": id,
            }))
        })
    }
}

pub fn builtin_send_user_message_entry() -> ToolEntry {
    ToolEntry {
        tool: Arc::new(SendUserMessageTool::new()),
        required_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
        supported_channels: BTreeSet::from([
            ToolChannel::Zenpi,
            ToolChannel::Skydive,
            ToolChannel::GeminiLive,
            ToolChannel::QwenOmni,
        ]),
        root_session_only: true,
        concurrency: ToolConcurrency::Sequential,
    }
}

pub fn builtin_send_artifact_entry() -> ToolEntry {
    ToolEntry {
        tool: Arc::new(SendArtifactTool::new()),
        required_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
        supported_channels: BTreeSet::from([
            ToolChannel::Zenpi,
            ToolChannel::Skydive,
            ToolChannel::GeminiLive,
            ToolChannel::QwenOmni,
        ]),
        root_session_only: true,
        concurrency: ToolConcurrency::Sequential,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyDeliveryPort;

    impl DeliveryPort for DummyDeliveryPort {
        fn submit_user_message<'a>(
            &'a self,
            _scope: &'a InvocationScope,
            args: SendUserMessageArgs,
        ) -> BoxFuture<'a, Result<AcceptedDelivery, ToolError>> {
            Box::pin(async move {
                Ok(AcceptedDelivery {
                    id: "42".into(),
                    wants_stop: !args.continue_work,
                })
            })
        }

        fn submit_artifact<'a>(
            &'a self,
            _scope: &'a InvocationScope,
            _args: SendArtifactArgs,
        ) -> BoxFuture<'a, Result<AcceptedDelivery, ToolError>> {
            Box::pin(async move {
                Ok(AcceptedDelivery {
                    id: "43".into(),
                    wants_stop: false,
                })
            })
        }
    }

    struct CustomEnumPropTool {
        decl: Value,
    }

    impl DiveTool for CustomEnumPropTool {
        fn declaration(&self) -> &Value {
            &self.decl
        }

        fn invoke<'a>(
            &'a self,
            _scope: &'a InvocationScope,
            _args: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
    }

    #[test]
    fn duplicate_registration_fails_atomically() {
        let mut catalog = DiveToolCatalog::with_builtin_delivery().unwrap();
        assert_eq!(catalog.len(), 2);

        let extra = ToolEntry {
            tool: Arc::new(CustomEnumPropTool {
                decl: json!({
                    "name": "window_query",
                    "description": "Query visible windows.",
                    "parameters": { "type": "object", "properties": {} }
                }),
            }),
            required_capabilities: BTreeSet::new(),
            supported_channels: BTreeSet::from([ToolChannel::Zenpi]),
            root_session_only: false,
            concurrency: ToolConcurrency::ParallelReadOnly,
        };
        let err = catalog
            .register_all(vec![extra, builtin_send_user_message_entry()])
            .unwrap_err();
        assert_eq!(err.code(), "registration_conflict");
        // Atomic rollback: `window_query` was not added.
        assert_eq!(catalog.len(), 2);
    }

    #[test]
    fn skydive_projection_strips_keyword_enum_but_preserves_property_named_enum() {
        let mut catalog = DiveToolCatalog::with_builtin_delivery().unwrap();
        catalog
            .register(ToolEntry {
                tool: Arc::new(CustomEnumPropTool {
                    decl: json!({
                        "name": "probe_enum_prop",
                        "description": "Tool with a property literally named enum.",
                        "parameters": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "enum": {
                                    "type": "string",
                                    "enum": ["a\"b", "c"],
                                    "description": "Literal property."
                                }
                            },
                            "required": ["enum"]
                        }
                    }),
                }),
                required_capabilities: BTreeSet::new(),
                supported_channels: BTreeSet::from([ToolChannel::Skydive]),
                root_session_only: false,
                concurrency: ToolConcurrency::ParallelReadOnly,
            })
            .unwrap();
        catalog
            .register(ToolEntry {
                tool: Arc::new(CustomEnumPropTool {
                    decl: json!({
                        "name": "dynamic_map_tool",
                        "description": "Unsupported dynamic map.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "extra": {
                                    "type": "object",
                                    "additionalProperties": { "type": "string" }
                                }
                            }
                        }
                    }),
                }),
                required_capabilities: BTreeSet::new(),
                supported_channels: BTreeSet::from([ToolChannel::Skydive]),
                root_session_only: false,
                concurrency: ToolConcurrency::ParallelReadOnly,
            })
            .unwrap();

        let view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Skydive,
            device_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
            user_grants: BTreeSet::from([ToolCapability::HostDelivery]),
            is_root_session: true,
        });
        let projected = view.project_for_skydive(false);

        // `dynamic_map_tool` is hidden with reason; the other 3 are projected.
        assert_eq!(projected.hidden.len(), 1);
        assert_eq!(projected.hidden[0].0, "dynamic_map_tool");

        let probe = projected
            .tools
            .iter()
            .find(|t| t["name"] == "probe_enum_prop")
            .unwrap();
        assert_eq!(probe["type"], "function");
        // Property named `"enum"` is preserved; its inner `enum` keyword was folded into description.
        let enum_prop = &probe["parameters"]["properties"]["enum"];
        assert!(enum_prop.is_object());
        assert!(enum_prop.get("enum").is_none());
        let desc = enum_prop["description"].as_str().unwrap();
        assert!(desc.contains("Literal property."));
        assert!(desc.contains("\"a\\\"b\""));
        assert!(desc.contains("\"c\""));
        assert_eq!(probe["parameters"]["required"], json!(["enum"]));

        // `send_user_message` severity enum folded into description, required=["text"] kept.
        let send_msg = projected
            .tools
            .iter()
            .find(|t| t["name"] == TOOL_SEND_USER_MESSAGE)
            .unwrap();
        assert!(send_msg["parameters"]["properties"]["severity"].get("enum").is_none());
        let sev_desc = send_msg["parameters"]["properties"]["severity"]["description"]
            .as_str()
            .unwrap();
        assert!(sev_desc.contains("\"normal\""));
        assert!(sev_desc.contains("\"alert\""));
        assert_eq!(send_msg["parameters"]["required"], json!(["text"]));
    }

    #[tokio::test]
    async fn send_user_message_enforces_schema_root_session_and_returns_minimal_receipt() {
        let catalog = DiveToolCatalog::with_builtin_delivery().unwrap();
        let view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Zenpi,
            device_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
            user_grants: BTreeSet::from([ToolCapability::HostDelivery]),
            is_root_session: true,
        });

        let scope = InvocationScope::new(
            "sess-1",
            "task-1",
            "seg-1",
            "call-1",
            ToolChannel::Zenpi,
            ExecutionEpoch::default(),
            true,
            BTreeSet::from([ToolCapability::HostDelivery]),
            EffectiveDelivery::default(),
            CancellationToken::new(),
            Some(Arc::new(DummyDeliveryPort)),
        );

        // String `"false"` for boolean continue_work must fail.
        let bad_bool = view
            .invoke(
                TOOL_SEND_USER_MESSAGE,
                &scope,
                json!({"text": "hi", "continue_work": "false"}),
            )
            .await
            .unwrap_err();
        assert_eq!(bad_bool.code(), "invalid_arguments");

        // Extra unknown field must fail (`deny_unknown_fields`).
        let bad_extra = view
            .invoke(
                TOOL_SEND_USER_MESSAGE,
                &scope,
                json!({"text": "hi", "session_id": "forged"}),
            )
            .await
            .unwrap_err();
        assert_eq!(bad_extra.code(), "invalid_arguments");

        // Whitespace-only or NUL text rejected.
        assert_eq!(
            view.invoke(TOOL_SEND_USER_MESSAGE, &scope, json!({"text": "   \n\t"}))
                .await
                .unwrap_err()
                .code(),
            "invalid_arguments"
        );
        assert_eq!(
            view.invoke(TOOL_SEND_USER_MESSAGE, &scope, json!({"text": "a\0b"}))
                .await
                .unwrap_err()
                .code(),
            "invalid_arguments"
        );

        // Valid call returns strictly `{"accepted": true, "id": "42"}` and populates host receipt.
        let ok = view
            .invoke(TOOL_SEND_USER_MESSAGE, &scope, json!({"text": "完成"}))
            .await
            .unwrap();
        assert_eq!(ok, json!({"accepted": true, "id": "42"}));
        assert_eq!(
            scope.take_delivery_receipt(),
            Some(AcceptedDelivery {
                id: "42".into(),
                wants_stop: true,
            })
        );

        // Non-root scope cannot invoke even if handed a frozen view.
        let subagent_scope = InvocationScope::new(
            "sess-1",
            "task-1",
            "seg-1",
            "call-2",
            ToolChannel::Zenpi,
            ExecutionEpoch::default(),
            false,
            BTreeSet::from([ToolCapability::HostDelivery]),
            EffectiveDelivery::default(),
            CancellationToken::new(),
            Some(Arc::new(DummyDeliveryPort)),
        );
        let denied = view
            .invoke(TOOL_SEND_USER_MESSAGE, &subagent_scope, json!({"text": "hi"}))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), "not_authorized");
    }

    #[tokio::test]
    async fn send_artifact_declaration_preserves_title_property_and_validates_code_card() {
        let catalog = DiveToolCatalog::with_builtin_delivery().unwrap();
        let view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Zenpi,
            device_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
            user_grants: BTreeSet::from([ToolCapability::HostDelivery]),
            is_root_session: true,
        });

        let decls = view.declarations();
        let artifact_decl = decls
            .iter()
            .find(|d| d["name"] == TOOL_SEND_ARTIFACT)
            .expect("send_artifact declaration present in FrozenToolView");
        let params = &artifact_decl["parameters"];
        let props = params["properties"]
            .as_object()
            .expect("send_artifact parameters.properties is object");

        // Regression guard for B2 R2 finding: `inline_local_defs` must NOT strip
        // business property `properties.title` while removing schema-level `title`.
        for field in ["title", "kind", "content", "language"] {
            assert!(
                props.contains_key(field),
                "send_artifact schema missing properties.{field}: {params}"
            );
        }
        assert!(params.get("title").is_none(), "root schema title metadata stripped");
        assert!(params.get("$defs").is_none(), "local $defs inlined");

        let required: BTreeSet<&str> = params["required"]
            .as_array()
            .expect("required array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for req_field in ["title", "kind", "content"] {
            assert!(
                required.contains(req_field) && props.contains_key(req_field),
                "required field '{req_field}' must also exist in properties"
            );
        }

        // Also verify Skydive projection preserves `properties.title` and all required fields.
        let skydive_view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Skydive,
            device_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
            user_grants: BTreeSet::from([ToolCapability::HostDelivery]),
            is_root_session: true,
        });
        let projected = skydive_view.project_for_skydive(false);
        let skydive_art = projected
            .tools
            .iter()
            .find(|t| t["name"] == TOOL_SEND_ARTIFACT)
            .expect("send_artifact projected for Skydive");
        let skydive_props = skydive_art["parameters"]["properties"].as_object().unwrap();
        assert!(skydive_props.contains_key("title"));
        assert!(skydive_props.contains_key("kind"));
        assert!(skydive_props.contains_key("content"));
        assert!(skydive_props.contains_key("language"));

        // Also verify inline_local_defs preserves business properties literally named
        // `title`, `description`, `enum`, `$defs`, `$schema`.
        let exotic = inline_local_defs(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "OuterSchemaTitle",
            "type": "object",
            "$defs": {
                "Item": { "title": "InnerTitle", "type": "string" }
            },
            "properties": {
                "title": { "type": "string" },
                "description": { "$ref": "#/$defs/Item" },
                "enum": { "type": "string" },
                "$defs": { "type": "string" },
                "$schema": { "type": "string" }
            }
        }));
        let exotic_props = exotic["properties"].as_object().unwrap();
        for key in ["title", "description", "enum", "$defs", "$schema"] {
            assert!(
                exotic_props.contains_key(key),
                "business property '{key}' was erroneously stripped: {exotic}"
            );
        }
        assert_eq!(exotic_props["description"]["type"], "string");
        assert!(exotic_props["description"].get("title").is_none());

        // End-to-end invoke with valid `{title, kind: "code", content, language: "rust"}` succeeds!
        let scope = InvocationScope::new(
            "sess-1",
            "task-1",
            "seg-1",
            "call-art-1",
            ToolChannel::Zenpi,
            ExecutionEpoch(1),
            true,
            BTreeSet::from([ToolCapability::HostDelivery]),
            EffectiveDelivery::default(),
            CancellationToken::new(),
            Some(Arc::new(DummyDeliveryPort)),
        );
        let ok = view
            .invoke(
                TOOL_SEND_ARTIFACT,
                &scope,
                json!({
                    "title": "hello.rs",
                    "kind": "code",
                    "content": "fn main() {\n    println!(\"hi\");\n}",
                    "language": "rust"
                }),
            )
            .await
            .unwrap();
        assert_eq!(ok, json!({"accepted": true, "id": "43"}));
    }

    #[test]
    fn skydive_projection_omits_root_parameters_description_for_delivery_tools() {
        let catalog = DiveToolCatalog::with_builtin_delivery().unwrap();
        let view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Skydive,
            device_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
            user_grants: BTreeSet::from([ToolCapability::HostDelivery]),
            is_root_session: true,
        });
        let projected = view.project_for_skydive(false);
        assert_eq!(projected.tools.len(), 2);
        assert!(projected.hidden.is_empty());

        let allowed_root_keys: BTreeSet<&str> =
            BTreeSet::from(["type", "properties", "required"]);
        for name in [TOOL_SEND_USER_MESSAGE, TOOL_SEND_ARTIFACT] {
            let tool = projected
                .tools
                .iter()
                .find(|t| t["name"] == name)
                .unwrap_or_else(|| panic!("missing projected tool {name}"));
            let root_params = tool["parameters"]
                .as_object()
                .expect("parameters must be object");
            let root_keys: BTreeSet<&str> = root_params.keys().map(String::as_str).collect();
            assert!(
                root_keys.is_subset(&allowed_root_keys),
                "{name} root parameters contains unsupported keys: {root_keys:?} (params={root_params:?})"
            );
            assert!(
                !root_params.contains_key("description"),
                "{name} root parameters must not contain description"
            );
            // Property nodes (depth > 0) MUST keep their descriptions.
            let props = root_params["properties"].as_object().unwrap();
            assert!(
                props
                    .values()
                    .any(|p| p.get("description").and_then(Value::as_str).is_some_and(|d| !d.is_empty())),
                "{name} property nodes must preserve descriptions"
            );
        }
    }

    #[test]
    fn skydive_projection_enforces_eight_tool_priority_budget_and_records_hidden() {
        let mut catalog = DiveToolCatalog::with_builtin_delivery().unwrap();
        let extra_names = [
            "list_displays",
            "switch_display",
            "window_query",
            "focus_app",
            "bind_target_window",
            "ego_run",
            "ego_status",
            "remote_targets",
            "remote_observe",
            "remote_action",
            "remote_inspect",
            "remote_takeover",
            "phone_devices",
            "phone_screenshot",
            "phone_tap",
            "phone_swipe",
            "phone_text",
            "phone_keyevent",
        ];
        for name in extra_names {
            catalog
                .register(ToolEntry {
                    tool: Arc::new(CustomEnumPropTool {
                        decl: json!({
                            "name": name,
                            "description": format!("Synthetic tool {name}."),
                            "parameters": {
                                "type": "object",
                                "description": "Root doc comment that must be stripped.",
                                "properties": {
                                    "arg": { "type": "string", "description": "Property doc." }
                                }
                            }
                        }),
                    }),
                    required_capabilities: BTreeSet::new(),
                    supported_channels: BTreeSet::from([ToolChannel::Skydive]),
                    root_session_only: false,
                    concurrency: ToolConcurrency::ParallelReadOnly,
                })
                .unwrap();
        }
        assert_eq!(catalog.len(), 20);

        // Full 20-tool view must project strictly 8 highest-priority tools.
        let full_view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Skydive,
            device_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
            user_grants: BTreeSet::from([ToolCapability::HostDelivery]),
            is_root_session: true,
        });
        let projected = full_view.project_for_skydive(false);
        assert_eq!(projected.tools.len(), MAX_SKYDIVE_SESSION_TOOLS);
        let wire_names: Vec<&str> = projected
            .tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            wire_names,
            vec![
                "send_user_message",
                "send_artifact",
                "list_displays",
                "switch_display",
                "window_query",
                "focus_app",
                "bind_target_window",
                "ego_run",
            ]
        );
        assert_eq!(projected.hidden.len(), 12);
        for overflow in [
            "ego_status",
            "remote_targets",
            "remote_observe",
            "remote_action",
            "remote_inspect",
            "remote_takeover",
            "phone_devices",
            "phone_screenshot",
            "phone_tap",
            "phone_swipe",
            "phone_text",
            "phone_keyevent",
        ] {
            assert!(
                projected
                    .hidden
                    .iter()
                    .any(|(name, reason)| name == overflow && reason.contains("wire limit (8)")),
                "expected {overflow} in hidden overflow list: {:?}",
                projected.hidden
            );
        }

        // Disabling HostDelivery frees 2 slots, automatically promoting ego_status & remote_targets.
        let no_delivery_view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Skydive,
            device_capabilities: BTreeSet::new(),
            user_grants: BTreeSet::new(),
            is_root_session: true,
        });
        let no_delivery_projected = no_delivery_view.project_for_skydive(false);
        assert_eq!(no_delivery_projected.tools.len(), MAX_SKYDIVE_SESSION_TOOLS);
        let no_delivery_names: Vec<&str> = no_delivery_projected
            .tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            no_delivery_names,
            vec![
                "list_displays",
                "switch_display",
                "window_query",
                "focus_app",
                "bind_target_window",
                "ego_run",
                "ego_status",
                "remote_targets",
            ]
        );
    }

    #[test]
    fn skydive_surface_mosaic_profile_prioritizes_surface_tools_in_eight_slot_budget() {
        let mut catalog = DiveToolCatalog::with_builtin_delivery().unwrap();
        let all_extra = [
            "list_displays",
            "switch_display",
            "window_query",
            "focus_app",
            "bind_target_window",
            "ego_run",
            "ego_status",
            "remote_targets",
            "remote_observe",
            "remote_action",
            "phone_devices",
            "phone_screenshot",
            "phone_tap",
            "surface_manage",
            "surface_input",
        ];
        for name in all_extra {
            catalog
                .register(ToolEntry {
                    tool: Arc::new(CustomEnumPropTool {
                        decl: json!({
                            "name": name,
                            "description": format!("Synthetic tool {name}."),
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "arg": { "type": "string", "description": "Property doc." }
                                }
                            }
                        }),
                    }),
                    required_capabilities: BTreeSet::new(),
                    supported_channels: BTreeSet::from([ToolChannel::Skydive]),
                    root_session_only: false,
                    concurrency: ToolConcurrency::ParallelReadOnly,
                })
                .unwrap();
        }

        let full_view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Skydive,
            device_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
            user_grants: BTreeSet::from([ToolCapability::HostDelivery]),
            is_root_session: true,
        });
        let mosaic =
            full_view.project_for_skydive_with_profile(false, SkydiveToolProfile::SurfaceMosaic);
        assert!(mosaic.tools.len() <= MAX_SKYDIVE_SESSION_TOOLS);
        let mosaic_names: Vec<&str> = mosaic
            .tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            &mosaic_names[..4],
            &[
                "surface_manage",
                "surface_input",
                "send_user_message",
                "send_artifact",
            ]
        );
        // M7: Unbound phone_* / remote_* tools must NEVER sneak into spare mosaic wire slots.
        for forbidden in [
            "phone_devices",
            "phone_screenshot",
            "phone_tap",
            "remote_targets",
            "remote_observe",
            "remote_action",
        ] {
            assert!(
                !mosaic_names.contains(&forbidden),
                "unbound tool {forbidden} must be excluded from SurfaceMosaic projection: {mosaic_names:?}"
            );
        assert!(
                mosaic
                    .hidden
                    .iter()
                    .any(|(n, reason)| n == forbidden && reason.contains("SurfaceMosaic")),
                "expected {forbidden} to be recorded in hidden list"
            );
        }
    }

    #[test]
    fn r4_20_max_text_bytes_zero_is_unlimited_and_positive_limits_are_monotonic() {
        let payload_8k = "a".repeat(8 * 1024);
        let msg = SendUserMessageArgs {
            text: payload_8k.clone(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        };
        // 0 means unlimited directly in validate().
        msg.validate(0).expect("0 budget must be unlimited");
        // Monotonic positive limits: 4096 rejects 4097 bytes, 4097 accepts 4097 bytes (no 4096->256KiB inversion).
        let payload_4097 = "b".repeat(4097);
        let msg_4097 = SendUserMessageArgs {
            text: payload_4097,
            continue_work: false,
            severity: DeliverySeverity::Normal,
        };
        assert!(msg_4097.validate(4096).is_err());
        msg_4097.validate(4097).expect("4097 budget must accept 4097 bytes");
        assert_eq!(effective_text_byte_limit(0), None);
        assert_eq!(effective_text_byte_limit(4096), Some(4096));
        assert_eq!(effective_text_byte_limit(4097), Some(4097));

        let artifact = SendArtifactArgs {
            kind: ArtifactKind::Markdown,
            title: "Long report".into(),
            content: payload_8k,
            language: None,
        };
        artifact.validate(0, 0).expect("0 budgets must be unlimited for artifact");
    }
}
