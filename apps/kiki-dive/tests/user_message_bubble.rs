//! End-to-end headless verification of the standalone `user-message-bubble`
//! overlay across a real `DaemonServer`, real SQLite delivery store, real
//! `LocalIpcClient`, real `DesktopApp` links, and real `kiki_dive::App` UI
//! (zero OS windows, zero audio output).

mod support;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use kiki_dive_contract::DeliverySeverity;
use kiki_dive_runtime::{
    audio::AudioDuplexGate,
    config::{AppConfig, EnvFileStore},
    control::{ControlConfig, ControlHandle, ControlRuntime},
    daemon::{
        DaemonIpc, DaemonServer,
        ipc::{IpcRequest, IpcResponse, LocalIpcClient},
        spawn_ipc_server,
    },
    delivery::{DeliveryStore, RuntimeEventHub, UserMessageDeliveryService},
    desktop::{DesktopBackend, FakeDesktop},
    models::tts::TtsSynthesisRequest,
    overlay::{NoopOverlay, Overlay},
    telemetry::JsonlLedger,
};
use kiki_desktop_core::{
    DesktopApp,
    assistant_power::{
        AssistantActualActivity, AssistantEngineKind, AssistantPhase, AssistantPowerState,
    },
    capsule::layout::CapsuleState,
    commands::{self, DesktopAppState},
    host::DesktopEvent,
};
use kiki_dive::{App, AppProps};
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;

struct RunningDaemon {
    server: DaemonServer,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
    _dir: tempfile::TempDir,
}

impl RunningDaemon {
    async fn start_at(endpoint: PathBuf) -> Self {
        let dir = tempfile::tempdir().expect("daemon tempdir");
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        let config_path = config_dir.join("config.toml");
        let cfg = AppConfig::default();
        let env_store = EnvFileStore::new(config_dir.join("env"));
        let models = kiki_dive_runtime::models::routing::build_models_for_app(&cfg, &env_store)
            .expect("model bundle");
        let desktop: Arc<dyn DesktopBackend> = Arc::new(FakeDesktop::new());
        let overlay: Arc<dyn Overlay> = Arc::new(NoopOverlay::new());
        let control = ControlHandle::start_with_runtime(
            ControlConfig::from(&cfg),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .expect("control handle");
        let ledger = Arc::new(JsonlLedger::new(config_dir.join("ledger")).expect("ledger"));
        let server = DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            &cfg,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("daemon server");

        let effective_delivery = cfg
            .resolve_delivery(None, None, false)
            .map(|r| r.effective)
            .unwrap_or_default();
        let delivery = UserMessageDeliveryService::new(
            DeliveryStore::open_in_memory().expect("in-memory sqlite delivery store"),
            RuntimeEventHub::default(),
            None,
            AudioDuplexGate::new(),
            None,
            None,
            effective_delivery,
            TtsSynthesisRequest::default(),
        );
        let ticking = Arc::clone(&delivery);
        let cancel = server.cancellation_token();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(25));
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => ticking.tick().await,
                }
            }
        });

        let server = server.with_delivery(delivery);
        let handle = spawn_ipc_server(endpoint, server.clone()).expect("spawn ipc server");
        Self {
            server,
            handle,
            _dir: dir,
        }
    }

    async fn shutdown(self) {
        self.server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.handle).await;
    }
}

async fn submit_message(
    endpoint: &Path,
    session_id: &str,
    call_key: &str,
    text: &str,
    continue_work: bool,
) {
    let client = LocalIpcClient::new(endpoint.to_path_buf()).with_timeout(Duration::from_secs(5));
    let bind = client
        .request(IpcRequest::DeliveryBindSession {
            session_id: session_id.to_owned(),
            channel: Some("skydive".to_owned()),
            is_root_session: true,
            allow_host_delivery: true,
        })
        .await
        .expect("DeliveryBindSession");
    assert!(
        matches!(bind, IpcResponse::Accepted),
        "expected Accepted from DeliveryBindSession, got {bind:?}"
    );
    let resp = client
        .request(IpcRequest::DeliverySubmit {
            session_id: session_id.to_owned(),
            task_id: "t1".to_owned(),
            input_segment_id: "seg1".to_owned(),
            call_key: call_key.to_owned(),
            text: text.to_owned(),
            continue_work,
            severity: DeliverySeverity::Normal,
        })
        .await
        .expect("DeliverySubmit");
    assert!(
        matches!(resp, IpcResponse::DeliveryAccepted { .. }),
        "expected DeliveryAccepted, got {resp:?}"
    );
}

fn wait_window(ui: &mut Headless, id: &str, open: bool, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let is_open = ui.window_state(id)?.is_some();
        if is_open == open {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "window `{id}` open={is_open}, expected {open}; windows={:?}; texts={:?}",
                ui.window_ids()?,
                ui.screen().texts()
            ));
        }
        ui.wait(Duration::from_millis(20))?;
    }
}

fn wait_text(ui: &mut Headless, needle: &str, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        if ui.shows(needle) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "expected `{needle}` on screen; got {:?}",
                ui.screen().texts()
            ));
        }
        ui.wait(Duration::from_millis(20))?;
    }
}

fn wait_for_snapshot_cached(
    rt: &tokio::runtime::Runtime,
    daemon: &RunningDaemon,
    session_id: &str,
) {
    rt.block_on(async {
        let hub = daemon
            .server
            .delivery_service()
            .expect("delivery")
            .event_hub()
            .clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let (_, snapshots, _) = hub.subscribe_all_with_snapshots();
            if snapshots.iter().any(|ev| ev.session_id == session_id) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {session_id} snapshot in hub"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
}

#[test]
fn real_daemon_bubble_covers_cold_snapshot_cli_session_and_skydive_speaking() -> Result<(), String> {
    support::watch_failures();

    let dir = tempfile::tempdir().expect("app tempdir");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");

    let mut state = DesktopAppState::with_config_dir(PathBuf::from(dir.path()));
    state.auto_spawn_embedded_daemon = false;
    let endpoint = state.ipc_endpoint.clone();

    // 1. Start real external daemon and pre-populate historical message BEFORE desktop attaches (B3).
    let daemon = runtime.block_on(RunningDaemon::start_at(endpoint.clone()));
    runtime.block_on(submit_message(
        &endpoint,
        "preexisting-session",
        "k-old-1",
        "冷启前的旧缓存消息",
        false,
    ));
    wait_for_snapshot_cached(&runtime, &daemon, "preexisting-session");

    // 2. Start headless `kiki_dive::App` with capsule visible in Orb mode.
    let app = DesktopApp::new(state, runtime.handle().clone());
    let backend = app.clone();
    let root = Root::new::<App>(move || AppProps {
        backend: backend.clone().into(),
    })
    .capabilities(kiki_dive::capabilities());
    let mut config = EngineConfig::new(root);
    config.environment = support::desktop();
    let mut ui = Headless::start(config).map_err(|e| e.to_string())?;

    wait_window(&mut ui, "capsule", true, Duration::from_secs(5))?;

    // Headless has no real Win32 HWND so `start(&app)` cannot place the capsule via Win32;
    // put the capsule explicitly into visible Orb state as on a live desktop.
    let mut initial_orb = kiki_desktop_core::capsule::current_state(&app);
    initial_orb.visible = true;
    initial_orb.mode = CapsuleState::Orb;
    app.emit(DesktopEvent::Capsule(initial_orb));
    ui.wait(Duration::from_millis(80))?;

    // Attach to the external daemon and receive the pre-existing cached snapshot.
    let attached = runtime
        .block_on(app.ensure_embedded_daemon(Some(&app)))
        .map_err(|e| e.to_string())?;
    assert!(!attached, "must attach to external daemon");

    // Give the snapshot stream time to land; bubble MUST remain closed (B3).
    ui.wait(Duration::from_millis(350))?;
    assert!(
        ui.window_state("overlay:user-message-bubble")?.is_none(),
        "B3: pre-subscribe cached history must NOT pop a bubble on cold start"
    );

    // 3. Independent CLI (`kikidive skydive connect`) sends live message while desktop assistant is Off (B1).
    assert_eq!(app.assistant_power.snapshot().power, AssistantPowerState::Off);
    runtime.block_on(submit_message(
        &endpoint,
        "cli-skydive-handshake-9",
        "k-cli-live-1",
        "独立 CLI 实时进度消息",
        true,
    ));
    wait_window(&mut ui, "overlay:user-message-bubble", true, Duration::from_secs(5))?;
    wait_text(&mut ui, "独立 CLI 实时进度消息", Duration::from_secs(3))?;

    // Expanding the capsule immediately unmounts the standalone bubble.
    let mut expanded = kiki_desktop_core::capsule::current_state(&app);
    expanded.visible = true;
    expanded.mode = CapsuleState::Expanded;
    app.emit(DesktopEvent::Capsule(expanded));
    wait_window(&mut ui, "overlay:user-message-bubble", false, Duration::from_secs(3))?;

    // Return to Collapsed bar, verify live reply pops, then hiding capsule unmounts immediately.
    let mut collapsed = kiki_desktop_core::capsule::current_state(&app);
    collapsed.visible = true;
    collapsed.mode = CapsuleState::Collapsed;
    app.emit(DesktopEvent::Capsule(collapsed));
    ui.wait(Duration::from_millis(80))?;
    runtime.block_on(submit_message(
        &endpoint,
        "cli-skydive-handshake-9",
        "k-cli-live-2",
        "悬浮条形态实时回复",
        false,
    ));
    wait_window(&mut ui, "overlay:user-message-bubble", true, Duration::from_secs(5))?;
    wait_text(&mut ui, "悬浮条形态实时回复", Duration::from_secs(3))?;

    let mut hidden = kiki_desktop_core::capsule::current_state(&app);
    hidden.visible = false;
    hidden.mode = CapsuleState::Collapsed;
    app.emit(DesktopEvent::Capsule(hidden));
    wait_window(&mut ui, "overlay:user-message-bubble", false, Duration::from_secs(3))?;

    // Return to Orb and verify `voice-preview-*` session stays suppressed.
    let mut orb = kiki_desktop_core::capsule::current_state(&app);
    orb.mode = CapsuleState::Orb;
    orb.visible = true;
    app.emit(DesktopEvent::Capsule(orb));
    ui.wait(Duration::from_millis(120))?;
    runtime.block_on(submit_message(
        &endpoint,
        "voice-preview-test-1",
        "k-preview-1",
        "音色试听不应该弹气泡",
        false,
    ));
    ui.wait(Duration::from_millis(300))?;
    assert!(
        ui.window_state("overlay:user-message-bubble")?.is_none(),
        "voice-preview-* session must NOT pop a standalone bubble"
    );

    // 4. External daemon + SkyDive TTS playback holds speaking state & badge against local uplink gate (B2).
    let (epoch, _, _) = app.assistant_power.begin_start(AssistantEngineKind::Skydive);
    app.assistant_power
        .mark_started(
            epoch,
            AssistantActualActivity {
                capturing_mic: true,
                ..AssistantActualActivity::default()
            },
        )
        .expect("skydive on");
    let gate = daemon
        .server
        .delivery_service()
        .expect("delivery")
        .duplex_gate()
        .clone();
    gate.set_playback_active(true);

    runtime.block_on(submit_message(
        &endpoint,
        "skydive-live-session",
        "k-sky-1",
        "正在为你播报结果",
        false,
    ));
    wait_window(&mut ui, "overlay:user-message-bubble", true, Duration::from_secs(5))?;
    wait_text(&mut ui, "正在为你播报结果", Duration::from_secs(3))?;
    wait_text(&mut ui, "播报中", Duration::from_secs(3))?;

    // Local SkyDive uplink gate reports `speaking=false` with active mic level —
    // must NOT clear external daemon speaking phase or drop the "播报中" badge.
    assert!(app.assistant_power.set_speaking(epoch, false).is_none());
    let _ = app.assistant_power.set_audio_level(epoch, 0.35);
    ui.wait(Duration::from_millis(100))?;
    assert_eq!(
        app.assistant_power.snapshot().phase,
        AssistantPhase::Speaking
    );
    assert!(app.assistant_power.daemon_speaking());
    assert!(ui.shows("播报中"));

    // Release external playback lease -> speaking clears cleanly and badge disappears.
    gate.set_playback_active(false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.assistant_power.daemon_speaking() || ui.shows("播报中") {
        assert!(
            Instant::now() < deadline,
            "daemon_speaking / 播报中 did not clear after playback ended"
        );
        ui.wait(Duration::from_millis(20))?;
    }
    assert_eq!(
        app.assistant_power.snapshot().phase,
        AssistantPhase::Listening
    );

    // Clean shutdown.
    let _ = commands::get_assistant_state(&app);
    runtime.block_on(app.shutdown_embedded_daemon_async());
    runtime.block_on(daemon.shutdown());
    drop(ui);
    support::no_failures();
    Ok(())
}

#[test]
fn starting_chat_during_external_daemon_speech_does_not_latch_speaking_or_bubble()
-> Result<(), String> {
    support::watch_failures();

    let dir = tempfile::tempdir().expect("app tempdir");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");

    let mut state = DesktopAppState::with_config_dir(PathBuf::from(dir.path()));
    state.auto_spawn_embedded_daemon = false;
    let endpoint = state.ipc_endpoint.clone();

    let daemon = runtime.block_on(RunningDaemon::start_at(endpoint.clone()));
    let gate = daemon
        .server
        .delivery_service()
        .expect("delivery")
        .duplex_gate()
        .clone();

    let app = DesktopApp::new(state, runtime.handle().clone());
    let backend = app.clone();
    let root = Root::new::<App>(move || AppProps {
        backend: backend.clone().into(),
    })
    .capabilities(kiki_dive::capabilities());
    let mut config = EngineConfig::new(root);
    config.environment = support::desktop();
    let mut ui = Headless::start(config).map_err(|e| e.to_string())?;

    wait_window(&mut ui, "capsule", true, Duration::from_secs(5))?;

    let mut bar = kiki_desktop_core::capsule::current_state(&app);
    bar.visible = true;
    bar.mode = CapsuleState::Collapsed;
    app.emit(DesktopEvent::Capsule(bar));
    ui.wait(Duration::from_millis(80))?;

    let attached = runtime
        .block_on(app.ensure_embedded_daemon(Some(&app)))
        .map_err(|e| e.to_string())?;
    assert!(!attached, "must attach to external daemon");

    // 1. Order A (B5): External daemon starts speaking while desktop is Off, then Chat starts.
    gate.set_playback_active(true);
    runtime.block_on(submit_message(
        &endpoint,
        "cli-b5-session",
        "k-b5-1",
        "外部播报进行中",
        true,
    ));
    wait_window(&mut ui, "overlay:user-message-bubble", true, Duration::from_secs(5))?;
    wait_text(&mut ui, "播报中", Duration::from_secs(3))?;

    let started = runtime
        .block_on(commands::start_assistant_session(
            &app,
            Some("chat".to_owned()),
            None,
        ))
        .map_err(|e| e.to_string())?;
    assert_eq!(started.power, AssistantPowerState::On);
    assert_eq!(started.engine, AssistantEngineKind::Chat);
    assert_eq!(started.phase, AssistantPhase::Speaking);

    // Release external daemon playback -> must clear both `daemon_speaking` AND `phase`
    // without leaving a latched shadow on the local engine `speaking` bit.
    gate.set_playback_active(false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.assistant_power.daemon_speaking()
        || app.assistant_power.snapshot().phase == AssistantPhase::Speaking
        || ui.shows("播报中")
    {
        if Instant::now() >= deadline {
            return Err(format!(
                "B5 latch: daemon_speaking={}, phase={:?}, shows_badge={}",
                app.assistant_power.daemon_speaking(),
                app.assistant_power.snapshot().phase,
                ui.shows("播报中")
            ));
        }
        ui.wait(Duration::from_millis(20))?;
    }

    // Subsequent silent progress must show WITHOUT "播报中" and auto-fade & unmount
    // after its normal dwell + exit duration (4500ms + 220ms = 4720ms).
    runtime.block_on(submit_message(
        &endpoint,
        "cli-b5-session",
        "k-b5-2",
        "播报结束后的普通进度",
        true,
    ));
    wait_window(&mut ui, "overlay:user-message-bubble", true, Duration::from_secs(3))?;
    wait_text(&mut ui, "播报结束后的普通进度", Duration::from_secs(3))?;
    assert!(
        !ui.shows("播报中"),
        "silent progress after playback ended must not display 播报中"
    );
    wait_window(&mut ui, "overlay:user-message-bubble", false, Duration::from_secs(7))?;

    // 2. Order B: Chat already On -> external daemon speaks -> release -> auto-unmounts.
    gate.set_playback_active(true);
    runtime.block_on(submit_message(
        &endpoint,
        "cli-b5-session",
        "k-b5-3",
        "开启后新播报",
        true,
    ));
    wait_window(&mut ui, "overlay:user-message-bubble", true, Duration::from_secs(5))?;
    wait_text(&mut ui, "开启后新播报", Duration::from_secs(3))?;
    wait_text(&mut ui, "播报中", Duration::from_secs(3))?;

    gate.set_playback_active(false);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.assistant_power.daemon_speaking()
        || app.assistant_power.snapshot().phase == AssistantPhase::Speaking
        || ui.shows("播报中")
    {
        if Instant::now() >= deadline {
            return Err(format!(
                "Order B did not clear speaking: phase={:?}",
                app.assistant_power.snapshot().phase
            ));
        }
        ui.wait(Duration::from_millis(20))?;
    }
    wait_window(&mut ui, "overlay:user-message-bubble", false, Duration::from_secs(7))?;

    runtime.block_on(app.shutdown_embedded_daemon_async());
    runtime.block_on(daemon.shutdown());
    drop(ui);
    support::no_failures();
    Ok(())
}
