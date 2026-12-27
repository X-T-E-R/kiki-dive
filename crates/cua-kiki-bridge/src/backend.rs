//! Unified Form A backend: either the external `E1` core IPC service or an
//! in-process model-free `CoreControlHandle` + `DesktopBackend`.
//!
//! Both modes share the same `Authority`, `ExecutionEpoch`, `LeaseToken`
//! validation and out-of-band `stop` semantics; `CoreAction` is the only
//! mutation vocabulary so neither mode can bypass the execution owner.
//!
//! Ported from donors/DeskDive/src/control/core_runtime.rs:33-357 (owner
//! handle surface) and src/mcp.rs:369-378 (implicit envelope construction).

use std::{
    collections::HashMap,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use cua_contract::{
    AxSummary, BatchReceipt, CaptureRequest, ClientIdentity, ContractError, CoexistencePolicy, ControlStatus,
    CoreAction, CoreIpcRequest, CoreIpcResponse, DisplayTopology, Envelope, GrantId, GrantOwner, HeldInputs,
    IPC_PROTOCOL_VERSION, InputDomain, InstanceMetadata, IpcErrorCode, LeaseToken, MonitorInfo, MouseButton,
    ObservationMeta, ObserveViewRequest, OperationMode, PointerState, Rect, ServiceCapabilities, SessionState, Target,
    WindowInfo,
};
use deskdive::{
    control::{
        ActionPacing, ClaimError, CoreControlConfig, CoreControlError, CoreControlHandle, CoreResultMsg, DesktopClaim,
        ExecutionMode,
    },
    daemon::CoreLocalIpcClient,
    desktop::{
        Capabilities, DesktopBackend, DesktopError, FocusCandidate, InputEvent, Observation, Primitive, Receipt,
    },
};
use futures::stream::BoxStream;
use image::RgbaImage;
use serde::Serialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Object-safe future alias for the backend trait without extra dependencies.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Execution mode of this bridge process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendMode {
    Ipc,
    Embedded,
}

impl BackendMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ipc => "ipc",
            Self::Embedded => "embedded",
        }
    }
}

/// Coexistence policy default required for Form A: preferred, no auto yield,
/// 6 px deadband (auto-yield off makes the effective deadband 0).
pub const DEFAULT_COEXISTENCE: CoexistencePolicy = CoexistencePolicy {
    operation_mode: OperationMode::Preferred,
    auto_yield: false,
    deadband_px: 6,
};

/// Typed bridge failure across backend and protocol layers.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("control busy (owned by {0:?})")]
    Busy(GrantOwner),
    #[error("action blocked by session state ({0:?})")]
    Blocked(SessionState),
    #[error("background_strict coexistence policy denies shared foreground input")]
    BackgroundStrictDenied,
    #[error("lease rejected ({code}): {message}")]
    LeaseRejected { code: IpcErrorCode, message: String },
    #[error("invalid params: {0}")]
    InvalidParams(String),
    #[error("roi must fit inside the display bounds in virtual desktop pixels")]
    InvalidRoi { monitor_id: Option<String>, bounds: Rect },
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("protocol mismatch: {0}")]
    ProtocolMismatch(String),
    #[error("connection refused: {0}")]
    ConnectionRefused(String),
    #[error("action failed: {reason}")]
    ActionFailed {
        nack: bool,
        reason: String,
        outcome: SubmitOutcome,
    },
    #[error("stale observation binding: {0}")]
    StaleBinding(String),
    #[error("remote error ({code}): {message}")]
    Remote { code: IpcErrorCode, message: String },
    #[error("control error: {0}")]
    Control(String),
    #[error("desktop error: {0}")]
    Desktop(String),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl BridgeError {
    /// JSON-RPC error code aligned with the MCP wire conventions.
    pub const fn rpc_code(&self) -> i32 {
        match self {
            Self::Blocked(_) => -32001,
            Self::Busy(_) => -32002,
            Self::InvalidParams(_) | Self::InvalidRoi { .. } => -32602,
            Self::Unsupported(_) => -32004,
            Self::ProtocolMismatch(_) | Self::BackgroundStrictDenied | Self::StaleBinding(_) => -32005,
            Self::ConnectionRefused(_) | Self::ActionFailed { .. } => -32006,
            _ => -32000,
        }
    }

    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Busy(_) => "busy",
            Self::Blocked(_) => "blocked",
            Self::BackgroundStrictDenied => "background_strict_denied",
            Self::ActionFailed { nack, .. } => {
                if *nack {
                    "action_nack"
                } else {
                    "action_failed"
                }
            }
            Self::LeaseRejected { .. } => "lease_rejected",
            Self::InvalidParams(_) => "invalid_params",
            Self::InvalidRoi { .. } => "invalid_roi",
            Self::Unsupported(_) => "unsupported",
            Self::ProtocolMismatch(_) => "protocol_mismatch",
            Self::StaleBinding(_) => "stale_binding",
            Self::ConnectionRefused(_) => "connection_refused",
            Self::Remote { .. } => "remote",
            Self::Control(_) => "control",
            Self::Desktop(_) => "desktop",
            Self::Io(_) => "io",
            Self::Json(_) => "json",
        }
    }

    /// Structured JSON-RPC `error.data` payload; never hides the error class.
    pub fn data(&self) -> serde_json::Value {
        match self {
            Self::Busy(owner) => serde_json::json!({"code": self.kind(), "owner": owner}),
            Self::Blocked(state) => serde_json::json!({"code": self.kind(), "state": state}),
            Self::BackgroundStrictDenied => serde_json::json!({"code": self.kind()}),
            Self::ActionFailed { reason, outcome, .. } => {
                serde_json::json!({"code": self.kind(), "reason": reason, "outcome": outcome})
            }
            Self::LeaseRejected { code, message } => {
                serde_json::json!({"code": self.kind(), "ipc_code": code, "message": message})
            }
            Self::InvalidRoi { monitor_id, bounds } => {
                serde_json::json!({"code": self.kind(), "monitor_id": monitor_id, "bounds": bounds})
            }
            Self::StaleBinding(message) => {
                serde_json::json!({"code": self.kind(), "ipc_code": IpcErrorCode::StaleBinding, "message": message})
            }
            Self::Remote { code, message } => {
                serde_json::json!({"code": self.kind(), "ipc_code": code, "message": message})
            }
            _ => serde_json::json!({"code": self.kind()}),
        }
    }
}

impl From<ContractError> for BridgeError {
    fn from(error: ContractError) -> Self {
        Self::InvalidParams(error.to_string())
    }
}

impl From<CoreControlError> for BridgeError {
    fn from(error: CoreControlError) -> Self {
        match error {
            CoreControlError::Unavailable => Self::Control("Control session is unavailable".into()),
            CoreControlError::Blocked(state) => Self::Blocked(state),
            CoreControlError::Busy(owner) => Self::Busy(owner),
            CoreControlError::Claim(ClaimError::Busy(_)) => Self::Busy(GrantOwner::Mcp),
            CoreControlError::Claim(err @ ClaimError::Io { .. }) => Self::Control(err.to_string()),
            CoreControlError::LeaseRejected { code, message } => Self::LeaseRejected { code, message },
            CoreControlError::BackgroundStrictDenied => Self::BackgroundStrictDenied,
            CoreControlError::ConfirmationRequired => Self::Control(error.to_string()),
            CoreControlError::CleanupPending(_) => Self::Control(error.to_string()),
            CoreControlError::InvalidRequest(reason) => Self::InvalidParams(reason),
            CoreControlError::StaleBinding(message) => Self::StaleBinding(message),
            CoreControlError::InvalidRoi { monitor_id, bounds } => Self::InvalidRoi {
                monitor_id,
                bounds: bounds.into(),
            },
            CoreControlError::Desktop(error) => Self::from(error),
        }
    }
}

impl From<DesktopError> for BridgeError {
    fn from(error: DesktopError) -> Self {
        match error {
            DesktopError::InvalidInput(reason) | DesktopError::Backend(reason) => Self::Desktop(reason),
            DesktopError::Unavailable(reason) => Self::Desktop(format!("Desktop unavailable: {reason}")),
            DesktopError::StaleObservation(id) => {
                Self::Desktop(format!("Observation {id} no longer matches the display geometry"))
            }
            DesktopError::Cancelled => Self::Control("Desktop operation cancelled".into()),
        }
    }
}

/// `SessionState` blocked from executing actions and captures.
pub const fn blocked(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Paused | SessionState::Terminated | SessionState::Editing | SessionState::Reviewing
    )
}

/// Wire name of a session state (mirrors the serde representation).
pub const fn state_wire_name(state: SessionState) -> &'static str {
    match state {
        SessionState::Ready => "ready",
        SessionState::Listening => "listening",
        SessionState::Running => "running",
        SessionState::Paused => "paused",
        SessionState::Editing => "editing",
        SessionState::Reviewing => "reviewing",
        SessionState::Terminated => "terminated",
    }
}

/// Session state snapshot returned by the owning service.
#[derive(Clone, Debug, Serialize)]
pub struct StatusSnapshot {
    pub session: ControlStatus,
    pub coexistence: CoexistencePolicy,
    pub instance: InstanceMetadata,
    pub capabilities: ServiceCapabilities,
}

/// Full capture frame with normalized desktop metadata.
#[derive(Clone, Debug)]
pub struct ObservationFrame {
    pub observation_id: u64,
    pub bounds: Rect,
    pub frame: Arc<RgbaImage>,
    pub monitors: Vec<MonitorInfo>,
    pub active_window: Option<WindowInfo>,
    pub pointer: Option<PointerState>,
}

impl ObservationFrame {
    fn from_desktop(observation: deskdive::desktop::Observation) -> Self {
        Self {
            observation_id: observation.observation_id,
            bounds: observation.bounds.into(),
            frame: observation.frame,
            monitors: observation.monitors.into_iter().map(Into::into).collect(),
            active_window: observation.active_window.map(Into::into),
            pointer: observation.pointer.map(Into::into),
        }
    }
}

/// Project a passive preview frame into display topology for backends without
/// native pixel-free enumeration.
fn display_topology_from_observation(observation: ObservationFrame) -> DisplayTopology {
    let bounds = observation.bounds;
    let monitors = observation.monitors;
    let topology_hash = deskdive::frame::topology_hash(
        &monitors,
        (bounds.width, bounds.height),
        (bounds.width, bounds.height),
    );
    DisplayTopology {
        bounds,
        monitors,
        pointer: observation.pointer,
        topology_hash,
    }
}

/// Errors an older resident daemon returns when it cannot decode the
/// `ListMonitors` request variant.
fn list_monitors_unsupported(error: &BridgeError) -> bool {
    match error {
        BridgeError::Io(io) => matches!(
            io.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
        ),
        BridgeError::Remote { code, .. } => matches!(
            code,
            IpcErrorCode::InvalidRequest | IpcErrorCode::ProtocolMismatch
        ),
        BridgeError::ProtocolMismatch(_) => true,
        _ => false,
    }
}

/// Top-level window descriptor shared with the Kiki driver (hooks+cua_windows).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WindowEntry {
    pub hwnd: String,
    #[serde(rename = "windowId")]
    pub window_id: String,
    pub title: String,
    #[serde(rename = "className", skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    #[serde(rename = "processName", skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

impl From<FocusCandidate> for WindowEntry {
    fn from(candidate: FocusCandidate) -> Self {
        Self {
            hwnd: candidate.id.clone(),
            window_id: candidate.id,
            title: candidate.title,
            class_name: candidate.class,
            process_name: candidate.app.clone(),
            app: candidate.app,
        }
    }
}

/// Terminal or accepted outcome of one submitted `CoreAction`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum SubmitOutcome {
    Executed {
        observation_id: u64,
        queued_ms: u64,
        execution_ms: u64,
    },
    Accepted {
        observation_id: Option<u64>,
    },
    Failed {
        reason: String,
    },
    Nack {
        reason: String,
        current_generation: u64,
        current_revision: u64,
    },
    Batch {
        receipt: BatchReceipt,
    },
}

impl SubmitOutcome {
    pub fn is_error(&self) -> bool {
        matches!(self, Self::Failed { .. } | Self::Nack { .. })
    }
}

/// Unified backend contract for both execution modes.
pub trait BridgeBackend: Send + Sync {
    fn mode(&self) -> BackendMode;
    fn status(&self) -> BoxFuture<'_, Result<StatusSnapshot, BridgeError>>;
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<ObservationFrame, BridgeError>>;
    /// Read-only preview/topology observation used by Kiki's Computer Preview
    /// and monitor discovery. Never acquires write authority or clears a
    /// stopped/paused session, while keeping preview visible during takeover.
    fn observe_preview(&self, request: CaptureRequest) -> BoxFuture<'_, Result<ObservationFrame, BridgeError>> {
        self.observe(request)
    }
    /// Lightweight display topology and pointer query without capturing screen
    /// pixels or encoding an image. Backends without native pixel-free
    /// enumeration fall back to a passive preview observation so existing
    /// mocks and test doubles keep working.
    fn list_monitors(&self) -> BoxFuture<'_, Result<DisplayTopology, BridgeError>> {
        Box::pin(async move {
            let observation = self.observe_preview(CaptureRequest::default()).await?;
            Ok(display_topology_from_observation(observation))
        })
    }
    /// Unified observation view supporting same-frame zoom (`source_id`) and
    /// optional bounded accessibility summaries.
    fn observe_view(
        &self,
        request: ObserveViewRequest,
    ) -> BoxFuture<'_, Result<(ObservationMeta, Vec<u8>), BridgeError>> {
        let _ = request;
        Box::pin(async {
            Err(BridgeError::Unsupported(
                "observe_view is not implemented by this bridge backend".into(),
            ))
        })
    }
    fn acquire_lease(
        &self,
        holder: ClientIdentity,
        ttl_ms: Option<u64>,
        domain: Option<InputDomain>,
    ) -> BoxFuture<'_, Result<LeaseToken, BridgeError>>;
    fn release_lease(&self, lease: LeaseToken) -> BoxFuture<'_, Result<(), BridgeError>>;
    /// Execute one verified human-panel input directly against the desktop
    /// driver. Only the embedded backend can do this; it never resumes an agent
    /// session, releases its lock or advances control observation counters.
    fn submit_human_panel_action(&self, _action: CoreAction) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async {
            Err(BridgeError::Unsupported(
                "human panel input requires the embedded backend".into(),
            ))
        })
    }
    /// Submit one action. `None` selects the owner's ephemeral-grant path (or
    /// a short-lived lease over IPC) so legacy Kiki calls stay single-writer.
    fn submit(
        &self,
        lease: Option<LeaseToken>,
        envelope: Envelope,
        action: CoreAction,
    ) -> BoxFuture<'_, Result<SubmitOutcome, BridgeError>>;
    fn update_coexistence(&self, policy: CoexistencePolicy) -> BoxFuture<'_, Result<CoexistencePolicy, BridgeError>>;
    fn stop(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>>;
    fn pause(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>>;
    fn resume(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>>;
    fn list_windows(&self, query: String) -> BoxFuture<'_, Result<Vec<WindowEntry>, BridgeError>>;
    fn focus_window(&self, id: String) -> BoxFuture<'_, Result<WindowEntry, BridgeError>>;
    fn restore_window(&self, id: String) -> BoxFuture<'_, Result<WindowEntry, BridgeError>>;
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), BridgeError>>;
    fn clipboard_get(&self) -> BoxFuture<'_, Result<String, BridgeError>>;
    fn clipboard_set(&self, text: String) -> BoxFuture<'_, Result<(), BridgeError>>;
    fn shutdown(&self) -> BoxFuture<'_, Result<(), BridgeError>>;
}

/// Default client identity used when the driver does not name one.
pub fn default_holder() -> ClientIdentity {
    let pid = std::process::id();
    ClientIdentity::new(format!("cua-kiki-bridge:pid-{pid}"), GrantOwner::Mcp, Some(pid))
}

// ---------------------------------------------------------------------------
// Embedded mode: in-process CoreControlHandle + DesktopBackend
// ---------------------------------------------------------------------------

/// Options for the in-process owner.
#[derive(Clone, Debug)]
pub struct EmbeddedOptions {
    pub coexistence: CoexistencePolicy,
    pub execution_mode: ExecutionMode,
    pub domain: InputDomain,
}

impl Default for EmbeddedOptions {
    fn default() -> Self {
        Self {
            coexistence: DEFAULT_COEXISTENCE,
            execution_mode: ExecutionMode::Standard,
            domain: InputDomain::local_desktop(),
        }
    }
}

/// Model-free in-process owner used when no resident daemon is present or for
/// isolated tests. Shares `Authority`, `ExecutionEpoch`, `LeaseToken` and the
/// high-priority stop lane with Form B through `CoreControlHandle`.
pub struct EmbeddedBackend {
    control: CoreControlHandle,
    desktop: Arc<dyn DesktopBackend>,
    instance: InstanceMetadata,
    domain: InputDomain,
    remote_lease_seq: AtomicU64,
    observe_cancel: watch::Sender<bool>,
    held_domain_locks: Mutex<HashMap<GrantId, HeldDomainLock>>,
    lock_root: Option<PathBuf>,
}

/// Held cross-process domain lock paired with the exact lease token that owns
/// it. Dropping it closes the OS lock file handle and releases the claim.
struct HeldDomainLock {
    lease: LeaseToken,
    _lock: DesktopClaim,
}

/// Desktop decorator handed to the model-free core owner. The core handles an
/// `Observe` request inline, so an in-flight capture would otherwise hold the
/// control lane and publish an observation even after `stop`/`pause` was
/// requested. Racing the capture against the shared stop flag lets the owner
/// return to its control lane immediately and drop the cancelled capture.
/// Public previews and human-panel input keep using the unwrapped desktop.
struct ObserveInterrupt {
    inner: Arc<dyn DesktopBackend>,
    cancel: watch::Receiver<bool>,
}

impl ObserveInterrupt {
    fn new(inner: Arc<dyn DesktopBackend>, cancel: watch::Receiver<bool>) -> Self {
        Self { inner, cancel }
    }
}

impl DesktopBackend for ObserveInterrupt {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        let mut cancel = self.cancel.clone();
        Box::pin(async move {
            if *cancel.borrow() {
                return Err(DesktopError::Cancelled);
            }
            tokio::select! {
                biased;
                _ = cancel.wait_for(|stopped| *stopped) => Err(DesktopError::Cancelled),
                result = inner.observe(request) => result,
            }
        })
    }

    fn observe_passive(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.observe_passive(request).await })
    }

    fn display_topology(&self) -> BoxFuture<'_, Result<cua_contract::DisplayTopology, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.display_topology().await })
    }

    fn supports_staged_observe(&self) -> bool {
        self.inner.supports_staged_observe()
    }

    fn capture_staged(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<deskdive::desktop::StagedObservation, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        let mut cancel = self.cancel.clone();
        Box::pin(async move {
            if *cancel.borrow() {
                return Err(DesktopError::Cancelled);
            }
            tokio::select! {
                biased;
                _ = cancel.wait_for(|stopped| *stopped) => Err(DesktopError::Cancelled),
                result = inner.capture_staged(request) => result,
            }
        })
    }

    fn commit_staged(
        &self,
        staged: deskdive::desktop::StagedObservation,
    ) -> Result<Observation, DesktopError> {
        if *self.cancel.borrow() {
            return Err(DesktopError::Cancelled);
        }
        self.inner.commit_staged(staged)
    }

    fn foreground_window_id_hint(&self) -> Option<String> {
        self.inner.foreground_window_id_hint()
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.apply(observation_id, primitive, cancellation_token).await })
    }

    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: ActionPacing,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner
                .apply_paced(observation_id, primitive, pacing, cancellation_token)
                .await
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.release_all_inputs().await })
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn paste_chord(&self) -> Vec<String> {
        self.inner.paste_chord()
    }

    fn capture_backend(&self) -> Option<&'static str> {
        self.inner.capture_backend()
    }

    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.list_windows().await })
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        let id = id.to_owned();
        Box::pin(async move { inner.focus_window_by_id(&id).await })
    }

    fn source_frame_pool(&self) -> Option<Arc<deskdive::frame::SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn held_inputs(&self) -> HeldInputs {
        self.inner.held_inputs()
    }

    fn accessibility_summary(&self, window_id: Option<&str>, max_nodes: u32) -> BoxFuture<'_, AxSummary> {
        self.inner.accessibility_summary(window_id, max_nodes)
    }

    fn accessibility_summary_bounded(
        &self,
        window_id: Option<&str>,
        max_nodes: u32,
        max_depth: Option<u32>,
    ) -> BoxFuture<'_, AxSummary> {
        self.inner
            .accessibility_summary_bounded(window_id, max_nodes, max_depth)
    }

    fn accessibility_summary_with_config(
        &self,
        window_id: Option<&str>,
        config: cua_contract::EffectiveA11yConfig,
    ) -> BoxFuture<'_, AxSummary> {
        self.inner.accessibility_summary_with_config(window_id, config)
    }
}

impl EmbeddedBackend {
    pub async fn start_with_desktop(
        desktop: Arc<dyn DesktopBackend>,
        options: EmbeddedOptions,
    ) -> Result<Self, BridgeError> {
        let service_instance_id = uuid::Uuid::new_v4();
        let domain = options.domain.clone();
        let config = CoreControlConfig {
            execution_mode: options.execution_mode,
            pacing: ActionPacing::default(),
            coexistence: options.coexistence,
            action_timeout: Duration::from_secs(30),
            capture: CaptureRequest::default(),
            domain: domain.clone(),
            service_instance_id,
            lock_root: None,
        };
        let (observe_cancel, observe_cancel_rx) = watch::channel(false);
        let interruptible: Arc<dyn DesktopBackend> = Arc::new(ObserveInterrupt::new(
            Arc::clone(&desktop),
            observe_cancel_rx,
        ));
        let control = CoreControlHandle::start_deferred_claim(config, interruptible).await?;
        let instance = InstanceMetadata {
            pid: std::process::id(),
            nonce: service_instance_id,
            protocol_version: IPC_PROTOCOL_VERSION,
        };
        Ok(Self {
            control,
            desktop,
            instance,
            domain,
            remote_lease_seq: AtomicU64::new(0),
            observe_cancel,
            held_domain_locks: Mutex::new(HashMap::new()),
            lock_root: None,
        })
    }

    /// Explicit lock root override for isolated tests. Production uses None so
    /// [`DesktopClaim::domain_lock_dir`] resolves `RUSTCUA_LOCK_DIR` or the
    /// shared platform per-user lock directory.
    pub fn with_lock_root(mut self, lock_root: PathBuf) -> Self {
        self.lock_root = Some(lock_root);
        self
    }

    fn acquire_domain_file_lock(&self, domain: &InputDomain) -> Result<DesktopClaim, BridgeError> {
        let result = match &self.lock_root {
            Some(root) => DesktopClaim::try_acquire_domain_in(root, domain),
            None => DesktopClaim::try_acquire_domain(domain),
        };
        match result {
            Ok(lock) => Ok(lock),
            Err(ClaimError::Busy(_)) => Err(BridgeError::Busy(GrantOwner::Mcp)),
            Err(ClaimError::Io { path, source }) => Err(BridgeError::Control(format!(
                "failed to lock input domain at {}: {source}",
                path.display()
            ))),
        }
    }

    fn held_locks(&self) -> std::sync::MutexGuard<'_, HashMap<GrantId, HeldDomainLock>> {
        self.held_domain_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn release_matching_domain_lock(&self, lease: &LeaseToken) -> bool {
        let mut guard = self.held_locks();
        let matches = guard.get(&lease.lease_id).is_some_and(|held| {
            held.lease.lease_id == lease.lease_id
                && held.lease.holder == lease.holder
                && held.lease.domain == lease.domain
        });
        if !matches {
            return false;
        }
        let _removed = guard.remove(&lease.lease_id);
        true
    }

    /// Start on the host desktop (`Win32Desktop`/`MacDesktop`/X11).
    pub async fn start_local(options: EmbeddedOptions) -> Result<Self, BridgeError> {
        let desktop = deskdive::desktop::platform_desktop()?;
        Self::start_with_desktop(desktop, options).await
    }

    pub fn control(&self) -> &CoreControlHandle {
        &self.control
    }

    pub fn desktop(&self) -> &Arc<dyn DesktopBackend> {
        &self.desktop
    }
}

fn human_panel_primitive(action: &CoreAction) -> Result<Primitive, BridgeError> {
    let grounded = |target: &Target| -> Result<deskdive::desktop::NormPoint, BridgeError> {
        match target {
            Target::Point(point) => Ok((*point).into()),
            Target::Query(query) => Err(BridgeError::Unsupported(format!(
                "target query '{query}' requires visual grounding (byok feature)"
            ))),
        }
    };
    match action {
        CoreAction::Move { target } => Ok(Primitive::Move {
            point: grounded(target)?,
        }),
        CoreAction::Click { target, button, count } => {
            if *count == 0 {
                return Err(BridgeError::InvalidParams("Click count must be >= 1".into()));
            }
            Ok(Primitive::Click {
                point: grounded(target)?,
                button: *button,
                count: *count,
            })
        }
        CoreAction::Drag { from, to } => Ok(Primitive::Drag {
            from: grounded(from)?,
            to: grounded(to)?,
            button: MouseButton::Left,
        }),
        CoreAction::Scroll { target, delta } => Ok(Primitive::Scroll {
            target: grounded(target)?,
            delta: *delta,
        }),
        CoreAction::Key { chord } => {
            if chord.is_empty() {
                return Err(BridgeError::InvalidParams("Key chord must be non-empty".into()));
            }
            Ok(Primitive::Key { chord: chord.clone() })
        }
        CoreAction::MouseDown { target: None, button } => Ok(Primitive::Press { button: *button }),
        CoreAction::MouseUp { target: None, button } => Ok(Primitive::Release { button: *button }),
        CoreAction::KeyDown { key } => {
            if key.trim().is_empty() {
                return Err(BridgeError::InvalidParams("Key must be non-empty".into()));
            }
            Ok(Primitive::KeyDown { key: key.clone() })
        }
        CoreAction::KeyUp { key } => {
            if key.trim().is_empty() {
                return Err(BridgeError::InvalidParams("Key must be non-empty".into()));
            }
            Ok(Primitive::KeyUp { key: key.clone() })
        }
        CoreAction::Text(text) => Ok(Primitive::Text(text.clone())),
        CoreAction::MouseDown { target: Some(_), .. }
        | CoreAction::MouseUp { target: Some(_), .. }
        | CoreAction::ReleaseAll
        | CoreAction::Inspect { .. }
        | CoreAction::WaitMs(_)
        | CoreAction::Stop
        | CoreAction::Batch { .. } => Err(BridgeError::Unsupported(
            "human panel channel accepts desktop input actions only".into(),
        )),
    }
}

fn submit_outcome(message: CoreResultMsg) -> SubmitOutcome {
    match message {
        CoreResultMsg::Executed { receipt, timings } => SubmitOutcome::Executed {
            observation_id: receipt.observation_id,
            queued_ms: u64::try_from(timings.queued.as_millis()).unwrap_or(u64::MAX),
            execution_ms: u64::try_from(timings.execution.as_millis()).unwrap_or(u64::MAX),
        },
        CoreResultMsg::Planned { observation_id, .. } => SubmitOutcome::Accepted { observation_id },
        CoreResultMsg::Failed(reason) => SubmitOutcome::Failed { reason },
        CoreResultMsg::Nack {
            reason,
            current_generation,
            current_revision,
        } => SubmitOutcome::Nack {
            reason,
            current_generation,
            current_revision,
        },
        CoreResultMsg::Batch(receipt) => SubmitOutcome::Batch { receipt },
    }
}

fn filter_windows(candidates: Vec<FocusCandidate>, query: &str) -> Vec<WindowEntry> {
    let query = query.trim().to_lowercase();
    candidates
        .into_iter()
        .filter(|candidate| {
            if query.is_empty() {
                return true;
            }
            let title = candidate.title.to_lowercase();
            let app = candidate.app.as_deref().unwrap_or_default().to_lowercase();
            let class = candidate.class.as_deref().unwrap_or_default().to_lowercase();
            title.contains(&query) || app.contains(&query) || class.contains(&query)
        })
        .map(WindowEntry::from)
        .collect()
}

impl BridgeBackend for EmbeddedBackend {
    fn mode(&self) -> BackendMode {
        BackendMode::Embedded
    }

    fn status(&self) -> BoxFuture<'_, Result<StatusSnapshot, BridgeError>> {
        Box::pin(async move {
            let session = self.control.status().await?;
            let coexistence = self.control.coexistence_policy().await?;
            Ok(StatusSnapshot {
                session,
                coexistence,
                instance: self.instance.clone(),
                capabilities: ServiceCapabilities {
                    ego_v1: false,
                    desktop_batch: true,
                    observe_view: true,
                },
            })
        })
    }

    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<ObservationFrame, BridgeError>> {
        Box::pin(async move {
            let observation = self.control.observe(request).await?;
            Ok(ObservationFrame::from_desktop(observation))
        })
    }

    fn observe_preview(&self, request: CaptureRequest) -> BoxFuture<'_, Result<ObservationFrame, BridgeError>> {
        Box::pin(async move {
            // Passive capture: never publishes a driver observation or touches
            // the control session's observation_id/next_seq and remains
            // readable while the agent session is paused or terminated.
            let observation = self.desktop.observe_passive(request).await?;
            Ok(ObservationFrame::from_desktop(observation))
        })
    }

    fn list_monitors(&self) -> BoxFuture<'_, Result<DisplayTopology, BridgeError>> {
        Box::pin(async move {
            // Native topology and pointer enumeration: zero captures, zero JPEG.
            let topology = self.desktop.display_topology().await?;
            Ok(topology)
        })
    }

    fn observe_view(
        &self,
        request: ObserveViewRequest,
    ) -> BoxFuture<'_, Result<(ObservationMeta, Vec<u8>), BridgeError>> {
        Box::pin(async move {
            let (meta, image) = self.control.observe_view(request).await?;
            Ok((meta, image))
        })
    }

    fn acquire_lease(
        &self,
        holder: ClientIdentity,
        ttl_ms: Option<u64>,
        domain: Option<InputDomain>,
    ) -> BoxFuture<'_, Result<LeaseToken, BridgeError>> {
        Box::pin(async move {
            // Never issue a new write permit while the local core is locked
            // (terminated/paused/editing), regardless of target domain.
            let status = self.control.status().await?;
            if blocked(status.state) {
                return Err(BridgeError::Blocked(status.state));
            }
            let requested = domain.unwrap_or_else(|| self.domain.clone());
            if requested == self.domain {
                // Same-source OS lock first: a second process targeting the
                // same local domain receives Busy before touching the core.
                let lock = self.acquire_domain_file_lock(&requested)?;
                let ttl = ttl_ms.map(Duration::from_millis);
                let token = match self.control.acquire_lease(holder, requested, ttl).await? {
                    Ok(token) => token,
                    Err(owner) => return Err(BridgeError::Busy(owner)),
                };
                self.held_locks().insert(
                    token.lease_id,
                    HeldDomainLock {
                        lease: token.clone(),
                        _lock: lock,
                    },
                );
                return Ok(token);
            }
            // Remote target domain: the core authority is bound to the local
            // domain, so exclusivity is a same-source cross-process OS lock
            // keyed by the actual target domain. Never invent a permit without
            // holding that exclusive claim.
            let lock = self.acquire_domain_file_lock(&requested)?;
            let status = self.control.status().await?;
            if blocked(status.state) {
                return Err(BridgeError::Blocked(status.state));
            }
            const REMOTE_LEASE_ID_BASE: u64 = 1u64 << 40;
            let sequence = self.remote_lease_seq.fetch_add(1, Ordering::Relaxed) + 1;
            let lease_id = GrantId(REMOTE_LEASE_ID_BASE + sequence);
            let token = LeaseToken {
                lease_id,
                holder,
                domain: requested,
                service_instance_id: self.control.service_instance_id(),
                epoch: status.execution_epoch,
                ttl_ms,
            };
            self.held_locks().insert(
                lease_id,
                HeldDomainLock {
                    lease: token.clone(),
                    _lock: lock,
                },
            );
            Ok(token)
        })
    }

    fn submit_human_panel_action(&self, action: CoreAction) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move {
            let primitive = human_panel_primitive(&action)?;
            // `apply_paced` resolves normalized points against the driver's
            // observation pool, so publish one direct driver observation.
            // This bypasses `CoreControlHandle` entirely: the agent session's
            // state, authority, observation_id and next_seq stay untouched.
            let observation = self.desktop.observe(CaptureRequest::default()).await?;
            match self
                .desktop
                .apply_paced(
                    observation.observation_id,
                    primitive,
                    ActionPacing::Standard,
                    CancellationToken::new(),
                )
                .await
            {
                Ok(_receipt) => Ok(()),
                Err(error) => {
                    let reason = error.to_string();
                    Err(BridgeError::ActionFailed {
                        nack: false,
                        outcome: SubmitOutcome::Failed { reason: reason.clone() },
                        reason,
                    })
                }
            }
        })
    }

    fn release_lease(&self, lease: LeaseToken) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move {
            if lease.domain == self.domain {
                let released = self
                    .control
                    .release_lease(lease.lease_id, lease.holder.clone())
                    .await;
                let _ = self.release_matching_domain_lock(&lease);
                let _released = released?;
                return Ok(());
            }
            // Foreign-domain leases are backed only by the OS domain lock:
            // release it only when id, holder and domain match exactly.
            if self.release_matching_domain_lock(&lease) {
                tracing::debug!(
                    lease_id = lease.lease_id.0,
                    domain = %lease.domain.as_str(),
                    "released remote domain file lock"
                );
            }
            Ok(())
        })
    }

    fn submit(
        &self,
        lease: Option<LeaseToken>,
        envelope: Envelope,
        action: CoreAction,
    ) -> BoxFuture<'_, Result<SubmitOutcome, BridgeError>> {
        Box::pin(async move {
            let result = match lease {
                Some(token) => self.control.submit_with_lease(token, envelope, action).await,
                None => {
                    self.control
                        .submit_action(Some(GrantOwner::Mcp), envelope, action)
                        .await
                }
            };
            match result {
                Ok(message) => Ok(submit_outcome(message)),
                // A stop drops the in-flight job and its reply channel; report
                // the blocking session state instead of a generic outage.
                Err(CoreControlError::Unavailable) => {
                    if let Ok(status) = self.control.status().await
                        && blocked(status.state)
                    {
                        return Err(BridgeError::Blocked(status.state));
                    }
                    Err(BridgeError::Control("Control session is unavailable".into()))
                }
                // A desktop failure while running the job is a failed action,
                // reported through SubmitOutcome::Failed so callers surface the
                // real reason instead of a fake success.
                Err(CoreControlError::Desktop(error)) => {
                    let reason = error.to_string();
                    Ok(SubmitOutcome::Failed { reason })
                }
                Err(error) => Err(error.into()),
            }
        })
    }

    fn update_coexistence(&self, policy: CoexistencePolicy) -> BoxFuture<'_, Result<CoexistencePolicy, BridgeError>> {
        Box::pin(async move {
            let applied = self.control.set_coexistence_policy(policy).await?;
            Ok(applied)
        })
    }

    fn stop(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move {
            // Unblock any inline capture first: the core owner cannot poll its
            // high-priority control lane while awaiting an observation.
            let _ = self.observe_cancel.send_replace(true);
            // High-priority control lane: preempts queued desktop work.
            self.control.stop().await?;
            Ok(self.control.status().await?)
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move {
            let _ = self.observe_cancel.send_replace(true);
            self.control.pause().await?;
            Ok(self.control.status().await?)
        })
    }

    fn resume(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move {
            self.control.resume().await?;
            let _ = self.observe_cancel.send_replace(false);
            Ok(self.control.status().await?)
        })
    }

    fn list_windows(&self, query: String) -> BoxFuture<'_, Result<Vec<WindowEntry>, BridgeError>> {
        Box::pin(async move {
            match self.desktop.list_windows().await? {
                Some(candidates) => Ok(filter_windows(candidates, &query)),
                None => Err(BridgeError::Unsupported(
                    "this desktop backend cannot enumerate windows".into(),
                )),
            }
        })
    }

    fn focus_window(&self, id: String) -> BoxFuture<'_, Result<WindowEntry, BridgeError>> {
        Box::pin(async move {
            let focused = self.desktop.focus_window_by_id(&id).await?;
            if !focused {
                return Err(BridgeError::Unsupported(format!(
                    "direct window activation is unavailable for {id}"
                )));
            }
            let entry = match self.desktop.list_windows().await {
                Ok(Some(candidates)) => candidates
                    .into_iter()
                    .find(|candidate| candidate.id.eq_ignore_ascii_case(&id))
                    .map(WindowEntry::from),
                _ => None,
            };
            Ok(entry.unwrap_or_else(|| WindowEntry {
                hwnd: id.clone(),
                window_id: id,
                title: String::new(),
                class_name: None,
                process_name: None,
                app: None,
            }))
        })
    }

    fn restore_window(&self, id: String) -> BoxFuture<'_, Result<WindowEntry, BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::Unsupported(format!(
                "restoreWindow({id}) requires WinIO window restoration; DesktopBackend only exposes focus"
            )))
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move {
            self.desktop.release_all_inputs().await?;
            Ok(())
        })
    }

    fn clipboard_get(&self) -> BoxFuture<'_, Result<String, BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::Unsupported(
                "clipboard belongs to WinIO (WU-1.1); the model-free DesktopBackend has no clipboard API".into(),
            ))
        })
    }

    fn clipboard_set(&self, _text: String) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::Unsupported(
                "clipboard belongs to WinIO (WU-1.1); the model-free DesktopBackend has no clipboard API".into(),
            ))
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move {
            // Release held inputs, terminate the embedded session and drop any
            // held cross-process domain locks before exit.
            let _ = self.observe_cancel.send_replace(true);
            let result = self.control.stop().await;
            self.held_locks().clear();
            result?;
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// IPC mode: external E1 core service
// ---------------------------------------------------------------------------

/// Client-backed mode for the external `E1` model-free execution service.
pub struct IpcBackend {
    client: CoreLocalIpcClient,
    holder: ClientIdentity,
    domain: InputDomain,
    /// Cleared after an older resident daemon rejects `ListMonitors` so later
    /// topology queries go straight to the passive preview fallback.
    supports_list_monitors: AtomicBool,
}

impl IpcBackend {
    pub fn new(client: CoreLocalIpcClient, holder: ClientIdentity, domain: InputDomain) -> Self {
        Self {
            client,
            holder,
            domain,
            supports_list_monitors: AtomicBool::new(true),
        }
    }

    pub fn client(&self) -> &CoreLocalIpcClient {
        &self.client
    }

    async fn call(&self, request: CoreIpcRequest) -> Result<CoreIpcResponse, BridgeError> {
        let response = self.client.request(request).await.map_err(|error| {
            match error.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                    BridgeError::ConnectionRefused(format!("{}: {error}", self.client.endpoint().display()))
                }
                std::io::ErrorKind::InvalidData => {
                    BridgeError::ProtocolMismatch(format!("failed to decode core IPC response: {error}"))
                }
                std::io::ErrorKind::TimedOut => BridgeError::Control(format!("IPC request timed out: {error}")),
                _ => BridgeError::Io(error),
            }
        })?;
        match response {
            CoreIpcResponse::Error {
                code: IpcErrorCode::ProtocolMismatch,
                message,
            } => Err(BridgeError::ProtocolMismatch(message)),
            CoreIpcResponse::Error {
                code: IpcErrorCode::BackgroundStrictDenied,
                ..
            } => Err(BridgeError::BackgroundStrictDenied),
            CoreIpcResponse::Error {
                code: IpcErrorCode::StaleBinding,
                message,
            } => Err(BridgeError::StaleBinding(message)),
            CoreIpcResponse::Error {
                code:
                    code @ (IpcErrorCode::LeaseInvalid
                    | IpcErrorCode::LeaseExpired
                    | IpcErrorCode::DomainMismatch
                    | IpcErrorCode::InstanceMismatch
                    | IpcErrorCode::HolderMismatch),
                message,
            } => Err(BridgeError::LeaseRejected { code, message }),
            CoreIpcResponse::Error { code, message } => Err(BridgeError::Remote { code, message }),
            other => Ok(other),
        }
    }

    fn decode_observation(response: CoreIpcResponse) -> Result<ObservationFrame, BridgeError> {
        match response {
            CoreIpcResponse::Observation {
                observation_id,
                bounds,
                image,
                monitors,
                active_window,
                pointer,
            } => {
                let decoded = image::load_from_memory(&image)
                    .map_err(|error| BridgeError::Desktop(format!("failed to decode IPC observation image: {error}")))?
                    .to_rgba8();
                Ok(ObservationFrame {
                    observation_id,
                    bounds,
                    frame: Arc::new(decoded),
                    monitors,
                    active_window,
                    pointer,
                })
            }
            CoreIpcResponse::Accepted => Err(BridgeError::Unsupported(
                "peer returned empty Accepted for observation request".into(),
            )),
            other => Err(BridgeError::ProtocolMismatch(format!(
                "unexpected observe response: {other:?}"
            ))),
        }
    }

    async fn submit_with_lease(
        &self,
        lease: LeaseToken,
        envelope: Envelope,
        action: CoreAction,
    ) -> Result<SubmitOutcome, BridgeError> {
        match self
            .call(CoreIpcRequest::Submit {
                lease,
                envelope: envelope.clone(),
                action,
            })
            .await?
        {
            CoreIpcResponse::Submitted { receipt } => Ok(SubmitOutcome::Executed {
                observation_id: receipt.observation_id,
                queued_ms: receipt.queued_ms,
                execution_ms: receipt.execution_ms,
            }),
            CoreIpcResponse::BatchSubmitted { receipt } => Ok(SubmitOutcome::Batch { receipt }),
            CoreIpcResponse::Planned { observation_id, .. } => Ok(SubmitOutcome::Accepted { observation_id }),
            CoreIpcResponse::Accepted => Ok(SubmitOutcome::Accepted {
                observation_id: envelope.observation_id,
            }),
            CoreIpcResponse::Busy { owner } => Err(BridgeError::Busy(owner)),
            other => Err(BridgeError::ProtocolMismatch(format!(
                "unexpected submit response: {other:?}"
            ))),
        }
    }

    async fn command_status(
        &self,
        command: Result<CoreIpcResponse, BridgeError>,
    ) -> Result<ControlStatus, BridgeError> {
        match command? {
            CoreIpcResponse::Accepted => Ok(self.status().await?.session),
            CoreIpcResponse::Stopped(report) => {
                if !report.cleanup_confirmed {
                    tracing::warn!(
                        latched_epoch = report.latched_epoch.0,
                        applied_prefix = report.applied_prefix,
                        in_flight_unknown = report.in_flight_unknown,
                        cleanup_error = report.cleanup_error.as_deref().unwrap_or("unconfirmed"),
                        "core IPC stop latched with pending input cleanup"
                    );
                }
                Ok(self.status().await?.session)
            }
            other => Err(BridgeError::ProtocolMismatch(format!(
                "unexpected command response: {other:?}"
            ))),
        }
    }
}

impl BridgeBackend for IpcBackend {
    fn mode(&self) -> BackendMode {
        BackendMode::Ipc
    }

    fn status(&self) -> BoxFuture<'_, Result<StatusSnapshot, BridgeError>> {
        Box::pin(async move {
            match self.call(CoreIpcRequest::Status).await? {
                CoreIpcResponse::Status {
                    session,
                    coexistence,
                    instance,
                    capabilities,
                    ..
                } => {
                    if instance.protocol_version != IPC_PROTOCOL_VERSION {
                        return Err(BridgeError::ProtocolMismatch(format!(
                            "core IPC protocol v{IPC_PROTOCOL_VERSION} required, peer reported v{}",
                            instance.protocol_version
                        )));
                    }
                    Ok(StatusSnapshot {
                        session,
                        coexistence,
                        instance,
                        capabilities,
                    })
                }
                other => Err(BridgeError::ProtocolMismatch(format!(
                    "unexpected status response: {other:?}"
                ))),
            }
        })
    }

    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<ObservationFrame, BridgeError>> {
        Box::pin(async move {
            let response = self.call(CoreIpcRequest::Observe(request)).await?;
            Self::decode_observation(response)
        })
    }

    fn observe_preview(&self, request: CaptureRequest) -> BoxFuture<'_, Result<ObservationFrame, BridgeError>> {
        Box::pin(async move {
            let response = self.call(CoreIpcRequest::ObservePassive(request)).await?;
            Self::decode_observation(response)
        })
    }

    fn list_monitors(&self) -> BoxFuture<'_, Result<DisplayTopology, BridgeError>> {
        Box::pin(async move {
            if self.supports_list_monitors.load(Ordering::Relaxed) {
                match self.call(CoreIpcRequest::ListMonitors).await {
                    Ok(CoreIpcResponse::Monitors(topology)) => return Ok(topology),
                    Ok(other) => {
                        return Err(BridgeError::ProtocolMismatch(format!(
                            "unexpected list_monitors response: {other:?}"
                        )));
                    }
                    Err(error) if list_monitors_unsupported(&error) => {
                        tracing::info!(
                            %error,
                            "resident core IPC service does not support ListMonitors; falling back to passive preview"
                        );
                        self.supports_list_monitors.store(false, Ordering::Relaxed);
                    }
                    Err(error) => return Err(error),
                }
            }
            let observation = self.observe_preview(CaptureRequest::default()).await?;
            Ok(display_topology_from_observation(observation))
        })
    }

    fn observe_view(
        &self,
        request: ObserveViewRequest,
    ) -> BoxFuture<'_, Result<(ObservationMeta, Vec<u8>), BridgeError>> {
        Box::pin(async move {
            match self.call(CoreIpcRequest::ObserveView(request)).await? {
                CoreIpcResponse::ObservationView { meta, image } => Ok((meta, image)),
                other => Err(BridgeError::ProtocolMismatch(format!(
                    "unexpected observe_view response: {other:?}"
                ))),
            }
        })
    }

    fn acquire_lease(
        &self,
        holder: ClientIdentity,
        ttl_ms: Option<u64>,
        domain: Option<InputDomain>,
    ) -> BoxFuture<'_, Result<LeaseToken, BridgeError>> {
        Box::pin(async move {
            let requested = domain.unwrap_or_else(|| self.domain.clone());
            match self
                .call(CoreIpcRequest::AcquireLease {
                    holder,
                    domain: requested,
                    ttl_ms,
                })
                .await?
            {
                CoreIpcResponse::LeaseGranted(token) => Ok(token),
                CoreIpcResponse::Busy { owner } => Err(BridgeError::Busy(owner)),
                other => Err(BridgeError::ProtocolMismatch(format!(
                    "unexpected lease response: {other:?}"
                ))),
            }
        })
    }

    fn release_lease(&self, lease: LeaseToken) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move {
            match self
                .call(CoreIpcRequest::ReleaseLease {
                    lease_id: lease.lease_id,
                    holder: lease.holder,
                })
                .await?
            {
                CoreIpcResponse::LeaseReleased => Ok(()),
                other => Err(BridgeError::ProtocolMismatch(format!(
                    "unexpected release response: {other:?}"
                ))),
            }
        })
    }

    fn submit(
        &self,
        lease: Option<LeaseToken>,
        envelope: Envelope,
        action: CoreAction,
    ) -> BoxFuture<'_, Result<SubmitOutcome, BridgeError>> {
        Box::pin(async move {
            if let Some(token) = lease {
                return self.submit_with_lease(token, envelope, action).await;
            }
            // CoreIpcRequest::Submit requires a lease: borrow a short lease for
            // this single action and release it afterwards.
            let token = self
                .acquire_lease(self.holder.clone(), Some(5_000), Some(self.domain.clone()))
                .await?;
            let outcome = self.submit_with_lease(token.clone(), envelope, action).await;
            let _ = self
                .call(CoreIpcRequest::ReleaseLease {
                    lease_id: token.lease_id,
                    holder: token.holder,
                })
                .await;
            outcome
        })
    }

    fn update_coexistence(&self, policy: CoexistencePolicy) -> BoxFuture<'_, Result<CoexistencePolicy, BridgeError>> {
        Box::pin(async move {
            match self.call(CoreIpcRequest::UpdateCoexistence(policy)).await? {
                CoreIpcResponse::Accepted => Ok(policy),
                other => Err(BridgeError::ProtocolMismatch(format!(
                    "unexpected coexistence response: {other:?}"
                ))),
            }
        })
    }

    fn stop(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move { self.command_status(self.call(CoreIpcRequest::Stop).await).await })
    }

    fn pause(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move { self.command_status(self.call(CoreIpcRequest::Pause).await).await })
    }

    fn resume(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move { self.command_status(self.call(CoreIpcRequest::Resume).await).await })
    }

    fn list_windows(&self, _query: String) -> BoxFuture<'_, Result<Vec<WindowEntry>, BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::Unsupported(
                "window enumeration is not exposed by CoreIpcRequest v2".into(),
            ))
        })
    }

    fn focus_window(&self, _id: String) -> BoxFuture<'_, Result<WindowEntry, BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::Unsupported(
                "focusWindow is not exposed by CoreIpcRequest v2".into(),
            ))
        })
    }

    fn restore_window(&self, _id: String) -> BoxFuture<'_, Result<WindowEntry, BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::Unsupported(
                "restoreWindow is not exposed by CoreIpcRequest v2".into(),
            ))
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::Unsupported(
                "releaseAll without terminating the session is not exposed by CoreIpcRequest v2".into(),
            ))
        })
    }

    fn clipboard_get(&self) -> BoxFuture<'_, Result<String, BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::Unsupported(
                "clipboard is not exposed by the model-free core wire".into(),
            ))
        })
    }

    fn clipboard_set(&self, _text: String) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::Unsupported(
                "clipboard is not exposed by the model-free core wire".into(),
            ))
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move {
            // Never shut down a shared resident daemon on bridge exit.
            Ok(())
        })
    }
}
