//! CUA wire-dialect codecs: declare provider tools and decode completed replies
//! directly into [`divekit_contract::CoreAction`] / [`divekit_contract::BrowserRequest`].
//!
//! Dialects are explicit per route (`CuaDialect`); model-name guessing is never
//! used. Every coordinate passes through [`divekit_contract::CoordMapper`] so 4K,
//! negative-origin multi-monitor and zoomed views resolve to the same
//! source-relative [`divekit_contract::NormPoint`].

pub mod anthropic;
pub mod gemini;
pub mod keys;
pub mod openai;
pub mod vlm;

use divekit_contract::{
    BatchCleanup, BrowserRequest, CoreAction, CoordMapper, DesktopDirect, DesktopDirectCapabilities,
    DesktopDirectOutcome, DirectActionError, DirectWindowInfo, HeldInputs, MAX_BATCH_STEPS, MouseButton, NormPoint,
    ObservationMeta, Rect, ServiceCapabilities, SettleOutcome, Target, WindowStateAction,
};
use serde_json::{Value, json};

/// Unified desktop batch step ceiling aligned with `ActionBlock::MAX_STEPS` / DeviceRuntime (128).
const DESKTOP_ACT_MAX_STEPS: usize = if MAX_BATCH_STEPS > 128 {
    MAX_BATCH_STEPS
} else {
    128
};

use crate::{
    browser_tools::{self, EGO_RUN_TOOL, EGO_STATUS_TOOL},
    routing::CuaDialect,
};

/// Minimal finish reason carried into [`decode`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodecFinishReason {
    #[default]
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Unknown,
}

/// Minimal tool-call envelope carried into [`decode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl CodecToolCall {
    pub fn args(&self) -> Result<Value, serde_json::Error> {
        if self.arguments.trim().is_empty() {
            Ok(json!({}))
        } else {
            serde_json::from_str(&self.arguments)
        }
    }
}

/// Minimal completed model reply consumed by [`decode`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodecReply {
    pub text: String,
    pub tool_calls: Vec<CodecToolCall>,
    pub finish_reason: CodecFinishReason,
}

/// Decoded arguments for the standard `tools`-dialect `desktop_observe` call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DesktopObserveArgs {
    pub roi: Option<Rect>,
    pub monitor_id: Option<String>,
    pub include_accessibility: Option<bool>,
}

/// Ordered intent produced by decoding one model call or text reply.
#[derive(Clone, Debug, PartialEq)]
pub enum DecodedIntent {
    Desktop(Vec<CoreAction>),
    Observe { roi: Option<Rect> },
    Browser(BrowserRequest),
    /// The provider requires explicit human confirmation before any action may
    /// be dispatched. `checks` preserves the provider's native check payload.
    RequiresConfirmation { reason: String, checks: Vec<Value> },
    Finished(String),
}

/// One decoded tool call correlated by its original provider call id.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedCall {
    pub call_id: String,
    pub tool_name: String,
    pub intent: DecodedIntent,
}

/// Provider-ready declarations for one dialect and current observation view.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DialectToolSpec {
    /// Function declarations in `{name, description, parameters}` form.
    pub tools: Vec<Value>,
    /// Raw provider-native tool entries emitted directly into `tools`.
    pub native_tools: Vec<Value>,
    /// Extra per-request HTTP headers (for example `anthropic-beta`).
    pub extra_headers: Vec<(String, String)>,
    /// Dialect-specific text appended to the system prompt.
    pub system_addendum: Option<String>,
}

/// Decode or declaration error surfaced to the turn driver.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    #[error("incomplete model reply: {0}")]
    IncompleteReply(String),
    #[error("invalid tool call: {0}")]
    InvalidCall(String),
    #[error("unsupported dialect action: {0}")]
    Unsupported(String),
}

/// Declare provider tools for `dialect` given the current observation `view`
/// and negotiated E1 [`ServiceCapabilities`].
pub fn declare(
    dialect: CuaDialect,
    view: &ObservationMeta,
    capabilities: ServiceCapabilities,
) -> DialectToolSpec {
    let mut spec = match dialect {
        CuaDialect::Tools => tools_declare(capabilities),
        CuaDialect::OpenaiComputer => openai::declare(view),
        CuaDialect::AnthropicComputer => anthropic::declare(view),
        CuaDialect::GeminiComputer => gemini::declare(view),
        CuaDialect::QwenVl => vlm::declare_qwen(),
        CuaDialect::UiTars => vlm::declare_uitars(),
    };
    if capabilities.ego_v1 && !matches!(dialect, CuaDialect::UiTars) {
        for schema in browser_tools::ego_tool_schemas() {
            if !spec.tools.iter().any(|tool| tool["name"] == schema["name"]) {
                spec.tools.push(schema);
            }
        }
    }
    spec
}

/// Decode a completed model reply into ordered calls. Truncated or
/// content-filtered replies are rejected and never yield executable actions.
pub fn decode(
    dialect: CuaDialect,
    reply: &CodecReply,
    view: &ObservationMeta,
    goal_space_name: &str,
) -> Result<Vec<DecodedCall>, CodecError> {
    if matches!(
        reply.finish_reason,
        CodecFinishReason::Length | CodecFinishReason::ContentFilter
    ) {
        return Err(CodecError::IncompleteReply(format!(
            "{:?}",
            reply.finish_reason
        )));
    }
    if reply.tool_calls.is_empty() {
        match dialect {
            CuaDialect::QwenVl => {
                let calls = vlm::decode_qwen_text(&reply.text, view)?;
                if !calls.is_empty() {
                    return Ok(calls);
                }
            }
            CuaDialect::UiTars => {
                let calls = vlm::decode_uitars_text(&reply.text, view)?;
                if !calls.is_empty() {
                    return Ok(calls);
                }
            }
            _ => {}
        }
        return Ok(vec![DecodedCall {
            call_id: String::new(),
            tool_name: String::new(),
            intent: DecodedIntent::Finished(reply.text.clone()),
        }]);
    }
    let mut decoded = Vec::with_capacity(reply.tool_calls.len());
    for call in &reply.tool_calls {
        let args = call.args().map_err(|_| {
            CodecError::InvalidCall(format!("tool '{}' arguments are not valid JSON", call.name))
        })?;
        let intent = decode_call(dialect, &call.id, &call.name, &args, view, goal_space_name)?;
        decoded.push(DecodedCall {
            call_id: call.id.clone(),
            tool_name: call.name.clone(),
            intent,
        });
    }
    Ok(decoded)
}

/// Decode one tool call payload independently so the turn driver can answer
/// each original call id even when a sibling call has invalid arguments.
pub fn decode_call(
    dialect: CuaDialect,
    call_id: &str,
    tool_name: &str,
    args: &Value,
    view: &ObservationMeta,
    goal_space_name: &str,
) -> Result<DecodedIntent, CodecError> {
    let _ = call_id;
    if matches!(tool_name, EGO_RUN_TOOL | EGO_STATUS_TOOL) {
        let request = browser_tools::parse_ego_tool_call(tool_name, args)
            .map_err(|error| CodecError::InvalidCall(error.to_string()))?;
        return Ok(DecodedIntent::Browser(request));
    }
    match dialect {
        CuaDialect::Tools => decode_tools_call(tool_name, args),
        CuaDialect::OpenaiComputer => openai::decode_call(tool_name, args, view),
        CuaDialect::AnthropicComputer => anthropic::decode_call(tool_name, args, view),
        CuaDialect::GeminiComputer => gemini::decode_call(tool_name, args, view, goal_space_name),
        CuaDialect::QwenVl => vlm::decode_qwen_call(tool_name, args, view),
        CuaDialect::UiTars => Err(CodecError::Unsupported(
            "UI-TARS emits <seed:tool_call> text blocks, not structured tool calls".into(),
        )),
    }
}

/// Builds the `CoordMapper` for one observation view.
pub(crate) fn mapper_for(view: &ObservationMeta) -> Result<CoordMapper, CodecError> {
    view.geometry
        .mapper()
        .map_err(|error| CodecError::InvalidCall(format!("invalid view geometry: {error}")))
}

/// Rejects missing, non-numeric or non-finite JSON numbers explicitly instead
/// of substituting defaults.
pub(crate) fn required_number(object: &serde_json::Map<String, Value>, field: &str, context: &str) -> Result<f64, CodecError> {
    let value = object
        .get(field)
        .ok_or_else(|| CodecError::InvalidCall(format!("missing required field '{field}' for {context}")))?;
    let number = value
        .as_f64()
        .filter(|number| number.is_finite())
        .ok_or_else(|| CodecError::InvalidCall(format!("field '{field}' for {context} must be a finite number")))?;
    Ok(number)
}

pub(crate) fn optional_number(
    object: &serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<Option<f64>, CodecError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite())
            .map(Some)
            .ok_or_else(|| CodecError::InvalidCall(format!("field '{field}' for {context} must be a finite number"))),
    }
}

pub(crate) fn required_string(
    object: &serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<String, CodecError> {
    object
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| CodecError::InvalidCall(format!("missing required string field '{field}' for {context}")))
}

pub(crate) fn optional_string(
    object: &serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<Option<String>, CodecError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(CodecError::InvalidCall(format!(
            "field '{field}' for {context} must be a string"
        ))),
    }
}

pub(crate) fn mouse_button(value: Option<&str>, context: &str) -> Result<MouseButton, CodecError> {
    match value.unwrap_or("left").trim().to_ascii_lowercase().as_str() {
        "left" => Ok(MouseButton::Left),
        "right" => Ok(MouseButton::Right),
        "middle" => Ok(MouseButton::Middle),
        other => Err(CodecError::InvalidCall(format!(
            "unsupported mouse button '{other}' for {context}"
        ))),
    }
}

/// Converts a positive pixel magnitude to bounded wheel ticks in `1..=20`.
pub(crate) fn pixels_to_ticks(magnitude: f64) -> i64 {
    let raw = if magnitude.abs() >= 100.0 {
        (magnitude.abs() / 100.0).round()
    } else {
        magnitude.abs().round()
    };
    (raw as i64).clamp(1, 20)
}

// ---------------------------------------------------------------------------
// Standard `tools` dialect: desktop_act({steps}),
// desktop_observe({roi?, monitor_id?, include_accessibility?})
// + native ego_run / ego_status.
// ---------------------------------------------------------------------------

fn tools_declare(capabilities: ServiceCapabilities) -> DialectToolSpec {
    let point = json!({
        "type": "object",
        "description": "Normalized fraction of the full focused source frame: (0,0) top-left, (1,1) bottom-right.",
        "properties": {
            "x": {"type": "number", "minimum": 0, "maximum": 1},
            "y": {"type": "number", "minimum": 0, "maximum": 1}
        },
        "required": ["x", "y"],
        "additionalProperties": false
    });
    let rect = json!({
        "type": "object",
        "description": "Physical ROI in virtual-desktop pixels (same frame as the current source observation).",
        "properties": {
            "x": {"type": "integer"},
            "y": {"type": "integer"},
            "width": {"type": "integer", "minimum": 1},
            "height": {"type": "integer", "minimum": 1}
        },
        "required": ["x", "y", "width", "height"],
        "additionalProperties": false
    });
    let mut tools = Vec::new();
    if capabilities.desktop_batch {
        tools.push(json!({
            "name": "desktop_act",
            "description": "Execute 1..128 deterministic desktop actions as one flat batch bound to the current focused observation frame. Prefer batching multiple deterministic clicks, checkbox toggles, text inputs, and submit/confirm clicks on the same static form or screen into one steps array (1 turn instead of 1 step per turn). All target/from/to coordinates are normalized [0,1] fractions of the FULL focused source frame (never relative to a zoomed roi crop). Example: {\"steps\":[{\"op\":\"click\",\"target\":{\"x\":0.3,\"y\":0.4}},{\"op\":\"click\",\"target\":{\"x\":0.3,\"y\":0.5}},{\"op\":\"click\",\"target\":{\"x\":0.5,\"y\":0.8}}]}",
            "parameters": {
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": DESKTOP_ACT_MAX_STEPS,
                        "items": {
                            "type": "object",
                            "description": "One strict action step: op plus op-specific fields.",
                            "properties": {
                                "op": {
                                    "type": "string",
                                    "enum": [
                                        "move", "click", "mouse_down", "mouse_up", "drag", "scroll",
                                        "key", "key_down", "key_up", "release_all", "text", "wait_ms"
                                    ]
                                },
                                "target": point,
                                "from": point,
                                "to": point,
                                "button": {"type": "string", "enum": ["left", "middle", "right"]},
                                "count": {"type": "integer", "minimum": 1, "maximum": 255},
                                "delta": {"type": "integer", "minimum": -20, "maximum": 20},
                                "chord": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                                "key": {"type": "string"},
                                "text": {"type": "string"},
                                "ms": {"type": "integer", "minimum": 0}
                            },
                            "required": ["op"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["steps"],
                "additionalProperties": false
            }
        }));
    }
    if capabilities.observe_view {
        tools.push(json!({
            "name": "desktop_observe",
            "description": "Observe the desktop. By default focuses the active monitor while listing all shared displays in monitors (and current display in monitor_id). Pass monitor_id (from monitors[].id, or \"all\"/\"virtual\" for the full virtual desktop) to switch displays anytime; pass include_accessibility:true only when you need the active window UIA control tree; omit roi ({}) to capture a fresh frame or provide roi ({x,y,width,height} in virtual-desktop physical pixels) to zoom the current source frame without capturing a new screen.",
            "parameters": {
                "type": "object",
                "properties": {
                    "roi": rect,
                    "monitor_id": {
                        "type": "string",
                        "description": "Optional display ID from monitors[].id to switch and remember the active monitor, or \"all\"/\"virtual\" for the full virtual desktop."
                    },
                    "include_accessibility": {
                        "type": "boolean",
                        "description": "Optional flag to include the bounded UIA accessibility tree of the active window (defaults to false for visual turns)."
                    }
                },
                "additionalProperties": false
            }
        }));
    }
    DialectToolSpec {
        tools,
        native_tools: Vec::new(),
        extra_headers: Vec::new(),
        system_addendum: Some(
            "Default observations focus the active monitor while listing all shared monitors; switch anytime via desktop_observe({monitor_id}). Coordinates for desktop_act are normalized [0,1] fractions of the full focused source bounds; desktop_observe roi is virtual-desktop physical pixels on the existing source frame. Batch multiple deterministic clicks/inputs on the same static form into one desktop_act steps array (1..64) and verify target evidence from the post-action observation."
                .into(),
        ),
    }
}

fn args_object<'a>(
    args: &'a Value,
    context: &str,
) -> Result<&'a serde_json::Map<String, Value>, CodecError> {
    args.as_object()
        .ok_or_else(|| CodecError::InvalidCall(format!("{context} arguments must be a JSON object")))
}

fn reject_unknown_fields(
    object: &serde_json::Map<String, Value>,
    allowed: &[&str],
    context: &str,
) -> Result<(), CodecError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(CodecError::InvalidCall(format!(
                "unknown field '{key}' for {context}"
            )));
        }
    }
    Ok(())
}

fn required_i32(object: &serde_json::Map<String, Value>, field: &str, context: &str) -> Result<i32, CodecError> {
    let value = object
        .get(field)
        .ok_or_else(|| CodecError::InvalidCall(format!("missing required field '{field}' for {context}")))?;
    let number = value
        .as_i64()
        .and_then(|number| i32::try_from(number).ok())
        .ok_or_else(|| CodecError::InvalidCall(format!("field '{field}' for {context} must be an i32 integer")))?;
    Ok(number)
}

fn required_u32(object: &serde_json::Map<String, Value>, field: &str, context: &str) -> Result<u32, CodecError> {
    let value = object
        .get(field)
        .ok_or_else(|| CodecError::InvalidCall(format!("missing required field '{field}' for {context}")))?;
    let number = value
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| CodecError::InvalidCall(format!("field '{field}' for {context} must be a u32 integer")))?;
    Ok(number)
}

fn parse_target(value: &Value, context: &str) -> Result<Target, CodecError> {
    let object = value
        .as_object()
        .ok_or_else(|| CodecError::InvalidCall(format!("{context} must be an object with x and y")))?;
    reject_unknown_fields(object, &["x", "y"], context)?;
    let x = required_number(object, "x", context)?;
    let y = required_number(object, "y", context)?;
    if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
        return Err(CodecError::InvalidCall(format!(
            "target point ({x}, {y}) must be finite within [0, 1]"
        )));
    }
    Ok(Target::Point(NormPoint { x, y }))
}

fn required_target(
    object: &serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<Target, CodecError> {
    let value = object
        .get(field)
        .ok_or_else(|| CodecError::InvalidCall(format!("missing required field '{field}' for {context}")))?;
    parse_target(value, &format!("{field} of {context}"))
}

fn optional_target(
    object: &serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<Option<Target>, CodecError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse_target(value, &format!("{field} of {context}")).map(Some),
    }
}

fn optional_button(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<MouseButton, CodecError> {
    match object.get("button") {
        None => Ok(MouseButton::Left),
        Some(Value::String(text)) => match text.as_str() {
            "left" => Ok(MouseButton::Left),
            "middle" => Ok(MouseButton::Middle),
            "right" => Ok(MouseButton::Right),
            other => Err(CodecError::InvalidCall(format!(
                "unsupported mouse button '{other}' for {context}"
            ))),
        },
        Some(_) => Err(CodecError::InvalidCall(format!(
            "field 'button' for {context} must be a string"
        ))),
    }
}

fn parse_act_step(step: &Value, index: usize) -> Result<CoreAction, CodecError> {
    let context = format!("desktop_act step {index}");
    let object = step
        .as_object()
        .ok_or_else(|| CodecError::InvalidCall(format!("{context} must be a JSON object")))?;
    let op = object
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| CodecError::InvalidCall(format!("missing required string field 'op' for {context}")))?;
    match op {
        "move" => {
            reject_unknown_fields(object, &["op", "target"], &context)?;
            Ok(CoreAction::Move {
                target: required_target(object, "target", &context)?,
            })
        }
        "click" => {
            reject_unknown_fields(object, &["op", "target", "button", "count"], &context)?;
            let target = required_target(object, "target", &context)?;
            let button = optional_button(object, &context)?;
            let count = match object.get("count") {
                None => 1,
                Some(value) => {
                    let raw = value.as_u64().ok_or_else(|| {
                        CodecError::InvalidCall(format!("field 'count' for {context} must be an unsigned integer"))
                    })?;
                    if raw == 0 || raw > u64::from(u8::MAX) {
                        return Err(CodecError::InvalidCall(format!(
                            "click.count for {context} must be between 1 and 255"
                        )));
                    }
                    raw as u8
                }
            };
            Ok(CoreAction::Click { target, button, count })
        }
        "mouse_down" | "mouse_up" => {
            reject_unknown_fields(object, &["op", "target", "button"], &context)?;
            let target = optional_target(object, "target", &context)?;
            let button = optional_button(object, &context)?;
            if op == "mouse_down" {
                Ok(CoreAction::MouseDown { target, button })
            } else {
                Ok(CoreAction::MouseUp { target, button })
            }
        }
        "drag" => {
            reject_unknown_fields(object, &["op", "from", "to"], &context)?;
            let from = required_target(object, "from", &context)?;
            let to = required_target(object, "to", &context)?;
            Ok(CoreAction::Drag { from, to })
        }
        "scroll" => {
            reject_unknown_fields(object, &["op", "target", "delta"], &context)?;
            let target = required_target(object, "target", &context)?;
            let delta = object
                .get("delta")
                .ok_or_else(|| CodecError::InvalidCall(format!("missing required field 'delta' for {context}")))?
                .as_i64()
                .and_then(|number| i32::try_from(number).ok())
                .ok_or_else(|| CodecError::InvalidCall(format!("field 'delta' for {context} must be an integer")))?;
            if delta == 0 || !(-20..=20).contains(&delta) {
                return Err(CodecError::InvalidCall(
                    "scroll.delta must be a nonzero integer in [-20, 20]".into(),
                ));
            }
            Ok(CoreAction::Scroll { target, delta })
        }
        "key" => {
            reject_unknown_fields(object, &["op", "chord"], &context)?;
            let array = object
                .get("chord")
                .and_then(Value::as_array)
                .ok_or_else(|| CodecError::InvalidCall(format!("missing required array field 'chord' for {context}")))?;
            let mut raw = Vec::with_capacity(array.len());
            for item in array {
                let key = item
                    .as_str()
                    .ok_or_else(|| CodecError::InvalidCall(format!("'chord' entries for {context} must be strings")))?;
                raw.push(key.to_owned());
            }
            let chord =
                keys::normalize_chord(&raw).map_err(|error| CodecError::InvalidCall(error.to_string()))?;
            Ok(CoreAction::Key { chord })
        }
        "key_down" | "key_up" => {
            reject_unknown_fields(object, &["op", "key"], &context)?;
            let raw = required_string(object, "key", &context)?;
            let key = keys::normalize_key(&raw).map_err(|error| CodecError::InvalidCall(error.to_string()))?;
            if op == "key_down" {
                Ok(CoreAction::KeyDown { key })
            } else {
                Ok(CoreAction::KeyUp { key })
            }
        }
        "release_all" => {
            reject_unknown_fields(object, &["op"], &context)?;
            Ok(CoreAction::ReleaseAll)
        }
        "text" => {
            reject_unknown_fields(object, &["op", "text"], &context)?;
            let text = required_string(object, "text", &context)?;
            if text.is_empty() {
                return Err(CodecError::InvalidCall("text must not be empty".into()));
            }
            Ok(CoreAction::Text(text))
        }
        "wait_ms" => {
            reject_unknown_fields(object, &["op", "ms"], &context)?;
            let ms = object
                .get("ms")
                .ok_or_else(|| CodecError::InvalidCall(format!("missing required field 'ms' for {context}")))?
                .as_u64()
                .ok_or_else(|| CodecError::InvalidCall(format!("field 'ms' for {context} must be a non-negative integer")))?;
            Ok(CoreAction::WaitMs(ms))
        }
        other => Err(CodecError::InvalidCall(format!(
            "unsupported desktop_act op '{other}' for {context}"
        ))),
    }
}

fn parse_rect(value: &Value, context: &str) -> Result<Rect, CodecError> {
    let object = value
        .as_object()
        .ok_or_else(|| CodecError::InvalidCall(format!("{context} must be an object")))?;
    reject_unknown_fields(object, &["x", "y", "width", "height"], context)?;
    let rect = Rect {
        x: required_i32(object, "x", context)?,
        y: required_i32(object, "y", context)?,
        width: required_u32(object, "width", context)?,
        height: required_u32(object, "height", context)?,
    };
    rect.validate()
        .map_err(|error| CodecError::InvalidCall(format!("invalid roi: {error}")))?;
    Ok(rect)
}

/// Decode `desktop_observe` arguments for the `tools` dialect (`roi`,
/// `monitor_id`, `include_accessibility`).
pub fn decode_desktop_observe(args: &Value) -> Result<DesktopObserveArgs, CodecError> {
    let object = args_object(args, "desktop_observe")?;
    reject_unknown_fields(
        object,
        &["roi", "monitor_id", "include_accessibility"],
        "desktop_observe",
    )?;
    let roi = match object.get("roi") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_rect(value, "desktop_observe.roi")?),
    };
    let monitor_id = match optional_string(object, "monitor_id", "desktop_observe")? {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(CodecError::InvalidCall(
                    "field 'monitor_id' for desktop_observe must not be empty".into(),
                ));
            }
            Some(trimmed.to_owned())
        }
    };
    let include_accessibility = match object.get("include_accessibility") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => {
            return Err(CodecError::InvalidCall(
                "field 'include_accessibility' for desktop_observe must be a boolean".into(),
            ));
        }
    };
    Ok(DesktopObserveArgs {
        roi,
        monitor_id,
        include_accessibility,
    })
}

fn decode_tools_call(tool_name: &str, args: &Value) -> Result<DecodedIntent, CodecError> {
    match tool_name {
        "desktop_act" => {
            let object = args_object(args, "desktop_act")?;
            reject_unknown_fields(object, &["steps"], "desktop_act")?;
            let steps = object
                .get("steps")
                .and_then(Value::as_array)
                .ok_or_else(|| CodecError::InvalidCall("desktop_act requires a 'steps' array".into()))?;
            if steps.is_empty() {
                return Err(CodecError::InvalidCall(
                    "desktop_act.steps must contain at least one step".into(),
                ));
            }
            if steps.len() > DESKTOP_ACT_MAX_STEPS {
                return Err(CodecError::InvalidCall(format!(
                    "desktop_act.steps length {} exceeds maximum of {DESKTOP_ACT_MAX_STEPS}",
                    steps.len()
                )));
            }
            let actions = steps
                .iter()
                .enumerate()
                .map(|(index, step)| parse_act_step(step, index))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(DecodedIntent::Desktop(actions))
        }
        "desktop_observe" => {
            let parsed = decode_desktop_observe(args)?;
            Ok(DecodedIntent::Observe { roi: parsed.roi })
        }
        other => Err(CodecError::InvalidCall(format!(
            "unknown tool '{other}' in tools dialect"
        ))),
    }
}

// ===========================================================================
// Native desktop functions: canonical schemas (63a §1.2) + tolerant ingress
// normalization (63a §1.3/§3.1) + compact model-facing receipt projections
// (63a §1.5).
// ===========================================================================

/// Canonical native desktop function names for Form B BYOK (63a §1.2).
pub const NATIVE_DESKTOP_TOOL_NAMES: [&str; 11] = [
    "launch_app",
    "open_url",
    "list_windows",
    "focus_window",
    "set_window_state",
    "set_window_bounds",
    "ui_press",
    "ui_set",
    "ui_focus",
    "desktop_observe",
    "desktop_act",
];

/// Returns `true` when `name` is one of the 11 canonical native desktop functions.
pub fn is_native_desktop_tool(name: &str) -> bool {
    NATIVE_DESKTOP_TOOL_NAMES.contains(&name)
}

fn native_point_axis_schema() -> Value {
    json!({"type": "integer", "minimum": 0, "maximum": 1000})
}

fn native_zoom_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "x": {"type": "integer", "minimum": 0, "maximum": 999},
            "y": {"type": "integer", "minimum": 0, "maximum": 999},
            "width": {"type": "integer", "minimum": 1, "maximum": 1000},
            "height": {"type": "integer", "minimum": 1, "maximum": 1000}
        },
        "required": ["x", "y", "width", "height"],
        "additionalProperties": false
    })
}

fn native_element_properties() -> Value {
    json!({"element": {"type": "string", "minLength": 1}})
}

/// Canonical `{name, description, parameters}` declarations for the 11 native
/// desktop functions (63a §1.2), filtered strictly by negotiated capabilities.
///
/// Legacy alias spellings never appear in the model-visible schema; they are
/// accepted only by the tolerant ingress decoders below.
pub fn native_desktop_declarations(
    service_caps: ServiceCapabilities,
    direct_caps: DesktopDirectCapabilities,
) -> Vec<Value> {
    let mut tools = Vec::with_capacity(NATIVE_DESKTOP_TOOL_NAMES.len());
    if direct_caps.launch_app {
        tools.push(json!({
            "name": "launch_app",
            "description": "按应用名或本机可执行文件启动并前置。已有窗口先复用，启动中勿重开。",
            "parameters": {
                "type": "object",
                "properties": {
                    "app": {"type": "string", "minLength": 1}
                },
                "required": ["app"],
                "additionalProperties": false
            }
        }));
    }
    if direct_caps.open_url {
        tools.push(json!({
            "name": "open_url",
            "description": "用本机默认浏览器打开完整 HTTP(S) 网址。",
            "parameters": {
                "type": "object",
                "properties": {
                    "url": {"type": "string", "format": "uri", "pattern": "^[Hh][Tt][Tt][Pp][Ss]?://"}
                },
                "required": ["url"],
                "additionalProperties": false
            }
        }));
    }
    if direct_caps.list_windows {
        tools.push(json!({
            "name": "list_windows",
            "description": "列可见或最小化窗口。按应用名或标题查找，不切焦点。",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"}
                },
                "additionalProperties": false
            }
        }));
    }
    if direct_caps.focus_window {
        tools.push(json!({
            "name": "focus_window",
            "description": "按返回的窗口 ID、应用名或唯一标题激活现有窗口，必要时还原。",
            "parameters": {
                "type": "object",
                "properties": {
                    "window": {"type": "string", "minLength": 1}
                },
                "required": ["window"],
                "additionalProperties": false
            }
        }));
    }
    if direct_caps.set_window_state {
        tools.push(json!({
            "name": "set_window_state",
            "description": "调整已有窗口状态。close 只请求正常关闭，遇到保存对话框先看结果。",
            "parameters": {
                "type": "object",
                "properties": {
                    "window": {"type": "string", "minLength": 1},
                    "state": {"enum": ["minimize", "maximize", "restore", "close"]}
                },
                "required": ["window", "state"],
                "additionalProperties": false
            }
        }));
    }
    if direct_caps.set_window_bounds {
        tools.push(json!({
            "name": "set_window_bounds",
            "description": "移动或缩放窗口到指定屏工作区内的千分比矩形。省略 monitor_id 使用该窗所在屏。",
            "parameters": {
                "type": "object",
                "properties": {
                    "window": {"type": "string", "minLength": 1},
                    "monitor_id": {"type": "string", "minLength": 1},
                    "x": {"type": "integer", "minimum": 0, "maximum": 999},
                    "y": {"type": "integer", "minimum": 0, "maximum": 999},
                    "width": {"type": "integer", "minimum": 1, "maximum": 1000},
                    "height": {"type": "integer", "minimum": 1, "maximum": 1000}
                },
                "required": ["window", "x", "y", "width", "height"],
                "additionalProperties": false
            }
        }));
    }
    if direct_caps.ui_press {
        tools.push(json!({
            "name": "ui_press",
            "description": "按当前控件表的 element（如 s0000002a:7）或唯一可见文字直接激活。",
            "parameters": {
                "type": "object",
                "properties": native_element_properties(),
                "required": ["element"],
                "additionalProperties": false
            }
        }));
    }
    if direct_caps.ui_set {
        tools.push(json!({
            "name": "ui_set",
            "description": "把指定输入控件的整个值替换为 value 并读回；空串清空，不提交。",
            "parameters": {
                "type": "object",
                "properties": {
                    "element": {"type": "string", "minLength": 1},
                    "value": {"type": "string"}
                },
                "required": ["element", "value"],
                "additionalProperties": false
            }
        }));
    }
    if direct_caps.ui_focus {
        tools.push(json!({
            "name": "ui_focus",
            "description": "把键盘焦点移至指定控件并核实，不点击或改值。",
            "parameters": {
                "type": "object",
                "properties": native_element_properties(),
                "required": ["element"],
                "additionalProperties": false
            }
        }));
    }
    if service_caps.observe_view {
        tools.push(json!({
            "name": "desktop_observe",
            "description": "{} 刷新当前屏；monitor_id 切屏，all 为全桌面。zoom 从当前原帧裁图，x,y,width,height 均用全图 0..1000。",
            "parameters": {
                "type": "object",
                "properties": {
                    "monitor_id": {"type": "string", "minLength": 1},
                    "include_accessibility": {"type": "boolean"},
                    "zoom": native_zoom_schema()
                },
                "additionalProperties": false
            }
        }));
    }
    if service_caps.desktop_batch {
        tools.push(json!({
            "name": "desktop_act",
            "description": "按顺序执行已确定的 steps，批末自动回看。点位默认全图 0..1000；zoom_relative=true 整批按当前裁图 0..1000。连续画线用 stroke 点列，key 如 Enter、Ctrl+N。",
            "parameters": {
                "type": "object",
                "properties": {
                    "zoom_relative": {"type": "boolean", "default": false},
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "oneOf": [
                                {
                                    "type": "object",
                                    "properties": {
                                        "op": {"const": "move"},
                                        "x": native_point_axis_schema(),
                                        "y": native_point_axis_schema()
                                    },
                                    "required": ["op", "x", "y"],
                                    "additionalProperties": false
                                },
                                {
                                    "type": "object",
                                    "properties": {
                                        "op": {"const": "click"},
                                        "x": native_point_axis_schema(),
                                        "y": native_point_axis_schema(),
                                        "button": {"enum": ["left", "middle", "right"], "default": "left"},
                                        "count": {"type": "integer", "minimum": 1, "maximum": 255, "default": 1},
                                        "target_text": {"type": "string", "minLength": 1}
                                    },
                                    "required": ["op", "x", "y"],
                                    "additionalProperties": false
                                },
                                {
                                    "type": "object",
                                    "properties": {
                                        "op": {"enum": ["mouse_down", "mouse_up"]},
                                        "x": native_point_axis_schema(),
                                        "y": native_point_axis_schema(),
                                        "button": {"enum": ["left", "middle", "right"], "default": "left"}
                                    },
                                    "required": ["op"],
                                    "dependentRequired": {"x": ["y"], "y": ["x"]},
                                    "additionalProperties": false
                                },
                                {
                                    "type": "object",
                                    "properties": {
                                        "op": {"const": "drag"},
                                        "x": native_point_axis_schema(),
                                        "y": native_point_axis_schema(),
                                        "to_x": native_point_axis_schema(),
                                        "to_y": native_point_axis_schema()
                                    },
                                    "required": ["op", "x", "y", "to_x", "to_y"],
                                    "additionalProperties": false
                                },
                                {
                                    "type": "object",
                                    "properties": {
                                        "op": {"const": "stroke"},
                                        "points": {
                                            "type": "array",
                                            "minItems": 2,
                                            "items": {
                                                "type": "array",
                                                "minItems": 2,
                                                "maxItems": 2,
                                                "items": native_point_axis_schema()
                                            },
                                            "description": "至少 2 个 [x,y] 顶点，首点按下依次经过各点并在末点抬起"
                                        },
                                        "button": {"enum": ["left", "middle", "right"], "default": "left"}
                                    },
                                    "required": ["op", "points"],
                                    "additionalProperties": false
                                },
                                {
                                    "type": "object",
                                    "properties": {
                                        "op": {"const": "scroll"},
                                        "x": native_point_axis_schema(),
                                        "y": native_point_axis_schema(),
                                        "delta": {
                                            "type": "integer",
                                            "minimum": -20,
                                            "maximum": 20,
                                            "not": {"const": 0},
                                            "description": "滚轮格数，正上负下"
                                        }
                                    },
                                    "required": ["op", "x", "y", "delta"],
                                    "additionalProperties": false
                                },
                                {
                                    "type": "object",
                                    "properties": {
                                        "op": {"enum": ["key", "key_down", "key_up"]},
                                        "key": {
                                            "type": "string",
                                            "minLength": 1,
                                            "description": "key 可用 Ctrl+N；按住或松开只写单键"
                                        }
                                    },
                                    "required": ["op", "key"],
                                    "additionalProperties": false
                                },
                                {
                                    "type": "object",
                                    "properties": {
                                        "op": {"const": "text"},
                                        "text": {"type": "string", "minLength": 1}
                                    },
                                    "required": ["op", "text"],
                                    "additionalProperties": false
                                },
                                {
                                    "type": "object",
                                    "properties": {"op": {"const": "release_all"}},
                                    "required": ["op"],
                                    "additionalProperties": false
                                },
                                {
                                    "type": "object",
                                    "properties": {
                                        "op": {"const": "wait_ms"},
                                        "ms": {"type": "integer", "minimum": 0}
                                    },
                                    "required": ["op", "ms"],
                                    "additionalProperties": false
                                }
                            ]
                        }
                    }
                },
                "required": ["steps"],
                "additionalProperties": false
            }
        }));
    }
    tools
}

// ---------------------------------------------------------------------------
// Tolerant native desktop ingress types
// ---------------------------------------------------------------------------

/// Coordinate unit resolved for one normalized point (63a §1.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedCoordUnit {
    Normalized1000,
    Normalized01,
    ImagePixels,
    TargetPixels,
}

impl ResolvedCoordUnit {
    /// Canonical `unit` string reported in compact receipts.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normalized1000 => "normalized_1000",
            Self::Normalized01 => "normalized_01",
            Self::ImagePixels => "image_pixels",
            Self::TargetPixels => "target_pixels",
        }
    }
}

/// One normalized `desktop_act` step with coordinates resolved to both
/// full-source norm1000 and physical desktop pixels (63a §1.3/§3.1).
///
/// For `CoreAction::Drag`, `resolved_norm1000` and `resolved_physical` keep
/// their original backward-compatible meaning of the drag start point, while
/// `resolved_end_norm1000` and `resolved_end_physical` carry the drag end point.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedActStep {
    pub index: usize,
    pub action: CoreAction,
    pub resolved_norm1000: Option<[u16; 2]>,
    pub resolved_physical: Option<(i32, i32)>,
    pub resolved_end_norm1000: Option<[u16; 2]>,
    pub resolved_end_physical: Option<(i32, i32)>,
    pub unit: Option<ResolvedCoordUnit>,
    pub target_text: Option<String>,
    pub zoom_relative: bool,
}

/// Correspondence between one input `{"op": "stroke", "points": [...]}` step
/// and its expanded `MouseDown -> Move... -> MouseUp` slice in
/// [`DecodedNativeActBatch::steps`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedStrokeSpan {
    /// 0-based index of the `stroke` object in the caller's `steps` array.
    pub input_step_index: usize,
    /// Inclusive start index in `DecodedNativeActBatch::steps` (`mouse_down`).
    pub expanded_start: usize,
    /// Exclusive end index in `DecodedNativeActBatch::steps` (past `mouse_up`).
    pub expanded_end: usize,
    /// Number of vertices in the stroke (`>= 2`).
    pub point_count: usize,
    /// First vertex in full-source `0..1000`.
    pub start_norm1000: [u16; 2],
    /// Last vertex in full-source `0..1000`.
    pub end_norm1000: [u16; 2],
}

/// Fully pre-parsed native `desktop_act` batch; every step resolves before any
/// execution starts.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedNativeActBatch {
    pub steps: Vec<DecodedActStep>,
    pub stroke_spans: Vec<DecodedStrokeSpan>,
    pub zoom_relative: bool,
}

/// Structured decode failure pointing at the exact step/field and carrying a
/// valid retry example (63a §1.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeBatchDecodeError {
    pub code: String,
    pub failed_index: usize,
    pub field: Option<String>,
    pub hint: String,
    pub example: Value,
}

impl std::fmt::Display for NativeBatchDecodeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.hint)
    }
}

impl std::error::Error for NativeBatchDecodeError {}

/// Half-open `0..1000` normalized rectangle in full-source thousandths
/// (63a §3.1 zoom / window-bounds area math).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Norm1000Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Norm1000Rect {
    /// Converts to a half-open physical rectangle:
    /// `left = ox + floor(x*w/1000)`, `right = ox + ceil((x+width)*w/1000)`.
    pub fn to_physical_rect(self, source_bounds: Rect) -> Result<Rect, String> {
        self.validate_bounds()?;
        source_bounds
            .validate()
            .map_err(|error| format!("invalid source_bounds {source_bounds:?}: {error}"))?;
        let w = i64::from(source_bounds.width);
        let h = i64::from(source_bounds.height);
        let ox = i64::from(source_bounds.x);
        let oy = i64::from(source_bounds.y);
        let left = ox + (i64::from(self.x) * w) / 1000;
        let right = ox + (i64::from(self.x + self.width) * w + 999) / 1000;
        let top = oy + (i64::from(self.y) * h) / 1000;
        let bottom = oy + (i64::from(self.y + self.height) * h + 999) / 1000;
        let x = i32::try_from(left).map_err(|_| format!("physical left edge {left} overflows i32"))?;
        let y = i32::try_from(top).map_err(|_| format!("physical top edge {top} overflows i32"))?;
        let width = u32::try_from(right - left).map_err(|_| format!("physical width {} invalid", right - left))?;
        let height = u32::try_from(bottom - top).map_err(|_| format!("physical height {} invalid", bottom - top))?;
        let rect = Rect { x, y, width, height };
        rect.validate()
            .map_err(|error| format!("invalid physical rect {rect:?}: {error}"))?;
        Ok(rect)
    }

    fn validate_bounds(self) -> Result<(), String> {
        if self.x > 999 || self.y > 999 {
            return Err(format!("x and y must be within 0..=999, got ({}, {})", self.x, self.y));
        }
        if self.width == 0 || self.height == 0 {
            return Err(format!("width and height must be >= 1, got ({}x{})", self.width, self.height));
        }
        if u32::from(self.x) + u32::from(self.width) > 1000 {
            return Err(format!(
                "x + width must be <= 1000, got {}+{}",
                self.x, self.width
            ));
        }
        if u32::from(self.y) + u32::from(self.height) > 1000 {
            return Err(format!(
                "y + height must be <= 1000, got {}+{}",
                self.y, self.height
            ));
        }
        Ok(())
    }
}

/// Decoded native `desktop_observe` arguments (63a §1.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedNativeObserve {
    pub monitor_id: Option<String>,
    pub include_accessibility: Option<bool>,
    pub zoom: Option<Norm1000Rect>,
    pub legacy_roi: Option<Rect>,
    pub overlay: String,
}

// ---------------------------------------------------------------------------
// Error/example helpers
// ---------------------------------------------------------------------------

fn native_error(
    code: &str,
    failed_index: usize,
    field: Option<&str>,
    hint: impl Into<String>,
    example: Value,
) -> NativeBatchDecodeError {
    NativeBatchDecodeError {
        code: code.to_owned(),
        failed_index,
        field: field.map(str::to_owned),
        hint: hint.into(),
        example,
    }
}

fn native_batch_example() -> Value {
    json!({"steps": [{"op": "click", "x": 500, "y": 500}]})
}

fn native_step_example(op: &str) -> Value {
    match op {
        "move" => json!({"steps": [{"op": "move", "x": 500, "y": 500}]}),
        "mouse_down" => json!({"steps": [{"op": "mouse_down", "x": 500, "y": 500, "button": "left"}]}),
        "mouse_up" => json!({"steps": [{"op": "mouse_up", "x": 500, "y": 500, "button": "left"}]}),
        "drag" => json!({"steps": [{"op": "drag", "x": 100, "y": 100, "to_x": 800, "to_y": 700}]}),
        "stroke" => json!({"steps": [{"op": "stroke", "points": [[200, 200], [320, 240], [420, 200]]}]}),
        "scroll" => json!({"steps": [{"op": "scroll", "x": 500, "y": 500, "delta": -3}]}),
        "key" => json!({"steps": [{"op": "key", "key": "Ctrl+N"}]}),
        "key_down" => json!({"steps": [{"op": "key_down", "key": "shift"}]}),
        "key_up" => json!({"steps": [{"op": "key_up", "key": "shift"}]}),
        "text" => json!({"steps": [{"op": "text", "text": "hello"}]}),
        "release_all" => json!({"steps": [{"op": "release_all"}]}),
        "wait_ms" => json!({"steps": [{"op": "wait_ms", "ms": 100}]}),
        _ => native_batch_example(),
    }
}

fn native_observe_example() -> Value {
    json!({"zoom": {"x": 0, "y": 0, "width": 500, "height": 500}})
}

// ---------------------------------------------------------------------------
// Coordinate resolution (63a §1.3/§3.1)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct ResolvedPoint {
    physical: (i32, i32),
    norm: NormPoint,
    norm1000: [u16; 2],
    unit: ResolvedCoordUnit,
}

fn native_norm1000_from_physical(bounds: Rect, x: i32, y: i32) -> [u16; 2] {
    let axis = |coord: i32, origin: i32, length: u32| -> u16 {
        if length <= 1 {
            return 0;
        }
        let rel = i64::from(coord) - i64::from(origin);
        let clamped = rel.clamp(0, i64::from(length - 1));
        let scaled = (clamped as f64 * 1000.0 / f64::from(length - 1)).round();
        scaled.clamp(0.0, 1000.0) as u16
    };
    [axis(x, bounds.x, bounds.width), axis(y, bounds.y, bounds.height)]
}

fn native_parse_coord_mode(raw: &str) -> Option<ResolvedCoordUnit> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "normalized_1000" => Some(ResolvedCoordUnit::Normalized1000),
        "normalized_01" => Some(ResolvedCoordUnit::Normalized01),
        "image_pixels" => Some(ResolvedCoordUnit::ImagePixels),
        "target_pixels" => Some(ResolvedCoordUnit::TargetPixels),
        _ => None,
    }
}

fn native_read_bool_alias(
    object: &serde_json::Map<String, Value>,
    aliases: &[&str],
    failed_index: usize,
    example: &Value,
) -> Result<Option<bool>, NativeBatchDecodeError> {
    let mut found: Option<(&str, bool)> = None;
    for &alias in aliases {
        let Some(value) = object.get(alias).filter(|value| !value.is_null()) else {
            continue;
        };
        let Some(flag) = value.as_bool() else {
            return Err(native_error(
                "invalid_field",
                failed_index,
                Some(alias),
                format!("字段 '{alias}' 必须是布尔值 true 或 false。"),
                example.clone(),
            ));
        };
        if let Some((previous_alias, previous_flag)) = found {
            if previous_flag != flag {
                return Err(native_error(
                    "conflicting_fields",
                    failed_index,
                    Some(alias),
                    format!("字段 '{alias}' 与 '{previous_alias}' 的布尔值不一致；请只保留一个。"),
                    example.clone(),
                ));
            }
        } else {
            found = Some((alias, flag));
        }
    }
    Ok(found.map(|(_, flag)| flag))
}

fn native_read_mode_alias(
    object: &serde_json::Map<String, Value>,
    aliases: &[&str],
    failed_index: usize,
    example: &Value,
) -> Result<Option<ResolvedCoordUnit>, NativeBatchDecodeError> {
    let mut found: Option<(&str, ResolvedCoordUnit)> = None;
    for &alias in aliases {
        let Some(value) = object.get(alias).filter(|value| !value.is_null()) else {
            continue;
        };
        let Some(raw) = value.as_str() else {
            return Err(native_error(
                "invalid_coordinate_mode",
                failed_index,
                Some(alias),
                "coordinate_mode 必须是字符串：normalized_1000、normalized_01、image_pixels、target_pixels。",
                example.clone(),
            ));
        };
        let Some(unit) = native_parse_coord_mode(raw) else {
            return Err(native_error(
                "invalid_coordinate_mode",
                failed_index,
                Some(alias),
                format!(
                    "不支持的坐标模式 '{raw}'；仅支持 normalized_1000、normalized_01、image_pixels、target_pixels。"
                ),
                example.clone(),
            ));
        };
        if let Some((previous_alias, previous_unit)) = found {
            if previous_unit != unit {
                return Err(native_error(
                    "conflicting_fields",
                    failed_index,
                    Some(alias),
                    format!("字段 '{alias}' 与 '{previous_alias}' 的坐标模式不一致；请只保留一个。"),
                    example.clone(),
                ));
            }
        } else {
            found = Some((alias, unit));
        }
    }
    Ok(found.map(|(_, unit)| unit))
}

fn native_coordinate_number(
    value: &Value,
    failed_index: usize,
    field: &str,
    example: &Value,
) -> Result<f64, NativeBatchDecodeError> {
    match value.as_f64() {
        Some(number) if number.is_finite() => Ok(number),
        _ => Err(native_error(
            "invalid_coordinate",
            failed_index,
            Some(field),
            format!("坐标字段 '{field}' 必须是有限数字；全图千分坐标写 0..1000 整数，旧分数坐标写 0..1 小数。"),
            example.clone(),
        )),
    }
}

fn native_integral_i32(
    value: f64,
    failed_index: usize,
    field: &str,
    example: &Value,
) -> Result<i32, NativeBatchDecodeError> {
    if value.fract() != 0.0 || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
        return Err(native_error(
            "invalid_coordinate",
            failed_index,
            Some(field),
            format!("target_pixels 坐标 '{field}' 必须是整数像素（当前 {value}）。"),
            example.clone(),
        ));
    }
    Ok(value as i32)
}

#[allow(clippy::too_many_arguments)]
fn native_map_point(
    x_raw: &Value,
    y_raw: &Value,
    x_field: &str,
    y_field: &str,
    explicit_mode: Option<ResolvedCoordUnit>,
    legacy_nested: bool,
    mapper: &CoordMapper,
    full_source_bounds: Rect,
    failed_index: usize,
    example: &Value,
) -> Result<ResolvedPoint, NativeBatchDecodeError> {
    let x = native_coordinate_number(x_raw, failed_index, x_field, example)?;
    let y = native_coordinate_number(y_raw, failed_index, y_field, example)?;

    let out_of_range = |field: &str, value: f64, allowed: &str| {
        native_error(
            "coordinate_out_of_range",
            failed_index,
            Some(field),
            format!(
                "坐标 {field}={value} 超出允许范围 {allowed}；全图千分坐标写 0..1000 整数（含 (1,1)，x=0 最左，x=1000 最右），旧分数坐标写 0..1 小数。"
            ),
            example.clone(),
        )
    };

    let unit = if let Some(mode) = explicit_mode {
        mode
    } else if legacy_nested {
        if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) {
            ResolvedCoordUnit::Normalized01
        } else if x.fract() == 0.0
            && y.fract() == 0.0
            && (0.0..=1000.0).contains(&x)
            && (0.0..=1000.0).contains(&y)
            && (x > 1.0 || y > 1.0)
        {
            ResolvedCoordUnit::Normalized1000
        } else if !(0.0..=1000.0).contains(&x) {
            return Err(out_of_range(x_field, x, "0..1000"));
        } else if !(0.0..=1000.0).contains(&y) {
            return Err(out_of_range(y_field, y, "0..1000"));
        } else {
            return Err(native_error(
                "mixed_coordinate_units",
                failed_index,
                Some(y_field),
                format!(
                    "嵌套对象 {{x,y}} 的分数坐标必须在 0..1（如 {{x:0.5,y:0.5}}）；整数千分坐标写 0..1000 且两轴都是整数。当前 x={x}, y={y}。"
                ),
                example.clone(),
            ));
        }
    } else if x.fract() == 0.0 && y.fract() == 0.0 {
        if !(0.0..=1000.0).contains(&x) {
            return Err(out_of_range(x_field, x, "0..1000"));
        }
        if !(0.0..=1000.0).contains(&y) {
            return Err(out_of_range(y_field, y, "0..1000"));
        }
        ResolvedCoordUnit::Normalized1000
    } else if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) {
        ResolvedCoordUnit::Normalized01
    } else if !(0.0..=1000.0).contains(&x) {
        return Err(out_of_range(x_field, x, "0..1000"));
    } else if !(0.0..=1000.0).contains(&y) {
        return Err(out_of_range(y_field, y, "0..1000"));
    } else {
        return Err(native_error(
            "mixed_coordinate_units",
            failed_index,
            Some(y_field),
            format!(
                "平铺坐标混用了整数千分与真小数分数（x={x}, y={y}）；请整点统一写 0..1000 整数，或统一写 0..1 小数（如 0.705, 0.822）。"
            ),
            example.clone(),
        ));
    };

    let map_error = |error_message: String| {
        native_error(
            "coordinate_out_of_range",
            failed_index,
            Some(x_field),
            error_message,
            example.clone(),
        )
    };

    let (physical, norm) = match unit {
        ResolvedCoordUnit::Normalized1000 => {
            if !(0.0..=1000.0).contains(&x) {
                return Err(out_of_range(x_field, x, "0..1000"));
            }
            if !(0.0..=1000.0).contains(&y) {
                return Err(out_of_range(y_field, y, "0..1000"));
            }
            let physical = mapper
                .norm1000_to_physical(x, y)
                .map_err(|error| map_error(format!("坐标 ({x}, {y}) 无法映射到当前视图：{error}")))?;
            let norm = mapper
                .norm1000_to_source_norm(x, y)
                .map_err(|error| map_error(format!("坐标 ({x}, {y}) 无法换算到全源归一化空间：{error}")))?;
            (physical, norm)
        }
        ResolvedCoordUnit::Normalized01 => {
            if !(0.0..=1.0).contains(&x) {
                return Err(out_of_range(x_field, x, "0..1"));
            }
            if !(0.0..=1.0).contains(&y) {
                return Err(out_of_range(y_field, y, "0..1"));
            }
            let physical = mapper
                .unit_to_physical(x, y)
                .map_err(|error| map_error(format!("坐标 ({x}, {y}) 无法映射到当前视图：{error}")))?;
            let norm = mapper
                .unit_to_source_norm(x, y)
                .map_err(|error| map_error(format!("坐标 ({x}, {y}) 无法换算到全源归一化空间：{error}")))?;
            (physical, norm)
        }
        ResolvedCoordUnit::ImagePixels => {
            let physical = mapper.image_pixel_to_physical(x, y).map_err(|_| {
                let rect = mapper.content_rect;
                let max_x = rect.x + rect.width.saturating_sub(1);
                let max_y = rect.y + rect.height.saturating_sub(1);
                map_error(format!(
                    "image_pixels 坐标 (x={x}, y={y}) 超出当前交付图有效内容：x ∈ [{}, {}]，y ∈ [{}, {}]（闭区间像素索引）。",
                    rect.x, max_x, rect.y, max_y
                ))
            })?;
            let norm = mapper.image_pixel_to_source_norm(x, y).map_err(|error| {
                map_error(format!("image_pixels 坐标 (x={x}, y={y}) 无法换算到全源归一化空间：{error}"))
            })?;
            (physical, norm)
        }
        ResolvedCoordUnit::TargetPixels => {
            let tx = native_integral_i32(x, failed_index, x_field, example)?;
            let ty = native_integral_i32(y, failed_index, y_field, example)?;
            let physical = mapper.target_pixel_to_physical(tx, ty).map_err(|_| {
                let roi = mapper.roi;
                map_error(format!(
                    "target_pixels 坐标 ({tx}, {ty}) 超出当前视图 ROI：x ∈ [0, {}]，y ∈ [0, {}]。",
                    roi.width.saturating_sub(1),
                    roi.height.saturating_sub(1)
                ))
            })?;
            let norm = mapper
                .target_pixel_to_source_norm(tx, ty)
                .map_err(|error| map_error(format!("target_pixels 坐标 ({tx}, {ty}) 无法换算到全源归一化空间：{error}")))?;
            (physical, norm)
        }
    };
    Ok(ResolvedPoint {
        physical,
        norm,
        norm1000: native_norm1000_from_physical(full_source_bounds, physical.0, physical.1),
        unit,
    })
}

fn native_resolve_nested_point(
    value: &Value,
    container_field: &str,
    explicit_mode: Option<ResolvedCoordUnit>,
    mapper: &CoordMapper,
    full_source_bounds: Rect,
    failed_index: usize,
    example: &Value,
) -> Result<ResolvedPoint, NativeBatchDecodeError> {
    let Some(object) = value.as_object() else {
        return Err(native_error(
            "invalid_coordinate",
            failed_index,
            Some(container_field),
            format!(
                "字段 '{container_field}' 必须是包含 x、y 的对象，如 {{\"x\":0.5,\"y\":0.5}} 或 {{\"x\":500,\"y\":500}}。"
            ),
            example.clone(),
        ));
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "x" | "y") {
            let bad_field = format!("{container_field}.{key}");
            return Err(native_error(
                "unknown_field",
                failed_index,
                Some(bad_field.as_str()),
                format!("'{container_field}' 只接受 x 与 y，不支持字段 '{key}'。"),
                example.clone(),
            ));
        }
    }
    let x_field = format!("{container_field}.x");
    let y_field = format!("{container_field}.y");
    let Some(x) = object.get("x").filter(|value| !value.is_null()) else {
        return Err(native_error(
            "missing_field",
            failed_index,
            Some(x_field.as_str()),
            format!("'{container_field}' 缺少 x；写成 {{\"x\":...,\"y\":...}}。"),
            example.clone(),
        ));
    };
    let Some(y) = object.get("y").filter(|value| !value.is_null()) else {
        return Err(native_error(
            "missing_field",
            failed_index,
            Some(y_field.as_str()),
            format!("'{container_field}' 缺少 y；写成 {{\"x\":...,\"y\":...}}。"),
            example.clone(),
        ));
    };
    native_map_point(
        x,
        y,
        &x_field,
        &y_field,
        explicit_mode,
        true,
        mapper,
        full_source_bounds,
        failed_index,
        example,
    )
}

fn native_resolve_loc(
    value: &Value,
    explicit_mode: Option<ResolvedCoordUnit>,
    mapper: &CoordMapper,
    full_source_bounds: Rect,
    failed_index: usize,
    example: &Value,
) -> Result<ResolvedPoint, NativeBatchDecodeError> {
    let Some([x, y]) = value.as_array().map(Vec::as_slice) else {
        return Err(native_error(
            "invalid_coordinate",
            failed_index,
            Some("loc"),
            "loc 必须是 [x, y] 两个数字，如 [500, 500] 或 [0.705, 0.822]。",
            example.clone(),
        ));
    };
    native_map_point(
        x,
        y,
        "loc[0]",
        "loc[1]",
        explicit_mode,
        false,
        mapper,
        full_source_bounds,
        failed_index,
        example,
    )
}

fn native_dedupe_points(
    candidates: Vec<(&str, ResolvedPoint)>,
    failed_index: usize,
    example: &Value,
) -> Result<ResolvedPoint, NativeBatchDecodeError> {
    let mut iter = candidates.into_iter();
    let Some((base_name, base)) = iter.next() else {
        return Err(native_error(
            "missing_field",
            failed_index,
            Some("x"),
            "缺少坐标：优先写 x,y（全图 0..1000 整数，如 {\"x\":500,\"y\":500}）；也兼容旧 target:{x,y} 与 loc:[x,y]。",
            example.clone(),
        ));
    };
    for (name, point) in iter {
        if point.physical != base.physical || point.norm != base.norm {
            return Err(native_error(
                "conflicting_fields",
                failed_index,
                Some(name),
                format!(
                    "字段 '{name}' 与 '{base_name}' 解析到不同点位（{:?} 与 {:?}）；只保留一种写法或写成一致坐标。",
                    point.physical, base.physical
                ),
                example.clone(),
            ));
        }
    }
    Ok(base)
}

fn native_resolve_primary_point(
    object: &serde_json::Map<String, Value>,
    explicit_mode: Option<ResolvedCoordUnit>,
    mapper: &CoordMapper,
    full_source_bounds: Rect,
    failed_index: usize,
    example: &Value,
) -> Result<ResolvedPoint, NativeBatchDecodeError> {
    let x_value = object.get("x").filter(|value| !value.is_null());
    let y_value = object.get("y").filter(|value| !value.is_null());
    match (x_value, y_value) {
        (Some(_), None) => {
            return Err(native_error(
                "unpaired_coordinate",
                failed_index,
                Some("y"),
                "提供了 x 但缺少 y；x 与 y 必须成对出现（如 {\"x\":500,\"y\":500}）。",
                example.clone(),
            ));
        }
        (None, Some(_)) => {
            return Err(native_error(
                "unpaired_coordinate",
                failed_index,
                Some("x"),
                "提供了 y 但缺少 x；x 与 y 必须成对出现（如 {\"x\":500,\"y\":500}）。",
                example.clone(),
            ));
        }
        _ => {}
    }
    let mut candidates: Vec<(&str, ResolvedPoint)> = Vec::new();
    if let (Some(x), Some(y)) = (x_value, y_value) {
        candidates.push((
            "x",
            native_map_point(
                x,
                y,
                "x",
                "y",
                explicit_mode,
                false,
                mapper,
                full_source_bounds,
                failed_index,
                example,
            )?,
        ));
    }
    if let Some(loc) = object.get("loc").filter(|value| !value.is_null()) {
        candidates.push((
            "loc",
            native_resolve_loc(loc, explicit_mode, mapper, full_source_bounds, failed_index, example)?,
        ));
    }
    if let Some(target) = object.get("target").filter(|value| !value.is_null()) {
        candidates.push((
            "target",
            native_resolve_nested_point(
                target,
                "target",
                explicit_mode,
                mapper,
                full_source_bounds,
                failed_index,
                example,
            )?,
        ));
    }
    if candidates.is_empty() {
        return Err(native_error(
            "missing_field",
            failed_index,
            Some("x"),
            "缺少坐标：优先写 x,y（全图 0..1000 整数，如 {\"x\":500,\"y\":500}）；也兼容旧 target:{x,y} 与 loc:[x,y]。",
            example.clone(),
        ));
    }
    native_dedupe_points(candidates, failed_index, example)
}

fn native_resolve_drag_points(
    object: &serde_json::Map<String, Value>,
    explicit_mode: Option<ResolvedCoordUnit>,
    mapper: &CoordMapper,
    full_source_bounds: Rect,
    failed_index: usize,
    example: &Value,
) -> Result<(ResolvedPoint, ResolvedPoint), NativeBatchDecodeError> {
    let present = |field: &str| object.get(field).is_some_and(|value| !value.is_null());
    let nested_present = present("from") || present("to");
    let flat_present = present("x") || present("y") || present("loc") || present("to_x") || present("to_y");
    if nested_present && flat_present {
        let bad_field = if present("from") { "from" } else { "to" };
        return Err(native_error(
            "mixed_coordinate_units",
            failed_index,
            Some(bad_field),
            "拖动步骤不要混用旧 from/to 对象与新平铺 x,y,to_x,to_y；请统一写成 {\"op\":\"drag\",\"x\":100,\"y\":100,\"to_x\":800,\"to_y\":700}。",
            example.clone(),
        ));
    }

    let (from, to) = if nested_present {
        let Some(from_value) = object.get("from").filter(|value| !value.is_null()) else {
            return Err(native_error(
                "missing_field",
                failed_index,
                Some("from"),
                "drag 缺少起点 from:{x,y}。",
                example.clone(),
            ));
        };
        let Some(to_value) = object.get("to").filter(|value| !value.is_null()) else {
            return Err(native_error(
                "missing_field",
                failed_index,
                Some("to"),
                "drag 缺少终点 to:{x,y}。",
                example.clone(),
            ));
        };
        let from = native_resolve_nested_point(
            from_value,
            "from",
            explicit_mode,
            mapper,
            full_source_bounds,
            failed_index,
            example,
        )?;
        let to = native_resolve_nested_point(
            to_value,
            "to",
            explicit_mode,
            mapper,
            full_source_bounds,
            failed_index,
            example,
        )?;
        (from, to)
    } else {
        let x_value = object.get("x").filter(|value| !value.is_null());
        let y_value = object.get("y").filter(|value| !value.is_null());
        if x_value.is_some() != y_value.is_some() {
            let missing = if x_value.is_some() { "y" } else { "x" };
            return Err(native_error(
                "unpaired_coordinate",
                failed_index,
                Some(missing),
                format!("拖动起点缺少 '{missing}'；x 与 y 必须成对出现。"),
                example.clone(),
            ));
        }
        let mut start_candidates: Vec<(&str, ResolvedPoint)> = Vec::new();
        if let (Some(x), Some(y)) = (x_value, y_value) {
            start_candidates.push((
                "x",
                native_map_point(
                    x,
                    y,
                    "x",
                    "y",
                    explicit_mode,
                    false,
                    mapper,
                    full_source_bounds,
                    failed_index,
                    example,
                )?,
            ));
        }
        if let Some(loc) = object.get("loc").filter(|value| !value.is_null()) {
            start_candidates.push((
                "loc",
                native_resolve_loc(loc, explicit_mode, mapper, full_source_bounds, failed_index, example)?,
            ));
        }
        if start_candidates.is_empty() {
            return Err(native_error(
                "missing_field",
                failed_index,
                Some("x"),
                "drag 缺少起点：写 x,y（全图 0..1000 整数），如 {\"op\":\"drag\",\"x\":100,\"y\":100,\"to_x\":800,\"to_y\":700}。",
                example.clone(),
            ));
        }
        let from = native_dedupe_points(start_candidates, failed_index, example)?;

        let to_x = object.get("to_x").filter(|value| !value.is_null());
        let to_y = object.get("to_y").filter(|value| !value.is_null());
        match (to_x, to_y) {
            (Some(_), None) => {
                return Err(native_error(
                    "unpaired_coordinate",
                    failed_index,
                    Some("to_y"),
                    "拖动终点提供了 to_x 但缺少 to_y；to_x 与 to_y 必须成对出现。",
                    example.clone(),
                ));
            }
            (None, Some(_)) => {
                return Err(native_error(
                    "unpaired_coordinate",
                    failed_index,
                    Some("to_x"),
                    "拖动终点提供了 to_y 但缺少 to_x；to_x 与 to_y 必须成对出现。",
                    example.clone(),
                ));
            }
            (None, None) => {
                return Err(native_error(
                    "missing_field",
                    failed_index,
                    Some("to_x"),
                    "drag 缺少终点：写 to_x,to_y（全图 0..1000 整数）。",
                    example.clone(),
                ));
            }
            (Some(to_x), Some(to_y)) => {
                let to = native_map_point(
                    to_x,
                    to_y,
                    "to_x",
                    "to_y",
                    explicit_mode,
                    false,
                    mapper,
                    full_source_bounds,
                    failed_index,
                    example,
                )?;
                (from, to)
            }
        }
    };
    if from.unit != to.unit {
        let end_field = if nested_present { "to" } else { "to_x" };
        return Err(native_error(
            "mixed_coordinate_units",
            failed_index,
            Some(end_field),
            format!(
                "拖动起点与终点坐标单位不一致（{} 与 {}）；请统一成同一种写法（例如都写 0..1000 整数）。",
                from.unit.as_str(),
                to.unit.as_str()
            ),
            example.clone(),
        ));
    }
    Ok((from, to))
}

// ---------------------------------------------------------------------------
// Key / button / count parsing
// ---------------------------------------------------------------------------

fn native_parse_key_token_or_chord(spec: &str) -> Result<Vec<String>, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("按键名不能为空".to_owned());
    }
    // Try the full key name first so a literal "+" never splits into empty tokens.
    match keys::normalize_key(trimmed) {
        Ok(key) => Ok(vec![key]),
        Err(full_error) => {
            if trimmed.contains('+') {
                keys::parse_chord_str(trimmed).map_err(|error| error.to_string())
            } else {
                Err(full_error.to_string())
            }
        }
    }
}

fn native_parse_key_value(value: &Value) -> Result<Vec<String>, String> {
    match value {
        Value::String(spec) => native_parse_key_token_or_chord(spec),
        Value::Array(items) => {
            if items.is_empty() {
                return Err("按键数组不能为空".to_owned());
            }
            let mut raw = Vec::with_capacity(items.len());
            let mut all_strings = true;
            for item in items {
                if let Some(text) = item.as_str() {
                    raw.push(text.to_owned());
                } else {
                    all_strings = false;
                    break;
                }
            }
            if all_strings && let Ok(chord) = keys::normalize_chord(&raw) {
                return Ok(chord);
            }
            let mut chord = Vec::new();
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err("按键数组的每一项都必须是字符串".to_owned());
                };
                chord.extend(native_parse_key_token_or_chord(text)?);
            }
            if chord.is_empty() {
                return Err("按键数组不能为空".to_owned());
            }
            Ok(chord)
        }
        _ => Err("按键字段必须是字符串或字符串数组（如 \"Enter\"、\"Ctrl+N\" 或 [\"Ctrl\",\"N\"]）".to_owned()),
    }
}

fn native_resolve_chord(
    object: &serde_json::Map<String, Value>,
    op_label: &str,
    failed_index: usize,
    example: &Value,
) -> Result<Vec<String>, NativeBatchDecodeError> {
    let mut found: Option<(&str, Vec<String>)> = None;
    for alias in ["key", "keys", "chord"] {
        let Some(value) = object.get(alias).filter(|value| !value.is_null()) else {
            continue;
        };
        let chord = native_parse_key_value(value).map_err(|message| {
            native_error(
                "invalid_key",
                failed_index,
                Some(alias),
                format!(
                    "{op_label} 的 '{alias}' 无效：{message}。可用 \"Enter\"、\"Ctrl+N\" 或 [\"Ctrl\",\"N\"]；字面加号写 \"+\" 或 \"plus\"。"
                ),
                example.clone(),
            )
        })?;
        if let Some((previous_alias, previous_chord)) = &found {
            if *previous_chord != chord {
                return Err(native_error(
                    "conflicting_fields",
                    failed_index,
                    Some(alias),
                    format!("字段 '{alias}' 与 '{previous_alias}' 解析出的按键序列不一致；请只保留一个或写成相同按键。"),
                    example.clone(),
                ));
            }
        } else {
            found = Some((alias, chord));
        }
    }
    match found {
        Some((_, chord)) => Ok(chord),
        None => Err(native_error(
            "missing_field",
            failed_index,
            Some("key"),
            format!("{op_label} 需要按键字段 key（如 \"Enter\"、\"Ctrl+N\" 或 [\"Ctrl\",\"N\"]）。"),
            example.clone(),
        )),
    }
}

fn native_parse_button(
    object: &serde_json::Map<String, Value>,
    preset: Option<MouseButton>,
    failed_index: usize,
    example: &Value,
) -> Result<MouseButton, NativeBatchDecodeError> {
    let explicit = match object.get("button").filter(|value| !value.is_null()) {
        None => None,
        Some(Value::String(raw)) => {
            let button = match raw.trim().to_ascii_lowercase().as_str() {
                "left" => MouseButton::Left,
                "middle" => MouseButton::Middle,
                "right" => MouseButton::Right,
                _ => {
                    return Err(native_error(
                        "invalid_button",
                        failed_index,
                        Some("button"),
                        format!("button 仅支持 left、middle、right（收到 '{raw}'）；省略时为 left，无效值不会静默按左键执行。"),
                        example.clone(),
                    ));
                }
            };
            Some(button)
        }
        Some(_) => {
            return Err(native_error(
                "invalid_button",
                failed_index,
                Some("button"),
                "button 必须是字符串 left、middle 或 right。",
                example.clone(),
            ));
        }
    };
    match (preset, explicit) {
        (Some(preset_button), Some(explicit_button)) if preset_button != explicit_button => Err(native_error(
            "conflicting_fields",
            failed_index,
            Some("button"),
            "right_click 已固定 button=right，与显式 button 冲突；请改用 op:\"click\" 加 button，或去掉 button。",
            example.clone(),
        )),
        (Some(preset_button), _) => Ok(preset_button),
        (None, Some(explicit_button)) => Ok(explicit_button),
        (None, None) => Ok(MouseButton::Left),
    }
}

fn native_parse_count_value(
    value: &Value,
    field: &str,
    failed_index: usize,
    example: &Value,
) -> Result<u8, NativeBatchDecodeError> {
    match value.as_u64() {
        Some(raw) if (1..=255).contains(&raw) => Ok(raw as u8),
        _ => Err(native_error(
            "invalid_count",
            failed_index,
            Some(field),
            format!("{field} 必须是 1..255 的整数（单击=1，双击=2）；无效值不会被默认为左键单击。"),
            example.clone(),
        )),
    }
}

fn native_parse_click_count(
    object: &serde_json::Map<String, Value>,
    preset: Option<u8>,
    failed_index: usize,
    example: &Value,
) -> Result<u8, NativeBatchDecodeError> {
    let count = object
        .get("count")
        .filter(|value| !value.is_null())
        .map(|value| native_parse_count_value(value, "count", failed_index, example))
        .transpose()?;
    let clicks = object
        .get("clicks")
        .filter(|value| !value.is_null())
        .map(|value| native_parse_count_value(value, "clicks", failed_index, example))
        .transpose()?;
    if let (Some(count), Some(clicks)) = (count, clicks) {
        if count != clicks {
            return Err(native_error(
                "conflicting_fields",
                failed_index,
                Some("clicks"),
                format!("count={count} 与 clicks={clicks} 不一致；请只保留一个或写成相同值。"),
                example.clone(),
            ));
        }
    }
    let explicit = count.or(clicks);
    match (preset, explicit) {
        (Some(preset_count), Some(explicit_count)) if preset_count != explicit_count => Err(native_error(
            "conflicting_fields",
            failed_index,
            Some("count"),
            format!("double_click 等价于 click + count:2，与显式 count={explicit_count} 冲突；请改用 op:\"click\" 并写 count。"),
            example.clone(),
        )),
        (Some(preset_count), _) => Ok(preset_count),
        (None, Some(explicit_count)) => Ok(explicit_count),
        (None, None) => Ok(1),
    }
}

// ---------------------------------------------------------------------------
// desktop_act step/batch decoding
// ---------------------------------------------------------------------------

const NATIVE_STEP_COMMON_FIELDS: &[&str] = &[
    "op",
    "kind",
    "zoom_relative",
    "zoomRelative",
    "coordinate_mode",
    "coordinateMode",
];

/// Harmless non-execution annotations the model may attach to a step or to
/// top-level arguments. They are ignored, while unknown or misspelled
/// execution keys (`xpos`, `clik`, `buttton`, ...) still reject the call.
fn native_is_annotation_field(name: &str) -> bool {
    matches!(
        name,
        "comment" | "note" | "reason" | "description" | "label" | "thought" | "explanation"
    )
}

fn native_canonical_op(raw: &str) -> Option<&'static str> {
    Some(match raw.trim().to_ascii_lowercase().as_str() {
        "move" => "move",
        "click" => "click",
        "double_click" | "doubleclick" => "double_click",
        "right_click" | "rightclick" => "right_click",
        "mouse_down" | "mousedown" => "mouse_down",
        "mouse_up" | "mouseup" => "mouse_up",
        "drag" => "drag",
        "stroke" | "polyline" => "stroke",
        "scroll" => "scroll",
        "key" | "hotkey" | "hot_key" => "key",
        "key_down" | "keydown" => "key_down",
        "key_up" | "keyup" => "key_up",
        "text" | "type" => "text",
        "release_all" | "releaseall" => "release_all",
        "wait_ms" | "waitms" => "wait_ms",
        _ => return None,
    })
}

fn native_op_allowed_fields(op: &str) -> &'static [&'static str] {
    match op {
        "move" => &["x", "y", "loc", "target"],
        "click" | "double_click" | "right_click" => &[
            "x",
            "y",
            "loc",
            "target",
            "button",
            "count",
            "clicks",
            "target_text",
        ],
        "mouse_down" | "mouse_up" => &["x", "y", "loc", "target", "button"],
        "drag" => &["x", "y", "loc", "to_x", "to_y", "from", "to"],
        "stroke" => &["points", "button"],
        "scroll" => &["x", "y", "loc", "target", "delta"],
        "key" | "key_down" | "key_up" => &["key", "keys", "chord"],
        "text" => &["text"],
        "release_all" => &[],
        "wait_ms" => &["ms"],
        _ => &[],
    }
}

struct NativeBatchContext<'a> {
    full_mapper: CoordMapper,
    full_source_bounds: Rect,
    full_observation_id: u64,
    full_source_digest: Option<&'a str>,
    active_zoom: Option<&'a ObservationMeta>,
    batch_zoom_relative: bool,
    batch_coord_mode: Option<ResolvedCoordUnit>,
}

#[allow(clippy::too_many_arguments)]
fn native_select_mapper(
    zoom_relative: bool,
    full_mapper: CoordMapper,
    active_zoom: Option<&ObservationMeta>,
    full_observation_id: u64,
    full_source_digest: Option<&str>,
    full_source_bounds: Rect,
    failed_index: usize,
    example: &Value,
) -> Result<CoordMapper, NativeBatchDecodeError> {
    if !zoom_relative {
        return Ok(full_mapper);
    }
    let Some(zoom_meta) = active_zoom else {
        return Err(native_error(
            "zoom_relative_unavailable",
            failed_index,
            Some("zoom_relative"),
            "zoom_relative=true 需要当前已有一张同源裁图；请先 desktop_observe 用 zoom 裁图，或去掉 zoom_relative 改用全图 0..1000 坐标。",
            native_batch_example(),
        ));
    };
    // Same-frame identity binding: a derived zoom crop keeps its source
    // observation_id, so a crop from an older frame must never resolve
    // coordinates against a new frame even when the screen bounds are equal.
    let frame_identity_matches = zoom_meta.observation_id == full_observation_id
        && match (&zoom_meta.source_digest, full_source_digest) {
            (Some(zoom_digest), Some(full_digest)) => zoom_digest == full_digest,
            _ => true,
        };
    if !frame_identity_matches {
        return Err(native_error(
            "zoom_relative_unavailable",
            failed_index,
            Some("zoom_relative"),
            "当前裁图来自旧帧（observation_id 与当前帧不一致）；请先重新观察并裁图，再按裁图坐标操作。",
            example.clone(),
        ));
    }
    if zoom_meta.geometry.source_bounds != full_source_bounds {
        return Err(native_error(
            "zoom_relative_unavailable",
            failed_index,
            Some("zoom_relative"),
            "当前裁图不属于本次全图来源（可能是旧帧）；请先观察刷新，再按裁图坐标操作。",
            example.clone(),
        ));
    }
    zoom_meta.geometry.mapper().map_err(|error| {
        native_error(
            "invalid_view_geometry",
            failed_index,
            Some("zoom_relative"),
            format!("当前裁图几何无效：{error}"),
            example.clone(),
        )
    })
}

/// Projects the intersection of physical `rect` with `source_bounds` into
/// full-source `0..1000` `[x1, y1, x2, y2]` coordinates (`left, top, right, bottom`).
/// Returns `None` if either rectangle is empty or they do not intersect.
#[must_use]
pub fn physical_rect_intersection_norm1000(rect: Rect, source_bounds: Rect) -> Option<[u16; 4]> {
    if source_bounds.width == 0
        || source_bounds.height == 0
        || rect.width == 0
        || rect.height == 0
    {
        return None;
    }
    let sx1 = i64::from(source_bounds.x);
    let sy1 = i64::from(source_bounds.y);
    let sw = i64::from(source_bounds.width);
    let sh = i64::from(source_bounds.height);
    let sx2 = sx1 + sw;
    let sy2 = sy1 + sh;

    let rx1 = i64::from(rect.x).max(sx1);
    let ry1 = i64::from(rect.y).max(sy1);
    let rx2 = (i64::from(rect.x) + i64::from(rect.width)).min(sx2);
    let ry2 = (i64::from(rect.y) + i64::from(rect.height)).min(sy2);
    if rx2 <= rx1 || ry2 <= ry1 {
        return None;
    }

    let x1 = (((rx1 - sx1) as f64 / sw as f64) * 1000.0)
        .round()
        .clamp(0.0, 999.0) as u16;
    let y1 = (((ry1 - sy1) as f64 / sh as f64) * 1000.0)
        .round()
        .clamp(0.0, 999.0) as u16;
    let x2 = (((rx2 - sx1) as f64 / sw as f64) * 1000.0)
        .round()
        .clamp(f64::from(x1) + 1.0, 1000.0) as u16;
    let y2 = (((ry2 - sy1) as f64 / sh as f64) * 1000.0)
        .round()
        .clamp(f64::from(y1) + 1.0, 1000.0) as u16;
    Some([x1, y1, x2, y2])
}

/// Canonical projection of a delivered physical ROI onto `source_bounds` in
/// integer `0..1000` `[left, top, right, bottom]` coordinates. Shared by both
/// `desktop_observe` receipts and `zenpi_bridge` ephemeral vision tails so one
/// delivered Zoom image always carries one identical frame ID.
#[must_use]
pub fn physical_roi_crop_norm1000(roi: Rect, source_bounds: Rect) -> Option<[u16; 4]> {
    physical_rect_intersection_norm1000(roi, source_bounds)
}

/// Canonical vision frame identifier shared between tool receipts and vision
/// tail image descriptors (`v{id}` for full frames, `v{id}:z[x1,y1,x2,y2]` for
/// zoom crops, or `v{id}:z[unknown]` when crop geometry is unavailable).
#[must_use]
pub fn format_vision_frame_id(
    observation_id: u64,
    is_zoom: bool,
    crop_norm1000: Option<[u16; 4]>,
) -> String {
    if !is_zoom {
        return format!("v{observation_id}");
    }
    match crop_norm1000 {
        Some([x1, y1, x2, y2]) => format!("v{observation_id}:z[{x1},{y1},{x2},{y2}]"),
        None => format!("v{observation_id}:z[unknown]"),
    }
}

fn native_resolve_stroke_points(
    object: &serde_json::Map<String, Value>,
    explicit_mode: Option<ResolvedCoordUnit>,
    mapper: &CoordMapper,
    full_source_bounds: Rect,
    failed_index: usize,
    example: &Value,
) -> Result<Vec<ResolvedPoint>, NativeBatchDecodeError> {
    let Some(points_val) = object.get("points").filter(|value| !value.is_null()) else {
        return Err(native_error(
            "missing_field",
            failed_index,
            Some("points"),
            "stroke 需要 points 数组（至少 2 个 [x, y] 点），如 {\"op\":\"stroke\",\"points\":[[200,200],[320,240],[420,200]]}。",
            example.clone(),
        ));
    };
    let Some(points_arr) = points_val.as_array() else {
        return Err(native_error(
            "invalid_field",
            failed_index,
            Some("points"),
            "stroke.points 必须是点位数组，如 [[200,200],[320,240]]。",
            example.clone(),
        ));
    };
    if points_arr.len() < 2 {
        return Err(native_error(
            "invalid_field",
            failed_index,
            Some("points"),
            format!(
                "stroke.points 至少需要 2 个点（收到 {} 个）；单点点击请用 op:\"click\"。",
                points_arr.len()
            ),
            example.clone(),
        ));
    }
    let mut resolved = Vec::with_capacity(points_arr.len());
    for (pt_idx, item) in points_arr.iter().enumerate() {
        let point = if let Some([x, y]) = item.as_array().map(Vec::as_slice) {
            let xf = format!("points[{pt_idx}][0]");
            let yf = format!("points[{pt_idx}][1]");
            native_map_point(
                x,
                y,
                &xf,
                &yf,
                explicit_mode,
                false,
                mapper,
                full_source_bounds,
                failed_index,
                example,
            )?
        } else if item.is_object() {
            let field = format!("points[{pt_idx}]");
            native_resolve_nested_point(
                item,
                &field,
                explicit_mode,
                mapper,
                full_source_bounds,
                failed_index,
                example,
            )?
        } else {
            let field = format!("points[{pt_idx}]");
            return Err(native_error(
                "invalid_coordinate",
                failed_index,
                Some(field.as_str()),
                format!("{field} 必须是 [x, y] 两个数字或 {{\"x\":...,\"y\":...}}。"),
                example.clone(),
            ));
        };
        resolved.push(point);
    }
    Ok(resolved)
}

fn decode_native_step(
    step: &Value,
    index: usize,
    expanded_offset: usize,
    ctx: &NativeBatchContext<'_>,
) -> Result<(Vec<DecodedActStep>, Option<DecodedStrokeSpan>), NativeBatchDecodeError> {
    let Some(object) = step.as_object() else {
        return Err(native_error(
            "invalid_step",
            index,
            None,
            format!("steps[{index}] 必须是 JSON 对象；每个动作写 op 与对应字段，如 {{\"op\":\"click\",\"x\":500,\"y\":500}}。"),
            native_batch_example(),
        ));
    };

    // Resolve op with `kind` alias; disagreeing spellings are rejected.
    let mut resolved_op: Option<&'static str> = None;
    for (field, value) in [("op", object.get("op")), ("kind", object.get("kind"))] {
        let Some(value) = value.filter(|value| !value.is_null()) else {
            continue;
        };
        let Some(raw) = value.as_str() else {
            return Err(native_error(
                "invalid_op",
                index,
                Some(field),
                format!("字段 '{field}' 必须是字符串动作名（如 click、key、type、wait_ms）。"),
                native_batch_example(),
            ));
        };
        let Some(canonical) = native_canonical_op(raw) else {
            return Err(native_error(
                "invalid_op",
                index,
                Some(field),
                format!(
                    "不支持的动作 '{raw}'；支持 move、click、double_click、right_click、mouse_down、mouse_up、drag、stroke、scroll、key、hotkey、key_down、key_up、type、text、release_all、wait_ms。"
                ),
                native_step_example("click"),
            ));
        };
        if let Some(previous) = resolved_op {
            if previous != canonical {
                return Err(native_error(
                    "conflicting_fields",
                    index,
                    Some(field),
                    format!("op 与 {field} 指定的动作不一致；请只保留一个。"),
                    native_batch_example(),
                ));
            }
        } else {
            resolved_op = Some(canonical);
        }
    }
    let Some(op) = resolved_op else {
        return Err(native_error(
            "missing_op",
            index,
            Some("op"),
            "步骤缺少 op（如 click、key、type、wait_ms）；可写成 {\"op\":\"click\",\"x\":500,\"y\":500}。",
            native_batch_example(),
        ));
    };
    let example = native_step_example(op);

    let step_zoom = native_read_bool_alias(object, &["zoom_relative", "zoomRelative"], index, &example)?;
    let zoom_relative = step_zoom.unwrap_or(ctx.batch_zoom_relative);
    let step_mode = native_read_mode_alias(object, &["coordinate_mode", "coordinateMode"], index, &example)?;
    let effective_mode = step_mode.or(ctx.batch_coord_mode);

    let op_fields = native_op_allowed_fields(op);
    for key in object.keys() {
        if NATIVE_STEP_COMMON_FIELDS.contains(&key.as_str())
            || op_fields.contains(&key.as_str())
            || native_is_annotation_field(key)
        {
            continue;
        }
        let mut allowed: Vec<&str> = NATIVE_STEP_COMMON_FIELDS.to_vec();
        allowed.extend_from_slice(op_fields);
        allowed.extend_from_slice(&[
            "comment",
            "note",
            "reason",
            "description",
            "label",
            "thought",
            "explanation",
        ]);
        return Err(native_error(
            "unknown_field",
            index,
            Some(key.as_str()),
            format!("{op} 步骤不支持字段 '{key}'；可用字段：{}。", allowed.join(", ")),
            example,
        ));
    }

    let full_mapper = ctx.full_mapper;
    let full_source_bounds = ctx.full_source_bounds;
    let full_observation_id = ctx.full_observation_id;
    let full_source_digest = ctx.full_source_digest;

    match op {
        "move" => {
            let mapper = native_select_mapper(
                zoom_relative,
                full_mapper,
                ctx.active_zoom,
                full_observation_id,
                full_source_digest,
                full_source_bounds,
                index,
                &example,
            )?;
            let point = native_resolve_primary_point(
                object,
                effective_mode,
                &mapper,
                full_source_bounds,
                index,
                &example,
            )?;
            Ok((
                vec![DecodedActStep {
                    index,
                    action: CoreAction::Move {
                        target: Target::Point(point.norm),
                    },
                    resolved_norm1000: Some(point.norm1000),
                    resolved_physical: Some(point.physical),
                    resolved_end_norm1000: Some(point.norm1000),
                    resolved_end_physical: Some(point.physical),
                    unit: Some(point.unit),
                    target_text: None,
                    zoom_relative,
                }],
                None,
            ))
        }
        "click" | "double_click" | "right_click" => {
            let mapper = native_select_mapper(
                zoom_relative,
                full_mapper,
                ctx.active_zoom,
                full_observation_id,
                full_source_digest,
                full_source_bounds,
                index,
                &example,
            )?;
            let point = native_resolve_primary_point(
                object,
                effective_mode,
                &mapper,
                full_source_bounds,
                index,
                &example,
            )?;
            let button_preset = if op == "right_click" {
                Some(MouseButton::Right)
            } else {
                None
            };
            let count_preset = if op == "double_click" { Some(2) } else { None };
            let button = native_parse_button(object, button_preset, index, &example)?;
            let count = native_parse_click_count(object, count_preset, index, &example)?;
            let target_text = match object.get("target_text").filter(|value| !value.is_null()) {
                None => None,
                Some(Value::String(raw)) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return Err(native_error(
                            "invalid_field",
                            index,
                            Some("target_text"),
                            "target_text 必须是非空可见文字；不需要时请省略该字段。",
                            example.clone(),
                        ));
                    }
                    Some(trimmed.to_owned())
                }
                Some(_) => {
                    return Err(native_error(
                        "invalid_field",
                        index,
                        Some("target_text"),
                        "target_text 必须是字符串（非空可见文字）。",
                        example.clone(),
                    ));
                }
            };
            Ok((
                vec![DecodedActStep {
                    index,
                    action: CoreAction::Click {
                        target: Target::Point(point.norm),
                        button,
                        count,
                    },
                    resolved_norm1000: Some(point.norm1000),
                    resolved_physical: Some(point.physical),
                    resolved_end_norm1000: Some(point.norm1000),
                    resolved_end_physical: Some(point.physical),
                    unit: Some(point.unit),
                    target_text,
                    zoom_relative,
                }],
                None,
            ))
        }
        "mouse_down" | "mouse_up" => {
            let has_point_fields = ["x", "y", "loc", "target"]
                .iter()
                .any(|field| object.get(*field).is_some_and(|value| !value.is_null()));
            let (target, resolved_norm1000, resolved_physical, unit) = if has_point_fields {
                let mapper = native_select_mapper(
                    zoom_relative,
                    full_mapper,
                    ctx.active_zoom,
                    full_observation_id,
                    full_source_digest,
                    full_source_bounds,
                    index,
                    &example,
                )?;
                let point = native_resolve_primary_point(
                    object,
                    effective_mode,
                    &mapper,
                    full_source_bounds,
                    index,
                    &example,
                )?;
                (
                    Some(Target::Point(point.norm)),
                    Some(point.norm1000),
                    Some(point.physical),
                    Some(point.unit),
                )
            } else {
                (None, None, None, None)
            };
            let button = native_parse_button(object, None, index, &example)?;
            let action = if op == "mouse_down" {
                CoreAction::MouseDown { target, button }
            } else {
                CoreAction::MouseUp { target, button }
            };
            Ok((
                vec![DecodedActStep {
                    index,
                    action,
                    resolved_norm1000,
                    resolved_physical,
                    resolved_end_norm1000: resolved_norm1000,
                    resolved_end_physical: resolved_physical,
                    unit,
                    target_text: None,
                    zoom_relative,
                }],
                None,
            ))
        }
        "drag" => {
            let mapper = native_select_mapper(
                zoom_relative,
                full_mapper,
                ctx.active_zoom,
                full_observation_id,
                full_source_digest,
                full_source_bounds,
                index,
                &example,
            )?;
            let (from, to) = native_resolve_drag_points(
                object,
                effective_mode,
                &mapper,
                full_source_bounds,
                index,
                &example,
            )?;
            Ok((
                vec![DecodedActStep {
                    index,
                    action: CoreAction::Drag {
                        from: Target::Point(from.norm),
                        to: Target::Point(to.norm),
                    },
                    resolved_norm1000: Some(from.norm1000),
                    resolved_physical: Some(from.physical),
                    resolved_end_norm1000: Some(to.norm1000),
                    resolved_end_physical: Some(to.physical),
                    unit: Some(from.unit),
                    target_text: None,
                    zoom_relative,
                }],
                None,
            ))
        }
        "stroke" => {
            let mapper = native_select_mapper(
                zoom_relative,
                full_mapper,
                ctx.active_zoom,
                full_observation_id,
                full_source_digest,
                full_source_bounds,
                index,
                &example,
            )?;
            let points = native_resolve_stroke_points(
                object,
                effective_mode,
                &mapper,
                full_source_bounds,
                index,
                &example,
            )?;
            let button = native_parse_button(object, None, index, &example)?;
            let first = points[0];
            let last = *points.last().expect("stroke has >= 2 points");
            let mut expanded = Vec::with_capacity(points.len() + 1);
            expanded.push(DecodedActStep {
                index,
                action: CoreAction::MouseDown {
                    target: Some(Target::Point(first.norm)),
                    button,
                },
                resolved_norm1000: Some(first.norm1000),
                resolved_physical: Some(first.physical),
                resolved_end_norm1000: Some(first.norm1000),
                resolved_end_physical: Some(first.physical),
                unit: Some(first.unit),
                target_text: None,
                zoom_relative,
            });
            for pt in &points[1..] {
                expanded.push(DecodedActStep {
                    index,
                    action: CoreAction::Move {
                        target: Target::Point(pt.norm),
                    },
                    resolved_norm1000: Some(pt.norm1000),
                    resolved_physical: Some(pt.physical),
                    resolved_end_norm1000: Some(pt.norm1000),
                    resolved_end_physical: Some(pt.physical),
                    unit: Some(pt.unit),
                    target_text: None,
                    zoom_relative,
                });
            }
            expanded.push(DecodedActStep {
                index,
                action: CoreAction::MouseUp {
                    target: None,
                    button,
                },
                resolved_norm1000: Some(last.norm1000),
                resolved_physical: Some(last.physical),
                resolved_end_norm1000: Some(last.norm1000),
                resolved_end_physical: Some(last.physical),
                unit: Some(last.unit),
                target_text: None,
                zoom_relative,
            });
            let span = DecodedStrokeSpan {
                input_step_index: index,
                expanded_start: expanded_offset,
                expanded_end: expanded_offset + expanded.len(),
                point_count: points.len(),
                start_norm1000: first.norm1000,
                end_norm1000: last.norm1000,
            };
            Ok((expanded, Some(span)))
        }
        "scroll" => {
            let mapper = native_select_mapper(
                zoom_relative,
                full_mapper,
                ctx.active_zoom,
                full_observation_id,
                full_source_digest,
                full_source_bounds,
                index,
                &example,
            )?;
            let point = native_resolve_primary_point(
                object,
                effective_mode,
                &mapper,
                full_source_bounds,
                index,
                &example,
            )?;
            let delta = match object.get("delta").filter(|value| !value.is_null()) {
                None => {
                    return Err(native_error(
                        "missing_field",
                        index,
                        Some("delta"),
                        "scroll 需要 delta（滚轮格数，非零整数 -20..20，正上负下）。",
                        example.clone(),
                    ));
                }
                Some(value) => match value.as_i64() {
                    Some(raw) if raw != 0 && (-20..=20).contains(&raw) => raw as i32,
                    _ => {
                        return Err(native_error(
                            "invalid_delta",
                            index,
                            Some("delta"),
                            "delta 必须是 -20..20 的非零整数（滚轮格数，正上负下）。",
                            example.clone(),
                        ));
                    }
                },
            };
            Ok((
                vec![DecodedActStep {
                    index,
                    action: CoreAction::Scroll {
                        target: Target::Point(point.norm),
                        delta,
                    },
                    resolved_norm1000: Some(point.norm1000),
                    resolved_physical: Some(point.physical),
                    resolved_end_norm1000: Some(point.norm1000),
                    resolved_end_physical: Some(point.physical),
                    unit: Some(point.unit),
                    target_text: None,
                    zoom_relative,
                }],
                None,
            ))
        }
        "key" => {
            let chord = native_resolve_chord(object, "key", index, &example)?;
            Ok((
                vec![DecodedActStep {
                    index,
                    action: CoreAction::Key { chord },
                    resolved_norm1000: None,
                    resolved_physical: None,
                    resolved_end_norm1000: None,
                    resolved_end_physical: None,
                    unit: None,
                    target_text: None,
                    zoom_relative,
                }],
                None,
            ))
        }
        "key_down" | "key_up" => {
            let chord = native_resolve_chord(object, op, index, &example)?;
            let key = match chord.as_slice() {
                [single] => single.clone(),
                _ => {
                    return Err(native_error(
                        "multi_key_down_up",
                        index,
                        Some("key"),
                        format!(
                            "{op} 只接受单个键（收到 {} 个键：{}）；组合键请改用 op:\"key\"，如 {{\"op\":\"key\",\"key\":\"Ctrl+N\"}}。",
                            chord.len(),
                            chord.join("+")
                        ),
                        native_step_example("key"),
                    ));
                }
            };
            let action = if op == "key_down" {
                CoreAction::KeyDown { key }
            } else {
                CoreAction::KeyUp { key }
            };
            Ok((
                vec![DecodedActStep {
                    index,
                    action,
                    resolved_norm1000: None,
                    resolved_physical: None,
                    resolved_end_norm1000: None,
                    resolved_end_physical: None,
                    unit: None,
                    target_text: None,
                    zoom_relative,
                }],
                None,
            ))
        }
        "text" => match object.get("text").filter(|value| !value.is_null()) {
            None => Err(native_error(
                "missing_field",
                index,
                Some("text"),
                "text 步骤需要 text 字符串（原样保留空白、换行与 Unicode）。",
                example,
            )),
            Some(Value::String(raw)) => {
                if raw.is_empty() {
                    Err(native_error(
                        "invalid_text",
                        index,
                        Some("text"),
                        "text 不能为空字符串；需要按键请用 key 步骤。",
                        example,
                    ))
                } else {
                    Ok((
                        vec![DecodedActStep {
                            index,
                            action: CoreAction::Text(raw.clone()),
                            resolved_norm1000: None,
                            resolved_physical: None,
                            resolved_end_norm1000: None,
                            resolved_end_physical: None,
                            unit: None,
                            target_text: None,
                            zoom_relative,
                        }],
                        None,
                    ))
                }
            }
            Some(_) => Err(native_error(
                "invalid_text",
                index,
                Some("text"),
                "text 必须是字符串。",
                example,
            )),
        },
        "release_all" => Ok((
            vec![DecodedActStep {
                index,
                action: CoreAction::ReleaseAll,
                resolved_norm1000: None,
                resolved_physical: None,
                resolved_end_norm1000: None,
                resolved_end_physical: None,
                unit: None,
                target_text: None,
                zoom_relative,
            }],
            None,
        )),
        "wait_ms" => match object.get("ms").filter(|value| !value.is_null()) {
            None => Err(native_error(
                "missing_field",
                index,
                Some("ms"),
                "wait_ms 需要 ms（非负整数毫秒）。",
                example,
            )),
            Some(value) => match value.as_u64() {
                Some(ms) => Ok((
                    vec![DecodedActStep {
                        index,
                        action: CoreAction::WaitMs(ms),
                        resolved_norm1000: None,
                        resolved_physical: None,
                        resolved_end_norm1000: None,
                        resolved_end_physical: None,
                        unit: None,
                        target_text: None,
                        zoom_relative,
                    }],
                    None,
                )),
                None => Err(native_error(
                    "invalid_field",
                    index,
                    Some("ms"),
                    "ms 必须是非负整数（毫秒）。",
                    example,
                )),
            },
        },
        _ => Err(native_error(
            "invalid_op",
            index,
            Some("op"),
            format!("不支持的动作 '{op}'。"),
            native_batch_example(),
        )),
    }
}

fn decode_native_steps_value(
    value: &Value,
    field: &str,
    ctx: &NativeBatchContext<'_>,
) -> Result<(Vec<DecodedActStep>, Vec<DecodedStrokeSpan>), NativeBatchDecodeError> {
    if let Some(object) = value.as_object() {
        if object.get("op").is_some_and(|value| !value.is_null())
            || object.get("kind").is_some_and(|value| !value.is_null())
        {
            let (steps, span) = decode_native_step(value, 0, 0, ctx)?;
            return Ok((steps, span.into_iter().collect()));
        }
    }
    let Some(array) = value.as_array() else {
        let bad_field = field.to_owned();
        return Err(native_error(
            "invalid_field",
            0,
            Some(bad_field.as_str()),
            format!("{field} 必须是动作对象数组，如 [{{\"op\":\"click\",\"x\":500,\"y\":500}}]。"),
            native_batch_example(),
        ));
    };
    if array.is_empty() {
        let bad_field = field.to_owned();
        return Err(native_error(
            "empty_batch",
            0,
            Some(bad_field.as_str()),
            format!("{field} 至少需要 1 个动作；空批次不会执行任何操作。"),
            native_batch_example(),
        ));
    }
    let mut steps = Vec::with_capacity(array.len());
    let mut stroke_spans = Vec::new();
    for (index, step) in array.iter().enumerate() {
        let (expanded, span) = decode_native_step(step, index, steps.len(), ctx)?;
        steps.extend(expanded);
        if let Some(span) = span {
            stroke_spans.push(span);
        }
    }
    Ok((steps, stroke_spans))
}

/// Tolerant native `desktop_act` decoder (63a §1.3/§3.1).
///
/// Every step is pre-parsed before returning: any failure yields
/// `Err(NativeBatchDecodeError)` with a 0-based `failed_index`, so the caller
/// can guarantee `executed: 0` and release held inputs. Coordinates resolve
/// through `CoordMapper` from `full_view` (or `active_zoom` when the step/batch
/// sets `zoom_relative`/`zoomRelative`) directly into full-source `NormPoint`.
pub fn decode_native_desktop_act(
    args: &Value,
    full_view: &ObservationMeta,
    active_zoom: Option<&ObservationMeta>,
) -> Result<DecodedNativeActBatch, NativeBatchDecodeError> {
    let Some(object) = args.as_object() else {
        return Err(native_error(
            "invalid_arguments",
            0,
            None,
            "desktop_act 参数必须是 JSON 对象，如 {\"steps\":[{\"op\":\"click\",\"x\":500,\"y\":500}]}。",
            native_batch_example(),
        ));
    };

    let batch_example = native_batch_example();
    let batch_zoom_relative =
        native_read_bool_alias(object, &["zoom_relative", "zoomRelative"], 0, &batch_example)?.unwrap_or(false);
    let batch_coord_mode =
        native_read_mode_alias(object, &["coordinate_mode", "coordinateMode"], 0, &batch_example)?;

    let full_mapper = full_view.geometry.mapper().map_err(|error| {
        native_error(
            "invalid_view_geometry",
            0,
            None,
            format!("全图几何无效，无法解析坐标：{error}"),
            batch_example.clone(),
        )
    })?;
    let ctx = NativeBatchContext {
        full_mapper,
        full_source_bounds: full_view.geometry.source_bounds,
        full_observation_id: full_view.observation_id,
        full_source_digest: full_view.source_digest.as_deref(),
        active_zoom,
        batch_zoom_relative,
        batch_coord_mode,
    };

    let steps_value = object.get("steps").filter(|value| !value.is_null());
    let actions_value = object.get("actions").filter(|value| !value.is_null());

    if steps_value.is_some() || actions_value.is_some() {
        let allowed_top = [
            "steps",
            "actions",
            "zoom_relative",
            "zoomRelative",
            "coordinate_mode",
            "coordinateMode",
        ];
        for key in object.keys() {
            if !allowed_top.contains(&key.as_str()) && !native_is_annotation_field(key) {
                return Err(native_error(
                    "unknown_field",
                    0,
                    Some(key.as_str()),
                    format!(
                        "desktop_act 顶层不支持字段 '{key}'；只接受 steps、zoom_relative、coordinate_mode（兼容旧别名 actions、zoomRelative、coordinateMode）。"
                    ),
                    batch_example,
                ));
            }
        }
        let mut decoded: Option<(Vec<DecodedActStep>, Vec<DecodedStrokeSpan>)> = None;
        if let Some(steps_value) = steps_value {
            decoded = Some(decode_native_steps_value(steps_value, "steps", &ctx)?);
        }
        if let Some(actions_value) = actions_value {
            let decoded_actions = decode_native_steps_value(actions_value, "actions", &ctx)?;
            if let Some((primary, _)) = &decoded {
                if *primary != decoded_actions.0 {
                    let diff_index = primary
                        .iter()
                        .zip(decoded_actions.0.iter())
                        .position(|(left, right)| left != right)
                        .unwrap_or_else(|| primary.len().min(decoded_actions.0.len()));
                    return Err(native_error(
                        "conflicting_fields",
                        diff_index,
                        Some("actions"),
                        "steps 与 actions 解析后的动作不一致；请只保留 steps 或写成相同的动作序列。",
                        batch_example,
                    ));
                }
            } else {
                decoded = Some(decoded_actions);
            }
        }
        let (steps, stroke_spans) = decoded.unwrap_or_default();
        Ok(DecodedNativeActBatch {
            steps,
            stroke_spans,
            zoom_relative: batch_zoom_relative,
        })
    } else if object.get("op").is_some_and(|value| !value.is_null())
        || object.get("kind").is_some_and(|value| !value.is_null())
    {
        let (steps, span) = decode_native_step(args, 0, 0, &ctx)?;
        Ok(DecodedNativeActBatch {
            steps,
            stroke_spans: span.into_iter().collect(),
            zoom_relative: batch_zoom_relative,
        })
    } else {
        Err(native_error(
            "missing_field",
            0,
            Some("steps"),
            "desktop_act 需要 steps 数组（如 {\"steps\":[{\"op\":\"click\",\"x\":500,\"y\":500}]}），或单个 {\"op\":\"click\",\"x\":500,\"y\":500} 对象。",
            batch_example,
        ))
    }
}

// ---------------------------------------------------------------------------
// desktop_observe decoding (zoom vs legacy roi, overlay, monitor aliases)
// ---------------------------------------------------------------------------

fn native_zoom_component(
    value: Option<&Value>,
    field: &str,
    min: u16,
    max: u16,
    example: &Value,
) -> Result<u16, NativeBatchDecodeError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Err(native_error(
            "missing_field",
            0,
            Some(field),
            format!("zoom 缺少必填整数字段 '{field}'（{min}..={max}）。"),
            example.clone(),
        ));
    };
    if let Some(raw) = value.as_u64() {
        if raw >= u64::from(min) && raw <= u64::from(max) {
            return Ok(raw as u16);
        }
        return Err(native_error(
            "invalid_zoom",
            0,
            Some(field),
            format!("{field}={raw} 超出范围 {min}..={max}。"),
            example.clone(),
        ));
    }
    if value.is_number() {
        return Err(native_error(
            "invalid_zoom",
            0,
            Some(field),
            format!("{field} 必须是 {min}..={max} 的整数（收到 {value}）。"),
            example.clone(),
        ));
    }
    Err(native_error(
        "invalid_zoom",
        0,
        Some(field),
        format!("{field} 必须是 {min}..={max} 的整数。"),
        example.clone(),
    ))
}

fn native_parse_zoom_rect(value: &Value) -> Result<Norm1000Rect, NativeBatchDecodeError> {
    let example = native_observe_example();
    let Some(object) = value.as_object() else {
        return Err(native_error(
            "invalid_zoom",
            0,
            Some("zoom"),
            "zoom 必须是 {x, y, width, height} 对象，全部为全图 0..1000 整数。",
            example,
        ));
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "x" | "y" | "width" | "height") {
            let bad_field = format!("zoom.{key}");
            return Err(native_error(
                "unknown_field",
                0,
                Some(bad_field.as_str()),
                format!("zoom 只接受 x、y、width、height，不支持字段 '{key}'。"),
                example,
            ));
        }
    }
    let x = native_zoom_component(object.get("x"), "zoom.x", 0, 999, &example)?;
    let y = native_zoom_component(object.get("y"), "zoom.y", 0, 999, &example)?;
    let width = native_zoom_component(object.get("width"), "zoom.width", 1, 1000, &example)?;
    let height = native_zoom_component(object.get("height"), "zoom.height", 1, 1000, &example)?;
    let rect = Norm1000Rect { x, y, width, height };
    if u32::from(x) + u32::from(width) > 1000 {
        return Err(native_error(
            "invalid_zoom",
            0,
            Some("zoom.width"),
            format!(
                "zoom.x + zoom.width = {} 超过 1000；矩形右边界必须 ≤ 1000。",
                u32::from(x) + u32::from(width)
            ),
            example,
        ));
    }
    if u32::from(y) + u32::from(height) > 1000 {
        return Err(native_error(
            "invalid_zoom",
            0,
            Some("zoom.height"),
            format!(
                "zoom.y + zoom.height = {} 超过 1000；矩形下边界必须 ≤ 1000。",
                u32::from(y) + u32::from(height)
            ),
            example,
        ));
    }
    Ok(rect)
}

fn native_roi_i32(
    value: Option<&Value>,
    field: &str,
    example: &Value,
) -> Result<i32, NativeBatchDecodeError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Err(native_error(
            "missing_field",
            0,
            Some(field),
            format!("roi 缺少必填整数字段 '{field}'。"),
            example.clone(),
        ));
    };
    match value.as_i64() {
        Some(raw) => i32::try_from(raw).map_err(|_| {
            native_error(
                "invalid_roi",
                0,
                Some(field),
                format!("{field}={raw} 超出 i32 范围。"),
                example.clone(),
            )
        }),
        None => Err(native_error(
            "invalid_roi",
            0,
            Some(field),
            format!("{field} 必须是整数（虚拟桌面物理像素）。"),
            example.clone(),
        )),
    }
}

fn native_roi_u32(
    value: Option<&Value>,
    field: &str,
    example: &Value,
) -> Result<u32, NativeBatchDecodeError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Err(native_error(
            "missing_field",
            0,
            Some(field),
            format!("roi 缺少必填整数字段 '{field}'。"),
            example.clone(),
        ));
    };
    match value.as_u64() {
        Some(raw) => u32::try_from(raw).map_err(|_| {
            native_error(
                "invalid_roi",
                0,
                Some(field),
                format!("{field}={raw} 超出 u32 范围。"),
                example.clone(),
            )
        }),
        None => Err(native_error(
            "invalid_roi",
            0,
            Some(field),
            format!("{field} 必须是非负整数。"),
            example.clone(),
        )),
    }
}

fn native_parse_legacy_roi(value: &Value) -> Result<Rect, NativeBatchDecodeError> {
    let example = native_observe_example();
    let Some(object) = value.as_object() else {
        return Err(native_error(
            "invalid_roi",
            0,
            Some("roi"),
            "roi 必须是 {x, y, width, height} 对象（虚拟桌面物理像素）。",
            example,
        ));
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "x" | "y" | "width" | "height") {
            let bad_field = format!("roi.{key}");
            return Err(native_error(
                "unknown_field",
                0,
                Some(bad_field.as_str()),
                format!("roi 只接受 x、y、width、height，不支持字段 '{key}'。"),
                example,
            ));
        }
    }
    let x = native_roi_i32(object.get("x"), "roi.x", &example)?;
    let y = native_roi_i32(object.get("y"), "roi.y", &example)?;
    let width = native_roi_u32(object.get("width"), "roi.width", &example)?;
    let height = native_roi_u32(object.get("height"), "roi.height", &example)?;
    let rect = Rect { x, y, width, height };
    rect.validate().map_err(|error| {
        native_error(
            "invalid_roi",
            0,
            Some("roi"),
            format!("roi 无效：{error}；宽高必须 ≥ 1 且不溢出。"),
            example,
        )
    })?;
    Ok(rect)
}

/// Tolerant native `desktop_observe` decoder (63a §1.3).
///
/// Accepts canonical `zoom` (full-source 0..1000 half-open rect) or legacy
/// `roi` (virtual-desktop physical rect) — never both; maps
/// `includeAccessibility` and `monitor_id:"virtual"` (`-> "all"`). Only the
/// clean observation mode is rendered, so legacy `overlay` accepts `"none"`
/// alone; unrendered `grid`/`som` projections are never promised or accepted.
pub fn decode_native_desktop_observe(args: &Value) -> Result<DecodedNativeObserve, NativeBatchDecodeError> {
    let example = native_observe_example();
    let Some(object) = args.as_object() else {
        return Err(native_error(
            "invalid_arguments",
            0,
            None,
            "desktop_observe 参数必须是 JSON 对象；{} 刷新当前屏。",
            example,
        ));
    };
    let allowed = [
        "monitor_id",
        "include_accessibility",
        "includeAccessibility",
        "zoom",
        "roi",
        "overlay",
    ];
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) && !native_is_annotation_field(key) {
            return Err(native_error(
                "unknown_field",
                0,
                Some(key.as_str()),
                format!(
                    "desktop_observe 不支持字段 '{key}'；可用字段：monitor_id、include_accessibility、zoom（兼容旧 roi）。"
                ),
                example.clone(),
            ));
        }
    }

    let zoom_value = object.get("zoom").filter(|value| !value.is_null());
    let roi_value = object.get("roi").filter(|value| !value.is_null());
    if zoom_value.is_some() && roi_value.is_some() {
        return Err(native_error(
            "conflicting_fields",
            0,
            Some("roi"),
            "zoom（全图 0..1000 千分矩形）与旧 roi（虚拟桌面物理像素）不能同时提供；请二选一。",
            example.clone(),
        ));
    }
    let zoom = zoom_value.map(native_parse_zoom_rect).transpose()?;
    let legacy_roi = roi_value.map(native_parse_legacy_roi).transpose()?;

    let include_accessibility =
        native_read_bool_alias(object, &["include_accessibility", "includeAccessibility"], 0, &example)?;

    let monitor_id = match object.get("monitor_id").filter(|value| !value.is_null()) {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(native_error(
                    "invalid_field",
                    0,
                    Some("monitor_id"),
                    "monitor_id 不能为空字符串；省略表示当前屏，\"all\" 表示全桌面。",
                    example.clone(),
                ));
            }
            if trimmed.eq_ignore_ascii_case("virtual") || trimmed.eq_ignore_ascii_case("all") {
                Some("all".to_owned())
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => {
            return Err(native_error(
                "invalid_field",
                0,
                Some("monitor_id"),
                "monitor_id 必须是字符串（显示器 ID、\"all\" 或旧别名 \"virtual\"）。",
                example.clone(),
            ));
        }
    };

    let overlay = match object.get("overlay").filter(|value| !value.is_null()) {
        None => "none".to_owned(),
        Some(Value::String(raw)) => match raw.trim().to_ascii_lowercase().as_str() {
            "none" => "none".to_owned(),
            other => {
                return Err(native_error(
                    "invalid_overlay",
                    0,
                    Some("overlay"),
                    format!(
                        "overlay 仅支持 none（当前只渲染干净画面，不支持 '{other}'）；请省略该字段。"
                    ),
                    example.clone(),
                ));
            }
        },
        Some(_) => {
            return Err(native_error(
                "invalid_overlay",
                0,
                Some("overlay"),
                "overlay 仅支持字符串 none（当前只渲染干净画面）；请省略该字段。",
                example.clone(),
            ));
        }
    };

    Ok(DecodedNativeObserve {
        monitor_id,
        include_accessibility,
        zoom,
        legacy_roi,
        overlay,
    })
}

// ---------------------------------------------------------------------------
// Native direct desktop call decoding (63a §1.3)
// ---------------------------------------------------------------------------

fn native_direct_example(tool: &str) -> Value {
    match tool {
        "launch_app" => json!({"app": "Notepad"}),
        "open_url" => json!({"url": "https://example.com"}),
        "list_windows" => json!({}),
        "focus_window" => json!({"window": "Notepad"}),
        "set_window_state" => json!({"window": "Notepad", "state": "maximize"}),
        "set_window_bounds" => json!({"window": "Notepad", "x": 100, "y": 100, "width": 800, "height": 600}),
        "ui_press" => json!({"element": "s0000002a:7"}),
        "ui_set" => json!({"element": "s0000002a:7", "value": "hello"}),
        "ui_focus" => json!({"element": "s0000002a:7"}),
        _ => json!({}),
    }
}

fn native_direct_object<'a>(
    args: &'a Value,
    tool: &str,
    example: &Value,
) -> Result<&'a serde_json::Map<String, Value>, NativeBatchDecodeError> {
    args.as_object().ok_or_else(|| {
        native_error(
            "invalid_arguments",
            0,
            None,
            format!("{tool} 参数必须是 JSON 对象。"),
            example.clone(),
        )
    })
}

fn native_direct_reject_unknown(
    object: &serde_json::Map<String, Value>,
    allowed: &[&str],
    tool: &str,
    example: &Value,
) -> Result<(), NativeBatchDecodeError> {
    for key in object.keys() {
        let name = key.as_str();
        if allowed.contains(&name) || native_is_annotation_field(name) {
            continue;
        }
        let mut accepted: Vec<&str> = allowed.to_vec();
        accepted.sort_unstable();
        return Err(native_error(
            "unknown_field",
            0,
            Some(name),
            format!("{tool} 不支持字段 '{name}'；可用字段：{}。", accepted.join(", ")),
            example.clone(),
        ));
    }
    Ok(())
}

fn native_direct_string_alias(
    object: &serde_json::Map<String, Value>,
    aliases: &[&str],
    tool: &str,
    example: &Value,
) -> Result<String, NativeBatchDecodeError> {
    let mut found: Option<(&str, String)> = None;
    for &alias in aliases {
        let Some(value) = object.get(alias).filter(|value| !value.is_null()) else {
            continue;
        };
        let Some(text) = value.as_str() else {
            return Err(native_error(
                "invalid_field",
                0,
                Some(alias),
                format!("{tool} 的 '{alias}' 必须是字符串。"),
                example.clone(),
            ));
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(native_error(
                "invalid_field",
                0,
                Some(alias),
                format!("{tool} 的 '{alias}' 不能为空字符串。"),
                example.clone(),
            ));
        }
        if let Some((previous_alias, previous_text)) = &found {
            if previous_text.as_str() != trimmed {
                return Err(native_error(
                    "conflicting_fields",
                    0,
                    Some(alias),
                    format!("{tool} 的 '{alias}' 与 '{previous_alias}' 不一致；若同时提供请写成相同值，或只保留一个。"),
                    example.clone(),
                ));
            }
        } else {
            found = Some((alias, trimmed.to_owned()));
        }
    }
    match found {
        Some((_, text)) => Ok(text),
        None => Err(native_error(
            "missing_field",
            0,
            Some(aliases[0]),
            format!("{tool} 缺少必填字段（可用别名：{}）。", aliases.join(" / ")),
            example.clone(),
        )),
    }
}

fn native_direct_raw_string_alias(
    object: &serde_json::Map<String, Value>,
    aliases: &[&str],
    tool: &str,
    example: &Value,
) -> Result<String, NativeBatchDecodeError> {
    let mut found: Option<(&str, String)> = None;
    for &alias in aliases {
        let Some(value) = object.get(alias).filter(|value| !value.is_null()) else {
            continue;
        };
        let Some(text) = value.as_str() else {
            return Err(native_error(
                "invalid_field",
                0,
                Some(alias),
                format!("{tool} 的 '{alias}' 必须是字符串（空串表示清空）。"),
                example.clone(),
            ));
        };
        if let Some((previous_alias, previous_text)) = &found {
            if previous_text.as_str() != text {
                return Err(native_error(
                    "conflicting_fields",
                    0,
                    Some(alias),
                    format!("{tool} 的 '{alias}' 与 '{previous_alias}' 不一致；只保留一个或写成相同值。"),
                    example.clone(),
                ));
            }
        } else {
            found = Some((alias, text.to_owned()));
        }
    }
    match found {
        Some((_, text)) => Ok(text),
        None => Err(native_error(
            "missing_field",
            0,
            Some(aliases[0]),
            format!("{tool} 缺少必填字段 '{}'；空字符串表示清空该控件。", aliases[0]),
            example.clone(),
        )),
    }
}

fn native_direct_u16_field(
    object: &serde_json::Map<String, Value>,
    field: &str,
    min: u16,
    max: u16,
    tool: &str,
    example: &Value,
) -> Result<u16, NativeBatchDecodeError> {
    let Some(value) = object.get(field).filter(|value| !value.is_null()) else {
        return Err(native_error(
            "missing_field",
            0,
            Some(field),
            format!("{tool} 缺少必填整数字段 '{field}'（{min}..={max}）。"),
            example.clone(),
        ));
    };
    if let Some(raw) = value.as_u64() {
        if raw >= u64::from(min) && raw <= u64::from(max) {
            return Ok(raw as u16);
        }
        return Err(native_error(
            "out_of_range",
            0,
            Some(field),
            format!("{tool}.{field}={raw} 必须在 {min}..={max} 之间。"),
            example.clone(),
        ));
    }
    if value.as_i64().is_some() {
        return Err(native_error(
            "out_of_range",
            0,
            Some(field),
            format!("{tool}.{field}={value} 必须在 {min}..={max} 之间。"),
            example.clone(),
        ));
    }
    Err(native_error(
        "invalid_field",
        0,
        Some(field),
        format!("{tool}.{field} 必须是 {min}..={max} 的整数。"),
        example.clone(),
    ))
}

/// Tolerant decoder for the nine native direct desktop functions (63a §1.3)
/// returning the typed [`DesktopDirect`] request.
pub fn decode_native_direct_call(tool_name: &str, args: &Value) -> Result<DesktopDirect, NativeBatchDecodeError> {
    let example = native_direct_example(tool_name);
    match tool_name {
        "launch_app" => {
            let object = native_direct_object(args, tool_name, &example)?;
            let allowed = ["app", "name", "target"];
            native_direct_reject_unknown(object, &allowed, tool_name, &example)?;
            let app = native_direct_string_alias(object, &allowed, tool_name, &example)?;
            Ok(DesktopDirect::LaunchApp {
                app,
                wait_budget_ms: None,
                poll_interval_ms: None,
            })
        }
        "open_url" => {
            let object = native_direct_object(args, tool_name, &example)?;
            let allowed = ["url", "target"];
            native_direct_reject_unknown(object, &allowed, tool_name, &example)?;
            let url = native_direct_string_alias(object, &allowed, tool_name, &example)?;
            let parsed = url::Url::parse(&url).map_err(|error| {
                native_error(
                    "invalid_url",
                    0,
                    Some("url"),
                    format!("open_url 需要完整 HTTP(S) 网址（以 http:// 或 https:// 开头并含有效主机）：{error}"),
                    example.clone(),
                )
            })?;
            let valid_scheme = matches!(parsed.scheme(), "http" | "https");
            let has_host = parsed.host_str().is_some_and(|host| !host.is_empty());
            if !valid_scheme || !has_host {
                return Err(native_error(
                    "invalid_url",
                    0,
                    Some("url"),
                    "open_url 只接受 http:// 或 https:// 开头的完整网址。",
                    example.clone(),
                ));
            }
            Ok(DesktopDirect::OpenUrl { url })
        }
        "list_windows" => {
            let object = native_direct_object(args, tool_name, &example)?;
            let allowed = ["query"];
            native_direct_reject_unknown(object, &allowed, tool_name, &example)?;
            let query = match object.get("query").filter(|value| !value.is_null()) {
                None => None,
                Some(Value::String(raw)) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_owned())
                    }
                }
                Some(_) => {
                    return Err(native_error(
                        "invalid_field",
                        0,
                        Some("query"),
                        "list_windows 的 query 必须是字符串（省略或空串表示列出全部窗口）。",
                        example.clone(),
                    ));
                }
            };
            Ok(DesktopDirect::ListWindows { query })
        }
        "focus_window" => {
            let object = native_direct_object(args, tool_name, &example)?;
            let allowed = ["window", "window_id", "target"];
            native_direct_reject_unknown(object, &allowed, tool_name, &example)?;
            let window = native_direct_string_alias(object, &allowed, tool_name, &example)?;
            Ok(DesktopDirect::FocusWindow { window })
        }
        "set_window_state" => {
            let object = native_direct_object(args, tool_name, &example)?;
            let allowed = ["window", "window_id", "target", "state"];
            native_direct_reject_unknown(object, &allowed, tool_name, &example)?;
            let window = native_direct_string_alias(
                object,
                &["window", "window_id", "target"],
                tool_name,
                &example,
            )?;
            let state = match object.get("state").filter(|value| !value.is_null()) {
                None => {
                    return Err(native_error(
                        "missing_field",
                        0,
                        Some("state"),
                        "set_window_state 需要 state：minimize、maximize、restore 或 close。",
                        example.clone(),
                    ));
                }
                Some(Value::String(raw)) => match raw.trim().to_ascii_lowercase().as_str() {
                    "minimize" => WindowStateAction::Minimize,
                    "maximize" => WindowStateAction::Maximize,
                    "restore" => WindowStateAction::Restore,
                    "close" => WindowStateAction::Close,
                    other => {
                        return Err(native_error(
                            "invalid_state",
                            0,
                            Some("state"),
                            format!("state 仅支持 minimize、maximize、restore、close（收到 '{other}'）。"),
                            example.clone(),
                        ));
                    }
                },
                Some(_) => {
                    return Err(native_error(
                        "invalid_state",
                        0,
                        Some("state"),
                        "state 必须是字符串：minimize、maximize、restore 或 close。",
                        example.clone(),
                    ));
                }
            };
            Ok(DesktopDirect::SetWindowState { window, state })
        }
        "set_window_bounds" => {
            let object = native_direct_object(args, tool_name, &example)?;
            let allowed = [
                "window",
                "window_id",
                "target",
                "monitor_id",
                "x",
                "y",
                "width",
                "height",
            ];
            native_direct_reject_unknown(object, &allowed, tool_name, &example)?;
            let window = native_direct_string_alias(
                object,
                &["window", "window_id", "target"],
                tool_name,
                &example,
            )?;
            let monitor_id = match object.get("monitor_id").filter(|value| !value.is_null()) {
                None => None,
                Some(Value::String(raw)) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return Err(native_error(
                            "invalid_field",
                            0,
                            Some("monitor_id"),
                            "monitor_id 不能为空字符串；省略表示该窗所在屏。",
                            example.clone(),
                        ));
                    }
                    Some(trimmed.to_owned())
                }
                Some(_) => {
                    return Err(native_error(
                        "invalid_field",
                        0,
                        Some("monitor_id"),
                        "monitor_id 必须是显示器 ID 字符串。",
                        example.clone(),
                    ));
                }
            };
            let x = native_direct_u16_field(object, "x", 0, 999, tool_name, &example)?;
            let y = native_direct_u16_field(object, "y", 0, 999, tool_name, &example)?;
            let width = native_direct_u16_field(object, "width", 1, 1000, tool_name, &example)?;
            let height = native_direct_u16_field(object, "height", 1, 1000, tool_name, &example)?;
            if u32::from(x) + u32::from(width) > 1000 {
                return Err(native_error(
                    "out_of_range",
                    0,
                    Some("width"),
                    format!(
                        "x + width = {} 超过 1000；窗口千分矩形右边界必须 ≤ 1000。",
                        u32::from(x) + u32::from(width)
                    ),
                    example.clone(),
                ));
            }
            if u32::from(y) + u32::from(height) > 1000 {
                return Err(native_error(
                    "out_of_range",
                    0,
                    Some("height"),
                    format!(
                        "y + height = {} 超过 1000；窗口千分矩形下边界必须 ≤ 1000。",
                        u32::from(y) + u32::from(height)
                    ),
                    example.clone(),
                ));
            }
            Ok(DesktopDirect::SetWindowBounds {
                window,
                monitor_id,
                x,
                y,
                width,
                height,
            })
        }
        "ui_press" | "ui_focus" => {
            let object = native_direct_object(args, tool_name, &example)?;
            let allowed = ["element", "element_token", "node_ref", "target_text", "label"];
            native_direct_reject_unknown(object, &allowed, tool_name, &example)?;
            let element = native_direct_string_alias(object, &allowed, tool_name, &example)?;
            if tool_name == "ui_press" {
                Ok(DesktopDirect::Press { element })
            } else {
                Ok(DesktopDirect::Focus { element })
            }
        }
        "ui_set" => {
            let object = native_direct_object(args, tool_name, &example)?;
            let allowed = [
                "element",
                "element_token",
                "node_ref",
                "target_text",
                "label",
                "value",
                "text",
            ];
            native_direct_reject_unknown(object, &allowed, tool_name, &example)?;
            let element = native_direct_string_alias(
                object,
                &["element", "element_token", "node_ref", "target_text", "label"],
                tool_name,
                &example,
            )?;
            let value = native_direct_raw_string_alias(object, &["value", "text"], tool_name, &example)?;
            Ok(DesktopDirect::Set { element, value })
        }
        "desktop_observe" | "desktop_act" => Err(native_error(
            "unsupported_tool",
            0,
            None,
            format!("{tool_name} 不是直达工具：请分别使用 decode_native_desktop_observe / decode_native_desktop_act。"),
            json!({}),
        )),
        other => Err(native_error(
            "unknown_tool",
            0,
            None,
            format!(
                "未知原生桌面工具 '{other}'；直达工具支持 launch_app、open_url、list_windows、focus_window、set_window_state、set_window_bounds、ui_press、ui_set、ui_focus。"
            ),
            json!({}),
        )),
    }
}

// ---------------------------------------------------------------------------
// Compact model-facing receipt projections (63a §1.5)
// ---------------------------------------------------------------------------

fn native_mouse_button_str(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
    }
}

fn native_settle_str(settle: SettleOutcome) -> &'static str {
    match settle {
        SettleOutcome::Stable => "stable",
        SettleOutcome::Animating => "animating",
        SettleOutcome::NoChange => "no_change",
        SettleOutcome::Unknown => "unknown",
        SettleOutcome::NotApplicable => "not_applicable",
    }
}

fn native_compact_held_json(held: &HeldInputs) -> Value {
    let buttons: Vec<&str> = held.buttons.iter().map(|button| native_mouse_button_str(*button)).collect();
    json!({"keys": held.keys, "buttons": buttons})
}

fn native_compact_cleanup_json(cleanup: &BatchCleanup) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("attempted".into(), Value::Bool(cleanup.attempted));
    object.insert("confirmed".into(), Value::Bool(cleanup.confirmed));
    if let Some(error) = &cleanup.error {
        object.insert("error".into(), Value::String(error.clone()));
    }
    Value::Object(object)
}

fn native_compact_window_json(window: &DirectWindowInfo, source_bounds: Option<Rect>) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("id".into(), Value::String(window.id.clone()));
    if !window.app.is_empty() {
        object.insert("app".into(), Value::String(window.app.clone()));
    }
    object.insert("title".into(), Value::String(window.title.clone()));
    object.insert("state".into(), Value::String(window.state.clone()));
    if !window.monitor_id.is_empty() {
        object.insert("monitor_id".into(), Value::String(window.monitor_id.clone()));
    }
    // Raw physical `bounds` stays omitted; when the current source screen bounds
    // are known, project the intersection into full-source `0..1000` `window_rect`
    // (explicitly labeled as window geometry, never canvas).
    if let Some(sb) = source_bounds
        && let Some(rect) = physical_rect_intersection_norm1000(window.bounds, sb)
    {
        object.insert("window_rect".into(), json!(rect));
    }
    Value::Object(object)
}

fn native_compact_action_error_json(error: &DirectActionError) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("code".into(), Value::String(error.code.clone()));
    object.insert("hint".into(), Value::String(error.hint.clone()));
    if let Some(field) = &error.field {
        object.insert("field".into(), Value::String(field.clone()));
    }
    if let Some(failed_index) = error.failed_index {
        object.insert("failed_index".into(), json!(failed_index));
    }
    if !error.candidates.is_empty() {
        object.insert("candidates".into(), json!(error.candidates));
    }
    Value::Object(object)
}

/// Projects one full [`DesktopDirectOutcome`] into the compact model-facing
/// receipt (63a §1.5): routine successes omit raw geometry (`bounds`), empty
/// lists and null optionals, while failures, partial execution, held inputs,
/// cleanup, readback (including empty-string readback) and errors are kept.
pub fn compact_direct_outcome_json(outcome: &DesktopDirectOutcome) -> Value {
    compact_direct_outcome_json_with_source(outcome, None)
}

/// Same compact model-facing projection as [`compact_direct_outcome_json`], plus
/// normalized full-source `0..1000` `window_rect` intersection for windows when
/// `source_bounds` is supplied.
pub fn compact_direct_outcome_json_with_source(
    outcome: &DesktopDirectOutcome,
    source_bounds: Option<Rect>,
) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("ok".into(), Value::Bool(outcome.ok));
    object.insert("route".into(), Value::String(outcome.route.clone()));
    object.insert("state".into(), Value::String(outcome.state.clone()));
    object.insert("executed".into(), json!(outcome.executed));
    object.insert("effect".into(), Value::String(outcome.effect.clone()));
    object.insert("settle".into(), Value::String(native_settle_str(outcome.settle).to_owned()));

    if !outcome.evidence.is_empty() {
        let items: Vec<Value> = outcome
            .evidence
            .iter()
            .map(|item| json!({"kind": item.kind, "detail": item.detail}))
            .collect();
        object.insert("evidence".into(), Value::Array(items));
    }
    if let Some(window) = &outcome.window {
        object.insert(
            "window".into(),
            native_compact_window_json(window, source_bounds),
        );
    }
    if let Some(previous_id) = &outcome.previous_id {
        object.insert("previous_id".into(), Value::String(previous_id.clone()));
    }
    if let Some(host) = &outcome.host {
        object.insert("host".into(), Value::String(host.clone()));
    }
    if let Some(element) = &outcome.element {
        object.insert("element".into(), Value::String(element.clone()));
    }
    if let Some(focused) = outcome.focused {
        object.insert("focused".into(), Value::Bool(focused));
    }
    if let Some(matched) = outcome.matched {
        object.insert("matched".into(), Value::Bool(matched));
    }
    if let Some(readback) = &outcome.readback {
        object.insert("readback".into(), Value::String(readback.clone()));
    }

    // `list_windows` payloads: an executed result with no window/element/host
    // identity is still a window list (possibly empty, possibly null foreground).
    let list_like_empty = outcome.ok
        && outcome.window.is_none()
        && outcome.element.is_none()
        && outcome.host.is_none()
        && outcome.previous_id.is_none()
        && outcome.readback.is_none()
        && outcome.focused.is_none()
        && outcome.matched.is_none()
        && outcome.error.is_none()
        && outcome.windows.is_empty()
        && outcome.foreground.is_none();
    if !outcome.windows.is_empty() || outcome.foreground.is_some() || list_like_empty {
        let windows: Vec<Value> = outcome
            .windows
            .iter()
            .map(|w| native_compact_window_json(w, source_bounds))
            .collect();
        object.insert("windows".into(), Value::Array(windows));
        object.insert(
            "foreground".into(),
            outcome
                .foreground
                .as_ref()
                .map_or(Value::Null, |id| Value::String(id.clone())),
        );
    }

    if let Some(held) = &outcome.held {
        object.insert("held".into(), native_compact_held_json(held));
    }
    if let Some(cleanup) = &outcome.cleanup {
        object.insert("cleanup".into(), native_compact_cleanup_json(cleanup));
    }
    if let Some(error) = &outcome.error {
        object.insert("error".into(), native_compact_action_error_json(error));
    }
    if let Some(hint) = &outcome.hint {
        object.insert("hint".into(), Value::String(hint.clone()));
    }
    Value::Object(object)
}

/// Projects a pre-parse batch failure into a compact model-facing receipt
/// (63a §1.3/§1.5): `executed: 0`, `state: "not_executed"`, `effect: "refused"`,
/// exact `failed_index`/field/hint with a valid retry example, plus current
/// `held` inputs and any `cleanup` report.
pub fn compact_batch_error_json(
    err: &NativeBatchDecodeError,
    held: &HeldInputs,
    cleanup: Option<&BatchCleanup>,
) -> Value {
    let mut error_object = serde_json::Map::new();
    error_object.insert("code".into(), Value::String(err.code.clone()));
    error_object.insert("hint".into(), Value::String(err.hint.clone()));
    if let Some(field) = &err.field {
        error_object.insert("field".into(), Value::String(field.clone()));
    }
    error_object.insert("failed_index".into(), json!(err.failed_index));
    error_object.insert("example".into(), err.example.clone());

    let mut object = serde_json::Map::new();
    object.insert("ok".into(), Value::Bool(false));
    object.insert("route".into(), Value::String("none".into()));
    object.insert("state".into(), Value::String("not_executed".into()));
    object.insert("executed".into(), json!(0));
    object.insert("effect".into(), Value::String("refused".into()));
    object.insert("failed_index".into(), json!(err.failed_index));
    object.insert("error".into(), Value::Object(error_object));
    object.insert("held".into(), native_compact_held_json(held));
    if let Some(cleanup) = cleanup {
        object.insert("cleanup".into(), native_compact_cleanup_json(cleanup));
    }
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_declare_exposes_monitor_id_a11y_and_batching_guidance() {
        let caps = ServiceCapabilities {
            desktop_batch: true,
            observe_view: true,
            ..Default::default()
        };
        let spec = tools_declare(caps);
        let act = spec
            .tools
            .iter()
            .find(|t| t["name"] == "desktop_act")
            .expect("desktop_act declared");
        let act_desc = act["description"].as_str().unwrap_or_default();
        assert!(act_desc.contains("1..128"));
        assert!(act_desc.contains("batch"));
        assert_eq!(act["parameters"]["properties"]["steps"]["maxItems"], DESKTOP_ACT_MAX_STEPS);

        let obs = spec
            .tools
            .iter()
            .find(|t| t["name"] == "desktop_observe")
            .expect("desktop_observe declared");
        let obs_props = obs["parameters"]["properties"].as_object().expect("props");
        assert!(obs_props.contains_key("roi"));
        assert!(obs_props.contains_key("monitor_id"));
        assert!(obs_props.contains_key("include_accessibility"));
    }

    #[test]
    fn decode_desktop_observe_parses_monitor_id_and_a11y_flags() {
        let parsed = decode_desktop_observe(&json!({
            "monitor_id": "  DISPLAY2  ",
            "include_accessibility": true
        }))
        .expect("valid desktop_observe args");
        assert_eq!(parsed.roi, None);
        assert_eq!(parsed.monitor_id.as_deref(), Some("DISPLAY2"));
        assert_eq!(parsed.include_accessibility, Some(true));

        let empty = decode_desktop_observe(&json!({})).expect("empty args");
        assert_eq!(empty, DesktopObserveArgs::default());

        assert!(decode_desktop_observe(&json!({"monitor_id": "   "})).is_err());
        assert!(decode_desktop_observe(&json!({"monitor_id": 123})).is_err());
        assert!(decode_desktop_observe(&json!({"include_accessibility": "yes"})).is_err());
        assert!(decode_desktop_observe(&json!({"unknown": 1})).is_err());
    }

    #[test]
    fn f1_decode_desktop_act_allows_65_and_128_steps_and_rejects_129() {
        assert_eq!(DESKTOP_ACT_MAX_STEPS, 128);
        let mk = |n: usize| {
            let steps: Vec<Value> = (0..n)
                .map(|_| json!({"op": "move", "target": {"x": 0.5, "y": 0.5}}))
                .collect();
            json!({"steps": steps})
        };
        match decode_tools_call("desktop_act", &mk(65)).expect("65 steps allowed") {
            DecodedIntent::Desktop(actions) => assert_eq!(actions.len(), 65),
            other => panic!("unexpected intent: {other:?}"),
        }
        match decode_tools_call("desktop_act", &mk(128)).expect("128 steps allowed") {
            DecodedIntent::Desktop(actions) => assert_eq!(actions.len(), 128),
            other => panic!("unexpected intent: {other:?}"),
        }
        assert!(
            decode_tools_call("desktop_act", &mk(129)).is_err(),
            "129 steps must be rejected"
        );
    }
}
