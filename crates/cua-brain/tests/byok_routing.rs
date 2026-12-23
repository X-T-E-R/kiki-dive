//! Integration coverage for BYOK routing, credential hygiene, local-only
//! egress, capability honesty, realtime stream control, browser tool assembly,
//! wire-dialect codecs, and embedded zenpi backend construction.

#[cfg(feature = "zenpi")]
use std::{collections::HashMap, sync::Mutex};

use cua_brain::{
    browser_tools::{
        BrowserToolError, EGO_RUN_TOOL, EGO_STATUS_TOOL, ego_run_schema, ego_status_schema,
        ego_tool_schemas, parse_ego_tool_call,
    },
    catalog::{BrainPlan, CapabilityRole, Catalog, ObservationCapability, RoutePlan, Usage},
    codec::{self, CodecError, CodecFinishReason, CodecReply, CodecToolCall, DecodedIntent, keys},
    key_ref::{
        EnvAndFileKeyStore, KeyRef, KeyRefStore, LeakSurface, SecretSource, SecretValue, SentinelLeakScanner,
        resolve_optional,
    },
    local_guard::{self, LocalModePolicy},
    realtime::{
        CommandOutcome, EnqueueOutcome, OperationId, OutboundStreamItem, RealtimeStreamController,
        StreamBackpressureConfig,
    },
    routing::{AppConfig, BrainError, CuaDialect},
};
use cua_contract::{
    BrowserRequest, CoreAction, ExecutionEpoch, ImageFormat, MouseButton, NormPoint, ObservationMeta, Rect,
    ServiceCapabilities, Target, ViewGeometry,
};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Test key store (in-memory, read-only) for KeyRef resolution.
// ---------------------------------------------------------------------------

#[cfg(feature = "zenpi")]
#[derive(Default)]
struct MemoryStore {
    values: HashMap<String, String>,
    resolved: Mutex<Vec<String>>,
}

#[cfg(feature = "zenpi")]
impl MemoryStore {
    fn with(mut self, key_ref: &str, value: &str) -> Self {
        self.values.insert(key_ref.to_owned(), value.to_owned());
        self
    }

    fn resolved_refs(&self) -> Vec<String> {
        self.resolved
            .lock()
            .map(|refs| refs.clone())
            .unwrap_or_default()
    }
}

#[cfg(feature = "zenpi")]
impl KeyRefStore for MemoryStore {
    fn resolve(&self, key_ref: &KeyRef) -> Result<(Option<SecretValue>, SecretSource), BrainError> {
        if let Ok(mut refs) = self.resolved.lock() {
            refs.push(key_ref.as_str().to_owned());
        }
        match self.values.get(key_ref.as_str()) {
            Some(value) => Ok((Some(SecretValue::new(value.clone())), SecretSource::CredentialsFile)),
            None => Err(BrainError::MissingCredential {
                key_ref: key_ref.as_str().to_owned(),
            }),
        }
    }

    fn store(&self, _key_ref: &KeyRef, _value: &SecretValue) -> Result<(), BrainError> {
        Err(BrainError::Config("read-only test store".into()))
    }

    fn remove(&self, _key_ref: &KeyRef) -> Result<(), BrainError> {
        Err(BrainError::Config("read-only test store".into()))
    }
}

#[cfg(feature = "zenpi")]
fn expect_brain_error<T>(result: Result<T, BrainError>) -> BrainError {
    match result {
        Err(error) => error,
        Ok(_) => BrainError::Config("expected an error but the operation succeeded".into()),
    }
}

fn brain_plan(toml_source: &str) -> RoutePlan {
    let app = AppConfig::from_toml_str(toml_source).expect("valid app config");
    RoutePlan::resolve(&app, &Catalog::builtin()).expect("route plan resolves")
}

#[cfg(feature = "zenpi")]
fn brain_route(toml_source: &str) -> cua_brain::catalog::ResolvedRoute {
    brain_plan(toml_source)
        .brain_route()
        .cloned()
        .expect("brain route configured")
}

// ---------------------------------------------------------------------------
// 1. KeyRef, SecretValue, leak scanner and private credential store.
// ---------------------------------------------------------------------------

#[test]
fn literal_keys_are_rejected_without_echoing_the_value() {
    let secret = "sk-literal-sentinel-1234567890abcdef";
    let error = KeyRef::new(secret).expect_err("literal key must not become a KeyRef");
    assert!(matches!(error, BrainError::InvalidKeyRef { .. }));
    assert!(!error.to_string().contains(secret));
    assert!(!error.to_string().contains("sk-l"));

    let json_error =
        serde_json::from_str::<KeyRef>(&format!("\"{secret}\"")).expect_err("literal key must not deserialize");
    assert!(!json_error.to_string().contains(secret));

    let hex = "0123456789abcdef0123456789abcdef";
    assert!(KeyRef::new(hex).is_err(), "long hex strings look like secrets");
    assert!(KeyRef::new("Bearer abcdef").is_err());
    assert!(KeyRef::new("has space").is_err());
    assert!(KeyRef::new("").is_err());
    assert!(KeyRef::new("1starts-with-digit").is_err());
    assert!(KeyRef::new("OPENAI_API_KEY").is_ok());
    assert_eq!(
        KeyRef::new("cpr.skydive-key_1").expect("valid ref").as_str(),
        "cpr.skydive-key_1"
    );

    let config_cases = [
        format!(
            "version = 1\n[routing]\nbrain = 'main'\n[providers.main]\nkind = 'openai-compat'\nmodel = 'm'\nendpoint = 'https://api.example.com/v1'\napi_key = '{secret}'\n"
        ),
        format!(
            "version = 1\n[routing]\nbrain = 'main'\n[providers.main]\nkind = 'openai-compat'\nmodel = 'm'\nendpoint = 'https://api.example.com/v1'\napi_key_env = '{secret}'\n"
        ),
        "version = 1\n[routing]\nbrain = 'main'\n[providers.main]\nkind = 'openai-compat'\nmodel = 'm'\nendpoint = 'https://api.example.com/v1'\napi_key_env = 'Bearer abcdef'\n".to_owned(),
    ];
    for source in &config_cases {
        let error = AppConfig::from_toml_str(source).expect_err("literal credential configuration must be rejected");
        let message = error.to_string();
        assert!(!message.contains(secret), "error leaked secret: {message}");
        assert!(!message.contains("Bearer abcdef"), "error leaked secret: {message}");
    }
}

#[test]
fn secret_value_and_leak_scanner_never_expose_planted_sentinels() {
    let sentinel = "sk-sentinel-9f8e7d6c5b4a3210";
    let secret = SecretValue::new(sentinel);
    assert_eq!(format!("{secret:?}"), "[REDACTED]");
    assert_eq!(format!("{secret}"), "[REDACTED]");
    assert_eq!(
        serde_json::to_string(&secret).expect("serialize secret"),
        "\"[REDACTED]\""
    );
    assert_eq!(secret.expose(), sentinel);

    let scanner = SentinelLeakScanner::new([sentinel]);
    assert_eq!(scanner.sentinel_count(), 1);

    let log_leak = scanner
        .scan_logs(["request started", "authorization: Bearer sk-sentinel-9f8e7d6c5b4a3210"])
        .expect_err("log leak must be flagged");
    assert_eq!(log_leak.surface, LeakSurface::Log);
    let history = serde_json::to_string(&json!({
        "messages": [{"role": "assistant", "content": format!("key is {sentinel}")}]
    }))
    .expect("history json");
    let history_leak = scanner
        .scan_history_json(&history)
        .expect_err("history leak must be flagged");
    assert_eq!(history_leak.surface, LeakSurface::HistoryJson);
    let argv = vec!["rust-cua".to_owned(), format!("--api-key={sentinel}")];
    let argv_leak = scanner.scan_argv(&argv).expect_err("argv leak must be flagged");
    assert_eq!(argv_leak.surface, LeakSurface::Argv);
    let diag_leak = scanner
        .scan_diagnostic(&format!("upstream rejected {sentinel}"))
        .expect_err("diagnostic leak must be flagged");
    assert_eq!(diag_leak.surface, LeakSurface::Diagnostic);
    // Escaped JSON string form is also detected.
    let escaped = serde_json::to_string(sentinel).expect("escaped sentinel");
    assert!(scanner.scan_diagnostic(&escaped).is_err());
    // The finding itself never carries the sentinel text.
    assert!(!format!("{diag_leak:?}").contains(sentinel));
    assert!(!diag_leak.to_string().contains(sentinel));

    assert!(scanner.scan_logs(["clean start", "status=ready"]).is_ok());
    assert!(
        scanner
            .scan_history_json(r#"{"messages":[{"content":"clean"}]}"#)
            .is_ok()
    );
    assert!(scanner.scan_diagnostic("all systems nominal").is_ok());
    assert!(scanner.scan_argv(&["rust-cua".into(), "doctor".into()]).is_ok());
}

#[test]
fn env_and_file_store_resolves_env_first_and_file_for_stored_names() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("keys.env");
    let store = EnvAndFileKeyStore::new(&path);

    // PATH is present in the environment: environment wins and is labelled.
    let env_ref = KeyRef::new("PATH").expect("env ref");
    let (value, source) = store.resolve(&env_ref).expect("PATH resolves");
    assert!(value.is_some());
    assert_eq!(source, SecretSource::EnvVar);

    let file_ref = KeyRef::new("CUA_BRAIN_TEST_FILE_ONLY_KEY").expect("file ref");
    store
        .store(&file_ref, &SecretValue::new("file-only-secret"))
        .expect("store private key");
    assert_eq!(
        store
            .lookup(&file_ref)
            .expect("lookup")
            .as_ref()
            .map(SecretValue::expose),
        Some("file-only-secret")
    );
    let names = store.names().expect("names");
    assert!(names.iter().any(|name| name == "CUA_BRAIN_TEST_FILE_ONLY_KEY"));
    let (value, source) = store.resolve(&file_ref).expect("file resolve");
    assert_eq!(value.as_ref().map(SecretValue::expose), Some("file-only-secret"));
    assert_eq!(source, SecretSource::CredentialsFile);

    // Missing references surface as MissingCredential, never as an empty secret.
    let missing = KeyRef::new("CUA_BRAIN_TEST_MISSING_KEY").expect("missing ref");
    let error = store.resolve(&missing).expect_err("missing key fails");
    assert!(matches!(error, BrainError::MissingCredential { .. }));

    // resolve_optional keeps keyless routes keyless.
    let (none, source) = resolve_optional(&store, None).expect("keyless");
    assert!(none.is_none());
    assert_eq!(source, SecretSource::Keyless);

    store.remove(&file_ref).expect("remove key");
    assert!(store.lookup(&file_ref).expect("lookup after remove").is_none());
}

// ---------------------------------------------------------------------------
// 2. Local-only egress.
// ---------------------------------------------------------------------------

#[test]
fn local_only_blocks_cloud_and_allows_loopback_and_private_lan_hosts() {
    let blocked = [
        "https://api.openai.com/v1",
        "https://example.com",
        "http://localhost.:8080",
        "http://localtest.local:8080",
        "http://[fe80::1]:8080",
        "http://[::ffff:127.0.0.1]:8080",
    ];
    for raw in blocked {
        let url = local_guard::parse_endpoint(raw).expect("valid endpoint syntax");
        let error = local_guard::check_endpoint(LocalModePolicy::LocalOnly, &url)
            .expect_err("local-only must block cloud host");
        match error {
            BrainError::CloudEgressBlocked { host, .. } => assert!(!host.is_empty(), "{raw}"),
            other => panic!("unexpected error for {raw}: {other:?}"),
        }
        // The same endpoint is allowed when cloud egress is permitted.
        assert!(local_guard::check_endpoint(LocalModePolicy::AllowCloud, &url).is_ok());
    }
    for raw in [
        "http://127.0.0.1:11434",
        "http://127.0.0.2:8080",
        "http://[::1]:11434",
        "http://localhost:8080/v1",
        "https://LOCALHOST/v1",
        "http://192.168.1.20:11434",
        "http://10.0.0.5:8080",
        "http://172.16.4.2:8000",
        "http://[fd12::1]:11434",
    ] {
        let url = local_guard::parse_endpoint(raw).expect("valid endpoint syntax");
        assert!(
            local_guard::check_endpoint(LocalModePolicy::LocalOnly, &url).is_ok(),
            "{raw}"
        );
    }
    for bad in [
        "ftp://127.0.0.1/",
        "http://user:pass@127.0.0.1:8080/",
        "http://127.0.0.1:8080/?token=1",
    ] {
        assert!(local_guard::parse_endpoint(bad).is_err(), "{bad}");
    }
    assert!(local_guard::check_endpoint_str(LocalModePolicy::LocalOnly, "https://api.anthropic.com").is_err());
}

// ---------------------------------------------------------------------------
// 4. Capability honesty: text-only routes require accessibility or vision.
// ---------------------------------------------------------------------------

#[test]
fn text_only_model_without_accessibility_tree_reports_vision_required() {
    let plan = brain_plan(
        "version = 1\n[routing]\nbrain = 'main'\n[providers.main]\nkind = 'deepseek-chat'\nmodel = 'deepseek-chat'\n",
    );
    let route = plan.brain_route().expect("brain route");
    assert_eq!(route.engine.as_str(), "deepseek");
    assert!(!route.supports_vision());
    let frame_only = ObservationCapability {
        has_frame: true,
        has_accessibility_tree: false,
    };
    let error = plan
        .ensure_observation_supported(&frame_only)
        .expect_err("text-only route must refuse frame-only observation");
    match error {
        BrainError::VisionRequired { provider, model, .. } => {
            assert_eq!(provider, "main");
            assert_eq!(model.as_deref(), Some("deepseek-chat"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    let route_error = route
        .ensure_observation_supported(&frame_only)
        .expect_err("route-level check must agree");
    assert!(matches!(route_error, BrainError::VisionRequired { .. }));
    assert!(
        plan.ensure_observation_supported(&ObservationCapability {
            has_frame: true,
            has_accessibility_tree: true,
        })
        .is_ok()
    );
    assert!(
        route
            .ensure_observation_supported(&ObservationCapability {
                has_frame: false,
                has_accessibility_tree: true,
            })
            .is_ok()
    );

    // Vision-capable openai-compat route accepts a frame-only observation.
    let vision_plan = brain_plan(
        "version = 1\n[routing]\nbrain = 'main'\n[providers.main]\nkind = 'openai-compat'\nmodel = 'gpt-4o'\nendpoint = 'http://127.0.0.1:9/v1'\n",
    );
    let vision_route = vision_plan.brain_route().expect("vision route");
    assert!(vision_route.supports_vision());
    assert!(vision_plan.ensure_observation_supported(&frame_only).is_ok());

    // DeepSeek vision honesty can only be overridden explicitly.
    let overridden_plan = brain_plan(
        "version = 1\n[routing]\nbrain = 'main'\n[providers.main]\nkind = 'deepseek-chat'\nmodel = 'deepseek-chat'\nvision = true\n",
    );
    assert!(overridden_plan.brain_route().expect("route").supports_vision());
}

// ---------------------------------------------------------------------------
// 5. Realtime stream controller: drafts, cancellation tombstones, backpressure.
// ---------------------------------------------------------------------------

fn update(id: &str, op: &str, extra: Value) -> Value {
    let mut value = json!({"id": id, "op": op});
    if let (Some(target), Some(source)) = (value.as_object_mut(), extra.as_object()) {
        for (key, item) in source {
            target.insert(key.clone(), item.clone());
        }
    }
    value
}

#[test]
fn realtime_stream_controller_admission_cancellation_and_backpressure() {
    let mut controller = RealtimeStreamController::with_defaults();
    let outcomes = controller.ingest_commands_message(&json!({
        "type": "computer.commands",
        "batch_seq": 5,
        "updates": [
            update("cmd-1", "begin", json!({"command": {"kind": "text", "text": "hel"}})),
            update("cmd-1", "delta", json!({"field": "text", "append": "lo"})),
        ],
    }));
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, CommandOutcome::Draft { .. }))
    );
    assert_eq!(controller.admitted_count(), 0);

    let ready = controller.ingest_update(&update("cmd-1", "ready", json!({})));
    match ready {
        CommandOutcome::Admitted(action) => {
            assert_eq!(action.operation_id, OperationId(1));
            assert_eq!(action.command_id, "cmd-1");
            assert_eq!(action.command["text"], "hello");
        }
        other => panic!("expected admitted, got {other:?}"),
    }
    assert_eq!(controller.admitted_count(), 1);
    assert!(matches!(
        controller.ingest_update(&update("cmd-1", "ready", json!({}))),
        CommandOutcome::Duplicate { .. }
    ));
    assert!(matches!(
        controller.ingest_update(&update("cmd-1", "begin", json!({"command": {"kind": "text"}}))),
        CommandOutcome::Duplicate { .. }
    ));
    assert_eq!(controller.admitted_count(), 1);

    // Cancel pending draft and verify late packets cannot revive it.
    controller.ingest_update(&update(
        "cmd-2",
        "begin",
        json!({"command": {"kind": "text", "text": ""}}),
    ));
    assert!(matches!(
        controller.ingest_update(&update("cmd-2", "cancelled", json!({}))),
        CommandOutcome::Cancelled { .. }
    ));
    for op in ["begin", "delta", "ready", "cancelled"] {
        let outcome = controller.ingest_update(&update(
            "cmd-2",
            op,
            json!({"command": {"kind": "click"}, "field": "text", "append": "late"}),
        ));
        assert!(
            matches!(outcome, CommandOutcome::RejectedCancelled { .. }),
            "{op}: {outcome:?}"
        );
    }
    assert_eq!(controller.admitted_count(), 1);
    assert!(controller.is_cancelled("cmd-2"));

    // Backpressure: previews are droppable; receipts and stop signals are not.
    let mut queue = RealtimeStreamController::new(StreamBackpressureConfig {
        max_total_items: 4,
        max_preview_frames: 2,
    });
    for frame_id in 0..3u64 {
        queue.enqueue(OutboundStreamItem::PreviewFrame {
            frame_id,
            payload: vec![frame_id as u8],
        });
    }
    assert_eq!(queue.queued_previews(), 2);
    assert_eq!(queue.dropped_previews(), 1);
    for operation_id in 1..=6u64 {
        let outcome = queue.enqueue(OutboundStreamItem::ExecutionReceipt {
            operation_id: OperationId(operation_id),
            payload: json!({"operation": operation_id}),
        });
        assert!(
            matches!(
                outcome,
                EnqueueOutcome::Enqueued | EnqueueOutcome::EvictedPreviews { .. }
            ),
            "{outcome:?}"
        );
    }
    assert_eq!(queue.queued_previews(), 0);
    assert_eq!(queue.queued_receipts(), 6);
    let dropped_preview = queue.enqueue(OutboundStreamItem::PreviewFrame {
        frame_id: 99,
        payload: vec![0],
    });
    assert_eq!(dropped_preview, EnqueueOutcome::PreviewDropped);
    queue.enqueue(OutboundStreamItem::StopSignal {
        epoch: ExecutionEpoch(7),
        reason: "explicit stop".into(),
    });
    assert_eq!(queue.queued_stops(), 1);
    let first = queue.dequeue().expect("stop is delivered first");
    assert!(matches!(
        first,
        OutboundStreamItem::StopSignal { epoch, .. } if epoch == ExecutionEpoch(7)
    ));
    let mut receipts = Vec::new();
    while let Some(item) = queue.dequeue() {
        if let OutboundStreamItem::ExecutionReceipt { operation_id, .. } = item {
            receipts.push(operation_id.0);
        }
    }
    assert_eq!(receipts, vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(queue.pending_len(), 0);
}

// ---------------------------------------------------------------------------
// 6. Ego browser tools, dialect codecs, and shared codec envelopes.
// ---------------------------------------------------------------------------

fn observation_meta(width: u32, height: u32, pointer: Option<NormPoint>) -> ObservationMeta {
    let bounds = Rect {
        x: 0,
        y: 0,
        width,
        height,
    };
    ObservationMeta {
        observation_id: 1,
        session_id: "test-session".into(),
        generation_id: 1,
        execution_epoch: ExecutionEpoch(1),
        scene_revision: 0,
        monitor_id: None,
        topology_hash: 0,
        geometry: ViewGeometry {
            source_bounds: bounds,
            roi: bounds,
            image_width: width,
            image_height: height,
            content_rect: None,
        },
        format: ImageFormat::Jpeg,
        monitors: Vec::new(),
        active_window: None,
        pointer: pointer.map(|point| cua_contract::PointerState {
            point,
            left: false,
            right: false,
            scroll: 0,
        }),
        source_digest: None,
        same_frame_zoom_available: true,
        derived_from_source: false,
        accessibility: None,
        sampled_pixel_hash: None,
    }
}

fn small_meta() -> ObservationMeta {
    observation_meta(101, 101, None)
}

fn norm(x: f64, y: f64) -> NormPoint {
    NormPoint { x, y }
}

fn expect_desktop(intent: DecodedIntent) -> Vec<CoreAction> {
    match intent {
        DecodedIntent::Desktop(actions) => actions,
        other => panic!("expected desktop intent, got {other:?}"),
    }
}

fn all_caps() -> ServiceCapabilities {
    ServiceCapabilities {
        ego_v1: true,
        desktop_batch: true,
        observe_view: true,
    }
}

fn desktop_caps() -> ServiceCapabilities {
    ServiceCapabilities {
        ego_v1: false,
        desktop_batch: true,
        observe_view: true,
    }
}

#[test]
fn ego_browser_tool_schemas_and_request_parsing_are_strict() {
    let schemas = ego_tool_schemas();
    assert_eq!(schemas.len(), 2);
    assert_eq!(ego_run_schema()["name"], EGO_RUN_TOOL);
    assert_eq!(ego_status_schema()["name"], EGO_STATUS_TOOL);
    assert_eq!(schemas[0]["name"], "ego_run");
    assert_eq!(schemas[0]["parameters"]["required"], json!(["script"]));
    assert_eq!(schemas[0]["parameters"]["additionalProperties"], json!(false));
    assert_eq!(schemas[0]["parameters"]["properties"]["timeout_ms"]["minimum"], 0);
    assert_eq!(schemas[0]["parameters"]["properties"]["timeout_ms"]["maximum"], 600000);
    assert_eq!(schemas[1]["parameters"]["properties"], json!({}));

    assert_eq!(
        parse_ego_tool_call("ego_run", &json!({"script": "console.log(1)"})).unwrap(),
        BrowserRequest::Run {
            script: "console.log(1)".into(),
            timeout_ms: None
        }
    );
    assert_eq!(
        parse_ego_tool_call("ego_run", &json!({"script": "await page.title()", "timeout_ms": 0})).unwrap(),
        BrowserRequest::Run {
            script: "await page.title()".into(),
            timeout_ms: Some(0)
        }
    );
    assert_eq!(
        parse_ego_tool_call("ego_run", &json!({"script": "await page.title()", "timeout_ms": 5000})).unwrap(),
        BrowserRequest::Run {
            script: "await page.title()".into(),
            timeout_ms: Some(5000)
        }
    );
    assert_eq!(parse_ego_tool_call("ego_status", &json!({})).unwrap(), BrowserRequest::Status);

    for bad in [
        json!({"script": ""}),
        json!({"script": "x", "extra": 1}),
        json!({"script": "x", "timeout_ms": 999}),
        json!({"script": "x", "timeout_ms": 600001}),
        json!({"script": "x", "timeout_ms": "1000"}),
        json!(["not", "object"]),
    ] {
        let error = parse_ego_tool_call("ego_run", &bad).expect_err("bad ego_run must fail");
        assert!(
            matches!(&error, BrowserToolError::InvalidArguments(_)),
            "{bad} -> {error:?}"
        );
        assert_eq!(error.code(), "browser_request_invalid");
    }
    assert!(parse_ego_tool_call("ego_status", &json!({"script": "x"})).is_err());
    assert!(parse_ego_tool_call("unknown_tool", &json!({})).is_err());
}

#[test]
fn key_normalization_matches_win32_names_and_never_infers_shift() {
    assert_eq!(keys::normalize_key("Control_L").unwrap(), "ctrl");
    assert_eq!(keys::normalize_key("Prior").unwrap(), "pageup");
    assert_eq!(keys::normalize_key("Next").unwrap(), "pagedown");
    assert_eq!(keys::normalize_key("ISO_Left_Tab").unwrap(), "tab");
    assert_eq!(keys::normalize_key("Return").unwrap(), "enter");
    assert_eq!(keys::normalize_key("F12").unwrap(), "f12");
    assert_eq!(keys::normalize_key("kp_7").unwrap(), "7");
    assert_eq!(keys::parse_chord_str("Ctrl+C").unwrap(), vec!["ctrl", "c"]);
    assert_eq!(keys::parse_chord_str("ctrl+plus").unwrap(), vec!["ctrl", "+"]);
    assert!(keys::parse_chord_str("ctrl++").is_err());
    assert!(keys::parse_chord_str("").is_err());
    assert!(keys::normalize_key("NotAKey").is_err());
}

#[test]
fn tools_dialect_declares_strict_schemas_and_decodes_batches() {
    let view = small_meta();
    let plain = codec::declare(CuaDialect::Tools, &view, desktop_caps());
    let names: Vec<&str> = plain.tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
    assert_eq!(names, vec!["desktop_act", "desktop_observe"]);
    assert!(plain.native_tools.is_empty());
    assert!(plain.extra_headers.is_empty());
    assert!(plain.system_addendum.as_deref().unwrap().contains("[0,1]"));

    let with_ego = codec::declare(CuaDialect::Tools, &view, all_caps());
    let names: Vec<&str> = with_ego.tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
    assert_eq!(
        names,
        vec!["desktop_act", "desktop_observe", "ego_run", "ego_status"]
    );

    let intent = codec::decode_call(
        CuaDialect::Tools,
        "call_1",
        "desktop_act",
        &json!({"steps": [
            {"op": "move", "target": {"x": 0.25, "y": 0.5}},
            {"op": "click", "target": {"x": 0.5, "y": 0.5}, "button": "right", "count": 2},
            {"op": "mouse_down", "button": "middle"},
            {"op": "mouse_up", "target": {"x": 0.1, "y": 0.1}},
            {"op": "drag", "from": {"x": 0.1, "y": 0.2}, "to": {"x": 0.4, "y": 0.5}},
            {"op": "scroll", "target": {"x": 0.5, "y": 0.5}, "delta": -3},
            {"op": "key", "chord": ["Control_L", "C"]},
            {"op": "key_down", "key": "Alt_L"},
            {"op": "key_up", "key": "Alt_L"},
            {"op": "release_all"},
            {"op": "text", "text": "hello"},
            {"op": "wait_ms", "ms": 250}
        ]}),
        &view,
        "test-goal",
    )
    .expect("desktop_act decodes");
    let actions = expect_desktop(intent);
    assert_eq!(actions.len(), 12);
    assert_eq!(
        actions[0],
        CoreAction::Move {
            target: Target::Point(norm(0.25, 0.5))
        }
    );
    assert_eq!(
        actions[1],
        CoreAction::Click {
            target: Target::Point(norm(0.5, 0.5)),
            button: MouseButton::Right,
            count: 2
        }
    );
    assert_eq!(
        actions[2],
        CoreAction::MouseDown {
            target: None,
            button: MouseButton::Middle
        }
    );
    assert_eq!(
        actions[3],
        CoreAction::MouseUp {
            target: Some(Target::Point(norm(0.1, 0.1))),
            button: MouseButton::Left
        }
    );
    assert_eq!(
        actions[4],
        CoreAction::Drag {
            from: Target::Point(norm(0.1, 0.2)),
            to: Target::Point(norm(0.4, 0.5))
        }
    );
    assert_eq!(
        actions[5],
        CoreAction::Scroll {
            target: Target::Point(norm(0.5, 0.5)),
            delta: -3
        }
    );
    assert_eq!(
        actions[6],
        CoreAction::Key {
            chord: vec!["ctrl".into(), "c".into()]
        }
    );
    assert_eq!(actions[7], CoreAction::KeyDown { key: "alt".into() });
    assert_eq!(actions[8], CoreAction::KeyUp { key: "alt".into() });
    assert_eq!(actions[9], CoreAction::ReleaseAll);
    assert_eq!(actions[10], CoreAction::Text("hello".into()));
    assert_eq!(actions[11], CoreAction::WaitMs(250));

    let too_many: Vec<Value> = (0..65).map(|_| json!({"op": "wait_ms", "ms": 1})).collect();
    for bad in [
        json!({"steps": []}),
        json!({"steps": too_many}),
        json!({"steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}, "count": 0}]}),
        json!({"steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}, "button": "Left"}]}),
        json!({"steps": [{"op": "click", "target": {"x": 1.5, "y": 0.5}}]}),
        json!({"steps": [{"op": "move", "target": {"x": 0.5, "y": 0.5}, "extra": 1}]}),
        json!({"steps": [{"op": "scroll", "target": {"x": 0.5, "y": 0.5}, "delta": 0}]}),
        json!({"steps": [{"op": "scroll", "target": {"x": 0.5, "y": 0.5}, "delta": 21}]}),
        json!({"steps": [{"op": "text", "text": ""}]}),
        json!({"steps": [{"op": "key", "chord": []}]}),
        json!({"steps": [{"op": "unknown"}]}),
    ] {
        let result = codec::decode_call(CuaDialect::Tools, "c", "desktop_act", &bad, &view, "test-goal");
        assert!(
            matches!(result, Err(CodecError::InvalidCall(_))),
            "{bad} -> {result:?}"
        );
    }

    let observe = codec::decode_call(
        CuaDialect::Tools,
        "c",
        "desktop_observe",
        &json!({"roi": {"x": 10, "y": 20, "width": 30, "height": 40}}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        observe,
        DecodedIntent::Observe {
            roi: Some(Rect {
                x: 10,
                y: 20,
                width: 30,
                height: 40
            })
        }
    );
    assert_eq!(
        codec::decode_call(CuaDialect::Tools, "c", "desktop_observe", &json!({}), &view, "test-goal").unwrap(),
        DecodedIntent::Observe { roi: None }
    );
    assert!(
        codec::decode_call(
            CuaDialect::Tools,
            "c",
            "desktop_observe",
            &json!({"roi": {"x": 0, "y": 0, "width": 0, "height": 10}}),
            &view, "test-goal"
        )
        .is_err()
    );
    assert!(
        codec::decode_call(
            CuaDialect::Tools,
            "c",
            "desktop_observe",
            &json!({"roi": {"x": 0, "y": 0, "width": 10, "height": 10}, "extra": true}),
            &view, "test-goal"
        )
        .is_err()
    );

    let browser = codec::decode_call(
        CuaDialect::Tools,
        "c",
        "ego_run",
        &json!({"script": "console.log(1)"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        browser,
        DecodedIntent::Browser(BrowserRequest::Run {
            script: "console.log(1)".into(),
            timeout_ms: None
        })
    );
    let browser = codec::decode_call(CuaDialect::Tools, "c", "ego_status", &json!({}), &view, "test-goal").unwrap();
    assert_eq!(browser, DecodedIntent::Browser(BrowserRequest::Status));

    let reply = CodecReply {
        text: "done".into(),
        finish_reason: CodecFinishReason::Stop,
        ..Default::default()
    };
    let decoded = codec::decode(CuaDialect::Tools, &reply, &view, "test-goal").unwrap();
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].intent, DecodedIntent::Finished("done".into()));

    let truncated = CodecReply {
        finish_reason: CodecFinishReason::Length,
        ..Default::default()
    };
    assert!(matches!(
        codec::decode(CuaDialect::Tools, &truncated, &view, "test-goal"),
        Err(CodecError::IncompleteReply(_))
    ));
    let filtered = CodecReply {
        finish_reason: CodecFinishReason::ContentFilter,
        ..Default::default()
    };
    assert!(matches!(
        codec::decode(CuaDialect::Tools, &filtered, &view, "test-goal"),
        Err(CodecError::IncompleteReply(_))
    ));

    let malformed = CodecReply {
        tool_calls: vec![CodecToolCall {
            id: "c1".into(),
            name: "desktop_act".into(),
            arguments: "{bad".into(),
        }],
        finish_reason: CodecFinishReason::ToolCalls,
        ..Default::default()
    };
    assert!(matches!(
        codec::decode(CuaDialect::Tools, &malformed, &view, "test-goal"),
        Err(CodecError::InvalidCall(_))
    ));
}

#[test]
fn openai_computer_dialect_declares_native_tool_and_maps_actions() {
    let view = small_meta();
    let spec = codec::declare(CuaDialect::OpenaiComputer, &view, desktop_caps());
    assert_eq!(spec.native_tools, vec![json!({"type": "computer"})]);
    assert!(spec.tools.is_empty());

    let click = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"actions": [{"type": "click", "x": 50, "y": 75, "button": "left"}]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        click,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.5, 0.75)),
            button: MouseButton::Left,
            count: 1
        }])
    );

    let modified = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer",
        &json!({"action": {"type": "click", "x": 10, "y": 20, "keys": ["Shift"]}}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        modified,
        DecodedIntent::Desktop(vec![
            CoreAction::KeyDown {
                key: "shift".into()
            },
            CoreAction::Click {
                target: Target::Point(norm(0.1, 0.2)),
                button: MouseButton::Left,
                count: 1
            },
            CoreAction::KeyUp {
                key: "shift".into()
            },
        ])
    );

    let multi = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"actions": [
            {"type": "double_click", "x": 10, "y": 20},
            {"type": "right_click", "x": 30, "y": 40},
            {"type": "middle_click", "x": 50, "y": 60}
        ]}),
        &view,
        "test-goal",
    )
    .unwrap();
    let actions = expect_desktop(multi);
    assert_eq!(
        actions[0],
        CoreAction::Click {
            target: Target::Point(norm(0.1, 0.2)),
            button: MouseButton::Left,
            count: 2
        }
    );
    assert_eq!(
        actions[1],
        CoreAction::Click {
            target: Target::Point(norm(0.3, 0.4)),
            button: MouseButton::Right,
            count: 1
        }
    );
    assert_eq!(
        actions[2],
        CoreAction::Click {
            target: Target::Point(norm(0.5, 0.6)),
            button: MouseButton::Middle,
            count: 1
        }
    );

    let drag = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"action": "drag", "path": [{"x": 10, "y": 10}, {"x": 20, "y": 20}, {"x": 80, "y": 90}]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        drag,
        DecodedIntent::Desktop(vec![CoreAction::Drag {
            from: Target::Point(norm(0.1, 0.1)),
            to: Target::Point(norm(0.8, 0.9))
        }])
    );

    let keys_intent = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"actions": [{"type": "keypress", "keys": ["Control_L", "C"]}]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        keys_intent,
        DecodedIntent::Desktop(vec![CoreAction::Key {
            chord: vec!["ctrl".into(), "c".into()]
        }])
    );

    let typed = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"actions": [{"type": "type", "text": "hello"}]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        typed,
        DecodedIntent::Desktop(vec![CoreAction::Text("hello".into())])
    );

    let scroll = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"actions": [{"type": "scroll", "x": 50, "y": 50, "scroll_y": 200}]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        scroll,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.5, 0.5)),
            delta: -2
        }])
    );
    let scroll_up = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"actions": [{"type": "scroll", "x": 50, "y": 50, "scroll_y": -300}]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        scroll_up,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.5, 0.5)),
            delta: 3
        }])
    );
    assert!(matches!(
        codec::decode_call(
            CuaDialect::OpenaiComputer,
            "cc",
            "computer_call",
            &json!({"actions": [{"type": "scroll", "x": 50, "y": 50, "scroll_x": 100, "scroll_y": 0}]}),
            &view, "test-goal"
        ),
        Err(CodecError::Unsupported(_))
    ));

    let wait = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"actions": [{"type": "wait", "ms": 750}]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(wait, DecodedIntent::Desktop(vec![CoreAction::WaitMs(750)]));
    let shot = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"actions": [{"type": "screenshot"}]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(shot, DecodedIntent::Observe { roi: None });
    let down = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"actions": [{"type": "left_mouse_down", "x": 10, "y": 10}]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        down,
        DecodedIntent::Desktop(vec![CoreAction::MouseDown {
            target: Some(Target::Point(norm(0.1, 0.1))),
            button: MouseButton::Left
        }])
    );
    let finished = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({"actions": [{"type": "terminate", "text": "all set"}]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(finished, DecodedIntent::Finished("all set".into()));

    assert!(matches!(
        codec::decode_call(
            CuaDialect::OpenaiComputer,
            "cc",
            "computer_call",
            &json!({"actions": [{"type": "click", "x": 101, "y": 10}]}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));
    assert!(matches!(
        codec::decode_call(
            CuaDialect::OpenaiComputer,
            "cc",
            "computer_call",
            &json!({"actions": []}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));
    assert!(matches!(
        codec::decode_call(
            CuaDialect::OpenaiComputer,
            "cc",
            "computer_call",
            &json!({"actions": [{"type": "click", "x": 10}]}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));
    assert!(matches!(
        codec::decode_call(
            CuaDialect::OpenaiComputer,
            "cc",
            "computer_call",
            &json!({"actions": [{"type": "screenshot"}, {"type": "click", "x": 10, "y": 10}]}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));
    assert!(matches!(
        codec::decode_call(
            CuaDialect::OpenaiComputer,
            "cc",
            "computer_call",
            &json!({"actions": [{"type": "fly"}]}),
            &view, "test-goal"
        ),
        Err(CodecError::Unsupported(_))
    ));
}

#[test]
fn anthropic_computer_dialect_declares_zoom_tool_and_maps_actions() {
    let view = small_meta();
    let spec = codec::declare(CuaDialect::AnthropicComputer, &view, desktop_caps());
    assert!(spec.tools.is_empty());
    assert_eq!(spec.native_tools.len(), 1);
    assert_eq!(spec.native_tools[0]["type"], "computer_20251124");
    assert_eq!(spec.native_tools[0]["name"], "computer");
    assert_eq!(spec.native_tools[0]["display_width_px"], 101);
    assert_eq!(spec.native_tools[0]["display_height_px"], 101);
    assert_eq!(spec.native_tools[0]["enable_zoom"], true);
    assert_eq!(
        spec.extra_headers,
        vec![(
            "anthropic-beta".to_string(),
            "computer-use-2025-11-24".to_string()
        )]
    );

    let click = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "left_click", "coordinate": [10, 20]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        click,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.1, 0.2)),
            button: MouseButton::Left,
            count: 1
        }])
    );

    let right = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer_20251124",
        &json!({"action": "right_click", "coordinate": [30, 40]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        right,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.3, 0.4)),
            button: MouseButton::Right,
            count: 1
        }])
    );
    let triple = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "triple_click", "coordinate": [50, 60]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        triple,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.5, 0.6)),
            button: MouseButton::Left,
            count: 3
        }])
    );

    let held = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "left_click", "coordinate": [10, 20], "key": "shift"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        held,
        DecodedIntent::Desktop(vec![
            CoreAction::KeyDown {
                key: "shift".into()
            },
            CoreAction::Click {
                target: Target::Point(norm(0.1, 0.2)),
                button: MouseButton::Left,
                count: 1
            },
            CoreAction::KeyUp {
                key: "shift".into()
            },
        ])
    );

    let pointed = observation_meta(101, 101, Some(norm(0.25, 0.5)));
    let pointer_click = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "left_click"}),
        &pointed,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        pointer_click,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.25, 0.5)),
            button: MouseButton::Left,
            count: 1
        }])
    );
    assert!(matches!(
        codec::decode_call(
            CuaDialect::AnthropicComputer,
            "t1",
            "computer",
            &json!({"action": "left_click"}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));

    let move_intent = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "mouse_move", "coordinate": [20, 30]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        move_intent,
        DecodedIntent::Desktop(vec![CoreAction::Move {
            target: Target::Point(norm(0.2, 0.3))
        }])
    );
    let drag = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "left_click_drag", "start_coordinate": [10, 10], "coordinate": [80, 90]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        drag,
        DecodedIntent::Desktop(vec![CoreAction::Drag {
            from: Target::Point(norm(0.1, 0.1)),
            to: Target::Point(norm(0.8, 0.9))
        }])
    );
    let down = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "left_mouse_down", "coordinate": [10, 10]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        down,
        DecodedIntent::Desktop(vec![CoreAction::MouseDown {
            target: Some(Target::Point(norm(0.1, 0.1))),
            button: MouseButton::Left
        }])
    );
    let up = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "left_mouse_up"}),
        &pointed,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        up,
        DecodedIntent::Desktop(vec![CoreAction::MouseUp {
            target: Some(Target::Point(norm(0.25, 0.5))),
            button: MouseButton::Left
        }])
    );

    let typed = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "type", "text": "hello"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        typed,
        DecodedIntent::Desktop(vec![CoreAction::Text("hello".into())])
    );
    assert!(
        codec::decode_call(
            CuaDialect::AnthropicComputer,
            "t1",
            "computer",
            &json!({"action": "type", "text": ""}),
            &view, "test-goal"
        )
        .is_err()
    );
    let keyed = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "key", "text": "ctrl+c"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        keyed,
        DecodedIntent::Desktop(vec![CoreAction::Key {
            chord: vec!["ctrl".into(), "c".into()]
        }])
    );
    let hold = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "hold_key", "text": "shift", "duration": 0.5}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        hold,
        DecodedIntent::Desktop(vec![
            CoreAction::KeyDown {
                key: "shift".into()
            },
            CoreAction::WaitMs(500),
            CoreAction::KeyUp {
                key: "shift".into()
            },
        ])
    );
    assert!(
        codec::decode_call(
            CuaDialect::AnthropicComputer,
            "t1",
            "computer",
            &json!({"action": "hold_key", "text": "shift", "duration": 101}),
            &view, "test-goal"
        )
        .is_err()
    );

    let scroll = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "scroll", "scroll_direction": "up", "scroll_amount": 3, "coordinate": [50, 50]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        scroll,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.5, 0.5)),
            delta: 3
        }])
    );
    let scroll_down = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "scroll", "scroll_direction": "down", "scroll_amount": 2}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        scroll_down,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.5, 0.5)),
            delta: -2
        }])
    );
    let scroll_pointer = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "scroll", "scroll_direction": "up", "scroll_amount": 1}),
        &pointed,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        scroll_pointer,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.25, 0.5)),
            delta: 1
        }])
    );
    assert!(matches!(
        codec::decode_call(
            CuaDialect::AnthropicComputer,
            "t1",
            "computer",
            &json!({"action": "scroll", "scroll_direction": "left", "scroll_amount": 1, "coordinate": [50, 50]}),
            &view, "test-goal"
        ),
        Err(CodecError::Unsupported(_))
    ));
    assert!(
        codec::decode_call(
            CuaDialect::AnthropicComputer,
            "t1",
            "computer",
            &json!({"action": "scroll", "scroll_direction": "up", "scroll_amount": 0}),
            &view, "test-goal"
        )
        .is_err()
    );

    let wait = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "wait", "duration": 1.5}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(wait, DecodedIntent::Desktop(vec![CoreAction::WaitMs(1500)]));
    assert_eq!(
        codec::decode_call(
            CuaDialect::AnthropicComputer,
            "t1",
            "computer",
            &json!({"action": "screenshot"}),
            &view, "test-goal"
        )
        .unwrap(),
        DecodedIntent::Observe { roi: None }
    );

    let zoom = codec::decode_call(
        CuaDialect::AnthropicComputer,
        "t1",
        "computer",
        &json!({"action": "zoom", "region": [10, 20, 40, 60]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        zoom,
        DecodedIntent::Observe {
            roi: Some(Rect {
                x: 10,
                y: 20,
                width: 30,
                height: 40
            })
        }
    );
    for bad_region in [
        json!([10, 20, 10, 60]),
        json!([10, 20, 40]),
        json!([-1, 0, 10, 10]),
        json!([0, 0, 102, 10]),
        json!([1.5, 0, 10, 10]),
    ] {
        let result = codec::decode_call(
            CuaDialect::AnthropicComputer,
            "t1",
            "computer",
            &json!({"action": "zoom", "region": bad_region}),
            &view,
            "test-goal",
        );
        assert!(
            matches!(result, Err(CodecError::InvalidCall(_))),
            "{bad_region} -> {result:?}"
        );
    }
    assert!(matches!(
        codec::decode_call(
            CuaDialect::AnthropicComputer,
            "t1",
            "computer",
            &json!({"action": "launch_rockets"}),
            &view, "test-goal"
        ),
        Err(CodecError::Unsupported(_))
    ));
}

#[test]
fn gemini_computer_dialect_declares_browser_tool_and_requires_coordinates() {
    let view = small_meta();
    let spec = codec::declare(CuaDialect::GeminiComputer, &view, desktop_caps());
    assert!(spec.tools.is_empty());
    assert!(spec.extra_headers.is_empty());
    assert_eq!(
        spec.native_tools,
        vec![json!({"computerUse": {
            "environment": "ENVIRONMENT_BROWSER",
            "excludedPredefinedFunctions": ["open_web_browser", "search", "go_forward", "go_back"]
        }})]
    );
    assert!(spec.system_addendum.as_deref().unwrap().contains("1000"));

    let click = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "web_agent_api:click_at",
        &json!({"x": 250, "y": 500}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        click,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.25, 0.5)),
            button: MouseButton::Left,
            count: 1
        }])
    );
    let edge = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "click_at",
        &json!({"x": 1000, "y": 1000}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        edge,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(1.0, 1.0)),
            button: MouseButton::Left,
            count: 1
        }])
    );
    assert!(matches!(
        codec::decode_call(
            CuaDialect::GeminiComputer,
            "t1",
            "click_at",
            &json!({"y": 100}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));
    assert!(matches!(
        codec::decode_call(
            CuaDialect::GeminiComputer,
            "t1",
            "click_at",
            &json!({"x": 100}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));
    assert!(matches!(
        codec::decode_call(
            CuaDialect::GeminiComputer,
            "t1",
            "click_at",
            &json!({"x": 1001, "y": 100}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));

    let hover = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "hover_at",
        &json!({"x": 750, "y": 250}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        hover,
        DecodedIntent::Desktop(vec![CoreAction::Move {
            target: Target::Point(norm(0.75, 0.25))
        }])
    );

    let typed = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "type_text_at",
        &json!({"x": 500, "y": 500, "text": "abc", "press_enter": true}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        typed,
        DecodedIntent::Desktop(vec![
            CoreAction::Click {
                target: Target::Point(norm(0.5, 0.5)),
                button: MouseButton::Left,
                count: 1
            },
            CoreAction::Text("abc".into()),
            CoreAction::Key {
                chord: vec!["enter".into()]
            },
        ])
    );
    let typed_plain = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "type_text_at",
        &json!({"x": 500, "y": 500, "text": "abc"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        typed_plain,
        DecodedIntent::Desktop(vec![
            CoreAction::Click {
                target: Target::Point(norm(0.5, 0.5)),
                button: MouseButton::Left,
                count: 1
            },
            CoreAction::Text("abc".into()),
        ])
    );
    assert!(matches!(
        codec::decode_call(
            CuaDialect::GeminiComputer,
            "t1",
            "type_text_at",
            &json!({"x": 500, "y": 500, "text": "abc", "press_enter": "yes"}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));

    let chord = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "key_combination",
        &json!({"keys": "Control+c"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        chord,
        DecodedIntent::Desktop(vec![CoreAction::Key {
            chord: vec!["ctrl".into(), "c".into()]
        }])
    );

    let scroll = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "scroll_at",
        &json!({"x": 500, "y": 500, "direction": "down", "magnitude": 800}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        scroll,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.5, 0.5)),
            delta: -8
        }])
    );
    let scroll_default = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "scroll_at",
        &json!({"x": 500, "y": 500, "direction": "up"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        scroll_default,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.5, 0.5)),
            delta: 8
        }])
    );
    assert!(matches!(
        codec::decode_call(
            CuaDialect::GeminiComputer,
            "t1",
            "scroll_at",
            &json!({"x": 500, "y": 500, "direction": "right"}),
            &view, "test-goal"
        ),
        Err(CodecError::Unsupported(_))
    ));
    assert!(matches!(
        codec::decode_call(
            CuaDialect::GeminiComputer,
            "t1",
            "scroll_at",
            &json!({"x": 500, "y": 500, "direction": "up", "magnitude": 0}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));
    let doc = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "scroll_document",
        &json!({"direction": "down"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        doc,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.5, 0.5)),
            delta: -8
        }])
    );

    let drag = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "drag_and_drop",
        &json!({"x": 250, "y": 250, "destination_x": 750, "destination_y": 750}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        drag,
        DecodedIntent::Desktop(vec![CoreAction::Drag {
            from: Target::Point(norm(0.25, 0.25)),
            to: Target::Point(norm(0.75, 0.75))
        }])
    );
    assert!(matches!(
        codec::decode_call(
            CuaDialect::GeminiComputer,
            "t1",
            "drag_and_drop",
            &json!({"x": 250, "y": 250, "destination_x": 750}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));

    let wait = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "wait_5_seconds",
        &json!({}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(wait, DecodedIntent::Desktop(vec![CoreAction::WaitMs(5000)]));
    assert_eq!(
        codec::decode_call(CuaDialect::GeminiComputer, "t1", "screenshot", &json!({}), &view, "test-goal").unwrap(),
        DecodedIntent::Observe { roi: None }
    );

    let nav = codec::decode_call(
        CuaDialect::GeminiComputer,
        "t1",
        "navigate",
        &json!({"url": "https://example.com/a?b=1"}),
        &view,
        "test-goal",
    )
    .unwrap();
    match nav {
        DecodedIntent::Browser(BrowserRequest::Run { script, timeout_ms }) => {
            assert!(script.contains("\"https://example.com/a?b=1\""), "{script}");
            assert!(script.contains("await page.goto(url);"), "{script}");
            assert!(script.contains("listTaskSpaces"), "{script}");
            assert!(timeout_ms.is_none());
        }
        other => panic!("expected browser run, got {other:?}"),
    }
    assert!(matches!(
        codec::decode_call(
            CuaDialect::GeminiComputer,
            "t1",
            "navigate",
            &json!({"url": "ftp://example.com"}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));
    assert!(matches!(
        codec::decode_call(CuaDialect::GeminiComputer, "t1", "navigate", &json!({}), &view, "test-goal"),
        Err(CodecError::InvalidCall(_))
    ));
    assert!(matches!(
        codec::decode_call(CuaDialect::GeminiComputer, "t1", "launch_browser", &json!({}), &view, "test-goal"),
        Err(CodecError::Unsupported(_))
    ));
}

#[test]
fn qwen_vl_dialect_decodes_structured_and_tagged_calls() {
    let view = small_meta();
    let spec = codec::declare(CuaDialect::QwenVl, &view, desktop_caps());
    assert_eq!(spec.tools.len(), 1);
    assert_eq!(spec.tools[0]["name"], "computer");
    assert_eq!(spec.tools[0]["parameters"]["required"], json!(["action"]));
    assert!(
        spec.tools[0]["parameters"]["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "screenshot")
    );
    assert!(spec.system_addendum.as_deref().unwrap().contains("1000x1000"));

    let click = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "left_click", "coordinate": [250, 750]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        click,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.25, 0.75)),
            button: MouseButton::Left,
            count: 1
        }])
    );
    let double = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer_use",
        &json!({"action": "double_click", "coordinate": [500, 500]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        double,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.5, 0.5)),
            button: MouseButton::Left,
            count: 2
        }])
    );
    let triple = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "triple_click", "coordinate": [250, 250]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        triple,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.25, 0.25)),
            button: MouseButton::Left,
            count: 3
        }])
    );
    let modified = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "left_click", "coordinate": [250, 250], "text": "ctrl"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        modified,
        DecodedIntent::Desktop(vec![
            CoreAction::KeyDown {
                key: "ctrl".into()
            },
            CoreAction::Click {
                target: Target::Point(norm(0.25, 0.25)),
                button: MouseButton::Left,
                count: 1
            },
            CoreAction::KeyUp {
                key: "ctrl".into()
            },
        ])
    );
    assert!(matches!(
        codec::decode_call(
            CuaDialect::QwenVl,
            "q1",
            "computer",
            &json!({"action": "left_click"}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));
    assert!(matches!(
        codec::decode_call(
            CuaDialect::QwenVl,
            "q1",
            "computer",
            &json!({"action": "left_click", "coordinate": [1001, 0]}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));

    let moved = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "mouse_move", "coordinate": [750, 250]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        moved,
        DecodedIntent::Desktop(vec![CoreAction::Move {
            target: Target::Point(norm(0.75, 0.25))
        }])
    );
    let drag = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "left_click_drag", "start_coordinate": [250, 250], "coordinate": [750, 750]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        drag,
        DecodedIntent::Desktop(vec![CoreAction::Drag {
            from: Target::Point(norm(0.25, 0.25)),
            to: Target::Point(norm(0.75, 0.75))
        }])
    );
    let drag_alias = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "left_click_drag", "start_coordinate": [250, 250], "end_coordinate": [750, 750]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(drag_alias, drag);
    assert!(matches!(
        codec::decode_call(
            CuaDialect::QwenVl,
            "q1",
            "computer",
            &json!({"action": "left_click_drag", "coordinate": [750, 750]}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));

    let keyed = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "key", "keys": ["Control_L", "C"]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        keyed,
        DecodedIntent::Desktop(vec![CoreAction::Key {
            chord: vec!["ctrl".into(), "c".into()]
        }])
    );
    let typed = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "type", "text": "hello"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        typed,
        DecodedIntent::Desktop(vec![CoreAction::Text("hello".into())])
    );
    assert!(
        codec::decode_call(
            CuaDialect::QwenVl,
            "q1",
            "computer",
            &json!({"action": "type", "text": ""}),
            &view, "test-goal"
        )
        .is_err()
    );

    let scroll = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "scroll", "pixels": 100}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        scroll,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.5, 0.5)),
            delta: 1
        }])
    );
    let scroll_down = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "scroll", "pixels": -250, "coordinate": [250, 250]}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        scroll_down,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.25, 0.25)),
            delta: -3
        }])
    );
    let pointed = observation_meta(101, 101, Some(norm(0.25, 0.5)));
    let scroll_pointer = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "scroll", "pixels": 50}),
        &pointed,
        "test-goal",
    )
    .unwrap();
    assert_eq!(
        scroll_pointer,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.25, 0.5)),
            delta: 20
        }])
    );
    assert!(matches!(
        codec::decode_call(
            CuaDialect::QwenVl,
            "q1",
            "computer",
            &json!({"action": "hscroll", "pixels": 100}),
            &view, "test-goal"
        ),
        Err(CodecError::Unsupported(_))
    ));
    assert!(matches!(
        codec::decode_call(
            CuaDialect::QwenVl,
            "q1",
            "computer",
            &json!({"action": "scroll", "pixels": 0}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));

    assert_eq!(
        codec::decode_call(
            CuaDialect::QwenVl,
            "q1",
            "computer",
            &json!({"action": "screenshot"}),
            &view, "test-goal"
        )
        .unwrap(),
        DecodedIntent::Observe { roi: None }
    );
    let waited = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "wait"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(waited, DecodedIntent::Desktop(vec![CoreAction::WaitMs(1000)]));
    let waited = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "wait", "time": 2.5}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(waited, DecodedIntent::Desktop(vec![CoreAction::WaitMs(2500)]));
    assert!(
        codec::decode_call(
            CuaDialect::QwenVl,
            "q1",
            "computer",
            &json!({"action": "wait", "time": -1}),
            &view, "test-goal"
        )
        .is_err()
    );
    let answered = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "answer", "text": "done"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(answered, DecodedIntent::Finished("done".into()));
    let terminated = codec::decode_call(
        CuaDialect::QwenVl,
        "q1",
        "computer",
        &json!({"action": "terminate", "status": "success"}),
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(terminated, DecodedIntent::Finished("success".into()));
    assert!(matches!(
        codec::decode_call(
            CuaDialect::QwenVl,
            "q1",
            "computer",
            &json!({"action": "fly"}),
            &view, "test-goal"
        ),
        Err(CodecError::InvalidCall(_))
    ));

    // Tagged text form (both zero-width and plain tags).
    let zw = '\u{200B}';
    let text = format!(
        "Let me click.<{zw}tool_call>{{\"name\":\"computer\",\"arguments\":{{\"action\":\"left_click\",\"coordinate\":[250,750]}}}}</{zw}tool_call>"
    );
    let calls = codec::decode(
        CuaDialect::QwenVl,
        &CodecReply {
            text,
            finish_reason: CodecFinishReason::Stop,
            ..Default::default()
        },
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_id, "qwen_text_0");
    assert_eq!(calls[0].tool_name, "computer");
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.25, 0.75)),
            button: MouseButton::Left,
            count: 1
        }])
    );

    let plain = "<tool_call>{\"action\":\"type\",\"text\":\"hi\"}</tool_call>".to_owned();
    let calls = codec::decode(
        CuaDialect::QwenVl,
        &CodecReply {
            text: plain,
            finish_reason: CodecFinishReason::Stop,
            ..Default::default()
        },
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool_name, "computer");
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Text("hi".into())])
    );

    let ego = format!(
        "<{zw}tool_call>{{\"name\":\"ego_run\",\"arguments\":\"{{\\\"script\\\":\\\"console.log(1)\\\"}}\"}}</{zw}tool_call>"
    );
    let calls = codec::decode(
        CuaDialect::QwenVl,
        &CodecReply {
            text: ego,
            finish_reason: CodecFinishReason::Stop,
            ..Default::default()
        },
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool_name, "ego_run");
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Browser(BrowserRequest::Run {
            script: "console.log(1)".into(),
            timeout_ms: None
        })
    );

    let malformed = format!("<{zw}tool_call>{{not json}}</{zw}tool_call>");
    assert!(matches!(
        codec::vlm::decode_qwen_text(&malformed, &view),
        Err(CodecError::InvalidCall(_))
    ));
    assert!(codec::vlm::decode_qwen_text("just a thought", &view).unwrap().is_empty());
}

#[test]
fn uitars_dialect_decodes_seed_blocks_and_rejects_out_of_bounds_points() {
    let view = small_meta();
    let spec = codec::declare(CuaDialect::UiTars, &view, all_caps());
    assert!(spec.tools.is_empty());
    assert!(spec.native_tools.is_empty());
    assert!(spec.extra_headers.is_empty());
    let addendum = spec.system_addendum.as_deref().unwrap();
    assert!(addendum.contains("<seed:tool_call>"));
    assert!(addendum.contains("<point>"));
    assert!(addendum.contains("finished"));

    let click = "<gui_think>click the button</gui_think>\n\
<seed:tool_call><function=click><parameter=point><point>250 750</point></parameter></function></seed:tool_call>";
    let calls = codec::decode(
        CuaDialect::UiTars,
        &CodecReply {
            text: click.into(),
            finish_reason: CodecFinishReason::Stop,
            ..Default::default()
        },
        &view,
        "test-goal",
    )
    .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_id, "uitars_0");
    assert_eq!(calls[0].tool_name, "click");
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.25, 0.75)),
            button: MouseButton::Left,
            count: 1
        }])
    );

    let double = "<seed:tool_call><function=left_double><parameter=point><point>100 200</point></parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(double, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.1, 0.2)),
            button: MouseButton::Left,
            count: 2
        }])
    );
    let right = "<seed:tool_call><function=right_single><parameter=point><point>100 200</point></parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(right, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.1, 0.2)),
            button: MouseButton::Right,
            count: 1
        }])
    );
    let moved = "<seed:tool_call><function=move_to><parameter=point><point>500 500</point></parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(moved, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Move {
            target: Target::Point(norm(0.5, 0.5))
        }])
    );

    let drag = "<seed:tool_call><function=drag><parameter=start_point><point>100 200</point></parameter><parameter=end_point><point>800 900</point></parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(drag, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Drag {
            from: Target::Point(norm(0.1, 0.2)),
            to: Target::Point(norm(0.8, 0.9))
        }])
    );

    let hotkey = "<seed:tool_call><function=hotkey><parameter=key>Control_L c</parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(hotkey, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Key {
            chord: vec!["ctrl".into(), "c".into()]
        }])
    );
    let hotkey_plus = "<seed:tool_call><function=hotkey><parameter=key>Control_L+c</parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(hotkey_plus, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Key {
            chord: vec!["ctrl".into(), "c".into()]
        }])
    );
    let pressed = "<seed:tool_call><function=press><parameter=key>Return</parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(pressed, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Key {
            chord: vec!["enter".into()]
        }])
    );
    let released = "<seed:tool_call><function=release><parameter=key>Shift_L</parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(released, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::KeyUp {
            key: "shift".into()
        }])
    );
    let typed = "<seed:tool_call><function=type><parameter=content>hello</parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(typed, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Text("hello".into())])
    );
    let typed_empty = "<seed:tool_call><function=type><parameter=content></parameter></function></seed:tool_call>";
    assert!(matches!(
        codec::vlm::decode_uitars_text(typed_empty, &view),
        Err(CodecError::InvalidCall(_))
    ));

    let scroll = "<seed:tool_call><function=scroll><parameter=direction>up</parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(scroll, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.5, 0.5)),
            delta: 5
        }])
    );
    let scroll_down = "<seed:tool_call><function=scroll><parameter=direction>down</parameter><parameter=point><point>250 250</point></parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(scroll_down, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.25, 0.25)),
            delta: -5
        }])
    );
    let pointed = observation_meta(101, 101, Some(norm(0.25, 0.5)));
    let calls = codec::vlm::decode_uitars_text(scroll, &pointed).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::Scroll {
            target: Target::Point(norm(0.25, 0.5)),
            delta: 5
        }])
    );
    assert!(matches!(
        codec::vlm::decode_uitars_text(
            "<seed:tool_call><function=scroll><parameter=direction>left</parameter></function></seed:tool_call>",
            &view
        ),
        Err(CodecError::Unsupported(_))
    ));

    // A function tag with no parameters is valid for `wait`.
    let calls = codec::vlm::decode_uitars_text("<seed:tool_call><function=wait></function></seed:tool_call>", &view).unwrap();
    assert_eq!(calls[0].intent, DecodedIntent::Desktop(vec![CoreAction::WaitMs(1000)]));
    let calls = codec::vlm::decode_uitars_text(
        "<seed:tool_call><function=wait><parameter=time>2</parameter></function></seed:tool_call>",
        &view,
    )
    .unwrap();
    assert_eq!(calls[0].intent, DecodedIntent::Desktop(vec![CoreAction::WaitMs(2000)]));

    let down = "<seed:tool_call><function=mouse_down><parameter=button>right</parameter><parameter=point><point>250 250</point></parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(down, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::MouseDown {
            target: Some(Target::Point(norm(0.25, 0.25))),
            button: MouseButton::Right
        }])
    );
    let up = "<seed:tool_call><function=mouse_up></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(up, &view).unwrap();
    assert_eq!(
        calls[0].intent,
        DecodedIntent::Desktop(vec![CoreAction::MouseUp {
            target: None,
            button: MouseButton::Left
        }])
    );

    let shot = "<seed:tool_call><function=take_screenshot></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(shot, &view).unwrap();
    assert_eq!(calls[0].intent, DecodedIntent::Observe { roi: None });
    let open = "<seed:tool_call><function=open_computer></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(open, &view).unwrap();
    assert_eq!(calls[0].intent, DecodedIntent::Observe { roi: None });

    // finished stops further functions and defaults empty content.
    let finished = "<seed:tool_call><function=finished><parameter=content>All done</parameter></function><function=click><parameter=point><point>10 10</point></parameter></function></seed:tool_call><seed:tool_call><function=click><parameter=point><point>20 20</point></parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(finished, &view).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].intent, DecodedIntent::Finished("All done".into()));
    let calls = codec::vlm::decode_uitars_text(
        "<seed:tool_call><function=finished></function></seed:tool_call>",
        &view,
    )
    .unwrap();
    assert_eq!(calls[0].intent, DecodedIntent::Finished("Task completed.".into()));
    let calls = codec::vlm::decode_uitars_text(
        "<seed:tool_call><function=call_user><parameter=content>Need help</parameter></function></seed:tool_call>",
        &view,
    )
    .unwrap();
    assert_eq!(calls[0].intent, DecodedIntent::Finished("Need help".into()));

    // Out-of-bounds, missing, malformed, unterminated and unknown calls are errors.
    for bad in [
        "<seed:tool_call><function=click><parameter=point><point>1024 768</point></parameter></function></seed:tool_call>",
        "<seed:tool_call><function=click><parameter=point><point>1001 10</point></parameter></function></seed:tool_call>",
        "<seed:tool_call><function=click><parameter=point><point>10</point></parameter></function></seed:tool_call>",
        "<seed:tool_call><function=click><parameter=point><point>a b</point></parameter></function></seed:tool_call>",
        "<seed:tool_call><function=click></function></seed:tool_call>",
        "<seed:tool_call><function=teleport><parameter=point><point>10 10</point></parameter></function></seed:tool_call>",
        "<seed:tool_call><function=click><parameter=point><point>10 10</point></parameter></function>",
        "<seed:tool_call>not xml</seed:tool_call>",
    ] {
        let result = codec::vlm::decode_uitars_text(bad, &view);
        assert!(
            matches!(result, Err(CodecError::InvalidCall(_))),
            "{bad} -> {result:?}"
        );
    }
    assert!(codec::vlm::decode_uitars_text("no blocks here", &view).unwrap().is_empty());

    let multi = "<seed:tool_call><function=click><parameter=point><point>10 10</point></parameter></function><function=move_to><parameter=point><point>20 20</point></parameter></function></seed:tool_call>";
    let calls = codec::vlm::decode_uitars_text(multi, &view).unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].call_id, "uitars_0");
    assert_eq!(calls[1].call_id, "uitars_1");
    assert_eq!(calls[1].tool_name, "move_to");
}

// ---------------------------------------------------------------------------
// R1 follow-up coverage: mirror-free codecs, native confirmation, observation
// boundaries, receipt-accurate accounting, isolated Gemini goal spaces and
// provider-native continuation blocks.
// ---------------------------------------------------------------------------

fn script_goal_space_name(script: &str) -> String {
    let marker = "const goalSpaceName = ";
    let start = script
        .find(marker)
        .unwrap_or_else(|| panic!("missing goal space const in {script}"))
        + marker.len();
    let rest = &script[start..];
    let end = rest.find(';').expect("goal space const terminator");
    serde_json::from_str::<String>(rest[..end].trim()).expect("goal space string literal")
}

#[test]
fn tool_call_args_normalizes_blank_arguments_and_codec_uses_it() {
    let blank = CodecToolCall {
        id: "c1".into(),
        name: "desktop_observe".into(),
        arguments: " \n\t ".into(),
    };
    assert_eq!(blank.args().unwrap(), json!({}));
    let padded = CodecToolCall {
        id: "c2".into(),
        name: "desktop_observe".into(),
        arguments: "  {\"roi\": null}  ".into(),
    };
    assert_eq!(padded.args().unwrap(), json!({"roi": null}));
    let malformed = CodecToolCall {
        id: "c3".into(),
        name: "desktop_act".into(),
        arguments: "{\"steps\": [".into(),
    };
    assert!(malformed.args().is_err());

    let view = small_meta();
    let reply = CodecReply {
        text: String::new(),
        tool_calls: vec![blank],
        finish_reason: CodecFinishReason::ToolCalls,
        ..Default::default()
    };
    let decoded = codec::decode(CuaDialect::Tools, &reply, &view, "test-goal").unwrap();
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].call_id, "c1");
    assert_eq!(decoded[0].tool_name, "desktop_observe");
    assert_eq!(decoded[0].intent, DecodedIntent::Observe { roi: None });

    let bad_reply = CodecReply {
        text: String::new(),
        tool_calls: vec![malformed],
        finish_reason: CodecFinishReason::ToolCalls,
        ..Default::default()
    };
    let error = codec::decode(CuaDialect::Tools, &bad_reply, &view, "test-goal").unwrap_err();
    assert!(
        matches!(
            &error,
            CodecError::InvalidCall(message)
                if message.contains("desktop_act") && message.contains("not valid JSON")
        ),
        "{error:?}"
    );

    for bad in [
        json!({"steps": [{"op": "wait_ms", "ms": 1}], "extra": true}),
        json!(["not", "an", "object"]),
    ] {
        let result = codec::decode_call(CuaDialect::Tools, "c", "desktop_act", &bad, &view, "test-goal");
        assert!(
            matches!(result, Err(CodecError::InvalidCall(_))),
            "{bad} -> {result:?}"
        );
    }
    let extra_observe = codec::decode_call(
        CuaDialect::Tools,
        "c",
        "desktop_observe",
        &json!({"roi": {"x": 1, "y": 2, "width": 3, "height": 4, "extra": 1}}),
        &view,
        "test-goal",
    );
    assert!(
        matches!(extra_observe, Err(CodecError::InvalidCall(_))),
        "{extra_observe:?}"
    );

    let act_reply = CodecReply {
        text: String::new(),
        tool_calls: vec![CodecToolCall {
            id: "c5".into(),
            name: "desktop_act".into(),
            arguments: "   ".into(),
        }],
        finish_reason: CodecFinishReason::ToolCalls,
        ..Default::default()
    };
    assert!(matches!(
        codec::decode(CuaDialect::Tools, &act_reply, &view, "test-goal"),
        Err(CodecError::InvalidCall(_))
    ));
}

#[test]
fn native_confirmation_requirements_never_decode_to_executable_actions() {
    let view = small_meta();
    let decision = json!({
        "decision": "require_confirmation",
        "explanation": "Confirm request"
    });

    let gemini = codec::decode_call(
        CuaDialect::GeminiComputer,
        "g1",
        "wait_5_seconds",
        &json!({"safety_decision": decision}),
        &view,
        "goal",
    )
    .unwrap();
    match gemini {
        DecodedIntent::RequiresConfirmation { reason, checks } => {
            assert!(reason.contains("require_confirmation"), "{reason}");
            assert!(reason.contains("Confirm request"), "{reason}");
            assert_eq!(checks, vec![decision.clone()]);
        }
        other => panic!("expected confirmation, got {other:?}"),
    }

    let navigate = codec::decode_call(
        CuaDialect::GeminiComputer,
        "g2",
        "navigate",
        &json!({
            "url": "https://example.com",
            "safety_decision": {"decision": "require_confirmation"}
        }),
        &view,
        "goal",
    )
    .unwrap();
    match navigate {
        DecodedIntent::RequiresConfirmation { reason, checks } => {
            assert!(reason.contains("require_confirmation"), "{reason}");
            assert_eq!(checks, vec![json!({"decision": "require_confirmation"})]);
        }
        other => panic!("navigate must not execute without confirmation, got {other:?}"),
    }

    let blocked = codec::decode_call(
        CuaDialect::GeminiComputer,
        "g3",
        "click_at",
        &json!({
            "x": 100,
            "y": 200,
            "safety_decision": {"decision": "blocked", "explanation": "Prohibited"}
        }),
        &view,
        "goal",
    )
    .unwrap();
    assert!(
        matches!(blocked, DecodedIntent::RequiresConfirmation { ref reason, .. } if reason.contains("Prohibited")),
        "{blocked:?}"
    );

    for decision in [
        json!({"decision": "regular"}),
        json!("allow"),
        json!({"decision": "allowed"}),
        Value::Null,
    ] {
        let intent = codec::decode_call(
            CuaDialect::GeminiComputer,
            "g4",
            "wait_5_seconds",
            &json!({"safety_decision": decision}),
            &view,
            "goal",
        )
        .unwrap();
        assert_eq!(
            intent,
            DecodedIntent::Desktop(vec![CoreAction::WaitMs(5000)]),
            "decision={decision}"
        );
    }

    let checks = json!([{"id": "sc_1", "code": "sensitive_domain", "message": "Confirm request"}]);
    let openai = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({
            "actions": [{"type": "click", "x": 10, "y": 20}],
            "pending_safety_checks": checks
        }),
        &view,
        "goal",
    )
    .unwrap();
    match openai {
        DecodedIntent::RequiresConfirmation { reason, checks: got } => {
            assert!(reason.contains("Confirm request"), "{reason}");
            assert_eq!(got, checks.as_array().unwrap().clone());
        }
        other => panic!("expected confirmation, got {other:?}"),
    }

    let openai_single = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({
            "action": {"type": "wait", "ms": 5},
            "pending_safety_checks": checks
        }),
        &view,
        "goal",
    )
    .unwrap();
    assert!(
        matches!(openai_single, DecodedIntent::RequiresConfirmation { .. }),
        "{openai_single:?}"
    );

    let allowed = codec::decode_call(
        CuaDialect::OpenaiComputer,
        "cc",
        "computer_call",
        &json!({
            "actions": [{"type": "click", "x": 10, "y": 20}],
            "pending_safety_checks": []
        }),
        &view,
        "goal",
    )
    .unwrap();
    assert_eq!(
        allowed,
        DecodedIntent::Desktop(vec![CoreAction::Click {
            target: Target::Point(norm(0.1, 0.2)),
            button: MouseButton::Left,
            count: 1
        }])
    );
}

#[test]
fn gemini_navigate_and_cleanup_scripts_isolate_goal_space_by_exact_name() {
    let nav = codec::gemini::ego_navigate_script("https://example.com/a", "goal-one");
    assert!(nav.contains("const goalSpaceName = \"goal-one\";"), "{nav}");
    assert!(nav.contains("space.name === goalSpaceName"), "{nav}");
    assert!(nav.contains("await taskSpace(goalSpaceName)"), "{nav}");
    assert!(nav.contains("claimTaskSpace(entry.id)"), "{nav}");
    assert!(nav.contains("takeOverTaskSpace(entry.id)"), "{nav}");
    assert!(
        nav.contains("(await task.pages())[0] ?? (await task.adopt((await task.tabs())[0].page))"),
        "{nav}"
    );
    assert!(nav.contains("await page.goto(url);"), "{nav}");
    assert!(!nav.contains("ownership === \"agent\""), "{nav}");
    assert!(!nav.contains("rust-cua-browser"), "{nav}");
    assert!(!nav.contains("goal-two"), "{nav}");
    assert_eq!(script_goal_space_name(&nav), "goal-one");

    let clean = codec::gemini::cleanup_goal_space_script("goal-one");
    assert!(clean.contains("const goalSpaceName = \"goal-one\";"), "{clean}");
    assert!(clean.contains("space.name === goalSpaceName"), "{clean}");
    assert!(clean.contains("await task.finish({ keep: [] });"), "{clean}");
    assert!(!clean.contains("ownership === \"agent\""), "{clean}");
    assert!(!clean.contains("rust-cua-browser"), "{clean}");
    assert!(!clean.contains("goal-two"), "{clean}");
    assert_eq!(script_goal_space_name(&clean), "goal-one");
}

#[test]
fn catalog_resolves_roles_and_unused_usage_type_is_constructible() {
    // Exercise a non-brain role resolution path through the real catalog.
    let plan = brain_plan(
        "version = 1\n[routing]\nbrain = 'main'\n[providers.main]\nkind = 'deepseek-chat'\nmodel = 'deepseek-chat'\n",
    );
    assert!(matches!(plan.brain, BrainPlan::Remote(_)));
    let route = Catalog::builtin()
        .resolve_provider(
            "main",
            &cua_brain::routing::ProviderConfig {
                kind: "deepseek-chat".into(),
                model: Some("deepseek-chat".into()),
                ..Default::default()
            },
            CapabilityRole::Verify,
        )
        .expect("verify role resolves");
    assert_eq!(route.role, CapabilityRole::Verify);
    assert_eq!(route.engine.as_str(), "deepseek");
    let usage = Usage {
        input_tokens: 10,
        output_tokens: 2,
        ..Usage::default()
    };
    assert_eq!(usage.uncached_input_tokens(), 10);
}

// ---------------------------------------------------------------------------
// 7. Embedded zenpi backend construction: egress guard, loopback binding and
//    KeyRefStore credential resolution.
// ---------------------------------------------------------------------------

#[cfg(feature = "zenpi")]
#[test]
fn zenpi_backend_enforces_local_only_and_binds_loopback_routes() {
    use cua_brain::zenpi_bridge::build_zenpi_backend;

    // A cloud route is refused before any transport is constructed.
    let cloud_route = brain_route(
        "version = 1
[routing]
brain = 'main'
[providers.main]
kind = 'openai-compat'
model = 'gpt-4o'
api_key_env = 'TEST_OPENAI_KEY'
",
    );
    assert_eq!(cloud_route.endpoint.as_str(), "https://api.openai.com/v1");
    let cloud_store = MemoryStore::default().with("TEST_OPENAI_KEY", "sk-test-openai-value");
    let error = expect_brain_error(build_zenpi_backend(
        &cloud_route,
        &cloud_store,
        LocalModePolicy::LocalOnly,
    ));
    match error {
        BrainError::CloudEgressBlocked { host, .. } => assert_eq!(host, "api.openai.com"),
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(cloud_store.resolved_refs(), Vec::<String>::new());

    // The same cloud route builds once cloud egress is explicitly allowed.
    let cloud_backend = build_zenpi_backend(&cloud_route, &cloud_store, LocalModePolicy::AllowCloud)
        .expect("cloud route builds under AllowCloud");
    assert_eq!(cloud_backend.name(), "openai-compatible");
    assert_eq!(cloud_backend.model(), Some("gpt-4o"));
    assert_eq!(cloud_store.resolved_refs(), vec!["TEST_OPENAI_KEY".to_owned()]);

    // Local Ollama loopback route builds keyless under LocalOnly.
    let ollama_route = brain_route(
        "version = 1
[routing]
brain = 'main'
[providers.main]
kind = 'ollama'
endpoint = 'http://127.0.0.1:11434'
model = 'llama3'
",
    );
    assert_eq!(ollama_route.endpoint.as_str(), "http://127.0.0.1:11434");
    let empty_store = MemoryStore::default();
    let ollama_backend = build_zenpi_backend(&ollama_route, &empty_store, LocalModePolicy::LocalOnly)
        .expect("keyless loopback Ollama route builds under LocalOnly");
    assert_eq!(ollama_backend.name(), "openai-compatible");
    assert_eq!(ollama_backend.model(), Some("llama3"));
    assert!(empty_store.resolved_refs().is_empty());

    // OpenAI, Anthropic and Gemini routes resolve their credentials through KeyRefStore.
    let keyed_store = MemoryStore::default()
        .with("TEST_OPENAI_KEY", "sk-test-openai-value")
        .with("TEST_ANTHROPIC_KEY", "sk-ant-test-value")
        .with("TEST_GEMINI_KEY", "sk-gem-test-value");
    let routes = [
        (
            "version = 1
[routing]
brain = 'main'
[providers.main]
kind = 'openai-compat'
model = 'gpt-4o'
api_key_env = 'TEST_OPENAI_KEY'
",
            "TEST_OPENAI_KEY",
            "openai-compatible",
            "gpt-4o",
        ),
        (
            "version = 1
[routing]
brain = 'main'
[providers.main]
kind = 'anthropic'
model = 'claude-test'
api_key_env = 'TEST_ANTHROPIC_KEY'
",
            "TEST_ANTHROPIC_KEY",
            "anthropic-messages",
            "claude-test",
        ),
        (
            "version = 1
[routing]
brain = 'main'
[providers.main]
kind = 'gemini-http'
model = 'gemini-test'
api_key_env = 'TEST_GEMINI_KEY'
",
            "TEST_GEMINI_KEY",
            "google-generative-ai",
            "gemini-test",
        ),
    ];
    for (toml_source, expected_key_ref, expected_backend_name, expected_model) in routes {
        let route = brain_route(toml_source);
        let backend = build_zenpi_backend(&route, &keyed_store, LocalModePolicy::AllowCloud)
            .unwrap_or_else(|error| panic!("{expected_key_ref} route builds: {error}"));
        assert_eq!(backend.name(), expected_backend_name);
        assert_eq!(backend.model(), Some(expected_model));
        assert!(keyed_store.resolved_refs().iter().any(|name| name == expected_key_ref));

        // A missing credential is reported by its KeyRef name, never invented.
        let error = expect_brain_error(build_zenpi_backend(
            &route,
            &MemoryStore::default(),
            LocalModePolicy::AllowCloud,
        ));
        match error {
            BrainError::MissingCredential { key_ref } => assert_eq!(key_ref, expected_key_ref),
            other => panic!("unexpected error for {expected_key_ref}: {other:?}"),
        }
    }
}
