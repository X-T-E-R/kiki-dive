//! Follows what the service streams to the app, through restarts of the
//! service and lost connections.

use std::{io, path::PathBuf, sync::Arc, time::Duration};

use cua_contract::{RuntimeEvent, RuntimeEventPayload, RuntimeEventTopic, SessionState};
use deskdive::{
    audio::AudioDuplexTelemetry,
    control::{ControlSurfaceState, GlobalHotkeyEvent},
    daemon::{
        DaemonIpc, DaemonServer,
        ipc::{IpcRequest, IpcResponse, LocalIpcClient},
    },
};
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{
    CONTROL_IPC_TIMEOUT, DAEMON_PROBE_TIMEOUT, DesktopAppState, EmbeddedDaemonHandle, apply_duplex_telemetry_sample,
    dispatch_global_hotkey, emit_assistant_snapshot, emit_daemon_lifecycle, query_daemon_status_detail,
};
use crate::{
    assistant_power::{AssistantControlState, AssistantEngineKind, AssistantPowerState, AssistantSnapshot},
    host::{DesktopApp, DesktopEvent},
};

const RETRY_FIRST: Duration = Duration::from_millis(250);
const RETRY_LONGEST: Duration = Duration::from_secs(5);

/// The streams the app follows for as long as a service is wanted.
pub(super) struct ServiceLinks {
    stop: DropGuard,
    app: Option<DesktopApp>,
}

/// The service, in this process or behind its endpoint.
#[derive(Clone)]
pub(super) enum Service {
    Embedded(DaemonServer),
    External(LocalIpcClient),
}

impl Service {
    /// Ends when the service in this process does. A lost connection ends the
    /// streams by itself.
    async fn ended(&self) {
        match self {
            Self::Embedded(server) => server.cancellation_token().cancelled().await,
            Self::External(_) => std::future::pending().await,
        }
    }
}

/// Finds the service again after it was replaced.
#[derive(Clone)]
pub(super) struct ServiceSource {
    embedded: Arc<tokio::sync::Mutex<Option<EmbeddedDaemonHandle>>>,
    endpoint: PathBuf,
}

impl ServiceSource {
    async fn current(&self) -> Service {
        match self.embedded.lock().await.as_ref() {
            Some(handle) if handle.is_running() => Service::Embedded(handle.server.clone()),
            _ => Service::External(LocalIpcClient::new(self.endpoint.clone()).with_timeout(DAEMON_PROBE_TIMEOUT)),
        }
    }
}

/// Gives every item of one of the service's streams to `handle` until `cancel`.
/// Subscribes again when the service went away or was replaced.
pub(super) async fn follow<T, S, SFut, H, HFut>(
    source: ServiceSource,
    cancel: CancellationToken,
    subscribe: S,
    mut handle: H,
) where
    S: Fn(Service) -> SFut,
    SFut: Future<Output = Option<BoxStream<'static, T>>>,
    H: FnMut(T) -> HFut,
    HFut: Future<Output = ()>,
{
    let mut retry = RETRY_FIRST;
    loop {
        let service = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            service = source.current() => service,
        };
        if let Some(mut items) = subscribe(service.clone()).await {
            retry = RETRY_FIRST;
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    // First, so that a stream can still say that it ends.
                    item = items.next() => match item {
                        Some(item) => handle(item).await,
                        None => break,
                    },
                    () = service.ended() => break,
                }
            }
        }
        drop(service);
        tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(retry) => {}
        }
        retry = (retry * 2).min(RETRY_LONGEST);
    }
}

pub(super) fn from_broadcast<T: Clone + Send + 'static>(rx: broadcast::Receiver<T>) -> BoxStream<'static, T> {
    stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(item) => return Some((item, rx)),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    })
    .boxed()
}

pub(super) fn from_ipc<T: Send + 'static>(rx: io::Result<mpsc::Receiver<T>>) -> Option<BoxStream<'static, T>> {
    let rx = rx.ok()?;
    Some(stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) }).boxed())
}

async fn hotkeys(service: Service) -> Option<BoxStream<'static, GlobalHotkeyEvent>> {
    match service {
        Service::Embedded(server) => server.control().hotkey_events().await.ok().map(from_broadcast),
        Service::External(client) => from_ipc(client.subscribe_hotkey_events().await),
    }
}

/// The service's own controls, then `None` once it is gone. The app shows what
/// waits for the user, so the service asks here for as long as this is followed.
async fn controls(service: Service) -> Option<BoxStream<'static, Option<ControlSurfaceState>>> {
    let states = match service {
        Service::Embedded(server) => {
            let control = server.control();
            let approver = control.register_approver();
            let mut rx = control.surface();
            rx.mark_changed();
            stream::unfold((rx, approver), |(mut rx, approver)| async move {
                rx.changed().await.ok()?;
                let state = rx.borrow_and_update().clone();
                Some((state, (rx, approver)))
            })
            .take_until(server.cancellation_token().cancelled_owned())
            .boxed()
        }
        Service::External(client) => from_ipc(client.subscribe_control_state(true).await)?,
    };
    Some(states.map(Some).chain(stream::once(async { None })).boxed())
}

async fn telemetry(service: Service) -> Option<BoxStream<'static, AudioDuplexTelemetry>> {
    match service {
        Service::Embedded(server) => {
            let mut rx = server.delivery_service()?.duplex_gate().subscribe_telemetry();
            rx.mark_changed();
            Some(
                stream::unfold(rx, |mut rx| async move {
                    rx.changed().await.ok()?;
                    let sample = *rx.borrow_and_update();
                    Some((sample, rx))
                })
                .boxed(),
            )
        }
        Service::External(client) => from_ipc(client.subscribe_audio_telemetry().await),
    }
}

#[cfg(feature = "voice-hub")]
async fn voice_state(service: Service) -> Option<BoxStream<'static, cua_contract::voice_hub::VoiceState>> {
    match service {
        Service::Embedded(server) => {
            let runtime = server.voice_runtime()?.clone();
            let rx = runtime.subscribe_state();
            let first = runtime.snapshot();
            let changes = stream::unfold((rx, runtime), |(mut rx, runtime)| async move {
                let state = match rx.recv().await {
                    Ok(state) => state,
                    Err(broadcast::error::RecvError::Lagged(_)) => runtime.snapshot(),
                    Err(broadcast::error::RecvError::Closed) => return None,
                };
                Some((state, (rx, runtime)))
            });
            Some(stream::once(async { first }).chain(changes).boxed())
        }
        Service::External(client) => from_ipc(client.subscribe_voice_events().await),
    }
}

/// What the service tells about itself and about what the assistant does.
enum Feed {
    Connected { embedded: bool },
    Event(RuntimeEvent),
    Lost,
}

/// Everything but the pointer's path, which only the native overlay draws.
const FEED_TOPICS: [RuntimeEventTopic; 13] = [
    RuntimeEventTopic::PointerButton,
    RuntimeEventTopic::PointerDrag,
    RuntimeEventTopic::Scroll,
    RuntimeEventTopic::KeyDown,
    RuntimeEventTopic::KeyUp,
    RuntimeEventTopic::Hotkey,
    RuntimeEventTopic::Text,
    RuntimeEventTopic::Wait,
    RuntimeEventTopic::Observe,
    RuntimeEventTopic::BrowserStep,
    RuntimeEventTopic::AnnotationDraw,
    RuntimeEventTopic::SessionState,
    RuntimeEventTopic::UserMessage,
];

async fn feed(service: Service) -> Option<BoxStream<'static, Feed>> {
    let embedded = matches!(service, Service::Embedded(_));
    let events = match service {
        Service::Embedded(server) => {
            let hub = match server.delivery_service() {
                Some(delivery) => delivery.event_hub().clone(),
                None => server.control().event_hub()?,
            };
            let (rx, messages, _) = hub.subscribe_all_with_snapshots();
            stream::iter(messages)
                .chain(from_broadcast(rx).filter(|event| std::future::ready(FEED_TOPICS.contains(&event.topic()))))
                .boxed()
        }
        Service::External(client) => from_ipc(
            client
                .subscribe_delivery_events(String::new(), FEED_TOPICS.to_vec())
                .await,
        )?,
    };
    Some(
        stream::once(async move { Feed::Connected { embedded } })
            .chain(events.map(Feed::Event))
            .chain(stream::once(async { Feed::Lost }))
            .boxed(),
    )
}

async fn apply_feed(app: &DesktopApp, item: Feed) {
    match item {
        Feed::Connected { embedded } => {
            if !embedded {
                app.reconcile_external_service(app).await;
                emit_daemon_lifecycle(app, app).await;
            }
        }
        Feed::Event(RuntimeEvent {
            session_id,
            payload: RuntimeEventPayload::UserMessage(window),
            ..
        }) => app.emit(DesktopEvent::Messages { session_id, window }),
        Feed::Event(event) => {
            if matches!(event.payload, RuntimeEventPayload::SessionState { .. }) {
                app.notice_outside_estop(Some(app)).await;
            }
            app.turn_operation(Some(app), &event);
            app.emit(DesktopEvent::Operation(event));
        }
        Feed::Lost => {
            emit_daemon_lifecycle(app, app).await;
        }
    }
}

pub(super) fn power_on_request(snapshot: &AssistantSnapshot) -> IpcRequest {
    IpcRequest::SetAssistantPower {
        active: true,
        mic_mode: Some(snapshot.mic_mode),
        system_audio: Some(snapshot.actual.capturing_system_audio),
        enable_byok_background: Some(snapshot.engine == AssistantEngineKind::Chat),
    }
}

pub(super) fn power_off_request() -> IpcRequest {
    IpcRequest::SetAssistantPower {
        active: false,
        mic_mode: None,
        system_audio: None,
        enable_byok_background: Some(false),
    }
}

impl DesktopAppState {
    pub(super) fn service_source(&self) -> ServiceSource {
        ServiceSource {
            embedded: Arc::clone(&self.embedded_daemon),
            endpoint: self.ipc_endpoint.clone(),
        }
    }

    /// Starts following the service's streams, unless that already happens.
    /// Without an app only the audio telemetry has somewhere to go.
    pub(super) fn ensure_service_links(&self, app: Option<&DesktopApp>) {
        let mut links = self.service_links.lock().unwrap_or_else(|e| e.into_inner());
        if links.as_ref().is_some_and(|links| links.app.is_some() || app.is_none()) {
            return;
        }
        let cancel = CancellationToken::new();
        let source = self.service_source();

        let power = Arc::clone(&self.assistant_power);
        let telemetry_app = app.cloned();
        tokio::spawn(follow(source.clone(), cancel.clone(), telemetry, move |sample| {
            let snap = power.snapshot();
            if snap.power == AssistantPowerState::On && snap.engine == AssistantEngineKind::Chat {
                apply_duplex_telemetry_sample(&power, telemetry_app.as_ref(), snap.session_epoch, sample, true);
            }
            std::future::ready(())
        }));

        if let Some(app) = app {
            let hotkey_app = app.clone();
            tokio::spawn(follow(source.clone(), cancel.clone(), hotkeys, move |event| {
                let app = hotkey_app.clone();
                async move { dispatch_global_hotkey(&app, event).await }
            }));
            let (control_app, over) = (app.clone(), cancel.clone());
            tokio::spawn(follow(source.clone(), cancel.clone(), controls, move |surface| {
                control_app.control_changed(&control_app, &over, surface);
                std::future::ready(())
            }));
            #[cfg(feature = "voice-hub")]
            {
                let voice_app = app.clone();
                tokio::spawn(follow(source.clone(), cancel.clone(), voice_state, move |state| {
                    crate::voice_commands::emit_runtime_state(Some(&voice_app), &state);
                    std::future::ready(())
                }));
            }
            let feed_app = app.clone();
            tokio::spawn(follow(source, cancel.clone(), feed, move |item| {
                let app = feed_app.clone();
                async move { apply_feed(&app, item).await }
            }));
        }
        *links = Some(ServiceLinks {
            stop: cancel.drop_guard(),
            app: app.cloned(),
        });
    }

    pub(super) fn stop_service_links(&self) {
        let links = self.service_links.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(ServiceLinks { stop, app }) = links else {
            return;
        };
        drop(stop);
        if let Some(app) = app {
            self.control_changed(&app, &CancellationToken::new(), None);
        }
    }

    /// Brings the assistant and an external service that just connected into
    /// agreement: another instance may be answering now, and it does not know
    /// the assistant is on.
    async fn reconcile_external_service(&self, app: &DesktopApp) {
        let snap = self.assistant_power.snapshot();
        if snap.power != AssistantPowerState::On {
            self.sync_external_daemon_power_state(Some(app)).await;
            return;
        }
        let client = LocalIpcClient::new(self.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
        let problem = match client.request(IpcRequest::GetAssistantPower).await {
            Ok(IpcResponse::AssistantPowerState { active: true, .. }) | Err(_) => return,
            _ => match client.request(power_on_request(&snap)).await {
                Ok(IpcResponse::AssistantPowerState { active: true, .. } | IpcResponse::Accepted) => None,
                Ok(IpcResponse::Error { message, .. }) => Some(rust_cua::redact::redact_text(&message)),
                Ok(_) => Some("服务返回了意外的结果。".to_owned()),
                Err(err) => Some(err.to_string()),
            },
        };
        if self.assistant_power.current_epoch() != snap.session_epoch {
            // Turned off meanwhile: the service must not stay on for it.
            if !self.assistant_power.is_powered_on() {
                let _ = client.request(power_off_request()).await;
            }
            return;
        }
        if let Some(problem) = problem {
            let ended = self.assistant_power.mark_session_ended(
                snap.session_epoch,
                Some(format!("本地服务重新启动后没能继续：{problem}")),
            );
            if let Some(ended) = ended {
                emit_assistant_snapshot(app, self, &ended);
            }
        }
    }

    /// An emergency stop can also come from the service's own side.
    pub(super) async fn notice_outside_estop(&self, app: Option<&DesktopApp>) {
        if self.assistant_power.snapshot().control == AssistantControlState::EstopLatched {
            return;
        }
        if matches!(
            query_daemon_status_detail(&self.ipc_endpoint).await,
            Ok((_, SessionState::Terminated))
        ) && self.assistant_power.snapshot().control != AssistantControlState::EstopLatched
        {
            let snap = self.assistant_power.apply_estop(true, None);
            if let Some(active) = self.active_session() {
                active.cancel.cancel();
            }
            if let Some(app) = app {
                emit_assistant_snapshot(app, self, &snap);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::{
        assistant_power::AssistantActualActivity,
        test_support::{TestDaemon, eventually, next_event, test_app},
    };

    async fn daemon_active(app: &DesktopApp) -> bool {
        let client = LocalIpcClient::new(app.ipc_endpoint.clone()).with_timeout(CONTROL_IPC_TIMEOUT);
        matches!(
            client.request(IpcRequest::GetAssistantPower).await,
            Ok(IpcResponse::AssistantPowerState { active: true, .. })
        )
    }

    /// Publishes a key press until the app passes one on.
    async fn operation_arrives(app: &DesktopApp, daemon: &TestDaemon) {
        let mut events = app.subscribe();
        let seen = Arc::new(AtomicBool::new(false));
        let listener = tokio::spawn({
            let seen = Arc::clone(&seen);
            async move {
                next_event(&mut events, "a key press", |event| {
                    matches!(
                        event,
                        DesktopEvent::Operation(RuntimeEvent {
                            payload: RuntimeEventPayload::KeyDown { .. },
                            ..
                        })
                    )
                    .then_some(())
                })
                .await;
                seen.store(true, Ordering::SeqCst);
            }
        });
        let hub = daemon.server.delivery_service().expect("delivery").event_hub().clone();
        eventually("an operation reaches the app", || {
            let press = RuntimeEventPayload::KeyDown {
                key: "a".to_owned(),
                repeat: 1,
                app_name: None,
            };
            hub.publish("s", None, press);
            std::future::ready(seen.load(Ordering::SeqCst))
        })
        .await;
        listener.abort();
    }

    #[tokio::test]
    async fn a_replaced_external_service_is_followed_again_and_told_the_assistant_is_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let first = TestDaemon::start_at(app.ipc_endpoint.clone(), true).await;
        assert!(!app.ensure_embedded_daemon(Some(&app)).await.expect("attach"));
        operation_arrives(&app, &first).await;

        let (epoch, _, _) = app.assistant_power.begin_start(AssistantEngineKind::Chat);
        app.assistant_power
            .mark_started(epoch, AssistantActualActivity::default())
            .expect("on");
        first.shutdown().await;

        let second = TestDaemon::start_at(app.ipc_endpoint.clone(), true).await;
        operation_arrives(&app, &second).await;
        eventually("the new service is authorized", || daemon_active(&app)).await;
        assert_eq!(app.assistant_power.snapshot().power, AssistantPowerState::On);

        app.shutdown_embedded_daemon_async().await;
        second.shutdown().await;
    }

    #[tokio::test]
    async fn an_emergency_stop_from_the_service_side_latches_here_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let daemon = TestDaemon::start_at(app.ipc_endpoint.clone(), true).await;
        app.ensure_embedded_daemon(Some(&app)).await.expect("attach");
        operation_arrives(&app, &daemon).await;

        daemon.server.control().stop().await.expect("stop");
        let hub = daemon.server.delivery_service().expect("delivery").event_hub().clone();
        eventually("the stop is noticed", || {
            hub.publish(
                "s",
                None,
                RuntimeEventPayload::SessionState {
                    state: cua_contract::OverlaySessionState::Stopped,
                    reason: None,
                },
            );
            std::future::ready(app.assistant_power.snapshot().control == AssistantControlState::EstopLatched)
        })
        .await;
        app.shutdown_embedded_daemon_async().await;
        daemon.shutdown().await;
    }
}
