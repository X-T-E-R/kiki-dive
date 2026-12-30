//! Live controls of the running service: speech, microphone and annotations.

use std::{
    io::ErrorKind,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use divekit_contract::{InputFeedbackConfig, OverlaySessionState};
use kiki_dive_runtime::daemon::{
    DaemonIpc,
    ipc::{IpcRequest, IpcResponse, LocalIpcClient},
};
use serde::{Deserialize, Serialize};

use super::{ActiveEngineChannel, ActiveEngineSession, DesktopAppState, stop_voice_preview};

pub(super) const CONTROL_IPC_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlActionReceipt {
    pub state: OverlaySessionState,
    pub delivered: bool,
    pub transport: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlReceipt {
    pub ok: bool,
    pub delivered: bool,
    pub detail: String,
}

async fn send_daemon_control(
    state: &DesktopAppState,
    request: IpcRequest,
    success_detail: &str,
    failure_prefix: &str,
) -> ControlReceipt {
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
    match client.request(request).await {
        Ok(IpcResponse::Accepted | IpcResponse::DeliveryConfig(_)) => ControlReceipt {
            ok: true,
            delivered: true,
            detail: success_detail.to_owned(),
        },
        Ok(IpcResponse::Error { code, message }) => ControlReceipt {
            ok: false,
            delivered: false,
            detail: format!("{failure_prefix}（{code}）：{message}"),
        },
        Ok(_) => ControlReceipt {
            ok: false,
            delivered: false,
            detail: "本地守护服务返回了意外的控制响应。".to_owned(),
        },
        Err(_) => ControlReceipt {
            ok: false,
            delivered: false,
            detail: "未连接到本地守护服务，无法执行控制操作。".to_owned(),
        },
    }
}

/// Asks the running service for a change. One that is not running has nothing to
/// change and reads the configuration when it starts.
pub(super) async fn tell_service(state: &DesktopAppState, request: IpcRequest) -> Result<(), String> {
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
    match client.request(request).await {
        Ok(IpcResponse::Error { code, message }) => Err(format!("{message}（{code}）")),
        Ok(_) => Ok(()),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(())
        }
        Err(err) => Err(format!("本地服务没有回应（{err}）")),
    }
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub async fn stop_reading(
    state: &DesktopAppState,
    session_id: Option<String>,
) -> ControlReceipt {
    // Always interrupt any in-process local voice preview immediately.
    let cancelled_preview = stop_voice_preview(state);
    let session_id = session_id
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let daemon_receipt = send_daemon_control(
        state,
        IpcRequest::DeliveryInterrupt { session_id },
        "已请求停止朗读。",
        "停止朗读失败",
    )
    .await;
    if daemon_receipt.ok || !cancelled_preview {
        daemon_receipt
    } else {
        ControlReceipt {
            ok: true,
            delivered: true,
            detail: "已停止当前语音试听。".to_owned(),
        }
    }
}

pub async fn set_push_to_talk(state: &DesktopAppState, active: bool) -> ControlReceipt {
    if let Some(ActiveEngineSession {
        channel: ActiveEngineChannel::Skydive { audio_gate: Some(gate), .. },
        ..
    }) = state.active_session()
    {
        if active {
            let hold_ms = state
                .load_config()
                .resolve_audio_input(None, None, false)
                .map(|r| r.effective.duplex.mic_priority_hold_ms)
                .unwrap_or_else(|_| kiki_dive_contract::EffectiveAudioInput::default().duplex.mic_priority_hold_ms);
            gate.ptt_press(now_ms(), hold_ms);
        } else {
            gate.ptt_release();
        }
    }
    send_daemon_control(
        state,
        IpcRequest::AudioSetPushToTalk { active },
        if active {
            "已按住说话，输入正在上行。"
        } else {
            "已结束按住说话。"
        },
        "切换按住说话失败",
    )
    .await
}

/// Shows the hints of what the assistant does once, in the middle of the main
/// display, as `feedback` has them or else as they are saved. Nothing is clicked
/// or typed. Returns when that is over, after ten seconds at most.
///
/// # Errors
/// Why it was not shown to its end, in the user's words.
pub async fn preview_feedback(state: &DesktopAppState, feedback: Option<InputFeedbackConfig>) -> Result<(), String> {
    LocalIpcClient::new(state.ipc_endpoint.clone())
        .preview_overlay(feedback)
        .await
        .map_err(|err| match err.kind() {
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => "未连接到本地守护服务，无法试看。".to_owned(),
            // The service's own words.
            ErrorKind::Other => err.to_string(),
            _ => format!("试看没有完成（{err}）。"),
        })
}

pub async fn clear_annotations(state: &DesktopAppState) -> ControlReceipt {
    // Route directly to the live Skydive HUD canvas when an active drawing surface exists.
    if let Some(ActiveEngineSession {
        channel: ActiveEngineChannel::Skydive { overlay: Some(overlay), .. },
        ..
    }) = state.active_session()
    {
        return match overlay.clear_skydive_canvas().await {
            Ok(()) => ControlReceipt {
                ok: true,
                delivered: true,
                detail: "已清除当前活动画布标注。".to_owned(),
            },
            Err(err) => ControlReceipt {
                ok: false,
                delivered: false,
                detail: format!("清除活动画布标注失败：{err}"),
            },
        };
    }
    // Otherwise ask the resident daemon; if the daemon has no real canvas (`NoopOverlay`),
    // it honestly returns `no_active_canvas` (`ok: false, delivered: false`).
    send_daemon_control(
        state,
        IpcRequest::ClearAnnotations,
        "已清除当前标注。",
        "当前没有活动画布可清除",
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant_power::{AssistantActualActivity, AssistantEngineKind};
    use crate::commands::{ActiveSessionGuard, probe_daemon_health, submit_capsule_task_impl};
    use crate::test_support::{TestDaemon, chat_result, offline_pipe, test_app};

    #[tokio::test]
    async fn hints_that_nobody_sees_were_not_shown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let alone = preview_feedback(&app, None).await.unwrap_err();
        assert!(alone.contains("未连接到本地守护服务"), "{alone}");

        app.simulated_service.store(true, std::sync::atomic::Ordering::Relaxed);
        app.ensure_embedded_daemon(Some(&app)).await.expect("service");
        let unseen = preview_feedback(&app, None).await.unwrap_err();
        assert!(unseen.contains("无法试看"), "{unseen}");
        app.shutdown_embedded_daemon_async().await;
    }

    #[tokio::test]
    async fn daemon_controls_are_honest_offline_and_live_against_real_daemon() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        state.ipc_endpoint = offline_pipe("controls");
        state.auto_spawn_embedded_daemon = false;

        let offline_health = probe_daemon_health(&state).await;
        assert!(!offline_health.connected);
        assert!(offline_health.session_id.is_none());
        assert!(offline_health.daemon_control_id.is_none());
        assert!(
            offline_health.detail.unwrap_or_default().contains("未连接到本地守护服务"),
            "offline health must explain the missing daemon"
        );

        for receipt in [
            stop_reading(&state, Some("sess-x".into())).await,
            set_push_to_talk(&state, true).await,
            clear_annotations(&state).await,
        ] {
            assert!(!receipt.ok, "offline control must not report ok: true");
            assert!(!receipt.delivered, "offline control must report delivered: false");
            assert!(
                receipt.detail.contains("未连接到本地守护服务"),
                "offline control detail: {}",
                receipt.detail
            );
        }
        // Off assistant refuses prompts before touching daemon; once powered on, offline daemon fails honestly.
        let powered_off_task = submit_capsule_task_impl(&state, "hello".into(), None, None).await;
        assert!(!powered_off_task.ok);
        assert!(powered_off_task
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("未开启"));
        let (off_epoch, _, _) = state.assistant_power.begin_start(AssistantEngineKind::Chat);
        let _ = state
            .assistant_power
            .mark_started(off_epoch, AssistantActualActivity::default());
        let offline_task = submit_capsule_task_impl(&state, "hello".into(), None, None).await;
        assert!(!offline_task.ok);
        assert_eq!(
            offline_task.error.as_deref(),
            Some("未连接到本地守护服务，无法发送指令。")
        );
        let (stop_ep, _, _) = state.assistant_power.begin_stop();
        let _ = state.assistant_power.finish_stop(stop_ep, true, None);
        let empty_task = submit_capsule_task_impl(&state, "   ".into(), None, None).await;
        assert!(!empty_task.ok);
        assert!(empty_task.error.unwrap_or_default().contains("请输入指令内容"));

        let daemon = TestDaemon::start(true).await;
        state.ipc_endpoint = daemon.endpoint.clone();
        let health = probe_daemon_health(&state).await;
        assert!(
            health.connected,
            "live daemon must report connected: {}",
            health.detail.unwrap_or_default()
        );
        // GAP-02: idle resident daemon exposes its control UUID in `daemon_control_id`
        // while keeping `session_id = None` so first-turn prompts never misroute into
        // daemon continuation.
        assert!(health.session_id.is_none(), "idle health must not claim an active session");
        let control_id = health.daemon_control_id.expect("live daemon control id");
        assert!(!control_id.trim().is_empty());

        for receipt in [
            stop_reading(&state, Some(control_id.clone())).await,
            set_push_to_talk(&state, true).await,
            set_push_to_talk(&state, false).await,
        ] {
            assert!(
                receipt.ok && receipt.delivered,
                "live daemon control failed: {}",
                receipt.detail
            );
        }
        // TestDaemon uses NoopOverlay without an active Skydive HUD canvas, so
        // clear_annotations must honestly report delivered=false (GAP-04).
        let no_canvas = clear_annotations(&state).await;
        assert!(
            !no_canvas.ok && !no_canvas.delivered,
            "NoopOverlay must not fabricate delivered=true for clear_annotations: {:?}",
            no_canvas
        );

        // Passing an active engine session ID routes follow-up directly into the live
        // Chat/SkyDive session channel (never to plain `daemon/server.rs` `IpcRequest::Prompt`).
        let (chat_epoch, chat_cancel, _) =
            state.assistant_power.begin_start(AssistantEngineKind::Chat);
        let _ = state.assistant_power.mark_started(
            chat_epoch,
            AssistantActualActivity {
                connected: true,
                ..Default::default()
            },
        );
        let (chat_tx, mut chat_rx) = tokio::sync::mpsc::unbounded_channel();
        let active_guard = ActiveSessionGuard::new(&state.active_engine_session);
        assert!(active_guard.register_for_epoch(
            &state.assistant_power,
            ActiveEngineSession {
                session_id: "active-chat-session-1".to_owned(),
                engine: "chat".to_owned(),
                session_epoch: chat_epoch,
                cancel: chat_cancel,
                channel: ActiveEngineChannel::Chat(chat_tx),
            },
        ));
        let active_health = probe_daemon_health(&state).await;
        assert_eq!(
            active_health.session_id.as_deref(),
            Some("active-chat-session-1")
        );
        let responder = tokio::spawn(async move {
            let req = chat_rx.recv().await.expect("live chat engine must receive followup");
            assert_eq!(req.prompt, "继续执行");
            let _ = req.reply.send(Ok(chat_result("来自同一 Chat 会话的续发回复")));
        });
        let forwarded = submit_capsule_task_impl(
            &state,
            "继续执行".into(),
            Some("chat".into()),
            Some("active-chat-session-1".to_owned()),
        )
        .await;
        responder.await.expect("responder");
        assert!(forwarded.ok, "live chat followup failed: {:?}", forwarded.error);
        assert_eq!(
            forwarded.summary.as_deref(),
            Some("来自同一 Chat 会话的续发回复")
        );
        drop(active_guard);
        daemon.shutdown().await;
    }
}
