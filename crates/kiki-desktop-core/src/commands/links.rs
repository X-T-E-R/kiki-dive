//! Follows what the service streams to the app, through restarts of the
//! service and lost connections.

use std::{io, path::PathBuf, sync::Arc, time::Duration};

use divekit_contract::SessionState;
use kiki_dive_contract::{RuntimeEvent, RuntimeEventPayload, RuntimeEventTopic};
use kiki_dive_runtime::{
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
    CONTROL_IPC_TIMEOUT, DAEMON_PROBE_TIMEOUT, DesktopAppState, EmbeddedDaemonHandle,
    apply_daemon_chat_telemetry_sample, dispatch_global_hotkey, emit_assistant_snapshot,
    emit_daemon_lifecycle, query_daemon_status_detail,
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
    let stream = match service {
        Service::Embedded(server) => server.control().hotkey_events().await.ok().map(from_broadcast)?,
        Service::External(client) => from_ipc(client.subscribe_hotkey_events().await)?,
    };
    // `Alt+T` (`GlobalHotkeyEvent::Takeover`) is owned exclusively by `resident_daemon`
    // as the single authoritative symmetric toggle; the desktop UI mirrors state via
    // control/feed streams instead of issuing a second Pause/Resume command.
    Some(
        stream
            .filter(|ev| std::future::ready(!matches!(ev, GlobalHotkeyEvent::Takeover)))
            .boxed(),
    )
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

async fn telemetry(service: Service) -> Option<BoxStream<'static, Option<AudioDuplexTelemetry>>> {
    let samples = match service {
        Service::Embedded(server) => {
            let mut rx = server.delivery_service()?.duplex_gate().subscribe_telemetry();
            rx.mark_changed();
            stream::unfold(rx, |mut rx| async move {
                rx.changed().await.ok()?;
                let sample = *rx.borrow_and_update();
                Some((sample, rx))
            })
            .boxed()
        }
        Service::External(client) => from_ipc(client.subscribe_audio_telemetry().await)?,
    };
    // Emit a trailing `None` when the service disconnects so `daemon_speaking`
    // never wedges open across daemon crashes or restarts.
    Some(samples.map(Some).chain(stream::once(async { None })).boxed())
}

#[cfg(feature = "voice-hub")]
async fn voice_state(service: Service) -> Option<BoxStream<'static, kiki_dive_contract::voice_hub::VoiceState>> {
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
    Event { event: RuntimeEvent, snapshot: bool },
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
            let (rx, messages, watermark) = hub.subscribe_all_with_snapshots();
            let snapshots = stream::iter(messages).map(|event| Feed::Event {
                event,
                snapshot: true,
            });
            let live = from_broadcast(rx)
                .filter(move |event| {
                    let keep = FEED_TOPICS.contains(&event.topic())
                        && (event.topic() != RuntimeEventTopic::UserMessage
                            || event.seq > watermark);
                    std::future::ready(keep)
                })
                .map(|event| Feed::Event {
                    event,
                    snapshot: false,
                });
            snapshots.chain(live).boxed()
        }
        Service::External(client) => from_ipc(
            client
                .subscribe_delivery_events_with_origin(String::new(), FEED_TOPICS.to_vec())
                .await,
        )?
        .map(|sub| Feed::Event {
            event: sub.event,
            snapshot: sub.is_snapshot,
        })
        .boxed(),
    };
    Some(
        stream::once(async move { Feed::Connected { embedded } })
            .chain(events)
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
        Feed::Event {
            event:
                RuntimeEvent {
                    session_id,
                    payload: RuntimeEventPayload::UserMessage(window),
                    ..
                },
            snapshot,
        } => app.emit(DesktopEvent::Messages {
            session_id,
            window,
            snapshot,
        }),
        Feed::Event { event, .. } => {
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

/// Syncs the authoritative resident `DeviceRuntime` local domain lock (`ManualLock`) and L3
/// `EmergencyStop` state into `app.assistant_power` so the capsule reflects real lock/estop
/// state even when the assistant is powered off (H4).
fn sync_resident_authority_into_app(app: &DesktopApp, snapshot: &divekit_devices::SnapshotResponse) {
    let estop_latched = snapshot.emergency_latched;
    let human_manual_lock = kiki_dive_cli::resident_daemon::local_manual_lock(snapshot);
    let cur = app.assistant_power.snapshot();

    if estop_latched {
        if cur.control != AssistantControlState::EstopLatched {
            let snap = app.assistant_power.apply_estop(true, None);
            emit_assistant_snapshot(app, app, &snap);
        }
        return;
    }

    if cur.control == AssistantControlState::EstopLatched && cur.confirmed {
        let snap = app.assistant_power.release_estop();
        emit_assistant_snapshot(app, app, &snap);
    }

    let cur_after = app.assistant_power.snapshot();
    if human_manual_lock && cur_after.control != AssistantControlState::Takeover {
        let snap = app.assistant_power.apply_takeover(true);
        emit_assistant_snapshot(app, app, &snap);
    } else if !human_manual_lock && cur_after.control == AssistantControlState::Takeover {
        let snap = app.assistant_power.apply_takeover(false);
        emit_assistant_snapshot(app, app, &snap);
    }
}

async fn authority_stream(app: DesktopApp) -> Option<BoxStream<'static, divekit_devices::SnapshotResponse>> {
    use divekit_devices::{CatalogScope, WatchEvent};
    let scope = CatalogScope::default();
    if let Some(rt) = kiki_dive_cli::resident_daemon::shared_device_runtime_for_config(Some(&app.config_path())) {
        let first = rt.snapshot(&scope);
        let watcher = rt.watch(first.rev, &scope);
        *app.device_authority.lock().unwrap() = None;
        let changes = stream::unfold(watcher, move |mut watcher| {
            let rt = rt.clone();
            async move {
                watcher.recv().await?;
                Some((rt.snapshot(&CatalogScope::default()), watcher))
            }
        });
        return Some(stream::once(std::future::ready(first)).chain(changes).boxed());
    }
    let client = kiki_dive_cli::cua_cli::connect_resident_ui(&app.ipc_endpoint).await?;
    let first = client.snapshot(scope.clone()).await.ok()?;
    let id = first.runtime_instance;
    let events = client.watch(first.rev, scope).await.ok()?;
    *app.device_authority.lock().unwrap() = Some((id, client.clone()));
    let changes = stream::unfold((client, events), move |(client, mut events)| async move {
        loop {
            match events.recv().await? {
                WatchEvent::Upsert { record, .. } if record.key != "local:primary" => continue,
                WatchEvent::Selection { .. } => continue,
                _ => break,
            }
        }
        let snapshot = client.snapshot(Default::default()).await.ok()?;
        (snapshot.runtime_instance == id).then_some((snapshot, (client, events)))
    });
    Some(stream::once(std::future::ready(first)).chain(changes).boxed())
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
            let prev_daemon_speaking = power.daemon_speaking();
            let next_daemon_speaking = sample.is_some_and(|s| s.speaking);
            if prev_daemon_speaking != next_daemon_speaking {
                if let Some(snap) = power.set_daemon_speaking(next_daemon_speaking)
                    && let Some(app_handle) = telemetry_app.as_ref()
                {
                    let st = app_handle.state();
                    emit_assistant_snapshot(app_handle, &st, &snap);
                }
                if let Some(app_handle) = telemetry_app.as_ref() {
                    app_handle.emit(DesktopEvent::DaemonSpeaking(next_daemon_speaking));
                }
            }
            if let Some(sample) = sample {
                let snap = power.snapshot();
                if snap.power == AssistantPowerState::On && snap.engine == AssistantEngineKind::Chat {
                    apply_daemon_chat_telemetry_sample(
                        &power,
                        telemetry_app.as_ref(),
                        snap.session_epoch,
                        sample,
                    );
                }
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
                    let app = voice_app.clone();
                    async move {
                        let _guard = app.voice_mutation_lock.lock().await;
                        super::refresh_skydive_listener(&app, Some(&app)).await;
                    }
                }));
            }
            let feed_app = app.clone();
            tokio::spawn(follow(source.clone(), cancel.clone(), feed, move |item| {
                let app = feed_app.clone();
                async move { apply_feed(&app, item).await }
            }));
            // H4: Mirror authoritative resident DeviceRuntime Local lock (`ManualLock`) and
            // L3 `EmergencyStop` state back into `assistant_power` even when the assistant
            // is powered Off, so `Alt+T` and physical E-stop immediately reflect on the capsule.
            let authority_app = app.clone();
            let consumer = app.clone();
            tokio::spawn(follow(
                source,
                cancel.clone(),
                move |_| authority_stream(authority_app.clone()),
                move |snapshot| {
                    sync_resident_authority_into_app(&consumer, &snapshot);
                    std::future::ready(())
                },
            ));
        }
        *links = Some(ServiceLinks {
            stop: cancel.drop_guard(),
            app: app.cloned(),
        });
    }

    pub(super) fn stop_service_links(&self) {
        self.device_authority.lock().unwrap().take();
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
                Ok(IpcResponse::Error { message, .. }) => Some(message),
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

    #[tokio::test]
    async fn w3c_external_authority_watches_alt_t_and_unlocks_when_off() {
        use divekit_devices::*;
        use kiki_dive_cli::resident_daemon::*;
        let dir = tempfile::tempdir().unwrap();
        let (app, _) = test_app(dir.path());
        let (server, mounted) = launch_resident_with_host(
            Default::default(),
            Default::default(),
            Some(dir.path().into()),
            app.config_path(),
            true,
            false,
            Backends {
                desktop: Some(Arc::new(divekit_desktop::desktop::FakeDesktop::new())),
                audio: Some(Arc::new(kiki_dive_runtime::audio::MockAudio::default())),
                ..Default::default()
            },
            &app.ipc_endpoint,
        )
        .await
        .unwrap();
        let rt = mounted.host().runtime().unwrap().clone();
        clear_shared_device_runtime_if_instance(rt.runtime_instance());
        let task = spawn_resident_ipc_servers(app.ipc_endpoint.clone(), server.clone(), mounted)
            .await
            .unwrap();
        app.ensure_embedded_daemon(Some(&app)).await.unwrap();
        eventually("external watch", || {
            std::future::ready(app.device_authority.lock().unwrap().is_some())
        })
        .await;
        assert!(!app.assistant_power.is_powered_on());
        assert!(!super::super::can_toggle_takeover(&app));
        toggle_local_takeover_hotkey(&rt).await.unwrap();
        eventually("external manual lock", || {
            std::future::ready(super::super::can_toggle_takeover(&app))
        })
        .await;
        let receipt = super::super::toggle_takeover(&app).await.unwrap();
        assert!(receipt.delivered);
        assert_eq!(receipt.transport, "device-ipc");
        assert_ne!(
            rt.arbiter().control_state(&PhysicalDomainKey::Local).holder,
            ControlHolder::Human
        );
        assert!(!app.assistant_power.is_powered_on());
        app.shutdown_embedded_daemon_async().await;
        server.cancellation_token().cancel();
        task.await.unwrap().unwrap();
    }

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
                    state: divekit_contract::OverlaySessionState::Stopped,
                    reason: None,
                },
            );
            std::future::ready(app.assistant_power.snapshot().control == AssistantControlState::EstopLatched)
        })
        .await;
        app.shutdown_embedded_daemon_async().await;
        daemon.shutdown().await;
    }

    async fn submit_cli_message(
        endpoint: &std::path::Path,
        session_id: &str,
        call_key: &str,
        text: &str,
        continue_work: bool,
    ) {
        let client = LocalIpcClient::new(endpoint.to_path_buf()).with_timeout(CONTROL_IPC_TIMEOUT);
        let bind = client
            .request(IpcRequest::DeliveryBindSession {
                session_id: session_id.to_owned(),
                channel: Some("skydive".to_owned()),
                is_root_session: true,
                allow_host_delivery: true,
            })
            .await
            .expect("ipc bind session");
        assert!(
            matches!(bind, IpcResponse::Accepted),
            "expected Accepted from DeliveryBindSession, got {bind:?}"
        );
        let resp = client
            .request(IpcRequest::DeliverySubmit {
                session_id: session_id.to_owned(),
                task_id: "t1".to_owned(),
                input_segment_id: "seg1".to_owned(),
                call_key: call_key.to_owned(),
                text: text.to_owned(),
                continue_work,
                severity: kiki_dive_contract::DeliverySeverity::Normal,
            })
            .await
            .expect("ipc submit");
        assert!(
            matches!(resp, IpcResponse::DeliveryAccepted { .. }),
            "expected DeliveryAccepted, got {resp:?}"
        );
    }

    #[tokio::test]
    async fn external_daemon_marks_presubscribe_history_as_snapshot_and_live_and_empty_first_as_live() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let daemon = TestDaemon::start_at(app.ipc_endpoint.clone(), true).await;

        // Seed history into the external daemon BEFORE the desktop app attaches.
        submit_cli_message(
            &app.ipc_endpoint,
            "existing-session",
            "k-old-1",
            "冷启动前已存在的旧消息",
            false,
        )
        .await;
        eventually("old session cached in event hub", || {
            let hub = daemon
                .server
                .delivery_service()
                .expect("delivery")
                .event_hub()
                .clone();
            let (_, snapshots, _) = hub.subscribe_all_with_snapshots();
            std::future::ready(
                snapshots
                    .iter()
                    .any(|ev| ev.session_id == "existing-session"),
            )
        })
        .await;

        let mut events = app.subscribe();
        assert!(!app.ensure_embedded_daemon(Some(&app)).await.expect("attach"));

        // 1. Pre-existing cached history arrives explicitly tagged `snapshot: true`.
        let initial = next_event(&mut events, "initial snapshot for existing-session", |ev| {
            match ev {
                DesktopEvent::Messages {
                    session_id,
                    window,
                    snapshot,
                } if session_id == "existing-session" => Some((window, snapshot)),
                _ => None,
            }
        })
        .await;
        assert!(initial.1, "pre-subscribe cached history must be marked snapshot=true");
        assert_eq!(initial.0.items.len(), 1);

        // 2. Subsequent live message on the same session arrives with `snapshot: false`.
        submit_cli_message(
            &app.ipc_endpoint,
            "existing-session",
            "k-live-2",
            "订阅后新到达的实时消息",
            false,
        )
        .await;
        let live_same = next_event(&mut events, "live update for existing-session", |ev| {
            match ev {
                DesktopEvent::Messages {
                    session_id,
                    window,
                    snapshot,
                } if session_id == "existing-session" && window.items.len() >= 2 => {
                    Some((window, snapshot))
                }
                _ => None,
            }
        })
        .await;
        assert!(!live_same.1, "post-subscribe message must be marked snapshot=false");

        // 3. First message on a brand-new empty-history independent CLI session arrives with `snapshot: false`.
        submit_cli_message(
            &app.ipc_endpoint,
            "cli-empty-session",
            "k-cli-1",
            "独立 CLI 新会话首条消息",
            true,
        )
        .await;
        let first_empty = next_event(&mut events, "first live message for cli-empty-session", |ev| {
            match ev {
                DesktopEvent::Messages {
                    session_id,
                    window,
                    snapshot,
                } if session_id == "cli-empty-session" => Some((window, snapshot)),
                _ => None,
            }
        })
        .await;
        assert!(
            !first_empty.1,
            "empty-history new session's very first message must be marked snapshot=false"
        );
        assert_eq!(first_empty.0.items.len(), 1);

        app.shutdown_embedded_daemon_async().await;
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn external_daemon_speaking_holds_skydive_phase_against_local_uplink_telemetry() {
        use crate::assistant_power::AssistantPhase;

        let dir = tempfile::tempdir().expect("tempdir");
        let (app, _) = test_app(dir.path());
        let daemon = TestDaemon::start_at(app.ipc_endpoint.clone(), true).await;
        assert!(!app.ensure_embedded_daemon(Some(&app)).await.expect("attach"));
        operation_arrives(&app, &daemon).await;

        // Put desktop assistant into SkyDive + On mode with active mic capture.
        let (epoch, _, _) = app.assistant_power.begin_start(AssistantEngineKind::Skydive);
        app.assistant_power
            .mark_started(
                epoch,
                AssistantActualActivity {
                    capturing_mic: true,
                    ..AssistantActualActivity::default()
                },
            )
            .expect("skydive on");

        let mut events = app.subscribe();
        let gate = daemon
            .server
            .delivery_service()
            .expect("delivery")
            .duplex_gate()
            .clone();

        // External daemon acquires playback (silent flag — zero audio hardware).
        gate.set_playback_active(true);

        next_event(&mut events, "DaemonSpeaking(true)", |ev| {
            matches!(ev, DesktopEvent::DaemonSpeaking(true)).then_some(())
        })
        .await;
        assert_eq!(
            app.assistant_power.snapshot().phase,
            AssistantPhase::Speaking,
            "SkyDive must enter Speaking when external daemon holds TTS playback"
        );
        assert!(app.assistant_power.daemon_speaking());

        // Local SkyDive uplink gate (which has no local TTS playback) reports `speaking: false`.
        super::super::apply_duplex_telemetry_sample(
            &app.assistant_power,
            Some(&app),
            epoch,
            AudioDuplexTelemetry {
                capture_level: 0.42,
                speaking: false,
                ptt_active: false,
            },
            false,
        );
        let after_local = app.assistant_power.snapshot();
        assert_eq!(
            after_local.phase,
            AssistantPhase::Speaking,
            "local uplink gate with speaking=false must NOT clear external daemon speaking phase"
        );
        assert!((after_local.audio_level - 0.42).abs() < 0.02);

        // External daemon finishes playback -> SkyDive exits Speaking and notifies DaemonSpeaking(false).
        gate.set_playback_active(false);
        next_event(&mut events, "DaemonSpeaking(false)", |ev| {
            matches!(ev, DesktopEvent::DaemonSpeaking(false)).then_some(())
        })
        .await;
        assert!(!app.assistant_power.daemon_speaking());
        assert_eq!(
            app.assistant_power.snapshot().phase,
            AssistantPhase::Listening
        );

        app.shutdown_embedded_daemon_async().await;
        daemon.shutdown().await;
    }
}
