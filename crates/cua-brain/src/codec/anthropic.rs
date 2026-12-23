//! Anthropic Computer Use dialect (`computer_20251124`, beta
//! `computer-use-2025-11-24`).
//!
//! Donor reference:
//! `upstream anthropics/claude-quickstarts (computer-use-demo/computer_use_demo/tools/computer.py:100-111,312-509)`.
//! Coordinates and `zoom` regions are screenshot-frame pixels mapped through
//! [`CoordMapper::frame_pixel_to_source_norm`]; a `zoom` action becomes an
//! [`DecodedIntent::Observe`] carrying the physical source ROI so callers derive
//! a same-frame HD crop while later coordinates stay in the original display
//! frame (the caller keeps the original display view geometry for decoding).

use cua_contract::{CoreAction, CoordMapper, MouseButton, ObservationMeta, Rect, Target};
use serde_json::{Value, json};

use super::{
    CodecError, DecodedIntent, DialectToolSpec, keys, mapper_for, required_number, required_string,
};

/// Declare the Anthropic `computer_20251124` tool with zoom enabled.
pub fn declare(view: &ObservationMeta) -> DialectToolSpec {
    DialectToolSpec {
        tools: Vec::new(),
        native_tools: vec![json!({
            "type": "computer_20251124",
            "name": "computer",
            "display_width_px": view.geometry.image_width,
            "display_height_px": view.geometry.image_height,
            "enable_zoom": true
        })],
        extra_headers: vec![(
            "anthropic-beta".into(),
            "computer-use-2025-11-24".into(),
        )],
        system_addendum: None,
    }
}

fn is_computer_tool(tool_name: &str) -> bool {
    tool_name == "computer" || tool_name.starts_with("computer_")
}

fn frame_target(
    value: &Value,
    field: &str,
    mapper: &CoordMapper,
    context: &str,
) -> Result<Target, CodecError> {
    let array = value
        .as_array()
        .filter(|array| array.len() == 2)
        .ok_or_else(|| CodecError::InvalidCall(format!("field '{field}' for {context} must be [x, y]")))?;
    let mut coords = [0i32; 2];
    for (axis, item) in array.iter().enumerate() {
        let number = item
            .as_f64()
            .filter(|number| number.is_finite())
            .ok_or_else(|| CodecError::InvalidCall(format!("'{field}' coordinates must be finite numbers")))?;
        let rounded = number.round();
        if rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
            return Err(CodecError::InvalidCall(format!(
                "'{field}' coordinate is outside the supported range"
            )));
        }
        coords[axis] = rounded as i32;
    }
    let norm = mapper
        .frame_pixel_to_source_norm(coords[0], coords[1])
        .map_err(|error| CodecError::InvalidCall(format!("{context}: {error}")))?;
    Ok(Target::Point(norm))
}

fn optional_target(
    object: &serde_json::Map<String, Value>,
    mapper: &CoordMapper,
    context: &str,
    view: &ObservationMeta,
) -> Result<Option<Target>, CodecError> {
    match object.get("coordinate") {
        None | Some(Value::Null) => Ok(view
            .pointer
            .map(|pointer| Target::Point(pointer.point))),
        Some(value) => frame_target(value, "coordinate", mapper, context).map(Some),
    }
}

fn required_target(
    object: &serde_json::Map<String, Value>,
    field: &str,
    mapper: &CoordMapper,
    context: &str,
) -> Result<Target, CodecError> {
    let value = object
        .get(field)
        .ok_or_else(|| CodecError::InvalidCall(format!("missing required coordinate '{field}' for {context}")))?;
    frame_target(value, field, mapper, context)
}

fn duration_ms(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<u64, CodecError> {
    let duration = required_number(object, "duration", context)?;
    if !(0.0..=100.0).contains(&duration) {
        return Err(CodecError::InvalidCall(format!(
            "duration for {context} must be between 0 and 100 seconds"
        )));
    }
    Ok((duration * 1000.0).round() as u64)
}

fn held_modifiers(
    object: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<Vec<String>, CodecError> {
    match object.get("key") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(text)) => {
            if text.trim().is_empty() {
                return Ok(Vec::new());
            }
            keys::parse_chord_str(text).map_err(|error| {
                CodecError::InvalidCall(format!("invalid held key for {context}: {error}"))
            })
        }
        Some(_) => Err(CodecError::InvalidCall(format!(
            "field 'key' for {context} must be a string"
        ))),
    }
}

fn with_held_keys(mut held: Vec<String>, action: CoreAction) -> Vec<CoreAction> {
    let mut steps = Vec::with_capacity(held.len() * 2 + 1);
    for key in &held {
        steps.push(CoreAction::KeyDown { key: key.clone() });
    }
    steps.push(action);
    for key in held.drain(..).rev() {
        steps.push(CoreAction::KeyUp { key });
    }
    steps
}

fn zoom_rect(region: &Value, mapper: &CoordMapper) -> Result<Rect, CodecError> {
    let array = region
        .as_array()
        .filter(|array| array.len() == 4)
        .ok_or_else(|| CodecError::InvalidCall("zoom.region must be [x0, y0, x1, y1]".into()))?;
    let mut coords = [0f64; 4];
    for (index, item) in array.iter().enumerate() {
        let number = item
            .as_f64()
            .filter(|number| number.is_finite())
            .ok_or_else(|| CodecError::InvalidCall("zoom.region values must be finite numbers".into()))?;
        if number < 0.0 || number.fract() != 0.0 {
            return Err(CodecError::InvalidCall(
                "zoom.region values must be non-negative integers".into(),
            ));
        }
        coords[index] = number;
    }
    let [x0, y0, x1, y1] = coords;
    if x1 <= x0 || y1 <= y0 {
        return Err(CodecError::InvalidCall(
            "zoom.region must satisfy x0 < x1 and y0 < y1".into(),
        ));
    }
    let content = mapper.content_rect;
    let left = f64::from(content.x);
    let top = f64::from(content.y);
    let right = left + f64::from(content.width);
    let bottom = top + f64::from(content.height);
    if x0 < left || y0 < top || x1 > right || y1 > bottom {
        return Err(CodecError::InvalidCall(format!(
            "zoom.region [{x0}, {y0}, {x1}, {y1}] lies outside the delivered image content rect"
        )));
    }
    let roi = mapper.roi;
    let map_x = |cx: f64| f64::from(roi.x) + (cx - left) * f64::from(roi.width) / f64::from(content.width);
    let map_y = |cy: f64| f64::from(roi.y) + (cy - top) * f64::from(roi.height) / f64::from(content.height);
    let min_x = i64::from(roi.x);
    let min_y = i64::from(roi.y);
    let max_x = min_x + i64::from(roi.width);
    let max_y = min_y + i64::from(roi.height);
    let sx0 = (map_x(x0).round() as i64).clamp(min_x, max_x - 1);
    let sx1 = (map_x(x1).round() as i64).clamp(sx0 + 1, max_x);
    let sy0 = (map_y(y0).round() as i64).clamp(min_y, max_y - 1);
    let sy1 = (map_y(y1).round() as i64).clamp(sy0 + 1, max_y);
    Ok(Rect {
        x: sx0 as i32,
        y: sy0 as i32,
        width: (sx1 - sx0) as u32,
        height: (sy1 - sy0) as u32,
    })
}

/// Decode one `computer` tool_use input from Claude.
pub fn decode_call(tool_name: &str, args: &Value, view: &ObservationMeta) -> Result<DecodedIntent, CodecError> {
    if !is_computer_tool(tool_name) {
        return Err(CodecError::InvalidCall(format!(
            "unsupported tool '{tool_name}' for dialect anthropic_computer"
        )));
    }
    let mapper = mapper_for(view)?;
    let object = args
        .as_object()
        .ok_or_else(|| CodecError::InvalidCall("computer tool input must be a JSON object".into()))?;
    let action = required_string(object, "action", "anthropic computer")?;
    let context = format!("action '{action}'");
    match action.as_str() {
        "left_click" | "right_click" | "middle_click" | "double_click" | "triple_click" => {
            if optional_text(object, "text", &context)?.is_some() {
                return Err(CodecError::InvalidCall(format!(
                    "text is not accepted for {context}"
                )));
            }
            let target = optional_target(object, &mapper, &context, view)?.ok_or_else(|| {
                CodecError::InvalidCall(format!(
                    "coordinate is required for {context} when pointer state is unavailable"
                ))
            })?;
            let (button, count) = match action.as_str() {
                "right_click" => (MouseButton::Right, 1),
                "middle_click" => (MouseButton::Middle, 1),
                "double_click" => (MouseButton::Left, 2),
                "triple_click" => (MouseButton::Left, 3),
                _ => (MouseButton::Left, 1),
            };
            let held = held_modifiers(object, &context)?;
            let click = CoreAction::Click {
                target,
                button,
                count,
            };
            let steps = if held.is_empty() {
                vec![click]
            } else {
                with_held_keys(held, click)
            };
            Ok(DecodedIntent::Desktop(steps))
        }
        "mouse_move" => {
            if optional_text(object, "text", &context)?.is_some() {
                return Err(CodecError::InvalidCall(format!(
                    "text is not accepted for {context}"
                )));
            }
            let target = required_target(object, "coordinate", &mapper, &context)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Move { target }]))
        }
        "left_click_drag" => {
            let from = required_target(object, "start_coordinate", &mapper, &context)?;
            let to = required_target(object, "coordinate", &mapper, &context)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Drag { from, to }]))
        }
        "left_mouse_down" => {
            let target = optional_target(object, &mapper, &context, view)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::MouseDown {
                target,
                button: MouseButton::Left,
            }]))
        }
        "left_mouse_up" => {
            let target = optional_target(object, &mapper, &context, view)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::MouseUp {
                target,
                button: MouseButton::Left,
            }]))
        }
        "type" => {
            let text = required_string(object, "text", &context)?;
            if text.is_empty() {
                return Err(CodecError::InvalidCall(
                    "text is required and must be non-empty for action 'type'".into(),
                ));
            }
            Ok(DecodedIntent::Desktop(vec![CoreAction::Text(text)]))
        }
        "key" => {
            let text = required_string(object, "text", &context)?;
            let chord = keys::parse_chord_str(&text).map_err(|error| {
                CodecError::InvalidCall(format!("invalid key chord '{text}': {error}"))
            })?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Key { chord }]))
        }
        "hold_key" => {
            let text = required_string(object, "text", &context)?;
            let key = keys::normalize_key(&text)
                .map_err(|error| CodecError::InvalidCall(format!("invalid hold_key key: {error}")))?;
            let ms = duration_ms(object, &context)?;
            Ok(DecodedIntent::Desktop(vec![
                CoreAction::KeyDown { key: key.clone() },
                CoreAction::WaitMs(ms),
                CoreAction::KeyUp { key },
            ]))
        }
        "scroll" => {
            let direction = required_string(object, "scroll_direction", &context)?.to_ascii_lowercase();
            let amount = required_number(object, "scroll_amount", &context)?;
            if amount < 0.0 || amount.fract() != 0.0 || amount > 20.0 || amount == 0.0 {
                return Err(CodecError::InvalidCall(
                    "scroll_amount must be an integer between 1 and 20".into(),
                ));
            }
            let ticks = amount as i32;
            let delta = match direction.as_str() {
                "up" => ticks,
                "down" => -ticks,
                "left" | "right" => {
                    return Err(CodecError::Unsupported(
                        "horizontal scrolling has no CoreAction::Scroll equivalent".into(),
                    ));
                }
                other => {
                    return Err(CodecError::InvalidCall(format!(
                        "unsupported scroll_direction '{other}'"
                    )));
                }
            };
            let target = optional_target(object, &mapper, &context, view)?.unwrap_or_else(|| {
                Target::Point(
                    mapper
                        .norm1000_to_source_norm(500.0, 500.0)
                        .unwrap_or(cua_contract::NormPoint { x: 0.5, y: 0.5 }),
                )
            });
            Ok(DecodedIntent::Desktop(vec![CoreAction::Scroll { target, delta }]))
        }
        "wait" => {
            let ms = duration_ms(object, &context)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::WaitMs(ms)]))
        }
        "screenshot" => Ok(DecodedIntent::Observe { roi: None }),
        "zoom" => {
            let region = object
                .get("region")
                .ok_or_else(|| CodecError::InvalidCall("zoom requires 'region'".into()))?;
            let roi = zoom_rect(region, &mapper)?;
            Ok(DecodedIntent::Observe { roi: Some(roi) })
        }
        other => Err(CodecError::Unsupported(format!(
            "unsupported Anthropic computer action '{other}'"
        ))),
    }
}

fn optional_text(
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
