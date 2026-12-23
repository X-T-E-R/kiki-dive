//! Model-free execution owner (`E1` core) for Form A (`--no-default-features`)
//! and headless service fixtures.
//!
//! Shares `Authority`, `CoexistencePolicy`, `PhysicalInputTracker`, `DesktopClaim`,
//! and `DesktopBackend` with the full BYOK runtime so both forms enforce identical
//! domain locking, lease revocation, coexistence non-interruption, idempotency,
//! observation boundaries, and high-priority stop rules.

use std::{
    collections::HashSet,
    fmt,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use cua_contract::{
    ActionPacing, BatchReceipt, ClientIdentity, CoexistencePolicy, CommandOutcome, ControlStatus, CoreAction,
    Envelope, ExecutionEpoch, ExecutionMode, GrantId, GrantOwner, InputDomain, IpcErrorCode, LeaseToken,
    ObservationMeta as WireObservationMeta, ObserveViewRequest, SessionResetOutcome, SessionResetReason,
    SessionState, StepOutcome, StopReport,
};
use futures::StreamExt;
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    authority::{Authority, DeadHolderReclaim, GrantLease, LeaseError},
    browser::BrowserStopHub,
    claim::{ClaimError, DesktopClaim},
    coexistence::{
        PhysicalInputAction, PhysicalInputTracker, requires_physical_monitor, should_pause_on_monitor_failure,
    },
    desktop_ops::{
        BatchExecParams, BatchValidationFailure, ResolvedCoreOp, ViewBuildError,
        build_derived_observation_view, build_fresh_observation_view_with_prefetched_ax,
        core_action_to_primitive,
        execute_validated_batch, planned_batch_receipt, should_record_batch_idempotency, validate_batch,
        validate_batch_envelope,
    },
    idempotency::{IdempotencyLedger, LedgerLookup, STOP_CLEANUP_WAIT, dedup_key_for, request_fingerprint},
    monitor_health::{HotkeyMonitorHealth, MonitorSupervisor},
};
use crate::desktop::{CaptureRequest, DesktopBackend, DesktopError, InputSource, Observation, Receipt, Rect};

#[derive(Clone, Debug)]
pub struct CoreControlConfig {
    pub execution_mode: ExecutionMode,
    pub pacing: ActionPacing,
    pub coexistence: CoexistencePolicy,
    pub action_timeout: Duration,
    pub capture: CaptureRequest,
    pub domain: InputDomain,
    pub service_instance_id: Uuid,
    /// Optional lock directory override for isolated unit tests. `None` uses the
    /// canonical shared per-user [`DesktopClaim::domain_lock_dir`].
    pub lock_root: Option<PathBuf>,
}

impl Default for CoreControlConfig {
    fn default() -> Self {
        Self {
            execution_mode: ExecutionMode::Standard,
            pacing: ActionPacing::Standard,
            coexistence: CoexistencePolicy::default(),
            action_timeout: Duration::from_secs(30),
            capture: CaptureRequest::default(),
            domain: InputDomain::local_desktop(),
            service_instance_id: Uuid::new_v4(),
            lock_root: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreSessionEvent {
    State(SessionState),
    Error(String),
}

/// Session and generation boundary shared atomically with [`CoreControlHandle`]
/// so queued observations and post-capture JPEG encoding never cross a stop or reset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionBoundary {
    pub session_id: String,
    pub generation_id: u64,
    pub execution_epoch: ExecutionEpoch,
    pub state: SessionState,
}

#[derive(Debug, thiserror::Error)]
pub enum CoreControlError {
    #[error("Control session is unavailable")]
    Unavailable,
    #[error("Action blocked by session state ({0:?})")]
    Blocked(SessionState),
    #[error("Control busy (owned by {0:?})")]
    Busy(GrantOwner),
    #[error("Desktop domain claim failed: {0}")]
    Claim(#[from] ClaimError),
    #[error("Lease rejected ({code}): {message}")]
    LeaseRejected { code: IpcErrorCode, message: String },
    #[error("Background-strict mode requires directed or isolated input; shared foreground injection is denied")]
    BackgroundStrictDenied,
    #[error("StepConfirm mode requires trusted confirmation before desktop input")]
    ConfirmationRequired,
    #[error("Input cleanup pending after stop at epoch {epoch}: {detail}", epoch = .0.latched_epoch.0, detail = .0.cleanup_error.as_deref().unwrap_or("unconfirmed"))]
    CleanupPending(StopReport),
    #[error("Invalid control request: {0}")]
    InvalidRequest(String),
    #[error("Stale observation binding: {0}")]
    StaleBinding(String),
    #[error("roi must fit inside the display bounds in virtual desktop pixels")]
    InvalidRoi { monitor_id: Option<String>, bounds: Rect },
    #[error(transparent)]
    Desktop(#[from] DesktopError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreTimings {
    pub queued: Duration,
    pub execution: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreResultMsg {
    Executed {
        receipt: Receipt,
        timings: CoreTimings,
    },
    Batch(BatchReceipt),
    Planned {
        observation_id: Option<u64>,
        planned_steps: Option<usize>,
    },
    Failed(String),
    Nack {
        reason: String,
        current_generation: u64,
        current_revision: u64,
    },
}

type CoreReply<T> = oneshot::Sender<Result<T, CoreControlError>>;

enum CoreControl {
    Status(CoreReply<ControlStatus>),
    ValidateSourceObservation(u64, CoreReply<ControlStatus>),
    PublishObservation(
        SessionBoundary,
        Box<crate::desktop::StagedObservation>,
        Option<Rect>,
        CoreReply<Observation>,
    ),
    Coexistence(CoreReply<CoexistencePolicy>),
    SetCoexistence(CoexistencePolicy, CoreReply<CoexistencePolicy>),
    Subscribe(CoreReply<broadcast::Receiver<CoreSessionEvent>>),
    Pause(CoreReply<()>),
    Resume(CoreReply<()>),
    Stop(CoreReply<StopReport>),
    ResetSession(SessionResetReason, CoreReply<SessionResetOutcome>),
    SetExecutionMode(ExecutionMode, CoreReply<()>),
    SetPacing(ActionPacing, CoreReply<()>),
    AcquireGrant(GrantOwner, Option<Duration>, CoreReply<Result<GrantLease, GrantOwner>>),
    ReleaseGrant(GrantId, Option<CoreReply<bool>>),
    AcquireLease {
        holder: ClientIdentity,
        domain: InputDomain,
        ttl: Option<Duration>,
        peer_pid: Option<u32>,
        reply: CoreReply<Result<LeaseToken, GrantOwner>>,
    },
    ReleaseLease {
        lease_id: GrantId,
        holder: ClientIdentity,
        reply: CoreReply<bool>,
    },
    ReconnectMonitor(CoreReply<()>),
    Shutdown(CoreReply<()>),
}

struct ObserveRequest {
    enqueued_boundary: SessionBoundary,
    capture: CaptureRequest,
    roi: Option<Rect>,
    reply: CoreReply<Observation>,
}

struct SubmitActionRequest {
    queued_at: Instant,
    owner: Option<GrantOwner>,
    lease: Option<LeaseToken>,
    envelope: Envelope,
    action: CoreAction,
    reply: CoreReply<CoreResultMsg>,
}

enum CoreRequest {
    Observe(Box<ObserveRequest>),
    SubmitAction(Box<SubmitActionRequest>),
}

/// Handle to the model-free execution owner.
///
/// High-priority controls (`stop`, `pause`, `resume`, `status`, lease lifecycle)
/// use a dedicated channel polled ahead of the bounded action queue. Writable
/// owners always hold a process-level [`DesktopClaim`] for `config.domain`.
#[derive(Clone)]
pub struct CoreControlHandle {
    controls: mpsc::Sender<CoreControl>,
    requests: mpsc::Sender<CoreRequest>,
    desktop: Arc<dyn DesktopBackend>,
    boundary: Arc<Mutex<SessionBoundary>>,
    browser_stop_hub: Arc<BrowserStopHub>,
    monitor_health: watch::Receiver<HotkeyMonitorHealth>,
    service_instance_id: Uuid,
    domain: InputDomain,
}

impl fmt::Debug for CoreControlHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreControlHandle")
            .field("service_instance_id", &self.service_instance_id)
            .field("domain", &self.domain)
            .finish()
    }
}

async fn ask_core<T, M>(sender: &mpsc::Sender<M>, make: impl FnOnce(CoreReply<T>) -> M) -> Result<T, CoreControlError> {
    let (tx, rx) = oneshot::channel();
    sender.send(make(tx)).await.map_err(|_| CoreControlError::Unavailable)?;
    rx.await.map_err(|_| CoreControlError::Unavailable)?
}

fn acquire_domain_claim(config: &CoreControlConfig) -> Result<DesktopClaim, ClaimError> {
    match &config.lock_root {
        Some(root) => DesktopClaim::try_acquire_domain_in(root, &config.domain),
        None => DesktopClaim::try_acquire_domain(&config.domain),
    }
}

impl CoreControlHandle {
    /// Starts a model-free execution owner, acquiring the shared [`InputDomain`]
    /// claim immediately whenever `config.execution_mode < ExecutionMode::DryRun`.
    pub async fn start(config: CoreControlConfig, desktop: Arc<dyn DesktopBackend>) -> Result<Self, CoreControlError> {
        Self::start_with_claim(config, desktop, None).await
    }

    /// Starts a model-free execution owner using a pre-acquired [`DesktopClaim`],
    /// or acquiring one automatically if `existing_claim` is `None` and the
    /// configured mode is writable (`< ExecutionMode::DryRun`).
    pub async fn start_with_claim(
        config: CoreControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        existing_claim: Option<DesktopClaim>,
    ) -> Result<Self, CoreControlError> {
        let claim = if config.execution_mode < ExecutionMode::DryRun {
            match existing_claim {
                Some(claim) => Some(claim),
                None => Some(acquire_domain_claim(&config)?),
            }
        } else {
            existing_claim
        };
        Ok(Self::spawn_owner(config, desktop, claim))
    }

    /// Starts a model-free execution owner without acquiring a startup
    /// [`DesktopClaim`]. Callers (such as `cua-kiki-bridge` embedded mode)
    /// must enforce per-domain [`DesktopClaim`] exclusivity on every lease and
    /// actuation call.
    pub async fn start_deferred_claim(
        config: CoreControlConfig,
        desktop: Arc<dyn DesktopBackend>,
    ) -> Result<Self, CoreControlError> {
        Ok(Self::spawn_owner(config, desktop, None))
    }

    fn spawn_owner(
        config: CoreControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        claim: Option<DesktopClaim>,
    ) -> Self {
        let (controls, control_rx) = mpsc::channel(32);
        let (requests, request_rx) = mpsc::channel(32);
        let service_instance_id = config.service_instance_id;
        let domain = config.domain.clone();
        let owner = CoreOwner::new(config, desktop.clone(), claim);
        let inputs = desktop.events_claiming(owner.tracker.claims());
        let boundary = owner.boundary.clone();
        let browser_stop_hub = owner.browser_stop_hub.clone();
        let monitor_health = owner.monitor_health.subscribe();
        tokio::spawn(owner.run(control_rx, request_rx, inputs));
        Self {
            controls,
            requests,
            desktop,
            boundary,
            browser_stop_hub,
            monitor_health,
            service_instance_id,
            domain,
        }
    }

    pub fn service_instance_id(&self) -> Uuid {
        self.service_instance_id
    }

    pub fn browser_stop_hub(&self) -> Arc<BrowserStopHub> {
        self.browser_stop_hub.clone()
    }

    /// Health of the listener behind the emergency-stop hotkey.
    pub fn monitor_health(&self) -> watch::Receiver<HotkeyMonitorHealth> {
        self.monitor_health.clone()
    }

    pub fn domain(&self) -> &InputDomain {
        &self.domain
    }

    pub fn boundary_snapshot(&self) -> SessionBoundary {
        self.boundary.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub async fn status(&self) -> Result<ControlStatus, CoreControlError> {
        ask_core(&self.controls, CoreControl::Status).await
    }

    pub async fn coexistence_policy(&self) -> Result<CoexistencePolicy, CoreControlError> {
        ask_core(&self.controls, CoreControl::Coexistence).await
    }

    pub async fn set_coexistence_policy(
        &self,
        policy: CoexistencePolicy,
    ) -> Result<CoexistencePolicy, CoreControlError> {
        ask_core(&self.controls, |tx| CoreControl::SetCoexistence(policy, tx)).await
    }

    pub async fn events(&self) -> Result<broadcast::Receiver<CoreSessionEvent>, CoreControlError> {
        ask_core(&self.controls, CoreControl::Subscribe).await
    }

    pub async fn observe(&self, request: CaptureRequest) -> Result<Observation, CoreControlError> {
        self.observe_off_queue(request, None).await
    }

    /// Read-only preview observation that bypasses execution-state blocking and
    /// never mutates `status.observation_id` or valid execution observations.
    pub async fn observe_passive(&self, request: CaptureRequest) -> Result<Observation, CoreControlError> {
        self.desktop.observe_passive(request).await.map_err(Into::into)
    }

    /// Lightweight display topology and pointer query without capturing pixels.
    pub async fn display_topology(&self) -> Result<cua_contract::DisplayTopology, CoreControlError> {
        self.desktop.display_topology().await.map_err(Into::into)
    }

    pub async fn observe_roi(&self, request: CaptureRequest, roi: Rect) -> Result<Observation, CoreControlError> {
        self.observe_off_queue(request, Some(roi)).await
    }

    async fn observe_off_queue(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<Observation, CoreControlError> {
        let enqueued_boundary = self.boundary_snapshot();
        if !self.desktop.supports_staged_observe() {
            return ask_core(&self.requests, |tx| {
                CoreRequest::Observe(Box::new(ObserveRequest {
                    enqueued_boundary,
                    capture: request,
                    roi,
                    reply: tx,
                }))
            })
            .await;
        }
        if core_blocked(enqueued_boundary.state) {
            return Err(CoreControlError::Blocked(enqueued_boundary.state));
        }
        let staged = self.desktop.capture_staged(request).await?;
        if let Some(roi) = roi {
            let bounds = staged.bounds;
            if roi.width == 0
                || roi.height == 0
                || !bounds.contains(roi.x, roi.y)
                || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
                || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
            {
                return Err(CoreControlError::InvalidRoi {
                    monitor_id: staged.monitor_id,
                    bounds,
                });
            }
        }
        let after = self.boundary_snapshot();
        if after.session_id != enqueued_boundary.session_id
            || after.generation_id != enqueued_boundary.generation_id
            || after.execution_epoch != enqueued_boundary.execution_epoch
            || core_blocked(after.state)
        {
            return Err(CoreControlError::Blocked(after.state));
        }
        ask_core(&self.controls, |tx| {
            CoreControl::PublishObservation(enqueued_boundary, Box::new(staged), roi, tx)
        })
        .await
    }

    /// Unified observation view supporting same-frame HD zoom (`source_id`) and
    /// optional bounded accessibility summaries backed by `SharedSourceFramePool`
    /// and `cua-a11y`.
    pub async fn observe_view(
        &self,
        req: ObserveViewRequest,
    ) -> Result<(WireObservationMeta, Vec<u8>), CoreControlError> {
        let map_view_err = |err: ViewBuildError| match err {
            ViewBuildError::Evicted(_) | ViewBuildError::StaleOrUnknown(_) => {
                CoreControlError::StaleBinding(err.to_string())
            }
            ViewBuildError::Invalid(msg) => CoreControlError::InvalidRequest(msg),
            ViewBuildError::Encode(msg) => CoreControlError::Desktop(DesktopError::Backend(msg)),
        };
        if let Some(source_id) = req.source_id {
            let status = ask_core(&self.controls, |tx| {
                CoreControl::ValidateSourceObservation(source_id, tx)
            })
            .await?;
            return build_derived_observation_view(
                &self.desktop,
                &req,
                source_id,
                status.session_id,
                status.generation_id,
                status.execution_epoch,
                status.scene_revision,
            )
            .await
            .map_err(map_view_err);
        }
        if let Some((mw, mh)) = req.capture.max_size
            && (mw == 0 || mh == 0)
        {
            return Err(CoreControlError::InvalidRequest(format!(
                "max_size ({mw}, {mh}) requires positive width and height"
            )));
        }
        let before = self.boundary_snapshot();
        // Capture once at native resolution so the pool retains the source frame
        // and `build_fresh_observation_view` performs the single final resize.
        let mut capture = req.capture.clone();
        capture.max_size = None;
        let a11y_config = super::desktop_ops::effective_a11y_config_for_request(&req);
        let capture_fut = async {
            match req.roi {
                Some(roi) => self.observe_roi(capture, roi).await,
                None => self.observe(capture).await,
            }
        };
        let hint_window_id = req
            .include_accessibility
            .then(|| self.desktop.foreground_window_id_hint())
            .flatten();
        let ax_prefetch_fut = async {
            if let Some(win_id) = hint_window_id.as_deref() {
                Some(
                    self.desktop
                        .accessibility_summary_with_config(Some(win_id), a11y_config)
                        .await,
                )
            } else {
                None
            }
        };
        let (obs_res, prefetched_ax) = tokio::join!(capture_fut, ax_prefetch_fut);
        let obs = obs_res?;
        let status = self.status().await?;
        let built = build_fresh_observation_view_with_prefetched_ax(
            &self.desktop,
            obs,
            &req,
            status.session_id,
            status.generation_id,
            status.execution_epoch,
            status.scene_revision,
            prefetched_ax,
        )
        .await
        .map_err(map_view_err)?;
        let after = self.boundary_snapshot();
        if after.session_id != before.session_id
            || after.generation_id != before.generation_id
            || after.execution_epoch != before.execution_epoch
            || core_blocked(after.state)
        {
            return Err(CoreControlError::Blocked(after.state));
        }
        Ok(built)
    }

    pub async fn acquire_grant(
        &self,
        owner: GrantOwner,
        ttl: Option<Duration>,
    ) -> Result<Result<GrantLease, GrantOwner>, CoreControlError> {
        ask_core(&self.controls, |tx| CoreControl::AcquireGrant(owner, ttl, tx)).await
    }

    pub async fn release_grant(&self, id: GrantId) -> Result<bool, CoreControlError> {
        ask_core(&self.controls, |tx| CoreControl::ReleaseGrant(id, Some(tx))).await
    }

    pub fn try_release_grant(&self, id: GrantId) {
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(msg)) =
            self.controls.try_send(CoreControl::ReleaseGrant(id, None))
        {
            let controls = self.controls.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = controls.send(msg).await;
                });
            }
        }
    }

    pub async fn acquire_lease(
        &self,
        holder: ClientIdentity,
        domain: InputDomain,
        ttl: Option<Duration>,
    ) -> Result<Result<LeaseToken, GrantOwner>, CoreControlError> {
        self.acquire_lease_with_peer_pid(holder, domain, ttl, None).await
    }

    pub(crate) async fn acquire_lease_with_peer_pid(
        &self,
        holder: ClientIdentity,
        domain: InputDomain,
        ttl: Option<Duration>,
        peer_pid: Option<u32>,
    ) -> Result<Result<LeaseToken, GrantOwner>, CoreControlError> {
        ask_core(&self.controls, |tx| CoreControl::AcquireLease {
            holder,
            domain,
            ttl,
            peer_pid,
            reply: tx,
        })
        .await
    }

    pub async fn release_lease(&self, lease_id: GrantId, holder: ClientIdentity) -> Result<bool, CoreControlError> {
        ask_core(&self.controls, |tx| CoreControl::ReleaseLease {
            lease_id,
            holder,
            reply: tx,
        })
        .await
    }

    pub async fn submit_action(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        action: CoreAction,
    ) -> Result<CoreResultMsg, CoreControlError> {
        if matches!(action, CoreAction::Stop) {
            self.stop().await?;
            let status = self.status().await?;
            let now = Instant::now();
            return Ok(CoreResultMsg::Executed {
                receipt: Receipt {
                    observation_id: status.observation_id.unwrap_or_default(),
                    started_at: now,
                    completed_at: now,
                },
                timings: CoreTimings {
                    queued: Duration::ZERO,
                    execution: Duration::ZERO,
                },
            });
        }
        let queued_at = Instant::now();
        ask_core(&self.requests, |tx| {
            CoreRequest::SubmitAction(Box::new(SubmitActionRequest {
                queued_at,
                owner,
                lease: None,
                envelope,
                action,
                reply: tx,
            }))
        })
        .await
    }

    pub async fn submit_with_lease(
        &self,
        lease: LeaseToken,
        envelope: Envelope,
        action: CoreAction,
    ) -> Result<CoreResultMsg, CoreControlError> {
        if matches!(action, CoreAction::Stop) {
            self.stop().await?;
            let status = self.status().await?;
            let now = Instant::now();
            return Ok(CoreResultMsg::Executed {
                receipt: Receipt {
                    observation_id: status.observation_id.unwrap_or_default(),
                    started_at: now,
                    completed_at: now,
                },
                timings: CoreTimings {
                    queued: Duration::ZERO,
                    execution: Duration::ZERO,
                },
            });
        }
        let queued_at = Instant::now();
        ask_core(&self.requests, |tx| {
            CoreRequest::SubmitAction(Box::new(SubmitActionRequest {
                queued_at,
                owner: None,
                lease: Some(lease),
                envelope,
                action,
                reply: tx,
            }))
        })
        .await
    }

    /// Stops immediately, returning a detailed [`StopReport`] separating latch
    /// epoch, applied prefix count, and cleanup confirmation status.
    pub async fn stop_with_report(&self) -> Result<StopReport, CoreControlError> {
        ask_core(&self.controls, CoreControl::Stop).await
    }

    /// Stops immediately; returns `Err(CoreControlError::CleanupPending(report))`
    /// if the latch succeeded but releasing held desktop inputs failed.
    pub async fn stop(&self) -> Result<(), CoreControlError> {
        let report = self.stop_with_report().await?;
        if report.cleanup_confirmed {
            Ok(())
        } else {
            Err(CoreControlError::CleanupPending(report))
        }
    }

    pub async fn pause(&self) -> Result<(), CoreControlError> {
        ask_core(&self.controls, CoreControl::Pause).await
    }

    pub async fn resume(&self) -> Result<(), CoreControlError> {
        ask_core(&self.controls, CoreControl::Resume).await
    }

    pub async fn reset_session(&self, reason: SessionResetReason) -> Result<SessionResetOutcome, CoreControlError> {
        ask_core(&self.controls, |tx| CoreControl::ResetSession(reason, tx)).await
    }

    pub async fn set_execution_mode(&self, mode: ExecutionMode) -> Result<(), CoreControlError> {
        ask_core(&self.controls, |tx| CoreControl::SetExecutionMode(mode, tx)).await
    }

    pub async fn set_pacing(&self, pacing: ActionPacing) -> Result<(), CoreControlError> {
        ask_core(&self.controls, |tx| CoreControl::SetPacing(pacing, tx)).await
    }

    pub async fn reconnect_monitor(&self) -> Result<(), CoreControlError> {
        ask_core(&self.controls, CoreControl::ReconnectMonitor).await
    }

    /// Terminates the owner task and releases its process-level [`DesktopClaim`].
    pub async fn shutdown(&self) -> Result<(), CoreControlError> {
        ask_core(&self.controls, CoreControl::Shutdown).await
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MonitorHealth {
    Healthy,
    Failed,
    AwaitingPhysicalInput,
}

enum ReplySlot {
    Observe(Arc<Mutex<Option<CoreReply<Observation>>>>),
    Submit(Arc<Mutex<Option<CoreReply<CoreResultMsg>>>>),
}

impl ReplySlot {
    fn fail_if_pending(&self, err: CoreControlError) {
        match self {
            Self::Observe(slot) => {
                if let Some(tx) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = tx.send(Err(err));
                }
            }
            Self::Submit(slot) => {
                if let Some(tx) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = tx.send(Err(err));
                }
            }
        }
    }
}

struct ActiveJob {
    id: u64,
    lease_id: Option<GrantId>,
    cancel: CancellationToken,
    applied_prefix: Arc<AtomicUsize>,
    in_flight_applying: Arc<AtomicBool>,
    reply: ReplySlot,
}

enum JobDone {
    Observed {
        job_id: u64,
        session_id: String,
        generation_id: u64,
        result: Result<Observation, CoreControlError>,
        reply: Arc<Mutex<Option<CoreReply<Observation>>>>,
    },
    Submitted {
        job_id: u64,
        session_id: String,
        generation_id: u64,
        dedup_key: Option<String>,
        holder: Option<ClientIdentity>,
        lease_id: Option<GrantId>,
        fingerprint: u64,
        seq: u64,
        obs: Option<Observation>,
        result: Result<CoreResultMsg, CoreControlError>,
        reply: Arc<Mutex<Option<CoreReply<CoreResultMsg>>>>,
        ephemeral_grant: Option<GrantId>,
    },
    CleanupFinished {
        seq: u64,
        result: Result<(), String>,
    },
}

fn map_lease_error(err: LeaseError, state: SessionState) -> CoreControlError {
    match err {
        LeaseError::Blocked => CoreControlError::Blocked(state),
        LeaseError::Busy(owner) => CoreControlError::Busy(owner),
        other => CoreControlError::LeaseRejected {
            code: other.code(),
            message: other.to_string(),
        },
    }
}

struct CoreOwner {
    config: CoreControlConfig,
    live_coexistence: Arc<Mutex<CoexistencePolicy>>,
    desktop: Arc<dyn DesktopBackend>,
    claim: Option<DesktopClaim>,
    authority: Arc<Mutex<Authority>>,
    boundary: Arc<Mutex<SessionBoundary>>,
    browser_stop_hub: Arc<BrowserStopHub>,
    tracker: PhysicalInputTracker,
    monitor: MonitorHealth,
    supervisor: MonitorSupervisor,
    monitor_health: watch::Sender<HotkeyMonitorHealth>,
    status: ControlStatus,
    events: broadcast::Sender<CoreSessionEvent>,
    last: Option<Observation>,
    valid_observations: HashSet<u64>,
    idempotency: IdempotencyLedger<CoreResultMsg>,
    token: CancellationToken,
    next_job_id: u64,
    active_job: Option<ActiveJob>,
    cleanup_pending: bool,
    cleanup_in_flight: bool,
    cleanup_seq: u64,
    last_cleanup_error: Option<String>,
    job_done_tx: mpsc::UnboundedSender<JobDone>,
    job_done_rx: Option<mpsc::UnboundedReceiver<JobDone>>,
}

fn core_blocked(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Paused | SessionState::Terminated | SessionState::Editing | SessionState::Reviewing
    )
}

impl CoreOwner {
    fn new(config: CoreControlConfig, desktop: Arc<dyn DesktopBackend>, claim: Option<DesktopClaim>) -> Self {
        let events = broadcast::channel(256).0;
        let authority = Arc::new(Mutex::new(Authority::with_scope(
            config.service_instance_id,
            config.domain.clone(),
        )));
        let session_id = Uuid::new_v4().to_string();
        let status = ControlStatus {
            state: SessionState::Ready,
            session_id: session_id.clone(),
            generation_id: 1,
            scene_revision: 0,
            observation_id: None,
            next_seq: 1,
            review_id: None,
            execution_epoch: ExecutionEpoch(1),
            grant_owner: None,
        };
        let boundary = Arc::new(Mutex::new(SessionBoundary {
            session_id,
            generation_id: 1,
            execution_epoch: ExecutionEpoch(1),
            state: SessionState::Ready,
        }));
        let live_coexistence = Arc::new(Mutex::new(config.coexistence));
        let browser_stop_hub = BrowserStopHub::new(config.coexistence);
        let (job_done_tx, job_done_rx) = mpsc::unbounded_channel();
        Self {
            config,
            live_coexistence,
            desktop,
            claim,
            authority,
            boundary,
            browser_stop_hub,
            tracker: PhysicalInputTracker::default(),
            monitor: MonitorHealth::Healthy,
            supervisor: MonitorSupervisor::default(),
            monitor_health: watch::channel(HotkeyMonitorHealth::default()).0,
            status,
            events,
            last: None,
            valid_observations: HashSet::new(),
            idempotency: IdempotencyLedger::default(),
            token: CancellationToken::new(),
            next_job_id: 0,
            active_job: None,
            cleanup_pending: false,
            cleanup_in_flight: false,
            cleanup_seq: 0,
            last_cleanup_error: None,
            job_done_tx,
            job_done_rx: Some(job_done_rx),
        }
    }

    fn resubscribe_inputs(
        &mut self,
        inputs: &mut futures::stream::BoxStream<'static, Result<crate::desktop::InputEvent, DesktopError>>,
    ) {
        *inputs = self.desktop.events_claiming(self.tracker.claims());
        self.supervisor.resubscribed();
        self.monitor = if requires_physical_monitor(&self.config.coexistence) {
            MonitorHealth::AwaitingPhysicalInput
        } else {
            MonitorHealth::Healthy
        };
    }

    fn sync_boundary(&self) {
        let epoch = self.authority.lock().unwrap_or_else(|e| e.into_inner()).epoch();
        let mut boundary = self.boundary.lock().unwrap_or_else(|e| e.into_inner());
        boundary.session_id.clone_from(&self.status.session_id);
        boundary.generation_id = self.status.generation_id;
        boundary.execution_epoch = epoch;
        boundary.state = self.status.state;
    }

    fn clear_generation_state(&mut self) {
        self.last = None;
        self.status.observation_id = None;
        self.valid_observations.clear();
        self.idempotency.clear();
    }

    fn record_completed_command(
        &mut self,
        key: String,
        holder: Option<ClientIdentity>,
        lease_id: Option<GrantId>,
        fingerprint: u64,
        seq: u64,
        msg: CoreResultMsg,
    ) {
        self.idempotency
            .record(key, holder, lease_id, fingerprint, seq, msg);
    }

    fn status_snapshot(&mut self) -> ControlStatus {
        let now = std::time::Instant::now();
        let mut auth = self.authority.lock().unwrap_or_else(|e| e.into_inner());
        self.status.execution_epoch = auth.epoch();
        self.status.grant_owner = auth.owner(now);
        self.status.clone()
    }

    fn require_monitor_if_needed(&self) -> Result<(), CoreControlError> {
        if !requires_physical_monitor(&self.config.coexistence) {
            return Ok(());
        }
        let acting =
            self.config.execution_mode <= ExecutionMode::StepConfirm && self.desktop.capabilities().input_injection;
        let caps = self.desktop.capabilities();
        let intervention_ok = caps.physical_input_monitoring && caps.intervention.is_some();
        if self.monitor != MonitorHealth::Healthy || (acting && !intervention_ok) {
            return Err(DesktopError::Unavailable("Physical input monitor unavailable".into()).into());
        }
        Ok(())
    }

    fn validate_lease(&self, presented: &LeaseToken, now: std::time::Instant) -> Result<(), CoreControlError> {
        self.authority
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .permits_lease(presented, now)
            .map_err(|err| map_lease_error(err, self.status.state))
    }

    /// Rejection returned while input cleanup from a stop, pause, revocation,
    /// or dead-holder reclaim has not been confirmed yet.
    fn cleanup_pending_error(&self) -> CoreControlError {
        let epoch = self.authority.lock().unwrap_or_else(|e| e.into_inner()).epoch();
        CoreControlError::CleanupPending(StopReport {
            latched_epoch: epoch,
            applied_prefix: 0,
            in_flight_unknown: self.cleanup_in_flight,
            cleanup_confirmed: false,
            cleanup_error: self.last_cleanup_error.clone(),
        })
    }

    /// Attempts input cleanup with a bounded wait so a synchronous platform
    /// call holding the backend input ledger can never stall `Stop` or `Status`.
    /// When the wait times out, cleanup continues in the background and clears
    /// `cleanup_pending` once it finishes.
    async fn request_bounded_cleanup(&mut self) -> Result<(), String> {
        self.cleanup_seq = self.cleanup_seq.saturating_add(1);
        let seq = self.cleanup_seq;
        let desktop = self.desktop.clone();
        let done_tx = self.job_done_tx.clone();
        let (fast_tx, fast_rx) = oneshot::channel();
        tokio::spawn(async move {
            let outcome = desktop.release_all_inputs().await.map_err(|e| e.to_string());
            let _ = fast_tx.send(outcome.clone());
            let _ = done_tx.send(JobDone::CleanupFinished { seq, result: outcome });
        });
        match tokio::time::timeout(STOP_CLEANUP_WAIT, fast_rx).await {
            Ok(Ok(Ok(()))) => {
                self.cleanup_pending = false;
                self.cleanup_in_flight = false;
                self.last_cleanup_error = None;
                Ok(())
            }
            Ok(Ok(Err(message))) => {
                self.cleanup_pending = true;
                self.cleanup_in_flight = false;
                self.last_cleanup_error = Some(message.clone());
                Err(message)
            }
            Ok(Err(_)) => {
                let message = "Input cleanup task aborted".to_owned();
                self.cleanup_pending = true;
                self.cleanup_in_flight = false;
                self.last_cleanup_error = Some(message.clone());
                Err(message)
            }
            Err(_) => {
                let message = "Input cleanup still pending behind active synchronous desktop call".to_owned();
                self.cleanup_pending = true;
                self.cleanup_in_flight = true;
                self.last_cleanup_error = Some(message.clone());
                Err(message)
            }
        }
    }

    async fn expire_due_lease(&mut self, now: std::time::Instant) {
        let expired = self
            .authority
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expire_lease_if_due(now);
        let expiry_cleaned = if let Some(lease_id) = expired {
            self.cancel_in_flight_for_lease(
                lease_id,
                CoreControlError::LeaseRejected {
                    code: IpcErrorCode::LeaseExpired,
                    message: "Execution lease has expired".into(),
                },
            )
            .await
        } else {
            false
        };
        self.reclaim_dead_holder_lease(now, expiry_cleaned).await;
    }

    /// Lazily reclaims a lease whose recorded OS holder process exited, then
    /// cancels its in-flight job and releases residual held inputs. Any
    /// unconfirmed cleanup keeps `cleanup_pending` set so no new lease can take
    /// over before cleanup completes. An already-expired lease record is retained
    /// for `LeaseExpired` semantics and only releases residual held inputs.
    async fn reclaim_dead_holder_lease(&mut self, now: std::time::Instant, expiry_cleaned: bool) {
        if matches!(
            self.status.state,
            SessionState::Terminated | SessionState::Paused | SessionState::Editing
        ) {
            return;
        }
        let Some(reclaimed) = self
            .authority
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reclaim_dead_holder_lease(now)
        else {
            return;
        };
        match reclaimed {
            DeadHolderReclaim::Active(dead_id) => {
                tracing::info!(?dead_id, "Reclaimed E1 lease after holder process exited");
                let _ = self.interrupt_with_report(SessionState::Ready).await;
            }
            DeadHolderReclaim::Expired(dead_id) => {
                tracing::info!(?dead_id, "Releasing held inputs of expired lease after holder process exited");
                if !expiry_cleaned
                    && let Err(error) = self.request_bounded_cleanup().await
                {
                    tracing::warn!(?dead_id, %error, "Expired dead-holder cleanup not yet confirmed");
                }
            }
        }
    }

    async fn interrupt_with_report(&mut self, target_state: SessionState) -> StopReport {
        // Phase 1: Immediate atomic latch before awaiting any desktop I/O.
        // Only explicit emergency Stop (`Terminated`) latches the host-wide stop hub;
        // soft yield (`Paused`) or `Editing` only cancels active tasks without E-stop latch.
        let latches_stop = matches!(target_state, SessionState::Terminated);
        let revokes_authority = matches!(
            target_state,
            SessionState::Paused | SessionState::Terminated | SessionState::Editing
        );
        let latched_epoch = {
            let mut auth = self.authority.lock().unwrap_or_else(|e| e.into_inner());
            if revokes_authority {
                auth.revoke()
            } else {
                auth.epoch()
            }
        };
        if latches_stop {
            self.browser_stop_hub.latch_stop(latched_epoch);
        } else {
            self.browser_stop_hub.cancel_all_active();
        }
        self.status.generation_id = self.status.generation_id.saturating_add(1);
        self.status.execution_epoch = latched_epoch;
        std::mem::take(&mut self.token).cancel();
        self.status.state = target_state;
        self.clear_generation_state();
        self.sync_boundary();

        let (applied_prefix, in_flight_unknown) = if let Some(job) = self.active_job.take() {
            job.cancel.cancel();
            let prefix = job.applied_prefix.load(Ordering::Acquire);
            let unknown = job.in_flight_applying.load(Ordering::Acquire);
            job.reply.fail_if_pending(CoreControlError::Blocked(target_state));
            (prefix, unknown)
        } else {
            (0, false)
        };
        let _ = self.events.send(CoreSessionEvent::State(target_state));

        // Phase 2: Bounded input release so Stop reports latch state immediately
        // even if a synchronous backend call still holds the input ledger lock.
        match self.request_bounded_cleanup().await {
            Ok(()) => StopReport {
                latched_epoch,
                applied_prefix,
                in_flight_unknown,
                cleanup_confirmed: true,
                cleanup_error: None,
            },
            Err(message) => StopReport {
                latched_epoch,
                applied_prefix,
                in_flight_unknown,
                cleanup_confirmed: false,
                cleanup_error: Some(message),
            },
        }
    }

    /// Cancels an in-flight job bound to `lease_id` (if any) and requests
    /// bounded held-input cleanup. Returns whether a matching job was found.
    async fn cancel_in_flight_for_lease(&mut self, lease_id: GrantId, err: CoreControlError) -> bool {
        let matches_active = self
            .active_job
            .as_ref()
            .is_some_and(|job| job.lease_id == Some(lease_id));
        if !matches_active {
            return false;
        }
        if let Some(job) = self.active_job.take() {
            job.cancel.cancel();
            job.reply.fail_if_pending(err);
        }
        if self.status.state == SessionState::Running {
            self.status.state = SessionState::Ready;
            self.sync_boundary();
        }
        let _ = self.request_bounded_cleanup().await;
        true
    }

    async fn run(
        mut self,
        mut controls: mpsc::Receiver<CoreControl>,
        mut requests: mpsc::Receiver<CoreRequest>,
        mut inputs: futures::stream::BoxStream<'static, Result<crate::desktop::InputEvent, DesktopError>>,
    ) {
        let mut job_done_rx = self.job_done_rx.take().unwrap_or_else(|| mpsc::unbounded_channel().1);
        let mut last_state = self.status.state;
        loop {
            if last_state != self.status.state {
                last_state = self.status.state;
                self.sync_boundary();
                let _ = self.events.send(CoreSessionEvent::State(last_state));
            }
            let can_request = self.active_job.is_none();
            let monitor_wakeup = self.supervisor.wakeup();
            self.monitor_health.send_if_modified(|health| {
                let changed = health != self.supervisor.health();
                if changed {
                    health.clone_from(self.supervisor.health());
                }
                changed
            });
            let lease_deadline = self
                .authority
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_lease_deadline();

            tokio::select! {
                biased;
                // High-priority control lane ALWAYS preempts queued desktop requests.
                ctrl = controls.recv() => match ctrl {
                    Some(CoreControl::Shutdown(reply)) => {
                        let _ = self.interrupt_with_report(SessionState::Terminated).await;
                        self.claim = None;
                        let _ = reply.send(Ok(()));
                        return;
                    }
                    Some(ctrl) => self.handle_control(ctrl, &mut inputs).await,
                    None => break,
                },
                // Active lease TTL expiry revokes any in-flight job immediately.
                _ = async {
                    if let Some((_, deadline)) = lease_deadline {
                        tokio::time::sleep_until(Instant::from_std(deadline)).await;
                    }
                }, if lease_deadline.is_some() => {
                    self.expire_due_lease(std::time::Instant::now()).await;
                },
                _ = tokio::time::sleep_until(monitor_wakeup.unwrap_or_else(Instant::now)), if monitor_wakeup.is_some() => {
                    if self.supervisor.due() {
                        self.resubscribe_inputs(&mut inputs);
                    }
                },
                input = inputs.next(), if self.monitor != MonitorHealth::Failed => match input {
                    Some(Ok(event)) => {
                        self.supervisor.delivered();
                        if self.monitor == MonitorHealth::AwaitingPhysicalInput
                            && event.source == InputSource::Physical
                        {
                            self.monitor = MonitorHealth::Healthy;
                        }
                        let has_owner = self
                            .authority
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .current_owner()
                            .is_some();
                        let running = self.status.state == SessionState::Running
                            || (matches!(self.status.state, SessionState::Ready | SessionState::Listening)
                                && has_owner)
                            || self.active_job.is_some();
                        match self.tracker.evaluate(
                            &self.config.coexistence,
                            &event,
                            self.status.state,
                            running,
                            self.active_job.is_none(),
                            false,
                        ) {
                            PhysicalInputAction::Ignore | PhysicalInputAction::ConfirmReview => {}
                            PhysicalInputAction::Pause => {
                                let _ = self.interrupt_with_report(SessionState::Paused).await;
                            }
                            PhysicalInputAction::Stop => {
                                let _ = self.interrupt_with_report(SessionState::Terminated).await;
                            }
                        }
                    }
                    failure => {
                        self.monitor = MonitorHealth::Failed;
                        let error = failure.as_ref().and_then(|item| item.as_ref().err());
                        self.supervisor.failed(self.desktop.as_ref(), error);
                        self.tracker.reset_after_gap();
                        if should_pause_on_monitor_failure(&self.config.coexistence) {
                            let reason = failure
                                .and_then(Result::err)
                                .map_or_else(|| "disconnected".into(), |e| e.to_string());
                            let _ = self.events.send(CoreSessionEvent::Error(format!(
                                "Physical input monitor unavailable: {reason}"
                            )));
                            let _ = self.interrupt_with_report(SessionState::Paused).await;
                        }
                    }
                },
                Some(done) = job_done_rx.recv() => {
                    self.handle_job_done(done);
                },
                req = requests.recv(), if can_request => match req {
                    Some(req) => self.handle_request(req).await,
                    None => break,
                },
            }
        }
        let _ = self.interrupt_with_report(SessionState::Terminated).await;
        self.claim = None;
    }

    fn handle_job_done(&mut self, done: JobDone) {
        match done {
            JobDone::Observed {
                job_id,
                session_id,
                generation_id,
                result,
                reply,
            } => {
                if self.active_job.as_ref().is_some_and(|job| job.id == job_id) {
                    self.active_job = None;
                }
                let same_boundary = session_id == self.status.session_id
                    && generation_id == self.status.generation_id
                    && !core_blocked(self.status.state);
                let final_result = if !same_boundary {
                    Err(CoreControlError::Desktop(DesktopError::Cancelled))
                } else {
                    if let Ok(frame) = &result {
                        self.status.observation_id = Some(frame.observation_id);
                        self.valid_observations.insert(frame.observation_id);
                        if let Some(pool) = self.desktop.source_frame_pool() {
                            let _ = pool.set_scene_revision(frame.observation_id, self.status.scene_revision);
                        }
                        self.last = Some(frame.clone());
                    }
                    result
                };
                if let Some(tx) = reply.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = tx.send(final_result);
                }
            }
            JobDone::Submitted {
                job_id,
                session_id,
                generation_id,
                dedup_key,
                holder,
                lease_id,
                fingerprint,
                seq,
                obs,
                result,
                reply,
                ephemeral_grant,
            } => {
                if self.active_job.as_ref().is_some_and(|job| job.id == job_id) {
                    self.active_job = None;
                }
                if let Some(id) = ephemeral_grant {
                    self.authority.lock().unwrap_or_else(|e| e.into_inner()).release(id);
                }
                let same_boundary = session_id == self.status.session_id && generation_id == self.status.generation_id;
                if same_boundary {
                    if let Some(obs) = obs {
                        self.status.observation_id = Some(obs.observation_id);
                        self.valid_observations.insert(obs.observation_id);
                        self.last = Some(obs);
                    }
                    if let Ok(ref msg) = result {
                        let recordable = match msg {
                            CoreResultMsg::Executed { .. } | CoreResultMsg::Planned { .. } => true,
                            CoreResultMsg::Batch(receipt) => should_record_batch_idempotency(receipt),
                            CoreResultMsg::Failed(_) | CoreResultMsg::Nack { .. } => false,
                        };
                        if recordable {
                            self.status.next_seq = self.status.next_seq.saturating_add(1);
                            if let Some(key) = dedup_key {
                                self.record_completed_command(key, holder, lease_id, fingerprint, seq, msg.clone());
                            }
                        }
                    }
                    if self.status.state == SessionState::Running {
                        self.status.state = SessionState::Ready;
                        self.sync_boundary();
                    }
                }
                if let Some(tx) = reply.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = tx.send(if same_boundary {
                        result
                    } else {
                        Err(CoreControlError::Blocked(self.status.state))
                    });
                }
            }
            JobDone::CleanupFinished { seq, result } => {
                if seq == self.cleanup_seq {
                    self.cleanup_in_flight = false;
                    match result {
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
            }
        }
    }

    async fn handle_control(
        &mut self,
        ctrl: CoreControl,
        inputs: &mut futures::stream::BoxStream<'static, Result<crate::desktop::InputEvent, DesktopError>>,
    ) {
        match ctrl {
            CoreControl::Status(reply) => {
                self.expire_due_lease(std::time::Instant::now()).await;
                let status = self.status_snapshot();
                let _ = reply.send(Ok(status));
            }
            CoreControl::ValidateSourceObservation(source_id, reply) => {
                self.expire_due_lease(std::time::Instant::now()).await;
                let res = if core_blocked(self.status.state) {
                    Err(CoreControlError::Blocked(self.status.state))
                } else if !self.valid_observations.contains(&source_id) {
                    Err(CoreControlError::StaleBinding(format!(
                        "Source observation {source_id} is not valid in the active session"
                    )))
                } else {
                    Ok(self.status_snapshot())
                };
                let _ = reply.send(res);
            }
            CoreControl::PublishObservation(enqueued_boundary, staged, roi, reply) => {
                let current_epoch = self.authority.lock().unwrap_or_else(|e| e.into_inner()).epoch();
                let same_boundary = enqueued_boundary.session_id == self.status.session_id
                    && enqueued_boundary.generation_id == self.status.generation_id
                    && enqueued_boundary.execution_epoch == current_epoch
                    && !core_blocked(self.status.state);
                if !same_boundary {
                    // Stop / pause / reset intervened between capture and publish:
                    // drop staged frame without touching pool or history.
                    let _ = reply.send(Err(CoreControlError::Blocked(self.status.state)));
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
                        let _ = reply.send(Err(CoreControlError::InvalidRoi {
                            monitor_id: staged.monitor_id,
                            bounds,
                        }));
                        return;
                    }
                }
                match self.desktop.commit_staged(*staged) {
                    Ok(frame) => {
                        self.status.observation_id = Some(frame.observation_id);
                        self.valid_observations.insert(frame.observation_id);
                        if let Some(pool) = self.desktop.source_frame_pool() {
                            let _ = pool.set_scene_revision(frame.observation_id, self.status.scene_revision);
                        }
                        self.last = Some(frame.clone());
                        let _ = reply.send(Ok(frame));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err.into()));
                    }
                }
            }
            CoreControl::Coexistence(reply) => {
                let _ = reply.send(Ok(self.config.coexistence));
            }
            CoreControl::SetCoexistence(policy, reply) => {
                self.config.coexistence = policy;
                *self.live_coexistence.lock().unwrap_or_else(|e| e.into_inner()) = policy;
                self.browser_stop_hub.set_coexistence(policy);
                let _ = reply.send(Ok(self.config.coexistence));
            }
            CoreControl::Subscribe(reply) => {
                let _ = reply.send(Ok(self.events.subscribe()));
            }
            CoreControl::Stop(reply) => {
                let report = self.interrupt_with_report(SessionState::Terminated).await;
                let _ = reply.send(Ok(report));
            }
            CoreControl::Pause(reply) => {
                let res = if self.status.state == SessionState::Terminated {
                    Err(CoreControlError::Blocked(SessionState::Terminated))
                } else {
                    let report = self.interrupt_with_report(SessionState::Paused).await;
                    if report.cleanup_confirmed {
                        Ok(())
                    } else {
                        Err(CoreControlError::CleanupPending(report))
                    }
                };
                let _ = reply.send(res);
            }
            CoreControl::Resume(reply) => {
                let res = if let Err(err) = self.require_monitor_if_needed() {
                    Err(err)
                } else if self.status.state == SessionState::Reviewing {
                    Err(CoreControlError::Blocked(SessionState::Reviewing))
                } else if self.cleanup_pending {
                    if self.cleanup_in_flight {
                        Err(self.cleanup_pending_error())
                    } else {
                        match self.request_bounded_cleanup().await {
                            Ok(()) => {
                                if matches!(
                                    self.status.state,
                                    SessionState::Terminated | SessionState::Paused | SessionState::Editing
                                ) {
                                    let epoch = {
                                        let mut auth = self.authority.lock().unwrap_or_else(|e| e.into_inner());
                                        auth.reactivate();
                                        auth.epoch()
                                    };
                                    self.browser_stop_hub.clear_stop(epoch);
                                    self.status.state = SessionState::Ready;
                                    self.sync_boundary();
                                }
                                Ok(())
                            }
                            Err(_) => Err(self.cleanup_pending_error()),
                        }
                    }
                } else {
                    if matches!(
                        self.status.state,
                        SessionState::Terminated | SessionState::Paused | SessionState::Editing
                    ) {
                        let epoch = {
                            let mut auth = self.authority.lock().unwrap_or_else(|e| e.into_inner());
                            auth.reactivate();
                            auth.epoch()
                        };
                        self.browser_stop_hub.clear_stop(epoch);
                        self.status.state = SessionState::Ready;
                        self.sync_boundary();
                    }
                    Ok(())
                };
                let _ = reply.send(res);
            }
            CoreControl::ResetSession(reason, reply) => {
                let next_state = match self.status.state {
                    SessionState::Paused | SessionState::Terminated | SessionState::Editing => self.status.state,
                    _ if self.monitor != MonitorHealth::Healthy
                        && should_pause_on_monitor_failure(&self.config.coexistence) =>
                    {
                        SessionState::Paused
                    }
                    _ => SessionState::Ready,
                };
                let report = self.interrupt_with_report(next_state).await;
                self.status.session_id = Uuid::new_v4().to_string();
                self.clear_generation_state();
                self.sync_boundary();
                let res = if report.cleanup_confirmed {
                    Ok(SessionResetOutcome::Reset {
                        session_id: self.status.session_id.clone(),
                        reason,
                    })
                } else {
                    Err(CoreControlError::CleanupPending(report))
                };
                let _ = reply.send(res);
            }
            CoreControl::SetExecutionMode(mode, reply) => {
                let entering_writable =
                    self.config.execution_mode >= ExecutionMode::DryRun && mode < ExecutionMode::DryRun;
                if entering_writable && self.claim.is_none() {
                    match acquire_domain_claim(&self.config) {
                        Ok(claim) => self.claim = Some(claim),
                        Err(err) => {
                            let _ = reply.send(Err(CoreControlError::Claim(err)));
                            return;
                        }
                    }
                }
                let stricter = mode.is_stricter_than(self.config.execution_mode);
                self.config.execution_mode = mode;
                if mode >= ExecutionMode::DryRun {
                    self.claim = None;
                }
                let res = if stricter && matches!(self.status.state, SessionState::Running | SessionState::Reviewing) {
                    let report = self.interrupt_with_report(SessionState::Paused).await;
                    if report.cleanup_confirmed {
                        Ok(())
                    } else {
                        Err(CoreControlError::CleanupPending(report))
                    }
                } else {
                    Ok(())
                };
                let _ = reply.send(res);
            }
            CoreControl::SetPacing(pacing, reply) => {
                self.config.pacing = pacing;
                let _ = reply.send(Ok(()));
            }
            CoreControl::AcquireGrant(owner, ttl, reply) => {
                let now = std::time::Instant::now();
                self.expire_due_lease(now).await;
                if self.cleanup_pending {
                    let _ = reply.send(Err(self.cleanup_pending_error()));
                    return;
                }
                let res = {
                    let mut auth = self.authority.lock().unwrap_or_else(|e| e.into_inner());
                    if !auth.is_active() {
                        Err(CoreControlError::Blocked(self.status.state))
                    } else {
                        self.require_monitor_if_needed().map(|()| auth.acquire(owner, ttl, now))
                    }
                };
                let _ = reply.send(res);
            }
            CoreControl::ReleaseGrant(id, reply) => {
                let released = self.authority.lock().unwrap_or_else(|e| e.into_inner()).release(id);
                if released {
                    let _ = self
                        .cancel_in_flight_for_lease(
                            id,
                            CoreControlError::LeaseRejected {
                                code: IpcErrorCode::LeaseInvalid,
                                message: "Execution grant released while in flight".into(),
                            },
                        )
                        .await;
                }
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(released));
                }
            }
            CoreControl::AcquireLease {
                holder,
                domain,
                ttl,
                peer_pid,
                reply,
            } => {
                let now = std::time::Instant::now();
                self.expire_due_lease(now).await;
                if self.cleanup_pending {
                    let _ = reply.send(Err(self.cleanup_pending_error()));
                    return;
                }
                if let Err(err) = self.require_monitor_if_needed() {
                    let _ = reply.send(Err(err));
                    return;
                }
                let outcome = self
                    .authority
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .acquire_lease_with_peer_pid(holder, &domain, ttl, now, peer_pid);
                match outcome {
                    Ok(token) => {
                        let _ = reply.send(Ok(Ok(token)));
                    }
                    Err(LeaseError::Busy(owner)) => {
                        let _ = reply.send(Ok(Err(owner)));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(map_lease_error(err, self.status.state)));
                    }
                }
            }
            CoreControl::ReleaseLease {
                lease_id,
                holder,
                reply,
            } => {
                let now = std::time::Instant::now();
                self.expire_due_lease(now).await;
                let res = self
                    .authority
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .release_lease(lease_id, &holder, now)
                    .map_err(|err| map_lease_error(err, self.status.state));
                if matches!(res, Ok(true)) {
                    let _ = self
                        .cancel_in_flight_for_lease(
                            lease_id,
                            CoreControlError::LeaseRejected {
                                code: IpcErrorCode::LeaseInvalid,
                                message: "Execution lease released while in flight".into(),
                            },
                        )
                        .await;
                }
                let _ = reply.send(res);
            }
            CoreControl::ReconnectMonitor(reply) => {
                if self.monitor == MonitorHealth::Failed {
                    self.resubscribe_inputs(inputs);
                }
                let _ = reply.send(Ok(()));
            }
            CoreControl::Shutdown(_) => {}
        }
    }

    async fn handle_request(&mut self, request: CoreRequest) {
        match request {
            CoreRequest::Observe(req) => {
                let ObserveRequest {
                    enqueued_boundary,
                    capture,
                    roi,
                    reply,
                } = *req;
                let current = self.boundary.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if enqueued_boundary.session_id != current.session_id
                    || enqueued_boundary.generation_id != current.generation_id
                    || enqueued_boundary.execution_epoch != current.execution_epoch
                {
                    let _ = reply.send(Err(CoreControlError::Desktop(DesktopError::Cancelled)));
                    return;
                }
                if core_blocked(self.status.state) {
                    let _ = reply.send(Err(CoreControlError::Blocked(self.status.state)));
                    return;
                }
                self.next_job_id = self.next_job_id.saturating_add(1);
                let job_id = self.next_job_id;
                let session_id = self.status.session_id.clone();
                let generation_id = self.status.generation_id;
                let desktop = self.desktop.clone();
                let cancel = self.token.child_token();
                let reply_slot = Arc::new(Mutex::new(Some(reply)));
                let applied_prefix = Arc::new(AtomicUsize::new(0));
                let in_flight_applying = Arc::new(AtomicBool::new(false));
                let done_tx = self.job_done_tx.clone();

                self.active_job = Some(ActiveJob {
                    id: job_id,
                    lease_id: None,
                    cancel: cancel.clone(),
                    applied_prefix,
                    in_flight_applying,
                    reply: ReplySlot::Observe(reply_slot.clone()),
                });

                tokio::spawn(async move {
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(DesktopError::Cancelled.into()),
                        res = desktop.observe(capture) => match res {
                            Ok(frame) => {
                                if cancel.is_cancelled() {
                                    Err(DesktopError::Cancelled.into())
                                } else {
                                    let bounds = frame.bounds;
                                    if let Some(roi) = roi
                                        && (roi.width == 0
                                            || roi.height == 0
                                            || !bounds.contains(roi.x, roi.y)
                                            || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
                                            || roi.height > bounds.height - roi.y.abs_diff(bounds.y))
                                    {
                                        Err(CoreControlError::InvalidRoi {
                                            monitor_id: None,
                                            bounds,
                                        })
                                    } else {
                                        Ok(frame)
                                    }
                                }
                            }
                            Err(err) => Err(err.into()),
                        },
                    };
                    let _ = done_tx.send(JobDone::Observed {
                        job_id,
                        session_id,
                        generation_id,
                        result,
                        reply: reply_slot,
                    });
                });
            }
            CoreRequest::SubmitAction(req) => {
                let SubmitActionRequest {
                    queued_at,
                    owner,
                    lease,
                    envelope,
                    action,
                    reply,
                } = *req;
                let now = std::time::Instant::now();
                if envelope.session_id != self.status.session_id || envelope.generation_id != self.status.generation_id
                {
                    let _ = reply.send(Ok(CoreResultMsg::Nack {
                        reason: "Stale session or generation".into(),
                        current_generation: self.status.generation_id,
                        current_revision: self.status.scene_revision,
                    }));
                    return;
                }
                if core_blocked(self.status.state) {
                    let _ = reply.send(Err(CoreControlError::Blocked(self.status.state)));
                    return;
                }
                self.expire_due_lease(now).await;
                if self.cleanup_pending {
                    let _ = reply.send(Err(self.cleanup_pending_error()));
                    return;
                }
                if let Err(err) = self.require_monitor_if_needed() {
                    let _ = reply.send(Err(err));
                    return;
                }

                // Enforce lease verification or ephemeral owner acquisition.
                let mut ephemeral_grant = None;
                let mut bound_lease_id = None;
                if let Some(presented_lease) = &lease {
                    if let Err(err) = self.validate_lease(presented_lease, now) {
                        let _ = reply.send(Err(err));
                        return;
                    }
                    bound_lease_id = Some(presented_lease.lease_id);
                } else if let Some(grant_owner) = owner {
                    let acquire =
                        self.authority
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .acquire(grant_owner, None, now);
                    match acquire {
                        Ok(g) => {
                            ephemeral_grant = Some(g.id);
                            bound_lease_id = Some(g.id);
                        }
                        Err(holder) => {
                            let _ = reply.send(Err(CoreControlError::Busy(holder)));
                            return;
                        }
                    }
                } else if let Some(holder) = self.authority.lock().unwrap_or_else(|e| e.into_inner()).current_owner() {
                    let _ = reply.send(Err(CoreControlError::Busy(holder)));
                    return;
                }

                let release_ephemeral = |auth: &Arc<Mutex<Authority>>, grant: Option<GrantId>| {
                    if let Some(id) = grant {
                        auth.lock().unwrap_or_else(|e| e.into_inner()).release(id);
                    }
                };

                // W01-08: Idempotent command_id / seq deduplication within current session & generation.
                // Rejects cross-holder / different-payload reuse and never re-executes evicted commands.
                let dedup_key = dedup_key_for(&envelope);
                let submit_holder = lease.as_ref().map(|token| token.holder.clone());
                let fingerprint = request_fingerprint(&(&action, envelope.observation_id, envelope.scene_revision));
                if let Some(ref key) = dedup_key {
                    match self
                        .idempotency
                        .lookup(key, &submit_holder, bound_lease_id, fingerprint, envelope.seq)
                    {
                        LedgerLookup::Fresh => {}
                        LedgerLookup::Replay(cached) => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let _ = reply.send(Ok(cached));
                            return;
                        }
                        LedgerLookup::Conflict => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let _ = reply.send(Err(CoreControlError::InvalidRequest(format!(
                                "Command ID '{key}' was already consumed for a different holder, lease, or payload"
                            ))));
                            return;
                        }
                        LedgerLookup::EvictedOrConsumed => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let _ = reply.send(Ok(CoreResultMsg::Nack {
                                reason: format!(
                                    "Command '{key}' (seq {}) was already consumed in this session",
                                    envelope.seq
                                ),
                                current_generation: self.status.generation_id,
                                current_revision: self.status.scene_revision,
                            }));
                            return;
                        }
                    }
                }

                if let CoreAction::Batch { steps } = action {
                    let source_obs_id = match validate_batch_envelope(&envelope) {
                        Ok(id) => id,
                        Err(msg) => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let _ = reply.send(Err(CoreControlError::InvalidRequest(msg)));
                            return;
                        }
                    };
                    if envelope.seq != self.status.next_seq {
                        release_ephemeral(&self.authority, ephemeral_grant);
                        let _ = reply.send(Ok(CoreResultMsg::Nack {
                            reason: format!(
                                "Unexpected batch seq {} (expected {})",
                                envelope.seq, self.status.next_seq
                            ),
                            current_generation: self.status.generation_id,
                            current_revision: self.status.scene_revision,
                        }));
                        return;
                    }
                    if envelope.scene_revision != self.status.scene_revision {
                        release_ephemeral(&self.authority, ephemeral_grant);
                        let _ = reply.send(Ok(CoreResultMsg::Nack {
                            reason: "Stale scene revision".into(),
                            current_generation: self.status.generation_id,
                            current_revision: self.status.scene_revision,
                        }));
                        return;
                    }
                    if !self.valid_observations.contains(&source_obs_id)
                        || self.status.observation_id != Some(source_obs_id)
                    {
                        release_ephemeral(&self.authority, ephemeral_grant);
                        let _ = reply.send(Ok(CoreResultMsg::Nack {
                            reason: "Stale observation".into(),
                            current_generation: self.status.generation_id,
                            current_revision: self.status.scene_revision,
                        }));
                        return;
                    }
                    let validated_steps = match validate_batch(&steps, source_obs_id, self.desktop.held_inputs()) {
                        Ok(steps) => steps,
                        Err(BatchValidationFailure::Envelope(msg)) => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let _ = reply.send(Err(CoreControlError::InvalidRequest(msg)));
                            return;
                        }
                        Err(BatchValidationFailure::StepInvalid(receipt)) => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let _ = reply.send(Ok(CoreResultMsg::Batch(receipt)));
                            return;
                        }
                    };
                    if self.config.coexistence.is_background_strict() && !self.desktop.supports_background_input() {
                        release_ephemeral(&self.authority, ephemeral_grant);
                        let _ = reply.send(Err(CoreControlError::BackgroundStrictDenied));
                        return;
                    }
                    match self.config.execution_mode {
                        ExecutionMode::Guide => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let _ = reply.send(Ok(CoreResultMsg::Failed(
                                "Desktop input is disabled in Guide mode".into(),
                            )));
                            return;
                        }
                        ExecutionMode::DryRun => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let planned = CoreResultMsg::Batch(planned_batch_receipt(
                                source_obs_id,
                                validated_steps.len(),
                                self.desktop.held_inputs(),
                            ));
                            self.status.next_seq = self.status.next_seq.saturating_add(1);
                            if let Some(key) = dedup_key {
                                self.record_completed_command(
                                    key,
                                    submit_holder,
                                    bound_lease_id,
                                    fingerprint,
                                    envelope.seq,
                                    planned.clone(),
                                );
                            }
                            let _ = reply.send(Ok(planned));
                            return;
                        }
                        ExecutionMode::StepConfirm => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let _ = reply.send(Err(CoreControlError::ConfirmationRequired));
                            return;
                        }
                        ExecutionMode::Standard => {}
                    }

                    self.next_job_id = self.next_job_id.saturating_add(1);
                    let job_id = self.next_job_id;
                    let session_id = self.status.session_id.clone();
                    let generation_id = self.status.generation_id;
                    let seq = envelope.seq;
                    self.status.state = SessionState::Running;
                    self.sync_boundary();

                    let desktop = self.desktop.clone();
                    let authority = self.authority.clone();
                    let live_coexistence = self.live_coexistence.clone();
                    let pacing = self.config.pacing;
                    let cancel = self.token.child_token();
                    let queued = queued_at.elapsed();
                    let reply_slot = Arc::new(Mutex::new(Some(reply)));
                    let applied_prefix = Arc::new(AtomicUsize::new(0));
                    let in_flight_applying = Arc::new(AtomicBool::new(false));
                    let done_tx = self.job_done_tx.clone();

                    self.active_job = Some(ActiveJob {
                        id: job_id,
                        lease_id: bound_lease_id,
                        cancel: cancel.clone(),
                        applied_prefix: applied_prefix.clone(),
                        in_flight_applying: in_flight_applying.clone(),
                        reply: ReplySlot::Submit(reply_slot.clone()),
                    });

                    tokio::spawn(async move {
                        let cancel_check = cancel.clone();
                        let auth_check = authority.clone();
                        let lease_check = lease.clone();
                        let receipt = execute_validated_batch(
                            BatchExecParams {
                                desktop,
                                source_observation_id: source_obs_id,
                                queued,
                                pacing,
                                cursor_motion: crate::desktop::CursorMotionPolicy::Pacing,
                                cancel,
                                live_coexistence,
                                applied_prefix,
                                in_flight_applying,
                            },
                            validated_steps,
                            move || {
                                if cancel_check.is_cancelled() {
                                    return Err((
                                        StepOutcome::Interrupted,
                                        "cancelled".into(),
                                        "Batch interrupted by cancellation or stop".into(),
                                    ));
                                }
                                if let Some(ref presented) = lease_check
                                    && let Err(err) = auth_check
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .permits_lease(presented, std::time::Instant::now())
                                {
                                    let outcome = match err {
                                        LeaseError::Blocked => StepOutcome::Interrupted,
                                        _ => StepOutcome::Failed,
                                    };
                                    return Err((outcome, err.code().as_str().into(), err.to_string()));
                                }
                                Ok(())
                            },
                            |_| async { Ok(()) },
                        )
                        .await;
                        let _ = done_tx.send(JobDone::Submitted {
                            job_id,
                            session_id,
                            generation_id,
                            dedup_key,
                            holder: submit_holder,
                            lease_id: bound_lease_id,
                            fingerprint,
                            seq,
                            obs: None,
                            result: Ok(CoreResultMsg::Batch(receipt)),
                            reply: reply_slot,
                            ephemeral_grant,
                        });
                    });
                    return;
                }

                let primitive = match core_action_to_primitive(&action) {
                    Ok(p) => p,
                    Err(msg) => {
                        release_ephemeral(&self.authority, ephemeral_grant);
                        let _ = reply.send(Err(CoreControlError::InvalidRequest(msg)));
                        return;
                    }
                };

                // W01-03: Enforce operation_mode (`background_strict`) and ExecutionMode
                // (`Guide`, `DryRun`, `StepConfirm`) BEFORE touching any desktop input.
                if let ResolvedCoreOp::Primitives(ref prims) = primitive {
                    if self.config.coexistence.is_background_strict() && !self.desktop.supports_background_input() {
                        release_ephemeral(&self.authority, ephemeral_grant);
                        let _ = reply.send(Err(CoreControlError::BackgroundStrictDenied));
                        return;
                    }
                    match self.config.execution_mode {
                        ExecutionMode::Guide => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let _ = reply.send(Ok(CoreResultMsg::Failed(
                                "Desktop input is disabled in Guide mode".into(),
                            )));
                            return;
                        }
                        ExecutionMode::DryRun => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let planned = CoreResultMsg::Planned {
                                observation_id: envelope.observation_id.or(self.status.observation_id),
                                planned_steps: Some(prims.len()),
                            };
                            self.status.next_seq = self.status.next_seq.saturating_add(1);
                            if let Some(key) = dedup_key {
                                self.record_completed_command(
                                    key,
                                    submit_holder,
                                    bound_lease_id,
                                    fingerprint,
                                    envelope.seq,
                                    planned.clone(),
                                );
                            }
                            let _ = reply.send(Ok(planned));
                            return;
                        }
                        ExecutionMode::StepConfirm => {
                            release_ephemeral(&self.authority, ephemeral_grant);
                            let _ = reply.send(Err(CoreControlError::ConfirmationRequired));
                            return;
                        }
                        ExecutionMode::Standard => {}
                    }

                    // W01-07: Reject pre-stop / stale observation IDs after Stop/Reset/Resume.
                    if let Some(requested_obs_id) = envelope.observation_id
                        && !self.valid_observations.contains(&requested_obs_id)
                    {
                        release_ephemeral(&self.authority, ephemeral_grant);
                        let _ = reply.send(Err(CoreControlError::Desktop(DesktopError::StaleObservation(
                            requested_obs_id,
                        ))));
                        return;
                    }
                }

                self.next_job_id = self.next_job_id.saturating_add(1);
                let job_id = self.next_job_id;
                let session_id = self.status.session_id.clone();
                let generation_id = self.status.generation_id;
                let seq = envelope.seq;
                self.status.state = SessionState::Running;
                self.sync_boundary();

                let desktop = self.desktop.clone();
                let authority = self.authority.clone();
                let live_coexistence = self.live_coexistence.clone();
                let pacing = self.config.pacing;
                let cancel = self.token.child_token();
                let capture_req = self.config.capture.clone();
                let obs_id = envelope.observation_id.or(self.status.observation_id);
                let queued = queued_at.elapsed();
                let reply_slot = Arc::new(Mutex::new(Some(reply)));
                let applied_prefix = Arc::new(AtomicUsize::new(0));
                let in_flight_applying = Arc::new(AtomicBool::new(false));
                let done_tx = self.job_done_tx.clone();

                self.active_job = Some(ActiveJob {
                    id: job_id,
                    lease_id: bound_lease_id,
                    cancel: cancel.clone(),
                    applied_prefix: applied_prefix.clone(),
                    in_flight_applying: in_flight_applying.clone(),
                    reply: ReplySlot::Submit(reply_slot.clone()),
                });

                tokio::spawn(async move {
                    let started = Instant::now();
                    let mut new_obs = None;
                    let recheck_lease = |lease: &Option<LeaseToken>,
                                         cancel: &CancellationToken,
                                         authority: &Arc<Mutex<Authority>>|
                     -> Result<(), CoreControlError> {
                        if let Some(presented) = lease {
                            authority
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .permits_lease(presented, std::time::Instant::now())
                                .map_err(|err| map_lease_error(err, SessionState::Terminated))?;
                        }
                        if cancel.is_cancelled() {
                            return Err(CoreControlError::Desktop(DesktopError::Cancelled));
                        }
                        Ok(())
                    };

                    let result = match primitive {
                        ResolvedCoreOp::Inspect => tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Err(DesktopError::Cancelled.into()),
                            res = desktop.observe(capture_req) => match res {
                                Ok(obs) => {
                                    let id = obs.observation_id;
                                    new_obs = Some(obs);
                                    Ok(CoreResultMsg::Executed {
                                        receipt: Receipt {
                                            observation_id: id,
                                            started_at: started,
                                            completed_at: Instant::now(),
                                        },
                                        timings: CoreTimings {
                                            queued,
                                            execution: started.elapsed(),
                                        },
                                    })
                                }
                                Err(e) => Err(e.into()),
                            }
                        },
                        ResolvedCoreOp::Wait(dur) => {
                            if dur.is_zero() {
                                if cancel.is_cancelled() {
                                    Err(DesktopError::Cancelled.into())
                                } else {
                                    tokio::task::yield_now().await;
                                    if cancel.is_cancelled() {
                                        Err(DesktopError::Cancelled.into())
                                    } else {
                                        match recheck_lease(&lease, &cancel, &authority) {
                                            Ok(()) => Ok(CoreResultMsg::Executed {
                                                receipt: Receipt {
                                                    observation_id: obs_id.unwrap_or_default(),
                                                    started_at: started,
                                                    completed_at: Instant::now(),
                                                },
                                                timings: CoreTimings {
                                                    queued,
                                                    execution: started.elapsed(),
                                                },
                                            }),
                                            Err(err) => Err(err),
                                        }
                                    }
                                }
                            } else {
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => Err(DesktopError::Cancelled.into()),
                                    _ = tokio::time::sleep(dur) => match recheck_lease(&lease, &cancel, &authority) {
                                        Ok(()) => Ok(CoreResultMsg::Executed {
                                            receipt: Receipt {
                                                observation_id: obs_id.unwrap_or_default(),
                                                started_at: started,
                                                completed_at: Instant::now(),
                                            },
                                            timings: CoreTimings {
                                                queued,
                                                execution: started.elapsed(),
                                            },
                                        }),
                                        Err(err) => Err(err),
                                    }
                                }
                            }
                        }
                        ResolvedCoreOp::ReleaseAll => match recheck_lease(&lease, &cancel, &authority) {
                            Err(err) => Err(err),
                            Ok(()) => match desktop.release_all_inputs().await {
                                Ok(()) => Ok(CoreResultMsg::Executed {
                                    receipt: Receipt {
                                        observation_id: obs_id.unwrap_or_default(),
                                        started_at: started,
                                        completed_at: Instant::now(),
                                    },
                                    timings: CoreTimings {
                                        queued,
                                        execution: started.elapsed(),
                                    },
                                }),
                                Err(e) => Err(e.into()),
                            },
                        },
                        ResolvedCoreOp::Primitives(prims) => {
                            let target_obs_id = match obs_id {
                                Some(id) => Ok(id),
                                None => tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => Err(CoreControlError::Desktop(DesktopError::Cancelled)),
                                    res = desktop.observe(capture_req) => match res {
                                        Ok(obs) => {
                                            let id = obs.observation_id;
                                            new_obs = Some(obs);
                                            Ok(id)
                                        }
                                        Err(e) => Err(e.into()),
                                    }
                                },
                            };
                            match target_obs_id {
                                Err(err) => Err(err),
                                Ok(target_obs_id) => {
                                    let mut last_receipt = None;
                                    let mut step_err = None;
                                    for prim in prims {
                                        // W01-02 & W01-03: Re-verify active lease, cancellation, and live
                                        // coexistence policy IMMEDIATELY before dispatching any desktop input
                                        // so a release, TTL expiry, or switch into BackgroundStrict during
                                        // initial capture guarantees apply_count == 0.
                                        let current_policy =
                                            *live_coexistence.lock().unwrap_or_else(|e| e.into_inner());
                                        if current_policy.is_background_strict()
                                            && !desktop.supports_background_input()
                                        {
                                            step_err = Some(CoreControlError::BackgroundStrictDenied);
                                            break;
                                        }
                                        if let Err(err) = recheck_lease(&lease, &cancel, &authority) {
                                            step_err = Some(err);
                                            break;
                                        }
                                        in_flight_applying.store(true, Ordering::Release);
                                        let apply_res =
                                            desktop.apply_paced(target_obs_id, prim, pacing, cancel.clone()).await;
                                        in_flight_applying.store(false, Ordering::Release);
                                        match apply_res {
                                            Ok(receipt) => {
                                                applied_prefix.fetch_add(1, Ordering::Release);
                                                last_receipt = Some(receipt);
                                            }
                                            Err(e) => {
                                                step_err = Some(e.into());
                                                break;
                                            }
                                        }
                                    }
                                    match (step_err, last_receipt) {
                                        (Some(err), _) => Err(err),
                                        (None, Some(receipt)) => Ok(CoreResultMsg::Executed {
                                            receipt,
                                            timings: CoreTimings {
                                                queued,
                                                execution: started.elapsed(),
                                            },
                                        }),
                                        (None, None) => Err(CoreControlError::InvalidRequest(
                                            "Action produced no primitives".into(),
                                        )),
                                    }
                                }
                            }
                        }
                    };
                    let _ = done_tx.send(JobDone::Submitted {
                        job_id,
                        session_id,
                        generation_id,
                        dedup_key,
                        holder: submit_holder,
                        lease_id: bound_lease_id,
                        fingerprint,
                        seq,
                        obs: new_obs,
                        result,
                        reply: reply_slot,
                        ephemeral_grant,
                    });
                });
            }
        }
    }
}

/// Convenience helper for mapping `CoreResultMsg` into `CommandOutcome`.
pub fn core_outcome(msg: &CoreResultMsg) -> CommandOutcome {
    match msg {
        CoreResultMsg::Executed { .. } => CommandOutcome::Completed,
        CoreResultMsg::Batch(receipt) => {
            if receipt
                .items
                .iter()
                .all(|item| item.outcome == StepOutcome::Executed)
            {
                CommandOutcome::Completed
            } else if receipt
                .items
                .iter()
                .all(|item| item.outcome == StepOutcome::Planned)
            {
                CommandOutcome::Planned
            } else if receipt
                .items
                .iter()
                .any(|item| item.outcome == StepOutcome::Interrupted)
            {
                CommandOutcome::Stopped
            } else if receipt
                .items
                .iter()
                .any(|item| matches!(item.outcome, StepOutcome::AppliedUnverified | StepOutcome::InFlightUnknown))
            {
                CommandOutcome::AppliedUnverified
            } else {
                CommandOutcome::Failed
            }
        }
        CoreResultMsg::Planned { .. } => CommandOutcome::Planned,
        CoreResultMsg::Failed(_) | CoreResultMsg::Nack { .. } => CommandOutcome::Failed,
    }
}
