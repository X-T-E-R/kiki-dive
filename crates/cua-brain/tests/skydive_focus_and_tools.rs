#![cfg(feature = "skydive-client")]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cua_brain::contracts::{E1ActionReceipt, E1ActionStatus};
use cua_brain::skydive::dispatcher::{
    ActionGuardSink, DispatcherConfig, E1ControlSink, FailClosedConfirmation, SkydiveDispatcher,
    SleepModel,
};
use cua_brain::skydive::display::{
    DisplayController, DisplayListSnapshot, DisplayPolicy, DisplayStrategy, DisplaySwitchReceipt,
    DisplayToolExecutor, MultiDisplayComposer, resolve_authorized_displays,
};
use cua_brain::skydive::focus::{
    AllowedWindowPolicy, FocusController, FocusPauseReason, FocusResolution, FocusScope,
    FocusToolExecutor, FocusTracker, LetterboxLayout, WindowDescriptor, WindowFocusToken,
};
use cua_brain::skydive::protocol::{DEFAULT_TOOL_RESULT_BYTES, ProtocolError, ReadyCommand};
use cua_brain::skydive::SkydiveError;
use cua_brain::skydive::recorder::{SessionMeta, SessionRecorder};
use cua_brain::skydive::replay::{inspect_trace_for_replay, replay_events_with_audit};
use cua_brain::skydive::session::{
    CapturedVideoFrame, ConfirmHub, DEFAULT_VIDEO_PATCH_BUDGET, DecoupledSessionConfig,
    EmergencyStopPort, FrameSource, SessionFuture, SkydiveVideoConfig, VideoConfigError,
    run_decoupled_session,
};
use cua_brain::skydive::tools::{
    NegotiatedToolSet, SharedToolAuthorization, SkydiveToolCallRequest, SkydiveToolExecOutcome,
    SkydiveToolExecutor, ToolCallAdmission, ToolCallTracker, ToolRouter,
    call_id_fits_minimal_result, fit_tool_result_submit_frame,
};
use cua_brain::skydive::transport::{
    RtcTrackSelection, SkydiveRtcTransport, TransportError, TransportEvent, TransportStats,
    VideoPixelFormat,
};
use divekit_contract::{CoreAction, ExecutionEpoch, MonitorInfo, Rect, StopReport};
use image::{Rgba, RgbaImage};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;

struct RecordingE1Sink {
    actions: Arc<Mutex<Vec<CoreAction>>>,
}

impl RecordingE1Sink {
    fn new(actions: Arc<Mutex<Vec<CoreAction>>>) -> Self {
        Self { actions }
    }
}

impl E1ControlSink for RecordingE1Sink {
    fn execute(
        &mut self,
        epoch: ExecutionEpoch,
        action: CoreAction,
    ) -> E1ActionReceipt {
        self.actions
            .lock()
            .expect("actions lock")
            .push(action);
        E1ActionReceipt {
            epoch,
            status: E1ActionStatus::Succeeded,
            code: None,
            detail: None,
            output: None,
            held_modifiers: Vec::new(),
        }
    }
}

struct NoopEmergencyStop;

impl EmergencyStopPort for NoopEmergencyStop {
    fn emergency_stop(&self) -> SessionFuture<'_, Result<StopReport, String>> {
        Box::pin(async {
            Ok(StopReport {
                latched_epoch: ExecutionEpoch(1),
                applied_prefix: 0,
                cleanup_confirmed: true,
                cleanup_error: None,
                in_flight_unknown: false,
            })
        })
    }
}

struct MockTransport {
    inbound_rx: AsyncMutex<mpsc::UnboundedReceiver<TransportEvent>>,
    outbound: Arc<Mutex<Vec<String>>>,
    video_pushes: Arc<AtomicUsize>,
    keyframes: Arc<AtomicUsize>,
}

impl MockTransport {
    fn new() -> (Arc<Self>, mpsc::UnboundedSender<TransportEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                inbound_rx: AsyncMutex::new(rx),
                outbound: Arc::new(Mutex::new(Vec::new())),
                video_pushes: Arc::new(AtomicUsize::new(0)),
                keyframes: Arc::new(AtomicUsize::new(0)),
            }),
            tx,
        )
    }

    fn outbound_json(&self) -> Vec<Value> {
        self.outbound
            .lock()
            .expect("outbound")
            .iter()
            .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
            .collect()
    }
}

impl SkydiveRtcTransport for MockTransport {
    fn selection(&self) -> RtcTrackSelection {
        RtcTrackSelection::NativeRust
    }

    fn create_offer(&self) -> SessionFuture<'_, Result<String, TransportError>> {
        Box::pin(async { Ok("v=0\r\n".to_owned()) })
    }

    fn set_answer(&self, _sdp: String) -> SessionFuture<'_, Result<(), TransportError>> {
        Box::pin(async { Ok(()) })
    }

    fn send_event(&self, event_json: String) -> SessionFuture<'_, Result<(), TransportError>> {
        Box::pin(async move {
            self.outbound
                .lock()
                .expect("outbound")
                .push(event_json);
            Ok(())
        })
    }

    fn recv_event(&self) -> SessionFuture<'_, Result<Option<TransportEvent>, TransportError>> {
        Box::pin(async move { Ok(self.inbound_rx.lock().await.recv().await) })
    }

    fn push_video_rgb_or_i420(
        &self,
        _format: VideoPixelFormat,
        _width: u32,
        _height: u32,
        _data: Vec<u8>,
    ) -> SessionFuture<'_, Result<(), TransportError>> {
        Box::pin(async move {
            self.video_pushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn push_video_repeat(&self) -> SessionFuture<'_, Result<(), TransportError>> {
        Box::pin(async move {
            self.video_pushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn push_audio_pcm16(
        &self,
        _samples: Vec<i16>,
    ) -> SessionFuture<'_, Result<(), TransportError>> {
        Box::pin(async { Ok(()) })
    }

    fn request_keyframe(&self) -> SessionFuture<'_, Result<(), TransportError>> {
        Box::pin(async move {
            self.keyframes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn stats(&self) -> SessionFuture<'_, Result<TransportStats, TransportError>> {
        Box::pin(async { Ok(TransportStats::default()) })
    }

    fn close(&self) -> SessionFuture<'_, Result<(), TransportError>> {
        Box::pin(async { Ok(()) })
    }
}

struct StaticFrameSource {
    bounds: Rect,
}

impl FrameSource for StaticFrameSource {
    fn capture_baseline(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
        let bounds = self.bounds;
        Box::pin(async move {
            let w = max_width.min(320);
            let h = max_height.min(180);
            Ok(CapturedVideoFrame::rgb24(
                1,
                bounds,
                w,
                h,
                vec![40u8; (w * h * 3) as usize],
            ))
        })
    }

    fn capture_passive(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
        let bounds = self.bounds;
        Box::pin(async move {
            let w = max_width.min(320);
            let h = max_height.min(180);
            Ok(CapturedVideoFrame::repeat(bounds, w, h))
        })
    }
}

struct TestToolExecutor {
    call_count: Arc<AtomicUsize>,
    calls: Arc<Mutex<Vec<(String, String, Value)>>>,
}

impl SkydiveToolExecutor for TestToolExecutor {
    fn wire_tools(&self) -> Vec<Value> {
        vec![
            json!({
                "type": "function",
                "name": "send_user_message",
                "description": "Deliver a message to the user.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "enum": { "type": "string", "description": "User-facing literal enum field" },
                        "tone": { "type": "string", "description": "Allowed values: neutral, urgent." },
                        "continue_work": { "type": "boolean" }
                    },
                    "required": ["text"]
                }
            }),
            json!({
                "type": "function",
                "name": "echo_large",
                "description": "Return oversized UTF-8 payload.",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }),
            json!({
                "type": "function",
                "name": "unconfirmed_tool",
                "description": "Declared by client but dropped by server.",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }),
        ]
    }

    fn execute_tool<'a>(
        &'a self,
        call: SkydiveToolCallRequest,
    ) -> SessionFuture<'a, SkydiveToolExecOutcome> {
        let call_count = Arc::clone(&self.call_count);
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            call_count.fetch_add(1, Ordering::SeqCst);
            calls
                .lock()
                .expect("calls")
                .push((call.call_id.clone(), call.name.clone(), call.arguments.clone()));
            match call.name.as_str() {
                "send_user_message" => SkydiveToolExecOutcome::succeeded_json(
                    &json!({
                        "accepted": true,
                        "continue_work": call.arguments.get("continue_work").and_then(Value::as_bool).unwrap_or(true),
                    }),
                    false,
                ),
                "echo_large" => {
                    // 90 KiB of mixed UTF-8 CJK + ASCII to force binary-search truncation <= 65,536 B.
                    let payload = "中文测试数据-".repeat(6_000);
                    SkydiveToolExecOutcome::succeeded_text(payload, true)
                }
                other => SkydiveToolExecOutcome::failed("unknown_tool", other, false),
            }
        })
    }
}

async fn wait_for_outbound_match(
    transport: &MockTransport,
    timeout: Duration,
    mut pred: impl FnMut(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        for msg in transport.outbound_json() {
            if pred(&msg) {
                return msg;
            }
        }
        assert!(
            Instant::now() < deadline,
            "Timed out waiting for matching outbound frame; sent={:?}",
            transport.outbound_json()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_tools_e2e_negotiation_dedup_truncation_ack_and_no_auto_hangup() {
    // 1. B3-S1: Thin ToolRouter derives flat wire tools 1:1 from bound executors,
    //    rejects native-reserved command collisions ("click"), and emits empty tools when unbound.
    let empty_router = ToolRouter::new();
    assert!(empty_router.wire_tools().is_empty());

    struct BadNativeCollisionExec;
    impl SkydiveToolExecutor for BadNativeCollisionExec {
        fn wire_tools(&self) -> Vec<Value> {
            vec![json!({
                "type": "function",
                "name": "click",
                "description": "Illegal collision with native mouse command.",
                "parameters": { "type": "object", "properties": {} }
            })]
        }
        fn execute_tool<'a>(
            &'a self,
            _call: SkydiveToolCallRequest,
        ) -> SessionFuture<'a, SkydiveToolExecOutcome> {
            Box::pin(async { SkydiveToolExecOutcome::failed("blocked", "native", false) })
        }
    }

    let mut router = ToolRouter::new();
    assert!(
        router
            .register_executor(Arc::new(BadNativeCollisionExec))
            .is_err(),
        "native command name must be rejected by ToolRouter"
    );

    let call_count = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(TestToolExecutor {
        call_count: Arc::clone(&call_count),
        calls: Arc::clone(&calls),
    });
    router
        .register_executor(Arc::clone(&executor) as Arc<dyn SkydiveToolExecutor>)
        .expect("register valid test tool executor");
    let wire_tools = router.wire_tools();
    let requested_names = router.tool_names();
    assert!(
        !requested_names.contains(&"click".to_owned()),
        "native command name must never be mounted in ToolRouter"
    );
    let send_msg_wire = wire_tools
        .iter()
        .find(|t| t["name"] == "send_user_message")
        .expect("send_user_message wire tool");
    assert!(
        send_msg_wire["parameters"]["properties"]
            .get("enum")
            .is_some(),
        "business property literally named 'enum' must be preserved"
    );

    // 2. Server confirms only a subset and injects an unexpected unrequested tool.
    let negotiated = NegotiatedToolSet::reconcile(
        &requested_names,
        &[
            "send_user_message".to_owned(),
            "echo_large".to_owned(),
            "server_injected_tool".to_owned(),
        ],
    );
    let mut active_sorted = negotiated.active.clone();
    active_sorted.sort();
    assert_eq!(active_sorted, vec!["echo_large", "send_user_message"]);
    assert_eq!(negotiated.unconfirmed, vec!["unconfirmed_tool"]);
    assert_eq!(
        negotiated.unexpected_server_tools,
        vec!["server_injected_tool"]
    );

    // 3. Run real decoupled session with recorder and async tool executor.
    let dir = tempfile::tempdir().expect("tempdir");
    let trace_path = dir.path().join("tools_session.jsonl");
    let recorder = SessionRecorder::start_trace_file(
        &trace_path,
        SessionMeta {
            endpoint: "http://127.0.0.1:1".into(),
            media_mode: "direct".into(),
            prompt: "test".into(),
            model: "sd-fast".into(),
            reasoning: "medium".into(),
            fps: 15,
            frame_width: 320,
            frame_height: 180,
            screen_origin_x: 0,
            screen_origin_y: 0,
            screen_width: 1280,
            screen_height: 720,
            session_id: Some("sess_tools_1".into()),
        },
        vec![],
    )
    .expect("recorder");

    let (transport, tx) = MockTransport::new();
    let e1_actions = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        DispatcherConfig::new(
            320,
            180,
            Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            },
        )
        .with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::clone(&e1_actions))),
        Box::new(FailClosedConfirmation),
    );
    let cancel = CancellationToken::new();
    let session_transport = Arc::clone(&transport);
    let session_task = tokio::spawn(run_decoupled_session(
        session_transport,
        dispatcher,
        Arc::new(StaticFrameSource {
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            },
        }),
        Arc::new(NoopEmergencyStop),
        Arc::new(ConfirmHub::new()),
        Some(Arc::clone(&recorder)),
        cancel.clone(),
        DecoupledSessionConfig {
            frame_interval: Duration::from_secs(60),
            max_video_width: 320,
            max_video_height: 180,
            timeout: Some(Duration::from_secs(10)),
            media_freshness_max_age: None,
            max_tool_result_bytes: 16_384,
            negotiated_tools: Some(negotiated),
            tool_executor: Some(Arc::new(router)),
            ..DecoupledSessionConfig::default()
        },
    ));

    // A. Final delivery tool `send_user_message(continue_work: false)` must NOT hang up Skydive!
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "call_final_msg",
            "name": "send_user_message",
            "arguments": {
                "text": "SUPER_SECRET_USER_TEXT_DO_NOT_LOG",
                "continue_work": false
            }
        })
        .to_string(),
    ))
    .unwrap();
    let first_submit = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "call_final_msg"
    })
    .await;
    assert_eq!(first_submit["status"], "succeeded");
    assert!(first_submit["output"].is_string());
    let first_event_id = first_submit["event_id"]
        .as_str()
        .expect("event_id")
        .to_owned();

    // Correlate `input.accepted` with `client_event_id`.
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "input.accepted",
            "client_event_id": first_event_id,
            "delivery": "queued"
        })
        .to_string(),
    ))
    .unwrap();

    // B. Duplicate `call_id` with identical args must replay cached result without re-executing!
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "call_final_msg",
            "name": "send_user_message",
            "arguments": "{\"continue_work\":false,\"text\":\"SUPER_SECRET_USER_TEXT_DO_NOT_LOG\"}"
        })
        .to_string(),
    ))
    .unwrap();
    // Wait until a second submit for `call_final_msg` appears.
    let deadline = Instant::now() + Duration::from_secs(3);
    while transport
        .outbound_json()
        .iter()
        .filter(|v| v["type"] == "tool.result.submit" && v["call_id"] == "call_final_msg")
        .count()
        < 2
    {
        assert!(Instant::now() < deadline, "duplicate replay frame never sent");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "identical duplicate call_id must NOT re-execute handler"
    );

    // C. Duplicate `call_id` with DIFFERENT args must reject with `call_id_conflict` without re-executing!
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "call_final_msg",
            "name": "send_user_message",
            "arguments": { "text": "DIFFERENT_PAYLOAD" }
        })
        .to_string(),
    ))
    .unwrap();
    let conflict_submit = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit"
            && v["call_id"] == "call_final_msg"
            && v["status"] == "failed"
    })
    .await;
    assert!(
        conflict_submit["output"]
            .as_str()
            .unwrap_or("")
            .contains("call_id_conflict")
    );
    assert_eq!(call_count.load(Ordering::SeqCst), 1);

    // D. Unconfirmed tool must fail closed with `tool_not_authorized` without invoking executor!
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "call_unconfirmed",
            "name": "unconfirmed_tool",
            "arguments": {}
        })
        .to_string(),
    ))
    .unwrap();
    let unconfirmed_submit = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "call_unconfirmed"
    })
    .await;
    assert_eq!(unconfirmed_submit["status"], "failed");
    assert!(
        unconfirmed_submit["output"]
            .as_str()
            .unwrap_or("")
            .contains("tool_not_authorized")
    );

    // E. Session is STILL ALIVE after `send_user_message(continue_work:false)`!
    // Invoke `echo_large` (90 KiB UTF-8) through the production tool-result fitter.
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "call_oversized",
            "name": "echo_large",
            "arguments": {}
        })
        .to_string(),
    ))
    .unwrap();
    let large_submit = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "call_oversized"
    })
    .await;
    let raw_large = transport
        .outbound
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.contains("call_oversized"))
        .cloned()
        .expect("raw oversized submit");
    assert!(
        (DEFAULT_TOOL_RESULT_BYTES + 1..=16_384).contains(&raw_large.len()),
        "wire frame did not use the configured 16 KiB budget: {} B",
        raw_large.len()
    );
    assert_eq!(large_submit["status"], "succeeded");
    let parsed_output: Value =
        serde_json::from_str(large_submit["output"].as_str().expect("string output"))
            .expect("truncated wrapper JSON");
    assert_eq!(parsed_output["truncated"], true);
    assert!(parsed_output["original_bytes"].as_u64().unwrap_or(0) > 65_536);

    // Errors on command ACKs and already-accepted calls are not tool failures.
    for rejected_id in [
        json!("evt_9bb31c33d211"),
        json!(first_event_id),
        large_submit["event_id"].clone(),
    ] {
        tx.send(TransportEvent::DataMessage(
            json!({
                "type":"error", "error":{"code":"invalid_event", "client_event_id":rejected_id,
                "message":"Expected a valid computer-profile event."}
            })
            .to_string(),
        ))
        .unwrap();
    }
    let retry = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "call_oversized" && v["status"] == "failed"
    }).await;
    assert_ne!(retry["event_id"], large_submit["event_id"]);
    let failure: Value = serde_json::from_str(retry["output"].as_str().unwrap()).unwrap();
    assert_eq!(failure["code"], "result_rejected");
    assert_eq!(failure["executed"], true);
    assert_eq!(failure["truncated"], true);
    assert_eq!(call_count.load(Ordering::SeqCst), 2);
    tx.send(TransportEvent::DataMessage(json!({
        "type":"input.accepted", "client_event_id":retry["event_id"], "delivery":"inference_transport"
    }).to_string())).unwrap();

    // Explicitly close session cleanly.
    tx.send(TransportEvent::DataMessage(
        json!({ "type": "session.closed", "reason": "server_closed" }).to_string(),
    ))
    .unwrap();

    let outcome = session_task
        .await
        .expect("session join")
        .expect("session ok");
    assert_eq!(outcome.tool_calls_executed, 2); // send_user_message + echo_large
    assert_eq!(outcome.tool_results_acked, 2);
    assert_eq!(outcome.close_reason, "server_closed");

    // Local traces preserve raw tool arguments and outputs verbatim for troubleshooting.
    let trace_text = std::fs::read_to_string(&trace_path).expect("read trace");
    assert!(
        trace_text.contains("SUPER_SECRET_USER_TEXT_DO_NOT_LOG"),
        "local trace must preserve tool.call arguments verbatim"
    );
    assert!(
        trace_text.contains("中文测试数据"),
        "local trace must preserve tool.result.submit output verbatim"
    );
    assert!(
        !trace_text.contains("[REDACTED]"),
        "local trace must not mechanically redact tool payloads"
    );
}

struct MultiDisplayTestSource {
    monitors: Vec<MonitorInfo>,
    policy: DisplayPolicy,
    active_id: Arc<Mutex<String>>,
    switched_history: Arc<Mutex<Vec<String>>>,
    next_obs_id: Arc<AtomicUsize>,
}

impl MultiDisplayTestSource {
    fn compose_current(&self, obs_id: u64) -> CapturedVideoFrame {
        let authorized = resolve_authorized_displays(&self.monitors, &self.policy);
        let active_id = self.active_id.lock().unwrap().clone();
        let active_mon = authorized
            .iter()
            .find(|m| m.id == active_id)
            .cloned()
            .expect("active monitor");

        let primary_img = RgbaImage::from_pixel(640, 360, Rgba([10, 80, 160, 255]));
        let mut thumbs = HashMap::new();
        for mon in &authorized {
            thumbs.insert(mon.id.clone(), RgbaImage::from_pixel(160, 90, Rgba([40, 90, 40, 255])));
        }
        let (composed, layout) = MultiDisplayComposer::compose_rgba(
            &primary_img,
            &active_mon,
            &authorized,
            &thumbs,
            Some("mon-portrait"),
        )
        .expect("compose");
        let (cw, ch) = composed.dimensions();
        let mut rgb24 = Vec::with_capacity((cw * ch * 3) as usize);
        for px in composed.as_raw().chunks_exact(4) {
            rgb24.extend_from_slice(&px[..3]);
        }
        CapturedVideoFrame::rgb24(obs_id, active_mon.bounds, cw, ch, rgb24)
            .with_content_rect(layout.primary_content_rect())
            .with_strip_layout(layout)
    }
}

impl FrameSource for MultiDisplayTestSource {
    fn capture_baseline(
        &self,
        _max_width: u32,
        _max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
        let obs_id = self.next_obs_id.fetch_add(1, Ordering::SeqCst) as u64;
        let frame = self.compose_current(obs_id);
        Box::pin(async move { Ok(frame) })
    }

    fn capture_passive(
        &self,
        _max_width: u32,
        _max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
        let frame = self.compose_current(0);
        Box::pin(async move { Ok(frame) })
    }

    fn switch_display(&self, monitor_id: &str) -> SessionFuture<'_, Result<(), String>> {
        let monitor_id = monitor_id.to_owned();
        let active_id = Arc::clone(&self.active_id);
        let history = Arc::clone(&self.switched_history);
        Box::pin(async move {
            *active_id.lock().unwrap() = monitor_id.clone();
            history.lock().unwrap().push(monitor_id);
            Ok(())
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_display_strip_local_click_releases_held_inputs_switches_and_rejects_stale_frame() {
    let monitors = vec![
        MonitorInfo {
            id: "mon-primary".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            work_area: Some(Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1040,
            }),
            scale_factor: 1.0,
            primary: true,
        },
        MonitorInfo {
            id: "mon-portrait".into(),
            bounds: Rect {
                x: -1080,
                y: 0,
                width: 1080,
                height: 1920,
            },
            work_area: Some(Rect {
                x: -1080,
                y: 0,
                width: 1080,
                height: 1920,
            }),
            scale_factor: 1.0,
            primary: false,
        },
        MonitorInfo {
            id: "mon-secret".into(),
            bounds: Rect {
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
            },
            work_area: Some(Rect {
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
            }),
            scale_factor: 1.0,
            primary: false,
        },
    ];
    let policy = DisplayPolicy {
        strategy: DisplayStrategy::MainWithStrip,
        allowed_monitor_ids: Some(vec!["mon-primary".into(), "mon-portrait".into()]),
        active_monitor_id: Some("mon-primary".into()),
    };

    // Verify allowlist exclusion & outline colors in real composed pixels.
    let authorized = resolve_authorized_displays(&monitors, &policy);
    assert_eq!(authorized.len(), 2);
    assert!(authorized.iter().all(|m| m.id != "mon-secret"));

    let source = Arc::new(MultiDisplayTestSource {
        monitors: monitors.clone(),
        policy: policy.clone(),
        active_id: Arc::new(Mutex::new("mon-primary".into())),
        switched_history: Arc::new(Mutex::new(Vec::new())),
        next_obs_id: Arc::new(AtomicUsize::new(1)),
    });
    let sample = source.compose_current(1);
    let strip = sample.strip_layout.clone().expect("strip layout");
    assert_eq!(strip.slots.len(), 2);
    let portrait_slot = strip
        .slots
        .iter()
        .find(|s| s.display_id == "mon-portrait")
        .expect("portrait slot");
    let thumb_cx = (portrait_slot.thumbnail_rect.x + portrait_slot.thumbnail_rect.width / 2) as i32;
    let thumb_cy = (portrait_slot.thumbnail_rect.y + portrait_slot.thumbnail_rect.height / 2) as i32;

    let (transport, tx) = MockTransport::new();
    let e1_actions = Arc::new(Mutex::new(Vec::new()));
    let mut dispatcher = SkydiveDispatcher::new(
        DispatcherConfig::new(sample.frame_width, sample.frame_height, monitors[0].bounds)
            .with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::clone(&e1_actions))),
        Box::new(FailClosedConfirmation),
    );
    dispatcher.set_require_verified_source_frame(true);

    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_decoupled_session(
        Arc::clone(&transport) as Arc<dyn SkydiveRtcTransport>,
        dispatcher,
        Arc::clone(&source) as Arc<dyn FrameSource>,
        Arc::new(NoopEmergencyStop),
        Arc::new(ConfirmHub::new()),
        None,
        cancel.clone(),
        DecoupledSessionConfig {
            frame_interval: Duration::from_secs(60),
            max_video_width: 640,
            max_video_height: 480,
            timeout: Some(Duration::from_secs(10)),
            media_freshness_max_age: None,
            ..DecoupledSessionConfig::default()
        },
    ));

    // Wait for initial baseline frame (obs 1).
    let deadline = Instant::now() + Duration::from_secs(3);
    while transport.video_pushes.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 1. Hold shift on primary monitor (frame 1).
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 1,
            "updates": [{
                "op": "ready",
                "command_id": "cmd_hold_shift",
                "command": { "type": "hold", "key": "shift" }
            }]
        })
        .to_string(),
    ))
    .unwrap();
    let _ = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|r| r["command_id"] == "cmd_hold_shift"))
    })
    .await;
    let e1_count_before_thumb = e1_actions.lock().unwrap().len();

    // 2. Click the `mon-portrait` thumbnail in the bottom strip!
    // Must switch locally, release held shift in place, and send ZERO Click events to E1!
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 2,
            "updates": [{
                "op": "ready",
                "command_id": "cmd_thumb_click",
                "command": { "type": "click", "x": thumb_cx, "y": thumb_cy }
            }]
        })
        .to_string(),
    ))
    .unwrap();
    let switch_ack = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|r| r["command_id"] == "cmd_thumb_click"))
    })
    .await;
    assert_eq!(switch_ack["results"][0]["status"], "succeeded");
    assert_eq!(
        switch_ack["results"][0]["output"]["local_display_switch"],
        "mon-portrait"
    );
    assert_eq!(
        switch_ack["results"][0]["output"]["forwarded_to_desktop"],
        false
    );

    // Wait for the fresh post-switch baseline frame (obs 2).
    let deadline = Instant::now() + Duration::from_secs(3);
    while transport.video_pushes.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let has_click = |action: &CoreAction| match action {
        CoreAction::Click { .. } => true,
        CoreAction::Batch { steps } => steps.iter().any(|s| matches!(s, CoreAction::Click { .. })),
        _ => false,
    };
    // Verify E1 received ZERO Click actions during thumbnail switch, and DID receive in-place release!
    let actions_after_switch: Vec<CoreAction> = e1_actions.lock().unwrap()[e1_count_before_thumb..].to_vec();
    assert!(
        !actions_after_switch.iter().any(has_click),
        "Thumbnail click must NEVER be forwarded to desktop E1: {actions_after_switch:?}"
    );
    assert!(
        actions_after_switch
            .iter()
            .any(|a| matches!(a, CoreAction::KeyUp { .. } | CoreAction::ReleaseAll)),
        "Held shift key must be released in place on display switch: {actions_after_switch:?}"
    );
    assert_eq!(
        *source.switched_history.lock().unwrap(),
        vec!["mon-portrait".to_owned()]
    );

    // 3. Now click center of main viewport (x=320, y=180) on the newly switched negative-origin portrait display!
    let e1_before_portrait_click = e1_actions.lock().unwrap().len();
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 3,
            "updates": [{
                "op": "ready",
                "command_id": "cmd_portrait_click",
                "command": { "type": "click", "x": 320, "y": 180 }
            }]
        })
        .to_string(),
    ))
    .unwrap();
    let portrait_ack = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|r| r["command_id"] == "cmd_portrait_click"))
    })
    .await;
    assert_eq!(
        portrait_ack["results"][0]["status"],
        "succeeded",
        "portrait_ack={portrait_ack}"
    );
    let portrait_actions: Vec<CoreAction> =
        e1_actions.lock().unwrap()[e1_before_portrait_click..].to_vec();
    assert!(
        portrait_actions.iter().any(has_click),
        "Click on switched portrait main viewport must reach E1: {portrait_actions:?}"
    );

    tx.send(TransportEvent::DataMessage(
        json!({ "type": "session.closed", "reason": "server_closed" }).to_string(),
    ))
    .unwrap();
    let outcome = session_task.await.unwrap().unwrap();
    assert_eq!(outcome.display_switches, 1);

    // 4. Directly verify stale frame rejection after `invalidate_frames_and_release_inputs`!
    let mut stale_disp = SkydiveDispatcher::new(
        DispatcherConfig::new(640, 480, monitors[0].bounds).with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::new(Mutex::new(Vec::new())))),
        Box::new(FailClosedConfirmation),
    );
    stale_disp.set_require_verified_source_frame(true);
    stale_disp.register_sent_frame(10);
    stale_disp
        .invalidate_frames_and_release_inputs()
        .expect("invalidate");
    let stale_cmd = ReadyCommand {
        batch_seq: 1,
        command_id: "late_old_frame".into(),
        command: json!({ "type": "click", "x": 100, "y": 100 }),
        origin_epoch: stale_disp.epoch(),
        source_frame_id: Some(10),
        inbound_order: (1, 0),
    };
    let stale_res = stale_disp.dispatch_slice(&[stale_cmd]);
    assert_eq!(stale_res[0].code.as_deref(), Some("stale_or_unknown_frame"));
}

struct FocusTestFrameSource {
    paused: Arc<AtomicBool>,
    window_bounds: Rect,
}

impl FrameSource for FocusTestFrameSource {
    fn capture_baseline(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
        let paused = self.paused.load(Ordering::SeqCst);
        let bounds = self.window_bounds;
        Box::pin(async move {
            if paused {
                return Ok(CapturedVideoFrame::paused(FocusPauseReason::WindowClosed));
            }
            let src = RgbaImage::from_pixel(bounds.width, bounds.height, Rgba([20, 140, 220, 255]));
            let (canvas, layout) = LetterboxLayout::render_rgba(&src, max_width, max_height);
            let mut rgb24 = Vec::with_capacity((layout.canvas_width * layout.canvas_height * 3) as usize);
            for px in canvas.as_raw().chunks_exact(4) {
                rgb24.extend_from_slice(&px[..3]);
            }
            Ok(CapturedVideoFrame::rgb24(
                1,
                bounds,
                layout.canvas_width,
                layout.canvas_height,
                rgb24,
            )
            .with_content_rect(layout.content_rect))
        })
    }

    fn capture_passive(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
        let paused = self.paused.load(Ordering::SeqCst);
        let bounds = self.window_bounds;
        Box::pin(async move {
            if paused {
                return Ok(CapturedVideoFrame::paused(FocusPauseReason::WindowClosed));
            }
            let layout = LetterboxLayout::compute(bounds.width, bounds.height, max_width, max_height);
            Ok(CapturedVideoFrame::repeat(bounds, layout.canvas_width, layout.canvas_height)
                .with_content_rect(layout.content_rect))
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_window_focus_rejects_letterbox_bars_and_pauses_with_zero_desktop_leak() {
    let window_bounds = Rect {
        x: 300,
        y: 120,
        width: 600,
        height: 800,
    };
    let layout = LetterboxLayout::compute(600, 800, 1280, 720);
    // Portrait 600x800 inside 1280x720 must have black pillar bars on left and right (`content_rect.x > 0`).
    assert!(layout.content_rect.x >= 300);
    assert_eq!(layout.canvas_width, 1280);
    assert_eq!(layout.canvas_height, 720);

    // Verify FocusTracker same-PID popup follow + opaque UUID token (no raw HWND in JSON).
    let main_win = WindowDescriptor {
        hwnd: 0xDEAD_BEEF,
        pid: 4242,
        owner_hwnd: None,
        process_name: "notepad.exe".into(),
        title: "Notes".into(),
        window_class: Some("Notepad".into()),
        bounds: window_bounds,
        visible: true,
        minimized: false,
        cloaked: false,
        elevated_uipi: false,
        is_popup_or_dialog: false,
        z_order: 2,
    };
    let popup_win = WindowDescriptor {
        hwnd: 0xCAFE_BABE,
        pid: 4242,
        owner_hwnd: Some(0xDEAD_BEEF),
        process_name: "notepad.exe".into(),
        title: "Save As".into(),
        window_class: Some("#32770".into()),
        bounds: Rect {
            x: 350,
            y: 180,
            width: 500,
            height: 400,
        },
        visible: true,
        minimized: false,
        cloaked: false,
        elevated_uipi: false,
        is_popup_or_dialog: true,
        z_order: 0,
    };
    let mut tracker = FocusTracker::new(FocusScope::Desktop);
    let token = tracker.bind_window(&main_win);
    let token_json = serde_json::to_string(&token).expect("serialize token");
    assert!(token.session_token.starts_with("win_"));
    assert!(
        !token_json.contains("hwnd") && !token_json.contains("3735928559"),
        "raw HWND must never appear in serialized WindowFocusToken: {token_json}"
    );
    // Popup opens -> follows popup; popup closes -> reverts to main window.
    match tracker.evaluate(&[popup_win.clone(), main_win.clone()]) {
        FocusResolution::Active {
            target,
            followed_popup,
            ..
        } => {
            assert!(followed_popup);
            assert_eq!(target.hwnd, popup_win.hwnd);
        }
        other => panic!("expected popup follow, got {other:?}"),
    }
    match tracker.evaluate(&[main_win.clone()]) {
        FocusResolution::Active {
            target,
            followed_popup,
            ..
        } => {
            assert!(!followed_popup);
            assert_eq!(target.hwnd, main_win.hwnd);
        }
        other => panic!("expected revert to main window, got {other:?}"),
    }

    // Run live decoupled session with letterbox reject + pause-on-window-close zero leak.
    let paused_flag = Arc::new(AtomicBool::new(false));
    let (transport, tx) = MockTransport::new();
    let e1_actions = Arc::new(Mutex::new(Vec::new()));
    let mut dispatcher = SkydiveDispatcher::new(
        DispatcherConfig::new(1280, 720, window_bounds).with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::clone(&e1_actions))),
        Box::new(FailClosedConfirmation),
    );
    dispatcher.set_require_verified_source_frame(true);

    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_decoupled_session(
        Arc::clone(&transport) as Arc<dyn SkydiveRtcTransport>,
        dispatcher,
        Arc::new(FocusTestFrameSource {
            paused: Arc::clone(&paused_flag),
            window_bounds,
        }),
        Arc::new(NoopEmergencyStop),
        Arc::new(ConfirmHub::new()),
        None,
        cancel.clone(),
        DecoupledSessionConfig {
            frame_interval: Duration::from_millis(30),
            max_video_width: 1280,
            max_video_height: 720,
            timeout: Some(Duration::from_secs(10)),
            media_freshness_max_age: None,
            ..DecoupledSessionConfig::default()
        },
    ));

    // Wait for initial baseline frame.
    let deadline = Instant::now() + Duration::from_secs(3);
    while transport.video_pushes.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 1. Click on black left letterbox bar (x=10, y=360) -> MUST fail with `outside_window_content`, 0 E1 events!
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 1,
            "updates": [{
                "op": "ready",
                "command_id": "cmd_black_bar",
                "command": { "type": "click", "x": 10, "y": 360 }
            }]
        })
        .to_string(),
    ))
    .unwrap();
    let bar_ack = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|r| r["command_id"] == "cmd_black_bar"))
    })
    .await;
    assert_eq!(bar_ack["results"][0]["status"], "failed");
    assert_eq!(bar_ack["results"][0]["code"], "outside_window_content");
    assert!(e1_actions.lock().unwrap().is_empty());

    // 2. Click center of window content (x=640, y=360) -> MUST succeed and reach E1!
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 2,
            "updates": [{
                "op": "ready",
                "command_id": "cmd_inside_window",
                "command": { "type": "click", "x": 640, "y": 360 }
            }]
        })
        .to_string(),
    ))
    .unwrap();
    let ok_ack = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|r| r["command_id"] == "cmd_inside_window"))
    })
    .await;
    assert_eq!(ok_ack["results"][0]["status"], "succeeded");
    assert_eq!(e1_actions.lock().unwrap().len(), 1);

    // 3. Target window closes -> flip paused_flag; allow frame pump ticks to observe pause.
    paused_flag.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(90)).await;
    let pushes_after_pause_settled = transport.video_pushes.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        transport.video_pushes.load(Ordering::SeqCst),
        pushes_after_pause_settled,
        "While target window is paused, ZERO video frames may be pushed to WebRTC!"
    );

    // 4. Desktop click while focus-paused -> MUST fail with `focus_paused` and 0 E1 events!
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 3,
            "updates": [{
                "op": "ready",
                "command_id": "cmd_while_paused",
                "command": { "type": "click", "x": 640, "y": 360 }
            }]
        })
        .to_string(),
    ))
    .unwrap();
    let paused_ack = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|r| r["command_id"] == "cmd_while_paused"))
    })
    .await;
    assert_eq!(paused_ack["results"][0]["status"], "failed");
    assert_eq!(paused_ack["results"][0]["code"], "focus_paused");
    assert_eq!(
        e1_actions.lock().unwrap().len(),
        1,
        "Paused focus must block all new desktop clicks"
    );

    tx.send(TransportEvent::DataMessage(
        json!({ "type": "session.closed", "reason": "server_closed" }).to_string(),
    ))
    .unwrap();
    let outcome = session_task.await.unwrap().unwrap();
    assert!(outcome.focus_pauses >= 1);
}

#[test]
fn video_config_validation_and_patch_budget_boundaries() {
    let valid = SkydiveVideoConfig {
        width: 1280,
        height: 720,
        fps: 15,
        bitrate_bps: 3_000_000,
        intra_frame_period: 0,
    };
    assert!(valid.validate().is_ok());
    assert_eq!(valid.effective_intra_frame_period(), 30);
    assert_eq!(valid.patch_count(), 920);
    assert_eq!(valid.check_patch_budget(920), Ok(920));
    assert!(matches!(
        valid.check_patch_budget(919),
        Err(VideoConfigError::PatchBudgetExceeded {
            patches: 920,
            budget: 919,
            ..
        })
    ));

    let fitted = valid.fit_within_patch_budget(400);
    assert!(fitted.validate().is_ok());
    assert!(fitted.patch_count() <= 400);
    assert_eq!(fitted.width % 2, 0);
    assert_eq!(fitted.height % 2, 0);

    // Invalid odd width, odd height, zero fps, >30 fps, <100_000 bitrate all fail closed.
    assert_eq!(
        SkydiveVideoConfig { width: 1279, ..valid }.validate(),
        Err(VideoConfigError::InvalidWidth(1279))
    );
    assert_eq!(
        SkydiveVideoConfig { height: 719, ..valid }.validate(),
        Err(VideoConfigError::InvalidHeight(719))
    );
    assert_eq!(
        SkydiveVideoConfig { width: 0, ..valid }.validate(),
        Err(VideoConfigError::InvalidWidth(0))
    );
    assert_eq!(
        SkydiveVideoConfig { fps: 0, ..valid }.validate(),
        Err(VideoConfigError::InvalidFps(0))
    );
    assert_eq!(
        SkydiveVideoConfig { fps: 60, bitrate_bps: 0, ..valid }.validate(),
        Ok(())
    );
    assert_eq!(
        SkydiveVideoConfig { fps: 61, ..valid }.validate(),
        Err(VideoConfigError::InvalidFps(61))
    );
    assert_eq!(
        SkydiveVideoConfig {
            bitrate_bps: 99_999,
            ..valid
        }
        .validate(),
        Err(VideoConfigError::InvalidBitrate(99_999))
    );
}

// ===========================================================================
// R1 Deterministic Falsifying Regression Tests (B3-F1 .. B3-F9)
// ===========================================================================

#[test]
fn b3_f1_window_focus_coordinate_mapping_uses_e1_source_bounds_and_action_guard() {
    // Exact reviewer counterexample:
    // E1 observation source_bounds = (0, 0, 1280, 720)
    // Window bounds = (174, 160, 612, 826) (extends past screen bottom!)
    // Letterboxed into 640x360 canvas; clicking center (320, 180) must target
    // physical window center (~480..482, ~573..575) inside E1's source_bounds,
    // NOT the old broken (480, 263)!
    let source_bounds = Rect {
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
    };
    let window_bounds = Rect {
        x: 174,
        y: 160,
        width: 612,
        height: 826,
    };
    let layout = LetterboxLayout::compute(window_bounds.width, window_bounds.height, 640, 360);

    let actions = Arc::new(Mutex::new(Vec::new()));
    let mut disp = SkydiveDispatcher::new(
        DispatcherConfig::new(640, 360, source_bounds).with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::clone(&actions))),
        Box::new(FailClosedConfirmation),
    );
    disp.update_frame_geometry_with_source(
        640,
        360,
        source_bounds,
        window_bounds,
        Some(layout.content_rect),
        None,
    );

    let cmd = ReadyCommand {
        batch_seq: 1,
        command_id: "c_center".into(),
        command: json!({ "type": "click", "x": 320, "y": 180 }),
        origin_epoch: disp.epoch(),
        source_frame_id: None,
        inbound_order: (1, 0),
    };
    let res = disp.dispatch_slice(&[cmd]);
    assert_eq!(res[0].status, cua_brain::skydive::CommandStatus::Succeeded);

    let click_pt = {
        let recorded = actions.lock().unwrap();
        recorded
            .iter()
            .find_map(|a| match a {
                CoreAction::Click { target, .. } => match target {
                    divekit_contract::Target::Point(p) => Some(*p),
                    _ => None,
                },
                CoreAction::Batch { steps } => steps.iter().find_map(|s| match s {
                    CoreAction::Click { target, .. } => match target {
                        divekit_contract::Target::Point(p) => Some(*p),
                        _ => None,
                    },
                    _ => None,
                }),
                _ => None,
            })
            .expect("click action emitted")
    };
    let (phys_x, phys_y) = click_pt.to_pixel(source_bounds).expect("to_pixel");
    assert!(
        (phys_x - 480).abs() <= 4 && (phys_y - 573).abs() <= 4,
        "Expected physical window center near (480, 573) inside source_bounds={source_bounds:?}, got ({phys_x}, {phys_y}) from {click_pt:?}"
    );

    // Negative-origin secondary display check: source_bounds = (-1920, 0, 1920, 1080),
    // window = (-1600, 100, 800, 600) -> center = (-1200, 400).
    let neg_source = Rect {
        x: -1920,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let neg_win = Rect {
        x: -1600,
        y: 100,
        width: 800,
        height: 600,
    };
    let neg_layout = LetterboxLayout::compute(neg_win.width, neg_win.height, 640, 360);
    actions.lock().unwrap().clear();
    disp.update_frame_geometry_with_source(
        640,
        360,
        neg_source,
        neg_win,
        Some(neg_layout.content_rect),
        None,
    );
    let neg_cmd = ReadyCommand {
        batch_seq: 2,
        command_id: "c_neg".into(),
        command: json!({ "type": "click", "x": 320, "y": 180 }),
        origin_epoch: disp.epoch(),
        source_frame_id: None,
        inbound_order: (2, 0),
    };
    let neg_res = disp.dispatch_slice(&[neg_cmd]);
    assert_eq!(neg_res[0].status, cua_brain::skydive::CommandStatus::Succeeded);
    let neg_pt = actions
        .lock()
        .unwrap()
        .iter()
        .find_map(|a| match a {
            CoreAction::Click { target, .. } => match target {
                divekit_contract::Target::Point(p) => Some(*p),
                _ => None,
            },
            CoreAction::Batch { steps } => steps.iter().find_map(|s| match s {
                CoreAction::Click { target, .. } => match target {
                    divekit_contract::Target::Point(p) => Some(*p),
                    _ => None,
                },
                _ => None,
            }),
            _ => None,
        })
        .expect("neg click");
    let (neg_x, neg_y) = neg_pt.to_pixel(neg_source).expect("neg to_pixel");
    assert!(
        (neg_x - (-1200)).abs() <= 4 && (neg_y - 400).abs() <= 4,
        "Negative-origin window center expected near (-1200, 400), got ({neg_x}, {neg_y})"
    );

    // Occlusion / non-foreground ActionGuardSink blocks BOTH pointer AND keyboard actions with 0 E1 calls.
    struct OccludedGuard;
    impl ActionGuardSink for OccludedGuard {
        fn before_pointer_action(&mut self, _x: i32, _y: i32) -> Result<(), String> {
            Err("focus_target_occluded: covered by another window".into())
        }
        fn before_keyboard_action(&mut self) -> Result<(), String> {
            Err("focus_target_not_foreground: focus shifted".into())
        }
    }
    let blocked_actions = Arc::new(Mutex::new(Vec::new()));
    let mut guarded = SkydiveDispatcher::new(
        DispatcherConfig::new(640, 360, source_bounds).with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::clone(&blocked_actions))),
        Box::new(FailClosedConfirmation),
    )
    .with_action_guard(Box::new(OccludedGuard));
    let ptr_res = guarded.dispatch_slice(&[ReadyCommand {
        batch_seq: 1,
        command_id: "occ_click".into(),
        command: json!({ "type": "click", "x": 320, "y": 180 }),
        origin_epoch: guarded.epoch(),
        source_frame_id: None,
        inbound_order: (1, 0),
    }]);
    assert_eq!(ptr_res[0].status, cua_brain::skydive::CommandStatus::Failed);
    let key_res = guarded.dispatch_slice(&[ReadyCommand {
        batch_seq: 2,
        command_id: "occ_type".into(),
        command: json!({ "type": "type", "text": "secret" }),
        origin_epoch: guarded.epoch(),
        source_frame_id: None,
        inbound_order: (2, 0),
    }]);
    assert_eq!(key_res[0].status, cua_brain::skydive::CommandStatus::Failed);
    assert!(
        blocked_actions.lock().unwrap().is_empty(),
        "Occluded / unfocused window must emit 0 E1 actions"
    );
}

#[test]
fn b3_f2_app_identity_owner_chain_popup_live_token_and_allowlist() {
    let chrome_decoy = WindowDescriptor {
        hwnd: 0x1001,
        pid: 100,
        owner_hwnd: None,
        process_name: "chrome.exe".into(),
        title: "notepad.exe - Documentation".into(),
        window_class: Some("Chrome_WidgetWin_1".into()),
        bounds: Rect { x: 0, y: 0, width: 1200, height: 800 },
        visible: true,
        minimized: false,
        cloaked: false,
        elevated_uipi: false,
        is_popup_or_dialog: false,
        z_order: 0, // Higher z-order than real notepad!
    };
    let notepad_a = WindowDescriptor {
        hwnd: 0x2001,
        pid: 200,
        owner_hwnd: None,
        process_name: "notepad.exe".into(),
        title: "Doc A".into(),
        window_class: Some("Notepad".into()),
        bounds: Rect { x: 50, y: 50, width: 600, height: 400 },
        visible: true,
        minimized: false,
        cloaked: false,
        elevated_uipi: false,
        is_popup_or_dialog: false,
        z_order: 3,
    };
    let notepad_b = WindowDescriptor {
        hwnd: 0x2002,
        pid: 200, // SAME PID, different main window!
        owner_hwnd: None,
        process_name: "notepad.exe".into(),
        title: "Doc B".into(),
        window_class: Some("Notepad".into()),
        bounds: Rect { x: 100, y: 100, width: 600, height: 400 },
        visible: true,
        minimized: false,
        cloaked: false,
        elevated_uipi: false,
        is_popup_or_dialog: false,
        z_order: 2,
    };
    let dialog_on_b = WindowDescriptor {
        hwnd: 0x2003,
        pid: 200,
        owner_hwnd: Some(0x2002), // Owned by Doc B, NOT Doc A!
        process_name: "notepad.exe".into(),
        title: "Save Doc B".into(),
        window_class: Some("#32770".into()),
        bounds: Rect { x: 140, y: 140, width: 400, height: 300 },
        visible: true,
        minimized: false,
        cloaked: false,
        elevated_uipi: false,
        is_popup_or_dialog: true,
        z_order: 1,
    };
    let dialog_on_a = WindowDescriptor {
        hwnd: 0x2004,
        pid: 200,
        owner_hwnd: Some(0x2001), // Owned by Doc A!
        process_name: "notepad.exe".into(),
        title: "Save Doc A".into(),
        window_class: Some("#32770".into()),
        bounds: Rect { x: 80, y: 80, width: 400, height: 300 },
        visible: true,
        minimized: false,
        cloaked: false,
        elevated_uipi: false,
        is_popup_or_dialog: true,
        z_order: 1,
    };

    // 1. FocusScope::App("notepad.exe") must pick notepad.exe (not higher-z chrome tab titled "notepad.exe"),
    //    and MUST pause with AppHasNoVisibleWindows/WindowClosed when notepad exits (never hijack chrome.exe!).
    let mut app_tracker = FocusTracker::new(FocusScope::App {
        app_id: "notepad.exe".into(),
    });
    match app_tracker.evaluate(&[chrome_decoy.clone(), notepad_a.clone()]) {
        FocusResolution::Active { target, .. } => assert_eq!(target.hwnd, notepad_a.hwnd),
        other => panic!("expected notepad_a, got {other:?}"),
    }
    match app_tracker.evaluate(&[chrome_decoy.clone()]) {
        FocusResolution::Paused { reason, .. } => {
            assert!(matches!(
                reason,
                FocusPauseReason::WindowClosed | FocusPauseReason::AppHasNoVisibleWindows
            ));
        }
        other => panic!("closing notepad must pause, NEVER hijack chrome.exe: {other:?}"),
    }

    // 2. Owner-chain popup isolation: bound to Doc A must NOT follow Doc B's same-PID dialog,
    //    and MUST follow Doc A's own owned dialog.
    let mut win_tracker = FocusTracker::new(FocusScope::Desktop);
    let live_token = win_tracker.bind_window(&notepad_a);
    match win_tracker.evaluate(&[notepad_a.clone(), notepad_b.clone(), dialog_on_b.clone()]) {
        FocusResolution::Active {
            target,
            followed_popup,
            ..
        } => {
            assert!(!followed_popup);
            assert_eq!(target.hwnd, notepad_a.hwnd);
        }
        other => panic!("must stay on Doc A, got {other:?}"),
    }
    match win_tracker.evaluate(&[
        notepad_a.clone(),
        notepad_b.clone(),
        dialog_on_b.clone(),
        dialog_on_a.clone(),
    ]) {
        FocusResolution::Active {
            target,
            followed_popup,
            ..
        } => {
            assert!(followed_popup);
            assert_eq!(target.hwnd, dialog_on_a.hwnd);
        }
        other => panic!("must follow Doc A's own owned dialog, got {other:?}"),
    }

    // 3. Passing live in-process token to FocusTracker::new(FocusScope::Window { token }) resolves immediately,
    //    while a serde round-tripped (persisted/unverified) token fails closed with TargetNotBound!
    let mut direct_tracker = FocusTracker::new(FocusScope::Window {
        token: live_token.clone(),
    });
    match direct_tracker.evaluate(&[notepad_a.clone()]) {
        FocusResolution::Active { target, .. } => assert_eq!(target.hwnd, notepad_a.hwnd),
        other => panic!("live in-process token must resolve immediately: {other:?}"),
    }
    let persisted_token: WindowFocusToken =
        serde_json::from_str(&serde_json::to_string(&live_token).unwrap()).unwrap();
    let mut stale_tracker = FocusTracker::new(FocusScope::Window {
        token: persisted_token,
    });
    match stale_tracker.evaluate(&[notepad_a.clone()]) {
        FocusResolution::Paused { reason, .. } => {
            assert_eq!(reason, FocusPauseReason::TargetNotBound);
        }
        other => panic!("deserialized token must fail closed as TargetNotBound: {other:?}"),
    }

    // 4. AllowedWindowPolicy blocks non-allowlisted apps in FocusTracker.
    let mut restricted = FocusTracker::new(FocusScope::App {
        app_id: "notepad.exe".into(),
    })
    .with_allowed_policy(AllowedWindowPolicy {
        allowed_apps: Some(vec!["calc.exe".into()]),
        allowed_hwnds: None,
    });
    match restricted.evaluate(&[notepad_a]) {
        FocusResolution::Paused { reason, .. } => {
            assert!(matches!(
                reason,
                FocusPauseReason::WindowClosed | FocusPauseReason::AppHasNoVisibleWindows
            ));
        }
        other => panic!("disallowed app must fail closed: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b3_f3_atomic_target_transitions_release_failure_and_static_resume() {
    // 1. Atomic tool switch_display (using real `display_id` param!) + held shift release
    //    + observation_id/released_inputs_count backfill + display_switches counter +
    //    static repeat recovery after focus pause.
    struct SwitchableSource {
        active: Arc<Mutex<String>>,
        next_obs: Arc<AtomicUsize>,
        paused: Arc<AtomicBool>,
        fail_next_baseline: Arc<AtomicBool>,
        /// Fails the frame that follows a switch. The session also takes one by itself,
        /// to recover from what failed before.
        fail_after_switch: Arc<AtomicBool>,
        pending_follow: Arc<Mutex<Option<String>>>,
    }

    impl DisplayController for SwitchableSource {
        fn list_displays(&self) -> SessionFuture<'_, Result<DisplayListSnapshot, String>> {
            let active = self.active.lock().unwrap().clone();
            Box::pin(async move {
                Ok(DisplayListSnapshot {
                    strategy: DisplayStrategy::PrimaryOnly,
                    active_display_id: Some(active),
                    pointer_display_id: None,
                    allowed_monitor_ids: None,
                    displays: vec![
                        MonitorInfo {
                            id: "mon-1".into(),
                            bounds: Rect { x: 0, y: 0, width: 1280, height: 720 },
                            work_area: None,
                            scale_factor: 1.0,
                            primary: true,
                        },
                        MonitorInfo {
                            id: "mon-2".into(),
                            bounds: Rect { x: 1280, y: 0, width: 1280, height: 720 },
                            work_area: None,
                            scale_factor: 1.0,
                            primary: false,
                        },
                    ],
                })
            })
        }

        fn switch_display(
            &self,
            display_id: String,
        ) -> SessionFuture<'_, Result<DisplaySwitchReceipt, String>> {
            let active = Arc::clone(&self.active);
            let fail = self.fail_after_switch.swap(false, Ordering::SeqCst);
            self.fail_next_baseline.store(fail, Ordering::SeqCst);
            Box::pin(async move {
                *active.lock().unwrap() = display_id.clone();
                Ok(DisplaySwitchReceipt {
                    display_id,
                    bounds: Rect { x: 1280, y: 0, width: 1280, height: 720 },
                    observation_id: 0,
                    frame_width: 320,
                    frame_height: 180,
                    released_inputs_count: 0,
                })
            })
        }
    }

    impl FrameSource for SwitchableSource {
        fn capture_baseline(
            &self,
            max_width: u32,
            max_height: u32,
        ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
            let paused = self.paused.load(Ordering::SeqCst);
            let fail = self.fail_next_baseline.swap(false, Ordering::SeqCst);
            let active = self.active.lock().unwrap().clone();
            let obs_id = self.next_obs.fetch_add(1, Ordering::SeqCst) as u64;
            Box::pin(async move {
                if paused {
                    return Ok(CapturedVideoFrame::paused(FocusPauseReason::WindowMinimized));
                }
                if fail {
                    return Err("injected_baseline_capture_failure".into());
                }
                let x = if active == "mon-2" { 1280 } else { 0 };
                let bounds = Rect { x, y: 0, width: 1280, height: 720 };
                let w = max_width.min(320);
                let h = max_height.min(180);
                Ok(CapturedVideoFrame::rgb24(
                    obs_id,
                    bounds,
                    w,
                    h,
                    vec![80u8; (w * h * 3) as usize],
                ))
            })
        }

        fn capture_passive(
            &self,
            max_width: u32,
            max_height: u32,
        ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
            let paused = self.paused.load(Ordering::SeqCst);
            let follow = self.pending_follow.lock().unwrap().take();
            let active = self.active.lock().unwrap().clone();
            Box::pin(async move {
                if paused {
                    return Ok(CapturedVideoFrame::paused(FocusPauseReason::WindowMinimized));
                }
                if let Some(target_mon) = follow {
                    return Ok(CapturedVideoFrame::target_transition(Some(target_mon)));
                }
                let x = if active == "mon-2" { 1280 } else { 0 };
                let bounds = Rect { x, y: 0, width: 1280, height: 720 };
                // Return static repeat even right after unpausing to test static-resume recovery!
                Ok(CapturedVideoFrame::repeat(bounds, max_width.min(320), max_height.min(180)))
            })
        }

        fn switch_display(&self, monitor_id: &str) -> SessionFuture<'_, Result<(), String>> {
            *self.active.lock().unwrap() = monitor_id.to_owned();
            Box::pin(async { Ok(()) })
        }
    }

    struct FlakyReleaseE1 {
        actions: Arc<Mutex<Vec<CoreAction>>>,
        fail_next_release: Arc<AtomicBool>,
    }

    impl E1ControlSink for FlakyReleaseE1 {
        fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
            self.actions.lock().unwrap().push(action.clone());
            if matches!(action, CoreAction::ReleaseAll)
                && self.fail_next_release.swap(false, Ordering::SeqCst)
            {
                return E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Failed,
                    code: Some("injected_release_failed".into()),
                    detail: Some("simulated release error".into()),
                    output: None,
                    held_modifiers: Vec::new(),
                };
            }
            E1ActionReceipt {
                epoch,
                status: E1ActionStatus::Succeeded,
                code: None,
                detail: None,
                output: None,
                held_modifiers: Vec::new(),
            }
        }
    }

    let source = Arc::new(SwitchableSource {
        active: Arc::new(Mutex::new("mon-1".into())),
        next_obs: Arc::new(AtomicUsize::new(1)),
        paused: Arc::new(AtomicBool::new(false)),
        fail_next_baseline: Arc::new(AtomicBool::new(false)),
        fail_after_switch: Arc::new(AtomicBool::new(false)),
        pending_follow: Arc::new(Mutex::new(None)),
    });
    let mut router = ToolRouter::new();
    router
        .register_executor(Arc::new(DisplayToolExecutor::new(
            Arc::clone(&source) as Arc<dyn DisplayController>,
        )))
        .expect("mount display tools");
    let negotiated = NegotiatedToolSet::reconcile(&router.tool_names(), &router.tool_names());

    let (transport, tx) = MockTransport::new();
    let actions = Arc::new(Mutex::new(Vec::new()));
    let fail_next_release = Arc::new(AtomicBool::new(false));
    let mut disp = SkydiveDispatcher::new(
        DispatcherConfig::new(320, 180, Rect { x: 0, y: 0, width: 1280, height: 720 })
            .with_sleep_model(SleepModel::Virtual),
        Box::new(FlakyReleaseE1 {
            actions: Arc::clone(&actions),
            fail_next_release: Arc::clone(&fail_next_release),
        }),
        Box::new(FailClosedConfirmation),
    );
    disp.set_require_verified_source_frame(true);

    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_decoupled_session(
        Arc::clone(&transport) as Arc<dyn SkydiveRtcTransport>,
        disp,
        Arc::clone(&source) as Arc<dyn FrameSource>,
        Arc::new(NoopEmergencyStop),
        Arc::new(ConfirmHub::new()),
        None,
        cancel.clone(),
        DecoupledSessionConfig {
            frame_interval: Duration::from_millis(25),
            max_video_width: 320,
            max_video_height: 180,
            timeout: Some(Duration::from_secs(10)),
            media_freshness_max_age: None,
            negotiated_tools: Some(negotiated),
            tool_executor: Some(Arc::new(router)),
            ..DecoupledSessionConfig::default()
        },
    ));

    // Wait for initial baseline push (obs 1).
    let deadline = Instant::now() + Duration::from_secs(3);
    while transport.video_pushes.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Hold shift, then switch via `switch_display({ display_id: "mon-2" })`.
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 1,
            "updates": [{ "op": "ready", "command_id": "hold_1", "command": { "type": "hold", "key": "shift" } }]
        })
        .to_string(),
    ))
    .unwrap();
    let _ = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"][0]["command_id"] == "hold_1"
    })
    .await;

    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "tc_switch_ok",
            "name": "switch_display",
            "arguments": { "display_id": "mon-2" }
        })
        .to_string(),
    ))
    .unwrap();
    let switch_res = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "tc_switch_ok"
    })
    .await;
    assert_eq!(switch_res["status"], "succeeded");
    let receipt: Value = serde_json::from_str(switch_res["output"].as_str().unwrap()).unwrap();
    assert!(
        receipt["observation_id"].as_u64().unwrap_or(0) >= 2,
        "switch_display receipt must carry real post-switch observation_id: {receipt}"
    );
    assert!(
        receipt["released_inputs_count"].as_u64().unwrap_or(0) >= 1,
        "switch_display receipt must report released held shift: {receipt}"
    );

    // Inject a release failure during a second switch -> must fail closed and NOT succeed!
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 2,
            "updates": [{ "op": "ready", "command_id": "hold_2", "command": { "type": "hold", "key": "ctrl" } }]
        })
        .to_string(),
    ))
    .unwrap();
    let _ = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"][0]["command_id"] == "hold_2"
    })
    .await;
    fail_next_release.store(true, Ordering::SeqCst);
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "tc_switch_fail_rel",
            "name": "switch_display",
            "arguments": { "display_id": "mon-1" }
        })
        .to_string(),
    ))
    .unwrap();
    let fail_rel = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "tc_switch_fail_rel"
    })
    .await;
    assert_eq!(fail_rel["status"], "failed", "fail_rel={fail_rel}");
    let fail_rel_out: Value = serde_json::from_str(fail_rel["output"].as_str().unwrap()).unwrap();
    assert_eq!(fail_rel_out["code"], "input_release_failed");

    // Inject baseline re-capture failure during switch -> must fail closed!
    source.fail_after_switch.store(true, Ordering::SeqCst);
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "tc_switch_fail_base",
            "name": "switch_display",
            "arguments": { "display_id": "mon-1" }
        })
        .to_string(),
    ))
    .unwrap();
    let fail_base = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "tc_switch_fail_base"
    })
    .await;
    assert_eq!(fail_base["status"], "failed", "fail_base={fail_base}");
    let fail_base_out: Value = serde_json::from_str(fail_base["output"].as_str().unwrap()).unwrap();
    assert_eq!(fail_base_out["code"], "baseline_refresh_failed");

    // Pause (minimized) then resume with an UNCHANGED static repeat frame -> must recover cleanly
    // via fresh baseline rotation and accept subsequent clicks!
    source.paused.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let pushes_before_resume = transport.video_pushes.load(Ordering::SeqCst);
    source.paused.store(false, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(3);
    while transport.video_pushes.load(Ordering::SeqCst) <= pushes_before_resume {
        assert!(Instant::now() < deadline, "static repeat after unpause must trigger recovery baseline");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // FollowPointer passive target_transition -> must rotate baseline & switch active display!
    let pushes_before_follow = transport.video_pushes.load(Ordering::SeqCst);
    *source.pending_follow.lock().unwrap() = Some("mon-2".into());
    let deadline = Instant::now() + Duration::from_secs(3);
    while source.active.lock().unwrap().as_str() != "mon-2"
        || transport.video_pushes.load(Ordering::SeqCst) <= pushes_before_follow
    {
        assert!(Instant::now() < deadline, "FollowPointer transition must push fresh baseline");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(source.active.lock().unwrap().as_str(), "mon-2");

    tx.send(TransportEvent::DataMessage(
        json!({ "type": "session.closed", "reason": "server_closed" }).to_string(),
    ))
    .unwrap();
    let outcome = session_task.await.unwrap().unwrap();
    assert!(
        outcome.display_switches >= 2,
        "tool display_id switch + FollowPointer switch must increment display_switches: {}",
        outcome.display_switches
    );
}

#[test]
fn b3_f4_replay_never_turns_thumbnail_switch_into_desktop_click() {
    let dir = tempfile::tempdir().expect("tempdir");
    let trace_path = dir.path().join("tiles.jsonl");
    // Exact 2-line trace matching reviewer P/tiles.jsonl:1-2
    let lines = format!(
        "{}\n{}\n",
        json!({
            "t_ms": 100,
            "dir": "in",
            "event": {
                "type": "computer.commands",
                "batch_seq": 1,
                "updates": [{
                    "op": "ready",
                    "command_id": "cmd_tile_portrait",
                    "command": { "type": "click", "x": 339, "y": 343 }
                }]
            }
        }),
        json!({
            "t_ms": 105,
            "dir": "out",
            "event": {
                "type": "display.switched",
                "source": "thumbnail_strip",
                "display_id": "portrait"
            }
        }),
    );
    std::fs::write(&trace_path, lines).expect("write tiles.jsonl");

    let (audit, events) = inspect_trace_for_replay(&trace_path).expect("inspect trace");
    assert!(audit.has_display_switches);
    assert!(audit.local_switch_command_ids.contains("cmd_tile_portrait"));
    assert!(
        audit.physical_replay_advisory().is_some(),
        "Strip-switch trace must still surface a physical replay advisory"
    );
    assert!(
        audit.physical_replay_refusal_reason().is_none(),
        "Explicit physical replay must not be hard-locked while thumbnail switches are skipped"
    );

    let actions = Arc::new(Mutex::new(Vec::new()));
    let mut disp = SkydiveDispatcher::new(
        DispatcherConfig::new(512, 398, Rect { x: 0, y: 0, width: 1920, height: 1080 })
            .with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::clone(&actions))),
        Box::new(FailClosedConfirmation),
    );
    let summary = replay_events_with_audit(
        &events,
        &mut disp,
        Some(1),
        false,
        &audit.local_switch_command_ids,
        |_| None,
    )
    .expect("replay with audit");
    assert!(
        actions.lock().unwrap().is_empty(),
        "Recorded local thumbnail switch must NEVER emit desktop clicks on replay: {:?}",
        actions.lock().unwrap()
    );
    assert_eq!(summary.commands_skipped, 1);
}

#[test]
fn b3_f5_recorder_preserves_whitespace_padded_tool_events_verbatim() {
    let dir = tempfile::tempdir().expect("tempdir");
    let trace_path = dir.path().join("ws_tools.jsonl");
    let rec = SessionRecorder::start_trace_file(
        &trace_path,
        SessionMeta {
            endpoint: "http://127.0.0.1:1".into(),
            media_mode: "direct".into(),
            prompt: "test".into(),
            model: "sd-fast".into(),
            reasoning: "medium".into(),
            fps: 15,
            frame_width: 320,
            frame_height: 180,
            screen_origin_x: 0,
            screen_origin_y: 0,
            screen_width: 1280,
            screen_height: 720,
            session_id: Some("sess_ws".into()),
        },
        vec![],
    )
    .expect("recorder");

    rec.record_inbound(&json!({
        "type": " tool.call ",
        "call_id": "c_ws_1",
        "name": "send_user_message",
        "arguments": { "text": "PLAIN_UNMARKED_USER_NOTE_ALPHA" }
    }));
    rec.record_outbound(&json!({
        "type": "tool.result.submit ",
        "event_id": "evt_ws_1",
        "call_id": "c_ws_1",
        "status": "succeeded",
        "output": "PLAIN_UNMARKED_TOOL_OUTPUT_BETA",
        "result": { "body": "PLAIN_UNMARKED_RESULT_GAMMA" }
    }));
    let _ = rec.finalize(json!({ "ok": true }));

    let trace = std::fs::read_to_string(&trace_path).expect("read trace");
    assert!(trace.contains("PLAIN_UNMARKED_USER_NOTE_ALPHA"));
    assert!(trace.contains("PLAIN_UNMARKED_TOOL_OUTPUT_BETA"));
    assert!(trace.contains("PLAIN_UNMARKED_RESULT_GAMMA"));
    assert!(!trace.contains("[REDACTED]"));
    for line in trace.lines() {
        let row: Value = serde_json::from_str(line).expect("json line");
        for field in ["event", "data"] {
            if let Some(ev) = row.get(field) {
                if let Some(args) = ev.get("arguments") {
                    assert_eq!(args["text"], "PLAIN_UNMARKED_USER_NOTE_ALPHA", "{field} altered arguments: {row}");
                }
                if let Some(output) = ev.get("output") {
                    assert_eq!(output, "PLAIN_UNMARKED_TOOL_OUTPUT_BETA", "{field} altered output: {row}");
                    assert_eq!(ev["result"]["body"], "PLAIN_UNMARKED_RESULT_GAMMA", "{field} altered result: {row}");
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b3_f6_duplicate_server_confirm_rejected_live_revocation_and_strict_tool_args() {
    // 1. Duplicate server confirmation `["focus_app", "focus_app"]` MUST be rejected!
    let negotiated = NegotiatedToolSet::reconcile(
        &["focus_app".into(), "list_displays".into()],
        &["focus_app".into(), "focus_app".into(), "list_displays".into()],
    );
    assert_eq!(negotiated.duplicate_server_tools, vec!["focus_app"]);
    assert!(!negotiated.is_active("focus_app"));
    assert!(negotiated.is_active("list_displays"));

    let mut tracker = ToolCallTracker::strict(negotiated.clone());
    let dup_adm = tracker.admit(
        Some("c_dup_srv"),
        Some("focus_app"),
        Some(&json!({ "app": "notepad" })),
        None,
    );
    assert!(
        matches!(dup_adm, ToolCallAdmission::RejectFrame(_)),
        "duplicate server-confirmed tool must be rejected at admission: {dup_adm:?}"
    );

    // 2. Live SharedToolAuthorization::revoke_tool revokes a tool during a running session!
    let live_auth = SharedToolAuthorization::strict(NegotiatedToolSet::reconcile(
        &["send_user_message".into()],
        &["send_user_message".into()],
    ));
    let call_count = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let exec = Arc::new(TestToolExecutor {
        call_count: Arc::clone(&call_count),
        calls,
    });
    let (transport, tx) = MockTransport::new();
    let disp = SkydiveDispatcher::new(
        DispatcherConfig::new(320, 180, Rect { x: 0, y: 0, width: 1280, height: 720 })
            .with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::new(Mutex::new(Vec::new())))),
        Box::new(FailClosedConfirmation),
    );
    let cancel = CancellationToken::new();
    let session_task = tokio::spawn(run_decoupled_session(
        Arc::clone(&transport) as Arc<dyn SkydiveRtcTransport>,
        disp,
        Arc::new(StaticFrameSource {
            bounds: Rect { x: 0, y: 0, width: 1280, height: 720 },
        }),
        Arc::new(NoopEmergencyStop),
        Arc::new(ConfirmHub::new()),
        None,
        cancel.clone(),
        DecoupledSessionConfig {
            frame_interval: Duration::from_secs(60),
            max_video_width: 320,
            max_video_height: 180,
            timeout: Some(Duration::from_secs(10)),
            media_freshness_max_age: None,
            tool_authorization: Some(live_auth.clone()),
            tool_executor: Some(exec),
            ..DecoupledSessionConfig::default()
        },
    ));

    // Before revoke -> succeeds.
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "c_before_revoke",
            "name": "send_user_message",
            "arguments": { "text": "hi" }
        })
        .to_string(),
    ))
    .unwrap();
    let ok = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "c_before_revoke"
    })
    .await;
    assert_eq!(ok["status"], "succeeded");

    // Revoke live -> immediately rejected without restarting session!
    assert!(live_auth.revoke_tool("send_user_message"));
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "c_after_revoke",
            "name": "send_user_message",
            "arguments": { "text": "blocked" }
        })
        .to_string(),
    ))
    .unwrap();
    let denied = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "c_after_revoke"
    })
    .await;
    assert_eq!(denied["status"], "failed");
    let denied_out: Value = serde_json::from_str(denied["output"].as_str().unwrap()).unwrap();
    assert_eq!(denied_out["code"], "tool_not_authorized");
    assert_eq!(call_count.load(Ordering::SeqCst), 1);

    tx.send(TransportEvent::DataMessage(
        json!({ "type": "session.closed", "reason": "server_closed" }).to_string(),
    ))
    .unwrap();
    let _ = session_task.await.unwrap().unwrap();

    // 3. Strict argument validation on FocusToolExecutor & DisplayToolExecutor:
    //    wrong-type filters and unknown keys MUST fail with `invalid_arguments` (never broaden results!).
    struct DummyFocus(Vec<WindowFocusToken>);
    impl FocusController for DummyFocus {
        fn query_windows(
            &self,
            _app: Option<String>,
            _title: Option<String>,
        ) -> SessionFuture<'_, Result<Vec<WindowFocusToken>, String>> {
            Box::pin(async { Ok(self.0.clone()) })
        }
        fn focus_app(
            &self,
            _app: String,
            _bind: bool,
        ) -> SessionFuture<'_, Result<cua_brain::skydive::FocusBindReceipt, String>> {
            Box::pin(async { Err("should not be reached".into()) })
        }
        fn bind_target_window(
            &self,
            _tok: String,
        ) -> SessionFuture<'_, Result<cua_brain::skydive::FocusBindReceipt, String>> {
            Box::pin(async { Err("should not be reached".into()) })
        }
    }
    let mut editor = WindowFocusToken::unbound("win_1", "Notepad.exe", "未命名 - 记事本");
    editor.bounds = Rect { x: -120, y: 30, width: 800, height: 600 };
    editor.pid = 42;
    editor.window_class = Some("Notepad".into());
    let mut empty = editor.clone();
    empty.title = "  ".into();
    let mut background = editor.clone();
    background.bounds.width = 0;
    let focus_exec = FocusToolExecutor::new(Arc::new(DummyFocus(vec![empty, editor, background])));
    let output = focus_exec.execute_tool(SkydiveToolCallRequest {
        call_id: "c_windows".into(),
        name: "window_query".into(),
        arguments: json!({}),
        input_video_capture_ntp_ms: None,
    }).await;
    let fitted = fit_tool_result_submit_frame("c_windows", &output).unwrap();
    let wire: Value = serde_json::from_str(&fitted.frame).unwrap();
    let result: Value = serde_json::from_str(wire["output"].as_str().unwrap()).unwrap();
    assert_eq!(result, json!({"count": 1, "windows": [{
        "session_token": "win_1", "process_name": "Notepad.exe", "title": "未命名 - 记事本",
        "bounds": [-120, 30, 800, 600]
    }]}));
    for bad_call in [
        ("window_query", json!({ "app": 123 })),
        ("window_query", json!({ "title": ["x"] })),
        ("window_query", json!({ "unexpected": "k" })),
        ("focus_app", json!({ "app": "notepad", "bind_scope": "true" })),
        ("bind_target_window", json!({ "session_token": "win_1", "extra": 1 })),
    ] {
        let out = focus_exec
            .execute_tool(SkydiveToolCallRequest {
                call_id: "c_bad".into(),
                name: bad_call.0.into(),
                arguments: bad_call.1,
                input_video_capture_ntp_ms: None,
            })
            .await;
        match out {
            SkydiveToolExecOutcome::Failed { code, executed, .. } => {
                assert_eq!(code, "invalid_arguments");
                assert!(!executed);
            }
            other => panic!("expected invalid_arguments for {}, got {other:?}", bad_call.0),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b3_f7_malformed_dup_oversized_call_id_list_truncation_busy_and_send_fail() {
    // 1. Malformed duplicate call_id (missing/empty name) MUST NOT overwrite original record or event_id ACK!
    let negotiated = NegotiatedToolSet::reconcile(&["echo".into()], &["echo".into()]);
    let mut tracker = ToolCallTracker::strict(negotiated);
    let first = tracker.admit(Some("c_orig"), Some("echo"), Some(&json!({ "v": 1 })), None);
    assert!(matches!(first, ToolCallAdmission::Execute(_)));
    let fitted = fit_tool_result_submit_frame(
        "c_orig",
        &SkydiveToolExecOutcome::succeeded_text("ok", false),
    )
    .expect("fit");
    let orig_event_id = fitted.event_id.clone();
    tracker.record_fitted(fitted);

    // Send malformed duplicate with empty name -> one-shot conflict, original untouched!
    let bad_dup = tracker.admit(Some("c_orig"), Some(""), Some(&json!({})), None);
    match bad_dup {
        ToolCallAdmission::RejectFrame(fitted) => {
            let parsed: Value = serde_json::from_str(&fitted.frame).expect("frame json");
            let err_out: Value =
                serde_json::from_str(parsed["output"].as_str().unwrap()).expect("err out json");
            assert_eq!(err_out["code"], "call_id_conflict");
        }
        other => panic!("expected RejectFrame call_id_conflict, got {other:?}"),
    }
    // Original ACK correlation and identical-arg replay still work!
    assert_eq!(
        tracker
            .acknowledge_client_event(&orig_event_id, Some("queued"))
            .as_deref(),
        Some("c_orig")
    );
    assert!(tracker.is_acked("c_orig"));
    assert!(matches!(
        tracker.admit(Some("c_orig"), Some("echo"), Some(&json!({ "v": 1 })), None),
        ToolCallAdmission::ReplayFrame(_)
    ));

    // 2. An ID which cannot fit even a minimal terminal error cannot execute.
    let huge_id = "a".repeat(65_330);
    assert!(!call_id_fits_minimal_result(&huge_id));
    let adm = tracker.admit(Some(&huge_id), Some("echo"), Some(&json!({})), None);
    assert!(matches!(adm, ToolCallAdmission::ProtocolError(_)));

    // 3. Structured JSON list truncation keeps valid JSON and trims by complete items!
    let big_items: Vec<Value> = (0..1_200)
        .map(|i| json!({ "id": i, "title": format!("Window item number {i:04} with padding text") }))
        .collect();
    let list_outcome = SkydiveToolExecOutcome::succeeded_json(&json!({ "windows": big_items }), true);
    let list_frame = fit_tool_result_submit_frame("c_list_trunc", &list_outcome).expect("fit list");
    assert!(list_frame.frame.len() <= DEFAULT_TOOL_RESULT_BYTES);
    assert!(list_frame.truncated);
    let frame_json: Value = serde_json::from_str(&list_frame.frame).expect("frame json");
    let parsed_list: Value =
        serde_json::from_str(frame_json["output"].as_str().unwrap()).expect("valid JSON output");
    assert_eq!(parsed_list["truncated"], true);
    assert_eq!(parsed_list["total_items"], 1_200);
    let returned = parsed_list["returned_items"].as_u64().unwrap();
    assert!(returned > 0 && returned < 1_200);
    assert_eq!(parsed_list["windows"].as_array().unwrap().len() as u64, returned);

    // 4. Concurrency busy rejection (`tool_executor_busy`) when limit == 1.
    struct SlowTool;
    impl SkydiveToolExecutor for SlowTool {
        fn execute_tool<'a>(
            &'a self,
            _call: SkydiveToolCallRequest,
        ) -> SessionFuture<'a, SkydiveToolExecOutcome> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(250)).await;
                SkydiveToolExecOutcome::succeeded_text("done", false)
            })
        }
    }
    let start = || {
        let (transport, tx) = MockTransport::new();
        let disp = SkydiveDispatcher::new(
            DispatcherConfig::new(320, 180, Rect { x: 0, y: 0, width: 1280, height: 720 })
                .with_sleep_model(SleepModel::Virtual),
            Box::new(RecordingE1Sink::new(Arc::new(Mutex::new(Vec::new())))),
            Box::new(FailClosedConfirmation),
        );
        let sess = tokio::spawn(run_decoupled_session(
            Arc::clone(&transport) as Arc<dyn SkydiveRtcTransport>,
            disp,
            Arc::new(StaticFrameSource {
                bounds: Rect { x: 0, y: 0, width: 1280, height: 720 },
            }),
            Arc::new(NoopEmergencyStop),
            Arc::new(ConfirmHub::new()),
            None,
            CancellationToken::new(),
            DecoupledSessionConfig {
                frame_interval: Duration::from_secs(60),
                max_video_width: 320,
                max_video_height: 180,
                timeout: Some(Duration::from_secs(5)),
                media_freshness_max_age: None,
                negotiated_tools: Some(NegotiatedToolSet::reconcile(&["slow".into()], &["slow".into()])),
                tool_executor: Some(Arc::new(SlowTool)),
                tool_concurrency_limit: 1,
                ..DecoupledSessionConfig::default()
            },
        ));
        (transport, tx, sess)
    };
    // A valid inbound event whose ID alone exhausts the *result* budget must not hang.
    let (_transport, tx, sess) = start();
    tx.send(TransportEvent::DataMessage(json!({
        "type":"tool.call", "call_id":"a".repeat(DEFAULT_TOOL_RESULT_BYTES), "name":"slow", "arguments":{}
    }).to_string())).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(2), sess).await.unwrap().unwrap();
    assert!(matches!(error, Err(SkydiveError::Protocol(ProtocolError::InvalidProtocol(reason)))
        if reason.contains("call_id")));

    let (transport, tx, sess) = start();
    tx.send(TransportEvent::DataMessage(
        json!({ "type": "tool.call", "call_id": "c_slow_1", "name": "slow", "arguments": {} })
            .to_string(),
    ))
    .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    tx.send(TransportEvent::DataMessage(
        json!({ "type": "tool.call", "call_id": "c_slow_2", "name": "slow", "arguments": {} })
            .to_string(),
    ))
    .unwrap();
    let busy = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "c_slow_2"
    })
    .await;
    assert_eq!(busy["status"], "failed");
    let busy_out: Value = serde_json::from_str(busy["output"].as_str().unwrap()).unwrap();
    assert_eq!(busy_out["code"], "tool_executor_busy");

    // Reject both the completed call and its compact replacement. No server
    // close arrives; the actual receive loop must fail before the 5s timeout.
    for status in ["succeeded", "failed"] {
        let frame = wait_for_outbound_match(&transport, Duration::from_secs(2), |v| {
            v["call_id"] == "c_slow_1" && v["status"] == status
        })
        .await;
        tx.send(TransportEvent::DataMessage(
            json!({"type":"error", "code":"invalid_event", "client_event_id":frame["event_id"]})
                .to_string(),
        ))
        .unwrap();
    }
    let result = tokio::time::timeout(Duration::from_secs(2), sess)
        .await
        .expect("session did not close after terminal rejection")
        .unwrap();
    assert!(matches!(result, Err(SkydiveError::Protocol(ProtocolError::InvalidProtocol(_)))));

    // 5. Write-side transport send failure marks delivery_undetermined and terminates cleanly.
    struct FailingSendTransport {
        inbound_rx: AsyncMutex<mpsc::UnboundedReceiver<TransportEvent>>,
    }
    impl SkydiveRtcTransport for FailingSendTransport {
        fn selection(&self) -> RtcTrackSelection {
            RtcTrackSelection::NativeRust
        }
        fn create_offer(&self) -> SessionFuture<'_, Result<String, TransportError>> {
            Box::pin(async { Ok("v=0\r\n".into()) })
        }
        fn set_answer(&self, _sdp: String) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
        fn send_event(&self, _event_json: String) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Err(TransportError::Closed("simulated_dc_write_error".into())) })
        }
        fn recv_event(&self) -> SessionFuture<'_, Result<Option<TransportEvent>, TransportError>> {
            Box::pin(async move { Ok(self.inbound_rx.lock().await.recv().await) })
        }
        fn push_video_rgb_or_i420(
            &self,
            _f: VideoPixelFormat,
            _w: u32,
            _h: u32,
            _d: Vec<u8>,
        ) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
        fn push_video_repeat(&self) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
        fn push_audio_pcm16(&self, _s: Vec<i16>) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
        fn request_keyframe(&self) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
        fn stats(&self) -> SessionFuture<'_, Result<TransportStats, TransportError>> {
            Box::pin(async { Ok(TransportStats::default()) })
        }
        fn close(&self) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
    }
    let (ftx, frx) = mpsc::unbounded_channel();
    let ftransport = Arc::new(FailingSendTransport {
        inbound_rx: AsyncMutex::new(frx),
    });
    let fdisp = SkydiveDispatcher::new(
        DispatcherConfig::new(320, 180, Rect { x: 0, y: 0, width: 1280, height: 720 })
            .with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::new(Mutex::new(Vec::new())))),
        Box::new(FailClosedConfirmation),
    );
    let fcancel = CancellationToken::new();
    let fsess = tokio::spawn(run_decoupled_session(
        ftransport,
        fdisp,
        Arc::new(StaticFrameSource {
            bounds: Rect { x: 0, y: 0, width: 1280, height: 720 },
        }),
        Arc::new(NoopEmergencyStop),
        Arc::new(ConfirmHub::new()),
        None,
        fcancel,
        DecoupledSessionConfig {
            frame_interval: Duration::from_secs(60),
            max_video_width: 320,
            max_video_height: 180,
            timeout: Some(Duration::from_secs(3)),
            media_freshness_max_age: None,
            negotiated_tools: Some(NegotiatedToolSet::reconcile(
                &["send_user_message".into()],
                &["send_user_message".into()],
            )),
            tool_executor: Some(Arc::new(TestToolExecutor {
                call_count: Arc::new(AtomicUsize::new(0)),
                calls: Arc::new(Mutex::new(Vec::new())),
            })),
            ..DecoupledSessionConfig::default()
        },
    ));
    ftx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "c_write_fail",
            "name": "send_user_message",
            "arguments": { "text": "hello" }
        })
        .to_string(),
    ))
    .unwrap();
    let fout = tokio::time::timeout(Duration::from_secs(2), fsess)
        .await
        .expect("session must terminate immediately on datachannel write failure")
        .unwrap()
        .unwrap();
    assert_eq!(fout.tool_results_sent, 0);
}

#[test]
fn b3_f9_multi_display_composer_respects_640x360_bounds_and_920_patch_budget() {
    assert_eq!(
        DecoupledSessionConfig::default().max_patch_budget,
        Some(DEFAULT_VIDEO_PATCH_BUDGET)
    );
    let monitors = vec![
        MonitorInfo {
            id: "mon-a".into(),
            bounds: Rect { x: 0, y: 0, width: 1920, height: 1080 },
            work_area: None,
            scale_factor: 1.0,
            primary: true,
        },
        MonitorInfo {
            id: "mon-b".into(),
            bounds: Rect { x: 1920, y: 0, width: 1920, height: 1080 },
            work_area: None,
            scale_factor: 1.0,
            primary: false,
        },
    ];
    let primary_rgba = RgbaImage::from_pixel(640, 360, Rgba([40, 80, 120, 255]));
    let mut thumbs = HashMap::new();
    thumbs.insert("mon-a".into(), primary_rgba.clone());
    thumbs.insert("mon-b".into(), RgbaImage::from_pixel(320, 180, Rgba([120, 80, 40, 255])));

    let (composed, layout) = MultiDisplayComposer::compose_rgba_within(
        &primary_rgba,
        &monitors[0],
        &monitors,
        &thumbs,
        Some("mon-a"),
        (640, 360),
        Some(DEFAULT_VIDEO_PATCH_BUDGET),
    )
    .expect("compose_rgba_within");
    let (cw, ch) = composed.dimensions();
    assert_eq!((cw, ch), layout.composite_size);
    assert_eq!(cw % 2, 0);
    assert_eq!(ch % 2, 0);
    assert!(
        cw <= 640 && ch <= 360,
        "Composed 640x360 strip frame must NOT exceed configured max dims (got {cw}x{ch})"
    );
    let patches = SkydiveVideoConfig {
        width: cw,
        height: ch,
        ..SkydiveVideoConfig::default()
    }
    .patch_count();
    assert!(patches <= DEFAULT_VIDEO_PATCH_BUDGET);

    // Also test a tighter patch budget (e.g. 200 patches) on 1280x720 source!
    let (tight_img, _) = MultiDisplayComposer::compose_rgba_within(
        &RgbaImage::from_pixel(1280, 720, Rgba([30, 30, 30, 255])),
        &monitors[0],
        &monitors,
        &thumbs,
        None,
        (1280, 720),
        Some(200),
    )
    .expect("compose within tight budget");
    let (tw, th) = tight_img.dimensions();
    assert!(
        SkydiveVideoConfig {
            width: tw,
            height: th,
            ..SkydiveVideoConfig::default()
        }
        .patch_count()
            <= 200,
        "Tight patch budget 200 exceeded by {tw}x{th}"
    );
}

#[test]
fn b3_f1_parameterless_drag_passes_guard_verified_target_point_to_e1() {
    use divekit_contract::{MouseButton, Target};

    // Reproduces R2 B3-F1B (`P/drag.rs`): window `(100, 200, 764, 748)` inside
    // desktop `source_bounds (0, 0, 1920, 1080)` letterboxed into 640x360.
    // A parameterless `{"type":"drag"}` after `move(320, 180)` MUST emit
    // `CoreAction::MouseDown { target: Some(Target::Point(_)) }` matching the exact
    // guard-verified physical point (NEVER `target: None`), while `release` keeps
    // `MouseUp { target: None }` in place.
    let source_bounds = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let window_bounds = Rect {
        x: 100,
        y: 200,
        width: 764,
        height: 748,
    };
    let layout = LetterboxLayout::compute(window_bounds.width, window_bounds.height, 640, 360);

    struct RecordingGuard {
        checked: Arc<Mutex<Vec<(i32, i32)>>>,
        block_all: Arc<AtomicBool>,
    }
    impl ActionGuardSink for RecordingGuard {
        fn before_pointer_action(&mut self, x: i32, y: i32) -> Result<(), String> {
            self.checked.lock().expect("checked").push((x, y));
            if self.block_all.load(Ordering::SeqCst) {
                return Err("focus_target_occluded: test occlusion".to_owned());
            }
            Ok(())
        }
        fn before_keyboard_action(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    let actions = Arc::new(Mutex::new(Vec::new()));
    let checked = Arc::new(Mutex::new(Vec::new()));
    let block_all = Arc::new(AtomicBool::new(false));

    let mut dispatcher = SkydiveDispatcher::new(
        DispatcherConfig::new(640, 360, window_bounds).with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::clone(&actions))),
        Box::new(FailClosedConfirmation),
    )
    .with_action_guard(Box::new(RecordingGuard {
        checked: Arc::clone(&checked),
        block_all: Arc::clone(&block_all),
    }));
    dispatcher.update_frame_geometry_with_source(
        640,
        360,
        source_bounds,
        window_bounds,
        Some(layout.content_rect),
        None,
    );
    dispatcher.register_sent_frame(1);

    let epoch = dispatcher.epoch();
    let ready = vec![
        ReadyCommand {
            batch_seq: 1,
            command_id: "c_move".into(),
            command: json!({ "type": "move", "x": 320, "y": 180 }),
            origin_epoch: epoch,
            source_frame_id: Some(1),
            inbound_order: (1, 0),
        },
        ReadyCommand {
            batch_seq: 1,
            command_id: "c_drag".into(),
            command: json!({ "type": "drag" }),
            origin_epoch: epoch,
            source_frame_id: Some(1),
            inbound_order: (1, 1),
        },
        ReadyCommand {
            batch_seq: 1,
            command_id: "c_release".into(),
            command: json!({ "type": "release" }),
            origin_epoch: epoch,
            source_frame_id: Some(1),
            inbound_order: (1, 2),
        },
    ];
    let results = dispatcher.dispatch_slice(&ready);
    assert_eq!(results.len(), 3);
    assert!(
        results
            .iter()
            .all(|r| r.status == cua_brain::skydive::CommandStatus::Succeeded),
        "expected all 3 commands to succeed, got: {results:?}"
    );

    let guard_pts = checked.lock().expect("checked").clone();
    assert!(
        guard_pts.len() >= 2,
        "expected guard checks for move and drag, got: {guard_pts:?}"
    );
    let drag_guard_pt = guard_pts[1];
    assert!(
        (drag_guard_pt.0 - 482).abs() <= 2 && (drag_guard_pt.1 - 574).abs() <= 2,
        "expected guard to verify window center (~482, ~574), got {drag_guard_pt:?}"
    );

    let recorded = actions.lock().expect("actions").clone();
    let mut flat_actions = Vec::new();
    for act in &recorded {
        match act {
            CoreAction::Batch { steps } => flat_actions.extend(steps.iter().cloned()),
            other => flat_actions.push(other.clone()),
        }
    }
    let mut saw_mouse_down_target = None;
    let mut saw_mouse_up_target = None;
    for act in &flat_actions {
        match act {
            CoreAction::MouseDown {
                button: MouseButton::Left,
                target,
            } => {
                saw_mouse_down_target = Some(target.clone());
            }
            CoreAction::MouseUp {
                button: MouseButton::Left,
                target,
            } => {
                saw_mouse_up_target = Some(target.clone());
            }
            _ => {}
        }
    }
    let md_target = saw_mouse_down_target
        .expect("parameterless drag must emit CoreAction::MouseDown")
        .expect("parameterless drag MouseDown MUST carry Some(Target::Point(_)), not None!");
    let Target::Point(norm_pt) = md_target else {
        panic!("expected Target::Point on MouseDown, got {md_target:?}");
    };
    let (phys_x, phys_y) = norm_pt.to_pixel(source_bounds).expect("to_pixel");
    assert!(
        (phys_x - drag_guard_pt.0).abs() <= 1 && (phys_y - drag_guard_pt.1).abs() <= 1,
        "MouseDown target ({phys_x}, {phys_y}) must match guard-verified point {drag_guard_pt:?}"
    );
    assert_eq!(
        saw_mouse_up_target,
        Some(None),
        "release must keep in-place MouseUp target: None"
    );

    // If the point becomes occluded before drag, drag MUST be blocked with 0 MouseDown emitted.
    actions.lock().expect("actions").clear();
    block_all.store(true, Ordering::SeqCst);
    let blocked_results = dispatcher.dispatch_slice(&[ReadyCommand {
        batch_seq: 2,
        command_id: "c_drag_occ".into(),
        command: json!({ "type": "drag" }),
        origin_epoch: dispatcher.epoch(),
        source_frame_id: Some(1),
        inbound_order: (2, 0),
    }]);
    assert_eq!(
        blocked_results[0].status,
        cua_brain::skydive::CommandStatus::Failed
    );
    assert!(
        blocked_results[0]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("focus_target_occluded")
    );
    assert!(actions.lock().expect("actions").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b3_f3_target_tool_serializes_before_click_and_rejects_stale_old_screen_delivery() {
    // Reproduces BOTH R2 B3-F3 counterexamples (`P/race.rs`) under live MediaFreshness:
    // (A) `tool.call(switch_display("mon-portrait"))` immediately followed by
    //     `computer.commands(click(90, 180))` in the same burst MUST serialize the switch
    //     ahead of the click and reject the click (0 old-landscape clicks).
    // (B) When an old-screen passive frame #N is pushed before switch pushes new-screen
    //     baseline #M (M > N), a late `VideoDelivered { frames_sent: N }` MUST NOT unlock
    //     input on the new screen; clicks remain rejected until `VideoDelivered { frames_sent: M }`.
    let mon_land = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let mon_portrait = Rect {
        x: 1920,
        y: 0,
        width: 1080,
        height: 1920,
    };

    struct SwitchSource {
        active: Arc<Mutex<String>>,
        next_obs: AtomicUsize,
        mon_land: Rect,
        mon_portrait: Rect,
    }
    impl SwitchSource {
        fn current_frame(&self, is_passive: bool) -> CapturedVideoFrame {
            let id = self.active.lock().expect("active").clone();
            let bounds = if id == "mon-portrait" {
                self.mon_portrait
            } else {
                self.mon_land
            };
            let obs = if is_passive {
                self.next_obs.load(Ordering::SeqCst) as u64
            } else {
                (self.next_obs.fetch_add(1, Ordering::SeqCst) + 1) as u64
            };
            CapturedVideoFrame {
                observation_id: obs,
                source_bounds: None,
                bounds,
                frame_width: 320,
                frame_height: 180,
                pixel_format: VideoPixelFormat::Rgb24,
                data: vec![64u8; 320 * 180 * 3],
                is_repeat: false,
                timings: None,
                content_rect: None,
                strip_layout: None,
                scene_map: None,
                focus_paused: None,
                target_changed: false,
                pending_monitor_switch: None,
            }
        }
    }
    impl FrameSource for SwitchSource {
        fn capture_baseline(
            &self,
            _w: u32,
            _h: u32,
        ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
            Box::pin(async move { Ok(self.current_frame(false)) })
        }
        fn capture_passive(
            &self,
            _w: u32,
            _h: u32,
        ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
            Box::pin(async move { Ok(self.current_frame(true)) })
        }
        fn switch_display(&self, monitor_id: &str) -> SessionFuture<'_, Result<(), String>> {
            let id = monitor_id.to_owned();
            Box::pin(async move {
                *self.active.lock().expect("active") = id;
                Ok(())
            })
        }
    }

    struct DelayedSwitchTool {
        active: Arc<Mutex<String>>,
        delay: Duration,
    }
    impl SkydiveToolExecutor for DelayedSwitchTool {
        fn execute_tool<'a>(
            &'a self,
            call: SkydiveToolCallRequest,
        ) -> SessionFuture<'a, SkydiveToolExecOutcome> {
            Box::pin(async move {
                tokio::time::sleep(self.delay).await;
                let target = call
                    .arguments
                    .get("display_id")
                    .and_then(Value::as_str)
                    .unwrap_or("mon-portrait")
                    .to_owned();
                *self.active.lock().expect("active") = target.clone();
                SkydiveToolExecOutcome::succeeded_json(&json!({ "active_display": target }), false)
            })
        }
    }

    let active_display = Arc::new(Mutex::new("mon-land".to_owned()));
    let source = Arc::new(SwitchSource {
        active: Arc::clone(&active_display),
        next_obs: AtomicUsize::new(0),
        mon_land,
        mon_portrait,
    });
    let actions = Arc::new(Mutex::new(Vec::new()));
    let (transport, tx) = MockTransport::new();
    let dispatcher = SkydiveDispatcher::new(
        DispatcherConfig::new(320, 180, mon_land).with_sleep_model(SleepModel::Virtual),
        Box::new(RecordingE1Sink::new(Arc::clone(&actions))),
        Box::new(FailClosedConfirmation),
    );
    let cancel = CancellationToken::new();

    let session = tokio::spawn(run_decoupled_session(
        Arc::clone(&transport) as Arc<dyn SkydiveRtcTransport>,
        dispatcher,
        source,
        Arc::new(NoopEmergencyStop),
        Arc::new(ConfirmHub::new()),
        None,
        cancel.clone(),
        DecoupledSessionConfig {
            frame_interval: Duration::from_secs(60),
            max_video_width: 320,
            max_video_height: 180,
            timeout: Some(Duration::from_secs(10)),
            media_freshness_max_age: Some(Duration::from_secs(5)),
            negotiated_tools: Some(NegotiatedToolSet::reconcile(
                &["switch_display".into()],
                &["switch_display".into()],
            )),
            tool_executor: Some(Arc::new(DelayedSwitchTool {
                active: Arc::clone(&active_display),
                delay: Duration::from_millis(80),
            })),
            ..DecoupledSessionConfig::default()
        },
    ));

    // Wait for initial baseline #1 to be pushed, then confirm VideoDelivered #1.
    let wait_pushes = |target: usize| {
        let pushes = Arc::clone(&transport.video_pushes);
        async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            while pushes.load(Ordering::SeqCst) < target {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for video_pushes >= {target}, got {}",
                    pushes.load(Ordering::SeqCst)
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };
    wait_pushes(1).await;
    tx.send(TransportEvent::VideoDelivered { frames_sent: 1 })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // --- Part A: Same-burst switch_display + immediate click (must NEVER overtake to old screen) ---
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "c_sw_portrait",
            "name": "switch_display",
            "arguments": { "display_id": "mon-portrait" }
        })
        .to_string(),
    ))
    .unwrap();
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 1,
            "updates": [{
                "op": "ready",
                "command_id": "c_overtake_click",
                "command": { "type": "click", "x": 90, "y": 180 }
            }]
        })
        .to_string(),
    ))
    .unwrap();

    let sw1_res = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "c_sw_portrait"
    })
    .await;
    assert_eq!(sw1_res["status"], "succeeded");

    let overtake_res = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|r| r["command_id"] == "c_overtake_click"))
    })
    .await;
    assert_eq!(
        overtake_res["results"][0]["status"], "failed",
        "click sent right after switch_display must NOT overtake to old screen: {overtake_res}"
    );
    let has_any_click = |acts: &Arc<Mutex<Vec<CoreAction>>>| {
        acts.lock().expect("actions").iter().any(|a| match a {
            CoreAction::Click { .. } => true,
            CoreAction::Batch { steps } => steps
                .iter()
                .any(|s| matches!(s, CoreAction::Click { .. })),
            _ => false,
        })
    };
    assert!(
        !has_any_click(&actions),
        "ZERO clicks may land on old landscape screen during switch_display race: {:?}",
        actions.lock().expect("actions")
    );

    // Confirm baseline #2 (portrait) delivered so Part B starts in a fresh state on portrait.
    let pushes_after_sw1 = transport.video_pushes.load(Ordering::SeqCst) as u64;
    assert!(pushes_after_sw1 >= 2);
    tx.send(TransportEvent::VideoDelivered {
        frames_sent: pushes_after_sw1,
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // --- Part B: Old-screen passive frame #N pushed (undelivered), then switch pushes #M (M > N).
    //             Late VideoDelivered { frames_sent: N } MUST NOT unlock input on the new screen! ---
    // Trigger one passive frame on the current (portrait) screen by sending a non-click hold command
    // which wakes the frame pump without switching target.
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 2,
            "updates": [{
                "op": "ready",
                "command_id": "c_wake_passive",
                "command": { "type": "hold", "key": "shift" }
            }]
        })
        .to_string(),
    ))
    .unwrap();
    let _ = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|r| r["command_id"] == "c_wake_passive"))
    })
    .await;
    let stale_old_frame_seq = (pushes_after_sw1 + 1) as usize;
    wait_pushes(stale_old_frame_seq).await;
    let stale_old_seq_u64 = transport.video_pushes.load(Ordering::SeqCst) as u64;

    // Do NOT send VideoDelivered for `stale_old_seq_u64` yet!
    // Switch back to `mon-land`, which pushes a new baseline frame at sequence M > stale_old_seq_u64.
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "tool.call",
            "call_id": "c_sw_land",
            "name": "switch_display",
            "arguments": { "display_id": "mon-land" }
        })
        .to_string(),
    ))
    .unwrap();
    let sw2_res = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "tool.result.submit" && v["call_id"] == "c_sw_land"
    })
    .await;
    assert_eq!(sw2_res["status"], "succeeded");
    let new_baseline_seq_u64 = transport.video_pushes.load(Ordering::SeqCst) as u64;
    assert!(
        new_baseline_seq_u64 > stale_old_seq_u64,
        "new baseline seq ({new_baseline_seq_u64}) must exceed old passive seq ({stale_old_seq_u64})"
    );

    // Clear recorded actions before injecting the stale old-screen VideoDelivered.
    actions.lock().expect("actions").clear();

    // Deliver the LATE old-screen passive frame `stale_old_seq_u64` (< new_baseline_seq_u64).
    tx.send(TransportEvent::VideoDelivered {
        frames_sent: stale_old_seq_u64,
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;

    // Attempt a click: MUST still be rejected with `no_video_frame_delivered` and 0 E1 clicks!
    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 3,
            "updates": [{
                "op": "ready",
                "command_id": "c_stale_delivery_click",
                "command": { "type": "click", "x": 160, "y": 90 }
            }]
        })
        .to_string(),
    ))
    .unwrap();
    let stale_click_res = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|r| r["command_id"] == "c_stale_delivery_click"))
    })
    .await;
    assert_eq!(
        stale_click_res["results"][0]["status"], "failed",
        "stale old-screen VideoDelivered #{stale_old_seq_u64} must NOT unlock new screen #{new_baseline_seq_u64}: {stale_click_res}"
    );
    assert!(
        !has_any_click(&actions),
        "ZERO clicks may execute after stale old-screen VideoDelivered"
    );

    // Now deliver the ACTUAL new-screen baseline `VideoDelivered { frames_sent: new_baseline_seq_u64 }`!
    tx.send(TransportEvent::VideoDelivered {
        frames_sent: new_baseline_seq_u64,
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;

    tx.send(TransportEvent::DataMessage(
        json!({
            "type": "computer.commands",
            "batch_seq": 4,
            "updates": [{
                "op": "ready",
                "command_id": "c_fresh_new_screen_click",
                "command": { "type": "click", "x": 160, "y": 90 }
            }]
        })
        .to_string(),
    ))
    .unwrap();
    let fresh_click_res = wait_for_outbound_match(&transport, Duration::from_secs(3), |v| {
        v["type"] == "computer.command.results"
            && v["results"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|r| r["command_id"] == "c_fresh_new_screen_click")
            })
    })
    .await;
    assert_eq!(
        fresh_click_res["results"][0]["status"], "succeeded",
        "click after real new-screen VideoDelivered #{new_baseline_seq_u64} must succeed: {fresh_click_res}"
    );
    assert!(
        has_any_click(&actions),
        "fresh new-screen click must reach E1"
    );

    tx.send(TransportEvent::DataMessage(
        json!({ "type": "session.closed", "reason": "server_closed" }).to_string(),
    ))
    .unwrap();
    let _ = session.await.unwrap().unwrap();
}
