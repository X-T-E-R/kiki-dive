//! The service this process hosts: starting, reusing and ending it.

use std::{path::PathBuf, sync::Arc, time::Duration};

use kiki_dive_runtime::{
    control::ControlError,
    daemon::{
        DaemonIpc, DaemonServer,
        ipc::{LocalIpcClient, spawn_ipc_server},
    },
    desktop::{DesktopBackend, DesktopError, FakeDesktop},
    overlay::HudOptions,
};
use kiki_dive_cli::{
    resident_daemon::{Backends, MountedDeviceIpc, launch_resident_with_host, spawn_resident_ipc_servers},
};
use tokio_util::sync::CancellationToken;

use super::{
    CONTROL_IPC_TIMEOUT, DaemonLifecycleDto, DaemonLifecycleState, DesktopAppState, emit_assistant_snapshot,
    emit_daemon_lifecycle, emit_lifecycle_snapshot, lifecycle_from_session_state, power_off_request,
    query_daemon_status_detail, stop_voice_preview,
};
use crate::{
    assistant_power::{AssistantEngineKind, AssistantPowerState},
    host::DesktopApp,
};

const DESKTOP_RETRY_FIRST: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(2)
};
const DESKTOP_RETRY_LONGEST: Duration = Duration::from_secs(30);

/// Why the service did not start.
struct StartFailure {
    message: String,
    /// There is no desktop to work on at the moment, as while the display sleeps
    /// or is locked. That passes by itself.
    desktop_away: bool,
}

impl From<String> for StartFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            desktop_away: false,
        }
    }
}

impl StartFailure {
    fn new(err: &(dyn std::error::Error + 'static)) -> Self {
        let desktop = match err.downcast_ref::<ControlError>() {
            Some(ControlError::Desktop(err)) => Some(err),
            _ => err.downcast_ref::<DesktopError>(),
        };
        let reason = err.to_string();
        if matches!(desktop, Some(DesktopError::Unavailable(_))) {
            Self {
                message: format!(
                    "现在没有可用的桌面，屏幕可能在休眠或锁定；恢复后会自动启动本地守护服务。（{reason}）"
                ),
                desktop_away: true,
            }
        } else {
            format!("启动内嵌本地守护服务失败：{reason}").into()
        }
    }
}

/// The resident daemon running in this process.
pub struct EmbeddedDaemonHandle {
    pub server: DaemonServer,
    pub cancel: CancellationToken,
    pub ipc_endpoint: PathBuf,
    pub join_handle: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl EmbeddedDaemonHandle {
    async fn shutdown(self) {
        self.cancel.cancel();
        if let Err(err) = self
            .join_handle
            .await
            .map_err(std::io::Error::other)
            .and_then(|res| res)
        {
            tracing::error!(%err, "embedded daemon shutdown failed");
        }
    }

    /// Whether the service still serves, whatever a single probe said.
    pub(super) fn is_running(&self) -> bool {
        !self.cancel.is_cancelled() && !self.join_handle.is_finished()
    }
}

impl DesktopAppState {
    /// Uses the service that answers on the endpoint, if one does.
    async fn attach_running_service(&self, app: Option<&DesktopApp>) -> bool {
        let Ok((_, session_state)) = query_daemon_status_detail(&self.ipc_endpoint).await else {
            return false;
        };
        let lifecycle = lifecycle_from_session_state(session_state);
        self.set_lifecycle(lifecycle, None);
        self.sync_external_daemon_power_state(app).await;
        self.ensure_service_links(app);
        tracing::info!(reused = true, ?lifecycle, "daemon_start_ready");
        if let Some(app) = app {
            emit_daemon_lifecycle(self, app).await;
        }
        true
    }

    /// Makes sure a service answers on the endpoint: the one already there, in
    /// this process or outside, or a new one in this process. Returns whether
    /// it started one.
    ///
    /// # Errors
    /// None could be started. With an app, one that only lacked a desktop is
    /// started as soon as there is one.
    pub async fn ensure_embedded_daemon(&self, app: Option<&DesktopApp>) -> Result<bool, String> {
        // This start takes the place of the one that waits. Without an app it
        // could not wait itself.
        if app.is_some() {
            self.stop_waiting_for_desktop();
        }
        tracing::info!(endpoint = %self.ipc_endpoint.display(), "daemon_start_begin");
        self.start_embedded_daemon(app, None)
            .await
            .map_err(|failure| failure.message)
    }

    fn stop_waiting_for_desktop(&self) {
        self.desktop_wait.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Starts the service again and again until there is a desktop for it.
    fn wait_for_desktop(&self, app: &DesktopApp) {
        let over = CancellationToken::new();
        *self.desktop_wait.lock().unwrap_or_else(|e| e.into_inner()) = Some(over.clone().drop_guard());
        let waiting = app.clone();
        app.spawn(async move {
            let mut pause = DESKTOP_RETRY_FIRST;
            loop {
                tokio::select! {
                    biased;
                    () = over.cancelled() => return,
                    () = tokio::time::sleep(pause) => {}
                }
                pause = (pause * 2).min(DESKTOP_RETRY_LONGEST);
                match waiting.start_embedded_daemon(Some(&waiting), Some(&over)).await {
                    Err(failure) if failure.desktop_away => {}
                    _ => return,
                }
            }
        });
    }

    /// `waiting` is of a start that was tried before and found no desktop: only a
    /// different outcome is news, and none once it is cancelled.
    async fn start_embedded_daemon(
        &self,
        app: Option<&DesktopApp>,
        waiting: Option<&CancellationToken>,
    ) -> Result<bool, StartFailure> {
        let start = std::time::Instant::now();
        if self.attach_running_service(app).await {
            return Ok(false);
        }
        let mut guard = self.embedded_daemon.lock().await;
        if waiting.is_some_and(CancellationToken::is_cancelled) {
            return Ok(false);
        }
        if guard.as_ref().is_some_and(EmbeddedDaemonHandle::is_running) {
            // Too busy to answer in time, not gone.
            drop(guard);
            tracing::warn!("daemon_probe_timed_out_while_running");
            if !self.attach_running_service(app).await {
                self.set_lifecycle(DaemonLifecycleState::Ready, None);
                self.ensure_service_links(app);
            }
            return Ok(false);
        }
        if waiting.is_none() {
            self.set_lifecycle(DaemonLifecycleState::Starting, None);
            if let Some(app) = app {
                emit_lifecycle_snapshot(
                    app,
                    DaemonLifecycleDto::unconnected(
                        DaemonLifecycleState::Starting,
                        false,
                        Some("正在启动本地守护服务…".to_owned()),
                    ),
                );
            }
        }
        if let Some(ended) = guard.take() {
            ended.shutdown().await;
        }
        let launched = self.launch_embedded_daemon().await;
        // Told while the guard is held, so that a stop that waits for it has the
        // last word.
        let started = match launched {
            Ok(handle) => {
                *guard = Some(handle);
                self.set_lifecycle(DaemonLifecycleState::Ready, None);
                self.ensure_service_links(app);
                tracing::info!(
                    elapsed_ms = start.elapsed().as_millis(),
                    reused = false,
                    waited_for_desktop = waiting.is_some(),
                    "daemon_start_ready"
                );
                Ok(true)
            }
            Err(failure) if failure.desktop_away && waiting.is_some() => return Err(failure),
            Err(failure) => {
                tracing::error!(elapsed_ms = start.elapsed().as_millis(), error = %failure.message, "daemon_start_error");
                let lifecycle = match app.filter(|_| failure.desktop_away) {
                    Some(app) => {
                        self.wait_for_desktop(app);
                        DaemonLifecycleState::WaitingForDesktop
                    }
                    None => DaemonLifecycleState::Error,
                };
                self.set_lifecycle(lifecycle, Some(failure.message.clone()));
                Err(failure)
            }
        };
        drop(guard);
        if let Some(app) = app {
            emit_assistant_snapshot(app, self, &self.assistant_power.snapshot());
            emit_daemon_lifecycle(self, app).await;
        }
        started
    }

    async fn start_service(&self) -> Result<(DaemonServer, Option<MountedDeviceIpc>), StartFailure> {
        let (cfg, _legacy, _err) = self.load_config_checked();
        #[cfg(test)]
        if self.simulated_service.load(std::sync::atomic::Ordering::Relaxed) {
            use std::sync::atomic::Ordering::SeqCst;
            self.starts.fetch_add(1, SeqCst);
            let asleep = self
                .starts_asleep
                .fetch_update(SeqCst, SeqCst, |left| left.checked_sub(1));
            if asleep.is_ok() {
                let away = DesktopError::Unavailable("CGGetActiveDisplayList (empty)".to_owned());
                return Err(StartFailure::new(&ControlError::from(away)));
            }
            let server = crate::test_support::simulated_service(self.config_path(), cfg, true).await;
            // An embedded service waits for the assistant to be turned on.
            server.set_assistant_power(false, None, None, false).await?;
            return Ok((server, None));
        }
        let headless = self.embedded_daemon_headless;
        let pretend = || Arc::new(FakeDesktop::new()) as Arc<dyn DesktopBackend>;
        let (server, devices) = launch_resident_with_host(
            cfg,
            HudOptions::default(),
            Some(self.config_dir.clone()),
            self.config_path(),
            headless,
            true,
            Backends {
                desktop: headless.then(pretend),
                ..Backends::default()
            },
            &self.ipc_endpoint,
        )
        .await
        .map_err(|err| StartFailure::new(&*err))?;
        server.set_host_identity(kiki_dive_cli::resident_daemon::host_identity_with_version(
            "desktop_gui",
            env!("CARGO_PKG_VERSION"),
        ));
        Ok((server, Some(devices)))
    }

    async fn launch_embedded_daemon(&self) -> Result<EmbeddedDaemonHandle, StartFailure> {
        let (server, device_runtime) = self.start_service().await?;
        let cancel = server.cancellation_token();
        // The assistant stays on when its service had to be replaced.
        let snap = self.assistant_power.snapshot();
        if snap.power == AssistantPowerState::On
            && let Err(err) = server
                .set_assistant_power(
                    true,
                    Some(snap.mic_mode),
                    Some(snap.actual.capturing_system_audio),
                    snap.engine == AssistantEngineKind::Chat,
                )
                .await
        {
            self.assistant_power.mark_session_ended(
                snap.session_epoch,
                Some(format!("本地服务重新启动后没能继续：{err}")),
            );
        }
        let join_handle = if let Some(device_runtime) = device_runtime {
            spawn_resident_ipc_servers(
                self.ipc_endpoint.clone(),
                server.clone(),
                device_runtime,
            )
            .await
            .map_err(|err| format!("绑定本地守护服务与设备通信端口失败：{err}"))?
        } else {
            spawn_ipc_server(self.ipc_endpoint.clone(), server.clone())
                .map_err(|err| format!("绑定本地守护服务通信端口失败：{err}"))?
        };
        Ok(EmbeddedDaemonHandle {
            server,
            cancel,
            ipc_endpoint: self.ipc_endpoint.clone(),
            join_handle,
        })
    }

    /// Ends the service in this process and everything that runs on it, and
    /// waits until it let go of the inputs and closed its recordings. An
    /// external service only loses the assistant's authorization.
    pub async fn shutdown_embedded_daemon_async(&self) {
        let was_powered_on = self.assistant_power.is_powered_on();
        if let Some(cancel) = self.assistant_power.current_cancel_token() {
            cancel.cancel();
        }
        if let Some(active) = self.active_session() {
            active.cancel.cancel();
        }
        // It would hold its port, and this process, until the link expires.
        crate::skydive_oauth::cancel_login(&self.oauth_login);
        self.stop_waiting_for_desktop();
        self.stop_service_links();
        self.cancel_active_voice_operations();
        #[cfg(feature = "voice-hub")]
        if let Some(rt) = self.existing_fallback_voice_runtime() {
            rt.set_power_state(false, u64::MAX);
        }
        let _ = self.mic_tester.stop().await;
        stop_voice_preview(self);
        let engine_join = self.active_engine_join.lock().await.take();
        if let Some((_, handle)) = engine_join {
            if let Err(err) = handle.await {
                tracing::error!(%err, "assistant engine shutdown failed");
            }
        }
        let handle = {
            let mut running = self.embedded_daemon.lock().await;
            // What a start that was still under way has set up since.
            self.stop_waiting_for_desktop();
            self.stop_service_links();
            running.take()
        };
        if let Some(handle) = handle {
            handle.shutdown().await;
        } else if was_powered_on {
            let client = LocalIpcClient::new(self.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
            let _ = client.request(power_off_request()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering::SeqCst;

    use kiki_dive_contract::MicMode;
    use kiki_dive_runtime::{
        audio::AudioDuplexGate,
        daemon::ipc::{IpcRequest, IpcResponse},
    };

    use super::*;
    use crate::assistant_power::AssistantActualActivity;
    use crate::commands::{
        ActiveEngineChannel, ActiveEngineSession, ActiveSessionGuard, clear_annotations, probe_daemon_health,
        query_daemon_status, set_assistant_mic_mode_impl, submit_capsule_task_impl,
    };
    use crate::host::DesktopEvent;
    use crate::test_support::{TestDaemon, eventually, next_event, offline_pipe, test_app};

    #[tokio::test]
    async fn quitting_ends_a_sign_in_and_frees_its_port() {
        use std::net::{Ipv4Addr, TcpListener};

        let tmp = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|l| l.local_addr()).expect("port").port();
        let endpoints = crate::skydive_oauth::CodexOAuthEndpoints {
            redirect_uri: format!("http://127.0.0.1:{port}/auth/callback"),
            ..crate::skydive_oauth::CodexOAuthEndpoints::from_env()
        };
        crate::skydive_oauth::start_login_with_endpoints(
            None,
            state.config_dir.clone(),
            Arc::clone(&state.oauth_login),
            endpoints,
            false,
            true,
        )
        .await
        .expect("sign-in");
        let free = || TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok();
        assert!(!free(), "the sign-in listens");

        state.shutdown_embedded_daemon_async().await;
        assert!(state.oauth_login.lock().expect("login").is_none());
        eventually("the port to be free", || async { free() }).await;
    }

    #[tokio::test]
    async fn embedded_daemon_auto_starts_honest_clear_canvas_live_controls_and_awaits_shutdown() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        state.ipc_endpoint = offline_pipe("embedded-autostart");

        let started = state
            .ensure_embedded_daemon(None)
            .await
            .expect("embedded daemon must auto-start");
        assert!(started, "first ensure must spawn embedded daemon");
        let health = probe_daemon_health(&state).await;
        assert!(health.connected, "embedded daemon must be reachable: {:?}", health.detail);
        assert!(health.embedded_daemon);
        assert!(health.session_id.is_none(), "idle embedded daemon has no active engine session");
        assert!(health.daemon_control_id.is_some());

        // Second ensure is idempotent and reuses the running embedded daemon.
        let second = state
            .ensure_embedded_daemon(None)
            .await
            .expect("idempotent ensure");
        assert!(!second);

        // GAP-04 counterexample: with no live drawing canvas (`NoopOverlay`), clear_annotations
        // MUST NOT return fake `ok=true, delivered=true`.
        let no_canvas = clear_annotations(&state).await;
        assert!(
            !no_canvas.ok && !no_canvas.delivered,
            "NoopOverlay must not fake clear_annotations success: {no_canvas:?}"
        );

        // GAP-01 hot reload: save a new E-stop hotkey & disable double-Escape, then send
        // `ControlApplyConfig` to the live resident daemon without restarting it.
        let mut cfg = state.load_config();
        cfg.ui.hotkeys.estop = "Ctrl+Shift+F12".to_owned();
        cfg.ui.hotkeys.double_escape_estop = false;
        state.save_config(&cfg).expect("save hotkeys");
        let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(2));
        let applied = client
            .request(IpcRequest::ControlApplyConfig)
            .await
            .expect("ControlApplyConfig IPC");
        assert_eq!(applied, IpcResponse::Accepted);

        // GAP-02 & GAP-04 active SkyDive session: real follow-up routing, real canvas clear,
        // and external-style audio gate mute/PTT synchronization.
        let clear_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        struct CountingCanvasOverlay {
            inner: kiki_dive_runtime::overlay::NoopOverlay,
            clears: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl kiki_dive_runtime::overlay::Overlay for CountingCanvasOverlay {
            fn presentation_slot(&self) -> &kiki_dive_runtime::overlay::PresentationSlot {
                self.inner.presentation_slot()
            }
            fn present(
                &self,
                scene: kiki_dive_runtime::overlay::Scene,
            ) -> kiki_dive_runtime::overlay::BoxFuture<'_, Result<(), kiki_dive_runtime::overlay::OverlayError>> {
                self.inner.present(scene)
            }
            fn events(
                &self,
            ) -> kiki_dive_runtime::overlay::BoxStream<
                'static,
                Result<kiki_dive_runtime::overlay::OverlayEvent, kiki_dive_runtime::overlay::OverlayError>,
            > {
                self.inner.events()
            }
            fn hide_for_capture(
                &self,
            ) -> kiki_dive_runtime::overlay::BoxFuture<'_, Result<(), kiki_dive_runtime::overlay::OverlayError>> {
                self.inner.hide_for_capture()
            }
            fn restore_after_capture(
                &self,
            ) -> kiki_dive_runtime::overlay::BoxFuture<'_, Result<(), kiki_dive_runtime::overlay::OverlayError>> {
                self.inner.restore_after_capture()
            }
            fn supports_skydive_canvas(&self) -> bool {
                true
            }
            fn clear_skydive_canvas(
                &self,
            ) -> kiki_dive_runtime::overlay::BoxFuture<'_, Result<(), kiki_dive_runtime::overlay::OverlayError>> {
                let c = Arc::clone(&self.clears);
                Box::pin(async move {
                    c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
            }
        }
        let live_overlay: Arc<dyn kiki_dive_runtime::overlay::Overlay> = Arc::new(CountingCanvasOverlay {
            inner: kiki_dive_runtime::overlay::NoopOverlay::default(),
            clears: Arc::clone(&clear_count),
        });
        let ext_gate = AudioDuplexGate::new();
        let (sd_epoch, sd_cancel, _) = state
            .assistant_power
            .begin_start(AssistantEngineKind::Skydive);
        let _ = state.assistant_power.mark_started(
            sd_epoch,
            AssistantActualActivity {
                connected: true,
                ..Default::default()
            },
        );
        let (sd_tx, mut sd_rx) = tokio::sync::mpsc::unbounded_channel();
        let sd_guard = ActiveSessionGuard::new(&state.active_engine_session);
        assert!(sd_guard.register_for_epoch(
            &state.assistant_power,
            ActiveEngineSession {
                session_id: "skydive-live-99".to_owned(),
                engine: "skydive".to_owned(),
                session_epoch: sd_epoch,
                cancel: sd_cancel,
                channel: ActiveEngineChannel::Skydive {
                    text_tx: sd_tx,
                    overlay: Some(live_overlay),
                    audio_gate: Some(Arc::clone(&ext_gate)),
                    audio_uplink: None,
                },
            },
        ));

        let cleared = clear_annotations(&state).await;
        assert!(cleared.ok && cleared.delivered);
        assert_eq!(clear_count.load(std::sync::atomic::Ordering::SeqCst), 1);

        set_assistant_mic_mode_impl(&state, None, MicMode::Off)
            .await
            .expect("off");
        assert!(ext_gate.is_mic_muted());
        assert!(
            !ext_gate.is_global_muted(),
            "muting microphone input must not globally silence system loopback audio"
        );
        set_assistant_mic_mode_impl(&state, None, MicMode::Continuous)
            .await
            .expect("on");
        assert!(!ext_gate.is_mic_muted());

        let sd_responder = tokio::spawn(async move {
            let msg = sd_rx.recv().await.expect("skydive followup");
            assert_eq!(msg.text, "点右侧按钮");
            let _ = msg.reply.send(Ok(()));
        });
        let sd_receipt = submit_capsule_task_impl(
            &state,
            "点右侧按钮".to_owned(),
            Some("skydive".to_owned()),
            Some("skydive-live-99".to_owned()),
        )
        .await;
        sd_responder.await.expect("sd responder");
        assert!(sd_receipt.ok, "skydive followup failed: {sd_receipt:?}");
        assert_eq!(sd_receipt.session_id.as_deref(), Some("skydive-live-99"));
        drop(sd_guard);

        // GAP-02 shutdown awaits JoinHandle until server teardown completes.
        state.shutdown_embedded_daemon_async().await;
        assert!(!state.has_embedded_daemon());
        assert!(
            query_daemon_status(&state.ipc_endpoint).await.is_err(),
            "embedded daemon IPC must be down after awaited shutdown"
        );
    }

    fn asleep_app(dir: &std::path::Path, starts_asleep: u32) -> DesktopApp {
        let (app, _) = test_app(dir);
        app.simulated_service.store(true, SeqCst);
        app.starts_asleep.store(starts_asleep, SeqCst);
        app
    }

    #[tokio::test]
    async fn a_service_that_found_no_desktop_starts_once_there_is_one() {
        use DaemonLifecycleState::WaitingForDesktop;

        let dir = tempfile::tempdir().expect("tempdir");
        let app = asleep_app(dir.path(), 2);
        let mut events = app.subscribe();

        let refused = app.ensure_embedded_daemon(Some(&app)).await.unwrap_err();

        assert!(refused.contains("恢复后会自动启动"), "{refused}");
        assert_eq!(app.current_lifecycle(), WaitingForDesktop);
        let told = next_event(&mut events, "why there is no service", |event| match event {
            DesktopEvent::DaemonLifecycle(now) if now.state == WaitingForDesktop => Some(now),
            _ => None,
        })
        .await;
        assert_eq!(told.detail, Some(refused));
        let back = next_event(&mut events, "the service is there", |event| match event {
            DesktopEvent::DaemonLifecycle(now) if now.state != WaitingForDesktop => Some(now),
            _ => None,
        })
        .await;
        assert!(back.connected && back.state == DaemonLifecycleState::Ready, "{back:?}");
        assert_eq!(app.starts.load(SeqCst), 3);
        app.shutdown_embedded_daemon_async().await;
    }

    #[tokio::test]
    async fn a_start_that_waits_for_the_desktop_is_no_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = asleep_app(dir.path(), u32::MAX);
        let waiting = crate::commands::start_local_daemon(&app).await.expect("it starts later");
        assert!(!waiting.connected && waiting.state == DaemonLifecycleState::WaitingForDesktop);
        assert!(waiting.detail.is_some_and(|why| why.contains("恢复后会自动启动")));
        app.shutdown_embedded_daemon_async().await;
    }

    #[tokio::test]
    async fn stopping_the_service_ends_the_wait_for_the_desktop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = asleep_app(dir.path(), u32::MAX);
        app.ensure_embedded_daemon(Some(&app)).await.unwrap_err();
        eventually("it is tried again", || async { app.starts.load(SeqCst) > 1 }).await;

        crate::commands::stop_local_daemon(&app).await.expect("stopped");

        let tried = app.starts.load(SeqCst);
        tokio::time::sleep(DESKTOP_RETRY_FIRST * 5).await;
        assert_eq!(app.starts.load(SeqCst), tried);
        assert_eq!(app.current_lifecycle(), DaemonLifecycleState::Stopped);
    }

    #[tokio::test]
    async fn a_start_by_hand_takes_the_place_of_the_one_that_waits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = asleep_app(dir.path(), 1);
        app.ensure_embedded_daemon(Some(&app)).await.unwrap_err();

        let (one, other) = tokio::join!(
            app.ensure_embedded_daemon(Some(&app)),
            app.ensure_embedded_daemon(Some(&app))
        );
        one.expect("there is one");
        other.expect("the same one");

        tokio::time::sleep(DESKTOP_RETRY_FIRST * 3).await;
        assert_eq!(app.starts.load(SeqCst), 2);
        app.shutdown_embedded_daemon_async().await;
    }

    #[test]
    fn only_a_missing_desktop_is_waited_for() {
        let away = || DesktopError::Unavailable("asleep".to_owned());
        assert!(StartFailure::new(&away()).desktop_away);
        assert!(StartFailure::new(&ControlError::from(away())).desktop_away);
        assert!(!StartFailure::new(&ControlError::Unavailable).desktop_away);
        assert!(!StartFailure::new(&std::io::Error::other("port in use")).desktop_away);
    }

    #[tokio::test]
    async fn a_service_that_misses_a_probe_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        // Alive, but nothing answers on the endpoint the probe asks.
        let daemon = TestDaemon::start(false).await;
        let cancel = daemon.server.cancellation_token();
        *state.embedded_daemon.lock().await = Some(EmbeddedDaemonHandle {
            server: daemon.server.clone(),
            cancel: cancel.clone(),
            ipc_endpoint: state.ipc_endpoint.clone(),
            join_handle: tokio::spawn(std::future::pending()),
        });
        assert!(!state.ensure_embedded_daemon(None).await.expect("kept"));
        assert!(!cancel.is_cancelled());
        assert_eq!(state.current_lifecycle(), DaemonLifecycleState::Ready);
        state.stop_service_links();
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn telemetry_follows_a_replaced_service() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        app.simulated_service.store(true, std::sync::atomic::Ordering::Relaxed);
        let on = crate::commands::start_assistant_session(&app, Some("chat".to_owned()), None)
            .await
            .expect("start");
        assert_eq!(on.power, AssistantPowerState::On, "{on:?}");
        app.embedded_daemon.lock().await.as_ref().expect("service").cancel.cancel();
        eventually("the first service ended", || async {
            query_daemon_status(&app.ipc_endpoint).await.is_err()
        })
        .await;

        assert!(app.ensure_embedded_daemon(Some(&app)).await.expect("replace"));
        let gate = app.shared_duplex_gate().expect("gate");
        assert!(gate.is_session_authorized(), "the assistant is still on");
        gate.set_playback_active(true);
        eventually("speaking is noticed", || {
            std::future::ready(app.assistant_power.snapshot().phase == crate::assistant_power::AssistantPhase::Speaking)
        })
        .await;
        app.shutdown_embedded_daemon_async().await;
    }

    #[tokio::test]
    async fn embedded_daemon_mounts_device_ipc_advertises_host_identity_and_cleans_runtime_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        state.embedded_daemon_headless = true;
        state.ipc_endpoint = offline_pipe("embedded-device-ipc");

        let started = state
            .ensure_embedded_daemon(None)
            .await
            .expect("embedded daemon must start");
        assert!(started, "first ensure must spawn embedded daemon");

        // Independent external client verifies Status advertises Operator v2, host metadata,
        // and the live divekit-devices sub-endpoint.
        let main_client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(Duration::from_secs(3));
        let status = match main_client.request(IpcRequest::Status).await.expect("status ipc") {
            IpcResponse::Status(s) => s,
            other => panic!("expected Status response, got {other:?}"),
        };
        assert!(
            status.operator_versions.contains(&2),
            "embedded daemon must advertise Operator v2: {:?}",
            status.operator_versions
        );
        assert_eq!(status.host_kind.as_deref(), Some("desktop_gui"));
        assert!(
            status.host_exe.as_deref().is_some_and(|p| !p.is_empty()),
            "host_exe should be populated"
        );
        assert_eq!(
            status.build_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION")),
            "desktop GUI embedded daemon must advertise desktop host version (0.6.0), not kikidive crate version"
        );
        assert_eq!(status.build_version.as_deref(), Some("0.6.0"));
        let device_ep = status
            .device_ipc_endpoint
            .clone()
            .expect("embedded daemon must advertise device_ipc_endpoint");
        assert!(!device_ep.is_empty());
        assert_eq!(
            status.device_protocol_version,
            Some(divekit_devices::DEVICE_IPC_PROTOCOL_VERSION)
        );

        let runtime_file = tmp.path().join("run").join("device-ipc.runtime.json");
        assert!(
            runtime_file.exists(),
            "device-ipc.runtime.json must exist while embedded daemon is running"
        );

        // Connect an independent DeviceIpcClient to the advertised sub-endpoint, handshake, and fetch snapshot.
        let device_client = divekit_devices::DeviceIpcClient::new(PathBuf::from(&device_ep))
            .with_timeout(Duration::from_secs(3));
        let ack = device_client
            .handshake("kiki-desktop-core-embedded-test", Vec::new())
            .await
            .expect("device IPC handshake must succeed");
        assert_eq!(ack.protocol_version, divekit_devices::DEVICE_IPC_PROTOCOL_VERSION);
        let snap = device_client
            .snapshot(divekit_devices::CatalogScope::default())
            .await
            .expect("device IPC snapshot must succeed");
        assert!(
            !snap.records.is_empty(),
            "embedded DeviceRuntime snapshot must include at least local desktop record"
        );

        // Shut down embedded daemon and confirm runtime discovery file & sub-endpoint are cleaned up.
        state.shutdown_embedded_daemon_async().await;
        assert!(
            !runtime_file.exists(),
            "device-ipc.runtime.json must be deleted after shutdown_embedded_daemon_async"
        );
        assert!(
            device_client
                .handshake("kiki-desktop-core-after-shutdown", Vec::new())
                .await
                .is_err(),
            "device IPC endpoint must stop answering after shutdown"
        );
    }
}
