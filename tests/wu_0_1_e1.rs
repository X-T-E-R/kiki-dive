//! Form B product owner interoperability with the SDK E1 client and desktop control.
#![cfg(feature = "byok")]

use std::{
    env,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use divekit_contract::{
    CaptureRequest, ClientIdentity, CoexistencePolicy, CoreAction, CoreIpcRequest, CoreIpcResponse, Envelope,
    ExecutionEpoch, ExecutionMode, GrantOwner, InputDomain, IpcErrorCode, MouseButton, NormPoint, OperationMode,
    SessionState, Target,
};
use divekit_local_ipc::CoreLocalIpcClient;
use divekit_desktop::{
    control::{ClaimError, CoreControlConfig, CoreControlError, CoreControlHandle},
    desktop::{
        Capabilities, DesktopBackend, DesktopError, FakeDesktop, InputEvent, InputKind, InputSource,
        InterventionCapability, InterventionSource, MonitorInfo, Observation, Primitive, Receipt, Rect,
    },
};
use futures::{
    future::BoxFuture,
    stream::{self, BoxStream},
};
use image::RgbaImage;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn unique_pipe(tag: &str) -> PathBuf {
    let id = Uuid::new_v4();
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\rustcua-wu01-{tag}-{id}"))
    }
    #[cfg(unix)]
    {
        // The server makes the socket's directory private, which macOS refuses
        // for the user's temporary directory itself. Socket paths are short.
        let _ = tag;
        env::temp_dir().join("rustcua-wu01").join(id.simple().to_string())
    }
}

fn test_envelope(session_id: &str, generation_id: u64, seq: u64, obs_id: Option<u64>) -> Envelope {
    Envelope {
        session_id: session_id.to_owned(),
        generation_id,
        seq,
        command_id: format!("cmd-{seq}"),
        observation_id: obs_id,
        scene_revision: 0,
    }
}

/// Controllable in-process desktop backend for real Named Pipe / UDS `E1` tests.
///
/// Tracks every applied primitive, every `release_all_inputs()` call, optional
/// blocking of `apply` (to simulate a hung syscall or long drag), and allows
/// injecting physical input events or simulating monitor disconnect/failure.
type SyncApplyGate = Arc<(Mutex<bool>, Condvar)>;

struct ProbeDesktop {
    seq: AtomicU64,
    applied: Mutex<Vec<Primitive>>,
    typed_chars: Mutex<String>,
    chunked_text_delay_ms: AtomicU64,
    trace: Mutex<Vec<&'static str>>,
    release_calls: AtomicUsize,
    fail_releases_remaining: AtomicUsize,
    block_next_observe: AtomicBool,
    block_observe_after_apply: AtomicBool,
    observe_started: Notify,
    release_observe: Notify,
    block_next_apply: AtomicBool,
    apply_started: Notify,
    release_apply: Notify,
    sync_block_apply: Mutex<Option<SyncApplyGate>>,
    contend_held_on_sync_apply: AtomicBool,
    inline_sync_apply: AtomicBool,
    sync_apply_saw_cancelled: AtomicBool,
    shared_held_lock: Arc<Mutex<()>>,
    sync_apply_entered: Notify,
    event_subscribers: Mutex<Vec<mpsc::UnboundedSender<Result<InputEvent, DesktopError>>>>,
}

impl ProbeDesktop {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            seq: AtomicU64::new(0),
            applied: Mutex::new(Vec::new()),
            typed_chars: Mutex::new(String::new()),
            chunked_text_delay_ms: AtomicU64::new(0),
            trace: Mutex::new(Vec::new()),
            release_calls: AtomicUsize::new(0),
            fail_releases_remaining: AtomicUsize::new(0),
            block_next_observe: AtomicBool::new(false),
            block_observe_after_apply: AtomicBool::new(false),
            observe_started: Notify::new(),
            release_observe: Notify::new(),
            block_next_apply: AtomicBool::new(false),
            apply_started: Notify::new(),
            release_apply: Notify::new(),
            sync_block_apply: Mutex::new(None),
            contend_held_on_sync_apply: AtomicBool::new(false),
            inline_sync_apply: AtomicBool::new(false),
            sync_apply_saw_cancelled: AtomicBool::new(false),
            shared_held_lock: Arc::new(Mutex::new(())),
            sync_apply_entered: Notify::new(),
            event_subscribers: Mutex::new(Vec::new()),
        })
    }

    fn record_trace(&self, label: &'static str) {
        self.trace.lock().unwrap_or_else(|e| e.into_inner()).push(label);
    }

    fn trace_log(&self) -> Vec<&'static str> {
        self.trace.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn send_physical(&self, kind: InputKind) {
        let event = InputEvent {
            source: InputSource::Physical,
            at: tokio::time::Instant::now(),
            server_time_ms: None,
            kind,
        };
        let mut subs = self.event_subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|tx| tx.send(Ok(event.clone())).is_ok());
    }

    fn fail_monitor(&self, reason: &str) {
        let subs = std::mem::take(&mut *self.event_subscribers.lock().unwrap_or_else(|e| e.into_inner()));
        for tx in subs {
            let _ = tx.send(Err(DesktopError::Unavailable(reason.into())));
        }
    }

    fn applied_primitives(&self) -> Vec<Primitive> {
        self.applied.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn release_count(&self) -> usize {
        self.release_calls.load(Ordering::SeqCst)
    }
}

impl DesktopBackend for ProbeDesktop {
    fn observe(&self, _request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            if self.block_next_observe.swap(false, Ordering::SeqCst) {
                self.observe_started.notify_waiters();
                self.release_observe.notified().await;
            }
            let id = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
            let bounds = Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            };
            let mut img = RgbaImage::new(64, 64);
            for p in img.pixels_mut() {
                *p = image::Rgba([24, 96, 180, 255]);
            }
            Ok(Observation {
                observation_id: id,
                captured_at: tokio::time::Instant::now(),
                bounds,
                frame: Arc::new(img),
                monitors: vec![MonitorInfo {
                    id: "primary".into(),
                    bounds,
                    scale_factor: 1.0,
                    primary: true,
                    work_area: Some(bounds),
                }],
                active_window: None,
                pointer: None,
            })
        })
    }

    fn observe_passive(&self, _request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            let bounds = Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            };
            let mut img = image::RgbaImage::new(64, 64);
            for p in img.pixels_mut() {
                *p = image::Rgba([36, 128, 96, 255]);
            }
            Ok(Observation {
                observation_id: 0,
                captured_at: tokio::time::Instant::now(),
                bounds,
                frame: Arc::new(img),
                monitors: vec![MonitorInfo {
                    id: "primary".into(),
                    bounds,
                    scale_factor: 1.0,
                    primary: true,
                    work_area: Some(bounds),
                }],
                active_window: None,
                pointer: None,
            })
        })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        Box::pin(async move {
            let started_at = tokio::time::Instant::now();
            // Simulate a synchronous OS-blocking call (e.g., hung Win32 SendInput) on a blocking thread.
            let sync_gate = self.sync_block_apply.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(gate) = sync_gate {
                if matches!(primitive, Primitive::Drag { .. }) {
                    self.record_trace("drag_press");
                } else {
                    self.record_trace("sync_apply_start");
                }
                let contend_held = self.contend_held_on_sync_apply.load(Ordering::SeqCst);
                let inline_sync = self.inline_sync_apply.load(Ordering::SeqCst);
                if inline_sync {
                    // Block synchronously IN PLACE on the polling thread (exactly like native Win32 SendInput
                    // holding DesktopCore::held inside Driver::apply_paced without spawn_blocking).
                    let held_guard =
                        contend_held.then(|| self.shared_held_lock.lock().unwrap_or_else(|e| e.into_inner()));
                    self.sync_apply_entered.notify_waiters();
                    let (lock, cvar) = &*gate;
                    let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*released {
                        released = cvar.wait(released).unwrap_or_else(|e| e.into_inner());
                    }
                    drop(released);
                    drop(held_guard);
                    self.sync_apply_saw_cancelled
                        .store(cancellation_token.is_cancelled(), Ordering::SeqCst);
                } else {
                    let held_lock = self.shared_held_lock.clone();
                    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
                    let blocking = tokio::task::spawn_blocking(move || {
                        let held_guard = contend_held.then(|| held_lock.lock().unwrap_or_else(|e| e.into_inner()));
                        let _ = entered_tx.send(());
                        let (lock, cvar) = &*gate;
                        let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !*released {
                            released = cvar.wait(released).unwrap_or_else(|e| e.into_inner());
                        }
                        drop(released);
                        drop(held_guard);
                    });
                    let _ = entered_rx.await;
                    self.sync_apply_entered.notify_waiters();
                    let _ = blocking.await;
                    self.sync_apply_saw_cancelled
                        .store(cancellation_token.is_cancelled(), Ordering::SeqCst);
                }
                if cancellation_token.is_cancelled() {
                    self.record_trace("sync_apply_cancelled_after_unblock");
                    return Err(DesktopError::Cancelled);
                }
            }
            let char_delay_ms = self.chunked_text_delay_ms.load(Ordering::SeqCst);
            if char_delay_ms > 0
                && let Primitive::Text(ref text) = primitive
            {
                for ch in text.chars() {
                    if cancellation_token.is_cancelled() {
                        self.record_trace("text_cancelled_mid_flight");
                        return Err(DesktopError::Cancelled);
                    }
                    self.typed_chars.lock().unwrap_or_else(|e| e.into_inner()).push(ch);
                    tokio::select! {
                        biased;
                        _ = cancellation_token.cancelled() => {
                            self.record_trace("text_cancelled_mid_flight");
                            return Err(DesktopError::Cancelled);
                        }
                        _ = tokio::time::sleep(Duration::from_millis(char_delay_ms)) => {}
                    }
                }
            }
            if self.block_next_apply.swap(false, Ordering::SeqCst) {
                if matches!(primitive, Primitive::Drag { .. }) {
                    self.record_trace("drag_press");
                }
                self.apply_started.notify_waiters();
                tokio::select! {
                    biased;
                    _ = cancellation_token.cancelled() => {
                        self.record_trace("apply_cancelled_mid_flight");
                        return Err(DesktopError::Cancelled);
                    }
                    _ = self.release_apply.notified() => {}
                }
            }
            if cancellation_token.is_cancelled() {
                return Err(DesktopError::Cancelled);
            }
            self.applied.lock().unwrap_or_else(|e| e.into_inner()).push(primitive);
            self.record_trace("apply_completed");
            if self.block_observe_after_apply.swap(false, Ordering::SeqCst) {
                self.block_next_observe.store(true, Ordering::SeqCst);
            }
            Ok(Receipt {
                observation_id,
                started_at,
                completed_at: tokio::time::Instant::now(),
            })
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.event_subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        Box::pin(stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        let held_lock = self.shared_held_lock.clone();
        Box::pin(async move {
            let _ = tokio::task::spawn_blocking(move || {
                let _guard = held_lock.lock().unwrap_or_else(|e| e.into_inner());
            })
            .await;
            self.release_calls.fetch_add(1, Ordering::SeqCst);
            let should_fail = loop {
                let current = self.fail_releases_remaining.load(Ordering::SeqCst);
                let Some(next) = current.checked_sub(1) else {
                    break false;
                };
                if self
                    .fail_releases_remaining
                    .compare_exchange(current, next, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    break true;
                }
            };
            if should_fail {
                self.record_trace("release_failed");
                return Err(DesktopError::Backend("injected release failure".into()));
            }
            self.record_trace("release_ok");
            Ok(())
        })
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            capture: true,
            capture_exclusion: true,
            input_injection: true,
            physical_input_monitoring: true,
            keyboard_confirmation: true,
            intervention: Some(InterventionCapability {
                source: InterventionSource::Fake,
                relinquishment_bound: Duration::from_millis(50),
            }),
        }
    }
}

mod w2a_browser_e1_ipc {
    use super::*;
    use divekit_contract::{BrowserCall, BrowserReceipt, BrowserRequest};
    use kiki_dive_runtime::control::BrowserServiceAdapter;

    pub(super) struct ProbeBrowserAdapter {
        pub(super) entered: Arc<Notify>,
        pub(super) hold_cancelled: Arc<Notify>,
        run_calls: Arc<AtomicUsize>,
    }

    impl ProbeBrowserAdapter {
        pub(super) fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: Arc::new(Notify::new()),
                hold_cancelled: Arc::new(Notify::new()),
                run_calls: Arc::new(AtomicUsize::new(0)),
            })
        }

        pub(super) fn run_calls(&self) -> usize {
            self.run_calls.load(Ordering::SeqCst)
        }
    }

    impl BrowserServiceAdapter for ProbeBrowserAdapter {
        fn execute<'a>(
            &'a self,
            call: BrowserCall,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, BrowserReceipt> {
            Box::pin(async move {
                match call.request {
                    BrowserRequest::Status => BrowserReceipt {
                        command_id: call.command_id,
                        epoch: call.epoch,
                        ok: true,
                        cli_version: Some("ego-browser test-stub".to_owned()),
                        ..Default::default()
                    },
                    BrowserRequest::Run { script, .. } => {
                        self.run_calls.fetch_add(1, Ordering::SeqCst);
                        if script.contains("hold") {
                            self.entered.notify_one();
                            let token = cancel.clone();
                            let cancelled = self.hold_cancelled.clone();
                            tokio::spawn(async move {
                                token.cancelled().await;
                                cancelled.notify_one();
                            });
                            cancel.cancelled().await;
                            BrowserReceipt {
                                command_id: call.command_id,
                                epoch: call.epoch,
                                ok: false,
                                cancelled: true,
                                error: Some("cancelled by stop hub".to_owned()),
                                ..Default::default()
                            }
                        } else {
                            BrowserReceipt {
                                command_id: call.command_id,
                                epoch: call.epoch,
                                ok: true,
                                exit_code: Some(0),
                                stdout: script,
                                ..Default::default()
                            }
                        }
                    }
                }
            })
        }
    }

    pub(super) fn browser_call(epoch: ExecutionEpoch, request: BrowserRequest) -> BrowserCall {
        BrowserCall {
            command_id: Uuid::new_v4(),
            caller: ClientIdentity::new("w2a-e1-test", GrantOwner::Cli, Some(std::process::id())),
            epoch,
            request,
        }
    }
}

mod form_b_r1_regressions {
    use super::*;
    use divekit_contract::ResidentRouteInfo;
    use kiki_dive_runtime::{
        config::{AppConfig, EnvFileStore, UplinkKind},
        control::{Action, CommandOutcome, ControlConfig, ControlError, Update, start_control},
        daemon::{
            DaemonIpc, DaemonServer, IpcRequest, IpcResponse, PromptReceipt, SteerDelivery, UplinkAdaptor,
            UplinkCapabilities, UplinkEvent, spawn_ipc_server,
        },
        models::{ModelBundle, routing::build_models_for_app},
        overlay::{FakeOverlay, PanelAction},
        telemetry::JsonlLedger,
    };
    use std::io;

    fn builtin_models(dir: &std::path::Path) -> ModelBundle {
        let mut app = AppConfig::default();
        app.routing.brain = "disabled".into();
        app.routing.speech = "disabled".into();
        app.routing.decide = "local".into();
        app.routing.motor = "direct".into();
        app.routing.verify = "os".into();
        build_models_for_app(&app, &EnvFileStore::new(dir.join("env"))).expect("build builtin models")
    }

    /// Cross-platform in-memory UplinkAdaptor for W01-05 regression on Windows & Unix.
    struct HoldUplink {
        active_job: Mutex<Option<kiki_dive_runtime::daemon::JobRef>>,
        cancelled: AtomicBool,
        cancel_notify: Notify,
    }

    impl HoldUplink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                active_job: Mutex::new(None),
                cancelled: AtomicBool::new(false),
                cancel_notify: Notify::new(),
            })
        }
    }

    impl UplinkAdaptor for HoldUplink {
        fn capabilities(&self) -> UplinkCapabilities {
            UplinkCapabilities {
                prompt: true,
                steer: false,
                cancel_job: true,
                permissions: false,
                progress: true,
            }
        }

        fn prompt(&self, _text: String) -> BoxFuture<'_, io::Result<PromptReceipt>> {
            Box::pin(async {
                let job_ref = kiki_dive_runtime::daemon::JobRef(Uuid::new_v4());
                *self.active_job.lock().unwrap_or_else(|e| e.into_inner()) = Some(job_ref);
                Ok(PromptReceipt { job_ref })
            })
        }

        fn next_event(&self) -> BoxFuture<'_, io::Result<Option<UplinkEvent>>> {
            Box::pin(async {
                if !self.cancelled.load(Ordering::SeqCst) {
                    self.cancel_notify.notified().await;
                }
                let job_ref = self.active_job.lock().unwrap_or_else(|e| e.into_inner()).take();
                Ok(job_ref.map(|job_ref| UplinkEvent::Finished {
                    job_ref,
                    outcome: CommandOutcome::Cancelled,
                }))
            })
        }

        fn steer(&self, _job_ref: kiki_dive_runtime::daemon::JobRef, _text: String) -> BoxFuture<'_, io::Result<SteerDelivery>> {
            Box::pin(async { Err(io::Error::other("unsupported")) })
        }

        fn cancel_job(&self, _job_ref: kiki_dive_runtime::daemon::JobRef) -> BoxFuture<'_, io::Result<()>> {
            Box::pin(async {
                self.cancelled.store(true, Ordering::SeqCst);
                self.cancel_notify.notify_waiters();
                Ok(())
            })
        }

        fn decide_permission(
            &self,
            _job_ref: kiki_dive_runtime::daemon::JobRef,
            _request_id: String,
            _decision: kiki_dive_runtime::daemon::AgentPermissionDecision,
        ) -> BoxFuture<'_, io::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn w01_01_form_a_and_form_b_share_domain_lock_and_reject_incompatible_frames() {
        // Serialize env mutation for RUSTCUA_LOCK_DIR inside this test.
        let lock_dir = tempfile::tempdir().expect("shared lock root");
        // SAFETY: integration test runs isolated lock dir override for Form A <-> Form B arbitration.
        unsafe { env::set_var("RUSTCUA_LOCK_DIR", lock_dir.path()) };

        let b_dir = tempfile::tempdir().expect("form b config dir");
        let mut app = AppConfig::default();
        app.control.execution_mode = ExecutionMode::DryRun;
        let desktop_b = ProbeDesktop::new();
        let control_b = start_control(
            ControlConfig::from(&app),
            desktop_b.clone(),
            Arc::new(FakeOverlay::new()),
            None,
            builtin_models(b_dir.path()),
        )
        .await
        .expect("start form B control");
        let server_b = DaemonServer::new_with_options(
            control_b,
            Arc::new(FakeOverlay::new()),
            b_dir.path().join("config.toml"),
            &app,
            Arc::new(JsonlLedger::new(b_dir.path().join("ledger")).expect("ledger")),
            None,
            None,
            None,
            Some(desktop_b),
        )
        .expect("build form B daemon");

        // 1. Order A -> B: Form A starts writable on local:desktop; Form B DryRun->Standard MUST get Busy!
        let handle_a = CoreControlHandle::start(CoreControlConfig::default(), ProbeDesktop::new())
            .await
            .expect("Form A acquires shared local:desktop lock");

        let b_escalate = server_b
            .panel_action(PanelAction::SetMode(ExecutionMode::Standard))
            .await;
        assert!(
            matches!(&b_escalate, IpcResponse::Error { code, .. } if code == "busy"),
            "Form B DryRun->Standard MUST be Busy while Form A holds domain lock, got {b_escalate:?}"
        );

        // 2. Form A shuts down -> Form B DryRun->Standard now succeeds and holds the SAME domain lock!
        handle_a.shutdown().await.expect("Form A shutdown");
        let b_ok = server_b
            .panel_action(PanelAction::SetMode(ExecutionMode::Standard))
            .await;
        assert!(
            matches!(b_ok, IpcResponse::Settings(ref s) if s.mode == ExecutionMode::Standard),
            "Form B DryRun->Standard must succeed after Form A exits, got {b_ok:?}"
        );

        // 3. Order B -> A: Form A now trying to start writable on local:desktop MUST get ClaimError::Busy!
        let a_contend = CoreControlHandle::start(CoreControlConfig::default(), ProbeDesktop::new()).await;
        assert!(
            matches!(a_contend, Err(CoreControlError::Claim(ClaimError::Busy(_)))),
            "Form A MUST get Busy while Form B holds shared domain lock, got {a_contend:?}"
        );

        // 4. Unified A <-> B service on Form B's production spawn_ipc_server:
        //    Form A CoreLocalIpcClient AND Form B LocalIpcClient share the EXACT SAME
        //    DaemonServer, Owner, Authority, CoexistencePolicy, and DesktopCore!
        let pipe_b = unique_pipe("form-b-unified");
        let task_b = spawn_ipc_server(&pipe_b, server_b.clone()).expect("spawn Form B IPC");
        let client_a = CoreLocalIpcClient::new(&pipe_b);
        let client_b = kiki_dive_runtime::daemon::LocalIpcClient::new(&pipe_b);

        let b_status = match client_b
            .request(IpcRequest::Status)
            .await
            .expect("Form B client status")
        {
            IpcResponse::Status(s) => s,
            other => panic!("expected Form B Status, got {other:?}"),
        };
        let (a_session, a_instance) = match client_a
            .request(CoreIpcRequest::Status)
            .await
            .expect("Form A client status on Form B server")
        {
            CoreIpcResponse::Status { session, instance, .. } => (session, instance),
            other => panic!("expected CoreIpcResponse::Status from Form B server, got {other:?}"),
        };
        assert_eq!(a_session.session_id, b_status.session.session_id);
        assert_eq!(Some(a_instance.nonce), b_status.instance.as_ref().map(|i| i.nonce));

        // Form A client acquires lease on Form B's Owner; Form B client contending gets Busy!
        let holder_a = ClientIdentity::new("kiki-core-on-b", GrantOwner::Cli, Some(6101));
        let lease_a = match client_a
            .request(CoreIpcRequest::AcquireLease {
                holder: holder_a.clone(),
                domain: InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
            .expect("Form A acquire on Form B")
        {
            CoreIpcResponse::LeaseGranted(l) => l,
            other => panic!("expected LeaseGranted from Form B server, got {other:?}"),
        };
        assert_eq!(lease_a.service_instance_id, a_instance.nonce);

        let b_busy = client_b
            .request(IpcRequest::Submit {
                envelope: test_envelope(&a_session.session_id, a_session.generation_id, 1, None),
                update: Update::Ready(Action::Text("contend-from-b".into())),
                owner: Some(GrantOwner::Mcp),
            })
            .await
            .expect("Form B submit while A holds lease");
        assert_eq!(
            b_busy,
            IpcResponse::Busy { owner: GrantOwner::Cli },
            "Form B client MUST observe Busy while Form A client holds lease on shared Owner"
        );

        // Form A client observes and submits directly onto Form B's Owner & DesktopCore.
        let obs_id = match client_a
            .request(CoreIpcRequest::Observe(CaptureRequest::default()))
            .await
            .expect("Form A observe on Form B")
        {
            CoreIpcResponse::Observation { observation_id, .. } => observation_id,
            other => panic!("expected Observation, got {other:?}"),
        };
        let a_submit = client_a
            .request(CoreIpcRequest::Submit {
                lease: lease_a.clone(),
                envelope: test_envelope(&a_session.session_id, a_session.generation_id, 1, Some(obs_id)),
                action: CoreAction::Text("from-core-on-b".into()),
            })
            .await
            .expect("Form A submit on Form B");
        assert!(
            matches!(a_submit, CoreIpcResponse::Submitted { .. }),
            "Form A submit on Form B must succeed, got {a_submit:?}"
        );

        // Form A client releases lease -> Form B client (and another Form A client) can take over!
        assert_eq!(
            client_a
                .request(CoreIpcRequest::ReleaseLease {
                    lease_id: lease_a.lease_id,
                    holder: holder_a,
                })
                .await
                .expect("Form A release on Form B"),
            CoreIpcResponse::LeaseReleased
        );
        let b_takeover = client_b
            .request(IpcRequest::Submit {
                envelope: test_envelope(&a_session.session_id, a_session.generation_id, 2, Some(obs_id)),
                update: Update::Ready(Action::Text("takeover-from-b".into())),
                owner: Some(GrantOwner::Mcp),
            })
            .await
            .expect("Form B takeover after A release");
        assert!(
            matches!(b_takeover, IpcResponse::Submitted(_)),
            "Form B takeover after A release must succeed, got {b_takeover:?}"
        );

        // Stop over CoreIpcRequest returns real Stopped(StopReport), and ObservePassive works while Terminated!
        match client_a
            .request(CoreIpcRequest::Stop)
            .await
            .expect("Form A Stop on Form B")
        {
            CoreIpcResponse::Stopped(report) => {
                assert!(report.cleanup_confirmed);
                assert!(report.latched_epoch > a_session.execution_epoch);
            }
            other => panic!("expected Stopped(StopReport), got {other:?}"),
        }
        assert!(matches!(
            client_a
                .request(CoreIpcRequest::ObservePassive(CaptureRequest::default()))
                .await
                .expect("ObservePassive on Form B while Terminated"),
            CoreIpcResponse::Observation { observation_id: 0, .. }
        ));

        // 5. Truly invalid protocol version v99 and malformed bytes MUST still return
        //    ProtocolMismatch and execute nothing!
        let bad_ver = client_a
            .request_with_version(99, CoreIpcRequest::Status)
            .await
            .expect("wrong version reply");
        assert!(matches!(
            bad_ver,
            CoreIpcResponse::Error {
                code: IpcErrorCode::ProtocolMismatch,
                ..
            }
        ));
        let garbage = client_a
            .send_raw_bytes(&[0x92, 0xff, 0x00, 0xab])
            .await
            .expect("garbage frame reply");
        assert!(matches!(
            garbage,
            CoreIpcResponse::Error {
                code: IpcErrorCode::ProtocolMismatch,
                ..
            }
        ));

        server_b.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), task_b).await;
        unsafe { env::remove_var("RUSTCUA_LOCK_DIR") };
    }

    #[tokio::test]
    async fn w01_02_03_form_b_lease_review_and_background_strict_enforcement() {
        let desktop = ProbeDesktop::new();
        let overlay = Arc::new(FakeOverlay::new());
        let model_dir = tempfile::tempdir().expect("model dir");
        let handle = start_control(
            ControlConfig::default(),
            desktop.clone(),
            overlay.clone(),
            None,
            builtin_models(model_dir.path()),
        )
        .await
        .expect("start Form B control");

        // W01-03 on Form B: BackgroundStrict on shared-input backend MUST refuse with apply == 0.
        handle
            .set_coexistence_policy(CoexistencePolicy {
                operation_mode: OperationMode::BackgroundStrict,
                auto_yield: false,
                deadband_px: 6,
            })
            .await
            .expect("set background_strict");
        let st = handle.status().await.expect("status");
        let strict_res = handle
            .submit(
                test_envelope(&st.session_id, st.generation_id, 1, None),
                Update::Ready(Action::Text("blocked".into())),
            )
            .await;
        assert!(
            matches!(strict_res, Err(ControlError::BackgroundStrictDenied)),
            "Form B BackgroundStrict must reject shared SendInput, got {strict_res:?}"
        );
        assert!(desktop.applied_primitives().is_empty());

        // Restore Preferred mode and verify W01-02 lease-bound review recovery on Form B.
        handle
            .set_coexistence_policy(CoexistencePolicy::default())
            .await
            .expect("restore preferred");
        handle
            .set_execution_mode(ExecutionMode::StepConfirm)
            .await
            .expect("set step confirm");
        let holder = ClientIdentity::new("kiki-b-review", GrantOwner::Mcp, Some(4001));
        let lease = handle
            .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
            .await
            .expect("acquire")
            .expect("granted");
        let st2 = handle.status().await.expect("status2");
        let delete = Update::Ready(Action::Key {
            chord: vec!["Delete".into()],
        });
        let _ = handle
            .submit_with_lease(
                lease.clone(),
                test_envelope(&st2.session_id, st2.generation_id, 2, None),
                delete,
            )
            .await;
        assert_eq!(handle.status().await.expect("reviewing").state, SessionState::Reviewing);
        assert!(desktop.applied_primitives().is_empty());

        // Releasing the lease BEFORE confirming review MUST cancel review and leave apply == 0.
        assert!(
            handle
                .release_lease(lease.lease_id, holder)
                .await
                .expect("release lease")
        );
        let st3 = handle.status().await.expect("after release");
        assert_ne!(st3.state, SessionState::Reviewing);
        assert!(desktop.applied_primitives().is_empty());
    }

    #[tokio::test]
    async fn w01_05_form_b_uplink_respects_coexistence_policy() {
        let dir = tempfile::tempdir().expect("temp dir");
        let desktop = ProbeDesktop::new();
        let app = AppConfig::default();
        let control = start_control(
            ControlConfig::from(&app),
            desktop.clone(),
            Arc::new(FakeOverlay::new()),
            None,
            builtin_models(dir.path()),
        )
        .await
        .expect("start control");
        let uplink = HoldUplink::new();
        let server = DaemonServer::new_with_options(
            control,
            Arc::new(FakeOverlay::new()),
            dir.path().join("config.toml"),
            &app,
            Arc::new(JsonlLedger::new(dir.path().join("ledger")).expect("ledger")),
            None,
            None,
            None,
            Some(desktop.clone()),
        )
        .expect("build server")
        .with_uplink_route("agent", UplinkKind::LocalStream, uplink.clone());
        let bg = server.run_background();

        let prompted = server
            .request(IpcRequest::UplinkPrompt {
                name: "agent".into(),
                text: "keep working".into(),
            })
            .await;
        assert!(matches!(prompted, IpcResponse::Prompted(_)), "got {prompted:?}");

        let before = server.control().status().await.expect("status before");
        assert_eq!(before.grant_owner, Some(GrantOwner::Uplink));

        // 1. Default auto_yield=false: single Escape MUST NOT pause or cancel uplink!
        desktop.send_physical(InputKind::Key {
            key: "Escape".into(),
            pressed: true,
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        let after_esc = server.control().status().await.expect("status after single esc");
        assert_eq!(after_esc.execution_epoch, before.execution_epoch);
        assert_eq!(after_esc.grant_owner, Some(GrantOwner::Uplink));
        assert!(!uplink.cancelled.load(Ordering::SeqCst));

        // 2. Double Escape within 350ms MUST stop and cancel active uplink even when auto_yield=false!
        desktop.send_physical(InputKind::Key {
            key: "Escape".into(),
            pressed: true,
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let st = server.control().status().await.expect("status after double esc");
            if st.state == SessionState::Terminated && uplink.cancelled.load(Ordering::SeqCst) {
                assert!(st.execution_epoch > before.execution_epoch);
                break;
            }
            assert!(Instant::now() < deadline, "double Escape did not stop active uplink");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 3. Resume and launch a 2nd uplink: monitor Err/EOF under default auto_yield=false
        //    MUST NOT pause or cancel uplink; explicit Stop then cancels it cleanly!
        assert_eq!(server.request(IpcRequest::Resume).await, IpcResponse::Accepted);
        uplink.cancelled.store(false, Ordering::SeqCst);
        let prompted2 = server
            .request(IpcRequest::UplinkPrompt {
                name: "agent".into(),
                text: "keep working after monitor eof".into(),
            })
            .await;
        assert!(matches!(prompted2, IpcResponse::Prompted(_)), "got {prompted2:?}");
        let before2 = server.control().status().await.expect("status before2");
        assert_eq!(before2.grant_owner, Some(GrantOwner::Uplink));

        desktop.fail_monitor("transient hook disconnect");
        tokio::time::sleep(Duration::from_millis(60)).await;
        let after_err = server.control().status().await.expect("status after monitor err");
        assert_eq!(after_err.execution_epoch, before2.execution_epoch);
        assert_eq!(after_err.grant_owner, Some(GrantOwner::Uplink));
        assert!(!uplink.cancelled.load(Ordering::SeqCst));

        let stopped = server.request(IpcRequest::Stop).await;
        assert_eq!(stopped, IpcResponse::Accepted);
        let after_stop = server.control().status().await.expect("status after stop");
        assert_eq!(after_stop.state, SessionState::Terminated);
        assert!(after_stop.execution_epoch > before2.execution_epoch);
        assert!(uplink.cancelled.load(Ordering::SeqCst));

        server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), bg).await;
    }

    async fn spawn_form_b_standard_server(
        dir: &std::path::Path,
        pipe_label: &str,
        desktop: Arc<ProbeDesktop>,
    ) -> (CoreLocalIpcClient, tokio::task::JoinHandle<io::Result<()>>) {
        let mut app = AppConfig::default();
        app.control.execution_mode = ExecutionMode::Standard;
        let control = start_control(
            ControlConfig::from(&app),
            desktop.clone(),
            Arc::new(FakeOverlay::new()),
            None,
            builtin_models(dir),
        )
        .await
        .expect("start Form B control");
        let server = DaemonServer::new_with_options(
            control,
            Arc::new(FakeOverlay::new()),
            dir.join("config.toml"),
            &app,
            Arc::new(JsonlLedger::new(dir.join("ledger")).expect("ledger")),
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("build Form B server");
        let pipe = unique_pipe(pipe_label);
        let task = spawn_ipc_server(&pipe, server).expect("spawn Form B IPC server");
        (CoreLocalIpcClient::new(&pipe), task)
    }

    /// W01-06 on real Form B production IPC (`spawn_ipc_server` -> `DaemonServer::core_request` -> `Owner`):
    /// (a) Contended `shared_held_lock` blocked 350ms: Stop returns BEFORE unlock with `cleanup_confirmed=false`,
    ///     `in_flight_unknown=true`, `applied_prefix=0`; Status responds immediately as `Terminated`; Resume stays
    ///     gated until background cleanup acquires lock after unlock.
    /// (b) `Text("abc")` succeeds then blocks in post-action capture (`work.after`): Stop reports `applied_prefix == 1`
    ///     and `in_flight_unknown == false`.
    /// (c) Two consecutive `release_all_inputs()` failures gate `Resume` and `AcquireLease` until a subsequent
    ///     cleanup retry succeeds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn w01_06_form_b_nonblocking_stop_applied_prefix_and_cleanup_retry_gate() {
        struct UnblockOnDrop(SyncApplyGate);
        impl Drop for UnblockOnDrop {
            fn drop(&mut self) {
                let (lock, cvar) = &*self.0;
                let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
                *released = true;
                cvar.notify_all();
            }
        }

        // Case (a): Held-lock contention for 350ms on Form B IPC.
        {
            let dir = tempfile::tempdir().expect("temp dir a");
            let desktop = ProbeDesktop::new();
            desktop.contend_held_on_sync_apply.store(true, Ordering::SeqCst);
            let (client, task) = spawn_form_b_standard_server(dir.path(), "w01-06-form-b-held", desktop.clone()).await;

            let obs_id = match client
                .request(CoreIpcRequest::Observe(CaptureRequest::default()))
                .await
                .expect("observe a")
            {
                CoreIpcResponse::Observation { observation_id, .. } => observation_id,
                other => panic!("expected Observation, got {other:?}"),
            };
            let status = match client.request(CoreIpcRequest::Status).await.expect("status a") {
                CoreIpcResponse::Status { session, .. } => session,
                other => panic!("expected Status, got {other:?}"),
            };
            let lease = match client
                .request(CoreIpcRequest::AcquireLease {
                    holder: ClientIdentity::new("kiki-b-w01-06-a", GrantOwner::Cli, Some(6101)),
                    domain: InputDomain::local_desktop(),
                    ttl_ms: None,
                })
                .await
                .expect("lease a")
            {
                CoreIpcResponse::LeaseGranted(l) => l,
                other => panic!("expected LeaseGranted, got {other:?}"),
            };

            let sync_gate = Arc::new((Mutex::new(false), Condvar::new()));
            let _guard = UnblockOnDrop(sync_gate.clone());
            *desktop.sync_block_apply.lock().unwrap_or_else(|e| e.into_inner()) = Some(sync_gate.clone());
            let entered = desktop.sync_apply_entered.notified();
            tokio::pin!(entered);
            entered.as_mut().enable();

            let c_sub = client.clone();
            let l_sub = lease.clone();
            let sid = status.session_id.clone();
            let gen1 = status.generation_id;
            let blocked_submit = tokio::spawn(async move {
                c_sub
                    .request(CoreIpcRequest::Submit {
                        lease: l_sub,
                        envelope: test_envelope(&sid, gen1, 1, Some(obs_id)),
                        action: CoreAction::Key {
                            chord: vec!["a".into()],
                        },
                    })
                    .await
            });
            tokio::time::timeout(Duration::from_secs(2), entered)
                .await
                .expect("Form B apply entered holding shared_held_lock");

            // Unlock on a separate OS thread after 350ms.
            let unlock_gate = sync_gate.clone();
            let unlock_thread = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(350));
                let (lock, cvar) = &*unlock_gate;
                let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
                *released = true;
                cvar.notify_all();
            });

            let stop_started = Instant::now();
            let stop_resp = tokio::time::timeout(Duration::from_millis(250), client.request(CoreIpcRequest::Stop))
                .await
                .expect("Form B Stop must return BEFORE 350ms held-lock unlock")
                .expect("Form B Stop reply");
            assert!(
                stop_started.elapsed() < Duration::from_millis(250),
                "Form B Stop waited for unlock: {:?}",
                stop_started.elapsed()
            );
            match stop_resp {
                CoreIpcResponse::Stopped(report) => {
                    assert_eq!(report.latched_epoch, ExecutionEpoch(2));
                    assert_eq!(report.applied_prefix, 0);
                    assert!(report.in_flight_unknown);
                    assert!(!report.cleanup_confirmed);
                    assert!(report.cleanup_error.is_some());
                }
                other => panic!("expected Stopped(StopReport), got {other:?}"),
            }

            // Status MUST respond immediately as Terminated while lock is still held.
            let st_now = tokio::time::timeout(Duration::from_millis(120), client.request(CoreIpcRequest::Status))
                .await
                .expect("Form B Status must not wait for 350ms unlock")
                .expect("Form B Status reply");
            match st_now {
                CoreIpcResponse::Status { session, .. } => {
                    assert_eq!(session.state, SessionState::Terminated);
                    assert_eq!(session.execution_epoch, ExecutionEpoch(2));
                }
                other => panic!("expected Status, got {other:?}"),
            }
            let resume_blocked = client.request(CoreIpcRequest::Resume).await.expect("resume blocked");
            assert!(
                matches!(
                    resume_blocked,
                    CoreIpcResponse::Error {
                        code: IpcErrorCode::ControlUnavailable,
                        ..
                    }
                ),
                "Form B Resume must stay gated while cleanup is in flight, got {resume_blocked:?}"
            );
            let _ = tokio::time::timeout(Duration::from_millis(300), blocked_submit).await;
            let _ = unlock_thread.join();

            // Once background cleanup acquires the lock and finishes, Resume succeeds in place.
            let mut resumed = false;
            for _ in 0..40 {
                if client.request(CoreIpcRequest::Resume).await.expect("resume retry") == CoreIpcResponse::Accepted {
                    resumed = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            assert!(resumed, "Form B Resume must succeed once background cleanup finishes");
            assert!(desktop.release_count() >= 1);
            assert!(desktop.applied_primitives().is_empty());

            assert_eq!(
                client.request(CoreIpcRequest::Shutdown).await.expect("shutdown a"),
                CoreIpcResponse::Accepted
            );
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }

        // Case (b): Text("abc") completes apply, then blocks in post-action capture -> Stop reports applied_prefix == 1.
        {
            let dir = tempfile::tempdir().expect("temp dir b");
            let desktop = ProbeDesktop::new();
            let (client, task) =
                spawn_form_b_standard_server(dir.path(), "w01-06-form-b-prefix", desktop.clone()).await;

            let obs_id = match client
                .request(CoreIpcRequest::Observe(CaptureRequest::default()))
                .await
                .expect("observe b")
            {
                CoreIpcResponse::Observation { observation_id, .. } => observation_id,
                other => panic!("expected Observation, got {other:?}"),
            };
            let status = match client.request(CoreIpcRequest::Status).await.expect("status b") {
                CoreIpcResponse::Status { session, .. } => session,
                other => panic!("expected Status, got {other:?}"),
            };
            let lease = match client
                .request(CoreIpcRequest::AcquireLease {
                    holder: ClientIdentity::new("kiki-b-w01-06-b", GrantOwner::Cli, Some(6102)),
                    domain: InputDomain::local_desktop(),
                    ttl_ms: None,
                })
                .await
                .expect("lease b")
            {
                CoreIpcResponse::LeaseGranted(l) => l,
                other => panic!("expected LeaseGranted, got {other:?}"),
            };

            // Block the post-action verification capture inside work.after(receipt)
            // strictly AFTER Text("abc") finishes apply().
            desktop.block_observe_after_apply.store(true, Ordering::SeqCst);
            let post_capture = desktop.observe_started.notified();
            tokio::pin!(post_capture);
            post_capture.as_mut().enable();

            let c_sub = client.clone();
            let l_sub = lease.clone();
            let sid = status.session_id.clone();
            let gen1 = status.generation_id;
            let submit_task = tokio::spawn(async move {
                c_sub
                    .request(CoreIpcRequest::Submit {
                        lease: l_sub,
                        envelope: test_envelope(&sid, gen1, 1, Some(obs_id)),
                        action: CoreAction::Text("abc".into()),
                    })
                    .await
            });
            tokio::time::timeout(Duration::from_secs(2), post_capture)
                .await
                .expect("post-action observe entered after Text(abc) apply");
            assert_eq!(desktop.applied_primitives(), vec![Primitive::Text("abc".into())]);

            let stop_resp = tokio::time::timeout(Duration::from_millis(500), client.request(CoreIpcRequest::Stop))
                .await
                .expect("Stop during post-action capture")
                .expect("Stop reply");
            desktop.release_observe.notify_waiters();
            match stop_resp {
                CoreIpcResponse::Stopped(report) => {
                    assert_eq!(report.latched_epoch, ExecutionEpoch(2));
                    assert_eq!(
                        report.applied_prefix, 1,
                        "Form B Stop must report applied_prefix == 1 after Text(abc) completed"
                    );
                    assert!(!report.in_flight_unknown);
                    assert!(report.cleanup_confirmed);
                }
                other => panic!("expected Stopped(StopReport), got {other:?}"),
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), submit_task).await;

            assert_eq!(
                client.request(CoreIpcRequest::Shutdown).await.expect("shutdown b"),
                CoreIpcResponse::Accepted
            );
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }

        // Case (c): Two consecutive release_all_inputs() failures gate Resume and AcquireLease until 3rd retry succeeds.
        {
            let dir = tempfile::tempdir().expect("temp dir c");
            let desktop = ProbeDesktop::new();
            desktop.fail_releases_remaining.store(2, Ordering::SeqCst);
            let (client, task) = spawn_form_b_standard_server(dir.path(), "w01-06-form-b-fail2", desktop.clone()).await;

            // Stop triggers 1st failed release.
            match client.request(CoreIpcRequest::Stop).await.expect("stop c") {
                CoreIpcResponse::Stopped(report) => {
                    assert_eq!(report.latched_epoch, ExecutionEpoch(2));
                    assert!(!report.cleanup_confirmed);
                    assert!(report.cleanup_error.is_some());
                }
                other => panic!("expected Stopped, got {other:?}"),
            }
            assert_eq!(desktop.release_count(), 1);

            // 1st Resume retries release -> 2nd injected failure -> Resume MUST be rejected.
            let resume1 = client.request(CoreIpcRequest::Resume).await.expect("resume1");
            assert!(
                matches!(
                    resume1,
                    CoreIpcResponse::Error {
                        code: IpcErrorCode::ControlUnavailable,
                        ..
                    }
                ),
                "1st Resume after failed cleanup must fail, got {resume1:?}"
            );
            assert_eq!(desktop.release_count(), 2);

            // Acquiring a lease MUST also be rejected while cleanup is unconfirmed.
            let lease_denied = client
                .request(CoreIpcRequest::AcquireLease {
                    holder: ClientIdentity::new("kiki-b-w01-06-c", GrantOwner::Cli, Some(6103)),
                    domain: InputDomain::local_desktop(),
                    ttl_ms: None,
                })
                .await
                .expect("lease denied");
            assert!(
                matches!(
                    lease_denied,
                    CoreIpcResponse::Error {
                        code: IpcErrorCode::ControlUnavailable | IpcErrorCode::Blocked,
                        ..
                    }
                ),
                "AcquireLease must fail while cleanup is pending, got {lease_denied:?}"
            );

            // 2nd Resume retries release -> 3rd attempt succeeds -> Resume succeeds and leasing works again.
            assert_eq!(
                client.request(CoreIpcRequest::Resume).await.expect("resume2"),
                CoreIpcResponse::Accepted
            );
            assert_eq!(desktop.release_count(), 3);
            let lease_ok = client
                .request(CoreIpcRequest::AcquireLease {
                    holder: ClientIdentity::new("kiki-b-w01-06-c", GrantOwner::Cli, Some(6103)),
                    domain: InputDomain::local_desktop(),
                    ttl_ms: None,
                })
                .await
                .expect("lease ok");
            assert!(matches!(lease_ok, CoreIpcResponse::LeaseGranted(_)));

            assert_eq!(
                client.request(CoreIpcRequest::Shutdown).await.expect("shutdown c"),
                CoreIpcResponse::Accepted
            );
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }

    /// W01-08 on real Form B production IPC (`spawn_ipc_server` -> `DaemonServer::core_request` -> `Owner`):
    /// All 4 cases with `observation_id: None`:
    /// 1. Same holder exact retry -> replayed cached result, backend count stays 1, `next_seq` unchanged.
    /// 2. Same `command_id` & `seq` with modified payload (`Text("beta")`) -> rejected with `InvalidRequest`.
    /// 3. Holder A releases lease, Holder B acquires new lease and reuses `command_id` -> rejected with `InvalidRequest`.
    /// 4. After 1,024 distinct `Inspect { target: None }` commands evict the first entry, replaying the first
    ///    `command_id` returns `RevisionConflict` (Nack) without re-executing or incrementing `next_seq`.
    #[tokio::test]
    async fn w01_08_form_b_idempotency_conflict_and_eviction_watermark() {
        let dir = tempfile::tempdir().expect("temp dir");
        let desktop = ProbeDesktop::new();
        let (client, task) = spawn_form_b_standard_server(dir.path(), "w01-08-form-b", desktop.clone()).await;

        let st0 = match client.request(CoreIpcRequest::Status).await.expect("status 0") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        let holder_a = ClientIdentity::new("kiki-b-w01-08-a", GrantOwner::Cli, Some(6201));
        let holder_b = ClientIdentity::new("kiki-b-w01-08-b", GrantOwner::Cli, Some(6202));
        let lease_a = match client
            .request(CoreIpcRequest::AcquireLease {
                holder: holder_a.clone(),
                domain: InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
            .expect("lease a")
        {
            CoreIpcResponse::LeaseGranted(l) => l,
            other => panic!("expected LeaseGranted, got {other:?}"),
        };

        let first_env = Envelope {
            session_id: st0.session_id.clone(),
            generation_id: st0.generation_id,
            scene_revision: st0.scene_revision,
            observation_id: None,
            seq: 1,
            command_id: "same-id".into(),
        };
        let first_reply = client
            .request(CoreIpcRequest::Submit {
                lease: lease_a.clone(),
                envelope: first_env.clone(),
                action: CoreAction::Text("alpha".into()),
            })
            .await
            .expect("first submit");
        assert!(
            matches!(first_reply, CoreIpcResponse::Submitted { .. }),
            "got {first_reply:?}"
        );
        assert_eq!(desktop.applied_primitives(), vec![Primitive::Text("alpha".into())]);
        let st1 = match client.request(CoreIpcRequest::Status).await.expect("status 1") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        assert_eq!(st1.next_seq, 2);

        // 1. Exact retry by same holder with observation_id=None -> replayed, no second apply, next_seq == 2.
        let retry_reply = client
            .request(CoreIpcRequest::Submit {
                lease: lease_a.clone(),
                envelope: first_env.clone(),
                action: CoreAction::Text("alpha".into()),
            })
            .await
            .expect("exact retry");
        assert_eq!(retry_reply, first_reply);
        assert_eq!(desktop.applied_primitives().len(), 1);
        let st_after_retry = match client.request(CoreIpcRequest::Status).await.expect("status retry") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        assert_eq!(st_after_retry.next_seq, 2);

        // 2. Same command_id & seq with modified text -> InvalidRequest, backend count still 1, next_seq == 2.
        let payload_conflict = client
            .request(CoreIpcRequest::Submit {
                lease: lease_a.clone(),
                envelope: first_env.clone(),
                action: CoreAction::Text("beta".into()),
            })
            .await
            .expect("payload conflict");
        assert!(
            matches!(
                payload_conflict,
                CoreIpcResponse::Error {
                    code: IpcErrorCode::InvalidRequest,
                    ..
                }
            ),
            "expected InvalidRequest on payload mismatch, got {payload_conflict:?}"
        );
        assert_eq!(desktop.applied_primitives().len(), 1);

        // 3. Holder A releases, Holder B acquires new lease and reuses "same-id" -> InvalidRequest.
        assert_eq!(
            client
                .request(CoreIpcRequest::ReleaseLease {
                    lease_id: lease_a.lease_id,
                    holder: holder_a.clone(),
                })
                .await
                .expect("release a"),
            CoreIpcResponse::LeaseReleased
        );
        let lease_b = match client
            .request(CoreIpcRequest::AcquireLease {
                holder: holder_b.clone(),
                domain: InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
            .expect("lease b")
        {
            CoreIpcResponse::LeaseGranted(l) => l,
            other => panic!("expected LeaseGranted B, got {other:?}"),
        };
        let cross_holder = client
            .request(CoreIpcRequest::Submit {
                lease: lease_b.clone(),
                envelope: Envelope {
                    session_id: st0.session_id.clone(),
                    generation_id: st0.generation_id,
                    scene_revision: st0.scene_revision,
                    observation_id: None,
                    seq: 2,
                    command_id: "same-id".into(),
                },
                action: CoreAction::Text("gamma".into()),
            })
            .await
            .expect("cross holder");
        assert!(
            matches!(
                cross_holder,
                CoreIpcResponse::Error {
                    code: IpcErrorCode::InvalidRequest,
                    ..
                }
            ),
            "expected InvalidRequest on cross-holder command_id reuse, got {cross_holder:?}"
        );
        assert_eq!(desktop.applied_primitives().len(), 1);
        let st_after_cross = match client.request(CoreIpcRequest::Status).await.expect("status cross") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        assert_eq!(st_after_cross.next_seq, 2);

        // 4. Fill 1,024 distinct Inspect { target: None } commands to evict "same-id", then replay first_env.
        for seq in 2_u64..=1025_u64 {
            let resp = client
                .request(CoreIpcRequest::Submit {
                    lease: lease_b.clone(),
                    envelope: Envelope {
                        session_id: st0.session_id.clone(),
                        generation_id: st0.generation_id,
                        scene_revision: st0.scene_revision,
                        observation_id: None,
                        seq,
                        command_id: format!("inspect-{seq}"),
                    },
                    action: CoreAction::Inspect { target: None },
                })
                .await
                .expect("inspect fill");
            assert!(
                matches!(resp, CoreIpcResponse::Submitted { .. }),
                "inspect {seq} failed: {resp:?}"
            );
        }
        let st_before_evicted = match client.request(CoreIpcRequest::Status).await.expect("status 1026") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        assert_eq!(st_before_evicted.next_seq, 1026);

        let evicted_replay = client
            .request(CoreIpcRequest::Submit {
                lease: lease_b.clone(),
                envelope: first_env,
                action: CoreAction::Text("alpha".into()),
            })
            .await
            .expect("evicted replay");
        assert!(
            matches!(
                evicted_replay,
                CoreIpcResponse::Error {
                    code: IpcErrorCode::RevisionConflict,
                    ..
                }
            ),
            "evicted command_id must return RevisionConflict and never re-execute, got {evicted_replay:?}"
        );
        assert_eq!(desktop.applied_primitives(), vec![Primitive::Text("alpha".into())]);
        let st_after_evicted = match client
            .request(CoreIpcRequest::Status)
            .await
            .expect("status after evicted")
        {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        assert_eq!(st_after_evicted.next_seq, 1026);

        assert_eq!(
            client.request(CoreIpcRequest::Shutdown).await.expect("shutdown"),
            CoreIpcResponse::Accepted
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    /// W01-07 on real Form B production IPC (`spawn_ipc_server` -> `DaemonServer::core_request` -> `Owner`):
    /// Queued active `Observe` while `WaitMs(1800)` is running MUST be rejected with `Blocked` across
    /// `ResetSession`, MUST NOT publish `observation_id` into the new session (`observation_id == None`),
    /// and a fresh active `Observe` in the new session succeeds normally while `ObservePassive` stays usable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn w01_07_form_b_queued_observe_cancelled_across_reset_session() {
        let dir = tempfile::tempdir().expect("temp dir");
        let desktop = ProbeDesktop::new();
        let (client, task) = spawn_form_b_standard_server(dir.path(), "w01-07-form-b-reset", desktop.clone()).await;

        let st0 = match client.request(CoreIpcRequest::Status).await.expect("status 0") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        let lease = match client
            .request(CoreIpcRequest::AcquireLease {
                holder: ClientIdentity::new("kiki-b-w01-07", GrantOwner::Cli, Some(6301)),
                domain: InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
            .expect("lease")
        {
            CoreIpcResponse::LeaseGranted(l) => l,
            other => panic!("expected LeaseGranted, got {other:?}"),
        };

        let c_wait = client.clone();
        let sid0 = st0.session_id.clone();
        let gen0 = st0.generation_id;
        let wait_task = tokio::spawn(async move {
            c_wait
                .request(CoreIpcRequest::Submit {
                    lease,
                    envelope: test_envelope(&sid0, gen0, 1, None),
                    action: CoreAction::WaitMs(1_800),
                })
                .await
        });

        tokio::time::sleep(Duration::from_millis(40)).await;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut last_state = None;
        loop {
            if wait_task.is_finished() {
                let res = wait_task.await;
                panic!("WaitMs finished prematurely before entering Running: {res:?}");
            }
            if let CoreIpcResponse::Status { session, .. } =
                client.request(CoreIpcRequest::Status).await.expect("poll running")
            {
                last_state = Some(session.state);
                if session.state == SessionState::Running {
                    break;
                }
            }
            if Instant::now() >= deadline {
                let wait_res = tokio::time::timeout(Duration::from_millis(200), wait_task).await;
                panic!("WaitMs did not enter Running state (last_state={last_state:?}, wait_res={wait_res:?})");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Queue active Observe while WaitMs is active.
        let c_obs = client.clone();
        let queued_obs =
            tokio::spawn(async move { c_obs.request(CoreIpcRequest::Observe(CaptureRequest::default())).await });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !queued_obs.is_finished(),
            "queued Observe should still be waiting behind WaitMs"
        );

        // ResetSession MUST cancel WaitMs AND invalidate the queued Observe.
        assert_eq!(
            client
                .request(CoreIpcRequest::ResetSession)
                .await
                .expect("reset session"),
            CoreIpcResponse::Accepted
        );
        let obs_reply = tokio::time::timeout(Duration::from_secs(2), queued_obs)
            .await
            .expect("queued Observe finished after reset")
            .expect("join queued Observe")
            .expect("IPC Observe reply");
        assert!(
            matches!(
                obs_reply,
                CoreIpcResponse::Error {
                    code: IpcErrorCode::Blocked,
                    ..
                }
            ),
            "pre-reset queued Observe must return Blocked, got {obs_reply:?}"
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), wait_task).await;

        let st_reset = match client
            .request(CoreIpcRequest::Status)
            .await
            .expect("status after reset")
        {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        assert_ne!(st_reset.session_id, st0.session_id);
        assert!(st_reset.generation_id > st0.generation_id);
        assert_eq!(
            st_reset.observation_id, None,
            "new session must not inherit pre-reset queued observation_id"
        );

        // Fresh active Observe in the new session works normally.
        match client
            .request(CoreIpcRequest::Observe(CaptureRequest::default()))
            .await
            .expect("fresh observe")
        {
            CoreIpcResponse::Observation {
                observation_id, image, ..
            } => {
                assert!(observation_id >= 1);
                assert!(!image.is_empty());
            }
            other => panic!("expected fresh Observation in new session, got {other:?}"),
        }

        // ObservePassive still works when Terminated without mutating status.
        assert!(matches!(
            client.request(CoreIpcRequest::Stop).await.expect("stop"),
            CoreIpcResponse::Stopped(_)
        ));
        let st_term = match client.request(CoreIpcRequest::Status).await.expect("status term") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        match client
            .request(CoreIpcRequest::ObservePassive(CaptureRequest::default()))
            .await
            .expect("passive observe")
        {
            CoreIpcResponse::Observation {
                observation_id, image, ..
            } => {
                assert_eq!(observation_id, 0);
                assert!(!image.is_empty());
            }
            other => panic!("expected passive Observation, got {other:?}"),
        }
        let st_term_after = match client.request(CoreIpcRequest::Status).await.expect("status term after") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        assert_eq!(st_term_after, st_term);

        assert_eq!(
            client.request(CoreIpcRequest::Shutdown).await.expect("shutdown"),
            CoreIpcResponse::Accepted
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    /// W01-06 (Form B real IPC): Synchronous apply blocking IN PLACE on the polling thread
    /// (no `spawn_blocking`, mirroring native Win32 `SendInput` holding `DesktopCore::held`)
    /// for 350ms MUST NOT starve `Owner::run`: Stop returns in <150ms with `Terminated`,
    /// `latched_epoch=2`, `applied_prefix=0`, `in_flight_unknown=true`, `cleanup_confirmed=false`;
    /// concurrent Status immediately reads `Terminated`; token is already cancelled when the
    /// blocked call unblocks; Resume succeeds once background cleanup finishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn w01_06_form_b_inline_sync_apply_does_not_starve_stop_or_status() {
        struct UnblockOnDrop(SyncApplyGate);
        impl Drop for UnblockOnDrop {
            fn drop(&mut self) {
                let (lock, cvar) = &*self.0;
                let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
                *released = true;
                cvar.notify_all();
            }
        }

        let dir = tempfile::tempdir().expect("temp dir inline");
        let desktop = ProbeDesktop::new();
        desktop.contend_held_on_sync_apply.store(true, Ordering::SeqCst);
        desktop.inline_sync_apply.store(true, Ordering::SeqCst);
        let (client, task) =
            spawn_form_b_standard_server(dir.path(), "w01-06-form-b-inline-sync", desktop.clone()).await;

        let obs_id = match client
            .request(CoreIpcRequest::Observe(CaptureRequest::default()))
            .await
            .expect("observe")
        {
            CoreIpcResponse::Observation { observation_id, .. } => observation_id,
            other => panic!("expected Observation, got {other:?}"),
        };
        let status = match client.request(CoreIpcRequest::Status).await.expect("status") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        let lease = match client
            .request(CoreIpcRequest::AcquireLease {
                holder: ClientIdentity::new("kiki-b-w01-06-inline", GrantOwner::Cli, Some(6501)),
                domain: InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
            .expect("lease")
        {
            CoreIpcResponse::LeaseGranted(l) => l,
            other => panic!("expected LeaseGranted, got {other:?}"),
        };

        let sync_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let _guard = UnblockOnDrop(sync_gate.clone());
        *desktop.sync_block_apply.lock().unwrap_or_else(|e| e.into_inner()) = Some(sync_gate.clone());
        let entered = desktop.sync_apply_entered.notified();
        tokio::pin!(entered);
        entered.as_mut().enable();

        let c_sub = client.clone();
        let l_sub = lease.clone();
        let sid = status.session_id.clone();
        let gen1 = status.generation_id;
        let blocked_submit = tokio::spawn(async move {
            c_sub
                .request(CoreIpcRequest::Submit {
                    lease: l_sub,
                    envelope: test_envelope(&sid, gen1, 1, Some(obs_id)),
                    action: CoreAction::Key {
                        chord: vec!["a".into()],
                    },
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .expect("inline sync apply entered holding shared_held_lock");

        // Unlock from an independent OS thread after 350ms.
        let unlock_gate = sync_gate.clone();
        let unlock_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(350));
            let (lock, cvar) = &*unlock_gate;
            let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
            *released = true;
            cvar.notify_all();
        });

        let stop_started = Instant::now();
        let stop_resp = tokio::time::timeout(Duration::from_millis(150), client.request(CoreIpcRequest::Stop))
            .await
            .expect("Form B Stop MUST return in <150ms even during 350ms inline sync apply")
            .expect("Form B Stop reply");
        let stop_elapsed = stop_started.elapsed();
        assert!(
            stop_elapsed < Duration::from_millis(150),
            "Form B Stop starved by inline sync apply: {stop_elapsed:?}"
        );
        match stop_resp {
            CoreIpcResponse::Stopped(report) => {
                assert_eq!(report.latched_epoch, ExecutionEpoch(2));
                assert_eq!(report.applied_prefix, 0);
                assert!(report.in_flight_unknown);
                assert!(!report.cleanup_confirmed);
                assert!(report.cleanup_error.is_some());
            }
            other => panic!("expected Stopped(StopReport), got {other:?}"),
        }

        // Concurrent Status MUST immediately observe Terminated & epoch 2 while lock is still held.
        let status_started = Instant::now();
        let st_now = tokio::time::timeout(Duration::from_millis(100), client.request(CoreIpcRequest::Status))
            .await
            .expect("Form B Status MUST respond immediately while inline sync apply holds lock")
            .expect("Form B Status reply");
        assert!(status_started.elapsed() < Duration::from_millis(100));
        match st_now {
            CoreIpcResponse::Status { session, .. } => {
                assert_eq!(session.state, SessionState::Terminated);
                assert_eq!(session.execution_epoch, ExecutionEpoch(2));
            }
            other => panic!("expected Status, got {other:?}"),
        }

        // Blocked submit MUST also have received Blocked before the 350ms unlock completes.
        let submit_reply = tokio::time::timeout(Duration::from_millis(100), blocked_submit)
            .await
            .expect("interrupted submit must finish before 350ms unlock")
            .expect("join submit")
            .expect("ipc submit reply");
        assert!(
            matches!(
                submit_reply,
                CoreIpcResponse::Error {
                    code: IpcErrorCode::Blocked,
                    ..
                }
            ),
            "expected Blocked for interrupted submit, got {submit_reply:?}"
        );

        let _ = unlock_thread.join();
        // The blocked thread wakes up some time after it was released. It leaves
        // one of these two traces once it has looked at its token.
        tokio::time::timeout(Duration::from_secs(2), async {
            while !desktop.trace_log().iter().any(|entry| {
                matches!(*entry, "sync_apply_cancelled_after_unblock" | "apply_completed")
            }) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("inline sync apply must return after the unlock");
        assert!(
            desktop.sync_apply_saw_cancelled.load(Ordering::SeqCst),
            "cancellation token must already be cancelled when 350ms inline sync apply unblocks"
        );

        let mut resumed = false;
        for _ in 0..40 {
            if client.request(CoreIpcRequest::Resume).await.expect("resume retry") == CoreIpcResponse::Accepted {
                resumed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(resumed, "Form B Resume must succeed after background cleanup clears");
        assert!(desktop.release_count() >= 1);
        assert!(desktop.applied_primitives().is_empty());

        assert_eq!(
            client.request(CoreIpcRequest::Shutdown).await.expect("shutdown"),
            CoreIpcResponse::Accepted
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    /// W01-08 (Form B real IPC): Same `ClientIdentity` releases `GrantId(1)`,
    /// re-acquires `GrantId(2)`, and reuses an old `command_id` -> MUST return
    /// `InvalidRequest` without growing apply count or `next_seq`.
    #[tokio::test]
    async fn w01_08_form_b_same_holder_new_lease_reuse_command_id_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let desktop = ProbeDesktop::new();
        let (client, task) = spawn_form_b_standard_server(dir.path(), "w01-08-form-b-re-lease", desktop.clone()).await;

        let st0 = match client.request(CoreIpcRequest::Status).await.expect("status 0") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        let holder = ClientIdentity::new("cli-b-w01-08-re-lease", GrantOwner::Cli, Some(6502));
        let lease_1 = match client
            .request(CoreIpcRequest::AcquireLease {
                holder: holder.clone(),
                domain: InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
            .expect("acquire lease 1")
        {
            CoreIpcResponse::LeaseGranted(l) => l,
            other => panic!("expected LeaseGranted 1, got {other:?}"),
        };

        let env1 = Envelope {
            session_id: st0.session_id.clone(),
            generation_id: st0.generation_id,
            scene_revision: st0.scene_revision,
            observation_id: None,
            seq: 1,
            command_id: "cmd-1".into(),
        };
        let first = client
            .request(CoreIpcRequest::Submit {
                lease: lease_1.clone(),
                envelope: env1.clone(),
                action: CoreAction::Text("alpha".into()),
            })
            .await
            .expect("first submit");
        assert!(matches!(first, CoreIpcResponse::Submitted { .. }), "got {first:?}");
        let same_lease_retry = client
            .request(CoreIpcRequest::Submit {
                lease: lease_1.clone(),
                envelope: env1.clone(),
                action: CoreAction::Text("alpha".into()),
            })
            .await
            .expect("same lease retry");
        assert_eq!(same_lease_retry, first);
        assert_eq!(desktop.applied_primitives().len(), 1);

        assert_eq!(
            client
                .request(CoreIpcRequest::ReleaseLease {
                    lease_id: lease_1.lease_id,
                    holder: holder.clone(),
                })
                .await
                .expect("release lease 1"),
            CoreIpcResponse::LeaseReleased
        );
        let lease_2 = match client
            .request(CoreIpcRequest::AcquireLease {
                holder: holder.clone(),
                domain: InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
            .expect("acquire lease 2")
        {
            CoreIpcResponse::LeaseGranted(l) => l,
            other => panic!("expected LeaseGranted 2, got {other:?}"),
        };
        assert_ne!(lease_1.lease_id, lease_2.lease_id);

        let reused_under_new_lease = client
            .request(CoreIpcRequest::Submit {
                lease: lease_2,
                envelope: env1,
                action: CoreAction::Text("alpha".into()),
            })
            .await
            .expect("reuse under new lease");
        assert!(
            matches!(
                reused_under_new_lease,
                CoreIpcResponse::Error {
                    code: IpcErrorCode::InvalidRequest,
                    ..
                }
            ),
            "Form B: same-holder re-lease reusing old command_id MUST return InvalidRequest, got {reused_under_new_lease:?}"
        );
        assert_eq!(desktop.applied_primitives().len(), 1);
        let st_after = match client.request(CoreIpcRequest::Status).await.expect("status after") {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("expected Status, got {other:?}"),
        };
        assert_eq!(st_after.next_seq, 2);

        assert_eq!(
            client.request(CoreIpcRequest::Shutdown).await.expect("shutdown"),
            CoreIpcResponse::Accepted
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn form_b_w2a_browser_capability_execution_and_stop_cancellation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let desktop = ProbeDesktop::new();
        let adapter = super::w2a_browser_e1_ipc::ProbeBrowserAdapter::new();
        let overlay = Arc::new(FakeOverlay::new());
        let models = builtin_models(dir.path());
        let app = AppConfig::default();
        let config_path = dir.path().join("settings.toml");
        let ledger = JsonlLedger::new(dir.path().join("ledger.jsonl")).expect("jsonl ledger");

        let control = start_control(ControlConfig::default(), desktop, overlay.clone(), None, models)
            .await
            .expect("start Form B control");
        let service_adapter: Arc<dyn kiki_dive_runtime::control::BrowserServiceAdapter> = adapter.clone();
        let server = DaemonServer::new(control, overlay, config_path, &app, ledger)
            .expect("create Form B DaemonServer")
            .with_browser(service_adapter);
        let pipe = unique_pipe("form-b-w2a-browser");
        let task = spawn_ipc_server(&pipe, server).expect("spawn Form B ipc server");
        let client = CoreLocalIpcClient::new(&pipe);

        let epoch = match client.request(CoreIpcRequest::Status).await.expect("status") {
            CoreIpcResponse::Status {
                session,
                capabilities,
                ..
            } => {
                assert!(capabilities.ego_v1, "Form B Status must advertise ego_v1 == true");
                session.execution_epoch
            }
            other => panic!("expected Status, got {other:?}"),
        };
        let ok_resp = client
            .request(CoreIpcRequest::Browser(
                super::w2a_browser_e1_ipc::browser_call(
                    epoch,
                    divekit_contract::BrowserRequest::Run {
                        script: "console.log('form-b');".to_owned(),
                        timeout_ms: Some(5_000),
                    },
                ),
            ))
            .await
            .expect("form b browser call");
        assert!(
            matches!(ok_resp, CoreIpcResponse::Browser(ref r) if r.ok && r.exit_code == Some(0)),
            "Form B Browser call must execute through mounted adapter: {ok_resp:?}"
        );

        let hold_call = super::w2a_browser_e1_ipc::browser_call(
            epoch,
            divekit_contract::BrowserRequest::Run {
                script: "hold until stop".to_owned(),
                timeout_ms: None,
            },
        );
        let hold_id = hold_call.command_id;
        let bg_client = client.clone();
        let bg = tokio::spawn(async move {
            bg_client
                .request(CoreIpcRequest::Browser(hold_call))
                .await
                .expect("form b in-flight browser call")
        });
        tokio::time::timeout(Duration::from_secs(2), adapter.entered.notified())
            .await
            .expect("form b adapter never entered in-flight script");

        let started = Instant::now();
        let stop_resp = client.request(CoreIpcRequest::Stop).await.expect("form b stop");
        let cancelled = tokio::time::timeout(Duration::from_secs(2), bg)
            .await
            .expect("form b in-flight browser call did not settle")
            .expect("join form b browser task");
        let elapsed = started.elapsed();
        assert!(matches!(stop_resp, CoreIpcResponse::Stopped(_)));
        assert!(
            matches!(
                cancelled,
                CoreIpcResponse::Browser(ref r) if r.command_id == hold_id && r.cancelled && !r.ok
            ),
            "Form B Stop must cancel in-flight browser command: {cancelled:?}"
        );
        assert!(
            elapsed < Duration::from_millis(100),
            "Form B Stop must cancel in-flight browser command in <100ms, took {elapsed:?}"
        );

        assert_eq!(
            client.request(CoreIpcRequest::Shutdown).await.expect("shutdown"),
            CoreIpcResponse::Accepted
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
    /// Real Form B E1 IPC regression on `FakeDesktop` (`DaemonServer` -> `Owner` -> `Work` -> `DesktopCore`):
    /// verifies `MouseDown` -> `KeyDown` -> periodic `Observe` & `ObservePassive` (valid JPEG, monotonic
    /// `observation_id`, zero held-input drop) -> `Move` -> `MouseUp` & `KeyUp`, explicit `ReleaseAll`,
    /// and emergency `Stop` releasing all held inputs without cursor pullback.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn form_b_e1_hold_release_stop_and_periodic_observe_jpeg() {
        let dir = tempfile::tempdir().expect("temp dir");
        let desktop = Arc::new(FakeDesktop::new());
        let mut frame = RgbaImage::new(1280, 720);
        for (x, y, px) in frame.enumerate_pixels_mut() {
            *px = image::Rgba([(x % 239) as u8, (y % 239) as u8, 200, 255]);
        }
        desktop.set_frame(frame).expect("set frame");

        let mut app = AppConfig::default();
        app.control.execution_mode = ExecutionMode::Standard;
        let control = start_control(
            ControlConfig::from(&app),
            desktop.clone(),
            Arc::new(FakeOverlay::new()),
            None,
            builtin_models(dir.path()),
        )
        .await
        .expect("start Form B control");
        let server = DaemonServer::new_with_options(
            control,
            Arc::new(FakeOverlay::new()),
            dir.path().join("config.toml"),
            &app,
            Arc::new(JsonlLedger::new(dir.path().join("ledger")).expect("ledger")),
            None,
            None,
            None,
            Some(desktop.clone()),
        )
        .expect("build Form B server");
        let pipe = unique_pipe("form-b-hold-release-observe");
        let task = spawn_ipc_server(&pipe, server).expect("spawn Form B IPC server");
        let client = CoreLocalIpcClient::new(&pipe);

        let st0 = match client.request(CoreIpcRequest::Status).await.expect("status 0") {
            CoreIpcResponse::Status { session, route, .. } => {
                assert!(
                    route.is_some(),
                    "Form B Status must expose ResidentRouteInfo"
                );
                session
            }
            other => panic!("expected Status, got {other:?}"),
        };
        let obs1 = match client
            .request(CoreIpcRequest::Observe(CaptureRequest {
                monitor_id: None,
                max_size: Some((320, 180)),
            }))
            .await
            .expect("observe 1")
        {
            CoreIpcResponse::Observation {
                observation_id, image, ..
            } => {
                let decoded = image::load_from_memory_with_format(&image, image::ImageFormat::Jpeg)
                    .expect("Form B Observe JPEG");
                assert_eq!(decoded.width(), 320);
                observation_id
            }
            other => panic!("expected Observation 1, got {other:?}"),
        };
        let lease = match client
            .request(CoreIpcRequest::AcquireLease {
                holder: ClientIdentity::new("skydive-form-b", GrantOwner::Cli, Some(7201)),
                domain: InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
            .expect("acquire lease")
        {
            CoreIpcResponse::LeaseGranted(l) => l,
            other => panic!("expected LeaseGranted, got {other:?}"),
        };

        let p_start = NormPoint { x: 0.15, y: 0.2 };
        let p_end = NormPoint { x: 0.85, y: 0.75 };

        for (seq, obs, action) in [
            (
                1,
                Some(obs1),
                CoreAction::MouseDown {
                    target: Some(Target::Point(p_start)),
                    button: MouseButton::Left,
                },
            ),
            (2, None, CoreAction::KeyDown { key: "Shift".into() }),
        ] {
            let resp = client
                .request(CoreIpcRequest::Submit {
                    lease: lease.clone(),
                    envelope: test_envelope(&st0.session_id, st0.generation_id, seq, obs),
                    action,
                })
                .await
                .expect("hold submit");
            assert!(matches!(resp, CoreIpcResponse::Submitted { .. }), "seq {seq}: {resp:?}");
        }
        assert_eq!(desktop.held_buttons(), vec![MouseButton::Left]);
        assert_eq!(desktop.held_keys(), vec!["Shift".to_owned()]);

        // Periodic Observe + ObservePassive while held.
        let mut last_obs = obs1;
        for _ in 0..2 {
            match client
                .request(CoreIpcRequest::Observe(CaptureRequest {
                    monitor_id: None,
                    max_size: Some((320, 180)),
                }))
                .await
                .expect("form b periodic observe")
            {
                CoreIpcResponse::Observation {
                    observation_id, image, ..
                } => {
                    assert!(observation_id > last_obs);
                    last_obs = observation_id;
                    let decoded = image::load_from_memory_with_format(&image, image::ImageFormat::Jpeg)
                        .expect("Form B periodic Observe JPEG");
                    assert_eq!(decoded.width(), 320);
                }
                other => panic!("expected periodic Observation, got {other:?}"),
            }
            match client
                .request(CoreIpcRequest::ObservePassive(CaptureRequest {
                    monitor_id: None,
                    max_size: Some((160, 90)),
                }))
                .await
                .expect("form b passive observe")
            {
                CoreIpcResponse::Observation {
                    observation_id, image, ..
                } => {
                    assert_eq!(observation_id, 0);
                    let decoded = image::load_from_memory_with_format(&image, image::ImageFormat::Jpeg)
                        .expect("Form B passive JPEG");
                    assert_eq!(decoded.width(), 160);
                }
                other => panic!("expected passive Observation, got {other:?}"),
            }
            assert_eq!(desktop.held_buttons(), vec![MouseButton::Left]);
            assert_eq!(desktop.held_keys(), vec!["Shift".to_owned()]);
        }

        // Move while held, then release in place.
        for (seq, obs, action) in [
            (
                3,
                Some(last_obs),
                CoreAction::Move {
                    target: Target::Point(p_end),
                },
            ),
            (
                4,
                None,
                CoreAction::MouseUp {
                    target: None,
                    button: MouseButton::Left,
                },
            ),
            (5, None, CoreAction::KeyUp { key: "Shift".into() }),
        ] {
            let resp = client
                .request(CoreIpcRequest::Submit {
                    lease: lease.clone(),
                    envelope: test_envelope(&st0.session_id, st0.generation_id, seq, obs),
                    action,
                })
                .await
                .expect("move+release");
            assert!(matches!(resp, CoreIpcResponse::Submitted { .. }), "seq {seq}: {resp:?}");
        }
        assert!(desktop.held_buttons().is_empty());
        assert!(desktop.held_keys().is_empty());

        // Re-hold + Move + explicit ReleaseAll.
        for (seq, action) in [
            (
                6,
                CoreAction::MouseDown {
                    target: Some(Target::Point(p_start)),
                    button: MouseButton::Right,
                },
            ),
            (7, CoreAction::KeyDown { key: "Control".into() }),
            (
                8,
                CoreAction::Move {
                    target: Target::Point(p_end),
                },
            ),
            (9, CoreAction::ReleaseAll),
        ] {
            let resp = client
                .request(CoreIpcRequest::Submit {
                    lease: lease.clone(),
                    envelope: test_envelope(&st0.session_id, st0.generation_id, seq, None),
                    action,
                })
                .await
                .expect("form b release_all");
            assert!(matches!(resp, CoreIpcResponse::Submitted { .. }), "seq {seq}: {resp:?}");
        }
        assert!(desktop.held_buttons().is_empty());
        assert!(desktop.held_keys().is_empty());

        // Re-hold + Move + Stop -> releases held inputs in place without pulling cursor back.
        for (seq, action) in [
            (
                10,
                CoreAction::MouseDown {
                    target: Some(Target::Point(p_start)),
                    button: MouseButton::Left,
                },
            ),
            (11, CoreAction::KeyDown { key: "Alt".into() }),
            (
                12,
                CoreAction::Move {
                    target: Target::Point(p_end),
                },
            ),
        ] {
            let resp = client
                .request(CoreIpcRequest::Submit {
                    lease: lease.clone(),
                    envelope: test_envelope(&st0.session_id, st0.generation_id, seq, None),
                    action,
                })
                .await
                .expect("form b pre-stop hold");
            assert!(matches!(resp, CoreIpcResponse::Submitted { .. }), "seq {seq}: {resp:?}");
        }
        assert_eq!(desktop.held_buttons(), vec![MouseButton::Left]);
        assert_eq!(desktop.held_keys(), vec!["Alt".to_owned()]);

        let stop_resp = client.request(CoreIpcRequest::Stop).await.expect("form b stop");
        assert!(
            matches!(stop_resp, CoreIpcResponse::Stopped(ref r) if r.cleanup_confirmed),
            "expected Stopped(cleanup_confirmed=true), got {stop_resp:?}"
        );
        assert!(desktop.held_buttons().is_empty());
        assert!(desktop.held_keys().is_empty());

        match client
            .request(CoreIpcRequest::ObservePassive(CaptureRequest {
                monitor_id: None,
                max_size: Some((320, 180)),
            }))
            .await
            .expect("form b passive observe after stop")
        {
            CoreIpcResponse::Observation {
                image,
                pointer: Some(ptr),
                ..
            } => {
                image::load_from_memory_with_format(&image, image::ImageFormat::Jpeg)
                    .expect("Form B passive JPEG after Stop");
                assert!(
                    (ptr.point.x - p_end.x).abs() < 0.02 && (ptr.point.y - p_end.y).abs() < 0.02,
                    "Form B Stop must not pull cursor back; expected near {p_end:?}, got {:?}",
                    ptr.point
                );
                assert!(!ptr.left && !ptr.right);
            }
            other => panic!("expected Observation with pointer after Stop, got {other:?}"),
        }

        assert_eq!(
            client.request(CoreIpcRequest::Shutdown).await.expect("shutdown"),
            CoreIpcResponse::Accepted
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    /// Form B `CoreIpcResponse::Status` exposes sanitized `ResidentRouteInfo` (provider, model,
    /// credential-free endpoint, `local_only`) for both cloud and local-only configurations, plus
    /// CLI `with_route_info` / `with_local_only` overrides.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn form_b_status_exposes_sanitized_resident_route_for_cloud_and_local_only() {
        // 1. Cloud provider -> local_only == false, sanitized endpoint.
        {
            let dir = tempfile::tempdir().expect("temp dir cloud");
            let mut app = AppConfig::default();
            app.providers.insert(
                "acme".into(),
                kiki_dive_runtime::config::ProviderConfig {
                    kind: "openai".into(),
                    endpoint: Some("https://api.example.com:8443/v1/".into()),
                    model: Some("gpt-4o".into()),
                    ..Default::default()
                },
            );
            app.routing.brain = "acme".into();
            let control = start_control(
                ControlConfig::from(&app),
                ProbeDesktop::new(),
                Arc::new(FakeOverlay::new()),
                None,
                builtin_models(dir.path()),
            )
            .await
            .expect("start cloud control");
            let server = DaemonServer::new(
                control,
                Arc::new(FakeOverlay::new()),
                dir.path().join("config.toml"),
                &app,
                JsonlLedger::new(dir.path().join("ledger")).expect("ledger"),
            )
            .expect("build cloud server");
            let pipe = unique_pipe("form-b-route-cloud");
            let task = spawn_ipc_server(&pipe, server).expect("spawn cloud IPC");
            let client = CoreLocalIpcClient::new(&pipe);

            match client.request(CoreIpcRequest::Status).await.expect("cloud status") {
                CoreIpcResponse::Status { route, .. } => {
                    assert_eq!(
                        route,
                        Some(ResidentRouteInfo {
                            provider: Some("acme".into()),
                            model: Some("gpt-4o".into()),
                            endpoint: Some("https://api.example.com:8443/v1".into()),
                            local_only: false,
                        })
                    );
                }
                other => panic!("expected Status, got {other:?}"),
            }
            assert_eq!(
                client.request(CoreIpcRequest::Shutdown).await.expect("shutdown"),
                CoreIpcResponse::Accepted
            );
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }

        // 2. Local loopback provider -> local_only == true; and with_route_info sanitizes credentials/query.
        {
            let dir = tempfile::tempdir().expect("temp dir local");
            let mut app = AppConfig::default();
            app.providers.insert(
                "local_vlm".into(),
                kiki_dive_runtime::config::ProviderConfig {
                    kind: "ollama".into(),
                    endpoint: Some("http://127.0.0.1:11434/v1".into()),
                    model: Some("qwen2.5-vl".into()),
                    ..Default::default()
                },
            );
            app.routing.brain = "local_vlm".into();
            let control = start_control(
                ControlConfig::from(&app),
                ProbeDesktop::new(),
                Arc::new(FakeOverlay::new()),
                None,
                builtin_models(dir.path()),
            )
            .await
            .expect("start local control");
            let server = DaemonServer::new(
                control,
                Arc::new(FakeOverlay::new()),
                dir.path().join("config.toml"),
                &app,
                JsonlLedger::new(dir.path().join("ledger")).expect("ledger"),
            )
            .expect("build local server");
            assert_eq!(
                server.route_info(),
                ResidentRouteInfo {
                    provider: Some("local_vlm".into()),
                    model: Some("qwen2.5-vl".into()),
                    endpoint: Some("http://127.0.0.1:11434/v1".into()),
                    local_only: true,
                }
            );
            let server = server.with_route_info(ResidentRouteInfo {
                provider: Some("local_vlm".into()),
                model: Some("qwen2.5-vl".into()),
                endpoint: Some("http://user:secret@127.0.0.1:11434/v1?api_key=leak#frag".into()),
                local_only: true,
            });
            let pipe = unique_pipe("form-b-route-local");
            let task = spawn_ipc_server(&pipe, server).expect("spawn local IPC");
            let client = CoreLocalIpcClient::new(&pipe);

            match client.request(CoreIpcRequest::Status).await.expect("local status") {
                CoreIpcResponse::Status { route, .. } => {
                    assert_eq!(
                        route,
                        Some(ResidentRouteInfo {
                            provider: Some("local_vlm".into()),
                            model: Some("qwen2.5-vl".into()),
                            endpoint: Some("http://127.0.0.1:11434/v1".into()),
                            local_only: true,
                        })
                    );
                }
                other => panic!("expected Status, got {other:?}"),
            }
            assert_eq!(
                client.request(CoreIpcRequest::Shutdown).await.expect("shutdown"),
                CoreIpcResponse::Accepted
            );
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }

    #[tokio::test]
    async fn form_b_dry_run_refuses_browser_run_without_invoking_adapter() {
        let dir = tempfile::tempdir().expect("temp dir");
        let desktop = ProbeDesktop::new();
        let adapter = super::w2a_browser_e1_ipc::ProbeBrowserAdapter::new();
        let overlay = Arc::new(FakeOverlay::new());
        let mut app = AppConfig::default();
        app.control.execution_mode = ExecutionMode::DryRun;
        let control = start_control(
            ControlConfig::from(&app),
            desktop,
            overlay.clone(),
            None,
            builtin_models(dir.path()),
        )
        .await
        .expect("start Form B control in dry_run");
        let ledger = JsonlLedger::new(dir.path().join("ledger.jsonl")).expect("jsonl ledger");
        let service_adapter: Arc<dyn kiki_dive_runtime::control::BrowserServiceAdapter> = adapter.clone();
        let server = DaemonServer::new(control, overlay, dir.path().join("settings.toml"), &app, ledger)
            .expect("create Form B DaemonServer")
            .with_browser(service_adapter);
        let pipe = unique_pipe("form-b-browser-dry-run");
        let task = spawn_ipc_server(&pipe, server).expect("spawn Form B IPC server");
        let client = CoreLocalIpcClient::new(&pipe);

        let epoch = match client.request(CoreIpcRequest::Status).await.expect("status") {
            CoreIpcResponse::Status {
                session, capabilities, ..
            } => {
                assert!(capabilities.ego_v1, "Form B Status must advertise ego_v1");
                session.execution_epoch
            }
            other => panic!("expected Status, got {other:?}"),
        };

        let dry = client
            .request(CoreIpcRequest::Browser(
                super::w2a_browser_e1_ipc::browser_call(
                    epoch,
                    divekit_contract::BrowserRequest::Run {
                        script: "console.log('form-b-dry-run-must-not-execute');".to_owned(),
                        timeout_ms: Some(5_000),
                    },
                ),
            ))
            .await
            .expect("form b dry_run browser call");
        match dry {
            CoreIpcResponse::Browser(receipt) => {
                assert!(!receipt.ok, "Form B dry_run must refuse Run: {receipt:?}");
                assert!(
                    receipt.error.as_deref().is_some_and(|e| e.contains("dry_run")),
                    "Form B dry_run refusal reason missing: {receipt:?}"
                );
            }
            other => panic!("expected BrowserReceipt in Form B dry_run, got {other:?}"),
        }
        assert_eq!(
            adapter.run_calls(),
            0,
            "Form B dry_run must not invoke the mounted browser adapter for Run"
        );

        match client
            .request(CoreIpcRequest::Browser(
                super::w2a_browser_e1_ipc::browser_call(epoch, divekit_contract::BrowserRequest::Status),
            ))
            .await
            .expect("form b dry_run browser status")
        {
            CoreIpcResponse::Browser(receipt) => {
                assert!(
                    receipt.ok,
                    "Form B Status probe must stay allowed in dry_run: {receipt:?}"
                );
                assert_eq!(receipt.cli_version.as_deref(), Some("ego-browser test-stub"));
            }
            other => panic!("expected BrowserReceipt for Form B Status, got {other:?}"),
        }
        assert_eq!(adapter.run_calls(), 0);

        assert_eq!(
            client.request(CoreIpcRequest::Shutdown).await.expect("shutdown"),
            CoreIpcResponse::Accepted
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn form_b_browser_ipc_disconnect_cancels_in_flight_command() {
        let dir = tempfile::tempdir().expect("temp dir");
        let desktop = ProbeDesktop::new();
        let adapter = super::w2a_browser_e1_ipc::ProbeBrowserAdapter::new();
        let overlay = Arc::new(FakeOverlay::new());
        let mut app = AppConfig::default();
        app.control.execution_mode = ExecutionMode::Standard;
        let control = start_control(
            ControlConfig::from(&app),
            desktop,
            overlay.clone(),
            None,
            builtin_models(dir.path()),
        )
        .await
        .expect("start Form B control");
        let ledger = JsonlLedger::new(dir.path().join("ledger.jsonl")).expect("jsonl ledger");
        let service_adapter: Arc<dyn kiki_dive_runtime::control::BrowserServiceAdapter> = adapter.clone();
        let server = DaemonServer::new(control, overlay, dir.path().join("settings.toml"), &app, ledger)
            .expect("create Form B DaemonServer")
            .with_browser(service_adapter);
        let pipe = unique_pipe("form-b-browser-disconnect");
        let task = spawn_ipc_server(&pipe, server).expect("spawn Form B IPC server");
        let client = CoreLocalIpcClient::new(&pipe);

        let epoch = match client.request(CoreIpcRequest::Status).await.expect("status") {
            CoreIpcResponse::Status { session, .. } => session.execution_epoch,
            other => panic!("expected Status, got {other:?}"),
        };
        let hold_call = super::w2a_browser_e1_ipc::browser_call(
            epoch,
            divekit_contract::BrowserRequest::Run {
                script: "hold until form-b client disconnect".to_owned(),
                timeout_ms: None,
            },
        );
        let hold_client = client.clone();
        let client_task =
            tokio::spawn(async move { hold_client.request(CoreIpcRequest::Browser(hold_call)).await });
        tokio::time::timeout(Duration::from_secs(2), adapter.entered.notified())
            .await
            .expect("form b adapter never entered in-flight script");

        client_task.abort();
        let _ = client_task.await;
        tokio::time::timeout(Duration::from_millis(500), adapter.hold_cancelled.notified())
            .await
            .expect("Form B server must cancel in-flight browser command when IPC client disconnects");

        assert_eq!(
            client.request(CoreIpcRequest::Shutdown).await.expect("shutdown"),
            CoreIpcResponse::Accepted
        );
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
}
