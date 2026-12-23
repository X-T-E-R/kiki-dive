//! The local service's lifecycle and health.

use std::{path::Path, time::Duration};

use cua_contract::{CoreIpcRequest, CoreIpcResponse, SessionState};
use deskdive::{
    config::{AppConfig, DefaultEngine},
    daemon::{
        DaemonIpc,
        ipc::{CoreLocalIpcClient, IpcRequest, IpcResponse, LocalIpcClient},
    },
};
use rust_cua::redact::redact_text;
use serde::{Deserialize, Serialize};

use super::{
    CONTROL_IPC_TIMEOUT, DesktopAppState, emit_assistant_snapshot, stop_assistant_session_impl,
    verify_assistant_state_impl,
};
use crate::{
    assistant_power::{AssistantControlState, AssistantPowerState, ESTOP_NOTICE},
    host::{DesktopApp, DesktopEvent},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonLifecycleState {
    Starting,
    Ready,
    Takeover,
    Terminated,
    Stopped,
    Stopping,
    /// It needs a desktop and there is none, as while the display sleeps or is
    /// locked. The app tries again by itself until there is one.
    WaitingForDesktop,
    /// It did not start, and nothing tries again.
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonLifecycleDto {
    pub state: DaemonLifecycleState,
    pub connected: bool,
    pub embedded_daemon: bool,
    pub session_id: Option<String>,
    pub daemon_control_id: Option<String>,
    pub active_engine: Option<String>,
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hud: Option<HudStatus>,
}

/// Whether the service can draw on the screen. `None` in its place: the service
/// is not connected, or too old to say.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HudStatus {
    pub available: bool,
    /// Why drawing was wanted but could not start. `None` with `available: false`:
    /// the settings turn it off.
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonHealthDto {
    pub connected: bool,
    pub lifecycle_state: DaemonLifecycleState,
    pub session_id: Option<String>,
    pub daemon_control_id: Option<String>,
    pub active_engine: Option<String>,
    pub embedded_daemon: bool,
    pub detail: Option<String>,
    #[serde(default)]
    pub session_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hud: Option<HudStatus>,
}

impl DaemonLifecycleDto {
    /// The service as it is while nobody can ask it.
    #[must_use]
    pub fn unconnected(state: DaemonLifecycleState, embedded_daemon: bool, detail: Option<String>) -> Self {
        Self {
            state,
            connected: false,
            embedded_daemon,
            session_id: None,
            daemon_control_id: None,
            active_engine: None,
            detail,
            hud: None,
        }
    }
}

impl From<DaemonHealthDto> for DaemonLifecycleDto {
    fn from(health: DaemonHealthDto) -> Self {
        Self {
            state: health.lifecycle_state,
            connected: health.connected,
            embedded_daemon: health.embedded_daemon,
            session_id: health.session_id,
            daemon_control_id: health.daemon_control_id,
            active_engine: health.active_engine,
            detail: health.detail,
            hud: health.hud,
        }
    }
}

/// Why the app does not stop a service it did not start.
const EXTERNAL_SERVICE: &str = "这个本地服务由另一个程序启动，请在那个程序里停止或重启它。";

pub(super) const DAEMON_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn lifecycle_from_session_state(state: SessionState) -> DaemonLifecycleState {
    match state {
        SessionState::Terminated => DaemonLifecycleState::Terminated,
        SessionState::Paused => DaemonLifecycleState::Takeover,
        _ => DaemonLifecycleState::Ready,
    }
}

pub(super) async fn query_daemon_status_detail(
    ipc_endpoint: &Path,
) -> Result<(Option<String>, SessionState), String> {
    let client = LocalIpcClient::new(ipc_endpoint.to_path_buf()).with_timeout(DAEMON_PROBE_TIMEOUT);
    match client.status().await {
        Ok(IpcResponse::Status(status)) => {
            let session_id = status.session.session_id.trim().to_owned();
            return Ok((
                (!session_id.is_empty()).then_some(session_id),
                status.session.state,
            ));
        }
        Ok(IpcResponse::Error { code, message }) => {
            return Err(format!(
                "本地守护服务返回错误（{code}）：{}",
                redact_text(&message)
            ));
        }
        Ok(_) | Err(_) => {}
    }
    let core = CoreLocalIpcClient::new(ipc_endpoint.to_path_buf()).with_timeout(DAEMON_PROBE_TIMEOUT);
    match core.request(CoreIpcRequest::Status).await {
        Ok(CoreIpcResponse::Status { session, .. }) => {
            let session_id = session.session_id.trim().to_owned();
            Ok((
                (!session_id.is_empty()).then_some(session_id),
                session.state,
            ))
        }
        Ok(CoreIpcResponse::Error { code, message }) => Err(format!(
            "本地守护服务返回错误（{code:?}）：{}",
            redact_text(&message)
        )),
        Ok(_) => Err("本地守护服务返回了意外的状态响应。".to_owned()),
        Err(err) => Err(redact_text(&err.to_string())),
    }
}

pub(super) async fn query_daemon_status(ipc_endpoint: &Path) -> Result<Option<String>, String> {
    query_daemon_status_detail(ipc_endpoint)
        .await
        .map(|(session_id, _)| session_id)
}

async fn reset_terminated_daemon_session(ipc_endpoint: &Path) -> Result<(), String> {
    let client = LocalIpcClient::new(ipc_endpoint.to_path_buf()).with_timeout(CONTROL_IPC_TIMEOUT);
    match client.request(IpcRequest::ResetSession).await {
        Ok(IpcResponse::Reset(_)) | Ok(IpcResponse::Accepted) => return Ok(()),
        Ok(IpcResponse::Error { code, message }) => {
            tracing::warn!(%code, message = %redact_text(&message), "ResetSession via Form B IPC returned error");
        }
        Ok(_) | Err(_) => {}
    }
    let core = CoreLocalIpcClient::new(ipc_endpoint.to_path_buf()).with_timeout(CONTROL_IPC_TIMEOUT);
    match core.request(CoreIpcRequest::ResetSession).await {
        Ok(CoreIpcResponse::Accepted) => Ok(()),
        Ok(CoreIpcResponse::Error { code, message }) => Err(format!(
            "恢复会话被拒绝（{code:?}）：{}",
            redact_text(&message)
        )),
        Ok(_) => Ok(()),
        Err(err) => Err(format!("恢复守护会话失败：{}", redact_text(&err.to_string()))),
    }
}

pub fn emit_lifecycle_snapshot(app: &DesktopApp, dto: DaemonLifecycleDto) {
    app.emit(DesktopEvent::DaemonLifecycle(dto.clone()));
    let session_epoch = Some(app.state())
        .map(|s| s.assistant_power.current_epoch())
        .unwrap_or(0);
    let health = DaemonHealthDto {
        connected: dto.connected,
        lifecycle_state: dto.state,
        session_id: dto.session_id,
        daemon_control_id: dto.daemon_control_id,
        active_engine: dto.active_engine,
        embedded_daemon: dto.embedded_daemon,
        detail: dto.detail,
        session_epoch,
        hud: dto.hud,
    };
    app.emit(DesktopEvent::DaemonHealth(health));
}

pub async fn emit_daemon_lifecycle(state: &DesktopAppState, app: &DesktopApp) -> DaemonLifecycleDto {
    let dto = DaemonLifecycleDto::from(probe_daemon_health(state).await);
    emit_lifecycle_snapshot(app, dto.clone());
    dto
}

/// The service's state, for the caller and for whoever else is watching.
async fn report_lifecycle(state: &DesktopAppState, app: Option<&DesktopApp>) -> DaemonLifecycleDto {
    match app {
        Some(app) => emit_daemon_lifecycle(state, app).await,
        None => probe_daemon_health(state).await.into(),
    }
}

/// Starts the service, or ends its emergency stop. Without a desktop the answer is
/// [`DaemonLifecycleState::WaitingForDesktop`]: it starts later, by itself.
///
/// # Errors
/// It did not start.
pub async fn start_local_daemon(app: &DesktopApp) -> Result<DaemonLifecycleDto, String> {
    start_local_daemon_impl(app, Some(app)).await
}

pub async fn start_local_daemon_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
) -> Result<DaemonLifecycleDto, String> {
    if let Ok((_, SessionState::Terminated)) = query_daemon_status_detail(&state.ipc_endpoint).await {
        return recover_local_daemon_impl(state, app).await;
    }
    let started = state.ensure_embedded_daemon(app).await;
    if state.current_lifecycle() != DaemonLifecycleState::WaitingForDesktop {
        started?;
    }
    Ok(probe_daemon_health(state).await.into())
}

/// Stops the service and, before it, the assistant that runs on it. A service
/// another program started is left alone, and that is an error.
pub async fn stop_local_daemon(app: &DesktopApp) -> Result<DaemonLifecycleDto, String> {
    stop_local_daemon_impl(app, Some(app)).await
}

pub async fn stop_local_daemon_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
) -> Result<DaemonLifecycleDto, String> {
    if state.embedded_daemon.lock().await.is_none() && query_daemon_status(&state.ipc_endpoint).await.is_ok() {
        return Err(EXTERNAL_SERVICE.to_owned());
    }
    tracing::info!("daemon_stop_begin");
    state.set_lifecycle(DaemonLifecycleState::Stopping, None);
    if let Some(app) = app {
        emit_lifecycle_snapshot(
            app,
            DaemonLifecycleDto::unconnected(
                DaemonLifecycleState::Stopping,
                true,
                Some("正在停止本地守护服务…".to_owned()),
            ),
        );
    }
    end_service(state, app).await?;
    state.set_lifecycle(DaemonLifecycleState::Stopped, None);
    tracing::info!("daemon_stop_done");
    Ok(report_lifecycle(state, app).await)
}

/// Turns the assistant off, then ends the service in this process. What the
/// assistant could not confirm while the service was there, its end settles.
async fn end_service(state: &DesktopAppState, app: Option<&DesktopApp>) -> Result<(), String> {
    if state.assistant_power.snapshot().power != AssistantPowerState::Off {
        stop_assistant_session_impl(state, app).await?;
    }
    state.shutdown_embedded_daemon_async().await;
    let left = state.assistant_power.snapshot();
    if !left.confirmed && left.control != AssistantControlState::EstopLatched {
        verify_assistant_state_impl(state, app).await?;
    }
    Ok(())
}

/// Ends the service and starts a new one. The assistant is off afterwards.
pub async fn restart_local_daemon(app: &DesktopApp) -> Result<DaemonLifecycleDto, String> {
    tracing::info!("daemon_restart_begin");
    stop_local_daemon(app).await?;
    start_local_daemon(app).await
}

/// Ends an emergency stop: the service takes work again and the assistant can
/// be turned on. Earlier work does not continue.
pub async fn recover_local_daemon(app: &DesktopApp) -> Result<DaemonLifecycleDto, String> {
    recover_local_daemon_impl(app, Some(app)).await
}

pub async fn recover_local_daemon_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
) -> Result<DaemonLifecycleDto, String> {
    tracing::info!("daemon_recover_begin");
    if query_daemon_status(&state.ipc_endpoint).await.is_err() {
        state.ensure_embedded_daemon(app).await?;
    }
    let stopped = state.assistant_power.snapshot();
    if stopped.control == AssistantControlState::EstopLatched && !stopped.confirmed {
        let checked = verify_assistant_state_impl(state, app).await?;
        if !checked.confirmed {
            return Err(checked
                .error
                .unwrap_or_else(|| "还不能确认键鼠已经松开，请稍后再试。".to_owned()));
        }
    }
    if let Err(err) = reset_terminated_daemon_session(&state.ipc_endpoint).await {
        tracing::warn!(error = %err, "daemon_reset_refused");
    }
    if !is_taking_work(&state.ipc_endpoint).await {
        tracing::info!("daemon_recover_restart");
        end_service(state, app).await?;
        state.ensure_embedded_daemon(app).await?;
        if !is_taking_work(&state.ipc_endpoint).await {
            return Err("本地服务没有恢复，请重启它后再试。".to_owned());
        }
    }
    state.set_lifecycle(DaemonLifecycleState::Ready, None);
    let snap = state.assistant_power.release_estop();
    if let Some(app) = app {
        emit_assistant_snapshot(app, state, &snap);
    } else if let Ok(mut guard) = state.session_state.lock() {
        *guard = snap.to_overlay_state();
    }
    tracing::info!("daemon_recover_done");
    Ok(report_lifecycle(state, app).await)
}

async fn is_taking_work(ipc_endpoint: &Path) -> bool {
    !matches!(
        query_daemon_status_detail(ipc_endpoint).await,
        Ok((_, SessionState::Terminated)) | Err(_)
    )
}

/// Stops everything the app runs, then ends the UI.
pub async fn quit_application(app: &DesktopApp) {
    let start = std::time::Instant::now();
    tracing::info!("app_quit_requested");
    app.set_lifecycle(DaemonLifecycleState::Stopping, None);
    emit_lifecycle_snapshot(
        app,
        DaemonLifecycleDto::unconnected(
            DaemonLifecycleState::Stopping,
            app.has_embedded_daemon(),
            Some("正在关闭 Kiki Dive…".to_owned()),
        ),
    );
    #[cfg(feature = "voice-hub")]
    app.voice_models.pause_all_active_downloads();
    app.shutdown_embedded_daemon_async().await;
    tracing::info!(elapsed_ms = start.elapsed().as_millis(), "app_quit_cleanup_done");
    if let Ok(windows) = app.windows() {
        windows.quit();
    }
}

pub(super) fn engine_label(config: &AppConfig) -> &'static str {
    match config.control.default_engine {
        Some(DefaultEngine::Chat) => "chat",
        Some(DefaultEngine::Skydive) | None => "skydive",
    }
}

/// Asks the service how it is; does not start it.
pub async fn probe_daemon_health(state: &DesktopAppState) -> DaemonHealthDto {
    let config = state.load_config();
    let embedded_daemon = state.has_embedded_daemon();
    let (status, hud) = tokio::join!(
        query_daemon_status_detail(&state.ipc_endpoint),
        query_hud_status(&state.ipc_endpoint)
    );
    match status {
        Ok((control_id, session_state)) => {
            // Capture active_session & session_epoch AFTER awaiting daemon IPC so late probes
            // never report a stale pre-reset session ID (`C05`).
            let active_session = state.active_session();
            let session_epoch = state.assistant_power.current_epoch();
            let active_engine = active_session
                .as_ref()
                .map(|s| s.engine.clone())
                .or_else(|| Some(engine_label(&config).to_owned()));
            let lifecycle_state = lifecycle_from_session_state(session_state);
            state.set_lifecycle(lifecycle_state, None);
            let detail = match lifecycle_state {
                DaemonLifecycleState::Terminated => ESTOP_NOTICE.to_owned(),
                DaemonLifecycleState::Takeover => "当前处于人工接管状态。".to_owned(),
                _ if embedded_daemon => "已连接到内嵌本地守护服务。".to_owned(),
                _ => "已连接到本地守护服务。".to_owned(),
            };
            DaemonHealthDto {
                connected: true,
                lifecycle_state,
                session_id: active_session.map(|s| s.session_id),
                daemon_control_id: control_id,
                active_engine,
                embedded_daemon,
                detail: Some(detail),
                session_epoch,
                hud,
            }
        }
        Err(_) => {
            let active_session = state.active_session();
            let session_epoch = state.assistant_power.current_epoch();
            let active_engine = active_session
                .as_ref()
                .map(|s| s.engine.clone())
                .or_else(|| Some(engine_label(&config).to_owned()));
            let current = state.current_lifecycle();
            let lifecycle_state = match current {
                DaemonLifecycleState::Starting
                | DaemonLifecycleState::Stopping
                | DaemonLifecycleState::WaitingForDesktop
                | DaemonLifecycleState::Error => current,
                _ => DaemonLifecycleState::Stopped,
            };
            let detail = match lifecycle_state {
                DaemonLifecycleState::Starting => "正在启动本地守护服务…".to_owned(),
                DaemonLifecycleState::Stopping => "正在停止本地守护服务…".to_owned(),
                DaemonLifecycleState::WaitingForDesktop | DaemonLifecycleState::Error => state
                    .daemon_last_error
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .unwrap_or_else(|| "启动本地守护服务失败。".to_owned()),
                _ => "未连接到本地守护服务。".to_owned(),
            };
            DaemonHealthDto {
                connected: false,
                lifecycle_state,
                session_id: None,
                daemon_control_id: None,
                active_engine,
                embedded_daemon,
                detail: Some(detail),
                session_epoch,
                hud: None,
            }
        }
    }
}

async fn query_hud_status(ipc_endpoint: &Path) -> Option<HudStatus> {
    let client = LocalIpcClient::new(ipc_endpoint.to_path_buf()).with_timeout(DAEMON_PROBE_TIMEOUT);
    match client.request(IpcRequest::GetHudStatus).await {
        Ok(IpcResponse::HudStatus { available, reason }) => Some(HudStatus {
            available,
            reason: reason.map(|reason| redact_text(&reason)),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use cua_contract::{DeliveryMode, TtsBackendKind};
    use deskdive::config::{CredentialsStore, EnvFileStore, SecretValue};

    use super::*;
    use crate::commands::{build_config_snapshot, dispatch_e1_stop, start_assistant_session, trigger_estop};
    #[cfg(target_os = "windows")]
    use crate::test_support::save_app_config_core;
    use crate::test_support::{TestDaemon, offline_pipe, test_app};

    #[tokio::test]
    async fn a_service_that_cannot_draw_says_why() {
        let daemon = TestDaemon::start(false).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        state.ipc_endpoint = daemon.endpoint.clone();
        let hud = probe_daemon_health(&state).await.hud.expect("the service answers");
        assert_eq!((hud.available, hud.reason), (false, None));

        let _ = daemon
            .server
            .clone()
            .with_hud_outcome(Err("没有可用的显示器".to_owned()));
        let lifecycle = DaemonLifecycleDto::from(probe_daemon_health(&state).await);
        let hud = lifecycle.hud.expect("the service answers");
        assert_eq!((hud.available, hud.reason.as_deref()), (false, Some("没有可用的显示器")));

        state.ipc_endpoint = offline_pipe("no-hud-to-ask");
        assert_eq!(probe_daemon_health(&state).await.hud, None);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn startup_snapshot_winrt_and_daemon_lifecycle_roundtrip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        state.ipc_endpoint = offline_pipe("startup-lifecycle-roundtrip");

        // Seed multi-key env file and config using WinRT TTS + SkyDive reasoning effort.
        let store = EnvFileStore::for_config_dir(&state.config_dir);
        store
            .store("CPR_SKYDIVE_CLIENT_KEY", &SecretValue::new("cpr-secret-test-9999"))
            .expect("seed cpr key");
        store
            .store("OPENAI_API_KEY", &SecretValue::new("sk-test-openai-8888"))
            .expect("seed openai key");
        store
            .store("DEEPSEEK_API_KEY", &SecretValue::new("sk-test-ds-7777"))
            .expect("seed deepseek key");

        let mut cfg = AppConfig::default();
        cfg.skydive.reasoning_effort = "high".to_owned();
        cfg.delivery.mode = Some(DeliveryMode::AsyncTextFirst);
        cfg.delivery.tts = Some(cua_contract::TtsPatch {
            backend: Some(TtsBackendKind::Winrt),
            ..Default::default()
        });

        #[cfg(target_os = "windows")]
        {
            assert!(
                deskdive::models::tts::WinRtTts::is_supported_in_build(),
                "Windows desktop build must enable winrt-tts feature"
            );
            let saved = save_app_config_core(&state, &cfg).expect("save config with winrt tts");
            assert!(saved.winrt_tts_supported);
            assert_eq!(
                saved
                    .config
                    .delivery
                    .tts
                    .as_ref()
                    .and_then(|tts| tts.backend),
                Some(TtsBackendKind::Winrt)
            );
            assert_eq!(saved.config.skydive.reasoning_effort, "high");
        }

        // Snapshot build with populated env file must be fast (0 powershell spawns).
        let snap_start = std::time::Instant::now();
        let snap = build_config_snapshot(&state).expect("build_config_snapshot");
        let snap_elapsed = snap_start.elapsed();
        assert!(snap.skydive_status.configured);
        assert_eq!(
            snap.winrt_tts_supported,
            deskdive::models::tts::WinRtTts::is_supported_in_build()
        );
        #[cfg(target_os = "windows")]
        assert!(
            snap_elapsed < Duration::from_millis(50),
            "build_config_snapshot took {snap_elapsed:?} (expected < 50ms without powershell)"
        );

        // Full embedded daemon lifecycle: start -> ready -> estop (terminated) -> recover -> stop -> start
        let started = start_local_daemon_impl(&state, None)
            .await
            .expect("start_local_daemon");
        assert_eq!(started.state, DaemonLifecycleState::Ready);
        assert!(started.connected);

        let estop = dispatch_e1_stop(state.ipc_endpoint.clone(), None, None).await;
        assert!(estop.delivered, "E1 stop must deliver to embedded daemon");
        let after_estop = probe_daemon_health(&state).await;
        assert_eq!(after_estop.lifecycle_state, DaemonLifecycleState::Terminated);

        let recovered = recover_local_daemon_impl(&state, None)
            .await
            .expect("recover_local_daemon");
        assert_eq!(recovered.state, DaemonLifecycleState::Ready);
        assert!(recovered.connected);

        let stopped = stop_local_daemon_impl(&state, None)
            .await
            .expect("stop_local_daemon");
        assert_eq!(stopped.state, DaemonLifecycleState::Stopped);
        assert!(!stopped.connected);

        let restarted = start_local_daemon_impl(&state, None)
            .await
            .expect("restart via start_local_daemon");
        assert_eq!(restarted.state, DaemonLifecycleState::Ready);
        assert!(restarted.connected);

        state.shutdown_embedded_daemon_async().await;
    }

    #[tokio::test]
    async fn stopping_the_service_turns_the_assistant_off_and_a_new_one_starts_without_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        app.simulated_service.store(true, Ordering::Relaxed);
        let on = start_assistant_session(&app, Some("chat".to_owned()), None)
            .await
            .expect("start");
        assert_eq!(on.power, AssistantPowerState::On, "{on:?}");

        let stopped = stop_local_daemon(&app).await.expect("stop");
        assert_eq!(stopped.state, DaemonLifecycleState::Stopped);
        let off = app.assistant_power.snapshot();
        assert_eq!(off.power, AssistantPowerState::Off);
        assert!(off.confirmed && off.error.is_none(), "{off:?}");

        start_local_daemon(&app).await.expect("start again");
        let client = LocalIpcClient::new(app.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
        assert!(matches!(
            client.request(IpcRequest::GetAssistantPower).await,
            Ok(IpcResponse::AssistantPowerState { active: false, .. })
        ));
        assert_eq!(app.assistant_power.snapshot().power, AssistantPowerState::Off);
        app.shutdown_embedded_daemon_async().await;
    }

    #[tokio::test]
    async fn a_service_started_elsewhere_is_not_reported_stopped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let daemon = TestDaemon::start_at(app.ipc_endpoint.clone(), false).await;
        assert_eq!(stop_local_daemon(&app).await.unwrap_err(), EXTERNAL_SERVICE);
        assert_eq!(restart_local_daemon(&app).await.unwrap_err(), EXTERNAL_SERVICE);
        assert!(query_daemon_status(&app.ipc_endpoint).await.is_ok());
        assert_eq!(probe_daemon_health(&app).await.lifecycle_state, DaemonLifecycleState::Ready);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn recovering_ends_the_emergency_stop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        app.simulated_service.store(true, Ordering::Relaxed);
        app.ensure_embedded_daemon(Some(&app)).await.expect("service");
        trigger_estop(&app).await.expect("estop");
        let stopped = app.assistant_power.snapshot();
        assert_eq!(stopped.estop_notice().as_deref(), Some(ESTOP_NOTICE));
        assert_eq!(probe_daemon_health(&app).await.detail.as_deref(), Some(ESTOP_NOTICE));

        let recovered = recover_local_daemon(&app).await.expect("recover");
        assert_eq!(recovered.state, DaemonLifecycleState::Ready);
        let after = app.assistant_power.snapshot();
        assert_eq!(after.control, AssistantControlState::Normal);
        assert_eq!(after.power, AssistantPowerState::Off);
        assert_eq!(after.estop_notice(), None);
        app.shutdown_embedded_daemon_async().await;
    }
}
