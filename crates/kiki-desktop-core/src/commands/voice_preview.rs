//! Playing a sample with the configured voice.

use std::{
    sync::{Arc, MutexGuard},
    time::Duration,
};

use cua_brain::catalog::SendUserMessageArgs;
use kiki_dive_contract::{
    DeliveryMode, DeliveryPatch, DeliverySeverity, EffectiveDelivery, RuntimeEvent, RuntimeEventPayload,
    RuntimeEventTopic, TtsBackendKind, TtsPatch,
};
#[cfg(not(feature = "voice-hub"))]
use kiki_dive_runtime::models::tts::build_tts_backend;
#[cfg(feature = "voice-hub")]
use kiki_dive_runtime::models::tts::build_tts_backend_with_voice_runtime;
use kiki_dive_runtime::{
    audio::{AudioBackend, AudioDuplexGate, AudioError, platform_audio},
    config::EnvFileStore,
    daemon::{
        DaemonIpc,
        ipc::{IpcRequest, IpcResponse, LocalIpcClient},
    },
    delivery::{
        AudioStage, AudioTerminalReason, DeliveryStore, DeliverySubmitPayload, DeliverySubmitRequest, RuntimeEventHub,
        UserMessageDeliveryService,
    },
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{CONTROL_IPC_TIMEOUT, DesktopAppState, query_daemon_status};

const VOICE_PREVIEW_DEADLINE: Duration = Duration::from_secs(30);

const SAMPLE: &str = "Kiki Dive 语音测试";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewVoiceReceipt {
    pub ok: bool,
    pub detail: Option<String>,
}

/// Plays a short sample, with `profile_id` and `output_device` instead of the
/// saved ones when given. Returns once it has been heard, failed or been stopped
/// by [`stop_voice_preview`]. A new preview stops the one before.
pub async fn preview_voice(
    state: &DesktopAppState,
    profile_id: Option<String>,
    output_device: Option<String>,
) -> PreviewVoiceReceipt {
    preview_voice_on(state, profile_id, output_device, platform_audio).await
}

/// [`preview_voice`] on the speakers that `open` opens.
pub(super) async fn preview_voice_on(
    state: &DesktopAppState,
    profile_id: Option<String>,
    output_device: Option<String>,
    open: impl FnOnce() -> Result<Arc<dyn AudioBackend>, AudioError>,
) -> PreviewVoiceReceipt {
    let given = |value: Option<String>| value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let cancel = CancellationToken::new();
    let previous = playing(state).replace(cancel.clone());
    if let Some(previous) = previous {
        previous.cancel();
    }
    let heard = play_sample(state, given(profile_id), given(output_device), &cancel, open).await;
    {
        let mut slot = playing(state);
        // Cancelled, it is no longer the one in the slot.
        if !cancel.is_cancelled() {
            *slot = None;
        }
    }
    match heard {
        Ok(Some(AudioTerminalReason::Completed)) => PreviewVoiceReceipt {
            ok: true,
            detail: Some("已播放试听短句。".to_owned()),
        },
        Ok(Some(AudioTerminalReason::Interrupted)) => PreviewVoiceReceipt {
            ok: true,
            detail: Some("已停止试听。".to_owned()),
        },
        Ok(Some(reason)) => preview_voice_failure(voice_terminal_message(&reason)),
        Ok(None) => preview_voice_failure("语音试听超时，请检查语音服务与本机声音输出设备。"),
        Err(err) => preview_voice_failure(&err),
    }
}

/// Stops the sample that is playing. Returns whether there was one.
pub fn stop_voice_preview(state: &DesktopAppState) -> bool {
    let Some(cancel) = playing(state).take() else {
        return false;
    };
    cancel.cancel();
    true
}

fn playing(state: &DesktopAppState) -> MutexGuard<'_, Option<CancellationToken>> {
    state.voice_preview_cancel.lock().unwrap_or_else(|e| e.into_inner())
}

/// How the sample ended; `None` when it never did.
async fn play_sample(
    state: &DesktopAppState,
    profile: Option<String>,
    output_device: Option<String>,
    cancel: &CancellationToken,
    open: impl FnOnce() -> Result<Arc<dyn AudioBackend>, AudioError>,
) -> Result<Option<AudioTerminalReason>, String> {
    let (mut config, _legacy, load_error) = state.load_config_checked();
    if let Some(err) = load_error {
        return Err(err);
    }
    let overrides = (profile.is_some() || output_device.is_some()).then(|| TtsPatch {
        profile,
        output_device,
        ..TtsPatch::default()
    });
    if let Some(overrides) = &overrides {
        let tts = config.delivery.tts.get_or_insert_with(Default::default);
        tts.profile = overrides.profile.clone().or(tts.profile.take());
        tts.output_device = overrides.output_device.clone().or(tts.output_device.take());
    }
    let effective = config
        .resolve_delivery(None, None, false)
        .map_err(|_| "语音播报配置未通过校验，请检查语音配置。")?
        .effective;
    if effective.tts.backend == TtsBackendKind::Disabled {
        return Err("当前尚未启用可用的语音播报后端，请先选择本机语音或兼容的语音服务。".to_owned());
    }
    let env_store = EnvFileStore::for_config_dir(&state.config_dir);
    #[cfg(feature = "voice-hub")]
    let (synthesizer, request) = build_tts_backend_with_voice_runtime(
        &config,
        &env_store,
        &effective,
        state.embedded_voice_runtime().as_ref(),
        kiki_dive_contract::voice_hub::VoiceScope::All,
    );
    #[cfg(not(feature = "voice-hub"))]
    let (synthesizer, request) = build_tts_backend(&config, &env_store, &effective);
    if request.backend == TtsBackendKind::Disabled {
        return Err("所选语音服务当前不可用，请检查该语音配置的接口地址。".to_owned());
    }
    let embedded = state.embedded_delivery_service();
    if embedded.is_none() && query_daemon_status(&state.ipc_endpoint).await.is_ok() {
        return play_on_external_service(state, config.local_only, overrides, cancel).await;
    }

    // The sample has a player of its own. The assistant's keeps its settings,
    // its messages and whether it is muted; they share only the microphone gate.
    let audio = open().map_err(|_| "无法访问本机音频输出设备，请检查系统声音设备。")?;
    let device = effective.tts.output_device.trim();
    let device = (!device.is_empty() && !device.eq_ignore_ascii_case("default")).then(|| device.to_owned());
    audio
        .set_output_device(device)
        .map_err(|_| "所选语音输出设备当前不可用，请在设置中重新选择。")?;
    let audio_input = config
        .resolve_audio_input(None, None, true)
        .map(|resolved| resolved.effective)
        .unwrap_or_default();
    let gate = match &embedded {
        Some(assistant) => {
            assistant.barge_in_all().await;
            Arc::clone(assistant.duplex_gate())
        }
        None => {
            let gate = AudioDuplexGate::new();
            gate.apply_config(&audio_input, true);
            gate
        }
    };
    let store = DeliveryStore::open_in_memory().map_err(|_| "无法初始化语音试听服务。")?;
    let player = UserMessageDeliveryService::new(
        store.clone(),
        RuntimeEventHub::default(),
        Some(audio),
        gate,
        Some(synthesizer),
        None,
        EffectiveDelivery {
            configured_mode: DeliveryMode::AudioOnly,
            mode: DeliveryMode::AudioOnly,
            ..effective
        },
        request,
    );
    player.set_duplex_timings(audio_input.duplex.gate_timeout_ms, audio_input.duplex.echo_tail_ms);
    let heard = play_with(&player, cancel).await;
    store.shutdown();
    heard
}

async fn play_with(
    player: &Arc<UserMessageDeliveryService>,
    cancel: &CancellationToken,
) -> Result<Option<AudioTerminalReason>, String> {
    let session_id = format!("voice-preview-{}", uuid::Uuid::new_v4());
    let mut events = player.event_hub().subscribe();
    let admitted = player
        .submit(DeliverySubmitRequest {
            session_id: session_id.clone(),
            task_id: "voice-preview".to_owned(),
            input_segment_id: "voice-preview".to_owned(),
            call_key: "voice-preview".to_owned(),
            payload: DeliverySubmitPayload::Message(SendUserMessageArgs {
                text: SAMPLE.to_owned(),
                continue_work: false,
                severity: DeliverySeverity::Normal,
            }),
        })
        .await
        .map_err(|_| "无法提交语音试听任务，请稍后重试。")?;
    let entry = admitted.id.parse::<u64>().unwrap_or(0);
    let deadline = tokio::time::sleep(VOICE_PREVIEW_DEADLINE);
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let heard = loop {
        let ended = player.tracked_snapshots().into_iter().find_map(|tracked| {
            match (tracked.session_id == session_id && tracked.id == entry, tracked.audio_stage) {
                (true, AudioStage::Terminal(reason)) => Some(reason),
                _ => None,
            }
        });
        if ended.is_some() {
            break ended;
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                player.barge_in(&session_id).await;
                break Some(AudioTerminalReason::Interrupted);
            }
            () = &mut deadline => break None,
            _ = tick.tick() => player.tick().await,
            event = events.recv() => match event {
                Ok(event) => {
                    if let Some(reason) = ending_of(&event, &session_id, entry) {
                        break Some(reason);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break None,
            }
        }
    };
    player.close_session(&session_id).await;
    Ok(heard)
}

fn ending_of(event: &RuntimeEvent, session_id: &str, entry: u64) -> Option<AudioTerminalReason> {
    match &event.payload {
        RuntimeEventPayload::DeliveryAudio { entry_id, reason }
            if event.session_id == session_id && *entry_id == entry =>
        {
            AudioTerminalReason::parse(reason)
        }
        _ => None,
    }
}

/// Has a service in another process play it: that one owns the speakers and
/// knows not to listen to itself.
async fn play_on_external_service(
    state: &DesktopAppState,
    local_only: bool,
    overrides: Option<TtsPatch>,
    cancel: &CancellationToken,
) -> Result<Option<AudioTerminalReason>, String> {
    if state.assistant_power.snapshot().speaker_muted {
        return Err("朗读已静音，取消静音后再试听。".to_owned());
    }
    let client = LocalIpcClient::new(state.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
    // The preview before this one puts back the settings first.
    let _borrowed = state.voice_preview_borrows.lock().await;
    if cancel.is_cancelled() {
        return Ok(Some(AudioTerminalReason::Interrupted));
    }
    let _ = client
        .request(IpcRequest::DeliveryInterrupt { session_id: None })
        .await;
    let applied = client
        .request(IpcRequest::DeliveryApplyConfig {
            channel: None,
            patch: Some(DeliveryPatch {
                mode: Some(DeliveryMode::AudioOnly),
                tts: overrides,
                ..DeliveryPatch::default()
            }),
            force_local_only: local_only,
        })
        .await;
    let heard = match applied {
        Ok(IpcResponse::Accepted | IpcResponse::DeliveryConfig(_)) => play_over_ipc(&client, cancel).await,
        // It would be heard in another voice than the one asked for.
        Ok(IpcResponse::Error { message, .. }) => Err(message),
        _ => Err("外置守护服务没有应用试听用的朗读设置。".to_owned()),
    };
    // Without a patch it goes back to what is saved. An answer that is an error, or
    // that never came, does not say that nothing was changed.
    let restored = client
        .request(IpcRequest::DeliveryApplyConfig {
            channel: None,
            patch: None,
            force_local_only: local_only,
        })
        .await;
    if !matches!(restored, Ok(IpcResponse::Accepted | IpcResponse::DeliveryConfig(_))) {
        tracing::warn!("the service may still speak with the settings of a preview");
    }
    heard
}

async fn play_over_ipc(
    client: &LocalIpcClient,
    cancel: &CancellationToken,
) -> Result<Option<AudioTerminalReason>, String> {
    let session_id = format!("voice-preview-{}", uuid::Uuid::new_v4());
    let mut events = client
        .subscribe_delivery_events(session_id.clone(), vec![RuntimeEventTopic::DeliveryAudio])
        .await
        .map_err(|_| "无法订阅外置守护服务的语音试听事件流。")?;
    let bound = client
        .request(IpcRequest::DeliveryBindSession {
            session_id: session_id.clone(),
            channel: None,
            is_root_session: true,
            allow_host_delivery: true,
        })
        .await;
    if !matches!(bound, Ok(IpcResponse::Accepted)) {
        return Err("外置守护服务拒绝了语音试听会话绑定。".to_owned());
    }
    let submitted = client
        .request(IpcRequest::DeliverySubmit {
            session_id: session_id.clone(),
            task_id: "voice-preview".to_owned(),
            input_segment_id: "voice-preview".to_owned(),
            call_key: "voice-preview".to_owned(),
            text: SAMPLE.to_owned(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await;
    let entry = match submitted {
        Ok(IpcResponse::DeliveryAccepted { id, .. }) => id.parse::<u64>().unwrap_or(0),
        Ok(IpcResponse::Error { message, .. }) => return Err(message),
        _ => return Err("外置守护服务拒绝了语音试听请求。".to_owned()),
    };
    let deadline = tokio::time::sleep(VOICE_PREVIEW_DEADLINE);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = client
                    .request(IpcRequest::DeliveryInterrupt { session_id: Some(session_id) })
                    .await;
                return Ok(Some(AudioTerminalReason::Interrupted));
            }
            () = &mut deadline => return Ok(None),
            event = events.recv() => match event {
                Some(event) => {
                    if let Some(reason) = ending_of(&event, &session_id, entry) {
                        return Ok(Some(reason));
                    }
                }
                None => return Ok(None),
            }
        }
    }
}

fn preview_voice_failure(detail: &str) -> PreviewVoiceReceipt {
    PreviewVoiceReceipt {
        ok: false,
        detail: Some(detail.to_owned()),
    }
}

fn voice_terminal_message(reason: &AudioTerminalReason) -> &'static str {
    match reason {
        AudioTerminalReason::Completed => "已播放试听短句。",
        AudioTerminalReason::Disabled => "当前未启用语音播放，请先配置可用的语音后端。",
        AudioTerminalReason::Superseded => "试听被新的语音任务取代，请重试。",
        AudioTerminalReason::Expired => "试听请求已过期，请重试。",
        AudioTerminalReason::StartDeadlineExceeded => "语音服务未在限定时间内开始播放，请稍后重试。",
        AudioTerminalReason::FirstPcmTimeout => "语音服务未返回音频数据，请检查语音服务配置。",
        AudioTerminalReason::StreamIdleTimeout => "语音服务返回的音频流中途停滞，请稍后重试。",
        AudioTerminalReason::MaxAudioExceeded => "试听音频长度超出限制，请缩短试听文本。",
        AudioTerminalReason::EmptyOrSilent => "语音服务返回的音频为空或静音，请检查语音配置。",
        AudioTerminalReason::GateDenied => "当前正在收音，已跳过语音试听。",
        AudioTerminalReason::DeviceUnavailable => "所选语音输出设备当前不可用，请在设置中重新选择。",
        AudioTerminalReason::SynthesisFailed => "语音合成失败，请检查语音服务地址与凭据。",
        AudioTerminalReason::Interrupted => "语音试听被中断，请重试。",
        AudioTerminalReason::SessionClosed => "语音试听会话已结束，请重试。",
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use kiki_dive_runtime::config::AppConfig;

    use super::*;
    use crate::{
        commands::notify_live_runtime_controls,
        test_support::{TestDaemon, TestHttpServer, offline_pipe, save_app_config_core, test_app},
    };

    /// Reads aloud through the speech service at `url`.
    fn speaks_through(url: &str) -> AppConfig {
        let mut config = AppConfig::default();
        config.tts_profiles.insert(
            "sample".to_owned(),
            kiki_dive_contract::TtsProfileConfig {
                backend: TtsBackendKind::OpenAiCompatible,
                endpoint: Some(url.to_owned()),
                ..Default::default()
            },
        );
        config.delivery.mode = Some(DeliveryMode::AsyncTextFirst);
        config.delivery.tts = Some(TtsPatch {
            backend: Some(TtsBackendKind::OpenAiCompatible),
            profile: Some("sample".to_owned()),
            ..Default::default()
        });
        config
    }

    #[tokio::test]
    async fn a_preview_leaves_the_assistants_voice_as_it_was() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let speech = TestHttpServer::start(500, "{}");
        save_app_config_core(&app, &speaks_through(&speech.url)).expect("save");
        app.simulated_service.store(true, std::sync::atomic::Ordering::Relaxed);
        app.ensure_embedded_daemon(None).await.expect("service");
        let assistant = app.embedded_delivery_service().expect("delivery");
        let before = assistant.effective_config();
        assistant.set_speech_muted(true);

        let receipt = preview_voice(&app, None, None).await;

        assert!(!receipt.ok, "{receipt:?}");
        assert!(assistant.is_speech_muted());
        assistant.set_speech_muted(false);
        assert_eq!(assistant.effective_config(), before);
        app.shutdown_embedded_daemon_async().await;
    }

    #[tokio::test]
    async fn a_preview_can_be_stopped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        assert!(!stop_voice_preview(&app));
        // Accepts and never answers.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", silent.local_addr().expect("address"));
        save_app_config_core(&app, &speaks_through(&url)).expect("save");
        let sampling = app.clone();
        let sample = tokio::spawn(async move { preview_voice(&sampling, None, None).await });
        let _asked = tokio::time::timeout(Duration::from_secs(10), silent.accept())
            .await
            .expect("the sample is asked for")
            .expect("accept");

        assert!(stop_voice_preview(&app));

        let receipt = tokio::time::timeout(Duration::from_secs(5), sample).await.expect("at once").expect("receipt");
        assert_eq!(receipt.detail.as_deref(), Some("已停止试听。"));
        assert!(!stop_voice_preview(&app));
    }

    #[tokio::test]
    async fn a_preview_on_another_service_puts_its_voice_back() {
        let daemon = TestDaemon::start(true).await;
        let speech = TestHttpServer::start(500, "{}");
        let dir = daemon.config_dir();
        let mut state = DesktopAppState::with_config_dir(dir);
        state.ipc_endpoint = daemon.endpoint.clone();
        save_app_config_core(&state, &speaks_through(&speech.url)).expect("save");
        let missing = notify_live_runtime_controls(daemon.endpoint.clone(), false).await;
        let voice = || daemon.server.delivery_service().expect("delivery").effective_config();
        let before = voice();
        assert_eq!(before.configured_mode, DeliveryMode::AsyncTextFirst, "{missing:?}");

        let failed = preview_voice(&state, None, Some("耳机".to_owned())).await;
        assert!(!failed.ok, "{failed:?}");
        assert_eq!(voice(), before);

        // So does one that the next takes over from.
        let first = preview_voice(&state, None, Some("耳机".to_owned()));
        let second = preview_voice(&state, None, Some("音箱".to_owned()));
        tokio::join!(first, second);
        assert_eq!(voice(), before);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn preview_voice_plays_locally_even_when_resident_daemon_is_offline() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        state.ipc_endpoint = offline_pipe("voice");
        let offline = preview_voice(&state, None, Some("default".to_owned())).await;
        assert!(!offline.ok, "disabled TTS must not report ok: true");
        let detail = offline.detail.unwrap_or_default();
        assert!(
            detail.contains("当前尚未启用可用的语音播报后端"),
            "direct local preview must evaluate local TTS config without daemon: {detail}"
        );
        assert!(
            !detail.contains("未连接到本地守护服务"),
            "preview must not fail because the resident daemon is offline: {detail}"
        );
    }

    #[tokio::test]
    async fn r2_preview_voice_online_external_and_embedded_wake_without_latching_stopped() {
        use kiki_dive_contract::EffectiveDelivery;
        use kiki_dive_runtime::control::{ControlConfig, ControlHandle, ControlRuntime};
        use kiki_dive_runtime::daemon::{DaemonServer, spawn_ipc_server};
        use kiki_dive_runtime::delivery::{DeliverySubmitPayload, DeliverySubmitRequest};
        use divekit_desktop::desktop::{DesktopBackend, FakeDesktop};
        use kiki_dive_runtime::models::tts::{DisabledSynthesizer, TtsSynthesisRequest};
        use kiki_dive_runtime::overlay::NoopOverlay;
        use kiki_dive_runtime::telemetry::JsonlLedger;

        // 1. External daemon path: failing playback MUST return ok=false (never fake Completed
        //    from DeliveryAccepted), MUST wake promptly via DeliveryAudio event (<5s), and MUST
        //    NOT latch global `stopped` so subsequent DeliverySubmit still succeeds!
        let tmp = tempfile::tempdir().expect("tempdir");
        let ext_pipe = offline_pipe("r2-gap04-ext-preview");
        let mut ext_state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        ext_state.ipc_endpoint = ext_pipe.clone();

        let app = AppConfig::default();
        let env_store = EnvFileStore::new(tmp.path());
        let models = kiki_dive_runtime::models::routing::build_models_for_app(&app, &env_store).unwrap();
        let desktop: Arc<dyn DesktopBackend> = Arc::new(FakeDesktop::new());
        let overlay: Arc<dyn kiki_dive_runtime::overlay::Overlay> = Arc::new(NoopOverlay::new());
        let control = ControlHandle::start_with_runtime(
            ControlConfig::from(&app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .expect("control");
        let config_path = tmp.path().join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME);
        fs::write(&config_path, "").unwrap();
        let ledger = Arc::new(JsonlLedger::new(tmp.path().join("ledger")).unwrap());

        let mut cfg = EffectiveDelivery::default();
        cfg.mode = DeliveryMode::AudioOnly;
        let ext_delivery = UserMessageDeliveryService::new(
            DeliveryStore::open_in_memory().expect("store"),
            RuntimeEventHub::default(),
            None,
            AudioDuplexGate::new(),
            Some(Arc::new(DisabledSynthesizer)),
            None,
            cfg,
            TtsSynthesisRequest::default(),
        );
        let tick_svc = Arc::clone(&ext_delivery);
        let tick_task = tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(20));
            loop {
                iv.tick().await;
                tick_svc.tick().await;
            }
        });
        let server = DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            &app,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("daemon server")
        .with_delivery(Arc::clone(&ext_delivery));
        let ipc_handle = spawn_ipc_server(ext_pipe.clone(), server).expect("spawn ext ipc");

        let started = std::time::Instant::now();
        let receipt = preview_voice(&ext_state, None, None).await;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "external preview must wake immediately on DeliveryAudio event instead of timing out"
        );
        assert!(
            !receipt.ok,
            "external preview with failed playback must NOT synthesize fake Completed ok=true: {receipt:?}"
        );

        // Subsequent normal delivery on the same daemon must still be accepted (not closed/stopped!).
        let client = LocalIpcClient::new(ext_pipe.clone()).with_timeout(Duration::from_secs(2));
        let bind_after = client
            .request(IpcRequest::DeliveryBindSession {
                session_id: "post-preview-session".into(),
                channel: None,
                is_root_session: true,
                allow_host_delivery: true,
            })
            .await
            .expect("bind post-preview");
        assert!(matches!(bind_after, IpcResponse::Accepted));
        let submit_after = client
            .request(IpcRequest::DeliverySubmit {
                session_id: "post-preview-session".into(),
                task_id: "t-after".into(),
                input_segment_id: "seg-after".into(),
                call_key: "k-after".into(),
                text: "试听之后的正常回复".into(),
                continue_work: false,
                severity: DeliverySeverity::Normal,
            })
            .await
            .expect("submit post-preview");
        assert!(
            matches!(submit_after, IpcResponse::DeliveryAccepted { .. }),
            "delivery service must NOT be latched stopped/closed after preview: {submit_after:?}"
        );

        // Also verify immediate DeliveryAudio terminal wakeup on barge_in_all without latching stopped:
        let ok_service = UserMessageDeliveryService::new(
            DeliveryStore::open_in_memory().expect("store"),
            RuntimeEventHub::default(),
            None,
            AudioDuplexGate::new(),
            Some(Arc::new(DisabledSynthesizer)),
            None,
            EffectiveDelivery::default(),
            TtsSynthesisRequest::default(),
        );
        let mut ev_rx = ok_service.event_hub().subscribe();
        ok_service
            .submit(DeliverySubmitRequest {
                session_id: "s-inst".into(),
                task_id: "t-inst".into(),
                input_segment_id: "seg-inst".into(),
                call_key: "k-inst".into(),
                payload: DeliverySubmitPayload::Message(SendUserMessageArgs {
                    text: "瞬时试听".into(),
                    continue_work: false,
                    severity: DeliverySeverity::Normal,
                }),
            })
            .await
            .expect("submit instant");
        let mut saw_audio_terminal = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(ev)) =
                tokio::time::timeout(Duration::from_millis(200), ev_rx.recv()).await
                && matches!(
                    ev.payload,
                    kiki_dive_contract::RuntimeEventPayload::DeliveryAudio { .. }
                )
            {
                saw_audio_terminal = true;
                break;
            }
        }
        assert!(
            saw_audio_terminal,
            "expected immediate DeliveryAudio terminal event"
        );

        tick_task.abort();
        ipc_handle.abort();
    }
}
