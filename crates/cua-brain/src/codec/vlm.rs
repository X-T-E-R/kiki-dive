//! VLM tool dialects: Qwen-VL computer use and UI-TARS 2.
//!
//! Donor references: `upstream trycua/cua (libs/python/agent/cua_agent/loops/generic_vlm.py:30-100,120-260)`
//! (Qwen `computer` tool schema, 0..1000 normalized grid and `<tool_call>`
//! text tags) and `upstream trycua/cua (libs/python/agent/cua_agent/loops/uitars2.py:40-330,373-520,650-800)`
//! (UI-TARS `<seed:tool_call>` XML blocks, `<point>x y</point>` coordinates and
//! action semantics). Every coordinate is required and validated inside
//! `[0, 1000]`; there is no `1024x768` fallback and no clamping of out-of-range
//! points. `Finished` stops any remaining decoded actions in the same reply.

use cua_contract::{CoreAction, CoordMapper, MouseButton, NormPoint, ObservationMeta, Target};
use serde_json::{Value, json};

use super::{
    CodecError, DecodedCall, DecodedIntent, DialectToolSpec, keys, mapper_for, mouse_button,
    optional_number, required_string,
};
use crate::browser_tools::{self, EGO_RUN_TOOL, EGO_STATUS_TOOL};

const QWEN_TOOL_DESCRIPTION: &str = "Use a mouse and keyboard to interact with a computer, and take screenshots.\n* This is an interface to a desktop GUI. You do not have access to a terminal or applications menu. You must click on desktop icons to start applications.\n* Some applications may take time to start or process actions, so you may need to wait and take successive screenshots to see the results of your actions.\n* The screen is a 1000x1000 normalized grid: (0,0) is top-left and (1000,1000) is bottom-right.\n* Whenever you intend to move the cursor to click on an element like an icon, consult the screenshot to determine the coordinates of the element before moving the cursor.\n* Make sure to click buttons, links, icons with the cursor tip in the center of the element.";

/// Declare the Qwen-VL `computer` function tool.
pub fn declare_qwen() -> DialectToolSpec {
    DialectToolSpec {
        tools: vec![json!({
            "name": "computer",
            "description": QWEN_TOOL_DESCRIPTION,
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "description": "The action to perform.",
                        "type": "string",
                        "enum": [
                            "key", "type", "mouse_move", "left_click", "left_click_drag",
                            "right_click", "middle_click", "double_click", "triple_click",
                            "scroll", "hscroll", "screenshot", "wait"
                        ]
                    },
                    "keys": {
                        "description": "Required only by action=key.",
                        "type": "array",
                        "items": {"type": "string"}
                    },
                    "text": {
                        "description": "Required only by action=type; optional held modifier for click actions.",
                        "type": "string"
                    },
                    "coordinate": {
                        "description": "(x, y) in the 1000x1000 normalized grid from top-left.",
                        "type": "array",
                        "items": {"type": "number"},
                        "minItems": 2,
                        "maxItems": 2
                    },
                    "start_coordinate": {
                        "description": "Drag start (x, y) in the 1000x1000 normalized grid.",
                        "type": "array",
                        "items": {"type": "number"},
                        "minItems": 2,
                        "maxItems": 2
                    },
                    "pixels": {
                        "description": "Scroll amount. Positive=up, negative=down. For scroll/hscroll.",
                        "type": "number"
                    },
                    "time": {
                        "description": "Seconds to wait (action=wait).",
                        "type": "number"
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        })],
        native_tools: Vec::new(),
        extra_headers: Vec::new(),
        system_addendum: Some(
            "Call the computer tool for every UI action. Coordinates use a 1000x1000 normalized grid (0,0 top-left, 1000,1000 bottom-right) relative to the delivered screenshot. Scroll pixels are positive up and negative down. Always supply coordinates explicitly for pointer actions."
                .into(),
        ),
    }
}

const UITARS_SYSTEM_ADDENDUM: &str = r#"You operate a computer with UI-TARS function calls only.
To call a function, emit exactly:
<seed:tool_call><function=FUNCTION_NAME><parameter=PARAMETER_NAME>VALUE</parameter></function></seed:tool_call>
Coordinates are normalized to a 1000x1000 grid relative to the delivered screenshot and written as <point>x y</point> (0,0 top-left, 1000,1000 bottom-right). Wrap internal reasoning in <gui_think>...</gui_think>.
Available functions:
- click(point): left single click at <point>x y</point>.
- left_double(point): left double click.
- right_single(point): right single click.
- move_to(point): move the mouse cursor.
- drag(start_point, end_point): left-button drag between two points.
- hotkey(key): press a key chord, keys separated by spaces (for example "ctrl c").
- press(key): press one key.
- release(key): release one key.
- type(content): type text; end with \n to submit.
- scroll(direction, point): direction is up, down, left, or right; point is optional.
- wait(time): wait a number of seconds.
- take_screenshot(): request a fresh screenshot.
- open_computer(): open the computer view.
- mouse_down(button, point) / mouse_up(button, point): press or release a mouse button; button defaults to left.
- finished(content): finish the task with the final answer.
- call_user(content): ask the user for input."#;

/// Declare the UI-TARS text-tag dialect (no provider function tools).
pub fn declare_uitars() -> DialectToolSpec {
    DialectToolSpec {
        tools: Vec::new(),
        native_tools: Vec::new(),
        extra_headers: Vec::new(),
        system_addendum: Some(UITARS_SYSTEM_ADDENDUM.into()),
    }
}

// ---------------------------------------------------------------------------
// Qwen-VL
// ---------------------------------------------------------------------------

fn qwen_point(
    object: &serde_json::Map<String, Value>,
    field: &str,
    mapper: &CoordMapper,
    context: &str,
) -> Result<Option<NormPoint>, CodecError> {
    let value = match object.get(field) {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let array = value
        .as_array()
        .filter(|array| array.len() == 2)
        .ok_or_else(|| CodecError::InvalidCall(format!("'{field}' for {context} must be [x, y]")))?;
    let mut coords = [0f64; 2];
    for (axis, item) in array.iter().enumerate() {
        let number = item
            .as_f64()
            .filter(|number| number.is_finite())
            .ok_or_else(|| CodecError::InvalidCall(format!("'{field}' coordinates for {context} must be finite numbers")))?;
        if !(0.0..=1000.0).contains(&number) {
            return Err(CodecError::InvalidCall(format!(
                "'{field}' coordinate {number} for {context} is outside the normalized [0, 1000] grid"
            )));
        }
        coords[axis] = number;
    }
    let point = mapper
        .norm1000_to_source_norm(coords[0], coords[1])
        .map_err(|error| CodecError::InvalidCall(format!("{context}: {error}")))?;
    Ok(Some(point))
}

fn required_qwen_point(
    object: &serde_json::Map<String, Value>,
    field: &str,
    mapper: &CoordMapper,
    context: &str,
) -> Result<NormPoint, CodecError> {
    qwen_point(object, field, mapper, context)?.ok_or_else(|| {
        CodecError::InvalidCall(format!("missing required coordinate '{field}' for {context}"))
    })
}

fn modifier_tokens(spec: &str, context: &str) -> Result<Vec<String>, CodecError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.contains('+') {
        return keys::parse_chord_str(trimmed)
            .map_err(|error| CodecError::InvalidCall(format!("invalid modifier '{spec}' for {context}: {error}")));
    }
    let tokens = trimmed.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
    keys::normalize_chord(&tokens)
        .map_err(|error| CodecError::InvalidCall(format!("invalid modifier '{spec}' for {context}: {error}")))
}

fn wrap_with_modifiers(held: Vec<String>, action: CoreAction) -> Vec<CoreAction> {
    if held.is_empty() {
        return vec![action];
    }
    let mut steps = Vec::with_capacity(held.len() * 2 + 1);
    for key in &held {
        steps.push(CoreAction::KeyDown { key: key.clone() });
    }
    steps.push(action);
    for key in held.into_iter().rev() {
        steps.push(CoreAction::KeyUp { key });
    }
    steps
}

fn qwen_click_count(action: &str) -> Option<u8> {
    Some(match action {
        "left_click" | "right_click" | "middle_click" => 1,
        "double_click" => 2,
        "triple_click" => 3,
        _ => return None,
    })
}

fn qwen_click_button(action: &str) -> MouseButton {
    match action {
        "right_click" => MouseButton::Right,
        "middle_click" => MouseButton::Middle,
        _ => MouseButton::Left,
    }
}

fn qwen_scroll_ticks(pixels: f64, context: &str) -> Result<i32, CodecError> {
    if !pixels.is_finite() || pixels == 0.0 {
        return Err(CodecError::InvalidCall(format!(
            "'pixels' for {context} must be a nonzero finite number"
        )));
    }
    let magnitude = pixels.abs();
    let raw = if magnitude >= 100.0 {
        (magnitude / 100.0).round()
    } else {
        magnitude.round()
    };
    Ok((raw as i64).clamp(1, 20) as i32)
}

/// Decode one Qwen-VL `computer` structured tool call.
pub fn decode_qwen_call(
    tool_name: &str,
    args: &Value,
    view: &ObservationMeta,
) -> Result<DecodedIntent, CodecError> {
    if !matches!(tool_name, "computer" | "computer_use") {
        return Err(CodecError::InvalidCall(format!(
            "unsupported tool '{tool_name}' for dialect qwen_vl"
        )));
    }
    let mapper = mapper_for(view)?;
    let object = args
        .as_object()
        .ok_or_else(|| CodecError::InvalidCall("computer tool arguments must be a JSON object".into()))?;
    let action = required_string(object, "action", "qwen computer")?.trim().to_ascii_lowercase();
    let context = format!("qwen action '{action}'");
    if let Some(count) = qwen_click_count(&action) {
        let point = required_qwen_point(object, "coordinate", &mapper, &context)?;
        let held = match object.get("text") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(text)) => modifier_tokens(text, &context)?,
            Some(_) => {
                return Err(CodecError::InvalidCall(format!(
                    "field 'text' for {context} must be a string of modifier keys"
                )));
            }
        };
        let click = CoreAction::Click {
            target: Target::Point(point),
            button: qwen_click_button(&action),
            count,
        };
        return Ok(DecodedIntent::Desktop(wrap_with_modifiers(held, click)));
    }
    match action.as_str() {
        "mouse_move" => {
            let point = required_qwen_point(object, "coordinate", &mapper, &context)?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Move {
                target: Target::Point(point),
            }]))
        }
        "left_click_drag" => {
            let start = required_qwen_point(object, "start_coordinate", &mapper, &context)?;
            let end = match qwen_point(object, "coordinate", &mapper, &context)? {
                Some(point) => point,
                None => required_qwen_point(object, "end_coordinate", &mapper, &context)?,
            };
            Ok(DecodedIntent::Desktop(vec![CoreAction::Drag {
                from: Target::Point(start),
                to: Target::Point(end),
            }]))
        }
        "key" => {
            let keys_value = object
                .get("keys")
                .and_then(Value::as_array)
                .ok_or_else(|| CodecError::InvalidCall("action 'key' requires a 'keys' array".into()))?;
            if keys_value.is_empty() {
                return Err(CodecError::InvalidCall("action 'key' requires non-empty 'keys'".into()));
            }
            let mut raw = Vec::with_capacity(keys_value.len());
            for item in keys_value {
                let key = item
                    .as_str()
                    .ok_or_else(|| CodecError::InvalidCall("'keys' entries must be strings".into()))?;
                raw.push(key.to_owned());
            }
            let chord = keys::normalize_chord(&raw)
                .map_err(|error| CodecError::InvalidCall(format!("invalid key chord: {error}")))?;
            Ok(DecodedIntent::Desktop(vec![CoreAction::Key { chord }]))
        }
        "type" => {
            let text = required_string(object, "text", &context)?;
            if text.is_empty() {
                return Err(CodecError::InvalidCall(
                    "action 'type' requires non-empty 'text'".into(),
                ));
            }
            Ok(DecodedIntent::Desktop(vec![CoreAction::Text(text)]))
        }
        "scroll" | "hscroll" => {
            if action == "hscroll" {
                return Err(CodecError::Unsupported(
                    "hscroll has no CoreAction::Scroll equivalent".into(),
                ));
            }
            let pixels = object
                .get("pixels")
                .ok_or_else(|| CodecError::InvalidCall("scroll requires 'pixels'".into()))?
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| CodecError::InvalidCall("'pixels' must be a finite number".into()))?;
            let ticks = qwen_scroll_ticks(pixels, &context)?;
            let delta = if pixels > 0.0 { ticks } else { -ticks };
            let target = match qwen_point(object, "coordinate", &mapper, &context)? {
                Some(point) => point,
                None => match view.pointer.as_ref().map(|pointer| pointer.point) {
                    Some(point) => point,
                    None => mapper
                        .norm1000_to_source_norm(500.0, 500.0)
                        .map_err(|error| CodecError::InvalidCall(format!("{context}: {error}")))?,
                },
            };
            Ok(DecodedIntent::Desktop(vec![CoreAction::Scroll {
                target: Target::Point(target),
                delta,
            }]))
        }
        "screenshot" => Ok(DecodedIntent::Observe { roi: None }),
        "wait" => {
            let seconds = optional_number(object, "time", &context)?.unwrap_or(1.0);
            if !(0.0..=300.0).contains(&seconds) {
                return Err(CodecError::InvalidCall(
                    "wait 'time' must be between 0 and 300 seconds".into(),
                ));
            }
            Ok(DecodedIntent::Desktop(vec![CoreAction::WaitMs(
                (seconds * 1000.0).round() as u64,
            )]))
        }
        "terminate" => {
            let text = super::optional_string(object, "text", &context)?;
            let status = super::optional_string(object, "status", &context)?;
            let summary = text
                .filter(|value| !value.trim().is_empty())
                .or(status)
                .unwrap_or_else(|| "Task terminated.".into());
            Ok(DecodedIntent::Finished(summary))
        }
        "answer" => {
            let text = super::optional_string(object, "text", &context)?;
            let summary = text
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "Task completed.".into());
            Ok(DecodedIntent::Finished(summary))
        }
        other => Err(CodecError::InvalidCall(format!(
            "unsupported qwen computer action '{other}'"
        ))),
    }
}

const QWEN_OPEN: &str = "<\u{200B}tool_call>";
const QWEN_CLOSE: &str = "</\u{200B}tool_call>";
const QWEN_OPEN_PLAIN: &str = "<tool_call>";
const QWEN_CLOSE_PLAIN: &str = "</tool_call>";

fn find_earliest(text: &str, patterns: [&str; 2], from: usize) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for (index, pattern) in patterns.iter().enumerate() {
        if let Some(relative) = text[from..].find(pattern) {
            let position = from + relative;
            match best {
                Some((current, _)) if current <= position => {}
                _ => best = Some((position, index)),
            }
        }
    }
    best
}

/// Decode Qwen `<tool_call>{...}</tool_call>` text tags (both plain and
/// zero-width forms) into structured calls. Malformed JSON is an error, never
/// silently skipped.
pub fn decode_qwen_text(text: &str, view: &ObservationMeta) -> Result<Vec<DecodedCall>, CodecError> {
    let mut calls = Vec::new();
    let mut cursor = 0usize;
    let mut index = 0usize;
    while let Some((open, variant)) = find_earliest(text, [QWEN_OPEN, QWEN_OPEN_PLAIN], cursor) {
        let open_len = if variant == 0 { QWEN_OPEN.len() } else { QWEN_OPEN_PLAIN.len() };
        let inner_start = open + open_len;
        let (close_start, close_len) = if variant == 0 {
            match find_earliest(text, [QWEN_CLOSE, QWEN_CLOSE_PLAIN], inner_start) {
                Some((pos, v)) => (pos, if v == 0 { QWEN_CLOSE.len() } else { QWEN_CLOSE_PLAIN.len() }),
                None => {
                    return Err(CodecError::InvalidCall(
                        "unterminated <tool_call> block in Qwen reply".into(),
                    ));
                }
            }
        } else {
            match find_earliest(text, [QWEN_CLOSE_PLAIN, QWEN_CLOSE], inner_start) {
                Some((pos, v)) => (pos, if v == 0 { QWEN_CLOSE_PLAIN.len() } else { QWEN_CLOSE.len() }),
                None => {
                    return Err(CodecError::InvalidCall(
                        "unterminated <tool_call> block in Qwen reply".into(),
                    ));
                }
            }
        };
        let inner = text[inner_start..close_start].trim();
        cursor = close_start + close_len;
        let json_start = inner.find('{').ok_or_else(|| {
            CodecError::InvalidCall("Qwen tool_call block does not contain a JSON object".into())
        })?;
        let json_end = inner.rfind('}').ok_or_else(|| {
            CodecError::InvalidCall("Qwen tool_call block does not contain a closing brace".into())
        })?;
        if json_end < json_start {
            return Err(CodecError::InvalidCall(
                "Qwen tool_call block JSON braces are malformed".into(),
            ));
        }
        let value: Value = serde_json::from_str(&inner[json_start..=json_end])
            .map_err(|error| CodecError::InvalidCall(format!("Qwen tool_call JSON is invalid: {error}")))?;
        let object = value
            .as_object()
            .ok_or_else(|| CodecError::InvalidCall("Qwen tool_call JSON must be an object".into()))?;
        let (tool_name, args) = if let Some(name) = object.get("name").and_then(Value::as_str) {
            let raw_args = object
                .get("arguments")
                .or_else(|| object.get("parameters"))
                .or_else(|| object.get("args"))
                .ok_or_else(|| CodecError::InvalidCall(format!("Qwen call '{name}' has no arguments")))?;
            let parsed_args = match raw_args {
                Value::String(text) => serde_json::from_str::<Value>(text).map_err(|error| {
                    CodecError::InvalidCall(format!("Qwen call '{name}' arguments are not valid JSON: {error}"))
                })?,
                Value::Object(_) => raw_args.clone(),
                _ => {
                    return Err(CodecError::InvalidCall(format!(
                        "Qwen call '{name}' arguments must be a JSON object or string"
                    )));
                }
            };
            (name.to_owned(), parsed_args)
        } else if object.contains_key("action") && object.get("action").is_some_and(Value::is_string) {
            ("computer".to_owned(), value.clone())
        } else {
            return Err(CodecError::InvalidCall(
                "Qwen tool_call object must have a string 'name' or 'action'".into(),
            ));
        };
        let intent = if matches!(tool_name.as_str(), EGO_RUN_TOOL | EGO_STATUS_TOOL) {
            let request = browser_tools::parse_ego_tool_call(&tool_name, &args)
                .map_err(|error| CodecError::InvalidCall(error.to_string()))?;
            DecodedIntent::Browser(request)
        } else {
            decode_qwen_call(&tool_name, &args, view)?
        };
        let finished = matches!(intent, DecodedIntent::Finished(_));
        calls.push(DecodedCall {
            call_id: format!("qwen_text_{index}"),
            tool_name,
            intent,
        });
        index += 1;
        if finished {
            break;
        }
    }
    Ok(calls)
}

// ---------------------------------------------------------------------------
// UI-TARS 2
// ---------------------------------------------------------------------------

struct SeedFunction {
    name: String,
    params: Vec<(String, String)>,
}

impl SeedFunction {
    fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn parse_seed_functions(text: &str) -> Result<Vec<SeedFunction>, CodecError> {
    let mut functions = Vec::new();
    let mut cursor = 0usize;
    while let Some(relative) = text[cursor..].find("<seed:tool_call>") {
        let inner_start = cursor + relative + "<seed:tool_call>".len();
        let close = text[inner_start..].find("</seed:tool_call>").ok_or_else(|| {
            CodecError::InvalidCall("unterminated <seed:tool_call> block in UI-TARS reply".into())
        })?;
        let content = &text[inner_start..inner_start + close];
        cursor = inner_start + close + "</seed:tool_call>".len();
        let mut fcur = 0usize;
        let mut found = false;
        while let Some(frel) = content[fcur..].find("<function=") {
            found = true;
            let name_start = fcur + frel + "<function=".len();
            let gt = content[name_start..].find('>').ok_or_else(|| {
                CodecError::InvalidCall("malformed <function=...> tag in UI-TARS reply".into())
            })? + name_start;
            let name = content[name_start..gt].trim();
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(CodecError::InvalidCall(format!(
                    "invalid UI-TARS function name '{name}'"
                )));
            }
            let body_start = gt + 1;
            let fend = content[body_start..].find("</function>").ok_or_else(|| {
                CodecError::InvalidCall(format!("unterminated function '{name}' in UI-TARS reply"))
            })? + body_start;
            let body = &content[body_start..fend];
            let mut params = Vec::new();
            let mut pcur = 0usize;
            while let Some(prel) = body[pcur..].find("<parameter=") {
                let pname_start = pcur + prel + "<parameter=".len();
                let pgt = body[pname_start..].find('>').ok_or_else(|| {
                    CodecError::InvalidCall(format!("malformed parameter tag in '{name}'"))
                })? + pname_start;
                let pname = body[pname_start..pgt].trim();
                if pname.is_empty() || !pname.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(CodecError::InvalidCall(format!(
                        "invalid UI-TARS parameter name '{pname}' in '{name}'"
                    )));
                }
                let value_start = pgt + 1;
                let pend = body[value_start..].find("</parameter>").ok_or_else(|| {
                    CodecError::InvalidCall(format!(
                        "unterminated parameter '{pname}' in UI-TARS function '{name}'"
                    ))
                })? + value_start;
                params.push((pname.to_owned(), body[value_start..pend].trim().to_owned()));
                pcur = pend + "</parameter>".len();
            }
            functions.push(SeedFunction {
                name: name.to_owned(),
                params,
            });
            fcur = fend + "</function>".len();
        }
        if !found && !content.trim().is_empty() {
            return Err(CodecError::InvalidCall(
                "UI-TARS <seed:tool_call> block contains no <function=...> call".into(),
            ));
        }
    }
    Ok(functions)
}

fn uitars_point(raw: &str, mapper: &CoordMapper, context: &str) -> Result<NormPoint, CodecError> {
    let mut trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("<point>") {
        trimmed = rest;
    }
    if let Some(rest) = trimmed.strip_suffix("</point>") {
        trimmed = rest;
    }
    let trimmed = trimmed.trim();
    let parts = trimmed.split_whitespace().collect::<Vec<_>>();
    if parts.len() != 2 {
        return Err(CodecError::InvalidCall(format!(
            "UI-TARS point for {context} must contain exactly two coordinates, got '{raw}'"
        )));
    }
    let parse = |token: &str| -> Result<f64, CodecError> {
        token
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .ok_or_else(|| {
                CodecError::InvalidCall(format!(
                    "UI-TARS point for {context} has non-numeric coordinate '{token}'"
                ))
            })
    };
    let x = parse(parts[0])?;
    let y = parse(parts[1])?;
    if !(0.0..=1000.0).contains(&x) || !(0.0..=1000.0).contains(&y) {
        return Err(CodecError::InvalidCall(format!(
            "UI-TARS point ({x}, {y}) for {context} is outside the normalized [0, 1000] grid"
        )));
    }
    mapper
        .norm1000_to_source_norm(x, y)
        .map_err(|error| CodecError::InvalidCall(format!("{context}: {error}")))
}

fn required_param<'a>(
    function: &'a SeedFunction,
    name: &str,
    context: &str,
) -> Result<&'a str, CodecError> {
    function
        .param(name)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| CodecError::InvalidCall(format!("missing parameter '{name}' for {context}")))
}

fn required_uitars_point(
    function: &SeedFunction,
    name: &str,
    mapper: &CoordMapper,
    context: &str,
) -> Result<NormPoint, CodecError> {
    let raw = required_param(function, name, context)?;
    uitars_point(raw, mapper, context)
}

fn uitars_hotkey_chord(spec: &str, context: &str) -> Result<Vec<String>, CodecError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(CodecError::InvalidCall(format!(
            "missing hotkey keys for {context}"
        )));
    }
    if trimmed.contains('+') {
        return keys::parse_chord_str(trimmed)
            .map_err(|error| CodecError::InvalidCall(format!("invalid hotkey '{spec}': {error}")));
    }
    let tokens = trimmed.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
    keys::normalize_chord(&tokens)
        .map_err(|error| CodecError::InvalidCall(format!("invalid hotkey '{spec}': {error}")))
}

/// Decode UI-TARS `<seed:tool_call>` XML blocks into structured calls.
pub fn decode_uitars_text(text: &str, view: &ObservationMeta) -> Result<Vec<DecodedCall>, CodecError> {
    let functions = parse_seed_functions(text)?;
    let mapper = mapper_for(view)?;
    let mut calls = Vec::new();
    for function in functions {
        let name = function.name.as_str();
        let context = format!("UI-TARS action '{name}'");
        let intent = match name {
            "click" | "left_double" | "right_single" | "move_to" => {
                let point = required_uitars_point(&function, "point", &mapper, &context)?;
                let target = Target::Point(point);
                let action = match name {
                    "click" => CoreAction::Click {
                        target,
                        button: MouseButton::Left,
                        count: 1,
                    },
                    "left_double" => CoreAction::Click {
                        target,
                        button: MouseButton::Left,
                        count: 2,
                    },
                    "right_single" => CoreAction::Click {
                        target,
                        button: MouseButton::Right,
                        count: 1,
                    },
                    _ => CoreAction::Move { target },
                };
                DecodedIntent::Desktop(vec![action])
            }
            "drag" => {
                let start = required_uitars_point(&function, "start_point", &mapper, &context)?;
                let end = required_uitars_point(&function, "end_point", &mapper, &context)?;
                DecodedIntent::Desktop(vec![CoreAction::Drag {
                    from: Target::Point(start),
                    to: Target::Point(end),
                }])
            }
            "hotkey" => {
                let spec = required_param(&function, "key", &context)?;
                let chord = uitars_hotkey_chord(spec, &context)?;
                DecodedIntent::Desktop(vec![CoreAction::Key { chord }])
            }
            "press" => {
                let spec = required_param(&function, "key", &context)?;
                let key = keys::normalize_key(spec)
                    .map_err(|error| CodecError::InvalidCall(format!("invalid press key '{spec}': {error}")))?;
                DecodedIntent::Desktop(vec![CoreAction::Key { chord: vec![key] }])
            }
            "release" => {
                let spec = required_param(&function, "key", &context)?;
                let key = keys::normalize_key(spec)
                    .map_err(|error| CodecError::InvalidCall(format!("invalid release key '{spec}': {error}")))?;
                DecodedIntent::Desktop(vec![CoreAction::KeyUp { key }])
            }
            "type" => {
                let content = required_param(&function, "content", &context)?;
                if content.is_empty() {
                    return Err(CodecError::InvalidCall(
                        "type requires non-empty 'content'".into(),
                    ));
                }
                DecodedIntent::Desktop(vec![CoreAction::Text(content.to_owned())])
            }
            "scroll" => {
                let direction = required_param(&function, "direction", &context)?
                    .trim()
                    .to_ascii_lowercase();
                let delta = match direction.as_str() {
                    "up" => 5,
                    "down" => -5,
                    "left" | "right" => {
                        return Err(CodecError::Unsupported(format!(
                            "UI-TARS horizontal scroll direction '{direction}' has no CoreAction::Scroll equivalent"
                        )));
                    }
                    other => {
                        return Err(CodecError::InvalidCall(format!(
                            "unsupported UI-TARS scroll direction '{other}'"
                        )));
                    }
                };
                let target = match function.param("point").filter(|value| !value.trim().is_empty()) {
                    Some(raw) => uitars_point(raw, &mapper, &context)?,
                    None => match view.pointer.as_ref().map(|pointer| pointer.point) {
                        Some(point) => point,
                        None => mapper
                            .norm1000_to_source_norm(500.0, 500.0)
                            .map_err(|error| CodecError::InvalidCall(format!("{context}: {error}")))?,
                    },
                };
                DecodedIntent::Desktop(vec![CoreAction::Scroll {
                    target: Target::Point(target),
                    delta,
                }])
            }
            "wait" => {
                let seconds = match function.param("time").filter(|value| !value.trim().is_empty()) {
                    Some(raw) => raw
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|value| value.is_finite())
                        .ok_or_else(|| {
                            CodecError::InvalidCall(format!("invalid UI-TARS wait time '{raw}'"))
                        })?,
                    None => 1.0,
                };
                if !(0.0..=300.0).contains(&seconds) {
                    return Err(CodecError::InvalidCall(
                        "UI-TARS wait time must be between 0 and 300 seconds".into(),
                    ));
                }
                DecodedIntent::Desktop(vec![CoreAction::WaitMs((seconds * 1000.0).round() as u64)])
            }
            "mouse_down" | "mouse_up" => {
                let button = mouse_button(function.param("button"), &context)?;
                let target = match function.param("point").filter(|value| !value.trim().is_empty()) {
                    Some(raw) => Some(Target::Point(uitars_point(raw, &mapper, &context)?)),
                    None => None,
                };
                let action = if name == "mouse_down" {
                    CoreAction::MouseDown { target, button }
                } else {
                    CoreAction::MouseUp { target, button }
                };
                DecodedIntent::Desktop(vec![action])
            }
            "take_screenshot" | "open_computer" => DecodedIntent::Observe { roi: None },
            "finished" => {
                let content = function.param("content").map(str::trim).unwrap_or("");
                let summary = if content.is_empty() {
                    "Task completed.".to_owned()
                } else {
                    content.to_owned()
                };
                calls.push(DecodedCall {
                    call_id: format!("uitars_{}", calls.len()),
                    tool_name: "finished".into(),
                    intent: DecodedIntent::Finished(summary),
                });
                break;
            }
            "call_user" => {
                let content = function.param("content").map(str::trim).unwrap_or("");
                let summary = if content.is_empty() {
                    "The model requested user input.".to_owned()
                } else {
                    content.to_owned()
                };
                calls.push(DecodedCall {
                    call_id: format!("uitars_{}", calls.len()),
                    tool_name: "call_user".into(),
                    intent: DecodedIntent::Finished(summary),
                });
                break;
            }
            other => {
                return Err(CodecError::InvalidCall(format!(
                    "unsupported UI-TARS function '{other}'"
                )));
            }
        };
        calls.push(DecodedCall {
            call_id: format!("uitars_{}", calls.len()),
            tool_name: name.to_owned(),
            intent,
        });
    }
    Ok(calls)
}
