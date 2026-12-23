//! Gemini Computer Use dialect (`computerUse`, `ENVIRONMENT_BROWSER`).
//!
//! Donor reference: `upstream trycua/cua (libs/python/agent/cua_agent/loops/gemini.py:348-353,574-659,805-827)`.
//! Coordinates are normalized to `[0, 1000]` relative to the delivered view and
//! always pass through [`CoordMapper::norm1000_to_source_norm`]; missing
//! coordinates are hard errors and never default to `(0, 0)` or the center.
//! `navigate` is routed to the Ego browser runtime as a `BrowserRequest::Run`
//! script because the browser environment is driven by `ego_run`.

use cua_contract::{CoreAction, CoordMapper, MouseButton, ObservationMeta, NormPoint, Target};
use serde_json::{Value, json};
use url::Url;

use super::{
    CodecError, DecodedIntent, DialectToolSpec, keys, mapper_for, optional_number, optional_string,
    required_number, required_string,
};
use crate::browser_tools::EGO_RUN_TOOL;

const WEB_AGENT_PREFIX: &str = "web_agent_api:";

/// Declare the native `computerUse` tool for the browser environment.
pub fn declare(_view: &ObservationMeta) -> DialectToolSpec {
    DialectToolSpec {
        tools: Vec::new(),
        native_tools: vec![json!({
            "computerUse": {
                "environment": "ENVIRONMENT_BROWSER",
                "excludedPredefinedFunctions": ["open_web_browser", "search", "go_forward", "go_back"]
            }
        })],
        extra_headers: Vec::new(),
        system_addendum: Some(
            "Coordinates for computerUse actions are integers normalized to a 1000x1000 grid relative to the delivered screen (0,0 top-left, 1000,1000 bottom-right). Always supply explicit x and y for pointer actions; browser navigation uses the navigate function, which is routed through ego_run."
                .into(),
        ),
    }
}

fn normalized_point(
    object: &serde_json::Map<String, Value>,
    mapper: &CoordMapper,
    context: &str,
    action: &str,
) -> Result<NormPoint, CodecError> {
    let x = required_number(object, "x", context)?;
    if !(0.0..=1000.0).contains(&x) {
        return Err(CodecError::InvalidCall(format!(
            "x coordinate {x} for {action} is outside the normalized [0, 1000] grid"
        )));
    }
    let y = required_number(object, "y", context)?;
    if !(0.0..=1000.0).contains(&y) {
        return Err(CodecError::InvalidCall(format!(
            "y coordinate {y} for {action} is outside the normalized [0, 1000] grid"
        )));
    }
    mapper
        .norm1000_to_source_norm(x, y)
        .map_err(|error| CodecError::InvalidCall(format!("{context}: {error}")))
}

fn keyboard_chord(spec: &str) -> Result<Vec<String>, CodecError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(CodecError::InvalidCall(
            "key_combination requires a non-empty keys string".into(),
        ));
    }
    if trimmed.contains('+') {
        return keys::parse_chord_str(trimmed)
            .map_err(|error| CodecError::InvalidCall(format!("invalid key_combination '{spec}': {error}")));
    }
    let tokens = trimmed
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    keys::normalize_chord(&tokens)
        .map_err(|error| CodecError::InvalidCall(format!("invalid key_combination '{spec}': {error}")))
}

fn scroll_ticks(magnitude: f64, context: &str) -> Result<i32, CodecError> {
    if !magnitude.is_finite() || magnitude <= 0.0 {
        return Err(CodecError::InvalidCall(format!(
            "magnitude for {context} must be a positive finite number"
        )));
    }
    Ok(((magnitude.abs() / 100.0).round() as i64).clamp(1, 20) as i32)
}

fn direction_delta(direction: &str, ticks: i32, context: &str) -> Result<i32, CodecError> {
    match direction.trim().to_ascii_lowercase().as_str() {
        // `CoreAction::Scroll.delta` is positive for scrolling up (wheel away from user).
        "up" => Ok(ticks),
        "down" => Ok(-ticks),
        "left" | "right" => Err(CodecError::Unsupported(format!(
            "horizontal scroll direction '{direction}' for {context} has no CoreAction::Scroll equivalent"
        ))),
        other => Err(CodecError::InvalidCall(format!(
            "unsupported scroll direction '{other}' for {context}"
        ))),
    }
}

/// Build the Ego ESM script used by Gemini `navigate` for one isolated goal space.
pub fn ego_navigate_script(url: &str, goal_space_name: &str) -> String {
    let quoted_url = serde_json::to_string(url).unwrap_or_else(|_| "\"about:blank\"".into());
    let quoted_name = serde_json::to_string(goal_space_name).unwrap_or_else(|_| "\"rustcua-goal\"".into());
    format!(
        r#"const goalSpaceName = {quoted_name};
const url = {quoted_url};
const spaces = await listTaskSpaces();
const entry = Array.isArray(spaces) ? spaces.find((space) => space && space.name === goalSpaceName) : undefined;
const task = !entry
  ? await taskSpace(goalSpaceName)
  : entry.ownership === "user"
    ? await claimTaskSpace(entry.id)
    : entry.ownership === "agentDelegatedToUser"
      ? await takeOverTaskSpace(entry.id)
      : await taskSpace(entry.id);
const page = (await task.pages())[0] ?? (await task.adopt((await task.tabs())[0].page));
await page.goto(url);
console.log(JSON.stringify({{ ok: true, url }}));"#
    )
}

/// Build the Ego ESM script that finishes only the temporary goal space created
/// for this turn, leaving every other task space untouched.
pub fn cleanup_goal_space_script(goal_space_name: &str) -> String {
    let quoted_name = serde_json::to_string(goal_space_name).unwrap_or_else(|_| "\"rustcua-goal\"".into());
    format!(
        r#"const goalSpaceName = {quoted_name};
const spaces = await listTaskSpaces();
const entry = Array.isArray(spaces) ? spaces.find((space) => space && space.name === goalSpaceName) : undefined;
if (entry) {{
  const task = entry.ownership === "user"
    ? await claimTaskSpace(entry.id)
    : entry.ownership === "agentDelegatedToUser"
      ? await takeOverTaskSpace(entry.id)
      : await taskSpace(entry.id);
  await task.finish({{ keep: [] }});
}}
console.log(JSON.stringify({{ ok: true, cleaned: Boolean(entry) }}));"#
    )
}

fn confirmation_from_safety_decision(
    object: &serde_json::Map<String, Value>,
) -> Option<DecodedIntent> {
    let decision = object.get("safety_decision")?;
    if decision.is_null() {
        return None;
    }
    let decision_kind = decision
        .get("decision")
        .and_then(Value::as_str)
        .or_else(|| decision.as_str());
    if matches!(decision_kind, Some("regular" | "allow" | "allowed")) {
        return None;
    }
    let explanation = decision
        .get("explanation")
        .or_else(|| decision.get("message"))
        .or_else(|| decision.get("reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let label = decision_kind.unwrap_or("unspecified");
    let reason = match explanation {
        Some(explanation) => format!("Gemini safety decision '{label}': {explanation}"),
        None => format!("Gemini safety decision '{label}' requires confirmation before execution"),
    };
    Some(DecodedIntent::RequiresConfirmation {
        reason,
        checks: vec![decision.clone()],
    })
}

fn validate_navigate_url(raw: &str) -> Result<String, CodecError> {
    let parsed = Url::parse(raw.trim())
        .map_err(|error| CodecError::InvalidCall(format!("navigate url '{raw}' is invalid: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CodecError::InvalidCall(format!(
            "navigate url must use http or https, got '{}'",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none() {
        return Err(CodecError::InvalidCall(
            "navigate url must include a host".into(),
        ));
    }
    Ok(parsed.to_string())
}

/// Decode one Gemini `computerUse` function call.
pub fn decode_call(
    tool_name: &str,
    args: &Value,
    view: &ObservationMeta,
    goal_space_name: &str,
) -> Result<DecodedIntent, CodecError> {
    let action_name = tool_name.strip_prefix(WEB_AGENT_PREFIX).unwrap_or(tool_name);
    let object = args
        .as_object()
        .ok_or_else(|| CodecError::InvalidCall("computerUse arguments must be a JSON object".into()))?;
    if let Some(confirmation) = confirmation_from_safety_decision(object) {
        return Ok(confirmation);
    }
    let mapper = mapper_for(view)?;
    let context = format!("gemini action '{action_name}'");
    match action_name {
        "click_at" => {
            let point = normalized_point(object, &mapper, &context, action_name)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Click {
                target: Target::Point(point),
                button: MouseButton::Left,
                count: 1,
            }]))
        }
        "hover_at" => {
            let point = normalized_point(object, &mapper, &context, action_name)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Move {
                target: Target::Point(point),
            }]))
        }
        "type_text_at" => {
            let point = normalized_point(object, &mapper, &context, action_name)?;
            let text = required_string(object, "text", &context)?;
            let press_enter = match object.get("press_enter") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(flag)) => *flag,
                Some(_) => {
                    return Err(CodecError::InvalidCall(
                        "field 'press_enter' for type_text_at must be a boolean".into(),
                    ));
                }
            };
            let mut steps = vec![CoreAction::Click {
                target: Target::Point(point),
                button: MouseButton::Left,
                count: 1,
            }];
            if !text.is_empty() {
                steps.push(CoreAction::Text(text));
            }
            if press_enter {
                steps.push(CoreAction::Key {
                    chord: vec!["enter".into()],
                });
            }
            Ok(DecodedIntent::Desktop(steps))
        }
        "key_combination" => {
            let spec = required_string(object, "keys", &context)?;
            let chord = keyboard_chord(&spec)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Key { chord }]))
        }
        "scroll_at" => {
            let point = normalized_point(object, &mapper, &context, action_name)?;
            let direction = required_string(object, "direction", &context)?;
            let magnitude = optional_number(object, "magnitude", &context)?.unwrap_or(800.0);
            let ticks = scroll_ticks(magnitude, &context)?;
            let delta = direction_delta(&direction, ticks, &context)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Scroll {
                target: Target::Point(point),
                delta,
            }]))
        }
        "scroll_document" => {
            let direction = required_string(object, "direction", &context)?;
            let ticks = scroll_ticks(800.0, &context)?;
            let delta = direction_delta(&direction, ticks, &context)?;
            let target = mapper
                .norm1000_to_source_norm(500.0, 500.0)
                .map_err(|error| CodecError::InvalidCall(format!("{context}: {error}")))?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Scroll {
                target: Target::Point(target),
                delta,
            }]))
        }
        "drag_and_drop" => {
            let from = normalized_point(object, &mapper, &context, action_name)?;
            let start = NormPoint { x: from.x, y: from.y };
            let destination_x = required_number(object, "destination_x", &context)?;
            let destination_y = required_number(object, "destination_y", &context)?;
            let destination = mapper
                .norm1000_to_source_norm(destination_x, destination_y)
                .map_err(|error| CodecError::InvalidCall(format!("{context} destination: {error}")))?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Drag {
                from: Target::Point(start),
                to: Target::Point(destination),
            }]))
        }
        "wait_5_seconds" => Ok(DecodedIntent::Desktop(vec![CoreAction::WaitMs(5000)])),
        "screenshot" => Ok(DecodedIntent::Observe { roi: None }),
        "navigate" => {
            let raw = required_string(object, "url", &context)?;
            let url = validate_navigate_url(&raw)?;
            let _ = optional_string(object, "intent", &context)?;
            Ok(DecodedIntent::Browser(cua_contract::BrowserRequest::Run {
                script: ego_navigate_script(&url, goal_space_name),
                timeout_ms: None,
            }))
        }
        other => Err(CodecError::Unsupported(format!(
            "unsupported Gemini computer action '{other}' (ego tool '{EGO_RUN_TOOL}' drives browser scripts)"
        ))),
    }
}
