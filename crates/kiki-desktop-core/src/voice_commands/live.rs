//! Talks to whichever process owns the voice runtime.

use std::{sync::Arc, time::Duration};

use kiki_dive_contract::voice_hub::{
    DaemonVoiceApplyPayload, MicRoute, SelectVoiceResult, VoiceBinding, VoiceError, VoiceScope,
    VoiceSlot,
};
use kiki_dive_runtime::{
    config::AppConfig,
    daemon::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient},
};
#[cfg(feature = "voice-hub")]
use kiki_dive_runtime::models::voice::VoiceRuntime;

use super::{
    VOICE_IPC_CONTROL_TIMEOUT, VOICE_IPC_PROBE_TIMEOUT, fetch_voice_state,
};
use crate::{
    commands::{DesktopAppState, DesktopConfigSnapshot, change_config_core},
    host::{DesktopApp, DesktopEvent},
};

#[cfg(feature = "voice-hub")]
pub(super) enum VoiceOwnerTarget {
    InProcess(std::sync::Arc<VoiceRuntime>),
    ExternalIpc(LocalIpcClient),
}

/// Resolve the single authoritative `VoiceRuntime` owner for this desktop config dir:
/// 1. Embedded resident daemon's `VoiceRuntime` (when running in-process);
/// 2. Running external CLI daemon over IPC (probed without auto-spawning);
/// 3. If `allow_spawn_embedded && state.auto_spawn_embedded_daemon`: lazily boots the
///    embedded daemon in `Off` mode (ZERO assistant start / ZERO model load);
/// 4. Headless fallback (`auto_spawn_embedded_daemon == false`): single persistent lazy
///    `VoiceRuntime` per `DesktopAppState` (never per-request).
#[cfg(feature = "voice-hub")]
pub(super) async fn resolve_voice_owner(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    allow_spawn_embedded: bool,
) -> Result<VoiceOwnerTarget, VoiceError> {
    if let Some(rt) = state.embedded_voice_runtime() {
        return Ok(VoiceOwnerTarget::InProcess(rt));
    }
    let probe = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(VOICE_IPC_PROBE_TIMEOUT);
    match probe.request(IpcRequest::VoiceInspect).await {
        Ok(IpcResponse::VoiceState(_)) => {
            return Ok(VoiceOwnerTarget::ExternalIpc(
                LocalIpcClient::new(state.ipc_endpoint.clone())
                    .with_timeout(VOICE_IPC_CONTROL_TIMEOUT),
            ));
        }
        Ok(IpcResponse::VoiceError(err)) => return Err(err),
        Ok(IpcResponse::Error { code, message }) => {
            return Err(VoiceError::new(
                if code == "unknown_request" {
                    "unsupported_host"
                } else {
                    "ipc_error"
                },
                "ipc",
                format!("外部守护进程不支持本地语音协议（{code}）：{message}"),
                false,
            ));
        }
        _ => {}
    }
    if allow_spawn_embedded
        && state.auto_spawn_embedded_daemon
        && state.ensure_embedded_daemon(app).await.is_ok()
    {
        if let Some(rt) = state.embedded_voice_runtime() {
            return Ok(VoiceOwnerTarget::InProcess(rt));
        }
        return Ok(VoiceOwnerTarget::ExternalIpc(
            LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(VOICE_IPC_CONTROL_TIMEOUT),
        ));
    }
    Ok(VoiceOwnerTarget::InProcess(state.fallback_voice_runtime()))
}

/// Saves a change of the voice settings and tells the UI. The running service
/// is not asked to reload everything, because that reopens the microphone and
/// loses what is being said; callers apply what they changed.
pub(super) fn save_voice_settings(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    edit: impl FnOnce(&mut AppConfig) -> Result<(), String>,
) -> Result<DesktopConfigSnapshot, String> {
    let snapshot = change_config_core(state, edit)?;
    if let Some(app) = app {
        app.emit(DesktopEvent::ConfigChanged(Arc::new(snapshot.clone())));
    }
    Ok(snapshot)
}

/// Has the running service read the saved playback settings. Returns why not.
pub(super) async fn reload_playback(state: &DesktopAppState, force_local_only: bool) -> Option<String> {
    let client =
        LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(VOICE_IPC_CONTROL_TIMEOUT);
    let request = IpcRequest::DeliveryApplyConfig {
        channel: None,
        patch: None,
        force_local_only,
    };
    match client.request(request).await {
        Ok(IpcResponse::Error { code, message }) => Some(format!("消息播报：{message}（{code}）")),
        Ok(IpcResponse::DeliveryConfig(effective))
            if effective.mode_downgrade_reason.as_deref() == Some("output_device_unavailable") =>
        {
            Some("消息播报：所选输出设备不可用，暂时只显示文字。".to_owned())
        }
        Ok(_) => None,
        // It reads the settings when it starts.
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            None
        }
        Err(err) => Some(format!("消息播报：无法通知运行中的服务（{err}）")),
    }
}

/// Has the runtime that stands in while no daemon runs follow a saved choice.
#[cfg(feature = "voice-hub")]
pub(super) fn tell_fallback(state: &DesktopAppState, payload: DaemonVoiceApplyPayload) {
    if let Some(rt) = state.existing_fallback_voice_runtime() {
        let _ = rt.apply_selection(payload);
    }
}

pub(super) fn config_dir_id(state: &DesktopAppState) -> String {
    state.config_dir.to_string_lossy().into_owned()
}

#[cfg(feature = "voice-hub")]
pub(super) async fn sync_active_skydive_gate_from_voice_state(state: &DesktopAppState, app: Option<&DesktopApp>) {
    let speech_text = if let Some(rt) = state.embedded_voice_runtime() {
        rt.is_powered_on() && rt.is_speech_text_routed(VoiceScope::Skydive)
    } else if state.assistant_power.snapshot().power != crate::assistant_power::AssistantPowerState::On {
        false
    } else {
        let live = fetch_voice_state(state).await;
        let scoped = live
            .bindings
            .iter()
            .find(|b| b.scope == VoiceScope::Skydive && b.slot == VoiceSlot::Asr)
            .filter(|b| {
                !matches!(b.active, VoiceBinding::Disabled)
                    || !matches!(b.desired, VoiceBinding::Disabled)
            })
            .or_else(|| {
                live.bindings
                    .iter()
                    .find(|b| b.scope == VoiceScope::All && b.slot == VoiceSlot::Asr)
            });
        scoped.is_some_and(|b| {
            b.mic_route == Some(MicRoute::SpeechText)
                && (matches!(
                    b.active,
                    VoiceBinding::Package { .. } | VoiceBinding::Profile { .. }
                ) || matches!(
                    b.desired,
                    VoiceBinding::Package { .. } | VoiceBinding::Profile { .. }
                ))
        })
    };
    state.sync_active_skydive_mic_route(speech_text);
    crate::commands::refresh_skydive_listener(state, app).await;
}

pub(super) async fn apply_voice_to_live_daemon_only(
    state: &DesktopAppState,
    payload: DaemonVoiceApplyPayload,
    timeout: Duration,
) -> Result<Option<SelectVoiceResult>, VoiceError> {
    // Always go through the single authoritative daemon control-plane IPC (`server.rs:VoiceApply`)
    // for BOTH embedded and external daemons so duplex gate, forward-only mode, and Owner::listen
    // stay synchronized on live hot-switches (`B0-1` / `B0-3`).
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(timeout);
    match client.request(IpcRequest::VoiceApply(payload)).await {
        Ok(IpcResponse::VoiceSelectResult(res)) => Ok(Some(res)),
        Ok(IpcResponse::VoiceError(err)) => Err(err),
        Ok(IpcResponse::Error { code, message }) => Err(VoiceError::new(
            if code == "unknown_request" {
                "unsupported_host"
            } else {
                "ipc_error"
            },
            "ipc",
            format!("守护进程拒绝应用语音配置（{code}）：{message}"),
            false,
        )),
        Ok(_) => Err(VoiceError::new(
            "ipc_error",
            "ipc",
            "守护进程返回了非预期的语音应用响应。",
            true,
        )),
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || err.kind() == std::io::ErrorKind::ConnectionRefused =>
        {
            Ok(None)
        }
        Err(err) => Err(VoiceError::new(
            "ipc_error",
            "ipc",
            format!("通知守护进程应用语音配置失败：{err}"),
            true,
        )),
    }
}
