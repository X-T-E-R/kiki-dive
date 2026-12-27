// Ported from donors/DeskDive/src/daemon/ipc.rs:29-30,111-166 (wire envelope, error response)
// Ported from donors/DeskDive/src/control/mod.rs:90-136,356-389 (outcomes, reset, envelope, status)
// Ported from donors/DeskDive/src/host/mod.rs:21-78 (review, plan, receipt, assessment)
// Ported from donors/DeskDive/src/daemon/lifecycle.rs:10-16 (InstanceMetadata)
// Ported from donors/DeskDive/src/models/mod.rs:343-349 (Verdict)
// Core* request/action/response are the model-free RustCUA WU-0.1 wire surface.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    authority::{ClientIdentity, ExecutionEpoch, GrantId, GrantOwner, InputDomain, LeaseToken},
    browser::{BrowserCall, BrowserReceipt, ServiceCapabilities},
    desktop::{CaptureRequest, DisplayTopology, MonitorInfo, MouseButton, PointerState, Rect, Target, WindowInfo},
    error::{ContractError, IpcErrorCode},
    observation::{ObservationMeta, ObserveViewRequest},
    policy::CoexistencePolicy,
};

pub const IPC_PROTOCOL_VERSION: u32 = 2;
/// Maximum number of expanded steps permitted in a single [`CoreAction::Batch`].
pub const MAX_BATCH_STEPS: usize = 64;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IpcWireEnvelope<T> {
    pub protocol_version: u32,
    pub request: T,
}

impl<T> IpcWireEnvelope<T> {
    pub fn new(request: T) -> Self {
        Self {
            protocol_version: IPC_PROTOCOL_VERSION,
            request,
        }
    }

    /// Rejects peers speaking any protocol version other than the current one.
    pub fn verify_version(&self) -> Result<(), ContractError> {
        if self.protocol_version == IPC_PROTOCOL_VERSION {
            Ok(())
        } else {
            Err(ContractError::ProtocolMismatch {
                expected: IPC_PROTOCOL_VERSION,
                actual: self.protocol_version,
            })
        }
    }
}

/// Terminal results only. Admission and pending reviews retain the execution grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutcome {
    /// Verified successful completion, eligible for the companion's Done state.
    Completed,
    Planned,
    AppliedUnverified,
    Cancelled,
    Failed,
    Stopped,
}

impl CommandOutcome {
    pub fn is_success(self) -> bool {
        self == Self::Completed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Ready,
    Listening,
    Running,
    Paused,
    Editing,
    Reviewing,
    Terminated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionResetReason {
    UserRequested,
    ProfileChanged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionResetOutcome {
    Reset {
        session_id: String,
        reason: SessionResetReason,
    },
    ReviewActive,
    AgentPermissionActive,
}

/// Keep the original generation and scene revision across asynchronous work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub session_id: String,
    pub generation_id: u64,
    pub seq: u64,
    pub command_id: String,
    pub observation_id: Option<u64>,
    pub scene_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReviewId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Confirmed { reason: String },
    Contradicted { reason: String },
    Uncertain { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    Busy(GrantOwner),
    Blocked(SessionState),
    Nack {
        reason: String,
        current_generation: u64,
        current_revision: u64,
    },
    Failed(String),
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionReceipt {
    pub observation_id: u64,
    pub queued_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grounding_ms: Option<u64>,
    pub execution_ms: u64,
}

/// Per-item execution disposition inside a [`BatchReceipt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepOutcome {
    Executed,
    AppliedUnverified,
    InFlightUnknown,
    Planned,
    Failed,
    Interrupted,
    Skipped,
}

/// Per-step result correlated by 0-based input index inside [`CoreAction::Batch`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepReceipt {
    pub index: usize,
    pub outcome: StepOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ExecutionReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Cleanup report for inputs released after a batch failure or interruption.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchCleanup {
    #[serde(default)]
    pub attempted: bool,
    #[serde(default)]
    pub confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Confirmed own held keyboard/mouse inputs at the end of a batch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldInputs {
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub buttons: Vec<MouseButton>,
}

/// Structured per-item receipt returned by [`CoreIpcResponse::BatchSubmitted`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReceipt {
    pub source_observation_id: u64,
    pub items: Vec<StepReceipt>,
    #[serde(default)]
    pub cleanup: BatchCleanup,
    #[serde(default)]
    pub held: HeldInputs,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Assessment {
    NotRequested,
    Evidence(Verdict),
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlStatus {
    pub state: SessionState,
    pub session_id: String,
    pub generation_id: u64,
    pub scene_revision: u64,
    pub observation_id: Option<u64>,
    pub next_seq: u64,
    pub review_id: Option<u64>,
    #[serde(default)]
    pub execution_epoch: ExecutionEpoch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_owner: Option<GrantOwner>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceMetadata {
    pub pid: u32,
    pub nonce: Uuid,
    pub protocol_version: u32,
}

/// Optional sanitized model-route identity advertised by a Form B resident
/// service in [`CoreIpcResponse::Status`] so attaching clients can detect
/// provider, model, endpoint, or `local_only` conflicts before submitting work.
///
/// Form A (`--no-default-features`) always omits this field (`None`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidentRouteInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Sanitized base URL (userinfo, query, and fragment stripped so credentials
    /// never cross IPC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub local_only: bool,
}

/// Model-free action vocabulary accepted over the core IPC wire.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreAction {
    Move {
        target: Target,
    },
    Click {
        target: Target,
        button: MouseButton,
        count: u8,
    },
    MouseDown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
        button: MouseButton,
    },
    MouseUp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Target>,
        button: MouseButton,
    },
    Drag {
        from: Target,
        to: Target,
    },
    Scroll {
        target: Target,
        delta: i32,
    },
    Key {
        chord: Vec<String>,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    ReleaseAll,
    Text(String),
    Inspect {
        target: Option<Target>,
    },
    WaitMs(u64),
    Stop,
    /// Non-empty flat sequence of grounded desktop actions bound to one source observation.
    Batch {
        steps: Vec<CoreAction>,
    },
}

/// Form B native direct-action capability set advertised by the resident daemon (63a §1.4).
#[cfg(feature = "delivery")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopDirectCapabilities {
    #[serde(default)]
    pub launch_app: bool,
    #[serde(default)]
    pub open_url: bool,
    #[serde(default)]
    pub list_windows: bool,
    #[serde(default)]
    pub focus_window: bool,
    #[serde(default)]
    pub set_window_state: bool,
    #[serde(default)]
    pub set_window_bounds: bool,
    #[serde(default)]
    pub ui_press: bool,
    #[serde(default)]
    pub ui_set: bool,
    #[serde(default)]
    pub ui_focus: bool,
    #[serde(default)]
    pub cursor_composition: bool,
    #[serde(default)]
    pub adaptive_settle: bool,
}

#[cfg(feature = "delivery")]
impl DesktopDirectCapabilities {
    pub const fn any(&self) -> bool {
        self.launch_app
            || self.open_url
            || self.list_windows
            || self.focus_window
            || self.set_window_state
            || self.set_window_bounds
            || self.ui_press
            || self.ui_set
            || self.ui_focus
    }
}

/// Model-image cursor composition strategy for desktop captures (63a §3.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorCompositionMode {
    /// Composite the real OS cursor sprite at exact hotspot coordinates.
    #[default]
    Native,
    /// Composite a high-contrast scaled marker preserving cursor shape semantics.
    HighContrast,
    /// Do not paint cursor pixels onto the model frame (hotspot metadata still reported).
    Off,
}

/// Explicit window placement/lifecycle transition for `set_window_state`.
#[cfg(feature = "delivery")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowStateAction {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// Settle verdict returned by adaptive clean-frame polling (63a §3.3).
#[cfg(feature = "delivery")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettleOutcome {
    Stable,
    Animating,
    NoChange,
    #[default]
    Unknown,
    NotApplicable,
}

/// Canonical window summary returned by Form B direct window operations (63a §1.5).
#[cfg(feature = "delivery")]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectWindowInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub app: String,
    #[serde(default)]
    pub title: String,
    /// `"normal" | "minimized" | "maximized" | "unknown"`
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub monitor_id: String,
    pub bounds: Rect,
}

/// Structured evidence item attached to a direct-action outcome (63a §1.5).
#[cfg(feature = "delivery")]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectEvidenceItem {
    pub kind: String,
    pub detail: String,
}

/// Structured failure detail for direct desktop operations (63a §1.5).
#[cfg(feature = "delivery")]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectActionError {
    pub code: String,
    pub hint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
}

/// Form B direct desktop semantic requests routed over the resident E1 daemon (63a §1.4).
#[cfg(feature = "delivery")]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopDirect {
    LaunchApp {
        app: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_budget_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        poll_interval_ms: Option<u64>,
    },
    OpenUrl {
        url: String,
    },
    ListWindows {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
    },
    FocusWindow {
        window: String,
    },
    SetWindowState {
        window: String,
        state: WindowStateAction,
    },
    SetWindowBounds {
        window: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monitor_id: Option<String>,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    },
    Press {
        element: String,
    },
    Set {
        element: String,
        value: String,
    },
    Focus {
        element: String,
    },
    /// Form B observation view with optional raster->encode cursor composition on a copy.
    ObserveView {
        request: ObserveViewRequest,
        #[serde(default)]
        cursor_mode: CursorCompositionMode,
    },
    /// Server-side clean-frame adaptive settle sampling, encoding only the final settled frame once.
    WaitSettle {
        before_observation_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_roi: Option<Rect>,
        stable_ms: u64,
        nochange_ms: u64,
        max_wait_ms: u64,
        sample_ms: u64,
        observe: ObserveViewRequest,
        #[serde(default)]
        cursor_mode: CursorCompositionMode,
    },
}

/// Execution receipt for Form B direct semantic actions (63a §1.5).
#[cfg(feature = "delivery")]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopDirectOutcome {
    pub ok: bool,
    /// `"window" | "shell" | "accessibility" | "global_input" | "mixed" | "none"`
    pub route: String,
    /// `"planned" | "pending" | "executed" | "partial" | "not_executed" | "interrupted" | "unknown"`
    pub state: String,
    pub executed: u32,
    /// `"confirmed" | "partial" | "unverifiable" | "suspected_noop" | "refused"`
    pub effect: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<DirectEvidenceItem>,
    #[serde(default)]
    pub settle: SettleOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<DirectWindowInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readback: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<DirectWindowInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<HeldInputs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup: Option<BatchCleanup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<DirectActionError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Response payload for `CoreIpcRequest::DesktopDirect`.
#[cfg(feature = "delivery")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopDirectResponse {
    Outcome(DesktopDirectOutcome),
    ObservationView {
        meta: ObservationMeta,
        #[serde(with = "serde_bytes")]
        image: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor_kind: Option<String>,
        #[serde(default)]
        pointer_visible: bool,
    },
    SettledObservation {
        settle: SettleOutcome,
        changed: bool,
        meaningful_change: bool,
        roi_changed: bool,
        #[serde(default)]
        full_changed: Option<bool>,
        window_changed: bool,
        samples: u32,
        elapsed_ms: u64,
        meta: ObservationMeta,
        #[serde(with = "serde_bytes")]
        image: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor_kind: Option<String>,
        #[serde(default)]
        pointer_visible: bool,
    },
}

/// Closed model-free request set. Approvals, model calls and credential access
/// stay local to their owning surfaces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CoreIpcRequest {
    Status,
    /// Lightweight display topology and pointer query without capturing screen pixels.
    ListMonitors,
    Observe(CaptureRequest),
    /// Read-only preview observation that remains available while Paused or
    /// Terminated and never updates execution state or `status.observation_id`.
    ObservePassive(CaptureRequest),
    /// Unified observation view supporting same-frame HD zoom (`source_id`) and
    /// optional bounded accessibility summaries.
    ObserveView(ObserveViewRequest),
    AcquireLease {
        holder: ClientIdentity,
        domain: InputDomain,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
    },
    ReleaseLease {
        lease_id: GrantId,
        holder: ClientIdentity,
    },
    Submit {
        lease: LeaseToken,
        envelope: Envelope,
        action: CoreAction,
    },
    Stop,
    Pause,
    Resume,
    ResetSession,
    UpdateCoexistence(CoexistencePolicy),
    Browser(BrowserCall),
    /// Cancels a single in-flight browser command and terminates its child process.
    BrowserCancel {
        command_id: Uuid,
        caller: ClientIdentity,
    },
    /// Form B capability query for direct desktop semantic actions.
    #[cfg(feature = "delivery")]
    DesktopDirectCapabilities,
    /// Form B direct desktop semantic action / observation / adaptive settle request.
    #[cfg(feature = "delivery")]
    DesktopDirect {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease: Option<LeaseToken>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        envelope: Option<Envelope>,
        request: DesktopDirect,
    },
    /// Preempts only the currently active in-flight batch/direct action and releases held
    /// inputs without latching emergency stop (`SessionState::Terminated`).
    #[cfg(feature = "delivery")]
    CancelActive {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease: Option<LeaseToken>,
    },
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopReport {
    pub latched_epoch: ExecutionEpoch,
    pub applied_prefix: usize,
    #[serde(default)]
    pub in_flight_unknown: bool,
    pub cleanup_confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreIpcResponse {
    Status {
        session: ControlStatus,
        coexistence: CoexistencePolicy,
        instance: InstanceMetadata,
        #[serde(default, skip_serializing_if = "ServiceCapabilities::is_empty")]
        capabilities: ServiceCapabilities,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route: Option<ResidentRouteInfo>,
    },
    Monitors(DisplayTopology),
    Observation {
        observation_id: u64,
        bounds: Rect,
        #[serde(with = "serde_bytes")]
        image: Vec<u8>,
        #[serde(default)]
        monitors: Vec<MonitorInfo>,
        #[serde(default)]
        active_window: Option<WindowInfo>,
        #[serde(default)]
        pointer: Option<PointerState>,
    },
    ObservationView {
        meta: ObservationMeta,
        #[serde(with = "serde_bytes")]
        image: Vec<u8>,
    },
    Submitted {
        receipt: ExecutionReceipt,
    },
    BatchSubmitted {
        receipt: BatchReceipt,
    },
    Planned {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observation_id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        planned_steps: Option<usize>,
    },
    LeaseGranted(LeaseToken),
    LeaseReleased,
    Stopped(StopReport),
    Browser(BrowserReceipt),
    #[cfg(feature = "delivery")]
    DesktopDirectCapabilities(DesktopDirectCapabilities),
    #[cfg(feature = "delivery")]
    DesktopDirect(DesktopDirectResponse),
    #[cfg(feature = "delivery")]
    ActiveCancelled {
        cancelled: bool,
        cleanup_confirmed: bool,
    },
    Accepted,
    Busy {
        owner: GrantOwner,
    },
    Error {
        code: IpcErrorCode,
        message: String,
    },
}
