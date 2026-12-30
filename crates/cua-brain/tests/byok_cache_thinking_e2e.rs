//! End-to-end falsifiable tests for `cua-brain` BYOK Engine & Stream wiring:
//! 1. `ProviderCacheConfig` 6 fields propagated to live loopback HTTP bodies (zero extra keys when unset).
//! 2. `VisionFrameSlot` hysteresis window preserving byte-stable prefixes until high-water trim,
//!    strictly isolated from `SemanticCompaction`.
//! 3. `AdaptiveThinkingController` non-zero floor, `SuspectedNoop` escalation + stickiness on live HTTP
//!    request bodies, and 100% immutability under user `thinking=Some(false)` or `Fixed`.
//! 4. Four-stage `TurnTimingSummary` extraction via `cua_brain::zenpi_bridge`.

#![cfg(feature = "zenpi")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;

use cua_brain::catalog::{
    Capabilities, CapabilityRole, CredentialRef, DisclosureTier, Endpoint, EnginePresetId,
    ResolvedRoute, WireProtocol,
};
use cua_brain::key_ref::EnvAndFileKeyStore;
use cua_brain::local_guard::LocalModePolicy;
use cua_brain::routing::{CuaDialect, ProviderCacheConfig};
use cua_brain::thinking::{
    AdaptiveThinkingConfig, AdaptiveThinkingController, ThinkingPolicyMode, ThinkingStepFeedback,
    is_disabled_effort, resolve_adaptive_nonzero_wire_effort, route_supports_reasoning,
};
use cua_brain::zenpi_bridge::{
    BackendRequestOverrides, MeteredVisionBackend, PendingVisionFrame, TurnTimingSummary,
    VisionFrameSlot, VisionHistoryHysteresisPolicy, build_zenpi_openai_backend_with_overrides,
    build_zenpi_openai_backend_with_thinking, extract_request_record,
    latest_request_record_from_turns, summarize_request_timing,
};
use serde_json::{Map, Value, json};
use zenpi::backend::{Backend, CompletionRequest, RequestControl, RequestPurpose, RequestScope};
use zenpi::core::{Turn, TurnRole};
use zenpi::trajectory::{RequestRecord, RequestTiming};

fn read_http_body(stream: &mut TcpStream) -> Value {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    reader.read_line(&mut req_line).unwrap();
    let mut len = 0_usize;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).unwrap();
        if h == "\r\n" || h == "\n" || h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut buf = vec![0_u8; len];
    reader.read_exact(&mut buf).unwrap();
    serde_json::from_slice(&buf).unwrap_or(Value::Null)
}

fn reply_chat_sse(stream: &mut TcpStream, id: &str, text: &str) {
    let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    let chunk = json!({
        "id": id,
        "model": "test-model",
        "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]
    });
    stream.write_all(headers.as_bytes()).unwrap();
    stream
        .write_all(format!("data: {chunk}\n\ndata: [DONE]\n\n").as_bytes())
        .unwrap();
    stream.flush().unwrap();
}

fn test_route(endpoint: String, protocol: WireProtocol, model: &str) -> ResolvedRoute {
    ResolvedRoute {
        provider_name: "local-test".into(),
        engine: EnginePresetId::OpenAiCompat,
        protocol,
        dialect: CuaDialect::Tools,
        model: Some(model.into()),
        endpoint: Endpoint(endpoint),
        disclosure: DisclosureTier::Local,
        capabilities: Capabilities {
            vision_input: true,
            structured_tools: true,
            ..Capabilities::default()
        },
        credential: CredentialRef::Keyless,
        tariff: None,
        role: CapabilityRole::Brain,
        timeout_secs: 30,
        vision_max_edge: Some(1280),
        vision_detail: Some("auto".into()),
        thinking: None,
        reasoning_effort: None,
        cache: ProviderCacheConfig::default(),
        egress: LocalModePolicy::AllowCloud,
    }
}

fn send_request(
    backend: &dyn Backend,
    turns: &[Turn],
    purpose: RequestPurpose,
) -> zenpi::backend::Completion {
    let req = CompletionRequest::new("t1", turns, None, &[]).with_instructions(Some("sys prompt"));
    let binding = backend.request_binding(None).unwrap();
    let scope = RequestScope {
        owner_id: "test-owner".into(),
        session_id: "sess-1".into(),
        operation_id: "t1".into(),
        purpose,
        route_digest: binding.route_digest,
        identity_scope: binding.identity_scope,
        policy_digest: None,
        lease_id: None,
    };
    let cancelled = || false;
    let mut before_send = |_, _: &RequestScope| Ok(());
    let mut control = RequestControl {
        cancelled: &cancelled,
        deadline: None,
        scope,
        before_send: &mut before_send,
    };
    backend
        .complete_with_request_control(req, &mut control, &mut |_| Ok(()))
        .unwrap()
}

fn sample_png_frame(obs_id: u64, byte_tag: u8) -> PendingVisionFrame {
    PendingVisionFrame {
        observation_id: obs_id,
        mime_type: "image/png".into(),
        bytes: vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, byte_tag],
        caption: format!("frame {obs_id}"),
        roi_label: None,
        width: 1280,
        height: 720,
        monitor_id: Some("m0".into()),
        source: "desktop_observe".into(),
        roi: None,
        source_bounds: None,
        tool_call_id: None,
    }
}

#[test]
fn provider_cache_config_six_fields_end_to_end_via_bridge_loopback() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    let server = thread::spawn(move || {
        for idx in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_http_body(&mut stream);
            cap_srv.lock().unwrap().push(body);
            reply_chat_sse(&mut stream, &format!("c-{idx}"), "ok");
        }
    });

    let store = EnvAndFileKeyStore::new(std::env::temp_dir().join("byok-test-unused-keys.json"));
    let turns = vec![Turn::new("u1", TurnRole::User, "ping")];

    // Configured 6-field route
    let mut route_cfg = test_route(
        format!("http://{addr}/v1"),
        WireProtocol::OpenAiChat,
        "qwen-local",
    );
    route_cfg.cache = ProviderCacheConfig {
        prompt_cache_key: Some("kiki-byok-key".into()),
        anthropic_breakpoint: Some(false),
        gemini_prefix: Some(true),
        cache_prompt: Some(true),
        id_slot: Some(2),
        keep_alive: Some("20m".into()),
    };
    let backend_cfg = build_zenpi_openai_backend_with_overrides(
        &route_cfg,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
    )
    .unwrap();
    assert_eq!(
        backend_cfg.prompt_cache_options().anthropic_breakpoint,
        Some(false)
    );
    assert_eq!(backend_cfg.prompt_cache_options().gemini_prefix, Some(true));
    send_request(&backend_cfg, &turns, RequestPurpose::Turn);

    // Unconfigured default route -> zero extra fields
    let route_plain = test_route(
        format!("http://{addr}/v1"),
        WireProtocol::OpenAiChat,
        "gpt-4o-mini",
    );
    let backend_plain = build_zenpi_openai_backend_with_overrides(
        &route_plain,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
    )
    .unwrap();
    send_request(&backend_plain, &turns, RequestPurpose::Turn);

    server.join().unwrap();

    let bodies = captured.lock().unwrap();
    assert_eq!(bodies[0]["prompt_cache_key"], "kiki-byok-key");
    assert_eq!(bodies[0]["cache_prompt"], true);
    assert_eq!(bodies[0]["id_slot"], 2);
    assert_eq!(bodies[0]["keep_alive"], "20m");

    for key in [
        "prompt_cache_key",
        "cache_prompt",
        "id_slot",
        "keep_alive",
        "anthropic_breakpoint",
        "gemini_prefix",
    ] {
        assert!(
            bodies[1].get(key).is_none(),
            "unconfigured route leaked extra key `{key}`"
        );
    }
}

fn message_image_obs_id(message: &Value) -> Option<u64> {
    let parts = message.get("content")?.as_array()?;
    let has_image = parts.iter().any(|part| {
        part.get("type").and_then(Value::as_str) == Some("image_url")
    });
    if !has_image {
        return None;
    }
    let text = parts.iter().find_map(|part| {
        (part.get("type").and_then(Value::as_str) == Some("text"))
            .then(|| part.get("text").and_then(Value::as_str))
            .flatten()
    })?;
    let rest = text.split("obs=").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn message_image_count(message: &Value) -> usize {
    message
        .get("content")
        .and_then(Value::as_array)
        .map_or(0, |parts| {
            parts
                .iter()
                .filter(|part| {
                    part.get("type").and_then(Value::as_str) == Some("image_url")
                })
                .count()
        })
}

fn body_image_count(body: &Value) -> usize {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(message_image_count)
        .sum()
}

fn common_message_prefix<'a>(a: &'a [Value], b: &'a [Value]) -> &'a [Value] {
    let mut len = 0;
    while len < a.len() && len < b.len() && a[len] == b[len] {
        len += 1;
    }
    &a[..len]
}

fn prefix_image_obs_ids(prefix: &[Value]) -> Vec<u64> {
    prefix.iter().filter_map(message_image_obs_id).collect()
}

#[test]
fn vision_history_hysteresis_keeps_in_place_common_prefix_across_growing_turns() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    // 5 growing turns = 5 HTTP requests.
    let server = thread::spawn(move || {
        for idx in 0..5 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_http_body(&mut stream);
            cap_srv.lock().unwrap().push(body);
            reply_chat_sse(&mut stream, &format!("g-{idx}"), "ack");
        }
    });

    let store = EnvAndFileKeyStore::new(std::env::temp_dir().join("byok-test-unused-keys.json"));
    let route = test_route(
        format!("http://{addr}/v1"),
        WireProtocol::OpenAiChat,
        "gpt-4o",
    );
    let inner = build_zenpi_openai_backend_with_overrides(
        &route,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
    )
    .unwrap();

    let slot = VisionFrameSlot::new();
    // High water = 2 historical frames, trim down to low water = 1.
    slot.set_history_hysteresis(VisionHistoryHysteresisPolicy::new(2, 1));
    let mut tail = Map::new();
    tail.insert("strategy".into(), json!("desktop"));
    slot.set_tail_state(tail);

    let metered = MeteredVisionBackend::new(
        Box::new(inner),
        route,
        None,
        Some(slot.clone()),
        None,
        Arc::new(AtomicBool::new(false)),
    );

    let mut turns = vec![Turn::new("u0", TurnRole::User, "do multi-step task")];
    for step in 1..=5_u64 {
        if step > 1 {
            let prev = step - 1;
            turns.push(Turn::new(
                format!("a{prev}"),
                TurnRole::Assistant,
                format!("step {prev} completed"),
            ));
            let mut tool = Turn::new(format!("t{prev}"), TurnRole::Tool, "{\"ok\":true}");
            tool.metadata = Some(json!({
                "tool_call_id": format!("call_{prev}"),
                "outcome": "succeeded"
            }));
            turns.push(tool);
        }
        slot.set(sample_png_frame(step, step as u8));
        send_request(&metered, &turns, RequestPurpose::Turn);
        if step == 3 {
            // Turn 2 committed obs=3 -> 3 > H=2 -> one batch trim drops to L=1 ([3]).
            assert_eq!(slot.history_trim_count(), 1);
            assert_eq!(slot.retained_history_frame_ids(), vec![3]);
        }
    }
    assert_eq!(slot.history_trim_count(), 2);
    assert_eq!(slot.retained_history_frame_ids(), vec![5]);

    server.join().unwrap();

    let bodies = captured.lock().unwrap();
    assert_eq!(bodies.len(), 5);
    let messages: Vec<&[Value]> = bodies
        .iter()
        .map(|body| body["messages"].as_array().unwrap().as_slice())
        .collect();

    // Each turn sends current + retained history: 1, 2, 3, 2, 3 images.
    let image_counts: Vec<usize> = bodies.iter().map(body_image_count).collect();
    assert_eq!(image_counts, vec![1, 2, 3, 2, 3]);

    // Turn 0 vs Turn 1: common prefix holds history obs=1 byte-identical.
    let prefix_01 = common_message_prefix(messages[0], messages[1]);
    assert_eq!(prefix_image_obs_ids(prefix_01), vec![1]);
    for (left, right) in prefix_01.iter().zip(messages[1].iter()) {
        assert_eq!(
            serde_json::to_string(left).unwrap(),
            serde_json::to_string(right).unwrap(),
            "Turn 0 -> Turn 1 common prefix message must be byte-identical"
        );
    }
    // Turn 1 vs Turn 2: common prefix holds history obs=1 and obs=2 byte-identical.
    let prefix_12 = common_message_prefix(messages[1], messages[2]);
    assert_eq!(prefix_image_obs_ids(prefix_12), vec![1, 2]);
    for (left, right) in prefix_12.iter().zip(messages[2].iter()) {
        assert_eq!(
            serde_json::to_string(left).unwrap(),
            serde_json::to_string(right).unwrap(),
            "common prefix message must be byte-identical"
        );
    }

    // After the trim, Turn 3 vs Turn 4 (retained [3, 4] <= H=2): common prefix
    // again holds byte-identical historical obs=3 and obs=4.
    let prefix_34 = common_message_prefix(messages[3], messages[4]);
    assert_eq!(prefix_image_obs_ids(prefix_34), vec![3, 4]);
    for (left, right) in prefix_34.iter().zip(messages[4].iter()) {
        assert_eq!(
            serde_json::to_string(left).unwrap(),
            serde_json::to_string(right).unwrap(),
            "post-trim common prefix message must be byte-identical"
        );
    }
}

#[test]
fn vision_history_hysteresis_disabled_single_image_and_semantic_compaction_isolation() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    // Disabled: 2 requests. Enabled: Turn 0 + SemanticCompaction + Turn 1 = 3 requests.
    let server = thread::spawn(move || {
        for idx in 0..5 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_http_body(&mut stream);
            cap_srv.lock().unwrap().push(body);
            reply_chat_sse(&mut stream, &format!("h-{idx}"), "ack");
        }
    });

    let store = EnvAndFileKeyStore::new(std::env::temp_dir().join("byok-test-unused-keys.json"));
    let route = test_route(
        format!("http://{addr}/v1"),
        WireProtocol::OpenAiChat,
        "gpt-4o",
    );

    // 1. Hysteresis disabled: zero retained frames, only the current image per POST.
    let inner_off = build_zenpi_openai_backend_with_overrides(
        &route,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
    )
    .unwrap();
    let slot_off = VisionFrameSlot::new();
    slot_off.set_history_hysteresis(VisionHistoryHysteresisPolicy::default());
    let mut tail_off = Map::new();
    tail_off.insert("strategy".into(), json!("desktop"));
    slot_off.set_tail_state(tail_off);
    let metered_off = MeteredVisionBackend::new(
        Box::new(inner_off),
        route.clone(),
        None,
        Some(slot_off.clone()),
        None,
        Arc::new(AtomicBool::new(false)),
    );
    slot_off.set(sample_png_frame(1, 1));
    send_request(
        &metered_off,
        &[Turn::new("u0", TurnRole::User, "first")],
        RequestPurpose::Turn,
    );
    slot_off.set(sample_png_frame(2, 2));
    send_request(
        &metered_off,
        &[
            Turn::new("u0", TurnRole::User, "first"),
            Turn::new("a1", TurnRole::Assistant, "done"),
            Turn::new("t1", TurnRole::Tool, "{\"ok\":true}"),
        ],
        RequestPurpose::Turn,
    );
    assert!(slot_off.retained_history_frame_ids().is_empty());
    assert_eq!(slot_off.history_trim_count(), 0);

    // 2. Hysteresis enabled: SemanticCompaction carries 0 images and consumes
    // neither the pending live frame nor the retained history frame.
    let inner_on = build_zenpi_openai_backend_with_overrides(
        &route,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
    )
    .unwrap();
    let slot_on = VisionFrameSlot::new();
    slot_on.set_history_hysteresis(VisionHistoryHysteresisPolicy::new(2, 1));
    let mut tail_on = Map::new();
    tail_on.insert("strategy".into(), json!("desktop"));
    slot_on.set_tail_state(tail_on);
    let metered_on = MeteredVisionBackend::new(
        Box::new(inner_on),
        route,
        None,
        Some(slot_on.clone()),
        None,
        Arc::new(AtomicBool::new(false)),
    );
    slot_on.set(sample_png_frame(10, 10));
    send_request(
        &metered_on,
        &[Turn::new("u0", TurnRole::User, "first")],
        RequestPurpose::Turn,
    );
    assert_eq!(slot_on.retained_history_frame_ids(), vec![10]);

    slot_on.set(sample_png_frame(11, 11));
    send_request(
        &metered_on,
        &[Turn::new("summary-1", TurnRole::User, "Compressed summary")],
        RequestPurpose::SemanticCompaction,
    );
    assert_eq!(slot_on.retained_history_frame_ids(), vec![10]);

    // Pending obs=11 survived compaction and travels as current on Turn 1.
    send_request(
        &metered_on,
        &[
            Turn::new("u0", TurnRole::User, "first"),
            Turn::new("a1", TurnRole::Assistant, "done"),
            Turn::new("t1", TurnRole::Tool, "{\"ok\":true}"),
        ],
        RequestPurpose::Turn,
    );
    assert_eq!(slot_on.retained_history_frame_ids(), vec![10, 11]);
    assert_eq!(slot_on.history_trim_count(), 0);

    server.join().unwrap();

    let bodies = captured.lock().unwrap();
    assert_eq!(bodies.len(), 5);
    // Disabled bodies: exactly 1 current image each.
    assert_eq!(body_image_count(&bodies[0]), 1);
    assert_eq!(body_image_count(&bodies[1]), 1);
    let disabled_json = serde_json::to_string(&bodies[1]).unwrap();
    assert!(
        !disabled_json.contains("[观察帧"),
        "disabled hysteresis must not retain in-place historical frame turns on the wire"
    );

    // Enabled bodies: Turn 0 (1 image), SemanticCompaction (0 images), Turn 1 (2 images: 10 + 11).
    assert_eq!(body_image_count(&bodies[2]), 1);
    assert_eq!(
        body_image_count(&bodies[3]),
        0,
        "SemanticCompaction must carry zero image attachments"
    );
    let compaction_json = serde_json::to_string(&bodies[3]).unwrap();
    assert!(
        !compaction_json.contains("image_url")
            && !compaction_json.contains("[观察帧")
            && !compaction_json.contains("obs-frame-")
            && !compaction_json.contains("obs-history"),
        "SemanticCompaction request must never carry live or historical vision frames"
    );
    assert_eq!(body_image_count(&bodies[4]), 2);
}

#[test]
fn adaptive_thinking_controller_nonzero_floor_escalation_stickiness_and_user_lock_loopback() {
    // 1. Non-zero floor proof: even misconfigured "none"/"off" cruise/baseline NEVER yields none/off
    for (proto, model) in [
        (WireProtocol::OpenAiChat, "gpt-5.2"),
        (WireProtocol::OpenAiResponses, "gpt-5.2"),
        (WireProtocol::AnthropicMessages, "claude-sonnet-4-5"),
        (WireProtocol::GeminiHttp, "gemini-3-pro-preview"),
    ] {
        let route = test_route("http://127.0.0.1:9/v1".into(), proto, model);
        let eff_none = resolve_adaptive_nonzero_wire_effort(&route, "none");
        let eff_off = resolve_adaptive_nonzero_wire_effort(&route, "off");
        assert!(
            !is_disabled_effort(&eff_none) && !is_disabled_effort(&eff_off),
            "adaptive resolver must never return none/off for {proto:?}/{model}, got {eff_none}/{eff_off}"
        );

        let ctrl = AdaptiveThinkingController::new(
            &route,
            AdaptiveThinkingConfig {
                mode: ThinkingPolicyMode::Adaptive,
                baseline_effort: "none".into(),
                cruise_effort: "off".into(),
                sticky_steps: 2,
                calm_steps: 1,
            },
        );
        let d0 = ctrl.current_decision();
        assert!(!is_disabled_effort(d0.wire_effort.as_deref().unwrap()));
        let d1 = ctrl.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
        assert!(!is_disabled_effort(d1.wire_effort.as_deref().unwrap()));
    }

    // 2. Live HTTP loopback proof of Adaptive escalation + sticky window + user locks
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    // 7 adaptive requests + 2 user-locked requests = 9 requests
    let server = thread::spawn(move || {
        for idx in 0..9 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_http_body(&mut stream);
            cap_srv.lock().unwrap().push(body);
            reply_chat_sse(&mut stream, &format!("th-{idx}"), "ok");
        }
    });

    let store = EnvAndFileKeyStore::new(std::env::temp_dir().join("byok-test-unused-keys.json"));
    let turns = vec![Turn::new("u1", TurnRole::User, "step")];

    let route_adaptive = test_route(
        format!("http://{addr}/v1"),
        WireProtocol::OpenAiChat,
        "gpt-5.2",
    );
    let controller = AdaptiveThinkingController::new(
        &route_adaptive,
        AdaptiveThinkingConfig {
            mode: ThinkingPolicyMode::Adaptive,
            baseline_effort: "medium".into(),
            cruise_effort: "low".into(),
            sticky_steps: 2,
            calm_steps: 2,
        },
    );
    let backend = build_zenpi_openai_backend_with_thinking(
        &route_adaptive,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
        Some(controller.clone()),
    )
    .unwrap();

    // Req 0: initial planning -> baseline "medium"
    send_request(&backend, &turns, RequestPurpose::Turn);

    // 2x VerifiedProgress -> cruise "low"
    controller.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
    controller.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
    // Req 1: cruise "low"
    send_request(&backend, &turns, RequestPurpose::Turn);

    // SuspectedNoop -> immediate escalation back to "medium" with sticky_remaining = 2
    let d_noop = controller.record_step_outcome(ThinkingStepFeedback::SuspectedNoop);
    assert!(d_noop.escalated);
    assert_eq!(d_noop.sticky_remaining, 2);
    // Req 2: escalated "medium"
    send_request(&backend, &turns, RequestPurpose::Turn);

    // Sticky step 1: VerifiedProgress -> sticky_remaining = 1, still "medium" (no jitter)
    let d_s1 = controller.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
    assert_eq!(d_s1.sticky_remaining, 1);
    // Req 3: sticky "medium"
    send_request(&backend, &turns, RequestPurpose::Turn);

    // Sticky step 2: VerifiedProgress -> sticky_remaining = 0, still "medium" (full sticky window held)
    let d_s2 = controller.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
    assert_eq!(d_s2.sticky_remaining, 0);
    // Req 4: still "medium"
    send_request(&backend, &turns, RequestPurpose::Turn);

    // Calm step 1: VerifiedProgress -> calm_streak = 1 (< 2), still "medium"
    controller.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
    // Req 5: still "medium"
    send_request(&backend, &turns, RequestPurpose::Turn);

    // Calm step 2: VerifiedProgress -> calm_streak = 2 -> back to non-zero "low"
    controller.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
    // Req 6: back to "low"
    send_request(&backend, &turns, RequestPurpose::Turn);

    // 3a. User explicit thinking = Some(false) -> 100% immutable even if Adaptive requested
    let mut route_disabled = test_route(
        format!("http://{addr}/v1"),
        WireProtocol::OpenAiChat,
        "gpt-5.2",
    );
    route_disabled.thinking = Some(false);
    route_disabled.reasoning_effort = Some("high".into());
    let ctrl_disabled =
        AdaptiveThinkingController::new(&route_disabled, AdaptiveThinkingConfig::adaptive_default());
    assert!(ctrl_disabled.is_locked_by_user());
    ctrl_disabled.record_step_outcome(ThinkingStepFeedback::SuspectedNoop);
    let backend_disabled = build_zenpi_openai_backend_with_thinking(
        &route_disabled,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
        Some(ctrl_disabled),
    )
    .unwrap();
    // Req 7: strictly "none"
    send_request(&backend_disabled, &turns, RequestPurpose::Turn);

    // 3b. User explicit Fixed("high") -> 100% immutable across VerifiedProgress streaks
    let mut route_fixed = test_route(
        format!("http://{addr}/v1"),
        WireProtocol::OpenAiChat,
        "gpt-5.2",
    );
    route_fixed.reasoning_effort = Some("high".into());
    let ctrl_fixed = AdaptiveThinkingController::new(
        &route_fixed,
        AdaptiveThinkingConfig {
            mode: ThinkingPolicyMode::Fixed,
            ..Default::default()
        },
    );
    assert!(ctrl_fixed.is_locked_by_user());
    for _ in 0..5 {
        ctrl_fixed.record_step_outcome(ThinkingStepFeedback::VerifiedProgress);
    }
    let backend_fixed = build_zenpi_openai_backend_with_thinking(
        &route_fixed,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
        Some(ctrl_fixed),
    )
    .unwrap();
    // Req 8: strictly "high"
    send_request(&backend_fixed, &turns, RequestPurpose::Turn);

    server.join().unwrap();

    let bodies = captured.lock().unwrap();
    assert_eq!(bodies.len(), 9);
    let observed_efforts: Vec<Option<&str>> = bodies
        .iter()
        .map(|b| b.get("reasoning_effort").and_then(Value::as_str))
        .collect();
    assert_eq!(
        observed_efforts,
        vec![
            Some("medium"), // 0: initial planning
            Some("low"),    // 1: cruise after 2x verified progress
            Some("medium"), // 2: escalated immediately on SuspectedNoop
            Some("medium"), // 3: sticky step 1
            Some("medium"), // 4: sticky step 2
            Some("medium"), // 5: calm step 1
            Some("low"),    // 6: cruise after calm_steps=2
            Some("none"),   // 7: user thinking=false locked
            Some("high"),   // 8: user Fixed("high") locked
        ]
    );
}

#[test]
fn adaptive_thinking_capability_negotiation_omits_wire_effort_for_non_reasoning_model() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_srv = Arc::clone(&captured);

    // gpt-4.1 (no reasoning), gpt-5.2 (adaptive), gpt-5.2 explicit route effort "max".
    let server = thread::spawn(move || {
        for idx in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_http_body(&mut stream);
            cap_srv.lock().unwrap().push(body);
            reply_chat_sse(&mut stream, &format!("cap-{idx}"), "ok");
        }
    });

    let store = EnvAndFileKeyStore::new(std::env::temp_dir().join("byok-test-unused-keys.json"));
    let turns = vec![Turn::new("u1", TurnRole::User, "step")];

    // 1. gpt-4.1 with AdaptiveThinkingConfig::adaptive_for_route -> ZERO reasoning_effort on wire.
    let route_41 = test_route(
        format!("http://{addr}/v1"),
        WireProtocol::OpenAiChat,
        "gpt-4.1",
    );
    assert!(
        !route_supports_reasoning(&route_41),
        "catalogued gpt-4.1 must be recognized as non-reasoning"
    );
    let controller_41 = AdaptiveThinkingController::new(
        &route_41,
        AdaptiveThinkingConfig::adaptive_for_route(&route_41),
    );
    assert_eq!(controller_41.last_wire_effort(), None);
    assert_eq!(controller_41.current_wire_effort(), None);
    let backend_41 = build_zenpi_openai_backend_with_thinking(
        &route_41,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
        Some(controller_41.clone()),
    )
    .unwrap();
    send_request(&backend_41, &turns, RequestPurpose::Turn);
    assert_eq!(controller_41.last_wire_effort(), None);
    assert_eq!(controller_41.current_wire_effort(), None);

    // 2. gpt-5.2 with AdaptiveThinkingConfig::adaptive_for_route -> non-zero "medium".
    let route_52 = test_route(
        format!("http://{addr}/v1"),
        WireProtocol::OpenAiChat,
        "gpt-5.2",
    );
    assert!(route_supports_reasoning(&route_52));
    let controller_52 = AdaptiveThinkingController::new(
        &route_52,
        AdaptiveThinkingConfig::adaptive_for_route(&route_52),
    );
    let backend_52 = build_zenpi_openai_backend_with_thinking(
        &route_52,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
        Some(controller_52.clone()),
    )
    .unwrap();
    send_request(&backend_52, &turns, RequestPurpose::Turn);
    assert_eq!(controller_52.last_wire_effort().as_deref(), Some("medium"));
    assert_eq!(controller_52.current_wire_effort().as_deref(), Some("medium"));

    // 3. Explicit route/CLI effort "max" overrides a differing config baseline ("high").
    let mut route_max = test_route(
        format!("http://{addr}/v1"),
        WireProtocol::OpenAiChat,
        "gpt-5.2",
    );
    route_max.thinking = Some(true);
    route_max.reasoning_effort = Some("max".into());
    let controller_max = AdaptiveThinkingController::new(
        &route_max,
        AdaptiveThinkingConfig {
            mode: ThinkingPolicyMode::Adaptive,
            baseline_effort: "high".into(),
            cruise_effort: "low".into(),
            sticky_steps: 0,
            calm_steps: 1,
        },
    );
    let backend_max = build_zenpi_openai_backend_with_thinking(
        &route_max,
        &store,
        LocalModePolicy::AllowCloud,
        BackendRequestOverrides::default(),
        Some(controller_max.clone()),
    )
    .unwrap();
    send_request(&backend_max, &turns, RequestPurpose::Turn);
    assert_eq!(controller_max.last_wire_effort().as_deref(), Some("max"));

    server.join().unwrap();

    let bodies = captured.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(
        bodies[0].get("reasoning_effort").is_none(),
        "non-reasoning gpt-4.1 must not receive reasoning_effort: {}",
        bodies[0]
    );
    assert_eq!(bodies[1]["reasoning_effort"], "medium");
    assert_eq!(bodies[2]["reasoning_effort"], "max");
}

#[test]
fn turn_timing_summary_exposed_via_cua_brain_bridge() {
    let timing = RequestTiming {
        started_ms: 1_000,
        first_token_ms: Some(1_020),
        first_reasoning_ms: Some(1_020),
        first_visible_text_ms: Some(1_175),
        first_complete_tool_call_ms: Some(1_210),
        completed_ms: 1_450,
    };
    let fingerprint = zenpi::trajectory::RequestFingerprint::new("sys", &[], &[]);
    let meta = json!({
        "request": fingerprint.metadata(None, timing),
    });
    let record: RequestRecord = extract_request_record(&meta).expect("extract_request_record");
    assert_eq!(record.ttft_ms(), Some(20));
    assert_eq!(record.reasoning_ttft_ms(), Some(20));
    assert_eq!(record.visible_ttft_ms(), Some(175));
    assert_eq!(record.first_complete_tool_call_ms(), Some(210));
    assert_eq!(record.thinking_to_visible_ms(), Some(155));

    let summary: TurnTimingSummary = summarize_request_timing(&record);
    assert_eq!(
        summary,
        TurnTimingSummary {
            duration_ms: 450,
            ttft_ms: Some(20),
            reasoning_ttft_ms: Some(20),
            visible_ttft_ms: Some(175),
            first_complete_tool_call_ms: Some(210),
            thinking_to_visible_ms: Some(155),
        }
    );

    let mut assistant = Turn::new("a1", TurnRole::Assistant, "done");
    assistant.metadata = Some(meta);
    let turns = vec![Turn::new("u1", TurnRole::User, "hi"), assistant];
    let latest = latest_request_record_from_turns(&turns).expect("latest record");
    assert_eq!(latest, record);
}
