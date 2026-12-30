//! Emergency stop and human takeover.

use std::path::PathBuf;

use divekit_contract::{CoreIpcRequest, CoreIpcResponse, OverlaySessionState};
use kiki_dive_runtime::daemon::{
    DaemonIpc,
    ipc::{CoreLocalIpcClient, IpcRequest, IpcResponse, LocalIpcClient},
};

use super::{
    CONTROL_IPC_TIMEOUT, ControlActionReceipt, DaemonLifecycleState, DesktopAppState, emit_assistant_snapshot,
    emit_daemon_lifecycle, power_off_request, recover_local_daemon, stop_voice_preview,
};
use crate::{assistant_power::AssistantControlState, host::DesktopApp};

/// Dispatch an authoritative E1 Stop via local IPC first, falling back to an
/// explicitly configured loopback console `POST /api/stop`. Never reports
/// `delivered: true` when no local service confirmed input cleanup.
pub async fn dispatch_e1_stop(
    ipc_endpoint: PathBuf,
    console_url: Option<String>,
    console_token: Option<String>,
) -> ControlActionReceipt {
    let client = CoreLocalIpcClient::new(ipc_endpoint).with_timeout(CONTROL_IPC_TIMEOUT);
    match client.request(CoreIpcRequest::Stop).await {
        Ok(CoreIpcResponse::Stopped(report)) => {
            if report.cleanup_confirmed && report.cleanup_error.is_none() {
                return ControlActionReceipt {
                    state: OverlaySessionState::Stopped,
                    delivered: true,
                    transport: "e1-ipc".to_owned(),
                    detail: "已通过本地守护通道确认急停并原位松开键鼠".to_owned(),
                };
            }
            let reason = report
                .cleanup_error
                .unwrap_or_else(|| "未收到键鼠清理确认".to_owned());
            return ControlActionReceipt {
                state: OverlaySessionState::Stopped,
                delivered: false,
                transport: "e1-ipc".to_owned(),
                detail: format!("急停已送达但清理未完全确认：{reason}"),
            };
        }
        Ok(CoreIpcResponse::Error { code, message }) => {
            return ControlActionReceipt {
                state: OverlaySessionState::Stopped,
                delivered: false,
                transport: "e1-ipc".to_owned(),
                detail: format!("本地守护服务拒绝急停请求 ({code}): {message}"),
            };
        }
        Ok(_) => {
            return ControlActionReceipt {
                state: OverlaySessionState::Stopped,
                delivered: false,
                transport: "e1-ipc".to_owned(),
                detail: "本地守护服务返回了意外的急停响应".to_owned(),
            };
        }
        Err(ipc_err) => {
            if let (Some(base), Some(token)) = (console_url, console_token) {
                if let Ok(parsed) = url::Url::parse(&base) {
                    let is_loopback = parsed
                        .host_str()
                        .is_some_and(|h| h == "127.0.0.1" || h == "localhost" || h == "::1");
                    if is_loopback && !token.trim().is_empty() {
                        let stop_url = format!("{}/api/stop", base.trim_end_matches('/'));
                        let http = reqwest::Client::builder()
                            .timeout(CONTROL_IPC_TIMEOUT)
                            .build();
                        if let Ok(http) = http {
                            match http.post(&stop_url).bearer_auth(&token).send().await {
                                Ok(resp) if resp.status().is_success() => {
                                    return ControlActionReceipt {
                                        state: OverlaySessionState::Stopped,
                                        delivered: true,
                                        transport: "loopback-console".to_owned(),
                                        detail: "已通过本机控制台确认急停并松开键鼠".to_owned(),
                                    };
                                }
                                Ok(resp) => {
                                    return ControlActionReceipt {
                                        state: OverlaySessionState::Stopped,
                                        delivered: false,
                                        transport: "loopback-console".to_owned(),
                                        detail: format!(
                                            "本机控制台急停接口返回状态码 {}",
                                            resp.status().as_u16()
                                        ),
                                    };
                                }
                                Err(http_err) => {
                                    return ControlActionReceipt {
                                        state: OverlaySessionState::Stopped,
                                        delivered: false,
                                        transport: "offline".to_owned(),
                                        detail: format!(
                                            "未连接到本地守护服务或控制台（IPC: {ipc_err}; HTTP: {http_err}）"
                                        ),
                                    };
                                }
                            }
                        }
                    }
                }
            }
            ControlActionReceipt {
                state: OverlaySessionState::Stopped,
                delivered: false,
                transport: "offline".to_owned(),
                detail: format!("未连接到本地守护服务，已更新本地急停状态（{ipc_err}）"),
            }
        }
    }
}

/// Dispatch Pause/Resume to the local daemon over IPC, returning `Idle` rather than
/// `Working` when resuming with no active task.
pub async fn dispatch_takeover_toggle_with_task(
    entering_takeover: bool,
    has_active_task: bool,
    ipc_endpoint: PathBuf,
) -> ControlActionReceipt {
    let target_state = if entering_takeover {
        OverlaySessionState::Takeover
    } else if has_active_task {
        OverlaySessionState::Working
    } else {
        OverlaySessionState::Idle
    };
    let req = if entering_takeover {
        IpcRequest::Pause
    } else {
        IpcRequest::Resume
    };
    let client = LocalIpcClient::new(ipc_endpoint).with_timeout(CONTROL_IPC_TIMEOUT);
    match client.request(req).await {
        Ok(IpcResponse::Accepted) => ControlActionReceipt {
            state: target_state,
            delivered: true,
            transport: "daemon-ipc".to_owned(),
            detail: if entering_takeover {
                "本地守护服务已暂停，当前由你接管输入".to_owned()
            } else {
                "本地守护服务已恢复执行".to_owned()
            },
        },
        Ok(IpcResponse::Error { code, message }) => ControlActionReceipt {
            state: target_state,
            delivered: false,
            transport: "daemon-ipc".to_owned(),
            detail: format!("本地守护服务拒绝切换 ({code}): {message}"),
        },
        Ok(_) => ControlActionReceipt {
            state: target_state,
            delivered: false,
            transport: "daemon-ipc".to_owned(),
            detail: "本地守护服务返回了意外的切换响应".to_owned(),
        },
        Err(err) => ControlActionReceipt {
            state: target_state,
            delivered: false,
            transport: "offline".to_owned(),
            detail: format!("未连接到本地守护服务，仅更新界面状态（{err}）"),
        },
    }
}

/// The emergency stop: releases every input and stops the assistant at once.
pub async fn trigger_estop(app: &DesktopApp) -> Result<ControlActionReceipt, String> {
    let state = app;
    // Immediately latch `EstopLatched` (unconfirmed until E1 confirms) BEFORE awaiting IPC so no
    // concurrent `new_assistant_session` or queued `start_assistant_session` can slip past (`C04`).
    let latched_pending = state.assistant_power.apply_estop(
        false,
        Some("正在执行物理急停并释放键鼠控制…".to_owned()),
    );
    emit_assistant_snapshot(app, app, &latched_pending);
    if let Some(active) = state.active_session() {
        active.cancel.cancel();
    }
    state.cancel_active_voice_operations();
    stop_voice_preview(state);

    let endpoint = state.ipc_endpoint.clone();
    let console_url = std::env::var("RUSTCUA_CONSOLE_URL").ok();
    let console_token = std::env::var("RUSTCUA_CONSOLE_TOKEN").ok();
    let receipt = dispatch_e1_stop(endpoint.clone(), console_url, console_token).await;
    tracing::info!(
        delivered = receipt.delivered,
        transport = %receipt.transport,
        "estop_triggered"
    );
    let client = LocalIpcClient::new(endpoint).with_timeout(CONTROL_IPC_TIMEOUT);
    let (power_revoked, revoke_error) = match client
        .request(power_off_request())
        .await
    {
        Ok(IpcResponse::AssistantPowerState { active: false, .. } | IpcResponse::Accepted) => {
            (true, None)
        }
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || err.kind() == std::io::ErrorKind::ConnectionRefused =>
        {
            // Offline daemon cannot confirm E1 release unless receipt.delivered is already true
            // (e.g. console HTTP confirmed). Keep honest revocation result.
            (receipt.delivered, Some(format!("本地守护服务离线：{err}")))
        }
        Ok(IpcResponse::Error { code, message }) => (
            false,
            Some(format!("守护服务未确认撤权（{code}）：{message}")),
        ),
        Ok(_) => (false, Some("守护服务撤权返回异常响应。".to_owned())),
        Err(err) => (false, Some(format!("守护服务撤权失败：{err}"))),
    };

    let cleanup_confirmed = receipt.delivered && power_revoked;
    let error_msg = if cleanup_confirmed {
        None
    } else if !receipt.delivered {
        Some(receipt.detail.clone())
    } else {
        revoke_error
    };
    let snap = state
        .assistant_power
        .finish_estop_verification(cleanup_confirmed, error_msg);
    emit_assistant_snapshot(app, app, &snap);
    if let Ok(mut guard) = state.session_state.lock() {
        *guard = receipt.state;
    }
    if receipt.delivered {
        state.set_lifecycle(DaemonLifecycleState::Terminated, None);
        emit_daemon_lifecycle(&state, app).await;
    }
    Ok(receipt)
}

/// Reads the authoritative local domain lock and L3 emergency-stop latch directly from
/// the resident [`divekit_devices::DeviceRuntime`] when mounted in-process (H4).
#[must_use]
pub fn resident_local_authority_state() -> (bool, bool) {
    let Some(rt) = kiki_dive_cli::resident_daemon::shared_device_runtime() else {
        return (false, false);
    };
    let estop = divekit_contract::DomainArbiter::is_emergency_latched(rt.arbiter().as_ref());
    let local_locked = rt
        .arbiter()
        .control_state(&divekit_contract::PhysicalDomainKey::Local)
        .holder
        == divekit_contract::ControlHolder::Human;
    (local_locked, estop)
}

/// Hands the keyboard and mouse to the user, or back.
/// `ManualLock` (`Takeover`) and `EstopLatched` (from either app state or the authoritative
/// resident `DeviceRuntime`) remain clickable even when the assistant is powered off so the
/// user can always release local locks or clear emergency stop (H4).
pub fn can_toggle_takeover(state: &DesktopAppState) -> bool {
    let (rt_locked, rt_estop) = resident_local_authority_state();
    if rt_locked || rt_estop {
        return true;
    }
    match state.assistant_power.snapshot().control {
        AssistantControlState::EstopLatched => true,
        AssistantControlState::Takeover => true,
        AssistantControlState::Normal => state.assistant_power.is_powered_on(),
    }
}

pub async fn toggle_takeover(app: &DesktopApp) -> Result<ControlActionReceipt, String> {
    let state = app;
    let current_snap = state.assistant_power.snapshot();
    let (rt_locked, rt_estop) = resident_local_authority_state();

    let authority = state.device_authority.lock().unwrap().clone();
    if current_snap.control == AssistantControlState::EstopLatched || rt_estop {
        if let Some((id, client)) = &authority {
            let before = client
                .snapshot(Default::default())
                .await
                .map_err(|err| err.to_string())?;
            if before.runtime_instance != *id {
                return Err("设备服务已更换，请重试".into());
            }
            if before.emergency_latched {
                client
                    .clear_emergency_stop(divekit_devices::ActorOrigin::System)
                    .await
                    .map_err(|err| format!("解除设备急停失败：{err}"))?;
                let after = client
                    .snapshot(Default::default())
                    .await
                    .map_err(|err| err.to_string())?;
                if after.runtime_instance != *id || after.emergency_latched {
                    return Err("设备急停尚未确认解除".into());
                }
            }
        }
        let resume_client =
            LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
        let mut resume_err: Option<String> = None;
        match resume_client.request(IpcRequest::Resume).await {
            Ok(IpcResponse::Accepted) => {}
            Ok(IpcResponse::Error { code, message }) => {
                resume_err = Some(format!("{code}: {message}"));
            }
            Ok(other) => {
                resume_err = Some(format!("unexpected resume reply: {other:?}"));
            }
            Err(err) => {
                resume_err = Some(err.to_string());
            }
        }
        if let Some(rt) = kiki_dive_cli::resident_daemon::shared_device_runtime()
            && divekit_contract::DomainArbiter::is_emergency_latched(rt.arbiter().as_ref())
        {
            if let Err(err) =
                rt.clear_emergency_stop(divekit_devices::ActorOrigin::System)
            {
                let msg = format!("解除设备急停失败：{err}");
                let snap = state.assistant_power.snapshot();
                emit_assistant_snapshot(app, app, &snap);
                return Ok(ControlActionReceipt {
                    state: OverlaySessionState::Stopped,
                    delivered: false,
                    transport: "device-runtime".to_owned(),
                    detail: msg,
                });
            }
        }
        // Independent readback: confirm the authoritative DeviceRuntime latch is actually cleared.
        if let Some(rt) = kiki_dive_cli::resident_daemon::shared_device_runtime()
            && divekit_contract::DomainArbiter::is_emergency_latched(rt.arbiter().as_ref())
        {
            let snap = state.assistant_power.snapshot();
            emit_assistant_snapshot(app, app, &snap);
            return Ok(ControlActionReceipt {
                state: OverlaySessionState::Stopped,
                delivered: false,
                transport: "estop-latched".to_owned(),
                detail: "解除急停后回读仍处于急停锁定状态".to_owned(),
            });
        }
        if let Some(err) = resume_err {
            // If E1 itself was terminated, recover_local_daemon restarts/reconciles it; otherwise
            // surface the real Resume failure instead of discarding it.
            match recover_local_daemon(app).await {
                Ok(_) => {
                    return Ok(ControlActionReceipt {
                        state: OverlaySessionState::Idle,
                        delivered: true,
                        transport: "daemon-ipc".to_owned(),
                        detail: "已解除急停并恢复本地控制权".to_owned(),
                    });
                }
                Err(recover_err) => {
                    let snap = state.assistant_power.snapshot();
                    emit_assistant_snapshot(app, app, &snap);
                    return Ok(ControlActionReceipt {
                        state: OverlaySessionState::Stopped,
                        delivered: false,
                        transport: "estop-latched".to_owned(),
                        detail: format!("解除急停失败：{err}；恢复服务失败：{recover_err}"),
                    });
                }
            }
        }
        return match recover_local_daemon(app).await {
            Ok(_) => Ok(ControlActionReceipt {
                state: OverlaySessionState::Idle,
                delivered: true,
                transport: "daemon-ipc".to_owned(),
                detail: "已解除急停并恢复本地控制权".to_owned(),
            }),
            Err(err) => {
                let snap = state.assistant_power.snapshot();
                emit_assistant_snapshot(app, app, &snap);
                Ok(ControlActionReceipt {
                    state: OverlaySessionState::Stopped,
                    delivered: false,
                    transport: "estop-latched".to_owned(),
                    detail: format!("解除急停失败：{err}"),
                })
            }
        };
    }
    if !can_toggle_takeover(app) {
        return Ok(ControlActionReceipt {
            state: OverlaySessionState::Idle,
            delivered: false,
            transport: "assistant-off".to_owned(),
            detail: "助手没有开启，不需要接管。".to_owned(),
        });
    }
    let currently_taken = current_snap.control == AssistantControlState::Takeover
        || rt_locked
        || state
            .session_state
            .lock()
            .map(|g| *g == OverlaySessionState::Takeover)
            .unwrap_or(false);
    let entering_takeover = !currently_taken;

    if !entering_takeover && let Some((id, client)) = authority {
        let before = client
            .snapshot(Default::default())
            .await
            .map_err(|err| err.to_string())?;
        if before.runtime_instance != id {
            return Err("设备服务已更换，请重试".into());
        }
        if kiki_dive_cli::resident_daemon::local_manual_lock(&before) {
            let receipt = client
                .release_takeover(
                    "local:primary",
                    divekit_devices::ActorOrigin::Human,
                    None,
                    Some("capsule_unlock".into()),
                )
                .await
                .map_err(|err| format!("解除人工接管失败：{err}"))?;
            if !receipt.cleanup_unconfirmed.is_empty() {
                return Err(receipt.cleanup_unconfirmed.join("; "));
            }
            let after = client
                .snapshot(Default::default())
                .await
                .map_err(|err| err.to_string())?;
            if after.runtime_instance != id
                || kiki_dive_cli::resident_daemon::local_manual_lock(&after)
                || after.emergency_latched
            {
                return Err("设备端尚未确认交还控制权".into());
            }
            if super::query_daemon_status_detail(&state.ipc_endpoint).await?.1 != divekit_contract::SessionState::Paused {
                let snap = state.assistant_power.apply_takeover(false);
                emit_assistant_snapshot(app, app, &snap);
                *state.session_state.lock().unwrap() = OverlaySessionState::Idle;
                return Ok(ControlActionReceipt {
                    state: OverlaySessionState::Idle,
                    delivered: true,
                    transport: "device-ipc".into(),
                    detail: "已交还本地控制权".into(),
                });
            }
        }
    }

    // When releasing a local `ManualLock` that exists on the resident DeviceRuntime (including
    // when the assistant is powered Off), release it directly on the authoritative runtime and
    // verify via independent arbiter readback so unlocking never requires turning the assistant on.
    if !entering_takeover
        && let Some(rt) = kiki_dive_cli::resident_daemon::shared_device_runtime()
        && rt
            .arbiter()
            .control_state(&divekit_contract::PhysicalDomainKey::Local)
            .holder
            == divekit_contract::ControlHolder::Human
    {
        if let Err(err) = rt
            .release_takeover(
                "local:primary",
                divekit_devices::ActorOrigin::Human,
                Some("capsule_unlock".to_owned()),
            )
            .await
        {
            let snap = state.assistant_power.snapshot();
            emit_assistant_snapshot(app, app, &snap);
            return Ok(ControlActionReceipt {
                state: OverlaySessionState::Takeover,
                delivered: false,
                transport: "device-runtime".to_owned(),
                detail: format!("解除人工接管失败：{err}"),
            });
        }
        // Best-effort sync E1 if paused; ignore when assistant is powered off / idle.
        let resume_client =
            LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
        let _ = resume_client.request(IpcRequest::Resume).await;
        // Independent readback from the authoritative arbiter.
        let still_locked = rt
            .arbiter()
            .control_state(&divekit_contract::PhysicalDomainKey::Local)
            .holder
            == divekit_contract::ControlHolder::Human;
        if still_locked {
            let snap = state.assistant_power.snapshot();
            emit_assistant_snapshot(app, app, &snap);
            return Ok(ControlActionReceipt {
                state: OverlaySessionState::Takeover,
                delivered: false,
                transport: "device-runtime".to_owned(),
                detail: "解除人工接管后回读仍处于锁定状态".to_owned(),
            });
        }
        let snap = state.assistant_power.apply_takeover(false);
        emit_assistant_snapshot(app, app, &snap);
        if let Ok(mut guard) = state.session_state.lock() {
            *guard = OverlaySessionState::Idle;
        }
        state.set_lifecycle(DaemonLifecycleState::Ready, None);
        emit_daemon_lifecycle(&state, app).await;
        return Ok(ControlActionReceipt {
            state: OverlaySessionState::Idle,
            delivered: true,
            transport: "device-runtime".to_owned(),
            detail: "已交还本地控制权".to_owned(),
        });
    }

    let has_active_task =
        current_snap.actual.in_flight_requests > 0 || state.active_session().is_some();
    let receipt = dispatch_takeover_toggle_with_task(
        entering_takeover,
        has_active_task,
        state.ipc_endpoint.clone(),
    )
    .await;
    tracing::info!(
        entering_takeover,
        delivered = receipt.delivered,
        state = ?receipt.state,
        "takeover_toggled"
    );
    if receipt.delivered {
        let snap = state.assistant_power.apply_takeover(entering_takeover);
        emit_assistant_snapshot(app, app, &snap);
        if let Ok(mut guard) = state.session_state.lock() {
            *guard = receipt.state;
        }
        let next = if receipt.state == OverlaySessionState::Takeover {
            DaemonLifecycleState::Takeover
        } else {
            DaemonLifecycleState::Ready
        };
        state.set_lifecycle(next, None);
        emit_daemon_lifecycle(&state, app).await;
    } else {
        // Never falsely claim takeover/working when daemon rejected or is unreachable.
        let snap = state.assistant_power.snapshot();
        emit_assistant_snapshot(app, app, &snap);
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        commands::{dispatch_global_hotkey, query_daemon_status_detail},
        test_support::{TestDaemon, test_app},
    };

    #[tokio::test]
    async fn offline_estop_and_takeover_report_honest_undelivered_receipt() {
        let missing = PathBuf::from(format!(
            r"\\.\pipe\kiki-dive-nonexistent-test-{}",
            std::process::id()
        ));
        let stop_receipt = dispatch_e1_stop(missing.clone(), None, None).await;
        assert_eq!(stop_receipt.state, OverlaySessionState::Stopped);
        assert!(!stop_receipt.delivered);
        assert_eq!(stop_receipt.transport, "offline");
        assert!(stop_receipt.detail.contains("未连接到本地守护服务"));

        let takeover_receipt = dispatch_takeover_toggle_with_task(true, false, missing).await;
        assert_eq!(takeover_receipt.state, OverlaySessionState::Takeover);
        assert!(!takeover_receipt.delivered);
        assert_eq!(takeover_receipt.transport, "offline");
        assert!(takeover_receipt.detail.contains("未连接到本地守护服务"));
    }

    #[tokio::test]
    async fn an_assistant_that_is_off_cannot_be_taken_over() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let daemon = TestDaemon::start_at(app.ipc_endpoint.clone(), false).await;
        dispatch_global_hotkey(&app, kiki_dive_runtime::control::GlobalHotkeyEvent::Takeover).await;
        assert!(!toggle_takeover(&app).await.expect("receipt").delivered);
        let snap = app.assistant_power.snapshot();
        assert_eq!(snap.control, AssistantControlState::Normal);
        assert_eq!(snap.error, None, "the key says nothing when there is nothing to do");
        assert!(matches!(
            query_daemon_status_detail(&daemon.endpoint).await,
            Ok((_, state)) if state != divekit_contract::SessionState::Paused
        ));
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn h3_symmetric_takeover_release_clears_manual_lock_even_when_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let daemon = TestDaemon::start_at(app.ipc_endpoint.clone(), false).await;

        // Assistant is powered Off, yet ManualLock (Takeover) is still engaged.
        assert!(!app.assistant_power.is_powered_on());
        let locked = app.assistant_power.apply_takeover(true);
        assert_eq!(locked.control, AssistantControlState::Takeover);
        assert!(
            can_toggle_takeover(&app),
            "H3: ManualLock must remain releasable even when assistant is powered Off"
        );

        let receipt = toggle_takeover(&app).await.expect("toggle takeover off");
        assert!(
            receipt.delivered,
            "release takeover must deliver Resume to local daemon, got {receipt:?}"
        );
        assert_eq!(receipt.state, OverlaySessionState::Idle);
        assert_eq!(
            app.assistant_power.snapshot().control,
            AssistantControlState::Normal
        );
        daemon.shutdown().await;
    }
}
