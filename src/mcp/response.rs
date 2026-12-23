//! JSON-RPC error objects and MCP tool-result envelopes shared by the stdio
//! transport and the optional `rmcp` adapter.
//!
//! Ported from src/mcp.rs:142-144,324-367 (error/control/host mapping and
//! tool_result) and upstream agent-sh/computer-use-linux (`src/server.rs:5959-5983`)
//! (`structured_tool_result`: image block first, JSON report as text and as
//! `structured_content`).

use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    control::{ControlError, SessionState},
    desktop::DesktopError,
    host::HostError,
    ui_copy::ERR_MCP_BLOCKED,
};

pub(crate) fn error(code: i32, message: impl Into<String>) -> Value {
    json!({"code": code, "message": message.into()})
}

/// Serde wire name of a session state without round-tripping through JSON.
pub(crate) fn state_name(state: SessionState) -> &'static str {
    match state {
        SessionState::Ready => "ready",
        SessionState::Listening => "listening",
        SessionState::Running => "running",
        SessionState::Paused => "paused",
        SessionState::Editing => "editing",
        SessionState::Reviewing => "reviewing",
        SessionState::Terminated => "terminated",
    }
}

pub(crate) fn blocked(state: SessionState) -> Value {
    let message = ERR_MCP_BLOCKED.replacen("{}", state_name(state), 1);
    json!({"code":-32001,"message":message,"data":{"state":state}})
}

pub(crate) fn host_error(err: HostError) -> Value {
    match err {
        HostError::Busy(owner) => control_error(ControlError::Busy(owner)),
        HostError::Blocked(state) => blocked(state),
        HostError::Invalid(message) => error(-32602, message),
        HostError::Control(err) => control_error(err),
        _ => error(-32000, err.to_string()),
    }
}

pub(crate) fn control_error(err: ControlError) -> Value {
    match err {
        ControlError::Busy(owner) => json!({
            "code": -32002,
            "message": "Desktop busy. Retry after the active controller finishes.",
            "data": {"state": "busy", "owner": owner}
        }),
        ControlError::Blocked(state) => blocked(state),
        ControlError::InvalidRoi { ref monitor_id, bounds } => json!({
            "code": -32602, "message": err.to_string(),
            "data": {"monitor_id":monitor_id, "bounds":bounds}
        }),
        ControlError::InvalidRequest(reason) | ControlError::Desktop(DesktopError::InvalidInput(reason)) => {
            error(-32602, reason)
        }
        _ => error(-32000, err.to_string()),
    }
}

/// Structured image block carried as the first content item of a tool result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImageBlock {
    pub(crate) data_base64: String,
    pub(crate) mime_type: String,
}

/// Assemble a structured tool result following the donor contract
/// (upstream agent-sh/computer-use-linux `src/server.rs:5959-5983`): the screenshot, when
/// present, is a structured image block first, then the JSON report as text
/// and as `structuredContent`. Inlining base64 in the JSON made hosts treat a
/// 100KB+ image as plain text tokens.
///
/// `is_error` is an explicit override for callers whose payload uses
/// `failed`-style fields; otherwise it derives the donor's `ok` /
/// `background.retry_to_continue` rule.
pub(crate) fn structured_tool_result<T: Serialize>(
    output: T,
    image: Option<ImageBlock>,
    is_error: Option<bool>,
) -> Result<Value, Value> {
    let value = serde_json::to_value(&output)
        .map_err(|err| error(-32603, format!("failed to serialize tool output: {err}")))?;
    // A one-time background notice is not a failure: repeating the call
    // delivers it.
    let derived = value.get("ok").and_then(Value::as_bool) == Some(false)
        && value.pointer("/background/retry_to_continue").and_then(Value::as_bool) != Some(true);
    let failed = is_error.unwrap_or(derived);
    let mut content = Vec::with_capacity(2);
    if let Some(block) = image {
        content.push(json!({
            "type": "image",
            "mimeType": block.mime_type,
            "data": block.data_base64,
        }));
    }
    content.push(json!({"type": "text", "text": value.to_string()}));
    Ok(json!({
        "content": content,
        "structuredContent": value,
        "isError": failed,
    }))
}

pub(crate) fn tool_result(data: Value, failed: bool) -> Value {
    structured_tool_result(data, None, Some(failed)).unwrap_or_else(|err| {
        json!({
            "content": [{"type": "text", "text": err.to_string()}],
            "isError": true,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::GrantOwner;
    use serde_json::json;

    #[test]
    fn blocked_message_names_the_state_without_a_bare_unwrap() {
        let value = blocked(SessionState::Terminated);
        assert_eq!(value["code"], -32001);
        assert_eq!(value["data"]["state"], "terminated");
        let message = value["message"].as_str().expect("blocked message must be a string");
        assert!(message.contains("terminated"), "message: {message}");
        assert!(!message.contains("{}"), "placeholder must be substituted: {message}");
    }

    #[test]
    fn busy_maps_to_the_mcp_busy_error_with_owner_data() {
        let value = control_error(ControlError::Busy(GrantOwner::Cli));
        assert_eq!(value["code"], -32002);
        assert_eq!(value["data"]["state"], "busy");
        assert_eq!(value["data"]["owner"], "cli");
    }

    #[test]
    fn structured_tool_result_places_the_image_first_and_keeps_text_and_structured_content() {
        let image = ImageBlock {
            data_base64: "aGVsbG8=".into(),
            mime_type: "image/png".into(),
        };
        let result =
            structured_tool_result(json!({"ok": true, "width": 3}), Some(image), None).expect("structured tool result");
        let content = result["content"].as_array().expect("content array");
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mimeType"], "image/png");
        assert_eq!(content[0]["data"], "aGVsbG8=");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(result["isError"], false);
        assert_eq!(result["structuredContent"]["width"], 3);
    }

    #[test]
    fn structured_tool_result_derives_is_error_from_ok_and_retry_notice() {
        let failed = structured_tool_result(json!({"ok": false}), None, None).expect("structured tool result");
        assert_eq!(failed["isError"], true);

        let retry = structured_tool_result(
            json!({"ok": false, "background": {"retry_to_continue": true}}),
            None,
            None,
        )
        .expect("structured tool result");
        assert_eq!(retry["isError"], false);

        let explicit = structured_tool_result(json!({"ok": true}), None, Some(true)).expect("structured tool result");
        assert_eq!(explicit["isError"], true);
    }
}
