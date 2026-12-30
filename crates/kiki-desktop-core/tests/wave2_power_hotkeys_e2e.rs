//! Wave 2-A falsifiable silent E2E contract tests for:
//! 1. Cold-start power-off zero-activity invariant + symmetric power-on proof (Daemon + DuplexGate)
//! 2. Off-state hot `AudioApplyConfig` never re-opening `AudioDuplexGate` authorization
//! 3. Four-dimensional orthogonality, stale `session_epoch` rejection, unconfirmed stop, idle takeover resume
//! 4. Physical hotkey normalization (`Ctrl+/` & `Ctrl+Shift+1`) + 4-group global hotkey dispatch
//! 5. Corrupt TOML no-overwrite guard, explicit backup+reset, P0-35 stale model cleanup,
//!    P0-21 provider credential probe, P0-22 LocalOauth vs Relay & `local_only`, log tail redaction,
//!    external URL allowlist
//! 6. Decoupled silent microphone level tester & handle release + `collect_audio_device_inventory`
//!
//! ABSOLUTE SILENCE: zero real speaker playback anywhere in this test suite.

mod common;

use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::Engine as _;
use common::{launch_daemon, run_alone, save_app_config_and_notify, save_app_config_core};
use cua_brain::key_ref::KeyRef;
use divekit_contract::{CoexistencePolicy, OverlaySessionState, SessionState};
use kiki_dive_contract::{AudioInputPatch, MicMode};
use kiki_dive_runtime::{
    audio::{AudioBackend, AudioError, MockAudio, Pcm},
    config::{
        AppConfig, CredentialsStore, EnvFileStore, ProviderConfig, RoleRoute, SecretValue,
        SkydiveAccessMethod,
    },
    control::{
        GlobalHotkeyEvent, PhysicalInputTracker, canonical_hotkey_display, normalize_hotkey_chord,
    },
    daemon::{
        DaemonIpc,
        ipc::{IpcRequest, IpcResponse, LocalIpcClient, spawn_ipc_server},
        watch::WatchState,
    },
    desktop::{FakeDesktop, InputEvent, InputKind, InputSource},
    overlay::HudOptions,
};
use futures::{StreamExt, future::BoxFuture, stream, stream::BoxStream};
use kiki_desktop_core::{
    assistant_power::{
        AssistantControlState, AssistantEngineKind, AssistantPhase, AssistantPowerState, AssistantSnapshot,
    },
    commands::{
        DesktopAppState, ModelProbe, collect_audio_device_inventory, dispatch_takeover_toggle_with_task,
        fetch_skydive_usage_impl, open_external_url, open_plugins_directory_impl,
        probe_provider_models, read_desktop_log_tail, remove_secret_impl,
        reset_corrupt_config_with_backup_core, save_secret_impl, set_assistant_mic_mode_impl,
        set_assistant_speaker_muted_impl, set_push_to_talk, start_assistant_session_impl,
        stop_assistant_session_impl, submit_capsule_task_impl,
    },
    mic_test::{MicLevelEvent, MicLevelTester, compute_pcm_rms_and_peak},
    skydive_oauth::OAUTH_TOKEN_REF,
    tray::tray_power_label_for_snapshot,
};
use kiki_dive_cli::resident_daemon::{Backends, launch_resident_daemon_with_backends};
use tokio::time::Instant;

// ---------------------------------------------------------------------------
// Minimal silent spies & loopback HTTP test server
// ---------------------------------------------------------------------------

struct SilentCaptureAudio {
    handle_open: Arc<AtomicBool>,
    samples: Vec<i16>,
}

struct DropGuardStream<S> {
    inner: S,
    handle_open: Arc<AtomicBool>,
}

impl<S> Drop for DropGuardStream<S> {
    fn drop(&mut self) {
        self.handle_open.store(false, Ordering::SeqCst);
    }
}

impl<S: futures::Stream + Unpin> futures::Stream for DropGuardStream<S> {
    type Item = S::Item;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.inner.poll_next_unpin(cx)
    }
}

impl AudioBackend for SilentCaptureAudio {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        self.handle_open.store(true, Ordering::SeqCst);
        let samples = self.samples.clone();
        let inner = Box::pin(stream::unfold(0u64, move |seq| {
            let chunk = samples.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Some((Ok(chunk), seq + 1))
            }
        }));
        Box::pin(DropGuardStream {
            inner,
            handle_open: Arc::clone(&self.handle_open),
        })
    }

    fn play_24k(&self, _pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        // Test backend MUST never output audible sound.
        Box::pin(async { Ok(()) })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async { Ok(()) })
    }

    fn is_playing(&self) -> bool {
        false
    }
}

struct LoopbackServer {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl LoopbackServer {
    fn start(status: u16, body: &'static str, require_auth: Option<&'static str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let reqs_clone = Arc::clone(&requests);
        let stop_clone = Arc::clone(&stop);

        std::thread::spawn(move || {
            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        let _ = sock.set_nonblocking(false);
                        let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 32_768 {
                            match sock.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let raw = String::from_utf8_lossy(&buf).to_string();
                        reqs_clone.lock().unwrap().push(raw.clone());
                        let authorized = require_auth.is_none_or(|expected| {
                            raw.to_ascii_lowercase()
                                .contains(&expected.to_ascii_lowercase())
                        });
                        let (code, resp_body) = if authorized {
                            (status, body)
                        } else {
                            (401, r#"{"error":"unauthorized"}"#)
                        };
                        let resp = format!(
                            "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        let _ = sock.write_all(resp.as_bytes());
                        let _ = sock.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://{addr}"),
            requests,
            stop,
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn make_unexpired_test_jwt() -> String {
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let payload_json = format!(
        r#"{{"email":"tester@example.com","exp":{exp},"https://api.openai.com/auth":{{"chatgpt_account_id":"acct_test_1","chatgpt_plan_type":"plus"}}}}"#
    );
    let payload =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
    format!("{header}.{payload}.sig_placeholder")
}

fn key_ev(key: &str, pressed: bool, at: Instant) -> InputEvent {
    InputEvent {
        kind: InputKind::Key {
            key: key.to_owned(),
            pressed,
        },
        source: InputSource::Physical,
        at,
        server_time_ms: None,
    }
}

// ---------------------------------------------------------------------------
// Test 1 & 2: Cold-start power-off zero-activity + symmetric power-on
//             + off-state hot AudioApplyConfig never re-opening duplex gate
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_start_power_off_zero_capture_and_off_state_audio_apply_stays_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut cfg = AppConfig::default();
    cfg.audio_input.mic_mode = Some(MicMode::Continuous);
    cfg.audio_input.system_audio = Some(true);
    cfg.control.wake_enabled = true;
    cfg.control.wake_words = vec!["kiki".to_owned()];
    cfg.watch.enabled = true;
    cfg.watch.condition = Some("screen shows error dialog".to_owned());
    cfg.watch.interval_ms = 250;

    let cfg_path = tmp.path().join("deskdive.toml");
    fs::write(&cfg_path, toml::to_string_pretty(&cfg).unwrap()).expect("write config");

    // 1. Embedded daemon cold-starts powered OFF even with Continuous mic + system audio + watch enabled.
    let server = launch_daemon(&cfg, tmp.path(), true, None).await;

    let delivery = server
        .delivery_service()
        .expect("embedded delivery service");
    let gate = delivery.duplex_gate();
    assert!(!server.is_assistant_power_active(), "cold start must be powered off");
    assert!(!gate.is_session_authorized(), "session auth must be false while off");
    assert!(!gate.is_mic_authorized(), "mic auth must be false while off");
    assert!(
        !gate.is_system_audio_authorized(),
        "system audio auth must be false while off"
    );

    #[cfg(windows)]
    let endpoint = std::path::PathBuf::from(format!(
        r"\\.\pipe\kiki-dive-wave2-power-{}",
        uuid::Uuid::new_v4()
    ));
    #[cfg(not(windows))]
    let endpoint = tmp.path().join("ipc-power");
    let ipc_handle = spawn_ipc_server(endpoint.clone(), server.clone()).expect("spawn ipc");
    let client = LocalIpcClient::new(endpoint.clone()).with_timeout(Duration::from_secs(2));

    let power_resp = client
        .request(IpcRequest::GetAssistantPower)
        .await
        .expect("query power");
    assert!(matches!(
        power_resp,
        IpcResponse::AssistantPowerState {
            active: false,
            session_authorized: false,
            mic_authorized: false,
            system_audio_authorized: false,
            ..
        }
    ));

    // Observe watcher while OFF: must stay Idle with 0 calls_used.
    tokio::time::sleep(Duration::from_millis(320)).await;
    if let Ok(IpcResponse::Status(st)) = client.status().await {
        assert_eq!(
            st.watch.calls_used, 0,
            "watcher must make 0 calls while assistant power is OFF"
        );
        assert_ne!(
            st.watch.state,
            WatchState::Watching,
            "watcher must not report active Watching while assistant power is OFF"
        );
    }

    // 2. Hot-applying AudioApplyConfig while OFF must NEVER silently re-open duplex gate!
    let apply_off = client
        .request(IpcRequest::AudioApplyConfig {
            channel: None,
            patch: Some(AudioInputPatch {
                mic_mode: Some(MicMode::Continuous),
                system_audio: Some(true),
                ..Default::default()
            }),
            force_local_only: false,
        })
        .await
        .expect("audio apply while off");
    assert!(matches!(apply_off, IpcResponse::Accepted));
    assert!(
        !gate.is_session_authorized()
            && !gate.is_mic_authorized()
            && !gate.is_system_audio_authorized(),
        "AudioApplyConfig while power=off MUST NOT re-open audio authorizations"
    );

    // 3. Symmetric positive proof: powering ON opens session + mic + system_audio authorizations.
    let on_resp = client
        .request(IpcRequest::SetAssistantPower {
            active: true,
            mic_mode: Some(MicMode::Continuous),
            system_audio: Some(true),
            enable_byok_background: Some(true),
        })
        .await
        .expect("power on");
    assert!(matches!(
        on_resp,
        IpcResponse::AssistantPowerState {
            active: true,
            session_authorized: true,
            mic_authorized: true,
            system_audio_authorized: true,
            ..
        }
    ));
    assert!(gate.is_session_authorized(), "power on must authorize session");
    assert!(gate.is_mic_authorized(), "continuous mic must authorize mic when on");
    assert!(
        gate.is_system_audio_authorized(),
        "system_audio must authorize system audio when on"
    );

    // Powering back OFF closes all authorizations immediately.
    let off_resp = client
        .request(IpcRequest::SetAssistantPower {
            active: false,
            mic_mode: None,
            system_audio: None,
            enable_byok_background: Some(false),
        })
        .await
        .expect("power off");
    assert!(matches!(
        off_resp,
        IpcResponse::AssistantPowerState {
            active: false,
            session_authorized: false,
            mic_authorized: false,
            system_audio_authorized: false,
            ..
        }
    ));
    assert!(
        !gate.is_session_authorized()
            && !gate.is_mic_authorized()
            && !gate.is_system_audio_authorized(),
        "power off must immediately revoke all audio authorizations"
    );

    server.cancellation_token().cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), ipc_handle).await;
}

// ---------------------------------------------------------------------------
// Test 3: Four-dimensional orthogonality, stale epoch rejection, unconfirmed
//         stop, idle takeover resume, mismatched session_id rejection
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn assistant_power_lifecycle_orthogonality_epoch_guard_and_idle_takeover() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());

    // Initial state is strictly Off & confirmed.
    let init = state.assistant_power.snapshot();
    assert_eq!(init.power, AssistantPowerState::Off);
    assert_eq!(init.control, AssistantControlState::Normal);
    assert!(init.confirmed);

    // Starting BYOK (chat) powers on daemon locally without firing any LLM request.
    let started = start_assistant_session_impl(&state, None, Some("chat".into()), None)
        .await
        .expect("start chat assistant");
    assert_eq!(started.power, AssistantPowerState::On);
    assert_eq!(started.engine, AssistantEngineKind::Chat);
    assert_eq!(started.actual.in_flight_requests, 0);
    assert_eq!(started.session_epoch, 1);

    // Orthogonal mic mode & speaker mute leave power == On.
    let mic_off = set_assistant_mic_mode_impl(&state, None, MicMode::Off)
        .await
        .expect("set mic off");
    assert_eq!(mic_off.power, AssistantPowerState::On);
    assert_eq!(mic_off.mic_mode, MicMode::Off);
    assert!(!mic_off.actual.capturing_mic);

    let spk_muted = set_assistant_speaker_muted_impl(&state, None, true)
        .await
        .expect("mute speaker");
    assert_eq!(spk_muted.power, AssistantPowerState::On);
    assert!(spk_muted.speaker_muted);

    // Human takeover enter & resume with NO active task returns Idle (NEVER Working!).
    let pause_receipt =
        dispatch_takeover_toggle_with_task(true, false, state.ipc_endpoint.clone()).await;
    assert!(pause_receipt.delivered);
    assert_eq!(pause_receipt.state, OverlaySessionState::Takeover);
    let took = state.assistant_power.apply_takeover(true);
    assert_eq!(took.control, AssistantControlState::Takeover);
    assert_eq!(took.power, AssistantPowerState::On);

    let resume_receipt =
        dispatch_takeover_toggle_with_task(false, false, state.ipc_endpoint.clone()).await;
    assert!(resume_receipt.delivered);
    assert_eq!(
        resume_receipt.state,
        OverlaySessionState::Idle,
        "resuming takeover with no active task MUST return Idle, never Working"
    );
    let resumed = state.assistant_power.apply_takeover(false);
    assert_eq!(resumed.control, AssistantControlState::Normal);
    assert_eq!(resumed.to_overlay_state(), OverlaySessionState::Idle);

    // Mismatched/stale session_id on submit_capsule_task_impl must be rejected cleanly.
    let mismatch = submit_capsule_task_impl(
        &state,
        "继续上一步".to_owned(),
        Some("chat".to_owned()),
        Some("non-existent-session-id".to_owned()),
    )
    .await;
    assert!(
        !mismatch.ok,
        "mismatched session_id must fail instead of silently spawning a new session"
    );

    // Ordinary stop does NOT trigger E-stop latch and invalidates old epoch=1 callbacks.
    let stopped = stop_assistant_session_impl(&state, None)
        .await
        .expect("stop assistant");
    assert_eq!(stopped.power, AssistantPowerState::Off);
    assert_eq!(stopped.control, AssistantControlState::Normal);
    assert!(stopped.confirmed);
    assert_eq!(stopped.activity_label, "已关闭");
    assert!(stopped.session_epoch > 1);

    // Stale callbacks with epoch=1 must be rejected unconditionally.
    assert!(state.assistant_power.update_in_flight(1, 1).is_none());
    assert!(state.assistant_power.set_audio_level(1, 0.85).is_none());

    // Unconfirmed stop MUST NOT display "已关闭".
    let (unconf_epoch, _, _) = state.assistant_power.begin_stop();
    let unconfirmed = state
        .assistant_power
        .finish_stop(unconf_epoch, false, Some("超时未确认".to_owned()))
        .expect("unconfirmed stop");
    assert!(!unconfirmed.confirmed);
    assert_ne!(unconfirmed.activity_label, "已关闭");
    assert!(unconfirmed.activity_label.contains("未确认"));

    // Independent E-stop latches EstopLatched; next explicit start clears it.
    let estopped = state.assistant_power.apply_estop(true, None);
    assert_eq!(estopped.control, AssistantControlState::EstopLatched);
    assert_eq!(estopped.power, AssistantPowerState::Off);
    let (_, _, restarting) = state.assistant_power.begin_start(AssistantEngineKind::Chat);
    assert_eq!(restarting.control, AssistantControlState::Normal);
    assert_eq!(restarting.power, AssistantPowerState::Starting);

    state.shutdown_embedded_daemon_async().await;
}

// ---------------------------------------------------------------------------
// Test 4: Physical key normalization (Ctrl+/ & Ctrl+Shift+1) & 4 global hotkeys
// ---------------------------------------------------------------------------

#[test]
fn physical_hotkey_normalization_and_four_group_dispatch() {
    // Ctrl+/ variants normalize identically.
    let slash_a = normalize_hotkey_chord("Ctrl+/").expect("Ctrl+/");
    let slash_b = normalize_hotkey_chord("Control+Slash").expect("Control+Slash");
    let slash_c = normalize_hotkey_chord("Ctrl+Divide").expect("Ctrl+Divide");
    let slash_d = normalize_hotkey_chord("Ctrl+?").expect("Ctrl+?");
    assert_eq!(slash_a, slash_b);
    assert_eq!(slash_a, slash_c);
    assert_eq!(slash_a, slash_d);
    assert_eq!(canonical_hotkey_display("Control+Slash"), Some("Ctrl+/".to_owned()));

    // Ctrl+Shift+1 variants (including Shift-produced '!' and Digit1) normalize identically.
    let ptt_a = normalize_hotkey_chord("Ctrl+Shift+1").expect("Ctrl+Shift+1");
    let ptt_b = normalize_hotkey_chord("Control+Shift+Digit1").expect("Control+Shift+Digit1");
    let ptt_c = normalize_hotkey_chord("Ctrl+Shift+!").expect("Ctrl+Shift+!");
    assert_eq!(ptt_a, ptt_b);
    assert_eq!(ptt_a, ptt_c);
    assert_eq!(
        canonical_hotkey_display("Control+Shift+Digit1"),
        Some("Ctrl+Shift+1".to_owned())
    );

    // 4-group dispatch + PTT release when modifier lifts BEFORE main key (never stuck!).
    let mut tracker = PhysicalInputTracker::default();
    tracker.set_hotkeys_config(
        Some("Ctrl+Shift+Space"),
        Some("Ctrl+/"),
        Some("Ctrl+Shift+1"),
        Some("Ctrl+Shift+Escape"),
        Duration::from_millis(350),
    );
    let policy = CoexistencePolicy::default();
    let now = Instant::now();
    let eval = |t: &mut PhysicalInputTracker, key: &str, pressed: bool| {
        t.evaluate_with_hotkeys(
            &policy,
            None,
            &key_ev(key, pressed, now),
            SessionState::Running,
            true,
            false,
            false,
        )
        .1
    };

    // 1. Summon: hold Ctrl, hold Shift, press Space
    let _ = eval(&mut tracker, "Ctrl", true);
    let _ = eval(&mut tracker, "Shift", true);
    assert_eq!(eval(&mut tracker, "Space", true), Some(GlobalHotkeyEvent::Summon));
    let _ = eval(&mut tracker, "Space", false);
    let _ = eval(&mut tracker, "Shift", false);

    // 2. Takeover via Ctrl+/ (Ctrl still held)
    assert_eq!(eval(&mut tracker, "slash", true), Some(GlobalHotkeyEvent::Takeover));
    let _ = eval(&mut tracker, "slash", false);

    // 3. PTT pressed via Ctrl+Shift+Digit1, released immediately when Ctrl lifts BEFORE Digit1!
    let _ = eval(&mut tracker, "Shift", true);
    assert_eq!(eval(&mut tracker, "digit1", true), Some(GlobalHotkeyEvent::PttPressed));
    assert_eq!(eval(&mut tracker, "Ctrl", false), Some(GlobalHotkeyEvent::PttReleased));
    // Subsequent lift of Digit1 & Shift is idempotent (no duplicate PttReleased).
    assert_eq!(eval(&mut tracker, "digit1", false), None);
    let _ = eval(&mut tracker, "Shift", false);

    // 4. E-stop via Ctrl+Shift+Escape
    let _ = eval(&mut tracker, "Ctrl", true);
    let _ = eval(&mut tracker, "Shift", true);
    assert_eq!(eval(&mut tracker, "Escape", true), Some(GlobalHotkeyEvent::Estop));
}

// ---------------------------------------------------------------------------
// Test 5: Corrupt TOML guard, P0-35 stale model, P0-21 probe credential,
//         P0-22 LocalOauth vs Relay + local_only, log tail redaction, URL guard
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_safety_p0_routes_log_redaction_and_external_url_allowlist() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());

    // 1. Corrupt TOML guard + explicit backup & reset.
    let corrupt = "version = 1\n[routing\nbroken = true";
    fs::write(state.config_path(), corrupt).expect("seed corrupt");
    assert!(
        save_app_config_core(&state, &AppConfig::default()).is_err(),
        "normal save must never overwrite corrupt TOML"
    );
    assert_eq!(fs::read_to_string(state.config_path()).unwrap(), corrupt);

    let (reset_snap, backup) =
        reset_corrupt_config_with_backup_core(&state).expect("backup & reset");
    assert!(reset_snap.can_overwrite_config);
    assert!(reset_snap.config_read_error.is_none());
    let backup_path = backup.expect("backup path created");
    assert_eq!(fs::read_to_string(&backup_path).unwrap(), corrupt);

    // 2. P0-35: Switching routing.brain provider strips stale old provider's WithModel.
    let mut cfg = AppConfig::default();
    cfg.providers.insert(
        "prov_a".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some("http://127.0.0.1:18080/v1".to_owned()),
            model: Some("gpt-old-a".to_owned()),
            credential_name: Some(KeyRef::new("PROVIDER_PROV_A_API_KEY").unwrap()),
            ..Default::default()
        },
    );
    cfg.providers.insert(
        "prov_b".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some("http://127.0.0.1:18081/v1".to_owned()),
            model: Some("deepseek-b".to_owned()),
            credential_name: Some(KeyRef::new("PROVIDER_PROV_B_API_KEY").unwrap()),
            ..Default::default()
        },
    );
    cfg.routing.brain = RoleRoute::WithModel {
        provider: "prov_a".to_owned(),
        model: "gpt-old-a".to_owned(),
    };
    save_app_config_core(&state, &cfg).expect("save prov_a");

    let mut switched = cfg.clone();
    switched.routing.brain = RoleRoute::WithModel {
        provider: "prov_b".to_owned(),
        model: "gpt-old-a".to_owned(), // stale old model!
    };
    let after_switch = save_app_config_core(&state, &switched).expect("save switched");
    assert_eq!(
        after_switch.config.routing.brain,
        RoleRoute::Named("prov_b".to_owned()),
        "switching brain provider must drop stale old provider model ID"
    );

    // 3. P0-21: probe_provider_models resolves stored provider credential even when key_env is None.
    let auth_server = LoopbackServer::start(
        200,
        r#"{"data":[{"id":"gpt-auth-1"},{"id":"gpt-auth-2"}]}"#,
        Some("Bearer sk-probe-secret-4242"),
    );
    let mut cfg_probe = after_switch.config.clone();
    cfg_probe.providers.insert(
        "myai".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some(format!("{}/v1", auth_server.url)),
            model: Some("gpt-auth-1".to_owned()),
            credential_name: Some(KeyRef::new("PROVIDER_MYAI_API_KEY").unwrap()),
            ..Default::default()
        },
    );
    save_app_config_core(&state, &cfg_probe).expect("save probe provider");
    save_secret_impl(&state, "provider:myai", "sk-probe-secret-4242").expect("save secret");

    let models = probe_provider_models(
        &state,
        ModelProbe {
            provider_id: Some("myai".to_owned()),
            endpoint: Some(format!("{}/v1", auth_server.url)),
            ..ModelProbe::default()
        },
    )
    .await
    .expect("probe should authenticate via stored provider credential");
    assert_eq!(models, vec!["gpt-auth-1".to_owned(), "gpt-auth-2".to_owned()]);

    // 4. P0-22: LocalOauth routes to OAuth endpoint (never relay!) and respects local_only.
    let oauth_server = LoopbackServer::start(
        200,
        r#"{"rate_limit_reached":false,"limit_window_seconds":18000}"#,
        None,
    );
    let relay_server = LoopbackServer::start(200, r#"{"rate_limit_reached":true}"#, None);
    let env_store = EnvFileStore::for_config_dir(&state.config_dir);
    env_store
        .store(OAUTH_TOKEN_REF, &SecretValue::new(make_unexpired_test_jwt()))
        .expect("store oauth jwt");
    env_store
        .store("CPR_SKYDIVE_CLIENT_KEY", &SecretValue::new("sk-relay-unused"))
        .expect("store relay key");

    let mut cfg_oauth = cfg_probe.clone();
    cfg_oauth.local_only = false;
    cfg_oauth.skydive.access_method = SkydiveAccessMethod::LocalOauth;
    cfg_oauth.ui.skydive_gateway.base_url = relay_server.url.clone();
    save_app_config_core(&state, &cfg_oauth).expect("save oauth cfg");

    let usage = fetch_skydive_usage_impl(&state, Some(&oauth_server.url))
        .await
        .expect("local oauth usage");
    assert!(!usage.rate_limit_reached);
    assert_eq!(oauth_server.requests().len(), 1, "OAuth server must receive request");
    assert_eq!(
        relay_server.requests().len(),
        0,
        "Relay server MUST receive 0 requests when access_method=local_oauth"
    );

    // local_only blocks external non-loopback SkyDive usage request.
    cfg_oauth.local_only = true;
    save_app_config_core(&state, &cfg_oauth).expect("save local_only");
    let blocked = fetch_skydive_usage_impl(&state, Some("https://chatgpt.com")).await;
    assert!(blocked.is_err(), "local_only must block non-loopback SkyDive request");

    // 5. read_desktop_log_tail preserves local log lines verbatim & supports both tail and full (lines=0) reads.
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    let mut log_content = String::new();
    for i in 0..120 {
        log_content.push_str(&format!("line {i} normal event\n"));
    }
    log_content.push_str("Authorization: Bearer sk-proj-supersecret1234567890abc\n");
    fs::write(run_dir.join("desktop.log"), log_content).expect("write log");

    let tail = read_desktop_log_tail(&state, Some(20));
    assert!(tail.ok);
    assert!(tail.truncated);
    assert_eq!(tail.lines.len(), 20);
    let joined = tail.lines.join("\n");
    assert!(
        joined.contains("Authorization: Bearer sk-proj-supersecret1234567890abc"),
        "desktop log tail preserves local log lines verbatim: {joined}"
    );
    let full_log = read_desktop_log_tail(&state, Some(0));
    assert!(full_log.ok);
    assert!(
        !full_log.truncated,
        "lines=0 must read full current file without truncation"
    );
    assert_eq!(full_log.lines.len(), 121);
    assert!(
        full_log
            .lines
            .join("\n")
            .contains("Authorization: Bearer sk-proj-supersecret1234567890abc"),
        "full log read preserves local log lines verbatim"
    );

    // 6. open_external_url strictly enforces http/https allowlist.
    assert!(!open_external_url("file:///C:/Windows/win.ini").ok);
    assert!(!open_external_url("javascript:alert(1)").ok);
    assert!(!open_external_url("cmd.exe /c calc").ok);
}

// ---------------------------------------------------------------------------
// Test 6: Decoupled silent mic level tester + handle drop + audio inventory
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decoupled_silent_mic_tester_emits_levels_and_releases_handle() {
    // Pure PCM math sanity check.
    let (zero_rms, zero_peak) = compute_pcm_rms_and_peak(&[0i16; 320]);
    assert_eq!(zero_rms, 0.0);
    assert_eq!(zero_peak, 0.0);
    let tone: Vec<i16> = (0..320)
        .map(|i| ((i as f32 * 0.25).sin() * 16_000.0) as i16)
        .collect();
    let (rms, peak) = compute_pcm_rms_and_peak(&tone);
    assert!(rms > 0.25 && rms < 0.45, "unexpected rms {rms}");
    assert!(peak > 0.45 && peak <= 0.55, "unexpected peak {peak}");

    // Live silent capture backend: works while assistant power is Off and drops handle on stop!
    let handle_open = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(SilentCaptureAudio {
        handle_open: Arc::clone(&handle_open),
        samples: tone,
    });
    let tester = MicLevelTester::new();
    let events: Arc<Mutex<Vec<MicLevelEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let ev_sink = Arc::clone(&events);

    let started = tester
        .start_with_backend(
            backend,
            None,
            Some("Mock Silent Mic".to_owned()),
            move |ev| ev_sink.lock().unwrap().push(ev),
        )
        .await;
    assert!(started.ok);
    assert!(handle_open.load(Ordering::SeqCst), "capture handle should be open");

    tokio::time::sleep(Duration::from_millis(180)).await;
    let live_events = events.lock().unwrap().clone();
    assert!(
        live_events.iter().any(|e| e.active && e.level > 0.2 && e.peak > 0.4),
        "expected non-zero active mic level event, got {live_events:?}"
    );

    let stopped = tester.stop().await;
    assert!(stopped.ok);
    assert!(
        !handle_open.load(Ordering::SeqCst),
        "stopping mic level test MUST drop the OS capture handle immediately"
    );

    // Inventory shape check (never panics on any host; default names may honestly be None
    // if the platform reports no default-flagged device).
    let inv = collect_audio_device_inventory();
    if let Some(ref def_in) = inv.default_input_device_name {
        assert!(inv.inputs.contains(def_in));
    }
    if let Some(ref def_out) = inv.default_output_device_name {
        assert!(inv.outputs.contains(def_out));
    }
}

// ---------------------------------------------------------------------------
// R1 Falsifiable Tests (A01, A02, A03, A04, A05, A08)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_a01_a02_strict_0_1_0_power_gate_against_independent_loopback_model_server() {
    use std::sync::atomic::AtomicUsize;

    let received_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&received_bodies);
    let request_count = Arc::new(AtomicUsize::new(0));
    let count_srv = Arc::clone(&request_count);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback model server");
    let addr = listener.local_addr().expect("local addr");
    listener.set_nonblocking(true).expect("nonblocking");
    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_srv_flag = Arc::clone(&stop_srv);

    let srv_handle = std::thread::spawn(move || {
        while !stop_srv_flag.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if stream.set_nonblocking(false).is_err() {
                        continue;
                    }
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos);
                        }
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break None,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let Some(header_end) = header_end else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]);
                    let mut content_length = 0usize;
                    for line in head.split("\r\n") {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body_bytes = buf[header_end + 4..].to_vec();
                    while body_bytes.len() < content_length {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => body_bytes.extend_from_slice(&chunk[..n]),
                        }
                    }
                    body_bytes.truncate(content_length);
                    bodies_srv
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&body_bytes).into_owned());
                    count_srv.fetch_add(1, Ordering::SeqCst);
                    let sse = concat!(
                        "data: {\"id\":\"chatcmpl-r1\",\"model\":\"local-mock\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"r1-verified-reply\"}}]}\n\n",
                        "data: {\"id\":\"chatcmpl-r1\",\"model\":\"local-mock\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    let mut cfg = AppConfig::default();
    cfg.local_only = true;
    cfg.audio_input.mic_mode = Some(MicMode::Continuous);
    cfg.routing.speech = RoleRoute::Named("disabled".to_owned());
    cfg.routing.decide = RoleRoute::Named("disabled".to_owned());
    cfg.routing.verify = RoleRoute::Named("disabled".to_owned());
    let chat_perms = cfg
        .tools
        .permissions
        .entry("chat".to_owned())
        .or_default();
    for key in ["desktop_input", "browser", "workspace", "terminal"] {
        chat_perms.insert(key.to_owned(), false);
    }
    cfg.providers.insert(
        "local_mock".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some(format!("http://{addr}/v1")),
            model: Some("local-mock".to_owned()),
            credential_name: None,
            api_key_env: None,
            ..ProviderConfig::default()
        },
    );
    cfg.routing.brain = RoleRoute::Named("local_mock".to_owned());
    state.save_config(&cfg).expect("save loopback config");

    // Pre-start the embedded daemon (still powered OFF!).
    state.ensure_embedded_daemon(None).await.expect("ensure embedded daemon");

    // (1) Power OFF -> MUST refuse and send ZERO requests to the independent model server.
    let off_attempt = submit_capsule_task_impl(&state, "before-power-on".into(), Some("chat".into()), None).await;
    assert!(!off_attempt.ok, "OFF state must reject prompt: {off_attempt:?}");
    assert_eq!(request_count.load(Ordering::SeqCst), 0, "OFF attempt must send 0 model requests");

    // (2) Power ON -> BYOK with speech=disabled must NOT lie about capturing_mic.
    let on_snap = start_assistant_session_impl(&state, None, Some("chat".into()), None)
        .await
        .expect("start chat");
    assert_eq!(on_snap.power, AssistantPowerState::On);
    assert!(
        !on_snap.actual.capturing_mic,
        "routing.speech=disabled MUST NOT report capturing_mic=true even when mic_mode=Continuous"
    );

    let on_attempt = submit_capsule_task_impl(&state, "while-powered-on".into(), Some("chat".into()), None).await;
    assert!(on_attempt.ok, "ON state must deliver to loopback model server: {on_attempt:?}");
    assert_eq!(request_count.load(Ordering::SeqCst), 1, "ON attempt must send exactly 1 model request");

    // (3) Power OFF -> MUST refuse again and send ZERO additional requests (0 / 1 / 0!).
    let stopped = stop_assistant_session_impl(&state, None).await.expect("stop chat");
    assert_eq!(stopped.power, AssistantPowerState::Off);
    assert!(stopped.confirmed);

    let after_stop = submit_capsule_task_impl(&state, "after-power-off".into(), Some("chat".into()), None).await;
    assert!(!after_stop.ok, "post-stop OFF state must reject prompt: {after_stop:?}");
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        1,
        "post-stop attempt must send 0 additional requests (strict 0/1/0)"
    );
    let bodies = received_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("while-powered-on"));
    assert!(!bodies[0].contains("before-power-on"));
    assert!(!bodies[0].contains("after-power-off"));

    // Also verify A02: starting BYOK with an unreachable model + initial_prompt does NOT drop the error.
    stop_srv.store(true, Ordering::SeqCst);
    let _ = srv_handle.join();
    let with_prompt = start_assistant_session_impl(
        &state,
        None,
        Some("chat".into()),
        Some("run with unreachable model".into()),
    )
    .await
    .expect("start with initial prompt");
    assert!(
        with_prompt.error.is_some(),
        "initial_prompt failure receipt must be surfaced on AssistantSnapshot.error: {with_prompt:?}"
    );
    let _ = stop_assistant_session_impl(&state, None).await;
    state.shutdown_embedded_daemon_async().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_a03_a04_skydive_engine_isolation_ptt_rebind_reset_and_independent_mic_mute() {
    use kiki_dive_runtime::audio::{UplinkAudioSource, UplinkFrameDecision};

    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_path = tmp.path().join("deskdive.toml");
    let mut cfg = AppConfig::default();
    cfg.watch.enabled = true;
    cfg.watch.condition = Some("any change".to_owned());
    cfg.audio_input.mic_mode = Some(MicMode::Ptt);
    cfg.audio_input.system_audio = Some(true);
    fs::write(&cfg_path, toml::to_string(&cfg).expect("toml")).expect("write cfg");

    let server = launch_daemon(&cfg, tmp.path(), true, None).await;

    #[cfg(windows)]
    let endpoint = std::path::PathBuf::from(format!(
        r"\\.\pipe\kiki-dive-r1-a0304-{}",
        uuid::Uuid::new_v4()
    ));
    #[cfg(not(windows))]
    let endpoint = tmp.path().join("r1-a0304.sock");

    let ipc_handle = spawn_ipc_server(endpoint.clone(), server.clone()).expect("spawn ipc");
    let client = LocalIpcClient::new(endpoint.clone()).with_timeout(Duration::from_secs(3));
    let delivery_svc = server
        .delivery_service()
        .expect("delivery service");
    let gate = Arc::clone(delivery_svc.duplex_gate());

    // A03: Enabling SkyDive (`enable_byok_background = false`) MUST NOT turn on BYOK Watcher.
    let sky_on = client
        .request(IpcRequest::SetAssistantPower {
            active: true,
            mic_mode: Some(MicMode::Ptt),
            system_audio: Some(true),
            enable_byok_background: Some(false),
        })
        .await
        .expect("sky power on");
    assert!(matches!(sky_on, IpcResponse::AssistantPowerState { active: true, .. }));
    assert!(server.is_assistant_power_active());
    assert!(
        !server.is_watcher_power_active(),
        "SkyDive power-on must keep BYOK passive Watcher OFF"
    );

    // A04: Hold PTT, then hot-reload hotkeys via ControlApplyConfig -> ptt_active MUST reset to false!
    let ptt_down = client
        .request(IpcRequest::AudioSetPushToTalk { active: true })
        .await
        .expect("ptt press");
    assert!(matches!(ptt_down, IpcResponse::Accepted));
    assert!(matches!(
        client.request(IpcRequest::AudioGetGateState).await.expect("gate state"),
        IpcResponse::AudioGateState { ptt_active: true, .. }
    ));

    let reloaded = client
        .request(IpcRequest::ControlApplyConfig)
        .await
        .expect("control apply config");
    assert!(matches!(reloaded, IpcResponse::Accepted));
    assert!(
        matches!(
            client.request(IpcRequest::AudioGetGateState).await.expect("gate state after rebind"),
            IpcResponse::AudioGateState { ptt_active: false, .. }
        ),
        "ControlApplyConfig hot rebind MUST release held PTT gate latch"
    );

    // A04: Muting microphone input MUST block Microphone frames while ALLOWING SystemLoopback!
    let apply_cont = client
        .request(IpcRequest::AudioApplyConfig {
            channel: None,
            patch: Some(AudioInputPatch {
                mic_mode: Some(MicMode::Continuous),
                system_audio: Some(true),
                ..Default::default()
            }),
            force_local_only: false,
        })
        .await
        .expect("apply continuous");
    assert!(matches!(apply_cont, IpcResponse::Accepted));

    let mute_mic = client
        .request(IpcRequest::AudioSetInputMuted { muted: true })
        .await
        .expect("mute mic");
    assert!(matches!(mute_mic, IpcResponse::Accepted));
    let tx_gen = gate.tx_generation();
    assert!(
        matches!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, tx_gen, 100, 120, 120),
            UplinkFrameDecision::Drop(_)
        ),
        "muted microphone must drop Microphone frames"
    );
    assert_eq!(
        gate.admit_uplink_frame(UplinkAudioSource::SystemLoopback, tx_gen, 100, 120, 120),
        UplinkFrameDecision::Allow,
        "muting microphone MUST NOT drop SystemLoopback frames"
    );

    // Switching to BYOK enables watcher power gate cleanly.
    let byok_on = client
        .request(IpcRequest::SetAssistantPower {
            active: true,
            mic_mode: Some(MicMode::Ptt),
            system_audio: Some(false),
            enable_byok_background: Some(true),
        })
        .await
        .expect("byok on");
    assert!(matches!(byok_on, IpcResponse::AssistantPowerState { active: true, .. }));
    assert!(server.is_watcher_power_active());

    server.cancellation_token().cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), ipc_handle).await;
}

#[test]
fn r1_a05_tray_starting_is_cancellable_and_estop_latch_blocks_takeover() {
    // Tray Starting label must be enabled and offer cancel.
    let mut starting = AssistantSnapshot::initial_off(AssistantEngineKind::Chat, MicMode::Ptt);
    starting.power = AssistantPowerState::Starting;
    assert_eq!(tray_power_label_for_snapshot(&starting), ("取消开启", true));

    // E-stop latch cannot be cleared by takeover enter or resume.
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    let estopped = state.assistant_power.apply_estop(true, None);
    assert_eq!(estopped.control, AssistantControlState::EstopLatched);
    assert_eq!(estopped.phase, AssistantPhase::Estop);

    let after_takeover_on = state.assistant_power.apply_takeover(true);
    assert_eq!(after_takeover_on.control, AssistantControlState::EstopLatched);
    assert_eq!(after_takeover_on.phase, AssistantPhase::Estop);

    let after_takeover_off = state.assistant_power.apply_takeover(false);
    assert_eq!(after_takeover_off.control, AssistantControlState::EstopLatched);
    assert_eq!(after_takeover_off.phase, AssistantPhase::Estop);
}

#[test]
fn r1_a08_log_tail_exact_newlines_redacts_headers_and_json_while_preserving_usage() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    let log_path = run_dir.join("desktop.log");

    // Exceed 300 KiB so the old 256 KiB byte-seek estimator would have dropped/split lines.
    let mut content = String::new();
    let pad = "x".repeat(400);
    for idx in 0..900 {
        content.push_str(&format!("line-{idx:04} {pad}\n"));
    }
    content.push_str("tail-1 Authorization: Bearer sk-bearer-live-9999\n");
    content.push_str("tail-2 x-api-key: sk-ant-header-8888\n");
    content.push_str("tail-3 api-key: sk-alt-header-7777\n");
    content.push_str(
        r#"tail-4 {"api_key":"sk-json-1111","apiKey":"sk-camel-2222","token":"tok-3333","input_tokens":42,"output_tokens":18,"total_tokens":60}"#,
    );
    content.push('\n');
    content.push_str("tail-5 clean-final-line\n");
    fs::write(&log_path, content).expect("write large log");

    let tail = read_desktop_log_tail(&state, Some(5));
    assert!(tail.ok);
    assert!(tail.truncated);
    assert_eq!(tail.lines.len(), 5, "must return exact last 5 newline-delimited lines");
    assert!(tail.lines[0].starts_with("tail-1 "));
    assert!(tail.lines[4] == "tail-5 clean-final-line");
    let joined = tail.lines.join("\n");
    assert!(joined.contains("tail-1 Authorization: Bearer sk-bearer-live-9999"));
    assert!(joined.contains("tail-2 x-api-key: sk-ant-header-8888"));
    assert!(joined.contains("tail-3 api-key: sk-alt-header-7777"));
    assert!(joined.contains(r#""input_tokens":42"#));
    assert!(joined.contains(r#""output_tokens":18"#));
    assert!(joined.contains(r#""total_tokens":60"#));
}

// ---------------------------------------------------------------------------
// R2 closure tests: falsifiable, 100% silent red->green checks for items 1-7
// ---------------------------------------------------------------------------

struct DelayedModelServer {
    url: String,
    received_bodies: Arc<Mutex<Vec<String>>>,
    first_seen: Arc<tokio::sync::Notify>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DelayedModelServer {
    fn start(delay: Duration) -> Self {
        let received_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_srv = Arc::clone(&received_bodies);
        let first_seen = Arc::new(tokio::sync::Notify::new());
        let seen_srv = Arc::clone(&first_seen);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind model server");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos);
                            }
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        };
                        let Some(header_end) = header_end else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end]);
                        let mut content_length = 0usize;
                        for line in head.split("\r\n") {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body_bytes = buf[header_end + 4..].to_vec();
                        while body_bytes.len() < content_length {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => body_bytes.extend_from_slice(&chunk[..n]),
                            }
                        }
                        body_bytes.truncate(content_length);
                        bodies_srv
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body_bytes).into_owned());
                        seen_srv.notify_waiters();
                        if !delay.is_zero() {
                            std::thread::sleep(delay);
                        }
                        let sse = concat!(
                            "data: {\"id\":\"chatcmpl-r2\",\"model\":\"local-mock\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"r2-reply\"}}]}\n\n",
                            "data: {\"id\":\"chatcmpl-r2\",\"model\":\"local-mock\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":4,\"total_tokens\":12}}\n\n",
                            "data: [DONE]\n\n"
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://{addr}/v1"),
            received_bodies,
            first_seen,
            stop,
            handle: Some(handle),
        }
    }

    fn bodies(&self) -> Vec<String> {
        self.received_bodies.lock().unwrap().clone()
    }
}

impl Drop for DelayedModelServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn configure_local_mock_chat(state: &DesktopAppState, endpoint_url: &str) {
    let mut cfg = AppConfig::default();
    cfg.local_only = true;
    cfg.control.default_engine = Some(kiki_dive_runtime::config::DefaultEngine::Chat);
    cfg.ui.skydive_gateway.enabled = false;
    cfg.routing.speech = RoleRoute::Named("disabled".to_owned());
    cfg.routing.decide = RoleRoute::Named("disabled".to_owned());
    cfg.routing.verify = RoleRoute::Named("disabled".to_owned());
    cfg.delivery.mode = Some(kiki_dive_contract::DeliveryMode::TextOnly);
    let chat_perms = cfg
        .tools
        .permissions
        .entry("chat".to_owned())
        .or_default();
    for key in ["desktop_input", "browser", "workspace", "terminal"] {
        chat_perms.insert(key.to_owned(), false);
    }
    cfg.providers.insert(
        "local_mock".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some(endpoint_url.to_owned()),
            model: Some("local-mock".to_owned()),
            ..Default::default()
        },
    );
    cfg.routing.brain = RoleRoute::Named("local_mock".to_owned());
    save_app_config_core(state, &cfg).expect("save local mock chat cfg");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_a01_cross_generation_stale_session_id_is_rejected() {
    let srv = DelayedModelServer::start(Duration::from_millis(250));
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(DesktopAppState::with_config_dir(tmp.path().to_path_buf()));
    configure_local_mock_chat(&state, &srv.url);

    // Gen 1: start and complete one turn; capture gen1 session ID.
    let gen1 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start gen1");
    assert_eq!(gen1.power, AssistantPowerState::On);
    let r1 = submit_capsule_task_impl(
        &state,
        "gen1-message".to_owned(),
        Some("chat".to_owned()),
        None,
    )
    .await;
    assert!(r1.ok, "gen1 prompt must succeed: {:?}", r1.error);
    let gen1_id = r1.session_id.expect("gen1 session_id");

    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(2));
    let daemon_control_id = match client.status().await.expect("status") {
        IpcResponse::Status(s) => s.session.session_id,
        other => panic!("unexpected status: {other:?}"),
    };
    assert_ne!(
        gen1_id, daemon_control_id,
        "work session ID must be decoupled from constant daemonControlId"
    );

    // Stop (Gen 2) and start Gen 3 on the SAME daemon.
    let stopped = stop_assistant_session_impl(&state, None).await.expect("stop");
    assert_eq!(stopped.power, AssistantPowerState::Off);
    let gen3 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start gen3");
    assert_eq!(gen3.power, AssistantPowerState::On);

    // Launch Gen 3 first turn in background so Gen 3 is actively live while stale Gen 1 ID arrives.
    let st_bg = Arc::clone(&state);
    let gen3_task = tokio::spawn(async move {
        submit_capsule_task_impl(
            &st_bg,
            "gen3-fresh-generation".to_owned(),
            Some("chat".to_owned()),
            None,
        )
        .await
    });
    // Wait until server observes Gen 3 first turn (active_session() is registered).
    tokio::time::timeout(Duration::from_secs(5), srv.first_seen.notified())
        .await
        .expect("gen3 request seen");
    let live_gen3_id = state
        .active_session()
        .map(|s| s.session_id)
        .expect("gen3 active session registered");
    // 63A §5.2 & C05: Ordinary stop -> restart reuses `work_session_id` for seamless
    // conversation continuity, while advancing `session_epoch` to isolate cross-generation prompts.
    assert_eq!(
        live_gen3_id, gen1_id,
        "ordinary stop->restart must preserve work_session_id"
    );
    assert!(
        gen3.session_epoch > gen1.session_epoch,
        "Gen 3 must advance session_epoch past Gen 1 ({} vs {})",
        gen3.session_epoch,
        gen1.session_epoch
    );

    // Stale Gen 1 follow-up carrying Gen 1's initiating epoch MUST be deterministically rejected
    // even though `work_session_id` is preserved across ordinary stop -> restart (`C05`).
    let stale_reply = kiki_desktop_core::commands::submit_capsule_task_with_app(
        &state,
        None,
        "stale-gen1-followup-must-be-blocked".to_owned(),
        Some("chat".to_owned()),
        Some(gen1_id.clone()),
        None,
        Some(gen1.session_epoch),
    )
    .await;
    assert!(
        !stale_reply.ok,
        "stale Gen 1 epoch follow-up MUST be rejected during Gen 3: {stale_reply:?}"
    );
    assert_eq!(
        stale_reply.code.as_deref(),
        Some("stale_session_epoch"),
        "expected structured stale_session_epoch rejection code"
    );

    // Valid in-generation follow-up with live Gen 3 ID and Gen 3 epoch MUST be accepted!
    let valid_followup = kiki_desktop_core::commands::submit_capsule_task_with_app(
        &state,
        None,
        "gen3-valid-followup".to_owned(),
        Some("chat".to_owned()),
        Some(live_gen3_id.clone()),
        None,
        Some(gen3.session_epoch),
    )
    .await;
    let gen3_first = gen3_task.await.expect("join gen3");
    assert!(gen3_first.ok, "gen3 first turn must succeed: {:?}", gen3_first.error);
    assert!(
        valid_followup.ok,
        "same-generation follow-up with Gen 3 ID & epoch must succeed: {:?}",
        valid_followup.error
    );

    // C03 + Pack A D13 verification on real BYOK execution:
    // Ordinary stop -> restart reuses the existing `SessionStore` journal created by Gen 1 (`r1.task_id`)
    // via `resume_session_path` (zero orphan `brain-session-<gen3_task_id>.jsonl` file), appending Gen 3
    // turns onto the same real journal and keeping `sessions-meta.json` bound to that authentic header ID.
    let run_dir = tmp.path().join("run");
    let gen1_task_uuid = uuid::Uuid::parse_str(r1.task_id.as_deref().expect("gen1 r1 must return task_id"))
        .expect("valid gen1 task_id uuid");
    let gen3_task_uuid = uuid::Uuid::parse_str(gen3_first.task_id.as_deref().expect("gen3_first must return task_id"))
        .expect("valid gen3 task_id uuid");
    let persisted_ptr = kiki_desktop_core::session_trace::load_active_conversation_pointer(&run_dir)
        .expect("persisted active conversation pointer");
    let resumed_rel_path = persisted_ptr.log_rel_path.clone().expect("the pointer names a journal");
    assert!(
        resumed_rel_path.contains(&gen1_task_uuid.simple().to_string()),
        "ordinary stop->restart MUST stay on Gen1's journal, got {resumed_rel_path}"
    );
    let gen3_journal = format!("brain-session-{}", gen3_task_uuid.simple());
    let orphan = fs::read_dir(&run_dir)
        .expect("run dir")
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with(&gen3_journal));
    assert!(!orphan, "Gen3 MUST NOT leave a journal of its own");
    let real_log_path = run_dir.join(&resumed_rel_path);
    assert!(
        real_log_path.exists(),
        "resumed SessionStore JSONL must exist on disk: {resumed_rel_path}"
    );
    let resumed_raw_content = fs::read_to_string(&real_log_path).expect("read resumed JSONL");
    assert!(
        resumed_raw_content.contains("gen1-message")
            && resumed_raw_content.contains("gen3-fresh-generation"),
        "resumed JSONL must contain both Gen1 and Gen3 prompts in the same journal"
    );
    let resumed_real_hdr = persisted_ptr.header_session_id.clone().expect("the journal's own id");
    assert_ne!(
        resumed_real_hdr, live_gen3_id,
        "header_session_id MUST NOT be fabricated from work_session_id"
    );
    assert_eq!(persisted_ptr.work_session_id, live_gen3_id);
    assert!(
        resumed_raw_content
            .lines()
            .next()
            .is_some_and(|header| header.contains(&resumed_real_hdr)),
        "persisted pointer MUST bind the header_session_id the journal itself carries"
    );

    // Real-BYOK C03 retention positive/negative verification anchored on the resumed log & media:
    let real_media_dir = run_dir.join("media").join(&resumed_real_hdr);
    fs::create_dir_all(&real_media_dir).expect("mkdir real media");
    fs::write(real_media_dir.join("capture.png"), b"real-byok-media").expect("write real media");

    // Ordinary stop leaves the real Gen3 BYOK conversation resumable & hard-protected.
    let stopped_after_gen3 = stop_assistant_session_impl(&state, None).await.expect("stop gen3");
    assert_eq!(stopped_after_gen3.power, AssistantPowerState::Off);

    // Create two newer unrelated sessions so Gen3 is older than `max_sessions = 1`
    // and an unprotected older session is also over quota.
    use cua_brain::session_history::{
        JournalTurn as Turn, JournalTurnRole as TurnRole, SessionJournalWriter as SessionStore,
    };
    std::thread::sleep(Duration::from_millis(25));
    let expired_log = run_dir.join("brain-session-unrelated-expired.jsonl");
    {
        let mut s = SessionStore::open(&expired_log).expect("open expired");
        s.append_turn(Turn::new("u-exp", TurnRole::User, "expired"))
            .expect("append expired");
    }
    std::thread::sleep(Duration::from_millis(25));
    let newest_log = run_dir.join("brain-session-unrelated-newest.jsonl");
    {
        let mut s = SessionStore::open(&newest_log).expect("open newest");
        s.append_turn(Turn::new("u-new", TurnRole::User, "newest"))
            .expect("append newest");
    }
    let retention_policy = kiki_dive_runtime::config::SessionRetentionPolicy {
        enabled: true,
        max_age_days: 0,
        max_sessions: 1,
        max_disk_mb: 0,
        protect_pinned: true,
    };
    let cleanup_while_resumable = kiki_desktop_core::session_trace::run_session_cleanup_in_dir(
        &run_dir,
        &retention_policy,
        None,
        false,
    )
    .expect("cleanup while stopped-resumable");
    assert!(
        real_log_path.exists() && real_media_dir.join("capture.png").exists(),
        "ordinary-stopped real Gen3 BYOK log & media MUST survive aggressive cleanup"
    );
    assert!(
        !expired_log.exists(),
        "unrelated over-quota session MUST be pruned during cleanup (report={cleanup_while_resumable:?})"
    );

    // 2) Rotate away via `+ 新会话` (while Off): the old Gen3 BYOK conversation returns to normal retention and is pruned!
    let rotated_off = kiki_desktop_core::commands::new_assistant_session_impl(&state, None)
        .await
        .expect("new session while off");
    assert!(rotated_off.ok);
    let _cleanup_after_rotate = kiki_desktop_core::session_trace::run_session_cleanup_in_dir(
        &run_dir,
        &retention_policy,
        None,
        false,
    )
    .expect("cleanup after + new session");
    assert!(
        !real_log_path.exists() && !real_media_dir.exists(),
        "after + 新会话 rotates away, previous real Gen3 BYOK log & media MUST return to normal retention and be pruned"
    );

    let all_bodies = srv.bodies().join("\n");
    assert!(all_bodies.contains("gen3-fresh-generation"));
    assert!(all_bodies.contains("gen3-valid-followup"));
    assert!(
        !all_bodies.contains("stale-gen1-followup-must-be-blocked"),
        "independent HTTP receiver MUST NEVER receive stale Gen 1 body: {all_bodies}"
    );

    state.shutdown_embedded_daemon_async().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_a02_inflight_stop_waits_for_byok_never_returns_stale_on_and_honest_capabilities() {
    let srv = DelayedModelServer::start(Duration::from_millis(450));
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(DesktopAppState::with_config_dir(tmp.path().to_path_buf()));
    configure_local_mock_chat(&state, &srv.url);

    // 1. In-flight initial_prompt stopped mid-flight: stop waits for BYOK exit & start never returns On.
    let st_start = Arc::clone(&state);
    let start_task = tokio::spawn(async move {
        start_assistant_session_impl(
            &st_start,
            None,
            Some("chat".to_owned()),
            Some("inflight-stop-test".to_owned()),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), srv.first_seen.notified())
        .await
        .expect("server received initial prompt");

    let stop_started = std::time::Instant::now();
    let stop_snap = stop_assistant_session_impl(&state, None).await.expect("stop");
    let stop_elapsed = stop_started.elapsed();
    assert_eq!(stop_snap.power, AssistantPowerState::Off);
    assert!(stop_snap.confirmed, "stop should confirm after BYOK exits");
    assert!(
        state.active_session().is_none(),
        "active_session() must be empty once stop returns confirmed=true"
    );
    assert!(
        stop_elapsed >= Duration::from_millis(150),
        "stop must genuinely wait for in-flight BYOK teardown instead of returning in <1ms (elapsed={stop_elapsed:?})"
    );

    let start_snap = start_task.await.expect("join start").expect("start result");
    assert_eq!(
        start_snap.power,
        AssistantPowerState::Off,
        "cancelled start_assistant_session MUST NOT return cached stale On snapshot"
    );
    assert!(
        start_snap.confirmed,
        "confirmed ordinary stop must settle with confirmed=true"
    );
    assert!(
        start_snap.error.is_none(),
        "clean user-cancelled start MUST NOT flash a false error banner (63A §5.3): {:?}",
        start_snap.error
    );

    // 2. Unmounted Watcher: saving watch.enabled=true while Off and starting BYOK must NOT lie watching_screen=true.
    let mut cfg_watch = state.load_config();
    cfg_watch.watch.enabled = true;
    save_app_config_core(&state, &cfg_watch).expect("save watch enabled");
    let on_snap = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start after watch save");
    assert_eq!(on_snap.power, AssistantPowerState::On);
    assert!(
        !on_snap.actual.watching_screen,
        "unmounted Watcher must never claim watching_screen=true"
    );

    // 3. Authoritative speech capability (no config-string guessing):
    //    An unauthenticated speech route must honestly report speech_listening=false
    //    and capturing_mic=false even when PTT is pressed or switched to Continuous.
    let _ = stop_assistant_session_impl(&state, None).await;
    let mut cfg_unauth_speech = state.load_config();
    cfg_unauth_speech.providers.insert(
        "unauth_speech".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some(srv.url.clone()),
            model: Some("whisper-1".to_owned()),
            api_key_env: Some(KeyRef::new("RUSTCUA_TEST_MISSING_SPEECH_KEY_999").expect("keyref")),
            ..Default::default()
        },
    );
    cfg_unauth_speech.routing.speech = RoleRoute::Named("unauth_speech".to_owned());
    cfg_unauth_speech.audio_input.mic_mode = Some(MicMode::Ptt);
    let missing = save_app_config_and_notify(&state, &cfg_unauth_speech)
        .await
        .expect_err("saved, and the service has no key for it");
    assert!(missing.contains("没有可用的密钥"), "{missing}");
    let unauth_on = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start with unauth speech");
    assert!(!unauth_on.actual.capturing_mic);
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(2));
    assert!(matches!(
        client.request(IpcRequest::GetAssistantPower).await.expect("power"),
        IpcResponse::AssistantPowerState {
            active: true,
            speech_listening: false,
            ..
        }
    ));
    let pressed_unauth = state.assistant_power.set_ptt_pressed(true);
    assert!(
        !pressed_unauth.actual.capturing_mic,
        "unauthenticated/unmounted speech MUST NOT claim capturing_mic=true on PTT press"
    );
    let cont_unauth = set_assistant_mic_mode_impl(&state, None, MicMode::Continuous)
        .await
        .expect("switch continuous unauth");
    assert!(
        !cont_unauth.actual.capturing_mic,
        "unauthenticated/unmounted speech MUST NOT claim capturing_mic=true on Continuous"
    );

    state.shutdown_embedded_daemon_async().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_closure_real_owner_speech_rebind_and_external_cli_ptt_telemetry() {
    let srv = DelayedModelServer::start(Duration::ZERO);
    let tone: Vec<i16> = (0..320)
        .map(|i| ((i as f32 * 0.25).sin() * 16_000.0) as i16)
        .collect();

    // -----------------------------------------------------------------------
    // Part A: Cold-start `routing.speech = "disabled"` -> hot `save_app_config`
    // enables valid speech route -> real `Owner::listen()` consumes silent
    // `MockAudio` frames and drives real RMS `audio_level` -> `assistant_power`.
    // -----------------------------------------------------------------------
    {
        let tmp = tempfile::tempdir().expect("tempdir A");
        let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        configure_local_mock_chat(&state, &srv.url);
        let mut init_cfg = state.load_config();
        init_cfg.routing.speech = RoleRoute::Named("disabled".to_owned());
        init_cfg.audio_input.mic_mode = Some(MicMode::Ptt);
        save_app_config_core(&state, &init_cfg).expect("save disabled speech cfg");

        let mock_audio = Arc::new(MockAudio::new());
        let daemon = launch_daemon(&init_cfg, tmp.path(), true, Some(mock_audio.clone())).await;
        let ipc = spawn_ipc_server(state.ipc_endpoint.clone(), daemon.clone()).expect("ipc");
        let client =
            LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(2));

        // Cold-start disabled speech: Owner is Ready, speech_listening=false, capture not open.
        assert!(matches!(
            client.request(IpcRequest::GetAssistantPower).await.expect("power"),
            IpcResponse::AssistantPowerState {
                active: false,
                speech_listening: false,
                ..
            }
        ));
        assert!(
            mock_audio.push_capture(tone.clone()).is_err(),
            "Owner::listen must NOT be running while speech=disabled and power=Off"
        );

        // Hot-save valid speech route while Off through production save+notify path!
        let mut enabled_cfg = state.load_config();
        enabled_cfg.routing.speech = RoleRoute::Named("local_mock".to_owned());
        enabled_cfg.audio_input.mic_mode = Some(MicMode::Ptt);
        save_app_config_and_notify(&state, &enabled_cfg)
            .await
            .expect("hot save speech enabled");

        // Start BYOK Chat: Owner MUST genuinely rebind & enter Listening!
        let on_ptt = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
            .await
            .expect("start BYOK after hot speech rebind");
        assert_eq!(on_ptt.power, AssistantPowerState::On);
        assert_eq!(on_ptt.phase, AssistantPhase::Idle);
        assert!(
            !on_ptt.actual.capturing_mic,
            "idle PTT with live speech MUST start capturing_mic=false"
        );
        assert!(matches!(
            client.request(IpcRequest::GetAssistantPower).await.expect("power"),
            IpcResponse::AssistantPowerState {
                active: true,
                speech_listening: true,
                ..
            }
        ));
        let status = match client.status().await.expect("status") {
            IpcResponse::Status(s) => s,
            other => panic!("unexpected status: {other:?}"),
        };
        assert_eq!(
            status.session.state,
            SessionState::Listening,
            "Owner MUST enter real Listening state after hot speech route rebind"
        );

        // While PTT is NOT pressed: real capture stream IS open, but AudioDuplexGate drops frames.
        mock_audio
            .push_capture(tone.clone())
            .expect("Owner::listen capture stream must be open");
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            state.assistant_power.snapshot().audio_level,
            0.0,
            "idle PTT must drop capture frames and keep audio_level=0"
        );

        // Press PTT -> push real silent MockAudio frame -> Owner::listen -> AudioDuplexGate -> IPC -> desktop!
        let ptt_rcpt = set_push_to_talk(&state, true).await;
        assert!(ptt_rcpt.ok, "PTT press must succeed");
        let mut saw_ptt_level = false;
        for _ in 0..25 {
            let _ = mock_audio.push_capture(tone.clone());
            let s = state.assistant_power.snapshot();
            if s.ptt_pressed
                && s.actual.capturing_mic
                && s.phase == AssistantPhase::Listening
                && s.audio_level > 0.1
            {
                saw_ptt_level = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            saw_ptt_level,
            "real Owner::listen + MockAudio under PTT hold must deliver capturing_mic=true, Listening, audio_level>0.1 (got {:?})",
            state.assistant_power.snapshot()
        );

        // Release PTT -> returns cleanly to Idle, capturing_mic=false, audio_level=0.
        let _ = set_push_to_talk(&state, false).await;
        let mut settled_idle = false;
        for _ in 0..25 {
            let s = state.assistant_power.snapshot();
            if !s.ptt_pressed
                && !s.actual.capturing_mic
                && s.phase == AssistantPhase::Idle
                && s.audio_level == 0.0
            {
                settled_idle = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            settled_idle,
            "PTT release must settle to Idle / capturing_mic=false / audio_level=0 (got {:?})",
            state.assistant_power.snapshot()
        );

        // Switch to Continuous -> real Owner::listen admits frame without PTT hold!
        let cont = set_assistant_mic_mode_impl(&state, None, MicMode::Continuous)
            .await
            .expect("switch continuous");
        assert!(cont.actual.capturing_mic);
        assert_eq!(cont.phase, AssistantPhase::Listening);
        let mut saw_cont_level = false;
        for _ in 0..25 {
            let _ = mock_audio.push_capture(tone.clone());
            if state.assistant_power.snapshot().audio_level > 0.1 {
                saw_cont_level = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            saw_cont_level,
            "Continuous mode must deliver real Owner::listen RMS > 0.1"
        );

        // Hot-disable speech while On -> Owner stops listening and desktop flips capturing_mic=false!
        let mut disabled_cfg = state.load_config();
        disabled_cfg.routing.speech = RoleRoute::Named("disabled".to_owned());
        save_app_config_and_notify(&state, &disabled_cfg)
            .await
            .expect("hot disable speech");
        assert!(matches!(
            client.request(IpcRequest::GetAssistantPower).await.expect("power"),
            IpcResponse::AssistantPowerState {
                active: true,
                speech_listening: false,
                ..
            }
        ));
        let after_disable = state.assistant_power.snapshot();
        assert!(
            !after_disable.actual.capturing_mic && after_disable.audio_level == 0.0,
            "hot-disabling speech while On must clear capturing_mic and audio_level: {after_disable:?}"
        );

        state.shutdown_embedded_daemon_async().await;
        daemon.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), ipc).await;
    }

    // -----------------------------------------------------------------------
    // Part B: External CLI daemon (`embedded = false`) with live speech route +
    // `mic_mode = Ptt` + silent `MockAudio`:
    //   1. Attach in PTT idle MUST report `phase=Idle, capturing_mic=false, audio_level=0`.
    //   2. External IPC PTT hold -> real PCM -> external IPC telemetry stream delivers
    //      `ptt_pressed=true, capturing_mic=true, phase=Listening, audio_level>0.1`.
    //   3. External IPC PTT release -> `ptt_pressed=false, capturing_mic=false, Idle, level=0`.
    //   4. External playback active -> `Speaking` -> release -> `Idle`.
    // -----------------------------------------------------------------------
    {
        let tmp = tempfile::tempdir().expect("tempdir B");
        let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        configure_local_mock_chat(&state, &srv.url);
        let mut ext_cfg = state.load_config();
        ext_cfg.routing.speech = RoleRoute::Named("local_mock".to_owned());
        ext_cfg.audio_input.mic_mode = Some(MicMode::Ptt);
        save_app_config_core(&state, &ext_cfg).expect("save ext voice cfg");

        let mock_audio = Arc::new(MockAudio::new());
        let ext_server = launch_daemon(&ext_cfg, tmp.path(), false, Some(mock_audio.clone())).await;
        let ext_ipc = spawn_ipc_server(state.ipc_endpoint.clone(), ext_server.clone()).expect("ext ipc");
        let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(2));

        // Confirm external daemon itself has live speech_listening=true while ptt_active=false.
        assert!(matches!(
            client.request(IpcRequest::GetAssistantPower).await.expect("ext power"),
            IpcResponse::AssistantPowerState {
                active: true,
                speech_listening: true,
                ..
            }
        ));
        assert!(matches!(
            client.request(IpcRequest::AudioGetGateState).await.expect("ext gate"),
            IpcResponse::AudioGateState {
                ptt_active: false,
                capture_level,
                ..
            } if capture_level == 0.0
        ));

        // 1. Desktop attaches to external CLI -> MUST NOT misreport PTT idle as capturing_mic=true!
        let spawned = state.ensure_embedded_daemon(None).await.expect("attach ext");
        assert!(!spawned, "must reuse running external CLI daemon");
        let attached = state.assistant_power.snapshot();
        assert_eq!(attached.power, AssistantPowerState::On);
        assert_eq!(attached.engine, AssistantEngineKind::Chat);
        assert_eq!(
            attached.phase,
            AssistantPhase::Idle,
            "external CLI PTT idle must attach as Idle, never Listening: {attached:?}"
        );
        assert!(!attached.ptt_pressed);
        assert!(
            !attached.actual.capturing_mic,
            "external CLI PTT idle must attach as capturing_mic=false: {attached:?}"
        );
        assert_eq!(attached.audio_level, 0.0);

        // Idle frame pushed on external CLI is gated out -> stays 0.0.
        mock_audio
            .push_capture(tone.clone())
            .expect("external Owner::listen capture stream must be open");
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(state.assistant_power.snapshot().audio_level, 0.0);

        // 2. Press PTT on external CLI -> push real PCM -> desktop receives via external IPC telemetry stream!
        assert_eq!(
            client
                .request(IpcRequest::AudioSetPushToTalk { active: true })
                .await
                .expect("ext ptt on"),
            IpcResponse::Accepted
        );
        let mut saw_ext_level = false;
        for _ in 0..30 {
            let _ = mock_audio.push_capture(tone.clone());
            let s = state.assistant_power.snapshot();
            if s.ptt_pressed
                && s.actual.capturing_mic
                && s.phase == AssistantPhase::Listening
                && s.audio_level > 0.1
            {
                saw_ext_level = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            saw_ext_level,
            "external CLI PTT hold must stream non-zero RMS + Listening to desktop via IPC: {:?}",
            state.assistant_power.snapshot()
        );

        // 3. Release PTT on external CLI -> desktop returns to Idle, capturing_mic=false, level=0.
        assert_eq!(
            client
                .request(IpcRequest::AudioSetPushToTalk { active: false })
                .await
                .expect("ext ptt off"),
            IpcResponse::Accepted
        );
        let mut settled_ext_idle = false;
        for _ in 0..30 {
            let s = state.assistant_power.snapshot();
            if !s.ptt_pressed
                && !s.actual.capturing_mic
                && s.phase == AssistantPhase::Idle
                && s.audio_level == 0.0
            {
                settled_ext_idle = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            settled_ext_idle,
            "external CLI PTT release must settle desktop to Idle / level=0: {:?}",
            state.assistant_power.snapshot()
        );

        // 4. External playback state streams to desktop as Speaking -> Idle!
        let ext_gate = ext_server
            .delivery_service()
            .expect("ext delivery")
            .duplex_gate()
            .clone();
        ext_gate.set_playback_active(true);
        let mut saw_ext_speaking = false;
        for _ in 0..25 {
            if state.assistant_power.snapshot().phase == AssistantPhase::Speaking {
                saw_ext_speaking = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            saw_ext_speaking,
            "external CLI speaking state must stream to desktop as AssistantPhase::Speaking"
        );
        ext_gate.set_playback_active(false);
        let mut cleared_ext_speaking = false;
        for _ in 0..25 {
            if state.assistant_power.snapshot().phase == AssistantPhase::Idle {
                cleared_ext_speaking = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(cleared_ext_speaking);

        // Desktop shutdown cancels external bridges cleanly without killing external CLI.
        state.shutdown_embedded_daemon_async().await;
        assert!(
            client.status().await.is_ok(),
            "desktop shutdown must leave external CLI daemon alive"
        );
        ext_server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), ext_ipc).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_closure_r2_speech_credential_lifecycle_missing_add_remove_restore() {
    let srv = DelayedModelServer::start(Duration::ZERO);
    let tone: Vec<i16> = (0..320)
        .map(|i| ((i as f32 * 0.25).sin() * 16_000.0) as i16)
        .collect();
    let key_env = "RUSTCUA_TEST_SPEECH_LIFECYCLE_KEY";

    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    configure_local_mock_chat(&state, &srv.url);

    let mut cfg = state.load_config();
    cfg.providers.insert(
        "keyed_speech".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            endpoint: Some(srv.url.clone()),
            model: Some("whisper-1".to_owned()),
            api_key_env: Some(KeyRef::new(key_env).expect("keyref")),
            ..Default::default()
        },
    );
    cfg.routing.speech = RoleRoute::Named("keyed_speech".to_owned());
    cfg.audio_input.mic_mode = Some(MicMode::Continuous);
    save_app_config_core(&state, &cfg).expect("save keyed speech cfg");

    let mock_audio = Arc::new(MockAudio::new());
    let daemon = launch_daemon(&cfg, tmp.path(), true, Some(mock_audio.clone())).await;
    let ipc = spawn_ipc_server(state.ipc_endpoint.clone(), daemon.clone()).expect("ipc");
    let client =
        LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(2));

    // Phase 1: Missing credential -> Ready, speech_listening=false, capturing_mic=false, Chat usable.
    let s1 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start phase 1");
    assert_eq!(s1.power, AssistantPowerState::On);
    assert!(!s1.actual.capturing_mic);
    assert!(matches!(
        client.request(IpcRequest::GetAssistantPower).await.expect("power 1"),
        IpcResponse::AssistantPowerState {
            active: true,
            speech_listening: false,
            ..
        }
    ));
    assert_eq!(
        match client.status().await.expect("status 1") {
            IpcResponse::Status(s) => s.session.state,
            other => panic!("unexpected status: {other:?}"),
        },
        SessionState::Ready
    );
    assert!(mock_audio.push_capture(tone.clone()).is_err());

    // Phase 2: Save credential -> restart on SAME route -> Listening + non-zero RMS!
    let _ = stop_assistant_session_impl(&state, None).await.expect("stop 1");
    save_secret_impl(&state, key_env, "sk-test-speech-lifecycle-11111111").expect("save key");
    save_app_config_and_notify(&state, &cfg)
        .await
        .expect("save cfg with key");
    let s2 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start phase 2");
    assert!(s2.actual.capturing_mic);
    assert_eq!(s2.phase, AssistantPhase::Listening);
    assert!(matches!(
        client.request(IpcRequest::GetAssistantPower).await.expect("power 2"),
        IpcResponse::AssistantPowerState {
            active: true,
            speech_listening: true,
            ..
        }
    ));
    assert_eq!(
        match client.status().await.expect("status 2") {
            IpcResponse::Status(s) => s.session.state,
            other => panic!("unexpected status: {other:?}"),
        },
        SessionState::Listening
    );
    let mut saw_level_2 = false;
    for _ in 0..25 {
        let _ = mock_audio.push_capture(tone.clone());
        if state.assistant_power.snapshot().audio_level > 0.1 {
            saw_level_2 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(saw_level_2, "phase 2 with valid credential must produce non-zero RMS");

    // Phase 3: Stop, REMOVE credential, save SAME route, restart -> MUST unbind stale speech!
    // Owner MUST stay Ready / speech_listening=false / capturing_mic=false / level=0, while Chat still works!
    let _ = stop_assistant_session_impl(&state, None).await.expect("stop 2");
    remove_secret_impl(&state, key_env).expect("remove key");
    save_app_config_and_notify(&state, &cfg)
        .await
        .expect("save SAME route after removing key");
    let s3 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start phase 3");
    assert_eq!(s3.power, AssistantPowerState::On);
    assert!(
        !s3.actual.capturing_mic,
        "after removing credential on SAME route, capturing_mic MUST be false: {s3:?}"
    );
    assert_eq!(s3.audio_level, 0.0);
    assert!(matches!(
        client.request(IpcRequest::GetAssistantPower).await.expect("power 3"),
        IpcResponse::AssistantPowerState {
            active: true,
            speech_listening: false,
            ..
        }
    ));
    assert_eq!(
        match client.status().await.expect("status 3") {
            IpcResponse::Status(s) => s.session.state,
            other => panic!("unexpected status: {other:?}"),
        },
        SessionState::Ready,
        "Owner MUST unbind stale speech and stay Ready after credential removal"
    );
    assert!(
        mock_audio.push_capture(tone.clone()).is_err(),
        "Owner::listen capture stream MUST be closed after credential removal"
    );
    // Verify Chat itself remains fully usable while speech is downgraded to disabled.
    let chat_rcpt = submit_capsule_task_impl(
        &state,
        "chat-still-works-without-speech-key".to_owned(),
        Some("chat".to_owned()),
        None,
    )
    .await;
    assert!(chat_rcpt.ok, "Chat must remain usable when speech key is removed: {:?}", chat_rcpt.error);

    // Phase 4: Restore credential -> restart on SAME route -> Listening + non-zero RMS returns!
    let _ = stop_assistant_session_impl(&state, None).await.expect("stop 3");
    save_secret_impl(&state, key_env, "sk-test-speech-lifecycle-22222222").expect("restore key");
    save_app_config_and_notify(&state, &cfg)
        .await
        .expect("save cfg with restored key");
    let s4 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start phase 4");
    assert!(s4.actual.capturing_mic);
    assert_eq!(s4.phase, AssistantPhase::Listening);
    assert!(matches!(
        client.request(IpcRequest::GetAssistantPower).await.expect("power 4"),
        IpcResponse::AssistantPowerState {
            active: true,
            speech_listening: true,
            ..
        }
    ));
    assert_eq!(
        match client.status().await.expect("status 4") {
            IpcResponse::Status(s) => s.session.state,
            other => panic!("unexpected status: {other:?}"),
        },
        SessionState::Listening
    );
    let mut saw_level_4 = false;
    for _ in 0..25 {
        let _ = mock_audio.push_capture(tone.clone());
        if state.assistant_power.snapshot().audio_level > 0.1 {
            saw_level_4 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(saw_level_4, "phase 4 after restoring credential must resume non-zero RMS");

    state.shutdown_embedded_daemon_async().await;
    daemon.cancellation_token().cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), ipc).await;
}

struct RealtimeHandshakeServer {
    ws_url: String,
    auth_headers: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RealtimeHandshakeServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind realtime loopback");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let auth_headers = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let auth_bg = Arc::clone(&auth_headers);
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut sock, _)) => {
                        let _ = sock.set_nonblocking(false);
                        let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 4096];
                        while !raw.windows(4).any(|w| w == b"\r\n\r\n") && raw.len() < 32 * 1024 {
                            match sock.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => raw.extend_from_slice(&buf[..n]),
                                Err(_) => break,
                            }
                        }
                        let req = String::from_utf8_lossy(&raw);
                        if let Some(auth) = req.lines().find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.trim().eq_ignore_ascii_case("authorization").then(|| v.trim().to_owned())
                        }) {
                            auth_bg.lock().unwrap().push(auth);
                        }
                        let _ = sock.write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        let _ = sock.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            ws_url: format!("ws://127.0.0.1:{port}/v1/realtime"),
            auth_headers,
            stop,
            handle: Some(handle),
        }
    }

    fn auth_headers(&self) -> Vec<String> {
        self.auth_headers.lock().unwrap().clone()
    }
}

impl Drop for RealtimeHandshakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_closure_final_passthrough_alias_removal_and_realtime_credential_rotation() {
    let rt_srv = RealtimeHandshakeServer::start();
    let tone: Vec<i16> = (0..320)
        .map(|i| ((i as f32 * 0.25).sin() * 16_000.0) as i16)
        .collect();
    let key_env = "RUSTCUA_TEST_RT_PASSTHROUGH_KEY";

    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    let mut cfg = AppConfig::default();
    cfg.control.default_engine = Some(kiki_dive_runtime::config::DefaultEngine::Chat);
    cfg.ui.skydive_gateway.enabled = false;
    cfg.control.wake_enabled = false;
    cfg.audio_input.mic_mode = Some(MicMode::Continuous);
    cfg.providers.insert(
        "rt_brain".to_owned(),
        ProviderConfig {
            kind: "openai-compatible".to_owned(),
            protocol: Some("openai-realtime".to_owned()),
            endpoint: Some(rt_srv.ws_url.clone()),
            model: Some("gpt-realtime".to_owned()),
            api_key_env: Some(KeyRef::new(key_env).expect("keyref")),
            ..Default::default()
        },
    );
    // Provider alias with `kind = "passthrough"` and `protocol = None` (catalog.rs:1123-1136).
    cfg.providers.insert(
        "passalias".to_owned(),
        ProviderConfig {
            kind: "passthrough".to_owned(),
            protocol: None,
            ..Default::default()
        },
    );
    cfg.routing.brain = RoleRoute::Named("rt_brain".to_owned());
    cfg.routing.speech = RoleRoute::Named("passalias".to_owned());
    save_app_config_core(&state, &cfg).expect("save passthrough alias cfg");

    // Seed generation A before cold-start.
    save_secret_impl(&state, key_env, "sk-rt-passthrough-gen-AAAA").expect("save key A");
    let mock_audio = Arc::new(MockAudio::new());
    let daemon = launch_daemon(&cfg, tmp.path(), true, Some(mock_audio.clone())).await;
    let ipc = spawn_ipc_server(state.ipc_endpoint.clone(), daemon.clone()).expect("ipc");
    let client =
        LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(2));

    let wait_for_auth = |expected: &'static str, min_idx: usize| {
        let rt_headers = Arc::clone(&rt_srv.auth_headers);
        let mock = Arc::clone(&mock_audio);
        let chunk = tone.clone();
        async move {
            for _ in 0..40 {
                let _ = mock.push_capture(chunk.clone());
                {
                    let list = rt_headers.lock().unwrap();
                    if list.len() > min_idx && list[min_idx..].iter().any(|h| h == expected) {
                        return list.clone();
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            rt_headers.lock().unwrap().clone()
        }
    };

    // 1. Gen A handshake carries Bearer sk-rt-passthrough-gen-AAAA.
    let s1 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start gen A");
    assert!(s1.actual.capturing_mic);
    let seen_a = wait_for_auth("Bearer sk-rt-passthrough-gen-AAAA", 0).await;
    assert!(
        seen_a.iter().any(|h| h == "Bearer sk-rt-passthrough-gen-AAAA"),
        "expected realtime handshake with gen A credential, got {seen_a:?}"
    );
    let count_after_a = rt_srv.auth_headers().len();

    // 2. Rotate A -> B on SAME passthrough alias: Owner.models.brain MUST rebind to B!
    let _ = stop_assistant_session_impl(&state, None).await.expect("stop A");
    save_secret_impl(&state, key_env, "sk-rt-passthrough-gen-BBBB").expect("save key B");
    save_app_config_and_notify(&state, &cfg)
        .await
        .expect("save cfg B");
    let s2 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start gen B");
    assert!(s2.actual.capturing_mic);
    let seen_b = wait_for_auth("Bearer sk-rt-passthrough-gen-BBBB", count_after_a).await;
    let new_after_a = &seen_b[count_after_a..];
    assert!(
        new_after_a.iter().any(|h| h == "Bearer sk-rt-passthrough-gen-BBBB"),
        "rotated passthrough handshake MUST carry gen B credential, got {new_after_a:?}"
    );
    assert!(
        !new_after_a.iter().any(|h| h == "Bearer sk-rt-passthrough-gen-AAAA"),
        "rotated passthrough handshake MUST NOT reuse stale gen A credential: {new_after_a:?}"
    );
    let count_after_b = rt_srv.auth_headers().len();

    // 3. Delete credential on `kind = "passthrough"` alias -> MUST stop capturing immediately!
    let _ = stop_assistant_session_impl(&state, None).await.expect("stop B");
    remove_secret_impl(&state, key_env).expect("remove rt key");
    save_app_config_and_notify(&state, &cfg)
        .await
        .expect("save alias cfg after key removal");
    let s3 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start missing key");
    assert_eq!(s3.power, AssistantPowerState::On);
    assert!(
        !s3.actual.capturing_mic && s3.audio_level == 0.0,
        "passthrough alias after brain key removal MUST report capturing_mic=false, level=0: {s3:?}"
    );
    assert!(matches!(
        client.request(IpcRequest::GetAssistantPower).await.expect("power 3"),
        IpcResponse::AssistantPowerState {
            active: true,
            speech_listening: false,
            ..
        }
    ));
    assert_eq!(
        match client.status().await.expect("status 3") {
            IpcResponse::Status(s) => s.session.state,
            other => panic!("unexpected status: {other:?}"),
        },
        SessionState::Ready
    );
    assert!(
        mock_audio.push_capture(tone.clone()).is_err(),
        "passthrough alias capture stream MUST be closed after credential removal"
    );
    assert_eq!(
        rt_srv.auth_headers().len(),
        count_after_b,
        "zero realtime handshakes permitted after credential removal"
    );

    // 4. Restore with Gen C -> handshake MUST carry Bearer sk-rt-passthrough-gen-CCCC!
    let _ = stop_assistant_session_impl(&state, None).await.expect("stop missing");
    save_secret_impl(&state, key_env, "sk-rt-passthrough-gen-CCCC").expect("save key C");
    save_app_config_and_notify(&state, &cfg)
        .await
        .expect("save cfg C");
    let s4 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start gen C");
    assert!(s4.actual.capturing_mic);
    let seen_c = wait_for_auth("Bearer sk-rt-passthrough-gen-CCCC", count_after_b).await;
    let new_after_b = &seen_c[count_after_b..];
    assert!(
        new_after_b.iter().any(|h| h == "Bearer sk-rt-passthrough-gen-CCCC"),
        "restored passthrough handshake MUST carry gen C credential, got {new_after_b:?}"
    );
    assert!(
        !new_after_b
            .iter()
            .any(|h| h == "Bearer sk-rt-passthrough-gen-AAAA" || h == "Bearer sk-rt-passthrough-gen-BBBB"),
        "restored passthrough handshake MUST NOT reuse stale A/B credentials: {new_after_b:?}"
    );

    state.shutdown_embedded_daemon_async().await;
    daemon.cancellation_token().cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), ipc).await;
}

struct FaultInjectOverlay {
    inner: kiki_dive_runtime::overlay::NoopOverlay,
    fail_listening_present: Arc<AtomicBool>,
}

impl kiki_dive_runtime::overlay::Overlay for FaultInjectOverlay {
    fn presentation_slot(&self) -> &kiki_dive_runtime::overlay::PresentationSlot {
        self.inner.presentation_slot()
    }

    fn present(
        &self,
        scene: kiki_dive_runtime::overlay::Scene,
    ) -> BoxFuture<'_, Result<(), kiki_dive_runtime::overlay::OverlayError>> {
        let should_fail = self.fail_listening_present.load(Ordering::Acquire)
            && matches!(scene.pill, kiki_dive_runtime::overlay::PillState::Listening);
        if should_fail {
            return Box::pin(async {
                Err(kiki_dive_runtime::overlay::OverlayError::Unavailable(
                    "injected native HUD unavailable during resume".to_owned(),
                ))
            });
        }
        self.inner.present(scene)
    }

    fn events(
        &self,
    ) -> BoxStream<'static, Result<kiki_dive_runtime::overlay::OverlayEvent, kiki_dive_runtime::overlay::OverlayError>>
    {
        self.inner.events()
    }

    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), kiki_dive_runtime::overlay::OverlayError>> {
        self.inner.hide_for_capture()
    }

    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), kiki_dive_runtime::overlay::OverlayError>> {
        self.inner.restore_after_capture()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_closure_final_explicit_power_transition_failed_rolls_back_daemon_and_desktop() {
    let srv = DelayedModelServer::start(Duration::ZERO);
    let tone: Vec<i16> = (0..320)
        .map(|i| ((i as f32 * 0.25).sin() * 16_000.0) as i16)
        .collect();

    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    configure_local_mock_chat(&state, &srv.url);
    let mut cfg = state.load_config();
    cfg.routing.speech = RoleRoute::Named("local_mock".to_owned());
    cfg.audio_input.mic_mode = Some(MicMode::Continuous);
    save_app_config_core(&state, &cfg).expect("save speech cfg");

    let mock_audio = Arc::new(MockAudio::new());
    let fail_listening = Arc::new(AtomicBool::new(false));
    let overlay: Arc<dyn kiki_dive_runtime::overlay::Overlay> = Arc::new(FaultInjectOverlay {
        inner: kiki_dive_runtime::overlay::NoopOverlay::new(),
        fail_listening_present: Arc::clone(&fail_listening),
    });
    let daemon = launch_resident_daemon_with_backends(
        cfg.clone(),
        HudOptions::default(),
        Some(tmp.path().to_path_buf()),
        state.config_path(),
        false,
        true,
        Backends {
            audio: Some(mock_audio.clone()),
            overlay: Some(overlay),
            desktop: Some(Arc::new(FakeDesktop::new())),
            ..Backends::default()
        },
    )
    .await
    .expect("launch daemon with fault-injecting overlay");
    let ipc = spawn_ipc_server(state.ipc_endpoint.clone(), daemon.clone()).expect("ipc");
    let client =
        LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(2));

    // 1. Baseline healthy start: Owner enters Listening and admits PCM frames.
    let ok_start = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("baseline start");
    assert_eq!(ok_start.power, AssistantPowerState::On);
    assert!(ok_start.actual.capturing_mic);
    let mut saw_baseline_level = false;
    for _ in 0..25 {
        let _ = mock_audio.push_capture(tone.clone());
        if state.assistant_power.snapshot().audio_level > 0.1 {
            saw_baseline_level = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw_baseline_level, "baseline start must produce non-zero RMS");

    // 2. Enter Paused (normal takeover) then ordinary stop so next start executes `Owner::resume()`,
    //    which calls `self.listen()` BEFORE `self.present().await?`.
    assert_eq!(
        client.request(IpcRequest::Pause).await.expect("pause"),
        IpcResponse::Accepted
    );
    let stopped = stop_assistant_session_impl(&state, None).await.expect("stop");
    assert_eq!(stopped.power, AssistantPowerState::Off);

    // 3. Arm OverlayError::Unavailable on Listening present -> `SetAssistantPower` returns explicit
    //    `power_transition_failed`! Both daemon AND desktop MUST atomically roll back to Off/Ready,
    //    speech_listening=false, capturing_mic=false, push_capture rejected, RMS=0!
    fail_listening.store(true, Ordering::Release);
    let failed_start = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("explicit failure returns Off snapshot");
    assert_eq!(failed_start.power, AssistantPowerState::Off);
    assert!(!failed_start.actual.capturing_mic);
    assert_eq!(failed_start.audio_level, 0.0);
    assert!(
        failed_start
            .error
            .as_deref()
            .is_some_and(|e| e.contains("power_transition_failed")),
        "expected explicit power_transition_failed error, got {:?}",
        failed_start.error
    );

    // Independent immediate & delayed daemon readback: zero lingering Listening/mic capture!
    for check_label in ["immediate", "delayed"] {
        assert!(
            matches!(
                client.request(IpcRequest::GetAssistantPower).await.expect("power"),
                IpcResponse::AssistantPowerState {
                    active: false,
                    session_authorized: false,
                    mic_authorized: false,
                    speech_listening: false,
                    ..
                }
            ),
            "{check_label}: daemon power/auth/speech_listening MUST all be false after explicit power_transition_failed"
        );
        let status = match client.status().await.expect("status") {
            IpcResponse::Status(s) => s,
            other => panic!("unexpected status: {other:?}"),
        };
        assert_eq!(
            status.session.state,
            SessionState::Ready,
            "{check_label}: Owner MUST NOT remain in Listening after explicit power_transition_failed"
        );
        assert!(
            mock_audio.push_capture(tone.clone()).is_err(),
            "{check_label}: capture stream MUST reject frames after explicit power_transition_failed"
        );
        assert!(
            matches!(
                client.request(IpcRequest::AudioGetGateState).await.expect("gate"),
                IpcResponse::AudioGateState { capture_level, .. } if capture_level == 0.0
            ),
            "{check_label}: AudioGetGateState capture_level MUST be 0.0"
        );
        if check_label == "immediate" {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }

    // 4. Disarm fault -> subsequent start cleanly recovers to On / Listening / non-zero RMS.
    fail_listening.store(false, Ordering::Release);
    let recovered = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("recovered start");
    assert_eq!(recovered.power, AssistantPowerState::On);
    assert!(recovered.actual.capturing_mic);
    let mut saw_recovered_level = false;
    for _ in 0..25 {
        let _ = mock_audio.push_capture(tone.clone());
        if state.assistant_power.snapshot().audio_level > 0.1 {
            saw_recovered_level = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw_recovered_level, "recovery start must restore non-zero RMS");

    state.shutdown_embedded_daemon_async().await;
    daemon.cancellation_token().cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), ipc).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_a03_a04_a05_external_attach_hotkeys_rebind_and_takeover_restart() {
    let srv = DelayedModelServer::start(Duration::ZERO);
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    configure_local_mock_chat(&state, &srv.url);

    // Build an external-style CLI daemon (`embedded = false` -> initial_power_on = true, idle).
    let mut cli_cfg = state.load_config();
    cli_cfg.control.default_engine = Some(kiki_dive_runtime::config::DefaultEngine::Skydive);
    cli_cfg.ui.skydive_gateway.enabled = true;
    save_app_config_core(&state, &cli_cfg).expect("save skydive default");

    let ext_server = launch_daemon(&cli_cfg, tmp.path(), false, None).await;
    let ext_ipc = spawn_ipc_server(state.ipc_endpoint.clone(), ext_server.clone()).expect("ipc");

    // 1. A03: Attaching to idle external CLI daemon MUST stay honestly Off (never fake Skydive/On/connected=true).
    let spawned_embedded = state.ensure_embedded_daemon(None).await.expect("attach");
    assert!(!spawned_embedded, "must reuse external daemon");
    let attached_snap = state.assistant_power.snapshot();
    assert_eq!(attached_snap.power, AssistantPowerState::Off);
    assert!(!attached_snap.actual.connected);
    assert!(!attached_snap.actual.capturing_mic);
    assert!(!attached_snap.actual.watching_screen);

    // 2. A03: External IPC hotkey subscription connects cleanly and stays open until cancel.
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(2));
    let mut hotkey_rx = client
        .subscribe_hotkey_events()
        .await
        .expect("external IPC ControlSubscribeHotkeys must succeed");

    // 3. A03: SkyDive `enable_byok_background=false` survives Pause -> Resume without opening BYOK listen().
    let _ = client
        .request(IpcRequest::SetAssistantPower {
            active: true,
            mic_mode: Some(MicMode::Continuous),
            system_audio: Some(false),
            enable_byok_background: Some(false),
        })
        .await
        .expect("skydive power on");
    let _ = client.request(IpcRequest::Pause).await.expect("pause");
    let _ = client.request(IpcRequest::Resume).await.expect("resume");
    let power_after_resume = client
        .request(IpcRequest::GetAssistantPower)
        .await
        .expect("get power");
    assert!(matches!(
        power_after_resume,
        IpcResponse::AssistantPowerState {
            active: true,
            byok_background_enabled: false,
            speech_listening: false,
            ..
        }
    ));

    // 4. A04: Rebinding PTT shortcut resets desktop `ptt_pressed = false` AND emits PttReleased over external IPC!
    let mut chat_cfg = state.load_config();
    chat_cfg.control.default_engine = Some(kiki_dive_runtime::config::DefaultEngine::Chat);
    chat_cfg.ui.skydive_gateway.enabled = false;
    chat_cfg.audio_input.mic_mode = Some(MicMode::Ptt);
    chat_cfg.audio_input.ptt_shortcut = Some("Ctrl+/".to_owned());
    save_app_config_core(&state, &chat_cfg).expect("save chat ptt cfg");

    let on_chat = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start chat");
    assert_eq!(on_chat.power, AssistantPowerState::On);
    let pressed = state.assistant_power.set_ptt_pressed(true);
    assert!(pressed.ptt_pressed);

    let mut rebound = state.load_config();
    rebound.audio_input.ptt_shortcut = Some("Ctrl+Shift+1".to_owned());
    save_app_config_core(&state, &rebound).expect("save rebound ptt");
    assert!(
        !state.assistant_power.snapshot().ptt_pressed,
        "rebinding PTT shortcut must clear desktop snapshot ptt_pressed=false"
    );
    let _ = client
        .request(IpcRequest::ControlApplyConfig)
        .await
        .expect("apply rebound");
    let received_hk = tokio::time::timeout(Duration::from_secs(2), hotkey_rx.recv())
        .await
        .expect("hotkey stream must deliver PttReleased on rebind");
    assert_eq!(received_hk, Some(GlobalHotkeyEvent::PttReleased));

    // 5. A05: Normal Takeover (Paused) -> Stop -> Explicit Restart resumes Owner authority & reaches model!
    let _ = client.request(IpcRequest::Pause).await.expect("enter takeover");
    if let Ok(IpcResponse::Status(st)) = client.status().await {
        assert_eq!(st.session.state, SessionState::Paused);
    }
    let _ = stop_assistant_session_impl(&state, None).await.expect("stop");
    let restarted = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("explicit restart after takeover");
    assert_eq!(restarted.power, AssistantPowerState::On);
    assert_eq!(restarted.control, AssistantControlState::Normal);
    if let Ok(IpcResponse::Status(st)) = client.status().await {
        assert_eq!(
            st.session.state,
            SessionState::Ready,
            "explicit restart must resume Owner from Paused to Ready"
        );
    }
    let prompt_receipt = submit_capsule_task_impl(
        &state,
        "r2-a05-after-takeover-restart".to_owned(),
        Some("chat".to_owned()),
        None,
    )
    .await;
    assert!(
        prompt_receipt.ok,
        "prompt after takeover->stop->restart must succeed without E1 blocked: {:?}",
        prompt_receipt.error
    );
    assert!(
        srv.bodies()
            .iter()
            .any(|b| b.contains("r2-a05-after-takeover-restart")),
        "model server must receive prompt after takeover->stop->restart"
    );

    ext_server.cancellation_token().cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), ext_ipc).await;
}

#[test]
fn r2_a08_reverse_tail_crosses_256k_and_redacts_quoted_and_basic() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    let log_path = run_dir.join("desktop.log");

    // Put a 320 KiB single line INSIDE the target tail-3 so the tail itself crosses 256 KiB!
    let mut content = String::new();
    for i in 0..500 {
        content.push_str(&format!("prefix-{i:04} ordinary log line\n"));
    }
    let long_tail_body = "A".repeat(320 * 1024);
    content.push_str(&format!(
        "tail-1 x-api-key: \"quoted-ant-secret-7777\" Authorization: Basic dXNlcjpwYXNz {long_tail_body}\r\n"
    ));
    content.push_str(
        r#"tail-2 {"api_key":"json-secret-4444","input_tokens":123,"output_tokens":45}"#,
    );
    content.push('\n');
    content.push_str("tail-3 no-trailing-newline");
    fs::write(&log_path, content).expect("write log");

    let tail = read_desktop_log_tail(&state, Some(3));
    assert!(tail.ok);
    assert!(tail.truncated);
    assert_eq!(tail.lines.len(), 3);
    assert!(tail.lines[0].starts_with("tail-1 "));
    assert!(tail.lines[0].len() > 320 * 1024, "320 KiB tail line must stay intact");
    assert!(tail.lines[0].contains("quoted-ant-secret-7777"));
    assert!(tail.lines[0].contains("dXNlcjpwYXNz"));
    assert!(tail.lines[1].contains("json-secret-4444"));
    assert!(tail.lines[1].contains(r#""input_tokens":123"#));
    assert!(tail.lines[1].contains(r#""output_tokens":45"#));
    assert_eq!(tail.lines[2], "tail-3 no-trailing-newline");
}

#[test]
fn the_plugins_folder_is_not_opened_where_nothing_may_be() {
    if std::env::var_os("RUSTCUA_NO_BROWSER").is_none() {
        let name = "the_plugins_folder_is_not_opened_where_nothing_may_be";
        return run_alone(name, &[("RUSTCUA_NO_BROWSER", "1".as_ref())]);
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    assert!(open_plugins_directory_impl(&state, None).is_err());
}

#[derive(Clone, Default)]
struct SharedLogBuffer(Arc<Mutex<Vec<u8>>>);

struct SharedLogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogBuffer {
    type Writer = SharedLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SharedLogWriter(Arc::clone(&self.0))
    }
}

/// With only one subscriber alive, `tracing` lets the thread that first reaches a log
/// line decide whether it is ever logged. Here that can be another test's, which logs
/// nothing, so a second subscriber stays around.
fn log_to(buffer: &SharedLogBuffer) -> tracing::Dispatch {
    static SECOND: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SECOND.get_or_init(|| tracing::Dispatch::new(tracing_subscriber::registry()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    tracing::Dispatch::new(subscriber)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_f03_user_cancelled_start_logs_info_not_warn_and_sanitizes_invalid_engine() {
    use tracing::instrument::WithSubscriber;

    let srv = DelayedModelServer::start(Duration::from_millis(450));
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(DesktopAppState::with_config_dir(tmp.path().to_path_buf()));
    configure_local_mock_chat(&state, &srv.url);

    let log_buf = SharedLogBuffer::default();
    let dispatch = log_to(&log_buf);

    // 1. User cancels in-flight Chat initial prompt via stop_assistant_session_impl:
    //    audit return still reports Off + error.is_some(), while tracing logs INFO
    //    `start_assistant_session_cancelled` (never WARN `start_assistant_session_done_with_error`).
    let st_start = Arc::clone(&state);
    let start_dispatch = dispatch.clone();
    let start_task = tokio::spawn(
        async move {
            start_assistant_session_impl(
                &st_start,
                None,
                Some("chat".to_owned()),
                Some("f03-cancel-log-check".to_owned()),
            )
            .await
        }
        .with_subscriber(start_dispatch),
    );
    tokio::time::timeout(Duration::from_secs(5), srv.first_seen.notified())
        .await
        .expect("server received initial prompt");

    let stop_snap = stop_assistant_session_impl(&state, None).await.expect("stop");
    assert_eq!(stop_snap.power, AssistantPowerState::Off);
    assert!(stop_snap.confirmed);
    assert!(stop_snap.error.is_none());

    let start_snap = start_task.await.expect("join start").expect("start ok");
    assert_eq!(start_snap.power, AssistantPowerState::Off);
    assert!(
        start_snap.confirmed,
        "clean confirmed stop must settle with confirmed=true"
    );
    assert!(
        start_snap.error.is_none(),
        "clean user-cancelled start must keep error=None so UI never flashes false error (63A §5.3): {:?}",
        start_snap.error
    );
    assert!(
        start_snap.session_epoch >= 2,
        "stop during start must advance session_epoch past start epoch (got {})",
        start_snap.session_epoch
    );

    // 2. Invalid requested_engine string is sanitized to "invalid" in structured logs.
    let invalid_res = start_assistant_session_impl(
        &state,
        None,
        Some("secret-invalid-engine-token".to_owned()),
        None,
    )
    .with_subscriber(dispatch.clone())
    .await;
    assert!(invalid_res.is_err());

    let logs = String::from_utf8_lossy(&log_buf.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    assert!(
        logs.contains("start_assistant_session_cancelled") && logs.contains("cancelled=true"),
        "expected INFO start_assistant_session_cancelled in logs, got:\n{logs}"
    );
    assert!(
        !logs.contains("start_assistant_session_done_with_error"),
        "user-cancelled start MUST NOT log WARN start_assistant_session_done_with_error, got:\n{logs}"
    );
    assert!(
        logs.contains("requested_engine=\"invalid\"") || logs.contains("requested_engine=invalid"),
        "invalid engine must be classified as requested_engine=invalid, got:\n{logs}"
    );
    assert!(
        !logs.contains("secret-invalid-engine-token"),
        "untrusted invalid engine string must never be echoed into logs, got:\n{logs}"
    );

    state.shutdown_embedded_daemon_async().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_f03_skydive_local_only_startup_failure_logs_warn_not_cancelled() {
    use tracing::instrument::WithSubscriber;

    let key_env = "RUSTCUA_TEST_R2_SKYDIVE_LOCAL_ONLY_KEY";
    let secret_sentinel = "sk-r2-local-only-sentinel-9999";
    let tmp = tempfile::tempdir().expect("tempdir");
    if std::env::var_os(key_env).is_none() {
        // SkyDive looks for its key in the environment and in the home folder.
        let home = [
            ("KIKIDIVE_HOME", tmp.path().as_os_str()),
            (key_env, secret_sentinel.as_ref()),
        ];
        return run_alone(
            "r2_f03_skydive_local_only_startup_failure_logs_warn_not_cancelled",
            &home,
        );
    }
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());

    let mut cfg = AppConfig::default();
    cfg.local_only = true;
    cfg.control.default_engine = Some(kiki_dive_runtime::config::DefaultEngine::Skydive);
    cfg.control.wake_enabled = false;
    cfg.audio_input.mic_mode = Some(MicMode::Off);
    cfg.routing.speech = RoleRoute::Named("disabled".to_owned());
    cfg.skydive.access_method = kiki_dive_runtime::config::SkydiveAccessMethod::Relay;
    cfg.ui.skydive_gateway.enabled = true;
    cfg.ui.skydive_gateway.base_url = "https://skydive.example.test".to_owned();
    cfg.ui.skydive_gateway.key_env = Some(key_env.to_owned());
    save_app_config_core(&state, &cfg).expect("save local_only skydive cfg");
    save_secret_impl(&state, key_env, secret_sentinel).expect("save synthetic skydive key");

    // Launch a silent embedded daemon so start_assistant_session_impl enters the real
    // SkyDive spawned `run_connect_with_runtime` path (without GUI or audible audio).
    let mock_audio = Arc::new(MockAudio::new());
    let daemon = launch_daemon(&cfg, tmp.path(), true, Some(mock_audio)).await;
    let ipc = spawn_ipc_server(state.ipc_endpoint.clone(), daemon.clone()).expect("ipc");

    let log_buf = SharedLogBuffer::default();
    let dispatch = log_to(&log_buf);

    // Trigger two consecutive non-user local_only startup failures (matching R2's 2-click repro).
    for attempt in 1..=2 {
        let snap = start_assistant_session_impl(
            &state,
            None,
            Some("skydive".to_owned()),
            Some(format!("local-only-attempt-{attempt}")),
        )
        .with_subscriber(dispatch.clone())
        .await
        .expect("start_assistant_session_impl returns Ok(Off snapshot) on runtime failure");
        assert_eq!(snap.power, AssistantPowerState::Off);
        assert!(snap.confirmed);
        assert_eq!(
            snap.session_epoch, attempt as u64,
            "non-user failure must stay on its own start epoch without fake stop bump"
        );
        let err_text = snap
            .error
            .as_deref()
            .expect("non-user SkyDive local_only failure must preserve error message");
        assert!(
            err_text.contains("local_only") || err_text.contains("cloud egress blocked"),
            "attempt {attempt}: expected local_only/cloud egress error, got: {err_text}"
        );
        assert!(
            !err_text.contains(secret_sentinel),
            "attempt {attempt}: secret sentinel leaked in snapshot error"
        );
    }

    let logs = String::from_utf8_lossy(&log_buf.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    let warn_count = logs.matches("start_assistant_session_done_with_error").count();
    assert_eq!(
        warn_count, 2,
        "both non-user SkyDive startup failures MUST log WARN start_assistant_session_done_with_error, got:\n{logs}"
    );
    assert!(
        !logs.contains("start_assistant_session_cancelled"),
        "non-user SkyDive startup failures MUST NOT be misclassified as start_assistant_session_cancelled, got:\n{logs}"
    );
    assert!(
        logs.contains("local_only") || logs.contains("cloud egress blocked"),
        "diagnostic log must preserve real failure cause, got:\n{logs}"
    );
    assert!(
        !logs.contains(secret_sentinel),
        "diagnostic log must never echo secret sentinel"
    );

    state.shutdown_embedded_daemon_async().await;
    daemon.cancellation_token().cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), ipc).await;
}
