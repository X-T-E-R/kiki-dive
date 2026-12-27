//! Chinese wording for what a session did.

use serde_json::Value;

use super::{ClickPointOverlay, ToolCallStatus, TraceTokenUsage};

const INITIAL_OBS_MARKER: &str = "Initial desktop observation:";

pub(super) fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", trimmed[..cut].trim_end()),
        None => trimmed.to_owned(),
    }
}

/// Split a user turn body into `(clean_instruction, Option<initial_observation_json>)`.
pub(super) fn split_user_prompt_and_observation(content: &str) -> (String, Option<Value>) {
    if let Some(pos) = content.find(INITIAL_OBS_MARKER) {
        let user_text = content[..pos].trim().to_owned();
        let tail = content[pos + INITIAL_OBS_MARKER.len()..].trim();
        let parsed = serde_json::from_str::<Value>(tail).ok();
        return (user_text, parsed);
    }
    (content.trim().to_owned(), None)
}

pub(super) fn summarize_initial_observation(obs: &Value) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(win) = obs.get("active_window") {
        let title = win
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let app = win
            .get("app")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (title, app) {
            (Some(t), Some(a)) => parts.push(format!("{} ({})", truncate_chars(t, 48), a)),
            (Some(t), None) => parts.push(truncate_chars(t, 48)),
            (None, Some(a)) => parts.push(a.to_owned()),
            (None, None) => {}
        }
    }
    if let Some(geom) = obs.get("geometry") {
        if let (Some(w), Some(h)) = (
            geom.get("image_width").and_then(Value::as_u64),
            geom.get("image_height").and_then(Value::as_u64),
        ) {
            parts.push(format!("{w}×{h}"));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

pub(super) fn extract_reasoning_text(metadata: &Value) -> Option<String> {
    if let Some(text) = metadata
        .get("reasoning")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return Some(text.to_owned());
    }
    // Historical compatibility: zenpi persisted Chat reasoning inside
    // `metadata.annotations[].chat_reasoning.{text, details}`.
    let annotations = metadata.get("annotations").and_then(Value::as_array)?;
    let mut collected = Vec::new();
    for ann in annotations {
        if let Some(cr) = ann.get("chat_reasoning") {
            if let Some(text) = cr
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                collected.push(text.to_owned());
            }
            if let Some(details) = cr.get("details").and_then(Value::as_array) {
                for detail in details {
                    if let Some(text) = detail
                        .get("text")
                        .or_else(|| detail.get("summary"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        collected.push(text.to_owned());
                    }
                }
            }
        }
    }
    if collected.is_empty() {
        None
    } else {
        Some(collected.join("\n"))
    }
}

pub(super) fn extract_finish_reason(metadata: &Value) -> Option<String> {
    let annotations = metadata.get("annotations").and_then(Value::as_array)?;
    for ann in annotations {
        if let Some(reason) = ann.get("finish_reason").and_then(Value::as_str) {
            return Some(reason.to_owned());
        }
    }
    None
}

pub(super) fn parse_usage(metadata: &Value) -> Option<TraceTokenUsage> {
    let u = metadata.get("usage")?.as_object()?;
    let input_tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cached_tokens = u
        .get("cache_read_tokens")
        .or_else(|| u.get("cached_input_tokens"))
        .or_else(|| u.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = u
        .get("reasoning_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    let total_tokens = u
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    Some(TraceTokenUsage {
        input_tokens,
        cached_tokens,
        reasoning_tokens,
        output_tokens,
        total_tokens,
    })
}

pub(super) fn extract_click_points(
    tool_name: &str,
    arguments: &Value,
    observation_id: Option<u64>,
) -> Vec<ClickPointOverlay> {
    if tool_name != "desktop_act" {
        return Vec::new();
    }
    let mut points = Vec::new();
    let Some(steps) = arguments.get("steps").and_then(Value::as_array) else {
        return points;
    };
    for (step_index, step) in steps.iter().enumerate() {
        let op = step
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let button = step
            .get("button")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if op == "drag" {
            if let (Some(from), Some(to)) = (step.get("from"), step.get("to")) {
                if let (Some(x), Some(y), Some(tx), Some(ty)) = (
                    from.get("x").and_then(Value::as_f64),
                    from.get("y").and_then(Value::as_f64),
                    to.get("x").and_then(Value::as_f64),
                    to.get("y").and_then(Value::as_f64),
                ) {
                    points.push(ClickPointOverlay {
                        step_index,
                        op: op.clone(),
                        x,
                        y,
                        to_x: Some(tx),
                        to_y: Some(ty),
                        button,
                        label: Some("拖拽".to_owned()),
                        observation_id,
                    });
                }
            }
            continue;
        }
        if let Some(target) = step.get("target") {
            if let (Some(x), Some(y)) = (
                target.get("x").and_then(Value::as_f64),
                target.get("y").and_then(Value::as_f64),
            ) {
                let count = step.get("count").and_then(Value::as_u64);
                let label = Some(pointer_label(&op, button.as_deref(), count));
                points.push(ClickPointOverlay {
                    step_index,
                    op,
                    x,
                    y,
                    to_x: None,
                    to_y: None,
                    button,
                    label,
                    observation_id,
                });
            }
        }
    }
    points
}

/// What a mark on a screenshot stands for.
fn pointer_label(op: &str, button: Option<&str>, count: Option<u64>) -> String {
    let button = match button {
        Some("right") => "右键",
        Some("middle") => "中键",
        _ => "",
    };
    match op {
        "click" => match count.unwrap_or(1) {
            0 | 1 if button.is_empty() => "点击".to_owned(),
            0 | 1 => format!("{button}点击"),
            2 => format!("{button}双击"),
            n => format!("{button}连点 {n} 次"),
        },
        "move" => "移动鼠标".to_owned(),
        "mouse_down" | "hold" => format!("按住{}", if button.is_empty() { "左键" } else { button }),
        "mouse_up" => format!("松开{}", if button.is_empty() { "左键" } else { button }),
        "scroll" => "滚动".to_owned(),
        "drag" => "拖拽".to_owned(),
        _ => "操作位置".to_owned(),
    }
}

/// The places a SkyDive command points at. Its coordinates are pixels of the
/// `frame` it was given on; without the frame's size there is nothing to mark.
pub(super) fn skydive_click_points(
    command: &Value,
    frame: Option<(u32, u32)>,
    observation_id: Option<u64>,
) -> Vec<ClickPointOverlay> {
    let Some((width, height)) = frame.filter(|(width, height)| *width > 0 && *height > 0) else {
        return Vec::new();
    };
    let normalize = |(x, y): (f64, f64)| {
        // The dispatcher aims at pixel centers.
        let axis = |value: f64, size: u32| ((value + 0.5) / f64::from(size)).clamp(0.0, 1.0);
        (axis(x, width), axis(y, height))
    };
    let kind = command
        .get("type")
        .or_else(|| command.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let kind = kind
        .strip_prefix("mouse.")
        .unwrap_or(&kind);
    let (op, implied_button, implied_count) = match kind {
        "double_click" => ("click", None, Some(2)),
        "right_click" => ("click", Some("right"), None),
        "middle_click" => ("click", Some("middle"), None),
        other @ ("click" | "move" | "scroll" | "hold" | "drag") => (other, None, None),
        _ => return Vec::new(),
    };
    let button = command
        .get("button")
        .and_then(Value::as_str)
        .or(implied_button);
    let count = command.get("count").and_then(Value::as_u64).or(implied_count);
    let (from, to) = if op == "drag" {
        let path = command.get("path").and_then(Value::as_array);
        (
            command
                .get("from")
                .or_else(|| path.and_then(|path| path.first()))
                .and_then(point_xy),
            command
                .get("to")
                .or_else(|| path.and_then(|path| path.last()))
                .and_then(point_xy),
        )
    } else {
        (point_xy(command), None)
    };
    let Some((x, y)) = from.map(normalize) else {
        return Vec::new();
    };
    let to = to.map(normalize);
    vec![ClickPointOverlay {
        step_index: 0,
        op: op.to_owned(),
        x,
        y,
        to_x: to.map(|(x, _)| x),
        to_y: to.map(|(_, y)| y),
        button: button.map(str::to_owned),
        label: Some(pointer_label(op, button, count)),
        observation_id,
    }]
}

fn point_xy(value: &Value) -> Option<(f64, f64)> {
    Some((value.get("x")?.as_f64()?, value.get("y")?.as_f64()?))
}

/// Formats normalized `desktop_act` target coordinates `[0,1]` as percentages
/// (matching the Wave 2 frontend fallback convention).
fn format_norm_point_zh(x: f64, y: f64) -> String {
    if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) {
        format!("({:.0}%, {:.0}%)", x * 100.0, y * 100.0)
    } else {
        format!("({x:.0}, {y:.0})")
    }
}

fn format_pixel_point_zh(x: f64, y: f64) -> String {
    format!("({x:.0}, {y:.0})")
}

fn desktop_act_step_summary_zh(step: &Value) -> Option<String> {
    let op = step.get("op").and_then(Value::as_str)?;
    let button = step.get("button").and_then(Value::as_str);
    let count = step.get("count").and_then(Value::as_u64).unwrap_or(1);
    let target_pos = step
        .get("target")
        .and_then(point_xy)
        .map(|(x, y)| format!(" {}", format_norm_point_zh(x, y)))
        .unwrap_or_default();
    let button_label = match button {
        Some("right") => "右键",
        Some("middle") => "中键",
        _ => "左键",
    };
    let summary = match op {
        "click" => match (button, count) {
            (Some("right"), _) => format!("右键点击{target_pos}"),
            (Some("middle"), _) => format!("中键点击{target_pos}"),
            (_, c) if c == 2 => format!("双击{target_pos}"),
            (_, c) if c > 2 => format!("连续点击 {c} 次{target_pos}"),
            _ => format!("点击坐标{target_pos}"),
        },
        "move" => format!("移动鼠标{target_pos}"),
        "mouse_down" => format!("按下鼠标{button_label}{target_pos}"),
        "mouse_up" => format!("松开鼠标{button_label}{target_pos}"),
        "drag" => {
            let from = step
                .get("from")
                .and_then(point_xy)
                .map(|(x, y)| format_norm_point_zh(x, y))
                .unwrap_or_else(|| "(起点)".to_owned());
            let to = step
                .get("to")
                .and_then(point_xy)
                .map(|(x, y)| format_norm_point_zh(x, y))
                .unwrap_or_else(|| "(终点)".to_owned());
            format!("拖拽 {from} → {to}")
        }
        "scroll" => match step.get("delta").and_then(Value::as_i64) {
            Some(d) if d > 0 => "向下滚动页面".to_owned(),
            Some(d) if d < 0 => "向上滚动页面".to_owned(),
            _ => "滚动页面".to_owned(),
        },
        "text" => {
            let text = step
                .get("text")
                .and_then(Value::as_str)
                .map(|s| truncate_chars(&collapse_whitespace(s), 24))
                .unwrap_or_default();
            if text.is_empty() {
                "输入文本".to_owned()
            } else {
                format!("输入文本「{text}」")
            }
        }
        "key" => {
            let keys: Vec<&str> = step
                .get("chord")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if keys.is_empty() {
                "按下快捷键".to_owned()
            } else {
                format!("按下快捷键 {}", keys.join("+"))
            }
        }
        "key_down" => format!(
            "按下按键 {}",
            step.get("key").and_then(Value::as_str).unwrap_or("")
        ),
        "key_up" => format!(
            "松开按键 {}",
            step.get("key").and_then(Value::as_str).unwrap_or("")
        ),
        "release_all" => "松开全部按键".to_owned(),
        "wait_ms" => format!(
            "等待 {}ms",
            step.get("ms").and_then(Value::as_u64).unwrap_or(0)
        ),
        _ => "桌面操作".to_owned(),
    };
    Some(summary)
}

fn skydive_keys_text(command: &Value) -> Option<String> {
    for key in ["keys", "chord", "combo"] {
        if let Some(arr) = command.get(key).and_then(Value::as_array) {
            let keys: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            if !keys.is_empty() {
                return Some(keys.join("+"));
            }
        }
        if let Some(text) = command.get(key).and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            return Some(text.trim().to_owned());
        }
    }
    command
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn skydive_wait_ms(command: &Value) -> u64 {
    command
        .get("ms")
        .or_else(|| command.get("duration_ms"))
        .and_then(Value::as_u64)
        .or_else(|| {
            command
                .get("seconds")
                .and_then(Value::as_f64)
                .map(|s| (s * 1000.0).max(0.0) as u64)
        })
        .unwrap_or(0)
}

/// Natural Chinese action summaries shared by chat tool calls and SkyDive
/// commands. Returns `None` for tool names not recognized as SkyDive actions.
fn summarize_skydive_action_zh(action: &str, command: &Value) -> Option<String> {
    let lower = action.trim().to_ascii_lowercase();
    let trimmed = lower.strip_prefix("skydive.").unwrap_or(&lower);
    let trimmed = trimmed.strip_prefix("computer.").unwrap_or(trimmed);
    let base = trimmed.strip_prefix("mouse.").unwrap_or(trimmed);
    let base = base.strip_prefix("keyboard.").unwrap_or(base);
    let point = point_xy(command)
        .map(|(x, y)| format!(" {}", format_pixel_point_zh(x, y)))
        .unwrap_or_default();
    match base {
        "click" | "left_click" | "double_click" | "right_click" | "middle_click" | "tap" => {
            let count = command.get("count").and_then(Value::as_u64).unwrap_or(1);
            let button = command.get("button").and_then(Value::as_str).unwrap_or("");
            if base.contains("double") || count >= 2 {
                Some(format!("双击{point}"))
            } else if base.contains("right") || button == "right" {
                Some(format!("右键点击{point}"))
            } else if base.contains("middle") || button == "middle" {
                Some(format!("中键点击{point}"))
            } else {
                Some(format!("点击坐标{point}"))
            }
        }
        "move" | "hover" => Some(format!("移动鼠标{point}")),
        "drag" => {
            let from = command
                .get("from")
                .and_then(point_xy)
                .map(|(x, y)| format_pixel_point_zh(x, y))
                .unwrap_or_else(|| "(起点)".to_owned());
            let to = command
                .get("to")
                .and_then(point_xy)
                .map(|(x, y)| format_pixel_point_zh(x, y))
                .unwrap_or_else(|| "(终点)".to_owned());
            Some(format!("拖拽 {from} → {to}"))
        }
        "scroll" => {
            let dy = command.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
            let dx = command.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
            if dy > 0.0 {
                Some("向下滚动页面".to_owned())
            } else if dy < 0.0 {
                Some("向上滚动页面".to_owned())
            } else if dx > 0.0 {
                Some("向右滚动页面".to_owned())
            } else if dx < 0.0 {
                Some("向左滚动页面".to_owned())
            } else {
                Some("滚动页面".to_owned())
            }
        }
        "type" | "text" | "input" => {
            let text = command
                .get("text")
                .and_then(Value::as_str)
                .map(|s| truncate_chars(&collapse_whitespace(s), 24))
                .unwrap_or_default();
            if text.is_empty() {
                Some("输入文本".to_owned())
            } else {
                Some(format!("输入文本「{text}」"))
            }
        }
        "hotkey" | "keys" | "key_combo" => Some(match skydive_keys_text(command) {
            Some(keys) => format!("按下快捷键 {keys}"),
            None => "按下快捷键".to_owned(),
        }),
        "press" | "key" | "key_down" => Some(match skydive_keys_text(command) {
            Some(key) => format!("按下按键 {key}"),
            None => "按下按键".to_owned(),
        }),
        "key_up" | "release" => {
            if let Some(key) = skydive_keys_text(command) {
                Some(format!("松开按键 {key}"))
            } else if let Some(button) = command.get("button").and_then(Value::as_str) {
                let label = match button {
                    "right" => "右键",
                    "middle" => "中键",
                    _ => "左键",
                };
                Some(format!("松开鼠标{label}"))
            } else {
                Some("松开全部按键".to_owned())
            }
        }
        "hold" => {
            if let Some(keys) = skydive_keys_text(command) {
                Some(format!("按住 {keys}"))
            } else if let Some(button) = command.get("button").and_then(Value::as_str) {
                let label = match button {
                    "right" => "右键",
                    "middle" => "中键",
                    _ => "左键",
                };
                Some(format!("按住鼠标{label}{point}"))
            } else {
                Some("按住按键".to_owned())
            }
        }
        "sleep" | "wait" => Some(format!("等待 {}ms", skydive_wait_ms(command))),
        "inspect" => Some("查看当前屏幕".to_owned()),
        "finish" | "done" => Some("完成任务".to_owned()),
        "stop" | "hangup" => Some("停止会话".to_owned()),
        "confirm" => Some("确认操作".to_owned()),
        "cancelconfirmation" | "cancel_confirmation" | "confirm.cancel" | "cancel" => {
            Some("取消确认".to_owned())
        }
        "switch_display" => Some("切换显示器".to_owned()),
        "focus_app" => Some(match command.get("app").and_then(Value::as_str) {
            Some(app) if !app.trim().is_empty() => format!("聚焦应用 {app}"),
            _ => "聚焦应用".to_owned(),
        }),
        "bind_target_window" => Some("绑定目标窗口".to_owned()),
        "window_query" | "list_windows" => Some("读取当前窗口列表".to_owned()),
        "list_displays" | "display_list" => Some("读取显示器列表".to_owned()),
        "canvas.list" | "canvas_list" | "canvaslist" => Some("读取画布列表".to_owned()),
        "annotations.clear" | "clearannotations" | "annotations_clear" => {
            Some("清除屏幕标注".to_owned())
        }
        "box" | "fill" | "rect" | "line" | "platter" | "circle" | "arc" | "polyline"
        | "label" | "canvas" | "ink" | "angle" => Some("绘制屏幕标注".to_owned()),
        "activate" | "task.activate" => Some("激活任务".to_owned()),
        "dismiss" | "task.dismiss" => Some("忽略任务".to_owned()),
        _ => None,
    }
}

fn summarize_file_action_zh(prefix: &str, arguments: &Value) -> String {
    let name = ["path", "file_path", "file", "filename", "target_file"]
        .iter()
        .find_map(|key| arguments.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match name {
        Some(path) => format!("{prefix} {}", truncate_chars(path, 64)),
        None => prefix.to_owned(),
    }
}

/// Produces a concise, natural Chinese action summary (`summaryZh`) for any
/// tool call, used directly by the Wave 2 timeline UI.
pub(crate) fn summarize_tool_call_zh(tool_name: &str, arguments: &Value) -> String {
    let trimmed = tool_name.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "desktop_act" => {
            let steps = arguments.get("steps").and_then(Value::as_array);
            let Some(steps) = steps.filter(|arr| !arr.is_empty()) else {
                return "桌面操作".to_owned();
            };
            let mut parts: Vec<String> = steps
                .iter()
                .take(4)
                .filter_map(desktop_act_step_summary_zh)
                .collect();
            if parts.is_empty() {
                return "桌面操作".to_owned();
            }
            if steps.len() > 4 {
                parts.push(format!("共 {} 步", steps.len()));
            }
            parts.join("、")
        }
        "desktop_observe" | "observe" => {
            if let Some(roi) = arguments.get("roi").filter(|v| v.is_object()) {
                let x = roi.get("x").and_then(Value::as_f64);
                let y = roi.get("y").and_then(Value::as_f64);
                let w = roi.get("width").and_then(Value::as_f64);
                let h = roi.get("height").and_then(Value::as_f64);
                if let (Some(x), Some(y), Some(w), Some(h)) = (x, y, w, h) {
                    return format!("观察区域 ({x:.0}, {y:.0}, {w:.0}×{h:.0})");
                }
                return "观察区域".to_owned();
            }
            if arguments
                .get("monitor_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty())
            {
                return "截取指定显示器的屏幕".to_owned();
            }
            if arguments
                .get("include_accessibility")
                .and_then(Value::as_bool)
                == Some(true)
            {
                return "截取当前屏幕（含控件树）".to_owned();
            }
            "截取当前屏幕".to_owned()
        }
        "roi_zoom" | "zoom" => "局部放大查看屏幕区域".to_owned(),
        "desktop_windows" | "list_windows" => "读取当前窗口列表".to_owned(),
        "read_file" => summarize_file_action_zh("读取文件", arguments),
        "write_file" => summarize_file_action_zh("写入文件", arguments),
        "edit_file" => summarize_file_action_zh("修改文件", arguments),
        "run_command" | "shell" | "terminal" => "执行终端命令".to_owned(),
        "send_user_message" => {
            let text = arguments
                .get("text")
                .or_else(|| arguments.get("message"))
                .and_then(Value::as_str)
                .map(|s| truncate_chars(&collapse_whitespace(s), 24))
                .filter(|s| !s.is_empty());
            match text {
                Some(text) => format!("发送消息「{text}」"),
                None => "发送消息".to_owned(),
            }
        }
        "send_artifact" => "发送结果卡片".to_owned(),
        "load_tools" => {
            let names = arguments
                .get("names")
                .or_else(|| arguments.get("tools"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|s| !s.is_empty());
            match names {
                Some(names) => format!("加载扩展工具（{}）", truncate_chars(&names, 48)),
                None => "加载扩展工具".to_owned(),
            }
        }
        "load_skill" => {
            let name = arguments
                .get("name")
                .or_else(|| arguments.get("skill"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match name {
                Some(name) => format!("加载技能 {name}"),
                None => "加载技能".to_owned(),
            }
        }
        "list_directory" => summarize_file_action_zh("查看目录", arguments),
        "search_text" => "搜索文件内容".to_owned(),
        "find" => "查找文件".to_owned(),
        "read_tool_output" => "读取工具输出".to_owned(),
        other => {
            if other.starts_with("ego_") || other.contains("browser") {
                format!("操作浏览器（{trimmed}）")
            } else if other.starts_with("phone_") {
                format!("操控手机（{trimmed}）")
            } else if other.starts_with("uu_") {
                format!("操控远程桌面（{trimmed}）")
            } else if let Some(summary) = summarize_skydive_action_zh(other, arguments) {
                summary
            } else {
                format!("调用工具 {trimmed}")
            }
        }
    }
}

/// How a call ended, by its own receipt: the journal has a receipt that came
/// back down as a success, also when it says that nothing was done.
pub(crate) fn settle_tool_status(tool_name: &str, output: &Value, recorded: ToolCallStatus) -> ToolCallStatus {
    let code = match recorded {
        ToolCallStatus::Error => failure_code(output),
        ToolCallStatus::Succeeded if tool_name == "desktop_act" => match undone_step(output) {
            Some((_, code)) => code,
            None => return recorded,
        },
        _ => return recorded,
    };
    match code {
        Some("human_takeover_active" | "human_took_over" | "emergency_stop") => ToolCallStatus::Stopped,
        Some(code) if code.starts_with("confirmation_") => ToolCallStatus::Stopped,
        _ => ToolCallStatus::Error,
    }
}

/// What a tool that failed said about it.
fn failure_message(output: &Value) -> Option<&str> {
    output
        .get("error")
        .and_then(|error| error.get("message").or(Some(error)))
        .and_then(Value::as_str)
        .or_else(|| output.as_str())
}

/// The code in front of that, if it is one the user's words are known for.
fn failure_code(output: &Value) -> Option<&str> {
    failure_message(output)?
        .split(": ")
        .find(|part| describe_command_code(part).is_some())
}

/// What an action left undone, and the code of the step it ended at.
fn undone_step(output: &Value) -> Option<(&'static str, Option<&str>)> {
    let inner = output.get("output").unwrap_or(output);
    let done = match inner.get("execution_state")?.as_str()? {
        "not_injected" => "没有执行",
        "partial_injected" => "只执行了一部分",
        _ => return None,
    };
    let items = inner.pointer("/receipt/items").and_then(Value::as_array);
    let failed = items.into_iter().flatten().find(|item| {
        item.get("outcome").and_then(Value::as_str) == Some("failed")
    });
    let code = failed.and_then(|item| item.get("code")).and_then(Value::as_str);
    Some((done, code))
}

/// One line on what an action came to.
pub(crate) fn summarize_tool_output(tool_name: &str, output: &Value, status: ToolCallStatus) -> String {
    if tool_name == "desktop_act"
        && let Some((done, code)) = undone_step(output)
    {
        return code
            .and_then(describe_command_code)
            .map_or_else(
                || done.to_owned(),
                |why| if why.contains("没有执行") { why.to_owned() } else { format!("{done} · {why}") },
            );
    }
    if matches!(status, ToolCallStatus::Error | ToolCallStatus::Stopped)
        && let Some(why) = failure_code(output).and_then(describe_command_code)
    {
        return why.to_owned();
    }
    match status {
        ToolCallStatus::Error => {
            let message = failure_message(output)
                .map(collapse_whitespace)
                .filter(|message| !message.is_empty());
            return match message {
                Some(message) => truncate_chars(&message, 120),
                None => "没有执行成功".to_owned(),
            };
        }
        ToolCallStatus::Stopped | ToolCallStatus::Interrupted => return status.label().to_owned(),
        ToolCallStatus::Running | ToolCallStatus::Succeeded => {}
    }
    let inner = output.get("output").unwrap_or(output);
    let text = |key: &str| inner.get(key).and_then(Value::as_str).unwrap_or("");
    match tool_name {
        "desktop_act" => {
            let state = match text("execution_state") {
                "planned_dry_run" => "仅预演，没有执行",
                "waited" => "等待结束",
                "observed" => "没有改动屏幕",
                _ => "已执行",
            };
            let change = match text("screen_change") {
                "meaningful_change" => "屏幕有变化",
                "full_only_change" => "别处有变化",
                "window_changed" => "已切换窗口",
                "window_title_changed" => "窗口标题已变化",
                "unchanged" | "cursor_flicker_only" => "屏幕没有变化",
                "observe_failed" => "操作后没能截图",
                _ => "",
            };
            [state, change]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" · ")
        }
        "desktop_observe" => inner
            .get("active_window")
            .and_then(|window| window.get("title"))
            .and_then(Value::as_str)
            .map(|title| truncate_chars(title, 48))
            .filter(|title| !title.is_empty())
            .map_or_else(
                || "已截取屏幕".to_owned(),
                |title| format!("已截取屏幕 · {title}"),
            ),
        _ => inner
            .as_str()
            .map(|text| truncate_chars(&collapse_whitespace(text), 120))
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "已完成".to_owned()),
    }
}

/// Why a reply ended, unless it simply finished or went on to use a tool.
pub(super) fn describe_finish_reason(reason: &str) -> Option<String> {
    let text = match reason {
        "stop" | "end_turn" | "tool_calls" | "tool_use" | "function_call" | "completed" | "stop_sequence" => {
            return None;
        }
        "length" | "max_tokens" | "max_output_tokens" => "达到长度上限，内容已截断",
        "content_filter" | "refusal" | "safety" => "被服务方的内容审查中断",
        "cancelled" | "canceled" => "已停止",
        _ => "回复提前结束",
    };
    Some(text.to_owned())
}

pub(super) fn is_length_limit(reason: &str) -> bool {
    matches!(reason, "length" | "max_tokens" | "max_output_tokens")
}

pub(super) fn describe_authorization(decision: &str) -> Option<String> {
    let text = match decision {
        "allow" | "allowed" | "approve" | "approved" | "granted" => "已允许",
        "deny" | "denied" | "reject" | "rejected" => "已拒绝",
        "timed_out" | "timeout" => "确认超时",
        "cancel" | "cancelled" | "canceled" => "确认已取消",
        _ => return None,
    };
    Some(text.to_owned())
}

/// What a SkyDive command came to, from its status code. The service's own
/// wording stays in the recorded output.
pub(super) fn describe_command_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "emergency_stop" => "急停后没有执行",
        "human_takeover_active" => "你接管了键盘和鼠标，没有执行完",
        "human_took_over" => "你接管过键盘和鼠标，没有执行",
        "stale_screen" => "画面已经变了，没有执行",
        "background_strict_denied" => "设置的是“只在后台”，没有动鼠标和键盘",
        "session_halted" | "batch_stopped" | "stale_epoch" | "interrupted" => "任务已停止，没有执行",
        "batch_step_failed" => "前一步失败，没有执行",
        "focus_paused" => "目标窗口不可用，没有执行",
        "action_guard_blocked" | "safety_blocked" => "被安全检查拦下",
        "self_window_blocked" => "位置被本应用的窗口挡住",
        "confirmation_cancelled" => "你没有允许",
        "confirmation_expired" => "等待确认超时",
        "confirmation_unavailable" => "没有办法请你确认，没有执行",
        "invalid_command" | "unsupported_command" | "unsupported_drag_button" => "不支持的操作",
        "invalid_coordinates" | "outside_display_viewport" | "outside_window_content" => {
            "坐标不在可操作的范围内"
        }
        "stale_or_unknown_frame" => "画面已经变化，没有执行",
        "cursor_motion_sync_failed" => "移动鼠标失败",
        "overlay_render_failed" => "标注没有画出来",
        "missing_result" | "missing_step_receipt" | "unreported_step" => "没有得到执行结果",
        "state_store_unavailable" => "本地状态不可用",
        _ => return None,
    })
}

pub(super) fn describe_focus_pause(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "window_closed" => "目标窗口已关闭",
        "window_minimized" => "目标窗口已最小化",
        "window_hidden_or_cloaked" => "目标窗口被隐藏",
        "permission_lost" => "失去了控制权限",
        "app_has_no_visible_windows" => "目标应用没有可见的窗口",
        "target_not_bound" => "没有选定目标窗口",
        "display_disconnected" => "显示器已断开",
        _ => return None,
    })
}

pub(super) fn describe_skydive_close(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "client_closed" => "由你结束",
        "emergency_stop" => "急停",
        "timeout" => "等待超时",
        "transport_closed" | "transport_error" | "data_channel_closed" => "连接断开",
        _ => return None,
    })
}

/// What a stored screenshot shows.
pub(super) fn describe_media_source(source: &str) -> &'static str {
    match source {
        "initial_screen" => "开始时的屏幕",
        "pre_action_baseline" => "操作前",
        "post_action" => "操作后",
        "roi_zoom" => "局部放大",
        _ => "屏幕截图",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn receipt(state: &str, code: Option<&str>) -> Value {
        let outcome = if code.is_some() { "failed" } else { "executed" };
        json!({ "output": {
            "execution_state": state,
            "screen_change": "meaningful_change",
            "receipt": { "items": [{ "index": 0, "outcome": outcome, "code": code }] },
        }})
    }

    #[test]
    fn a_receipt_that_says_nothing_was_done_is_not_a_success() {
        let ended = |state, code| {
            let output = receipt(state, code);
            let status = settle_tool_status("desktop_act", &output, ToolCallStatus::Succeeded);
            (status, summarize_tool_output("desktop_act", &output, status))
        };
        for (state, code, status, says) in [
            ("injected", None, ToolCallStatus::Succeeded, "已执行 · 屏幕有变化"),
            ("not_injected", Some("confirmation_expired"), ToolCallStatus::Stopped, "没有执行 · 等待确认超时"),
            ("not_injected", Some("confirmation_cancelled"), ToolCallStatus::Stopped, "没有执行 · 你没有允许"),
            ("not_injected", Some("something_new"), ToolCallStatus::Error, "没有执行"),
            ("partial_injected", Some("cursor_motion_sync_failed"), ToolCallStatus::Error, "只执行了一部分 · 移动鼠标失败"),
        ] {
            assert_eq!(ended(state, code), (status, says.to_owned()), "{state} {code:?}");
        }
    }

    #[test]
    fn what_the_user_cut_short_is_not_a_failure() {
        let ended = |said: &str| {
            let output = json!({ "error": said });
            let status = settle_tool_status("desktop_act", &output, ToolCallStatus::Error);
            (status, summarize_tool_output("desktop_act", &output, status))
        };
        for (code, says) in [
            ("human_takeover_active", "你接管了键盘和鼠标，没有执行完"),
            ("human_took_over", "你接管过键盘和鼠标，没有执行"),
            ("emergency_stop", "急停后没有执行"),
        ] {
            let said = format!("command failed: desktop_act_failed: {code}: 说给模型的话");
            assert_eq!(ended(&said), (ToolCallStatus::Stopped, says.to_owned()));
        }
        let denied = "command failed: desktop_act_failed: background_strict_denied: Background-strict";
        assert_eq!(ended(denied), (ToolCallStatus::Error, "设置的是“只在后台”，没有动鼠标和键盘".to_owned()));
        assert_eq!(ended("command failed: x"), (ToolCallStatus::Error, "command failed: x".to_owned()));
    }

    #[test]
    fn what_the_journal_calls_an_error_stays_one() {
        let output = receipt("not_injected", Some("confirmation_expired"));
        for recorded in [ToolCallStatus::Error, ToolCallStatus::Interrupted] {
            assert_eq!(settle_tool_status("desktop_act", &output, recorded), recorded);
        }
    }
}
