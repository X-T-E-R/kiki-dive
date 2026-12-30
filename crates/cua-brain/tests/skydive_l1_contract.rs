#![cfg(feature = "skydive-client")]

//! L1 contract tests for the CPR Skydive strict-alignment client.
//!
//! Uses a local mock CPR HTTP server (axum on 127.0.0.1:0) and a mock
//! [`SkydiveRtcTransport`] to verify endpoint paths, headers, payload limits,
//! zero-retry semantics, error mapping, command dispatch for all 33 kinds,
//! emergency stop behavior, overlay canvas caps, task state persistence, and
//! DPAPI-encrypted RTC reservations.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use cua_brain::contracts::{E1ActionReceipt, E1ActionStatus};
use cua_brain::skydive::cpr_http::{
    CprClientConfig, CprError, CprHttpClient, DEFAULT_CLIENT_VERSION, DEFAULT_SKYDIVE_USER_AGENT,
    FeedbackCause, FeedbackRequest, MAX_OFFER_BYTES, MAX_SESSION_BYTES, MAX_SIGNALING_RESPONSE_BYTES,
    SkydiveMediaMode, validate_offer_payload,
};
use cua_brain::skydive::dispatcher::{
    ActionGuardSink, AutoElapsedConfirmation, DispatcherConfig, E1ControlSink,
    FailClosedConfirmation, OverlayRenderSink, SkydiveDispatcher,
    SleepModel,
};
use cua_brain::skydive::ink::Ink;
use cua_brain::skydive::protocol::{
    CommandKind, CommandStatus, CloseReason, HistorySession, MAX_CONTEXT_BYTES, MAX_EVENT_BYTES,
    MAX_SNAPSHOT_BYTES, ProtocolError, ReadyCommand, SkydiveAppBootstrap, TaskState,
    TaskStateCheckpoint, TaskStateMutation, TaskStateSnapshot, TaskStateTask,
    build_command_results_json, parse_inbound_event,
};
use cua_brain::skydive::state_store::{StateStoreError, SkydiveStateStore};
use cua_brain::skydive::transport::{
    RtcTrackSelection, SkydiveRtcTransport, TransportError, TransportEvent, TransportFuture,
    TransportStats, VideoPixelFormat,
};
use cua_brain::skydive::{BootstrapRequest, SkydiveClient, SkydiveError};
use divekit_contract::{
    BatchCleanup, BatchReceipt, CoordMapper, CoreAction, ExecutionEpoch, HeldInputs, MouseButton,
    NormPoint, Rect, StepOutcome, StepReceipt, Target,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Mock CPR HTTP server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct RecordedRequest {
    method: String,
    path: String,
    query: Option<String>,
    headers: HashMap<String, String>,
    body_len: usize,
    body: String,
}

#[derive(Clone, Debug)]
struct MockResponse {
    status: u16,
    body: String,
    content_type: &'static str,
    extra_headers: Vec<(String, String)>,
}

impl MockResponse {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            body: body.to_string(),
            content_type: "application/json",
            extra_headers: Vec::new(),
        }
    }

    fn raw(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
            content_type: "application/json",
            extra_headers: Vec::new(),
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.extra_headers
            .push((name.to_owned(), value.to_owned()));
        self
    }
}

#[derive(Default)]
struct MockState {
    requests: Vec<RecordedRequest>,
    realtime: Option<MockResponse>,
    primary_dot: Option<MockResponse>,
    wham: Option<MockResponse>,
    feedback: Option<MockResponse>,
}

type Shared = Arc<Mutex<MockState>>;

fn lock_state(state: &Shared) -> MutexGuard<'_, MockState> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn header_map(headers: &HeaderMap) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (name, value) in headers {
        if let Ok(text) = value.to_str() {
            map.insert(name.as_str().to_ascii_lowercase(), text.to_owned());
        }
    }
    map
}

fn record_request(
    state: &mut MockState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &Bytes,
) {
    state.requests.push(RecordedRequest {
        method: method.to_string(),
        path: uri.path().to_owned(),
        query: uri.query().map(str::to_owned),
        headers: header_map(headers),
        body_len: body.len(),
        body: String::from_utf8_lossy(body).into_owned(),
    });
}

fn build_response(response: &MockResponse) -> Response {
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = Response::builder()
        .status(status)
        .header("content-type", response.content_type);
    for (name, value) in &response.extra_headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    match builder.body(axum::body::Body::from(response.body.clone())) {
        Ok(response) => response,
        Err(_) => Response::new(axum::body::Body::empty()),
    }
}

fn unconfigured(endpoint: &str) -> Response {
    build_response(&MockResponse::json(
        500,
        json!({"error": {"code": "mock_unconfigured", "message": format!("{endpoint} not configured")}}),
    ))
}

async fn realtime_handler(
    State(state): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let response = {
        let mut guard = lock_state(&state);
        record_request(&mut guard, &method, &uri, &headers, &body);
        guard.realtime.clone()
    };
    match response {
        Some(response) => build_response(&response),
        None => unconfigured("realtime"),
    }
}

async fn primary_handler(
    State(state): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let response = {
        let mut guard = lock_state(&state);
        record_request(&mut guard, &method, &uri, &headers, &body);
        guard.primary_dot.clone()
    };
    match response {
        Some(response) => build_response(&response),
        None => unconfigured("primary"),
    }
}

async fn wham_handler(
    State(state): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let response = {
        let mut guard = lock_state(&state);
        record_request(&mut guard, &method, &uri, &headers, &body);
        guard.wham.clone()
    };
    match response {
        Some(response) => build_response(&response),
        None => unconfigured("wham"),
    }
}

async fn feedback_handler(
    State(state): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let response = {
        let mut guard = lock_state(&state);
        record_request(&mut guard, &method, &uri, &headers, &body);
        guard.feedback.clone()
    };
    match response {
        Some(response) => build_response(&response),
        None => unconfigured("feedback"),
    }
}

async fn fallback_handler(
    State(state): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut guard = lock_state(&state);
    record_request(&mut guard, &method, &uri, &headers, &body);
    drop(guard);
    build_response(&MockResponse::json(
        404,
        json!({"error": {"code": "unexpected_route", "message": "unexpected route"}}),
    ))
}

async fn start_mock() -> Result<(String, Shared, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>>
{
    let state: Shared = Arc::new(Mutex::new(MockState::default()));
    let app = Router::new()
        .route("/realtime/sd", post(realtime_handler))
        .route("/backend-api/tbo/primary", get(primary_handler))
        .route("/backend-api/wham/usage", get(wham_handler))
        .route(
            "/backend-api/conversation/voice/skydive/feedback/complete",
            post(feedback_handler),
        )
        .fallback(fallback_handler)
        .with_state(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://127.0.0.1:{}", addr.port()), state, handle))
}

fn set_realtime(state: &Shared, response: MockResponse) {
    lock_state(state).realtime = Some(response);
}

fn set_primary(state: &Shared, response: MockResponse) {
    lock_state(state).primary_dot = Some(response);
}

fn set_wham(state: &Shared, response: MockResponse) {
    lock_state(state).wham = Some(response);
}

fn set_feedback(state: &Shared, response: MockResponse) {
    lock_state(state).feedback = Some(response);
}

fn reset_requests(state: &Shared) {
    lock_state(state).requests.clear();
}

fn requests(state: &Shared) -> Vec<RecordedRequest> {
    lock_state(state).requests.clone()
}

fn test_client(
    base_url: &str,
    media_mode: SkydiveMediaMode,
) -> Result<CprHttpClient, Box<dyn std::error::Error>> {
    let config = CprClientConfig::new("test-key-123")
        .with_base_url(base_url)
        .with_media_mode(media_mode);
    let mut client = CprHttpClient::new(config)?;
    client.set_p1_timeout(Duration::from_secs(5));
    Ok(client)
}

fn valid_offer_body() -> Vec<u8> {
    br#"{"session":{"type":"skydive","model":"sd-fast"},"transport":{"type":"webrtc","dcid":0,"sdp":"v=0\r\n"}}"#
        .to_vec()
}

fn answer_json(session_id: &str) -> Value {
    json!({
        "session": {"id": session_id},
        "transport": {"type": "webrtc", "sdp": "v=0\r\nanswer-sdp"}
    })
}

// ---------------------------------------------------------------------------
// P1 signaling
// ---------------------------------------------------------------------------

#[tokio::test]
async fn p1_signaling_direct_happy_path_and_header_contract()
-> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    set_realtime(
        &state,
        MockResponse::json(201, answer_json("rtc_test_1"))
            .with_header("x-cpr-skydive-media-mode", "direct")
            .with_header("OpenAI-Cache-Expires-At", "2026-12-20T00:00:00Z"),
    );
    let client = test_client(&base, SkydiveMediaMode::Direct)?;
    let offer = SkydiveAppBootstrap::new(
        "sd-fast",
        "v=0\r\noffer\r\na=candidate:1 1 udp 2130706431 127.0.0.1 9 typ host\r\n",
    )
    .with_message("hello")
    .with_submission_id("sub_1")
    .with_context("ctx")
    .with_dot_id("dot_1")
    .with_reasoning_effort("high")
    .with_instant_connect(true)
    .build_request_bytes()?;
    let answer = client.post_realtime_sd(&offer).await?;
    assert_eq!(answer.http_status, 201);
    assert_eq!(answer.session_id, "rtc_test_1");
    assert_eq!(answer.transport_type, "webrtc");
    assert_eq!(answer.sdp, "v=0\r\nanswer-sdp");
    assert_eq!(answer.echoed_media_mode.as_deref(), Some("direct"));
    assert_eq!(
        answer.cache_expires_at.as_deref(),
        Some("2026-12-20T00:00:00Z")
    );

    let recorded = requests(&state);
    assert_eq!(recorded.len(), 1);
    let request = &recorded[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/realtime/sd");
    assert_eq!(request.query, None);
    let header = |name: &str| request.headers.get(name).map(String::as_str);
    assert_eq!(header("authorization"), Some("Bearer test-key-123"));
    assert_eq!(header("content-type"), Some("application/json"));
    assert_eq!(header("accept"), Some("application/json"));
    assert_eq!(header("user-agent"), Some(DEFAULT_SKYDIVE_USER_AGENT));
    assert_eq!(
        header("oai-client-version"),
        Some(DEFAULT_CLIENT_VERSION)
    );
    assert_eq!(header("x-cpr-skydive-media-mode"), Some("direct"));
    assert!(!request.headers.contains_key("x-openai-authorization"));

    let body: Value = serde_json::from_str(&request.body)?;
    assert_eq!(body["session"]["type"], "skydive");
    assert_eq!(body["session"]["model"], "sd-fast");
    assert_eq!(body["session"]["dot_id"], "dot_1");
    assert_eq!(body["session"]["context"], "ctx");
    let computer = &body["session"]["computer"];
    assert_eq!(computer["platform"], std::env::consts::OS);
    assert_eq!(computer["reasoning_effort"], "high");
    assert_eq!(computer["inspect"], true);
    assert_eq!(computer["previews"], json!(["label_text"]));
    assert_eq!(computer["timing"]["sleep_mode"], "elapsed_credit");
    assert_eq!(computer["timing"]["client_monotonic"], true);
    assert_eq!(computer["timing"]["client_action_freshness"], true);
    let drawing = computer["drawing"]["supported"]
        .as_array()
        .ok_or("drawing.supported must be an array")?;
    let drawing_names: Vec<&str> = drawing.iter().filter_map(Value::as_str).collect();
    assert!(drawing_names.contains(&"canvas"));
    assert!(drawing_names.contains(&"canvas.list"));
    assert!(drawing_names.contains(&"ink"));
    assert!(drawing_names.contains(&"annotations.clear"));
    assert!(drawing_names.contains(&"box"));
    assert!(drawing_names.contains(&"angle"));
    assert_eq!(body["session"]["input"][0]["type"], "message");
    assert_eq!(body["session"]["input"][0]["role"], "user");
    assert_eq!(body["session"]["input"][0]["content"][0]["type"], "input_text");
    assert_eq!(body["session"]["input"][0]["content"][0]["text"], "hello");
    assert_eq!(body["session"]["input"][0]["submission_id"], "sub_1");
    assert!(body["session"].get("submission_id").is_none());
    assert_eq!(body["transport"]["type"], "webrtc");
    assert_eq!(body["transport"]["dcid"], 0);
    assert_eq!(body["transport"]["instant_connect"], true);
    assert!(body["transport"]["sdp"]
        .as_str()
        .is_some_and(|sdp| sdp.contains("offer")));
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn p1_signaling_cpr_relay_mode_and_echo() -> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    set_realtime(
        &state,
        MockResponse::json(201, answer_json("rtc_relay_1"))
            .with_header("x-cpr-skydive-media-mode", "cpr_relay"),
    );
    let client = test_client(&base, SkydiveMediaMode::CprRelay)?;
    let answer = client.post_realtime_sd(&valid_offer_body()).await?;
    assert_eq!(answer.echoed_media_mode.as_deref(), Some("cpr_relay"));
    let recorded = requests(&state);
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0]
            .headers
            .get("x-cpr-skydive-media-mode")
            .map(String::as_str),
        Some("cpr_relay")
    );
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn p1_error_status_mapping_and_retryability() -> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    let client = test_client(&base, SkydiveMediaMode::Direct)?;
    let cases: [(u16, Option<&str>, &str, bool); 16] = [
        (400, Some("invalid_media_mode"), "invalid_media_mode", false),
        (
            400,
            Some("media_mode_override_disabled"),
            "media_mode_override_disabled",
            false,
        ),
        (400, Some("invalid_request"), "invalid_request", false),
        (401, None, "unauthorized", false),
        (403, Some("forbidden"), "forbidden", false),
        (403, Some("main_dot_unavailable"), "main_dot_unavailable", false),
        (
            403,
            Some("main_dot_recap_unavailable"),
            "main_dot_recap_unavailable",
            false,
        ),
        (403, Some("model_not_allowed"), "model_not_allowed", false),
        (
            403,
            Some("no_eligible_oauth_account"),
            "no_eligible_oauth_account",
            false,
        ),
        (408, None, "timeout", true),
        (413, None, "payload_too_large", false),
        (429, None, "rate_limited", true),
        (502, None, "invalid_upstream_response", false),
        (
            503,
            Some("skydive_media_relay_unavailable"),
            "skydive_media_relay_unavailable",
            false,
        ),
        (503, None, "service_unavailable", true),
        (504, None, "request_timeout", true),
    ];
    for (status, code, expected_code, expected_retryable) in cases {
        reset_requests(&state);
        let error_body = match code {
            Some(code) => json!({"error": {"code": code, "message": "mock error"}}),
            None => json!({"error": {"message": "mock error"}}),
        };
        set_realtime(&state, MockResponse::json(status, error_body));
        let error = client
            .post_realtime_sd(&valid_offer_body())
            .await
            .err()
            .ok_or_else(|| format!("expected error for status {status}"))?;
        assert_eq!(error.status(), Some(status));
        assert_eq!(
            error.code(),
            Some(expected_code),
            "status {status} mapped to wrong code"
        );
        assert_eq!(
            error.is_retryable(),
            expected_retryable,
            "status {status} code {expected_code} retryability"
        );
        assert_eq!(
            requests(&state).len(),
            1,
            "status {expected_code} must issue exactly one request"
        );
    }
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn p1_2xx_failures_are_terminal_single_request() -> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    let client = test_client(&base, SkydiveMediaMode::Direct)?;

    // (a) Malformed JSON on 201.
    reset_requests(&state);
    set_realtime(&state, MockResponse::raw(201, "{not json"));
    let error = client
        .post_realtime_sd(&valid_offer_body())
        .await
        .err()
        .ok_or("expected invalid JSON error")?;
    assert_eq!(error.status(), Some(201));
    assert_eq!(error.code(), Some("invalid_signaling_response"));
    assert_eq!(requests(&state).len(), 1);

    // (b) Missing transport.sdp on 201.
    reset_requests(&state);
    set_realtime(
        &state,
        MockResponse::json(
            201,
            json!({"session": {"id": "rtc_1"}, "transport": {"type": "webrtc"}}),
        ),
    );
    let error = client
        .post_realtime_sd(&valid_offer_body())
        .await
        .err()
        .ok_or("expected missing sdp error")?;
    assert_eq!(error.status(), Some(201));
    assert_eq!(error.code(), Some("invalid_signaling_response"));
    assert_eq!(requests(&state).len(), 1);

    // (c) transport.type not webrtc.
    reset_requests(&state);
    set_realtime(
        &state,
        MockResponse::json(
            201,
            json!({"session": {"id": "rtc_1"}, "transport": {"type": "websocket", "sdp": "v=0"}}),
        ),
    );
    let error = client
        .post_realtime_sd(&valid_offer_body())
        .await
        .err()
        .ok_or("expected transport.type error")?;
    assert_eq!(error.status(), Some(201));
    assert_eq!(error.code(), Some("invalid_signaling_response"));
    assert_eq!(requests(&state).len(), 1);

    // (d) Missing session.id.
    reset_requests(&state);
    set_realtime(
        &state,
        MockResponse::json(
            201,
            json!({"session": {}, "transport": {"type": "webrtc", "sdp": "v=0"}}),
        ),
    );
    let error = client
        .post_realtime_sd(&valid_offer_body())
        .await
        .err()
        .ok_or("expected session.id error")?;
    assert_eq!(error.status(), Some(201));
    assert_eq!(error.code(), Some("invalid_signaling_response"));
    assert_eq!(requests(&state).len(), 1);

    // (e) Success status 200 (not 201) is terminal even with a valid body.
    reset_requests(&state);
    set_realtime(&state, MockResponse::json(200, answer_json("rtc_200")));
    let error = client
        .post_realtime_sd(&valid_offer_body())
        .await
        .err()
        .ok_or("expected unexpected success status error")?;
    assert_eq!(error.status(), Some(200));
    assert_eq!(error.code(), Some("unexpected_success_status"));
    assert_eq!(requests(&state).len(), 1);

    // (f) Oversized 2xx body (> 2 MiB) is terminal and not read in full.
    reset_requests(&state);
    let mut oversized = String::from(r#"{"session":{"id":""#);
    oversized.push_str(&"a".repeat(MAX_SIGNALING_RESPONSE_BYTES + 16));
    oversized.push_str(r#""},"transport":{"type":"webrtc","sdp":"v=0"}}"#);
    set_realtime(&state, MockResponse::raw(201, oversized));
    let error = client
        .post_realtime_sd(&valid_offer_body())
        .await
        .err()
        .ok_or("expected oversized response error")?;
    assert_eq!(error.status(), Some(201));
    assert!(matches!(
        error,
        CprError::ResponseTooLarge {
            status: 201,
            limit,
            ..
        } if limit == MAX_SIGNALING_RESPONSE_BYTES
    ));
    assert_eq!(requests(&state).len(), 1);

    handle.abort();
    Ok(())
}

#[tokio::test]
async fn payload_limits_are_enforced_before_sending() -> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    let client = test_client(&base, SkydiveMediaMode::Direct)?;

    // 10 MiB offer limit: rejected before any HTTP traffic.
    let oversized_offer = vec![b'x'; MAX_OFFER_BYTES + 1];
    let error = validate_offer_payload(&oversized_offer)
        .err()
        .ok_or("expected offer too large")?;
    assert!(matches!(
        &error,
        CprError::PayloadTooLarge {
            endpoint: "offer",
            limit,
            actual,
        } if *limit == MAX_OFFER_BYTES && *actual == MAX_OFFER_BYTES + 1
    ));
    let error = client
        .post_realtime_sd(&oversized_offer)
        .await
        .err()
        .ok_or("expected client-side offer rejection")?;
    assert!(matches!(
        error,
        CprError::PayloadTooLarge {
            endpoint: "offer",
            ..
        }
    ));
    assert!(requests(&state).is_empty());

    // 8 MiB session limit inside the offer body.
    let mut session_body = String::from(r#"{"session":{"padding":""#);
    session_body.push_str(&"s".repeat(MAX_SESSION_BYTES + 64));
    session_body.push_str(r#""}}"#);
    let error = validate_offer_payload(session_body.as_bytes())
        .err()
        .ok_or("expected session too large")?;
    assert!(matches!(
        &error,
        CprError::PayloadTooLarge {
            endpoint: "session",
            limit,
            ..
        } if *limit == MAX_SESSION_BYTES
    ));

    // 32,768-byte context limit inside the offer body.
    let mut context_body = String::from(r#"{"session":{"context":""#);
    context_body.push_str(&"c".repeat(MAX_CONTEXT_BYTES + 1));
    context_body.push_str(r#""}}"#);
    let error = validate_offer_payload(context_body.as_bytes())
        .err()
        .ok_or("expected context too large")?;
    assert!(matches!(
        &error,
        CprError::PayloadTooLarge {
            endpoint: "context",
            limit,
            ..
        } if *limit == MAX_CONTEXT_BYTES
    ));

    // 7 MiB task snapshot limit inside the offer body.
    let mut snapshot_body = String::from(r#"{"session":{"state_snapshot":{"pad":""#);
    snapshot_body.push_str(&"t".repeat(MAX_SNAPSHOT_BYTES + 64));
    snapshot_body.push_str(r#""}}}"#);
    let error = validate_offer_payload(snapshot_body.as_bytes())
        .err()
        .ok_or("expected snapshot too large")?;
    assert!(matches!(
        &error,
        CprError::PayloadTooLarge {
            endpoint: "task_snapshot",
            limit,
            ..
        } if *limit == MAX_SNAPSHOT_BYTES
    ));

    // Bootstrap builder enforces the same limits and exclusivity rules.
    let exact_context = "c".repeat(MAX_CONTEXT_BYTES);
    assert!(SkydiveAppBootstrap::new("sd-fast", "v=0")
        .with_context(exact_context)
        .build_session_json()
        .is_ok());
    let too_long_context = "c".repeat(MAX_CONTEXT_BYTES + 1);
    let error = SkydiveAppBootstrap::new("sd-fast", "v=0")
        .with_context(too_long_context)
        .build_session_json()
        .err()
        .ok_or("expected context too large from bootstrap")?;
    assert!(matches!(
        error,
        ProtocolError::ContextTooLarge { len } if len == MAX_CONTEXT_BYTES + 1
    ));

    let big_snapshot = TaskStateSnapshot {
        files: vec![json!({"pad": "t".repeat(MAX_SNAPSHOT_BYTES + 64)})],
        ..TaskStateSnapshot::default()
    };
    let error = SkydiveAppBootstrap::new("sd-fast", "v=0")
        .with_state_snapshot(big_snapshot)
        .build_session_json()
        .err()
        .ok_or("expected snapshot too large from bootstrap")?;
    assert!(matches!(error, ProtocolError::SnapshotTooLarge { .. }));

    let error = SkydiveAppBootstrap::new("sd-fast", "v=0")
        .with_state_snapshot(TaskStateSnapshot::default())
        .with_state_checkpoint(TaskStateCheckpoint {
            revision: 0,
            last_update_id: None,
        })
        .build_session_json()
        .err()
        .ok_or("expected exclusive state error")?;
    assert!(matches!(error, ProtocolError::ExclusiveState));

    handle.abort();
    Ok(())
}

#[test]
fn event_limit_and_history_validation_boundaries() -> Result<(), Box<dyn std::error::Error>> {
    // Exactly 65,536 bytes is accepted; 65,537 bytes is rejected.
    let prefix = r#"{"type":"session.created","session":{"id":"s"},"padding":""#;
    let suffix = r#""}"#;
    let exact_pad = MAX_EVENT_BYTES - prefix.len() - suffix.len();
    let mut exact = String::from(prefix);
    exact.push_str(&"p".repeat(exact_pad));
    exact.push_str(suffix);
    assert_eq!(exact.len(), MAX_EVENT_BYTES);
    let parsed = parse_inbound_event(&exact)?;
    assert!(matches!(
        parsed.kind,
        cua_brain::skydive::protocol::InboundEventKind::SessionCreated(_)
    ));
    let mut too_large = exact.clone();
    too_large.push(' ');
    assert_eq!(too_large.len(), MAX_EVENT_BYTES + 1);
    let error = parse_inbound_event(&too_large)
        .err()
        .ok_or("expected event too large")?;
    assert!(matches!(error, ProtocolError::EventTooLarge { len } if len == MAX_EVENT_BYTES + 1));
    assert!(parse_inbound_event("{not json").is_err());
    // Unknown inbound events and telemetry.frame must be tolerated without killing the session.
    let unknown_ev = parse_inbound_event(r#"{"type":"unknown.event"}"#)?;
    assert!(matches!(
        unknown_ev.kind,
        cua_brain::skydive::protocol::InboundEventKind::Unknown(ref t) if t == "unknown.event"
    ));
    let telemetry_ev = parse_inbound_event(r#"{"type":"telemetry.frame","seq":1}"#)?;
    assert!(matches!(
        telemetry_ev.kind,
        cua_brain::skydive::protocol::InboundEventKind::TelemetryFrame
    ));
    assert!(parse_inbound_event("[1,2,3]").is_err());

    // History validation: canonical UUID and retention 14/30 only.
    let valid = HistorySession {
        id: "123e4567-e89b-42d3-a456-426614174000".to_owned(),
        number: 1,
        resume: false,
        retention_days: 14,
        remaining_items: 0,
        last_item_sequence: 0,
    };
    assert!(SkydiveAppBootstrap::new("sd-fast", "v=0")
        .with_history(valid.clone())
        .build_session_json()
        .is_ok());
    let mut bad_retention = valid.clone();
    bad_retention.retention_days = 7;
    let error = SkydiveAppBootstrap::new("sd-fast", "v=0")
        .with_history(bad_retention)
        .build_session_json()
        .err()
        .ok_or("expected invalid retention")?;
    assert!(matches!(error, ProtocolError::InvalidRetention(7)));
    let mut bad_uuid = valid;
    bad_uuid.id = "not-a-uuid".to_owned();
    let error = SkydiveAppBootstrap::new("sd-fast", "v=0")
        .with_history(bad_uuid)
        .build_session_json()
        .err()
        .ok_or("expected invalid history session")?;
    assert!(matches!(error, ProtocolError::InvalidHistorySession(_)));
    Ok(())
}

// ---------------------------------------------------------------------------
// P2 / P3 / P4 control endpoints
// ---------------------------------------------------------------------------

#[tokio::test]
async fn p2_primary_dot_headers_cache_and_degradation() -> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    let client = test_client(&base, SkydiveMediaMode::Direct)?;
    set_primary(
        &state,
        MockResponse::json(
            200,
            json!({"selection": {
                "available": true,
                "aeon_id": "aeon_fake_1",
                "thread_id": "thread_1",
                "generation": 4,
                "selected_at": 1730000000,
                "messaging_room_id": "room_9"
            }}),
        ),
    );
    let response = client.fetch_primary_dot().await?;
    assert!(response.available);
    assert_eq!(response.aeon_id.as_deref(), Some("aeon_fake_1"));
    assert_eq!(response.thread_id.as_deref(), Some("thread_1"));
    assert_eq!(response.generation, Some(4));
    assert_eq!(response.selected_at, Some(1730000000));
    assert_eq!(response.messaging_room_id.as_deref(), Some("room_9"));
    let recorded = requests(&state);
    assert_eq!(recorded.len(), 1);
    let request = &recorded[0];
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/backend-api/tbo/primary");
    assert_eq!(request.query, None);
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer test-key-123")
    );
    assert_eq!(
        request.headers.get("x-openai-product-sku").map(String::as_str),
        Some("aeon")
    );
    assert_eq!(
        request.headers.get("accept").map(String::as_str),
        Some("application/json")
    );
    assert!(!request.headers.contains_key("x-openai-authorization"));
    assert_eq!(request.body_len, 0);

    // Cache: two primary_dot_id calls perform one P2 request.
    reset_requests(&state);
    assert_eq!(
        client.primary_dot_id().await?,
        Some("aeon_fake_1".to_owned())
    );
    assert_eq!(
        client.primary_dot_id().await?,
        Some("aeon_fake_1".to_owned())
    );
    assert_eq!(requests(&state).len(), 1);
    client.invalidate_dot_cache();
    assert_eq!(
        client.primary_dot_id().await?,
        Some("aeon_fake_1".to_owned())
    );
    assert_eq!(requests(&state).len(), 2);

    // camelCase aeonId is accepted; available=false yields None.
    set_primary(
        &state,
        MockResponse::json(200, json!({"selection": {"available": true, "aeonId": "aeon_camel"}})),
    );
    client.invalidate_dot_cache();
    let camel = client.fetch_primary_dot().await?;
    assert_eq!(camel.aeon_id.as_deref(), Some("aeon_camel"));
    set_primary(
        &state,
        MockResponse::json(200, json!({"selection": {"available": false}})),
    );
    client.invalidate_dot_cache();
    assert_eq!(client.primary_dot_id().await?, None);

    // P2 failure degrades the optional helper to None without error.
    set_primary(
        &state,
        MockResponse::json(500, json!({"error": {"code": "internal_error", "message": "boom"}})),
    );
    client.invalidate_dot_cache();
    assert_eq!(client.primary_dot_id_optional().await, None);
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn p3_wham_usage_contract() -> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    let client = test_client(&base, SkydiveMediaMode::Direct)?;
    set_wham(
        &state,
        MockResponse::json(
            200,
            json!({
                "account_id": "acct_1",
                "user_id": "user_1",
                "rate_limit_reached": false,
                "rate_limit_reached_type": null,
                "blocked_model_slug": null,
                "limit_window_seconds": 18000,
                "secondary_window": {
                    "used_percent": 42.5,
                    "limit_window_seconds": 604800,
                    "reset_at": 1730000000,
                    "reset_after_seconds": 3600
                },
                "reset_at": 1730009999,
                "sidebar_usage_warnings": [
                    {"type": "credit", "message": "Low credits"}
                ],
                "plan_type": "plus",
                "rate_limit_warning": null,
                "rate_limit_upsell": null
            }),
        ),
    );
    let usage = client.fetch_wham_usage().await?;
    assert_eq!(usage.account_id.as_deref(), Some("acct_1"));
    assert_eq!(usage.user_id.as_deref(), Some("user_1"));
    assert_eq!(usage.rate_limit_reached, Some(false));
    assert_eq!(usage.limit_window_seconds, Some(18000));
    assert_eq!(usage.reset_at, Some(1730009999));
    assert_eq!(usage.plan_type.as_deref(), Some("plus"));
    let secondary = usage
        .secondary_window
        .as_ref()
        .ok_or("secondary_window missing")?;
    assert_eq!(secondary.used_percent, Some(42.5));
    assert_eq!(secondary.limit_window_seconds, Some(604800));
    assert_eq!(secondary.reset_at, Some(1730000000));
    assert_eq!(secondary.reset_after_seconds, Some(3600));
    assert_eq!(usage.sidebar_usage_warnings.len(), 1);
    assert_eq!(usage.sidebar_usage_warnings[0].kind.as_deref(), Some("credit"));
    assert_eq!(
        usage.sidebar_usage_warnings[0].message.as_deref(),
        Some("Low credits")
    );

    let recorded = requests(&state);
    assert_eq!(recorded.len(), 1);
    let request = &recorded[0];
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/backend-api/wham/usage");
    assert_eq!(request.query.as_deref(), Some("source=skydive"));
    let header = |name: &str| request.headers.get(name).map(String::as_str);
    assert_eq!(header("authorization"), Some("Bearer test-key-123"));
    assert_eq!(header("accept"), Some("application/json"));
    assert_eq!(header("originator"), Some("Codex Desktop"));
    assert_eq!(header("oai-app-brand"), Some("chatgpt"));
    assert_eq!(header("x-openai-codex-pricing-chooser"), Some("1"));
    assert!(!request.headers.contains_key("x-openai-authorization"));
    assert_eq!(request.body_len, 0);
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn p4_feedback_receipts_and_error_mapping() -> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    let client = test_client(&base, SkydiveMediaMode::Direct)?;
    let request = FeedbackRequest::new(
        FeedbackCause::ThumbsUp,
        "Helpful session",
        true,
        json!({"id": "rtc_test_1"}),
    )?;

    // Shape 1: {status: "submitted"}.
    set_feedback(
        &state,
        MockResponse::json(200, json!({"status": "submitted"})),
    );
    let receipt = client.submit_feedback(&request).await?;
    assert!(receipt.submitted);
    assert_eq!(receipt.status.as_deref(), Some("submitted"));
    let recorded = requests(&state);
    assert_eq!(recorded.len(), 1);
    let recorded_request = &recorded[0];
    assert_eq!(recorded_request.method, "POST");
    assert_eq!(
        recorded_request.path,
        "/backend-api/conversation/voice/skydive/feedback/complete"
    );
    assert_eq!(recorded_request.query, None);
    let body: Value = serde_json::from_str(&recorded_request.body)?;
    let object = body.as_object().ok_or("feedback body must be an object")?;
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["cause", "description", "share_email", "skydive_session"]
    );
    assert_eq!(body["cause"], "thumbs_up");
    assert_eq!(body["description"], "Helpful session");
    assert_eq!(body["share_email"], true);
    assert_eq!(body["skydive_session"]["id"], "rtc_test_1");
    assert!(!recorded_request.headers.contains_key("x-openai-authorization"));

    // Shape 2: {submitted: true}.
    reset_requests(&state);
    set_feedback(&state, MockResponse::json(200, json!({"submitted": true})));
    let receipt = client.submit_feedback(&request).await?;
    assert!(receipt.submitted);
    assert_eq!(receipt.status.as_deref(), Some("submitted"));

    // Error mapping for 401 / 403 / 429.
    for (status, expected_code, retryable) in [
        (401u16, "unauthorized", false),
        (403, "forbidden", false),
        (429, "rate_limited", true),
    ] {
        reset_requests(&state);
        set_feedback(
            &state,
            MockResponse::json(
                status,
                json!({"error": {"code": expected_code, "message": "nope"}}),
            ),
        );
        let error = client
            .submit_feedback(&request)
            .await
            .err()
            .ok_or_else(|| format!("expected feedback error for {status}"))?;
        assert_eq!(error.status(), Some(status));
        assert_eq!(error.code(), Some(expected_code));
        assert_eq!(error.is_retryable(), retryable);
        assert_eq!(
            error.endpoint(),
            "POST /backend-api/conversation/voice/skydive/feedback/complete"
        );
        assert_eq!(requests(&state).len(), 1);
    }

    assert!(
        FeedbackRequest::new(FeedbackCause::ThumbsDown, "   ", false, json!({})).is_err(),
        "empty feedback description must be rejected"
    );
    assert!(
        FeedbackRequest::new(FeedbackCause::ThumbsDown, "bad", false, json!("x")).is_err(),
        "non-object skydive_session must be rejected"
    );
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn forbidden_paths_and_headers_never_appear() -> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    let client = test_client(&base, SkydiveMediaMode::Direct)?;
    set_realtime(
        &state,
        MockResponse::json(201, answer_json("rtc_sentinel")),
    );
    set_primary(
        &state,
        MockResponse::json(200, json!({"selection": {"available": true, "aeon_id": "aeon_s"}})),
    );
    set_wham(&state, MockResponse::json(200, json!({"account_id": "acct_s"})));
    set_feedback(
        &state,
        MockResponse::json(200, json!({"status": "submitted"})),
    );
    client.post_realtime_sd(&valid_offer_body()).await?;
    client.fetch_primary_dot().await?;
    client.fetch_wham_usage().await?;
    let feedback = FeedbackRequest::new(
        FeedbackCause::ThumbsUp,
        "ok",
        false,
        json!({"id": "rtc_sentinel"}),
    )?;
    client.submit_feedback(&feedback).await?;

    let recorded = requests(&state);
    assert_eq!(recorded.len(), 4);
    for request in &recorded {
        assert!(
            !request.path.starts_with("/ces/"),
            "forbidden telemetry path called: {}",
            request.path
        );
        assert!(
            !request.path.contains("initialize"),
            "forbidden initialize path called: {}",
            request.path
        );
        assert!(
            !request.headers.contains_key("x-openai-authorization"),
            "forbidden X-OpenAI-Authorization header sent to {}",
            request.path
        );
        assert_ne!(request.path, "/backend-api/wham/usage".to_owned() + "/");
    }
    handle.abort();
    Ok(())
}

// ---------------------------------------------------------------------------
// SkydiveClient facade with mock transport
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockTransportState {
    offer: String,
    answers: Vec<String>,
    outbound: Vec<String>,
    inbound: VecDeque<TransportEvent>,
    keyframe_requests: usize,
    closed: bool,
    fail_send: bool,
}

struct MockTransport {
    state: Arc<Mutex<MockTransportState>>,
}

impl MockTransport {
    fn new(offer: &str, inbound: Vec<TransportEvent>) -> Self {
        Self {
            state: Arc::new(Mutex::new(MockTransportState {
                offer: offer.to_owned(),
                inbound: inbound.into(),
                ..MockTransportState::default()
            })),
        }
    }

    fn outbound(&self) -> Vec<String> {
        lock_arc(&self.state).outbound.clone()
    }

    fn answers(&self) -> Vec<String> {
        lock_arc(&self.state).answers.clone()
    }

    fn keyframe_requests(&self) -> usize {
        lock_arc(&self.state).keyframe_requests
    }

    fn is_closed(&self) -> bool {
        lock_arc(&self.state).closed
    }
}

fn lock_arc<T>(state: &Arc<Mutex<T>>) -> MutexGuard<'_, T> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl SkydiveRtcTransport for MockTransport {
    fn selection(&self) -> RtcTrackSelection {
        RtcTrackSelection::NativeRust
    }

    fn create_offer(&self) -> TransportFuture<'_, String> {
        let offer = lock_arc(&self.state).offer.clone();
        Box::pin(async move { Ok::<String, TransportError>(offer) })
    }

    fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()> {
        lock_arc(&self.state).answers.push(sdp);
        Box::pin(async { Ok::<(), TransportError>(()) })
    }

    fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
        {
            let mut state = lock_arc(&self.state);
            if state.fail_send {
                return Box::pin(async {
                    Err(TransportError::DataChannel(
                        "dc_send failed: data channel is not open".to_owned(),
                    ))
                });
            }
            state.outbound.push(json);
        }
        Box::pin(async { Ok::<(), TransportError>(()) })
    }

    fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
        let event = lock_arc(&self.state).inbound.pop_front();
        Box::pin(async move { Ok::<Option<TransportEvent>, TransportError>(event) })
    }

    fn push_video_rgb_or_i420(
        &self,
        _format: VideoPixelFormat,
        _width: u32,
        _height: u32,
        _data: Vec<u8>,
    ) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok::<(), TransportError>(()) })
    }

    fn push_audio_pcm16(&self, _samples: Vec<i16>) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok::<(), TransportError>(()) })
    }

    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        lock_arc(&self.state).keyframe_requests += 1;
        Box::pin(async { Ok::<(), TransportError>(()) })
    }

    fn stats(&self) -> TransportFuture<'_, TransportStats> {
        Box::pin(async { Ok::<TransportStats, TransportError>(TransportStats::default()) })
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        lock_arc(&self.state).closed = true;
        Box::pin(async { Ok::<(), TransportError>(()) })
    }
}

#[derive(Clone)]
struct RecordingSink {
    actions: Arc<Mutex<Vec<CoreAction>>>,
    interrupt_drag: bool,
}

impl RecordingSink {
    fn new(actions: &Arc<Mutex<Vec<CoreAction>>>) -> Self {
        Self {
            actions: Arc::clone(actions),
            interrupt_drag: false,
        }
    }

    fn interrupting_drag(mut self) -> Self {
        self.interrupt_drag = true;
        self
    }
}

impl E1ControlSink for RecordingSink {
    fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
        let interrupted = self.interrupt_drag && matches!(action, CoreAction::Drag { .. });
        lock_arc(&self.actions).push(action);
        E1ActionReceipt {
            epoch,
            status: if interrupted {
                E1ActionStatus::Interrupted
            } else {
                E1ActionStatus::Succeeded
            },
            code: None,
            detail: None,
            output: None,
            held_modifiers: Vec::new(),
        }
    }
}

/// Flattens recorded `CoreAction::Batch` entries so assertions can inspect the
/// individual actions that reached the sink through the default batch wrapper.
fn flatten_core_actions(actions: &[CoreAction]) -> Vec<CoreAction> {
    let mut flat = Vec::new();
    for action in actions {
        match action {
            CoreAction::Batch { steps } => flat.extend(steps.iter().cloned()),
            other => flat.push(other.clone()),
        }
    }
    flat
}

fn desktop_bounds() -> Rect {
    Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    }
}

fn dispatcher_config() -> DispatcherConfig {
    DispatcherConfig::new(1280, 720, desktop_bounds()).with_sleep_model(SleepModel::Virtual)
}

fn ready(id: &str, batch_seq: u64, command: Value) -> ReadyCommand {
    ReadyCommand {
        batch_seq,
        command_id: id.to_owned(),
        command,
        origin_epoch: ExecutionEpoch(1),
        source_frame_id: None,
        inbound_order: (batch_seq.max(1), 0),
    }
}

#[tokio::test]
async fn skydive_client_facade_full_session() -> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    set_realtime(
        &state,
        MockResponse::json(201, answer_json("rtc_live_mock"))
            .with_header("x-cpr-skydive-media-mode", "direct")
            .with_header("OpenAI-Cache-Expires-At", "2026-12-20T00:00:00Z"),
    );
    set_primary(
        &state,
        MockResponse::json(
            200,
            json!({"selection": {"available": true, "aeon_id": "aeon_primary_7"}}),
        ),
    );
    let http = test_client(&base, SkydiveMediaMode::Direct)?;
    let store = Arc::new(Mutex::new(SkydiveStateStore::open_in_memory()?));
    let actions = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    )
    .with_state_store(Arc::clone(&store));

    let session_created = json!({
        "type": "session.created",
        "session": {
            "id": "rtc_live_mock",
            "computer": {
                "platform": "windows",
                "keyboard": {"keys": ["ctrl", "shift", "cmd"]},
                "drawing": {"supported": ["canvas", "canvas.list", "ink", "annotations.clear", "label"]},
                "timing": {"sleep_mode": "elapsed_credit"}
            }
        }
    })
    .to_string();
    let commands_batch = json!({
        "type": "computer.commands",
        "event_id": "evt_batch_1",
        "batch_seq": 1,
        "updates": [
            {"op": "begin", "id": "cmd_move", "command": {"type": "move", "x": 320, "y": 180}},
            {"op": "ready", "id": "cmd_move"},
            {"op": "ready", "id": "cmd_click", "command": {"type": "click", "x": 640, "y": 360}},
            {"op": "begin", "id": "cmd_cancelled", "command": {"type": "click", "x": 10, "y": 10}},
            {"op": "cancelled", "id": "cmd_cancelled"},
            {"op": "ready", "id": "cmd_cancelled", "command": {"type": "click", "x": 10, "y": 10}},
            {"op": "begin", "id": "cmd_draft", "command": {"type": "click", "x": 5, "y": 5}},
            {"op": "begin", "id": "cmd_text", "command": {"type": "text", "text": "hel"}},
            {"op": "delta", "id": "cmd_text", "field": "text", "append": "lo"},
            {"op": "ready", "id": "cmd_text"},
            {"op": "ready", "id": "cmd_text"},
            {"op": "ready", "command_id": "cmd_label", "command": {"type": "label", "at": {"x": 40, "y": 60}, "text": "Ready", "style": {"color": "red"}}},
            {"op": "ready", "id": "cmd_hold", "command": {"type": "hold", "key": "ctrl"}},
            {"op": "ready", "id": "cmd_meta", "command": {"type": "hold", "key": "RWin"}},
            {"op": "ready", "id": "cmd_inspect", "command": {"type": "inspect"}},
            {"op": "ready", "id": "cmd_confirm", "command": {"type": "confirm", "check_id": "chk_live", "title": "Review", "message": "Proceed?", "ms": 5000}},
            {"op": "ready", "id": "cmd_task", "command": {"type": "activate", "task_id": "task_live", "title": "Live Task"}},
            {"op": "ready", "id": "cmd_dup_click", "command": {"type": "click", "x": 100, "y": 100}},
            {"op": "ready", "id": "cmd_dup_click", "command": {"type": "click", "x": 100, "y": 100}}
        ]
    })
    .to_string();
    let input_accepted = json!({"type": "input.accepted", "submission_id": "sub_live"}).to_string();
    let session_closed = json!({"type": "session.closed", "reason": "server_closed"}).to_string();

    let transport = Arc::new(MockTransport::new(
        "v=0\r\noffer-sdp\r\n",
        vec![
            TransportEvent::DataChannelOpen,
            TransportEvent::DataMessage(session_created),
            TransportEvent::DataMessage(commands_batch),
            TransportEvent::DataMessage(input_accepted),
            TransportEvent::DataMessage(session_closed),
        ],
    ));
    struct SharedTransport(Arc<MockTransport>);
    impl SkydiveRtcTransport for SharedTransport {
        fn selection(&self) -> RtcTrackSelection {
            self.0.selection()
        }
        fn create_offer(&self) -> TransportFuture<'_, String> {
            self.0.create_offer()
        }
        fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()> {
            self.0.set_answer(sdp)
        }
        fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
            self.0.send_event(json)
        }
        fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
            self.0.recv_event()
        }
        fn push_video_rgb_or_i420(
            &self,
            format: VideoPixelFormat,
            width: u32,
            height: u32,
            data: Vec<u8>,
        ) -> TransportFuture<'_, ()> {
            self.0.push_video_rgb_or_i420(format, width, height, data)
        }
        fn push_audio_pcm16(&self, samples: Vec<i16>) -> TransportFuture<'_, ()> {
            self.0.push_audio_pcm16(samples)
        }
        fn request_keyframe(&self) -> TransportFuture<'_, ()> {
            self.0.request_keyframe()
        }
        fn stats(&self) -> TransportFuture<'_, TransportStats> {
            self.0.stats()
        }
        fn close(&self) -> TransportFuture<'_, ()> {
            self.0.close()
        }
    }
    let mut client = SkydiveClient::new(http, Box::new(SharedTransport(Arc::clone(&transport))), dispatcher);
    let request = BootstrapRequest::new("sd-fast")
        .with_message("Take a look at the screen")
        .with_submission_id("sub_boot")
        .with_session_created_timeout(Duration::from_secs(3));
    let outcome = client.connect(&request).await?;
    assert_eq!(outcome.session_id, "rtc_live_mock");
    assert_eq!(outcome.http_status, 201);
    assert_eq!(outcome.echoed_media_mode.as_deref(), Some("direct"));
    assert_eq!(
        outcome.cache_expires_at.as_deref(),
        Some("2026-12-20T00:00:00Z")
    );
    assert_eq!(outcome.dot_id.as_deref(), Some("aeon_primary_7"));
    assert_eq!(outcome.created.platform.as_deref(), Some("windows"));
    assert_eq!(outcome.created.sleep_mode.as_deref(), Some("elapsed_credit"));
    assert_eq!(outcome.created.keys, ["ctrl", "shift", "cmd"]);
    assert!(outcome.created.drawing_supported.contains(&"label".to_owned()));
    assert_eq!(client.session_id(), Some("rtc_live_mock"));
    assert_eq!(client.primary_dot_used(), Some("aeon_primary_7"));
    assert_eq!(transport.answers(), vec!["v=0\r\nanswer-sdp".to_owned()]);

    // Verify the P1 offer carried the Primary Dot and mock transport SDP.
    let recorded = requests(&state);
    let p1 = recorded
        .iter()
        .find(|request| request.path == "/realtime/sd")
        .ok_or("missing P1 request")?;
    let p1_body: Value = serde_json::from_str(&p1.body)?;
    assert_eq!(p1_body["session"]["dot_id"], "aeon_primary_7");
    assert_eq!(
        p1_body["transport"]["sdp"],
        "v=0\r\noffer-sdp\r\n"
    );
    assert_eq!(
        p1_body["session"]["computer"]["timing"]["sleep_mode"],
        "elapsed_credit"
    );

    let summary = client.run_until_closed().await?;
    assert_eq!(summary.close_reason, CloseReason::ServerClosed);
    assert_eq!(summary.commands_executed, 10);
    assert_eq!(summary.results_sent, 10);
    assert_eq!(client.close_reason(), Some(CloseReason::ServerClosed));
    assert_eq!(transport.keyframe_requests(), 1);

    // Inspect outbound frames.
    let outbound = transport.outbound();
    let parsed: Vec<Value> = outbound
        .iter()
        .filter_map(|frame| serde_json::from_str::<Value>(frame).ok())
        .collect();
    let results_frame = parsed
        .iter()
        .find(|value| value["type"] == "computer.command.results")
        .ok_or("missing computer.command.results frame")?;
    assert_eq!(results_frame["held_modifiers"], json!(["ctrl", "cmd"]));
    let results = results_frame["results"]
        .as_array()
        .ok_or("results must be an array")?;
    let ids: Vec<&str> = results
        .iter()
        .filter_map(|entry| entry["command_id"].as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            "cmd_move",
            "cmd_click",
            "cmd_text",
            "cmd_label",
            "cmd_hold",
            "cmd_meta",
            "cmd_inspect",
            "cmd_confirm",
            "cmd_task",
            "cmd_dup_click"
        ]
    );
    assert!(!ids.contains(&"cmd_cancelled"));
    assert!(!ids.contains(&"cmd_draft"));
    for entry in results {
        assert_eq!(entry["status"], "succeeded", "result entry failed: {entry}");
        assert!(entry["timestamp"].as_i64().is_some());
    }
    let confirm = results
        .iter()
        .find(|entry| entry["command_id"] == "cmd_confirm")
        .ok_or("missing cmd_confirm result")?;
    assert_eq!(confirm["output"], json!({"review": "elapsed"}));
    let task = results
        .iter()
        .find(|entry| entry["command_id"] == "cmd_task")
        .ok_or("missing cmd_task result")?;
    assert_eq!(task["output"]["task_id"], "task_live");
    assert_eq!(task["output"]["state"], "active");
    assert_eq!(task["output"]["state_revision"], 1);

    // OpenAI computer-profile rejects unsolicited telemetry.report frames, so
    // neither Guardian waits nor input.accepted auto-send telemetry.report.
    let telemetry: Vec<&Value> = parsed
        .iter()
        .filter(|value| value["type"] == "telemetry.report")
        .collect();
    assert!(
        telemetry.is_empty(),
        "telemetry.report must not be sent automatically"
    );
    for entry in results {
        assert!(
            entry.get("message").is_none(),
            "computer.command.results entries must not carry unsupported 'message' field: {entry}"
        );
    }

    // Sink received assembled commands: delta-assembled text and no cancelled/draft clicks.
    let recorded_actions = flatten_core_actions(&lock_arc(&actions));
    assert!(recorded_actions
        .iter()
        .any(|action| matches!(action, CoreAction::Text(text) if text == "hello")));
    let click_count = recorded_actions
        .iter()
        .filter(|action| matches!(action, CoreAction::Click { .. }))
        .count();
    assert_eq!(
        click_count, 2,
        "only cmd_click and cmd_dup_click (once) may click; cancelled/draft commands must not execute"
    );

    // Overlay Ink rendered the label annotation into real non-empty pixels.
    let ink = client.dispatcher().ink();
    assert_eq!(ink.annotation_count(), 1);
    let pixmap = ink.render_pixmap(ink.width(), ink.height())?;
    assert!(
        pixmap.data().iter().any(|&b| b != 0),
        "Ink label annotation must render non-zero RGBA pixels"
    );

    // Task state store persisted the activated task.
    let snapshot = {
        let guard = lock_arc(&store);
        guard.load_snapshot()?
    }
    .ok_or("task snapshot missing")?;
    assert_eq!(snapshot.revision, 1);
    let tasks = {
        let guard = lock_arc(&store);
        guard.stored_tasks()?
    };
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, "task_live");
    assert_eq!(tasks[0].state, TaskState::Active);
    assert_eq!(tasks[0].title.as_deref(), Some("Live Task"));
    assert!(transport.is_closed(), "session end must close the transport");
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn skydive_client_connect_rejects_session_id_mismatch() -> Result<(), Box<dyn std::error::Error>>
{
    let (base, state, handle) = start_mock().await?;
    set_realtime(
        &state,
        MockResponse::json(201, answer_json("rtc_expected"))
            .with_header("x-cpr-skydive-media-mode", "direct"),
    );
    let http = test_client(&base, SkydiveMediaMode::Direct)?;
    let actions = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let created = json!({
        "type": "session.created",
        "session": {"id": "rtc_evil"}
    })
    .to_string();
    let transport = Arc::new(MockTransport::new(
        "v=0\r\noffer\r\n",
        vec![TransportEvent::DataMessage(created)],
    ));
    struct SharedTransport(Arc<MockTransport>);
    impl SkydiveRtcTransport for SharedTransport {
        fn selection(&self) -> RtcTrackSelection {
            self.0.selection()
        }
        fn create_offer(&self) -> TransportFuture<'_, String> {
            self.0.create_offer()
        }
        fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()> {
            self.0.set_answer(sdp)
        }
        fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
            self.0.send_event(json)
        }
        fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
            self.0.recv_event()
        }
        fn push_video_rgb_or_i420(
            &self,
            format: VideoPixelFormat,
            width: u32,
            height: u32,
            data: Vec<u8>,
        ) -> TransportFuture<'_, ()> {
            self.0.push_video_rgb_or_i420(format, width, height, data)
        }
        fn push_audio_pcm16(&self, samples: Vec<i16>) -> TransportFuture<'_, ()> {
            self.0.push_audio_pcm16(samples)
        }
        fn request_keyframe(&self) -> TransportFuture<'_, ()> {
            self.0.request_keyframe()
        }
        fn stats(&self) -> TransportFuture<'_, TransportStats> {
            self.0.stats()
        }
        fn close(&self) -> TransportFuture<'_, ()> {
            self.0.close()
        }
    }
    let mut client = SkydiveClient::new(http, Box::new(SharedTransport(Arc::clone(&transport))), dispatcher);
    let request = BootstrapRequest::new("sd-fast")
        .with_primary_dot_lookup(false)
        .with_session_created_timeout(Duration::from_secs(2));
    let error = client
        .connect(&request)
        .await
        .err()
        .ok_or("expected session id mismatch error")?;
    match error {
        SkydiveError::SessionIdMismatch { expected, actual } => {
            assert_eq!(expected, "rtc_expected");
            assert_eq!(actual, "rtc_evil");
        }
        other => return Err(format!("expected SessionIdMismatch, got {other:?}").into()),
    }
    assert!(transport.is_closed(), "mismatch must close the transport");
    assert_eq!(client.session_id(), None);
    // No results or other data-channel frames were sent on mismatch.
    assert!(transport.outbound().is_empty());
    handle.abort();
    Ok(())
}

// ---------------------------------------------------------------------------
// Dispatcher: all 33 kinds + semantics
// ---------------------------------------------------------------------------

fn sample_command(kind: CommandKind) -> Value {
    let raw_type = kind.as_str();
    let mut value = match kind {
        CommandKind::Move => json!({"x": 100, "y": 120}),
        CommandKind::Click => json!({"x": 200, "y": 220, "button": "left"}),
        CommandKind::Drag => json!({"from": {"x": 10, "y": 10}, "to": {"x": 200, "y": 150}}),
        CommandKind::Scroll => json!({"x": 50, "y": 50, "dy": -120, "dx": 0}),
        CommandKind::Press => json!({"key": "a"}),
        CommandKind::Hold => json!({"key": "shift"}),
        CommandKind::Hotkey => json!({"keys": ["ctrl", "c"]}),
        CommandKind::Text => json!({"text": "hello"}),
        CommandKind::Release => json!({"key": "shift"}),
        CommandKind::Sleep => json!({"ms": 120}),
        CommandKind::Wait => json!({"ms": 50}),
        CommandKind::Stop => json!({}),
        CommandKind::Hangup => json!({}),
        CommandKind::Inspect => json!({}),
        CommandKind::Confirm => json!({"check_id": "chk_all", "title": "Review", "message": "Proceed?", "ms": 5000}),
        CommandKind::CancelConfirmation => json!({"check_id": "chk_all"}),
        CommandKind::Box => json!({"from": {"x": 1, "y": 2}, "to": {"x": 30, "y": 40}, "style": {"color": "red"}}),
        CommandKind::Fill => json!({"points": [{"x": 0, "y": 0}, {"x": 10, "y": 0}, {"x": 10, "y": 10}], "style": {"color": "blue"}}),
        CommandKind::Rect => json!({"origin": {"x": 5, "y": 6}, "size": {"width": 100, "height": 50}, "style": {"color": "green"}}),
        CommandKind::Line => json!({"from": {"x": 0, "y": 0}, "to": {"x": 9, "y": 9}, "style": {"color": "white"}}),
        CommandKind::Platter => json!({"at": {"x": 4, "y": 4}, "text": "note", "style": {"color": "black"}}),
        CommandKind::Circle => json!({"center": {"x": 50, "y": 50}, "radius": 12, "style": {"color": "red"}}),
        CommandKind::Arc => json!({"center": {"x": 50, "y": 50}, "radius": 20, "start_degrees": 10, "end_degrees": 90, "style": {"color": "red"}}),
        CommandKind::Polyline => json!({"points": [{"x": 0, "y": 0}, {"x": 1, "y": 1}, {"x": 2, "y": 0}], "style": {"color": "red"}}),
        CommandKind::Label => json!({"at": {"x": 20, "y": 30}, "text": "你好", "style": {"color": "red"}}),
        CommandKind::Canvas => json!({"action": "create", "canvas_id": "notes", "title": "Notes"}),
        CommandKind::Ink => json!({"ink": {"tool": "pen2", "color": "#00f", "size": 3.0, "points": [{"x": 0, "y": 0}, {"x": 5, "y": 5}]}}),
        CommandKind::Angle => json!({"at": {"x": 10, "y": 10}, "from": {"x": 20, "y": 10}, "to": {"x": 10, "y": 20}, "style": {"color": "red"}}),
        CommandKind::CanvasList => json!({}),
        CommandKind::ClearAnnotations => json!({}),
        CommandKind::Activate => json!({"task_id": "task_1", "title": "First task"}),
        CommandKind::Dismiss => json!({"task_id": "task_1"}),
        CommandKind::Finish => json!({"task_id": "task_2"}),
    };
    if let Some(object) = value.as_object_mut() {
        object.insert("type".to_owned(), json!(raw_type));
    }
    value
}

#[test]
fn dispatcher_executes_all_33_command_kinds() -> Result<(), Box<dyn std::error::Error>> {
    let actions = Arc::new(Mutex::new(Vec::new()));
    let store = Arc::new(Mutex::new(SkydiveStateStore::open_in_memory()?));
    let mut dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    )
    .with_state_store(Arc::clone(&store));
    assert_eq!(dispatcher.epoch(), ExecutionEpoch(1));
    assert!(!dispatcher.coexistence_policy().auto_yield);

    let mut results: HashMap<&'static str, cua_brain::skydive::protocol::CommandResult> =
        HashMap::new();
    for kind in CommandKind::ALL {
        // Hangup and Finish halt all further delivery, so they run last.
        if matches!(kind, CommandKind::Hangup | CommandKind::Finish) {
            continue;
        }
        let batch_seq = match kind {
            CommandKind::Stop => 50,
            _ => 1,
        };
        let command = sample_command(kind);
        let item = ready(&format!("cmd_{}", kind.as_str()), batch_seq, command);
        let result = dispatcher.dispatch(&item, ExecutionEpoch(1));
        assert_eq!(
            result.status,
            CommandStatus::Succeeded,
            "kind {} failed: {result:?}",
            kind.as_str()
        );
        results.insert(kind.as_str(), result);
    }
    // Finish persists revision 3 then halts the dispatcher.
    let finish_result = dispatcher.dispatch(
        &ready("cmd_finish", 1, sample_command(CommandKind::Finish)),
        ExecutionEpoch(1),
    );
    assert_eq!(finish_result.status, CommandStatus::Succeeded);
    results.insert("finish", finish_result);
    // Hangup requires a non-halted dispatcher; verify it succeeds and halts too.
    let mut hangup_dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let hangup_result = hangup_dispatcher.dispatch(
        &ready("cmd_hangup", 51, sample_command(CommandKind::Hangup)),
        ExecutionEpoch(1),
    );
    assert_eq!(hangup_result.status, CommandStatus::Succeeded);
    assert!(hangup_dispatcher.is_halted());
    results.insert("hangup", hangup_result);
    assert_eq!(results.len(), 33);

    // Collect recorded E1 actions.
    let recorded = flatten_core_actions(&lock_arc(&actions));
    assert!(recorded
        .iter()
        .any(|action| matches!(action, CoreAction::Move { .. })));
    assert!(recorded.iter().any(|action| matches!(
        action,
        CoreAction::Click {
            button: MouseButton::Left,
            count: 1,
            ..
        }
    )));
    assert!(recorded
        .iter()
        .any(|action| matches!(action, CoreAction::Drag { .. })));
    assert!(recorded.iter().any(|action| matches!(
        action,
        CoreAction::Scroll { delta: -120, .. }
    )));
    assert!(recorded.iter().any(|action| matches!(
        action,
        CoreAction::Key { chord } if chord == &vec!["a".to_owned()]
    )));
    assert!(recorded.iter().any(|action| matches!(
        action,
        CoreAction::KeyDown { key } if key == "shift"
    )));
    assert!(recorded.iter().any(|action| matches!(
        action,
        CoreAction::Key { chord } if chord == &vec!["ctrl".to_owned(), "c".to_owned()]
    )));
    assert!(recorded.iter().any(|action| matches!(
        action,
        CoreAction::Text(text) if text == "hello"
    )));
    assert!(recorded.iter().any(|action| matches!(
        action,
        CoreAction::KeyUp { key } if key == "shift"
    )));
    assert!(recorded
        .iter()
        .any(|action| matches!(action, CoreAction::Inspect { target: None })));
    assert!(recorded
        .iter()
        .any(|action| matches!(action, CoreAction::ReleaseAll)));
    assert!(recorded
        .iter()
        .any(|action| matches!(action, CoreAction::WaitMs(120))));
    assert!(recorded
        .iter()
        .any(|action| matches!(action, CoreAction::WaitMs(50))));

    // Pacing + counters.
    assert_eq!(dispatcher.virtual_elapsed_ms(), 170);
    assert_eq!(dispatcher.inspect_request_count(), 1);
    assert_eq!(dispatcher.close_reason(), Some(CloseReason::ClientClosed));
    assert!(dispatcher.held_modifiers().is_empty());
    assert!(dispatcher.held_buttons().is_empty());
    let waits = dispatcher.take_guardian_waits();
    assert_eq!(waits.len(), 2);
    assert_eq!(waits[0].check_id, "chk_all");

    // Overlay: canvas list saw default + notes, then annotations.clear emptied.
    let canvas_list = results
        .get("canvas.list")
        .ok_or("missing canvas.list result")?;
    let output = canvas_list.output.as_ref().ok_or("canvas.list output missing")?;
    let canvases = output["canvases"]
        .as_array()
        .ok_or("canvas.list canvases missing")?;
    assert_eq!(canvases.len(), 2);
    assert_eq!(canvases[0]["id"], "default");
    assert_eq!(dispatcher.ink().annotation_count(), 0);
    assert_eq!(dispatcher.ink().canvases().len(), 2);

    // Confirm / cancel outputs.
    let confirm = results.get("confirm").ok_or("missing confirm result")?;
    assert_eq!(confirm.output, Some(json!({"review": "elapsed"})));
    let cancel = results
        .get("cancelConfirmation")
        .ok_or("missing cancelConfirmation result")?;
    assert_eq!(cancel.output, Some(json!({"review": "cancelled"})));

    // Task lifecycle: three sequential mutations -> revision 3.
    let guard = lock_arc(&store);
    let snapshot = guard.load_snapshot()?.ok_or("missing task snapshot")?;
    assert_eq!(snapshot.revision, 3);
    let tasks = guard.stored_tasks()?;
    assert_eq!(tasks.len(), 2);
    let task_1 = tasks
        .iter()
        .find(|task| task.id == "task_1")
        .ok_or("task_1 missing")?;
    assert_eq!(task_1.state, TaskState::Done);
    assert_eq!(task_1.title.as_deref(), Some("First task"));
    assert_eq!(task_1.reason.as_deref(), Some("completed"));
    let task_2 = tasks
        .iter()
        .find(|task| task.id == "task_2")
        .ok_or("task_2 missing")?;
    assert_eq!(task_2.state, TaskState::Done);
    drop(guard);
    let activate = results.get("activate").ok_or("missing activate result")?;
    assert_eq!(activate.output.as_ref().map(|o| o["state_revision"].clone()), Some(json!(1)));
    let dismiss = results.get("dismiss").ok_or("missing dismiss result")?;
    assert_eq!(dismiss.output.as_ref().map(|o| o["state_revision"].clone()), Some(json!(2)));
    let finish = results.get("finish").ok_or("missing finish result")?;
    assert_eq!(finish.output.as_ref().map(|o| o["state_revision"].clone()), Some(json!(3)));

    // Results JSON serializes with held_modifiers.
    let serialized = build_command_results_json(
        &[results
            .get("move")
            .ok_or("missing move result")?
            .clone()],
        &dispatcher.held_modifiers(),
    );
    let parsed: Value = serde_json::from_str(&serialized)?;
    assert_eq!(parsed["type"], "computer.command.results");
    assert_eq!(parsed["results"][0]["command_id"], "cmd_move");
    Ok(())
}

#[test]
fn dispatcher_stop_batch_hud_dodge_and_canvas_cap() -> Result<(), Box<dyn std::error::Error>> {
    /// Moves its card off the target and notes how many inputs were sent before.
    struct DodgingHud {
        card: Rect,
        actions: Arc<Mutex<Vec<CoreAction>>>,
        dodges: Arc<Mutex<Vec<usize>>>,
    }
    impl ActionGuardSink for DodgingHud {
        fn before_pointer_action(&mut self, x: i32, y: i32) -> Result<(), String> {
            if self.card.contains(x, y) {
                self.card.x = if self.card.x == 0 { 900 } else { 0 };
                lock_arc(&self.dodges).push(lock_arc(&self.actions).len());
            }
            Ok(())
        }
        fn before_keyboard_action(&mut self) -> Result<(), String> {
            Ok(())
        }
    }
    let actions = Arc::new(Mutex::new(Vec::new()));
    let dodges = Arc::new(Mutex::new(Vec::new()));
    let mut dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    )
    .with_action_guard(Box::new(DodgingHud {
        card: Rect {
            x: 900,
            y: 500,
            width: 300,
            height: 200,
        },
        actions: Arc::clone(&actions),
        dodges: Arc::clone(&dodges),
    }));
    let epoch = ExecutionEpoch(1);

    // Frame (700,400) on 1280x720 maps to desktop (1050, 600), under the HUD.
    // Captures do not show the HUD, so the click belongs to the application below.
    let under_hud = dispatcher.dispatch(
        &ready("cmd_hud", 1, json!({"type": "click", "x": 700, "y": 400})),
        epoch,
    );
    assert_eq!(under_hud.status, CommandStatus::Succeeded, "{under_hud:?}");
    assert!(matches!(
        &flatten_core_actions(&lock_arc(&actions))[..],
        [CoreAction::Click { .. }]
    ));
    assert_eq!(*lock_arc(&dodges), [0], "the HUD moves before the click");

    // A click clear of the HUD succeeds too.
    let ok = dispatcher.dispatch(
        &ready("cmd_ok", 1, json!({"type": "click", "x": 10, "y": 10})),
        epoch,
    );
    assert_eq!(ok.status, CommandStatus::Succeeded);

    // Stop marks its batch stopped without closing the session.
    let stopped = dispatcher.dispatch(&ready("cmd_stop", 50, json!({"type": "stop"})), epoch);
    assert_eq!(stopped.status, CommandStatus::Succeeded);
    assert_eq!(dispatcher.close_reason(), None);
    let skipped = dispatcher.dispatch(
        &ready("cmd_after_stop", 50, json!({"type": "move", "x": 1, "y": 1})),
        epoch,
    );
    assert_eq!(skipped.status, CommandStatus::Skipped);
    assert_eq!(skipped.code.as_deref(), Some("batch_stopped"));
    let other_batch = dispatcher.dispatch(
        &ready("cmd_other_batch", 51, json!({"type": "move", "x": 1, "y": 1})),
        epoch,
    );
    assert_eq!(other_batch.status, CommandStatus::Succeeded);

    // Canvas cap: default canvas + 31 created = 32; the 33rd is rejected.
    for index in 0..31 {
        let created = dispatcher.dispatch(
            &ready(
                &format!("cmd_canvas_{index}"),
                1,
                json!({"type": "canvas", "action": "create", "canvas_id": format!("canvas_{index}"), "title": format!("Canvas {index}")}),
            ),
            epoch,
        );
        assert_eq!(
            created.status,
            CommandStatus::Succeeded,
            "canvas {index} create failed: {created:?}"
        );
    }
    assert_eq!(dispatcher.ink().canvases().len(), 32);
    let overflow = dispatcher.dispatch(
        &ready(
            "cmd_canvas_32",
            1,
            json!({"type": "canvas", "action": "create", "canvas_id": "canvas_32", "title": "Overflow"}),
        ),
        epoch,
    );
    assert_eq!(overflow.status, CommandStatus::Failed);
    assert_eq!(overflow.code.as_deref(), Some("canvas_list_overflow"));
    assert_eq!(
        overflow.message.as_deref(),
        Some("Canvas list exceeds 32 entries.")
    );
    let list = dispatcher.dispatch(&ready("cmd_list", 1, json!({"type": "canvas.list"})), epoch);
    assert_eq!(list.status, CommandStatus::Succeeded);
    let canvases = list
        .output
        .as_ref()
        .and_then(|output| output["canvases"].as_array())
        .ok_or("canvas list output missing")?;
    assert_eq!(canvases.len(), 32);

    // Unknown command types fail with invalid_command and are not executed.
    let invalid = dispatcher.dispatch(
        &ready("cmd_bad", 1, json!({"type": "definitely_not_a_command"})),
        epoch,
    );
    assert_eq!(invalid.status, CommandStatus::Failed);
    assert_eq!(invalid.code.as_deref(), Some("invalid_command"));
    assert!(invalid
        .message
        .as_deref()
        .is_some_and(|message| message.starts_with("Invalid Skydive command:")));
    Ok(())
}

#[test]
fn dispatcher_emergency_stop_mid_drag_releases_in_place() -> Result<(), Box<dyn std::error::Error>> {
    let actions = Arc::new(Mutex::new(Vec::new()));
    let mut dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions).interrupting_drag()),
        Box::new(AutoElapsedConfirmation),
    );
    let epoch = dispatcher.epoch();
    assert_eq!(epoch, ExecutionEpoch(1));

    let hold = dispatcher.dispatch(&ready("cmd_hold", 1, json!({"type": "hold", "key": "ctrl"})), epoch);
    assert_eq!(hold.status, CommandStatus::Succeeded);
    assert_eq!(dispatcher.held_modifiers(), vec!["ctrl".to_owned()]);

    let drag = dispatcher.dispatch(
        &ready(
            "cmd_drag",
            1,
            json!({"type": "drag", "from": {"x": 100, "y": 100}, "to": {"x": 500, "y": 400}}),
        ),
        epoch,
    );
    assert_eq!(drag.status, CommandStatus::Interrupted);
    assert!(drag
        .message
        .as_deref()
        .is_some_and(|message| message.contains("may have partially executed")));
    // OpenDive batch fail-fast immediately releases held inputs in place when
    // drag is interrupted, never leaving a button or modifier stuck down.
    let after_drag_actions = lock_arc(&actions).clone();
    assert!(after_drag_actions
        .iter()
        .any(|action| matches!(action, CoreAction::KeyUp { key } if key == "ctrl")));
    assert!(after_drag_actions.iter().any(|action| matches!(
        action,
        CoreAction::MouseUp {
            target: None,
            button: MouseButton::Left
        }
    )));
    assert!(dispatcher.held_modifiers().is_empty());
    assert!(dispatcher.held_buttons().is_empty());

    let count_before = lock_arc(&actions).len();
    let receipts = dispatcher.emergency_stop();
    assert!(!receipts.is_empty());
    assert_eq!(dispatcher.epoch(), ExecutionEpoch(2));
    assert!(dispatcher.is_latched());
    assert!(dispatcher.held_modifiers().is_empty());
    assert!(dispatcher.held_buttons().is_empty());

    let recorded = lock_arc(&actions);
    let stop_actions = &recorded[count_before..];
    assert!(!stop_actions.is_empty());
    for action in stop_actions {
        assert!(
            matches!(
                action,
                CoreAction::KeyUp { .. }
                    | CoreAction::MouseUp { .. }
                    | CoreAction::ReleaseAll
            ),
            "emergency stop emitted a non-release action: {action:?}"
        );
    }
    assert!(stop_actions
        .iter()
        .any(|action| matches!(action, CoreAction::ReleaseAll)));
    drop(recorded);

    // While latched, all commands are rejected with emergency_stop.
    let latched_old = dispatcher.dispatch(&ready("cmd_latched_old", 1, json!({"type": "move", "x": 10, "y": 10})), epoch);
    assert_eq!(latched_old.status, CommandStatus::Interrupted);
    assert_eq!(latched_old.code.as_deref(), Some("emergency_stop"));
    let latched_new = dispatcher.dispatch(
        &ready("cmd_latched_new", 1, json!({"type": "move", "x": 10, "y": 10})),
        dispatcher.epoch(),
    );
    assert_eq!(latched_new.status, CommandStatus::Interrupted);
    assert_eq!(latched_new.code.as_deref(), Some("emergency_stop"));

    // Resuming requires a strictly newer epoch; older epochs are stale.
    assert!(!dispatcher.resume_with_epoch(ExecutionEpoch(2)));
    assert!(dispatcher.resume_with_epoch(ExecutionEpoch(3)));
    assert!(!dispatcher.is_latched());
    let stale = dispatcher.dispatch(
        &ready("cmd_stale", 1, json!({"type": "move", "x": 10, "y": 10})),
        ExecutionEpoch(2),
    );
    assert_eq!(stale.status, CommandStatus::Interrupted);
    assert_eq!(stale.code.as_deref(), Some("stale_epoch"));
    let resumed = dispatcher.dispatch(
        &ready("cmd_resumed", 1, json!({"type": "move", "x": 10, "y": 10})),
        ExecutionEpoch(3),
    );
    assert_eq!(resumed.status, CommandStatus::Succeeded);
    Ok(())
}

#[test]
fn state_store_conflicts_and_dpapi_reservation() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("skydive_state.sqlite");
    let mut store = SkydiveStateStore::open(&path)?;
    assert_eq!(store.schema_version()?, 4);
    let tables = store.table_names()?;
    for expected in [
        "state",
        "tasks",
        "history_session",
        "history_items",
        "rtc_reservation",
    ] {
        assert!(
            tables.iter().any(|table| table == expected),
            "missing table {expected} in {tables:?}"
        );
    }

    // Revision conflict and duplicate update_id conflict.
    let mutation = TaskStateMutation {
        update_id: "upd_1".to_owned(),
        base_revision: 0,
        origin_event_id: None,
        next_task_id: None,
        upsert_tasks: vec![TaskStateTask::new("task_a", TaskState::Active)],
        delete_task_ids: Vec::new(),
    };
    let snapshot = store.apply_mutation(&mutation)?;
    assert_eq!(snapshot.revision, 1);
    let duplicate = store
        .apply_mutation(&mutation)
        .err()
        .ok_or("expected duplicate update conflict")?;
    assert_eq!(duplicate.code(), Some("task_state_conflict"));
    assert!(duplicate.to_string().contains("task_state_conflict"));
    let mut stale = mutation.clone();
    stale.update_id = "upd_2".to_owned();
    stale.base_revision = 0;
    let conflict = store
        .apply_mutation(&stale)
        .err()
        .ok_or("expected revision conflict")?;
    assert_eq!(conflict.code(), Some("revision_conflict"));
    assert!(conflict.to_string().contains("revision_conflict"));
    match conflict {
        StateStoreError::RevisionConflict {
            base_revision,
            current_revision,
        } => {
            assert_eq!(base_revision, 0);
            assert_eq!(current_revision, 1);
        }
        other => return Err(format!("unexpected error variant: {other:?}").into()),
    }

    // The RTC reservation round-trips; on Windows, DPAPI seals it.
    let payload = b"skydive-reservation-secret-token-0123456789";
    store.store_rtc_reservation("res_1", payload)?;
    let (id, raw) = store
        .raw_rtc_reservation()?
        .ok_or("missing rtc_reservation row")?;
    assert_eq!(id, "res_1");
    assert_ne!(raw.as_slice(), payload.as_slice());
    assert!(
        !cfg!(windows) || !raw.windows(payload.len()).any(|window| window == payload),
        "reservation payload stored in plaintext"
    );
    let loaded = store
        .load_rtc_reservation()?
        .ok_or("missing sealed reservation")?;
    assert_eq!(loaded.id, "res_1");
    assert_eq!(loaded.payload, payload);
    store.clear_rtc_reservation()?;
    assert!(store.load_rtc_reservation()?.is_none());
    Ok(())
}

#[test]
fn audio_sample_count_and_transport_helpers() {
    use cua_brain::skydive::transport::official_dll::is_valid_audio_sample_count;
    assert!(!is_valid_audio_sample_count(0));
    assert!(!is_valid_audio_sample_count(480));
    assert!(!is_valid_audio_sample_count(959));
    assert!(is_valid_audio_sample_count(960));
    assert!(is_valid_audio_sample_count(1920));
    assert!(is_valid_audio_sample_count(9600));
    assert!(!is_valid_audio_sample_count(10560));
    assert!(!is_valid_audio_sample_count(961));
    assert_eq!(VideoPixelFormat::Rgb24.payload_len(4, 2).ok(), Some(24));
    assert_eq!(VideoPixelFormat::I420.payload_len(4, 2).ok(), Some(12));
    assert!(VideoPixelFormat::I420.payload_len(3, 2).is_err());
    assert_eq!(VideoPixelFormat::from_tag(1), Some(VideoPixelFormat::Rgb24));
    assert_eq!(VideoPixelFormat::from_tag(2), Some(VideoPixelFormat::I420));
    assert_eq!(VideoPixelFormat::from_tag(9), None);
    assert_eq!(RtcTrackSelection::NativeRust, RtcTrackSelection::NativeRust);
}

// ---------------------------------------------------------------------------
// R1 regressions: verbatim upstream diagnostics (while SecretString itself
// stays masked), B22-04 stop/hold/cleanup, elapsed credit, interruptible waits,
// B22-03/06 wiring.
// ---------------------------------------------------------------------------

fn assert_preserves_diagnostic(
    err: &CprError,
    expected_fragment: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let display = err.to_string();
    assert!(
        display.contains(expected_fragment),
        "Display dropped diagnostic fragment `{expected_fragment}`: {display}"
    );
    assert!(
        !display.contains("[REDACTED]"),
        "Display mechanically redacted diagnostic: {display}"
    );
    Ok(())
}

#[tokio::test]
async fn cpr_error_paths_preserve_upstream_diagnostics_verbatim()
-> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    let sentinel = "cpr-synthetic-sentinel-9f3a2b7c4d5e6f70";
    let config = CprClientConfig::new(sentinel).with_base_url(&base);
    assert!(!format!("{config:?}").contains(sentinel));
    let mut client = CprHttpClient::new(config)?;
    client.set_p1_timeout(Duration::from_secs(5));
    let bearer_echo = format!(
        "Incorrect API key provided: {sentinel} (Authorization: Bearer {sentinel})"
    );

    // P1 401 JSON error.message preserved verbatim.
    set_realtime(
        &state,
        MockResponse::json(401, json!({"error":{"code":"invalid_api_key","message": bearer_echo}})),
    );
    let err = client
        .post_realtime_sd(&valid_offer_body())
        .await
        .err()
        .ok_or("expected P1 401")?;
    assert_eq!(err.status(), Some(401));
    assert_eq!(err.code(), Some("invalid_api_key"));
    assert_preserves_diagnostic(&err, &bearer_echo)?;

    // P1 401 JSON custom error.code preserved verbatim without whitelist rewriting.
    set_realtime(
        &state,
        MockResponse::json(
            401,
            json!({"error":{"code": sentinel, "message": format!("Bearer {sentinel}")}}),
        ),
    );
    let err = client
        .post_realtime_sd(&valid_offer_body())
        .await
        .err()
        .ok_or("expected P1 code 401")?;
    assert_eq!(err.status(), Some(401));
    assert_eq!(err.code(), Some(sentinel));
    assert_preserves_diagnostic(&err, &format!("Bearer {sentinel}"))?;

    // P1 502 non-JSON body preserved verbatim.
    let p1_raw = format!("upstream died Bearer {sentinel} token={sentinel}");
    set_realtime(&state, MockResponse::raw(502, p1_raw.clone()));
    let err = client
        .post_realtime_sd(&valid_offer_body())
        .await
        .err()
        .ok_or("expected P1 502")?;
    assert_eq!(err.status(), Some(502));
    assert_eq!(err.code(), Some("invalid_upstream_response"));
    assert_preserves_diagnostic(&err, &p1_raw)?;

    // P2 401 JSON + 502 non-JSON preserved verbatim.
    set_primary(
        &state,
        MockResponse::json(401, json!({"error":{"code":"invalid_api_key","message": bearer_echo}})),
    );
    let err = client.fetch_primary_dot().await.err().ok_or("expected P2 401")?;
    assert_eq!(err.status(), Some(401));
    assert_eq!(err.code(), Some("invalid_api_key"));
    assert_preserves_diagnostic(&err, &bearer_echo)?;
    let p2_raw = format!("gateway echo {sentinel}");
    set_primary(&state, MockResponse::raw(502, p2_raw.clone()));
    let err = client.fetch_primary_dot().await.err().ok_or("expected P2 502")?;
    assert_eq!(err.status(), Some(502));
    assert_eq!(err.code(), Some("unavailable"));
    assert_preserves_diagnostic(&err, &p2_raw)?;

    // P3 401 JSON + 502 non-JSON preserved verbatim.
    set_wham(
        &state,
        MockResponse::json(401, json!({"error":{"code":"invalid_api_key","message": bearer_echo}})),
    );
    let err = client.fetch_wham_usage().await.err().ok_or("expected P3 401")?;
    assert_eq!(err.status(), Some(401));
    assert_eq!(err.code(), Some("invalid_api_key"));
    assert_preserves_diagnostic(&err, &bearer_echo)?;
    let p3_raw = format!("bad gateway Bearer {sentinel}");
    set_wham(&state, MockResponse::raw(502, p3_raw.clone()));
    let err = client.fetch_wham_usage().await.err().ok_or("expected P3 502")?;
    assert_eq!(err.status(), Some(502));
    assert_eq!(err.code(), Some("unavailable"));
    assert_preserves_diagnostic(&err, &p3_raw)?;

    // P4 401 JSON + 502 non-JSON preserved verbatim.
    let feedback = FeedbackRequest::new(FeedbackCause::ThumbsUp, "ok", false, json!({"id":"rtc_1"}))?;
    set_feedback(
        &state,
        MockResponse::json(401, json!({"error":{"code":"invalid_api_key","message": bearer_echo}})),
    );
    let err = client.submit_feedback(&feedback).await.err().ok_or("expected P4 401")?;
    assert_eq!(err.status(), Some(401));
    assert_eq!(err.code(), Some("invalid_api_key"));
    assert_preserves_diagnostic(&err, &bearer_echo)?;
    let p4_raw = format!("upstream non json Authorization: Bearer {sentinel}");
    set_feedback(&state, MockResponse::raw(502, p4_raw.clone()));
    let err = client.submit_feedback(&feedback).await.err().ok_or("expected P4 502")?;
    assert_eq!(err.status(), Some(502));
    assert_eq!(err.code(), Some("unavailable"));
    assert_preserves_diagnostic(&err, &p4_raw)?;
    handle.abort();
    Ok(())
}

struct FailingReleaseSink {
    actions: Arc<Mutex<Vec<CoreAction>>>,
    fail_key_release: bool,
    fail_release_all: bool,
}

impl E1ControlSink for FailingReleaseSink {
    fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
        lock_arc(&self.actions).push(action.clone());
        let failed = (self.fail_key_release && matches!(action, CoreAction::KeyUp { .. }))
            || (self.fail_release_all && matches!(action, CoreAction::ReleaseAll));
        E1ActionReceipt {
            epoch,
            status: if failed {
                E1ActionStatus::Failed
            } else {
                E1ActionStatus::Succeeded
            },
            code: failed.then(|| "e1_release_failed".to_owned()),
            detail: None,
            output: None,
            held_modifiers: Vec::new(),
        }
    }
}

#[test]
fn dispatcher_hold_delivers_mousedown_and_failed_cleanup_is_not_success()
-> Result<(), Box<dyn std::error::Error>> {
    // 1) hold(button=left) must call the E1 sink at least once.
    let actions = Arc::new(Mutex::new(Vec::new()));
    let mut disp = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let epoch = disp.epoch();
    let hold = disp.dispatch(
        &ready("c_mouse_hold", 1, json!({"type":"hold","button":"left","x":100,"y":120})),
        epoch,
    );
    assert_eq!(hold.status, CommandStatus::Succeeded);
    assert!(
        lock_arc(&actions)
            .iter()
            .any(|action| matches!(action, CoreAction::MouseDown { button: MouseButton::Left, .. })),
        "hold(button=left) must deliver MouseDown to the sink"
    );
    assert!(disp.held_buttons().contains(&MouseButton::Left));
    let release = disp.dispatch(&ready("c_mouse_release", 1, json!({"type":"release","button":"left"})), epoch);
    assert_eq!(release.status, CommandStatus::Succeeded);
    assert!(
        lock_arc(&actions)
            .iter()
            .any(|action| matches!(action, CoreAction::MouseUp { target: None, button: MouseButton::Left })),
        "release(button=left) must deliver in-place MouseUp"
    );
    assert!(disp.held_buttons().is_empty());

    // 2) hold(ctrl) then stop with failing KeyRelease/ReleaseAll keeps ledger and fails.
    let failing_actions = Arc::new(Mutex::new(Vec::new()));
    let mut failing = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(FailingReleaseSink {
            actions: Arc::clone(&failing_actions),
            fail_key_release: true,
            fail_release_all: true,
        }),
        Box::new(AutoElapsedConfirmation),
    );
    let epoch = failing.epoch();
    let hold_ctrl = failing.dispatch(&ready("c_hold_ctrl", 1, json!({"type":"hold","key":"ctrl"})), epoch);
    assert_eq!(hold_ctrl.status, CommandStatus::Succeeded);
    assert_eq!(failing.held_modifiers(), vec!["ctrl".to_owned()]);
    let stop = failing.dispatch(&ready("c_stop_fail", 1, json!({"type":"stop"})), epoch);
    assert_ne!(stop.status, CommandStatus::Succeeded, "failed cleanup must not report success");
    assert_eq!(stop.status, CommandStatus::Failed);
    assert_eq!(failing.held_modifiers(), vec!["ctrl".to_owned()], "failed KeyRelease must keep ctrl held");

    // 3) hangup blocks the rest of its batch with zero extra sink deliveries.
    let hang_actions = Arc::new(Mutex::new(Vec::new()));
    let mut hang_disp = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&hang_actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let epoch = hang_disp.epoch();
    let hangup = hang_disp.dispatch(&ready("c_hang", 7, json!({"type":"hangup"})), epoch);
    assert_eq!(hangup.status, CommandStatus::Succeeded);
    assert!(hang_disp.is_halted());
    let count_after_hang = lock_arc(&hang_actions).len();
    let t1 = hang_disp.dispatch(&ready("c_t1", 7, json!({"type":"text","text":"a"})), epoch);
    let t2 = hang_disp.dispatch(&ready("c_t2", 7, json!({"type":"text","text":"b"})), epoch);
    assert_eq!(t1.status, CommandStatus::Skipped);
    assert_eq!(t2.status, CommandStatus::Skipped);
    assert_eq!(lock_arc(&hang_actions).len(), count_after_hang, "hangup must block residual batch items");
    assert!(!flatten_core_actions(&lock_arc(&hang_actions))
        .iter()
        .any(|action| matches!(action, CoreAction::Text(_))));
    // Any later batch is also halted.
    let later = hang_disp.dispatch(&ready("c_later", 8, json!({"type":"move","x":1,"y":1})), epoch);
    assert_eq!(later.status, CommandStatus::Skipped);

    // 4) implicit batch_seq 0 stop blocks residual batch items with zero sink calls.
    let zero_actions = Arc::new(Mutex::new(Vec::new()));
    let mut zero_disp = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&zero_actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let epoch = zero_disp.epoch();
    let stop0 = zero_disp.dispatch(&ready("c_stop0", 0, json!({"type":"stop"})), epoch);
    assert_eq!(stop0.status, CommandStatus::Succeeded);
    let count_after_stop = lock_arc(&zero_actions).len();
    let z1 = zero_disp.dispatch(&ready("c_z1", 0, json!({"type":"text","text":"a"})), epoch);
    let z2 = zero_disp.dispatch(&ready("c_z2", 0, json!({"type":"text","text":"b"})), epoch);
    assert_eq!(z1.status, CommandStatus::Skipped);
    assert_eq!(z1.code.as_deref(), Some("batch_stopped"));
    assert_eq!(z2.status, CommandStatus::Skipped);
    assert_eq!(lock_arc(&zero_actions).len(), count_after_stop);
    // finish_batch clears the implicit unsequenced stop marker so a later
    // independent unsequenced batch executes normally.
    zero_disp.finish_batch();
    let recovered = zero_disp.dispatch(
        &ready("c_recovered", 0, json!({"type":"move","x":1,"y":1})),
        epoch,
    );
    assert_eq!(recovered.status, CommandStatus::Succeeded);
    Ok(())
}

#[test]
fn dispatcher_elapsed_credit_and_interruptible_real_sleep()
-> Result<(), Box<dyn std::error::Error>> {
    let actions = Arc::new(Mutex::new(Vec::new()));
    let mut credited = SkydiveDispatcher::new(
        DispatcherConfig::new(1280, 720, desktop_bounds()),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let epoch = credited.epoch();
    let _ = credited.dispatch(&ready("m0", 1, json!({"type":"move","x":10,"y":10})), epoch);
    std::thread::sleep(Duration::from_millis(140));
    let start = Instant::now();
    let slept = credited.dispatch(&ready("s1", 1, json!({"type":"sleep","ms":180})), epoch);
    let elapsed = start.elapsed();
    assert_eq!(slept.status, CommandStatus::Succeeded);
    assert!(
        elapsed < Duration::from_millis(140),
        "elapsed_credit did not deduct prior delay: {elapsed:?}"
    );
    // Saturation: a longer elapsed gap makes a short sleep return immediately.
    std::thread::sleep(Duration::from_millis(90));
    let start = Instant::now();
    let saturated = credited.dispatch(&ready("s2", 1, json!({"type":"sleep","ms":20})), epoch);
    assert_eq!(saturated.status, CommandStatus::Succeeded);
    assert!(
        start.elapsed() < Duration::from_millis(40),
        "saturated elapsed credit should skip sleep: {:?}",
        start.elapsed()
    );

    // elapsed_credit=false sleeps the requested duration.
    let mut uncredited = SkydiveDispatcher::new(
        DispatcherConfig::new(1280, 720, desktop_bounds()).with_elapsed_credit(false),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let epoch = uncredited.epoch();
    let _ = uncredited.dispatch(&ready("m0", 1, json!({"type":"move","x":10,"y":10})), epoch);
    std::thread::sleep(Duration::from_millis(90));
    let start = Instant::now();
    let r = uncredited.dispatch(&ready("s1", 1, json!({"type":"sleep","ms":80})), epoch);
    assert_eq!(r.status, CommandStatus::Succeeded);
    assert!(
        start.elapsed() >= Duration::from_millis(60),
        "uncredited sleep returned too early: {:?}",
        start.elapsed()
    );

    // Real sleep/wait abort promptly when the shared interrupt flag is set.
    let mut real = SkydiveDispatcher::new(
        DispatcherConfig::new(1280, 720, desktop_bounds()).with_elapsed_credit(false),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let epoch = real.epoch();
    let flag = real.interrupt_flag();
    let sleeper_flag = Arc::clone(&flag);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        sleeper_flag.store(true, Ordering::SeqCst);
    });
    let start = Instant::now();
    let interrupted = real.dispatch(&ready("sleep_int", 1, json!({"type":"sleep","ms":5000})), epoch);
    let elapsed = start.elapsed();
    let _ = handle.join();
    assert_eq!(interrupted.status, CommandStatus::Interrupted);
    assert_eq!(interrupted.code.as_deref(), Some("interrupted"));
    assert!(
        elapsed < Duration::from_millis(800),
        "sleep did not interrupt promptly: {elapsed:?}"
    );

    flag.store(false, Ordering::SeqCst);
    let wait_flag = Arc::clone(&flag);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        wait_flag.store(true, Ordering::SeqCst);
    });
    let start = Instant::now();
    let waited = real.dispatch(&ready("wait_int", 1, json!({"type":"wait","ms":5000})), epoch);
    let elapsed = start.elapsed();
    let _ = handle.join();
    assert_eq!(waited.status, CommandStatus::Interrupted);
    assert!(
        elapsed < Duration::from_millis(800),
        "wait did not interrupt promptly: {elapsed:?}"
    );
    Ok(())
}

struct TestOverlaySink {
    fail: Arc<AtomicBool>,
    recorded: Arc<Mutex<Vec<String>>>,
}

impl OverlayRenderSink for TestOverlaySink {
    fn apply_overlay(&mut self, _ink: &Ink, raw_command: &Value) -> Result<(), String> {
        if self.fail.load(Ordering::SeqCst) {
            return Err("hud render failed".to_owned());
        }
        let kind = raw_command
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        lock_arc(&self.recorded).push(format!("apply:{kind}"));
        Ok(())
    }

    fn clear_annotations(&mut self) -> Result<(), String> {
        if self.fail.load(Ordering::SeqCst) {
            return Err("hud clear failed".to_owned());
        }
        lock_arc(&self.recorded).push("clear".to_owned());
        Ok(())
    }
}

struct TestGuard {
    block_pointer: Arc<AtomicBool>,
    block_keyboard: Arc<AtomicBool>,
}

impl ActionGuardSink for TestGuard {
    fn before_pointer_action(&mut self, _x: i32, _y: i32) -> Result<(), String> {
        if self.block_pointer.load(Ordering::SeqCst) {
            Err("hud occludes pointer target".to_owned())
        } else {
            Ok(())
        }
    }

    fn before_keyboard_action(&mut self) -> Result<(), String> {
        if self.block_keyboard.load(Ordering::SeqCst) {
            Err("hud owns keyboard focus".to_owned())
        } else {
            Ok(())
        }
    }
}

#[test]
fn dispatcher_overlay_guard_confirmation_and_task_store_fail_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let actions = Arc::new(Mutex::new(Vec::new()));
    let overlay_fail = Arc::new(AtomicBool::new(false));
    let overlay_recorded = Arc::new(Mutex::new(Vec::new()));
    let block_pointer = Arc::new(AtomicBool::new(false));
    let block_keyboard = Arc::new(AtomicBool::new(false));
    let mut disp = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(FailClosedConfirmation),
    )
    .with_overlay_sink(Box::new(TestOverlaySink {
        fail: Arc::clone(&overlay_fail),
        recorded: Arc::clone(&overlay_recorded),
    }))
    .with_action_guard(Box::new(TestGuard {
        block_pointer: Arc::clone(&block_pointer),
        block_keyboard: Arc::clone(&block_keyboard),
    }));
    let epoch = disp.epoch();

    // Task lifecycle without a state store fails instead of pretending success.
    let task = disp.dispatch(&ready("t_activate", 1, json!({"type":"activate","task_id":"task_x"})), epoch);
    assert_eq!(task.status, CommandStatus::Failed);
    assert_eq!(task.code.as_deref(), Some("state_store_unavailable"));

    // Failing HUD renderer surfaces CommandStatus::Failed.
    overlay_fail.store(true, Ordering::SeqCst);
    let label_fail = disp.dispatch(
        &ready("o_label_fail", 1, json!({"type":"label","at":{"x":20,"y":30},"text":"hi","style":{"color":"red"}})),
        epoch,
    );
    assert_eq!(label_fail.status, CommandStatus::Failed);
    assert_eq!(label_fail.code.as_deref(), Some("overlay_render_failed"));
    overlay_fail.store(false, Ordering::SeqCst);
    let label_ok = disp.dispatch(
        &ready("o_label_ok", 1, json!({"type":"label","at":{"x":20,"y":30},"text":"hi","style":{"color":"red"}})),
        epoch,
    );
    assert_eq!(label_ok.status, CommandStatus::Succeeded);
    assert!(lock_arc(&overlay_recorded).iter().any(|entry| entry.starts_with("apply:")));
    let clear = disp.dispatch(&ready("o_clear", 1, json!({"type":"annotations.clear"})), epoch);
    assert_eq!(clear.status, CommandStatus::Succeeded);
    assert!(lock_arc(&overlay_recorded).iter().any(|entry| entry == "clear"));
    assert_eq!(disp.ink().annotation_count(), 0);

    // FailClosedConfirmation never fabricates review=elapsed. Use an isolated
    // batch_seq so the confirmation fence only covers that batch.
    let confirm = disp.dispatch(
        &ready("c_confirm", 99, json!({"type":"confirm","check_id":"chk_x","title":"T","message":"M"})),
        epoch,
    );
    assert_eq!(confirm.status, CommandStatus::Failed);
    assert_eq!(confirm.code.as_deref(), Some("confirmation_unavailable"));
    assert!(confirm.output.is_none());
    let cancel = disp.dispatch(&ready("c_cancel", 1, json!({"type":"cancelConfirmation","check_id":"chk_x"})), epoch);
    assert_eq!(cancel.status, CommandStatus::Succeeded);
    assert_eq!(cancel.output, Some(json!({"review":"cancelled"})));

    // ActionGuard blocks pointer and keyboard/text paths before E1.
    let before = lock_arc(&actions).len();
    block_pointer.store(true, Ordering::SeqCst);
    for (id, cmd) in [
        ("g_click", json!({"type":"click","x":100,"y":100})),
        ("g_move", json!({"type":"move","x":100,"y":100})),
        ("g_drag", json!({"type":"drag","from":{"x":10,"y":10},"to":{"x":50,"y":50}})),
        ("g_mousehold", json!({"type":"hold","button":"left"})),
    ] {
        let r = disp.dispatch(&ready(id, 1, cmd), epoch);
        assert_eq!(r.status, CommandStatus::Failed, "{id}: {r:?}");
        assert_eq!(r.code.as_deref(), Some("action_guard_blocked"));
    }
    assert_eq!(lock_arc(&actions).len(), before);
    block_pointer.store(false, Ordering::SeqCst);
    block_keyboard.store(true, Ordering::SeqCst);
    for (id, cmd) in [
        ("g_text", json!({"type":"text","text":"hello"})),
        ("g_press", json!({"type":"press","key":"a"})),
        ("g_hotkey", json!({"type":"hotkey","keys":["ctrl","c"]})),
        ("g_keyhold", json!({"type":"hold","key":"shift"})),
    ] {
        let r = disp.dispatch(&ready(id, 1, cmd), epoch);
        assert_eq!(r.status, CommandStatus::Failed, "{id}: {r:?}");
        assert_eq!(r.code.as_deref(), Some("action_guard_blocked"));
    }
    assert_eq!(lock_arc(&actions).len(), before);
    block_keyboard.store(false, Ordering::SeqCst);

    // task.finish with a store persists and halts further delivery.
    let store = Arc::new(Mutex::new(SkydiveStateStore::open_in_memory()?));
    let mut stored = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    )
    .with_state_store(Arc::clone(&store));
    let epoch = stored.epoch();
    let activate = stored.dispatch(&ready("t_act", 1, json!({"type":"activate","task_id":"task_y"})), epoch);
    assert_eq!(activate.status, CommandStatus::Succeeded);
    let finish = stored.dispatch(&ready("t_fin", 1, json!({"type":"finish","task_id":"task_y"})), epoch);
    assert_eq!(finish.status, CommandStatus::Succeeded);
    assert!(stored.is_halted());
    let after_finish = stored.dispatch(&ready("t_after", 1, json!({"type":"move","x":1,"y":1})), epoch);
    assert_eq!(after_finish.status, CommandStatus::Skipped);
    Ok(())
}

struct SharedMockTransport(Arc<MockTransport>);

impl SkydiveRtcTransport for SharedMockTransport {
    fn selection(&self) -> RtcTrackSelection {
        self.0.selection()
    }
    fn create_offer(&self) -> TransportFuture<'_, String> {
        self.0.create_offer()
    }
    fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()> {
        self.0.set_answer(sdp)
    }
    fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
        self.0.send_event(json)
    }
    fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
        self.0.recv_event()
    }
    fn push_video_rgb_or_i420(
        &self,
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: Vec<u8>,
    ) -> TransportFuture<'_, ()> {
        self.0.push_video_rgb_or_i420(format, width, height, data)
    }
    fn push_audio_pcm16(&self, samples: Vec<i16>) -> TransportFuture<'_, ()> {
        self.0.push_audio_pcm16(samples)
    }
    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        self.0.request_keyframe()
    }
    fn stats(&self) -> TransportFuture<'_, TransportStats> {
        self.0.stats()
    }
    fn close(&self) -> TransportFuture<'_, ()> {
        self.0.close()
    }
}

#[tokio::test]
async fn skydive_client_wires_media_echo_safety_memory_and_limits()
-> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    // P1 echoed media mode mismatch fails closed before set_answer.
    set_realtime(
        &state,
        MockResponse::json(201, answer_json("rtc_mismatch"))
            .with_header("x-cpr-skydive-media-mode", "cpr_relay"),
    );
    let http = test_client(&base, SkydiveMediaMode::Direct)?;
    let actions = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let transport = Arc::new(MockTransport::new("v=0\r\noffer-sdp\r\n", Vec::new()));
    let mut client = SkydiveClient::new(
        http,
        Box::new(SharedMockTransport(Arc::clone(&transport))),
        dispatcher,
    );
    let request = BootstrapRequest::new("sd-fast")
        .with_primary_dot_lookup(false)
        .with_session_created_timeout(Duration::from_secs(1));
    let err = client.connect(&request).await.err().ok_or("expected media mode mismatch")?;
    assert!(matches!(err, SkydiveError::MediaModeMismatch { .. }), "got {err:?}");
    assert!(transport.answers().is_empty(), "mismatch must fail before set_answer");
    assert!(transport.is_closed(), "mismatch must close the transport");

    // Fresh client for direct event processing.
    let http2 = test_client(&base, SkydiveMediaMode::Direct)?;
    let transport2 = Arc::new(MockTransport::new("v=0\r\noffer-sdp\r\n", Vec::new()));
    let actions2 = Arc::new(Mutex::new(Vec::new()));
    let dispatcher2 = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions2)),
        Box::new(AutoElapsedConfirmation),
    );
    let mut client2 = SkydiveClient::new(
        http2,
        Box::new(SharedMockTransport(Arc::clone(&transport2))),
        dispatcher2,
    );

    // Outbound 65,536-byte event limit rejects oversized frames before send.
    let oversized = client2
        .append_input_text(&"z".repeat(MAX_EVENT_BYTES + 1), None)
        .await;
    assert!(matches!(
        oversized,
        Err(SkydiveError::Protocol(ProtocolError::EventTooLarge { .. }))
    ));
    assert!(transport2.outbound().is_empty());

    // Blocked guardian safety outcome blocks the next commands without touching E1.
    let started = json!({"type":"computer.safety.started","check_id":"chk_s1"}).to_string();
    let blocked = json!({
        "type":"computer.safety.finished",
        "check_id":"chk_s1",
        "outcome":"blocked",
        "explanation":"dangerous action"
    })
    .to_string();
    assert!(client2.process_event(&started).await?.is_empty());
    assert_eq!(client2.active_safety_check_id(), Some("chk_s1"));
    let out = client2.process_event(&blocked).await?;
    assert_eq!(
        client2.last_safety_outcome().map(|record| record.outcome),
        Some(cua_brain::skydive::SafetyOutcome::Blocked)
    );
    assert!(client2.safety_blocks_commands());
    assert!(
        out.is_empty(),
        "Guardian waits must be logged locally instead of auto-sending telemetry.report"
    );
    let commands = json!({
        "type":"computer.commands",
        "batch_seq":9,
        "updates":[{"op":"ready","id":"cmd_1","command":{"type":"move","x":10,"y":10}}]
    })
    .to_string();
    let out = client2.process_event(&commands).await?;
    assert!(out.iter().any(|frame| {
        frame.contains("\"status\":\"failed\"")
            && frame.contains("\"code\":\"safety_blocked\"")
            && !frame.contains("\"message\":")
    }));
    assert!(lock_arc(&actions2).is_empty());
    assert_eq!(client2.commands_failed(), 1);
    assert_eq!(client2.commands_succeeded(), 0);
    assert_eq!(client2.result_frames_sent(), 1);
    assert_eq!(client2.results_sent(), 1);

    // Allowed outcome unblocks; next command executes and counters split.
    let allowed = json!({"type":"computer.safety.finished","outcome":"allowed"}).to_string();
    let _ = client2.process_event(&allowed).await?;
    assert!(!client2.safety_blocks_commands());
    let commands2 = json!({
        "type":"computer.commands",
        "batch_seq":10,
        "updates":[{"op":"ready","id":"cmd_2","command":{"type":"move","x":20,"y":20}}]
    })
    .to_string();
    let _ = client2.process_event(&commands2).await?;
    assert_eq!(client2.commands_succeeded(), 1);
    assert_eq!(client2.result_frames_sent(), 2);

    // memory.history.request without a store returns a structured unavailable page.
    let history = json!({"type":"memory.history.request","origin_revision":1,"page_index":0,"stream":"main"}).to_string();
    let out = client2.process_event(&history).await?;
    assert!(out.iter().any(|frame| {
        frame.contains("\"type\":\"memory.history.page\"")
            && frame.contains("\"unavailable\":true")
            && frame.contains("state_store_unavailable")
    }));
    assert_eq!(client2.history_unavailable_count(), 1);
    assert_eq!(client2.last_history_unavailable_reason(), Some("state_store_unavailable"));

    // memory.attachment.request replies unavailable and tracks transfer state.
    let attachment = json!({
        "type":"memory.attachment.request",
        "transfer_id":"tr_1",
        "attachment_id":"att_1",
        "update_id":"up_1"
    })
    .to_string();
    let out = client2.process_event(&attachment).await?;
    assert!(out.iter().any(|frame| {
        frame.contains("\"type\":\"memory.attachment.unavailable\"") && frame.contains("tr_1")
    }));
    assert!(matches!(
        client2.attachment_status("tr_1").map(|record| &record.status),
        Some(cua_brain::skydive::AttachmentTransferStatus::Unavailable { .. })
    ));

    // hangup mid-batch skips residual items with zero sink calls.
    let hangup_batch = json!({
        "type":"computer.commands",
        "batch_seq":11,
        "updates":[
            {"op":"ready","id":"cmd_h","command":{"type":"hangup"}},
            {"op":"ready","id":"cmd_t1","command":{"type":"text","text":"a"}},
            {"op":"ready","id":"cmd_t2","command":{"type":"text","text":"b"}}
        ]
    })
    .to_string();
    let out = client2.process_event(&hangup_batch).await?;
    assert!(out.iter().any(|frame| frame.contains("cmd_h") && frame.contains("cmd_t2")));
    assert_eq!(client2.commands_skipped(), 2);
    assert_eq!(client2.commands_succeeded(), 2);
    assert_eq!(client2.commands_failed(), 1);
    assert_eq!(client2.result_frames_sent(), 3);
    assert!(!flatten_core_actions(&lock_arc(&actions2))
        .iter()
        .any(|action| matches!(action, CoreAction::Text(_))));
    handle.abort();
    Ok(())
}

// ---------------------------------------------------------------------------
// R2 regressions: B22-02 success envelope projection, B22-03 media echo /
// worker ack / source-frame fence / desktop-pixel coordinates, B22-04/B22-06
// batch-scoped stop, confirm fence, and shared interrupt flag.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn b22_02_success_envelopes_drop_unknown_fields_and_preserve_projected_diagnostics()
-> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    let sentinel = "cpr-synthetic-success-sentinel-7a6b5c4d";
    let bearer = format!("Bearer {sentinel}");
    let http = CprHttpClient::new(CprClientConfig::new(sentinel).with_base_url(&base))?;

    // P3 HTTP 200: unknown nested/extra fields are still dropped by the typed
    // projection struct, while projected diagnostic strings stay verbatim.
    set_wham(
        &state,
        MockResponse::json(
            200,
            json!({
                "account_id": format!("acct_{sentinel}"),
                "user_id": format!("user_{bearer}"),
                "rate_limit_reached": true,
                "rate_limit_reached_type": format!("plus {bearer}"),
                "blocked_model_slug": "gpt-6.1-terra",
                "limit_window_seconds": 18000,
                "reset_at": 1730009999,
                "plan_type": "plus",
                "rate_limit_warning": format!("warning raw {sentinel}"),
                "rate_limit_upsell": {"debug": bearer},
                "debug": bearer,
                "sidebar_usage_warnings": [
                    {
                        "type": format!("credit {bearer}"),
                        "message": format!("Low credits {bearer}"),
                        "details": {"leak": bearer},
                        "unknown_field": bearer
                    }
                ]
            }),
        ),
    );
    let usage = http.fetch_wham_usage().await?;
    let usage_json = serde_json::to_string(&usage)?;
    assert!(
        !usage_json.contains("[REDACTED]"),
        "P3 serialized usage must not mechanically redact: {usage_json}"
    );
    for stripped in ["rate_limit_upsell", "details", "unknown_field", "\"debug\""] {
        assert!(
            !usage_json.contains(stripped),
            "P3 serialized usage must drop unknown field {stripped}: {usage_json}"
        );
    }
    assert_eq!(usage.account_id.as_deref(), Some(format!("acct_{sentinel}").as_str()));
    assert_eq!(usage.rate_limit_reached, Some(true));
    assert_eq!(usage.limit_window_seconds, Some(18000));
    assert_eq!(usage.reset_at, Some(1730009999));
    assert_eq!(usage.blocked_model_slug.as_deref(), Some("gpt-6.1-terra"));
    assert_eq!(usage.plan_type.as_deref(), Some("plus"));
    let warning = usage.sidebar_usage_warnings.first().ok_or("missing warning")?;
    assert_eq!(
        warning.message.as_deref(),
        Some(format!("Low credits {bearer}").as_str())
    );
    assert_eq!(
        warning.kind.as_deref(),
        Some(format!("credit {bearer}").as_str())
    );

    // P4 HTTP 200 rejected status stays verbatim while unknown fields are dropped.
    let feedback = FeedbackRequest::new(
        FeedbackCause::ThumbsUp,
        "Helpful session",
        false,
        json!({"id": "rtc_1"}),
    )?;
    set_feedback(
        &state,
        MockResponse::json(
            200,
            json!({
                "status": format!("rejected: Bearer {sentinel}"),
                "submitted": false,
                "debug": bearer
            }),
        ),
    );
    let receipt = http.submit_feedback(&feedback).await?;
    assert!(!receipt.submitted);
    let receipt_json = serde_json::to_string(&receipt)?;
    assert!(
        !receipt_json.contains("debug"),
        "P4 serialized receipt must drop unknown fields: {receipt_json}"
    );
    assert_eq!(
        receipt.status.as_deref(),
        Some(format!("rejected: Bearer {sentinel}").as_str())
    );

    // P2 HTTP 200 identifiers stay verbatim while unknown selection fields are dropped.
    set_primary(
        &state,
        MockResponse::json(
            200,
            json!({"selection": {
                "available": true,
                "aeon_id": format!("aeon_{sentinel}"),
                "thread_id": format!("thread_{bearer}"),
                "generation": 4,
                "debug": bearer
            }}),
        ),
    );
    let dot = http.fetch_primary_dot().await?;
    let dot_json = serde_json::to_string(&dot)?;
    assert!(!dot_json.contains("debug"));
    assert_eq!(dot.generation, Some(4));
    assert_eq!(dot.aeon_id.as_deref(), Some(format!("aeon_{sentinel}").as_str()));
    assert_eq!(dot.thread_id.as_deref(), Some(format!("thread_{bearer}").as_str()));

    // Legitimate submitted status stays intact.
    set_feedback(&state, MockResponse::json(200, json!({"status": "submitted"})));
    let accepted = http.submit_feedback(&feedback).await?;
    assert!(accepted.submitted);
    assert_eq!(accepted.status.as_deref(), Some("submitted"));
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn connect_rejects_missing_media_mode_echo_immediately()
-> Result<(), Box<dyn std::error::Error>> {
    let (base, state, handle) = start_mock().await?;
    set_realtime(&state, MockResponse::json(201, answer_json("rtc_missing_echo")));
    let http = test_client(&base, SkydiveMediaMode::Direct)?;
    let actions = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let transport = Arc::new(MockTransport::new("v=0\r\noffer-sdp\r\n", Vec::new()));
    let mut client = SkydiveClient::new(
        http,
        Box::new(SharedMockTransport(Arc::clone(&transport))),
        dispatcher,
    );
    // A long session.created timeout proves the missing echo fails closed before
    // set_answer and before waiting for any inbound event.
    let request = BootstrapRequest::new("sd-fast")
        .with_primary_dot_lookup(false)
        .with_session_created_timeout(Duration::from_secs(5));
    let started = Instant::now();
    let err = client
        .connect(&request)
        .await
        .err()
        .ok_or("expected missing echo error")?;
    let elapsed = started.elapsed();
    match err {
        SkydiveError::MediaModeMismatch { expected, echoed } => {
            assert_eq!(expected, "direct");
            assert_eq!(echoed, "missing");
        }
        other => return Err(format!("expected MediaModeMismatch, got {other:?}").into()),
    }
    assert!(
        elapsed < Duration::from_secs(1),
        "missing media echo must fail closed immediately, took {elapsed:?}"
    );
    assert!(
        transport.answers().is_empty(),
        "missing media echo must fail before set_answer"
    );
    assert!(transport.is_closed(), "missing media echo must close the transport");
    let p1_posts = requests(&state)
        .into_iter()
        .filter(|request| request.method == "POST" && request.path == "/realtime/sd")
        .count();
    assert_eq!(p1_posts, 1, "missing media echo must not retry P1");
    handle.abort();
    Ok(())
}

type RecordedFrames = Arc<Mutex<Vec<(Option<u64>, CoreAction)>>>;

struct FrameRecordingSink {
    frames: RecordedFrames,
}

impl E1ControlSink for FrameRecordingSink {
    fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
        self.execute_with_frame(epoch, None, action)
    }

    fn execute_with_frame(
        &mut self,
        epoch: ExecutionEpoch,
        source_frame_id: Option<u64>,
        action: CoreAction,
    ) -> E1ActionReceipt {
        lock_arc(&self.frames).push((source_frame_id, action));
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

fn ready_with_frame(
    id: &str,
    batch_seq: u64,
    command: Value,
    source_frame_id: Option<u64>,
) -> ReadyCommand {
    ReadyCommand {
        source_frame_id,
        ..ready(id, batch_seq, command)
    }
}

#[test]
fn dispatcher_source_frame_fence_rejects_unknown_frames_and_forwards_verified_id()
-> Result<(), Box<dyn std::error::Error>> {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let mut disp = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(FrameRecordingSink {
            frames: Arc::clone(&frames),
        }),
        Box::new(AutoElapsedConfirmation),
    );
    let epoch = disp.epoch();

    // Unknown u64::MAX source frame is rejected for Move/Click/Text with 0 E1 calls.
    for (id, cmd) in [
        ("f_move", json!({"type":"move","x":100,"y":100})),
        ("f_click", json!({"type":"click","x":100,"y":100})),
        ("f_text", json!({"type":"text","text":"nope"})),
    ] {
        let result = disp.dispatch(&ready_with_frame(id, 1, cmd, Some(u64::MAX)), epoch);
        assert_eq!(result.status, CommandStatus::Failed, "{id}: {result:?}");
        assert_eq!(result.code.as_deref(), Some("stale_or_unknown_frame"));
    }
    assert!(
        lock_arc(&frames).is_empty(),
        "unregistered source frames must never reach E1"
    );

    // Frame id 0 is never registered and stays rejected.
    disp.register_sent_frame(0);
    let zero = disp.dispatch(
        &ready_with_frame("f_zero", 1, json!({"type":"move","x":10,"y":10}), Some(0)),
        epoch,
    );
    assert_eq!(zero.status, CommandStatus::Failed);
    assert_eq!(zero.code.as_deref(), Some("stale_or_unknown_frame"));
    assert!(lock_arc(&frames).is_empty());

    // Registering the real sent frame permits execution and forwards the frame id.
    disp.register_sent_frame(42);
    let move_ok = disp.dispatch(
        &ready_with_frame("f_move_ok", 1, json!({"type":"move","x":100,"y":100}), Some(42)),
        epoch,
    );
    assert_eq!(move_ok.status, CommandStatus::Succeeded);
    let click_ok = disp.dispatch(
        &ready_with_frame("f_click_ok", 1, json!({"type":"click","x":200,"y":200}), Some(42)),
        epoch,
    );
    assert_eq!(click_ok.status, CommandStatus::Succeeded);
    let text_ok = disp.dispatch(
        &ready_with_frame("f_text_ok", 1, json!({"type":"text","text":"yes"}), Some(42)),
        epoch,
    );
    assert_eq!(text_ok.status, CommandStatus::Succeeded);
    let recorded = lock_arc(&frames).clone();
    assert_eq!(recorded.len(), 3);
    for (frame, _) in &recorded {
        assert_eq!(
            *frame,
            Some(42),
            "execute_with_frame must receive the verified source frame id"
        );
    }
    // CoreActions carry normalized virtual-desktop points resolved through
    // CoordMapper from the logical 1280x720 source frame.
    let mapper = CoordMapper::new(
        Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        (1280, 720),
        None,
    )
    .expect("mapper");
    assert_eq!(
        recorded[0].1,
        CoreAction::Batch {
            steps: vec![CoreAction::Move {
                target: Target::Point(
                    mapper.frame_pixel_to_source_norm(100, 100).expect("norm")
                ),
            }],
        }
    );
    assert_eq!(
        recorded[1].1,
        CoreAction::Batch {
            steps: vec![CoreAction::Click {
                target: Target::Point(
                    mapper.frame_pixel_to_source_norm(200, 200).expect("norm")
                ),
                button: MouseButton::Left,
                count: 1,
            }],
        }
    );

    // require_verified_source_frame rejects a missing source frame with 0 E1 calls.
    disp.set_require_verified_source_frame(true);
    let before = lock_arc(&frames).len();
    let missing = disp.dispatch(&ready("f_missing", 1, json!({"type":"move","x":10,"y":10})), epoch);
    assert_eq!(missing.status, CommandStatus::Failed);
    assert_eq!(missing.code.as_deref(), Some("stale_or_unknown_frame"));
    assert_eq!(lock_arc(&frames).len(), before);
    let verified = disp.dispatch(
        &ready_with_frame("f_verified", 1, json!({"type":"move","x":10,"y":10}), Some(42)),
        epoch,
    );
    assert_eq!(verified.status, CommandStatus::Succeeded);
    assert_eq!(lock_arc(&frames).len(), before + 1);
    Ok(())
}

#[test]
fn dispatcher_confirm_failure_skips_residual_batch_with_zero_e1_calls()
-> Result<(), Box<dyn std::error::Error>> {
    let actions = Arc::new(Mutex::new(Vec::new()));
    let mut disp = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(FailClosedConfirmation),
    );
    let epoch = disp.epoch();
    let confirm = disp.dispatch(
        &ready(
            "confirm_1",
            7,
            json!({"type":"confirm","check_id":"chk_1","title":"T","message":"M"}),
        ),
        epoch,
    );
    assert_eq!(confirm.status, CommandStatus::Failed);
    assert_eq!(confirm.code.as_deref(), Some("confirmation_unavailable"));
    let text = disp.dispatch(
        &ready("text_1", 7, json!({"type":"text","text":"must-not-run"})),
        epoch,
    );
    assert_eq!(text.status, CommandStatus::Skipped);
    assert_eq!(text.code.as_deref(), Some("batch_stopped"));
    assert!(
        lock_arc(&actions).is_empty(),
        "confirm failure must invoke E1 sink zero times for the residual batch"
    );
    // A different explicit batch resumes normally.
    let other = disp.dispatch(&ready("move_2", 8, json!({"type":"move","x":10,"y":10})), epoch);
    assert_eq!(other.status, CommandStatus::Succeeded);
    assert_eq!(lock_arc(&actions).len(), 1);
    Ok(())
}

#[tokio::test]
async fn client_register_sent_frame_binds_and_gates_ready_commands()
-> Result<(), Box<dyn std::error::Error>> {
    let (base, _state, handle) = start_mock().await?;
    let http = test_client(&base, SkydiveMediaMode::Direct)?;
    let frames = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(FrameRecordingSink {
            frames: Arc::clone(&frames),
        }),
        Box::new(AutoElapsedConfirmation),
    );
    let transport = Arc::new(MockTransport::new("v=0\r\noffer\r\n", Vec::new()));
    let mut client = SkydiveClient::new(
        http,
        Box::new(SharedMockTransport(Arc::clone(&transport))),
        dispatcher,
    );

    client.register_sent_frame(777);
    let verified = json!({
        "type": "computer.commands",
        "batch_seq": 1,
        "updates": [{"op": "ready", "id": "c_f1", "command": {"type": "move", "x": 10, "y": 10}}]
    })
    .to_string();
    let _ = client.process_event(&verified).await?;
    assert_eq!(client.commands_succeeded(), 1);
    assert_eq!(client.commands_failed(), 0);
    let recorded = lock_arc(&frames).clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, Some(777));

    // An inbound event carrying an unregistered frame id is rejected before E1.
    let unknown = json!({
        "type": "computer.commands",
        "batch_seq": 2,
        "frame_id": u64::MAX,
        "updates": [{"op": "ready", "id": "c_bad", "command": {"type": "move", "x": 10, "y": 10}}]
    })
    .to_string();
    let out = client.process_event(&unknown).await?;
    let frame_json = out.first().ok_or("missing results frame")?;
    assert!(
        frame_json.contains("c_bad") && frame_json.contains("stale_or_unknown_frame"),
        "unexpected results frame: {frame_json}"
    );
    assert_eq!(client.commands_failed(), 1);
    assert_eq!(lock_arc(&frames).len(), 1, "unknown frame must not reach E1");
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn unnumbered_stop_fences_only_current_batch_and_confirm_failure_fences_batch()
-> Result<(), Box<dyn std::error::Error>> {
    let (base, _state, handle) = start_mock().await?;
    let http = test_client(&base, SkydiveMediaMode::Direct)?;
    let actions = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(FailClosedConfirmation),
    );
    let transport = Arc::new(MockTransport::new("v=0\r\noffer\r\n", Vec::new()));
    let mut client = SkydiveClient::new(
        http,
        Box::new(SharedMockTransport(Arc::clone(&transport))),
        dispatcher,
    );

    // Batch 1 (no batch_seq): [stop, text] -> stop Succeeded, text Skipped, 0 Text deliveries.
    let batch1 = json!({
        "type": "computer.commands",
        "updates": [
            {"op": "ready", "id": "stop_0", "command": {"type": "stop"}},
            {"op": "ready", "id": "text_0", "command": {"type": "text", "text": "should-not-run"}}
        ]
    })
    .to_string();
    let out1 = client.process_event(&batch1).await?;
    let frame1 = out1.first().ok_or("missing results frame 1")?;
    assert!(
        frame1.contains("\"command_id\":\"stop_0\"") && frame1.contains("\"status\":\"succeeded\""),
        "unexpected stop result: {frame1}"
    );
    // Live `/realtime/sd` wire contract (`p2_trace.jsonl:462/470` + `freefall`):
    // skipped trailing commands serialize on the wire as status:"failed" with their code
    // while local `commands_skipped()` still counts them as skipped.
    assert!(
        frame1.contains("\"command_id\":\"text_0\"")
            && frame1.contains("\"status\":\"failed\"")
            && frame1.contains("\"code\":\"batch_stopped\""),
        "unexpected skipped text result: {frame1}"
    );
    let after_stop = lock_arc(&actions).clone();
    assert!(
        !flatten_core_actions(&after_stop)
            .iter()
            .any(|action| matches!(action, CoreAction::Text(_))),
        "stop must fence the residual Text in the same unsequenced batch"
    );
    assert_eq!(after_stop.len(), 1, "stop only releases held inputs via ReleaseAll");
    assert!(matches!(after_stop[0], CoreAction::ReleaseAll));

    // Batch 2 (independent, no batch_seq): [move] recovers and succeeds.
    let batch2 = json!({
        "type": "computer.commands",
        "updates": [{"op": "ready", "id": "move_other", "command": {"type": "move", "x": 10, "y": 10}}]
    })
    .to_string();
    let out2 = client.process_event(&batch2).await?;
    let frame2 = out2.first().ok_or("missing results frame 2")?;
    assert!(
        frame2.contains("\"command_id\":\"move_other\"") && frame2.contains("\"status\":\"succeeded\""),
        "next unsequenced batch must not stay batch_stopped: {frame2}"
    );
    assert_eq!(lock_arc(&actions).len(), 2);

    // Same batch [confirm, text] under FailClosedConfirmation -> [Failed, Skipped], 0 E1 calls.
    let before_confirm = lock_arc(&actions).len();
    let batch3 = json!({
        "type": "computer.commands",
        "updates": [
            {"op": "ready", "id": "confirm_0", "command": {"type": "confirm", "check_id": "chk_0", "title": "T", "message": "M"}},
            {"op": "ready", "id": "text_after_confirm", "command": {"type": "text", "text": "must-not-run"}}
        ]
    })
    .to_string();
    let out3 = client.process_event(&batch3).await?;
    let frame3 = out3.first().ok_or("missing results frame 3")?;
    assert!(
        frame3.contains("\"command_id\":\"confirm_0\"")
            && frame3.contains("\"status\":\"failed\"")
            && frame3.contains("confirmation_unavailable"),
        "unexpected confirm result: {frame3}"
    );
    assert!(
        frame3.contains("\"command_id\":\"text_after_confirm\"")
            && frame3.contains("\"status\":\"failed\"")
            && frame3.contains("\"code\":\"batch_step_failed\""),
        "failed confirm must serialize residual batch commands as failed with batch_step_failed code: {frame3}"
    );
    assert_eq!(
        lock_arc(&actions).len(),
        before_confirm,
        "failed confirm must not deliver residual text to E1"
    );
    assert!(!flatten_core_actions(&lock_arc(&actions))
        .iter()
        .any(|action| matches!(action, CoreAction::Text(_))));

    // Following independent unsequenced batch recovers after the failed confirm.
    let batch4 = json!({
        "type": "computer.commands",
        "updates": [{"op": "ready", "id": "move_after_confirm", "command": {"type": "move", "x": 20, "y": 20}}]
    })
    .to_string();
    let out4 = client.process_event(&batch4).await?;
    let frame4 = out4.first().ok_or("missing results frame 4")?;
    assert!(
        frame4.contains("\"command_id\":\"move_after_confirm\"")
            && frame4.contains("\"status\":\"succeeded\""),
        "batch after failed confirm must recover: {frame4}"
    );
    assert_eq!(client.commands_succeeded(), 3);
    assert_eq!(client.commands_failed(), 1);
    assert_eq!(client.commands_skipped(), 2);
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn client_interrupt_flag_is_shared_with_async_callers()
-> Result<(), Box<dyn std::error::Error>> {
    let http = CprHttpClient::new(CprClientConfig::new("test-key-123"))?;
    let actions = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        DispatcherConfig::new(1280, 720, desktop_bounds())
            .with_elapsed_credit(false)
            .with_sleep_model(SleepModel::Real),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let transport = MockTransport::new("v=0\r\noffer\r\n", Vec::new());
    let mut client = SkydiveClient::new(
        http,
        Box::new(SharedMockTransport(Arc::new(transport))),
        dispatcher,
    );
    let flag = client.interrupt_flag();
    assert!(!flag.load(Ordering::SeqCst));
    let setter = Arc::clone(&flag);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        setter.store(true, Ordering::SeqCst);
    });
    let epoch = client.dispatcher().epoch();
    let started = Instant::now();
    let result = client
        .dispatcher_mut()
        .dispatch(&ready("wait_int_client", 1, json!({"type":"wait","ms":5000})), epoch);
    let elapsed = started.elapsed();
    let _ = handle.join();
    assert_eq!(result.status, CommandStatus::Interrupted);
    assert_eq!(result.code.as_deref(), Some("interrupted"));
    assert!(
        elapsed < Duration::from_millis(800),
        "client interrupt flag did not abort wait promptly: {elapsed:?}"
    );
    Ok(())
}

#[tokio::test]
async fn client_result_counters_require_real_send_success()
-> Result<(), Box<dyn std::error::Error>> {
    let (base, _state, handle) = start_mock().await?;
    let http = test_client(&base, SkydiveMediaMode::Direct)?;
    let actions = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(RecordingSink::new(&actions)),
        Box::new(AutoElapsedConfirmation),
    );
    let transport = Arc::new(MockTransport::new("v=0\r\noffer\r\n", Vec::new()));
    lock_arc(&transport.state).fail_send = true;
    let mut client = SkydiveClient::new(
        http,
        Box::new(SharedMockTransport(Arc::clone(&transport))),
        dispatcher,
    );
    let commands = json!({
        "type": "computer.commands",
        "batch_seq": 1,
        "updates": [{"op": "ready", "id": "c_fail", "command": {"type": "move", "x": 10, "y": 10}}]
    })
    .to_string();
    let error = client
        .process_event(&commands)
        .await
        .err()
        .ok_or("expected transport send error")?;
    assert!(matches!(error, SkydiveError::Transport(_)), "got {error:?}");
    assert_eq!(
        client.result_frames_sent(),
        0,
        "failed DataChannel send must not count as a sent result frame"
    );
    assert_eq!(
        client.results_sent(),
        0,
        "failed DataChannel send must not count as sent results"
    );
    handle.abort();
    Ok(())
}

fn expected_l1_norm(frame_x: i32, frame_y: i32) -> NormPoint {
    let bounds = desktop_bounds();
    CoordMapper::new(bounds, bounds, (1280, 720), None)
        .expect("mapper")
        .frame_pixel_to_source_norm(frame_x, frame_y)
        .expect("norm point")
}

fn result_statuses(frame: &str) -> Result<Vec<(String, String, Option<String>)>, Box<dyn std::error::Error>> {
    let parsed: Value = serde_json::from_str(frame)?;
    let results = parsed
        .get("results")
        .and_then(Value::as_array)
        .ok_or("results array missing")?;
    Ok(results
        .iter()
        .map(|item| {
            (
                item.get("command_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                item.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                item.get("code").and_then(Value::as_str).map(str::to_owned),
            )
        })
        .collect())
}

/// Sink that only implements `execute`. It proves that the production
/// `computer.commands` entry coalesces three key presses into one
/// `CoreAction::Batch` delivered through the trait's default `execute_batch`.
#[tokio::test]
async fn client_press_batch_reaches_sink_as_single_core_batch()
-> Result<(), Box<dyn std::error::Error>> {
    struct SingleExecuteSink {
        actions: Arc<Mutex<Vec<CoreAction>>>,
    }
    impl E1ControlSink for SingleExecuteSink {
        fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
            lock_arc(&self.actions).push(action);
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

    let http = CprHttpClient::new(CprClientConfig::new("test-key-123"))?;
    let actions = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(SingleExecuteSink {
            actions: Arc::clone(&actions),
        }),
        Box::new(AutoElapsedConfirmation),
    );
    let transport = Arc::new(MockTransport::new("v=0\r\noffer\r\n", Vec::new()));
    let mut client = SkydiveClient::new(
        http,
        Box::new(SharedMockTransport(Arc::clone(&transport))),
        dispatcher,
    );
    let commands = json!({
        "type": "computer.commands",
        "batch_seq": 1,
        "updates": [
            {"op": "ready", "id": "p1", "command": {"type": "press", "key": "a"}},
            {"op": "ready", "id": "p2", "command": {"type": "press", "key": "b"}},
            {"op": "ready", "id": "p3", "command": {"type": "press", "key": "c"}}
        ]
    })
    .to_string();
    let out = client.process_event(&commands).await?;
    let frame = out.first().ok_or("missing results frame")?;
    let recorded = lock_arc(&actions).clone();
    assert_eq!(
        recorded,
        vec![CoreAction::Batch {
            steps: vec![
                CoreAction::Key {
                    chord: vec!["a".to_owned()],
                },
                CoreAction::Key {
                    chord: vec!["b".to_owned()],
                },
                CoreAction::Key {
                    chord: vec!["c".to_owned()],
                },
            ],
        }],
        "three presses in one slice must reach the sink as one CoreAction::Batch"
    );
    let statuses = result_statuses(frame)?;
    assert_eq!(
        statuses,
        vec![
            ("p1".to_owned(), "succeeded".to_owned(), None),
            ("p2".to_owned(), "succeeded".to_owned(), None),
            ("p3".to_owned(), "succeeded".to_owned(), None),
        ]
    );
    assert_eq!(client.commands_succeeded(), 3);
    assert_eq!(client.commands_failed(), 0);
    assert_eq!(client.commands_skipped(), 0);
    Ok(())
}

/// Sink that records each `execute_batch` call and reports real per-step
/// outcomes through `StepReceipt`, optionally failing the first step.
struct L1BatchSink {
    batches: Arc<Mutex<Vec<Vec<CoreAction>>>>,
    unexpected_single: Arc<Mutex<Vec<CoreAction>>>,
    fail_first: bool,
}

impl E1ControlSink for L1BatchSink {
    fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
        lock_arc(&self.unexpected_single).push(action);
        E1ActionReceipt {
            epoch,
            status: E1ActionStatus::Succeeded,
            code: None,
            detail: None,
            output: None,
            held_modifiers: Vec::new(),
        }
    }

    fn execute_batch(
        &mut self,
        _epoch: ExecutionEpoch,
        _source_frame_id: Option<u64>,
        steps: Vec<CoreAction>,
    ) -> Result<BatchReceipt, E1ActionReceipt> {
        lock_arc(&self.batches).push(steps.clone());
        let items = steps
            .iter()
            .enumerate()
            .map(|(index, _)| {
                let outcome = if !self.fail_first {
                    StepOutcome::Executed
                } else if index == 0 {
                    StepOutcome::Failed
                } else {
                    StepOutcome::Skipped
                };
                StepReceipt {
                    index,
                    outcome,
                    receipt: None,
                    code: (outcome == StepOutcome::Failed)
                        .then(|| "simulated_failure".to_owned()),
                    detail: None,
                }
            })
            .collect();
        Ok(BatchReceipt {
            source_observation_id: 0,
            items,
            cleanup: BatchCleanup::default(),
            held: HeldInputs::default(),
        })
    }
}

#[tokio::test]
async fn client_move_and_current_drag_batch_through_real_entry()
-> Result<(), Box<dyn std::error::Error>> {
    let commands = json!({
        "type": "computer.commands",
        "batch_seq": 1,
        "updates": [
            {"op": "ready", "id": "m1", "command": {"type": "move", "x": 100, "y": 200}},
            {"op": "ready", "id": "d1", "command": {"type": "drag", "from": {"x": "+0", "y": "+0"}, "to": {"x": 300, "y": 400}}}
        ]
    })
    .to_string();
    let expected_from = expected_l1_norm(100, 200);
    let expected_to = expected_l1_norm(300, 400);
    let expected_steps = vec![
        CoreAction::Move {
            target: Target::Point(expected_from.clone()),
        },
        CoreAction::Drag {
            from: Target::Point(expected_from),
            to: Target::Point(expected_to),
        },
    ];

    // Success path: one batch, both commands succeeded, cursor advanced.
    let http = CprHttpClient::new(CprClientConfig::new("test-key-123"))?;
    let batches = Arc::new(Mutex::new(Vec::new()));
    let unexpected_single = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(L1BatchSink {
            batches: Arc::clone(&batches),
            unexpected_single: Arc::clone(&unexpected_single),
            fail_first: false,
        }),
        Box::new(AutoElapsedConfirmation),
    );
    let transport = Arc::new(MockTransport::new("v=0\r\noffer\r\n", Vec::new()));
    let mut client = SkydiveClient::new(
        http,
        Box::new(SharedMockTransport(Arc::clone(&transport))),
        dispatcher,
    );
    let out = client.process_event(&commands).await?;
    let frame = out.first().ok_or("missing results frame")?;
    assert_eq!(lock_arc(&batches).as_slice(), &[expected_steps.clone()]);
    assert!(lock_arc(&unexpected_single).is_empty());
    let statuses = result_statuses(frame)?;
    assert_eq!(
        statuses,
        vec![
            ("m1".to_owned(), "succeeded".to_owned(), None),
            ("d1".to_owned(), "succeeded".to_owned(), None),
        ]
    );
    assert_eq!(client.commands_succeeded(), 2);
    assert_eq!(client.commands_failed(), 0);
    assert_eq!(client.commands_skipped(), 0);
    assert_eq!(client.dispatcher().cursor(), (300, 400));

    // Failure path: step 0 fails, step 1 is skipped, cursor stays put, and the
    // drag still resolved `current` to the speculative move target.
    let http = CprHttpClient::new(CprClientConfig::new("test-key-123"))?;
    let batches = Arc::new(Mutex::new(Vec::new()));
    let unexpected_single = Arc::new(Mutex::new(Vec::new()));
    let dispatcher = SkydiveDispatcher::new(
        dispatcher_config(),
        Box::new(L1BatchSink {
            batches: Arc::clone(&batches),
            unexpected_single: Arc::clone(&unexpected_single),
            fail_first: true,
        }),
        Box::new(AutoElapsedConfirmation),
    );
    let transport = Arc::new(MockTransport::new("v=0\r\noffer\r\n", Vec::new()));
    let mut client = SkydiveClient::new(
        http,
        Box::new(SharedMockTransport(Arc::clone(&transport))),
        dispatcher,
    );
    let initial_cursor = client.dispatcher().cursor();
    let out = client.process_event(&commands).await?;
    let frame = out.first().ok_or("missing results frame")?;
    assert_eq!(lock_arc(&batches).as_slice(), &[expected_steps]);
    assert!(lock_arc(&unexpected_single).is_empty());
    let statuses = result_statuses(frame)?;
    assert_eq!(
        statuses,
        vec![
            (
                "m1".to_owned(),
                "failed".to_owned(),
                Some("simulated_failure".to_owned())
            ),
            (
                "d1".to_owned(),
                "failed".to_owned(),
                Some("batch_step_failed".to_owned())
            ),
        ]
    );
    assert_eq!(client.commands_succeeded(), 0);
    assert_eq!(client.commands_failed(), 1);
    assert_eq!(client.commands_skipped(), 1);
    assert_eq!(client.dispatcher().cursor(), initial_cursor);
    assert_ne!(client.dispatcher().cursor(), (300, 400));
    Ok(())
}
