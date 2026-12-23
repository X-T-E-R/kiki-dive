#![cfg(feature = "skydive-client")]

//! Live CPR L2 contract test (explicitly `#[ignore]`).
//!
//! Run only with an authorized relay endpoint, key, and relay IP:
//! `CPR_L2_BASE_URL=https://... CPR_L2_KEY_PATH=/path/to/key CPR_L2_RELAY_IP=<ip> cargo test --manifest-path crates/cua-brain/Cargo.toml --features skydive-client --test skydive_l2_live -- --ignored --nocapture`
//!
//! Optional `CPR_L2_RELAY_PORT_MIN` / `CPR_L2_RELAY_PORT_MAX` override the
//! expected relay candidate port range (defaults to `40000..=40031`).
//! The credential is read from `CPR_L2_KEY_PATH` (defaulting to
//! `skydive-l2-test.key` in the current directory) and is never
//! printed, logged, or embedded in errors. Missing/unreadable/empty key input
//! fails the ignored test instead of reporting a false pass. Desktop control is
//! replaced by a recording mock E1 sink; the RTC media track defaults to the
//! isolated credential-free worker process.
//!
//! This test is a network-loopback contract over a synthetic RGB picture and a
//! recording E1 sink. It verifies P2/P3/P4, P1 direct/relay signaling, media
//! transmission, and command/result frames. It does not represent physical
//! desktop keyboard/mouse input or a real E1 action receipt.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_brain::contracts::{E1ActionReceipt, E1ActionStatus};
use cua_brain::skydive::cpr_http::{
    CprClientConfig, CprError, CprHttpClient, DEFAULT_BASE_URL, SkydiveMediaMode,
    sanitize_remote_text,
};
use cua_brain::skydive::dispatcher::{
    AutoElapsedConfirmation, DispatcherConfig, E1ControlSink, SkydiveDispatcher, SleepModel,
};
use cua_brain::skydive::protocol::CloseReason;
use cua_brain::skydive::state_store::SkydiveStateStore;
use cua_brain::skydive::transport::{
    RtcTrackSelection, RtcTransportConfig, TransportEvent, TransportStats, open_transport,
};
use cua_brain::skydive::{BootstrapRequest, SkydiveClient, SkydiveError};
use cua_contract::{CoreAction, ExecutionEpoch, Rect};

const DEFAULT_L2_KEY_PATH: &str = "skydive-l2-test.key";
const LIVE_WINDOW: Duration = Duration::from_secs(120);
const DEFAULT_RELAY_IP: &str = "203.0.113.10";

fn configured_relay_ip() -> String {
    std::env::var("CPR_L2_RELAY_IP")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_RELAY_IP.to_owned())
}

/// Loads the L2 credential strictly: missing, unreadable, or empty input is a
/// hard error so `--ignored` can never turn a missing key into a green pass.
fn load_l2_key_strict(path: Option<&Path>) -> Result<String, String> {
    let resolved = match path {
        Some(explicit) => explicit.to_path_buf(),
        None => std::env::var("CPR_L2_KEY_PATH")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map_or_else(|| PathBuf::from(DEFAULT_L2_KEY_PATH), PathBuf::from),
    };
    let raw = std::fs::read_to_string(&resolved).map_err(|err| {
        format!(
            "L2 credential file {} is unavailable ({:?}); set CPR_L2_KEY_PATH to an authorized key file",
            resolved.display(),
            err.kind()
        )
    })?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "L2 credential file {} is empty; refusing to report a live pass",
            resolved.display()
        ));
    }
    Ok(trimmed.to_owned())
}

#[test]
fn l2_key_loader_fails_closed_on_missing_or_empty_file() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let missing = dir.path().join("missing-l2.key");
    let missing_error = load_l2_key_strict(Some(&missing));
    assert!(missing_error.is_err(), "missing key must be a hard error");
    let empty = dir.path().join("empty-l2.key");
    std::fs::write(&empty, "  \n\t\n")?;
    assert!(
        load_l2_key_strict(Some(&empty)).is_err(),
        "empty key file must be a hard error"
    );
    let good = dir.path().join("synthetic-l2.key");
    std::fs::write(&good, "cpr-synthetic-key-12345\n")?;
    assert_eq!(load_l2_key_strict(Some(&good))?, "cpr-synthetic-key-12345");
    Ok(())
}

fn sanitize_error(raw: &str, key: &str) -> String {
    sanitize_remote_text(raw, key)
}

fn truthy_env(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            let value = value.trim().to_ascii_lowercase();
            !(value.is_empty() || value == "0" || value == "false" || value == "no")
        })
        .unwrap_or(false)
}

fn configured_relay_port_range() -> (u32, u32) {
    let min = std::env::var("CPR_L2_RELAY_PORT_MIN")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(40000);
    let max = std::env::var("CPR_L2_RELAY_PORT_MAX")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(40031);
    (min, max.max(min))
}

fn extract_relay_candidate_ports(sdp: &str, relay_ip: &str) -> Vec<u32> {
    let (min_port, max_port) = configured_relay_port_range();
    let mut ports = Vec::new();
    for line in sdp.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("a=candidate:") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 6
                && parts[4] == relay_ip
                && let Ok(port) = parts[5].parse::<u32>()
                && (min_port..=max_port).contains(&port)
            {
                ports.push(port);
            }
        }
    }
    ports
}

fn sdp_matches_relay_endpoint(sdp: &str, relay_ip: &str) -> bool {
    let has_c_line = sdp.lines().any(|line| {
        line.trim()
            .strip_prefix("c=IN IP4 ")
            .is_some_and(|rest| rest.trim_start().starts_with(relay_ip))
    });
    let ports = extract_relay_candidate_ports(sdp, relay_ip);
    !ports.is_empty() && (has_c_line || !ports.is_empty())
}

struct LiveRecordingSink {
    actions: Arc<Mutex<Vec<CoreAction>>>,
}

impl E1ControlSink for LiveRecordingSink {
    fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
        self.actions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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

fn worker_transport_config() -> RtcTransportConfig {
    RtcTransportConfig {
        selection: RtcTrackSelection::NativeRust,
        use_worker_process: true,
        worker_binary: Some(PathBuf::from(env!("CARGO_BIN_EXE_cua-skydive-rtc"))),
        ..RtcTransportConfig::default()
    }
}

fn build_client(
    http: CprHttpClient,
    transport: Box<dyn cua_brain::skydive::SkydiveRtcTransport>,
    actions: Arc<Mutex<Vec<CoreAction>>>,
) -> Result<SkydiveClient, Box<dyn std::error::Error>> {
    let store = Arc::new(Mutex::new(SkydiveStateStore::open_in_memory()?));
    let dispatcher = SkydiveDispatcher::new(
        DispatcherConfig::new(
            1280,
            720,
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        )
        .with_sleep_model(SleepModel::Virtual),
        Box::new(LiveRecordingSink { actions }),
        Box::new(AutoElapsedConfirmation),
    )
    .with_state_store(store);
    Ok(SkydiveClient::new(http, transport, dispatcher))
}

struct SessionReport {
    stats: TransportStats,
    saw_ice_connected: bool,
    timed_out: bool,
    inbound_event_types: Vec<String>,
}

async fn drive_session(
    client: &mut SkydiveClient,
    label: &str,
    window: Duration,
) -> Result<SessionReport, Box<dyn std::error::Error>> {
    // Synthetic RGB test picture; this live harness does not touch the desktop.
    let mut frame_rgb = vec![24u8; 1280 * 720 * 3];
    for y in 40..140 {
        for x in 40..420 {
            let idx = (y * 1280 + x) * 3;
            frame_rgb[idx] = 64;
            frame_rgb[idx + 1] = 140;
            frame_rgb[idx + 2] = 220;
        }
    }
    client.request_keyframe().await?;
    let mut frame_tick = tokio::time::interval(Duration::from_millis(200));
    let deadline = tokio::time::Instant::now() + window;
    let mut timed_out = false;
    let mut saw_ice_connected = false;
    let mut inbound_event_types: Vec<String> = Vec::new();
    let mut frame_seq: u32 = 0;
    let mut post_result_deadline: Option<tokio::time::Instant> = None;

    loop {
        if client.is_closed() || client.dispatcher().close_reason().is_some() {
            break;
        }
        let now = tokio::time::Instant::now();
        if let Some(grace) = post_result_deadline
            && now >= grace
        {
            eprintln!("[{label}] closed-loop command/result confirmed; disconnecting cleanly");
            break;
        }
        if now >= deadline {
            timed_out = true;
            eprintln!("[{label}] session loop reached the {window:?} window; disconnecting");
            break;
        }
        tokio::select! {
            _ = frame_tick.tick() => {
                let pulse = ((frame_seq % 2) * 180 + 40) as u8;
                for y in 16..28 {
                    for x in 16..64 {
                        let idx = (y * 1280 + x) * 3;
                        frame_rgb[idx] = pulse;
                        frame_rgb[idx + 1] = 200;
                        frame_rgb[idx + 2] = 120;
                    }
                }
                if frame_seq % 15 == 0 {
                    let _ = client.request_keyframe().await;
                }
                let _ = client
                    .push_video_frame(
                        cua_brain::skydive::VideoPixelFormat::Rgb24,
                        1280,
                        720,
                        &frame_rgb,
                    )
                    .await;
                frame_seq = frame_seq.wrapping_add(1);
            }
            ev = client.recv_transport_event() => {
                match ev? {
                    Some(TransportEvent::DataMessage(raw)) => {
                        if let Ok(parsed) = cua_brain::skydive::protocol::parse_inbound_event(&raw) {
                            if inbound_event_types.len() < 32 {
                                inbound_event_types.push(parsed.event_type.clone());
                            }
                            eprintln!("[{label}] inbound event: type={}", parsed.event_type);
                        }
                        let outbound = client.process_event(&raw).await?;
                        if !outbound.is_empty() {
                            eprintln!(
                                "[{label}] sent {} outbound event(s) (succeeded={} failed={} skipped={} result_frames={})",
                                outbound.len(),
                                client.commands_succeeded(),
                                client.commands_failed(),
                                client.commands_skipped(),
                                client.result_frames_sent()
                            );
                            if client.commands_succeeded() > 0
                                && client.result_frames_sent() > 0
                                && post_result_deadline.is_none()
                            {
                                post_result_deadline =
                                    Some(tokio::time::Instant::now() + Duration::from_secs(6));
                            }
                        }
                    }
                    Some(TransportEvent::IceState(state)) => {
                        eprintln!("[{label}] ICE state: {state}");
                        if state.eq_ignore_ascii_case("connected")
                            || state.eq_ignore_ascii_case("completed")
                        {
                            saw_ice_connected = true;
                        }
                    }
                    Some(TransportEvent::Closed(reason)) => {
                        eprintln!("[{label}] transport closed: {reason}");
                        break;
                    }
                    Some(TransportEvent::DataChannelClosed) | None => {
                        eprintln!("[{label}] data channel closed");
                        break;
                    }
                    Some(_) => {}
                }
            }
        }
    }
    let stats = client.stats().await.unwrap_or_default();
    if !client.is_closed() {
        let _ = client.disconnect(CloseReason::ClientClosed).await;
    }
    Ok(SessionReport {
        stats,
        saw_ice_connected,
        timed_out,
        inbound_event_types,
    })
}

fn assert_session_success(
    label: &str,
    client: &SkydiveClient,
    actions: &Arc<Mutex<Vec<CoreAction>>>,
    report: &SessionReport,
) {
    let action_count = actions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len();
    let overlay_annotations = client.dispatcher().ink().item_count();
    eprintln!(
        "[{label}] summary: frames_sent={} bytes_sent={} data_sent={} ice_connected={} commands_succeeded={} commands_failed={} commands_skipped={} result_frames_sent={} results_sent={} overlay_annotations={} recorded_e1_actions={} close_reason={:?} timed_out={} events={:?}",
        report.stats.frames_sent,
        report.stats.bytes_sent,
        report.stats.data_messages_sent,
        report.saw_ice_connected,
        client.commands_succeeded(),
        client.commands_failed(),
        client.commands_skipped(),
        client.result_frames_sent(),
        client.results_sent(),
        overlay_annotations,
        action_count,
        client.close_reason(),
        report.timed_out,
        report.inbound_event_types
    );
    assert!(
        report.stats.frames_sent > 0,
        "{label} must transmit at least one H.264 video frame over WebRTC"
    );
    assert!(
        client.commands_succeeded() > 0,
        "{label} must receive and succeed at least one ready computer.commands entry"
    );
    assert!(
        client.result_frames_sent() > 0,
        "{label} must send at least one computer.command.results frame"
    );
    assert_eq!(
        client.commands_failed(),
        0,
        "{label} must not report failed commands"
    );
    assert!(
        !report.timed_out,
        "{label} must reach a clean result state before the live window expires"
    );
    assert_eq!(
        client.close_reason(),
        Some(CloseReason::ClientClosed),
        "{label} must disconnect as CloseReason::ClientClosed"
    );
    // Scope: synthetic RGB picture plus recording E1 sink over a real network
    // loopback. This is not evidence of physical desktop keyboard/mouse input.
}

#[ignore = "live CPR L2 test; run explicitly with --ignored --nocapture"]
#[tokio::test]
async fn skydive_l2_live_contract() -> Result<(), Box<dyn std::error::Error>> {
    let key = load_l2_key_strict(None)
        .map_err(|err| -> Box<dyn std::error::Error> { err.into() })?;
    let base_url = std::env::var("CPR_L2_BASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
    let model = std::env::var("CPR_L2_MODEL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "sd-fast".to_owned());
    eprintln!("[L2] starting live contract: base_url={base_url} model={model} key_loaded=true");

    // (a) P2 Primary Dot lookup.
    let direct_config = CprClientConfig::new(key.clone())
        .with_base_url(&base_url)
        .with_media_mode(SkydiveMediaMode::Direct);
    let http = CprHttpClient::new(direct_config)?;
    let dot = http.fetch_primary_dot().await.map_err(|err| {
        format!(
            "P2 primary dot lookup failed: {}",
            sanitize_error(&err.to_string(), &key)
        )
    })?;
    eprintln!(
        "[L2] P2 primary dot: available={} aeon_present={} thread_present={}",
        dot.available,
        dot.aeon_id.is_some(),
        dot.thread_id.is_some()
    );
    if dot.available {
        assert!(
            dot.aeon_id.as_deref().is_some_and(|id| !id.is_empty()),
            "P2 available=true must carry aeon_id"
        );
    }

    // (b) P3 usage endpoint.
    let usage = http.fetch_wham_usage().await.map_err(|err| {
        format!(
            "P3 wham usage failed: {}",
            sanitize_error(&err.to_string(), &key)
        )
    })?;
    eprintln!(
        "[L2] P3 wham usage: account_present={} user_present={} rate_limit_reached={:?} plan={:?}",
        usage.account_id.is_some(),
        usage.user_id.is_some(),
        usage.rate_limit_reached,
        usage.plan_type
    );
    assert!(
        usage.account_id.is_some(),
        "P3 wham usage must include account_id"
    );

    // (c) P1 direct over the default isolated worker process track.
    let transport = open_transport(&worker_transport_config()).await?;
    let actions = Arc::new(Mutex::new(Vec::new()));
    let mut client = build_client(http, transport, Arc::clone(&actions))?;
    let prompt = "Draw a single short overlay label saying 'Skydive L2 OK' at the top-left of the screen, then immediately call task.finish. Do not click, move the mouse, or type.";
    let request = BootstrapRequest::new(&model)
        .with_message(prompt)
        .with_reasoning_effort("low")
        .with_primary_dot_lookup(true)
        .with_session_created_timeout(Duration::from_secs(15));
    let outcome = client.connect(&request).await.map_err(|err| {
        format!(
            "P1 direct connect failed: {}",
            sanitize_error(&err.to_string(), &key)
        )
    })?;
    eprintln!(
        "[L2] P1 direct: http_status={} session_id_len={} echoed_media_mode={:?} dot_used={} platform={:?} keys={}",
        outcome.http_status,
        outcome.session_id.len(),
        outcome.echoed_media_mode,
        outcome.dot_id.is_some(),
        outcome.created.platform,
        outcome.created.keys.len()
    );
    assert_eq!(outcome.http_status, 201);
    assert!(!outcome.session_id.trim().is_empty());
    assert_eq!(
        outcome.echoed_media_mode.as_deref(),
        Some(SkydiveMediaMode::Direct.as_str()),
        "P1 direct must echo x-cpr-skydive-media-mode: direct"
    );
    assert!(
        outcome.created.platform.is_some() || !outcome.created.keys.is_empty(),
        "session.created must advertise computer capabilities"
    );
    let direct_report = drive_session(&mut client, "P1 direct", LIVE_WINDOW).await?;
    assert_session_success("P1 direct", &client, &actions, &direct_report);

    // (d) P1 cpr_relay over the isolated worker process track.
    if truthy_env("CPR_L2_SKIP_RELAY_MEDIA") {
        eprintln!(
            "[L2] P1 cpr_relay media phase skipped explicitly via CPR_L2_SKIP_RELAY_MEDIA"
        );
    } else {
        let relay_config = CprClientConfig::new(key.clone())
            .with_base_url(&base_url)
            .with_media_mode(SkydiveMediaMode::CprRelay);
        let relay_http = CprHttpClient::new(relay_config)?;
        let relay_transport = open_transport(&worker_transport_config()).await?;
        let relay_actions = Arc::new(Mutex::new(Vec::new()));
        let mut relay_client = build_client(relay_http, relay_transport, Arc::clone(&relay_actions))?;
        let relay_request = BootstrapRequest::new(&model)
            .with_message(prompt)
            .with_reasoning_effort("low")
            .with_primary_dot_lookup(true)
            .with_session_created_timeout(Duration::from_secs(15));
        match relay_client.connect(&relay_request).await {
            Ok(outcome) => {
                let relay_ip = configured_relay_ip();
                let relay_ports = extract_relay_candidate_ports(&outcome.answer_sdp, &relay_ip);
                eprintln!(
                    "[L2] P1 cpr_relay: http_status={} session_id_len={} echoed_media_mode={:?} relay_ip={relay_ip} relay_ports={relay_ports:?} relay_sdp_match={} platform={:?} keys={}",
                    outcome.http_status,
                    outcome.session_id.len(),
                    outcome.echoed_media_mode,
                    sdp_matches_relay_endpoint(&outcome.answer_sdp, &relay_ip),
                    outcome.created.platform,
                    outcome.created.keys.len()
                );
                assert_eq!(outcome.http_status, 201);
                assert!(!outcome.session_id.trim().is_empty());
                assert_eq!(
                    outcome.echoed_media_mode.as_deref(),
                    Some(SkydiveMediaMode::CprRelay.as_str()),
                    "P1 cpr_relay must echo x-cpr-skydive-media-mode: cpr_relay"
                );
                assert!(
                    sdp_matches_relay_endpoint(&outcome.answer_sdp, &relay_ip),
                    "P1 cpr_relay answer SDP must carry {relay_ip} with a candidate port in 40000..=40031"
                );
                assert!(
                    outcome.created.platform.is_some() || !outcome.created.keys.is_empty(),
                    "cpr_relay session.created must advertise computer capabilities"
                );
                let relay_report =
                    drive_session(&mut relay_client, "P1 cpr_relay", LIVE_WINDOW).await?;
                assert_session_success(
                    "P1 cpr_relay",
                    &relay_client,
                    &relay_actions,
                    &relay_report,
                );
            }
            Err(SkydiveError::Cpr(CprError::Http {
                status: 503,
                code,
                retryable,
                ..
            })) if code.as_deref() == Some("skydive_media_relay_unavailable") => {
                return Err(format!(
                    "P1 cpr_relay is unavailable on this gateway (HTTP 503 skydive_media_relay_unavailable, retryable={retryable}); failing instead of reporting a false pass (set CPR_L2_SKIP_RELAY_MEDIA=1 to skip the relay phase explicitly)"
                )
                .into());
            }
            Err(SkydiveError::Cpr(CprError::Http {
                status,
                code,
                retryable,
                ..
            })) => {
                return Err(format!(
                    "P1 cpr_relay failed with HTTP {status} code={code:?} retryable={retryable}; expected HTTP 201 with x-cpr-skydive-media-mode: cpr_relay"
                )
                .into());
            }
            Err(other) => {
                return Err(format!(
                    "P1 cpr_relay connect failed: {}",
                    sanitize_error(&other.to_string(), &key)
                )
                .into());
            }
        }
    }

    eprintln!("[L2] live contract complete");
    Ok(())
}
