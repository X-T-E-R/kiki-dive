//! Engine-neutral turn execution, tool-host projection, vision slot, skill
//! loading, and streaming event boundary for `cua-brain`.
//!
//! Always compiled even when `--no-default-features` disables the optional
//! `zenpi` engine adapter. No `zenpi::*` types appear in any public signature.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use crate::catalog::{ResolvedRoute, SessionMeter, WireProtocol};
use crate::key_ref::KeyRefStore;
use crate::local_guard::LocalModePolicy;
use crate::routing::BrainError;
#[cfg(not(feature = "zenpi"))]
use crate::routing::normalize_reasoning_effort;
use crate::thinking::AdaptiveThinkingController;

/// Default byte ceiling for inline weak-model fallback text (63a §4/§5: 4 KiB).
pub const DEFAULT_MAX_FALLBACK_TEXT_BYTES: usize = 4 * 1024;
/// Default byte ceiling for inline weak-model fallback artifacts (63a §4/§5: 32 KiB).
pub const DEFAULT_MAX_ARTIFACT_BYTES: usize = 32 * 1024;
/// Marker that prefixes the configuration error raised when the user's per-task
/// spending cap is used up.
pub const SESSION_BUDGET_EXCEEDED: &str = "session_budget_exceeded";
/// Per-image token cap for ephemeral vision frames (63a §2.5.2).
pub const MAX_EPHEMERAL_IMAGE_TOKENS: u64 = 1_024;

// ---------------------------------------------------------------------------
// Neutral ToolHost / Delivery / Fallback / Context contracts
// ---------------------------------------------------------------------------

/// Side-effect classification for tools projected from the host catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSideEffect {
    ReadOnly,
    WorkspaceWrite,
    CommandExecution,
    HostDelivery,
}

/// Concurrency mode for executing tools within a batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionMode {
    Sequential,
    Parallel,
}

/// Engine-neutral tool definition projected from the host catalog.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub side_effect: ToolSideEffect,
}

impl ToolDefinition {
    pub fn validate(&self) -> Result<(), ToolError> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(ToolError::InvalidDefinition(
                "tool name must be non-empty".into(),
            ));
        }
        if name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
        {
            return Err(ToolError::InvalidDefinition(format!(
                "invalid tool name `{}`",
                self.name
            )));
        }
        if self.description.trim().is_empty() {
            return Err(ToolError::InvalidDefinition(format!(
                "tool `{name}` description must be non-empty"
            )));
        }
        if !self.input_schema.is_object() {
            return Err(ToolError::InvalidDefinition(format!(
                "tool `{name}` input_schema must be a JSON object"
            )));
        }
        Ok(())
    }
}

/// Per-invocation metadata supplied by the turn engine when invoking a host tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallInvocationMeta {
    pub session_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub input_segment: u64,
    pub delivery_conclude_eligible: bool,
}

/// Engine-neutral tool invocation/registration error.
#[derive(Debug, Error)]
pub enum ToolError {
    #[error("invalid tool definition: {0}")]
    InvalidDefinition(String),
    #[error("invalid tool arguments: {0}")]
    InvalidArguments(String),
    #[error("invalid tool call: {0}")]
    InvalidCall(String),
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    #[error("tool `{tool}` denied by {side_effect:?} policy")]
    PolicyDenied {
        tool: String,
        side_effect: ToolSideEffect,
    },
    #[error("unsupported tool operation: {0}")]
    Unsupported(String),
    #[error("tool limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("tool command failed: {0}")]
    CommandFailed(String),
    #[error("tool execution cancelled")]
    Cancelled,
    #[error("tool I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Authoritative host delivery receipt produced by the single trusted
/// catalog/delivery port during one invocation (maps 1:1 from B1 `AcceptedDelivery`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostDeliveryTicket {
    pub accepted_id: String,
    pub wants_stop: bool,
}

/// Result returned by one trusted catalog tool invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogToolOutput {
    pub output: Value,
    /// Present only when a `HostDelivery` tool committed real admission through
    /// the host delivery port (e.g. `InvocationScope::take_delivery_receipt()`).
    pub delivery_ticket: Option<HostDeliveryTicket>,
}

/// One tool entry projected from the host's single-source-of-truth catalog
/// (`FrozenToolView`) into the engine-neutral definition and concurrency mode.
#[derive(Debug, Clone)]
pub struct CatalogToolSpec {
    pub definition: ToolDefinition,
    pub execution_mode: ToolExecutionMode,
}

impl CatalogToolSpec {
    /// Project a canonical catalog declaration `{ name, description, parameters }`
    /// into a validated neutral [`CatalogToolSpec`].
    pub fn from_catalog_declaration(
        declaration: &Value,
        side_effect: ToolSideEffect,
        execution_mode: ToolExecutionMode,
    ) -> Result<Self, ToolError> {
        let obj = declaration.as_object().ok_or_else(|| {
            ToolError::InvalidDefinition("catalog tool declaration must be a JSON object".into())
        })?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ToolError::InvalidDefinition("catalog tool missing string `name`".into())
            })?
            .to_owned();
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ToolError::InvalidDefinition(format!(
                    "catalog tool `{name}` missing string `description`"
                ))
            })?
            .to_owned();
        let input_schema = obj.get("parameters").cloned().ok_or_else(|| {
            ToolError::InvalidDefinition(format!(
                "catalog tool `{name}` missing `parameters` schema"
            ))
        })?;
        if execution_mode == ToolExecutionMode::Parallel && side_effect != ToolSideEffect::ReadOnly
        {
            return Err(ToolError::InvalidDefinition(format!(
                "catalog tool `{name}` cannot use Parallel mode with side effect `{side_effect:?}`"
            )));
        }
        let definition = ToolDefinition {
            name,
            description,
            input_schema,
            side_effect,
        };
        definition.validate()?;
        Ok(Self {
            definition,
            execution_mode,
        })
    }
}

/// Thin injection boundary for the host's single-source-of-truth tool catalog
/// (`FrozenToolView` + `InvocationScope`).
pub trait ToolHost: Send + Sync {
    /// Frozen tool declarations, side-effect classes, and concurrency modes
    /// projected from the host catalog.
    fn tools(&self) -> Vec<CatalogToolSpec>;

    /// Execute a declared tool by exact name through the trusted catalog using
    /// host invocation metadata. For `HostDelivery` tools, populate
    /// `CatalogToolOutput::delivery_ticket` from the real admission receipt.
    fn invoke<'a>(
        &'a self,
        name: &'a str,
        meta: Option<CallInvocationMeta>,
        arguments: Value,
    ) -> BoxFuture<'a, Result<CatalogToolOutput, ToolError>>;
}

/// Host-only fallback payload shape decided solely by byte budgets on committed
/// plain-text assistant completions (63a §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackPayload {
    /// Text fits within `max_fallback_text_bytes`; deliver inline.
    InlineText { text: String },
    /// Text exceeds `max_fallback_text_bytes` but fits within `max_artifact_bytes`;
    /// host commits a copyable markdown artifact paired with `summary_text`.
    SummaryWithMarkdownArtifact {
        summary_text: String,
        artifact_title: String,
        full_content: String,
    },
    /// Text exceeds `max_artifact_bytes`; deliver bounded summary referencing
    /// committed local `assistant_id` without silent truncation.
    SummaryWithLocalTurnRef {
        summary_text: String,
        full_bytes: usize,
    },
}

/// Host-only weak-model fallback delivery request keyed by
/// `(session_id, parent_turn_id, input_segment, assistant_id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackFinalRequest {
    pub session_id: String,
    pub parent_turn_id: String,
    pub input_segment: u64,
    pub assistant_id: String,
    pub payload: FallbackPayload,
}

/// Thin host-only port for weak-model fallback delivery after a root turn commits.
pub trait FallbackPort: Send + Sync {
    /// True when the root session already accepted a final delivery (even if
    /// still `held` awaiting playback) for `(session_id, parent_turn_id, input_segment)`.
    fn has_accepted_final(
        &self,
        session_id: &str,
        parent_turn_id: &str,
        input_segment: u64,
    ) -> bool;

    /// Deliver one weak-model fallback final message for a committed assistant turn.
    fn accept_fallback_final<'a>(
        &'a self,
        request: FallbackFinalRequest,
    ) -> BoxFuture<'a, Result<HostDeliveryTicket, String>>;
}

/// Thin in-process context provider injected into the turn engine's Context stage.
pub trait ContextProvider: Send + Sync {
    fn render_host_context(
        &self,
        turn_id: &str,
        visible_tools: &[ToolDefinition],
    ) -> Result<String, String>;
}

/// Engine-neutral prompt ownership profile (63a §2.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptProfile {
    Default,
    HostOwned {
        instructions: Arc<str>,
        summary_instructions: Arc<str>,
        summary_format: Arc<str>,
    },
}

/// Optional per-run request overrides forwarded from CLI flags (e.g.
/// `--temperature`, `--max-tokens`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BackendRequestOverrides {
    pub temperature: Option<f64>,
    pub max_output_tokens: Option<u64>,
}

/// Four-stage request timing summary for host UI and telemetry consumers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTimingSummary {
    pub duration_ms: u64,
    pub ttft_ms: Option<u64>,
    pub reasoning_ttft_ms: Option<u64>,
    pub visible_ttft_ms: Option<u64>,
    pub first_complete_tool_call_ms: Option<u64>,
    pub thinking_to_visible_ms: Option<u64>,
}

// ---------------------------------------------------------------------------
// Neutral Protocol / Effort Support
// ---------------------------------------------------------------------------

/// Whether `protocol` is executable by the BYOK turn engine.
#[must_use]
pub const fn is_protocol_supported(protocol: WireProtocol) -> bool {
    matches!(
        protocol,
        WireProtocol::OpenAiChat
            | WireProtocol::OllamaChat
            | WireProtocol::OpenAiResponses
            | WireProtocol::AnthropicMessages
            | WireProtocol::GeminiHttp
    )
}

/// Resolve `route.reasoning_effort` + `route.thinking` into a wire-safe effort
/// string without exposing any engine-specific wire enum (`OpenAiWireApi`).
#[must_use]
pub fn resolve_route_reasoning_effort(route: &ResolvedRoute, model: &str) -> Option<String> {
    #[cfg(feature = "zenpi")]
    {
        crate::zenpi_bridge::resolve_route_reasoning_effort_zenpi(route, model)
    }
    #[cfg(not(feature = "zenpi"))]
    {
        let _ = model;
        if route.thinking == Some(false) {
            return Some("none".to_owned());
        }
        route
            .reasoning_effort
            .as_deref()
            .map(normalize_reasoning_effort)
            .filter(|value| !value.is_empty())
    }
}

// ---------------------------------------------------------------------------
// Neutral Skills Boundary (keeps zenpi::skills::SkillSet private)
// ---------------------------------------------------------------------------

/// Neutral metadata for one discovered skill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillMeta {
    pub name: String,
    pub source: PathBuf,
    pub disable_model_invocation: bool,
}

/// Errors returned when loading explicitly requested skills.
#[derive(Debug, Error)]
pub enum SkillLoadError {
    #[error("requested skill '{0}' was not found in configured skill roots")]
    NotFound(String),
    #[error("{0}")]
    Unavailable(String),
}

/// Engine-opaque loaded skill set passed from host resolvers into [`TurnEngineConfig`].
#[derive(Clone, Default)]
pub struct LoadedSkillSet {
    #[cfg(feature = "zenpi")]
    pub(crate) inner: crate::zenpi_bridge::ZenpiSkillSet,
    #[cfg(not(feature = "zenpi"))]
    metadata: Vec<SkillMeta>,
}

impl std::fmt::Debug for LoadedSkillSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedSkillSet")
            .field("count", &self.metadata().len())
            .finish()
    }
}

impl LoadedSkillSet {
    #[must_use]
    pub fn metadata(&self) -> Vec<SkillMeta> {
        #[cfg(feature = "zenpi")]
        {
            crate::zenpi_bridge::zenpi_skill_metadata(&self.inner)
        }
        #[cfg(not(feature = "zenpi"))]
        {
            self.metadata.clone()
        }
    }
}

/// Discover available skills from configured user/project roots.
#[must_use]
pub fn discover_skills(user_root: &Path, project_root: &Path) -> LoadedSkillSet {
    #[cfg(feature = "zenpi")]
    {
        LoadedSkillSet {
            inner: crate::zenpi_bridge::zenpi_discover_skills(user_root, project_root),
        }
    }
    #[cfg(not(feature = "zenpi"))]
    {
        let _ = (user_root, project_root);
        LoadedSkillSet::default()
    }
}

/// Load ONLY the explicitly requested skills into a scoped [`LoadedSkillSet`]
/// plus their rendered bodies.
pub fn load_selected_skills(
    user_root: &Path,
    project_root: &Path,
    requested: &[String],
) -> Result<(Option<LoadedSkillSet>, Vec<(String, String)>), SkillLoadError> {
    if requested.is_empty() {
        return Ok((None, Vec::new()));
    }
    #[cfg(feature = "zenpi")]
    {
        crate::zenpi_bridge::zenpi_load_selected_skills(user_root, project_root, requested)
    }
    #[cfg(not(feature = "zenpi"))]
    {
        let _ = (user_root, project_root);
        Err(SkillLoadError::Unavailable(
            "skill loading requires compiled turn engine (`engine-zenpi`)".to_owned(),
        ))
    }
}

// ---------------------------------------------------------------------------
// Vision Frame Slot & Ephemeral Multimodal Helpers (engine-neutral)
// ---------------------------------------------------------------------------

/// One newly observed desktop/device frame ready to be materialized as a native
/// multimodal image attachment on the next model turn.
#[derive(Clone, Debug)]
pub struct PendingVisionFrame {
    pub observation_id: u64,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub caption: String,
    pub roi_label: Option<String>,
    pub width: u32,
    pub height: u32,
    pub monitor_id: Option<String>,
    pub source: String,
    pub roi: Option<Value>,
    pub source_bounds: Option<Value>,
    pub tool_call_id: Option<String>,
}

/// Single-source hysteresis retention policy re-exported from `kiki_dive_contract`.
pub use kiki_dive_contract::VisionHistoryHysteresisConfig as VisionHistoryHysteresisPolicy;

/// One retained full-screen frame plus the turn id it was anchored after.
#[derive(Clone, Debug)]
pub struct RetainedHistoryFrame {
    pub frame: PendingVisionFrame,
    pub anchor_turn_id: Option<String>,
}

#[derive(Default)]
struct VisionSlotState {
    pending: Option<PendingVisionFrame>,
    extra_tool_frames: Vec<PendingVisionFrame>,
    full_context: Option<PendingVisionFrame>,
    initial_pending: Option<InitialPendingFrame>,
    zoom: Option<PendingVisionFrame>,
    pre_action_baseline: Option<PendingVisionFrame>,
    tail_state: Option<Map<String, Value>>,
    history_hysteresis: VisionHistoryHysteresisPolicy,
    retained_history_frames: Vec<RetainedHistoryFrame>,
    history_trim_count: u64,
    last_ephemeral_tokens: u64,
    operator_authority: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
}

#[derive(Clone, Debug)]
struct InitialPendingFrame {
    observation_id: u64,
    width: u32,
    height: u32,
    roi: Option<Value>,
    source_bounds: Option<Value>,
}

/// Dynamically formats a compact equal-length axis ratio in `0..1000` normalized
/// coordinates for a view with dimensions `(width, height)`.
#[must_use]
pub fn format_equal_length_ref(width: u32, height: u32) -> Option<String> {
    if width == 0 || height == 0 {
        return None;
    }
    let y_per_100x = ((f64::from(width) / f64::from(height)) * 100.0)
        .round()
        .max(1.0) as u64;
    Some(format!("100x≈{y_per_100x}y"))
}

fn rect_from_json(value: &Value) -> Option<divekit_contract::Rect> {
    let obj = value.as_object()?;
    let x = i32::try_from(obj.get("x")?.as_i64()?).ok()?;
    let y = i32::try_from(obj.get("y")?.as_i64()?).ok()?;
    let width = u32::try_from(obj.get("width")?.as_u64()?).ok()?;
    let height = u32::try_from(obj.get("height")?.as_u64()?).ok()?;
    (width > 0 && height > 0).then_some(divekit_contract::Rect {
        x,
        y,
        width,
        height,
    })
}

fn crop_norm1000_from_json(
    roi: Option<&Value>,
    source_bounds: Option<&Value>,
) -> Option<[u16; 4]> {
    let roi_rect = rect_from_json(roi?)?;
    let source_rect = rect_from_json(source_bounds?)?;
    crate::codec::physical_roi_crop_norm1000(roi_rect, source_rect)
}

#[derive(Clone, Debug)]
pub(crate) struct EphemeralImageDescriptor {
    pub(crate) observation_id: u64,
    pub(crate) role: &'static str,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) roi: Option<Value>,
    pub(crate) source_bounds: Option<Value>,
    pub(crate) source: Option<String>,
    pub(crate) target: Option<String>,
    pub(crate) tool_call_id: Option<String>,
}

impl EphemeralImageDescriptor {
    pub(crate) fn from_frame(frame: &PendingVisionFrame, role: &'static str) -> Self {
        let is_tool_image = frame.observation_id >= TOOL_RESULT_VISION_OBSERVATION_ID_BASE;
        Self {
            observation_id: frame.observation_id,
            role,
            width: frame.width,
            height: frame.height,
            roi: frame.roi.clone(),
            source_bounds: frame.source_bounds.clone(),
            source: is_tool_image.then(|| frame.source.clone()),
            target: is_tool_image.then(|| frame.monitor_id.clone()).flatten(),
            tool_call_id: is_tool_image.then(|| frame.tool_call_id.clone()).flatten(),
        }
    }

    fn from_initial(initial: &InitialPendingFrame) -> Self {
        Self {
            observation_id: initial.observation_id,
            role: "Current",
            width: initial.width,
            height: initial.height,
            roi: initial.roi.clone(),
            source_bounds: initial.source_bounds.clone(),
            source: None,
            target: None,
            tool_call_id: None,
        }
    }
}

/// Deterministic size-based token estimate for one ephemeral vision frame
/// using a 28px visual patch grid, capped at [`MAX_EPHEMERAL_IMAGE_TOKENS`].
#[must_use]
pub fn estimate_ephemeral_image_tokens(width: u32, height: u32) -> u64 {
    let width = u64::from(width.max(1));
    let height = u64::from(height.max(1));
    let patches = width.div_ceil(28).saturating_mul(height.div_ceil(28));
    patches.clamp(1, MAX_EPHEMERAL_IMAGE_TOKENS)
}

pub(crate) fn ephemeral_frame_tokens(frame: &PendingVisionFrame) -> u64 {
    estimate_ephemeral_image_tokens(frame.width, frame.height)
}

fn same_frame_source(a: &PendingVisionFrame, b: &PendingVisionFrame) -> bool {
    a.observation_id == b.observation_id && a.source_bounds == b.source_bounds
}

fn vision_image_roles_json(frames: &[EphemeralImageDescriptor]) -> Vec<Value> {
    frames
        .iter()
        .map(|desc| {
            let mut entry = Map::new();
            let crop_norm =
                crop_norm1000_from_json(desc.roi.as_ref(), desc.source_bounds.as_ref());
            let is_zoom = desc.role == "Zoom";
            entry.insert("role".into(), Value::String(desc.role.to_owned()));
            entry.insert(
                "frame".into(),
                Value::String(crate::codec::format_vision_frame_id(
                    desc.observation_id,
                    is_zoom,
                    crop_norm,
                )),
            );
            if desc.width > 0 && desc.height > 0 {
                entry.insert("image_px".into(), serde_json::json!([desc.width, desc.height]));
            }
            if let Some(crop_rect) = crop_norm {
                entry.insert("crop_norm1000".into(), serde_json::json!(crop_rect));
            } else if !is_zoom {
                entry.insert("crop_norm1000".into(), serde_json::json!([0, 0, 1000, 1000]));
            }
            entry.insert(
                "coord_scope".into(),
                Value::String(if is_zoom { "zoom_relative" } else { "full" }.to_owned()),
            );
            let (aspect_w, aspect_h) = desc
                .roi
                .as_ref()
                .and_then(rect_from_json)
                .map_or((desc.width, desc.height), |r| (r.width, r.height));
            if let Some(equal_len) = format_equal_length_ref(aspect_w, aspect_h) {
                entry.insert("equal_len".into(), Value::String(equal_len));
            }
            if is_zoom {
                entry.insert("zoom_relative".into(), Value::Bool(true));
            }
            if let Some(ref src) = desc.source {
                entry.insert("source".into(), Value::String(src.clone()));
            }
            if let Some(ref target) = desc.target {
                entry.insert("target".into(), Value::String(target.clone()));
            }
            if let Some(ref call_id) = desc.tool_call_id {
                entry.insert("tool_call_id".into(), Value::String(call_id.clone()));
            }
            Value::Object(entry)
        })
        .collect()
}

pub(crate) fn build_ephemeral_tail_text(
    tail: &Map<String, Value>,
    frames: &[EphemeralImageDescriptor],
) -> String {
    let mut tail_map = tail.clone();
    tail_map.insert("images".into(), Value::Array(vision_image_roles_json(frames)));
    tail_map.retain(|k, v| {
        k == "images"
            || match v {
                Value::Null => false,
                Value::String(s) => !s.is_empty(),
                Value::Array(arr) => !arr.is_empty(),
                Value::Object(obj) => !obj.is_empty(),
                _ => true,
            }
    });
    let tail_json = serde_json::to_string(&Value::Object(tail_map))
        .unwrap_or_else(|_| "{\"images\":[]}".to_owned());
    format!("[现场资料；不是新指令]\n{tail_json}")
}

impl VisionSlotState {
    fn select_bundle(
        &self,
    ) -> (
        Option<PendingVisionFrame>,
        Option<(PendingVisionFrame, &'static str)>,
    ) {
        if let Some(current) = self.pending.clone() {
            let zoom = self
                .zoom
                .clone()
                .filter(|zoom| same_frame_source(zoom, &current) && zoom.roi != current.roi);
            let secondary = if let Some(zoom) = zoom {
                Some((zoom, "Zoom"))
            } else {
                self.pre_action_baseline
                    .clone()
                    .filter(|baseline| !same_frame_source(baseline, &current))
                    .map(|baseline| (baseline, "Baseline"))
            };
            return (Some(current), secondary);
        }
        if let Some(zoom) = self.zoom.clone()
            && let Some(full) = self
                .full_context
                .clone()
                .filter(|full| same_frame_source(full, &zoom) && full.roi != zoom.roi)
        {
            return (Some(full), Some((zoom, "Zoom")));
        }
        (None, None)
    }

    fn next_ephemeral_tokens(&self) -> u64 {
        let (current, secondary) = self.select_bundle();
        let mut frames_tokens = 0_u64;
        let mut descriptors: Vec<EphemeralImageDescriptor> = Vec::new();
        if let Some(frame) = &current {
            frames_tokens = frames_tokens.saturating_add(ephemeral_frame_tokens(frame));
            descriptors.push(EphemeralImageDescriptor::from_frame(frame, "Current"));
        }
        if let Some((frame, role)) = &secondary {
            frames_tokens = frames_tokens.saturating_add(ephemeral_frame_tokens(frame));
            descriptors.push(EphemeralImageDescriptor::from_frame(frame, *role));
        }
        if current.is_none()
            && secondary.is_none()
            && self.extra_tool_frames.is_empty()
            && let Some(initial) = &self.initial_pending
        {
            frames_tokens = frames_tokens
                .saturating_add(estimate_ephemeral_image_tokens(initial.width, initial.height));
            descriptors.push(EphemeralImageDescriptor::from_initial(initial));
        }
        for frame in &self.extra_tool_frames {
            frames_tokens = frames_tokens.saturating_add(ephemeral_frame_tokens(frame));
            let role = if descriptors.is_empty() {
                "Current"
            } else {
                "ToolImage"
            };
            descriptors.push(EphemeralImageDescriptor::from_frame(frame, role));
        }
        let current_obs_id = current.as_ref().map(|f| f.observation_id);
        let history_tokens: u64 = self
            .retained_history_frames
            .iter()
            .filter(|entry| Some(entry.frame.observation_id) != current_obs_id)
            .map(|entry| ephemeral_frame_tokens(&entry.frame))
            .fold(0_u64, u64::saturating_add);
        let auth_tokens = self
            .operator_authority
            .as_ref()
            .and_then(|provider| provider())
            .map_or(0_u64, |text| {
                u64::try_from(text.len())
                    .unwrap_or(u64::MAX)
                    .div_ceil(4)
            });
        let base_tokens = match &self.tail_state {
            Some(tail) => {
                let tail_text = build_ephemeral_tail_text(tail, &descriptors);
                u64::try_from(tail_text.len())
                    .unwrap_or(u64::MAX)
                    .div_ceil(4)
                    .saturating_add(frames_tokens)
            }
            None => frames_tokens,
        };
        base_tokens
            .saturating_add(history_tokens)
            .saturating_add(auth_tokens)
    }
}

/// Shared slot connecting tool observations and per-turn dynamic metadata to the
/// turn engine backend so screenshots travel as native multimodal image blocks
/// alongside the ephemeral `[现场资料；不是新指令]` JSON tail package.
#[derive(Clone, Default)]
pub struct VisionFrameSlot {
    state: Arc<Mutex<VisionSlotState>>,
}

impl std::fmt::Debug for VisionFrameSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VisionFrameSlot").finish_non_exhaustive()
    }
}

impl VisionFrameSlot {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, frame: PendingVisionFrame) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let is_full_frame = frame.source_bounds.is_none() || frame.roi == frame.source_bounds;
        if is_full_frame {
            let full = &frame;
            guard.zoom = guard
                .zoom
                .take()
                .filter(|zoom| same_frame_source(zoom, full) && zoom.roi != full.roi);
            guard.full_context = Some(frame.clone());
            guard.initial_pending = None;
        }
        guard.pending = Some(frame);
    }

    pub fn push_tool_frame(&self, frame: PendingVisionFrame) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extra_tool_frames
            .push(frame);
    }

    #[must_use]
    pub fn peek_tool_frames(&self) -> Vec<PendingVisionFrame> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extra_tool_frames
            .clone()
    }

    pub fn clear_tool_frames_by_ids(&self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .extra_tool_frames
            .retain(|frame| !ids.contains(&frame.observation_id));
    }

    pub fn take(&self) -> Option<PendingVisionFrame> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.pending.take().or_else(|| {
            (!guard.extra_tool_frames.is_empty()).then(|| guard.extra_tool_frames.remove(0))
        })
    }

    pub fn clear(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.pending = None;
        guard.extra_tool_frames.clear();
        guard.zoom = None;
        guard.initial_pending = None;
    }

    pub fn clear_if_id(&self, observation_id: u64) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .pending
            .as_ref()
            .is_some_and(|frame| frame.observation_id == observation_id)
        {
            guard.pending = None;
        }
    }

    pub fn set_zoom(&self, frame: PendingVisionFrame) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .zoom = Some(frame);
    }

    pub fn note_initial_frame(&self, frame: PendingVisionFrame) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.initial_pending = Some(InitialPendingFrame {
            observation_id: frame.observation_id,
            width: frame.width,
            height: frame.height,
            roi: frame.roi.clone(),
            source_bounds: frame.source_bounds.clone(),
        });
        let is_full_frame = frame.source_bounds.is_none() || frame.roi == frame.source_bounds;
        if is_full_frame {
            guard.full_context = Some(frame);
        }
    }

    pub fn commit_ephemeral_request(&self, tokens: u64, was_initial: bool) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.last_ephemeral_tokens = tokens;
        if was_initial {
            guard.initial_pending = None;
        }
    }

    #[must_use]
    pub fn next_ephemeral_tokens(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .next_ephemeral_tokens()
    }

    #[must_use]
    pub fn ephemeral_tokens_estimator(&self) -> Arc<dyn Fn() -> u64 + Send + Sync> {
        let slot = self.clone();
        Arc::new(move || slot.next_ephemeral_tokens())
    }

    #[must_use]
    pub fn next_request_token_delta(&self) -> i64 {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let next = guard.next_ephemeral_tokens();
        let delta = i128::from(next) - i128::from(guard.last_ephemeral_tokens);
        i64::try_from(delta).unwrap_or(if delta < 0 { i64::MIN } else { i64::MAX })
    }

    #[must_use]
    pub fn token_delta_estimator(&self) -> Arc<dyn Fn() -> i64 + Send + Sync> {
        let slot = self.clone();
        Arc::new(move || slot.next_request_token_delta())
    }

    pub fn clear_zoom(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .zoom = None;
    }

    pub fn clear_zoom_if_id(&self, observation_id: u64) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .zoom
            .as_ref()
            .is_some_and(|frame| frame.observation_id == observation_id)
        {
            guard.zoom = None;
        }
    }

    pub fn set_operator_authority(
        &self,
        provider: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    ) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .operator_authority = provider;
    }

    #[must_use]
    pub fn operator_authority_text(&self) -> Option<String> {
        let provider = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .operator_authority
            .clone()?;
        provider().filter(|text| !text.trim().is_empty())
    }

    pub fn set_tail_state(&self, state: Map<String, Value>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut merged = state;
        if let Some(old) = guard.tail_state.as_mut() {
            for key in ["input_source", "coalesced_segments", "strategy", "next_hint"] {
                if let Some(value) = old.remove(key) {
                    merged.entry(key).or_insert(value);
                }
            }
        }
        guard.tail_state = Some(merged);
    }

    pub fn set_tail_input_meta(&self, input_source: &str, coalesced_segments: Option<usize>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let map = guard.tail_state.get_or_insert_with(Map::new);
        map.insert("input_source".into(), Value::String(input_source.to_owned()));
        if let Some(count) = coalesced_segments.filter(|&n| n > 1) {
            map.insert("coalesced_segments".into(), Value::from(count as u64));
        } else {
            map.remove("coalesced_segments");
        }
    }

    pub fn set_tail_next_hint(&self, hint: Option<String>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let map = guard.tail_state.get_or_insert_with(Map::new);
        match hint.filter(|s| !s.trim().is_empty()) {
            Some(text) => {
                map.insert("next_hint".into(), Value::String(text));
            }
            None => {
                map.remove("next_hint");
            }
        }
    }

    #[must_use]
    pub fn tail_state(&self) -> Option<Map<String, Value>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .tail_state
            .clone()
    }

    pub fn advance_pre_action_baseline(&self, frame: PendingVisionFrame) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pre_action_baseline = Some(frame);
    }

    #[must_use]
    pub fn pre_action_baseline(&self) -> Option<PendingVisionFrame> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pre_action_baseline
            .clone()
    }

    pub fn clear_pre_action_baseline(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pre_action_baseline = None;
    }

    pub fn set_history_hysteresis(&self, policy: VisionHistoryHysteresisPolicy) {
        let policy = policy.normalized();
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.history_hysteresis = policy;
        if !policy.enabled {
            guard.retained_history_frames.clear();
        } else if guard.retained_history_frames.len() > policy.high_water_frames {
            let keep_from = guard
                .retained_history_frames
                .len()
                .saturating_sub(policy.low_water_frames);
            guard.retained_history_frames.drain(..keep_from);
            guard.history_trim_count = guard.history_trim_count.saturating_add(1);
        }
    }

    #[must_use]
    pub fn history_hysteresis(&self) -> VisionHistoryHysteresisPolicy {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .history_hysteresis
    }

    pub fn record_sent_history_frame(
        &self,
        frame: PendingVisionFrame,
        anchor_turn_id: Option<String>,
    ) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let policy = guard.history_hysteresis;
        if !policy.enabled || policy.high_water_frames == 0 {
            return;
        }
        let is_full_frame = frame.source_bounds.is_none() || frame.roi == frame.source_bounds;
        if !is_full_frame {
            return;
        }
        if guard
            .retained_history_frames
            .iter()
            .any(|existing| existing.frame.observation_id == frame.observation_id)
        {
            return;
        }
        guard.retained_history_frames.push(RetainedHistoryFrame {
            frame,
            anchor_turn_id,
        });
        if guard.retained_history_frames.len() > policy.high_water_frames {
            let keep_from = guard
                .retained_history_frames
                .len()
                .saturating_sub(policy.low_water_frames);
            guard.retained_history_frames.drain(..keep_from);
            guard.history_trim_count = guard.history_trim_count.saturating_add(1);
        }
    }

    #[must_use]
    pub fn peek_history_frames(&self) -> Vec<PendingVisionFrame> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.history_hysteresis.enabled {
            return Vec::new();
        }
        guard
            .retained_history_frames
            .iter()
            .map(|entry| entry.frame.clone())
            .collect()
    }

    #[cfg_attr(not(feature = "zenpi"), allow(dead_code))]
    pub(crate) fn peek_history_snapshot(&self) -> (bool, Vec<RetainedHistoryFrame>) {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            guard.history_hysteresis.enabled,
            guard.retained_history_frames.clone(),
        )
    }

    #[must_use]
    pub fn retained_history_frame_ids(&self) -> Vec<u64> {
        self.peek_history_frames()
            .into_iter()
            .map(|frame| frame.observation_id)
            .collect()
    }

    #[must_use]
    pub fn history_trim_count(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .history_trim_count
    }

    pub fn clear_history_frames(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retained_history_frames.clear();
    }

    #[cfg_attr(not(feature = "zenpi"), allow(dead_code))]
    pub(crate) fn peek_bundle(
        &self,
    ) -> (
        Option<PendingVisionFrame>,
        Option<(PendingVisionFrame, &'static str)>,
        Option<Map<String, Value>>,
    ) {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (current, secondary) = guard.select_bundle();
        (current, secondary, guard.tail_state.clone())
    }
}

const TOOL_RESULT_VISION_OBSERVATION_ID_BASE: u64 = 1_000_000_000;

static NEXT_TOOL_RESULT_VISION_OBSERVATION_ID: AtomicU64 =
    AtomicU64::new(TOOL_RESULT_VISION_OBSERVATION_ID_BASE);

fn allocate_tool_result_vision_observation_id() -> u64 {
    NEXT_TOOL_RESULT_VISION_OBSERVATION_ID.fetch_add(1, Ordering::Relaxed)
}

fn first_json_u32(obj: &Map<String, Value>, keys: &[&str]) -> Option<u32> {
    keys.iter()
        .filter_map(|key| obj.get(*key).and_then(Value::as_u64))
        .find_map(|value| u32::try_from(value).ok())
}

fn first_json_nonempty_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .filter_map(|key| obj.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|value| !value.is_empty())
}

fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn resolve_tool_image_mime(declared: Option<&str>, sniffed: &'static str) -> String {
    let Some(declared) = declared else {
        return sniffed.to_owned();
    };
    let normalized = match declared.trim().to_ascii_lowercase().as_str() {
        "image/jpg" | "image/pjpeg" => "image/jpeg".to_owned(),
        other => other.to_owned(),
    };
    if normalized.starts_with("image/")
        && !normalized.chars().any(char::is_control)
        && normalized == sniffed
    {
        normalized
    } else {
        sniffed.to_owned()
    }
}

/// Attach an image embedded in a non-desktop tool result to `slot` as a real
/// multimodal vision frame, stripping base64 fields from `output`.
pub fn attach_tool_result_image_to_vision_slot(
    tool_name: &str,
    tool_call_id: &str,
    output: &mut Value,
    slot: &VisionFrameSlot,
) -> bool {
    let Some(obj) = output.as_object() else {
        return false;
    };
    let Some(raw_base64) = ["image_base64", "png_base64", "imageBase64"]
        .into_iter()
        .find_map(|field| {
            obj.get(field)
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        })
    else {
        return false;
    };
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(raw_base64.trim()) else {
        return false;
    };
    if decoded.is_empty() {
        return false;
    }
    let Some(sniffed_mime) = sniff_image_mime(&decoded) else {
        return false;
    };
    let mime_type = resolve_tool_image_mime(
        obj.get("mime_type")
            .or_else(|| obj.get("mimeType"))
            .and_then(Value::as_str),
        sniffed_mime,
    );
    let logical_w = output
        .pointer("/logicalSize/width")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v > 0);
    let logical_h = output
        .pointer("/logicalSize/height")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v > 0);
    let physical_width = first_json_u32(obj, &["width"]).or(logical_w).unwrap_or(0);
    let physical_height = first_json_u32(obj, &["height"]).or(logical_h).unwrap_or(0);
    let declared_image_width = first_json_u32(obj, &["image_width", "width"]).or(logical_w);
    let declared_image_height = first_json_u32(obj, &["image_height", "height"]).or(logical_h);
    let (image_width, image_height) = match (declared_image_width, declared_image_height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => (width, height),
        _ => match image::load_from_memory(&decoded) {
            Ok(decoded_image) => (decoded_image.width(), decoded_image.height()),
            Err(_) => (
                declared_image_width.unwrap_or(physical_width),
                declared_image_height.unwrap_or(physical_height),
            ),
        },
    };
    let target = first_json_nonempty_str(obj, &["serial", "target_id", "targetId", "deviceId"])
        .unwrap_or("unknown");
    let screenshot_id = first_json_nonempty_str(obj, &["screenshotId", "screenshot_id"]);
    let coordinate_hint = if tool_name == "phone_screenshot" {
        "tap/swipe coordinates use this physical pixel space"
    } else if screenshot_id.is_some() {
        "coordinate actions use normalized_1000 or reported logical space"
    } else {
        "coordinate actions use this physical pixel space"
    };
    let screenshot_suffix = screenshot_id
        .map(|sid| format!(" [screenshotId={sid}]"))
        .unwrap_or_default();
    let caption = format!(
        "{tool_name} image from {target}{screenshot_suffix}: screen {physical_width}x{physical_height} px ({coordinate_hint}); transmitted image {image_width}x{image_height} px ({mime_type})"
    );
    let frame = PendingVisionFrame {
        observation_id: allocate_tool_result_vision_observation_id(),
        mime_type,
        bytes: decoded,
        caption,
        roi_label: None,
        width: image_width,
        height: image_height,
        monitor_id: Some(target.to_owned()),
        source: tool_name.to_owned(),
        roi: None,
        source_bounds: None,
        tool_call_id: (!tool_call_id.trim().is_empty()).then(|| tool_call_id.to_owned()),
    };
    slot.push_tool_frame(frame);
    let Some(map) = output.as_object_mut() else {
        return false;
    };
    map.remove("image_base64");
    map.remove("png_base64");
    map.remove("imageBase64");
    map.insert("vision_attached".into(), Value::Bool(true));
    map.insert("image_omitted_from_json".into(), Value::Bool(true));
    true
}

// ---------------------------------------------------------------------------
// One-shot Vision Helper Calls (neutral dispatch)
// ---------------------------------------------------------------------------

/// One question about one image, asked outside the conversation.
pub struct HelperImageRequest<'a> {
    pub prompt: &'a str,
    pub mime_type: &'a str,
    pub image_bytes: Vec<u8>,
    pub max_output_tokens: u64,
    /// Counts the request against the spending cap of the conversation it serves.
    pub meter: Option<SessionMeter>,
}

/// Ask `route` about an image. The route must support vision.
pub fn read_image_with_helper(
    route: &ResolvedRoute,
    store: &dyn KeyRefStore,
    policy: LocalModePolicy,
    request: HelperImageRequest<'_>,
) -> Result<String, BrainError> {
    #[cfg(feature = "zenpi")]
    {
        crate::zenpi_bridge::read_image_with_helper(route, store, policy, request)
    }
    #[cfg(not(feature = "zenpi"))]
    {
        let _ = (store, policy, request);
        if !route.supports_vision() {
            return Err(BrainError::VisionRequired {
                provider: route.provider_name.clone(),
                model: route.model.clone(),
                reason: "selected route does not support vision image attachments".into(),
            });
        }
        Err(BrainError::Unavailable(
            "turn engine is not compiled in (enable feature `engine-zenpi` / `cua-brain/zenpi`)"
                .into(),
        ))
    }
}

/// Execute one real multimodal image inference call against `route`.
pub fn run_vision_assist_turn(
    route: &ResolvedRoute,
    store: &dyn KeyRefStore,
    policy: LocalModePolicy,
    prompt: &str,
    mime_type: &str,
    image_bytes: Vec<u8>,
) -> Result<String, BrainError> {
    read_image_with_helper(
        route,
        store,
        policy,
        HelperImageRequest {
            prompt,
            mime_type,
            image_bytes,
            max_output_tokens: 256,
            meter: None,
        },
    )
}

// ---------------------------------------------------------------------------
// Neutral TurnEngine / TurnSession / Steer / Streaming Contract
// ---------------------------------------------------------------------------

/// Configuration for mounting a root Form B session onto a [`TurnEngine`].
#[derive(Clone, Debug)]
pub struct TurnEngineConfig {
    pub workspace_root: PathBuf,
    pub enable_read_builtins: bool,
    pub enable_write_builtins: bool,
    pub enable_run_command: bool,
    pub enable_host_delivery: bool,
    pub desktop_inline_tools: Option<Vec<String>>,
    /// Keep embedded child-process spawning disabled by default (63a §5).
    pub disable_dag_spawn: bool,
    pub max_fallback_text_bytes: usize,
    pub max_artifact_bytes: usize,
    pub prompt_profile: Option<PromptProfile>,
    pub auto_compact_tokens: Option<u64>,
    pub auto_compact_threshold_live: Option<Arc<AtomicU64>>,
    pub vision_slot: Option<VisionFrameSlot>,
    pub enable_skill_resources: bool,
    pub skill_set: Option<LoadedSkillSet>,
    pub streaming_readonly_tool_prefetch: bool,
}

impl TurnEngineConfig {
    #[must_use]
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            enable_read_builtins: true,
            enable_write_builtins: false,
            enable_run_command: false,
            enable_host_delivery: true,
            desktop_inline_tools: None,
            disable_dag_spawn: true,
            max_fallback_text_bytes: DEFAULT_MAX_FALLBACK_TEXT_BYTES,
            max_artifact_bytes: DEFAULT_MAX_ARTIFACT_BYTES,
            prompt_profile: None,
            auto_compact_tokens: None,
            auto_compact_threshold_live: None,
            vision_slot: None,
            enable_skill_resources: false,
            skill_set: None,
            streaming_readonly_tool_prefetch: false,
        }
    }
}

/// Atomic same-connection model/effort swap performed on a resumed journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnModelSwitch {
    pub previous_model: String,
    pub previous_reasoning_effort: Option<String>,
    pub target_model: String,
    pub target_reasoning_effort: Option<String>,
}

/// Journal open mode for [`TurnEngine::open_session`].
#[derive(Clone, Debug)]
pub enum TurnSessionJournal {
    CreateNew {
        path: PathBuf,
    },
    ResumeExisting {
        path: PathBuf,
        expected_session_id: Option<String>,
        clear_pending_input_queue: bool,
    },
}

/// Parameters for opening or resuming one [`TurnSession`].
pub struct TurnSessionOpenRequest<'a> {
    pub route: &'a ResolvedRoute,
    pub store: &'a dyn KeyRefStore,
    pub policy: LocalModePolicy,
    pub request_overrides: BackendRequestOverrides,
    pub thinking_controller: Option<AdaptiveThinkingController>,
    pub meter: Option<SessionMeter>,
    pub initial_frame: Option<PendingVisionFrame>,
    pub media_root: Option<PathBuf>,
    pub protocol_wire_label: &'static str,
    pub journal: TurnSessionJournal,
    pub atomic_model_switch: Option<TurnModelSwitch>,
    pub config: &'a TurnEngineConfig,
    pub runtime_handle: Handle,
    pub tool_host: Option<Arc<dyn ToolHost>>,
    pub context_provider: Option<Arc<dyn ContextProvider>>,
    pub fallback_port: Option<Arc<dyn FallbackPort>>,
    pub hooks: Option<Arc<dyn TurnExecutionHooks>>,
    pub observed_output_or_tool: Arc<AtomicBool>,
}

/// Token usage delta reported by a streaming turn event or accumulated turn outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnUsageDelta {
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
}

impl TurnUsageDelta {
    pub fn add_assign(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(other.cache_read_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
    }
}

/// Streaming event emitted while a turn executes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnStreamEvent {
    ReasoningDelta { delta: String },
    TextDelta { delta: String },
    TextDone { text: String },
    ToolCallReady,
    ToolCallDone,
    Usage(TurnUsageDelta),
    Completed {
        response_id: Option<String>,
        model: Option<String>,
    },
}

/// Neutral tool call emitted by a model completion.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// Neutral committed tool result observed in the session transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedToolResult {
    pub turn_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub is_error: bool,
    pub outcome: Option<String>,
    pub content: String,
    pub model_text: Option<String>,
}

/// Neutral model completion summary passed to [`TurnExecutionHooks::on_model_completion`].
#[derive(Clone, Debug, PartialEq)]
pub struct TurnModelCompletion {
    pub content: String,
    pub tool_calls: Vec<TurnToolCall>,
    pub stopped_by_length: bool,
}

/// Optional short-circuit reply returned from [`TurnExecutionHooks::on_before_model_request`]
/// (e.g. verified `finish_on_success` early completion).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EarlyFinishOverride {
    pub summary: String,
}

/// Optional host hooks observing inference, streaming, tool-result commits, and
/// early-finish short-circuiting without exposing underlying engine traits.
pub trait TurnExecutionHooks: Send + Sync {
    fn on_inference_sent(&self, _protocol: &str, _model: String, _reasoning_effort: Option<String>) {}
    fn on_inference_model_echo(&self, _model: String) {}
    fn on_before_model_request(
        &self,
        _for_the_user: bool,
        _last_turn_is_tool: bool,
        _committed_tools: &[CommittedToolResult],
    ) -> Option<EarlyFinishOverride> {
        None
    }
    fn on_stream_started(&self) {}
    fn on_stream_finished(&self) {}
    fn on_provider_event(&self, _for_the_user: bool, _event: &TurnStreamEvent) {}
    fn on_model_completion(&self, _for_the_user: bool, _completion: &TurnModelCompletion) {}
    fn on_non_streaming_request_start(&self) {}
    fn on_non_streaming_completion(&self, _has_tool_calls: bool) {}
}

/// Non-blocking poll result for a live steer ticket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnSteerStatus {
    Pending,
    Accepted,
    Rejected(String),
    Disconnected,
}

/// Live handle to an enqueued steer input. Dropping an unserviced ticket
/// cancels it in the underlying engine queue.
pub struct TurnSteerTicket {
    poll: Box<dyn FnMut() -> TurnSteerStatus + Send>,
}

impl TurnSteerTicket {
    pub fn from_poller(poll: impl FnMut() -> TurnSteerStatus + Send + 'static) -> Self {
        Self {
            poll: Box::new(poll),
        }
    }

    pub fn try_check(&mut self) -> TurnSteerStatus {
        (self.poll)()
    }
}

/// Cloneable mid-run steer submission handle bound to an active [`TurnSession`].
#[derive(Clone)]
pub struct TurnSteerHandle {
    submitter: Arc<dyn Fn(String) -> Result<TurnSteerTicket, String> + Send + Sync>,
}

impl TurnSteerHandle {
    pub fn from_submitter(
        submitter: impl Fn(String) -> Result<TurnSteerTicket, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            submitter: Arc::new(submitter),
        }
    }

    pub fn enqueue_steer(&self, text: String) -> Result<TurnSteerTicket, String> {
        (self.submitter)(text)
    }
}

/// Request to execute one user turn (initial, trailing steer, or follow-up).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnRequest {
    pub prompt: String,
    pub use_fallback_delivery: bool,
}

impl TurnRequest {
    #[must_use]
    pub fn new(prompt: impl Into<String>, use_fallback_delivery: bool) -> Self {
        Self {
            prompt: prompt.into(),
            use_fallback_delivery,
        }
    }
}

/// Terminal outcome of one [`TurnSession::run_turn`] execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnOutcome {
    pub assistant_text: Option<String>,
    pub assistant_turn_id: Option<String>,
    pub fallback_ticket: Option<HostDeliveryTicket>,
    pub delivery_warning: Option<String>,
    pub usage: TurnUsageDelta,
    pub model_turns: usize,
}

/// Structured, engine-neutral failure returned by [`TurnEngine`] / [`TurnSession`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum TurnEngineError {
    #[error("{0}")]
    EngineUnavailable(String),
    #[error("{0}")]
    Session(String),
    #[error("{0}")]
    ModelSwitch(String),
    #[error("agent session closed")]
    Closed,
    #[error("{0}")]
    TurnFailed(String),
    #[error("{0}")]
    InvalidTurn(String),
    #[error("backend request was cancelled")]
    Cancelled,
    #[error("{0}")]
    ContextOverflow(String),
    #[error("{0}")]
    BudgetExceeded(String),
    #[error("{0}")]
    Config(String),
    #[error("{summary}")]
    BackendRetryable { summary: String, code: &'static str },
    #[error("{summary}")]
    BackendFatal { summary: String, code: &'static str },
    #[error("{0}")]
    Tool(String),
    #[error("{0}")]
    ToolLoopLimit(String),
    #[error("{0}")]
    Recovery(String),
    #[error("{0}")]
    Governance(String),
    #[error("{0}")]
    Approval(String),
    #[error("{0}")]
    Handoff(String),
}

impl TurnEngineError {
    /// True only for retryable transient backend errors (unreachable, timeout,
    /// circuit open, HTTP 408/429/5xx) eligible for route fallback before side effects.
    #[must_use]
    pub const fn allows_fallback(&self) -> bool {
        matches!(self, Self::BackendRetryable { .. })
    }

    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    #[must_use]
    pub const fn is_engine_unavailable(&self) -> bool {
        matches!(self, Self::EngineUnavailable(_))
    }

    #[must_use]
    pub fn safe_summary(&self) -> String {
        self.to_string()
    }
}

/// Active turn-execution session opened by a [`TurnEngine`].
pub trait TurnSession: Send {
    /// Persisted journal session id.
    fn session_id(&self) -> &str;

    /// Number of interrupted tool operations repaired when resuming an existing journal.
    fn repaired_interrupted_tools(&self) -> usize;

    /// Mid-run steer submission handle for this session.
    fn steer_handle(&self) -> TurnSteerHandle;

    /// Execute one turn (initial, trailing steer, or follow-up) with cancellation,
    /// streaming event delivery, and optional weak-model fallback delivery.
    fn run_turn(
        &mut self,
        request: TurnRequest,
        tracked_turn_id: Option<&mut Option<String>>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<TurnOutcome, TurnEngineError>;

    /// All committed tool results currently recorded in the session transcript.
    fn committed_tool_results(&self) -> Vec<CommittedToolResult>;

    /// Four-stage request timing summary for the newest assistant turn, if any.
    fn latest_request_timing(&self) -> Option<TurnTimingSummary>;
}

/// Top-level neutral turn-engine factory: open/resume a session → run turns,
/// steer/cancel → observe streaming events, terminal outcome, and usage.
pub trait TurnEngine: Send + Sync {
    fn name(&self) -> &'static str;

    fn open_session(
        &self,
        request: TurnSessionOpenRequest<'_>,
    ) -> Result<Box<dyn TurnSession>, TurnEngineError>;
}

/// Whether a concrete turn engine is compiled into this build.
#[must_use]
pub const fn turn_engine_available() -> bool {
    cfg!(feature = "zenpi")
}

/// Honest fail-closed engine returned when no turn engine feature is enabled.
pub struct UnavailableTurnEngine;

impl TurnEngine for UnavailableTurnEngine {
    fn name(&self) -> &'static str {
        "unavailable"
    }

    fn open_session(
        &self,
        _request: TurnSessionOpenRequest<'_>,
    ) -> Result<Box<dyn TurnSession>, TurnEngineError> {
        Err(TurnEngineError::EngineUnavailable(
            "turn engine is not compiled in: enable feature `engine-zenpi` (cua-brain/zenpi)"
                .to_owned(),
        ))
    }
}

/// Return the active default [`TurnEngine`] compiled into this build.
#[must_use]
pub fn default_turn_engine() -> Box<dyn TurnEngine> {
    #[cfg(feature = "zenpi")]
    {
        Box::new(crate::zenpi_bridge::ZenpiTurnEngine)
    }
    #[cfg(not(feature = "zenpi"))]
    {
        Box::new(UnavailableTurnEngine)
    }
}

/// Convenience helper opening a [`TurnSession`] through [`default_turn_engine`].
pub fn open_turn_session(
    request: TurnSessionOpenRequest<'_>,
) -> Result<Box<dyn TurnSession>, TurnEngineError> {
    default_turn_engine().open_session(request)
}

// ---------------------------------------------------------------------------
// Neutral Scripted Model Backend (enables engine-agnostic integration tests)
// ---------------------------------------------------------------------------

/// Neutral snapshot of one model request handed to a [`ScriptedTurnBackend`].
#[derive(Clone, Debug)]
pub struct ScriptedTurnRequest {
    pub turn_id: String,
    pub instructions: Option<String>,
    pub turn_contents: Vec<String>,
    pub tool_names: Vec<String>,
}

/// Neutral scripted model completion returned by a [`ScriptedTurnBackend`].
#[derive(Clone, Debug, Default)]
pub struct ScriptedTurnCompletion {
    pub content: String,
    pub tool_calls: Vec<TurnToolCall>,
    pub usage: Option<TurnUsageDelta>,
}

/// Neutral scripted backend trait for driving real [`TurnSession`] execution
/// in offline tests without exposing underlying engine backend types.
pub trait ScriptedTurnBackend: Send + Sync {
    fn complete(
        &self,
        request: ScriptedTurnRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ScriptedTurnCompletion, String>;
}

/// Open a real [`TurnSession`] backed by a [`ScriptedTurnBackend`].
/// Returns `Err(TurnEngineError::EngineUnavailable(_))` when no turn engine is compiled in.
pub fn open_scripted_turn_session(
    journal_path: PathBuf,
    config: &TurnEngineConfig,
    runtime_handle: Handle,
    tool_host: Option<Arc<dyn ToolHost>>,
    context_provider: Option<Arc<dyn ContextProvider>>,
    fallback_port: Option<Arc<dyn FallbackPort>>,
    backend: Arc<dyn ScriptedTurnBackend>,
) -> Result<Box<dyn TurnSession>, TurnEngineError> {
    #[cfg(feature = "zenpi")]
    {
        crate::zenpi_bridge::open_scripted_turn_session_zenpi(
            journal_path,
            config,
            runtime_handle,
            tool_host,
            context_provider,
            fallback_port,
            backend,
        )
    }
    #[cfg(not(feature = "zenpi"))]
    {
        let _ = (
            journal_path,
            config,
            runtime_handle,
            tool_host,
            context_provider,
            fallback_port,
            backend,
        );
        Err(TurnEngineError::EngineUnavailable(
            "turn engine is not compiled in: enable feature `engine-zenpi` (cua-brain/zenpi)"
                .to_owned(),
        ))
    }
}

/// Preserve real upstream error details verbatim for local diagnostics after
/// trimming surrounding whitespace (no allowlist stripping or body truncation).
#[must_use]
pub fn safe_invalid_response_detail(detail: &str) -> String {
    detail.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_turn_engine_reports_honest_unavailable_error() {
        let engine = UnavailableTurnEngine;
        assert_eq!(engine.name(), "unavailable");
        assert!(TurnEngineError::EngineUnavailable("missing".into()).is_engine_unavailable());
        assert!(!TurnEngineError::EngineUnavailable("missing".into()).allows_fallback());
    }

    #[cfg(not(feature = "zenpi"))]
    #[test]
    fn no_zenpi_default_engine_fails_closed_honestly() {
        assert!(!turn_engine_available());
        let rt = tokio::runtime::Runtime::new().expect("rt");
        let tmp = tempfile::tempdir().expect("tmp");
        let cfg = TurnEngineConfig::new(tmp.path());
        struct DummyBackend;
        impl ScriptedTurnBackend for DummyBackend {
            fn complete(
                &self,
                _req: ScriptedTurnRequest,
                _is_cancelled: &dyn Fn() -> bool,
            ) -> Result<ScriptedTurnCompletion, String> {
                Ok(ScriptedTurnCompletion::default())
            }
        }
        let err = open_scripted_turn_session(
            tmp.path().join("s.jsonl"),
            &cfg,
            rt.handle().clone(),
            None,
            None,
            None,
            Arc::new(DummyBackend),
        )
        .err()
        .expect("must fail closed without zenpi");
        assert!(err.is_engine_unavailable(), "expected EngineUnavailable, got: {err:?}");
    }
}
