//! The control owner serializes model, HUD and MCP requests for one session.

#[cfg(feature = "byok")]
use std::{sync::Arc, time::Duration};

#[cfg(feature = "byok")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "byok")]
use thiserror::Error;
#[cfg(feature = "byok")]
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::Instant,
};

pub use divekit_desktop::control::{
    authority, claim, coexistence, core_runtime, monitor_health, ActionPacing, Authority,
    BrowserRuntime, BrowserServiceAdapter, BrowserStopHub, BrowserStopSnapshot, ClaimError,
    ClientIdentity, CoexistencePolicy, CommandOutcome, ControlStatus, CoreControlConfig,
    CoreControlError, CoreControlHandle, CoreResultMsg, CoreSessionEvent, CoreTimings,
    DOUBLE_ESCAPE_WINDOW, DesktopClaim, Envelope, ExecutionEpoch, ExecutionMode, GlobalHotkeyEvent,
    GrantId, GrantLease, GrantOwner, HotkeyMonitorFault, HotkeyMonitorHealth, HotkeyMonitorState,
    InputDomain, LeaseError, LeaseToken, OperationMode, PHYSICAL_KEY_ALT, PHYSICAL_KEY_ALT_T,
    PHYSICAL_KEY_ESCAPE, PHYSICAL_KEY_T, PhysicalInputAction, PhysicalInputTracker, ProposalOrigin,
    SessionBoundary, SessionResetOutcome, SessionResetReason, SessionState, StopReport,
    canonical_hotkey_display, normalize_hotkey_chord, requires_physical_monitor,
    should_pause_on_monitor_failure,
};
#[cfg(feature = "byok")]
use divekit_desktop::control::idempotency;
#[cfg(all(test, feature = "byok"))]
mod coexistence_tests;
#[cfg(feature = "byok")]
pub mod block;
#[cfg(feature = "ego-service")]
pub mod browser;
#[cfg(feature = "byok")]
mod canvas;
pub mod desktop_ops;
#[cfg(feature = "byok")]
mod gate;
#[cfg(feature = "byok")]
mod instant;
#[cfg(feature = "byok")]
mod motion;
#[cfg(feature = "byok")]
mod native;
#[cfg(feature = "byok")]
mod owner;
#[cfg(feature = "byok")]
pub mod surface;
#[cfg(feature = "byok")]
pub mod validation;
#[cfg(feature = "byok")]
mod work;

#[cfg(feature = "byok")]
pub use block::{ActionBlock, ActionBlockStep, BlockOutcome};
#[cfg(feature = "ego-service")]
pub use browser::EgoBrowserAdapter;
#[cfg(feature = "byok")]
pub use owner::{
    PreviewError,
    admission::AdmissionDecision,
    review::{ReviewApproval, ReviewOrigin},
};
#[cfg(feature = "byok")]
pub use surface::{
    ControlSurfaceState, HudCapabilities, PendingApproval, SpeechListenFault, SpeechListenState,
    SpeechListenStatus,
};
#[cfg(feature = "byok")]
pub use validation::ControlValidation;

#[cfg(feature = "byok")]
use crate::audio::{AudioBackend, AudioError};
#[cfg(feature = "byok")]
use crate::desktop::{
    CaptureRequest, DesktopBackend, DesktopError, MouseButton, NormPoint, Observation, Receipt,
    Rect,
};
#[cfg(feature = "byok")]
use crate::models::{ModelBundle, ModelError, Target, Verdict};
#[cfg(feature = "byok")]
use crate::overlay::{ConfirmPreview, HudTarget, Overlay, OverlayError, OverlayShape};

#[cfg(feature = "byok")]
mod byok_control {
    use super::*;

/// Stamped at ingress, never deserialized from a tool call or IPC payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandOrigin {
    Cli,
    Tui,
    LocalText,
    ProvisionalSpeech,
    CommittedSpeech,
    Model,
    Mcp,
    Acp,
}

impl CommandOrigin {
    pub fn can_remember(self) -> bool {
        matches!(
            self,
            Self::Cli | Self::Tui | Self::LocalText | Self::CommittedSpeech
        )
    }
}

/// Keep the original generation and scene revision across asynchronous work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Action,
    SceneDelta,
    SemanticAction,
}

pub type Fragment = String;
pub type Reason = String;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Update {
    Begin(Kind),
    Delta(Fragment),
    Ready(Action),
    Block(ActionBlock),
    Cancelled(Reason),
    SceneDelta {
        base_revision: u64,
        changes: Vec<OverlayShape>,
    },
    SemanticAction {
        intent: String,
        target: String,
        expected_effect: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Move {
        target: Target,
    },
    Click {
        target: Target,
        button: MouseButton,
        count: u8,
    },
    MouseDown {
        target: Option<Target>,
        button: MouseButton,
    },
    MouseUp {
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
    Wait(Duration),
    Stop,
    Circle {
        center: NormPoint,
        radius_px: f64,
    },
    Box {
        bounds: Rect,
    },
    Arrow {
        from: NormPoint,
        to: NormPoint,
    },
    Label {
        at: NormPoint,
        text: String,
    },
    Clear,
}

/// A pinned pixel and its optional target box in virtual desktop coordinates.
pub type ResolvedTarget = HudTarget;

/// Targets are pinned in virtual desktop pixels on one authoritative capture.
/// No variant can send a query back to the motor after confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAction {
    pub observation_id: u64,
    pub bounds: Rect,
    pub step: ResolvedStep,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedStep {
    Move(ResolvedTarget),
    Click {
        target: ResolvedTarget,
        button: MouseButton,
        count: u8,
    },
    MouseDown {
        target: Option<ResolvedTarget>,
        button: MouseButton,
    },
    MouseUp {
        target: Option<ResolvedTarget>,
        button: MouseButton,
    },
    Drag {
        from: ResolvedTarget,
        to: ResolvedTarget,
    },
    Scroll {
        target: ResolvedTarget,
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
    Wait(Duration),
    LaunchApp(String),
    OpenUrl(String),
    FocusWindow(String),
}

impl ResolvedAction {
    pub fn preview(&self) -> Option<ConfirmPreview> {
        match self.step {
            ResolvedStep::Move(target)
            | ResolvedStep::Click { target, .. }
            | ResolvedStep::MouseDown {
                target: Some(target),
                ..
            }
            | ResolvedStep::MouseUp {
                target: Some(target),
                ..
            }
            | ResolvedStep::Scroll { target, .. } => Some(ConfirmPreview::target(target)),
            ResolvedStep::Drag { from, to } => Some(ConfirmPreview::drag(from.point, to.point)),
            _ => None,
        }
    }

    pub fn planned(&self) -> ResultMsg {
        ResultMsg::Planned {
            observation_id: self.observation_id,
            preview: self.preview(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gate {
    Allow,
    /// Expiry cancels the pending action. Only the matching HUD review can confirm.
    Review {
        deadline: Instant,
        review_id: u64,
    },
    Block(Reason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResultMsg {
    Block(BlockOutcome),
    Batch(divekit_contract::BatchReceipt),
    Planned {
        observation_id: u64,
        preview: Option<ConfirmPreview>,
    },
    /// Input already occurred. A failed follow-up capture must not trigger a retry.
    AppliedUnverified {
        receipt: Receipt,
        reason: Reason,
    },
    Executed {
        receipt: Receipt,
        timings: Timings,
    },
    Verified(Evidence),
    Failed(Reason),
    Nack {
        reason: Reason,
        current_generation: u64,
        current_revision: u64,
    },
}

impl ResultMsg {
    /// Shared structured tool output. Presentation labels and input text stay local.
    pub fn wire_payload(&self) -> serde_json::Value {
        use serde_json::json;
        match self {
            Self::Block(outcome) => json!({"status":"block", "outcome":outcome}),
            Self::Batch(receipt) => json!({"status":"batch", "receipt":receipt}),
            Self::Planned { observation_id, .. } => json!({
                "status":"planned", "observation_id":observation_id
            }),
            Self::AppliedUnverified { receipt, reason } => json!({
                "status":"applied_unverified", "observation_id":receipt.observation_id,
                "reason":reason, "retryable":false
            }),
            Self::Executed { receipt, timings } => json!({
                "status":"executed", "observation_id":receipt.observation_id,
                "queued_ms":timings.queued.as_millis(), "grounding_ms":timings.grounding.map(|t| t.as_millis()),
                "execution_ms":timings.execution.as_millis()
            }),
            Self::Verified(evidence) => json!({
                "status":"verified", "observation_id":evidence.observation_id,
                "verdict":evidence.verdict, "elapsed_ms":evidence.elapsed.as_millis()
            }),
            Self::Failed(reason) => json!({"status":"failed", "reason":reason}),
            Self::Nack {
                reason,
                current_generation,
                current_revision,
            } => json!({
                "status":"nack", "reason":reason, "current_generation":current_generation,
                "current_revision":current_revision
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timings {
    pub queued: Duration,
    pub grounding: Option<Duration>,
    pub execution: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub observation_id: u64,
    pub verdict: Verdict,
    pub elapsed: Duration,
}

/// Read-only output for a local session. Transports choose how to display it.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    State(SessionState),
    Text(String),
    Error(String),
}

#[derive(Clone, Debug)]
pub struct ControlConfig {
    pub memory: crate::config::MemoryConfig,
    pub execution_mode: ExecutionMode,
    pub pacing: ActionPacing,
    pub coexistence: CoexistencePolicy,
    pub action_block_enabled: bool,
    pub motion_trail: bool,
    pub wake_enabled: bool,
    pub wake_words: Vec<String>,
    pub early_asr_ms: u64,
    pub min_silence_ms: u64,
    pub min_speech_ms: u64,
    /// Whether starting to speak interrupts the running task
    /// (`audio_input.duplex.barge_in`).
    pub barge_in: bool,
    pub max_session_micro_usd: Option<u64>,
    pub deadband_px: f64,
    /// Active physical E-stop shortcut binding (from `ui.hotkeys.estop`).
    pub estop_hotkey: Option<String>,
    /// Active physical summon shortcut binding (from `ui.hotkeys.summon`).
    pub summon_hotkey: Option<String>,
    /// Active physical human-takeover shortcut binding (from `ui.hotkeys.takeover`).
    pub takeover_hotkey: Option<String>,
    /// Active physical push-to-talk shortcut binding (from `audio_input.ptt_shortcut`).
    pub ptt_hotkey: Option<String>,
    /// Physical double-Escape window (`Duration::ZERO` disables double-Escape E-stop).
    pub double_escape_window: Duration,
    /// Whether assistant power starts active (`true` for CLI/legacy, `false` for embedded desktop).
    pub start_powered_on: bool,
    pub review_timeout: Duration,
    pub model_timeout: Duration,
    pub capture: CaptureRequest,
}

pub const DEFAULT_DOUBLE_ESCAPE_WINDOW: Duration = DOUBLE_ESCAPE_WINDOW;

impl Default for ControlConfig {
    fn default() -> Self {
        Self::from(&crate::config::ControlSettings::default())
    }
}

impl From<&crate::config::AppConfig> for ControlConfig {
    fn from(app: &crate::config::AppConfig) -> Self {
        let non_empty = |s: &str| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let estop_hotkey = non_empty(&app.ui.hotkeys.estop);
        let summon_hotkey = non_empty(&app.ui.hotkeys.summon);
        let takeover_hotkey = non_empty(&app.ui.hotkeys.takeover);
        let ptt_hotkey = app
            .resolve_audio_input(None, None, false)
            .ok()
            .and_then(|r| non_empty(&r.effective.ptt_shortcut));
        Self {
            memory: app.memory.clone(),
            barge_in: barge_in(app),
            // H09: single source of truth for pointer trail (`ui.feedback.pointer_trail`),
            // never clobbering saved feedback preference with legacy `ui.motion_trail`.
            motion_trail: app.ui.feedback.pointer_trail,
            estop_hotkey,
            summon_hotkey,
            takeover_hotkey,
            ptt_hotkey,
            double_escape_window: if app.ui.hotkeys.double_escape_estop {
                DEFAULT_DOUBLE_ESCAPE_WINDOW
            } else {
                Duration::ZERO
            },
            start_powered_on: true,
            ..Self::from(&app.control)
        }
    }
}

/// The part of [`ControlConfig`] that shapes local listening.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeechInputConfig {
    pub wake_enabled: bool,
    pub wake_words: Vec<String>,
    pub early_asr_ms: u64,
    pub min_silence_ms: u64,
    pub min_speech_ms: u64,
    pub barge_in: bool,
}

impl From<&crate::config::AppConfig> for SpeechInputConfig {
    fn from(app: &crate::config::AppConfig) -> Self {
        let settings = &app.control;
        Self {
            wake_enabled: settings.wake_enabled,
            wake_words: settings.wake_words.clone(),
            early_asr_ms: settings.early_asr_ms,
            min_silence_ms: settings.min_silence_ms,
            min_speech_ms: settings.min_speech_ms,
            barge_in: barge_in(app),
        }
    }
}

fn barge_in(app: &crate::config::AppConfig) -> bool {
    app.resolve_audio_input(None, None, false)
        .map_or_else(|_| kiki_dive_contract::EffectiveDuplex::default(), |r| r.effective.duplex)
        .barge_in
}

impl From<&crate::config::ControlSettings> for ControlConfig {
    fn from(settings: &crate::config::ControlSettings) -> Self {
        let model_timeout = match settings.model_timeout_secs {
            Some(0) => Duration::ZERO,
            Some(secs) => Duration::from_secs(secs),
            None => Duration::from_secs(60),
        };
        Self {
            memory: Default::default(),
            execution_mode: settings.execution_mode,
            pacing: settings.pacing,
            coexistence: settings.coexistence,
            action_block_enabled: settings.action_block_enabled,
            motion_trail: false,
            wake_enabled: settings.wake_enabled,
            wake_words: settings.wake_words.clone(),
            early_asr_ms: settings.early_asr_ms,
            min_silence_ms: settings.min_silence_ms,
            min_speech_ms: settings.min_speech_ms,
            barge_in: kiki_dive_contract::EffectiveDuplex::default().barge_in,
            max_session_micro_usd: settings.max_session_micro_usd,
            deadband_px: f64::from(settings.coexistence.deadband_px),
            estop_hotkey: Some(coexistence::PHYSICAL_KEY_ESTOP.to_owned()),
            summon_hotkey: None,
            takeover_hotkey: None,
            ptt_hotkey: None,
            double_escape_window: DEFAULT_DOUBLE_ESCAPE_WINDOW,
            start_powered_on: true,
            review_timeout: Duration::from_secs(10),
            model_timeout,
            capture: CaptureRequest {
                monitor_id: settings.monitor_id.clone(),
                ..Default::default()
            },
        }
    }
}

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("Control session is unavailable")]
    Unavailable,
    #[error("Action blocked by session state")]
    Blocked(SessionState),
    #[error("Control busy (owned by {0:?})")]
    Busy(GrantOwner),
    #[error("Lease rejected ({code}): {message}")]
    LeaseRejected {
        code: divekit_contract::IpcErrorCode,
        message: String,
    },
    #[error("Background-strict mode requires directed or isolated input; shared foreground injection is denied")]
    BackgroundStrictDenied,
    #[error("Input cleanup pending after stop at epoch {epoch}: {detail}", epoch = .0.latched_epoch.0, detail = .0.cleanup_error.as_deref().unwrap_or("unconfirmed"))]
    CleanupPending(Box<divekit_contract::StopReport>),
    #[error("Invalid control request: {0}")]
    InvalidRequest(String),
    #[error("Stale observation binding: {0}")]
    StaleBinding(String),
    #[error("roi must fit inside the display bounds in virtual desktop pixels")]
    InvalidRoi {
        monitor_id: Option<String>,
        bounds: Rect,
    },
    #[error(transparent)]
    Desktop(#[from] DesktopError),
    #[error(transparent)]
    Overlay(#[from] OverlayError),
    #[error(transparent)]
    Audio(#[from] AudioError),
    #[error(transparent)]
    Model(#[from] ModelError),
}

impl From<CoreControlError> for ControlError {
    fn from(error: CoreControlError) -> Self {
        match error {
            CoreControlError::Unavailable => Self::Unavailable,
            CoreControlError::Blocked(state) => Self::Blocked(state),
            CoreControlError::Busy(owner) => Self::Busy(owner),
            CoreControlError::LeaseRejected { code, message } => Self::LeaseRejected { code, message },
            CoreControlError::BackgroundStrictDenied => Self::BackgroundStrictDenied,
            CoreControlError::CleanupPending(report) => Self::CleanupPending(Box::new(report)),
            CoreControlError::InvalidRequest(reason) => Self::InvalidRequest(reason),
            CoreControlError::StaleBinding(reason) => Self::StaleBinding(reason),
            CoreControlError::InvalidRoi { monitor_id, bounds } => Self::InvalidRoi { monitor_id, bounds },
            CoreControlError::Desktop(error) => Self::Desktop(error),
            CoreControlError::Claim(_) | CoreControlError::ConfirmationRequired => Self::InvalidRequest(error.to_string()),
        }
    }
}

impl From<divekit_contract::ContractError> for ControlError {
    fn from(error: divekit_contract::ContractError) -> Self {
        Self::InvalidRequest(error.to_string())
    }
}

pub(crate) fn blocked(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Paused
            | SessionState::Terminated
            | SessionState::Editing
            | SessionState::Reviewing
    )
}

pub(super) type Reply<T> = oneshot::Sender<Result<T, ControlError>>;

pub(super) enum CommandReply {
    Accepted(Reply<()>),
    Terminal(Reply<CommandOutcome>),
}

impl CommandReply {
    pub(super) fn reject(self, error: ControlError) {
        match self {
            Self::Accepted(tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Terminal(tx) => {
                let _ = tx.send(Err(error));
            }
        }
    }
}

// Session controls stay available while a serialized desktop operation is pending.
pub(super) enum Control {
    Status(Reply<ControlStatus>),
    ClientStatus(Reply<ControlStatus>),
    ValidateSourceObservation(u64, Reply<ControlStatus>),
    PublishObservation(
        SessionBoundary,
        Box<crate::desktop::StagedObservation>,
        Option<Rect>,
        Reply<Observation>,
    ),
    Subscribe(Reply<broadcast::Receiver<SessionEvent>>),
    SubscribeHotkeys(Reply<broadcast::Receiver<GlobalHotkeyEvent>>),
    Command(CommandOrigin, String, CommandReply),
    ResetSession(SessionResetReason, Reply<SessionResetOutcome>),
    Pause(Reply<()>),
    SetExecutionMode(ExecutionMode, Reply<()>),
    SetPacing(ActionPacing, Reply<()>),
    SetCursorMotion(crate::desktop::CursorMotionPolicy, Reply<()>),
    Coexistence(Reply<CoexistencePolicy>),
    SetCoexistence(CoexistencePolicy, Reply<CoexistencePolicy>),
    SetEstopConfig {
        hotkey: Option<String>,
        double_escape_window: Duration,
        reply: Reply<()>,
    },
    SetHotkeysConfig {
        summon: Option<String>,
        takeover: Option<String>,
        ptt: Option<String>,
        estop: Option<String>,
        double_escape_window: Duration,
        reply: Reply<()>,
    },
    SetAssistantPower {
        active: bool,
        enable_byok_background: bool,
        reply: Reply<()>,
    },
    SetSpeechTextForwardOnly {
        enabled: bool,
        reply: Reply<()>,
    },
    EnsureSpeechListening {
        reply: Reply<bool>,
    },
    StopSpeechListening {
        reply: Reply<()>,
    },
    RebindModels {
        listening: Option<(Arc<dyn crate::models::Speech>, bool)>,
        brain_update: Option<(Arc<dyn crate::models::Brain>, crate::models::ModelCapabilities)>,
        audio: Option<Arc<dyn AudioBackend>>,
        reply: Reply<bool>,
    },
    AssistantRuntime(Reply<OwnerAssistantRuntime>),
    SetMotionTrail(bool, Reply<()>),
    SetMuted(bool, Reply<()>),
    ReloadMemory(Reply<()>),
    Stop(Reply<()>),
    StopReport(Reply<divekit_contract::StopReport>),
    Interrupt(Envelope, Update, Reply<ResultMsg>),
    SetSpeechInput(SpeechInputConfig, Reply<()>),
    BrowserRun(bool),
    Cancel(u64, Reply<()>),
    PreviewFeedback(
        Option<Box<divekit_contract::InputFeedbackConfig>>,
        oneshot::Sender<Result<(), PreviewError>>,
    ),
    AnswerApproval {
        approval_id: uuid::Uuid,
        approve: bool,
        reply: Reply<()>,
    },
    CancelCommand {
        owner: Option<GrantOwner>,
        command_id: Option<String>,
        reply: Reply<bool>,
    },
    CancelActive(Option<Box<LeaseToken>>, Reply<(bool, bool)>),
    BeginEdit(Reply<()>),
    Resume(Reply<()>),
    ReconnectMonitor(Reply<()>),
    AcquireGrant(
        GrantOwner,
        Option<std::time::Duration>,
        Reply<Result<GrantLease, GrantOwner>>,
    ),
    ReleaseGrant(GrantId, Option<Reply<()>>),
    AcquireLease {
        holder: ClientIdentity,
        domain: InputDomain,
        ttl: Option<std::time::Duration>,
        peer_pid: Option<u32>,
        reply: Reply<Result<LeaseToken, GrantOwner>>,
    },
    ReleaseLease {
        lease_id: GrantId,
        holder: ClientIdentity,
        reply: Reply<bool>,
    },
}

pub(super) enum Request {
    Observe(SessionBoundary, CaptureRequest, Option<Rect>, Reply<Observation>),
    Submit(
        Instant,
        Option<GrantOwner>,
        Option<Box<LeaseToken>>,
        Envelope,
        Update,
        Reply<ResultMsg>,
    ),
    SubmitCore(
        Instant,
        Option<GrantOwner>,
        Option<Box<LeaseToken>>,
        Envelope,
        divekit_contract::CoreAction,
        Reply<ResultMsg>,
    ),
    Direct {
        lease: Option<Box<LeaseToken>>,
        envelope: Option<Envelope>,
        request: divekit_contract::DesktopDirect,
        reply: Reply<divekit_contract::DesktopDirectResponse>,
    },
}

/// Read-only outcome of a physical confirmation attempt.
pub type ReviewOutcome = (u64, Result<ResultMsg, Arc<ControlError>>);

/// Optional process-level adapters injected by the executable or daemon host.
#[derive(Clone, Default)]
pub struct ControlRuntime {
    pub pricing: Option<Arc<dyn Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync>>,
    pub session_meter: Option<crate::models::SessionMeter>,
    pub telemetry: Option<(Arc<dyn crate::telemetry::TelemetrySink>, String, String)>,
    pub tray: Option<Arc<dyn crate::tray::TrayHost>>,
    pub handle_panel_locally: bool,
    #[cfg(feature = "byok")]
    pub event_hub: Option<crate::delivery::RuntimeEventHub>,
    #[cfg(feature = "audio")]
    pub duplex_gate: Option<Arc<crate::audio::AudioDuplexGate>>,
    #[cfg(feature = "voice-hub")]
    pub voice_runtime: Option<Arc<crate::models::voice::VoiceRuntime>>,
}

/// Clones address the same owner. Only start_control creates a session.
#[derive(Clone)]
pub struct ControlHandle {
    controls: mpsc::Sender<Control>,
    requests: mpsc::Sender<Request>,
    outcomes: broadcast::Sender<ReviewOutcome>,
    surface: watch::Receiver<ControlSurfaceState>,
    approvers: Arc<std::sync::atomic::AtomicUsize>,
    desktop: Arc<dyn DesktopBackend>,
    direct_host: desktop_ops::DirectHost,
    boundary: Arc<std::sync::Mutex<SessionBoundary>>,
    browser_stop_hub: Arc<BrowserStopHub>,
    lease_end_hook: Arc<std::sync::Mutex<Option<Arc<dyn Fn(GrantId) + Send + Sync>>>>,
    external_local_write_active: Arc<std::sync::Mutex<Option<Arc<dyn Fn() -> bool + Send + Sync>>>>,
    last_stop_was_physical_estop: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(feature = "byok")]
    event_hub: Option<crate::delivery::RuntimeEventHub>,
    service_instance_id: uuid::Uuid,
}

/// Declares that a local window is showing pending approvals. While one is held,
/// step confirmation asks there instead of refusing outright.
pub struct ApproverGuard(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ApproverGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl std::fmt::Debug for ControlHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlHandle")
            .field("service_instance_id", &self.service_instance_id)
            .finish()
    }
}

pub async fn start_control(
    config: ControlConfig,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    audio: Option<Arc<dyn AudioBackend>>,
    models: ModelBundle,
) -> Result<ControlHandle, ControlError> {
    ControlHandle::start_with_runtime(
        config,
        desktop,
        overlay,
        audio,
        models,
        ControlRuntime::default(),
    )
    .await
}

impl ControlHandle {
    pub async fn start_with_runtime(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        runtime: ControlRuntime,
    ) -> Result<Self, ControlError> {
        Self::start_with_runtime_and_direct_mode(
            config,
            desktop,
            overlay,
            audio,
            models,
            runtime,
            desktop_ops::DesktopDirectHostMode::Auto,
        )
        .await
    }

    /// Starts a control owner with an explicit `DesktopDirect` execution host.
    /// Production callers use `Auto` (native Win32 host on Windows); deterministic
    /// tests inject `Backend` to exercise the full IPC path against a fake desktop.
    pub async fn start_with_runtime_and_direct_mode(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        runtime: ControlRuntime,
        direct_mode: desktop_ops::DesktopDirectHostMode,
    ) -> Result<Self, ControlError> {
        crate::desktop::register_first_motion_hook(crate::models::motor::telemetry::record_first_motion);
        #[cfg(target_os = "macos")]
        crate::desktop::macos::register_hover_wake_hook(crate::overlay::NativeOverlay::wake_hover);
        ControlValidation::model_timeout(config.model_timeout)?;
        if !config.deadband_px.is_finite() || config.deadband_px < 0. {
            return Err(ControlError::InvalidRequest(
                "Invalid pointer deadband".into(),
            ));
        }
        let (controls, control_rx) = mpsc::channel(32);
        let (requests, request_rx) = mpsc::channel(32);
        let hud = overlay.events();
        let service_instance_id = uuid::Uuid::new_v4();
        let direct_host = desktop_ops::DirectHost::new(direct_mode, desktop.clone());
        #[cfg(feature = "byok")]
        let event_hub = runtime.event_hub.clone();
        let mut owner = owner::Owner::new(
            config,
            desktop.clone(),
            overlay,
            audio,
            models,
            runtime,
            service_instance_id,
            direct_host.clone(),
        );
        // Subscribe synchronously so a broadcast backend cannot lose a stop
        // between handle delivery and the first poll of the owner task.
        let inputs = desktop.events_claiming(owner.hotkey_claims());
        let outcomes = owner.outcomes.clone();
        let surface = owner.surface();
        let approvers = owner.approvers();
        let boundary = owner.boundary();
        let browser_stop_hub = owner.browser_stop_hub();
        let lease_end_hook = owner.lease_end_hook();
        let external_local_write_active = owner.external_local_write_active();
        let last_stop_was_physical_estop = owner.last_stop_was_physical_estop();
        owner.listen();
        owner.present().await?;
        owner.refresh_local_panel();
        tokio::spawn(owner.run(control_rx, request_rx, inputs, hud));
        Ok(Self {
            controls,
            requests,
            outcomes,
            surface,
            approvers,
            desktop,
            direct_host,
            boundary,
            browser_stop_hub,
            lease_end_hook,
            external_local_write_active,
            last_stop_was_physical_estop,
            #[cfg(feature = "byok")]
            event_hub,
            service_instance_id,
        })
    }
}

async fn ask<T, M>(
    sender: &mpsc::Sender<M>,
    message: impl FnOnce(Reply<T>) -> M,
) -> Result<T, ControlError> {
    let (tx, rx) = oneshot::channel();
    sender
        .send(message(tx))
        .await
        .map_err(|_| ControlError::Unavailable)?;
    rx.await.map_err(|_| ControlError::Unavailable)?
}

/// Snapshot of the resident `Owner`'s real assistant runtime activities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnerAssistantRuntime {
    pub assistant_power_active: bool,
    pub byok_background_enabled: bool,
    pub speech_capable: bool,
    pub speech_listening: bool,
    pub playback_active: bool,
}

impl ControlHandle {
    pub fn service_instance_id(&self) -> uuid::Uuid {
        self.service_instance_id
    }

    pub fn browser_stop_hub(&self) -> Arc<BrowserStopHub> {
        self.browser_stop_hub.clone()
    }

    /// True only when the most recent `Terminated` transition originated from a
    /// real physical emergency-stop hotkey rather than a normal `session_stop` / API stop.
    #[must_use]
    pub fn last_stop_was_physical_estop(&self) -> bool {
        self.last_stop_was_physical_estop
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Register a synchronous callback invoked whenever the control owner
    /// expires a TTL lease or reclaims a dead-holder lease.
    pub fn set_on_lease_ended(&self, hook: Arc<dyn Fn(GrantId) + Send + Sync>) {
        *self
            .lease_end_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Register a lightweight probe reporting whether another in-process local
    /// writer (e.g. `divekit-devices::DeviceRuntime`) currently holds active write
    /// authority on `PhysicalDomainKey::Local`, so coexistence `auto_yield`
    /// reacts to human pointer/keyboard motion during device writes as well.
    pub fn set_external_local_write_active(&self, probe: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self
            .external_local_write_active
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(probe);
    }

    /// Live hotkey, speech, approval and HUD state for the local UI.
    pub fn surface(&self) -> watch::Receiver<ControlSurfaceState> {
        self.surface.clone()
    }

    /// Applies wake-word and endpointing settings to the running listener.
    pub async fn set_speech_input(&self, input: SpeechInputConfig) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetSpeechInput(input, tx)).await
    }

    /// Shows on the HUD that a browser script started or ended.
    pub fn note_browser_run(&self, running: bool) {
        if let Err(mpsc::error::TrySendError::Full(note)) =
            self.controls.try_send(Control::BrowserRun(running))
        {
            let controls = self.controls.clone();
            tokio::spawn(async move {
                let _ = controls.send(note).await;
            });
        }
    }

    pub fn register_approver(&self) -> ApproverGuard {
        self.approvers
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        ApproverGuard(self.approvers.clone())
    }

    /// Demonstrates the HUD on the primary display, with `config` or the look in
    /// use, and returns when it is over. No real input is involved.
    pub async fn preview_feedback(
        &self,
        config: Option<divekit_contract::InputFeedbackConfig>,
    ) -> Result<(), PreviewError> {
        if let Some(config) = &config {
            config.validate().map_err(PreviewError::InvalidConfig)?;
        }
        let (tx, rx) = oneshot::channel();
        self.controls
            .send(Control::PreviewFeedback(config.map(Box::new), tx))
            .await
            .map_err(|_| PreviewError::Unavailable)?;
        rx.await.unwrap_or(Err(PreviewError::Unavailable))
    }

    /// The local user's answer to [`ControlSurfaceState::pending_approval`].
    /// Only the desktop app may relay it. It must never be wired to a tool, a
    /// bridge or any other route that a model or a remote caller can reach.
    pub async fn answer_approval(
        &self,
        approval_id: uuid::Uuid,
        approve: bool,
    ) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::AnswerApproval {
            approval_id,
            approve,
            reply: tx,
        })
        .await
    }

    /// Shared resident `RuntimeEventHub` attached at daemon startup (H10),
    /// available for read-only feedback/state subscribers even without delivery SQLite.
    #[cfg(feature = "byok")]
    pub fn event_hub(&self) -> Option<crate::delivery::RuntimeEventHub> {
        self.event_hub.clone()
    }

    pub async fn set_cursor_motion(
        &self,
        policy: crate::desktop::CursorMotionPolicy,
    ) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetCursorMotion(policy, tx)).await
    }

    pub fn boundary_snapshot(&self) -> SessionBoundary {
        self.boundary
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> Result<Observation, ControlError> {
        self.desktop
            .observe_passive(request)
            .await
            .map_err(Into::into)
    }

    /// Lightweight display topology and pointer query without capturing pixels.
    pub async fn display_topology(&self) -> Result<divekit_contract::DisplayTopology, ControlError> {
        self.desktop.display_topology().await.map_err(Into::into)
    }

    pub async fn events(&self) -> Result<broadcast::Receiver<SessionEvent>, ControlError> {
        ask(&self.controls, Control::Subscribe).await
    }

    pub async fn status(&self) -> Result<ControlStatus, ControlError> {
        ask(&self.controls, Control::Status).await
    }

    /// The implicit MCP envelope must name the client's view during dialogue.
    pub(crate) async fn client_status(&self) -> Result<ControlStatus, ControlError> {
        ask(&self.controls, Control::ClientStatus).await
    }

    pub async fn observe(&self, request: CaptureRequest) -> Result<Observation, ControlError> {
        self.observe_off_queue(request, None).await
    }

    /// Validate the requested crop before publishing the full action frame.
    pub async fn observe_roi(
        &self,
        request: CaptureRequest,
        roi: Rect,
    ) -> Result<Observation, ControlError> {
        self.observe_off_queue(request, Some(roi)).await
    }

    async fn observe_passive_with_roi(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<Observation, ControlError> {
        let monitor_id = request.monitor_id.clone();
        let obs = self.desktop.observe_passive(request).await?;
        if let Some(roi) = roi {
            let bounds = obs.bounds;
            if roi.width == 0
                || roi.height == 0
                || !bounds.contains(roi.x, roi.y)
                || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
                || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
            {
                return Err(ControlError::InvalidRoi { monitor_id, bounds });
            }
        }
        Ok(obs)
    }

    async fn observe_off_queue(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<Observation, ControlError> {
        let boundary = self.boundary_snapshot();
        // H6: In Paused/Terminated/Editing/Reviewing states, always allow read-only
        // passive screen capture without issuing a writable observation ticket.
        if blocked(boundary.state) {
            return self.observe_passive_with_roi(request, roi).await;
        }
        if !self.desktop.supports_staged_observe() {
            return ask(&self.requests, |tx| {
                Request::Observe(boundary, request, roi, tx)
            })
            .await;
        }
        let staged = self.desktop.capture_staged(request.clone()).await?;
        if let Some(roi) = roi {
            let bounds = staged.bounds;
            if roi.width == 0
                || roi.height == 0
                || !bounds.contains(roi.x, roi.y)
                || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
                || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
            {
                return Err(ControlError::InvalidRoi {
                    monitor_id: staged.monitor_id,
                    bounds,
                });
            }
        }
        let after = self.boundary_snapshot();
        if after.session_id != boundary.session_id
            || after.generation_id != boundary.generation_id
        {
            return Err(ControlError::Blocked(after.state));
        }
        if after.execution_epoch != boundary.execution_epoch || blocked(after.state) {
            return self.observe_passive_with_roi(request, roi).await;
        }
        ask(&self.controls, |tx| {
            Control::PublishObservation(boundary, Box::new(staged), roi, tx)
        })
        .await
    }

    /// Compatibility entry point: acknowledge a prompt once its stream opens.
    pub async fn command(&self, text: String) -> Result<(), ControlError> {
        ask(&self.controls, |tx| {
            Control::Command(CommandOrigin::LocalText, text, CommandReply::Accepted(tx))
        })
        .await
    }

    /// A grant holder waits through review, tool feedback and playback.
    pub async fn command_with_origin(
        &self,
        origin: CommandOrigin,
        text: String,
    ) -> Result<CommandOutcome, ControlError> {
        ask(&self.controls, |tx| {
            Control::Command(origin, text, CommandReply::Terminal(tx))
        })
        .await
    }

    pub async fn reset_session(
        &self,
        reason: SessionResetReason,
    ) -> Result<SessionResetOutcome, ControlError> {
        ask(&self.controls, |tx| Control::ResetSession(reason, tx)).await
    }

    /// A proposal requiring review returns a Nack without applying it. Only a
    /// matching local confirmation can resume that specific proposal. When the
    /// active overlay does not support local confirmation
    /// (`!supports_confirmation()`), confirmation-gated proposals return
    /// [`ResultMsg::Failed`] immediately without entering
    /// [`SessionState::Reviewing`] or applying input.
    pub async fn submit(
        &self,
        envelope: Envelope,
        update: Update,
    ) -> Result<ResultMsg, ControlError> {
        self.submit_internal(None, envelope, update).await
    }

    /// Acquires `owner` inside [`Authority`] for the duration of the submission (including
    /// pending desktop review if one opens) and releases it once settled.
    pub async fn submit_with_owner(
        &self,
        owner: GrantOwner,
        envelope: Envelope,
        update: Update,
    ) -> Result<ResultMsg, ControlError> {
        self.submit_internal(Some(owner), envelope, update).await
    }

    async fn submit_internal(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> Result<ResultMsg, ControlError> {
        if matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_)) {
            return ask(&self.controls, |tx| {
                Control::Interrupt(envelope, update, tx)
            })
            .await;
        }
        let queued_at = Instant::now();
        ask(&self.requests, |tx| {
            Request::Submit(queued_at, owner, None, envelope, update, tx)
        })
        .await
    }

    pub async fn acquire_grant(
        &self,
        owner: GrantOwner,
        ttl: Option<std::time::Duration>,
    ) -> Result<Result<GrantLease, GrantOwner>, ControlError> {
        ask(&self.controls, |tx| Control::AcquireGrant(owner, ttl, tx)).await
    }

    pub async fn release_grant(&self, id: GrantId) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::ReleaseGrant(id, Some(tx))).await
    }

    pub fn try_release_grant(&self, id: GrantId) {
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(msg)) =
            self.controls.try_send(Control::ReleaseGrant(id, None))
        {
            let controls = self.controls.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = controls.send(msg).await;
                });
            }
        }
    }

    /// Observing review results grants no authority to approve a proposal.
    ///
    /// ```compile_fail
    /// async fn forge(handle: &kiki_dive_runtime::control::ControlHandle) {
    ///     handle.confirm_review(1).await.unwrap();
    /// }
    /// ```
    pub fn review_outcomes(&self) -> broadcast::Receiver<ReviewOutcome> {
        self.outcomes.subscribe()
    }

    pub async fn cancel_review(&self, review_id: u64) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::Cancel(review_id, tx)).await
    }

    /// Cancels only the currently executing desktop command when it matches the
    /// optional `owner` and `command_id`, releasing its grant and returning the
    /// session to `Ready` without stopping the session or blocking siblings.
    pub async fn cancel_active_command(
        &self,
        owner: Option<GrantOwner>,
        command_id: Option<String>,
    ) -> Result<bool, ControlError> {
        ask(&self.controls, |tx| Control::CancelCommand {
            owner,
            command_id,
            reply: tx,
        })
        .await
    }

    pub async fn begin_edit(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::BeginEdit).await
    }

    /// Reopen a failed backend stream. Resuming still requires a physical
    /// event from the replacement monitor and a separate resume request.
    pub async fn reconnect_monitor(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::ReconnectMonitor).await
    }

    pub async fn resume(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::Resume).await
    }

    pub async fn pause(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::Pause).await
    }

    pub async fn set_execution_mode(&self, mode: ExecutionMode) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetExecutionMode(mode, tx)).await
    }

    pub async fn set_pacing(&self, pacing: ActionPacing) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetPacing(pacing, tx)).await
    }

    pub async fn coexistence_policy(&self) -> Result<CoexistencePolicy, ControlError> {
        ask(&self.controls, Control::Coexistence).await
    }

    pub async fn set_coexistence_policy(
        &self,
        policy: CoexistencePolicy,
    ) -> Result<CoexistencePolicy, ControlError> {
        ask(&self.controls, |tx| Control::SetCoexistence(policy, tx)).await
    }

    pub async fn set_estop_config(
        &self,
        hotkey: Option<String>,
        double_escape_window: Duration,
    ) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetEstopConfig {
            hotkey,
            double_escape_window,
            reply: tx,
        })
        .await
    }

    pub async fn set_hotkeys_config(
        &self,
        summon: Option<String>,
        takeover: Option<String>,
        ptt: Option<String>,
        estop: Option<String>,
        double_escape_window: Duration,
    ) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetHotkeysConfig {
            summon,
            takeover,
            ptt,
            estop,
            double_escape_window,
            reply: tx,
        })
        .await
    }

    pub async fn set_assistant_power(
        &self,
        active: bool,
        enable_byok_background: bool,
    ) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetAssistantPower {
            active,
            enable_byok_background,
            reply: tx,
        })
        .await
    }

    pub async fn set_speech_text_forward_only(&self, enabled: bool) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetSpeechTextForwardOnly {
            enabled,
            reply: tx,
        })
        .await
    }

    pub async fn ensure_speech_listening(&self) -> Result<bool, ControlError> {
        ask(&self.controls, |tx| Control::EnsureSpeechListening {
            reply: tx,
        })
        .await
    }

    pub async fn stop_speech_listening(&self) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::StopSpeechListening {
            reply: tx,
        })
        .await
    }

    /// Replaces the live models. `listening` is the recognizer and whether it
    /// takes microphone input; without it the open microphone is left alone.
    pub async fn rebind_models(
        &self,
        listening: Option<(Arc<dyn crate::models::Speech>, bool)>,
        brain_update: Option<(Arc<dyn crate::models::Brain>, crate::models::ModelCapabilities)>,
        audio: Option<Arc<dyn AudioBackend>>,
    ) -> Result<bool, ControlError> {
        ask(&self.controls, |tx| Control::RebindModels {
            listening,
            brain_update,
            audio,
            reply: tx,
        })
        .await
    }

    pub async fn assistant_runtime(&self) -> Result<OwnerAssistantRuntime, ControlError> {
        ask(&self.controls, Control::AssistantRuntime).await
    }

    pub async fn hotkey_events(
        &self,
    ) -> Result<broadcast::Receiver<GlobalHotkeyEvent>, ControlError> {
        ask(&self.controls, Control::SubscribeHotkeys).await
    }

    pub async fn set_motion_trail(&self, enabled: bool) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetMotionTrail(enabled, tx)).await
    }

    pub async fn set_muted(&self, muted: bool) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetMuted(muted, tx)).await
    }

    pub async fn reload_memory(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::ReloadMemory).await
    }

    /// Preempts the currently active in-flight batch/direct action and releases
    /// held inputs without latching emergency stop.
    pub async fn cancel_active(
        &self,
        lease: Option<LeaseToken>,
    ) -> Result<(bool, bool), ControlError> {
        ask(&self.controls, |tx| {
            Control::CancelActive(lease.map(Box::new), tx)
        })
        .await
    }

    pub async fn acquire_lease(
        &self,
        holder: ClientIdentity,
        domain: InputDomain,
        ttl: Option<Duration>,
    ) -> Result<Result<LeaseToken, GrantOwner>, ControlError> {
        self.acquire_lease_with_peer_pid(holder, domain, ttl, None).await
    }

    pub(crate) async fn acquire_lease_with_peer_pid(
        &self,
        holder: ClientIdentity,
        domain: InputDomain,
        ttl: Option<Duration>,
        peer_pid: Option<u32>,
    ) -> Result<Result<LeaseToken, GrantOwner>, ControlError> {
        ask(&self.controls, |tx| Control::AcquireLease {
            holder,
            domain,
            ttl,
            peer_pid,
            reply: tx,
        })
        .await
    }

    pub async fn release_lease(
        &self,
        lease_id: GrantId,
        holder: ClientIdentity,
    ) -> Result<bool, ControlError> {
        ask(&self.controls, |tx| Control::ReleaseLease {
            lease_id,
            holder,
            reply: tx,
        })
        .await
    }

    pub async fn submit_with_lease(
        &self,
        lease: LeaseToken,
        envelope: Envelope,
        update: Update,
    ) -> Result<ResultMsg, ControlError> {
        if matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_)) {
            return ask(&self.controls, |tx| Control::Interrupt(envelope, update, tx)).await;
        }
        let queued = Instant::now();
        ask(&self.requests, |tx| {
            Request::Submit(queued, None, Some(Box::new(lease)), envelope, update, tx)
        })
        .await
    }

    /// Dispatches a wire [`divekit_contract::CoreAction`] (single or [`divekit_contract::CoreAction::Batch`])
    /// directly into the Form B owner with lease authorization.
    pub async fn submit_core_with_lease(
        &self,
        lease: LeaseToken,
        envelope: Envelope,
        action: divekit_contract::CoreAction,
    ) -> Result<ResultMsg, ControlError> {
        if matches!(action, divekit_contract::CoreAction::Stop) {
            return ask(&self.controls, |tx| {
                Control::Interrupt(envelope, Update::Ready(Action::Stop), tx)
            })
            .await;
        }
        let queued = Instant::now();
        ask(&self.requests, |tx| {
            Request::SubmitCore(queued, None, Some(Box::new(lease)), envelope, action, tx)
        })
        .await
    }

    /// Runtime-advertised direct desktop capabilities for this host.
    pub fn desktop_direct_capabilities(&self) -> divekit_contract::DesktopDirectCapabilities {
        self.direct_host.capabilities()
    }

    /// Dispatches a Form B direct desktop request through the serialized owner.
    pub async fn desktop_direct(
        &self,
        lease: Option<LeaseToken>,
        envelope: Option<Envelope>,
        request: divekit_contract::DesktopDirect,
    ) -> Result<divekit_contract::DesktopDirectResponse, ControlError> {
        ask(&self.requests, |tx| Request::Direct {
            lease: lease.map(Box::new),
            envelope,
            request,
            reply: tx,
        })
        .await
    }

    /// Unified observation view supporting same-frame HD zoom (`source_id`) and
    /// optional bounded accessibility summaries without duplicating raster caches.
    pub async fn observe_view(
        &self,
        req: divekit_contract::ObserveViewRequest,
    ) -> Result<(divekit_contract::ObservationMeta, Vec<u8>), ControlError> {
        use desktop_ops::{
            ViewBuildError, build_derived_observation_view,
            build_fresh_observation_view_with_prefetched_ax,
        };
        let map_view_err = |err: ViewBuildError| match err {
            ViewBuildError::Evicted(_) | ViewBuildError::StaleOrUnknown(_) => {
                ControlError::StaleBinding(err.to_string())
            }
            ViewBuildError::Invalid(msg) => ControlError::InvalidRequest(msg),
            ViewBuildError::Encode(msg) => ControlError::Desktop(DesktopError::Backend(msg)),
        };
        if let Some(source_id) = req.source_id {
            let status = ask(&self.controls, |tx| {
                Control::ValidateSourceObservation(source_id, tx)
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
            return Err(ControlError::InvalidRequest(format!(
                "max_size ({mw}, {mh}) requires positive width and height"
            )));
        }
        let before = self.boundary_snapshot();
        // Capture once at native resolution so the pool retains the source frame
        // and `build_fresh_observation_view` performs the single final resize.
        // Overlap bounded UIA sampling with desktop capture and re-verify the
        // foreground HWND match before reusing the prefetched summary.
        let mut capture = req.capture.clone();
        capture.max_size = None;
        let a11y_config = desktop_ops::effective_a11y_config_for_request(&req);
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
        let snapshot_scope = Some((
            before.session_id.clone(),
            before.generation_id,
            before.execution_epoch,
            None,
        ));
        let ax_prefetch_fut = async {
            if let Some(win_id) = hint_window_id.as_deref() {
                Some(
                    desktop_ops::accessibility_summary_with_scope(
                        &self.desktop,
                        Some(win_id),
                        a11y_config,
                        snapshot_scope,
                    )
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
            || blocked(after.state)
        {
            return Err(ControlError::Blocked(after.state));
        }
        Ok(built)
    }

    /// Truly passive observation view for Form B concurrent `observe` mode.
    ///
    /// Uses [`Self::observe_passive`] so it never mutates the foreground writer's
    /// `status.observation_id` or 16-slot execution observation pool, while still
    /// encoding the requested image view and bounded accessibility snapshot.
    #[cfg(feature = "byok")]
    pub async fn observe_view_passive(
        &self,
        req: divekit_contract::ObserveViewRequest,
    ) -> Result<(divekit_contract::ObservationMeta, Vec<u8>), ControlError> {
        use desktop_ops::{
            ViewBuildError, build_fresh_observation_view_with_prefetched_ax,
            build_passive_roi_observation_view_with_prefetched_ax,
        };
        let map_view_err = |err: ViewBuildError| match err {
            ViewBuildError::Evicted(_) | ViewBuildError::StaleOrUnknown(_) => {
                ControlError::StaleBinding(err.to_string())
            }
            ViewBuildError::Invalid(msg) => ControlError::InvalidRequest(msg),
            ViewBuildError::Encode(msg) => ControlError::Desktop(DesktopError::Backend(msg)),
        };
        if let Some((mw, mh)) = req.capture.max_size
            && (mw == 0 || mh == 0)
        {
            return Err(ControlError::InvalidRequest(format!(
                "max_size ({mw}, {mh}) requires positive width and height"
            )));
        }
        let before = self.boundary_snapshot();
        let mut capture = req.capture.clone();
        capture.max_size = None;
        let a11y_config = desktop_ops::effective_a11y_config_for_request(&req);
        let hint_window_id = req
            .include_accessibility
            .then(|| self.desktop.foreground_window_id_hint())
            .flatten();
        let snapshot_scope = Some((
            before.session_id.clone(),
            before.generation_id,
            before.execution_epoch,
            None,
        ));
        let ax_prefetch_fut = async {
            if let Some(win_id) = hint_window_id.as_deref() {
                Some(
                    desktop_ops::accessibility_summary_with_scope(
                        &self.desktop,
                        Some(win_id),
                        a11y_config,
                        snapshot_scope,
                    )
                    .await,
                )
            } else {
                None
            }
        };
        if let Some(roi) = req.roi {
            let capture_fut = self.desktop.observe_passive_roi(capture, roi);
            let (obs_res, prefetched_ax) = tokio::join!(capture_fut, ax_prefetch_fut);
            let passive_roi = obs_res.map_err(|err| match err {
                DesktopError::InvalidInput(msg) => ControlError::InvalidRequest(msg),
                other => ControlError::Desktop(other),
            })?;
            let status = self.status().await?;
            return build_passive_roi_observation_view_with_prefetched_ax(
                &self.desktop,
                passive_roi,
                &req,
                status.session_id,
                status.generation_id,
                status.execution_epoch,
                status.scene_revision,
                prefetched_ax,
            )
            .await
            .map_err(map_view_err);
        }
        let capture_fut = self.observe_passive(capture);
        let (obs_res, prefetched_ax) = tokio::join!(capture_fut, ax_prefetch_fut);
        let obs = obs_res?;
        let status = self.status().await?;
        build_fresh_observation_view_with_prefetched_ax(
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
        .map_err(map_view_err)
    }

    pub async fn stop(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::Stop).await
    }

    pub async fn stop_with_report(&self) -> Result<divekit_contract::StopReport, ControlError> {
        ask(&self.controls, Control::StopReport).await
    }
}
}

#[cfg(feature = "byok")]
pub use byok_control::*;
