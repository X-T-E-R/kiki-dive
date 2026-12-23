//! Tool schemas and implementations for the stdio MCP surface.
//!
//! Ported from src/mcp.rs:197-613; `sanitize_unsigned_integer_formats` is
//! ported from upstream computer-use-linux src/server.rs:384-408 and the tool
//! result helpers live in `super::response`.

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    control::{self, Action, ControlStatus, Envelope, Update},
    daemon::GrantOwner,
    desktop::{CaptureRequest, Rect},
    host::{
        Assessment, Host, HostError, HostObservation, ObserveResult, ObserveToken, Rejection, ReviewId,
        SubmissionOutcome,
    },
    overlay::OverlayShape,
};

use super::response::{blocked, error, host_error, tool_result};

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

/// Remove JSON Schema `format: uint*` annotations that MCP hosts reject
/// (upstream computer-use-linux src/server.rs:384-408).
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
    if control::blocked(status.state) {
        return Err(blocked(status.state));
    }
    let implicit = || {
        let mut header = envelope(&status);
        if let Some(view) = last.as_ref() {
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
            let since = last
                .as_ref()
                .filter(|view| request.since_observation_id == Some(view.id) && status.observation_id == Some(view.id))
                .and_then(|view| view.token.clone());
            let mut header = envelope(&status);
            return match host
                .observe_since(capture, request.roi, since)
                .await
                .map_err(host_error)?
            {
                ObserveResult::Full(obs) => screenshot_encoded(host, &status, header, obs, request, last).await,
                ObserveResult::Unchanged { observation_id, .. } => {
                    let after = host.status().await.map_err(host_error)?;
                    if control::blocked(after.state)
                        || after.session_id != status.session_id
                        || after.generation_id != status.generation_id
                    {
                        return Err(blocked(after.state));
                    }
                    let view = last.as_mut().ok_or_else(|| error(-32603, "Missing comparison token"))?;
                    view.id = observation_id;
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
pub(crate) struct SentView {
    pub(crate) id: u64,
    token: Option<ObserveToken>,
}

async fn screenshot_encoded(
    host: &dyn Host,
    before: &ControlStatus,
    mut header: Envelope,
    mut observation: HostObservation,
    request: Observe,
    last: &mut Option<SentView>,
) -> Result<Value, Value> {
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
    // Double defense: a stop/cancel that landed while the frame was captured
    // or encoded must discard the image and leave `last_view` untouched.
    let after = host.status().await.map_err(host_error)?;
    if control::blocked(after.state)
        || after.session_id != before.session_id
        || after.generation_id != before.generation_id
    {
        return Err(blocked(after.state));
    }
    header.observation_id = Some(id);
    *last = Some(SentView { id, token });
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
    Ok(json!({
        "content": [
            {"type": "text", "text": meta.to_string()},
            {"type": "image", "mimeType": "image/jpeg", "data": data},
        ],
        "isError": false,
    }))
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
    async fn observe_discards_the_image_when_the_session_retires_during_capture() {
        let host = RetiredDuringObserve::new(true);
        let mut last = None;
        let error = call(
            &host,
            json!({"name": "desktop_observe", "arguments": {}}),
            &mut last,
        )
        .await
        .expect_err("retired session must discard the image");
        assert_eq!(error["code"], -32001);
        assert_eq!(error["data"]["state"], "terminated");
        assert!(last.is_none(), "last_view must not be updated by a discarded frame");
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
}
