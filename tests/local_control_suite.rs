#![cfg(all(feature = "byok", feature = "audio"))]
//! What the person at the computer controls: approving actions, being heard,
//! and hotkeys that keep working. No window, sound or real input is involved.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use divekit_contract::{
    ClientIdentity, CoreAction, CoreIpcRequest, CoreIpcResponse, DesktopDirect,
    DesktopDirectResponse, Envelope, ExecutionMode, GrantOwner, InputFeedbackConfig, LeaseToken,
    MouseButton,
    NormPoint, SessionState, StepOutcome, Target, WindowInfo,
};
use kiki_dive_runtime::{
    audio::{AudioBackend, AudioError},
    config::AppConfig,
    control::{
        ControlConfig, ControlHandle, ControlRuntime, ControlSurfaceState, GlobalHotkeyEvent,
        HotkeyMonitorState,
        PendingApproval, PreviewError, SpeechInputConfig, SpeechListenFault, SpeechListenState,
        start_control, desktop_ops::DesktopDirectHostMode,
    },
    daemon::DaemonServer,
    desktop::{
        CaptureRequest, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate, HotkeyClaims,
        InputEvent, InputKind, InputSource, Observation, Primitive, Receipt,
    },
    models::{
        Brain, BrainEvent, BrainInput, Ctx, Input, ModelCapabilities, ModelError, Output, Pcm,
        ModelBundle, Speech, SpeechEvent, routing::build_models,
    },
    overlay::{FEEDBACK_PREVIEW_SESSION, NoopOverlay, Overlay, OverlayError, OverlayEvent, PresentationSlot, Scene},
    telemetry::JsonlLedger,
};
use futures::{
    StreamExt,
    channel::mpsc::{UnboundedSender, unbounded},
    future::BoxFuture,
    stream::BoxStream,
};
use tokio::{
    sync::watch,
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

const SOON: Duration = Duration::from_secs(5);

fn quiet_config() -> ControlConfig {
    ControlConfig {
        double_escape_window: Duration::from_millis(400),
        model_timeout: Duration::from_secs(30),
        ..Default::default()
    }
}

async fn surface_where(
    surface: &mut watch::Receiver<ControlSurfaceState>,
    what: &str,
    matches: impl FnMut(&ControlSurfaceState) -> bool,
) -> ControlSurfaceState {
    let reached = timeout(SOON, surface.wait_for(matches))
        .await
        .map(|state| state.expect("owner is alive").clone());
    reached.unwrap_or_else(|_| panic!("timed out waiting for {what}: {:?}", surface.borrow()))
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    timeout(SOON, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

// ---------------------------------------------------------------------------
// Approving actions
// ---------------------------------------------------------------------------

struct Desk {
    fake: FakeDesktop,
    control: ControlHandle,
    server: DaemonServer,
    #[cfg_attr(windows, allow(dead_code))]
    dir: tempfile::TempDir,
}

fn window(id: &str) -> WindowInfo {
    WindowInfo {
        id: id.into(),
        title: id.into(),
        app: Some("app.exe".into()),
        editable: None,
        bounds: None,
    }
}

async fn desk(review_timeout: Duration) -> Desk {
    let fake = FakeDesktop::new();
    fake.set_windows(Some(vec![FocusCandidate {
        id: "editor".into(),
        title: "Editor".into(),
        app: Some("app.exe".into()),
        class: None,
    }]));
    fake.set_active_window(Some(window("editor")));
    let overlay = Arc::new(NoopOverlay::new());
    let dir = tempfile::tempdir().unwrap();
    let control = ControlHandle::start_with_runtime_and_direct_mode(
        ControlConfig {
            execution_mode: ExecutionMode::StepConfirm,
            review_timeout,
            start_powered_on: false,
            ..quiet_config()
        },
        Arc::new(fake.clone()),
        overlay.clone(),
        None,
        build_models(&Default::default()).unwrap(),
        ControlRuntime::default(),
        DesktopDirectHostMode::Backend,
    )
    .await
    .unwrap();
    let server = DaemonServer::new(
        control.clone(),
        overlay,
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    Desk {
        fake,
        control,
        server,
        dir,
    }
}

fn click() -> CoreAction {
    CoreAction::Click {
        target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
        button: MouseButton::Left,
        count: 1,
    }
}

impl Desk {
    async fn lease(&self) -> LeaseToken {
        match self
            .server
            .core_request(CoreIpcRequest::AcquireLease {
                holder: ClientIdentity::new("remote", GrantOwner::Cli, Some(1)),
                domain: divekit_contract::InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
        {
            CoreIpcResponse::LeaseGranted(lease) => lease,
            other => panic!("{other:?}"),
        }
    }

    async fn envelope(&self, command: &str) -> Envelope {
        let frame = self.control.observe(CaptureRequest::default()).await.unwrap();
        let status = self.control.status().await.unwrap();
        Envelope {
            session_id: status.session_id,
            generation_id: status.generation_id,
            scene_revision: status.scene_revision,
            seq: status.next_seq,
            command_id: command.into(),
            observation_id: Some(frame.observation_id),
        }
    }

    /// Submits as a remote caller would and leaves the call waiting.
    async fn submit(
        &self,
        lease: &LeaseToken,
        command: &str,
        action: CoreAction,
    ) -> tokio::task::JoinHandle<CoreIpcResponse> {
        let (server, lease) = (self.server.clone(), lease.clone());
        let envelope = self.envelope(command).await;
        tokio::spawn(async move {
            server
                .core_request(CoreIpcRequest::Submit {
                    lease,
                    envelope,
                    action,
                })
                .await
        })
    }

    async fn pending(&self) -> PendingApproval {
        surface_where(&mut self.control.surface(), "an approval", |state| {
            state.pending_approval.is_some()
        })
        .await
        .pending_approval
        .unwrap()
    }
}

async fn answer_of(call: tokio::task::JoinHandle<CoreIpcResponse>) -> CoreIpcResponse {
    timeout(SOON, call).await.expect("caller was answered").unwrap()
}

#[tokio::test]
async fn approved_action_runs_once_and_the_caller_gets_the_real_result() {
    let desk = desk(Duration::from_secs(30)).await;
    let _window = desk.control.register_approver();
    let lease = desk.lease().await;
    let call = desk.submit(&lease, "one", click()).await;

    let pending = desk.pending().await;
    assert_eq!(pending.summary, "Click: 50%, 50%");
    assert!(pending.expires_at_ms.is_some());
    assert!(desk.fake.recorded().is_empty(), "nothing runs before the answer");
    assert!(!call.is_finished());

    desk.control
        .answer_approval(pending.approval_id, true)
        .await
        .unwrap();
    let response = answer_of(call).await;
    assert!(matches!(response, CoreIpcResponse::Submitted { .. }), "{response:?}");
    assert_eq!(desk.fake.recorded().len(), 1);
    surface_where(&mut desk.control.surface(), "no approval", |state| {
        state.pending_approval.is_none()
    })
    .await;

    // The same answer cannot be used twice.
    assert!(desk.control.answer_approval(pending.approval_id, true).await.is_err());
    assert_eq!(desk.fake.recorded().len(), 1);
}

#[tokio::test]
async fn rejection_and_timeout_are_told_to_the_caller_and_the_session_goes_on() {
    let desk = desk(Duration::from_millis(400)).await;
    let _window = desk.control.register_approver();
    let lease = desk.lease().await;

    let call = desk.submit(&lease, "rejected", click()).await;
    let pending = desk.pending().await;
    desk.control
        .answer_approval(pending.approval_id, false)
        .await
        .unwrap();
    let CoreIpcResponse::Error { message, .. } = answer_of(call).await else {
        panic!("a rejected action must not look like a success");
    };
    assert!(message.contains("not executed"), "{message}");
    assert_eq!(desk.control.status().await.unwrap().state, SessionState::Ready);

    let call = desk.submit(&lease, "ignored", click()).await;
    desk.pending().await;
    let CoreIpcResponse::Error { message, .. } = answer_of(call).await else {
        panic!("an expired action must not look like a success");
    };
    assert!(message.contains("expired"), "{message}");
    assert_eq!(desk.control.status().await.unwrap().state, SessionState::Ready);
    assert!(desk.fake.recorded().is_empty());

    let call = desk.submit(&lease, "approved", click()).await;
    let pending = desk.pending().await;
    desk.control
        .answer_approval(pending.approval_id, true)
        .await
        .unwrap();
    assert!(matches!(answer_of(call).await, CoreIpcResponse::Submitted { .. }));
}

#[tokio::test]
async fn batch_is_approved_or_rejected_as_a_whole() {
    let desk = desk(Duration::from_secs(30)).await;
    let _window = desk.control.register_approver();
    let lease = desk.lease().await;
    let batch = || CoreAction::Batch {
        steps: vec![
            click(),
            CoreAction::Key {
                chord: vec!["Enter".into()],
            },
        ],
    };

    let call = desk.submit(&lease, "rejected", batch()).await;
    let pending = desk.pending().await;
    assert_eq!(pending.effect.as_deref(), Some("1. Click: 50%, 50%\n2. Press Enter"));
    assert_eq!(CoreAction::Batch { steps: pending.steps }, batch());
    desk.control
        .answer_approval(pending.approval_id, false)
        .await
        .unwrap();
    let CoreIpcResponse::BatchSubmitted { receipt } = answer_of(call).await else {
        panic!("batch callers get a batch receipt");
    };
    assert_eq!(receipt.items[0].outcome, StepOutcome::Failed);
    assert_eq!(receipt.items[0].code.as_deref(), Some("confirmation_cancelled"));
    assert_eq!(receipt.items[1].outcome, StepOutcome::Skipped);
    assert!(desk.fake.recorded().is_empty());

    let call = desk.submit(&lease, "approved", batch()).await;
    let pending = desk.pending().await;
    desk.control
        .answer_approval(pending.approval_id, true)
        .await
        .unwrap();
    let CoreIpcResponse::BatchSubmitted { receipt } = answer_of(call).await else {
        panic!("batch callers get a batch receipt");
    };
    assert!(
        receipt.items.iter().all(|item| item.outcome == StepOutcome::Executed),
        "{receipt:?}"
    );
    assert_eq!(desk.fake.recorded().len(), 2);
}

#[tokio::test]
async fn approving_in_our_window_gives_the_focus_back_first() {
    let desk = desk(Duration::from_secs(30)).await;
    let _window = desk.control.register_approver();
    let lease = desk.lease().await;

    let call = desk.submit(&lease, "one", click()).await;
    let pending = desk.pending().await;
    desk.fake.set_active_window(Some(window("approval-window")));
    desk.control
        .answer_approval(pending.approval_id, true)
        .await
        .unwrap();
    let response = answer_of(call).await;
    assert!(matches!(response, CoreIpcResponse::Submitted { .. }), "{response:?}");
    let front = desk.control.observe(CaptureRequest::default()).await.unwrap();
    assert_eq!(front.active_window.unwrap().id, "editor");

    // A window that is gone cannot receive the approved action.
    let call = desk.submit(&lease, "two", click()).await;
    let pending = desk.pending().await;
    desk.fake.set_windows(Some(Vec::new()));
    desk.fake.set_active_window(Some(window("approval-window")));
    let before = desk.fake.recorded().len();
    desk.control
        .answer_approval(pending.approval_id, true)
        .await
        .unwrap();
    assert!(!matches!(answer_of(call).await, CoreIpcResponse::Submitted { .. }));
    assert_eq!(desk.fake.recorded().len(), before);
}

#[tokio::test]
async fn direct_actions_use_the_same_approval() {
    let desk = desk(Duration::from_secs(30)).await;
    let _window = desk.control.register_approver();
    let lease = desk.lease().await;
    desk.fake.set_active_window(Some(window("other")));
    let send = |command: &'static str| {
        let (server, lease) = (desk.server.clone(), lease.clone());
        let envelope = desk.envelope(command);
        async move {
            let envelope = envelope.await;
            tokio::spawn(async move {
                server
                    .core_request(CoreIpcRequest::DesktopDirect {
                        lease: Some(lease),
                        envelope: Some(envelope),
                        request: DesktopDirect::FocusWindow {
                            window: "editor".into(),
                        },
                    })
                    .await
            })
        }
    };
    for (command, approve) in [("rejected", false), ("approved", true)] {
        let call = send(command).await;
        let pending = desk.pending().await;
        desk.control
            .answer_approval(pending.approval_id, approve)
            .await
            .unwrap();
        let CoreIpcResponse::DesktopDirect(DesktopDirectResponse::Outcome(outcome)) =
            answer_of(call).await
        else {
            panic!("direct callers get an outcome");
        };
        assert_eq!(outcome.ok, approve, "{outcome:?}");
    }
}

#[tokio::test]
async fn cancelling_the_task_withdraws_the_approval() {
    let desk = desk(Duration::from_secs(30)).await;
    let _window = desk.control.register_approver();
    let lease = desk.lease().await;
    let call = desk.submit(&lease, "one", click()).await;
    let pending = desk.pending().await;
    desk.control.stop().await.unwrap();
    assert!(!matches!(answer_of(call).await, CoreIpcResponse::Submitted { .. }));
    assert!(desk.control.answer_approval(pending.approval_id, true).await.is_err());
    assert!(desk.fake.recorded().is_empty());
}

#[tokio::test]
async fn local_ipc_shows_and_answers_approvals_but_core_callers_cannot() {
    use kiki_dive_runtime::daemon::{IpcRequest, LocalIpcClient, spawn_ipc_server};

    let desk = desk(Duration::from_secs(30)).await;
    #[cfg(windows)]
    let endpoint = std::path::PathBuf::from(format!(r"\\.\pipe\deskdive-{}", uuid::Uuid::new_v4()));
    #[cfg(not(windows))]
    let endpoint = desk.dir.path().join("ipc").join("d.sock");
    let serving = spawn_ipc_server(endpoint.clone(), desk.server.clone()).unwrap();
    let client = LocalIpcClient::new(endpoint);

    let lease = desk.lease().await;
    // A viewer that did not offer to show approvals does not count as one.
    let viewer = client.subscribe_control_state(false).await.unwrap();
    let call = desk.submit(&lease, "nobody", click()).await;
    assert!(matches!(answer_of(call).await, CoreIpcResponse::Error { .. }));
    drop(viewer);

    let mut window = client.subscribe_control_state(true).await.unwrap();
    assert_eq!(window.recv().await.unwrap().pending_approval, None);
    let call = desk.submit(&lease, "asked", click()).await;
    let pending = timeout(SOON, async {
        loop {
            if let Some(pending) = window.recv().await.unwrap().pending_approval {
                break pending;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        client.control_state().await.unwrap().pending_approval,
        Some(pending.clone())
    );
    let wrong = client.respond_approval(uuid::Uuid::new_v4(), true).await;
    assert!(wrong.unwrap_err().to_string().contains("approval_not_pending"));
    client.respond_approval(pending.approval_id, true).await.unwrap();
    assert!(matches!(answer_of(call).await, CoreIpcResponse::Submitted { .. }));

    // Closing the window ends the ability to ask.
    drop(window);
    timeout(SOON, async {
        loop {
            let call = desk.submit(&lease, &uuid::Uuid::new_v4().to_string(), click()).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            if call.is_finished() {
                break;
            }
            let pending = desk.pending().await;
            let _ = desk.control.answer_approval(pending.approval_id, false).await;
        }
    })
    .await
    .expect("a closed window must stop counting as an approver");

    // Bridges and remote callers speak the core request set.
    let answer = IpcRequest::ApprovalRespond {
        approval_id: uuid::Uuid::new_v4(),
        approve: true,
    };
    let bytes = rmp_serde::to_vec_named(&answer).unwrap();
    assert!(rmp_serde::from_slice::<CoreIpcRequest>(&bytes).is_err());
    serving.abort();
}

// ---------------------------------------------------------------------------
// The look of the feedback layer
// ---------------------------------------------------------------------------

#[derive(Default)]
struct LookOverlay {
    inner: NoopOverlay,
    looks: Mutex<Vec<String>>,
    shown: Mutex<Vec<kiki_dive_contract::RuntimeEventPayload>>,
    demonstrated: Mutex<Vec<kiki_dive_contract::RuntimeEventPayload>>,
}

impl LookOverlay {
    fn last(&self, prefix: &str) -> Option<String> {
        let looks = self.looks.lock().unwrap();
        looks.iter().rev().find(|look| look.starts_with(prefix)).cloned()
    }
}

impl Overlay for LookOverlay {
    fn presentation_slot(&self) -> &PresentationSlot {
        self.inner.presentation_slot()
    }

    fn set_feedback_scene(&self, scene: Option<&str>) {
        self.looks.lock().unwrap().push(format!("scene {scene:?}"));
    }

    fn set_ui_pack(&self, _: &std::path::Path, pack_id: Option<&str>) -> Result<(), String> {
        self.looks.lock().unwrap().push(format!("pack {pack_id:?}"));
        match pack_id {
            Some("gone") => Err("没有这个外观包".into()),
            _ => Ok(()),
        }
    }

    fn runtime_event(&self, event: kiki_dive_contract::RuntimeEvent) {
        let events = if event.session_id == FEEDBACK_PREVIEW_SESSION {
            &self.demonstrated
        } else {
            &self.shown
        };
        events.lock().unwrap().push(event.payload);
    }

    fn begin_feedback_preview(
        &self,
        config: Option<InputFeedbackConfig>,
    ) -> BoxFuture<'_, Result<InputFeedbackConfig, OverlayError>> {
        self.looks.lock().unwrap().push("preview begins".into());
        Box::pin(async { Ok(config.unwrap_or_default()) })
    }

    fn end_feedback_preview(&self) {
        self.looks.lock().unwrap().push("preview ends".into());
    }

    fn uses_unified_feedback(&self) -> bool {
        true
    }

    fn present(&self, _: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }

    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        futures::stream::pending().boxed()
    }

    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }

    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn scene_and_ui_pack_settings_reach_the_overlay() {
    let overlay = Arc::new(LookOverlay::default());
    let dir = tempfile::tempdir().unwrap();
    let control = start_control(
        ControlConfig {
            start_powered_on: false,
            ..quiet_config()
        },
        Arc::new(FakeDesktop::new()),
        overlay.clone(),
        None,
        build_models(&Default::default()).unwrap(),
    )
    .await
    .unwrap();
    let mut app = AppConfig::default();
    app.ui.plugins.active_ui_pack = Some("neon".into());
    let server = DaemonServer::new(
        control.clone(),
        overlay.clone(),
        dir.path().join("config.toml"),
        &app,
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    assert_eq!(overlay.last("pack").as_deref(), Some(r#"pack Some("neon")"#));
    std::fs::write(
        dir.path().join("config.toml"),
        "version = 1\n[control]\nwake_words = [\"kiki\"]\n[ui.plugins]\nactive_ui_pack = \"paper\"\n",
    )
    .unwrap();
    let applied = server.request(kiki_dive_runtime::daemon::IpcRequest::ControlApplyConfig).await;
    assert!(
        matches!(applied, kiki_dive_runtime::daemon::IpcResponse::Accepted),
        "both are in force without a restart: {applied:?}"
    );
    assert_eq!(overlay.last("pack").as_deref(), Some(r#"pack Some("paper")"#));
    std::fs::write(
        dir.path().join("config.toml"),
        "version = 1\n[control]\nwake_words = [\"kiki\"]\n[ui.plugins]\nactive_ui_pack = \"gone\"\n",
    )
    .unwrap();
    let applied = server.request(kiki_dive_runtime::daemon::IpcRequest::ControlApplyConfig).await;
    let kiki_dive_runtime::daemon::IpcResponse::ConfigApplied(report) = applied else {
        panic!("a pack that is not in use is told: {applied:?}");
    };
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(report.failed[0].describe(), "外观包：没有这个外观包");

    control.note_browser_run(true);
    until("the browser scene", || {
        overlay.last("scene").as_deref() == Some(r#"scene Some("ego")"#)
    })
    .await;
    control.note_browser_run(false);
    until("the plain scene", || overlay.last("scene").as_deref() == Some("scene None")).await;
}

#[tokio::test]
async fn a_browser_script_run_elsewhere_is_shown_until_its_connection_closes() {
    use kiki_dive_runtime::daemon::{LocalIpcClient, spawn_ipc_server};

    let overlay = Arc::new(LookOverlay::default());
    let dir = tempfile::tempdir().unwrap();
    let control = start_control(
        ControlConfig {
            start_powered_on: false,
            ..quiet_config()
        },
        Arc::new(FakeDesktop::new()),
        overlay.clone(),
        None,
        build_models(&Default::default()).unwrap(),
    )
    .await
    .unwrap();
    let server = DaemonServer::new(
        control,
        overlay.clone(),
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    #[cfg(windows)]
    let endpoint = std::path::PathBuf::from(format!(r"\\.\pipe\deskdive-{}", uuid::Uuid::new_v4()));
    #[cfg(not(windows))]
    let endpoint = dir.path().join("ipc").join("d.sock");
    let serving = spawn_ipc_server(endpoint.clone(), server.clone()).unwrap();
    let client = LocalIpcClient::new(endpoint);
    let browser = || overlay.last("scene").as_deref() == Some(r#"scene Some("ego")"#);
    let steps = || {
        let shown = overlay.shown.lock().unwrap();
        let steps = shown.iter().filter(|event| {
            matches!(event, kiki_dive_contract::RuntimeEventPayload::BrowserStep { summary, .. } if summary.is_empty())
        });
        steps.count()
    };

    let first = client.show_browser_run().await.unwrap();
    until("the browser scene", || browser()).await;
    assert_eq!(steps(), 1);
    let second = client.show_browser_run().await.unwrap();
    until("the second script", || steps() == 2).await;
    drop(first);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(browser(), "the other one still runs");
    drop(second);
    until("the plain scene", || overlay.last("scene").as_deref() == Some("scene None")).await;

    server.cancellation_token().cancel();
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn looking_and_waiting_are_shown() {
    use kiki_dive_contract::RuntimeEventPayload::{Observe, Wait};
    let overlay = Arc::new(LookOverlay::default());
    let control = start_control(
        ControlConfig {
            start_powered_on: false,
            ..quiet_config()
        },
        Arc::new(FakeDesktop::new()),
        overlay.clone(),
        None,
        build_models(&Default::default()).unwrap(),
    )
    .await
    .unwrap();
    let frame = control.observe(CaptureRequest::default()).await.unwrap();
    assert!(
        matches!(overlay.shown.lock().unwrap().as_slice(), [Observe { .. }]),
        "{:?}",
        overlay.shown.lock().unwrap()
    );

    let status = control.status().await.unwrap();
    let envelope = Envelope {
        session_id: status.session_id,
        generation_id: status.generation_id,
        scene_revision: status.scene_revision,
        seq: status.next_seq,
        command_id: "wait".into(),
        observation_id: Some(frame.observation_id),
    };
    control
        .submit(
            envelope,
            kiki_dive_runtime::control::Update::Ready(kiki_dive_runtime::control::Action::Wait(
                Duration::from_millis(30),
            )),
        )
        .await
        .unwrap();
    let shown = overlay.shown.lock().unwrap();
    assert!(
        shown.iter().any(|event| matches!(
            event,
            Wait {
                duration_ms: 30,
                elapsed_ms: 0,
                ..
            }
        )),
        "{shown:?}"
    );
}

/// The kinds of demonstration events, with runs of one kind counted once.
fn kinds(events: &[kiki_dive_contract::RuntimeEventPayload]) -> Vec<String> {
    let mut kinds: Vec<_> = events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap()["topic"].as_str().unwrap().to_owned())
        .collect();
    kinds.dedup();
    kinds
}

async fn preview_desk() -> (Arc<LookOverlay>, FakeDesktop, ControlHandle, kiki_dive_runtime::delivery::RuntimeEventHub) {
    let monitor = |id: &str, x, width, primary| divekit_contract::MonitorInfo {
        id: id.into(),
        bounds: divekit_contract::Rect {
            x,
            y: 0,
            width,
            height: 800,
        },
        scale_factor: 1.0,
        primary,
        work_area: None,
    };
    let fake = FakeDesktop::with_monitors(vec![
        monitor("left", -800, 800, false),
        monitor("main", 0, 1200, true),
    ])
    .unwrap();
    let overlay = Arc::new(LookOverlay::default());
    let hub = kiki_dive_runtime::delivery::RuntimeEventHub::new(64);
    let control = ControlHandle::start_with_runtime_and_direct_mode(
        ControlConfig {
            start_powered_on: false,
            ..quiet_config()
        },
        Arc::new(fake.clone()),
        overlay.clone(),
        None,
        build_models(&Default::default()).unwrap(),
        ControlRuntime {
            event_hub: Some(hub.clone()),
            ..Default::default()
        },
        DesktopDirectHostMode::Backend,
    )
    .await
    .unwrap();
    (overlay, fake, control, hub)
}

#[tokio::test(start_paused = true)]
async fn hud_preview_plays_each_enabled_piece_and_nothing_real() {
    use kiki_dive_contract::RuntimeEventPayload::{Hotkey, PointerButton};
    let (overlay, fake, control, hub) = preview_desk().await;
    let mut recorded = hub.subscribe();

    let started = Instant::now();
    let full = InputFeedbackConfig {
        edge_glow: true,
        ..Default::default()
    };
    let first = {
        let control = control.clone();
        tokio::spawn(async move { control.preview_feedback(Some(full)).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(control.preview_feedback(None).await, Err(PreviewError::Running));
    assert_eq!(first.await.unwrap(), Ok(()));
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(4) && took < Duration::from_secs(6), "{took:?}");
    let demonstrated = std::mem::take(&mut *overlay.demonstrated.lock().unwrap());
    assert_eq!(
        kinds(&demonstrated),
        [
            "pointer.move",
            "pointer.button",
            "pointer.drag",
            "scroll",
            "hotkey",
            "text",
            "wait",
            "observe",
            "annotation.draw",
            "session.state",
        ]
    );
    let clicked = demonstrated.iter().find_map(|event| match event {
        PointerButton { point, .. } => Some(*point),
        _ => None,
    });
    // The middle of the right-hand display, on a canvas that spans both.
    let clicked = clicked.unwrap();
    assert!((clicked.x - 0.7).abs() < 0.01 && (clicked.y - 0.5).abs() < 0.01, "{clicked:?}");
    assert_eq!(overlay.last("preview").as_deref(), Some("preview ends"));

    let some = InputFeedbackConfig {
        pointer_cursor: false,
        pointer_trail: false,
        pointer_drag: false,
        pointer_scroll: false,
        text_input: false,
        wait_and_observe: false,
        annotations: false,
        ..Default::default()
    };
    control.preview_feedback(Some(some.clone())).await.unwrap();
    let demonstrated = std::mem::take(&mut *overlay.demonstrated.lock().unwrap());
    assert!(
        matches!(&demonstrated[..], [PointerButton { .. }, Hotkey { .. }]),
        "{demonstrated:?}"
    );

    let none = InputFeedbackConfig {
        pointer_clicks: false,
        keystrokes: false,
        ..some
    };
    assert_eq!(
        control.preview_feedback(Some(none)).await,
        Err(PreviewError::NothingEnabled)
    );
    let broken = InputFeedbackConfig {
        scale: 9.0,
        ..Default::default()
    };
    assert!(matches!(
        control.preview_feedback(Some(broken)).await,
        Err(PreviewError::InvalidConfig(_))
    ));

    assert!(fake.recorded().is_empty(), "{:?}", fake.recorded());
    assert!(overlay.shown.lock().unwrap().is_empty());
    assert!(recorded.try_recv().is_err(), "a demonstration is not part of any session");
}

#[tokio::test]
async fn hud_preview_yields_to_a_task_and_is_refused_during_one() {
    let (overlay, _fake, control, _hub) = preview_desk().await;
    let preview = {
        let control = control.clone();
        tokio::spawn(async move { control.preview_feedback(None).await })
    };
    until("the demonstration", || !overlay.demonstrated.lock().unwrap().is_empty()).await;
    control.note_browser_run(true);
    assert_eq!(
        timeout(Duration::from_secs(1), preview).await.unwrap().unwrap(),
        Err(PreviewError::Interrupted)
    );
    assert_eq!(overlay.last("preview").as_deref(), Some("preview ends"));
    assert_eq!(control.preview_feedback(None).await, Err(PreviewError::Busy));

    control.note_browser_run(false);
    let again = {
        let control = control.clone();
        tokio::spawn(async move { control.preview_feedback(None).await })
    };
    until("the next demonstration", || {
        overlay.last("preview").as_deref() == Some("preview begins")
    })
    .await;
    control.stop().await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(1), again).await.unwrap().unwrap(),
        Err(PreviewError::Interrupted)
    );
}

#[tokio::test]
async fn hud_preview_without_a_hud_says_so_over_ipc() {
    use kiki_dive_runtime::daemon::{IpcRequest, IpcResponse};
    let desk = desk(Duration::from_secs(30)).await;
    // The request of a caller that names no settings.
    let request: IpcRequest =
        serde_json::from_value(serde_json::json!({ "overlay_preview": {} })).unwrap();
    assert_eq!(request, IpcRequest::OverlayPreview { feedback: None });
    let answer = desk.server.request(request).await;
    let IpcResponse::Error { code, message } = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(code, "preview_unavailable");
    assert_eq!(message, "当前环境没有可显示的 HUD，无法试看");
}

// ---------------------------------------------------------------------------
// Being heard
// ---------------------------------------------------------------------------

type Heard = Result<SpeechEvent, ModelError>;

/// A recognizer and a microphone whose failures the test decides.
#[derive(Default)]
struct Ears {
    listeners: Mutex<Vec<UnboundedSender<Heard>>>,
    opened: AtomicUsize,
    refuse: Mutex<Option<fn() -> ModelError>>,
    unplugged: AtomicBool,
    playing: AtomicBool,
    flushed: AtomicUsize,
    prompts: Mutex<Vec<UnboundedSender<Result<BrainEvent, ModelError>>>>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Ears {
    fn say(&self, event: Heard) {
        self.listeners
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .unbounded_send(event)
            .unwrap();
    }

    fn opened(&self) -> usize {
        self.opened.load(Ordering::SeqCst)
    }

    async fn start(self: &Arc<Self>, capabilities: ModelCapabilities) -> ControlHandle {
        self.start_with(capabilities, ControlRuntime::default()).await
    }

    async fn start_with(
        self: &Arc<Self>,
        capabilities: ModelCapabilities,
        runtime: ControlRuntime,
    ) -> ControlHandle {
        ControlHandle::start_with_runtime(
            ControlConfig {
                start_powered_on: true,
                ..quiet_config()
            },
            Arc::new(FakeDesktop::new()),
            Arc::new(NoopOverlay::new()),
            Some(self.clone()),
            ModelBundle {
                speech: self.clone(),
                brain: self.clone(),
                capabilities,
                ..build_models(&Default::default()).unwrap()
            },
            runtime,
        )
        .await
        .unwrap()
    }
}

fn hearing() -> ModelCapabilities {
    ModelCapabilities {
        speech_input: true,
        ..Default::default()
    }
}

impl Speech for Ears {
    fn open(&self, _: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = *self.refuse.lock().unwrap() {
            return futures::stream::iter([Err(error())]).boxed();
        }
        let (tx, rx) = unbounded();
        self.listeners.lock().unwrap().push(tx);
        // The recognizer ends with its microphone.
        rx.take_until(pcm.for_each(|_| async {})).boxed()
    }
}

impl AudioBackend for Ears {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        if self.unplugged.load(Ordering::SeqCst) {
            return futures::stream::iter([Err(AudioError::Unavailable("unplugged".into()))])
                .boxed();
        }
        futures::stream::pending().boxed()
    }

    fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async { Ok(()) })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        self.playing.store(false, Ordering::SeqCst);
        self.flushed.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn is_playing(&self) -> bool {
        self.playing.load(Ordering::SeqCst)
    }
}

impl Brain for Ears {
    fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let (tx, rx) = unbounded();
        self.prompts.lock().unwrap().push(tx);
        let asked = self.asked.clone();
        let record = input.filter_map(move |item| {
            if let BrainInput::Text(text) = item {
                asked.lock().unwrap().push(text);
            }
            async { None }
        });
        futures::stream::select(record, rx).boxed()
    }
}

#[tokio::test]
async fn one_failed_utterance_does_not_end_listening() {
    let ears = Arc::new(Ears::default());
    let control = ears.start(hearing()).await;
    let mut surface = control.surface();
    surface_where(&mut surface, "listening", |s| s.speech.state == SpeechListenState::Listening)
        .await;

    ears.say(Err(ModelError::Transport("HTTP 500".into())));
    let failed = surface_where(&mut surface, "recovery", |s| {
        s.speech.state == SpeechListenState::Recovering
    })
    .await;
    assert_eq!(failed.speech.fault, Some(SpeechListenFault::Recognition));
    assert!(failed.speech.detail.unwrap().contains("HTTP 500"));

    surface_where(&mut surface, "listening again", |s| {
        s.speech.state == SpeechListenState::Listening
    })
    .await;
    assert_eq!(ears.opened(), 2);
    ears.say(Ok(SpeechEvent::Final("打开设置".into())));
    until("the next utterance", || {
        *ears.asked.lock().unwrap() == ["打开设置"]
    })
    .await;
    surface_where(&mut surface, "a clean record", |s| s.speech.consecutive_failures == 0).await;
}

#[tokio::test]
async fn silence_past_the_recognizer_deadline_never_counts_as_a_failure() {
    let ears = Arc::new(Ears::default());
    let control = ears.start(hearing()).await;
    for round in 1..=20 {
        until("the recognizer", || ears.opened() == round).await;
        ears.say(Err(ModelError::DeadlineExceeded));
    }
    until("the last rollover", || ears.opened() == 21).await;
    let state = control.surface().borrow().speech.clone();
    assert_eq!(state.state, SpeechListenState::Listening);
    assert_eq!(state.consecutive_failures, 0);
}

#[tokio::test(start_paused = true)]
async fn listening_gives_up_after_repeated_failures_until_asked_again() {
    let ears = Arc::new(Ears::default());
    ears.unplugged.store(true, Ordering::SeqCst);
    let control = ears.start(hearing()).await;
    let mut surface = control.surface();
    let failed = timeout(
        Duration::from_secs(120),
        surface.wait_for(|s| s.speech.state == SpeechListenState::Failed),
    )
    .await
    .expect("retries are bounded")
    .unwrap()
    .clone();
    assert_eq!(failed.speech.fault, Some(SpeechListenFault::Microphone));
    assert!(failed.speech.detail.unwrap().contains("unplugged"));
    let attempts = ears.opened();
    assert!((3..=12).contains(&attempts), "{attempts}");
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(ears.opened(), attempts, "a terminal failure stays terminal");

    ears.unplugged.store(false, Ordering::SeqCst);
    assert!(control.ensure_speech_listening().await.unwrap());
    surface
        .wait_for(|s| s.speech.state == SpeechListenState::Listening)
        .await
        .unwrap();
}

#[tokio::test]
async fn another_brain_leaves_the_open_microphone_alone() {
    let ears = Arc::new(Ears::default());
    let control = ears.start(hearing()).await;
    until("the recognizer", || ears.opened() == 1).await;
    let brain: Arc<dyn Brain> = ears.clone();
    assert!(
        control
            .rebind_models(None, Some((brain, hearing())), None)
            .await
            .unwrap(),
        "still listening"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(ears.opened(), 1);

    assert!(control.rebind_models(Some((ears.clone(), true)), None, None).await.unwrap());
    until("another recognizer", || ears.opened() == 2).await;
    ears.say(Ok(SpeechEvent::Final("打开设置".into())));
    until("the task", || *ears.asked.lock().unwrap() == ["打开设置"]).await;
}

#[tokio::test]
async fn misconfigured_recognition_is_reported_without_retrying() {
    let ears = Arc::new(Ears::default());
    *ears.refuse.lock().unwrap() = Some(|| ModelError::Config("no key".into()));
    let control = ears.start(hearing()).await;
    let state = surface_where(&mut control.surface(), "a terminal failure", |s| {
        s.speech.state == SpeechListenState::Failed
    })
    .await;
    assert_eq!(state.speech.fault, Some(SpeechListenFault::Configuration));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(ears.opened(), 1);
}

#[tokio::test]
async fn spoken_stop_ends_the_task_but_not_the_assistant() {
    let ears = Arc::new(Ears::default());
    let control = ears.start(hearing()).await;
    let epoch = control.status().await.unwrap().execution_epoch;
    for (heard, rest) in [
        (SpeechEvent::Partial("停".into()), Some("停")),
        (SpeechEvent::Final("Stop!".into()), None),
        (SpeechEvent::Final("取消".into()), None),
    ] {
        ears.say(Ok(SpeechEvent::Final("打开设置".into())));
        until("the task", || !ears.asked.lock().unwrap().is_empty()).await;
        let flushed = ears.flushed.load(Ordering::SeqCst);
        ears.say(Ok(heard));
        if let Some(rest) = rest {
            ears.say(Ok(SpeechEvent::Final(rest.into())));
        }
        until("playback to stop", || ears.flushed.load(Ordering::SeqCst) > flushed).await;
        timeout(SOON, async {
            while control.status().await.unwrap().state != SessionState::Listening {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the assistant keeps listening");
        assert_eq!(control.status().await.unwrap().execution_epoch, epoch);
        assert_eq!(*ears.asked.lock().unwrap(), ["打开设置"], "stop is not a request");
        ears.asked.lock().unwrap().clear();
    }
    assert_eq!(ears.opened(), 1, "the microphone never closed");
}

#[tokio::test]
async fn ending_a_callers_work_leaves_the_microphone_open() {
    let ears = Arc::new(Ears::default());
    let control = ears.start(hearing()).await;
    let _window = control.register_approver();
    control
        .set_execution_mode(ExecutionMode::StepConfirm)
        .await
        .unwrap();
    for (round, end) in ["reject", "release", "expire"].into_iter().enumerate() {
        let holder = ClientIdentity::new("remote", GrantOwner::Cli, None);
        let ttl = (end == "expire").then_some(Duration::from_millis(300));
        let lease = control
            .acquire_lease(holder.clone(), divekit_contract::InputDomain::local_desktop(), ttl)
            .await
            .unwrap()
            .unwrap();
        let frame = control.observe(CaptureRequest::default()).await.unwrap();
        let status = control.status().await.unwrap();
        let envelope = Envelope {
            session_id: status.session_id,
            generation_id: status.generation_id,
            scene_revision: status.scene_revision,
            seq: status.next_seq,
            command_id: end.into(),
            observation_id: Some(frame.observation_id),
        };
        let (caller, presented) = (control.clone(), lease.clone());
        let call = tokio::spawn(async move {
            caller.submit_core_with_lease(presented, envelope, click()).await
        });
        let pending = surface_where(&mut control.surface(), "an approval", |state| {
            state.pending_approval.is_some()
        })
        .await
        .pending_approval
        .unwrap();
        match end {
            "reject" => control
                .answer_approval(pending.approval_id, false)
                .await
                .unwrap(),
            "release" => {
                control.release_lease(lease.lease_id, holder.clone()).await.unwrap();
            }
            _ => {}
        }
        let answer = timeout(SOON, call).await.unwrap().unwrap();
        assert!(
            !matches!(answer, Ok(kiki_dive_runtime::control::ResultMsg::Executed { .. })),
            "{end}: {answer:?}"
        );
        assert_eq!(
            control.status().await.unwrap().state,
            SessionState::Listening,
            "{end}"
        );
        assert_eq!(ears.opened(), 1, "{end} closed the microphone");
        let _ = control.release_lease(lease.lease_id, holder).await;
        control
            .set_execution_mode(ExecutionMode::Standard)
            .await
            .unwrap();
        ears.say(Ok(SpeechEvent::Final("打开设置".into())));
        until("the next command", || ears.asked.lock().unwrap().len() == round + 1).await;
        ears.say(Ok(SpeechEvent::Final("取消".into())));
        timeout(SOON, async {
            while control.status().await.unwrap().state != SessionState::Listening {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        control
            .set_execution_mode(ExecutionMode::StepConfirm)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn sentence_that_begins_like_a_stop_still_becomes_a_command() {
    let ears = Arc::new(Ears::default());
    let _control = ears.start(hearing()).await;
    ears.playing.store(true, Ordering::SeqCst);
    ears.say(Ok(SpeechEvent::Partial("停".into())));
    ears.say(Ok(SpeechEvent::Final("停在第三页".into())));
    until("the command", || *ears.asked.lock().unwrap() == ["停在第三页"]).await;
    assert!(ears.flushed.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn wake_word_settings_apply_to_the_running_listener() {
    let ears = Arc::new(Ears::default());
    let control = ears.start(hearing()).await;
    let settings = |wake_enabled| SpeechInputConfig {
        wake_enabled,
        wake_words: vec!["小基".into()],
        early_asr_ms: 600,
        min_silence_ms: 700,
        min_speech_ms: 100,
        barge_in: true,
    };
    control.set_speech_input(settings(true)).await.unwrap();
    surface_where(&mut control.surface(), "the wake word", |s| {
        s.speech.wake_enabled && s.speech.state == SpeechListenState::Listening
    })
    .await;
    assert_eq!(ears.opened(), 2, "endpointing needs a fresh recognizer");
    ears.say(Ok(SpeechEvent::Final("打开设置".into())));
    ears.say(Ok(SpeechEvent::Final("小基，打开设置".into())));
    until("the addressed command", || !ears.asked.lock().unwrap().is_empty()).await;
    assert_eq!(*ears.asked.lock().unwrap(), ["打开设置"]);

    control.set_speech_input(settings(true)).await.unwrap();
    assert_eq!(ears.opened(), 2, "unchanged settings do not disturb listening");
}

#[tokio::test]
async fn speaking_interrupts_a_running_task_only_while_barge_in_is_on() {
    let speech_input = |barge_in: bool| {
        let source = format!("version = 1\n[audio_input.duplex]\nbarge_in = {barge_in}\n");
        SpeechInputConfig::from(&AppConfig::from_toml_str(&source).unwrap())
    };
    let ears = Arc::new(Ears::default());
    let control = ears.start(hearing()).await;
    let asked = |count| {
        let ears = ears.clone();
        async move { until("the task", || ears.asked.lock().unwrap().len() == count).await }
    };
    let listening = |what: &'static str| {
        let control = control.clone();
        async move {
            timeout(SOON, async {
                while control.status().await.unwrap().state != SessionState::Listening {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect(what);
        }
    };
    ears.say(Ok(SpeechEvent::Final("打开设置".into())));
    asked(1).await;

    control.set_speech_input(speech_input(false)).await.unwrap();
    assert_eq!(ears.opened(), 1, "the switch needs no fresh recognizer");
    let task = control.status().await.unwrap();
    assert_eq!(task.state, SessionState::Running);
    ears.say(Ok(SpeechEvent::SpeechStarted));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let during = control.status().await.unwrap();
    assert_eq!(
        (during.state, during.generation_id),
        (SessionState::Running, task.generation_id)
    );
    ears.say(Ok(SpeechEvent::Final("查看邮件".into())));
    asked(2).await;

    // The task ends on its own in the middle of the next sentence.
    ears.say(Ok(SpeechEvent::SpeechStarted));
    tokio::time::sleep(Duration::from_millis(50)).await;
    ears.prompts.lock().unwrap().last().unwrap().unbounded_send(Ok(BrainEvent::Finished)).unwrap();
    listening("the end of the task").await;
    ears.say(Ok(SpeechEvent::Final("关闭窗口".into())));
    asked(3).await;
    assert_eq!(*ears.asked.lock().unwrap(), ["打开设置", "查看邮件", "关闭窗口"]);

    control.set_speech_input(speech_input(true)).await.unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    ears.say(Ok(SpeechEvent::SpeechStarted));
    listening("the interruption").await;
    assert_eq!(ears.opened(), 1);
}

#[cfg(feature = "voice-hub")]
#[tokio::test]
async fn speech_goes_to_the_attached_conversation_and_nowhere_else() {
    use kiki_dive_contract::voice_hub::VoiceHostKind;
    use kiki_dive_runtime::models::voice::VoiceRuntime;
    let dir = tempfile::tempdir().unwrap();
    let voice = VoiceRuntime::new_with_power(
        dir.path().to_path_buf(),
        &AppConfig::default().voice,
        VoiceHostKind::Embedded,
        true,
    );
    let ears = Arc::new(Ears::default());
    let runtime = || ControlRuntime {
        voice_runtime: Some(voice.clone()),
        ..Default::default()
    };
    let _control = ears.start_with(hearing(), runtime()).await;
    let mut conversation = voice.subscribe_speech_final();
    ears.say(Ok(SpeechEvent::Final("打开设置".into())));
    let heard = timeout(SOON, conversation.recv()).await.unwrap().unwrap();
    assert_eq!(heard.text, "打开设置");
    assert!(ears.asked.lock().unwrap().is_empty(), "one utterance, one assistant");

    // Nobody attached: the resident assistant answers.
    drop(conversation);
    ears.say(Ok(SpeechEvent::Final("关闭设置".into())));
    until("the resident assistant", || *ears.asked.lock().unwrap() == ["关闭设置"]).await;

    // Raw audio cannot reach a text conversation, so say that instead of
    // letting a second assistant answer.
    let ears = Arc::new(Ears::default());
    let control = ears
        .start_with(
            ModelCapabilities {
                brain_audio_input: true,
                ..hearing()
            },
            runtime(),
        )
        .await;
    let _conversation = voice.subscribe_speech_final();
    ears.say(Ok(SpeechEvent::Audio(vec![6_000; 1_600])));
    let state = surface_where(&mut control.surface(), "an explicit refusal", |s| {
        s.speech.state == SpeechListenState::Failed
    })
    .await;
    assert_eq!(state.speech.fault, Some(SpeechListenFault::Configuration));
    assert!(ears.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn playback_only_closes_the_microphone_in_gate_mode() {
    use kiki_dive_contract::DuplexMode;
    use kiki_dive_runtime::audio::AudioDuplexGate;
    for (mode, heard) in [(DuplexMode::AecDuplex, true), (DuplexMode::Gate, false)] {
        let ears = Arc::new(Ears::default());
        let gate = AudioDuplexGate::new();
        gate.set_speaker_half_duplex_gate(mode == DuplexMode::Gate);
        let _control = ears
            .start_with(
                ModelCapabilities {
                    brain_audio_input: true,
                    ..hearing()
                },
                ControlRuntime {
                    duplex_gate: Some(gate),
                    ..Default::default()
                },
            )
            .await;
        ears.playing.store(true, Ordering::SeqCst);
        for _ in 0..4 {
            ears.say(Ok(SpeechEvent::Audio(
                (0..1_600).map(|n| if n % 20 < 10 { 6_000 } else { -6_000 }).collect(),
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(!ears.prompts.lock().unwrap().is_empty(), heard, "{mode:?}");
        assert_eq!(!ears.playing.load(Ordering::SeqCst), heard, "speaking over it ends it");
    }
}

// ---------------------------------------------------------------------------
// Hotkeys that keep working
// ---------------------------------------------------------------------------

/// The first listener breaks. The next ones work.
struct FlakyInput {
    inner: FakeDesktop,
    opened: AtomicUsize,
    listeners: Mutex<Vec<UnboundedSender<Result<InputEvent, DesktopError>>>>,
    /// What each listener was told to keep from the program in front.
    claims: Mutex<Vec<Arc<HotkeyClaims>>>,
}

impl FlakyInput {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: FakeDesktop::new(),
            opened: AtomicUsize::new(0),
            listeners: Mutex::default(),
            claims: Mutex::default(),
        })
    }

    /// Which of `chords` the current listener keeps to itself.
    fn claimed<'a>(&self, chords: &[&'a str]) -> Vec<&'a str> {
        let claims = self.claims.lock().unwrap().last().cloned().expect("a claiming listener");
        chords.iter().copied().filter(|chord| claims.contains(chord)).collect()
    }

    fn send(&self, event: Result<InputEvent, DesktopError>) {
        let _ = self.listeners.lock().unwrap().last().unwrap().unbounded_send(event);
    }

    fn key(&self, key: &str, pressed: bool) {
        self.send(Ok(InputEvent {
            server_time_ms: None,
            at: Instant::now(),
            source: InputSource::Physical,
            kind: InputKind::Key {
                key: key.into(),
                pressed,
            },
        }));
    }
}

impl DesktopBackend for FlakyInput {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        DesktopBackend::observe(&self.inner, request)
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        DesktopBackend::apply(&self.inner, id, primitive, token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = unbounded();
        self.listeners.lock().unwrap().push(tx);
        rx.boxed()
    }

    fn events_claiming(
        &self,
        hotkeys: Arc<HotkeyClaims>,
    ) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.claims.lock().unwrap().push(hotkeys);
        self.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        DesktopBackend::release_all_inputs(&self.inner)
    }

    fn capabilities(&self) -> divekit_desktop::desktop::Capabilities {
        DesktopBackend::capabilities(&self.inner)
    }
}

async fn next_hotkey(
    hotkeys: &mut tokio::sync::broadcast::Receiver<GlobalHotkeyEvent>,
) -> GlobalHotkeyEvent {
    timeout(SOON, hotkeys.recv()).await.unwrap().unwrap()
}

#[tokio::test]
async fn emergency_stop_survives_a_broken_input_listener() {
    for by_error in [true, false] {
        let desktop = FlakyInput::new();
        let control = start_control(
            ControlConfig {
                estop_hotkey: Some("Ctrl+Alt+S".into()),
                ptt_hotkey: Some("F9".into()),
                ..quiet_config()
            },
            desktop.clone(),
            Arc::new(NoopOverlay::new()),
            None,
            build_models(&Default::default()).unwrap(),
        )
        .await
        .unwrap();
        let mut hotkeys = control.hotkey_events().await.unwrap();
        let mut surface = control.surface();
        until("the first listener", || desktop.opened.load(Ordering::SeqCst) == 1).await;
        desktop.key("F9", true);
        assert_eq!(next_hotkey(&mut hotkeys).await, GlobalHotkeyEvent::PttPressed);

        if by_error {
            desktop.send(Err(DesktopError::Backend("hook lost".into())));
        } else {
            desktop.listeners.lock().unwrap().clear();
        }
        let broken = surface_where(&mut surface, "the failure", |s| {
            s.hotkeys.state == HotkeyMonitorState::Recovering
        })
        .await;
        assert_eq!(broken.hotkeys.failures, 1);
        assert!(broken.hotkeys.fault.is_some());
        assert_eq!(
            next_hotkey(&mut hotkeys).await,
            GlobalHotkeyEvent::PttReleased,
            "talk must not stay held when its release can no longer arrive"
        );
        until("a new listener", || desktop.opened.load(Ordering::SeqCst) == 2).await;

        desktop.key("Ctrl+Alt+S", true);
        timeout(SOON, async {
            while control.status().await.unwrap().state != SessionState::Terminated {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the emergency stop hotkey works again");
        surface_where(&mut surface, "recovery", |s| {
            s.hotkeys.state == HotkeyMonitorState::Healthy
        })
        .await;
    }
}

#[tokio::test]
async fn the_listener_keeps_exactly_the_hotkeys_in_force_to_itself() {
    const CHORDS: [&str; 6] = ["Ctrl+Alt+S", "Alt+T", "F9", "Ctrl+Shift+Space", "Ctrl+F8", "Escape"];
    let desktop = FlakyInput::new();
    let control = start_control(
        ControlConfig {
            estop_hotkey: Some("Ctrl+Alt+S".into()),
            takeover_hotkey: Some("Alt+T".into()),
            ptt_hotkey: Some("F9".into()),
            summon_hotkey: Some("Ctrl+Shift+Space".into()),
            ..quiet_config()
        },
        desktop.clone(),
        Arc::new(NoopOverlay::new()),
        None,
        build_models(&Default::default()).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(desktop.claimed(&CHORDS), CHORDS[..4]);

    let rebind = |takeover: Option<&str>, estop: Option<&str>| {
        control.set_hotkeys_config(
            None,
            takeover.map(Into::into),
            None,
            estop.map(Into::into),
            Duration::from_millis(400),
        )
    };
    rebind(Some("Ctrl+F8"), Some("Ctrl+Alt+S")).await.unwrap();
    assert_eq!(desktop.claimed(&CHORDS), ["Ctrl+Alt+S", "Ctrl+F8"]);

    desktop.send(Err(DesktopError::Backend("hook lost".into())));
    until("a new listener", || desktop.opened.load(Ordering::SeqCst) == 2).await;
    assert_eq!(desktop.claimed(&CHORDS), ["Ctrl+Alt+S", "Ctrl+F8"]);

    rebind(None, None).await.unwrap();
    assert!(desktop.claimed(&CHORDS).is_empty());
}

/// The model-free host has its own owner loop and must heal the same way.
#[tokio::test]
async fn model_free_host_regains_its_emergency_stop_too() {
    use kiki_dive_runtime::control::core_runtime::{CoreControlConfig, CoreControlHandle};
    let desktop = FlakyInput::new();
    let control = CoreControlHandle::start_deferred_claim(CoreControlConfig::default(), desktop.clone())
        .await
        .unwrap();
    let mut health = control.monitor_health();
    until("the first listener", || desktop.opened.load(Ordering::SeqCst) == 1).await;
    desktop.send(Err(DesktopError::Backend("hook lost".into())));
    timeout(SOON, health.wait_for(|h| h.state == HotkeyMonitorState::Recovering))
        .await
        .unwrap()
        .unwrap();
    until("a new listener", || desktop.opened.load(Ordering::SeqCst) == 2).await;
    let chord = "Ctrl+Alt+Shift+Backspace";
    assert_eq!(desktop.claimed(&[chord, "Alt+T"]), [chord]);
    desktop.key(chord, true);
    timeout(SOON, async {
        while control.status().await.unwrap().state != SessionState::Terminated {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the emergency stop hotkey works again");
    timeout(SOON, health.wait_for(|h| h.state == HotkeyMonitorState::Healthy))
        .await
        .unwrap()
        .unwrap();
}
