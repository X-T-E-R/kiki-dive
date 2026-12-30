//! Integration tests for the single host `DiveToolCatalog` projections
//! (`zenpi` + Skydive) and the Skydive 48 kHz `AudioDuplexGate` uplink.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_brain::catalog::{DeliveryPort, DiveToolCatalog, ToolChannel, ViewFilter};
use cua_brain::skydive::protocol::AUDIO_CLEAR_FRAME;
use cua_brain::skydive::transport::{
    RtcTrackSelection, SkydiveRtcTransport, TransportEvent, TransportFuture, TransportStats,
    VideoPixelFormat,
};
use cua_brain::skydive::{
    BootstrapRequest, DisplayController, DisplayListSnapshot, DisplayStrategy,
    DisplaySwitchReceipt, NegotiatedToolSet, SessionFuture, SharedToolAuthorization,
    SkydiveToolCallRequest, SkydiveToolExecOutcome, SkydiveToolExecutor, ToolRouter,
    validate_projected_wire_tool,
};
use cua_brain::turn_engine::{
    CallInvocationMeta, FallbackPort, ScriptedTurnBackend, ScriptedTurnCompletion,
    ScriptedTurnRequest, ToolError as EngineToolError, ToolHost, TurnEngineConfig, TurnRequest,
    TurnToolCall, open_scripted_turn_session,
};
use divekit_contract::{MonitorInfo, Rect};
use kiki_dive_contract::{EffectiveAudioInput, EffectiveDelivery, EffectiveDuplex, MicMode};
use cua_targets::{
    AndroidDeviceRecord, AndroidPhoneAdapter, GuardedRemoteTarget, McpClientRegistry,
    PhoneActionReceipt, PhoneRuntimeBridge, PhoneScreenshot, RemoteTargetAction,
    RemoteTargetAdapter, TargetCapabilities, TargetDeviceInfo, TargetDeviceState, TargetError,
    TargetKind, TargetToolRunner, parse_adb_devices_l,
};
use kiki_dive_runtime::audio::{AudioDuplexGate, AudioError, Pcm};
use kiki_dive_runtime::delivery::{
    ArcDeliveryPort, DeliveryClock, DeliveryStore, ManualDeliveryClock, RuntimeEventHub,
    StoredEntryKind, UserMessageDeliveryService,
};
use kiki_dive_runtime::models::tts::TtsSynthesisRequest;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use kiki_dive_cli::skydive_audio::{
    AudioUplinkController, AudioUplinkError, SkydiveAudioUplinkConfig, UplinkPcmInput,
    spawn_skydive_audio_uplink,
};
use kiki_dive_cli::tool_wiring::{
    DeliveryFallbackPort, FrozenViewSkydiveExecutor, FrozenViewZenpiCatalog, HostInvocationConfig,
    all_tool_capabilities, host_target_channels, register_display_tools,
    register_target_runner,
};

struct ScriptedBackend {
    responses: Mutex<VecDeque<Result<ScriptedTurnCompletion, String>>>,
    observed_turns: Mutex<Vec<String>>,
    requests: AtomicUsize,
}

impl ScriptedBackend {
    fn new(responses: Vec<ScriptedTurnCompletion>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().map(Ok).collect()),
            observed_turns: Mutex::new(Vec::new()),
            requests: AtomicUsize::new(0),
        }
    }

    fn observed_turns(&self) -> Vec<String> {
        self.observed_turns
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl ScriptedTurnBackend for ScriptedBackend {
    fn complete(
        &self,
        request: ScriptedTurnRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<ScriptedTurnCompletion, String> {
        if is_cancelled() {
            return Err("cancelled".into());
        }
        self.requests.fetch_add(1, Ordering::SeqCst);
        {
            let mut observed = self
                .observed_turns
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            observed.extend(request.turn_contents);
        }
        self.responses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
            .unwrap_or_else(|| Err("unexpected extra model request".into()))
    }
}

fn completion_tool_calls(calls: Vec<TurnToolCall>) -> ScriptedTurnCompletion {
    ScriptedTurnCompletion {
        tool_calls: calls,
        ..ScriptedTurnCompletion::default()
    }
}

fn completion_text(text: &str) -> ScriptedTurnCompletion {
    ScriptedTurnCompletion {
        content: text.to_owned(),
        ..ScriptedTurnCompletion::default()
    }
}

fn invocation_meta(call_id: &str) -> CallInvocationMeta {
    CallInvocationMeta {
        session_id: "zenpi-session-1".to_owned(),
        turn_id: "turn-1".to_owned(),
        call_id: call_id.to_owned(),
        input_segment: 0,
        delivery_conclude_eligible: false,
    }
}

#[derive(Default)]
struct MockDisplayController {
    switched: Mutex<Vec<String>>,
}

impl DisplayController for MockDisplayController {
    fn list_displays(&self) -> SessionFuture<'_, Result<DisplayListSnapshot, String>> {
        Box::pin(async move {
            Ok(DisplayListSnapshot {
                strategy: DisplayStrategy::PrimaryOnly,
                active_display_id: Some("disp-1".to_owned()),
                pointer_display_id: Some("disp-1".to_owned()),
                allowed_monitor_ids: Some(vec!["disp-1".to_owned(), "disp-2".to_owned()]),
                displays: vec![
                    MonitorInfo {
                        id: "disp-1".to_owned(),
                        bounds: Rect {
                            x: 0,
                            y: 0,
                            width: 1280,
                            height: 720,
                        },
                        scale_factor: 1.0,
                        primary: true,
                        work_area: None,
                    },
                    MonitorInfo {
                        id: "disp-2".to_owned(),
                        bounds: Rect {
                            x: 1280,
                            y: 0,
                            width: 1920,
                            height: 1080,
                        },
                        scale_factor: 1.0,
                        primary: false,
                        work_area: None,
                    },
                ],
            })
        })
    }

    fn switch_display(
        &self,
        display_id: String,
    ) -> SessionFuture<'_, Result<DisplaySwitchReceipt, String>> {
        Box::pin(async move {
            self.switched
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(display_id.clone());
            if display_id == "disp-2" {
                Ok(DisplaySwitchReceipt {
                    display_id,
                    bounds: Rect {
                        x: 1280,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    observation_id: 77,
                    frame_width: 1280,
                    frame_height: 720,
                    released_inputs_count: 0,
                })
            } else {
                Err("display_not_authorized: display is not in the authorized set".into())
            }
        })
    }
}

#[derive(Default)]
struct MockAdb {
    calls: Mutex<Vec<Vec<String>>>,
}

impl MockAdb {
    fn calls(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl PhoneRuntimeBridge for MockAdb {
    fn discover_devices<'a>(
        &'a self,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<AndroidDeviceRecord>, TargetError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(vec!["devices".to_owned()]);
            Ok(parse_adb_devices_l(
                "List of devices attached\nAUTH123                device product:test model:Mock device:mock transport_id:1\nUNAUTH456              device product:test model:Mock device:mock transport_id:2\n",
            ))
        })
    }

    fn screenshot_png<'a>(
        &'a self,
        _serial: &'a str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneScreenshot, TargetError>> {
        Box::pin(async { Err(TargetError::Protocol("unused in host_wiring".to_owned())) })
    }

    fn tap<'a>(
        &'a self,
        serial: &'a str,
        x: u32,
        y: u32,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
        let s = serial.to_owned();
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(vec!["tap".to_owned(), s, x.to_string(), y.to_string()]);
            Ok(PhoneActionReceipt::confirmed())
        })
    }

    fn swipe<'a>(
        &'a self,
        serial: &'a str,
        _x1: u32,
        _y1: u32,
        _x2: u32,
        _y2: u32,
        _duration_ms: u32,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
        let s = serial.to_owned();
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(vec!["swipe".to_owned(), s]);
            Ok(PhoneActionReceipt::confirmed())
        })
    }

    fn text<'a>(
        &'a self,
        serial: &'a str,
        _text: &'a str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
        let s = serial.to_owned();
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(vec!["text".to_owned(), s]);
            Ok(PhoneActionReceipt::confirmed())
        })
    }

    fn keyevent<'a>(
        &'a self,
        serial: &'a str,
        _keycode: &'a str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
        let s = serial.to_owned();
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(vec!["keyevent".to_owned(), s]);
            Ok(PhoneActionReceipt::confirmed())
        })
    }
}

struct MockRemote;

impl RemoteTargetAdapter for MockRemote {
    fn target_id(&self) -> &str {
        "remote:mock-1"
    }

    fn provider(&self) -> &str {
        "mock-remote"
    }

    fn inspect<'a>(
        &'a self,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TargetDeviceInfo, TargetError>> {
        Box::pin(async move {
            Ok(TargetDeviceInfo {
                id: "remote:mock-1".to_owned(),
                kind: TargetKind::RemoteDesktop,
                label: "Mock Remote".to_owned(),
                state: TargetDeviceState::OnlineControllable,
                provider: Some("mock-remote".to_owned()),
                resource_id: None,
                bounds: None,
                latency_ms: None,
                capabilities: TargetCapabilities::default(),
                detail: None,
            })
        })
    }

    fn connect<'a>(
        &'a self,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TargetDeviceInfo, TargetError>> {
        self.inspect(cancel)
    }

    fn disconnect<'a>(
        &'a self,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), TargetError>> {
        Box::pin(async { Ok(()) })
    }

    fn execute_action<'a>(
        &'a self,
        action: RemoteTargetAction,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move { Ok(json!({ "action": action })) })
    }
}

fn collect_schema_keys(value: &Value, key: &str, found: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (name, child) in map {
                if name == key {
                    found.push(name.clone());
                }
                collect_schema_keys(child, key, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_schema_keys(item, key, found);
            }
        }
        _ => {}
    }
}

fn scoped_snapshots(
    service: &UserMessageDeliveryService,
    session_id: &str,
) -> Vec<StoredEntryKind> {
    service
        .tracked_snapshots()
        .into_iter()
        .filter(|entry| entry.session_id == session_id)
        .map(|entry| entry.kind)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unique_dive_tool_catalog_projects_to_both_zenpi_and_skydive() {
    let temp = tempfile::tempdir().expect("tempdir");

    let delivery_config = EffectiveDelivery::default();
    let delivery_clock: Arc<dyn DeliveryClock> = ManualDeliveryClock::new(0);
    let delivery_gate = AudioDuplexGate::new();
    let delivery_store = DeliveryStore::open_in_memory().expect("in-memory delivery store");
    let service = UserMessageDeliveryService::new(
        delivery_store,
        RuntimeEventHub::default(),
        None,
        delivery_gate,
        None,
        Some(delivery_clock),
        delivery_config.clone(),
        TtsSynthesisRequest::default(),
    );
    let port: Arc<dyn DeliveryPort> = Arc::new(ArcDeliveryPort(Arc::clone(&service)));

    // One single catalog hosting B1 + B3 + B4 tools.
    let mut catalog = DiveToolCatalog::with_builtin_delivery().expect("builtin delivery entries");
    let display_controller = Arc::new(MockDisplayController::default());
    register_display_tools(&mut catalog, display_controller.clone())
        .expect("register display tools");

    let adb = Arc::new(MockAdb::default());
    let phone = AndroidPhoneAdapter::from_runtime_bridge(
        Arc::clone(&adb) as Arc<dyn PhoneRuntimeBridge>,
    )
        .with_allowed_serials(["AUTH123"])
        .expect("authorize serial AUTH123");
    register_target_runner(
        &mut catalog,
        Arc::new(phone) as Arc<dyn TargetToolRunner>,
        host_target_channels(),
    )
    .expect("register Android target runner");

    let mcp_registry = Arc::new(McpClientRegistry::new());
    register_target_runner(
        &mut catalog,
        Arc::clone(&mcp_registry) as Arc<dyn TargetToolRunner>,
        host_target_channels(),
    )
    .expect("register MCP registry");

    let remote = Arc::new(GuardedRemoteTarget::new(Arc::new(MockRemote)));
    register_target_runner(
        &mut catalog,
        remote as Arc<dyn TargetToolRunner>,
        host_target_channels(),
    )
    .expect("register guarded remote target");

    // ---------------- zenpi projection ----------------
    let zenpi_session = "zenpi-session-1";
    let zenpi_invocation = HostInvocationConfig::new(
        zenpi_session,
        "task-zenpi-1",
        service.authority_epoch(),
    )
    .with_delivery_config(delivery_config.clone())
    .with_delivery_port(Arc::clone(&port));
    let zenpi_caps = all_tool_capabilities();
    let zenpi_view = Arc::new(catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: zenpi_caps.clone(),
        user_grants: zenpi_caps.clone(),
        is_root_session: true,
    }));
    let zenpi_catalog: Arc<dyn ToolHost> = Arc::new(FrozenViewZenpiCatalog::new(
        Arc::clone(&zenpi_view),
        zenpi_invocation.clone(),
    ));
    let fallback_port: Arc<dyn FallbackPort> = Arc::new(DeliveryFallbackPort::new(
        Arc::clone(&service),
        zenpi_invocation.clone(),
    ));

    // Direct catalog invocations through the zenpi projection.
    let displays = zenpi_catalog
        .invoke("list_displays", Some(invocation_meta("direct-list")), json!({}))
        .await
        .expect("list_displays via zenpi catalog");
    assert_eq!(displays.output["active_display_id"], "disp-1");
    assert_eq!(displays.output["displays"][0]["id"], "disp-1");
    assert_eq!(displays.output["displays"][1]["id"], "disp-2");
    assert!(displays.delivery_ticket.is_none());

    let switched = zenpi_catalog
        .invoke(
            "switch_display",
            Some(invocation_meta("direct-switch")),
            json!({"display_id": "disp-2"}),
        )
        .await
        .expect("switch_display via zenpi catalog");
    assert_eq!(switched.output["switched"], true);
    assert_eq!(switched.output["display_id"], "disp-2");
    assert_eq!(switched.output["frame_width"], 1280);
    assert_eq!(
        display_controller
            .switched
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_slice(),
        ["disp-2"]
    );

    let devices = zenpi_catalog
        .invoke("phone_devices", Some(invocation_meta("direct-devices")), json!({}))
        .await
        .expect("phone_devices via zenpi catalog");
    let devices_text = devices.output.to_string();
    assert!(
        devices_text.contains("AUTH123") && devices_text.contains("UNAUTH456"),
        "phone_devices must report both attached devices: {devices_text}"
    );

    // Unauthorized serial fails closed in the zenpi projection.
    let bad_tap = zenpi_catalog
        .invoke(
            "phone_tap",
            Some(invocation_meta("direct-bad-tap")),
            json!({"serial": "UNAUTH456", "x": 5, "y": 6}),
        )
        .await;
    match bad_tap {
        Err(EngineToolError::PolicyDenied { tool, .. }) => assert_eq!(tool, "phone_tap"),
        other => panic!("unauthorized phone_tap must fail closed with PolicyDenied, got {other:?}"),
    }

    // Authorized serial executes through the real Android adapter.
    let good_tap = zenpi_catalog
        .invoke(
            "phone_tap",
            Some(invocation_meta("direct-good-tap")),
            json!({"serial": "AUTH123", "x": 10, "y": 20}),
        )
        .await
        .expect("authorized phone_tap via zenpi catalog");
    assert_eq!(good_tap.output["ok"], true, "authorized tap output: {}", good_tap.output);
    assert_eq!(good_tap.output["serial"], "AUTH123");

    // Real HostDeliveryTicket from UserMessageDeliveryService via the zenpi projection.
    let direct_message = zenpi_catalog
        .invoke(
            "send_user_message",
            Some(invocation_meta("direct-progress")),
            json!({"text": "direct progress", "continue_work": true}),
        )
        .await
        .expect("send_user_message via zenpi catalog");
    assert_eq!(direct_message.output["accepted"], true);
    let direct_ticket = direct_message
        .delivery_ticket
        .clone()
        .expect("real HostDeliveryTicket from delivery port");
    assert!(!direct_ticket.accepted_id.is_empty());
    assert!(!direct_ticket.wants_stop);

    // Scripted root turns through the neutral turn engine session.
    let backend = Arc::new(ScriptedBackend::new(vec![
        completion_tool_calls(vec![
            TurnToolCall {
                id: "call_send_1".to_owned(),
                name: "send_user_message".to_owned(),
                arguments: json!({"text": "working on it", "continue_work": true}),
            },
            TurnToolCall {
                id: "call_list_1".to_owned(),
                name: "list_displays".to_owned(),
                arguments: json!({}),
            },
        ]),
        completion_tool_calls(vec![
            TurnToolCall {
                id: "call_devices_1".to_owned(),
                name: "phone_devices".to_owned(),
                arguments: json!({}),
            },
            TurnToolCall {
                id: "call_artifact_1".to_owned(),
                name: "send_artifact".to_owned(),
                arguments: json!({"title": "Report", "kind": "markdown", "content": "# Report"}),
            },
            TurnToolCall {
                id: "call_tap_bad".to_owned(),
                name: "phone_tap".to_owned(),
                arguments: json!({"serial": "UNAUTH456", "x": 10, "y": 20}),
            },
        ]),
        completion_text("all done"),
        completion_text("all done again"),
    ]));
    let engine_config = {
        let mut config = TurnEngineConfig::new(temp.path());
        config.enable_read_builtins = true;
        config.enable_write_builtins = false;
        config.enable_run_command = false;
        config.enable_host_delivery = true;
        config.disable_dag_spawn = true;
        config
    };
    let session_path = temp.path().join("zenpi-bridge-session.jsonl");
    let handle = tokio::runtime::Handle::current();
    let backend_for_agent = Arc::clone(&backend);
    let catalog_for_agent = Arc::clone(&zenpi_catalog);
    let fallback_for_agent = Arc::clone(&fallback_port);
    let config_for_agent = engine_config.clone();
    let (outcome_one, outcome_two) = tokio::task::spawn_blocking(move || {
        let mut session = open_scripted_turn_session(
            session_path,
            &config_for_agent,
            handle,
            Some(catalog_for_agent),
            None,
            Some(fallback_for_agent),
            backend_for_agent,
        )
        .expect("open scripted turn session");
        let cancel = CancellationToken::new();
        let first = session
            .run_turn(TurnRequest::new("first prompt", true), None, &cancel, &mut |_| {})
            .expect("root turn 1");
        let second = session
            .run_turn(TurnRequest::new("second prompt", true), None, &cancel, &mut |_| {})
            .expect("root turn 2");
        (first, second)
    })
    .await
    .expect("join zenpi root turns");

    assert_eq!(outcome_one.assistant_text.as_deref(), Some("all done"));
    let first_ticket = outcome_one
        .fallback_ticket
        .clone()
        .expect("weak-model text fallback must deliver a final ticket");
    assert!(!first_ticket.accepted_id.is_empty());
    assert!(first_ticket.wants_stop);
    assert!(
        outcome_two.fallback_ticket.is_none(),
        "second text completion after accepted final must not deliver a duplicate fallback"
    );
    assert_eq!(
        scoped_snapshots(&service, zenpi_session)
            .iter()
            .filter(|kind| **kind == StoredEntryKind::Final)
            .count(),
        1,
        "fallback must deliver exactly once across both turns"
    );
    let history = service
        .list_history(zenpi_session.to_owned(), 20)
        .await
        .expect("delivery history for zenpi session");
    assert!(
        history
            .iter()
            .any(|record| record.kind == StoredEntryKind::Progress
                && record.text_preview.contains("direct progress")),
        "direct send_user_message must persist a Progress record: {history:?}"
    );
    assert!(
        history
            .iter()
            .any(|record| record.kind == StoredEntryKind::Progress
                && record.text_preview.contains("working on it")),
        "scripted agent send_user_message must persist a Progress record: {history:?}"
    );
    assert!(
        history
            .iter()
            .any(|record| record.kind == StoredEntryKind::Artifact
                && record.title.as_deref() == Some("Report")),
        "scripted send_artifact must persist an Artifact record: {history:?}"
    );
    assert!(
        history
            .iter()
            .any(|record| record.kind == StoredEntryKind::Final
                && record.text_preview.contains("all done")),
        "weak-model fallback must persist exactly one Final record: {history:?}"
    );
    assert_eq!(
        history
            .iter()
            .filter(|record| record.kind == StoredEntryKind::Final)
            .count(),
        1,
        "fallback must deliver exactly once across both turns: {history:?}"
    );

    let observed = backend.observed_turns();
    let joined = observed.join("\n");
    assert!(
        joined.contains("disp-1"),
        "model must receive list_displays tool output: {joined}"
    );
    assert!(
        joined.contains("AUTH123"),
        "model must receive phone_devices tool output: {joined}"
    );
    let adb_calls = adb.calls();
    assert!(
        adb_calls
            .iter()
            .any(|args| args.iter().any(|arg| arg == "tap") && args.iter().any(|arg| arg == "AUTH123")),
        "authorized phone_tap must reach adb: {adb_calls:?}"
    );
    assert!(
        adb_calls
            .iter()
            .all(|args| !args.iter().any(|arg| arg == "UNAUTH456")),
        "unauthorized serial must never reach adb input: {adb_calls:?}"
    );
    let tap_calls = adb_calls
        .iter()
        .filter(|args| args.iter().any(|arg| arg == "tap"))
        .count();
    assert_eq!(tap_calls, 1, "only the authorized tap may reach adb: {adb_calls:?}");

    // ---------------- Skydive projection of the same catalog ----------------
    let skydive_caps = all_tool_capabilities();
    let skydive_view = Arc::new(catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Skydive,
        device_capabilities: skydive_caps.clone(),
        user_grants: skydive_caps.clone(),
        is_root_session: true,
    }));
    let wire_names_preview = skydive_view
        .project_for_skydive(false)
        .tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect::<Vec<_>>();
    let negotiated = NegotiatedToolSet::reconcile(&wire_names_preview, &wire_names_preview);
    let authorization = SharedToolAuthorization::new(negotiated);
    let skydive_invocation = HostInvocationConfig::new(
        "skydive-session-1",
        "task-skydive-1",
        service.authority_epoch(),
    )
    .with_delivery_config(delivery_config.clone())
    .with_delivery_port(Arc::clone(&port));
    let executor = Arc::new(FrozenViewSkydiveExecutor::new(
        Arc::clone(&skydive_view),
        Some(authorization.clone()),
        skydive_invocation,
    ));
    let mut router = ToolRouter::new();
    router
        .register_executor(Arc::clone(&executor) as Arc<dyn SkydiveToolExecutor>)
        .expect("register frozen-view Skydive executor");
    let wire_tools = router.wire_tools();
    assert!(
        wire_tools.len() <= cua_brain::skydive::MAX_SKYDIVE_SESSION_TOOLS,
        "Skydive wire_tools must respect 8-tool wire cap: {}",
        wire_tools.len()
    );
    let wire_names: Vec<String> = wire_tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    // With delivery(2) + display(2) + remote(3) + phone(6) registered in this test catalog,
    // priority order fills the 8 Skydive slots with delivery(2) + display(2) + remote(3) +
    // phone_devices(1); remaining overflow phone tools are recorded in `hidden`.
    for required in [
        "send_user_message",
        "send_artifact",
        "list_displays",
        "switch_display",
        "remote_observe",
        "remote_action",
        "remote_inspect",
        "phone_devices",
    ] {
        assert!(
            wire_names.iter().any(|name| name == required),
            "Skydive wire tools must include {required}: {wire_names:?}"
        );
    }
    let projection = skydive_view.project_for_skydive(false);
    assert!(
        projection
            .hidden
            .iter()
            .any(|(name, reason)| name == "phone_tap" && reason.contains("wire limit (8)")),
        "overflow phone tools must be recorded in hidden: {:?}",
        projection.hidden
    );
    assert!(
        !wire_names.iter().any(|name| name == "desktop_act" || name == "desktop_observe"),
        "native desktop tools must never project onto the Skydive channel: {wire_names:?}"
    );
    for tool in &wire_tools {
        assert_eq!(tool["type"], "function");
        validate_projected_wire_tool(tool).expect("flat Skydive wire declaration must be valid");
        assert!(
            tool["parameters"].get("description").is_none(),
            "projected Skydive root parameters must not contain description: {tool}"
        );
        let mut enums = Vec::new();
        collect_schema_keys(&tool["parameters"], "enum", &mut enums);
        assert!(
            enums.is_empty(),
            "projected Skydive parameters must not retain nested enum keywords: {tool}"
        );
        let mut combiners = Vec::new();
        collect_schema_keys(&tool["parameters"], "oneOf", &mut combiners);
        assert!(combiners.is_empty());
    }
    let remote_action = wire_tools
        .iter()
        .find(|tool| tool["name"] == "remote_action")
        .expect("remote_action wire tool");
    let action_description = remote_action["parameters"]["properties"]["action"]["description"]
        .as_str()
        .unwrap_or_default();
    assert!(
        action_description.contains("Allowed values")
            && action_description.contains("type_text"),
        "enum literals must be folded into the action property description: {remote_action}"
    );
    let bootstrap = BootstrapRequest::new("sd-fast").with_tools(wire_tools);
    let _session_json = cua_brain::skydive::SkydiveAppBootstrap::new("sd-fast", "v=0\r\n")
        .with_tools(bootstrap.tools.clone())
        .build_session_json()
        .expect("projected <=8 tools must build valid Skydive session JSON");

    let send_outcome = router
        .execute_tool(SkydiveToolCallRequest {
            call_id: "sd-call-send-1".to_owned(),
            name: "send_user_message".to_owned(),
            arguments: json!({"text": "from skydive", "continue_work": false}),
            input_video_capture_ntp_ms: None,
        })
        .await;
    match send_outcome {
        SkydiveToolExecOutcome::Succeeded { output, .. } => {
            let parsed: Value = serde_json::from_str(&output).expect("JSON tool output");
            assert_eq!(parsed["accepted"], true);
            assert!(
                parsed["id"].as_str().is_some_and(|id| !id.is_empty()),
                "accepted id: {parsed}"
            );
        }
        other => panic!("send_user_message through Skydive router failed: {other:?}"),
    }
    assert!(
        scoped_snapshots(&service, "skydive-session-1").contains(&StoredEntryKind::Final),
        "Skydive delivery must commit a real Final entry for the Skydive session"
    );

    let list_outcome = router
        .execute_tool(SkydiveToolCallRequest {
            call_id: "sd-call-list-1".to_owned(),
            name: "list_displays".to_owned(),
            arguments: json!({}),
            input_video_capture_ntp_ms: None,
        })
        .await;
    match list_outcome {
        SkydiveToolExecOutcome::Succeeded { output, .. } => {
            assert!(output.contains("disp-1"), "list_displays output: {output}");
        }
        other => panic!("list_displays through Skydive router failed: {other:?}"),
    }

    let devices_outcome = router
        .execute_tool(SkydiveToolCallRequest {
            call_id: "sd-call-devices-1".to_owned(),
            name: "phone_devices".to_owned(),
            arguments: json!({}),
            input_video_capture_ntp_ms: None,
        })
        .await;
    match devices_outcome {
        SkydiveToolExecOutcome::Succeeded { output, .. } => {
            assert!(output.contains("AUTH123"), "phone_devices output: {output}");
        }
        other => panic!("phone_devices through Skydive router failed: {other:?}"),
    }

    let remote_outcome = router
        .execute_tool(SkydiveToolCallRequest {
            call_id: "sd-call-remote-1".to_owned(),
            name: "remote_inspect".to_owned(),
            arguments: json!({}),
            input_video_capture_ntp_ms: None,
        })
        .await;
    match remote_outcome {
        SkydiveToolExecOutcome::Succeeded { output, .. } => {
            assert!(output.contains("remote:mock-1"), "remote_inspect output: {output}");
        }
        other => panic!("remote_inspect through Skydive router failed: {other:?}"),
    }

    // Runtime revocation blocks the next call while other tools remain usable.
    assert!(authorization.revoke_tool("list_displays"));
    let revoked = router
        .execute_tool(SkydiveToolCallRequest {
            call_id: "sd-call-list-2".to_owned(),
            name: "list_displays".to_owned(),
            arguments: json!({}),
            input_video_capture_ntp_ms: None,
        })
        .await;
    match revoked {
        SkydiveToolExecOutcome::Failed {
            code,
            message,
            executed,
        } => {
            assert_eq!(code, "tool_revoked");
            assert!(!executed);
            assert!(message.contains("list_displays"), "message: {message}");
        }
        other => panic!("revoked list_displays must fail closed: {other:?}"),
    }
    let still_ok = router
        .execute_tool(SkydiveToolCallRequest {
            call_id: "sd-call-devices-2".to_owned(),
            name: "phone_devices".to_owned(),
            arguments: json!({}),
            input_video_capture_ntp_ms: None,
        })
        .await;
    assert!(
        matches!(still_ok, SkydiveToolExecOutcome::Succeeded { .. }),
        "non-revoked tool must keep working: {still_ok:?}"
    );
}

#[derive(Default)]
struct MockTransport {
    audio: Mutex<Vec<Vec<i16>>>,
    events: Mutex<Vec<String>>,
}

impl MockTransport {
    fn audio_frames(&self) -> Vec<Vec<i16>> {
        self.audio
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl SkydiveRtcTransport for MockTransport {
    fn selection(&self) -> RtcTrackSelection {
        RtcTrackSelection::NativeRust
    }

    fn create_offer(&self) -> TransportFuture<'_, String> {
        Box::pin(async { Ok("offer".to_owned()) })
    }

    fn set_answer(&self, _sdp: String) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            self.events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(json);
            Ok(())
        })
    }

    fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
        Box::pin(async { Ok(None) })
    }

    fn push_video_rgb_or_i420(
        &self,
        _format: VideoPixelFormat,
        _width: u32,
        _height: u32,
        _data: Vec<u8>,
    ) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn push_audio_pcm16(&self, samples: Vec<i16>) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            self.audio
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(samples);
            Ok(())
        })
    }

    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn stats(&self) -> TransportFuture<'_, TransportStats> {
        Box::pin(async { Ok(TransportStats::default()) })
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

fn channel_stream(
    rx: mpsc::UnboundedReceiver<Result<Pcm, AudioError>>,
) -> impl futures::Stream<Item = Result<Pcm, AudioError>> + Send + 'static {
    futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

async fn wait_for_frames(transport: &MockTransport, expected: usize) {
    for _ in 0..2000 {
        if transport.audio_frames().len() >= expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!(
        "timed out waiting for {expected} pushed audio frames (got {})",
        transport.audio_frames().len()
    );
}

async fn wait_for_dropped(controller: &AudioUplinkController, expected: u64) {
    for _ in 0..2000 {
        if controller.frames_dropped() >= expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!(
        "timed out waiting for {expected} dropped frames (got {})",
        controller.frames_dropped()
    );
}

fn audio_config(clock: &Arc<ManualDeliveryClock>) -> SkydiveAudioUplinkConfig {
    let clock_dyn: Arc<dyn DeliveryClock> = clock.clone();
    let mut audio = EffectiveAudioInput::default();
    audio.mic_mode = MicMode::Continuous;
    audio.mic_device = "default".to_owned();
    audio.system_audio = false;
    audio.system_device = "default".to_owned();
    audio.pause_while_typing = true;
    audio.duplex = EffectiveDuplex {
        barge_in: true,
        echo_tail_ms: 150,
        gate_timeout_ms: 1_500,
        ..EffectiveDuplex::default()
    };
    SkydiveAudioUplinkConfig {
        session_id: "skydive-audio-session".to_owned(),
        audio,
        clock: clock_dyn,
        barge_in_peak_threshold: 3_000,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skydive_audio_uplink_duplex_gate_prevents_self_trigger_and_fails_closed() {
    let gate = AudioDuplexGate::new();
    let clock = ManualDeliveryClock::new(1_000);
    let config = audio_config(&clock);
    let transport = Arc::new(MockTransport::default());
    let transport_dyn: Arc<dyn SkydiveRtcTransport> = transport.clone();

    let (tx, rx) = mpsc::unbounded_channel::<Result<Pcm, AudioError>>();
    let input = UplinkPcmInput::stream_16k(Box::pin(channel_stream(rx)));
    let handle = spawn_skydive_audio_uplink(
        transport_dyn,
        Arc::clone(&gate),
        config.clone(),
        input,
        CancellationToken::new(),
    )
    .expect("spawn injected 16 kHz uplink");
    // Opt-in external speaker half-duplex mode: seals mic during AI playback + echo tail.
    gate.set_speaker_half_duplex_gate(true);
    let controller = handle.controller();

    // (a) 320 samples @ 16 kHz -> exact 960-sample 48 kHz frame; counter increments.
    tx.send(Ok(vec![1_000i16; 320])).expect("push first 16 kHz chunk");
    wait_for_frames(&transport, 1).await;
    let frames = transport.audio_frames();
    assert_eq!(frames[0].len(), 960, "first pushed frame must be 960 samples");
    assert!(
        frames[0].iter().all(|sample| (sample - 1_000).abs() <= 2),
        "resampled amplitude must preserve the 1_000 input level"
    );
    assert_eq!(controller.audio_frames_sent(), 1);

    // (b) Speech gate acquisition pauses uplink, emits audio_clear, ACKs.
    clock.set_ms(1_500);
    let lease = tokio::time::timeout(
        Duration::from_secs(2),
        gate.acquire_speech_gate(1_500, 1_500),
    )
    .await
    .expect("acquire_speech_gate must be acknowledged promptly")
    .expect("speech gate must be acquired");
    let events = transport.events();
    assert!(
        events.iter().any(|event| event == AUDIO_CLEAR_FRAME),
        "gate close must emit {AUDIO_CLEAR_FRAME}: {events:?}"
    );
    assert!(
        controller.audio_clears_sent() >= 1,
        "audio_clear counter must increment"
    );

    // During playback: captured frames must be dropped, zero new transport pushes.
    clock.set_ms(1_600);
    tx.send(Ok(vec![1_000i16; 320])).expect("push playback chunk");
    wait_for_dropped(&controller, 1).await;
    assert_eq!(
        transport.audio_frames().len(),
        1,
        "no frame may be pushed while TTS playback holds the speech gate"
    );

    // Release at now_ms=1600 with 150 ms echo tail -> reopen at 1750.
    gate.release_speech_gate(lease, 1_600, 150);
    // Inside echo tail: still dropped.
    clock.set_ms(1_730);
    tx.send(Ok(vec![1_000i16; 320])).expect("push echo-tail chunk");
    wait_for_dropped(&controller, 2).await;
    assert_eq!(
        transport.audio_frames().len(),
        1,
        "echo tail must keep suppressing uplink frames"
    );
    // After echo tail: uplink resumes.
    clock.set_ms(1_800);
    tx.send(Ok(vec![1_000i16; 320])).expect("push resumed chunk");
    wait_for_frames(&transport, 2).await;
    let frames = transport.audio_frames();
    assert_eq!(frames[1].len(), 960);
    assert_eq!(controller.audio_frames_sent(), 2);
    assert!(controller.frames_dropped() >= 2);
    handle.shutdown().await;

    // (c) No registered uplink: gate acquisition succeeds immediately with zero wait.
    let open_gate = AudioDuplexGate::new();
    open_gate.set_authorizations(true, true, false);
    let lease = tokio::time::timeout(
        Duration::from_millis(500),
        open_gate.acquire_speech_gate(100, 1_500),
    )
    .await
    .expect("acquire without registered uplinks must not wait")
    .expect("acquire without registered uplinks must succeed");
    open_gate.release_speech_gate(lease, 100, 150);

    // (d) Explicit missing microphone device fails closed on injected streams.
    let mut missing_audio = config.audio.clone();
    missing_audio.mic_device = "definitely-missing-mic-device".to_owned();
    let missing_config = SkydiveAudioUplinkConfig {
        audio: missing_audio,
        ..config.clone()
    };
    let (missing_tx, missing_rx) = mpsc::unbounded_channel::<Result<Pcm, AudioError>>();
    let missing_input = UplinkPcmInput::stream_16k(Box::pin(channel_stream(missing_rx)));
    let missing_transport = Arc::new(MockTransport::default());
    let missing_result = spawn_skydive_audio_uplink(
        missing_transport.clone(),
        Arc::clone(&gate),
        missing_config,
        missing_input,
        CancellationToken::new(),
    );
    match missing_result {
        Ok(spawned) => {
            spawned.shutdown().await;
            panic!("explicit missing microphone device must fail closed");
        }
        Err(error) => match error {
            AudioUplinkError::DeviceUnavailable(message) => {
                assert!(
                    message.contains("definitely-missing-mic-device"),
                    "error must name the rejected device: {message}"
                );
            }
            other => panic!("expected DeviceUnavailable, got {other:?}"),
        },
    }
    let _ = missing_tx;
    assert!(
        missing_transport.audio_frames().is_empty(),
        "failed-closed uplink must never fall back to the default device and push frames"
    );
    assert!(missing_transport.events().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skydive_audio_uplink_default_full_duplex_passthrough_never_seals_mic() {
    let gate = AudioDuplexGate::new();
    let clock = ManualDeliveryClock::new(1_000);
    let config = audio_config(&clock);
    let transport = Arc::new(MockTransport::default());
    let transport_dyn: Arc<dyn SkydiveRtcTransport> = transport.clone();

    let (tx, rx) = mpsc::unbounded_channel::<Result<Pcm, AudioError>>();
    let input = UplinkPcmInput::stream_16k(Box::pin(channel_stream(rx)));
    let handle = spawn_skydive_audio_uplink(
        transport_dyn,
        Arc::clone(&gate),
        config,
        input,
        CancellationToken::new(),
    )
    .expect("spawn default full-duplex uplink");
    let controller = handle.controller();
    assert!(
        gate.is_full_duplex_passthrough(),
        "default AudioDuplexGate must stay in full-duplex passthrough"
    );

    // Acquiring the speech lease while AI speaks returns immediately without sealing the mic.
    clock.set_ms(1_500);
    let lease = tokio::time::timeout(
        Duration::from_millis(200),
        gate.acquire_speech_gate(1_500, 1_500),
    )
    .await
    .expect("default full-duplex acquire must not wait")
    .expect("default full-duplex acquire must succeed");

    // 48 kHz uplink frames keep flowing with zero audio_clear events and zero drops.
    clock.set_ms(1_600);
    tx.send(Ok(vec![1_000i16; 320])).expect("push during AI speech");
    wait_for_frames(&transport, 1).await;
    let frames = transport.audio_frames();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].len(), 960);
    assert_eq!(controller.audio_frames_sent(), 1);
    assert_eq!(controller.frames_dropped(), 0);
    assert_eq!(controller.audio_clears_sent(), 0);
    assert!(
        !transport.events().iter().any(|event| event == AUDIO_CLEAR_FRAME),
        "default full-duplex passthrough must not emit {AUDIO_CLEAR_FRAME}"
    );

    gate.release_speech_gate(lease, 1_600, 150);
    handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_a04_skydive_uplink_started_with_mic_off_lazily_activates_when_switched_to_continuous() {
    let gate = AudioDuplexGate::new();
    let clock = ManualDeliveryClock::new(2_000);
    let mut config = audio_config(&clock);
    config.audio.mic_mode = kiki_dive_contract::MicMode::Off;
    config.audio.system_audio = false;
    let transport = Arc::new(MockTransport::default());
    let transport_dyn: Arc<dyn SkydiveRtcTransport> = transport.clone();

    let (tx, rx) = mpsc::unbounded_channel::<Result<Pcm, AudioError>>();
    let input = UplinkPcmInput::stream_16k(Box::pin(channel_stream(rx)));
    let handle = spawn_skydive_audio_uplink(
        transport_dyn,
        Arc::clone(&gate),
        config.clone(),
        input,
        CancellationToken::new(),
    )
    .expect("spawn standby uplink when mic_mode=Off and system_audio=false");
    let controller = handle.controller();

    // While MicMode::Off, stream must NOT be consumed and zero frames may be sent.
    tx.send(Ok(vec![1_200i16; 320])).expect("queue initial chunk");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        transport.audio_frames().len(),
        0,
        "standing-by uplink with MicMode::Off must send 0 frames"
    );
    assert_eq!(controller.audio_frames_sent(), 0);
    assert_eq!(gate.capture_audio_level(), 0.0);

    // User switches microphone from Off -> Continuous mid-session: gate notifies uplink loop
    // which lazily activates capture and pushes real 960-sample 48 kHz frames + live audio level!
    let mut live_audio = config.audio.clone();
    live_audio.mic_mode = kiki_dive_contract::MicMode::Continuous;
    gate.apply_config(&live_audio, true);
    gate.set_authorizations(true, true, false);
    clock.set_ms(2_100);
    tx.send(Ok(vec![6_500i16; 320]))
        .expect("push distinct live chunk after switching to Continuous");
    wait_for_frames(&transport, 2).await;
    let frames = transport.audio_frames();
    assert!(frames.len() >= 2);
    assert_eq!(frames[0].len(), 960);
    assert!(
        frames.iter().any(|f| f.iter().any(|&s| s >= 5_500)),
        "expected distinct post-Continuous 6500-amplitude PCM frame to arrive at transport"
    );
    assert!(
        gate.capture_audio_level() > 0.1,
        "real uplink PCM frame must drive gate.capture_audio_level(), got {}",
        gate.capture_audio_level()
    );
    assert!(controller.audio_frames_sent() >= 2);

    handle.shutdown().await;
}
