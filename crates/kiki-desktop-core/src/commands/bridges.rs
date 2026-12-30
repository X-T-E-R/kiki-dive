//! What flows from the service to the assistant: hotkeys, audio telemetry and
//! finished speech.

use std::{sync::Arc, time::Duration};

use kiki_dive_runtime::{
    audio::AudioDuplexGate,
    control::GlobalHotkeyEvent,
    daemon::{
        DaemonIpc,
        ipc::{IpcRequest, IpcResponse, LocalIpcClient},
    },
};
#[cfg(feature = "voice-hub")]
use futures::{StreamExt, stream::BoxStream};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{
    ActiveEngineChannel, ControlActionReceipt, DAEMON_PROBE_TIMEOUT, DesktopAppState, Submission, apply_ptt_hotkey,
    emit_assistant_snapshot, summon_capsule, surface_action_error, trigger_estop,
};
#[cfg(feature = "voice-hub")]
use super::{
    CapsuleTaskOutcome, Service, current_turn, follow, from_broadcast, from_ipc, submit_capsule_task_with_source,
};
use crate::{
    assistant_power::{AssistantEngineKind, AssistantPowerController, AssistantPowerState},
    host::DesktopApp,
};

pub(super) async fn dispatch_global_hotkey(app: &DesktopApp, event: GlobalHotkeyEvent) {
    let result = match event {
        GlobalHotkeyEvent::Summon => summon_capsule(app).await.map(|_| ()),
        // `Alt+T` (`GlobalHotkeyEvent::Takeover`) is handled exclusively by `resident_daemon`
        // as the single authoritative symmetric toggle; avoid duplicate Pause/Resume dispatch.
        GlobalHotkeyEvent::Takeover => Ok(()),
        GlobalHotkeyEvent::PttPressed => {
            apply_ptt_hotkey(app, true).await;
            Ok(())
        }
        GlobalHotkeyEvent::PttReleased => {
            apply_ptt_hotkey(app, false).await;
            Ok(())
        }
        GlobalHotkeyEvent::Estop => trigger_estop(app).await.and_then(undelivered),
    };
    if let Err(err) = result {
        surface_action_error(app, &err);
    }
}

/// A control action nobody received is a failure to the user.
pub(crate) fn undelivered(receipt: ControlActionReceipt) -> Result<(), String> {
    if receipt.delivered {
        Ok(())
    } else {
        Err(receipt.detail)
    }
}

pub(super) fn apply_duplex_telemetry_sample(
    power: &AssistantPowerController,
    app: Option<&DesktopApp>,
    epoch: u64,
    tel: kiki_dive_runtime::audio::AudioDuplexTelemetry,
    sync_ptt: bool,
) {
    apply_duplex_telemetry_fields(power, app, epoch, tel, sync_ptt, true);
}

pub(super) fn apply_daemon_chat_telemetry_sample(
    power: &AssistantPowerController,
    app: Option<&DesktopApp>,
    epoch: u64,
    tel: kiki_dive_runtime::audio::AudioDuplexTelemetry,
) {
    apply_duplex_telemetry_fields(power, app, epoch, tel, true, false);
}

fn apply_duplex_telemetry_fields(
    power: &AssistantPowerController,
    app: Option<&DesktopApp>,
    epoch: u64,
    tel: kiki_dive_runtime::audio::AudioDuplexTelemetry,
    sync_ptt: bool,
    sync_engine_speaking: bool,
) {
    if sync_ptt {
        let snap = power.snapshot();
        if snap.session_epoch == epoch
            && snap.power == AssistantPowerState::On
            && snap.mic_mode == kiki_dive_contract::MicMode::Ptt
            && snap.ptt_pressed != tel.ptt_active
        {
            let ptt_snap = power.set_ptt_pressed(tel.ptt_active);
            if let Some(app_handle) = app {
                let st = app_handle.state();
                emit_assistant_snapshot(app_handle, &st, &ptt_snap);
            }
        }
    }
    if sync_engine_speaking
        && let Some(snap) = power.set_speaking(epoch, tel.speaking)
        && let Some(app_handle) = app
    {
        let st = app_handle.state();
        emit_assistant_snapshot(app_handle, &st, &snap);
    }
    if let Some(level_snap) = power.set_audio_level(epoch, tel.capture_level)
        && let Some(app_handle) = app
    {
        let st = app_handle.state();
        emit_assistant_snapshot(app_handle, &st, &level_snap);
    }
}

/// Decision produced by `DesktopAppState::route_voice_speech_final_async` so the speech-final
/// bridge loop never synchronously awaits a whole Chat turn (`B0-1`).
#[derive(Debug, Clone)]
pub enum VoiceSpeechRouteAction {
    /// Delivered synchronously into an already-active Chat or SkyDive session channel.
    DeliveredActive,
    /// Chat is powered On and idle: caller must spawn this initial Chat turn asynchronously so
    /// the bridge loop stays free to deliver follow-up utterances into the same active session.
    StartChatFirstTurn {
        prompt: String,
        ready: Arc<CancellationToken>,
    },
    /// Ignored (empty, power Off, mismatched scope, cancelled session, or duplicate utterance).
    Ignored,
}

/// Minimal host boundary shared by the running app (`DesktopApp`) and headless tests
/// (`Arc<DesktopAppState>`) so both execute the exact same speech-final subscription and
/// non-blocking Chat turn dispatch loop (`B0-1`).
#[cfg(feature = "voice-hub")]
#[derive(Clone)]
pub enum VoiceSpeechBridgeHost {
    App(DesktopApp),
    Headless(Arc<DesktopAppState>),
}

#[cfg(feature = "voice-hub")]
impl VoiceSpeechBridgeHost {
    fn state(&self) -> &DesktopAppState {
        match self {
            Self::App(app) => app,
            Self::Headless(state) => state,
        }
    }

    fn app(&self) -> Option<&DesktopApp> {
        match self {
            Self::App(app) => Some(app),
            Self::Headless(_) => None,
        }
    }

    fn spawn_chat_first_turn(&self, utterance_id: String, prompt: String, ready: Arc<CancellationToken>) {
        let host = self.clone();
        let expected_epoch = Some(self.state().assistant_power.current_epoch());
        tokio::spawn(async move {
            let receipt = submit_capsule_task_with_source(
                host.state(),
                host.app(),
                prompt,
                Some("chat".to_owned()),
                None,
                Some(utterance_id.clone()),
                expected_epoch,
                kiki_dive_cli::brain_run::InputSource::VoiceAsr,
            )
            .await;
            // A turn shows its own failure. Nobody reads the receipt of one that
            // could not even begin.
            if receipt.outcome == CapsuleTaskOutcome::Failed
                && !current_turn(host.state()).is_some_and(|turn| turn.has_input(&utterance_id))
                && let (Some(app), Some(error)) = (host.app(), receipt.error)
            {
                surface_action_error(app, &error);
            }
            host.state().clear_voice_chat_first_turn_pending(&ready);
        });
    }
}

/// Single authoritative speech-final bridge loop shared by production (`VoiceSpeechBridgeHost::App`)
/// and headless tests (`VoiceSpeechBridgeHost::Headless`).
#[cfg(feature = "voice-hub")]
pub fn spawn_voice_speech_final_bridge_with_host(
    host: VoiceSpeechBridgeHost,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let started = CancellationToken::new();
    started.cancel();
    bridge_speech_finals(host, cancel, started)
}

/// What is said before `started` waits for it, in order.
#[cfg(feature = "voice-hub")]
fn bridge_speech_finals(
    host: VoiceSpeechBridgeHost,
    cancel: CancellationToken,
    started: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(follow(
        host.state().service_source(),
        cancel.clone(),
        speech_finals,
        move |(daemon_epoch, scope, utterance_id, text)| {
            let (host, cancel, started) = (host.clone(), cancel.clone(), started.clone());
            async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    () = started.cancelled() => {}
                }
                let action = host
                    .state()
                    .route_voice_speech(host.app(), daemon_epoch, scope, &utterance_id, &text)
                    .await;
                if let VoiceSpeechRouteAction::StartChatFirstTurn { prompt, ready } = action {
                    host.spawn_chat_first_turn(utterance_id, prompt, ready);
                }
            }
        },
    ))
}

/// A finished utterance: the service's session, who it is for, its id, the text.
#[cfg(feature = "voice-hub")]
type SpeechFinal = (u64, kiki_dive_contract::voice_hub::VoiceScope, String, String);

#[cfg(feature = "voice-hub")]
async fn speech_finals(service: Service) -> Option<BoxStream<'static, SpeechFinal>> {
    match service {
        Service::Embedded(server) => Some(
            from_broadcast(server.voice_runtime()?.subscribe_speech_final())
                .map(|msg| (msg.session_epoch, msg.scope, msg.utterance_id, msg.text))
                .boxed(),
        ),
        Service::External(client) => from_ipc(client.subscribe_voice_speech().await),
    }
}

#[cfg(feature = "voice-hub")]
pub(super) fn spawn_voice_speech_final_bridge(app: DesktopApp, cancel: CancellationToken, started: CancellationToken) {
    let _ = bridge_speech_finals(VoiceSpeechBridgeHost::App(app), cancel, started);
}

#[cfg(not(feature = "voice-hub"))]
pub(super) fn spawn_voice_speech_final_bridge(
    _app: DesktopApp,
    _cancel: CancellationToken,
    _started: CancellationToken,
) {
}

pub(super) fn spawn_duplex_telemetry_bridge(
    gate: Arc<AudioDuplexGate>,
    power: Arc<AssistantPowerController>,
    app: Option<DesktopApp>,
    epoch: u64,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let mut rx = gate.subscribe_telemetry();
        loop {
            let tel = *rx.borrow_and_update();
            let sync_ptt = power.snapshot().engine == AssistantEngineKind::Chat;
            apply_duplex_telemetry_sample(&power, app.as_ref(), epoch, tel, sync_ptt);
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// What becomes of an utterance given to a running engine.
enum SpokenAnswer {
    Chat(oneshot::Receiver<Result<kiki_dive_cli::brain_run::BrainRunResult, String>>),
    Skydive(oneshot::Receiver<Result<(), String>>),
}

/// Gives an utterance to a running engine; `None` when it is no longer there.
fn say_to_engine(channel: ActiveEngineChannel, utterance_id: &str, text: &str) -> Option<SpokenAnswer> {
    match channel {
        ActiveEngineChannel::Skydive { text_tx, .. } => {
            let (reply, answer) = oneshot::channel();
            text_tx
                .send(cua_brain::skydive::UserTextFollowUp {
                    text: text.to_owned(),
                    submission_id: utterance_id.to_owned(),
                    reply,
                })
                .ok()?;
            Some(SpokenAnswer::Skydive(answer))
        }
        ActiveEngineChannel::Chat(tx) => {
            let (reply, answer) = oneshot::channel();
            tx.send(kiki_dive_cli::brain_run::ChatFollowUpRequest::voice_asr(
                text.to_owned(),
                kiki_dive_cli::brain_run::ChatInputMode::Steer,
                reply,
            ))
            .ok()?;
            Some(SpokenAnswer::Chat(answer))
        }
    }
}

impl DesktopAppState {
    fn clear_voice_chat_first_turn_pending(&self, token: &Arc<CancellationToken>) {
        let mut guard = self
            .voice_chat_first_turn_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|existing| Arc::ptr_eq(existing, token)) {
            guard.take();
        }
        token.cancel();
    }

    /// Non-blocking single production router for finalized voice speech (`B0-1`):
    /// - Delivers immediately into an active Chat/SkyDive session channel (`DeliveredActive`);
    /// - If a Chat first turn was just spawned and has not yet fired `on_session_ready`, waits
    ///   boundedly for session registration so an immediate follow-up lands on that same session;
    /// - When Chat is On and idle, returns `StartChatFirstTurn` so the bridge spawns the turn
    ///   asynchronously without blocking subsequent utterances on the bridge loop.
    pub async fn route_voice_speech_final_async(
        &self,
        daemon_epoch: u64,
        scope: kiki_dive_contract::voice_hub::VoiceScope,
        utterance_id: &str,
        text: &str,
    ) -> VoiceSpeechRouteAction {
        self.route_voice_speech(None, daemon_epoch, scope, utterance_id, text).await
    }

    async fn route_voice_speech(
        &self,
        app: Option<&DesktopApp>,
        daemon_epoch: u64,
        scope: kiki_dive_contract::voice_hub::VoiceScope,
        utterance_id: &str,
        text: &str,
    ) -> VoiceSpeechRouteAction {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return VoiceSpeechRouteAction::Ignored;
        }
        let power_snap = self.assistant_power.snapshot();
        if power_snap.power != AssistantPowerState::On {
            return VoiceSpeechRouteAction::Ignored;
        }
        let scope_matches = match power_snap.engine {
            AssistantEngineKind::Skydive => matches!(
                scope,
                kiki_dive_contract::voice_hub::VoiceScope::Skydive
                    | kiki_dive_contract::voice_hub::VoiceScope::All
            ),
            AssistantEngineKind::Chat => matches!(
                scope,
                kiki_dive_contract::voice_hub::VoiceScope::Chat
                    | kiki_dive_contract::voice_hub::VoiceScope::All
            ),
        };
        if !scope_matches {
            return VoiceSpeechRouteAction::Ignored;
        }
        if power_snap.engine == AssistantEngineKind::Chat && self.active_session().is_none() {
            let pending = self
                .voice_chat_first_turn_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(ready_tok) = pending {
                let _ = tokio::time::timeout(Duration::from_secs(2), ready_tok.cancelled()).await;
            }
        }
        if let Some(active) = self.active_session()
            && active.session_epoch == power_snap.session_epoch
            && !active.cancel.is_cancelled()
        {
            let active_matches = match active.engine.as_str() {
                "skydive" => power_snap.engine == AssistantEngineKind::Skydive,
                "chat" => power_snap.engine == AssistantEngineKind::Chat,
                _ => false,
            };
            if !active_matches {
                return VoiceSpeechRouteAction::Ignored;
            }
            if self.heard_before(active.session_epoch, daemon_epoch, utterance_id) {
                return VoiceSpeechRouteAction::Ignored;
            }
            if let Some(answer) = say_to_engine(active.channel, utterance_id, trimmed) {
                self.record_voice_speech_utterance(active.session_epoch, daemon_epoch, utterance_id);
                self.turn_requested(app, utterance_id, active.session_epoch, power_snap.engine, trimmed, true);
                self.watch_spoken_input(app, utterance_id, active.session_epoch, answer);
                return VoiceSpeechRouteAction::DeliveredActive;
            }
            // The turn ended while the user was still speaking. A new one takes it.
        }
        if power_snap.engine == AssistantEngineKind::Chat {
            if !self.record_voice_speech_utterance(
                power_snap.session_epoch,
                daemon_epoch,
                utterance_id,
            ) {
                return VoiceSpeechRouteAction::Ignored;
            }
            let ready = Arc::new(CancellationToken::new());
            *self
                .voice_chat_first_turn_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&ready));
            return VoiceSpeechRouteAction::StartChatFirstTurn {
                prompt: trimmed.to_owned(),
                ready,
            };
        }
        VoiceSpeechRouteAction::Ignored
    }

    fn heard_before(&self, session_epoch: u64, daemon_epoch: u64, utterance_id: &str) -> bool {
        self.voice_speech_dedupe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(session, daemon, id)| (*session, *daemon) == (session_epoch, daemon_epoch) && id == utterance_id)
    }

    /// Returns whether this is the first time.
    fn record_voice_speech_utterance(&self, session_epoch: u64, daemon_epoch: u64, utterance_id: &str) -> bool {
        if self.heard_before(session_epoch, daemon_epoch, utterance_id) {
            return false;
        }
        let mut heard = self.voice_speech_dedupe.lock().unwrap_or_else(|e| e.into_inner());
        heard.push_back((session_epoch, daemon_epoch, utterance_id.to_owned()));
        while heard.len() > 64 {
            heard.pop_front();
        }
        true
    }

    /// Reports it when the engine does not take what the user said. Nobody else
    /// waits for the answer.
    fn watch_spoken_input(&self, app: Option<&DesktopApp>, utterance_id: &str, epoch: u64, answer: SpokenAnswer) {
        let Some(app) = app.cloned() else {
            return;
        };
        let id = utterance_id.to_owned();
        tokio::spawn(async move {
            let answer = match answer {
                SpokenAnswer::Chat(answer) => answer.await.map(|result| result.map(Some)),
                SpokenAnswer::Skydive(answer) => answer.await.map(|taken| taken.map(|()| None)),
            };
            let power = app.assistant_power.snapshot();
            if power.session_epoch != epoch {
                return;
            }
            let error = match answer {
                Ok(Ok(Some(result))) => {
                    let receipt = Submission::new(&app, id.clone(), &power).returned(result);
                    return app.turn_answered(Some(&app), &id, &receipt);
                }
                Ok(Ok(None)) => None,
                Ok(Err(err)) => Some(err),
                Err(_) => Some("活动对话会话已中断。".to_owned()),
            };
            app.turn_input_answered(Some(&app), &id, error);
        });
    }

    pub fn sync_active_skydive_mic_route(&self, speech_text: bool) {
        if let Some(active) = self.active_session()
            && let ActiveEngineChannel::Skydive {
                audio_gate: Some(gate),
                ..
            } = active.channel
        {
            gate.set_mic_route_speech_text(speech_text);
        }
    }

    pub(super) async fn sync_external_daemon_power_state(&self, app: Option<&DesktopApp>) {
        let client =
            LocalIpcClient::new(self.ipc_endpoint.clone()).with_timeout(DAEMON_PROBE_TIMEOUT);
        if let Ok(IpcResponse::AssistantPowerState {
            active,
            watcher_running,
            speech_listening,
            speaking,
            active_jobs,
            ..
        }) = client.request(IpcRequest::GetAssistantPower).await
        {
            let (ptt_active, capture_level, gate_speaking) = match client
                .request(IpcRequest::AudioGetGateState)
                .await
            {
                Ok(IpcResponse::AudioGateState {
                    ptt_active,
                    capture_level,
                    speaking,
                    ..
                }) => (ptt_active, capture_level, speaking),
                _ => (false, 0.0, false),
            };
            if let Some(synced) = self.assistant_power.sync_external_daemon_power(
                active,
                speech_listening,
                watcher_running,
                active_jobs,
                speaking || gate_speaking,
                ptt_active,
                capture_level,
            ) && let Some(app_handle) = app
            {
                emit_assistant_snapshot(app_handle, self, &synced);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use kiki_dive_contract::voice_hub::VoiceScope;

    use super::*;
    use crate::{
        commands::{ActiveEngineSession, TurnOutcome},
        host::DesktopEvent,
        test_support::{next_event, test_app},
    };
    #[cfg(feature = "voice-hub")]
    use crate::{
        commands::EmbeddedDaemonHandle,
        test_support::{eventually, offline_pipe, simulated_service},
    };
    #[cfg(feature = "voice-hub")]
    use kiki_dive_runtime::config::AppConfig;

    fn listen_with(app: &DesktopApp, engine: AssistantEngineKind, channel: ActiveEngineChannel) {
        let (epoch, cancel, _) = app.assistant_power.begin_start(engine);
        app.assistant_power.mark_started(epoch, Default::default()).expect("on");
        *app.active_engine_session.lock().expect("slot") = Some(ActiveEngineSession {
            session_id: "live".to_owned(),
            engine: engine.as_str().to_owned(),
            session_epoch: epoch,
            cancel,
            channel,
        });
    }

    #[tokio::test]
    async fn an_utterance_the_engine_refuses_is_shown_as_failed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let (text_tx, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let channel = ActiveEngineChannel::Skydive {
            text_tx,
            overlay: None,
            audio_gate: None,
            audio_uplink: None,
        };
        listen_with(&app, AssistantEngineKind::Skydive, channel);
        let mut events = app.subscribe();

        let action = app
            .route_voice_speech(Some(&app), 1, VoiceScope::Skydive, "u-1", "打开设置")
            .await;
        assert!(matches!(action, VoiceSpeechRouteAction::DeliveredActive));
        let request = heard.recv().await.expect("the engine hears it");
        request.reply.send(Err("断网".to_owned())).expect("somebody waits");

        let failed = next_event(&mut events, "the failed turn", |event| match event {
            DesktopEvent::Turn(Some(turn)) if !turn.is_running() => Some(turn),
            _ => None,
        })
        .await;
        assert_eq!(failed.inputs[0].text, "打开设置");
        assert!(failed.inputs[0].spoken);
        assert_eq!(
            failed.outcome,
            Some(TurnOutcome::Failed {
                message: "断网".to_owned()
            })
        );
        assert_eq!(current_turn(&app), Some(failed));
    }

    #[cfg(feature = "voice-hub")]
    #[tokio::test]
    async fn what_is_said_while_skydive_connects_is_delivered_once_it_is_on() {
        use kiki_dive_contract::voice_hub::VoiceHostKind;
        use kiki_dive_runtime::models::voice::VoiceRuntime;

        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let voice = VoiceRuntime::new_with_power(
            dir.path().to_path_buf(),
            &AppConfig::default().voice,
            VoiceHostKind::Embedded,
            true,
        );
        let server = simulated_service(
            dir.path().join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME),
            AppConfig::default(),
            false,
        )
            .await
            .with_voice_runtime(Arc::clone(&voice));
        let endpoint = offline_pipe("speech-while-connecting");
        *app.embedded_daemon.lock().await = Some(EmbeddedDaemonHandle {
            server: server.clone(),
            cancel: server.cancellation_token(),
            ipc_endpoint: endpoint.clone(),
            join_handle: kiki_dive_runtime::daemon::spawn_ipc_server(endpoint, server.clone()).expect("ipc"),
        });
        let say = |id: &str, text: &str| {
            voice
                .publish_speech_final(Some(VoiceScope::Skydive), Some(id.to_owned()), text.to_owned())
                .expect("said")
        };
        let (text_tx, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let live = |epoch, cancel| ActiveEngineSession {
            session_id: "live".to_owned(),
            engine: "skydive".to_owned(),
            session_epoch: epoch,
            cancel,
            channel: ActiveEngineChannel::Skydive {
                text_tx: text_tx.clone(),
                overlay: None,
                audio_gate: None,
                audio_uplink: None,
            },
        };

        // A start that comes to nothing takes what was said with it.
        let (epoch, cancel, _) = app.assistant_power.begin_start(AssistantEngineKind::Skydive);
        spawn_voice_speech_final_bridge(app.clone(), cancel, CancellationToken::new());
        eventually("listening", || async { voice.speech_subscriber_count() == 1 }).await;
        say("u-0", "没连上");
        app.assistant_power.fail_start(epoch, "断网".to_owned()).expect("failed");
        eventually("no longer listening", || async { voice.speech_subscriber_count() == 0 }).await;

        let (epoch, cancel, _) = app.assistant_power.begin_start(AssistantEngineKind::Skydive);
        let started = CancellationToken::new();
        spawn_voice_speech_final_bridge(app.clone(), cancel.clone(), started.clone());
        eventually("listening", || async { voice.speech_subscriber_count() == 1 }).await;
        say("u-1", "打开设置");
        say("u-2", "再打开网络");
        *app.active_engine_session.lock().expect("slot") = Some(live(epoch, cancel));
        app.assistant_power.mark_started(epoch, Default::default()).expect("on");
        started.cancel();

        for expected in ["打开设置", "再打开网络"] {
            let request = tokio::time::timeout(Duration::from_secs(10), heard.recv())
                .await
                .expect("heard")
                .expect("the session is live");
            assert_eq!(request.text, expected);
        }
        server.cancellation_token().cancel();
    }

    #[tokio::test]
    async fn an_utterance_the_ended_turn_misses_starts_the_next() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let (tx, ended) = tokio::sync::mpsc::unbounded_channel();
        drop(ended);
        listen_with(&app, AssistantEngineKind::Chat, ActiveEngineChannel::Chat(tx));

        let action = app
            .route_voice_speech_final_async(1, VoiceScope::Chat, "u-1", "再打开一次")
            .await;
        assert!(
            matches!(&action, VoiceSpeechRouteAction::StartChatFirstTurn { prompt, .. } if prompt == "再打开一次"),
            "{action:?}"
        );
        // Heard once, it is not said twice.
        let again = app
            .route_voice_speech_final_async(1, VoiceScope::Chat, "u-1", "再打开一次")
            .await;
        assert!(matches!(again, VoiceSpeechRouteAction::Ignored));
    }
}
