//! OpenAI Responses API Computer Use dialect (`{"type":"computer"}` /
//! `computer_call` with `actions[]` or single `action`).
//!
//! Donor reference: `upstream trycua/cua (libs/python/agent/cua_agent/loops/openai.py:18-135)`
//! and `upstream trycua/cua (libs/python/agent/cua_agent/responses.py:93-232,564-595,720-840)`.
//! Coordinates in `computer_call` actions are screenshot frame pixels and are
//! mapped through [`CoordMapper::frame_pixel_to_source_norm`].

use cua_contract::{
    CoreAction, CoordMapper, MouseButton, ObservationMeta, Target,
};
use serde_json::{Value, json};

use super::{
    CodecError, DecodedIntent, DialectToolSpec, keys, mapper_for, mouse_button, optional_number,
    required_number, required_string,
};

/// Declare the Responses API native computer tool.
pub fn declare(_view: &ObservationMeta) -> DialectToolSpec {
    DialectToolSpec {
        tools: Vec::new(),
        native_tools: vec![json!({"type": "computer"})],
        extra_headers: Vec::new(),
        system_addendum: None,
    }
}

/// Decode one folded `computer_call` tool call.
pub fn decode_call(tool_name: &str, args: &Value, view: &ObservationMeta) -> Result<DecodedIntent, CodecError> {
    if !matches!(tool_name, "computer_call" | "computer" | "computer_use") {
        return Err(CodecError::InvalidCall(format!(
            "unsupported tool '{tool_name}' for dialect openai_computer"
        )));
    }
    let object = args
        .as_object()
        .ok_or_else(|| CodecError::InvalidCall("computer_call arguments must be a JSON object".into()))?;
    // Never emit executable actions while the provider reports pending safety
    // checks; the caller must stop and surface the confirmation requirement.
    if let Some(checks) = object
        .get("pending_safety_checks")
        .and_then(Value::as_array)
        .filter(|checks| !checks.is_empty())
    {
        let messages: Vec<String> = checks
            .iter()
            .map(|check| {
                check
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|message| !message.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| check.to_string())
            })
            .collect();
        return Ok(DecodedIntent::RequiresConfirmation {
            reason: format!("OpenAI computer_call requires confirmation: {}", messages.join("; ")),
            checks: checks.clone(),
        });
    }
    let mapper = mapper_for(view)?;
    let actions: Vec<&Value> = if let Some(array) = object.get("actions").and_then(Value::as_array) {
        if array.is_empty() {
            return Err(CodecError::InvalidCall(
                "computer_call.actions must not be empty".into(),
            ));
        }
        array.iter().collect()
    } else if let Some(action) = object.get("action") {
        if let Some(array) = action.as_array() {
            if array.is_empty() {
                return Err(CodecError::InvalidCall(
                    "computer_call.action must not be empty".into(),
                ));
            }
            array.iter().collect()
        } else if action.is_object() {
            vec![action]
        } else if action.is_string() {
            vec![args]
        } else {
            return Err(CodecError::InvalidCall(
                "computer_call.action must be an object, array or action name".into(),
            ));
        }
    } else if object.contains_key("type") {
        vec![args]
    } else {
        return Err(CodecError::InvalidCall(
            "computer_call requires 'action' or 'actions'".into(),
        ));
    };

    let mut desktop_actions: Vec<CoreAction> = Vec::new();
    let mut observe = false;
    let mut finished: Option<String> = None;
    for action in actions {
        match map_action(action, &mapper)? {
            DecodedIntent::Desktop(mut steps) => desktop_actions.append(&mut steps),
            DecodedIntent::Observe { .. } => observe = true,
            DecodedIntent::Finished(text) => finished = Some(text),
            DecodedIntent::Browser(_) | DecodedIntent::RequiresConfirmation { .. } => {
                return Err(CodecError::InvalidCall(
                    "unexpected non-computer intent from OpenAI action".into(),
                ));
            }
        }
    }
    if let Some(text) = finished {
        if observe || !desktop_actions.is_empty() {
            return Err(CodecError::InvalidCall(
                "finished/terminate cannot be combined with input actions".into(),
            ));
        }
        return Ok(DecodedIntent::Finished(text));
    }
    if observe {
        if !desktop_actions.is_empty() {
            return Err(CodecError::InvalidCall(
                "screenshot action must not be combined with input actions in one call".into(),
            ));
        }
        return Ok(DecodedIntent::Observe { roi: None });
    }
    if desktop_actions.is_empty() {
        return Err(CodecError::InvalidCall(
            "computer_call produced no executable action".into(),
        ));
    }
    Ok(DecodedIntent::Desktop(desktop_actions))
}

fn frame_point(
    object: &serde_json::Map<String, Value>,
    x_field: &str,
    y_field: &str,
    mapper: &CoordMapper,
    context: &str,
) -> Result<Target, CodecError> {
    let x = required_number(object, x_field, context)?;
    let y = required_number(object, y_field, context)?;
    let ix = rounded_i32(x, x_field)?;
    let iy = rounded_i32(y, y_field)?;
    let norm = mapper
        .frame_pixel_to_source_norm(ix, iy)
        .map_err(|error| CodecError::InvalidCall(format!("{context}: {error}")))?;
    Ok(Target::Point(norm))
}

fn rounded_i32(value: f64, field: &str) -> Result<i32, CodecError> {
    let rounded = value.round();
    if !rounded.is_finite() || rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
        return Err(CodecError::InvalidCall(format!(
            "coordinate '{field}' is outside the supported range"
        )));
    }
    Ok(rounded as i32)
}

fn modifier_keys(
    object: &serde_json::Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<Vec<String>, CodecError> {
    let Some(value) = object.get(field) else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let array = value.as_array().ok_or_else(|| {
        CodecError::InvalidCall(format!("field '{field}' for {context} must be an array of keys"))
    })?;
    let keys: Vec<String> = array
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| CodecError::InvalidCall(format!("'{field}' keys must be strings")))
        })
        .collect::<Result<_, _>>()?;
    keys::normalize_chord(&keys).map_err(|error| CodecError::InvalidCall(error.to_string()))
}

fn with_held_keys(mut keys_down: Vec<String>, action: CoreAction) -> Vec<CoreAction> {
    let mut steps = Vec::with_capacity(keys_down.len() * 2 + 1);
    for key in &keys_down {
        steps.push(CoreAction::KeyDown { key: key.clone() });
    }
    steps.push(action);
    for key in keys_down.drain(..).rev() {
        steps.push(CoreAction::KeyUp { key });
    }
    steps
}

fn map_action(action: &Value, mapper: &CoordMapper) -> Result<DecodedIntent, CodecError> {
    let object = action
        .as_object()
        .ok_or_else(|| CodecError::InvalidCall("computer_call action must be a JSON object".into()))?;
    let kind = object
        .get("type")
        .or_else(|| object.get("action"))
        .and_then(Value::as_str)
        .ok_or_else(|| CodecError::InvalidCall("computer_call action requires a string 'type'".into()))?;
    let context = format!("action '{kind}'");
    match kind {
        "click" | "double_click" | "triple_click" | "right_click" | "middle_click" => {
            let target = frame_point(object, "x", "y", mapper, &context)?;
            let (button, count) = match kind {
                "double_click" => (MouseButton::Left, 2),
                "triple_click" => (MouseButton::Left, 3),
                "right_click" => (MouseButton::Right, 1),
                "middle_click" => (MouseButton::Middle, 1),
                "click" => (
                    mouse_button(
                        object.get("button").and_then(Value::as_str),
                        &context,
                    )?,
                    1,
                ),
                _ => unreachable!(),
            };
            let held = modifier_keys(object, "keys", &context)?;
            let click = CoreAction::Click {
                target,
                button,
                count,
            };
            Ok(DecodedIntent::Desktop(if held.is_empty() {
                vec![click]
            } else {
                with_held_keys(held, click)
            }))
        }
        "move" | "mouse_move" | "mousemove" => {
            let target = frame_point(object, "x", "y", mapper, &context)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Move { target }]))
        }
        "drag" => {
            let path = object
                .get("path")
                .and_then(Value::as_array)
                .ok_or_else(|| CodecError::InvalidCall("action 'drag' requires a 'path' array".into()))?;
            if path.len() < 2 {
                return Err(CodecError::InvalidCall(
                    "action 'drag' requires at least two path points".into(),
                ));
            }
            let start = path
                .first()
                .and_then(Value::as_object)
                .ok_or_else(|| CodecError::InvalidCall("drag path points must be objects".into()))?;
            let end = path
                .last()
                .and_then(Value::as_object)
                .ok_or_else(|| CodecError::InvalidCall("drag path points must be objects".into()))?;
            let from = frame_point(start, "x", "y", mapper, "drag start")?;
            let to = frame_point(end, "x", "y", mapper, "drag end")?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Drag { from, to }]))
        }
        "keypress" => {
            let array = object
                .get("keys")
                .and_then(Value::as_array)
                .ok_or_else(|| CodecError::InvalidCall("action 'keypress' requires a 'keys' array".into()))?;
            let keys: Vec<String> = array
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| CodecError::InvalidCall("keypress keys must be strings".into()))
                })
                .collect::<Result<_, _>>()?;
            let chord = keys::normalize_chord(&keys).map_err(|error| CodecError::InvalidCall(error.to_string()))?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Key { chord }]))
        }
        "type" | "type_text" => {
            let text = required_string(object, "text", &context)?;
            if text.is_empty() {
                return Err(CodecError::InvalidCall("action 'type' requires non-empty text".into()));
            }
            Ok(DecodedIntent::Desktop(vec![CoreAction::Text(text)]))
        }
        "scroll" => {
            let target = frame_point(object, "x", "y", mapper, &context)?;
            let scroll_x = optional_number(object, "scroll_x", &context)?.unwrap_or(0.0);
            let scroll_y = optional_number(object, "scroll_y", &context)?.unwrap_or(0.0);
            if scroll_y == 0.0 {
                if scroll_x != 0.0 {
                    return Err(CodecError::Unsupported(
                        "horizontal scrolling has no CoreAction::Scroll equivalent".into(),
                    ));
                }
                return Err(CodecError::InvalidCall(
                    "action 'scroll' requires a nonzero scroll_y".into(),
                ));
            }
            if scroll_x != 0.0 {
                return Err(CodecError::Unsupported(
                    "horizontal scrolling has no CoreAction::Scroll equivalent".into(),
                ));
            }
            let ticks = super::pixels_to_ticks(scroll_y).min(i64::from(i32::MAX)) as i32;
            // CoreAction delta positive = up; OpenAI scroll_y positive = down.
            let delta = if scroll_y > 0.0 { -ticks } else { ticks };
            Ok(DecodedIntent::Desktop(vec![CoreAction::Scroll { target, delta }]))
        }
        "wait" => {
            let ms = optional_number(object, "ms", &context)?
                .or(optional_number(object, "duration", &context)?)
                .map(|value| (value.max(0.0)).round() as u64)
                .unwrap_or(1000);
            Ok(DecodedIntent::Desktop(vec![CoreAction::WaitMs(ms)]))
        }
        "screenshot" => Ok(DecodedIntent::Observe { roi: None }),
        "left_mouse_down" | "mouse_down" => {
            let target = if object.contains_key("x") || object.contains_key("y") {
                Some(frame_point(object, "x", "y", mapper, &context)?)
            } else {
                None
            };
            Ok(DecodedIntent::Desktop(vec![CoreAction::MouseDown {
                target,
                button: MouseButton::Left,
            }]))
        }
        "left_mouse_up" | "mouse_up" => {
            let target = if object.contains_key("x") || object.contains_key("y") {
                Some(frame_point(object, "x", "y", mapper, &context)?)
            } else {
                None
            };
            Ok(DecodedIntent::Desktop(vec![CoreAction::MouseUp {
                target,
                button: MouseButton::Left,
            }]))
        }
        "terminate" | "finished" => {
            let text = object
                .get("text")
                .or_else(|| object.get("content"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    object
                        .get("status")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "Task completed.".to_owned());
            Ok(DecodedIntent::Finished(text))
        }
        other => Err(CodecError::Unsupported(format!(
            "unsupported OpenAI computer action '{other}'"
        ))),
    }
}
