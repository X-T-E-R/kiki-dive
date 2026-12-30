#![cfg(feature = "skydive-client")]

//! Real local WebRTC 0.17.4 regression tests for S1 WebRTC handshake
//! diagnostics, trace persistence, terminal-failure early return, and
//! worker shutdown performance (zero external network, zero physical devices, zero cost).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use cua_brain::contracts::{E1ActionReceipt, E1ActionStatus};
use cua_brain::skydive::cpr_http::{CprClientConfig, CprHttpClient, SkydiveMediaMode};
use cua_brain::skydive::dispatcher::{
    AutoElapsedConfirmation, DispatcherConfig, E1ControlSink, SkydiveDispatcher, SleepModel,
};
use cua_brain::skydive::recorder::{SessionMeta, SessionRecorder};
use cua_brain::skydive::replay::inspect_trace_for_replay;
use cua_brain::skydive::transport::native_worker::{
    NativeRtcConfig, NativeRtcSession, WORKER_BINARY_NAME,
};
use cua_brain::skydive::transport::{
    RtcHandshakeDiagnostics, RtcTrackSelection, RtcTransportConfig, handshake_stage_rank,
    normalize_inbound_event_type, open_transport, summarize_sdp_candidates,
};
use cua_brain::skydive::{BootstrapRequest, SkydiveClient, SkydiveError};
use divekit_contract::{CoreAction, ExecutionEpoch, Rect};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::{TcpListener, UdpSocket};
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};

struct NoopSink;

impl E1ControlSink for NoopSink {
    fn execute(&mut self, epoch: ExecutionEpoch, _action: CoreAction) -> E1ActionReceipt {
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

fn test_dispatcher() -> SkydiveDispatcher {
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
    };
    SkydiveDispatcher::new(
        DispatcherConfig::new(1280, 720, bounds).with_sleep_model(SleepModel::Virtual),
        Box::new(NoopSink),
        Box::new(AutoElapsedConfirmation),
    )
}

fn worker_binary_path() -> Option<PathBuf> {
    if let Some(path) = option_env!("CARGO_BIN_EXE_cua-skydive-rtc") {
        let candidate = PathBuf::from(path);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.parent()?;
    let name = if cfg!(windows) {
        format!("{WORKER_BINARY_NAME}.exe")
    } else {
        WORKER_BINARY_NAME.to_owned()
    };
    let candidate = dir.join(name);
    candidate.is_file().then_some(candidate)
}

fn require_worker_binary_path() -> PathBuf {
    worker_binary_path().expect(
        "cua-skydive-rtc worker binary not found; build with `cargo build -p cua-brain --features skydive-client --bin cua-skydive-rtc` before running worker tests",
    )
}

fn assert_monotonic_handshake_trace(trace_lines: &[Value]) {
    let stages: Vec<(String, String)> = trace_lines
        .iter()
        .filter(|line| line["kind"] == "rtc.handshake")
        .map(|line| {
            let outer = line["data"]["stage"]
                .as_str()
                .unwrap_or("missing")
                .to_owned();
            let inner = line["data"]["diagnostics"]["last_stage"]
                .as_str()
                .unwrap_or("missing")
                .to_owned();
            (outer, inner)
        })
        .collect();
    assert!(
        !stages.is_empty(),
        "expected at least one rtc.handshake trace event"
    );
    let offer_pos = stages
        .iter()
        .position(|(outer, _)| outer == "offer_created")
        .expect("trace must record offer_created milestone");
    let answer_pos = stages
        .iter()
        .position(|(outer, _)| outer == "answer_applied")
        .expect("trace must record answer_applied milestone");
    assert!(
        offer_pos < answer_pos,
        "offer_created must precede answer_applied in trace: {stages:?}"
    );
    let mut max_rank = 0u8;
    for (idx, (outer, inner)) in stages.iter().enumerate() {
        if idx > answer_pos {
            assert_ne!(
                inner, "offer_created",
                "stale offer_created replayed after answer_applied at index {idx}: {stages:?}"
            );
            assert_ne!(
                outer, "offer_created",
                "duplicate offer_created after answer_applied at index {idx}: {stages:?}"
            );
            assert_ne!(
                inner, "answer_applied",
                "stale answer_applied replayed after answer_applied at index {idx}: {stages:?}"
            );
        }
        let rank = handshake_stage_rank(inner);
        assert!(
            rank >= max_rank,
            "non-monotonic diagnostics.last_stage at index {idx} ({inner}, rank {rank} < {max_rank}): {stages:?}"
        );
        max_rank = rank;
    }
}

async fn build_remote_peer()
-> Result<(Arc<RTCPeerConnection>, Arc<RTCDataChannel>), Box<dyn std::error::Error + Send + Sync>> {
    let mut media = MediaEngine::default();
    let opus = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_OPUS.into(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
        ..Default::default()
    };
    let h264 = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_H264.into(),
        clock_rate: 90_000,
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
            .into(),
        ..Default::default()
    };
    for (kind, payload_type, capability) in [
        (RTPCodecType::Audio, 111, opus),
        (RTPCodecType::Video, 102, h264),
    ] {
        media.register_codec(
            RTCRtpCodecParameters {
                capability,
                payload_type,
                ..Default::default()
            },
            kind,
        )?;
    }
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let api = APIBuilder::new()
        .with_media_engine(media)
        .with_setting_engine(SettingEngine::default())
        .with_interceptor_registry(registry)
        .build();
    let pc = Arc::new(api.new_peer_connection(Default::default()).await?);
    let dc = pc
        .create_data_channel(
            "",
            Some(RTCDataChannelInit {
                negotiated: Some(0),
                ordered: Some(true),
                ..Default::default()
            }),
        )
        .await?;
    Ok((pc, dc))
}

async fn accept_offer_and_gather_answer(
    pc: &RTCPeerConnection,
    offer_sdp: String,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let offer = RTCSessionDescription::offer(offer_sdp)?;
    pc.set_remote_description(offer).await?;
    let mut gathering = pc.gathering_complete_promise().await;
    let answer = pc.create_answer(None).await?;
    pc.set_local_description(answer).await?;
    let _ = tokio::time::timeout(Duration::from_secs(5), gathering.recv()).await;
    let local = pc
        .local_description()
        .await
        .ok_or("remote peer missing local answer")?;
    Ok(local.sdp)
}

type AnswerFn = Arc<
    dyn Fn(String) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<String, Box<dyn std::error::Error + Send + Sync>>,
                    > + Send,
            >,
        > + Send
        + Sync,
>;

#[derive(Clone)]
struct SignalingState {
    session_id: String,
    answer_fn: AnswerFn,
}

async fn realtime_sd_handler(State(state): State<SignalingState>, body: Bytes) -> Response {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(axum::body::Body::from(format!("invalid JSON: {err}")))
                .unwrap();
        }
    };
    let Some(offer_sdp) = parsed
        .get("transport")
        .and_then(|t| t.get("sdp"))
        .and_then(Value::as_str)
    else {
        return Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(axum::body::Body::from("missing transport.sdp"))
            .unwrap();
    };
    match (state.answer_fn)(offer_sdp.to_owned()).await {
        Ok(answer_sdp) => {
            let payload = json!({
                "session": { "id": state.session_id },
                "transport": { "type": "webrtc", "sdp": answer_sdp }
            })
            .to_string();
            Response::builder()
                .status(StatusCode::CREATED)
                .header("content-type", "application/json")
                .header("x-cpr-skydive-media-mode", "direct")
                .body(axum::body::Body::from(payload))
                .unwrap()
        }
        Err(err) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(axum::body::Body::from(err.to_string()))
            .unwrap(),
    }
}

async fn start_signaling_server(
    session_id: &str,
    answer_fn: AnswerFn,
) -> Result<(String, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let app = Router::new()
        .route("/realtime/sd", post(realtime_sd_handler))
        .with_state(SignalingState {
            session_id: session_id.to_owned(),
            answer_fn,
        });
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://127.0.0.1:{}", addr.port()), handle))
}

fn new_http_client(base_url: &str) -> Result<CprHttpClient, Box<dyn std::error::Error>> {
    let config = CprClientConfig::new("cpr-local-test-secret-9999")
        .with_base_url(base_url)
        .with_media_mode(SkydiveMediaMode::Direct);
    let mut http = CprHttpClient::new(config)?;
    http.set_p1_timeout(Duration::from_secs(5));
    Ok(http)
}

fn open_test_recorder(
    dir: &Path,
    _name: &str,
) -> Result<Arc<SessionRecorder>, Box<dyn std::error::Error>> {
    let meta = SessionMeta {
        endpoint: "https://mock-skydive.example.test".to_owned(),
        media_mode: "direct".to_owned(),
        model: "sd-fast".to_owned(),
        ..SessionMeta::default()
    };
    SessionRecorder::start_bundle(dir, meta, vec!["cpr-local-test-secret-9999".to_owned()])
        .map_err(|err| Box::new(std::io::Error::other(err)) as Box<dyn std::error::Error>)
}

fn read_trace_lines(path: &Path) -> Result<(String, Vec<Value>), Box<dyn std::error::Error>> {
    let raw = std::fs::read_to_string(path)?;
    let mut lines = Vec::new();
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        lines.push(serde_json::from_str::<Value>(line)?);
    }
    Ok((raw, lines))
}

fn first_ipv4_host_candidate_ip(sdp: &str) -> Option<String> {
    for raw_line in sdp.lines() {
        let Some(rest) = raw_line.trim().strip_prefix("a=candidate:") else {
            continue;
        };
        let tokens: Vec<&str> = rest.split_ascii_whitespace().collect();
        if tokens.len() >= 8
            && tokens[2].eq_ignore_ascii_case("udp")
            && tokens[4].parse::<std::net::Ipv4Addr>().is_ok()
        {
            return Some(tokens[4].to_owned());
        }
    }
    None
}

fn rewrite_answer_for_silent_udp(
    answer_sdp: &str,
    silent_ip: &str,
    silent_port: u16,
    sentinel_ufrag: &str,
    sentinel_pwd: &str,
) -> String {
    let mut out = Vec::new();
    let candidate_line =
        format!("a=candidate:1 1 udp 2130706431 {silent_ip} {silent_port} typ host");
    for line in answer_sdp.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.starts_with("a=candidate:") || trimmed == "a=end-of-candidates" {
            continue;
        }
        if trimmed.starts_with("a=ice-ufrag:") {
            out.push(format!("a=ice-ufrag:{sentinel_ufrag}"));
            continue;
        }
        if trimmed.starts_with("a=ice-pwd:") {
            out.push(format!("a=ice-pwd:{sentinel_pwd}"));
            continue;
        }
        out.push(trimmed.to_owned());
        if trimmed.starts_with("a=mid:") {
            out.push(candidate_line.clone());
            out.push("a=end-of-candidates".to_owned());
        }
    }
    format!("{}\r\n", out.join("\r\n"))
}

fn assert_zero_sensitive_leak(haystack: &str, extra_sentinels: &[&str]) {
    for forbidden in [
        "v=0",
        "a=candidate:",
        "a=ice-ufrag",
        "a=ice-pwd",
        "127.0.0.1",
        "cpr-local-test-secret-9999",
    ] {
        assert!(
            !haystack.contains(forbidden),
            "sensitive token {forbidden:?} leaked into diagnostic/trace: {haystack}"
        );
    }
    for sentinel in extra_sentinels {
        assert!(
            !haystack.contains(sentinel),
            "sentinel {sentinel:?} leaked into diagnostic/trace: {haystack}"
        );
    }
}

#[test]
fn summarize_sdp_candidates_deduplicates_bundle_and_counts_by_type_proto_family() {
    let sdp = concat!(
        "v=0\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n",
        "a=candidate:1 1 udp 2130706431 192.168.1.10 50001 typ host\r\n",
        "a=candidate:2 1 udp 1694498815 203.0.113.5 60001 typ srflx raddr 192.168.1.10 rport 50001\r\n",
        "a=candidate:3 1 tcp 1015021823 2001:db8::1 9 typ host tcptype active\r\n",
        "a=candidate:4 1 udp 16777215 198.51.100.2 3478 typ relay raddr 203.0.113.5 rport 60001\r\n",
        "m=video 9 UDP/TLS/RTP/SAVPF 102\r\n",
        // Bundle repeat of candidate 1 must deduplicate.
        "a=candidate:1 1 udp 2130706431 192.168.1.10 50001 typ host\r\n",
    );
    let counts = summarize_sdp_candidates(sdp);
    assert_eq!(counts.total, 4);
    assert_eq!(counts.host, 2);
    assert_eq!(counts.srflx, 1);
    assert_eq!(counts.relay, 1);
    assert_eq!(counts.udp, 3);
    assert_eq!(counts.tcp, 1);
    assert_eq!(counts.ipv4, 3);
    assert_eq!(counts.ipv6, 1);
    assert_eq!(counts.host_udp_v4, 1);
    assert_eq!(counts.host_tcp_v6, 1);
    assert_eq!(counts.srflx_udp_v4, 1);
    assert_eq!(counts.relay_udp_v4, 1);
    assert_eq!(counts.compact_summary(), "host=2,srflx=1,relay=1");
}

/// Scenario 1: Silent UDP peer negative control.
/// Remote applies a valid answer whose sole candidate points at a local UDP
/// receiver that never replies. Must time out with redacted `ice=checking`,
/// `dc=connecting`, `selected_pair=false`, candidate counts, verified STUN
/// egress packets, and zero SDP/IP/ufrag/pwd leakage.
#[tokio::test]
async fn scenario1_silent_udp_peer_timeout_records_checking_diagnostics_without_leaks()
-> Result<(), Box<dyn std::error::Error>> {
    let sentinel_ufrag = "SENUFRAG9876";
    let sentinel_pwd = "SENICEPWD12345678901234567890";

    let stun_packets_seen = Arc::new(AtomicUsize::new(0));
    let stun_counter = Arc::clone(&stun_packets_seen);
    let silent_endpoint: Arc<Mutex<Option<(String, u16)>>> = Arc::new(Mutex::new(None));
    let silent_endpoint_writer = Arc::clone(&silent_endpoint);
    let udp_task_holder: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> =
        Arc::new(Mutex::new(None));
    let udp_task_writer = Arc::clone(&udp_task_holder);

    let answer_fn: AnswerFn = Arc::new(move |offer_sdp: String| {
        let stun_counter = Arc::clone(&stun_counter);
        let silent_endpoint_writer = Arc::clone(&silent_endpoint_writer);
        let udp_task_writer = Arc::clone(&udp_task_writer);
        Box::pin(async move {
            let bind_ip =
                first_ipv4_host_candidate_ip(&offer_sdp).unwrap_or_else(|| "127.0.0.1".to_owned());
            let silent_udp = UdpSocket::bind(format!("{bind_ip}:0")).await?;
            let silent_port = silent_udp.local_addr()?.port();
            *silent_endpoint_writer.lock().unwrap() = Some((bind_ip.clone(), silent_port));
            let handle = tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                while let Ok((n, _from)) = silent_udp.recv_from(&mut buf).await {
                    if n > 0 {
                        stun_counter.fetch_add(1, Ordering::SeqCst);
                    }
                    // Deliberately send no reply.
                }
            });
            *udp_task_writer.lock().unwrap() = Some(handle);

            let (remote_pc, _remote_dc) = build_remote_peer().await?;
            let raw_answer = accept_offer_and_gather_answer(&remote_pc, offer_sdp).await?;
            let _ = remote_pc.close().await;
            Ok(rewrite_answer_for_silent_udp(
                &raw_answer,
                &bind_ip,
                silent_port,
                sentinel_ufrag,
                sentinel_pwd,
            ))
        })
    });

    let (base_url, server_handle) = start_signaling_server("rtc_silent_udp_1", answer_fn).await?;
    let tmp = TempDir::new()?;
    let recorder = open_test_recorder(tmp.path(), "scenario1_silent")?;
    let trace_path = recorder.trace_path().to_path_buf();
    let manifest_path = recorder.manifest_path().to_path_buf();

    let transport = open_transport(&RtcTransportConfig {
        selection: RtcTrackSelection::NativeRust,
        use_worker_process: false,
        ..RtcTransportConfig::default()
    })
    .await?;

    let mut client = SkydiveClient::new(new_http_client(&base_url)?, transport, test_dispatcher());
    let mut request = BootstrapRequest::new("sd-fast");
    request.use_primary_dot_lookup = false;
    request.session_created_timeout = Duration::from_millis(1200);

    let err = client
        .connect_with_recorder(&request, Some(&recorder))
        .await
        .expect_err("silent UDP peer must time out waiting for session.created");
    let err_text = err.to_string();
    recorder
        .finalize(json!({ "connected": false, "error": err_text }))
        .map_err(std::io::Error::other)?;
    server_handle.abort();
    if let Some(udp_task) = udp_task_holder.lock().unwrap().take() {
        udp_task.abort();
    }

    let (silent_ip, silent_port) = silent_endpoint
        .lock()
        .unwrap()
        .clone()
        .expect("signaling handler must have bound silent UDP receiver");
    let silent_port_str = silent_port.to_string();
    let stun_count = stun_packets_seen.load(Ordering::SeqCst);
    eprintln!("[scenario1] stun_packets={stun_count} err={err_text}");

    assert!(
        matches!(err, SkydiveError::Timeout(_)),
        "expected SkydiveError::Timeout, got {err:?}"
    );
    assert!(
        stun_count > 0,
        "silent UDP socket must observe real outgoing STUN binding packets"
    );
    for expected in [
        "stage=waiting_session_created",
        "budget_ms=1200",
        "ice=checking",
        "dc=connecting",
        "selected_pair=false",
        "offer_candidates(host=",
        "answer_candidates(host=1,srflx=0,relay=0)",
        "next_step=check_ice_candidates_udp_return_path_and_relay",
    ] {
        assert!(
            err_text.contains(expected),
            "timeout error missing {expected:?}: {err_text}"
        );
    }

    let (raw_trace, trace_lines) = read_trace_lines(&trace_path)?;
    let raw_manifest = std::fs::read_to_string(&manifest_path)?;
    let sentinels = [
        sentinel_ufrag,
        sentinel_pwd,
        silent_ip.as_str(),
        silent_port_str.as_str(),
    ];
    assert_zero_sensitive_leak(&err_text, &sentinels);
    assert_zero_sensitive_leak(&raw_trace, &sentinels);
    assert_zero_sensitive_leak(&raw_manifest, &sentinels);

    let timeout_event = trace_lines
        .iter()
        .find(|line| {
            line["kind"] == "rtc.handshake" && line["data"]["stage"] == "timeout"
        })
        .expect("trace must record rtc.handshake timeout snapshot");
    let diag = &timeout_event["data"]["diagnostics"];
    assert_eq!(diag["ice_connection_state"], "checking");
    assert_eq!(diag["data_channel_ready_state"], "connecting");
    assert_eq!(diag["ice_selected_pair"], false);
    assert!(
        diag["offer_candidates"]["host_udp_v4"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "expected >=1 host_udp_v4 offer candidate in {diag}"
    );
    assert_eq!(diag["answer_candidates"]["host_udp_v4"], 1);
    assert_eq!(diag["answer_candidates"]["srflx"], 0);
    assert_eq!(diag["answer_candidates"]["relay"], 0);
    assert_eq!(
        timeout_event["data"]["next_step"],
        "check_ice_candidates_udp_return_path_and_relay"
    );
    assert_monotonic_handshake_trace(&trace_lines);

    let (_audit, replay_events) = inspect_trace_for_replay(&trace_path)?;
    assert!(replay_events.is_empty());
    Ok(())
}

/// Scenario 2: Explicit terminal close early return on the real isolated
/// `cua-skydive-rtc` worker subprocess.
/// `session_created_timeout` is 10 s, and the remote peer closes DC0 / PC
/// within ~120 ms after opening without sending `session.created`. Client must
/// early-return `TransportClosed` AND shut down the worker cleanly in < 2 s
/// total (proving both terminal early return and zero 2 s Weak-cycle shutdown
/// stall).
#[tokio::test]
async fn scenario2_explicit_terminal_close_early_returns_well_before_10s_timeout()
-> Result<(), Box<dyn std::error::Error>> {
    let remote_holder: Arc<Mutex<Option<Arc<RTCPeerConnection>>>> = Arc::new(Mutex::new(None));
    let remote_for_handler = Arc::clone(&remote_holder);
    let remote_dc_opened = Arc::new(AtomicUsize::new(0));
    let remote_dc_opened_flag = Arc::clone(&remote_dc_opened);
    let remote_closed = Arc::new(AtomicUsize::new(0));
    let remote_closed_flag = Arc::clone(&remote_closed);

    let answer_fn: AnswerFn = Arc::new(move |offer_sdp: String| {
        let remote_for_handler = Arc::clone(&remote_for_handler);
        let remote_dc_opened_flag = Arc::clone(&remote_dc_opened_flag);
        let remote_closed_flag = Arc::clone(&remote_closed_flag);
        Box::pin(async move {
            let (remote_pc, remote_dc) = build_remote_peer().await?;
            let pc_to_close = Arc::clone(&remote_pc);
            let dc_to_close = Arc::clone(&remote_dc);
            remote_dc.on_open(Box::new(move || {
                let pc_to_close = Arc::clone(&pc_to_close);
                let dc_to_close = Arc::clone(&dc_to_close);
                let opened = Arc::clone(&remote_dc_opened_flag);
                let closed = Arc::clone(&remote_closed_flag);
                Box::pin(async move {
                    opened.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let _ = dc_to_close.close().await;
                    let _ = pc_to_close.close().await;
                    closed.fetch_add(1, Ordering::SeqCst);
                })
            }));
            let answer_sdp = accept_offer_and_gather_answer(&remote_pc, offer_sdp).await?;
            *remote_for_handler.lock().unwrap() = Some(remote_pc);
            Ok(answer_sdp)
        })
    });

    let (base_url, server_handle) =
        start_signaling_server("rtc_terminal_close_2", answer_fn).await?;
    let tmp = TempDir::new()?;
    let recorder = open_test_recorder(tmp.path(), "scenario2_close")?;
    let trace_path = recorder.trace_path().to_path_buf();

    let worker_bin = require_worker_binary_path();
    let transport = open_transport(&RtcTransportConfig {
        selection: RtcTrackSelection::NativeRust,
        use_worker_process: true,
        worker_binary: Some(worker_bin),
        ..RtcTransportConfig::default()
    })
    .await?;

    let mut client = SkydiveClient::new(new_http_client(&base_url)?, transport, test_dispatcher());
    let mut request = BootstrapRequest::new("sd-fast");
    request.use_primary_dot_lookup = false;
    request.session_created_timeout = Duration::from_secs(10);

    let started = Instant::now();
    let err = client
        .connect_with_recorder(&request, Some(&recorder))
        .await
        .expect_err("terminal remote close must fail handshake early");
    let elapsed = started.elapsed();
    eprintln!(
        "[scenario2-worker] elapsed_ms={} remote_opened={} remote_closed={} err={err}",
        elapsed.as_millis(),
        remote_dc_opened.load(Ordering::SeqCst),
        remote_closed.load(Ordering::SeqCst),
    );

    recorder
        .finalize(json!({ "connected": false, "error": err.to_string() }))
        .map_err(std::io::Error::other)?;
    server_handle.abort();
    if let Some(pc) = remote_holder.lock().unwrap().take() {
        let _ = pc.close().await;
    }

    assert!(
        remote_dc_opened.load(Ordering::SeqCst) > 0,
        "remote DC0 must have opened before closing"
    );
    assert!(
        remote_closed.load(Ordering::SeqCst) > 0,
        "remote peer must have executed explicit close()"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "expected worker early return + clean shutdown in < 2s (timeout was 10s), took {elapsed:?}: {err}"
    );
    match &err {
        SkydiveError::TransportClosed(msg) => {
            assert!(
                msg.contains("terminal failure") || msg.contains("closed"),
                "unexpected TransportClosed message: {msg}"
            );
            assert!(
                msg.contains("dc=closed")
                    || msg.contains("pc=closed")
                    || msg.contains("pc=failed")
                    || msg.contains("ice=closed")
                    || msg.contains("ice=failed")
                    || msg.contains("sctp=closed"),
                "early-return error missing terminal state snapshot: {msg}"
            );
            assert!(
                msg.contains("next_step=check_remote_peer_close_or_sctp_dc0"),
                "early-return error missing post-ICE close next_step: {msg}"
            );
            assert_zero_sensitive_leak(msg, &[]);
        }
        other => panic!("expected SkydiveError::TransportClosed, got {other:?}"),
    }

    let (raw_trace, trace_lines) = read_trace_lines(&trace_path)?;
    assert_zero_sensitive_leak(&raw_trace, &[]);
    assert_monotonic_handshake_trace(&trace_lines);
    let terminal_event = trace_lines
        .iter()
        .find(|line| {
            line["kind"] == "rtc.handshake" && line["data"]["stage"] == "terminal_failure"
        })
        .expect("trace must record rtc.handshake terminal_failure event");
    assert_eq!(
        terminal_event["data"]["next_step"],
        "check_remote_peer_close_or_sctp_dc0"
    );
    let (_audit, replay_events) = inspect_trace_for_replay(&trace_path)?;
    assert!(replay_events.is_empty());
    Ok(())
}

/// Scenario 3: Real local WebRTC connection + delayed `session.created` positive
/// path on the real isolated `cua-skydive-rtc` worker subprocess. Proves
/// monotonic `offer_created -> answer_applied -> ... -> dc_open -> session_created`
/// progression, millisecond worker `close()` shutdown (no 2 s stall), and full
/// replay compatibility.
#[tokio::test]
async fn scenario3_local_webrtc_connected_receives_session_created_and_full_trace()
-> Result<(), Box<dyn std::error::Error>> {
    let remote_holder: Arc<Mutex<Option<Arc<RTCPeerConnection>>>> = Arc::new(Mutex::new(None));
    let remote_for_handler = Arc::clone(&remote_holder);
    let session_id = "rtc_local_ok_3";

    let answer_fn: AnswerFn = Arc::new(move |offer_sdp: String| {
        let remote_for_handler = Arc::clone(&remote_for_handler);
        Box::pin(async move {
            let (remote_pc, remote_dc) = build_remote_peer().await?;
            let dc_sender = Arc::clone(&remote_dc);
            remote_dc.on_open(Box::new(move || {
                let dc_sender = Arc::clone(&dc_sender);
                Box::pin(async move {
                    // Delay slightly after DC open so late `session.created`
                    // arrives cleanly after `dc_open` milestone.
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let payload = json!({
                        "type": "session.created",
                        "session": {
                            "id": session_id,
                            "tools": [],
                            "keys": []
                        }
                    })
                    .to_string();
                    let _ = dc_sender.send_text(payload).await;
                })
            }));
            let answer_sdp = accept_offer_and_gather_answer(&remote_pc, offer_sdp).await?;
            *remote_for_handler.lock().unwrap() = Some(remote_pc);
            Ok(answer_sdp)
        })
    });

    let (base_url, server_handle) = start_signaling_server(session_id, answer_fn).await?;
    let tmp = TempDir::new()?;
    let recorder = open_test_recorder(tmp.path(), "scenario3_connected")?;
    let trace_path = recorder.trace_path().to_path_buf();

    let worker_bin = require_worker_binary_path();
    let transport = open_transport(&RtcTransportConfig {
        selection: RtcTrackSelection::NativeRust,
        use_worker_process: true,
        worker_binary: Some(worker_bin),
        ..RtcTransportConfig::default()
    })
    .await?;

    let mut client = SkydiveClient::new(new_http_client(&base_url)?, transport, test_dispatcher());
    let mut request = BootstrapRequest::new("sd-fast");
    request.use_primary_dot_lookup = false;
    request.session_created_timeout = Duration::from_secs(8);

    let outcome = client
        .connect_with_recorder(&request, Some(&recorder))
        .await?;
    assert_eq!(outcome.session_id, session_id);

    let diag = client
        .last_handshake_diagnostics()
        .expect("handshake diagnostics must be populated on success")
        .clone();
    let summary = diag.summary_line(None, None);
    eprintln!("[scenario3-worker] summary={summary}");
    assert!(
        !summary.contains("next_step="),
        "successful session_created summary must not emit failure next_step: {summary}"
    );
    assert!(
        matches!(diag.ice_connection_state.as_str(), "connected" | "completed"),
        "expected connected/completed ICE state, got {diag:?}"
    );
    assert_eq!(diag.dtls_state, "connected", "unexpected dtls state: {diag:?}");
    assert_eq!(diag.sctp_state, "connected", "unexpected sctp state: {diag:?}");
    assert_eq!(
        diag.data_channel_ready_state, "open",
        "unexpected dc state: {diag:?}"
    );
    assert!(
        diag.ice_selected_pair,
        "expected selected ICE candidate pair: {diag:?}"
    );
    assert_eq!(
        diag.first_inbound_event_type.as_deref(),
        Some("session.created")
    );

    let close_started = Instant::now();
    client.transport_arc().close().await?;
    let close_elapsed = close_started.elapsed();
    eprintln!(
        "[scenario3-worker] close_elapsed_ms={}",
        close_elapsed.as_millis()
    );
    assert!(
        close_elapsed < Duration::from_secs(1),
        "worker close() must finish in < 1s without hitting 2s writer timeout, took {close_elapsed:?}"
    );

    recorder
        .finalize(json!({ "connected": true, "session_id": outcome.session_id }))
        .map_err(std::io::Error::other)?;
    server_handle.abort();
    if let Some(pc) = remote_holder.lock().unwrap().take() {
        let _ = pc.close().await;
    }

    let (raw_trace, trace_lines) = read_trace_lines(&trace_path)?;
    assert_zero_sensitive_leak(&raw_trace, &[]);
    assert_monotonic_handshake_trace(&trace_lines);

    let created_diag = trace_lines
        .iter()
        .find(|line| line["kind"] == "rtc.handshake" && line["data"]["stage"] == "session_created")
        .expect("trace must record rtc.handshake session_created milestone");
    assert!(
        created_diag["data"].get("next_step").is_none(),
        "successful session_created event must not carry failure next_step: {created_diag}"
    );
    let td = &created_diag["data"]["diagnostics"];
    assert!(
        matches!(
            td["ice_connection_state"].as_str(),
            Some("connected" | "completed")
        ),
        "trace missing ice=connected: {td}"
    );
    assert_eq!(td["data_channel_ready_state"], "open");
    assert_eq!(td["ice_selected_pair"], true);
    assert_eq!(td["first_inbound_event_type"], "session.created");

    let (_audit, replay_events) = inspect_trace_for_replay(&trace_path)?;
    assert_eq!(replay_events.len(), 1);
    assert_eq!(replay_events[0].event["type"], "session.created");
    Ok(())
}

/// Scenario 4: DataChannel open but server never sends `session.created`.
/// Proves diagnostics cleanly separate a working WebRTC transport (`dc=open`,
/// `dtls=connected`, `sctp=connected`, `selected_pair=true`) from an ICE stall.
#[tokio::test]
async fn scenario4_dc_open_without_session_created_reports_dc_open_on_timeout()
-> Result<(), Box<dyn std::error::Error>> {
    let remote_holder: Arc<Mutex<Option<(Arc<RTCPeerConnection>, Arc<RTCDataChannel>)>>> =
        Arc::new(Mutex::new(None));
    let remote_for_handler = Arc::clone(&remote_holder);
    let remote_dc_opened = Arc::new(AtomicUsize::new(0));
    let remote_dc_opened_flag = Arc::clone(&remote_dc_opened);

    let answer_fn: AnswerFn = Arc::new(move |offer_sdp: String| {
        let remote_for_handler = Arc::clone(&remote_for_handler);
        let remote_dc_opened_flag = Arc::clone(&remote_dc_opened_flag);
        Box::pin(async move {
            let (remote_pc, remote_dc) = build_remote_peer().await?;
            remote_dc.on_open(Box::new(move || {
                let flag = Arc::clone(&remote_dc_opened_flag);
                Box::pin(async move {
                    flag.fetch_add(1, Ordering::SeqCst);
                    // Deliberately keep DC0 open and send no `session.created`.
                })
            }));
            let answer_sdp = accept_offer_and_gather_answer(&remote_pc, offer_sdp).await?;
            *remote_for_handler.lock().unwrap() = Some((remote_pc, remote_dc));
            Ok(answer_sdp)
        })
    });

    let (base_url, server_handle) =
        start_signaling_server("rtc_dc_open_silent_4", answer_fn).await?;
    let tmp = TempDir::new()?;
    let recorder = open_test_recorder(tmp.path(), "scenario4_dc_open_timeout")?;
    let trace_path = recorder.trace_path().to_path_buf();

    let worker_bin = require_worker_binary_path();
    let transport = open_transport(&RtcTransportConfig {
        selection: RtcTrackSelection::NativeRust,
        use_worker_process: true,
        worker_binary: Some(worker_bin),
        ..RtcTransportConfig::default()
    })
    .await?;

    let mut client = SkydiveClient::new(new_http_client(&base_url)?, transport, test_dispatcher());
    let mut request = BootstrapRequest::new("sd-fast");
    request.use_primary_dot_lookup = false;
    request.session_created_timeout = Duration::from_millis(1800);

    let err = client
        .connect_with_recorder(&request, Some(&recorder))
        .await
        .expect_err("open DC without session.created must time out");
    let err_text = err.to_string();
    eprintln!(
        "[scenario4] remote_dc_opened={} err={err_text}",
        remote_dc_opened.load(Ordering::SeqCst)
    );

    recorder
        .finalize(json!({ "connected": false, "error": err_text }))
        .map_err(std::io::Error::other)?;
    server_handle.abort();
    if let Some((pc, _dc)) = remote_holder.lock().unwrap().take() {
        let _ = pc.close().await;
    }

    assert!(
        matches!(err, SkydiveError::Timeout(_)),
        "expected SkydiveError::Timeout, got {err:?}"
    );
    assert!(
        remote_dc_opened.load(Ordering::SeqCst) > 0,
        "remote DC0 must actually have reached Open before client timed out"
    );
    for expected in [
        "stage=waiting_session_created",
        "budget_ms=1800",
        "dtls=connected",
        "sctp=connected",
        "dc=open",
        "selected_pair=true",
        "next_step=check_gateway_forwarding_and_upstream_session_created",
    ] {
        assert!(
            err_text.contains(expected),
            "timeout error missing {expected:?}: {err_text}"
        );
    }
    assert_zero_sensitive_leak(&err_text, &[]);

    let (raw_trace, trace_lines) = read_trace_lines(&trace_path)?;
    assert_zero_sensitive_leak(&raw_trace, &[]);
    assert_monotonic_handshake_trace(&trace_lines);

    let timeout_event = trace_lines
        .iter()
        .find(|line| line["kind"] == "rtc.handshake" && line["data"]["stage"] == "timeout")
        .expect("trace must record rtc.handshake timeout snapshot");
    assert_eq!(
        timeout_event["data"]["next_step"],
        "check_gateway_forwarding_and_upstream_session_created"
    );
    let diag = &timeout_event["data"]["diagnostics"];
    assert!(
        matches!(
            diag["ice_connection_state"].as_str(),
            Some("connected" | "completed")
        ),
        "expected connected/completed ICE in timeout trace: {diag}"
    );
    assert_eq!(diag["dtls_state"], "connected");
    assert_eq!(diag["sctp_state"], "connected");
    assert_eq!(diag["data_channel_ready_state"], "open");
    assert_eq!(diag["ice_selected_pair"], true);
    assert!(
        diag.get("first_inbound_event_type").is_none()
            || diag["first_inbound_event_type"].is_null(),
        "expected no inbound event type when server stayed silent: {diag}"
    );

    let (_audit, replay_events) = inspect_trace_for_replay(&trace_path)?;
    assert!(replay_events.is_empty());
    Ok(())
}

/// Unknown inbound event `type` before `session.created` must be preserved
/// verbatim in local diagnostics, `Timeout` error, and `dc.recv` trace so
/// operators can immediately see what the remote peer actually sent.
#[tokio::test]
async fn handshake_preserves_unknown_inbound_event_type_verbatim_for_debugging()
-> Result<(), Box<dyn std::error::Error>> {
    let remote_holder: Arc<Mutex<Option<(Arc<RTCPeerConnection>, Arc<RTCDataChannel>)>>> =
        Arc::new(Mutex::new(None));
    let remote_for_handler = Arc::clone(&remote_holder);
    let sent_unknown = Arc::new(AtomicUsize::new(0));
    let sent_unknown_flag = Arc::clone(&sent_unknown);
    let raw_type = "custom.gateway.notice";
    let raw_detail = "waiting_for_upstream_slot_42";

    let answer_fn: AnswerFn = Arc::new(move |offer_sdp: String| {
        let remote_for_handler = Arc::clone(&remote_for_handler);
        let sent_unknown_flag = Arc::clone(&sent_unknown_flag);
        Box::pin(async move {
            let (remote_pc, remote_dc) = build_remote_peer().await?;
            let dc_sender = Arc::clone(&remote_dc);
            remote_dc.on_open(Box::new(move || {
                let dc_sender = Arc::clone(&dc_sender);
                let flag = Arc::clone(&sent_unknown_flag);
                Box::pin(async move {
                    let frame = json!({
                        "type": raw_type,
                        "detail": raw_detail
                    })
                    .to_string();
                    if dc_sender.send_text(frame).await.is_ok() {
                        flag.fetch_add(1, Ordering::SeqCst);
                    }
                })
            }));
            let answer_sdp = accept_offer_and_gather_answer(&remote_pc, offer_sdp).await?;
            *remote_for_handler.lock().unwrap() = Some((remote_pc, remote_dc));
            Ok(answer_sdp)
        })
    });

    let (base_url, server_handle) =
        start_signaling_server("rtc_unknown_event_verbatim", answer_fn).await?;
    let tmp = TempDir::new()?;
    let recorder = open_test_recorder(tmp.path(), "unknown_event_verbatim")?;
    let trace_path = recorder.trace_path().to_path_buf();

    let worker_bin = require_worker_binary_path();
    let transport = open_transport(&RtcTransportConfig {
        selection: RtcTrackSelection::NativeRust,
        use_worker_process: true,
        worker_binary: Some(worker_bin),
        ..RtcTransportConfig::default()
    })
    .await?;

    let mut client = SkydiveClient::new(new_http_client(&base_url)?, transport, test_dispatcher());
    let mut request = BootstrapRequest::new("sd-fast");
    request.use_primary_dot_lookup = false;
    request.session_created_timeout = Duration::from_millis(1600);

    let err = client
        .connect_with_recorder(&request, Some(&recorder))
        .await
        .expect_err("unknown inbound frame without session.created must time out");
    let err_text = err.to_string();
    eprintln!(
        "[unknown_verbatim] sent={} err={err_text}",
        sent_unknown.load(Ordering::SeqCst)
    );

    recorder
        .finalize(json!({ "connected": false, "error": err_text }))
        .map_err(std::io::Error::other)?;
    server_handle.abort();
    if let Some((pc, _dc)) = remote_holder.lock().unwrap().take() {
        let _ = pc.close().await;
    }

    assert!(sent_unknown.load(Ordering::SeqCst) > 0);
    assert!(matches!(err, SkydiveError::Timeout(_)));
    assert!(
        err_text.contains(&format!("first_inbound={raw_type}")),
        "expected verbatim first_inbound={raw_type} in {err_text}"
    );
    assert!(
        err_text.contains("next_step=check_gateway_forwarding_and_upstream_session_created"),
        "expected DC-open next_step in {err_text}"
    );

    let (raw_trace, trace_lines) = read_trace_lines(&trace_path)?;
    assert_monotonic_handshake_trace(&trace_lines);
    assert!(
        raw_trace.contains(raw_detail),
        "local dc.recv trace must keep real inbound frame detail for debugging: {raw_trace}"
    );
    let timeout_event = trace_lines
        .iter()
        .find(|line| line["kind"] == "rtc.handshake" && line["data"]["stage"] == "timeout")
        .expect("trace must record timeout rtc.handshake event");
    assert_eq!(
        timeout_event["data"]["diagnostics"]["first_inbound_event_type"],
        raw_type
    );
    Ok(())
}

/// Pre-`session.created` remote `error` and `session.closed` frames (including
/// >320-char CJK messages) must preserve their full `error.message` / `reason`
/// verbatim without 300-char `...` truncation in returned `TransportClosed`,
/// local `dc.recv` trace, and `manifest.json`, alongside the WebRTC handshake
/// layer snapshot and stage-specific `next_step`.
#[tokio::test]
async fn handshake_preserves_remote_error_and_session_closed_details_for_debugging()
-> Result<(), Box<dyn std::error::Error>> {
    struct Case {
        session_id: &'static str,
        frame: Value,
        expected_detail: String,
        expected_tail: &'static str,
        expected_first_inbound: &'static str,
        expected_trace_stage: &'static str,
        expected_cause: &'static str,
        expected_next_step: &'static str,
    }

    let long_err_tail = "审查关键尾句_err";
    let long_err_message = format!("{} {long_err_tail}", "上游诊断记录，".repeat(46));
    assert!(
        long_err_message.chars().count() > 320,
        "test message must exceed legacy 300-char truncation cap"
    );

    let long_closed_tail = "审查关键尾句_closed";
    let long_closed_reason = format!("{} {long_closed_tail}", "对端关闭诊断，".repeat(46));
    assert!(
        long_closed_reason.chars().count() > 320,
        "test close reason must exceed 320 chars"
    );

    let cases = [
        Case {
            session_id: "rtc_err_verbatim",
            frame: json!({
                "type": "error",
                "error": {
                    "code": "upstream_rejected",
                    "message": long_err_message,
                }
            }),
            expected_detail: long_err_message,
            expected_tail: long_err_tail,
            expected_first_inbound: "error",
            expected_trace_stage: "server_error",
            expected_cause: "server_error",
            expected_next_step: "check_gateway_upstream_error",
        },
        Case {
            session_id: "rtc_closed_verbatim",
            frame: json!({
                "type": "session.closed",
                "reason": long_closed_reason,
            }),
            expected_detail: long_closed_reason,
            expected_tail: long_closed_tail,
            expected_first_inbound: "session.closed",
            expected_trace_stage: "session_closed",
            expected_cause: "remote_session_closed",
            expected_next_step: "check_gateway_session_close_reason",
        },
    ];

    let worker_bin = require_worker_binary_path();

    for case in cases {
        let remote_holder: Arc<Mutex<Option<(Arc<RTCPeerConnection>, Arc<RTCDataChannel>)>>> =
            Arc::new(Mutex::new(None));
        let remote_for_handler = Arc::clone(&remote_holder);
        let frame_text = case.frame.to_string();

        let answer_fn: AnswerFn = Arc::new(move |offer_sdp: String| {
            let remote_for_handler = Arc::clone(&remote_for_handler);
            let frame_text = frame_text.clone();
            Box::pin(async move {
                let (remote_pc, remote_dc) = build_remote_peer().await?;
                let dc_sender = Arc::clone(&remote_dc);
                remote_dc.on_open(Box::new(move || {
                    let dc_sender = Arc::clone(&dc_sender);
                    let frame_text = frame_text.clone();
                    Box::pin(async move {
                        let _ = dc_sender.send_text(frame_text).await;
                    })
                }));
                let answer_sdp = accept_offer_and_gather_answer(&remote_pc, offer_sdp).await?;
                *remote_for_handler.lock().unwrap() = Some((remote_pc, remote_dc));
                Ok(answer_sdp)
            })
        });

        let (base_url, server_handle) =
            start_signaling_server(case.session_id, answer_fn).await?;
        let tmp = TempDir::new()?;
        let recorder = open_test_recorder(tmp.path(), case.session_id)?;
        let trace_path = recorder.trace_path().to_path_buf();
        let manifest_path = recorder.manifest_path().to_path_buf();

        let transport = open_transport(&RtcTransportConfig {
            selection: RtcTrackSelection::NativeRust,
            use_worker_process: true,
            worker_binary: Some(worker_bin.clone()),
            ..RtcTransportConfig::default()
        })
        .await?;

        let mut client =
            SkydiveClient::new(new_http_client(&base_url)?, transport, test_dispatcher());
        let mut request = BootstrapRequest::new("sd-fast");
        request.use_primary_dot_lookup = false;
        request.session_created_timeout = Duration::from_secs(8);

        let started = Instant::now();
        let err = client
            .connect_with_recorder(&request, Some(&recorder))
            .await
            .expect_err("remote error/session.closed before session.created must fail");
        let elapsed = started.elapsed();
        let err_text = err.to_string();
        eprintln!(
            "[verbatim_case:{}] elapsed_ms={} detail_chars={} err_chars={}",
            case.session_id,
            elapsed.as_millis(),
            case.expected_detail.chars().count(),
            err_text.chars().count(),
        );

        recorder
            .finalize(json!({ "connected": false, "error": err_text }))
            .map_err(std::io::Error::other)?;
        server_handle.abort();
        if let Some((pc, _dc)) = remote_holder.lock().unwrap().take() {
            let _ = pc.close().await;
        }

        assert!(
            elapsed < Duration::from_secs(2),
            "case {} must fail early + close worker promptly, took {elapsed:?}",
            case.session_id
        );
        assert!(
            matches!(err, SkydiveError::TransportClosed(_)),
            "expected TransportClosed for {}, got {err:?}",
            case.session_id
        );
        assert!(
            err_text.contains(&case.expected_detail) && err_text.contains(case.expected_tail),
            "error must preserve full >320-char remote detail without truncation: {err_text}"
        );
        assert!(
            !err_text.contains("..."),
            "error must not contain 300-char ellipsis truncation: {err_text}"
        );
        assert!(
            err_text.contains(&format!("first_inbound={}", case.expected_first_inbound)),
            "missing first_inbound in {err_text}"
        );
        assert!(
            err_text.contains(&format!("next_step={}", case.expected_next_step)),
            "missing next_step in {err_text}"
        );

        let (raw_trace, trace_lines) = read_trace_lines(&trace_path)?;
        let raw_manifest = std::fs::read_to_string(&manifest_path)?;
        assert_monotonic_handshake_trace(&trace_lines);
        assert!(
            raw_trace.contains(&case.expected_detail) && raw_trace.contains(case.expected_tail),
            "local trace dc.recv must preserve full >320-char remote detail: {raw_trace}"
        );
        assert!(
            raw_manifest.contains(&case.expected_detail)
                && raw_manifest.contains(case.expected_tail),
            "manifest.json must preserve full >320-char remote detail without truncation: {raw_manifest}"
        );
        assert!(
            !raw_manifest.contains("..."),
            "manifest.json must not contain 300-char ellipsis truncation: {raw_manifest}"
        );
        let event = trace_lines
            .iter()
            .find(|line| {
                line["kind"] == "rtc.handshake"
                    && line["data"]["stage"] == case.expected_trace_stage
            })
            .expect("trace must record expected failure rtc.handshake stage");
        assert_eq!(event["data"]["cause"], case.expected_cause);
        assert_eq!(event["data"]["next_step"], case.expected_next_step);
    }
    Ok(())
}

/// R1-02 unit proof: `NativeRtcSession` callbacks hold only `Weak` PC/DC
/// references so `close()` + `drop(session)` immediately releases all cloned
/// event senders and `rx.recv()` reaches EOF in milliseconds (zero Arc cycle).
#[tokio::test]
async fn r1_02_native_rtc_session_drop_releases_event_channel_without_cycle()
-> Result<(), Box<dyn std::error::Error>> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let session = NativeRtcSession::create(NativeRtcConfig::default(), tx.clone()).await?;
    let _offer = session.local_offer().await?;
    session.close().await?;
    let drop_started = Instant::now();
    drop(session);
    drop(tx);

    let eof = tokio::time::timeout(Duration::from_millis(500), async {
        while rx.recv().await.is_some() {}
    })
    .await;
    let drop_elapsed = drop_started.elapsed();
    eprintln!(
        "[r1_02_drop_eof] drop_to_eof_ms={}",
        drop_elapsed.as_millis()
    );
    assert!(
        eof.is_ok(),
        "NativeRtcSession callbacks leaked strong Arc cycle holding event tx open past 500ms"
    );
    Ok(())
}

/// R1-04 unit proof: `merge_from` rejects stale pre-answer snapshots while
/// preserving candidate counts, `normalize_inbound_event_type` keeps real event
/// types intact without mechanical whitelisting, and `next_step_hint_for_stage`
/// separates every handshake layer cleanly.
#[test]
fn r1_04_next_step_hints_and_monotonic_merge_cover_all_layers() {
    assert_eq!(
        normalize_inbound_event_type("session.created").as_deref(),
        Some("session.created")
    );
    assert_eq!(
        normalize_inbound_event_type("  custom.upstream.notice  ").as_deref(),
        Some("custom.upstream.notice")
    );
    assert_eq!(normalize_inbound_event_type("   "), None);

    let mut current = RtcHandshakeDiagnostics {
        last_stage: "answer_applied".to_owned(),
        ice_connection_state: "checking".to_owned(),
        ..RtcHandshakeDiagnostics::default()
    };
    let stale_offer = RtcHandshakeDiagnostics {
        last_stage: "offer_created".to_owned(),
        ice_connection_state: "new".to_owned(),
        offer_candidates: Some(summarize_sdp_candidates(
            "a=candidate:1 1 udp 2130706431 192.0.2.1 5000 typ host\r\n",
        )),
        ..RtcHandshakeDiagnostics::default()
    };
    assert!(
        !current.merge_from(&stale_offer),
        "stale offer_created after answer_applied must be rejected"
    );
    assert_eq!(current.last_stage, "answer_applied");
    assert_eq!(current.ice_connection_state, "checking");
    assert_eq!(
        current.offer_candidates.as_ref().map(|c| c.total),
        Some(1),
        "missing offer_candidates should still backfill from stale snapshot"
    );

    // Layer-specific next_step discrimination:
    assert_eq!(
        current.next_step_hint_for_stage(Some("waiting_session_created")),
        Some("check_ice_candidates_udp_return_path_and_relay")
    );

    let dtls_pending = RtcHandshakeDiagnostics {
        ice_connection_state: "connected".to_owned(),
        ice_selected_pair: true,
        dtls_state: "connecting".to_owned(),
        ..RtcHandshakeDiagnostics::default()
    };
    assert_eq!(
        dtls_pending.next_step_hint_for_stage(Some("waiting_session_created")),
        Some("check_dtls_handshake_after_ice")
    );

    let dtls_failed = RtcHandshakeDiagnostics {
        ice_connection_state: "connected".to_owned(),
        ice_selected_pair: true,
        dtls_state: "failed".to_owned(),
        ..RtcHandshakeDiagnostics::default()
    };
    assert_eq!(
        dtls_failed.next_step_hint_for_stage(Some("waiting_session_created")),
        Some("check_dtls_handshake_and_fingerprint")
    );

    let sctp_pending = RtcHandshakeDiagnostics {
        ice_connection_state: "connected".to_owned(),
        ice_selected_pair: true,
        dtls_state: "connected".to_owned(),
        sctp_state: "connecting".to_owned(),
        data_channel_ready_state: "connecting".to_owned(),
        ..RtcHandshakeDiagnostics::default()
    };
    assert_eq!(
        sctp_pending.next_step_hint_for_stage(Some("waiting_session_created")),
        Some("check_sctp_and_dc0_open")
    );

    let dc_open = RtcHandshakeDiagnostics {
        ice_connection_state: "connected".to_owned(),
        ice_selected_pair: true,
        dtls_state: "connected".to_owned(),
        sctp_state: "connected".to_owned(),
        data_channel_ready_state: "open".to_owned(),
        ..RtcHandshakeDiagnostics::default()
    };
    assert_eq!(
        dc_open.next_step_hint_for_stage(Some("waiting_session_created")),
        Some("check_gateway_forwarding_and_upstream_session_created")
    );
    assert_eq!(
        dc_open.next_step_hint_for_stage(Some("session_created")),
        None
    );
}
