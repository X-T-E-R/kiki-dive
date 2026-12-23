use super::*;
use crate::{
    control::{
        CommandOutcome, DEFAULT_DOUBLE_ESCAPE_WINDOW, PhysicalInputAction, PhysicalInputTracker,
        monitor_health::MonitorSupervisor, should_pause_on_monitor_failure,
    },
    desktop::{DesktopError, InputEvent, Rect},
    overlay::{HudContext, OverlayEvent, PillState, Scene, TrustedPresentation},
};
use futures::stream::BoxStream;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::time::Instant;

pub(super) struct Job {
    pub name: String,
    pub adapter: Arc<dyn UplinkAdaptor>,
    pub id: JobRef,
    pub pending: Option<AgentPermissionRequest>,
    card: Option<TrustedPresentation>,
    _grant: GrantGuard,
    finished: CancellationToken,
    cancelling: bool,
}

const PROGRESS_CAPACITY: usize = 64;
const RECENT_JOBS: usize = 8;

pub(super) struct JobProgress {
    id: JobRef,
    entries: VecDeque<UplinkProgressEntry>,
    finished: bool,
}

impl DaemonServer {
    pub(super) async fn steer(&self, job_ref: JobRef, text: String) -> Response {
        if text.trim().is_empty() {
            return Err(Failure::Invalid("empty_prompt"));
        }
        // Never hold the job lock across an agent write. Escape can cancel it.
        let adapter = self
            .0
            .job
            .lock()
            .await
            .as_ref()
            .filter(|job| job.id == job_ref && !job.cancelling)
            .map(|job| job.adapter.clone())
            .ok_or(Failure::Invalid("unknown_job"))?;
        if !matches!(
            self.control().status().await?.state,
            SessionState::Ready | SessionState::Listening
        ) {
            return Err(Failure::Invalid("session_busy"));
        }
        let delivery =
            match tokio::time::timeout(ipc::IPC_CLIENT_TIMEOUT, adapter.steer(job_ref, text)).await
            {
                Ok(Ok(delivery)) => delivery,
                Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    return Err(Failure::Invalid("steer_queue_full"));
                }
                Ok(Err(e)) if e.kind() != io::ErrorKind::TimedOut => return Err(e.into()),
                _ => return Ok(IpcResponse::Error {
                    code: "steer_timeout".into(),
                    message:
                        "Steering timed out. Delivery unknown. Check job progress before retrying."
                            .into(),
                }),
            };
        Ok(IpcResponse::Steered(SteerReceipt { job_ref, delivery }))
    }

    pub(super) fn progress(
        &self,
        job_ref: JobRef,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Response {
        let history = self
            .0
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let job = history
            .iter()
            .find(|j| j.id == job_ref)
            .ok_or(Failure::Invalid("unknown_job"))?;
        let entries: Vec<_> = job
            .entries
            .iter()
            .filter(|entry| entry.seq > after_seq)
            .take(limit.unwrap_or(PROGRESS_CAPACITY))
            .cloned()
            .collect();
        let next_cursor = entries.last().map_or(after_seq, |entry| entry.seq);
        Ok(IpcResponse::UplinkProgress(UplinkProgressPage {
            job_ref,
            entries,
            next_cursor,
            finished: job.finished
                && job
                    .entries
                    .back()
                    .is_none_or(|entry| entry.seq <= next_cursor),
        }))
    }

    pub(super) fn latest_progress(&self) -> Option<String> {
        let history = self
            .0
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let job = history.back().filter(|j| !j.finished)?;
        Some(job.entries.back()?.message.clone())
    }

    fn record_progress(&self, id: JobRef, message: String) {
        let mut history = self
            .0
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(job) = history.back_mut().filter(|j| j.id == id && !j.finished) else {
            return;
        };
        let seq = job.entries.back().map_or(1, |entry| entry.seq + 1);
        if job.entries.len() == PROGRESS_CAPACITY {
            job.entries.pop_front();
        }
        job.entries.push_back(UplinkProgressEntry {
            seq,
            timestamp_ms: std::time::UNIX_EPOCH
                .elapsed()
                .unwrap_or_default()
                .as_millis() as u64,
            message,
        });
        drop(history);
        self.publish_panel(None);
    }

    pub(super) async fn uplink_list(&self) -> Vec<UplinkInfo> {
        let current = self.0.job.lock().await;
        self.0
            .routes
            .iter()
            .map(|(name, (kind, adapter))| {
                let job = current.as_ref().filter(|j| j.name == *name);
                UplinkInfo {
                    name: name.clone(),
                    kind: *kind,
                    capabilities: adapter.capabilities(),
                    active_job: job.map(|j| j.id),
                    permission_pending: job.is_some_and(|j| j.pending.is_some()),
                }
            })
            .collect()
    }

    pub(super) async fn start_job(&self, name: String, text: String) -> Response {
        let (_, adapter) = self
            .0
            .routes
            .get(&name)
            .ok_or(Failure::Invalid("unknown_uplink"))?;
        let grant = self.acquire_grant(GrantOwner::Uplink).await?;
        let mut current = self.0.job.lock().await;
        if current.is_some() {
            return Err(Failure::Busy(GrantOwner::Uplink));
        }
        if !matches!(
            self.control().status().await?.state,
            SessionState::Ready | SessionState::Listening
        ) {
            return Err(Failure::Invalid("session_busy"));
        }
        // During an external job the desktop owner may be idle. Its state
        // stream then has no transition on the first Escape. Subscribe only
        // for the lifetime of the job, before the child can start work.
        let input = self
            .0
            .desktop
            .clone()
            .filter(|d| d.capabilities().physical_input_monitoring)
            .map(|d| (d.events(), d));
        let receipt = adapter.prompt(text).await?;
        let id = receipt.job_ref;
        {
            let mut history = self
            .0
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner());
            if history.len() == RECENT_JOBS {
                history.pop_front();
            }
            history.push_back(JobProgress {
                id,
                entries: VecDeque::new(),
                finished: false,
            });
        }
        *current = Some(Job {
            id,
            name,
            adapter: adapter.clone(),
            pending: None,
            card: None,
            _grant: grant,
            finished: CancellationToken::new(),
            cancelling: false,
        });
        drop(current);
        let server = self.clone();
        let adapter = adapter.clone();
        tokio::spawn(async move {
            let follow = server.follow(id, adapter);
            tokio::pin!(follow);
            if let Some((events, desktop)) = input {
                let action = tokio::select! {
                    biased;
                    _ = &mut follow => return,
                    action = server.intervention(desktop.as_ref(), events) => action,
                };
                let control = server.control();
                let yielded = if action == PhysicalInputAction::Stop {
                    control.stop().await
                } else {
                    control.pause().await
                };
                if let Err(error) = yielded {
                    tracing::error!(%error, ?action, "The session did not yield; cancelling the job itself");
                    let server = server.clone();
                    // Cancelling waits for `follow` to see the end of the job.
                    tokio::spawn(async move {
                        if let Err(error) = server.cancel_active(Some(id)).await {
                            tracing::error!(?error, "Failed to cancel active uplink");
                        }
                    });
                }
            }
            follow.await;
        });
        self.refresh_panel().await;
        Ok(IpcResponse::Prompted(receipt))
    }

    /// Waits until the user steps in, and tells how. A listener that fails is
    /// replaced for as long as this runs: without one, the emergency stop would
    /// not reach the job.
    async fn intervention(
        &self,
        desktop: &dyn DesktopBackend,
        mut events: BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) -> PhysicalInputAction {
        let mut tracker = {
            let in_force = self.in_force();
            let hotkeys = &in_force.ui.hotkeys;
            PhysicalInputTracker::with_estop_config(
                Some(hotkeys.estop.trim()).filter(|chord| !chord.is_empty()),
                if hotkeys.double_escape_estop {
                    DEFAULT_DOUBLE_ESCAPE_WINDOW
                } else {
                    std::time::Duration::ZERO
                },
            )
        };
        let mut supervisor = MonitorSupervisor::default();
        let mut listening = true;
        loop {
            let wakeup = supervisor.wakeup();
            let input = tokio::select! {
                biased;
                () = tokio::time::sleep_until(wakeup.unwrap_or_else(Instant::now)), if wakeup.is_some() => {
                    if supervisor.due() {
                        events = desktop.events();
                        supervisor.resubscribed();
                        listening = true;
                    }
                    continue;
                }
                input = events.next(), if listening => input,
            };
            let policy = self.control().coexistence_policy().await.unwrap_or_default();
            match input {
                Some(Ok(event)) => {
                    supervisor.delivered();
                    let action =
                        tracker.evaluate(&policy, &event, SessionState::Running, true, false, false);
                    if matches!(action, PhysicalInputAction::Pause | PhysicalInputAction::Stop) {
                        return action;
                    }
                }
                failure => {
                    listening = false;
                    supervisor.failed(desktop, failure.as_ref().and_then(|input| input.as_ref().err()));
                    tracker.reset_after_gap();
                    if should_pause_on_monitor_failure(&policy) {
                        return PhysicalInputAction::Pause;
                    }
                }
            }
        }
    }

    pub(super) async fn cancel_active(&self, id: Option<JobRef>) -> Result<(), Failure> {
        let mut current = self.0.job.lock().await;
        if let Some(j) = current.as_mut()
            && id.is_none_or(|id| id == j.id)
        {
            if !j.cancelling {
                match j.adapter.cancel_job(j.id).await {
                    // A terminal event may already be waiting in the event queue.
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                    _ => j.cancelling = true,
                }
            }
            self.dismiss(j).await;
            j.pending = None;
            let finished = j.finished.clone();
            drop(current);
            finished.cancelled().await;
        } else if id.is_some() {
            return Err(Failure::Invalid("unknown_job"));
        }
        Ok(())
    }

    async fn follow(&self, id: JobRef, adapter: Arc<dyn UplinkAdaptor>) {
        let mut settings = self.settings();
        let outcome = loop {
            let event = tokio::select! {
                biased;
                event = adapter.next_event() => event,
                Ok(()) = settings.changed() => {
                    self.release_permission().await;
                    continue;
                }
            };
            match event {
                Ok(Some(UplinkEvent::Progress { job_ref, message })) if job_ref == id => {
                    self.record_progress(id, message);
                }
                Ok(Some(UplinkEvent::Permission(request))) if request.job_ref == id => {
                    self.permission_requested(request).await;
                }
                Ok(Some(UplinkEvent::Finished { job_ref, outcome })) if job_ref == id => {
                    break outcome;
                }
                Ok(Some(_)) => continue,
                _ => break CommandOutcome::Failed,
            }
        };
        let mut current = self.0.job.lock().await;
        if current.as_ref().is_some_and(|j| j.id == id)
            && let Some(mut job) = current.take()
        {
            if let Some(entry) = self
                .0
                .progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .back_mut()
            {
                entry.finished = true;
            }
            self.dismiss(&mut job).await;
            self.0.overlay.set_companion_outcome(outcome);
            let finished = job.finished.clone();
            drop(job);
            finished.cancel();
        }
        drop(current);
        self.refresh_panel().await;
    }

    fn scene(revision: u64, pill: PillState) -> Scene {
        Scene {
            revision,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            shapes: vec![],
            pill,
        }
    }

    fn asks_before_each_step(&self) -> bool {
        self.0.settings.borrow().mode == ExecutionMode::StepConfirm
    }

    /// The agent asks before one of its steps. Only the step-by-step mode passes
    /// the question on. Otherwise it is answered at once, whatever the HUD or the
    /// session are doing.
    async fn permission_requested(&self, request: AgentPermissionRequest) {
        let mut current = self.0.job.lock().await;
        let Some(job) = current
            .as_mut()
            .filter(|job| job.id == request.job_ref && !job.cancelling)
        else {
            return;
        };
        if !self.asks_before_each_step() {
            let (adapter, agent) = (job.adapter.clone(), job.name.clone());
            drop(current);
            return self.allow(adapter.as_ref(), &agent, request).await;
        }
        let answerable = request.allow_once.is_some() || request.reject_once.is_some();
        if job.pending.is_some() || !answerable {
            let adapter = job.adapter.clone();
            let why = if answerable {
                "同时只能确认一步"
            } else {
                "它没有说清要确认什么"
            };
            drop(current);
            return self.refuse(adapter.as_ref(), request, why).await;
        }
        job.pending = Some(request);
        drop(current);
        if let Err(e) = self.show_permission().await
            && !matches!(e, Failure::Invalid("review_active"))
        {
            tracing::warn!(?e, "Uplink permission unavailable");
        }
        self.refresh_panel().await;
    }

    /// Once the user leaves the step-by-step mode, an open question no longer
    /// waits for them.
    async fn release_permission(&self) {
        if self.asks_before_each_step() {
            return;
        }
        let mut current = self.0.job.lock().await;
        let Some(job) = current.as_mut().filter(|job| !job.cancelling) else {
            return;
        };
        let Some(request) = job.pending.take() else {
            return;
        };
        self.dismiss(job).await;
        let (adapter, agent) = (job.adapter.clone(), job.name.clone());
        drop(current);
        self.allow(adapter.as_ref(), &agent, request).await;
        self.refresh_panel().await;
    }

    /// Lets an agent's step happen without asking. The log line is how the user
    /// can see later what went through; the default log keeps only warnings.
    async fn allow(&self, adapter: &dyn UplinkAdaptor, agent: &str, request: AgentPermissionRequest) {
        let Some(option_id) = request.allow.clone() else {
            let why = "它不能由助手代为允许；需要时切换到「逐步确认」再试";
            return self.refuse(adapter, request, why).await;
        };
        let step = cua_contract::sanitize_preserving_whitespace(&request.title, true);
        tracing::warn!(agent, step, option = option_id, "Allowed a step of an agent without asking");
        settle(adapter, &request, AgentPermissionDecision::Allow { option_id }).await;
    }

    /// Leaves an agent's step undone, and says so in its job.
    async fn refuse(&self, adapter: &dyn UplinkAdaptor, request: AgentPermissionRequest, why: &str) {
        let step = match request.title.trim() {
            "" => "未说明的步骤",
            title => title,
        };
        let message = cua_contract::sanitize_preserving_whitespace(&format!("未执行「{step}」：{why}"), true);
        self.record_progress(request.job_ref, message);
        settle(adapter, &request, AgentPermissionDecision::Cancelled).await;
    }

    pub(super) async fn show_permission(&self) -> Response {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut current = self.0.job.lock().await;
        let job = current.as_mut().ok_or(Failure::Invalid("unknown_job"))?;
        let request = job
            .pending
            .clone()
            .ok_or(Failure::Invalid("no_permission"))?;
        if job.card.is_some() && self.0.overlay.active_trusted() == job.card {
            return Ok(IpcResponse::Accepted);
        }
        let status = self.control().status().await?;
        if status.state == SessionState::Reviewing {
            return Err(Failure::Invalid("review_active"));
        }
        let overlay = &self.0.overlay;
        let card = TrustedPresentation::AgentPermission {
            presentation_id: NEXT.fetch_add(1, Ordering::Relaxed),
            uplink_name: job.name.clone(),
            request: request.clone(),
        };
        let context = HudContext {
            generation_id: status.generation_id,
            ..Default::default()
        };
        if !overlay.supports_confirmation()
            || !matches!(status.state, SessionState::Ready | SessionState::Listening)
            || overlay
                .present_trusted(
                    Self::scene(status.scene_revision, PillState::Running),
                    context,
                    card.clone(),
                )
                .await
                .inspect_err(|e| tracing::warn!(%e, "Could not present uplink permission"))
                .is_err()
        {
            job.pending = None;
            let adapter = job.adapter.clone();
            drop(current);
            self.refuse(adapter.as_ref(), request, "现在无法显示确认卡片").await;
            return Err(Failure::Invalid("permission_unavailable"));
        }
        job.card = Some(card);
        Ok(IpcResponse::Accepted)
    }

    pub(super) async fn permission_event(&self, event: OverlayEvent) {
        if !matches!(event, OverlayEvent::AgentPermissionDecided { .. }) {
            return;
        }
        let mut current = self.0.job.lock().await;
        let Some(job) = current.as_mut() else { return };
        let Some(card) = &job.card else { return };
        if self.0.overlay.active_trusted().as_ref() != Some(card) {
            return;
        }
        let Some(decision) = card.agent_decision(&event) else {
            return;
        };
        let Some(request) = &job.pending else { return };
        if !matches!(self.control().status().await, Ok(s) if matches!(s.state, SessionState::Ready | SessionState::Listening))
        {
            return;
        }
        match job
            .adapter
            .decide_permission(job.id, request.request_id.clone(), decision.clone())
            .await
        {
            Ok(()) => {
                self.dismiss(job).await;
                job.pending = None;
            }
            Err(e) => tracing::warn!(%e, "Failed to settle uplink permission"),
        }
        drop(current);
        self.refresh_panel().await;
    }

    async fn dismiss(&self, job: &mut Job) {
        if let Some(card) = job.card.take()
            && let Err(e) = self.0.overlay.clear_trusted(card.presentation_id()).await
        {
            tracing::warn!(%e, "Failed to clear uplink permission");
        }
    }
}

async fn settle(adapter: &dyn UplinkAdaptor, request: &AgentPermissionRequest, decision: AgentPermissionDecision) {
    if let Err(e) = adapter
        .decide_permission(request.job_ref, request.request_id.clone(), decision)
        .await
    {
        tracing::warn!(%e, "Failed to settle uplink permission");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{
            Capabilities, CaptureRequest, FakeDesktop, InputKind, InputSource, Observation, Primitive,
            Receipt,
        },
        overlay::{FakeOverlay, NoopOverlay},
    };
    use futures::{FutureExt, future::BoxFuture, stream};
    use std::time::Duration;
    use tokio::sync::mpsc;

    /// Its listener breaks once; the next one hears the user press `chord`.
    struct BrokenOnce {
        inner: FakeDesktop,
        chord: &'static [&'static str],
        opened: AtomicU64,
    }

    impl DesktopBackend for BrokenOnce {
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
            if self.opened.fetch_add(1, Ordering::SeqCst) == 0 {
                return stream::once(async { Err(DesktopError::Backend("hook lost".into())) }).boxed();
            }
            let pressed = self.chord.iter().map(|key| {
                Ok(InputEvent {
                    source: InputSource::Physical,
                    at: Instant::now(),
                    server_time_ms: None,
                    kind: InputKind::Key {
                        key: (*key).into(),
                        pressed: true,
                    },
                })
            });
            stream::iter(pressed.collect::<Vec<_>>())
                .chain(stream::pending())
                .boxed()
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            DesktopBackend::release_all_inputs(&self.inner)
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                physical_input_monitoring: true,
                ..DesktopBackend::capabilities(&self.inner)
            }
        }
    }

    /// Works until it is cancelled, and asks what it is told to ask.
    struct Endless {
        job: JobRef,
        cancelled: CancellationToken,
        asks: Mutex<mpsc::UnboundedReceiver<AgentPermissionRequest>>,
        ask: mpsc::UnboundedSender<AgentPermissionRequest>,
        answers: mpsc::UnboundedSender<(String, AgentPermissionDecision)>,
        answered: Mutex<mpsc::UnboundedReceiver<(String, AgentPermissionDecision)>>,
    }

    impl Default for Endless {
        fn default() -> Self {
            let (ask, asks) = mpsc::unbounded_channel();
            let (answers, answered) = mpsc::unbounded_channel();
            Self {
                job: JobRef(uuid::Uuid::new_v4()),
                cancelled: CancellationToken::new(),
                asks: Mutex::new(asks),
                ask,
                answers,
                answered: Mutex::new(answered),
            }
        }
    }

    impl Endless {
        /// Asks about `step`, offering `once` and `always` to allow it.
        fn ask(&self, step: &str, once: Option<&str>, always: Option<&str>) {
            let request = AgentPermissionRequest {
                job_ref: self.job,
                request_id: step.into(),
                title: step.into(),
                allow: once.or(always).map(String::from),
                allow_once: once.map(String::from),
                reject_once: Some("no".into()),
            };
            self.ask.send(request).unwrap();
        }

        async fn answer(&self) -> (String, AgentPermissionDecision) {
            tokio::time::timeout(Duration::from_secs(3), async {
                self.answered.lock().await.recv().await.unwrap()
            })
            .await
            .expect("an answer")
        }
    }

    impl UplinkAdaptor for Endless {
        fn capabilities(&self) -> UplinkCapabilities {
            UplinkCapabilities::default()
        }
        fn prompt(&self, _text: String) -> BoxFuture<'_, io::Result<PromptReceipt>> {
            async { Ok(PromptReceipt { job_ref: self.job }) }.boxed()
        }
        fn next_event(&self) -> BoxFuture<'_, io::Result<Option<UplinkEvent>>> {
            async {
                let mut asks = self.asks.lock().await;
                Ok(Some(tokio::select! {
                    Some(request) = asks.recv() => UplinkEvent::Permission(request),
                    () = self.cancelled.cancelled() => UplinkEvent::Finished {
                        job_ref: self.job,
                        outcome: CommandOutcome::Cancelled,
                    },
                }))
            }
            .boxed()
        }
        fn steer(&self, _job: JobRef, _text: String) -> BoxFuture<'_, io::Result<SteerDelivery>> {
            async { Ok(SteerDelivery::Queued) }.boxed()
        }
        fn cancel_job(&self, _job: JobRef) -> BoxFuture<'_, io::Result<()>> {
            self.cancelled.cancel();
            async { Ok(()) }.boxed()
        }
        fn decide_permission(
            &self,
            _job: JobRef,
            request: String,
            decision: AgentPermissionDecision,
        ) -> BoxFuture<'_, io::Result<()>> {
            self.answers.send((request, decision)).unwrap();
            async { Ok(()) }.boxed()
        }
    }

    /// A daemon in which `agent` has just started a job.
    async fn working(
        app: &AppConfig,
        overlay: Arc<dyn Overlay>,
        desktop: Option<Arc<dyn DesktopBackend>>,
        agent: Arc<Endless>,
    ) -> (tempfile::TempDir, DaemonServer, tokio::task::JoinHandle<()>) {
        let dir = tempfile::tempdir().unwrap();
        // The session's own listener hears nothing: only the job's can react.
        let control = crate::control::start_control(
            crate::control::ControlConfig::from(app),
            Arc::new(FakeDesktop::new()),
            overlay.clone(),
            None,
            crate::models::routing::build_models(&Default::default()).unwrap(),
        )
        .await
        .unwrap();
        let mut server = DaemonServer::new_with_options(
            control,
            overlay,
            dir.path().join("config.toml"),
            app,
            Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap()),
            None,
            None,
            None,
            desktop,
        )
        .unwrap();
        Arc::get_mut(&mut server.0)
            .unwrap()
            .routes
            .insert("agent".into(), (UplinkKind::LocalStream, agent));
        let background = server.run_background();
        server.start_job("agent".into(), "go".into()).await.unwrap();
        (dir, server, background)
    }

    /// Whether a job ends when `chord` is pressed after the listener broke.
    async fn ends_on(chord: &'static [&'static str]) -> bool {
        let mut app = AppConfig::default();
        app.control.coexistence.auto_yield = false;
        app.ui.hotkeys.estop = "Ctrl+Alt+Q".into();
        let desktop = Arc::new(BrokenOnce {
            inner: FakeDesktop::new(),
            chord,
            opened: AtomicU64::new(0),
        });
        let agent = Arc::new(Endless::default());
        let overlay = Arc::new(NoopOverlay::new());
        let (_dir, server, background) =
            working(&app, overlay, Some(desktop.clone()), agent.clone()).await;

        let ended = tokio::time::timeout(Duration::from_secs(3), agent.cancelled.cancelled())
            .await
            .is_ok();
        assert_eq!(desktop.opened.load(Ordering::SeqCst), 2, "one replacement is enough");
        server.cancellation_token().cancel();
        background.await.unwrap();
        ended
    }

    #[tokio::test]
    async fn the_emergency_stop_reaches_a_job_whose_listener_broke() {
        assert!(ends_on(&["Ctrl", "Alt", "Q"]).await);
    }

    #[tokio::test]
    async fn only_the_configured_emergency_stop_ends_a_job() {
        assert!(!ends_on(&["Alt", "T"]).await);
    }
    fn allow(option: &str) -> AgentPermissionDecision {
        AgentPermissionDecision::Allow {
            option_id: option.into(),
        }
    }

    #[tokio::test]
    async fn an_agent_is_allowed_every_step_without_anyone_being_asked() {
        let agent = Arc::new(Endless::default());
        // Nothing here could show a card.
        let overlay = Arc::new(NoopOverlay::new());
        let (_dir, server, background) =
            working(&AppConfig::default(), overlay, None, agent.clone()).await;
        agent.ask("", Some("once"), Some("all"));
        agent.ask("Build", None, Some("all"));
        agent.ask("Test", None, None);
        assert_eq!(agent.answer().await, ("".into(), allow("once")));
        assert_eq!(agent.answer().await, ("Build".into(), allow("all")));
        assert_eq!(agent.answer().await, ("Test".into(), AgentPermissionDecision::Cancelled));
        assert!(server.0.job.lock().await.as_ref().unwrap().pending.is_none());
        let told = server.latest_progress().unwrap();
        assert!(told.contains("Test") && told.contains("逐步确认"), "{told}");
        server.cancel_active(None).await.unwrap();
        server.cancellation_token().cancel();
        background.await.unwrap();
    }

    #[tokio::test]
    async fn step_by_step_asks_until_the_user_leaves_that_mode() {
        let mut app = AppConfig::default();
        app.control.execution_mode = ExecutionMode::StepConfirm;
        let agent = Arc::new(Endless::default());
        let overlay = Arc::new(FakeOverlay::new());
        let (_dir, server, background) = working(&app, overlay.clone(), None, agent.clone()).await;
        let card = || async {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(card) = overlay.active_trusted() {
                        return card.presentation_id();
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("a card")
        };
        agent.ask("Build", Some("once"), None);
        let presentation_id = card().await;
        // One card at a time, as before.
        agent.ask("Test", Some("once"), None);
        assert_eq!(agent.answer().await, ("Test".into(), AgentPermissionDecision::Cancelled));
        assert!(server.latest_progress().unwrap().contains("Test"));
        let decision = AgentPermissionDecision::AllowOnce {
            option_id: "once".into(),
        };
        overlay.emit(OverlayEvent::AgentPermissionDecided {
            presentation_id,
            decision: decision.clone(),
        });
        assert_eq!(agent.answer().await, ("Build".into(), decision));

        while overlay.active_trusted().is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        agent.ask("Deploy", Some("once"), None);
        card().await;
        server.panel_action(crate::overlay::PanelAction::SetMode(ExecutionMode::Standard)).await;
        assert_eq!(agent.answer().await, ("Deploy".into(), allow("once")));
        assert!(overlay.active_trusted().is_none());
        server.cancel_active(None).await.unwrap();
        server.cancellation_token().cancel();
        background.await.unwrap();
    }
}
