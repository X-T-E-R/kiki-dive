//! The assistant's power, conversation, microphone and speaker.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use cua_contract::AudioInputPatch;
use deskdive::daemon::{
    DaemonIpc,
    ipc::{IpcRequest, IpcResponse, LocalIpcClient},
};
use rust_cua::redact::redact_text;
use serde::{Deserialize, Serialize};

use super::{
    ActiveEngineChannel, ActiveEngineSession, CONTROL_IPC_TIMEOUT, DesktopAppState, DesktopConfigSnapshot,
    absolute_config_dir, change_config_core, dispatch_e1_stop, now_ms, power_off_request, query_daemon_status_detail,
    recover_local_daemon, set_push_to_talk, start_assistant_session_impl, tell_service,
};
use crate::{
    assistant_power::{ActiveConversationPointer, AssistantControlState, AssistantPowerState, AssistantSnapshot},
    host::{DesktopApp, DesktopEvent},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAssistantSessionReceipt {
    pub ok: bool,
    pub previous_work_session_id: Option<String>,
    pub work_session_id: String,
    pub restarted: bool,
    pub snapshot: AssistantSnapshot,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantSessionResetEvent {
    pub previous_work_session_id: Option<String>,
    pub work_session_id: String,
    pub session_epoch: u64,
}

/// Tells the UI, the tray among it, what the assistant does now.
pub fn emit_assistant_snapshot(app: &DesktopApp, state: &DesktopAppState, snapshot: &AssistantSnapshot) {
    let overlay_state = snapshot.to_overlay_state();
    if let Ok(mut guard) = state.session_state.lock() {
        *guard = overlay_state;
    }
    state.turn_epoch_ended(Some(app), snapshot.session_epoch);
    app.emit(DesktopEvent::Assistant(snapshot.clone()));
}

pub fn get_assistant_state(state: &DesktopAppState) -> AssistantSnapshot {
    state.assistant_power.snapshot()
}

/// Surfaces a tray-initiated action failure (such as `+ 新会话` persistence failure) onto the
/// authoritative `AssistantSnapshot` so the user sees an actionable error instead of silent loss (`C02`).
pub fn surface_action_error(app: &DesktopApp, message: &str) {
    let epoch = app.assistant_power.current_epoch();
    let redacted = redact_text(message);
    tracing::warn!("{redacted}");
    if let Some(snap) = app.assistant_power.set_error(epoch, Some(redacted)) {
        emit_assistant_snapshot(app, app, &snap);
    }
}

/// Actively probes the live local daemon IPC to verify and reconcile an unconfirmed or drifted
/// assistant state (instead of merely reading cached in-memory state, `C04`).
/// - For unconfirmed `EstopLatched`, strictly re-dispatches real E1 stop & power revocation;
///   an offline daemon or unconfirmed E1 reply NEVER falsely marks `confirmed = true`!
pub async fn verify_assistant_state_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
) -> Result<AssistantSnapshot, String> {
    let current = state.assistant_power.snapshot();
    // 1. Unconfirmed physical E-stop MUST obtain real E1 cleanup confirmation (never ordinary stop/offline=ok).
    if !current.confirmed && current.control == AssistantControlState::EstopLatched {
        let endpoint = state.ipc_endpoint.clone();
        let console_url = std::env::var("RUSTCUA_CONSOLE_URL").ok();
        let console_token = std::env::var("RUSTCUA_CONSOLE_TOKEN").ok();
        let receipt = dispatch_e1_stop(endpoint.clone(), console_url, console_token).await;
        let client = LocalIpcClient::new(endpoint).with_timeout(CONTROL_IPC_TIMEOUT);
        let (power_revoked, revoke_error) = match client
            .request(power_off_request())
            .await
        {
            Ok(IpcResponse::AssistantPowerState { active: false, .. } | IpcResponse::Accepted) => {
                (true, None)
            }
            Ok(IpcResponse::Error { code, message }) => (
                false,
                Some(format!("守护服务未确认撤权（{code}）：{}", redact_text(&message))),
            ),
            Ok(_) => (false, Some("守护服务撤权返回异常响应。".to_owned())),
            Err(err) => (
                false,
                Some(format!("无法连接守护服务核实急停键鼠释放：{err}")),
            ),
        };
        let cleanup_confirmed = receipt.delivered && power_revoked;
        let error_msg = if cleanup_confirmed {
            None
        } else if !receipt.delivered {
            Some(receipt.detail)
        } else {
            revoke_error
        };
        let reconciled = state
            .assistant_power
            .finish_estop_verification(cleanup_confirmed, error_msg);
        if let Some(app_handle) = app {
            emit_assistant_snapshot(app_handle, state, &reconciled);
        }
        return Ok(reconciled);
    }
    // 2. If an ordinary unconfirmed stop is pending, re-run real stop confirmation to revoke any lingering power.
    if !current.confirmed && current.power == AssistantPowerState::Off {
        return stop_assistant_session_impl(state, app).await;
    }
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
    let reconciled = match client.request(IpcRequest::GetAssistantPower).await {
        Ok(IpcResponse::AssistantPowerState { active, .. }) => {
            let terminated = matches!(
                query_daemon_status_detail(&state.ipc_endpoint).await,
                Ok((_, cua_contract::SessionState::Terminated))
            );
            state
                .assistant_power
                .apply_verified_daemon_state(active, terminated, None)
        }
        Ok(IpcResponse::Error { code, message }) => state.assistant_power.apply_verified_daemon_state(
            false,
            false,
            Some(format!(
                "守护服务核实失败（{code}）：{}",
                redact_text(&message)
            )),
        ),
        Ok(_) => state.assistant_power.apply_verified_daemon_state(
            false,
            false,
            Some("守护服务核实返回异常响应。".to_owned()),
        ),
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || err.kind() == std::io::ErrorKind::ConnectionRefused =>
        {
            state
                .assistant_power
                .apply_verified_daemon_state(false, false, None)
        }
        Err(err) => state.assistant_power.apply_verified_daemon_state(
            false,
            false,
            Some(format!("无法连接守护服务核实状态：{err}")),
        ),
    };
    if let Some(app_handle) = app {
        emit_assistant_snapshot(app_handle, state, &reconciled);
    }
    Ok(reconciled)
}

pub async fn verify_assistant_state(app: &DesktopApp) -> Result<AssistantSnapshot, String> {
    verify_assistant_state_impl(app, Some(app)).await
}

pub async fn stop_assistant_session_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
) -> Result<AssistantSnapshot, String> {
    // C04: Coalesce concurrent stops onto the single authoritative in-flight teardown so a
    // second caller never bumps epoch again, steals an empty join slot, or reports "stopped"
    // before the real engine/RTC teardown completes.
    struct StopSlotGuard<'a>(
        &'a Mutex<Option<tokio::sync::watch::Receiver<Option<AssistantSnapshot>>>>,
    );
    impl Drop for StopSlotGuard<'_> {
        fn drop(&mut self) {
            if let Ok(mut g) = self.0.lock() {
                *g = None;
            }
        }
    }
    enum StopClaim<'a> {
        Leader(
            tokio::sync::watch::Sender<Option<AssistantSnapshot>>,
            StopSlotGuard<'a>,
        ),
        Follower(tokio::sync::watch::Receiver<Option<AssistantSnapshot>>),
    }
    let claim = {
        let mut slot = state
            .stop_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing_rx) = slot.clone() {
            StopClaim::Follower(existing_rx)
        } else {
            let (tx, rx) = tokio::sync::watch::channel(None);
            *slot = Some(rx);
            StopClaim::Leader(tx, StopSlotGuard(&state.stop_in_flight))
        }
    };
    let (tx, _clear_guard) = match claim {
        StopClaim::Follower(mut existing_rx) => {
            let _ = tokio::time::timeout(
                Duration::from_secs(12),
                existing_rx.wait_for(|v| v.is_some()),
            )
            .await;
            let settled = existing_rx
                .borrow()
                .clone()
                .unwrap_or_else(|| state.assistant_power.snapshot());
            return Ok(settled);
        }
        StopClaim::Leader(tx, guard) => (tx, guard),
    };

    let was_active = !matches!(
        state.assistant_power.snapshot().power,
        AssistantPowerState::Off
    );
    let (stop_epoch, _prev_cancel, stopping_snap) = state.assistant_power.begin_stop();
    if let Some(app_handle) = app {
        emit_assistant_snapshot(app_handle, state, &stopping_snap);
    }

    // 1. Cancel any live in-process engine token and the session's voice operations. Model
    //    downloads belong to the user, not to the session, and go on.
    if let Some(active) = state.active_session() {
        active.cancel.cancel();
    }
    if was_active {
        state.cancel_active_voice_operations();
    }

    // 2. Immediately revoke daemon power authorizations (watcher, dialogue, duplex gate)
    //    BEFORE awaiting background engine teardown so in-flight capture/decide/uplink
    //    halts at once rather than continuing for up to 5 s.
    let daemon_confirmed: bool;
    let mut stop_error: Option<String> = None;
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
    match client
        .request(power_off_request())
        .await
    {
        Ok(IpcResponse::AssistantPowerState { active: false, .. } | IpcResponse::Accepted) => {
            daemon_confirmed = true;
        }
        Ok(IpcResponse::Error { code, message }) => {
            daemon_confirmed = false;
            stop_error = Some(format!(
                "关闭助手未获守护服务确认（{code}）：{}",
                redact_text(&message)
            ));
        }
        Ok(_) => {
            daemon_confirmed = false;
            stop_error = Some("关闭助手返回异常响应，无法确认已断开。".to_owned());
        }
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || err.kind() == std::io::ErrorKind::ConnectionRefused =>
        {
            // No daemon running -> nothing live on daemon side.
            daemon_confirmed = true;
        }
        Err(err) => {
            daemon_confirmed = false;
            stop_error = Some(format!("无法确认守护服务已关闭：{err}"));
        }
    }

    // 3. Await live SkyDive join handle AND active BYOK task teardown/slot release in parallel
    //    for confirmed shutdown (without triggering E-stop).
    let engine_join = {
        let mut guard = state.active_engine_join.lock().await;
        guard.take()
    };
    let skydive_fut = async {
        if let Some((_, mut handle)) = engine_join {
            if tokio::time::timeout(Duration::from_secs(5), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                return false;
            }
        }
        true
    };
    let byok_fut = state.byok_tracker.wait_idle(Duration::from_secs(5));
    let (skydive_stopped, byok_stopped) = tokio::join!(skydive_fut, byok_fut);
    let engine_stopped = skydive_stopped && byok_stopped;

    if !engine_stopped && stop_error.is_none() {
        stop_error = Some("实时会话停止超时，尚未确认连接已完全断开。".to_owned());
    }
    let confirmed = daemon_confirmed && engine_stopped;
    // Best-effort heal of any in-memory active conversation pointer whose earlier disk write
    // failed transiently (e.g. sharing violation during a BYOK turn, `C02/C03`).
    if let Some(ptr) = state.assistant_power.active_conversation_pointer() {
        let run_dir = absolute_config_dir(state).join("run");
        crate::session_trace::remember_in_memory_active_pointer(&run_dir, Some(&ptr));
        if let Err(err) =
            crate::session_trace::save_active_conversation_pointer(&run_dir, Some(&ptr))
        {
            tracing::warn!(error = %err, "failed to heal active conversation pointer on stop");
        }
    }
    let final_snap = state
        .assistant_power
        .finish_stop(stop_epoch, confirmed, stop_error)
        .unwrap_or_else(|| state.assistant_power.snapshot());
    let _ = tx.send(Some(final_snap.clone()));
    if let Some(app_handle) = app {
        emit_assistant_snapshot(app_handle, state, &final_snap);
    }
    Ok(final_snap)
}

pub async fn stop_assistant_session(app: &DesktopApp) -> Result<AssistantSnapshot, String> {
    stop_assistant_session_impl(app, Some(app)).await
}

/// Explicitly starts a brand-new conversation (`+ 新会话`, `63A §5.2` & `§5.4`):
/// - If currently busy/on, performs a normal confirmed stop first (never triggers E-stop).
/// - If a physical E-stop lands while waiting for teardown, E-stop strictly overrides
///   auto-restart and stays latched (`C04`).
/// - Persists the new `ActiveConversationPointer` to disk across ALL states (On, Off,
///   EstopLatched) BEFORE committing rotation and surfaces any disk write failure (`C02`).
/// - Never silently converts an unconfirmed Off fault (`confirmed == false`) into `confirmed = true`.
/// - Emits `assistant:session-reset` so every window clears live delivery items, steps, and draft.
pub async fn new_assistant_session_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
) -> Result<NewAssistantSessionReceipt, String> {
    let initial = state.assistant_power.snapshot();
    let was_on = matches!(
        initial.power,
        AssistantPowerState::On | AssistantPowerState::Starting
    );
    let was_estop = initial.control == AssistantControlState::EstopLatched;
    let engine = initial.engine;

    if was_on || initial.power == AssistantPowerState::Stopping {
        let stopped = stop_assistant_session_impl(state, app).await?;
        if !stopped.confirmed {
            let err_msg = stopped
                .error
                .clone()
                .unwrap_or_else(|| "停止当前会话未获确认，未切换新会话。".to_owned());
            return Ok(NewAssistantSessionReceipt {
                ok: false,
                previous_work_session_id: stopped.work_session_id.clone(),
                work_session_id: stopped.work_session_id.clone().unwrap_or_default(),
                restarted: false,
                snapshot: stopped,
                error: Some(err_msg),
            });
        }
    }

    // Re-read authoritative snapshot AFTER teardown so a physical E-stop arriving mid-stop
    // strictly overrides auto-restart (`C04`).
    let post_stop = state.assistant_power.snapshot();
    let post_stop_estop = post_stop.control == AssistantControlState::EstopLatched;

    // C02: Pre-mint UUID and durably persist the new pointer to disk FIRST (whether On, Off,
    // or EstopLatched) so disk failures are never swallowed and cold restart always sees the new ID.
    let next_work_id = uuid::Uuid::new_v4();
    let new_id_str = next_work_id.to_string();
    let next_ptr = ActiveConversationPointer::new(new_id_str.clone(), engine);
    let run_dir = absolute_config_dir(state).join("run");
    if let Err(err) =
        crate::session_trace::save_active_conversation_pointer(&run_dir, Some(&next_ptr))
    {
        tracing::warn!(error = %err, "failed to persist rotated conversation pointer");
        return Ok(NewAssistantSessionReceipt {
            ok: false,
            previous_work_session_id: post_stop.work_session_id.clone(),
            work_session_id: post_stop.work_session_id.clone().unwrap_or_default(),
            restarted: false,
            snapshot: post_stop,
            error: Some(format!("新会话写入磁盘失败：{err}")),
        });
    }

    let (prev_ptr, _committed_id, rotated_snap) =
        state.assistant_power.rotate_work_session_to(next_work_id);
    let previous_work_session_id = prev_ptr.map(|p| p.work_session_id);

    state.forget_turn(app);
    if let Some(app_handle) = app {
        app_handle.emit(DesktopEvent::AssistantSessionReset(
            AssistantSessionResetEvent {
                previous_work_session_id: previous_work_session_id.clone(),
                work_session_id: new_id_str.clone(),
                session_epoch: rotated_snap.session_epoch,
            },
        ));
        emit_assistant_snapshot(app_handle, state, &rotated_snap);
    }

    // Re-check E-stop latch right before auto-restart; only restart if previously On,
    // never E-stop latched before OR during stop, and currently confirmed.
    let latest_before_restart = state.assistant_power.snapshot();
    if was_on
        && !was_estop
        && !post_stop_estop
        && latest_before_restart.control != AssistantControlState::EstopLatched
        && rotated_snap.confirmed
    {
        match start_assistant_session_impl(state, app, Some(engine.as_str().to_owned()), None).await
        {
            Ok(started) => {
                let restarted = started.power == AssistantPowerState::On;
                let err = started.error.clone();
                return Ok(NewAssistantSessionReceipt {
                    ok: restarted && err.is_none(),
                    previous_work_session_id,
                    work_session_id: new_id_str,
                    restarted,
                    snapshot: started,
                    error: err,
                });
            }
            Err(err) => {
                let current_snap = state.assistant_power.snapshot();
                return Ok(NewAssistantSessionReceipt {
                    ok: false,
                    previous_work_session_id,
                    work_session_id: new_id_str,
                    restarted: false,
                    snapshot: current_snap,
                    error: Some(err),
                });
            }
        }
    }

    Ok(NewAssistantSessionReceipt {
        ok: true,
        previous_work_session_id,
        work_session_id: new_id_str,
        restarted: false,
        snapshot: rotated_snap,
        error: None,
    })
}

/// Starts a new conversation; see [`new_assistant_session_impl`].
pub async fn new_assistant_session(app: &DesktopApp) -> Result<NewAssistantSessionReceipt, String> {
    new_assistant_session_impl(app, Some(app)).await
}

/// The power button: turns the assistant on with the default engine, or off.
pub async fn toggle_assistant_power(app: &DesktopApp) -> Result<AssistantSnapshot, String> {
    let current = app.assistant_power.snapshot();
    if current.control == AssistantControlState::EstopLatched {
        recover_local_daemon(app).await?;
        return start_assistant_session_impl(app, Some(app), None, None).await;
    }
    if !current.confirmed {
        return verify_assistant_state(app).await;
    }
    match current.power {
        AssistantPowerState::Off => start_assistant_session_impl(app, Some(app), None, None).await,
        AssistantPowerState::On | AssistantPowerState::Starting => stop_assistant_session(app).await,
        AssistantPowerState::Stopping => Ok(current),
    }
}

pub async fn set_assistant_mic_mode_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    mode: cua_contract::MicMode,
) -> Result<AssistantSnapshot, String> {
    let before = state.assistant_power.snapshot();
    let live = before.power == AssistantPowerState::On;
    // Saved first: the service reads the rest of the settings back from the file.
    let mut saved_before = None;
    let saved = change_config_core(state, |cfg| {
        saved_before = cfg.audio_input.mic_mode.replace(mode);
        Ok(())
    });
    if live && let Err(err) = apply_mic_mode(state, mode).await {
        let _ = apply_mic_mode(state, before.mic_mode).await;
        if saved.is_ok() {
            let _ = change_config_core(state, |cfg| {
                cfg.audio_input.mic_mode = saved_before;
                Ok(())
            });
        }
        state.assistant_power.set_mic_mode(before.mic_mode);
        return Err(format!("没能切换麦克风：{err}"));
    }
    if live || saved.is_ok() {
        let snap = state.assistant_power.set_mic_mode(mode);
        if let Some(app) = app {
            emit_assistant_snapshot(app, state, &snap);
        }
    }
    report_saved_preference(app, saved, live)?;
    Ok(state.assistant_power.snapshot())
}

/// Tells every window what was saved. A preference that is in effect but did
/// not reach the disk is an error the user has to know about.
fn report_saved_preference(
    app: Option<&DesktopApp>,
    saved: Result<DesktopConfigSnapshot, String>,
    live: bool,
) -> Result<(), String> {
    match saved {
        Ok(snapshot) => {
            if let Some(app) = app {
                app.emit(DesktopEvent::ConfigChanged(Arc::new(snapshot)));
            }
            Ok(())
        }
        Err(err) if live => Err(format!("这次已经切换，但没能保存，下次启动会恢复原样：{err}")),
        Err(err) => Err(err),
    }
}

/// Switches the microphone in the running service and in a SkyDive session
/// that has its own uplink.
async fn apply_mic_mode(state: &DesktopAppState, mode: cua_contract::MicMode) -> Result<(), String> {
    let patch = AudioInputPatch {
        mic_mode: Some(mode),
        ..Default::default()
    };
    let cfg = state.load_config();
    tell_service(
        state,
        IpcRequest::AudioApplyConfig {
            channel: None,
            patch: Some(patch.clone()),
            force_local_only: cfg.local_only,
        },
    )
    .await?;
    let muted = mode == cua_contract::MicMode::Off;
    tell_service(state, IpcRequest::AudioSetInputMuted { muted }).await?;
    if let Some(ActiveEngineSession {
        channel: ActiveEngineChannel::Skydive {
            audio_gate: Some(gate), ..
        },
        ..
    }) = state.active_session()
        && let Ok(resolved) = cfg.resolve_audio_input(None, Some(&patch), false)
    {
        gate.apply_config(&resolved.effective, true);
        gate.set_authorizations(true, !muted, resolved.effective.system_audio);
        gate.set_mic_muted(muted, now_ms());
    }
    Ok(())
}

/// Switches the microphone between always on, push-to-talk and off.
///
/// # Errors
/// The service did not take it, and the microphone is as before; or it did but
/// the choice could not be saved.
pub async fn set_assistant_mic_mode(
    app: &DesktopApp,
    mode: cua_contract::MicMode,
) -> Result<AssistantSnapshot, String> {
    set_assistant_mic_mode_impl(app, Some(app), mode).await
}

pub async fn set_assistant_speaker_muted_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    muted: bool,
) -> Result<AssistantSnapshot, String> {
    tell_service(state, IpcRequest::DeliverySetSpeechMuted { muted })
        .await
        .map_err(|err| format!("没能切换朗读：{err}"))?;
    let saved = change_config_core(state, |cfg| {
        cfg.ui.speaker_muted = muted;
        Ok(())
    });
    let snap = state.assistant_power.set_speaker_muted(muted);
    if let Some(app) = app {
        emit_assistant_snapshot(app, state, &snap);
    }
    report_saved_preference(app, saved, true)?;
    Ok(snap)
}

/// Turns reading aloud off or on.
///
/// # Errors
/// As for [`set_assistant_mic_mode`].
pub async fn set_assistant_speaker_muted(
    app: &DesktopApp,
    muted: bool,
) -> Result<AssistantSnapshot, String> {
    set_assistant_speaker_muted_impl(app, Some(app), muted).await
}

/// The push-to-talk key went down or up.
pub async fn apply_ptt_hotkey(app: &DesktopApp, pressed: bool) -> AssistantSnapshot {
    let snap = app.assistant_power.set_ptt_pressed(pressed);
    if snap.power == AssistantPowerState::On && snap.mic_mode == cua_contract::MicMode::Ptt {
        let _ = set_push_to_talk(app, snap.ptt_pressed).await;
    }
    emit_assistant_snapshot(app, app, &snap);
    snap
}

#[cfg(test)]
mod tests {
    use cua_contract::MicMode;

    use super::*;
    use crate::{
        assistant_power::{AssistantActualActivity, AssistantEngineKind},
        commands::CONFIG_FILE_NAME,
        test_support::{TestDaemon, next_event, test_app},
    };

    fn power_on(app: &DesktopApp) {
        let (epoch, _, _) = app.assistant_power.begin_start(AssistantEngineKind::Chat);
        app.assistant_power
            .mark_started(epoch, AssistantActualActivity::default())
            .expect("on");
    }

    #[tokio::test]
    async fn a_microphone_or_speaker_the_service_did_not_switch_stays_as_it_was() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        // Without delivery the service has no audio to switch and refuses.
        let daemon = TestDaemon::start_at(app.ipc_endpoint.clone(), false).await;
        power_on(&app);
        let before = app.assistant_power.set_mic_mode(MicMode::Ptt);

        set_assistant_mic_mode(&app, MicMode::Off).await.unwrap_err();
        set_assistant_speaker_muted(&app, true).await.unwrap_err();

        let after = app.assistant_power.snapshot();
        assert_eq!(after.mic_mode, before.mic_mode);
        assert!(!after.speaker_muted);
        assert_eq!(app.load_config().audio_input.mic_mode, None);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn switching_the_microphone_and_speaker_is_saved_and_announced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let daemon = TestDaemon::start_at(app.ipc_endpoint.clone(), true).await;
        power_on(&app);
        let mut events = app.subscribe();

        let off = set_assistant_mic_mode(&app, MicMode::Off).await.expect("mic");
        assert_eq!(off.mic_mode, MicMode::Off);
        assert!(set_assistant_speaker_muted(&app, true).await.expect("speaker").speaker_muted);

        let gate = daemon.server.delivery_service().expect("delivery").duplex_gate().clone();
        assert!(gate.is_mic_muted());
        next_event(&mut events, "the saved microphone", |event| match event {
            DesktopEvent::ConfigChanged(snapshot) => {
                (snapshot.config.audio_input.mic_mode == Some(MicMode::Off)).then_some(())
            }
            _ => None,
        })
        .await;
        let restarted = DesktopAppState::with_config_dir(dir.path().to_path_buf());
        let saved = restarted.assistant_power.snapshot();
        assert_eq!((saved.mic_mode, saved.speaker_muted), (MicMode::Off, true));
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn a_microphone_choice_that_cannot_be_saved_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let broken = "[audio_input\nmic_mode =";
        std::fs::write(dir.path().join(CONFIG_FILE_NAME), broken).expect("write");
        let before = app.assistant_power.snapshot().mic_mode;
        set_assistant_mic_mode(&app, MicMode::Off).await.unwrap_err();
        assert_eq!(app.assistant_power.snapshot().mic_mode, before);
        let left = std::fs::read_to_string(dir.path().join(CONFIG_FILE_NAME)).expect("read");
        assert_eq!(left, broken);
    }

    #[cfg(feature = "voice-hub")]
    #[tokio::test]
    async fn turning_the_assistant_off_leaves_a_model_download_running() {
        use cua_contract::voice_hub::{
            CatalogEntryKind, DownloadJobPhase, DownloadVoiceModelRequest, PackageRef, ResolveVoiceSourceRequest,
        };

        use crate::{test_support::SlowFile, voice_models::DownloadObserver};

        let server = SlowFile::start();
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        power_on(&app);
        let found = app
            .voice_models
            .resolve_source(ResolveVoiceSourceRequest {
                source_ref: None,
                url: Some(server.url.clone()),
                repo: None,
                revision: None,
                paths: vec![],
                engine_hint: None,
                kind_hint: Some(CatalogEntryKind::Asr),
            })
            .await
            .expect("resolve");
        let entry = &found.candidates[0];
        let package = PackageRef {
            id: entry.id.clone(),
            revision: entry.revision.clone(),
            package_key: entry.default_package.clone(),
            target: entry.targets[0].clone(),
        };
        let job = app
            .voice_models
            .start_download(
                DownloadVoiceModelRequest {
                    request_id: "keep-going".to_owned(),
                    package,
                    runtime: None,
                    source_ref: None,
                    resume_job_id: None,
                },
                DownloadObserver::default(),
            )
            .expect("download");
        stop_assistant_session(&app).await.expect("stop");
        crate::commands::trigger_estop(&app).await.expect("estop");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let phase = app.voice_models.get_job(&job.job_id).expect("job").phase;
        assert!(
            !matches!(phase, DownloadJobPhase::Paused | DownloadJobPhase::Cancelled),
            "{phase:?}"
        );
    }
}
