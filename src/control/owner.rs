//! The only writer of session state. Slow work is polled alongside input and
//! HUD events. A second operation cannot start until the first one has drained.
use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::desktop::{HotkeyClaims, InputEvent, InputKind, InputSource};
use crate::models::{BrainEvent, BrainInput, BudgetGuard, Ctx, Output, Pcm, SpeechEvent};
use crate::overlay::{HudContext, HudCue, HudCueKind, HudPhase, OverlayEvent, PillState, Scene};

use super::{monitor_health::MonitorSupervisor, work::Work, *};
use SessionState::*;

pub(super) mod admission;
pub(super) use super::authority;
mod dialogue;
use dialogue::{Destination, Dialogue, Microphone, ToolCall, TurnWork, next_work};
mod feedback;
mod listening;
mod preview;
pub use preview::PreviewError;
pub(super) mod session;
#[cfg(test)]
mod batch_feedback_tests;
use feedback::ActionFeedback;
use session::Step;
pub(super) mod review;
use review::Pending;

const MAX_AUDIO_CHUNKS: usize = 512;
const MAX_AUDIO_SAMPLES: usize = 24_000 * 60;

type Job = BoxFuture<'static, (Work, Completion)>;
type DirectJobResult = (
    Reply<divekit_contract::DesktopDirectResponse>,
    Result<(divekit_contract::DesktopDirectResponse, Option<Observation>), ControlError>,
    Option<PendingIdempotency>,
);
type MemoryReloadTask = (
    Reply<()>,
    tokio::task::JoinHandle<Result<crate::config::MemorySnapshot, ControlError>>,
);

enum Completion {
    Prompt(
        ProposalOrigin,
        Option<Reply<()>>,
        Result<BrainInput, ControlError>,
    ),
    Admitted(Destination, Update, Result<AdmissionDecision, ControlError>),
    Proposed(Destination, Result<ResolvedAction, ControlError>),
    Rechecked(ReviewApproval, Result<Gate, ControlError>),
    Submitted(
        Destination,
        Option<ReviewApproval>,
        Result<ResultMsg, ControlError>,
    ),
    Observed(
        SessionBoundary,
        Reply<Observation>,
        Result<Observation, ControlError>,
    ),
    Annotated(
        Destination,
        Result<Vec<OverlayShape>, ControlError>,
        Option<ResultMsg>,
    ),
}

struct PendingIdempotency {
    key: String,
    holder: Option<ClientIdentity>,
    lease_id: Option<GrantId>,
    fingerprint: u64,
    seq: u64,
    session_id: String,
    generation_id: u64,
}

#[derive(PartialEq)]
enum MonitorState {
    Healthy,
    Failed,
    AwaitingPhysicalInput,
}

type Pricing = Arc<dyn Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync>;

// Bind the selected route only during construction. Concurrent control owners
// may use different providers and must never share a process-wide price.
tokio::task_local! { static ROUTE_PRICING: Pricing; }

impl ControlHandle {
    /// Start with a quote for cumulative Brain usage in micro-USD. Return
    /// None when the active route cannot be priced, including partial usage.
    pub async fn start_with_pricing(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        quote: impl Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync + 'static,
    ) -> Result<Self, ControlError> {
        ROUTE_PRICING
            .scope(
                Arc::new(quote),
                start_control(config, desktop, overlay, audio, models),
            )
            .await
    }
}

pub(super) struct Owner {
    pub(super) outcomes: broadcast::Sender<ReviewOutcome>,
    budget: Option<BudgetGuard>,
    monitor: MonitorState,
    supervisor: MonitorSupervisor,
    speech_health: listening::SpeechHealth,
    surface: watch::Sender<ControlSurfaceState>,
    approvers: Arc<AtomicUsize>,
    review_ctrl: bool,
    status: ControlStatus,
    events: broadcast::Sender<SessionEvent>,
    hotkey_events: broadcast::Sender<GlobalHotkeyEvent>,
    assistant_power_active: bool,
    byok_background_enabled: bool,
    speech_text_forward_only: bool,
    job: Option<Job>,
    direct_host: crate::control::desktop_ops::DirectHost,
    direct_job: Option<BoxFuture<'static, DirectJobResult>>,
    active_direct_lease: Option<GrantId>,
    active_job_cancel: Option<CancellationToken>,
    active_direct_cancel: Option<CancellationToken>,
    direct_review_job: Option<BoxFuture<'static, Result<(), ControlError>>>,
    direct_idempotency: idempotency::IdempotencyLedger<divekit_contract::DesktopDirectResponse>,
    direct_ledger_scope: Option<(String, u64)>,
    last: Option<Observation>,
    client_observation: Option<Observation>,
    valid_observations: HashSet<u64>,
    capture_request: CaptureRequest,
    token: CancellationToken,
    config: ControlConfig,
    brain_timeout: Duration,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    audio: Option<Arc<dyn AudioBackend>>,
    models: ModelBundle,
    shapes: Vec<OverlayShape>,
    input_tracker: PhysicalInputTracker,
    takeover_until: Option<Instant>,
    bytes_avoided: u64,
    block: Option<block::BlockRun>,
    pending: Option<Pending>,
    active_command: Option<ToolCall>,
    active_submit_owner: Option<GrantOwner>,
    active_submit_command_id: Option<String>,
    hud_command: Option<Arc<str>>,
    hud_seq: Arc<AtomicU64>,
    last_feedback_pointer: Arc<Mutex<Option<(NormPoint, Option<String>)>>>,
    shown_keys: Arc<Mutex<Vec<String>>>,
    feedback_scene: Option<&'static str>,
    /// Signed because an end can be delivered before its start.
    browser_runs: i32,
    preview: Option<preview::Preview>,
    has_partial: bool,
    review_observation: Option<u64>,
    instant_turn: bool,
    command_origin: Option<CommandOrigin>,
    command_acted: bool,
    turn_outcome: CommandOutcome,
    terminal: Option<(Reply<CommandOutcome>, CommandOutcome)>,
    audio_queue: VecDeque<(u64, Pcm)>,
    playing_turn: Option<u64>,
    dialogue: Option<Dialogue>,
    speech: Option<Microphone>,
    playback: Option<BoxFuture<'static, Result<(), AudioError>>>,
    runtime: ControlRuntime,
    muted: bool,
    authority: authority::Authority,
    boundary: Arc<Mutex<SessionBoundary>>,
    browser_stop_hub: Arc<BrowserStopHub>,
    lease_end_hook: Arc<Mutex<Option<Arc<dyn Fn(GrantId) + Send + Sync>>>>,
    external_local_write_active: Arc<Mutex<Option<Arc<dyn Fn() -> bool + Send + Sync>>>>,
    last_stop_was_physical_estop: Arc<AtomicBool>,
    idempotency: idempotency::IdempotencyLedger<ResultMsg>,
    active_job_applied: Arc<AtomicUsize>,
    active_job_in_flight: Arc<AtomicBool>,
    active_job_caller_reply: Option<Arc<Mutex<Option<Reply<ResultMsg>>>>>,
    cleanup_pending: bool,
    cleanup_in_flight: bool,
    cleanup_seq: u64,
    last_cleanup_error: Option<String>,
    cleanup_done_tx: mpsc::UnboundedSender<(u64, Result<(), String>)>,
    cleanup_done_rx: Option<mpsc::UnboundedReceiver<(u64, Result<(), String>)>>,
    voice_grant: Option<GrantLease>,
    active_submit_lease: Option<LeaseToken>,
    active_submit_idempotency: Option<PendingIdempotency>,
    live_coexistence: Arc<Mutex<CoexistencePolicy>>,
    memory_reload_task: Option<MemoryReloadTask>,
    pending_memory: Option<crate::config::MemorySnapshot>,
    local_locale: crate::i18n::Locale,
    local_skin: crate::config::SkinId,
    local_anchor: crate::config::HudAnchor,
    local_style: crate::config::HudStyle,
    cursor_motion: crate::desktop::CursorMotionPolicy,
    turn: Option<session::Turn>,
    turn_id: u64,
    dry_run_steps: Vec<Step>,
    last_usage: crate::models::brain::Usage,
    active_step: Option<Step>,
}

impl Owner {
    pub(super) fn new(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        runtime: ControlRuntime,
        service_instance_id: Uuid,
        direct_host: crate::control::desktop_ops::DirectHost,
    ) -> Self {
        let events = broadcast::channel(256).0;
        let brain_limit = config
            .max_session_micro_usd
            .filter(|_| runtime.session_meter.is_none());
        let budget = brain_limit.map(|limit| {
            let pricing = runtime
                .pricing
                .clone()
                .or_else(|| ROUTE_PRICING.try_with(Arc::clone).ok());
            let brain = models.brain.clone();
            let events = events.clone();
            let spent = Mutex::new((0_u64, 0_u64));
            let warned = AtomicBool::new(false);
            BudgetGuard::new(move || {
                let (retired_base, current_meter) =
                    &mut *spent.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(total) = pricing.as_ref().and_then(|price| price(brain.usage())) {
                    // A lower cumulative quote starts a new meter after retirement.
                    if total < *current_meter {
                        *retired_base = retired_base.saturating_add(*current_meter);
                    }
                    *current_meter = total;
                } else if limit != 0 && !warned.swap(true, Ordering::Relaxed) {
                    let _ = events.send(SessionEvent::Error(
                        "Brain pricing unavailable. The session spending limit cannot be verified."
                            .into(),
                    ));
                }
                retired_base.saturating_add(*current_meter) >= limit
            })
        });
        let mut config = config;
        if config.coexistence.deadband_px != CoexistencePolicy::default().deadband_px
            && (config.deadband_px - f64::from(CoexistencePolicy::default().deadband_px)).abs()
                < f64::EPSILON
        {
            config.deadband_px = f64::from(config.coexistence.deadband_px);
        }
        let mut input_tracker = PhysicalInputTracker::with_estop_config(
            config.estop_hotkey.as_deref(),
            config.double_escape_window,
        );
        input_tracker.set_hotkeys_config(
            config.summon_hotkey.as_deref(),
            config.takeover_hotkey.as_deref(),
            config.ptt_hotkey.as_deref(),
            config.estop_hotkey.as_deref(),
            config.double_escape_window,
        );
        let assistant_power_active = config.start_powered_on;
        let hotkey_events = broadcast::channel(64).0;
        let live_coexistence = Arc::new(Mutex::new(config.coexistence));
        let browser_stop_hub = BrowserStopHub::new(config.coexistence);
        let session_id = Uuid::new_v4().to_string();
        let boundary = Arc::new(Mutex::new(SessionBoundary {
            session_id: session_id.clone(),
            generation_id: 1,
            execution_epoch: ExecutionEpoch(1),
            state: Ready,
        }));
        let (cleanup_done_tx, cleanup_done_rx) = mpsc::unbounded_channel();
        Self {
            outcomes: broadcast::channel(16).0,
            budget,
            monitor: MonitorState::Healthy,
            supervisor: MonitorSupervisor::default(),
            speech_health: Default::default(),
            surface: watch::channel(ControlSurfaceState::default()).0,
            approvers: Arc::default(),
            review_ctrl: false,
            events,
            hotkey_events,
            assistant_power_active,
            byok_background_enabled: assistant_power_active,
            speech_text_forward_only: false,
            status: ControlStatus {
                session_id,
                generation_id: 1,
                scene_revision: 0,
                observation_id: None,
                next_seq: 1,
                state: Ready,
                review_id: None,
                execution_epoch: ExecutionEpoch(1),
                grant_owner: None,
            },
            token: CancellationToken::new(),
            job: None,
            direct_host,
            direct_job: None,
            active_direct_lease: None,
            active_job_cancel: None,
            active_direct_cancel: None,
            direct_review_job: None,
            direct_idempotency: idempotency::IdempotencyLedger::default(),
            direct_ledger_scope: None,
            last: None,
            client_observation: None,
            valid_observations: HashSet::new(),
            capture_request: config.capture.clone(),
            brain_timeout: models.brain.turn_timeout().unwrap_or(config.model_timeout),
            config,
            desktop,
            overlay,
            audio,
            models,
            shapes: Vec::new(),
            input_tracker,
            takeover_until: None,
            bytes_avoided: 0,
            block: None,
            pending: None,
            active_command: None,
            active_submit_owner: None,
            active_submit_command_id: None,
            hud_command: None,
            hud_seq: Arc::default(),
            last_feedback_pointer: Arc::default(),
            shown_keys: Arc::default(),
            feedback_scene: None,
            browser_runs: 0,
            preview: None,
            has_partial: false,
            review_observation: None,
            instant_turn: false,
            command_origin: None,
            command_acted: false,
            turn_outcome: CommandOutcome::Completed,
            terminal: None,
            audio_queue: VecDeque::new(),
            playing_turn: None,
            dialogue: None,
            speech: None,
            playback: None,
            runtime,
            muted: false,
            authority: authority::Authority::with_scope(
                service_instance_id,
                InputDomain::local_desktop(),
            ),
            boundary,
            browser_stop_hub,
            lease_end_hook: Arc::new(Mutex::new(None)),
            external_local_write_active: Arc::new(Mutex::new(None)),
            last_stop_was_physical_estop: Arc::new(AtomicBool::new(false)),
            idempotency: idempotency::IdempotencyLedger::default(),
            active_job_applied: Arc::new(AtomicUsize::new(0)),
            active_job_in_flight: Arc::new(AtomicBool::new(false)),
            active_job_caller_reply: None,
            cleanup_pending: false,
            cleanup_in_flight: false,
            cleanup_seq: 0,
            last_cleanup_error: None,
            cleanup_done_tx,
            cleanup_done_rx: Some(cleanup_done_rx),
            voice_grant: None,
            active_submit_lease: None,
            active_submit_idempotency: None,
            live_coexistence,
            memory_reload_task: None,
            pending_memory: None,
            local_locale: crate::i18n::Locale::default(),
            local_skin: crate::config::SkinId::default(),
            local_anchor: crate::config::HudAnchor::default(),
            local_style: crate::config::HudStyle::default(),
            cursor_motion: crate::desktop::CursorMotionPolicy::Pacing,
            turn: None,
            turn_id: 0,
            dry_run_steps: Vec::new(),
            last_usage: crate::models::brain::Usage::default(),
            active_step: None,
        }
    }

    pub(super) fn boundary(&self) -> Arc<Mutex<SessionBoundary>> {
        self.boundary.clone()
    }

    pub(super) fn surface(&self) -> watch::Receiver<ControlSurfaceState> {
        self.surface.subscribe()
    }

    pub(super) fn hotkey_claims(&self) -> Arc<HotkeyClaims> {
        self.input_tracker.claims()
    }

    pub(super) fn approvers(&self) -> Arc<AtomicUsize> {
        self.approvers.clone()
    }

    pub(super) fn last_stop_was_physical_estop(&self) -> Arc<AtomicBool> {
        self.last_stop_was_physical_estop.clone()
    }

    /// Names match the keys of `[ui.feedback.scene_overrides]`.
    fn sync_feedback_scene(&mut self) {
        let scene = if self.browser_runs > 0 {
            Some("ego")
        } else if !self.assistant_power_active {
            None
        } else if self.byok_background_enabled {
            Some("byok")
        } else {
            Some("skydive")
        };
        if self.feedback_scene != scene {
            self.feedback_scene = scene;
            self.overlay.set_feedback_scene(scene);
        }
    }

    fn sync_surface(&self) {
        let feedback = self.overlay.uses_unified_feedback();
        let next = ControlSurfaceState {
            hotkeys: self.supervisor.health().clone(),
            speech: self.speech_status(),
            pending_approval: self
                .pending
                .as_ref()
                .filter(|pending| pending.armed())
                .map(Pending::describe),
            hud: HudCapabilities {
                feedback,
                annotations: self.overlay.draws_annotations(),
                confirm_buttons: self.overlay.supports_confirmation(),
                confirm_shortcut: feedback && self.desktop.capabilities().keyboard_confirmation,
                password_detection: self.desktop.detects_password_focus(),
            },
        };
        self.surface.send_if_modified(|current| {
            let changed = *current != next;
            if changed {
                *current = next;
            }
            changed
        });
    }

    pub(super) fn browser_stop_hub(&self) -> Arc<BrowserStopHub> {
        self.browser_stop_hub.clone()
    }

    pub(super) fn lease_end_hook(&self) -> Arc<Mutex<Option<Arc<dyn Fn(GrantId) + Send + Sync>>>> {
        self.lease_end_hook.clone()
    }

    pub(super) fn external_local_write_active(
        &self,
    ) -> Arc<Mutex<Option<Arc<dyn Fn() -> bool + Send + Sync>>>> {
        self.external_local_write_active.clone()
    }

    fn notify_lease_ended(&self, lease_id: GrantId) {
        let hook = self
            .lease_end_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = hook {
            cb(lease_id);
        }
    }

    pub(super) fn sync_boundary(&self) {
        let mut boundary = self.boundary.lock().unwrap_or_else(|e| e.into_inner());
        boundary.session_id.clone_from(&self.status.session_id);
        boundary.generation_id = self.status.generation_id;
        boundary.execution_epoch = self.authority.epoch();
        boundary.state = self.status.state;
    }

    fn reset_active_job_progress(&mut self) {
        self.active_job_applied = Arc::new(AtomicUsize::new(0));
        self.active_job_in_flight = Arc::new(AtomicBool::new(false));
        self.active_job_caller_reply = None;
    }

    pub(super) fn fail_active_caller(&mut self, error: ControlError) {
        if let Some(slot) = self.active_job_caller_reply.take()
            && let Some(tx) = slot.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            let _ = tx.send(Err(error));
        }
    }

    fn ensure_direct_idempotency_scope(&mut self) {
        let scope = (self.status.session_id.clone(), self.status.generation_id);
        if self.direct_ledger_scope.as_ref() != Some(&scope) {
            self.direct_idempotency.clear();
            self.direct_ledger_scope = Some(scope);
        }
    }

    fn direct_valid_observation_id(&self, envelope_observation_id: Option<u64>) -> Option<u64> {
        match envelope_observation_id {
            Some(id) => self.valid_observations.contains(&id).then_some(id),
            None => self
                .local_observation_id()
                .filter(|id| self.valid_observations.contains(id)),
        }
    }

    fn record_direct_idempotency(
        &mut self,
        pending: &PendingIdempotency,
        response: &divekit_contract::DesktopDirectResponse,
    ) {
        if pending.session_id == self.status.session_id
            && pending.generation_id == self.status.generation_id
        {
            self.ensure_direct_idempotency_scope();
            self.direct_idempotency.record(
                pending.key.clone(),
                pending.holder.clone(),
                pending.lease_id,
                pending.fingerprint,
                pending.seq,
                response.clone(),
            );
        }
    }

    fn start_direct_job(
        &mut self,
        reply: Reply<divekit_contract::DesktopDirectResponse>,
        request: divekit_contract::DesktopDirect,
        ctx: desktop_ops::DirectContext,
        pending_idempotency: Option<PendingIdempotency>,
    ) {
        let desktop = self.desktop.clone();
        let host = self.direct_host.clone();
        let cancel = self.token.child_token();
        self.active_direct_cancel = Some(cancel.clone());
        let cues = self.feedback();
        let settle = match &request {
            divekit_contract::DesktopDirect::WaitSettle { max_wait_ms, .. } => Some(*max_wait_ms),
            _ => None,
        };
        let view = match &request {
            divekit_contract::DesktopDirect::ObserveView { request, .. }
            | divekit_contract::DesktopDirect::WaitSettle {
                observe: request, ..
            } => Some(request.roi),
            _ => None,
        };
        self.direct_job = Some(Box::pin(async move {
            if let Some(ms) = settle {
                cues.waiting(Duration::from_millis(ms), Some("等待画面稳定"));
            }
            let result =
                desktop_ops::execute_desktop_direct(&desktop, &host, request, &ctx, cancel)
                    .await
                    .map_err(ControlError::from);
            if settle.is_some() {
                cues.wait_over();
            }
            if let (Some(roi), Ok((_, Some(frame)))) = (view, &result) {
                cues.observed(frame, roi);
            }
            (reply, result, pending_idempotency)
        }));
    }

    /// Runs `fut` in an independent Tokio task so a synchronous blocking backend
    /// call (such as Win32 `SendInput` holding `DesktopCore::held`) can never
    /// starve `Owner::run`'s high-priority `controls.recv()` loop.
    fn spawn_job(
        &mut self,
        fut: impl std::future::Future<Output = (Work, Completion)> + Send + 'static,
    ) {
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let pair = fut.await;
            let _ = tx.send(pair);
        });
        self.job = Some(Box::pin(async move {
            match rx.await {
                Ok(pair) => pair,
                Err(_) => std::future::pending().await,
            }
        }));
    }

    fn spending_limit_reached(&self) -> bool {
        self.budget.as_ref().is_some_and(BudgetGuard::exceeded)
    }

    pub(super) async fn run(
        mut self,
        mut controls: mpsc::Receiver<Control>,
        mut requests: mpsc::Receiver<Request>,
        mut inputs: BoxStream<'static, Result<InputEvent, DesktopError>>,
        hud: BoxStream<'static, Result<OverlayEvent, OverlayError>>,
    ) {
        let mut hud = hud.fuse();
        let mut panel = self.overlay.panel_actions().fuse();
        let mut tray_actions = self
            .runtime
            .tray
            .as_ref()
            .map(|tray| tray.actions())
            .unwrap_or_else(|| Box::pin(futures::stream::pending()))
            .fuse();
        let mut tray_avail = match self.runtime.tray.as_ref() {
            Some(tray) => {
                let mut rx = tray.availability();
                self.overlay.set_tray_availability(*rx.borrow_and_update());
                rx
            }
            None => tokio::sync::watch::channel(crate::tray::TrayAvailability::Unavailable).1,
        };
        let mut watch_tray = self.runtime.tray.is_some();
        let mut cleanup_done_rx = self
            .cleanup_done_rx
            .take()
            .unwrap_or_else(|| mpsc::unbounded_channel().1);
        self.overlay.set_motion_trail(self.config.motion_trail);
        let mut state = self.status.state;
        loop {
            // Arm before testing idle so the last read cannot fall between
            // the idle check and registration of the receiver wakeup.
            let feedback_wakeup = self.dialogue.as_ref().and_then(Dialogue::feedback_wakeup);
            let draining_audio = self.finish_if_idle().await;
            if state != self.status.state {
                state = self.status.state;
                self.sync_boundary();
                let _ = self.events.send(SessionEvent::State(state));
                let overlay_state = match state {
                    Running => divekit_contract::OverlaySessionState::Working,
                    Reviewing => divekit_contract::OverlaySessionState::Confirming,
                    Paused | Editing => divekit_contract::OverlaySessionState::Takeover,
                    Terminated => divekit_contract::OverlaySessionState::Stopped,
                    Ready | Listening => divekit_contract::OverlaySessionState::Idle,
                };
                let payload = kiki_dive_contract::RuntimeEventPayload::SessionState {
                    state: overlay_state,
                    reason: self
                        .pending
                        .as_ref()
                        .filter(|_| state == Reviewing)
                        .map(|pending| pending.prompt.details.summary()),
                };
                let canonical = if let Some(hub) = &self.runtime.event_hub {
                    hub.publish(self.status.session_id.clone(), None, payload)
                } else {
                    kiki_dive_contract::RuntimeEvent {
                        seq: self.hud_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
                        ts_ms: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                            .unwrap_or(0),
                        session_id: self.status.session_id.clone(),
                        monitor_id: None,
                        payload,
                    }
                };
                self.overlay.runtime_event(canonical);
                self.refresh_local_panel();
            }
            if self.occupied() {
                self.stop_preview();
            }
            let deadline = match &self.pending {
                // Preparation has its own cancellable work deadline. Neither the
                // turn timer nor the review timer runs while the card is drawing.
                Some(review) => review.armed().then_some(review.prompt.deadline),
                None => self.dialogue.as_ref().and_then(|brain| brain.deadline),
            };
            let backlogged = self.dialogue.as_ref().and_then(Dialogue::backlogged);
            let lease_deadline = self.authority.active_lease_deadline();
            let has_pending = self.pending.is_some();
            let can_request = self.job.is_none() && self.direct_job.is_none();
            let has_work = self.has_work();
            let monitor_wakeup = self.supervisor.wakeup();
            let speech_wakeup = self.speech_health.wakeup();
            self.sync_surface();
            tokio::select! {
                biased;
                _ = async {
                    if let Some(until) = deadline {
                        tokio::time::sleep_until(until).await;
                    }
                }, if deadline.is_some() => {
                    if self.pending.as_ref().is_some_and(Pending::has_waiting_caller) {
                        let _ = self.refuse_review(
                            "confirmation_expired",
                            "Confirmation expired before approval; the action was not executed",
                        ).await;
                    } else {
                        self.pause_with_error(if has_pending {
                            "Confirmation expired. The action was cancelled.".into()
                        } else {
                            ModelError::DeadlineExceeded.to_string()
                        }).await;
                    }
                }
                _ = async {
                    if let Some((_, until)) = lease_deadline {
                        tokio::time::sleep_until(Instant::from_std(until)).await;
                    }
                }, if lease_deadline.is_some() => {
                    self.expire_due_lease(std::time::Instant::now()).await;
                }
                _ = tokio::time::sleep_until(monitor_wakeup.unwrap_or_else(Instant::now)), if monitor_wakeup.is_some() => {
                    if self.supervisor.due() {
                        self.resubscribe_inputs(&mut inputs);
                    }
                }
                _ = tokio::time::sleep_until(speech_wakeup.unwrap_or_else(Instant::now)), if speech_wakeup.is_some() => {
                    self.retry_listening().await;
                }
                input = inputs.next(), if self.monitor != MonitorState::Failed => match input {
                    Some(Ok(event)) => {
                        self.supervisor.delivered();
                        if self.monitor == MonitorState::AwaitingPhysicalInput
                            && event.source == InputSource::Physical
                            && self.intervention_available()
                        {
                            self.monitor = MonitorState::Healthy;
                        }
                        self.input(event).await;
                    }
                    failure => {
                        self.monitor = MonitorState::Failed;
                        let error = failure.as_ref().and_then(|item| item.as_ref().err());
                        self.supervisor.failed(self.desktop.as_ref(), error);
                        if let Some(released) = self.input_tracker.reset_after_gap() {
                            #[cfg(feature = "audio")]
                            if let Some(gate) = &self.runtime.duplex_gate {
                                gate.ptt_release();
                            }
                            let _ = self.hotkey_events.send(released);
                        }
                        if should_pause_on_monitor_failure(&self.config.coexistence) {
                            let reason = failure.and_then(Result::err).map_or_else(|| "disconnected".into(), |e| e.to_string());
                            self.pause_with_error(format!("Physical input monitor unavailable: {reason}")).await;
                        }
                    }
                },
                Some(event) = hud.next() => match event {
                    Ok(event) => self.overlay_event(event, &mut inputs).await,
                    Err(error) => {
                        tracing::warn!(%error, "HUD overlay event stream failed; continuing without terminating session");
                        self.report_error(error);
                    }
                },
                control = controls.recv() => match control {
                    Some(control) => self.control(control, &mut inputs).await,
                    None => break,
                },
                Some((seq, outcome)) = cleanup_done_rx.recv() => {
                    if seq == self.cleanup_seq {
                        self.cleanup_in_flight = false;
                        match outcome {
                            Ok(()) => {
                                self.cleanup_pending = false;
                                self.last_cleanup_error = None;
                            }
                            Err(message) => {
                                self.cleanup_pending = true;
                                self.last_cleanup_error = Some(message);
                            }
                        }
                    }
                },
                Some(action) = panel.next(), if self.runtime.handle_panel_locally => {
                    self.handle_panel_action(action).await;
                }
                Some(action) = tray_actions.next(), if self.runtime.handle_panel_locally => {
                    self.handle_panel_action(action).await;
                }
                res = tray_avail.changed(), if watch_tray && self.runtime.handle_panel_locally => match res {
                    Ok(()) => self.overlay.set_tray_availability(*tray_avail.borrow_and_update()),
                    Err(_) => watch_tray = false,
                },
                work = next_work(
                    &mut self.dialogue,
                    &mut self.playback,
                    &mut self.job,
                    &mut self.speech,
                    has_pending,
                    self.status.state,
                ), if has_work => match work {
                    TurnWork::Dialogue(event) => self.brain_event(event).await,
                    TurnWork::Playback(Ok(())) => {
                        // The sink can still hold samples after submission completes.
                        self.playback = None;
                        self.start_playback();
                    }
                    TurnWork::Playback(Err(error)) => {
                        tracing::warn!(%error, "Audio playback failed; continuing desktop session");
                        self.clear_playback();
                        self.report_error(error);
                    }
                    TurnWork::Job(work, completion) => {
                        let work = *work;
                        self.record_work(&work);
                        self.job = None;
                        self.active_job_cancel = None;
                        self.reset_active_job_progress();
                        self.active_command = None;
                        self.review_observation = match completion {
                            Completion::Admitted(_, _, Ok(AdmissionDecision::Review { .. }))
                                if self.can_ask_user() =>
                            {
                                self.status.observation_id
                            }
                            Completion::Proposed(..) | Completion::Rechecked(..) => {
                                self.review_observation
                            }
                            _ => None,
                        };
                        if let Completion::Observed(enqueued_boundary, reply, result) = completion {
                            let same_boundary = enqueued_boundary.session_id == self.status.session_id
                                && enqueued_boundary.generation_id == self.status.generation_id
                                && enqueued_boundary.execution_epoch == self.authority.epoch()
                                && !blocked(self.status.state);
                            if !same_boundary {
                                let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                                continue;
                            }
                            let Ok(frame) = result else {
                                let _ = reply.send(result);
                                continue;
                            };
                            self.valid_observations.insert(frame.observation_id);
                            if let Some(pool) = self.desktop.source_frame_pool() {
                                let _ = pool.set_scene_revision(
                                    frame.observation_id,
                                    self.status.scene_revision,
                                );
                            }
                            self.client_observation = Some(frame.clone());
                            if self.dialogue.is_none() {
                                self.status.observation_id = self.client_id();
                            }
                            let _ = reply.send(Ok(frame));
                            continue;
                        }
                        if let Some(frame) = &work.last {
                            self.valid_observations.insert(frame.observation_id);
                            if let Some(pool) = self.desktop.source_frame_pool() {
                                let _ = pool.set_scene_revision(
                                    frame.observation_id,
                                    self.status.scene_revision,
                                );
                            }
                        }
                        if work.client_frame {
                            self.client_observation = work.last;
                            if self.dialogue.is_none() {
                                self.status.observation_id = self.client_id();
                            }
                        } else {
                            self.last = work.last;
                            self.capture_request = work.capture_request;
                            self.status.observation_id = self.last.as_ref().map(|o| o.observation_id);
                            self.client_observation = None;
                        }
                        match (work.marker, completion) {
                            (Some(marker), Completion::Submitted(reply, None, Ok(receipt))) => {
                                // Motor-generated annotations did not pass through submit.
                                match ControlValidation::shape(&marker) {
                                    Ok(()) => self.annotate(reply, vec![marker], Some(receipt)),
                                    Err(error) => self.finish_step(reply, None, Err(error)),
                                }
                            }
                            (_, completion) => self.complete(completion).await,
                        }
                    }
                    TurnWork::Speech(speech) => self.speech_event(speech).await,
                },
                _ = async {
                    if let Some(wakeup) = feedback_wakeup {
                        wakeup.await;
                    }
                }, if feedback_wakeup.is_some() => {}
                permit = async {
                    match backlogged.as_ref() {
                        Some(sem) => Some(sem.reserve().await),
                        None => None,
                    }
                }, if backlogged.is_some() => {
                    // Release the reservation before the sole producer drains feedback first.
                    drop(permit);
                    if let Some(dialogue) = self.dialogue.as_mut() {
                        dialogue.flush_input();
                    }
                }
                result = async {
                    match self.direct_review_job.as_mut() {
                        Some(job) => job.await,
                        None => std::future::pending().await,
                    }
                }, if self.direct_review_job.is_some() => {
                    self.direct_review_job = None;
                    match result {
                        Ok(()) => {
                            if let Some(pending) = self.pending.as_mut() {
                                pending.arm(self.config.review_timeout);
                            }
                        }
                        Err(error) => {
                            self.refuse_pending(
                                "confirmation_unavailable",
                                &format!("Confirmation could not be presented: {error}"),
                            );
                            self.pause_with_error(&error).await;
                        }
                    }
                }
                direct = async {
                    match self.direct_job.as_mut() {
                        Some(job) => job.await,
                        None => std::future::pending().await,
                    }
                }, if self.direct_job.is_some() => {
                    self.direct_job = None;
                    self.active_direct_lease = None;
                    self.active_direct_cancel = None;
                    let (reply, result, pending_idempotency) = direct;
                    let response = match result {
                        Ok((response, captured)) => {
                            if let Some(frame) = captured {
                                self.valid_observations.insert(frame.observation_id);
                                if let Some(pool) = self.desktop.source_frame_pool() {
                                    let _ = pool.set_scene_revision(
                                        frame.observation_id,
                                        self.status.scene_revision,
                                    );
                                }
                                self.client_observation = Some(frame);
                                if self.dialogue.is_none() {
                                    self.status.observation_id = self.client_id();
                                }
                            }
                            if let Some(pending) = &pending_idempotency {
                                self.record_direct_idempotency(pending, &response);
                            }
                            Ok(response)
                        }
                        Err(err) => Err(err),
                    };
                    let _ = reply.send(response);
                }
                request = requests.recv(), if can_request => match request {
                    Some(Request::Submit(queued_at, owner, lease, envelope, update, reply)) => {
                        let now = std::time::Instant::now();
                        self.expire_due_lease(now).await;
                        if self.cleanup_pending {
                            let _ = reply.send(Err(self.cleanup_pending_error()));
                            continue;
                        }
                        let grant = if let Some(ref presented) = lease {
                            if let Err(err) = self.authority.permits_lease(presented, now) {
                                let control_err = match err {
                                    LeaseError::Blocked => ControlError::Blocked(self.status.state),
                                    LeaseError::Busy(holder) => ControlError::Busy(holder),
                                    other => ControlError::LeaseRejected {
                                        code: other.code(),
                                        message: other.to_string(),
                                    },
                                };
                                let _ = reply.send(Err(control_err));
                                continue;
                            }
                            None
                        } else {
                            match owner.filter(|_| self.authority.is_active()) {
                                Some(owner) => {
                                    match self.authority.acquire(owner, None, now) {
                                        Ok(lease) => Some(lease),
                                        Err(holder) => {
                                            let _ = reply.send(Err(ControlError::Busy(holder)));
                                            continue;
                                        }
                                    }
                                }
                                None => None,
                            }
                        };
                        self.active_submit_lease = lease.map(|token| *token);
                        self.active_submit_owner = owner;
                        self.active_submit_command_id = Some(envelope.command_id.clone());
                        let reply = Destination {
                            queued: queued_at.elapsed(),
                            grant,
                            caller: Some(reply),
                            ..Destination::new(self.proposal_origin())
                        };
                        self.submit(envelope, update, reply).await;
                    }
                    Some(Request::SubmitCore(queued_at, owner, lease, envelope, action, reply)) => {
                        let now = std::time::Instant::now();
                        self.expire_due_lease(now).await;
                        if self.cleanup_pending {
                            let _ = reply.send(Err(self.cleanup_pending_error()));
                            continue;
                        }
                        let grant = if let Some(ref presented) = lease {
                            if let Err(err) = self.authority.permits_lease(presented, now) {
                                let control_err = match err {
                                    LeaseError::Blocked => ControlError::Blocked(self.status.state),
                                    LeaseError::Busy(holder) => ControlError::Busy(holder),
                                    other => ControlError::LeaseRejected {
                                        code: other.code(),
                                        message: other.to_string(),
                                    },
                                };
                                let _ = reply.send(Err(control_err));
                                continue;
                            }
                            None
                        } else {
                            match owner.filter(|_| self.authority.is_active()) {
                                Some(owner) => match self.authority.acquire(owner, None, now) {
                                    Ok(lease) => Some(lease),
                                    Err(holder) => {
                                        let _ = reply.send(Err(ControlError::Busy(holder)));
                                        continue;
                                    }
                                },
                                None => None,
                            }
                        };
                        self.active_submit_lease = lease.map(|token| *token);
                        self.active_submit_owner = owner;
                        self.active_submit_command_id = Some(envelope.command_id.clone());
                        let dest = Destination {
                            queued: queued_at.elapsed(),
                            grant,
                            caller: Some(reply),
                            waits_for_review: true,
                            ..Destination::new(self.proposal_origin())
                        };
                        match action {
                            divekit_contract::CoreAction::Batch { steps } => {
                                self.submit_core_batch(envelope, steps, dest).await;
                            }
                            single => match desktop_ops::core_action_to_update(single) {
                                Ok(update) => self.submit(envelope, update, dest).await,
                                Err(msg) => {
                                    self.active_submit_lease = None;
                                    self.respond(dest, Err(ControlError::InvalidRequest(msg)));
                                }
                            },
                        }
                    }
                    Some(Request::Direct {
                        lease,
                        envelope,
                        request,
                        reply,
                    }) => {
                        let now = std::time::Instant::now();
                        self.expire_due_lease(now).await;
                        if self.cleanup_pending {
                            let _ = reply.send(Err(self.cleanup_pending_error()));
                            continue;
                        }
                        if let Some(env) = envelope.as_ref()
                            && (env.session_id != self.status.session_id
                                || env.generation_id != self.status.generation_id
                                || env.scene_revision != self.status.scene_revision)
                        {
                            let _ = reply.send(Err(ControlError::LeaseRejected {
                                code: divekit_contract::IpcErrorCode::RevisionConflict,
                                message: "DesktopDirect envelope does not match the active session, generation, or scene revision".into(),
                            }));
                            continue;
                        }
                        if let Some(presented) = lease.as_deref()
                            && let Err(err) = self.authority.permits_lease(presented, now)
                        {
                            let control_err = match err {
                                LeaseError::Blocked => ControlError::Blocked(self.status.state),
                                LeaseError::Busy(holder) => ControlError::Busy(holder),
                                other => ControlError::LeaseRejected {
                                    code: other.code(),
                                    message: other.to_string(),
                                },
                            };
                            let _ = reply.send(Err(control_err));
                            continue;
                        }
                        let mutating = desktop_ops::direct_is_mutating(&request);
                        if mutating {
                            if lease.is_none() {
                                let _ = reply.send(Err(ControlError::LeaseRejected {
                                    code: divekit_contract::IpcErrorCode::LeaseInvalid,
                                    message: "DesktopDirect mutating requests require an execution lease"
                                        .into(),
                                }));
                                continue;
                            }
                            if blocked(self.status.state) {
                                let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                                continue;
                            }
                        }
                        let holder = lease.as_deref().map(|token| token.holder.clone());
                        let lease_id = lease.as_deref().map(|token| token.lease_id);
                        let mut pending_idempotency = None;
                        let mut consumed_seq = false;
                        if mutating
                            && let Some(env) = envelope.as_ref()
                            && let Some(key) = idempotency::dedup_key_for(env)
                        {
                            self.ensure_direct_idempotency_scope();
                            let fingerprint =
                                idempotency::request_fingerprint(&(&request, env.observation_id));
                            match self.direct_idempotency.lookup(
                                &key,
                                &holder,
                                lease_id,
                                fingerprint,
                                env.seq,
                            ) {
                                idempotency::LedgerLookup::Fresh => {
                                    pending_idempotency = Some(PendingIdempotency {
                                        key,
                                        holder,
                                        lease_id,
                                        fingerprint,
                                        seq: env.seq,
                                        session_id: self.status.session_id.clone(),
                                        generation_id: self.status.generation_id,
                                    });
                                    self.status.next_seq += 1;
                                    consumed_seq = true;
                                }
                                idempotency::LedgerLookup::Replay(cached) => {
                                    let _ = reply.send(Ok(cached));
                                    continue;
                                }
                                idempotency::LedgerLookup::Conflict => {
                                    let _ = reply.send(Err(ControlError::LeaseRejected {
                                        code: divekit_contract::IpcErrorCode::RevisionConflict,
                                        message: format!(
                                            "Command ID '{key}' was already consumed for a different holder, lease, or payload"
                                        ),
                                    }));
                                    continue;
                                }
                                idempotency::LedgerLookup::EvictedOrConsumed => {
                                    let _ = reply.send(Err(ControlError::LeaseRejected {
                                        code: divekit_contract::IpcErrorCode::RevisionConflict,
                                        message: format!(
                                            "Command '{key}' (seq {}) was already consumed in this session",
                                            env.seq
                                        ),
                                    }));
                                    continue;
                                }
                            }
                        }
                        if mutating && self.config.execution_mode == ExecutionMode::StepConfirm {
                            if !self.can_ask_user() {
                                let response = divekit_contract::DesktopDirectResponse::Outcome(
                                    desktop_ops::direct_review_refused_outcome(
                                        &request,
                                        "confirmation_required",
                                        "StepConfirm needs the local user to approve this action, but no approval surface is open on this computer",
                                    ),
                                );
                                if let Some(pending) = &pending_idempotency {
                                    self.record_direct_idempotency(pending, &response);
                                }
                                let _ = reply.send(Ok(response));
                                continue;
                            }
                            let review_id = if consumed_seq {
                                self.status.next_seq - 1
                            } else {
                                let id = self.status.next_seq;
                                self.status.next_seq += 1;
                                id
                            };
                            self.status.state = Reviewing;
                            self.status.review_id = Some(review_id);
                            self.sync_boundary();
                            let prompt = crate::overlay::ReviewPrompt {
                                presentation_id: review::next_presentation_id(),
                                review_id,
                                deadline: Instant::now() + self.config.review_timeout,
                                details: desktop_ops::direct_review_details(&request),
                            };
                            let valid_observation_id = self.direct_valid_observation_id(
                                envelope.as_ref().and_then(|env| env.observation_id),
                            );
                            let origin = self.proposal_origin();
                            self.pending = Some(Pending {
                                direct: Some(review::PendingDirect {
                                    request,
                                    reply,
                                    idempotency: pending_idempotency,
                                    valid_observation_id,
                                }),
                                ..Pending::new(prompt, origin, lease.as_deref().cloned())
                            });
                            self.active_direct_lease =
                                lease.as_deref().map(|token| token.lease_id);
                            self.present_pending();
                            continue;
                        }
                        let ctx = desktop_ops::DirectContext {
                            session_id: self.status.session_id.clone(),
                            generation_id: self.status.generation_id,
                            execution_epoch: self.authority.epoch(),
                            scene_revision: self.status.scene_revision,
                            execution_mode: self.config.execution_mode,
                            valid_observation_id: self.direct_valid_observation_id(
                                envelope.as_ref().and_then(|env| env.observation_id),
                            ),
                        };
                        self.active_direct_lease = lease_id;
                        self.start_direct_job(reply, request, ctx, pending_idempotency);
                    }
                    Some(Request::Observe(enqueued_boundary, request, roi, reply)) => {
                        if enqueued_boundary.session_id != self.status.session_id
                            || enqueued_boundary.generation_id != self.status.generation_id
                        {
                            let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                            continue;
                        }
                        // H6: Read-only observation in Paused/Terminated/Editing/Reviewing
                        // or after an epoch change succeeds via passive capture without
                        // issuing a writable observation ticket.
                        if blocked(self.status.state)
                            || enqueued_boundary.execution_epoch != self.authority.epoch()
                        {
                            let desktop = Arc::clone(&self.desktop);
                            let monitor_id = request.monitor_id.clone();
                            tokio::spawn(async move {
                                let res = desktop
                                    .observe_passive(request)
                                    .await
                                    .map_err(ControlError::from)
                                    .and_then(|frame| {
                                        if let Some(roi) = roi {
                                            let bounds = frame.bounds;
                                            if roi.width == 0
                                                || roi.height == 0
                                                || !bounds.contains(roi.x, roi.y)
                                                || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
                                                || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
                                            {
                                                return Err(ControlError::InvalidRoi {
                                                    monitor_id,
                                                    bounds,
                                                });
                                            }
                                        }
                                        Ok(frame)
                                    });
                                let _ = reply.send(res);
                            });
                            continue;
                        }
                        let mut work = self.client_work();
                        let cues = self.feedback();
                        self.job = Some(Box::pin(async move {
                            let result = work.capture(request).await.and_then(|frame| {
                                let bounds = frame.bounds;
                                if let Some(roi) = roi
                                    && (roi.width == 0 || roi.height == 0
                                        || !bounds.contains(roi.x, roi.y)
                                        || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
                                        || roi.height > bounds.height - roi.y.abs_diff(bounds.y))
                                {
                                    return Err(ControlError::InvalidRoi {
                                        monitor_id: work.capture_request.monitor_id.take(),
                                        bounds,
                                    });
                                }
                                cues.observed(&frame, roi);
                                Ok(frame)
                            });
                            (work, Completion::Observed(enqueued_boundary, reply, result))
                        }));
                    }
                    None => break,
                },
                reloaded = async {
                    match self.memory_reload_task.as_mut() {
                        Some((_, handle)) => Some(handle.await),
                        None => None,
                    }
                }, if self.memory_reload_task.is_some() => {
                    if let Some((reply, _)) = self.memory_reload_task.take()
                        && let Some(reloaded) = reloaded
                    {
                        let result = if self.status.state == Reviewing {
                            Err(ControlError::Blocked(Reviewing))
                        } else {
                            match reloaded {
                                Ok(Ok(snapshot)) => {
                                    self.apply_memory_snapshot(snapshot);
                                    Ok(())
                                }
                                Ok(Err(error)) => Err(error),
                                Err(_) => Err(ControlError::InvalidRequest("Memory loader unavailable".into())),
                            }
                        };
                        let _ = reply.send(result);
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)), if draining_audio => {}
            }
        }
        let _ = self.interrupt(Terminated).await;
    }

    async fn expire_due_lease(&mut self, now: std::time::Instant) {
        let mut expiry_cleaned = false;
        if let Some(expired_id) = self.authority.expire_lease_if_due(now) {
            self.notify_lease_ended(expired_id);
            let pending_matches = self
                .pending
                .as_ref()
                .and_then(|p| p.lease.as_ref())
                .is_some_and(|l| l.lease_id == expired_id);
            let active_matches = self
                .active_submit_lease
                .as_ref()
                .is_some_and(|l| l.lease_id == expired_id);
            let direct_matches = self.active_direct_lease == Some(expired_id)
                && self.direct_job.is_some();
            if pending_matches || (active_matches && self.job.is_some()) || direct_matches {
                self.refuse_pending(
                    "confirmation_expired",
                    "Execution lease expired before approval; the action was not executed",
                );
                let microphone = self.speech.take();
                let _ = self
                    .interrupt_with(
                        Ready,
                        ControlError::LeaseRejected {
                            code: divekit_contract::IpcErrorCode::LeaseExpired,
                            message: "Execution lease has expired".into(),
                        },
                    )
                    .await;
                self.keep_listening(microphone).await;
                expiry_cleaned = true;
            }
        }
        self.reclaim_dead_holder_lease(now, expiry_cleaned).await;
    }

    /// Lazily reclaims a lease whose recorded OS holder process exited, then
    /// cancels its in-flight work and releases residual held inputs. Any
    /// unconfirmed cleanup keeps `cleanup_pending` set so no new lease can take
    /// over before cleanup completes. An already-expired lease record is retained
    /// for `LeaseExpired` semantics and only releases residual held inputs.
    async fn reclaim_dead_holder_lease(&mut self, now: std::time::Instant, expiry_cleaned: bool) {
        if matches!(self.status.state, Terminated | Paused | Editing) {
            return;
        }
        let Some(reclaimed) = self.authority.reclaim_dead_holder_lease(now) else {
            return;
        };
        match reclaimed {
            authority::DeadHolderReclaim::Active(dead_id) => {
                self.notify_lease_ended(dead_id);
                tracing::info!(?dead_id, "Reclaimed E1 lease after holder process exited");
                let pending_lease_matches = self
                    .pending
                    .as_ref()
                    .and_then(|p| p.lease.as_ref())
                    .is_some_and(|l| l.lease_id == dead_id);
                if pending_lease_matches {
                    self.refuse_pending(
                        "lease_holder_exited",
                        "Lease holder process exited before approval; the action was not executed",
                    );
                }
                let microphone = self.speech.take();
                let _ = self.interrupt_with_report(Ready).await;
                self.keep_listening(microphone).await;
            }
            authority::DeadHolderReclaim::Expired(dead_id) => {
                self.notify_lease_ended(dead_id);
                tracing::info!(?dead_id, "Releasing held inputs of expired lease after holder process exited");
                if !expiry_cleaned
                    && let Err(error) = self.request_bounded_cleanup().await
                {
                    tracing::warn!(?dead_id, %error, "Expired dead-holder cleanup not yet confirmed");
                }
            }
        }
    }

    async fn control(
        &mut self,
        control: Control,
        inputs: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) {
        match control {
            Control::CancelActive(lease, reply) => {
                let now = std::time::Instant::now();
                self.expire_due_lease(now).await;
                if let Some(presented) = lease.as_deref() {
                    if let Err(err) = self.authority.permits_lease(presented, now) {
                        let control_err = match err {
                            LeaseError::Blocked => ControlError::Blocked(self.status.state),
                            LeaseError::Busy(holder) => ControlError::Busy(holder),
                            other => ControlError::LeaseRejected {
                                code: other.code(),
                                message: other.to_string(),
                            },
                        };
                        let _ = reply.send(Err(control_err));
                        return;
                    }
                } else {
                    // D09: A lease-less caller (e.g., pure text Q&A) must never preempt
                    // another session's active lease, running desktop job, pending review,
                    // or held inputs.
                    if let Some(active_token) = self.authority.active_lease_token(now) {
                        let _ = reply.send(Err(ControlError::Busy(active_token.holder.owner)));
                        return;
                    }
                    if let Some(active_submit) = self.active_submit_lease.as_ref() {
                        let _ = reply.send(Err(ControlError::Busy(active_submit.holder.owner)));
                        return;
                    }
                    if let Some(pending_lease) =
                        self.pending.as_ref().and_then(|p| p.lease.as_ref())
                    {
                        let _ = reply.send(Err(ControlError::Busy(pending_lease.holder.owner)));
                        return;
                    }
                    if self.active_direct_lease.is_some() {
                        let _ = reply.send(Err(ControlError::LeaseRejected {
                            code: divekit_contract::IpcErrorCode::LeaseInvalid,
                            message: "Active desktop action belongs to a lease holder".into(),
                        }));
                        return;
                    }
                }
                let mut cancelled = false;
                if let Some(token) = &self.active_job_cancel {
                    token.cancel();
                    cancelled = true;
                }
                if let Some(token) = &self.active_direct_cancel {
                    token.cancel();
                    cancelled = true;
                }
                // D09: Same-session mid-run redirect must also withdraw any pending
                // StepConfirm direct review card immediately so stale approval cannot
                // fire later and the session can continue immediately.
                if self.pending.as_ref().is_some_and(Pending::has_waiting_caller) {
                    let _ = self
                        .refuse_review(
                            "cancelled",
                            "Action cancelled before confirmation; nothing was executed",
                        )
                        .await;
                    cancelled = true;
                }
                let cleanup_confirmed = if self.desktop.held_inputs().buttons.is_empty()
                    && self.desktop.held_inputs().keys.is_empty()
                {
                    true
                } else {
                    match tokio::time::timeout(
                        idempotency::STOP_CLEANUP_WAIT,
                        self.desktop.release_all_inputs(),
                    )
                    .await
                    {
                        Ok(Ok(())) => true,
                        Ok(Err(error)) => {
                            self.report_error(error);
                            false
                        }
                        Err(_) => false,
                    }
                };
                let cues = self.feedback();
                cues.wait_over();
                if cleanup_confirmed {
                    cues.all_released();
                }
                let _ = reply.send(Ok((cancelled, cleanup_confirmed)));
            }
            Control::PreviewFeedback(config, reply) => {
                self.preview_feedback(config.map(|config| *config), reply);
            }
            Control::AnswerApproval {
                approval_id,
                approve,
                reply,
            } => {
                // Approving for a caller that is gone would act for nobody.
                self.expire_due_lease(std::time::Instant::now()).await;
                let _ = reply.send(self.answer_approval(approval_id, approve).await);
            }
            Control::Cancel(id, reply) => {
                let _ = reply.send(self.cancel_review(id).await);
            }
            Control::CancelCommand {
                owner,
                command_id,
                reply,
            } => {
                let _ = reply.send(self.cancel_active_command(owner, command_id).await);
            }
            Control::Status(reply) => {
                self.expire_due_lease(std::time::Instant::now()).await;
                let status = self.status_snapshot();
                let _ = reply.send(Ok(status));
            }
            Control::ClientStatus(reply) => {
                self.expire_due_lease(std::time::Instant::now()).await;
                let mut status = self.status_snapshot();
                if self.dialogue.is_some() || self.client_observation.is_some() {
                    status.observation_id = self.client_id();
                }
                let _ = reply.send(Ok(status));
            }
            Control::ValidateSourceObservation(source_id, reply) => {
                if blocked(self.status.state) {
                    let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                } else if !self.valid_observations.contains(&source_id) {
                    let _ = reply.send(Err(ControlError::StaleBinding(format!(
                        "Observation {source_id} does not belong to the active session or generation"
                    ))));
                } else {
                    let status = self.status_snapshot();
                    let _ = reply.send(Ok(status));
                }
            }
            Control::PublishObservation(enqueued_boundary, staged, roi, reply) => {
                let same_boundary = enqueued_boundary.session_id == self.status.session_id
                    && enqueued_boundary.generation_id == self.status.generation_id
                    && enqueued_boundary.execution_epoch == self.authority.epoch()
                    && !blocked(self.status.state);
                if !same_boundary {
                    // Stop / pause / reset intervened between capture and publish:
                    // drop staged frame without touching pool or history.
                    let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                    return;
                }
                if let Some(roi) = roi {
                    let bounds = staged.bounds;
                    if roi.width == 0
                        || roi.height == 0
                        || !bounds.contains(roi.x, roi.y)
                        || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
                        || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
                    {
                        let _ = reply.send(Err(ControlError::InvalidRoi {
                            monitor_id: staged.monitor_id,
                            bounds,
                        }));
                        return;
                    }
                }
                match self.desktop.commit_staged(*staged) {
                    Ok(frame) => {
                        self.valid_observations.insert(frame.observation_id);
                        if let Some(pool) = self.desktop.source_frame_pool() {
                            let _ = pool.set_scene_revision(frame.observation_id, self.status.scene_revision);
                        }
                        self.client_observation = Some(frame.clone());
                        if self.dialogue.is_none() {
                            self.status.observation_id = self.client_id();
                        }
                        self.feedback().observed(&frame, roi);
                        let _ = reply.send(Ok(frame));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err.into()));
                    }
                }
            }
            Control::AcquireGrant(owner, ttl, reply) => {
                let now = std::time::Instant::now();
                self.expire_due_lease(now).await;
                let result = if self.cleanup_pending {
                    Err(self.cleanup_pending_error())
                } else if !self.authority.is_active() {
                    Err(ControlError::Blocked(self.status.state))
                } else {
                    self.require_monitor()
                        .map(|()| self.authority.acquire(owner, ttl, now))
                };
                let _ = reply.send(result);
            }
            Control::ReleaseGrant(id, reply) => {
                self.authority.release(id);
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(()));
                }
            }
            Control::AcquireLease {
                holder,
                domain,
                ttl,
                peer_pid,
                reply,
            } => {
                let now = std::time::Instant::now();
                self.expire_due_lease(now).await;
                let result = if self.cleanup_pending {
                    Err(self.cleanup_pending_error())
                } else if let Err(err) = self.require_monitor() {
                    Err(err)
                } else {
                    match self
                        .authority
                        .acquire_lease_with_peer_pid(holder, &domain, ttl, now, peer_pid)
                    {
                        Ok(token) => Ok(Ok(token)),
                        Err(LeaseError::Busy(owner)) => Ok(Err(owner)),
                        Err(LeaseError::Blocked) => Err(ControlError::Blocked(self.status.state)),
                        Err(other) => Err(ControlError::LeaseRejected {
                            code: other.code(),
                            message: other.to_string(),
                        }),
                    }
                };
                let _ = reply.send(result);
            }
            Control::ReleaseLease {
                lease_id,
                holder,
                reply,
            } => {
                let now = std::time::Instant::now();
                self.expire_due_lease(now).await;
                let result = self
                    .authority
                    .release_lease(lease_id, &holder, now)
                    .map_err(|err| match err {
                        LeaseError::Blocked => ControlError::Blocked(self.status.state),
                        LeaseError::Busy(owner) => ControlError::Busy(owner),
                        other => ControlError::LeaseRejected {
                            code: other.code(),
                            message: other.to_string(),
                        },
                    });
                if matches!(result, Ok(true)) {
                    let pending_matches = self
                        .pending
                        .as_ref()
                        .and_then(|p| p.lease.as_ref())
                        .is_some_and(|l| l.lease_id == lease_id);
                    let direct_matches =
                        self.active_direct_lease == Some(lease_id) && self.direct_job.is_some();
                    if pending_matches || self.job.is_some() || direct_matches {
                        self.refuse_pending(
                            "lease_released",
                            "Execution lease was released before approval; the action was not executed",
                        );
                        let microphone = self.speech.take();
                        let _ = self.interrupt_with(
                            Ready,
                            ControlError::LeaseRejected {
                                code: divekit_contract::IpcErrorCode::LeaseInvalid,
                                message: "Execution lease released while in flight".into(),
                            },
                        )
                        .await;
                        self.keep_listening(microphone).await;
                    }
                }
                let _ = reply.send(result);
            }
            Control::Subscribe(reply) => {
                let _ = reply.send(Ok(self.events.subscribe()));
            }
            Control::SubscribeHotkeys(reply) => {
                let _ = reply.send(Ok(self.hotkey_events.subscribe()));
            }
            Control::Stop(reply) => {
                self.last_stop_was_physical_estop.store(false, Ordering::Release);
                self.refuse_pending(
                    "cancelled",
                    "Stop was requested before approval; the action was not executed",
                );
                let _ = reply.send(self.interrupt(Terminated).await);
            }
            Control::StopReport(reply) => {
                self.last_stop_was_physical_estop.store(false, Ordering::Release);
                self.refuse_pending(
                    "cancelled",
                    "Stop was requested before approval; the action was not executed",
                );
                let report = self.interrupt_with_report(Terminated).await;
                let _ = reply.send(Ok(report));
            }
            Control::BeginEdit(reply) => {
                let _ = reply.send(self.begin_edit().await);
            }
            Control::ReconnectMonitor(reply) => {
                if self.monitor == MonitorState::Failed {
                    self.resubscribe_inputs(inputs);
                }
                let _ = reply.send(Ok(()));
            }
            Control::Resume(reply) => {
                self.last_stop_was_physical_estop.store(false, Ordering::Release);
                let _ = reply.send(self.resume().await);
            }
            Control::Interrupt(envelope, update, reply) => {
                let destination = Destination {
                    caller: Some(reply),
                    ..Destination::new(self.proposal_origin())
                };
                self.submit(envelope, update, destination).await;
            }
            Control::Command(origin, text, reply) => self.command(origin, text, Some(reply)).await,
            Control::ResetSession(reason, reply) => {
                self.last_stop_was_physical_estop.store(false, Ordering::Release);
                let _ = reply.send(self.reset_session(reason).await);
            }
            Control::Pause(reply) => {
                let result = if self.status.state == Terminated {
                    Err(ControlError::Blocked(Terminated))
                } else {
                    self.refuse_pending(
                        "cancelled",
                        "Pause was requested before approval; the action was not executed",
                    );
                    self.interrupt(Paused).await
                };
                let _ = reply.send(result);
            }
            Control::SetExecutionMode(mode, reply) => {
                if mode.is_stricter_than(self.config.execution_mode)
                    && self.status.state == Reviewing
                {
                    self.refuse_pending(
                        "cancelled",
                        "Execution mode changed before approval; the action was not executed",
                    );
                }
                let result = self.apply_execution_mode(mode).await;
                self.refresh_local_panel();
                let _ = reply.send(result);
            }
            Control::SetPacing(pacing, reply) => {
                self.config.pacing = pacing;
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::SetCursorMotion(policy, reply) => {
                self.cursor_motion = policy;
                let _ = reply.send(Ok(()));
            }
            Control::Coexistence(reply) => {
                let _ = reply.send(Ok(self.config.coexistence));
            }
            Control::SetCoexistence(policy, reply) => {
                self.config.coexistence = policy;
                self.config.deadband_px = f64::from(policy.deadband_px);
                *self.live_coexistence.lock().unwrap_or_else(|e| e.into_inner()) = policy;
                self.browser_stop_hub.set_coexistence(policy);
                let _ = reply.send(Ok(self.config.coexistence));
            }
            Control::SetEstopConfig {
                hotkey,
                double_escape_window,
                reply,
            } => {
                self.config.estop_hotkey = hotkey
                    .map(|h| h.trim().to_owned())
                    .filter(|h| !h.is_empty());
                self.config.double_escape_window = double_escape_window;
                self.input_tracker.set_estop_config(
                    self.config.estop_hotkey.as_deref(),
                    self.config.double_escape_window,
                );
                let _ = reply.send(Ok(()));
            }
            Control::SetHotkeysConfig {
                summon,
                takeover,
                ptt,
                estop,
                double_escape_window,
                reply,
            } => {
                let clean = |opt: Option<String>| {
                    opt.map(|h| h.trim().to_owned()).filter(|h| !h.is_empty())
                };
                let prev_ptt = self
                    .config
                    .ptt_hotkey
                    .as_deref()
                    .and_then(crate::control::normalize_hotkey_chord);
                let next_ptt_raw = clean(ptt);
                let next_ptt = next_ptt_raw
                    .as_deref()
                    .and_then(crate::control::normalize_hotkey_chord);
                let ptt_changed = prev_ptt != next_ptt;
                self.config.summon_hotkey = clean(summon);
                self.config.takeover_hotkey = clean(takeover);
                self.config.ptt_hotkey = next_ptt_raw;
                self.config.estop_hotkey = clean(estop);
                self.config.double_escape_window = double_escape_window;
                self.input_tracker.set_hotkeys_config(
                    self.config.summon_hotkey.as_deref(),
                    self.config.takeover_hotkey.as_deref(),
                    self.config.ptt_hotkey.as_deref(),
                    self.config.estop_hotkey.as_deref(),
                    self.config.double_escape_window,
                );
                if ptt_changed {
                    let was_ptt_held = self
                        .runtime
                        .duplex_gate
                        .as_ref()
                        .is_some_and(|gate| gate.is_ptt_held());
                    if let Some(gate) = &self.runtime.duplex_gate {
                        gate.ptt_release();
                    }
                    if was_ptt_held {
                        let _ = self.hotkey_events.send(GlobalHotkeyEvent::PttReleased);
                    }
                }
                let _ = reply.send(Ok(()));
            }
            Control::BrowserRun(running) => {
                self.browser_runs = if running {
                    self.feedback().runtime_event(
                        None,
                        kiki_dive_contract::RuntimeEventPayload::BrowserStep {
                            op: "运行脚本".into(),
                            summary: String::new(),
                        },
                    );
                    self.browser_runs + 1
                } else {
                    self.browser_runs - 1
                };
                self.sync_feedback_scene();
            }
            Control::SetSpeechInput(input, reply) => {
                self.set_speech_input(input);
                let _ = reply.send(Ok(()));
            }
            Control::SetAssistantPower {
                active,
                enable_byok_background,
                reply,
            } => {
                self.assistant_power_active = active;
                self.byok_background_enabled = active && enable_byok_background;
                self.speech_health.reset();
                self.sync_feedback_scene();
                if !active {
                    self.speech_text_forward_only = false;
                    self.speech = None;
                    self.stop_playback().await;
                    if self.status.state == Listening {
                        self.status.state = Ready;
                        self.sync_boundary();
                    }
                    if self.job.is_some() || self.pending.is_some() {
                        let _ = self.interrupt(Ready).await;
                    }
                    self.dialogue = None;
                    let payload = kiki_dive_contract::RuntimeEventPayload::SessionState {
                        state: divekit_contract::OverlaySessionState::Stopped,
                        reason: Some("assistant_power_off".into()),
                    };
                    let canonical = if let Some(hub) = &self.runtime.event_hub {
                        hub.publish(self.status.session_id.clone(), None, payload)
                    } else {
                        kiki_dive_contract::RuntimeEvent {
                            seq: self.hud_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
                            ts_ms: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                                .unwrap_or(0),
                            session_id: self.status.session_id.clone(),
                            monitor_id: None,
                            payload,
                        }
                    };
                    self.overlay.runtime_event(canonical);
                    let _ = reply.send(Ok(()));
                } else {
                    if !self.byok_background_enabled && !self.speech_text_forward_only {
                        // SkyDive active in raw EngineAudio mode: keep BYOK passive microphone
                        // listener closed so turning on SkyDive or resuming from takeover never
                        // starts BYOK voice listening in parallel.
                        self.speech = None;
                        if self.status.state == Listening {
                            self.status.state = Ready;
                            self.sync_boundary();
                        }
                    }
                    if matches!(self.status.state, Paused | Terminated) {
                        // Explicit new assistant power-on restores Owner execution authority
                        // (`Paused` from normal takeover or `Terminated` from prior E-stop),
                        // while `self.listen()` inside `resume()` remains gated by
                        // `self.byok_background_enabled || self.speech_text_forward_only`.
                        let res = self.resume().await;
                        let _ = reply.send(res);
                    } else {
                        if (self.byok_background_enabled || self.speech_text_forward_only)
                            && self.status.state == Ready
                        {
                            self.listen_afresh();
                        }
                        let _ = reply.send(Ok(()));
                    }
                }
            }
            Control::SetSpeechTextForwardOnly { enabled, reply } => {
                self.speech_text_forward_only = enabled;
                if !enabled && !self.byok_background_enabled {
                    self.speech = None;
                    if self.status.state == Listening {
                        self.status.state = Ready;
                        self.sync_boundary();
                    }
                } else if enabled
                    && self.assistant_power_active
                    && self.speech.is_none()
                    && matches!(self.status.state, Ready | Listening)
                {
                    self.listen_afresh();
                }
                let _ = reply.send(Ok(()));
            }
            Control::EnsureSpeechListening { reply } => {
                if self.assistant_power_active
                    && (self.byok_background_enabled || self.speech_text_forward_only)
                    && self.speech.is_none()
                    && matches!(self.status.state, Ready | Listening)
                {
                    self.listen_afresh();
                }
                let _ = reply.send(Ok(self.speech.is_some()));
            }
            Control::StopSpeechListening { reply } => {
                self.speech_health.reset();
                self.speech = None;
                if self.status.state == Listening {
                    self.status.state = Ready;
                    self.sync_boundary();
                }
                let _ = reply.send(Ok(()));
            }
            Control::RebindModels {
                listening,
                brain_update,
                audio,
                reply,
            } => {
                let reopen = listening.is_some();
                if let Some((speech, speech_input)) = listening {
                    self.speech = None;
                    self.speech_health.reset();
                    if self.status.state == Listening {
                        self.status.state = Ready;
                        self.sync_boundary();
                    }
                    self.models.speech = speech;
                    self.models.capabilities.speech_input = speech_input;
                }
                if let Some((brain, caps)) = brain_update {
                    if self.job.is_none() {
                        self.dialogue = None;
                    }
                    self.models.brain = brain;
                    self.models.capabilities.brain_audio_input = caps.brain_audio_input;
                    self.models.capabilities.brain_audio_output = caps.brain_audio_output;
                    self.models.capabilities.brain_video = caps.brain_video;
                }
                if self.audio.is_none()
                    && let Some(device) = audio
                {
                    self.audio = Some(device);
                }
                if reopen
                    && self.assistant_power_active
                    && (self.byok_background_enabled || self.speech_text_forward_only)
                    && matches!(self.status.state, Ready | Listening)
                {
                    self.listen_afresh();
                }
                let _ = reply.send(Ok(self.speech.is_some()));
            }
            Control::AssistantRuntime(reply) => {
                let _ = reply.send(Ok(super::OwnerAssistantRuntime {
                    assistant_power_active: self.assistant_power_active,
                    byok_background_enabled: self.byok_background_enabled,
                    speech_capable: self.models.capabilities.speech_input && self.audio.is_some(),
                    speech_listening: self.speech.is_some(),
                    playback_active: self.playback.is_some()
                        || self.audio.as_ref().is_some_and(|a| a.is_playing()),
                }));
            }
            Control::SetMotionTrail(enabled, reply) => {
                self.config.motion_trail = enabled;
                self.overlay.set_motion_trail(enabled);
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::SetMuted(muted, reply) => {
                self.set_muted(muted).await;
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::ReloadMemory(reply) => {
                if self.status.state == Reviewing {
                    let _ = reply.send(Err(ControlError::Blocked(Reviewing)));
                } else if !self.config.memory.enabled {
                    let _ = reply.send(Ok(()));
                } else if self.memory_reload_task.is_some() {
                    let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                } else {
                    let profile = self.config.memory.profile.clone();
                    let handle = tokio::task::spawn_blocking(move || {
                        let root = crate::config::default_config_dir().ok_or_else(|| {
                            ControlError::InvalidRequest("Home directory unavailable".into())
                        })?;
                        crate::config::MemoryStore::new(root, &profile)
                            .map_err(|e| ControlError::InvalidRequest(e.to_string()))?
                            .load()
                            .map_err(|e| ControlError::InvalidRequest(e.to_string()))
                    });
                    self.memory_reload_task = Some((reply, handle));
                }
            }
        }
    }

    async fn overlay_event(
        &mut self,
        event: OverlayEvent,
        inputs: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) {
        match event {
            OverlayEvent::StopClicked => {
                let _ = self.interrupt(Terminated).await;
            }
            OverlayEvent::BeginEdit => {
                let _ = self.begin_edit().await;
            }
            OverlayEvent::CancelEdit => {
                if self.status.state == Editing {
                    let _ = self.interrupt(Paused).await;
                }
            }
            OverlayEvent::ResumeClicked => {
                if self.monitor == MonitorState::Failed {
                    self.resubscribe_inputs(inputs);
                    if self.monitor == MonitorState::AwaitingPhysicalInput {
                        return;
                    }
                }
                if matches!(self.status.state, Paused | Editing) {
                    let _ = self.resume().await;
                }
            }
            OverlayEvent::ConfirmClicked(click) => {
                let monitor_ok = !requires_physical_monitor(&self.config.coexistence)
                    || self.intervention_available();
                if click.verified_origin
                    && self.overlay.supports_confirmation()
                    && monitor_ok
                    && self.pending.as_ref().is_none_or(|pending| {
                        pending.prompt.presentation_id == click.presentation_id
                    })
                {
                    self.activate_review(click.review_id, ReviewOrigin::PhysicalHud)
                        .await;
                }
            }
            OverlayEvent::CancelClicked(id) => {
                let _ = self.cancel_review(id).await;
            }
            // Only the pending ACP request may consume this event. It can never
            // activate a desktop review, even if both UI identifiers coincide.
            OverlayEvent::AgentPermissionDecided { .. } => {}
            OverlayEvent::SubmitCommand(text) => {
                // Only an explicit commit from the local editor can resume editing.
                if self.status.state == Editing {
                    match self.resume().await {
                        Ok(()) => self.command(CommandOrigin::LocalText, text, None).await,
                        Err(error) => self.report_error(error),
                    }
                }
            }
        }
    }

    fn resubscribe_inputs(
        &mut self,
        inputs: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) {
        *inputs = self.desktop.events_claiming(self.hotkey_claims());
        self.supervisor.resubscribed();
        // Yielding to the user needs proof that the new listener really sees them.
        self.monitor = if requires_physical_monitor(&self.config.coexistence) {
            MonitorState::AwaitingPhysicalInput
        } else {
            MonitorState::Healthy
        };
    }

    async fn input(&mut self, event: InputEvent) {
        if event.source == InputSource::Synthetic {
            return;
        }
        if !self.review_ctrl {
            self.input_tracker.reset_review_ctrl();
        }
        let external_write_active = self
            .external_local_write_active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|probe| probe());
        // Physical events can queue while a local speech interruption drains.
        let running = self.status.state == Running
            || (matches!(self.status.state, Ready | Listening)
                && (self.authority.current_owner().is_some() || external_write_active))
            || self.job.is_some() && self.pending.is_none()
            || (self.status.state == Listening
                && self.takeover_until.is_some_and(|until| event.at <= until));
        let deadband_override = (self.config.deadband_px.is_finite()
            && self.config.deadband_px >= 0.0)
            .then_some(self.config.deadband_px);
        let (action, hotkey) = self.input_tracker.evaluate_with_hotkeys(
            &self.config.coexistence,
            deadband_override,
            &event,
            self.status.state,
            running,
            self.job.is_none(),
            self.overlay.active_trusted().is_some(),
        );
        if let Some(hk) = hotkey {
            let _ = self.hotkey_events.send(hk);
        }
        if let InputKind::Key { ref key, pressed } = event.kind
            && self.status.state == Reviewing
            && matches!(
                key.to_ascii_lowercase().as_str(),
                "ctrl" | "control" | "control_l" | "control_r"
            )
        {
            self.review_ctrl = pressed && self.job.is_none();
        }
        // Reaching for the approval window is an answer, not a takeover.
        let answering = self.status.state == Reviewing
            && self.approvers.load(Ordering::Acquire) > 0
            && !matches!(&event.kind, InputKind::Key { key, .. } if key.eq_ignore_ascii_case("escape"));
        match action {
            PhysicalInputAction::Ignore => {}
            PhysicalInputAction::Pause if answering => {}
            PhysicalInputAction::Pause => {
                let _ = self.interrupt(Paused).await;
            }
            PhysicalInputAction::Stop => {
                struct EstopLatchReset(Arc<BrowserStopHub>, bool);
                impl Drop for EstopLatchReset {
                    fn drop(&mut self) {
                        if self.1 {
                            self.0.set_estop_in_progress(false);
                        }
                    }
                }
                let is_estop_hotkey = hotkey == Some(GlobalHotkeyEvent::Estop);
                self.last_stop_was_physical_estop
                    .store(is_estop_hotkey, Ordering::Release);
                if is_estop_hotkey {
                    self.browser_stop_hub.set_estop_in_progress(true);
                }
                let _reset =
                    EstopLatchReset(Arc::clone(&self.browser_stop_hub), is_estop_hotkey);
                let _ = self.interrupt(Terminated).await;
            }
            PhysicalInputAction::ConfirmReview => {
                self.review_ctrl = false;
                if let Some(review_id) = self.status.review_id {
                    self.activate_review(review_id, ReviewOrigin::PhysicalShortcut)
                        .await;
                }
            }
        }
    }

    pub(super) fn refresh_local_panel(&self) {
        if !self.runtime.handle_panel_locally {
            return;
        }
        let settings = crate::daemon::RuntimeSettings {
            revision: 0,
            mode: self.config.execution_mode,
            pacing: self.config.pacing,
            motion_trail: self.config.motion_trail,
            skin: self.local_skin.clone(),
            locale: self.local_locale,
            hud_anchor: self.local_anchor,
            hud_style: self.local_style,
            muted: self.muted,
        };
        let panel = crate::overlay::panel::QuickPanel {
            session_state: Some(self.status.state),
            settings,
            ..Default::default()
        };
        if let Some(tray) = &self.runtime.tray {
            let _ = tray.update(panel.clone());
        }
        self.overlay.set_quick_panel(panel);
    }

    async fn handle_panel_action(&mut self, action: crate::overlay::panel::PanelAction) {
        use crate::overlay::panel::PanelAction::*;
        match action {
            TogglePanel => {
                self.overlay.toggle_quick_panel();
                return;
            }
            Pause => {
                if self.status.state != Terminated {
                    let _ = self.interrupt(Paused).await;
                }
            }
            StartRecording | StopRecording => return,
            Resume => {
                let _ = self.resume().await;
            }
            Stop | Quit => {
                self.last_stop_was_physical_estop.store(false, Ordering::Release);
                let _ = self.interrupt(Terminated).await;
            }
            ToggleMute => {
                self.set_muted(!self.muted).await;
            }
            SetMode(mode) => {
                let _ = self.apply_execution_mode(mode).await;
            }
            SetPacing(pacing) => {
                self.config.pacing = pacing;
            }
            SetLocale(locale) => {
                self.local_locale = locale;
                self.overlay.set_locale(locale);
            }
            SetHudAnchor(anchor) => {
                self.local_anchor = anchor;
                self.overlay.set_hud_anchor(anchor);
            }
            SetHudStyle(style) => {
                self.local_style = style;
                self.overlay.set_hud_style(style);
            }
            SelectSkin(skin) => {
                self.local_skin = skin.clone();
                self.overlay.set_skin(skin);
            }
            ResetSession => {
                let _ = self.reset_session(SessionResetReason::UserRequested).await;
            }
            ShowAgentPermission | ReplayHistory { .. } | OpenConsole => return,
        }
        self.refresh_local_panel();
    }

    pub(super) fn present(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.overlay.present_hud(self.scene(), self.hud_context())
    }

    fn hud_context(&self) -> HudContext {
        HudContext {
            generation_id: self.status.generation_id,
            command: self.hud_command.clone(),
            ..Default::default()
        }
    }

    fn scene(&self) -> Scene {
        let pill = match self.status.state {
            Ready => PillState::Ready,
            Listening => PillState::Listening,
            Running => PillState::Running,
            Paused => PillState::Paused,
            Editing => PillState::Editing,
            Reviewing => match &self.pending {
                Some(pending) => PillState::Reviewing(pending.prompt.clone()),
                None => PillState::Paused,
            },
            Terminated => PillState::Terminated,
        };
        // The reference rectangle is only used by canvas shapes after a capture.
        let bounds = self.last.as_ref().map(|o| o.bounds).unwrap_or(Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        });
        Scene {
            revision: self.status.scene_revision,
            bounds,
            shapes: self.shapes.clone(),
            pill,
        }
    }

    async fn complete(&mut self, completion: Completion) {
        match completion {
            Completion::Prompt(origin, reply, result) => {
                if !self.permits(&origin) {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(ModelError::Cancelled.into()));
                    }
                    return;
                }
                if let Ok(BrainInput::Text(text)) = &result {
                    let caps = self.desktop.capabilities();
                    let active = self.last.as_ref().and_then(|o| o.active_window.as_ref());
                    if caps.capture
                        && caps.input_injection
                        && let Some(update) = instant::parse_browser(text, active)
                    {
                        self.submit_instant(update, reply).await;
                        return;
                    }
                }
                if let Err(error) = &result {
                    self.pause_with_error(error).await;
                }
                let result = if result.is_ok() && self.spending_limit_reached() {
                    let error = ControlError::InvalidRequest("Session spending limit reached".into());
                    self.pause_with_error(&error).await;
                    Err(error)
                } else {
                    result.map(|input| self.start_turn(input))
                };
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
            Completion::Admitted(reply, update, result) => match result {
                Ok(AdmissionDecision::Allow) => self.execute(update, reply, None),
                Ok(AdmissionDecision::Plan(action)) => {
                    let work = self.work_for(&reply);
                    let frame = work.last.as_ref().expect("plan needs a source frame");
                    let mut step = Step::new(&update, false).expect("admitted desktop action");
                    let mut preview = action.preview();
                    if let Some(preview) = &preview {
                        let (from, to) = match preview.geometry {
                            crate::overlay::PreviewGeometry::Target(target) => (None, target.point),
                            crate::overlay::PreviewGeometry::Drag { from, to } => (Some(from), to),
                        };
                        match session::Location::new(frame, from, to) {
                            Ok(location) => step.location = Some(location),
                            Err(error) => {
                                self.finish_step(reply, None, Err(error.into()));
                                return;
                            }
                        }
                    }
                    self.dry_run_steps.push(step);
                    let previews = if let Some(run) = &mut self.block {
                        run.preview(preview.take(), &frame.monitors);
                        if let Some(next) = run.next() {
                            self.admit(next, reply);
                            return;
                        }
                        run.take_previews()
                    } else {
                        if let Some(step) = &mut preview {
                            step.step_index = std::num::NonZeroUsize::new(1);
                        }
                        preview.clone().into_iter().collect()
                    };
                    let mut scene = self.scene();
                    scene.bounds = frame.bounds;
                    let context = self.hud_context();
                    self.active_command = reply.active_tool();
                    self.job = Some(Box::pin(async move {
                        let result = work
                            .wait(work.overlay.present_dry_run(scene, context, previews))
                            .await
                            .map(|()| ResultMsg::Planned { observation_id: action.observation_id, preview });
                        (work, Completion::Submitted(reply, None, result))
                    }));
                }
                Ok(AdmissionDecision::Review { review_id }) => {
                    if !self.can_ask_user() {
                        self.finish_step(
                            reply,
                            None,
                            Ok(ResultMsg::Failed(
                                crate::ui_copy::ERR_REVIEW_UNAVAILABLE.into(),
                            )),
                        );
                        return;
                    }
                    self.propose(update, reply, review_id);
                }
                Ok(AdmissionDecision::Block(reason)) => {
                    self.finish_step(reply, None, Ok(ResultMsg::Failed(reason)));
                }
                Err(error) => self.finish_step(reply, None, Err(error)),
            },
            Completion::Proposed(mut reply, result) => {
                let foreground = result.as_ref().ok().and_then(|pin| {
                    [&self.last, &self.client_observation]
                        .into_iter()
                        .flatten()
                        .find(|frame| frame.observation_id == pin.observation_id)
                        .and_then(|frame| Some(frame.active_window.as_ref()?.id.clone()))
                });
                let result = result.map(|pin| {
                    // Both the trusted presentation and its HUD update have returned.
                    let pending = self.pending.as_mut().expect("active proposal");
                    pending.arm(self.config.review_timeout);
                    pending.pin = Some(pin);
                    pending.foreground = foreground;
                    if reply.waits_for_review {
                        pending.caller = reply.caller.take();
                        pending.queued = reply.queued;
                    }
                });
                if result.is_ok() && reply.waits_for_review {
                    return;
                }
                if let Err(error) = &result {
                    self.pause_with_error(error).await;
                }
                // A tool has one response, delivered after review. Retain only
                // the counts until then. A local submitter gets the pause now.
                if result.is_ok() && reply.caller.is_none() && let Some(run) = &mut self.block {
                    run.discard_tail();
                    return;
                }
                self.finish_step(
                    reply, None,
                    result.map(|()| self.nack("Awaiting confirmation on the desktop")),
                );
            }
            Completion::Rechecked(approval, result) => {
                if let Err(error) = &result {
                    self.report_error(error);
                }
                self.rechecked(approval, result).await;
            }
            Completion::Submitted(reply, approval, result) => {
                let halt = if matches!(result, Err(ControlError::Desktop(DesktopError::Cancelled))) {
                    Some("Desktop action cancelled")
                } else {
                    None
                };
                if let Some(reason) = halt {
                    self.finalize_active_step(&result);
                    self.pause_with_error(reason).await;
                } else if result.is_err() && let Err(error) = self.desktop.release_all_inputs().await {
                    self.report_error(error);
                }
                let result = match result {
                    Err(ControlError::Desktop(DesktopError::StaleObservation(_))) => {
                        Ok(self.nack("Stale observation"))
                    }
                    result => result,
                };
                self.finish_step(reply, approval, result);
            }
            Completion::Observed(_, reply, result) => {
                let _ = reply.send(result);
            }
            Completion::Annotated(reply, result, receipt) => {
                let result = result.map(|shapes| {
                    self.shapes = shapes;
                    self.status.scene_revision += 1;
                    receipt.unwrap_or_else(|| self.ack())
                });
                self.finish_step(reply, None, result);
            }
        }
    }

    fn context(&self, cancellation_token: CancellationToken) -> Ctx {
        let deadline = if self.config.model_timeout.is_zero() {
            Instant::now() + Duration::from_secs(365 * 86_400)
        } else {
            Instant::now() + self.config.model_timeout
        };
        Ctx {
            budget: self.budget.clone(),
            memory: self.config.memory.clone(),
            execution_mode: self.config.execution_mode,
            command_origin: None,
            session_id: self.status.session_id.clone(),
            generation_id: self.status.generation_id,
            deadline,
            cancellation_token,
        }
    }

    fn client_id(&self) -> Option<u64> {
        self.client_observation
            .as_ref()
            .map(|frame| frame.observation_id)
    }

    fn local_observation_id(&self) -> Option<u64> {
        self.client_id().or(self.status.observation_id)
    }

    fn client_work(&self) -> Work {
        Work {
            client_frame: true,
            last: self.client_observation.clone(),
            ..self.work()
        }
    }

    fn work_for(&self, reply: &Destination) -> Work {
        if reply.caller.is_some() && self.client_observation.is_some() {
            Work {
                capture_request: self.target_capture(reply),
                ..self.client_work()
            }
        } else {
            self.work()
        }
    }

    fn work(&self) -> Work {
        Work {
            ctx: self.context(self.token.child_token()),
            pacing: self.config.pacing,
            cursor_motion: self.cursor_motion,
            verify: self.models.verify.clone(),
            motor: self.models.motor.clone(),
            decider: self.models.decider.clone(),
            continuous: self.models.capabilities.continuous_motor,
            marker: None,
            location: None,
            desktop: self.desktop.clone(),
            overlay: self.overlay.clone(),
            capture_request: self.capture_request.clone(),
            client_frame: false,
            last: self.last.clone(),
            applied_prefix: self.active_job_applied.clone(),
            in_flight_applying: self.active_job_in_flight.clone(),
        }
    }

    fn ack(&self) -> ResultMsg {
        let now = Instant::now();
        work::executed(
            Receipt {
                observation_id: self.status.observation_id.unwrap_or_default(),
                started_at: now,
                completed_at: now,
            },
            None,
        )
    }

    fn nack(&self, reason: &str) -> ResultMsg {
        ResultMsg::Nack {
            reason: reason.into(),
            current_generation: self.status.generation_id,
            current_revision: self.status.scene_revision,
        }
    }

    fn reject(
        &self,
        envelope: &Envelope,
        update: &Update,
        from_brain: bool,
    ) -> Option<Result<ResultMsg, ControlError>> {
        let status = &self.status;
        if envelope.session_id != status.session_id
            || envelope.generation_id != status.generation_id
        {
            return Some(Ok(self.nack("Stale session or generation")));
        }
        if envelope.scene_revision != status.scene_revision
            || matches!(update, Update::SceneDelta { base_revision, .. } if *base_revision != status.scene_revision)
        {
            return Some(Ok(self.nack("Stale scene revision")));
        }
        // Confirmation captures a fresh frame; multi-step blocks can also advance
        // observations after step one. Cancellation still matches the command's
        // starting frame for the active tool.
        let cancels_reviewed = matches!(update, Update::Cancelled(_))
            && self
                .active_command
                .as_ref()
                .is_some_and(|tool| tool.command_id == envelope.command_id)
            && (envelope.observation_id == self.review_observation
                || self
                    .block
                    .as_ref()
                    .is_some_and(|block| block.observation_id() == envelope.observation_id));
        let expected = if from_brain && let Some(dialogue) = &self.dialogue {
            self.last.as_ref().and_then(|frame| {
                dialogue
                    .frames
                    .visible_id(frame.observation_id, status.scene_revision)
            })
        } else {
            self.local_observation_id()
        };
        let stale = match envelope.observation_id {
            Some(id) => Some(id) != expected && !cancels_reviewed,
            None => from_brain && admission::uses_frame_coordinates(update),
        };
        if stale {
            return Some(Ok(self.nack("Stale observation")));
        }
        if blocked(status.state) && !matches!(update, Update::Ready(Action::Stop)) {
            return Some(Err(ControlError::Blocked(status.state)));
        }
        None
    }

    fn input_error(&self, update: &Update) -> Option<ControlError> {
        if self
            .config
            .execution_mode
            .is_stricter_than(ExecutionMode::StepConfirm)
        {
            return None;
        }
        if !gate::acts_on_desktop(update) {
            return None;
        }
        let caps = self.desktop.capabilities();
        if self.config.coexistence.is_background_strict() && !self.desktop.supports_background_input() {
            return Some(ControlError::BackgroundStrictDenied);
        }
        if !caps.input_injection {
            return Some(
                DesktopError::Unavailable(
                    "Input control is not available on this desktop. It can be observed only"
                        .into(),
                )
                .into(),
            );
        }
        self.require_monitor().err()
    }

    async fn submit(&mut self, envelope: Envelope, update: Update, reply: Destination) {
        let from_brain = reply.caller.is_none() && !self.instant_turn && self.dialogue.is_some();
        if envelope.session_id != self.status.session_id
            || envelope.generation_id != self.status.generation_id
        {
            self.active_submit_lease = None;
            self.respond(reply, Ok(self.nack("Stale session or generation")));
            return;
        }
        if envelope.scene_revision != self.status.scene_revision
            || matches!(update, Update::SceneDelta { base_revision, .. } if base_revision != self.status.scene_revision)
        {
            self.active_submit_lease = None;
            self.respond(reply, Ok(self.nack("Stale scene revision")));
            return;
        }
        if blocked(self.status.state) && !matches!(update, Update::Ready(Action::Stop)) {
            self.active_submit_lease = None;
            self.respond(reply, Err(ControlError::Blocked(self.status.state)));
            return;
        }
        let mut pending_idempotency = None;
        if reply.caller.is_some()
            && !matches!(
                update,
                Update::Ready(Action::Stop)
                    | Update::Cancelled(_)
                    | Update::Begin(_)
                    | Update::Delta(_)
            )
            && let Some(key) = idempotency::dedup_key_for(&envelope)
        {
            let submit_holder = self
                .active_submit_lease
                .as_ref()
                .map(|token| token.holder.clone());
            let submit_lease_id = self
                .active_submit_lease
                .as_ref()
                .map(|token| token.lease_id)
                .or(reply.grant.map(|g| g.id));
            let fingerprint =
                idempotency::request_fingerprint(&(&update, envelope.observation_id));
            match self
                .idempotency
                .lookup(&key, &submit_holder, submit_lease_id, fingerprint, envelope.seq)
            {
                idempotency::LedgerLookup::Fresh => {
                    pending_idempotency = Some(PendingIdempotency {
                        key,
                        holder: submit_holder,
                        lease_id: submit_lease_id,
                        fingerprint,
                        seq: envelope.seq,
                        session_id: self.status.session_id.clone(),
                        generation_id: self.status.generation_id,
                    });
                }
                idempotency::LedgerLookup::Replay(cached) => {
                    self.active_submit_lease = None;
                    self.respond(reply, Ok(cached));
                    return;
                }
                idempotency::LedgerLookup::Conflict => {
                    self.active_submit_lease = None;
                    self.respond(
                        reply,
                        Err(ControlError::InvalidRequest(format!(
                            "Command ID '{key}' was already consumed for a different holder, lease, or payload"
                        ))),
                    );
                    return;
                }
                idempotency::LedgerLookup::EvictedOrConsumed => {
                    self.active_submit_lease = None;
                    let nack = self.nack(&format!(
                        "Command '{key}' (seq {}) was already consumed in this session",
                        envelope.seq
                    ));
                    self.respond(reply, Ok(nack));
                    return;
                }
            }
        }
        if let Some(rejected) = self.reject(&envelope, &update, from_brain) {
            self.active_submit_lease = None;
            self.respond(reply, rejected);
            return;
        }
        if let Err(error) = ControlValidation::update(&update) {
            let result = match error {
                ControlError::InvalidRequest(reason) if reply.tool.is_some() => {
                    Ok(ResultMsg::Failed(reason))
                }
                other => Err(other),
            };
            self.respond(reply, result);
            return;
        }
        if matches!(update, Update::Block(_))
            && self.config.execution_mode == ExecutionMode::Guide
        {
            self.respond(
                reply,
                Ok(ResultMsg::Failed("Action blocks are disabled in Guide mode".into())),
            );
            return;
        }
        if !self.desktop.capabilities().capture
            && !matches!(update, Update::Ready(Action::Stop | Action::Wait(_)) | Update::Cancelled(_))
        {
            self.respond(
                reply,
                Err(DesktopError::Unavailable("No display connected".into()).into()),
            );
            return;
        }
        // A capture-only desktop can be watched but not driven. This runs before
        // anything is proposed for review or handed to a motor or the launcher,
        // so no route to the desktop is left open, semantic actions included.
        if let Some(error) = self.input_error(&update) {
            self.respond(reply, Err(error));
            return;
        }
        if reply.caller.is_some()
            && reply.grant.is_none()
            && self.active_submit_lease.is_none()
            && gate::acts_on_desktop(&update)
            && let Some(holder) = self.authority.current_owner()
        {
            self.respond(reply, Err(ControlError::Busy(holder)));
            return;
        }
        self.status.next_seq += 1;
        self.active_submit_idempotency = pending_idempotency;
        if matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_)) {
            let state = if matches!(update, Update::Cancelled(_)) {
                Paused
            } else {
                Terminated
            };
            let result = self.interrupt(state).await.map(|_| self.ack());
            self.respond(reply, result);
            return;
        }
        if reply.caller.is_some() && !matches!(update, Update::Begin(_) | Update::Delta(_)) {
            self.begin_turn();
        }
        if !gate::acts_on_desktop(&update) {
            self.execute(update, reply, None);
            return;
        }
        let update = if let Update::Block(block) = update {
            let block_obs = envelope
                .observation_id
                .or_else(|| self.local_observation_id());
            let (run, first) = block::BlockRun::start(block, block_obs);
            self.block = Some(run);
            first
        } else {
            update
        };
        self.admit(update, reply);
    }

    async fn submit_core_batch(
        &mut self,
        envelope: Envelope,
        steps: Vec<divekit_contract::CoreAction>,
        reply: Destination,
    ) {
        let pure_inplace_cleanup = !steps.is_empty()
            && steps.iter().all(|step| {
                matches!(
                    step,
                    divekit_contract::CoreAction::KeyUp { .. }
                        | divekit_contract::CoreAction::MouseUp { target: None, .. }
                        | divekit_contract::CoreAction::ReleaseAll
                        | divekit_contract::CoreAction::WaitMs(_)
                )
            });
        if envelope.session_id != self.status.session_id
            || envelope.generation_id != self.status.generation_id
        {
            self.active_submit_lease = None;
            self.respond(reply, Ok(self.nack("Stale session or generation")));
            return;
        }
        if envelope.scene_revision != self.status.scene_revision {
            self.active_submit_lease = None;
            self.respond(reply, Ok(self.nack("Stale scene revision")));
            return;
        }
        if blocked(self.status.state) {
            self.active_submit_lease = None;
            self.respond(reply, Err(ControlError::Blocked(self.status.state)));
            return;
        }
        let source_obs_id = if pure_inplace_cleanup {
            if let Err(msg) = desktop_ops::validate_batch_envelope_header(&envelope) {
                self.active_submit_lease = None;
                self.respond(reply, Err(ControlError::InvalidRequest(msg)));
                return;
            }
            envelope.observation_id.unwrap_or(0)
        } else {
            match desktop_ops::validate_batch_envelope(&envelope) {
                Ok(id) => id,
                Err(msg) => {
                    self.active_submit_lease = None;
                    self.respond(reply, Err(ControlError::InvalidRequest(msg)));
                    return;
                }
            }
        };
        let mut pending_idempotency = None;
        if let Some(key) = idempotency::dedup_key_for(&envelope) {
            let submit_holder = self
                .active_submit_lease
                .as_ref()
                .map(|token| token.holder.clone());
            let submit_lease_id = self
                .active_submit_lease
                .as_ref()
                .map(|token| token.lease_id)
                .or(reply.grant.map(|g| g.id));
            let fingerprint =
                idempotency::request_fingerprint(&(&steps, envelope.observation_id));
            match self.idempotency.lookup(
                &key,
                &submit_holder,
                submit_lease_id,
                fingerprint,
                envelope.seq,
            ) {
                idempotency::LedgerLookup::Fresh => {
                    pending_idempotency = Some(PendingIdempotency {
                        key,
                        holder: submit_holder,
                        lease_id: submit_lease_id,
                        fingerprint,
                        seq: envelope.seq,
                        session_id: self.status.session_id.clone(),
                        generation_id: self.status.generation_id,
                    });
                }
                idempotency::LedgerLookup::Replay(cached) => {
                    self.active_submit_lease = None;
                    self.respond(reply, Ok(cached));
                    return;
                }
                idempotency::LedgerLookup::Conflict => {
                    self.active_submit_lease = None;
                    self.respond(
                        reply,
                        Err(ControlError::InvalidRequest(format!(
                            "Command ID '{key}' was already consumed for a different holder, lease, or payload"
                        ))),
                    );
                    return;
                }
                idempotency::LedgerLookup::EvictedOrConsumed => {
                    self.active_submit_lease = None;
                    let nack = self.nack(&format!(
                        "Command '{key}' (seq {}) was already consumed in this session",
                        envelope.seq
                    ));
                    self.respond(reply, Ok(nack));
                    return;
                }
            }
        }
        if envelope.seq != self.status.next_seq {
            self.active_submit_lease = None;
            let nack = self.nack(&format!(
                "Unexpected batch seq {} (expected {})",
                envelope.seq, self.status.next_seq
            ));
            self.respond(reply, Ok(nack));
            return;
        }
        if !pure_inplace_cleanup && Some(source_obs_id) != self.local_observation_id() {
            self.active_submit_lease = None;
            self.respond(reply, Ok(self.nack("Stale observation")));
            return;
        }
        let wait_only = pure_inplace_cleanup
            && steps.iter().all(|step| matches!(step, divekit_contract::CoreAction::WaitMs(_)));
        let caps = self.desktop.capabilities();
        if !wait_only && !caps.capture {
            self.active_submit_lease = None;
            self.respond(
                reply,
                Err(DesktopError::Unavailable("No display connected".into()).into()),
            );
            return;
        }
        if !wait_only && !self.config.execution_mode.is_stricter_than(ExecutionMode::StepConfirm) {
            if self.config.coexistence.is_background_strict()
                && !self.desktop.supports_background_input()
            {
                self.active_submit_lease = None;
                self.respond(reply, Err(ControlError::BackgroundStrictDenied));
                return;
            }
            if !caps.input_injection {
                self.active_submit_lease = None;
                self.respond(
                    reply,
                    Err(DesktopError::Unavailable(
                        "Input control is not available on this desktop. It can be observed only"
                            .into(),
                    )
                    .into()),
                );
                return;
            }
            if let Err(err) = self.require_monitor() {
                self.active_submit_lease = None;
                self.respond(reply, Err(err));
                return;
            }
        }
        if reply.caller.is_some()
            && reply.grant.is_none()
            && self.active_submit_lease.is_none()
            && let Some(holder) = self.authority.current_owner()
        {
            self.active_submit_lease = None;
            self.respond(reply, Err(ControlError::Busy(holder)));
            return;
        }
        let validated = match desktop_ops::validate_batch(
            &steps,
            source_obs_id,
            self.desktop.held_inputs(),
        ) {
            Ok(v) => v,
            Err(desktop_ops::BatchValidationFailure::Envelope(msg)) => {
                self.active_submit_lease = None;
                self.respond(reply, Err(ControlError::InvalidRequest(msg)));
                return;
            }
            Err(desktop_ops::BatchValidationFailure::StepInvalid(receipt)) => {
                self.active_submit_lease = None;
                self.respond(reply, Ok(ResultMsg::Batch(receipt)));
                return;
            }
        };

        if self.config.execution_mode == ExecutionMode::Guide {
            self.active_submit_lease = None;
            self.respond(
                reply,
                Ok(ResultMsg::Failed(
                    "Desktop input is disabled in Guide mode".into(),
                )),
            );
            return;
        }
        self.status.next_seq += 1;
        self.active_submit_idempotency = pending_idempotency;
        if reply.caller.is_some() {
            self.begin_turn();
        }
        if self.config.execution_mode == ExecutionMode::DryRun {
            let receipt = desktop_ops::planned_batch_receipt(
                source_obs_id,
                validated.len(),
                self.desktop.held_inputs(),
            );
            self.finish_step(reply, None, Ok(ResultMsg::Batch(receipt)));
            return;
        }

        let batch = review::PendingBatch {
            reply,
            source_observation_id: source_obs_id,
            steps: validated,
        };
        if self.config.execution_mode == ExecutionMode::StepConfirm && self.can_ask_user() {
            self.propose_batch(batch);
        } else {
            self.run_core_batch(batch, None);
        }
    }

    fn propose_batch(&mut self, batch: review::PendingBatch) {
        let review_id = self.status.next_seq - 1;
        self.review_ctrl = false;
        self.status.state = Reviewing;
        self.status.review_id = Some(review_id);
        self.sync_boundary();
        let prompt = crate::overlay::ReviewPrompt {
            presentation_id: review::next_presentation_id(),
            review_id,
            deadline: Instant::now() + self.config.review_timeout,
            details: review::batch_details(&batch.steps),
        };
        let foreground = self
            .client_observation
            .as_ref()
            .or(self.last.as_ref())
            .and_then(|frame| frame.active_window.as_ref())
            .map(|window| window.id.clone());
        self.pending = Some(Pending {
            foreground,
            ..Pending::new(prompt, batch.reply.origin.clone(), self.active_submit_lease.take())
        });
        if let Some(pending) = self.pending.as_mut() {
            pending.batch = Some(batch);
        }
        self.present_pending();
    }

    fn run_core_batch(
        &mut self,
        batch: review::PendingBatch,
        approval: Option<review::BatchApproval>,
    ) {
        let review::PendingBatch {
            mut reply,
            source_observation_id: source_obs_id,
            steps: validated,
        } = batch;
        let approved = approval.is_some();
        let restore = approval.and_then(|approval| approval.restore);
        let entering = self.status.state != Running;
        self.status.state = Running;
        self.reset_active_job_progress();
        let mut work = self.work_for(&reply);
        self.active_job_cancel = Some(work.ctx.cancellation_token.clone());
        let presentation = entering.then(|| (self.scene(), self.hud_context()));
        let cues = self.feedback();
        // Reuse the single-action HUD observer for every batch primitive so
        // live phase/target/pointer/click/drag/shortcut cues are emitted and
        // failed steps never produce an impact ripple.
        ActionFeedback::attach(&mut work, cues.clone());
        let live_coexistence = self.live_coexistence.clone();
        let boundary = self.boundary.clone();
        let expected_session = self.status.session_id.clone();
        let expected_generation = self.status.generation_id;
        let expected_epoch = self.authority.epoch();
        let lease_deadline = self.authority.active_lease_deadline().map(|(_, d)| d);
        let review_id = self.status.next_seq - 1;
        let desktop = work.desktop.clone();
        let pacing = self.config.pacing;
        let cursor_motion = self.cursor_motion;
        let cancel = work.ctx.cancellation_token.clone();
        let applied_prefix = self.active_job_applied.clone();
        let in_flight_applying = self.active_job_in_flight.clone();
        let queued = reply.queued;

        if let Some(external_tx) = reply.caller.take() {
            let shared = Arc::new(Mutex::new(Some(external_tx)));
            self.active_job_caller_reply = Some(shared.clone());
            let (inner_tx, inner_rx) = oneshot::channel();
            tokio::spawn(async move {
                if let Ok(outcome) = inner_rx.await
                    && let Some(tx) = shared.lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    let _ = tx.send(outcome);
                }
            });
            reply.caller = Some(inner_tx);
        }

        self.spawn_job(async move {
            let work_slot = Arc::new(tokio::sync::Mutex::new(work));
            let result = async {
                if let Some((scene, context)) = presentation {
                    let w = work_slot.lock().await;
                    w.wait(w.overlay.present_hud(scene, context)).await?;
                }
                if let Err(reason) = review::restore_foreground(&desktop, restore.as_deref()).await {
                    return Ok(ResultMsg::Batch(desktop_ops::refused_batch_receipt(
                        source_obs_id,
                        validated.len(),
                        desktop.held_inputs(),
                        "focus_lost",
                        &reason,
                    )));
                }
                let params = desktop_ops::BatchExecParams {
                    desktop,
                    source_observation_id: source_obs_id,
                    queued,
                    pacing,
                    cursor_motion,
                    cancel: cancel.clone(),
                    live_coexistence,
                    applied_prefix,
                    in_flight_applying,
                };
                let check_authority = move || -> Result<(), (divekit_contract::StepOutcome, String, String)> {
                    if cancel.is_cancelled() {
                        return Err((
                            divekit_contract::StepOutcome::Interrupted,
                            "cancelled".into(),
                            "Batch interrupted by cancellation or stop".into(),
                        ));
                    }
                    let snap = boundary.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if snap.session_id != expected_session
                        || snap.generation_id != expected_generation
                        || snap.execution_epoch != expected_epoch
                        || blocked(snap.state)
                    {
                        return Err((
                            divekit_contract::StepOutcome::Interrupted,
                            "authority_revoked".into(),
                            "Session boundary or execution epoch changed mid-batch".into(),
                        ));
                    }
                    if let Some(deadline) = lease_deadline
                        && std::time::Instant::now() >= deadline
                    {
                        return Err((
                            divekit_contract::StepOutcome::Failed,
                            "lease_expired".into(),
                            "Execution lease expired mid-batch".into(),
                        ));
                    }
                    Ok(())
                };
                let admission_work = Arc::clone(&work_slot);
                let wait_cues = cues.clone();
                let before_step = move |step: &desktop_ops::ValidatedBatchStep| {
                    let admission_work = Arc::clone(&admission_work);
                    let action = step.action.clone();
                    if let divekit_contract::CoreAction::WaitMs(ms) = &action {
                        wait_cues.waiting(Duration::from_millis(*ms), None);
                    }
                    async move {
                        let mut update = desktop_ops::core_action_to_update(action).map_err(|detail| {
                            desktop_ops::StepGuardError {
                                outcome: divekit_contract::StepOutcome::Failed,
                                code: "invalid_step".into(),
                                detail,
                            }
                        })?;
                        if !gate::acts_on_desktop(&update) {
                            return Ok(());
                        }
                        ControlValidation::normalize(&mut update);
                        let admission = admission::SafetyAdmission { review_id };
                        let mut w = admission_work.lock().await;
                        match admission.decide(&update, &mut w).await {
                            Ok(AdmissionDecision::Allow | AdmissionDecision::Plan(_)) => Ok(()),
                            Ok(AdmissionDecision::Review { .. }) if approved => Ok(()),
                            Ok(AdmissionDecision::Review { .. }) => Err(desktop_ops::StepGuardError {
                                outcome: divekit_contract::StepOutcome::Failed,
                                code: "confirmation_required".into(),
                                detail: "Step requires interactive confirmation and cannot run unattended inside a batch".into(),
                            }),
                            Ok(AdmissionDecision::Block(detail)) => Err(desktop_ops::StepGuardError {
                                outcome: divekit_contract::StepOutcome::Failed,
                                code: "admission_blocked".into(),
                                detail,
                            }),
                            Err(ControlError::Desktop(DesktopError::Cancelled)) => {
                                Err(desktop_ops::StepGuardError {
                                    outcome: divekit_contract::StepOutcome::Interrupted,
                                    code: "cancelled".into(),
                                    detail: "Admission interrupted by cancellation".into(),
                                })
                            }
                            Err(err) => Err(desktop_ops::StepGuardError {
                                outcome: divekit_contract::StepOutcome::Failed,
                                code: "admission_error".into(),
                                detail: err.to_string(),
                            }),
                        }
                    }
                };
                let receipt = desktop_ops::execute_validated_batch(
                    params,
                    validated,
                    check_authority,
                    before_step,
                )
                .await;
                Ok(ResultMsg::Batch(receipt))
            }
            .await;
            let work = Arc::try_unwrap(work_slot)
                .ok()
                .expect("before_step dropped before job return")
                .into_inner();
            cues.send(HudCueKind::ActionFinished);
            (work, Completion::Submitted(reply, None, result))
        });
    }

    fn finish_step(
        &mut self,
        reply: Destination,
        approval: Option<ReviewApproval>,
        mut result: Result<ResultMsg, ControlError>,
    ) {
        self.finalize_active_step(&result);
        if self.block.is_none() {
            self.flush_dry_run_steps(&result);
        }
        if let Some(mut run) = self.block.take() {
            if matches!(
                result,
                Ok(ResultMsg::AppliedUnverified { .. }
                    | ResultMsg::Verified(Evidence {
                        verdict: Verdict::Uncertain { .. },
                        ..
                    }))
            ) {
                self.record_outcome(CommandOutcome::AppliedUnverified);
            }
            match run.advance(result, self.status.state) {
                std::ops::ControlFlow::Continue(next) => {
                    self.block = Some(run);
                    self.admit(next, reply);
                    return;
                }
                std::ops::ControlFlow::Break(message) => {
                    result = Ok(message);
                    self.flush_dry_run_steps(&result);
                }
            }
        }
        self.active_submit_lease = None;
        if let Some(pending) = self.active_submit_idempotency.take()
            && pending.session_id == self.status.session_id
            && pending.generation_id == self.status.generation_id
            && let Ok(ref msg) = result
            && matches!(
                msg,
                ResultMsg::Executed { .. }
                    | ResultMsg::Verified(_)
                    | ResultMsg::AppliedUnverified { .. }
                    | ResultMsg::Planned { .. }
                    | ResultMsg::Block(BlockOutcome::Completed { .. } | BlockOutcome::Planned { .. })
                    | ResultMsg::Batch(_)
            )
            && !matches!(
                msg,
                ResultMsg::Batch(receipt) if !desktop_ops::should_record_batch_idempotency(receipt)
            )
        {
            let mut cached = msg.clone();
            if let ResultMsg::Executed { timings, .. } = &mut cached {
                timings.queued = reply.queued;
            }
            self.idempotency.record(
                pending.key,
                pending.holder,
                pending.lease_id,
                pending.fingerprint,
                pending.seq,
                cached,
            );
        }
        if let Some(approval) = approval {
            self.finish_review(approval, Some(reply), result);
        } else {
            self.respond(reply, result);
        }
    }

    fn admit(&mut self, mut update: Update, reply: Destination) {
        if !self.permits_lease_bound(&reply.origin, self.active_submit_lease.as_ref()) {
            self.finish_step(reply, None, Ok(self.nack("Execution authority expired")));
            return;
        }
        ControlValidation::normalize(&mut update);
        self.active_command = reply.active_tool();
        let admission = admission::SafetyAdmission {
            review_id: self.status.next_seq - 1,
        };
        let mut work = self.work_for(&reply);
        self.active_job_cancel = Some(work.ctx.cancellation_token.clone());
        self.job = Some(Box::pin(async move {
            let result = admission.decide(&update, &mut work).await;
            (work, Completion::Admitted(reply, update, result))
        }));
    }

    fn execute(
        &mut self,
        update: Update,
        mut reply: Destination,
        review: Option<(ReviewApproval, ResolvedAction)>,
    ) {
        let (approval, pin) = review.unzip();
        let bound_lease = approval
            .as_ref()
            .and_then(|a| a.lease())
            .or(self.active_submit_lease.as_ref());
        if !self.permits_lease_bound(&reply.origin, bound_lease) {
            self.finish_step(
                reply,
                approval,
                Ok(self.nack("Execution authority expired")),
            );
            return;
        }
        if let Some(error) = self.input_error(&update) {
            self.finish_step(reply, approval, Err(error));
            return;
        }
        let entering = self.status.state != Running;
        self.status.state = Running;
        if let Some(changes) = canvas::changes(&update) {
            self.annotate(reply, changes, None);
            return;
        }
        if let Update::Ready(Action::Wait(delay)) = &update {
            self.feedback().waiting(*delay, None);
        }
        if !matches!(update, Update::Begin(_) | Update::Delta(_)) {
            self.active_step = Step::new(&update, approval.is_some());
        }
        self.reset_active_job_progress();
        let mut work = self.work_for(&reply);
        let local_obs_id = self.local_observation_id();
        self.active_job_cancel = Some(work.ctx.cancellation_token.clone());
        let instant = self.instant_turn;
        // The next review captures the result of a local key/text action anyway.
        let defer = approval.is_some()
            && reply.tool.is_none()
            && matches!(update, Update::Ready(Action::Key { .. } | Action::Text(_)));
        let presentation = (entering || instant).then(|| (self.scene(), self.hud_context()));
        let cues = self.feedback();
        let fragment = matches!(update, Update::Begin(_) | Update::Delta(_));
        let ack = self.ack();
        let live_coexistence = self.live_coexistence.clone();
        self.active_command = reply.active_tool();
        // Wrap caller reply in a shared one-shot slot so a bounded Stop can reply
        // `Blocked(Terminated)` immediately if the spawned execution task stays
        // stuck in a synchronous OS input call beyond the 50 ms budget.
        if let Some(external_tx) = reply.caller.take() {
            let shared = Arc::new(Mutex::new(Some(external_tx)));
            self.active_job_caller_reply = Some(shared.clone());
            let (inner_tx, inner_rx) = oneshot::channel();
            tokio::spawn(async move {
                if let Ok(outcome) = inner_rx.await
                    && let Some(tx) = shared.lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    let _ = tx.send(outcome);
                }
            });
            reply.caller = Some(inner_tx);
        }
        self.spawn_job(async move {
            let result = async {
                if let Some((scene, context)) = presentation {
                    work.wait(work.overlay.present_hud(scene, context)).await?;
                }
                if fragment {
                    return Ok(ack);
                }
                let raw_desktop = work.desktop.clone();
                ActionFeedback::attach(&mut work, cues.clone());
                let acts = gate::acts_on_desktop(&update);
                let waits = matches!(update, Update::Ready(Action::Wait(_)));
                let stateful_input = matches!(
                    update,
                    Update::Ready(
                        Action::MouseDown { .. }
                            | Action::MouseUp { .. }
                            | Action::KeyDown { .. }
                            | Action::KeyUp { .. }
                            | Action::ReleaseAll
                    )
                );
                let inplace_release = matches!(
                    update,
                    Update::Ready(
                        Action::KeyUp { .. }
                            | Action::MouseUp { target: None, .. }
                            | Action::ReleaseAll
                    )
                );
                let permitted_inplace_release = inplace_release
                    && !work.ctx.execution_mode.is_stricter_than(if pin.is_some() {
                        ExecutionMode::StepConfirm
                    } else {
                        ExecutionMode::Standard
                    });
                if permitted_inplace_release {
                    if live_coexistence
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_background_strict()
                        && !raw_desktop.supports_background_input()
                    {
                        return Err(ControlError::BackgroundStrictDenied);
                    }
                    let obs_id = work
                        .last
                        .as_ref()
                        .map(|o| o.observation_id)
                        .or(local_obs_id)
                        .unwrap_or_default();
                    let started_at = Instant::now();
                    let receipt = match update {
                        Update::Ready(Action::ReleaseAll) => {
                            work.release_all().await?;
                            Receipt {
                                observation_id: obs_id,
                                started_at,
                                completed_at: Instant::now(),
                            }
                        }
                        Update::Ready(Action::KeyUp { key }) => {
                            work.apply_now(obs_id, crate::desktop::Primitive::KeyUp { key })
                                .await?
                        }
                        Update::Ready(Action::MouseUp {
                            target: None,
                            button,
                        }) => {
                            work.apply_now(obs_id, crate::desktop::Primitive::Release { button })
                                .await?
                        }
                        _ => unreachable!("matched inplace_release"),
                    };
                    return Ok(work::executed(receipt, None));
                }
                let mut before = if acts {
                    Some(work.before().await?)
                } else {
                    None
                };
                if acts
                    && live_coexistence
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_background_strict()
                    && !raw_desktop.supports_background_input()
                {
                    return Err(ControlError::BackgroundStrictDenied);
                }
                let result = work
                    .execute(update, instant, pin.as_ref(), before.as_mut())
                    .await?;
                if instant {
                    work.last = None;
                    return Ok(result);
                }
                if stateful_input {
                    return Ok(result);
                }
                if waits
                    && reply.tool.is_some()
                    && let ResultMsg::Executed { receipt, .. } = result
                    && let Err(failure) = work.after(receipt).await
                {
                    return Ok(failure);
                }
                if let Some(before) = before {
                    if defer && matches!(result, ResultMsg::Executed { .. }) {
                        work.last = None;
                        return Ok(result);
                    }
                    if reply.tool.is_none() {
                        work.desktop = raw_desktop;
                    }
                    let already_refreshed = reply.tool.is_none()
                        && work.continuous
                        && work
                            .last
                            .as_ref()
                            .is_some_and(|after| after.observation_id != before.observation_id);
                    // Verified actions already captured their post-action observation.
                    if !already_refreshed
                        && let ResultMsg::Executed { receipt, .. } = result
                        && let Err(failure) = work.after(receipt).await
                    {
                        return Ok(failure);
                    }
                }
                Ok(result)
            }
            .await;
            if !fragment {
                cues.send(HudCueKind::ActionFinished);
            }
            (work, Completion::Submitted(reply, approval, result))
        });
    }

    fn annotate(
        &mut self,
        reply: Destination,
        changes: Vec<OverlayShape>,
        receipt: Option<ResultMsg>,
    ) {
        if !changes.is_empty() && !self.overlay.draws_annotations() {
            let hint = "Annotations cannot be shown: this computer has no visible overlay, \
                        or annotations are turned off in its settings";
            self.finish_step(
                reply,
                None,
                Err(OverlayError::Unavailable(hint.into()).into()),
            );
            return;
        }
        let mut scene = self.scene();
        let context = self.hud_context();
        let cues = self.feedback();
        scene.revision += 1;
        if changes.is_empty() {
            scene.shapes.clear();
        }
        scene.shapes.extend(changes.iter().cloned());
        let mut work = self.work_for(&reply);
        self.active_command = reply.active_tool();
        self.job = Some(Box::pin(async move {
            let result = async {
                let mut monitors = Vec::new();
                if !scene.shapes.is_empty() {
                    let frame = work.before().await?;
                    scene.bounds = frame.bounds;
                    monitors = frame.monitors;
                }
                work.wait(work.overlay.present_hud(scene.clone(), context))
                    .await?;
                cues.annotated(&changes, scene.bounds, &monitors);
                Ok(scene.shapes)
            }
            .await;
            (work, Completion::Annotated(reply, result, receipt))
        }));
    }
}
