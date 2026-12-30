//! Tool schemas and implementations for the stdio MCP surface.
//!
//! Ported from src/mcp.rs:197-613; `sanitize_unsigned_integer_formats` is
//! ported from donors/computer-use-linux/src/server.rs:384-408 and the tool
//! result helpers live in `super::response`.

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    control::{self, Action, ControlError, ControlStatus, Envelope, Update},
    daemon::{
        DaemonIpc, GrantOwner, IpcRequest, IpcResponse, JobRef, OperatorControl,
        OperatorControlV2, OperatorControlV2Response, OperatorRunInput, OperatorTaskContract,
        RequestError, operator_control_tool_schema, operator_run_tool_schema,
    },
    desktop::{CaptureRequest, Rect},
    host::{
        Assessment, Host, HostError, HostObservation, ObserveResult, ObserveToken, Rejection, ReviewId,
        SubmissionOutcome,
    },
    overlay::OverlayShape,
};
use uuid::Uuid;

use super::response::{blocked, control_error, error, host_error, structured_tool_result, tool_result};

pub(crate) fn tools() -> Value {
    let number = json!({"type":"integer","minimum":0});
    let text = json!({"type":"string"});
    let point = json!({
        "type":"object","required":["x","y"],
        "properties":{"x":{"type":"number","minimum":0,"maximum":1},"y":{"type":"number","minimum":0,"maximum":1}}
    });
    let target = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"point":point,"query":text}});
    let positive = json!({"type":"integer","minimum":1});
    let rect = json!({"type":"object","required":["x","y","width","height"],
        "properties":{"x":{"type":"integer"},"y":{"type":"integer"},"width":positive,"height":positive}});
    let envelope = json!({
        "type":"object","required":["session_id","generation_id","seq","command_id","scene_revision"],
        "properties":{"session_id":text,"generation_id":number,"seq":number,"command_id":text,
            "observation_id":{"type":["integer","null"]},"scene_revision":number}
    });
    let circle = json!({"type":"object","required":["center","radius_px"],"properties":{"center":point,"radius_px":{"type":"number","exclusiveMinimum":0}}});
    let box_shape = json!({"type":"object","required":["bounds"],"properties":{"bounds":rect}});
    let arrow = json!({"type":"object","required":["from","to"],"properties":{"from":point,"to":point}});
    let label = json!({"type":"object","required":["at","text"],"properties":{"at":point,"text":text}});
    let shape = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,"properties":{
        "circle":circle,
        "box":box_shape,
        "arrow":arrow,
        "label":label
    }});
    let action = json!({
        "type":"object",
        "description":"Exactly one action key (for stopping or clearing overlays, use session_stop or overlay_annotate with shapes: []).",
        "minProperties":1,
        "maxProperties":1,
        "additionalProperties":false,
        "properties":{
            "text":{"type":"string","description":"Type literal text via Unicode injection; this is not a physical key press, so pages may see an empty KeyboardEvent.code. For a real key press (games, shortcut handlers), use key with a single-character chord instead."},
            "key":{"type":"object","description":"Press a real key chord, e.g. {\"chord\":[\"Down\"]} or {\"chord\":[\"s\"]} for a single printable character as a virtual-key press.","required":["chord"],"properties":{"chord":{"type":"array","items":text,"minItems":1}}},
            "click":{"type":"object","required":["target","button","count"],"properties":{"target":target,"button":{"type":"string","enum":["left","right","middle"]},"count":{"type":"integer","minimum":1,"maximum":255}}},
            "move":{"type":"object","required":["target"],"properties":{"target":target}},
            "drag":{"type":"object","required":["from","to"],"properties":{"from":target,"to":target}},
            "scroll":{"type":"object","required":["target","delta"],"properties":{"target":target,"delta":{"type":"integer"}}},
            "inspect":{"type":"object","properties":{"target":target}},
            "wait":{"type":"object","required":["secs","nanos"],"properties":{"secs":number,"nanos":number}},
            "circle":circle,
            "box":box_shape,
            "arrow":arrow,
            "label":label
        }
    });
    let update = json!({"type":"object","minProperties":1,"maxProperties":1,"additionalProperties":false,
        "properties":{"ready":action,"semantic_action":{"type":"object","required":["intent","target","expected_effect"],
            "properties":{"intent":{"type":"string","description":"Use open_url, launch_app, focus_window or clipboard_paste for native operations."},"target":text,"expected_effect":text}}}});
    let empty = json!({"type":"object","properties":{},"additionalProperties":false});
    json!([
        {"name":"desktop_observe","description":"Capture a HUD-free JPEG. Optional roi crops virtual desktop pixels before max_size scaling. Keep using full source bounds for normalized desktop_act points.","inputSchema":{
            "type":"object","additionalProperties":false,"properties":{
                "monitor_id":{"type":"string","minLength":1},
                "max_size":{"type":"array","items":positive,"minItems":2,"maxItems":2},
                "roi":rect,
                "since_observation_id":{"type":"integer","minimum":0,"description":"Pass the latest observation ID from this connection to omit unchanged images."}
            }}},
        {"name":"desktop_act","description":"Submit one action or update with the observed envelope. Guide blocks desktop input. DryRun returns a plan. StepConfirm waits for the local user to approve the action. Other modes run it without asking.","inputSchema":{
            "type":"object","properties":{"envelope":envelope,"action":action,"update":update},"additionalProperties":false}},
        {"name":"overlay_annotate","description":"Append shapes on the captured desktop, including in Guide. An empty list clears the canvas. Unavailable during review.","inputSchema":{
            "type":"object","properties":{"envelope":envelope,"base_revision":number,"shapes":{"type":"array","items":shape}},"required":["shapes"],"additionalProperties":false}},
        {"name":"session_status","description":"Read the current session state and revision counters.","inputSchema":empty},
        {"name":"session_resume","description":"Check whether local control has resumed. This read-only check cannot clear a pause, stop, edit or pending review.","inputSchema":empty},
        {"name":"session_stop","description":"Stop automation, release held input and flush audio.","inputSchema":empty}
    ])
}

pub(crate) fn operator_tools() -> Value {
    json!([
        {
            "name": "operator_run",
            "description": "Start a new Kiki Dive Operator session, continue an existing session (new contract or lightweight read-only message), queue/steer a running session, reply to paused_human/awaiting_input via reply_to, or hand off explicitly via handoff_from (never blocks the ordinary MCP queue).",
            "inputSchema": operator_run_tool_schema()
        },
        {
            "name": "operator_control",
            "description": "Control and inspect Kiki Dive Operator sessions/tasks: op=discover, list, status, inspect, artifact (chunked + integrity sha256), wait (event-driven), steer (v1), or cancel.",
            "inputSchema": operator_control_tool_schema()
        }
    ])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OperatorRunArgs {
    #[serde(default)]
    forbid_standalone_ego: bool,
    contract: OperatorTaskContract,
    #[serde(default)]
    task_id: Option<Uuid>,
}

fn is_v2_operator_run_args(args: &Value) -> bool {
    let Some(obj) = args.as_object() else {
        return false;
    };
    if obj.contains_key("session_id")
        || obj.contains_key("submission_id")
        || obj.contains_key("message")
        || obj.contains_key("delivery_mode")
        || obj.contains_key("expected_task_id")
        || obj.contains_key("reply_to")
        || obj.contains_key("handoff_from")
    {
        return true;
    }
    obj.get("contract")
        .and_then(|c| c.get("schema_version"))
        .and_then(Value::as_u64)
        .is_some_and(|v| v >= 2)
}

fn is_v2_operator_control_args(args: &Value) -> bool {
    let Some(obj) = args.as_object() else {
        return false;
    };
    match obj.get("op").and_then(Value::as_str) {
        Some("discover" | "list" | "inspect" | "artifact" | "wait" | "cancel") => true,
        Some("status") => {
            obj.contains_key("task_id")
                || obj.contains_key("session_id")
                || obj.contains_key("submission_id")
                || obj.contains_key("active")
        }
        _ => false,
    }
}

pub(crate) async fn call_operator_tool(
    ipc: &dyn DaemonIpc,
    name: &str,
    args: Value,
) -> Result<Value, Value> {
    if !args.is_object() {
        return Err(error(-32602, "Expected an arguments object"));
    }
    match name {
        "operator_run" => {
            if is_v2_operator_run_args(&args) {
                let mut input: OperatorRunInput = params(args)?;
                let req = input.request_mut();
                if let Err(err) = req.validate() {
                    return Err(error(-32602, err.to_string()));
                }
                let req_task_id = req.task_id;
                let req_sub_id = *req.submission_id.get_or_insert_with(Uuid::new_v4);
                let reply = ipc.request(input.into_ipc()).await;
                return match reply {
                    Ok(IpcResponse::OperatorRunV2(ack)) => {
                        structured_tool_result(ack, None, Some(false))
                    }
                    Ok(IpcResponse::OperatorRunError(error)) => {
                        structured_tool_result(error, None, Some(true))
                    }
                    Ok(IpcResponse::Busy { owner }) => {
                        Err(control_error(ControlError::Busy(owner)))
                    }
                    Ok(IpcResponse::Error { code, message }) => {
                        if matches!(
                            code.as_str(),
                            "invalid_contract"
                                | "invalid_request"
                                | "unsupported_target"
                                | "unsupported_check"
                        ) {
                            return Err(error(-32602, format!("{code}: {message}")));
                        }
                        let (mapped_code, mapped_message) =
                            reclassify_operator_protocol_error(ipc, &code, &message, true).await;
                        let uncertain_delivery = matches!(
                            mapped_code.as_str(),
                            "steer_timeout"
                                | "delivery_unknown"
                                | "admission_unknown"
                                | "timeout"
                                | "unknown"
                        );
                        let mut req_err = RequestError::new(mapped_code, mapped_message)
                            .with_submission_id(req_sub_id);
                        if !uncertain_delivery {
                            req_err = req_err.with_admitted(false);
                        }
                        if let Some(tid) = req_task_id {
                            req_err = req_err.with_task_id(tid);
                        }
                        structured_tool_result(req_err, None, Some(true))
                    }
                    Ok(other) => {
                        Err(error(-32000, format!("Unexpected daemon response: {other:?}")))
                    }
                    Err(io_err) => {
                        let (code, detail, admitted_false) = if io_err.kind() == std::io::ErrorKind::TimedOut {
                            ("admission_unknown".to_owned(), io_err.to_string(), false)
                        } else {
                            classify_operator_io_error(ipc, &io_err, true, true).await
                        };
                        let mut req_err = RequestError::new(code, detail)
                            .with_submission_id(req_sub_id);
                        if let Some(tid) = req_task_id {
                            req_err = req_err.with_task_id(tid);
                        }
                        if admitted_false {
                            req_err = req_err.with_admitted(false);
                        }
                        structured_tool_result(req_err, None, Some(true))
                    }
                };
            }
            let mut parsed: OperatorRunArgs = params(args)?;
            parsed.contract.forbid_standalone_ego |= parsed.forbid_standalone_ego || crate::daemon::operator::kiki_managed_caller();
            if let Err(err) = parsed.contract.validate() {
                return Err(error(-32602, err.to_string()));
            }
            let task_id = parsed.task_id.unwrap_or_else(Uuid::new_v4);
            let reply = ipc.request(IpcRequest::operator_start(JobRef(task_id), parsed.contract)).await;
            match reply {
                Ok(IpcResponse::OperatorTask(view)) => structured_tool_result(view, None, Some(false)),
                Ok(IpcResponse::Busy { owner }) => Err(control_error(ControlError::Busy(owner))),
                Ok(IpcResponse::Error { code, message }) => {
                    if matches!(code.as_str(), "invalid_contract" | "invalid_request" | "unsupported_target" | "unsupported_check") {
                        return Err(error(-32602, format!("{code}: {message}")));
                    }
                    let (mapped_code, mapped_message) =
                        reclassify_operator_protocol_error(ipc, &code, &message, false).await;
                    let req_err = RequestError::new(mapped_code, mapped_message)
                        .with_task_id(task_id)
                        .with_admitted(false);
                    structured_tool_result(req_err, None, Some(true))
                }
                Ok(other) => Err(error(-32000, format!("Unexpected daemon response: {other:?}"))),
                Err(io_err) => {
                    let (code, detail, admitted_false) = if io_err.kind() == std::io::ErrorKind::TimedOut {
                        ("admission_unknown".to_owned(), io_err.to_string(), false)
                    } else {
                        classify_operator_io_error(ipc, &io_err, false, true).await
                    };
                    let mut req_err = RequestError::new(code, detail).with_task_id(task_id);
                    if admitted_false {
                        req_err = req_err.with_admitted(false);
                    }
                    structured_tool_result(req_err, None, Some(true))
                }
            }
        }
        "operator_control" => {
            if is_v2_operator_control_args(&args) {
                let control: OperatorControlV2 = params(args)?;
                if let Err(err) = control.validate() {
                    return Err(error(-32602, err.to_string()));
                }
                let is_write = matches!(control, OperatorControlV2::Cancel { .. });
                let reply = ipc.request(IpcRequest::OperatorControlV2(control)).await;
                return match reply {
                    Ok(IpcResponse::OperatorControlV2(resp)) => match resp {
                        OperatorControlV2Response::Discover(d) => {
                            structured_tool_result(d, None, Some(false))
                        }
                        OperatorControlV2Response::List(l) => {
                            structured_tool_result(l, None, Some(false))
                        }
                        OperatorControlV2Response::Status(s) => {
                            structured_tool_result(s, None, Some(false))
                        }
                        OperatorControlV2Response::Inspect(i) => {
                            structured_tool_result(i, None, Some(false))
                        }
                        OperatorControlV2Response::Wait(w) => {
                            structured_tool_result(w, None, Some(false))
                        }
                        OperatorControlV2Response::Cancel(c) => {
                            structured_tool_result(c, None, Some(false))
                        }
                        OperatorControlV2Response::Artifact(chunk) => {
                            let inline_image = chunk.eof
                                && chunk.offset == 0
                                && chunk.mime.starts_with("image/")
                                && chunk.size <= 4 * 1024 * 1024;
                            let mut val = structured_tool_result(&chunk, None, Some(false))?;
                            if inline_image
                                && let Some(content) =
                                    val.get_mut("content").and_then(Value::as_array_mut)
                            {
                                content.push(json!({
                                    "type": "image",
                                    "data": chunk.data_base64,
                                    "mimeType": chunk.mime,
                                }));
                            }
                            Ok(val)
                        }
                    },
                    Ok(IpcResponse::Busy { owner }) => {
                        Err(control_error(ControlError::Busy(owner)))
                    }
                    Ok(IpcResponse::Error { code, message }) => {
                        if matches!(code.as_str(), "invalid_request" | "invalid_cursor") {
                            return Err(error(-32602, format!("{code}: {message}")));
                        }
                        let (mapped_code, mapped_message) =
                            reclassify_operator_protocol_error(ipc, &code, &message, true).await;
                        let req_err =
                            RequestError::new(mapped_code, mapped_message).with_admitted(false);
                        structured_tool_result(req_err, None, Some(true))
                    }
                    Ok(other) => {
                        Err(error(-32000, format!("Unexpected daemon response: {other:?}")))
                    }
                    Err(io_err) => {
                        let (code, detail, admitted_false) = if io_err.kind() == std::io::ErrorKind::TimedOut {
                            ("wait_timeout".to_owned(), io_err.to_string(), false)
                        } else {
                            classify_operator_io_error(ipc, &io_err, true, is_write).await
                        };
                        let mut req_err = RequestError::new(code, detail);
                        if admitted_false {
                            req_err = req_err.with_admitted(false);
                        }
                        structured_tool_result(req_err, None, Some(true))
                    }
                };
            }
            let managed = crate::daemon::operator::kiki_managed_caller()
                || args.get("forbid_standalone_ego").and_then(Value::as_bool) == Some(true);
            let control: OperatorControl = params(args)?;
            if let Err(err) = control.validate() {
                return Err(error(-32602, err.to_string()));
            }
            let task_id = control.task_id();
            let submission_id = match &control {
                OperatorControl::Steer { submission_id, .. } => *submission_id,
                _ => None,
            };
            let is_write = matches!(
                control,
                OperatorControl::Steer { .. } | OperatorControl::Cancel { .. }
            );
            let request = if matches!(control, OperatorControl::Steer { .. }) && managed {
                IpcRequest::OperatorControlManaged(control)
            } else {
                IpcRequest::OperatorControl(control)
            };
            let reply = ipc.request(request).await;
            match reply {
                Ok(IpcResponse::OperatorTask(view)) => structured_tool_result(view, None, Some(false)),
                Ok(IpcResponse::OperatorSteered(ack)) => structured_tool_result(ack, None, Some(false)),
                Ok(IpcResponse::OperatorDiscover(resp)) => structured_tool_result(resp, None, Some(false)),
                Ok(IpcResponse::Busy { owner }) => Err(control_error(ControlError::Busy(owner))),
                Ok(IpcResponse::Error { code, message }) => {
                    if matches!(code.as_str(), "invalid_request" | "invalid_cursor") {
                        return Err(error(-32602, format!("{code}: {message}")));
                    }
                    let (mapped_code, mapped_message) =
                        reclassify_operator_protocol_error(ipc, &code, &message, false).await;
                    let mut req_err =
                        RequestError::new(mapped_code, mapped_message).with_admitted(false);
                    if let Some(tid) = task_id {
                        req_err = req_err.with_task_id(tid);
                    }
                    if let Some(sid) = submission_id {
                        req_err = req_err.with_submission_id(sid);
                    }
                    structured_tool_result(req_err, None, Some(true))
                }
                Ok(other) => Err(error(-32000, format!("Unexpected daemon response: {other:?}"))),
                Err(io_err) => {
                    let (code, detail, admitted_false) = if io_err.kind() == std::io::ErrorKind::TimedOut {
                        ("steer_timeout".to_owned(), io_err.to_string(), false)
                    } else {
                        classify_operator_io_error(ipc, &io_err, false, is_write).await
                    };
                    let mut req_err = RequestError::new(code, detail);
                    if let Some(tid) = task_id {
                        req_err = req_err.with_task_id(tid);
                    }
                    if let Some(sid) = submission_id {
                        req_err = req_err.with_submission_id(sid);
                    }
                    if admitted_false {
                        req_err = req_err.with_admitted(false);
                    }
                    structured_tool_result(req_err, None, Some(true))
                }
            }
        }
        _ => Err(error(-32602, "Unknown tool")),
    }
}

#[cfg(feature = "byok")]
fn format_status_host_hint(status: &crate::daemon::DaemonStatus) -> String {
    let mut parts = Vec::new();
    if let Some(kind) = status.host_kind.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("host_kind={kind}"));
    }
    if let Some(inst) = status.instance.as_ref() {
        parts.push(format!("pid={}", inst.pid));
    }
    if let Some(ver) = status.build_version.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("version={ver}"));
    }
    if let Some(exe) = status.host_exe.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("exe={exe}"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

#[cfg(feature = "byok")]
async fn classify_operator_io_error(
    ipc: &dyn DaemonIpc,
    io_err: &std::io::Error,
    require_v2: bool,
    is_write: bool,
) -> (String, String, bool) {
    match ipc.status().await {
        Ok(IpcResponse::Status(status)) => {
            let hint = format_status_host_hint(&status);
            let has_v1 = status.operator_version == Some(crate::daemon::OPERATOR_PROTOCOL_VERSION);
            let has_any = has_v1 || !status.operator_versions.is_empty();
            if !has_any {
                return (
                    "operator_unavailable".to_owned(),
                    format!(
                        "connected resident service{hint} does not advertise Operator protocol; upgrade and restart the running host"
                    ),
                    true,
                );
            }
            if require_v2 && !status.operator_versions.contains(&2) {
                return (
                    "operator_v2_unsupported".to_owned(),
                    format!(
                        "connected resident service{hint} only advertises Operator v1 and does not support Operator protocol v2; upgrade and restart the running host"
                    ),
                    true,
                );
            }
            if is_write {
                ("admission_unknown".to_owned(), io_err.to_string(), false)
            } else {
                ("service_unavailable".to_owned(), io_err.to_string(), true)
            }
        }
        Ok(_) | Err(_) => {
            // Daemon is unreachable / exited. For mutating writes, only mark `admitted: false`
            // when connection failed before reaching the pipe (NotFound / ConnectionRefused);
            // mid-flight disconnects stay `admission_unknown` so callers inspect before retrying.
            let pre_connect = matches!(
                io_err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            );
            if is_write && !pre_connect {
                (
                    "admission_unknown".to_owned(),
                    format!("resident daemon disconnected while processing request ({io_err})"),
                    false,
                )
            } else {
                (
                    "service_unavailable".to_owned(),
                    format!("resident daemon unreachable ({io_err})"),
                    true,
                )
            }
        }
    }
}

#[cfg(feature = "byok")]
async fn reclassify_operator_protocol_error(
    ipc: &dyn DaemonIpc,
    code: &str,
    message: &str,
    require_v2: bool,
) -> (String, String) {
    if !matches!(
        code,
        "protocol_mismatch" | "unknown_request" | "unsupported_request"
    ) {
        return (code.to_owned(), message.to_owned());
    }
    if let Ok(IpcResponse::Status(status)) = ipc.status().await {
        let hint = format_status_host_hint(&status);
        let has_v1 = status.operator_version == Some(crate::daemon::OPERATOR_PROTOCOL_VERSION);
        let has_any = has_v1 || !status.operator_versions.is_empty();
        if !has_any {
            return (
                "operator_unavailable".to_owned(),
                format!(
                    "connected resident service{hint} does not advertise Operator protocol; upgrade and restart the running host"
                ),
            );
        }
        if require_v2 && !status.operator_versions.contains(&2) {
            return (
                "operator_v2_unsupported".to_owned(),
                format!(
                    "connected resident service{hint} only advertises Operator v1 and does not support Operator protocol v2; upgrade and restart the running host"
                ),
            );
        }
    }
    if require_v2 {
        (
            "operator_v2_unsupported".to_owned(),
            "connected resident service does not support Operator protocol v2; upgrade and restart the running host".to_owned(),
        )
    } else {
        (
            "operator_unavailable".to_owned(),
            "connected resident service does not support Operator protocol; upgrade and restart the running host".to_owned(),
        )
    }
}

/// Remove JSON Schema `format: uint*` annotations that MCP hosts reject
/// (donor donors/computer-use-linux/src/server.rs:384-408).
pub(crate) fn sanitize_unsigned_integer_formats(value: &mut Value) {
    let Value::Object(object) = value else {
        return;
    };

    let has_unsigned_format = matches!(
        object.get("format").and_then(Value::as_str),
        Some("uint" | "uint8" | "uint16" | "uint32" | "uint64" | "usize")
    );
    if has_unsigned_format {
        object.remove("format");
    }

    for nested in object.values_mut() {
        match nested {
            Value::Object(_) => sanitize_unsigned_integer_formats(nested),
            Value::Array(items) => {
                for item in items {
                    sanitize_unsigned_integer_formats(item);
                }
            }
            _ => {}
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Act {
    envelope: Option<Envelope>,
    action: Option<Action>,
    update: Option<Update>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Annotate {
    envelope: Option<Envelope>,
    base_revision: Option<u64>,
    shapes: Vec<OverlayShape>,
}

fn params<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, Value> {
    serde_json::from_value(value).map_err(|err| error(-32602, err.to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observe {
    monitor_id: Option<String>,
    max_size: Option<(u32, u32)>,
    roi: Option<Rect>,
    since_observation_id: Option<u64>,
}

fn capture_params(args: Value) -> Result<Observe, Value> {
    // An explicit null selector must never silently widen a capture.
    if args
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(error(-32602, "Omit unused capture options instead of passing null"));
    }
    let request: Observe = params(args)?;
    if request.monitor_id.as_ref().is_some_and(|id| id.trim().is_empty())
        || matches!(request.max_size, Some((0, _) | (_, 0)))
        || request.roi.is_some_and(|roi| roi.width == 0 || roi.height == 0)
    {
        return Err(error(-32602, "Invalid capture region or size"));
    }
    Ok(request)
}

fn envelope(status: &ControlStatus) -> Envelope {
    Envelope {
        session_id: status.session_id.clone(),
        generation_id: status.generation_id,
        scene_revision: status.scene_revision,
        command_id: format!("mcp-{}", status.next_seq),
        seq: status.next_seq,
        observation_id: status.observation_id,
    }
}

pub(crate) async fn call(host: &dyn Host, request: Value, last: &mut Option<SentView>) -> Result<Value, Value> {
    let shared = std::sync::Mutex::new(last.take());
    let res = call_with_shared_view(host, request, &shared).await;
    *last = shared.into_inner().unwrap_or_else(|e| e.into_inner());
    res
}

/// Concurrent-safe MCP tool entry point backed by a short synchronous `Mutex`
/// over the per-connection `SentView` (never held across `.await`).
///
/// Updates `last` monotonically by `observation_id` so concurrent independent
/// `desktop_observe` calls never block one another and a late-finishing older
/// observation never overwrites a newer view.
pub(crate) async fn call_with_shared_view(
    host: &dyn Host,
    request: Value,
    last: &std::sync::Mutex<Option<SentView>>,
) -> Result<Value, Value> {
    let name = request["name"]
        .as_str()
        .ok_or_else(|| error(-32602, "Expected a tool name"))?;
    let args = request.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return Err(error(-32602, "Expected an arguments object"));
    }
    match name {
        "session_status" | "session_stop" | "session_resume" => {
            if args != json!({}) {
                return Err(error(-32602, "This tool takes no arguments"));
            }
            if name == "session_stop" {
                host.stop().await.map_err(host_error)?;
            }
            let status = host.status().await.map_err(host_error)?;
            // Never send a local Resume command. A physical stop can arrive
            // even between reading the state and queuing such a command.
            if name == "session_resume" && control::blocked(status.state) {
                return Err(blocked(status.state));
            }
            return Ok(tool_result(json!(status), false));
        }
        "desktop_observe" | "desktop_act" | "overlay_annotate" => {}
        _ => return Err(error(-32602, "Unknown tool")),
    }

    let status = host.status().await.map_err(host_error)?;
    // H6: Read-only `desktop_observe` is always permitted in Paused/Terminated/Editing/Reviewing
    // states; mutating `desktop_act` and `overlay_annotate` remain blocked.
    if name != "desktop_observe" && control::blocked(status.state) {
        return Err(blocked(status.state));
    }
    let implicit = || {
        let mut header = envelope(&status);
        let guard = last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(view) = guard.as_ref()
            && view.session_id == status.session_id
            && view.generation_id == status.generation_id
        {
            header.observation_id = Some(view.id);
        }
        header
    };
    let (header, update) = match name {
        "desktop_observe" => {
            let request = capture_params(args)?;
            let capture = CaptureRequest {
                monitor_id: request.monitor_id.clone(),
                max_size: request.max_size,
            };
            let since = {
                let guard = last.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .as_ref()
                    .filter(|view| {
                        view.session_id == status.session_id
                            && view.generation_id == status.generation_id
                            && request.since_observation_id == Some(view.id)
                            && status.observation_id == Some(view.id)
                    })
                    .and_then(|view| view.token.clone())
            };
            let mut header = envelope(&status);
            return match host
                .observe_since(capture, request.roi, since)
                .await
                .map_err(host_error)?
            {
                ObserveResult::Full(obs) => {
                    let (value, sent_view) =
                        screenshot_encoded_detached(host, &status, header, obs, request).await?;
                    let mut guard = last.lock().unwrap_or_else(|e| e.into_inner());
                    let should_update = guard.as_ref().is_none_or(|prev| {
                        (prev.session_id.as_str(), prev.generation_id)
                            != (sent_view.session_id.as_str(), sent_view.generation_id)
                            || sent_view.id >= prev.id
                    });
                    if should_update {
                        *guard = Some(sent_view);
                    }
                    Ok(value)
                }
                ObserveResult::Unchanged { observation_id, .. } => {
                    let after = host.status().await.map_err(host_error)?;
                    if after.session_id != status.session_id
                        || after.generation_id != status.generation_id
                    {
                        return Err(blocked(after.state));
                    }
                    {
                        let mut guard = last.lock().unwrap_or_else(|e| e.into_inner());
                        let view = guard
                            .as_mut()
                            .ok_or_else(|| error(-32603, "Missing comparison token"))?;
                        if view.session_id == after.session_id
                            && view.generation_id == after.generation_id
                            && observation_id >= view.id
                        {
                            view.id = observation_id;
                        }
                    }
                    header.observation_id = Some(observation_id);
                    Ok(tool_result(
                        json!({"status":"unchanged","observation_id":observation_id,"envelope":header}),
                        false,
                    ))
                }
            };
        }
        "desktop_act" => {
            let act: Act = params(args)?;
            let update = match (act.action, act.update) {
                (Some(action), None) => Update::Ready(action),
                (None, Some(update @ (Update::Ready(_) | Update::SemanticAction { .. } | Update::Block(_)))) => update,
                _ => return Err(error(-32602, "Provide one action or semantic update")),
            };
            (act.envelope.unwrap_or_else(implicit), update)
        }
        _ => {
            let annotation: Annotate = params(args)?;
            let header = annotation.envelope.unwrap_or_else(implicit);
            let base_revision = annotation.base_revision.unwrap_or(header.scene_revision);
            (
                header,
                Update::SceneDelta {
                    base_revision,
                    changes: annotation.shapes,
                },
            )
        }
    };
    let outcome = host
        .submit(Some(GrantOwner::Mcp), header, update)
        .await
        .map_err(host_error)?;
    submission_result(outcome)
}

fn submission_result(outcome: SubmissionOutcome) -> Result<Value, Value> {
    let data = match outcome {
        SubmissionOutcome::Applied { receipt, verification } => {
            let mut data = match verification {
                Assessment::NotRequested => json!({"status":"executed"}),
                Assessment::Evidence(verdict) => {
                    json!({"status":"verified", "verdict":verdict, "elapsed_ms":receipt.execution_ms})
                }
                Assessment::Unavailable(reason) => {
                    json!({"status":"applied_unverified","reason":reason,"retryable":false})
                }
            };
            data["observation_id"] = json!(receipt.observation_id);
            data["timings"] = json!({
                "queued_ms":receipt.queued_ms,
                "grounding_ms":receipt.grounding_ms,
                "execution_ms":receipt.execution_ms
            });
            data
        }
        SubmissionOutcome::Planned(plan) => {
            let mut data = json!(plan);
            data["status"] = json!("planned");
            data["executed"] = json!(false);
            data
        }
        SubmissionOutcome::Block(outcome) => {
            let mut data = json!({"status":"block", "outcome":outcome});
            if matches!(outcome, control::BlockOutcome::Planned { .. }) {
                data["executed"] = json!(false);
            }
            return Ok(tool_result(
                data,
                matches!(outcome, control::BlockOutcome::Aborted { .. }),
            ));
        }
        SubmissionOutcome::Reviewing(ReviewId(id)) => json!({
            "status":"reviewing","review_id":id,"reason":"Awaiting confirmation on the desktop"
        }),
        SubmissionOutcome::Rejected(rejection) => {
            return match rejection {
                Rejection::Busy(owner) => Err(host_error(HostError::Busy(owner))),
                Rejection::Blocked(state) => Err(blocked(state)),
                Rejection::Nack {
                    reason,
                    current_generation,
                    current_revision,
                } => Ok(tool_result(
                    json!({"status":"nack","reason":reason,"current_generation":current_generation,"current_revision":current_revision}),
                    true,
                )),
                Rejection::Failed(reason) => Ok(tool_result(json!({"status":"failed","reason":reason}), true)),
                Rejection::Invalid(message) => Err(error(-32602, message)),
            };
        }
    };
    Ok(tool_result(data, false))
}

/// One successfully returned viewport per transport. Never retain a screenshot
/// or borrow the model's or a confirmation prompt's observation history.
#[derive(Clone)]
pub(crate) struct SentView {
    pub(crate) id: u64,
    session_id: String,
    generation_id: u64,
    token: Option<ObserveToken>,
}

async fn screenshot_encoded_detached(
    host: &dyn Host,
    before: &ControlStatus,
    mut header: Envelope,
    mut observation: HostObservation,
    request: Observe,
) -> Result<(Value, SentView), Value> {
    let id = observation.observation_id;
    let bounds = observation.bounds;
    let token = observation.take_observe_token();
    let monitor_id = token.as_ref().and_then(|t| t.monitor_id.clone()).or(request.monitor_id);
    let image = observation.image;
    let ((width, height), data) = tokio::task::spawn_blocking(move || {
        let dimensions = ImageReader::with_format(std::io::Cursor::new(&image), ImageFormat::Jpeg).into_dimensions()?;
        Ok::<_, image::ImageError>((dimensions, STANDARD.encode(image)))
    })
    .await
    .map_err(|_| error(-32603, "Image encoder unavailable"))?
    .map_err(|err| error(-32603, err.to_string()))?;
    // Reject only if a genuine session reset occurred mid-capture; read-only
    // observations remain valid across Paused / Terminated / Editing states (H6).
    let after = host.status().await.map_err(host_error)?;
    if after.session_id != before.session_id
        || after.generation_id != before.generation_id
    {
        return Err(blocked(after.state));
    }
    header.observation_id = Some(id);
    let sent_view = SentView {
        id,
        session_id: after.session_id,
        generation_id: after.generation_id,
        token,
    };
    let meta = json!({
        "monitor_id": monitor_id,
        "max_size": request.max_size,
        "roi": request.roi,
        "bounds": bounds,
        "monitors": observation.monitors,
        "active_window": observation.active_window,
        "pointer": observation.pointer,
        "width": width,
        "height": height,
        "observation_id": id,
        "envelope": header,
    });
    // Clients such as Codex CLI drop the sibling image if structuredContent is present.
    Ok((
        json!({
            "content": [
                {"type": "text", "text": meta.to_string()},
                {"type": "image", "mimeType": "image/jpeg", "data": data},
            ],
            "isError": false,
        }),
        sent_view,
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::control::SessionState;

    fn contains_key(value: &Value, needle: &str) -> bool {
        match value {
            Value::Object(map) => map.contains_key(needle) || map.values().any(|entry| contains_key(entry, needle)),
            Value::Array(items) => items.iter().any(|entry| contains_key(entry, needle)),
            _ => false,
        }
    }

    #[test]
    fn tool_schemas_avoid_one_of_and_keep_action_wire_compatibility() {
        let list = tools();
        assert!(!contains_key(&list, "oneOf"));
        let act = list
            .as_array()
            .expect("tools must be an array")
            .iter()
            .find(|tool| tool["name"] == "desktop_act")
            .expect("desktop_act tool must exist");
        let action = &act["inputSchema"]["properties"]["action"];
        assert_eq!(action["type"], "object");
        let props = action["properties"]
            .as_object()
            .expect("action properties must be an object");
        for key in [
            "text", "key", "click", "move", "drag", "scroll", "inspect", "wait", "circle", "box", "arrow", "label",
        ] {
            assert!(props.contains_key(key), "missing action schema key {key}");
        }
        assert_eq!(props["click"]["properties"]["button"]["type"], "string");
        assert!(
            params::<Act>(json!({
                "action": {
                    "click": {
                        "target": {"point": {"x": 0.5, "y": 0.5}},
                        "button": "left",
                        "count": 1
                    }
                }
            }))
            .is_ok()
        );
        assert!(
            params::<Act>(json!({
                "action": {
                    "circle": {"center": {"x": 0.25, "y": 0.25}, "radius_px": 10.0}
                }
            }))
            .is_ok()
        );
        assert!(params::<Act>(json!({"action": "stop"})).is_ok());
        assert!(params::<Act>(json!({"action": "clear"})).is_ok());
    }

    #[test]
    fn capture_arguments_preserve_monitor_and_resolution() {
        let capture = capture_params(json!({"monitor_id":"right", "max_size":[640, 360]})).expect("capture");
        assert_eq!(capture.monitor_id.as_deref(), Some("right"));
        assert_eq!(capture.max_size, Some((640, 360)));
    }

    #[test]
    fn semantic_update_accepts_the_frozen_wire_format_and_rejects_a_remote_confirmation() {
        let update = json!({"semantic_action":{
            "intent":"focus_window", "target":"Notes", "expected_effect":"Notes has focus"
        }});
        let args: Act = params(json!({"update":update})).expect("semantic update");
        assert!(matches!(args.update, Some(Update::SemanticAction { target, .. }) if target == "Notes"));
        assert!(params::<Act>(json!({"update":update, "confirm":true})).is_err());
    }

    #[test]
    fn sanitize_unsigned_integer_formats_removes_only_unsigned_formats() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "seq": {"type": "integer", "format": "uint64", "minimum": 0},
                "nested": {
                    "items": [
                        {"type": "integer", "format": "uint32"},
                        {"type": "integer", "format": "int64"},
                        {"type": "string", "format": "date-time"}
                    ]
                }
            }
        });
        sanitize_unsigned_integer_formats(&mut schema);
        assert!(schema["properties"]["seq"].get("format").is_none());
        assert_eq!(schema["properties"]["seq"]["minimum"], 0);
        let items = schema["properties"]["nested"]["items"].as_array().expect("items array");
        assert!(items[0].get("format").is_none());
        assert_eq!(items[1]["format"], "int64");
        assert_eq!(items[2]["format"], "date-time");
    }

    fn tiny_jpeg() -> Vec<u8> {
        let mut out = Vec::new();
        let frame = image::RgbaImage::new(2, 2);
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
            .encode_image(&frame)
            .expect("encode tiny jpeg");
        out
    }

    struct RetiredDuringObserve {
        state: Mutex<SessionState>,
        generation: Mutex<u64>,
        retire_during_observe: bool,
    }

    impl RetiredDuringObserve {
        fn new(retire_during_observe: bool) -> Self {
            Self {
                state: Mutex::new(SessionState::Ready),
                generation: Mutex::new(1),
                retire_during_observe,
            }
        }
    }

    impl Host for RetiredDuringObserve {
        fn status(&self) -> futures::future::BoxFuture<'_, Result<ControlStatus, HostError>> {
            let status = ControlStatus {
                state: *self.state.lock().expect("state lock"),
                session_id: "test-session".into(),
                generation_id: *self.generation.lock().expect("generation lock"),
                scene_revision: 0,
                observation_id: Some(1),
                next_seq: 1,
                review_id: None,
                execution_epoch: crate::control::ExecutionEpoch(1),
                grant_owner: None,
            };
            Box::pin(async move { Ok(status) })
        }

        fn observe(
            &self,
            _request: CaptureRequest,
            _roi: Option<Rect>,
        ) -> futures::future::BoxFuture<'_, Result<HostObservation, HostError>> {
            Box::pin(async move {
                if self.retire_during_observe {
                    *self.state.lock().expect("state lock") = SessionState::Terminated;
                } else {
                    *self.generation.lock().expect("generation lock") = 2;
                }
                Ok(HostObservation {
                    observation_id: 9,
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 2,
                        height: 2,
                    },
                    image: tiny_jpeg(),
                    monitors: Vec::new(),
                    active_window: None,
                    pointer: None,
                })
            })
        }

        fn submit(
            &self,
            _owner: Option<GrantOwner>,
            _envelope: Envelope,
            _update: Update,
        ) -> futures::future::BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
            Box::pin(async { Err(HostError::Unavailable("submit unused".into())) })
        }

        fn pause(&self) -> futures::future::BoxFuture<'_, Result<(), HostError>> {
            Box::pin(async { Ok(()) })
        }

        fn resume(&self) -> futures::future::BoxFuture<'_, Result<(), HostError>> {
            Box::pin(async { Ok(()) })
        }

        fn stop(&self) -> futures::future::BoxFuture<'_, Result<(), HostError>> {
            Box::pin(async { Ok(()) })
        }

        fn reset_session(&self) -> futures::future::BoxFuture<'_, Result<crate::control::SessionResetOutcome, HostError>> {
            Box::pin(async { Err(HostError::Unavailable("reset unused".into())) })
        }
    }

    #[tokio::test]
    async fn observe_remains_readable_when_paused_or_terminated_during_capture() {
        // H6: Passive read-only `desktop_observe` stays allowed when the session is
        // Paused or Terminated (same session/generation); only writes are blocked.
        let host = RetiredDuringObserve::new(true);
        let mut last = None;
        let ok = call(
            &host,
            json!({"name": "desktop_observe", "arguments": {}}),
            &mut last,
        )
        .await
        .expect("paused/terminated session must still allow read-only desktop_observe");
        assert_eq!(ok["isError"], false);
        assert!(last.is_some(), "valid passive observation must be returned");

        // Starting directly in Paused state also succeeds for read-only observe.
        *host.state.lock().unwrap() = SessionState::Paused;
        let ok_paused = call(
            &host,
            json!({"name": "desktop_observe", "arguments": {}}),
            &mut last,
        )
        .await
        .expect("paused session must allow read-only desktop_observe");
        assert_eq!(ok_paused["isError"], false);
    }

    #[tokio::test]
    async fn observe_discards_the_image_when_the_generation_changes_during_capture() {
        let host = RetiredDuringObserve::new(false);
        let mut last = None;
        let error = call(
            &host,
            json!({"name": "desktop_observe", "arguments": {}}),
            &mut last,
        )
        .await
        .expect_err("changed generation must discard the image");
        assert_eq!(error["code"], -32001);
        assert!(last.is_none(), "last_view must not be updated by a discarded frame");
    }

    struct EpochSwitchHost {
        session_id: Mutex<String>,
        generation_id: Mutex<u64>,
        next_obs_id: Mutex<u64>,
        submitted_envelopes: Mutex<Vec<Envelope>>,
    }

    impl EpochSwitchHost {
        fn new(session_id: &str, generation_id: u64, next_obs_id: u64) -> Self {
            Self {
                session_id: Mutex::new(session_id.to_owned()),
                generation_id: Mutex::new(generation_id),
                next_obs_id: Mutex::new(next_obs_id),
                submitted_envelopes: Mutex::new(Vec::new()),
            }
        }
    }

    impl Host for EpochSwitchHost {
        fn status(&self) -> futures::future::BoxFuture<'_, Result<ControlStatus, HostError>> {
            let status = ControlStatus {
                state: SessionState::Ready,
                session_id: self.session_id.lock().unwrap().clone(),
                generation_id: *self.generation_id.lock().unwrap(),
                scene_revision: 0,
                observation_id: None,
                next_seq: 1,
                review_id: None,
                execution_epoch: crate::control::ExecutionEpoch(1),
                grant_owner: None,
            };
            Box::pin(async move { Ok(status) })
        }

        fn observe(
            &self,
            _request: CaptureRequest,
            _roi: Option<Rect>,
        ) -> futures::future::BoxFuture<'_, Result<HostObservation, HostError>> {
            let obs_id = *self.next_obs_id.lock().unwrap();
            Box::pin(async move {
                Ok(HostObservation {
                    observation_id: obs_id,
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 2,
                        height: 2,
                    },
                    image: tiny_jpeg(),
                    monitors: Vec::new(),
                    active_window: None,
                    pointer: None,
                })
            })
        }

        fn submit(
            &self,
            _owner: Option<GrantOwner>,
            envelope: Envelope,
            _update: Update,
        ) -> futures::future::BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
            self.submitted_envelopes.lock().unwrap().push(envelope.clone());
            Box::pin(async move {
                Ok(SubmissionOutcome::Applied {
                    receipt: crate::host::ExecutionReceipt {
                        observation_id: envelope.observation_id.unwrap_or(0),
                        queued_ms: 0,
                        grounding_ms: None,
                        execution_ms: 0,
                    },
                    verification: Assessment::NotRequested,
                })
            })
        }

        fn pause(&self) -> futures::future::BoxFuture<'_, Result<(), HostError>> {
            Box::pin(async { Ok(()) })
        }

        fn resume(&self) -> futures::future::BoxFuture<'_, Result<(), HostError>> {
            Box::pin(async { Ok(()) })
        }

        fn stop(&self) -> futures::future::BoxFuture<'_, Result<(), HostError>> {
            Box::pin(async { Ok(()) })
        }

        fn reset_session(
            &self,
        ) -> futures::future::BoxFuture<'_, Result<crate::control::SessionResetOutcome, HostError>>
        {
            Box::pin(async { Err(HostError::Unavailable("reset unused".into())) })
        }
    }

    #[tokio::test]
    async fn sent_view_replaces_on_session_or_generation_change_and_implicit_checks_epoch() {
        let host = EpochSwitchHost::new("session-old", 1, 10);
        let shared = Mutex::new(None);

        // 1. Seed `last` with id=10 on (session-old, gen=1).
        call_with_shared_view(
            &host,
            json!({"name": "desktop_observe", "arguments": {}}),
            &shared,
        )
        .await
        .expect("initial observe");
        assert_eq!(shared.lock().unwrap().as_ref().map(|v| v.id), Some(10));

        // 2. Late older frame (id=5) in the SAME (session-old, gen=1) must NOT overwrite id=10.
        *host.next_obs_id.lock().unwrap() = 5;
        call_with_shared_view(
            &host,
            json!({"name": "desktop_observe", "arguments": {}}),
            &shared,
        )
        .await
        .expect("same-gen late observe");
        assert_eq!(shared.lock().unwrap().as_ref().map(|v| v.id), Some(10));

        // 3. Before observing in a new session, implicit envelope must NOT reuse stale id=10.
        *host.session_id.lock().unwrap() = "session-new".into();
        call_with_shared_view(
            &host,
            json!({"name": "desktop_act", "arguments": {"action": {"wait": {"secs": 0, "nanos": 1}}}}),
            &shared,
        )
        .await
        .expect("act before new-session observe");
        assert_eq!(
            host.submitted_envelopes.lock().unwrap().last().unwrap().observation_id,
            None,
            "implicit envelope must not inject stale observation_id from previous session"
        );

        // 4. New session restarts observation_id at 1 (<= prev 10): MUST replace `last` and feed implicit.
        *host.next_obs_id.lock().unwrap() = 1;
        call_with_shared_view(
            &host,
            json!({"name": "desktop_observe", "arguments": {}}),
            &shared,
        )
        .await
        .expect("new-session observe id=1");
        assert_eq!(shared.lock().unwrap().as_ref().map(|v| v.id), Some(1));

        call_with_shared_view(
            &host,
            json!({"name": "desktop_act", "arguments": {"action": {"wait": {"secs": 0, "nanos": 1}}}}),
            &shared,
        )
        .await
        .expect("act after new-session observe");
        assert_eq!(
            host.submitted_envelopes.lock().unwrap().last().unwrap().observation_id,
            Some(1),
            "implicit envelope must use new session's observation_id=1, not stale 10"
        );

        // 5. Same session with bumped generation_id also resets monotonic baseline (id=1 after id=10).
        *host.next_obs_id.lock().unwrap() = 10;
        call_with_shared_view(
            &host,
            json!({"name": "desktop_observe", "arguments": {}}),
            &shared,
        )
        .await
        .expect("observe id=10 in gen=1");
        assert_eq!(shared.lock().unwrap().as_ref().map(|v| v.id), Some(10));

        *host.generation_id.lock().unwrap() = 2;
        *host.next_obs_id.lock().unwrap() = 1;
        call_with_shared_view(
            &host,
            json!({"name": "desktop_observe", "arguments": {}}),
            &shared,
        )
        .await
        .expect("observe id=1 in gen=2");
        assert_eq!(shared.lock().unwrap().as_ref().map(|v| v.id), Some(1));
        call_with_shared_view(
            &host,
            json!({"name": "desktop_act", "arguments": {"action": {"wait": {"secs": 0, "nanos": 1}}}}),
            &shared,
        )
        .await
        .expect("act in gen=2");
        assert_eq!(
            host.submitted_envelopes.lock().unwrap().last().unwrap().observation_id,
            Some(1)
        );
    }

    #[test]
    fn v2_operator_control_routes_discover_and_status_with_task_id() {
        assert!(is_v2_operator_control_args(&json!({"op": "discover"})));
        assert!(is_v2_operator_control_args(&json!({"op": "status", "task_id": "00000000-0000-0000-0000-000000000001"})));
        assert!(is_v2_operator_control_args(&json!({"op": "status", "session_id": "00000000-0000-0000-0000-000000000001"})));
        assert!(is_v2_operator_control_args(&json!({"op": "status", "submission_id": "00000000-0000-0000-0000-000000000001"})));
        assert!(is_v2_operator_control_args(&json!({"op": "status", "active": true})));
        assert!(is_v2_operator_control_args(&json!({"op": "list"})));
        assert!(!is_v2_operator_control_args(&json!({"op": "status"})));
        assert!(!is_v2_operator_control_args(&json!({"op": "steer"})));
    }

    #[cfg(feature = "byok")]
    #[tokio::test]
    async fn r4_03_mcp_operator_run_uncertain_steer_does_not_report_admitted_false() {
        struct StubDaemonIpc {
            code: &'static str,
            message: &'static str,
        }

        impl DaemonIpc for StubDaemonIpc {
            fn request(
                &self,
                _req: IpcRequest,
            ) -> futures::future::BoxFuture<'_, Result<IpcResponse, std::io::Error>> {
                let code = self.code.to_owned();
                let message = self.message.to_owned();
                Box::pin(async move { Ok(IpcResponse::Error { code, message }) })
            }
        }

        let sid = Uuid::new_v4();
        let sub_id = Uuid::new_v4();
        let steer_args = json!({
            "session_id": sid.to_string(),
            "submission_id": sub_id.to_string(),
            "message": "change target",
            "delivery_mode": "steer",
        });

        let uncertain_ipc = StubDaemonIpc {
            code: "steer_timeout",
            message: "timed out awaiting ack",
        };
        let uncertain_res = call_operator_tool(&uncertain_ipc, "operator_run", steer_args.clone())
            .await
            .expect("tool returns structured error");
        let uncertain_payload: Value = serde_json::from_str(
            uncertain_res["content"][0]["text"].as_str().expect("json text"),
        )
        .unwrap();
        assert_eq!(uncertain_payload["error"], "steer_timeout");
        assert_eq!(
            uncertain_payload.get("admitted"),
            None,
            "R4-03: uncertain steer_timeout must NOT report admitted=false"
        );
        assert_eq!(uncertain_payload["submission_id"], sub_id.to_string());

        let rejected_ipc = StubDaemonIpc {
            code: "steer_queue_full",
            message: "mailbox full before delivery",
        };
        let rejected_res = call_operator_tool(&rejected_ipc, "operator_run", steer_args)
            .await
            .expect("tool returns structured error");
        let rejected_payload: Value = serde_json::from_str(
            rejected_res["content"][0]["text"].as_str().expect("json text"),
        )
        .unwrap();
        assert_eq!(rejected_payload["error"], "steer_queue_full");
        assert_eq!(
            rejected_payload["admitted"], false,
            "explicit pre-delivery rejection must report admitted=false"
        );
    }
}
