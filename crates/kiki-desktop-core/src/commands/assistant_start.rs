//! Powering the assistant on.

use std::{
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use kiki_dive_runtime::{
    config::SkydiveAccessMethod,
    daemon::{
        DaemonIpc,
        ipc::{IpcRequest, IpcResponse, LocalIpcClient},
    },
};
use tokio_util::sync::CancellationToken;

use super::{
    ActiveEngineChannel, ActiveEngineSession, ActiveSessionGuard, CONTROL_IPC_TIMEOUT, CapsuleTaskOutcome,
    DesktopAppState, absolute_config_dir, apply_daemon_chat_telemetry_sample, brain_config,
    emit_assistant_snapshot, power_off_request, probe_daemon_health, query_daemon_status,
    spawn_duplex_telemetry_bridge, spawn_voice_speech_final_bridge, submit_capsule_task_with_app,
    tell_service,
};
use crate::{
    assistant_power::{
        AssistantActualActivity, AssistantControlState, AssistantEngineKind, AssistantPowerState, AssistantSnapshot,
        default_engine_from_config,
    },
    host::{DesktopApp, DesktopEvent},
};

type ActivityReceiver = tokio::sync::watch::Receiver<kiki_dive_cli::skydive_audio::UplinkActivity>;

async fn follow_uplink_activity(
    mut activity: ActivityReceiver,
    power: Arc<crate::assistant_power::AssistantPowerController>,
    epoch: u64,
    app: Option<DesktopApp>,
    cancel: CancellationToken,
) {
    activity.mark_changed();
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            result = activity.changed() => if result.is_err() { break; },
        }
        let live = *activity.borrow_and_update();
        if let Some(snap) = power.mark_audio_uplink_capturing(
            epoch,
            Some(live.microphone),
            Some(live.system),
        ) && let Some(app) = &app
        {
            emit_assistant_snapshot(app, app, &snap);
        }
    }
}

#[cfg(feature = "voice-hub")]
pub(crate) async fn refresh_skydive_listener(state: &DesktopAppState, app: Option<&DesktopApp>) {
    let current = state.assistant_power.snapshot();
    if current.engine != AssistantEngineKind::Skydive
        || !matches!(current.power, AssistantPowerState::Starting | AssistantPowerState::On)
    {
        return;
    }
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
    if let Ok(IpcResponse::AssistantPowerState { speech_listening, .. }) =
        client.request(IpcRequest::GetAssistantPower).await
        && let Some(updated) = state.assistant_power.sync_skydive_listener(current.session_epoch, speech_listening)
        && let Some(app) = app
    {
        emit_assistant_snapshot(app, state, &updated);
    }
}

pub async fn start_assistant_session_impl(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    engine: Option<String>,
    initial_prompt: Option<String>,
) -> Result<AssistantSnapshot, String> {
    let requested_engine = match engine.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => "default",
        Some(raw) => AssistantEngineKind::parse_engine(raw)
            .map(AssistantEngineKind::as_str)
            .unwrap_or("invalid"),
    };
    let has_prompt = initial_prompt
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    tracing::info!(
        requested_engine,
        has_prompt,
        "start_assistant_session_begin"
    );
    let mut user_cancelled = false;
    let result = start_assistant_session_inner(
        state,
        app,
        engine,
        initial_prompt,
        &mut user_cancelled,
    )
    .await;
    match &result {
        Ok(snap) if user_cancelled => {
            tracing::info!(
                engine = ?snap.engine,
                has_prompt,
                power = ?snap.power,
                cancelled = true,
                "start_assistant_session_cancelled"
            );
        }
        Ok(snap) => {
            if let Some(err) = snap.error.as_deref() {
                tracing::warn!(
                    engine = ?snap.engine,
                    has_prompt,
                    power = ?snap.power,
                    error = %err,
                    "start_assistant_session_done_with_error"
                );
            } else {
                tracing::info!(
                    engine = ?snap.engine,
                    has_prompt,
                    power = ?snap.power,
                    "start_assistant_session_done"
                );
            }
        }
        Err(err) => {
            tracing::warn!(
                requested_engine,
                has_prompt,
                error = %err,
                "start_assistant_session_failed"
            );
        }
    }
    result
}

async fn start_assistant_session_inner(
    state: &DesktopAppState,
    app: Option<&DesktopApp>,
    engine: Option<String>,
    initial_prompt: Option<String>,
    user_cancelled: &mut bool,
) -> Result<AssistantSnapshot, String> {
    let (config, _legacy, load_err) = state.load_config_checked();
    if load_err.is_some() {
        return Err("配置文件无法读取或格式无效，请先修复配置。".to_owned());
    }
    let engine_kind = match engine.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => AssistantEngineKind::parse_engine(raw)
            .ok_or_else(|| "不支持的助手模式，请选择 SkyDive 或通用对话。".to_owned())?,
        None => default_engine_from_config(&config),
    };

    // 0. If an ordinary stop is currently tearing down a previous engine, await that exact
    //    shared teardown and consume its real outcome before installing a new start epoch (`C04`):
    //    if stop failed/timed out/remained unconfirmed OR physical E-stop landed during teardown,
    //    abort this queued start instead of clearing `EstopLatched` or unconfirmed faults!
    let pending_stop_rx = state
        .stop_in_flight
        .lock()
        .ok()
        .and_then(|g| g.clone());
    if let Some(mut rx) = pending_stop_rx {
        let stop_result =
            match tokio::time::timeout(Duration::from_secs(12), rx.wait_for(|v| v.is_some())).await
            {
                Ok(Ok(guard)) => guard.clone(),
                _ => None,
            };
        let latest = state.assistant_power.snapshot();
        let stop_aborted_start = stop_result.is_none()
            || stop_result.as_ref().is_some_and(|s| {
                !s.confirmed || s.control == AssistantControlState::EstopLatched
            })
            || !latest.confirmed
            || latest.control == AssistantControlState::EstopLatched
            || latest.power != AssistantPowerState::Off;
        if stop_aborted_start {
            return Ok(latest);
        }
    }

    // 1. Install a new revocable session epoch BEFORE activating any engine or capture.
    let (epoch, cancel, starting_snap) = state.assistant_power.begin_start(engine_kind);
    if let Some(app_handle) = app {
        emit_assistant_snapshot(app_handle, state, &starting_snap);
    }

    // Cancel and await any previous background engine task so old & new never overlap.
    if let Some(prev_active) = state.active_session() {
        prev_active.cancel.cancel();
    }
    let prev_join = {
        let mut guard = state.active_engine_join.lock().await;
        guard.take()
    };
    if let Some((_, handle)) = prev_join {
        let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
    }

    // 2. Ensure the local resident daemon is reachable.
    if query_daemon_status(&state.ipc_endpoint).await.is_err() {
        if !state.auto_spawn_embedded_daemon {
            let msg = "未连接到本地守护服务，无法开启助手。".to_owned();
            if let Some(snap) = state.assistant_power.fail_start(epoch, msg.clone()) {
                if let Some(app_handle) = app {
                    emit_assistant_snapshot(app_handle, state, &snap);
                }
                return Ok(snap);
            }
            return Err(msg);
        }
        if let Err(err) = state.ensure_embedded_daemon(app).await {
            if let Some(snap) = state.assistant_power.fail_start(epoch, err.clone()) {
                if let Some(app_handle) = app {
                    emit_assistant_snapshot(app_handle, state, &snap);
                }
                return Ok(snap);
            }
            return Err(err);
        }
    }

    state.ensure_service_links(app);

    // 3. For SkyDive, validate/prepare runtime BEFORE reporting `power = "on"` so
    //    missing credentials or `local_only` never falsely show online.
    let prepared_skydive = if engine_kind == AssistantEngineKind::Skydive {
        let run_dir = absolute_config_dir(state).join("run");
        let _ = fs::create_dir_all(&run_dir);
        let trace_name = format!("skydive-session-{}.jsonl", uuid::Uuid::new_v4());
        let trace_file = run_dir.join(&trace_name);
        let overrides = kiki_dive_cli::skydive_cli::SkydiveConnectCliOverrides {
            prompt: initial_prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            record_trace: Some(trace_file),
            ..Default::default()
        };
        let shared_gate = state.shared_duplex_gate();
        let signed_in = if config.skydive.access_method == SkydiveAccessMethod::LocalOauth && !config.local_only {
            crate::skydive_oauth::renew_sign_in(&state.config_dir).await
        } else {
            Ok(())
        };
        let built = match signed_in {
            Ok(()) => kiki_dive_cli::skydive_cli::build_production_runtime_with_gate(
                &config,
                state.ipc_endpoint.clone(),
                overrides,
                shared_gate,
            )
            .await
            .map_err(|err| err.to_string()),
            Err(err) => Err(err),
        };
        match built {
            Ok(mut runtime) => {
                runtime.cancel_token = Some(cancel.clone());
                Some((runtime, trace_name))
            }
            Err(err) => {
                let msg = format!("开启 SkyDive 失败：{err}");
                if let Some(snap) = state.assistant_power.fail_start(epoch, msg.clone()) {
                    if let Some(app_handle) = app {
                        emit_assistant_snapshot(app_handle, state, &snap);
                    }
                    return Ok(snap);
                }
                return Err(msg);
            }
        }
    } else {
        None
    };

    // The service listens from here on. The bridge stays for the whole session, so that
    // switching how the user is heard needs no restart. Connecting takes SkyDive a while:
    // what the user says meanwhile is delivered once it is on.
    let started = CancellationToken::new();
    if let Some(app) = app {
        spawn_voice_speech_final_bridge(app.clone(), cancel.clone(), started.clone());
    }

    // 4. Enable daemon assistant power gate.
    //    SkyDive passes `enable_byok_background = false` so turning on SkyDive never
    //    starts BYOK passive watcher or BYOK voice listening in parallel.
    let current_snap = state.assistant_power.snapshot();
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
    let enable_byok_background = engine_kind == AssistantEngineKind::Chat;
    let system_audio_enabled = engine_kind == AssistantEngineKind::Skydive
        && config.audio_input.system_audio.unwrap_or(false);
    let (daemon_watcher_running, daemon_speech_listening, daemon_speaking) = match client
        .request(IpcRequest::SetAssistantPower {
            active: true,
            mic_mode: Some(current_snap.mic_mode),
            system_audio: Some(system_audio_enabled),
            enable_byok_background: Some(enable_byok_background),
        })
        .await
    {
        Ok(IpcResponse::AssistantPowerState {
            active: true,
            watcher_running,
            speech_listening,
            speaking,
            ..
        }) => (watcher_running, speech_listening, speaking),
        Ok(IpcResponse::Accepted) => (false, false, false),
        failure => {
            let msg = match failure {
                Ok(IpcResponse::Error { code, message }) => {
                    format!("守护服务拒绝开启助手（{code}）：{message}")
                }
                _ => "无法确认本地守护服务已开启助手状态。".to_owned(),
            };
            // Always roll back daemon authorization on BOTH explicit `Error` and timeout/unexpected
            // responses so the desktop never returns `Off` while the daemon continues listening.
            let rollback_client = LocalIpcClient::new(state.ipc_endpoint.clone())
                .with_timeout(Duration::from_secs(5));
            let _ = rollback_client
                .request(power_off_request())
                .await;
            if let Some(snap) = state.assistant_power.fail_start(epoch, msg.clone()) {
                if let Some(app_handle) = app {
                    emit_assistant_snapshot(app_handle, state, &snap);
                }
                return Ok(snap);
            }
            return Err(msg);
        }
    };

    state.assistant_power.sync_skydive_listener(epoch, daemon_speech_listening);

    // Never on with a microphone or a voice the user turned off.
    let preferences = async {
        tell_service(
            state,
            IpcRequest::AudioSetInputMuted {
                muted: current_snap.mic_mode == kiki_dive_contract::MicMode::Off,
            },
        )
        .await?;
        tell_service(
            state,
            IpcRequest::DeliverySetSpeechMuted {
                muted: current_snap.speaker_muted,
            },
        )
        .await
    };
    if let Err(err) = preferences.await {
        let _ = client.request(power_off_request()).await;
        let msg = format!("没能应用麦克风和朗读设置：{err}");
        let Some(snap) = state.assistant_power.fail_start(epoch, msg.clone()) else {
            return Err(msg);
        };
        if let Some(app) = app {
            emit_assistant_snapshot(app, state, &snap);
        }
        return Ok(snap);
    }

    // 5. SkyDive: wait for the real `on_session_ready` handshake before marking `On`,
    //    so handshake/local_only/credential failures or cancellation during `Starting`
    //    roll back daemon authorization cleanly instead of reporting fake live status.
    if let Some((mut runtime, skydive_trace_rel_path)) = prepared_skydive {
        let desktop_input_enabled = runtime.desktop_input_enabled;
        let (text_tx, text_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ready_tx, ready_rx) =
            tokio::sync::oneshot::channel::<Result<(AssistantActualActivity, Option<ActivityReceiver>), String>>();
        let ready_tx_slot = Arc::new(Mutex::new(Some(ready_tx)));
        let ready_tx_for_cb = Arc::clone(&ready_tx_slot);
        let active_slot = Arc::clone(&state.active_engine_session);
        let power_ctrl = Arc::clone(&state.assistant_power);
        let power_ctrl_for_cb = Arc::clone(&power_ctrl);
        let run_dir_for_cb = absolute_config_dir(state).join("run");
        let ipc_ep = state.ipc_endpoint.clone();
        let app_clone = app.cloned();
        let app_for_cb = app.cloned();
        let task_cancel = cancel.clone();
        let initial_mic_mode = current_snap.mic_mode;
        runtime.user_text_rx = Some(Arc::new(tokio::sync::Mutex::new(Some(text_rx))));
        let join = tokio::spawn(async move {
            let active_guard = Arc::new(ActiveSessionGuard::new(&active_slot));
            let guard_for_cb = Arc::clone(&active_guard);
            let ready_cancel = task_cancel.clone();
            runtime.on_session_ready = Some(Arc::new(move |meta| {
                let telemetry_gate = meta.audio_gate.clone();
                let uplink_ctrl = meta.audio_uplink.clone();
                let skydive_session_id = meta.session_id.clone();
                let registered = guard_for_cb.register_for_epoch(
                    &power_ctrl_for_cb,
                    ActiveEngineSession {
                        session_id: meta.session_id,
                        engine: "skydive".to_owned(),
                        session_epoch: epoch,
                        cancel: ready_cancel.clone(),
                        channel: ActiveEngineChannel::Skydive {
                            text_tx: text_tx.clone(),
                            overlay: meta.overlay,
                            audio_gate: meta.audio_gate,
                            audio_uplink: meta.audio_uplink,
                        },
                    },
                );
                if registered {
                    // Persist active conversation pointer with the real SkyDive session header/log path
                    // so stop->restart retains continuity and session_trace cleanup protects this log.
                    if let Some(work_uuid) = power_ctrl_for_cb.current_work_session_id(epoch)
                        && let Some(ptr) = power_ctrl_for_cb.bind_conversation_log(
                            work_uuid,
                            AssistantEngineKind::Skydive,
                            Some(skydive_session_id),
                            Some(skydive_trace_rel_path.clone()),
                        )
                    {
                        crate::session_trace::remember_in_memory_active_pointer(
                            &run_dir_for_cb,
                            Some(&ptr),
                        );
                        if let Err(err) = crate::session_trace::save_active_conversation_pointer(
                            &run_dir_for_cb,
                            Some(&ptr),
                        ) {
                            tracing::warn!(error = %err, "failed to persist skydive conversation pointer");
                        }
                    }
                    if let Some(gate) = telemetry_gate {
                        // Daemon's `SetAssistantPower` is the sole authority for `speech_text`
                        // routing; mirror it onto any external-daemon SkyDive gate and keep it
                        // updated on live hot-switches.
                        gate.set_mic_route_speech_text(daemon_speech_listening);
                        spawn_duplex_telemetry_bridge(
                            gate,
                            Arc::clone(&power_ctrl_for_cb),
                            app_for_cb.clone(),
                            epoch,
                            ready_cancel.clone(),
                        );
                    }
                    let activity = uplink_ctrl.map(|ctrl| ctrl.subscribe_activity());
                    let live = activity.as_ref().map(|rx| *rx.borrow()).unwrap_or_default();
                    let real_actual = AssistantActualActivity {
                        connected: true,
                        capturing_mic: live.microphone && initial_mic_mode == kiki_dive_contract::MicMode::Continuous,
                        capturing_system_audio: live.system,
                        sharing_screen: desktop_input_enabled,
                        wake_word_active: false,
                        watching_screen: false,
                        in_flight_requests: 0,
                        video: Some(meta.video.into()),
                        notices: meta.notices,
                    };
                    if let Ok(mut tx_slot) = ready_tx_for_cb.lock()
                        && let Some(tx) = tx_slot.take()
                    {
                        let _ = tx.send(Ok((real_actual, activity)));
                    }
                    if let Some(ref app_handle) = app_for_cb {
                        let refresh_app = app_handle.clone();
                        tokio::spawn(async move {
                            let st = refresh_app.state();
                            let health = probe_daemon_health(&st).await;
                            refresh_app.emit(DesktopEvent::DaemonHealth(health));
                        });
                    }
                }
            }));
            let err_msg = match kiki_dive_cli::skydive_cli::run_connect_with_runtime(runtime).await {
                Ok(_) => None,
                Err(_) if task_cancel.is_cancelled() => None,
                Err(err) => Some(format!("SkyDive 会话已断开：{err}")),
            };
            // If `on_session_ready` never fired, notify `start_assistant_session_impl` of failure.
            if let Ok(mut tx_slot) = ready_tx_slot.lock()
                && let Some(tx) = tx_slot.take()
            {
                let _ = tx.send(Err(err_msg
                    .clone()
                    .unwrap_or_else(|| "SkyDive 会话未完成握手即退出。".to_owned())));
            }
            drop(active_guard);
            // If this epoch is still active, transition cleanly to Off without auto-reconnect.
            if let Some(ended_snap) = power_ctrl.mark_session_ended(epoch, err_msg) {
                let c = LocalIpcClient::new(ipc_ep).with_timeout(CONTROL_IPC_TIMEOUT);
                let _ = c
                    .request(power_off_request())
                    .await;
                if let Some(ref app_handle) = app_clone {
                    let st = app_handle.state();
                    emit_assistant_snapshot(app_handle, &st, &ended_snap);
                }
            }
            if let Some(app) = &app_clone {
                crate::session_trace::spawn_auto_session_cleanup(app);
            }
        });
        {
            let mut join_guard = state.active_engine_join.lock().await;
            *join_guard = Some((epoch, join));
        }

        let ready_outcome = tokio::select! {
            biased;
            res = ready_rx => match res {
                Ok(Ok(actual)) => Ok(actual),
                Ok(Err(err)) => Err(err),
                Err(_) => Err("SkyDive 会话握手中断。".to_owned()),
            },
            () = cancel.cancelled() => Err("SkyDive 开启已取消。".to_owned()),
        };
        match ready_outcome {
            Ok((real_actual, activity)) => {
                let Some(on_snap) = state.assistant_power.mark_started_with_capability(
                    epoch,
                    real_actual,
                    activity.as_ref().is_some_and(|rx| rx.borrow().microphone),
                ) else {
                    let superseded_or_stopped = state.assistant_power.current_epoch() != epoch;
                    cancel.cancel();
                    let _ = client
                        .request(power_off_request())
                        .await;
                    if superseded_or_stopped {
                        *user_cancelled = true;
                        state.assistant_power.wait_stop_settled().await;
                    }
                    return Ok(state.assistant_power.snapshot());
                };
                started.cancel();
                if let Some(app_handle) = app {
                    emit_assistant_snapshot(app_handle, state, &on_snap);
                }
                if let Some(activity) = activity {
                    tokio::spawn(follow_uplink_activity(
                        activity,
                        state.assistant_power.clone(),
                        epoch,
                        app.cloned(),
                        cancel.clone(),
                    ));
                }
                return Ok(on_snap);
            }
            Err(err_msg) => {
                let superseded_or_stopped = state.assistant_power.current_epoch() != epoch;
                cancel.cancel();
                let _ = client
                    .request(power_off_request())
                    .await;
                if superseded_or_stopped {
                    *user_cancelled = true;
                    state.assistant_power.wait_stop_settled().await;
                    return Ok(state.assistant_power.snapshot());
                }
                // Same-epoch failure: preserve the authoritative failure already recorded by
                // `mark_session_ended(epoch, Some(err))` instead of treating internal cleanup
                // token cancellation as a user stop or overwriting it with a generic string.
                let current_snap = state.assistant_power.snapshot();
                if current_snap.session_epoch == epoch
                    && current_snap.power == AssistantPowerState::Off
                    && current_snap.error.is_some()
                {
                    return Ok(current_snap);
                }
                if let Some(snap) = state.assistant_power.fail_start(epoch, err_msg) {
                    if let Some(app_handle) = app {
                        emit_assistant_snapshot(app_handle, state, &snap);
                    }
                    return Ok(snap);
                }
                if state.assistant_power.current_epoch() != epoch {
                    *user_cancelled = true;
                    state.assistant_power.wait_stop_settled().await;
                }
                return Ok(state.assistant_power.snapshot());
            }
        }
    }

    // BYOK (`chat`) actual activity reflects strictly the authoritative mounted daemon
    // capabilities (`daemon_speech_listening` & `daemon_watcher_running`) — never
    // inferred from config route strings.
    let actual = AssistantActualActivity {
        connected: true,
        capturing_mic: daemon_speech_listening
            && current_snap.mic_mode == kiki_dive_contract::MicMode::Continuous,
        capturing_system_audio: false,
        sharing_screen: false,
        wake_word_active: daemon_speech_listening
            && config.control.wake_enabled
            && !config.control.wake_words.is_empty(),
        watching_screen: daemon_watcher_running,
        in_flight_requests: 0,
        video: None,
        notices: Vec::new(),
    };

    let Some(mut on_snap) = state.assistant_power.mark_started_with_capability(
        epoch,
        actual,
        daemon_speech_listening,
    ) else {
        // Session was already stopped or superseded while starting: revoke daemon power
        // cleanly WITHOUT injecting a fake error banner into the settled snapshot (`63A §5.3`).
        *user_cancelled = true;
        let _ = client
            .request(power_off_request())
            .await;
        state.assistant_power.wait_stop_settled().await;
        return Ok(state.assistant_power.snapshot());
    };
    if let Some(ptr) = state.assistant_power.active_conversation_pointer() {
        let run_dir = absolute_config_dir(state).join("run");
        crate::session_trace::remember_in_memory_active_pointer(&run_dir, Some(&ptr));
        if let Err(err) =
            crate::session_trace::save_active_conversation_pointer(&run_dir, Some(&ptr))
        {
            tracing::warn!(error = %err, "failed to persist active conversation pointer on start");
        }
    }
    if daemon_speaking
        && let Some(speaking_snap) = state.assistant_power.set_daemon_speaking(true)
    {
        on_snap = speaking_snap;
        if let Some(app_handle) = app {
            app_handle.emit(DesktopEvent::DaemonSpeaking(true));
        }
    }
    // Following the service may have begun while the assistant was off, when its samples meant nothing.
    if let Some(gate) = state.shared_duplex_gate() {
        let sample = *gate.subscribe_telemetry().borrow();
        if state.assistant_power.daemon_speaking() != sample.speaking {
            let _ = state.assistant_power.set_daemon_speaking(sample.speaking);
            if let Some(app_handle) = app {
                app_handle.emit(DesktopEvent::DaemonSpeaking(sample.speaking));
            }
        }
        apply_daemon_chat_telemetry_sample(&state.assistant_power, app, epoch, sample);
        on_snap = state.assistant_power.snapshot();
    }
    started.cancel();
    if let Some(app_handle) = app {
        emit_assistant_snapshot(app_handle, state, &on_snap);
    }

    // Optional initial BYOK prompt: validate & run without dropping failure receipts
    // or ever returning a stale cached `On` snapshot when stopped/cancelled mid-flight.
    if let Some(prompt) = initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Err(msg) = brain_config(&config) {
            if let Some(err_snap) = state.assistant_power.set_error(epoch, Some(msg.clone())) {
                on_snap = err_snap;
                if let Some(app_handle) = app {
                    emit_assistant_snapshot(app_handle, state, &on_snap);
                }
                return Ok(on_snap);
            }
            state.assistant_power.wait_stop_settled().await;
            let mut settled = state.assistant_power.snapshot();
            if settled.error.is_none() {
                settled.error = Some(msg);
            }
            return Ok(settled);
        }
        let receipt = submit_capsule_task_with_app(
            state,
            app,
            prompt.to_owned(),
            Some("chat".to_owned()),
            None,
            None,
            Some(epoch),
        )
        .await;
        if state.assistant_power.current_epoch() != epoch
            || matches!(
                receipt.outcome,
                CapsuleTaskOutcome::Cancelled | CapsuleTaskOutcome::Superseded
            )
        {
            *user_cancelled = true;
            state.assistant_power.wait_stop_settled().await;
            return Ok(state.assistant_power.snapshot());
        }
        if !receipt.ok {
            let err_msg = receipt
                .error
                .unwrap_or_else(|| "发送初始指令失败。".to_owned());
            if let Some(err_snap) = state.assistant_power.set_error(epoch, Some(err_msg.clone())) {
                on_snap = err_snap;
                if let Some(app_handle) = app {
                    emit_assistant_snapshot(app_handle, state, &on_snap);
                }
            } else {
                *user_cancelled = true;
                state.assistant_power.wait_stop_settled().await;
                return Ok(state.assistant_power.snapshot());
            }
        } else {
            on_snap = state.assistant_power.snapshot();
        }
    }

    Ok(on_snap)
}

/// Turns the assistant on. `engine` is `chat` or `skydive`; the configured
/// default when absent. A failed start is in the snapshot's `error`.
pub async fn start_assistant_session(
    app: &DesktopApp,
    engine: Option<String>,
    initial_prompt: Option<String>,
) -> Result<AssistantSnapshot, String> {
    start_assistant_session_impl(app, Some(app), engine, initial_prompt).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{eventually, test_app};
    use kiki_dive_cli::skydive_audio::UplinkActivity;

    #[tokio::test]
    async fn w3c_uplink_activity_tracks_each_hot_source_across_config_saves() {
        let dir = tempfile::tempdir().unwrap();
        let (app, _) = test_app(dir.path());
        let power = &app.assistant_power;
        let mut config = kiki_dive_runtime::config::AppConfig::default();
        config.audio_input.mic_mode = Some(kiki_dive_contract::MicMode::Continuous);
        power.sync_preferences_from_config(&config, false);
        let (epoch, cancel, _) = power.begin_start(AssistantEngineKind::Skydive);
        power.sync_skydive_listener(epoch, true);
        let initial = power
            .mark_started_with_capability(epoch, Default::default(), false)
            .unwrap();
        assert!(initial.actual.capturing_mic);
        let (tx, activity) = tokio::sync::watch::channel(UplinkActivity::default());
        let task = tokio::spawn(follow_uplink_activity(
            activity,
            power.clone(),
            epoch,
            Some(app.clone()),
            cancel.clone(),
        ));
        tx.send(UplinkActivity {
            microphone: false,
            system: true,
        })
        .unwrap();
        eventually("ASR and system simultaneously", || {
            let actual = power.snapshot().actual;
            std::future::ready(actual.capturing_mic && actual.capturing_system_audio)
        })
        .await;
        let unloaded = power.sync_skydive_listener(epoch, false).unwrap();
        assert!(!unloaded.actual.capturing_mic && unloaded.actual.capturing_system_audio);
        for (microphone, system) in [
            (false, false),
            (false, true),
            (true, true),
            (true, false),
            (true, true),
            (false, true),
            (false, false),
        ] {
            tx.send(UplinkActivity { microphone, system }).unwrap();
            eventually("source activity reflected", || {
                let actual = power.snapshot().actual;
                std::future::ready((actual.capturing_mic, actual.capturing_system_audio) == (microphone, system))
            })
            .await;
            let saved = power.sync_preferences_from_config(&config, false);
            assert_eq!(
                (saved.actual.capturing_mic, saved.actual.capturing_system_audio),
                (microphone, system)
            );
        }
        let resumed = power.sync_skydive_listener(epoch, true).unwrap();
        assert!(resumed.actual.capturing_mic && !resumed.actual.capturing_system_audio);
        cancel.cancel();
        task.await.unwrap();
    }
}
