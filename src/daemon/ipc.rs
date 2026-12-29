use std::{
    io,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};

use cua_contract::{
    CoreIpcRequest, CoreIpcResponse, ExecutionReceipt, IPC_PROTOCOL_VERSION, IpcErrorCode,
    ServiceCapabilities,
};
#[cfg(feature = "byok")]
use cua_contract::IpcWireEnvelope;
#[cfg(feature = "byok")]
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
#[cfg(feature = "byok")]
use uuid::Uuid;

use super::InstanceMetadata;
#[cfg(feature = "byok")]
use super::{
    DaemonServer, DaemonStatus, DiscoverResponse, GrantOwner, JobRef, OperatorControl,
    OperatorControlV2, OperatorControlV2Response, OperatorRunAck, OperatorRunRequest,
    OperatorTaskContract, PromptReceipt, RuntimeSettings, RuntimeSettingsPatch, SteerAck,
    SteerReceipt, TaskView, UplinkInfo, UplinkProgressPage,
};
#[cfg(unix)]
#[path = "ipc/unix.rs"]
#[allow(dead_code)]
pub(crate) mod transport;
#[cfg(windows)]
#[path = "ipc/windows.rs"]
#[allow(dead_code)]
pub(crate) mod transport;
use crate::control::{
    BrowserRuntime, BrowserServiceAdapter, CoreControlError, CoreControlHandle, CoreResultMsg,
    DesktopClaim, ExecutionMode, SessionResetReason,
};
#[cfg(feature = "byok")]
use crate::{
    config::{MemoryProfileId, MemoryRevision},
    control::{Envelope, SessionResetOutcome, Update},
    desktop::{CaptureRequest, MonitorInfo, PointerState, Rect, WindowInfo},
};

pub const IPC_CLIENT_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(feature = "byok")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IpcWireRequest {
    pub protocol_version: u32,
    pub request: IpcRequest,
}

#[cfg(feature = "byok")]
impl From<super::ConfigApplyReport> for IpcResponse {
    fn from(report: super::ConfigApplyReport) -> Self {
        if report.is_complete() {
            Self::Accepted
        } else {
            Self::ConfigApplied(report)
        }
    }
}

/// Closed request set. Approvals and credential access stay local: tools and
/// bridges speak `CoreIpcRequest`, which has no way to answer an approval.
#[cfg(feature = "byok")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    StatusCurrent,
    Prompt {
        text: String,
    },
    Observe(CaptureRequest),
    ObserveRoi {
        request: CaptureRequest,
        roi: Rect,
    },
    ObserveSince {
        request: CaptureRequest,
        #[serde(default)]
        roi: Option<Rect>,
        #[serde(default)]
        since: Option<crate::host::ObserveToken>,
    },
    Submit {
        envelope: Envelope,
        update: Update,
        #[serde(default)]
        owner: Option<GrantOwner>,
    },
    CancelCommand {
        #[serde(default)]
        owner: Option<GrantOwner>,
        #[serde(default)]
        command_id: Option<String>,
    },
    Pause,
    Resume,
    Stop,
    ResetSession,
    UpdateSettings(RuntimeSettingsPatch),
    ReplayHistory {
        session_id: Uuid,
        #[serde(default)]
        timestamp_ms: Option<u64>,
    },
    MemoryRead {
        profile: Option<MemoryProfileId>,
    },
    MemoryAppend {
        profile: Option<MemoryProfileId>,
        entry: String,
    },
    MemoryForget {
        profile: Option<MemoryProfileId>,
        #[serde(default)]
        revision: Option<MemoryRevision>,
        index: usize,
    },
    MemoryReload,
    UplinkList,
    UplinkPrompt {
        name: String,
        text: String,
    },
    UplinkCancel {
        job_ref: JobRef,
    },
    UplinkSteer {
        job_ref: JobRef,
        text: String,
    },
    UplinkProgress {
        job_ref: JobRef,
        after_seq: u64,
        #[serde(default)]
        limit: Option<usize>,
    },
    OperatorStart {
        task_id: JobRef,
        contract: OperatorTaskContract,
    },
    OperatorControl(OperatorControl),
    OperatorWatch {
        task_id: JobRef,
        after_seq: u64,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Operator v2 unified run envelope (new session / same-session continue / queue / steer / handoff).
    OperatorRunV2(OperatorRunRequest),
    /// Operator v2 unified control envelope (`discover` / `list` / `status` / `inspect` / `artifact` / `wait` / `cancel`).
    OperatorControlV2(OperatorControlV2),
    /// Truly passive Form B observation view that never mutates the active writer's observation_id.
    ObserveViewPassive(cua_contract::ObserveViewRequest),
    RecordStart,
    RecordStop,
    RecordStatus,
    /// Host-controlled session grant binding for Form B delivery admission.
    /// Delivery submissions for unbound sessions are rejected with `not_authorized`.
    DeliveryBindSession {
        session_id: String,
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        is_root_session: bool,
        #[serde(default)]
        allow_host_delivery: bool,
    },
    /// Host-scoped non-blocking user message admission (bypasses serial desktop queue).
    DeliverySubmit {
        session_id: String,
        task_id: String,
        input_segment_id: String,
        call_key: String,
        text: String,
        #[serde(default)]
        continue_work: bool,
        #[serde(default)]
        severity: cua_contract::DeliverySeverity,
    },
    /// Host-scoped structured artifact card admission (body stays local).
    DeliverySubmitArtifact {
        session_id: String,
        task_id: String,
        input_segment_id: String,
        call_key: String,
        title: String,
        kind: cua_contract::ArtifactKind,
        content: String,
        #[serde(default)]
        language: Option<String>,
    },
    /// Authorized local-only retrieval of a stored artifact card's verbatim body.
    /// Cards travel without it; this is how a client opens one in full.
    DeliveryGetArtifact {
        session_id: String,
        id: u64,
    },
    /// Read current visible `user.message` window for a session.
    DeliveryWindow {
        session_id: String,
    },
    /// Read local message history (including `history_only` records) for a session
    /// with optional cursor pagination (`before_id`).
    DeliveryHistory {
        session_id: String,
        #[serde(default)]
        before_id: Option<u64>,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Interrupt TTS playback (`session_id = None` for emergency stop, `Some` for barge-in).
    DeliveryInterrupt {
        #[serde(default)]
        session_id: Option<String>,
    },
    /// Toggle TTS speech mute independently from microphone input mute.
    DeliverySetSpeechMuted {
        muted: bool,
    },
    /// Apply resolved 4-layer delivery configuration (channel / per-request patch / local_only)
    /// to the live resident delivery service, immediately stopping in-flight TTS when tightened.
    DeliveryApplyConfig {
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        patch: Option<cua_contract::DeliveryPatch>,
        #[serde(default)]
        force_local_only: bool,
    },
    /// Toggle microphone input mute on the single resident `AudioDuplexGate`.
    AudioSetInputMuted {
        muted: bool,
    },
    /// Press or release push-to-talk on the single resident `AudioDuplexGate`.
    AudioSetPushToTalk {
        active: bool,
    },
    /// Reload audio input settings from active config onto the single resident
    /// `AudioDuplexGate`.
    AudioApplyConfig {
        #[serde(default)]
        channel: Option<String>,
        #[serde(default)]
        patch: Option<cua_contract::AudioInputPatch>,
        #[serde(default)]
        force_local_only: bool,
    },
    /// Query current mute and push-to-talk state from the single resident `AudioDuplexGate`.
    AudioGetGateState,
    /// Reload live control settings (summon/takeover/ptt/E-stop hotkeys, double-Escape toggle,
    /// coexistence policy, execution mode, pacing) from active config onto the resident
    /// `ControlHandle` without restarting the daemon.
    ///
    /// Answers `Accepted` when everything in the file is in force, otherwise
    /// `ConfigApplied` naming each item that is not. `AudioApplyConfig` answers
    /// the same way.
    ControlApplyConfig,
    /// Override desktop pointer move motion profile (used by SkyDive `cursor_speed`
    /// so the desktop driver owns the single timed pointer travel).
    SetCursorMotion(crate::desktop::CursorMotionPolicy),
    /// Toggle unified assistant power authorization across audio duplex gate, microphone capture,
    /// and passive screen watcher. When `active == false`, revokes all audio/capture/watcher
    /// authorizations without triggering E-stop.
    SetAssistantPower {
        active: bool,
        #[serde(default)]
        mic_mode: Option<cua_contract::MicMode>,
        #[serde(default)]
        system_audio: Option<bool>,
        /// When `Some(false)` (e.g. SkyDive engine), keeps BYOK passive watcher and
        /// BYOK voice listening off while granting session/audio authorizations.
        /// Defaults to `Some(true)` for backward compatibility with BYOK callers.
        #[serde(default)]
        enable_byok_background: Option<bool>,
    },
    /// Query current assistant power & audio authorization state from the daemon.
    GetAssistantPower,
    /// Whether on-screen feedback can be drawn at all.
    GetHudStatus,
    /// Clear active overlay annotations on the resident HUD owner.
    ClearAnnotations,
    /// Dedicated read-only streaming subscription to daemon runtime events.
    DeliverySubscribeEvents {
        session_id: String,
        #[serde(default)]
        topics: Vec<cua_contract::RuntimeEventTopic>,
        /// The built-in input hints the subscriber draws itself, by the names a
        /// plugin manifest replaces them with. They are off while it is connected.
        #[serde(default)]
        draws: Vec<String>,
    },
    /// Dedicated read-only streaming subscription to physical OS global hotkeys
    /// recognized by the resident `Owner` (so an external CLI daemon forwards
    /// Summon / Takeover / PTT / E-stop into the desktop shell without spawning
    /// a second Win32 keyboard hook).
    ControlSubscribeHotkeys,
    /// Current hotkey-listener health, speech listening state, pending approval
    /// and HUD capabilities.
    ControlGetState,
    /// Stream of the same state: one snapshot, then one frame per change.
    /// `approver: true` declares that this connection shows pending approvals to
    /// the local user, so step confirmation asks there until it disconnects.
    ControlSubscribeState {
        #[serde(default)]
        approver: bool,
    },
    /// A browser script runs outside this service for as long as this connection is
    /// open. The HUD and the plugins show it like one of the service's own.
    ControlShowBrowserRun,
    /// The local user's answer to a pending approval, relayed by the desktop app.
    /// Exists only in this Form B set: no tool, bridge or uplink may send it.
    ApprovalRespond {
        approval_id: Uuid,
        approve: bool,
    },
    /// Demonstrates the action feedback HUD with `feedback`, or with the settings
    /// in effect, and answers when the demonstration is over.
    OverlayPreview {
        #[serde(default)]
        feedback: Option<cua_contract::InputFeedbackConfig>,
    },
    /// Dedicated read-only streaming subscription to real-time `AudioDuplexGate`
    /// telemetry (`capture_level`, `speaking`, `ptt_active`) from a resident daemon.
    AudioSubscribeTelemetry,
    /// Apply a voice slot selection (`scope`, `slot`, `binding`, `selectionRevision`).
    VoiceApply(cua_contract::voice_hub::DaemonVoiceApplyPayload),
    /// Inspect current live `VoiceState` (bindings, residency, actual backend/device, operations).
    VoiceInspect,
    /// Unload, resume, or update idle TTL on a voice slot.
    VoiceUnload(cua_contract::voice_hub::SetVoiceResidencyRequest),
    /// Run a silent self-test inside the resident voice runtime (installed models or saved profiles).
    VoiceSelfTest(cua_contract::voice_hub::DaemonVoiceSelfTestPayload),
    /// Cancel an in-flight voice operation by `operation_id`.
    VoiceCancelTest {
        operation_id: String,
    },
    /// Query status / final receipt of a voice operation by `operation_id`.
    VoiceGetOperation {
        operation_id: String,
    },
    /// Dedicated streaming subscription to `VoiceState` transitions.
    VoiceSubscribeEvents,
    /// Dedicated streaming subscription to finalized speech-to-text utterances (`MicRoute::SpeechText`).
    VoiceSubscribeSpeech,
    Shutdown,
}

#[cfg(feature = "byok")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum IpcResponse {
    Status(DaemonStatus),
    Accepted,
    CommandOutcome(crate::control::CommandOutcome),
    Submitted(crate::host::SubmissionOutcome),
    Planned {
        #[serde(default)]
        observation_id: Option<u64>,
        #[serde(default)]
        planned_steps: Option<usize>,
    },
    Busy {
        owner: GrantOwner,
    },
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
    ObservationUnchanged {
        observation_id: u64,
        bounds: Rect,
        #[serde(default)]
        monitors: Vec<MonitorInfo>,
        #[serde(default)]
        active_window: Option<WindowInfo>,
        #[serde(default)]
        pointer: Option<PointerState>,
        digest: u128,
    },
    Settings(RuntimeSettings),
    Reset(SessionResetOutcome),
    Memory {
        profile: MemoryProfileId,
        revision: MemoryRevision,
        entries: Vec<String>,
    },
    Uplinks(Vec<UplinkInfo>),
    Prompted(PromptReceipt),
    Steered(SteerReceipt),
    UplinkProgress(UplinkProgressPage),
    OperatorTask(TaskView),
    OperatorSteered(SteerAck),
    OperatorDiscover(DiscoverResponse),
    OperatorRunV2(OperatorRunAck),
    OperatorRunError(super::RequestError),
    OperatorControlV2(OperatorControlV2Response),
    ObservationView {
        meta: cua_contract::ObservationMeta,
        #[serde(with = "serde_bytes")]
        image: Vec<u8>,
    },
    Recording(crate::recording::RecordingStatus),
    DeliveryAccepted {
        id: String,
        wants_stop: bool,
    },
    DeliveryWindow(cua_contract::UserMessageWindow),
    DeliveryArtifact(crate::delivery::ArtifactRecord),
    DeliveryHistory(Vec<crate::delivery::StoredMessageRecord>),
    DeliveryConfig(cua_contract::EffectiveDelivery),
    ConfigApplied(super::ConfigApplyReport),
    AudioGateState {
        global_muted: bool,
        #[serde(default)]
        mic_muted: bool,
        ptt_active: bool,
        #[serde(default)]
        capture_level: f32,
        #[serde(default)]
        speaking: bool,
    },
    AssistantPowerState {
        active: bool,
        session_authorized: bool,
        mic_authorized: bool,
        system_audio_authorized: bool,
        #[serde(default)]
        byok_background_enabled: bool,
        #[serde(default)]
        watcher_running: bool,
        #[serde(default)]
        speech_listening: bool,
        #[serde(default)]
        speaking: bool,
        #[serde(default)]
        active_jobs: usize,
    },
    /// `reason` is set only when drawing was wanted but could not be started.
    HudStatus {
        available: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    RuntimeEventFrame(cua_contract::RuntimeEvent),
    /// Initial subscribe or lag-recovery snapshot of a cached `user.message`
    /// window, restoring state without re-triggering live toasts.
    RuntimeEventSnapshot(cua_contract::RuntimeEvent),
    HotkeyEvent(crate::control::GlobalHotkeyEvent),
    ControlState(crate::control::ControlSurfaceState),
    AudioTelemetry {
        capture_level: f32,
        speaking: bool,
        #[serde(default)]
        ptt_active: bool,
    },
    VoiceState(cua_contract::voice_hub::VoiceState),
    VoiceSelectResult(cua_contract::voice_hub::SelectVoiceResult),
    VoiceResidencyResult(cua_contract::voice_hub::SetVoiceResidencyResult),
    VoiceOperation(cua_contract::voice_hub::VoiceOperation),
    VoiceError(cua_contract::voice_hub::VoiceError),
    VoiceSpeechFinal {
        session_epoch: u64,
        scope: cua_contract::voice_hub::VoiceScope,
        utterance_id: String,
        text: String,
    },
    Error {
        code: String,
        message: String,
    },
}

#[cfg(feature = "byok")]
pub trait DaemonIpc: Send + Sync {
    fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>>;

    fn status(&self) -> BoxFuture<'_, io::Result<IpcResponse>> {
        self.request(IpcRequest::StatusCurrent)
    }
}

pub fn default_ipc_endpoint() -> PathBuf {
    #[cfg(unix)]
    {
        #[cfg(feature = "byok")]
        if let Some(dir) = crate::config::default_config_dir() {
            return transport::resolve_endpoint(dir.join("run").join("deskdive.sock"));
        }
        PathBuf::from(format!("/tmp/deskdive-{}/deskdive.sock", transport::uid()))
    }
    #[cfg(windows)]
    {
        let user = transport::user_sid().unwrap_or_default();
        PathBuf::from(format!(r"\\.\pipe\deskdive-ipc-{user}"))
    }
}

/// Keeps a browser script shown, see [`LocalIpcClient::show_browser_run`].
#[cfg(feature = "byok")]
pub struct ShownBrowserRun {
    _connection: Box<dyn Send + Sync>,
}

/// One runtime event delivered over the daemon's read-only IPC event stream,
/// preserving whether it came from an initial / lag-recovery snapshot or live broadcast.
#[cfg(feature = "byok")]
#[derive(Clone, Debug)]
pub struct SubscribedRuntimeEvent {
    pub event: cua_contract::RuntimeEvent,
    pub is_snapshot: bool,
}

#[cfg(feature = "byok")]
#[derive(Clone, Debug)]
pub struct LocalIpcClient {
    endpoint: PathBuf,
    timeout: Duration,
}

#[cfg(feature = "byok")]
impl LocalIpcClient {
    pub fn new(endpoint: impl Into<PathBuf>) -> Self {
        Self {
            endpoint: endpoint.into(),
            timeout: IPC_CLIENT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn connect_default() -> Self {
        Self::new(default_ipc_endpoint())
    }

    pub fn endpoint(&self) -> &std::path::Path {
        &self.endpoint
    }

    async fn exchange(&self, request: IpcRequest) -> io::Result<IpcResponse> {
        let mut stream = transport::connect(&self.endpoint).await?;
        let wire = IpcWireRequest {
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            request,
        };
        send(&mut stream, &wire, MAX_REQUEST).await?;
        receive(&mut stream, MAX_RESPONSE).await
    }

    /// Open a dedicated read-only IPC stream receiving initial snapshot and
    /// subsequent sanitized [`cua_contract::RuntimeEvent`] frames from the daemon.
    pub async fn subscribe_delivery_events(
        &self,
        session_id: String,
        topics: Vec<cua_contract::RuntimeEventTopic>,
    ) -> io::Result<tokio::sync::mpsc::Receiver<cua_contract::RuntimeEvent>> {
        self.subscribe_events_drawing(session_id, topics, Vec::new()).await
    }

    /// [`Self::subscribe_delivery_events`] preserving whether each frame is an
    /// initial / lag-recovery snapshot or a live event emitted after subscribe.
    pub async fn subscribe_delivery_events_with_origin(
        &self,
        session_id: String,
        topics: Vec<cua_contract::RuntimeEventTopic>,
    ) -> io::Result<tokio::sync::mpsc::Receiver<SubscribedRuntimeEvent>> {
        self.subscribe_events_mapped(session_id, topics, Vec::new(), |item| item)
            .await
    }

    /// [`Self::subscribe_delivery_events`] for an overlay that draws the built-in
    /// input hints in `draws` itself. The daemon leaves them out until the
    /// receiver is dropped.
    pub async fn subscribe_events_drawing(
        &self,
        session_id: String,
        topics: Vec<cua_contract::RuntimeEventTopic>,
        draws: Vec<String>,
    ) -> io::Result<tokio::sync::mpsc::Receiver<cua_contract::RuntimeEvent>> {
        self.subscribe_events_mapped(session_id, topics, draws, |item| item.event)
            .await
    }

    async fn subscribe_events_mapped<T: Send + 'static>(
        &self,
        session_id: String,
        topics: Vec<cua_contract::RuntimeEventTopic>,
        draws: Vec<String>,
        map: impl Fn(SubscribedRuntimeEvent) -> T + Send + 'static,
    ) -> io::Result<tokio::sync::mpsc::Receiver<T>> {
        let mut stream = transport::connect(&self.endpoint).await?;
        let wire = IpcWireRequest {
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            request: IpcRequest::DeliverySubscribeEvents {
                session_id,
                topics,
                draws,
            },
        };
        send(&mut stream, &wire, MAX_REQUEST).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    // Hang up at once: the daemon counts this connection.
                    () = tx.closed() => break,
                    frame = receive::<IpcResponse>(&mut stream, MAX_RESPONSE) => frame,
                };
                let next = match frame {
                    Ok(IpcResponse::RuntimeEventFrame(event)) => SubscribedRuntimeEvent {
                        event,
                        is_snapshot: false,
                    },
                    Ok(IpcResponse::RuntimeEventSnapshot(event)) => SubscribedRuntimeEvent {
                        event,
                        is_snapshot: true,
                    },
                    _ => break,
                };
                if tx.send(map(next)).await.is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }

    /// Open a dedicated read-only IPC stream receiving physical global hotkey
    /// events recognized by the resident daemon's `Owner`.
    pub async fn subscribe_hotkey_events(
        &self,
    ) -> io::Result<tokio::sync::mpsc::Receiver<crate::control::GlobalHotkeyEvent>> {
        let mut stream = transport::connect(&self.endpoint).await?;
        let wire = IpcWireRequest {
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            request: IpcRequest::ControlSubscribeHotkeys,
        };
        send(&mut stream, &wire, MAX_REQUEST).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                match receive::<IpcResponse>(&mut stream, MAX_RESPONSE).await {
                    Ok(IpcResponse::HotkeyEvent(event)) => {
                        if tx.send(event).await.is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });
        Ok(rx)
    }

    pub async fn control_state(&self) -> io::Result<crate::control::ControlSurfaceState> {
        match self.request(IpcRequest::ControlGetState).await? {
            IpcResponse::ControlState(state) => Ok(state),
            other => Err(io::Error::other(format!(
                "unexpected control_state response: {other:?}"
            ))),
        }
    }

    /// Open a dedicated stream of control state. Pass `approver: true` only from
    /// a window that shows pending approvals to the local user.
    pub async fn subscribe_control_state(
        &self,
        approver: bool,
    ) -> io::Result<tokio::sync::mpsc::Receiver<crate::control::ControlSurfaceState>> {
        let mut stream = transport::connect(&self.endpoint).await?;
        let wire = IpcWireRequest {
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            request: IpcRequest::ControlSubscribeState { approver },
        };
        send(&mut stream, &wire, MAX_REQUEST).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    // Hanging up promptly also withdraws the approval surface.
                    _ = tx.closed() => break,
                    frame = receive::<IpcResponse>(&mut stream, MAX_RESPONSE) => frame,
                };
                match frame {
                    Ok(IpcResponse::ControlState(state)) => {
                        if tx.send(state).await.is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });
        Ok(rx)
    }

    /// Open a dedicated streaming subscription for an Operator task's progress and terminal receipt.
    pub async fn watch_operator(
        &self,
        task_id: JobRef,
        after_seq: u64,
        limit: Option<usize>,
    ) -> io::Result<tokio::sync::mpsc::Receiver<Result<TaskView, (String, String)>>> {
        let mut stream = transport::connect(&self.endpoint).await?;
        let wire = IpcWireRequest {
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            request: IpcRequest::OperatorWatch {
                task_id,
                after_seq,
                limit,
            },
        };
        send(&mut stream, &wire, MAX_REQUEST).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    _ = tx.closed() => break,
                    frame = receive::<IpcResponse>(&mut stream, MAX_RESPONSE) => frame,
                };
                match frame {
                    Ok(IpcResponse::OperatorTask(view)) => {
                        let done = view.state == super::TaskState::Finished
                            && view.next_cursor >= view.last_seq;
                        if tx.send(Ok(view)).await.is_err() || done {
                            break;
                        }
                    }
                    Ok(IpcResponse::Error { code, message }) => {
                        let _ = tx.send(Err((code, message))).await;
                        break;
                    }
                    _ => break,
                }
            }
        });
        Ok(rx)
    }

    /// Has the service show that a browser script runs, until the returned value is
    /// dropped or this process ends.
    pub async fn show_browser_run(&self) -> io::Result<ShownBrowserRun> {
        let mut stream = transport::connect(&self.endpoint).await?;
        let wire = IpcWireRequest {
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            request: IpcRequest::ControlShowBrowserRun,
        };
        send(&mut stream, &wire, MAX_REQUEST).await?;
        match receive(&mut stream, MAX_RESPONSE).await? {
            IpcResponse::Accepted => Ok(ShownBrowserRun {
                _connection: Box::new(stream),
            }),
            other => Err(io::Error::other(format!("unexpected show_browser_run response: {other:?}"))),
        }
    }

    pub async fn respond_approval(&self, approval_id: Uuid, approve: bool) -> io::Result<()> {
        match self
            .request(IpcRequest::ApprovalRespond {
                approval_id,
                approve,
            })
            .await?
        {
            IpcResponse::Accepted => Ok(()),
            IpcResponse::Error { code, message } => {
                Err(io::Error::other(format!("{code}: {message}")))
            }
            other => Err(io::Error::other(format!(
                "unexpected respond_approval response: {other:?}"
            ))),
        }
    }

    /// Runs the HUD demonstration to its end. The error carries the message for
    /// the user.
    pub async fn preview_overlay(
        &self,
        feedback: Option<cua_contract::InputFeedbackConfig>,
    ) -> io::Result<()> {
        // Long bubble settings keep the demonstration up for about ten seconds.
        let patient = self.clone().with_timeout(self.timeout.max(Duration::from_secs(30)));
        match patient.request(IpcRequest::OverlayPreview { feedback }).await? {
            IpcResponse::Accepted => Ok(()),
            IpcResponse::Error { message, .. } => Err(io::Error::other(message)),
            other => Err(io::Error::other(format!(
                "unexpected overlay_preview response: {other:?}"
            ))),
        }
    }

    /// Put the saved settings file into force on the running daemon: controls
    /// and HUD, spoken delivery, then microphone and models.
    ///
    /// `Err` means the daemon could not be asked (`NotFound` or
    /// `ConnectionRefused` when none is running). Every refusal by the daemon is
    /// an entry in the report, and one refused section does not skip the rest.
    pub async fn apply_saved_config(
        &self,
        force_local_only: bool,
    ) -> io::Result<super::ConfigApplyReport> {
        let mut report = super::ConfigApplyReport::default();
        for (section, request) in [
            ("control", IpcRequest::ControlApplyConfig),
            (
                "delivery",
                IpcRequest::DeliveryApplyConfig {
                    channel: None,
                    patch: None,
                    force_local_only,
                },
            ),
            (
                "audio_input",
                IpcRequest::AudioApplyConfig {
                    channel: None,
                    patch: None,
                    force_local_only,
                },
            ),
        ] {
            let mut fail = |field: &str, reason: &dyn std::fmt::Display| {
                report
                    .failed
                    .push(super::ConfigApplyIssue::new(field, reason));
            };
            match self.request(request).await? {
                IpcResponse::Accepted => {}
                IpcResponse::ConfigApplied(part) => report.merge(part),
                IpcResponse::DeliveryConfig(effective) => {
                    if effective.mode_downgrade_reason.as_deref()
                        == Some("output_device_unavailable")
                    {
                        fail(
                            "delivery.tts.output_device",
                            &"所选输出设备不可用，暂时只显示文字",
                        );
                    }
                }
                IpcResponse::Error { message, .. } => fail(section, &message),
                other => {
                    tracing::warn!(?other, section, "Unexpected answer to a settings reload");
                    fail(section, &"守护服务返回了异常响应");
                }
            }
        }
        Ok(report)
    }

    /// Update the live pointer travel profile on the resident daemon controller.
    pub async fn set_cursor_motion(
        &self,
        policy: crate::desktop::CursorMotionPolicy,
    ) -> io::Result<()> {
        match self.request(IpcRequest::SetCursorMotion(policy)).await? {
            IpcResponse::Accepted => Ok(()),
            IpcResponse::Error { code, message } => Err(io::Error::other(format!(
                "set_cursor_motion failed ({code}): {message}"
            ))),
            other => Err(io::Error::other(format!(
                "unexpected set_cursor_motion response: {other:?}"
            ))),
        }
    }

    /// Open a dedicated read-only IPC stream receiving real-time audio duplex
    /// telemetry (`capture_level`, `speaking`, `ptt_active`) from a resident daemon.
    #[cfg(feature = "audio")]
    pub async fn subscribe_audio_telemetry(
        &self,
    ) -> io::Result<tokio::sync::mpsc::Receiver<crate::audio::AudioDuplexTelemetry>> {
        let mut stream = transport::connect(&self.endpoint).await?;
        let wire = IpcWireRequest {
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            request: IpcRequest::AudioSubscribeTelemetry,
        };
        send(&mut stream, &wire, MAX_REQUEST).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                match receive::<IpcResponse>(&mut stream, MAX_RESPONSE).await {
                    Ok(IpcResponse::AudioTelemetry {
                        capture_level,
                        speaking,
                        ptt_active,
                    }) => {
                        if tx
                            .send(crate::audio::AudioDuplexTelemetry {
                                capture_level,
                                speaking,
                                ptt_active,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });
        Ok(rx)
    }

    /// Open a dedicated read-only IPC stream receiving live `VoiceState` updates
    /// from a resident daemon.
    #[cfg(feature = "byok")]
    pub async fn subscribe_voice_events(
        &self,
    ) -> io::Result<tokio::sync::mpsc::Receiver<cua_contract::voice_hub::VoiceState>> {
        let mut stream = transport::connect(&self.endpoint).await?;
        let wire = IpcWireRequest {
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            request: IpcRequest::VoiceSubscribeEvents,
        };
        send(&mut stream, &wire, MAX_REQUEST).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        tokio::spawn(async move {
            loop {
                match receive::<IpcResponse>(&mut stream, MAX_RESPONSE).await {
                    Ok(IpcResponse::VoiceState(state)) => {
                        if tx.send(state).await.is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });
        Ok(rx)
    }

    /// Open a dedicated read-only IPC stream receiving finalized `VoiceSpeechFinal`
    /// utterances when `MicRoute::SpeechText` forwards speech into an active session.
    #[cfg(feature = "byok")]
    pub async fn subscribe_voice_speech(
        &self,
    ) -> io::Result<
        tokio::sync::mpsc::Receiver<(u64, cua_contract::voice_hub::VoiceScope, String, String)>,
    > {
        let mut stream = transport::connect(&self.endpoint).await?;
        let wire = IpcWireRequest {
            protocol_version: crate::host::IPC_PROTOCOL_VERSION,
            request: IpcRequest::VoiceSubscribeSpeech,
        };
        send(&mut stream, &wire, MAX_REQUEST).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        tokio::spawn(async move {
            loop {
                match receive::<IpcResponse>(&mut stream, MAX_RESPONSE).await {
                    Ok(IpcResponse::VoiceSpeechFinal {
                        session_epoch,
                        scope,
                        utterance_id,
                        text,
                    }) => {
                        if tx
                            .send((session_epoch, scope, utterance_id, text))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });
        Ok(rx)
    }
}

#[cfg(feature = "byok")]
impl DaemonIpc for LocalIpcClient {
    fn request(&self, request: IpcRequest) -> BoxFuture<'_, io::Result<IpcResponse>> {
        Box::pin(async move {
            let effective_timeout = match &request {
                IpcRequest::OperatorControlV2(OperatorControlV2::Wait { wait_ms, .. }) => self
                    .timeout
                    .max(Duration::from_millis(wait_ms.saturating_add(10_000))),
                _ => self.timeout,
            };
            tokio::time::timeout(effective_timeout, async {
                if !matches!(request, IpcRequest::Status | IpcRequest::StatusCurrent) {
                    return self.exchange(request).await;
                }
                // Older v2 daemons close the stream on an unknown request variant.
                match self.exchange(IpcRequest::StatusCurrent).await {
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData
                        ) => {}
                    Ok(IpcResponse::Error { code, .. })
                        if matches!(code.as_str(), "unknown_variant" | "invalid_data") => {}
                    reply => return reply,
                }
                self.exchange(IpcRequest::Status).await
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC request timed out"))?
        })
    }
}

// One big-endian u32 length and one MessagePack object per direction. Only
// responses carry screenshots. Bound the length before allocating the frame.
pub(crate) const MAX_REQUEST: usize = 1024 * 1024;
pub(crate) const MAX_RESPONSE: usize = 64 * 1024 * 1024;

pub(crate) async fn send(
    stream: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
    limit: usize,
) -> io::Result<()> {
    let bytes = rmp_serde::to_vec_named(value).map_err(io::Error::other)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC frame too large",
        ));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

pub(crate) async fn receive_bytes(
    stream: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> io::Result<Vec<u8>> {
    let len = stream.read_u32().await? as usize;
    if len > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC frame too large",
        ));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

pub(crate) async fn receive<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> io::Result<T> {
    let bytes = receive_bytes(stream, limit).await?;
    rmp_serde::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Model-free local IPC transport and bounded framing primitives shared with
/// sibling sub-endpoints (such as `cua-devices`) without expanding `CoreIpcRequest`.
pub mod local_transport {
    use std::io;
    use std::path::{Path, PathBuf};

    use serde::{Serialize, de::DeserializeOwned};
    use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

    use super::{InstanceMetadata, transport};

    pub const MAX_REQUEST: usize = super::MAX_REQUEST;
    pub const MAX_RESPONSE: usize = super::MAX_RESPONSE;

    #[cfg(unix)]
    pub type ServerStream = tokio::net::UnixStream;
    #[cfg(unix)]
    pub type ClientStream = tokio::net::UnixStream;

    #[cfg(windows)]
    pub type ServerStream = tokio::net::windows::named_pipe::NamedPipeServer;
    #[cfg(windows)]
    pub type ClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

    /// Local same-user exclusive IPC listener (Windows SDDL named pipe / Unix 0o600 socket).
    pub struct LocalListener(transport::Listener);

    impl LocalListener {
        pub fn bind(endpoint: PathBuf, instance: &InstanceMetadata) -> io::Result<Self> {
            Ok(Self(transport::Listener::bind(endpoint, instance)?))
        }

        pub async fn accept(&mut self) -> io::Result<ServerStream> {
            self.0.accept().await
        }
    }

    pub async fn connect(endpoint: &Path) -> io::Result<ClientStream> {
        transport::connect(endpoint).await
    }

    pub fn peer_pid(stream: &ServerStream) -> Option<u32> {
        transport::peer_pid(stream)
    }

    pub async fn send_msgpack(
        stream: &mut (impl AsyncWrite + Unpin),
        value: &impl Serialize,
        limit: usize,
    ) -> io::Result<()> {
        super::send(stream, value, limit).await
    }

    pub async fn receive_msgpack<T: DeserializeOwned>(
        stream: &mut (impl AsyncRead + Unpin),
        limit: usize,
    ) -> io::Result<T> {
        super::receive(stream, limit).await
    }

    pub async fn send_raw(
        stream: &mut (impl AsyncWrite + Unpin),
        bytes: &[u8],
        limit: usize,
    ) -> io::Result<()> {
        if bytes.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPC frame too large",
            ));
        }
        stream.write_u32(bytes.len() as u32).await?;
        stream.write_all(bytes).await?;
        stream.flush().await
    }

    pub async fn receive_raw(
        stream: &mut (impl AsyncRead + Unpin),
        limit: usize,
    ) -> io::Result<Vec<u8>> {
        super::receive_bytes(stream, limit).await
    }

    /// Derive a sibling sub-endpoint address from a main daemon IPC endpoint
    /// (e.g., `\\.\pipe\deskdive-ipc-S-1-...` -> `\\.\pipe\deskdive-ipc-S-1-...-devices`).
    #[must_use]
    pub fn derive_sub_endpoint(main_endpoint: &Path, suffix: &str) -> PathBuf {
        let clean_suffix = suffix.trim().trim_start_matches(['-', '.', '_', '/']);
        #[cfg(windows)]
        {
            let base = main_endpoint.to_string_lossy();
            PathBuf::from(format!("{base}-{clean_suffix}"))
        }
        #[cfg(unix)]
        {
            let parent = main_endpoint.parent().unwrap_or_else(|| Path::new("/tmp"));
            let stem = main_endpoint
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("deskdive");
            let ext = main_endpoint
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("sock");
            transport::resolve_endpoint(parent.join(format!("{stem}-{clean_suffix}.{ext}")))
        }
    }

    /// Default device sub-endpoint path matching [`super::default_ipc_endpoint`].
    #[must_use]
    pub fn default_device_ipc_endpoint() -> PathBuf {
        derive_sub_endpoint(&super::default_ipc_endpoint(), "devices")
    }
}

/// Optional wire-surface discriminator sent by [`CoreLocalIpcClient`] so a
/// unified Form B server routes shared variant names (`status`, `stop`,
/// `reset_session`) to the `CoreIpcResponse` surface while raw v2 clients
/// omitting `surface` continue to work on both Form A and Form B.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CoreWireSurface {
    Core,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CoreClientWireRequest {
    protocol_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    surface: Option<CoreWireSurface>,
    request: CoreIpcRequest,
}

/// Model-free `E1` IPC service shared by Form A and Form B.
///
/// High-priority control requests (`Stop`, `Pause`, `Resume`, `Status`,
/// `AcquireLease`, `ReleaseLease`, `UpdateCoexistence`, `ResetSession`,
/// `Shutdown`) use [`CoreControlHandle`]'s dedicated control lane ahead of the
/// serialized `Observe`/`Submit` request queue.
#[derive(Clone)]
pub struct CoreDaemonServer {
    inner: Arc<CoreDaemonInner>,
}

struct CoreDaemonInner {
    control: CoreControlHandle,
    /// Held for the server's entire lifetime so the process-level desktop
    /// claim cannot be taken while the service is running.
    _claim: Option<DesktopClaim>,
    instance: InstanceMetadata,
    cancel: CancellationToken,
    browser: OnceLock<BrowserRuntime>,
    /// Execution mode governing side-effecting `BrowserRequest::Run` scripts.
    /// `CoreControlHandle` does not expose its active mode, so Form A callers
    /// that mount a browser backend synchronize it via
    /// [`CoreDaemonServer::with_execution_mode`]. Fails closed to `DryRun`.
    execution_mode: std::sync::Arc<std::sync::Mutex<ExecutionMode>>,
}

impl CoreDaemonServer {
    pub fn new(control: CoreControlHandle, claim: Option<DesktopClaim>) -> Self {
        let instance = InstanceMetadata {
            pid: std::process::id(),
            nonce: control.service_instance_id(),
            protocol_version: IPC_PROTOCOL_VERSION,
        };
        Self {
            inner: Arc::new(CoreDaemonInner {
                control,
                _claim: claim,
                instance,
                cancel: CancellationToken::new(),
                browser: OnceLock::new(),
                execution_mode: std::sync::Arc::new(std::sync::Mutex::new(ExecutionMode::DryRun)),
            }),
        }
    }

    /// Sets the execution mode used to gate side-effecting browser scripts on
    /// this Form A service (match the `CoreControlConfig.execution_mode` used
    /// to start the wrapped [`CoreControlHandle`]).
    pub fn with_execution_mode(self, mode: ExecutionMode) -> Self {
        *self.inner.execution_mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
        self
    }

    /// Mounts a model-free `ego.v1` browser backend adapter onto this service.
    pub fn with_browser(self, adapter: Arc<dyn BrowserServiceAdapter>) -> Self {
        let mode = self.inner.execution_mode.clone();
        let runtime = BrowserRuntime::new(self.control().browser_stop_hub(), adapter)
            .with_execution_mode_source(move || *mode.lock().unwrap_or_else(|e| e.into_inner()));
        let _ = self.inner.browser.set(runtime);
        self
    }

    /// Mounts a pre-configured [`BrowserRuntime`] onto this service, binding it
    /// to this service's configured execution mode.
    pub fn with_browser_runtime(self, runtime: BrowserRuntime) -> Self {
        let mode = self.inner.execution_mode.clone();
        let runtime = runtime.with_execution_mode_source(move || *mode.lock().unwrap_or_else(|e| e.into_inner()));
        let _ = self.inner.browser.set(runtime);
        self
    }

    pub fn browser_runtime(&self) -> Option<&BrowserRuntime> {
        self.inner.browser.get()
    }

    pub fn capabilities(&self) -> ServiceCapabilities {
        ServiceCapabilities {
            ego_v1: self.inner.browser.get().is_some(),
            desktop_batch: true,
            observe_view: true,
        }
    }

    pub fn instance(&self) -> &InstanceMetadata {
        &self.inner.instance
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.inner.cancel.clone()
    }

    pub fn control(&self) -> &CoreControlHandle {
        &self.inner.control
    }

    pub async fn request(&self, request: CoreIpcRequest) -> CoreIpcResponse {
        self.request_with_peer_pid(request, None).await
    }

    pub(crate) async fn request_with_peer_pid(
        &self,
        request: CoreIpcRequest,
        peer_pid: Option<u32>,
    ) -> CoreIpcResponse {
        match request {
            CoreIpcRequest::Status => {
                let session = match self.control().status().await {
                    Ok(session) => session,
                    Err(error) => return core_error_response(error),
                };
                let coexistence = match self.control().coexistence_policy().await {
                    Ok(policy) => policy,
                    Err(error) => return core_error_response(error),
                };
                CoreIpcResponse::Status {
                    session,
                    coexistence,
                    instance: self.instance().clone(),
                    capabilities: self.capabilities(),
                    route: None,
                }
            }
            CoreIpcRequest::ListMonitors => match self.control().display_topology().await {
                Ok(topology) => CoreIpcResponse::Monitors(topology),
                Err(error) => core_error_response(error),
            },
            CoreIpcRequest::Observe(capture) => self.observe(capture).await,
            CoreIpcRequest::ObservePassive(capture) => self.observe_passive(capture).await,
            CoreIpcRequest::ObserveView(req) => match self.control().observe_view(req).await {
                Ok((meta, image)) => CoreIpcResponse::ObservationView { meta, image },
                Err(error) => core_error_response(error),
            },
            CoreIpcRequest::AcquireLease {
                holder,
                domain,
                ttl_ms,
            } => match self
                .control()
                .acquire_lease_with_peer_pid(holder, domain, ttl_ms.map(Duration::from_millis), peer_pid)
                .await
            {
                Ok(Ok(lease)) => CoreIpcResponse::LeaseGranted(lease),
                Ok(Err(owner)) => CoreIpcResponse::Busy { owner },
                Err(error) => core_error_response(error),
            },
            CoreIpcRequest::ReleaseLease { lease_id, holder } => {
                match self.control().release_lease(lease_id, holder).await {
                    Ok(true) => CoreIpcResponse::LeaseReleased,
                    Ok(false) => CoreIpcResponse::Error {
                        code: IpcErrorCode::LeaseInvalid,
                        message: "Lease is not active or was already released".into(),
                    },
                    Err(error) => core_error_response(error),
                }
            }
            CoreIpcRequest::Submit {
                lease,
                envelope,
                action,
            } => match self
                .control()
                .submit_with_lease(lease, envelope, action)
                .await
            {
                Ok(CoreResultMsg::Executed { receipt, timings }) => {
                    CoreIpcResponse::Submitted {
                        receipt: ExecutionReceipt {
                            observation_id: receipt.observation_id,
                            queued_ms: u64::try_from(timings.queued.as_millis())
                                .unwrap_or(u64::MAX),
                            grounding_ms: None,
                            execution_ms: u64::try_from(timings.execution.as_millis())
                                .unwrap_or(u64::MAX),
                        },
                    }
                }
                Ok(CoreResultMsg::Batch(receipt)) => CoreIpcResponse::BatchSubmitted { receipt },
                Ok(CoreResultMsg::Planned {
                    observation_id,
                    planned_steps,
                }) => CoreIpcResponse::Planned {
                    observation_id,
                    planned_steps,
                },
                Ok(CoreResultMsg::Failed(message)) => CoreIpcResponse::Error {
                    code: IpcErrorCode::InvalidRequest,
                    message,
                },
                Ok(CoreResultMsg::Nack {
                    reason,
                    current_generation,
                    current_revision,
                }) => CoreIpcResponse::Error {
                    code: IpcErrorCode::RevisionConflict,
                    message: format!(
                        "{reason} (generation {current_generation}, revision {current_revision})"
                    ),
                },
                Err(error) => core_error_response(error),
            },
            CoreIpcRequest::Stop => match self.control().stop_with_report().await {
                Ok(report) => CoreIpcResponse::Stopped(report),
                Err(error) => core_error_response(error),
            },
            CoreIpcRequest::Pause => match self.control().pause().await {
                Ok(()) => CoreIpcResponse::Accepted,
                Err(error) => core_error_response(error),
            },
            CoreIpcRequest::Resume => match self.control().resume().await {
                Ok(()) => CoreIpcResponse::Accepted,
                Err(error) => core_error_response(error),
            },
            CoreIpcRequest::ResetSession => match self
                .control()
                .reset_session(SessionResetReason::UserRequested)
                .await
            {
                Ok(_) => CoreIpcResponse::Accepted,
                Err(error) => core_error_response(error),
            },
            CoreIpcRequest::UpdateCoexistence(policy) => match self
                .control()
                .set_coexistence_policy(policy)
                .await
            {
                Ok(_) => CoreIpcResponse::Accepted,
                Err(error) => core_error_response(error),
            },
            CoreIpcRequest::Browser(call) => {
                let Some(browser) = self.inner.browser.get() else {
                    return browser_backend_unavailable();
                };
                CoreIpcResponse::Browser(browser.execute(call).await)
            }
            CoreIpcRequest::BrowserCancel { command_id, caller } => {
                let Some(browser) = self.inner.browser.get() else {
                    return browser_backend_unavailable();
                };
                CoreIpcResponse::Browser(browser.cancel(command_id, &caller))
            }
            #[cfg(feature = "byok")]
            CoreIpcRequest::DesktopDirectCapabilities
            | CoreIpcRequest::DesktopDirect { .. }
            | CoreIpcRequest::CancelActive { .. } => CoreIpcResponse::Error {
                code: IpcErrorCode::ControlUnavailable,
                message: "DesktopDirect is served by the Form B daemon".into(),
            },
            CoreIpcRequest::Shutdown => match self.control().shutdown().await {
                Ok(()) => CoreIpcResponse::Accepted,
                Err(error) => core_error_response(error),
            },
            #[cfg(not(feature = "byok"))]
            #[allow(unreachable_patterns)]
            _ => CoreIpcResponse::Error {
                code: IpcErrorCode::ControlUnavailable,
                message: "DesktopDirect is served by the Form B daemon".into(),
            },
        }
    }

    async fn observe(&self, capture: crate::desktop::CaptureRequest) -> CoreIpcResponse {
        let before = self.control().boundary_snapshot();
        let observation = match self.control().observe(capture).await {
            Ok(observation) => observation,
            Err(error) => return core_error_response(error),
        };
        let frame = observation.frame.clone();
        let encoded = tokio::task::spawn_blocking(move || {
            crate::frame::encode_jpeg_rgba(
                frame.as_ref(),
                cua_contract::DEFAULT_JPEG_QUALITY,
                cua_contract::JpegSubsampling::S444,
            )
        })
        .await;
        // W01-07: Refuse to emit an observation encoded before a Stop or ResetSession boundary.
        let after = self.control().boundary_snapshot();
        if after.session_id != before.session_id
            || after.generation_id != before.generation_id
            || after.execution_epoch != before.execution_epoch
            || matches!(
                after.state,
                cua_contract::SessionState::Paused
                    | cua_contract::SessionState::Terminated
                    | cua_contract::SessionState::Editing
            )
        {
            return CoreIpcResponse::Error {
                code: IpcErrorCode::Blocked,
                message: "Observation superseded by stop or session reset".into(),
            };
        }
        match encoded {
            Ok(Ok(image)) => CoreIpcResponse::Observation {
                observation_id: observation.observation_id,
                bounds: observation.bounds.into(),
                image,
                monitors: observation.monitors.into_iter().map(Into::into).collect(),
                active_window: observation.active_window.map(Into::into),
                pointer: observation.pointer.map(Into::into),
            },
            Ok(Err(error)) => CoreIpcResponse::Error {
                code: IpcErrorCode::ControlUnavailable,
                message: format!("JPEG encode failed: {error}"),
            },
            Err(error) => CoreIpcResponse::Error {
                code: IpcErrorCode::ControlUnavailable,
                message: format!("Capture encode task aborted: {error}"),
            },
        }
    }

    async fn observe_passive(&self, capture: crate::desktop::CaptureRequest) -> CoreIpcResponse {
        let observation = match self.control().observe_passive(capture).await {
            Ok(observation) => observation,
            Err(error) => return core_error_response(error),
        };
        let frame = observation.frame.clone();
        let encoded = tokio::task::spawn_blocking(move || {
            crate::frame::encode_jpeg_rgba(
                frame.as_ref(),
                cua_contract::DEFAULT_JPEG_QUALITY,
                cua_contract::JpegSubsampling::S444,
            )
        })
        .await;
        match encoded {
            Ok(Ok(image)) => CoreIpcResponse::Observation {
                observation_id: observation.observation_id,
                bounds: observation.bounds.into(),
                image,
                monitors: observation.monitors.into_iter().map(Into::into).collect(),
                active_window: observation.active_window.map(Into::into),
                pointer: observation.pointer.map(Into::into),
            },
            Ok(Err(error)) => CoreIpcResponse::Error {
                code: IpcErrorCode::ControlUnavailable,
                message: format!("JPEG encode failed: {error}"),
            },
            Err(error) => CoreIpcResponse::Error {
                code: IpcErrorCode::ControlUnavailable,
                message: format!("Capture encode task aborted: {error}"),
            },
        }
    }
}

fn browser_backend_unavailable() -> CoreIpcResponse {
    CoreIpcResponse::Error {
        code: IpcErrorCode::BrowserBackendUnavailable,
        message: "Browser backend (ego.v1) is not mounted on this service".into(),
    }
}

fn core_error_response(error: CoreControlError) -> CoreIpcResponse {
    match error {
        CoreControlError::Busy(owner) => CoreIpcResponse::Busy { owner },
        CoreControlError::LeaseRejected { code, message } => {
            CoreIpcResponse::Error { code, message }
        }
        CoreControlError::BackgroundStrictDenied => CoreIpcResponse::Error {
            code: IpcErrorCode::BackgroundStrictDenied,
            message: CoreControlError::BackgroundStrictDenied.to_string(),
        },
        CoreControlError::ConfirmationRequired => CoreIpcResponse::Error {
            code: IpcErrorCode::Blocked,
            message: CoreControlError::ConfirmationRequired.to_string(),
        },
        other @ CoreControlError::CleanupPending(_) => CoreIpcResponse::Error {
            code: IpcErrorCode::ControlUnavailable,
            message: other.to_string(),
        },
        CoreControlError::Claim(claim_err) => {
            let code = match claim_err {
                crate::control::ClaimError::Busy(_) => IpcErrorCode::Busy,
                crate::control::ClaimError::Io { .. } => IpcErrorCode::IoError,
            };
            CoreIpcResponse::Error {
                code,
                message: claim_err.to_string(),
            }
        }
        other => {
            let code = match &other {
                CoreControlError::Unavailable => IpcErrorCode::ControlUnavailable,
                CoreControlError::Blocked(_) => IpcErrorCode::Blocked,
                CoreControlError::InvalidRequest(_) | CoreControlError::InvalidRoi { .. } => {
                    IpcErrorCode::InvalidRequest
                }
                CoreControlError::StaleBinding(_) => IpcErrorCode::StaleBinding,
                CoreControlError::Desktop(desktop) => match desktop {
                    crate::desktop::DesktopError::Unavailable(_)
                    | crate::desktop::DesktopError::Backend(_) => IpcErrorCode::ControlUnavailable,
                    crate::desktop::DesktopError::StaleObservation(_)
                    | crate::desktop::DesktopError::InvalidInput(_) => IpcErrorCode::InvalidRequest,
                    crate::desktop::DesktopError::Cancelled => IpcErrorCode::Blocked,
                },
                CoreControlError::Busy(_)
                | CoreControlError::LeaseRejected { .. }
                | CoreControlError::BackgroundStrictDenied
                | CoreControlError::ConfirmationRequired
                | CoreControlError::CleanupPending(_)
                | CoreControlError::Claim(_) => IpcErrorCode::ControlUnavailable,
            };
            CoreIpcResponse::Error {
                code,
                message: other.to_string(),
            }
        }
    }
}

trait Accept {
    type Stream;
    fn accept(&mut self) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

impl Accept for transport::Listener {
    #[cfg(unix)]
    type Stream = tokio::net::UnixStream;
    #[cfg(windows)]
    type Stream = tokio::net::windows::named_pipe::NamedPipeServer;

    fn accept(&mut self) -> impl Future<Output = io::Result<Self::Stream>> + Send {
        transport::Listener::accept(self)
    }
}

const ACCEPT_RETRY_MIN: Duration = Duration::from_millis(10);
const ACCEPT_RETRY_MAX: Duration = Duration::from_secs(1);

/// Serve every connection until `cancel`. A failed accept says something about
/// one connection or about momentary resource pressure, never that the service
/// is finished, so it is retried with a growing pause.
async fn serve_until_cancelled<L, F>(
    listener: &mut L,
    cancel: &CancellationToken,
    serve: impl Fn(L::Stream) -> F,
) where
    L: Accept,
    F: Future<Output = io::Result<()>> + Send + 'static,
{
    let mut clients = JoinSet::new();
    let mut failures = 0u32;
    let mut resume_at = tokio::time::Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                clients.abort_all();
                while clients.join_next().await.is_some() {}
                return;
            }
            Some(_) = clients.join_next() => {},
            stream = async {
                if failures > 0 {
                    tokio::time::sleep_until(resume_at).await;
                }
                listener.accept().await
            } => match stream {
                Ok(stream) => {
                    failures = 0;
                    clients.spawn(serve(stream));
                }
                Err(error) => {
                    failures = failures.saturating_add(1);
                    if failures.is_power_of_two() {
                        tracing::warn!(
                            kind = ?error.kind(),
                            os_error = error.raw_os_error(),
                            failures,
                            "IPC accept failed; retrying"
                        );
                    }
                    let pause = ACCEPT_RETRY_MIN
                        .saturating_mul(1 << (failures - 1).min(10))
                        .min(ACCEPT_RETRY_MAX);
                    resume_at = tokio::time::Instant::now() + pause;
                }
            }
        }
    }
}

/// Bind synchronously so a successful return means this instance owns the endpoint.
pub fn spawn_core_ipc_server(
    endpoint: impl Into<PathBuf>,
    server: CoreDaemonServer,
) -> io::Result<JoinHandle<io::Result<()>>> {
    let mut listener = transport::Listener::bind(endpoint.into(), server.instance())?;
    let cancel = server.cancellation_token();
    let guard = cancel.clone().drop_guard();
    Ok(tokio::spawn(async move {
        let _guard = guard;
        serve_until_cancelled(&mut listener, &cancel, |stream| {
            let peer_pid = transport::peer_pid(&stream);
            serve_core(stream, server.clone(), peer_pid)
        })
        .await;
        Ok(())
    }))
}

/// Awaits a core IPC response while watching the one-request stream for peer
/// disconnect. Dropping the request future when the client drops its
/// connection cancels in-flight browser commands via `CommandGuard::drop`.
async fn request_or_disconnect<F, S>(request: F, stream: &mut S) -> Option<CoreIpcResponse>
where
    F: std::future::Future<Output = CoreIpcResponse>,
    S: AsyncRead + Unpin,
{
    let mut probe = [0u8; 16];
    let mut request = std::pin::pin!(request);
    loop {
        tokio::select! {
            biased;
            response = &mut request => return Some(response),
            read = stream.read(&mut probe) => match read {
                Ok(0) | Err(_) => return None,
                Ok(_) => continue,
            },
        }
    }
}

fn is_browser_request(request: &CoreIpcRequest) -> bool {
    matches!(request, CoreIpcRequest::Browser(_))
}

async fn serve_core(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    server: CoreDaemonServer,
    peer_pid: Option<u32>,
) -> io::Result<()> {
    let bytes = tokio::time::timeout(
        Duration::from_secs(10),
        receive_bytes(&mut stream, MAX_REQUEST),
    )
    .await??;
    let wire = match rmp_serde::from_slice::<CoreClientWireRequest>(&bytes) {
        Ok(wire) => {
            if wire.protocol_version != IPC_PROTOCOL_VERSION {
                let response = CoreIpcResponse::Error {
                    code: IpcErrorCode::ProtocolMismatch,
                    message: format!(
                        "IPC protocol v{IPC_PROTOCOL_VERSION} required: protocol version mismatch: expected {IPC_PROTOCOL_VERSION}, got {}",
                        wire.protocol_version
                    ),
                };
                return send(&mut stream, &response, MAX_RESPONSE).await;
            }
            wire
        }
        Err(_) => {
            // Never fall back to an untagged legacy frame or execute it.
            let response = CoreIpcResponse::Error {
                code: IpcErrorCode::ProtocolMismatch,
                message: "Incompatible or legacy IPC protocol frame".into(),
            };
            return send(&mut stream, &response, MAX_RESPONSE).await;
        }
    };
    let shutdown = matches!(wire.request, CoreIpcRequest::Shutdown);
    let response = if is_browser_request(&wire.request) {
        match request_or_disconnect(server.request_with_peer_pid(wire.request, peer_pid), &mut stream).await {
            Some(response) => response,
            None => return Ok(()),
        }
    } else {
        server.request_with_peer_pid(wire.request, peer_pid).await
    };
    let accepted_shutdown = shutdown && matches!(response, CoreIpcResponse::Accepted);
    let result = send(&mut stream, &response, MAX_RESPONSE).await;
    if accepted_shutdown {
        server.cancellation_token().cancel();
    }
    result
}

/// Client for the model-free [`CoreDaemonServer`].
#[derive(Clone, Debug)]
pub struct CoreLocalIpcClient {
    endpoint: PathBuf,
    timeout: Duration,
    explicit_timeout: bool,
}

impl CoreLocalIpcClient {
    pub fn new(endpoint: impl Into<PathBuf>) -> Self {
        Self {
            endpoint: endpoint.into(),
            timeout: IPC_CLIENT_TIMEOUT,
            explicit_timeout: false,
        }
    }

    pub fn connect_default() -> Self {
        Self::new(default_ipc_endpoint())
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self.explicit_timeout = true;
        self
    }

    pub fn endpoint(&self) -> &std::path::Path {
        &self.endpoint
    }

    /// Effective timeout for a single request: fast control RPCs keep the default
    /// 15 s bound, whereas `Submit` actions (which may execute valid slow custom
    /// pointer moves or multi-step waits) use a generous execution budget unless
    /// the caller explicitly pinned a custom timeout (H04).
    pub fn effective_timeout_for(&self, request: &CoreIpcRequest) -> Duration {
        if self.explicit_timeout {
            return self.timeout;
        }
        match request {
            CoreIpcRequest::Submit { .. } => self.timeout.max(Duration::from_secs(300)),
            _ => self.timeout,
        }
    }

    pub async fn request(&self, request: CoreIpcRequest) -> io::Result<CoreIpcResponse> {
        self.request_with_version(IPC_PROTOCOL_VERSION, request).await
    }

    pub async fn request_with_version(
        &self,
        protocol_version: u32,
        request: CoreIpcRequest,
    ) -> io::Result<CoreIpcResponse> {
        let timeout = self.effective_timeout_for(&request);
        let wire = CoreClientWireRequest {
            protocol_version,
            surface: Some(CoreWireSurface::Core),
            request,
        };
        tokio::time::timeout(timeout, async {
            let mut stream = transport::connect(&self.endpoint).await?;
            send(&mut stream, &wire, MAX_REQUEST).await?;
            receive(&mut stream, MAX_RESPONSE).await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC request timed out"))?
    }

    /// Sends one raw length-prefixed frame to verify rejection of legacy or
    /// malformed protocol payloads.
    pub async fn send_raw_bytes(&self, payload: &[u8]) -> io::Result<CoreIpcResponse> {
        let len = u32::try_from(payload.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "IPC frame too large"))?;
        tokio::time::timeout(self.timeout, async {
            let mut stream = transport::connect(&self.endpoint).await?;
            stream.write_u32(len).await?;
            stream.write_all(payload).await?;
            stream.flush().await?;
            receive(&mut stream, MAX_RESPONSE).await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "IPC request timed out"))?
    }
}

/// Bind synchronously so a successful return means this instance owns the endpoint.
#[cfg(feature = "byok")]
pub fn spawn_ipc_server(
    endpoint: impl Into<PathBuf>,
    server: DaemonServer,
) -> io::Result<JoinHandle<io::Result<()>>> {
    let endpoint = endpoint.into();
    server.set_ipc_endpoint(endpoint.clone());
    let mut listener = transport::Listener::bind(endpoint, server.instance())?;
    let cancel = server.cancellation_token();
    let guard = cancel.clone().drop_guard();
    let background = server.run_background();
    Ok(tokio::spawn(async move {
        let _guard = guard;
        serve_until_cancelled(&mut listener, &cancel, |stream| {
            let peer_pid = transport::peer_pid(&stream);
            serve(stream, server.clone(), peer_pid)
        })
        .await;
        // The endpoint stays claimed until cleanup is done, so a successor
        // cannot start while this instance still owns the desktop.
        background.await.map_err(io::Error::other)
    }))
}

#[cfg(feature = "byok")]
async fn serve(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    server: DaemonServer,
    peer_pid: Option<u32>,
) -> io::Result<()> {
    let bytes = tokio::time::timeout(
        Duration::from_secs(10),
        receive_bytes(&mut stream, MAX_REQUEST),
    )
    .await??;
    // 1. Explicit core-surface envelope from CoreLocalIpcClient (Form A / bridge).
    if let Ok(core_wire) = rmp_serde::from_slice::<CoreClientWireRequest>(&bytes)
        && matches!(core_wire.surface, Some(CoreWireSurface::Core))
    {
        if core_wire.protocol_version != IPC_PROTOCOL_VERSION {
            let response = CoreIpcResponse::Error {
                code: IpcErrorCode::ProtocolMismatch,
                message: format!(
                    "IPC protocol v{IPC_PROTOCOL_VERSION} required: protocol version mismatch: expected {IPC_PROTOCOL_VERSION}, got {}",
                    core_wire.protocol_version
                ),
            };
            return send(&mut stream, &response, MAX_RESPONSE).await;
        }
        let shutdown = matches!(core_wire.request, CoreIpcRequest::Shutdown);
        let response = if is_browser_request(&core_wire.request) {
            match request_or_disconnect(server.core_request_with_peer_pid(core_wire.request, peer_pid), &mut stream).await {
                Some(response) => response,
                None => return Ok(()),
            }
        } else {
            server.core_request_with_peer_pid(core_wire.request, peer_pid).await
        };
        let accepted_shutdown = shutdown && matches!(response, CoreIpcResponse::Accepted);
        let result = send(&mut stream, &response, MAX_RESPONSE).await;
        if accepted_shutdown {
            server.cancellation_token().cancel();
        }
        return result;
    }

    // 2. Existing Form B IpcWireRequest (LocalIpcClient / TUI / CLI / MCP).
    let request = match rmp_serde::from_slice::<IpcWireRequest>(&bytes) {
        Ok(wire) => {
            if wire.protocol_version == crate::host::IPC_PROTOCOL_VERSION
                || matches!(wire.request, IpcRequest::Status)
            {
                wire.request
            } else {
                let response = IpcResponse::Error {
                    code: "protocol_mismatch".into(),
                    message: format!(
                        "IPC protocol v{} required",
                        crate::host::IPC_PROTOCOL_VERSION
                    ),
                };
                return send(&mut stream, &response, MAX_RESPONSE).await;
            }
        }
        Err(_) => {
            // 3. Raw v2 IpcWireEnvelope<CoreIpcRequest> without `surface` (e.g.
            //    external v2 client sending AcquireLease / ReleaseLease / Submit).
            if let Ok(core_wire) = rmp_serde::from_slice::<IpcWireEnvelope<CoreIpcRequest>>(&bytes)
            {
                if let Err(error) = core_wire.verify_version() {
                    let response = CoreIpcResponse::Error {
                        code: IpcErrorCode::ProtocolMismatch,
                        message: format!(
                            "IPC protocol v{IPC_PROTOCOL_VERSION} required: {error}"
                        ),
                    };
                    return send(&mut stream, &response, MAX_RESPONSE).await;
                }
                let shutdown = matches!(core_wire.request, CoreIpcRequest::Shutdown);
                let response = if is_browser_request(&core_wire.request) {
                    match request_or_disconnect(server.core_request_with_peer_pid(core_wire.request, peer_pid), &mut stream).await {
                        Some(response) => response,
                        None => return Ok(()),
                    }
                } else {
                    server.core_request_with_peer_pid(core_wire.request, peer_pid).await
                };
                let accepted_shutdown = shutdown && matches!(response, CoreIpcResponse::Accepted);
                let result = send(&mut stream, &response, MAX_RESPONSE).await;
                if accepted_shutdown {
                    server.cancellation_token().cancel();
                }
                return result;
            }
            match rmp_serde::from_slice::<IpcRequest>(&bytes) {
                Ok(IpcRequest::Status) => IpcRequest::Status,
                Ok(_) | Err(_) => {
                    let response = IpcResponse::Error {
                        code: "protocol_mismatch".into(),
                        message: format!(
                            "IPC protocol v{} required or incompatible request frame",
                            crate::host::IPC_PROTOCOL_VERSION
                        ),
                    };
                    return send(&mut stream, &response, MAX_RESPONSE).await;
                }
            }
        }
    };
    // Dedicated long-lived read-only event streams on the Form B IPC boundary.
    if let IpcRequest::DeliverySubscribeEvents {
        session_id,
        topics,
        draws,
    } = request
    {
        return serve_delivery_event_stream(stream, &server, session_id, topics, draws).await;
    }
    if matches!(request, IpcRequest::ControlSubscribeHotkeys) {
        return serve_hotkey_event_stream(&mut stream, &server).await;
    }
    if let IpcRequest::ControlSubscribeState { approver } = request {
        return serve_control_state_stream(stream, &server, approver).await;
    }
    if let IpcRequest::OperatorWatch {
        task_id,
        after_seq,
        limit,
    } = request
    {
        return serve_operator_watch_stream(stream, &server, task_id, after_seq, limit).await;
    }
    if matches!(request, IpcRequest::ControlShowBrowserRun) {
        return serve_browser_run(stream, &server).await;
    }
    if matches!(request, IpcRequest::AudioSubscribeTelemetry) {
        return serve_audio_telemetry_stream(&mut stream, &server).await;
    }
    if matches!(request, IpcRequest::VoiceSubscribeEvents) {
        return serve_voice_event_stream(&mut stream, &server).await;
    }
    if matches!(request, IpcRequest::VoiceSubscribeSpeech) {
        return serve_voice_speech_stream(&mut stream, &server).await;
    }
    if let IpcRequest::VoiceApply(payload) = request {
        let cancel = tokio_util::sync::CancellationToken::new();
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut eof_buf = [0u8; 16];
        let mut apply_fut =
            std::pin::pin!(server.request_voice_apply_cancellable(payload, cancel.clone()));
        let response = tokio::select! {
            biased;
            resp = &mut apply_fut => resp,
            _ = reader.read(&mut eof_buf) => {
                // Client disconnected or timed out: cancel the in-flight trial-load so the
                // runtime never commits after the caller walked away (`B0-3`).
                cancel.cancel();
                let _ = apply_fut.await;
                return Ok(());
            }
        };
        return send(&mut writer, &response, MAX_RESPONSE).await;
    }

    // The original v2 Status predates Russian locale support.
    let legacy_status_client = matches!(request, IpcRequest::Status);
    let shutdown = matches!(request, IpcRequest::Shutdown);
    let mut response = server.request(request).await;
    if legacy_status_client
        && let IpcResponse::Status(status) = &mut response
        && status.settings.locale == crate::i18n::Locale::Ru
    {
        status.settings.locale = crate::i18n::Locale::En;
    }
    let result = send(&mut stream, &response, MAX_RESPONSE).await;
    if shutdown && response == IpcResponse::Accepted {
        server.cancellation_token().cancel();
    }
    result
}

#[cfg(feature = "byok")]
async fn serve_voice_event_stream(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    server: &DaemonServer,
) -> io::Result<()> {
    #[cfg(feature = "voice-hub")]
    {
        use tokio::sync::broadcast;
        let Some(rt) = server.voice_runtime() else {
            let err = IpcResponse::VoiceError(cua_contract::voice_hub::VoiceError::new(
                "unsupported_host",
                "ipc",
                "voice runtime not mounted on daemon",
                false,
            ));
            return send(stream, &err, MAX_RESPONSE).await;
        };
        let mut rx = rt.subscribe_state();
        let initial = IpcResponse::VoiceState(rt.snapshot());
        send(stream, &initial, MAX_RESPONSE).await?;
        let cancel = server.cancellation_token();
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                next = rx.recv() => match next {
                    Ok(state) => {
                        if send(stream, &IpcResponse::VoiceState(state), MAX_RESPONSE).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let resync = IpcResponse::VoiceState(rt.snapshot());
                        if send(stream, &resync, MAX_RESPONSE).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
        Ok(())
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = server;
        let err = IpcResponse::VoiceError(cua_contract::voice_hub::VoiceError::new(
            "unsupported_host",
            "ipc",
            "voice-hub feature not compiled on daemon",
            false,
        ));
        send(stream, &err, MAX_RESPONSE).await
    }
}

#[cfg(feature = "byok")]
async fn serve_voice_speech_stream(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    server: &DaemonServer,
) -> io::Result<()> {
    #[cfg(feature = "voice-hub")]
    {
        use tokio::sync::broadcast;
        let Some(rt) = server.voice_runtime() else {
            let err = IpcResponse::VoiceError(cua_contract::voice_hub::VoiceError::new(
                "unsupported_host",
                "ipc",
                "voice runtime not mounted on daemon",
                false,
            ));
            return send(stream, &err, MAX_RESPONSE).await;
        };
        let mut rx = rt.subscribe_speech_final();
        let cancel = server.cancellation_token();
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                next = rx.recv() => match next {
                    Ok(ev) => {
                        let resp = IpcResponse::VoiceSpeechFinal {
                            session_epoch: ev.session_epoch,
                            scope: ev.scope,
                            utterance_id: ev.utterance_id,
                            text: ev.text,
                        };
                        if send(stream, &resp, MAX_RESPONSE).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
        Ok(())
    }
    #[cfg(not(feature = "voice-hub"))]
    {
        let _ = server;
        let err = IpcResponse::VoiceError(cua_contract::voice_hub::VoiceError::new(
            "unsupported_host",
            "ipc",
            "voice-hub feature not compiled on daemon",
            false,
        ));
        send(stream, &err, MAX_RESPONSE).await
    }
}

#[cfg(feature = "byok")]
async fn serve_delivery_event_stream(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    server: &DaemonServer,
    session_id: String,
    topics: Vec<cua_contract::RuntimeEventTopic>,
    draws: Vec<String>,
) -> io::Result<()> {
    use cua_contract::RuntimeEventTopic;
    use tokio::sync::broadcast;

    let hub = server
        .delivery()
        .map(|d| d.event_hub().clone())
        .or_else(|| server.control().event_hub());
    let Some(hub) = hub else {
        let err = IpcResponse::Error {
            code: "unavailable".into(),
            message: "runtime event hub not mounted on daemon".into(),
        };
        return send(&mut stream, &err, MAX_RESPONSE).await;
    };
    let _drawn = server.leave_hints_to(draws).await;
    let cancel = server.cancellation_token();
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut hangup = [0_u8; 1];
    let allow_user_message =
        topics.contains(&RuntimeEventTopic::UserMessage) && server.delivery().is_some();
    let topic_set: std::collections::BTreeSet<RuntimeEventTopic> = topics.into_iter().collect();

    let wildcard_sessions = session_id.is_empty();
    let (mut rx, mut watermark_seq) = if allow_user_message {
        if wildcard_sessions {
            let (rx, snapshots, wm) = hub.subscribe_all_with_snapshots();
            for snap in snapshots {
                send(&mut writer, &IpcResponse::RuntimeEventSnapshot(snap), MAX_RESPONSE).await?;
            }
            (rx, wm)
        } else {
            let (rx, snapshot) = hub.subscribe_with_session_snapshot(&session_id);
            let wm = snapshot.seq;
            send(&mut writer, &IpcResponse::RuntimeEventSnapshot(snapshot), MAX_RESPONSE).await?;
            (rx, wm)
        }
    } else {
        (hub.subscribe(), 0)
    };

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            // The client never sends again, so this only completes on hangup.
            _ = reader.read(&mut hangup) => return Ok(()),
            recv = rx.recv() => {
                match recv {
                    Ok(event) => {
                        if !topic_set.is_empty() && !topic_set.contains(&event.topic()) {
                            continue;
                        }
                        if event.topic() == RuntimeEventTopic::UserMessage {
                            if !allow_user_message
                                || (!wildcard_sessions && event.session_id != session_id)
                                || event.seq <= watermark_seq
                            {
                                continue;
                            }
                            watermark_seq = event.seq;
                        } else if !wildcard_sessions && event.session_id != session_id {
                            continue;
                        }
                        send(&mut writer, &IpcResponse::RuntimeEventFrame(event), MAX_RESPONSE).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if allow_user_message {
                            if wildcard_sessions {
                                let (fresh_rx, snapshots, wm) = hub.subscribe_all_with_snapshots();
                                rx = fresh_rx;
                                watermark_seq = wm;
                                for snap in snapshots {
                                    send(&mut writer, &IpcResponse::RuntimeEventSnapshot(snap), MAX_RESPONSE).await?;
                                }
                            } else {
                                let (fresh_rx, snapshot) = hub.subscribe_with_session_snapshot(&session_id);
                                rx = fresh_rx;
                                watermark_seq = snapshot.seq;
                                send(&mut writer, &IpcResponse::RuntimeEventSnapshot(snapshot), MAX_RESPONSE).await?;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
    }
}

#[cfg(feature = "byok")]
async fn serve_hotkey_event_stream(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    server: &DaemonServer,
) -> io::Result<()> {
    use tokio::sync::broadcast;

    let mut rx = match server.control().hotkey_events().await {
        Ok(rx) => rx,
        Err(error) => {
            let err = IpcResponse::Error {
                code: "unavailable".into(),
                message: format!("hotkey stream unavailable: {error}"),
            };
            return send(stream, &err, MAX_RESPONSE).await;
        }
    };
    let cancel = server.cancellation_token();
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            recv = rx.recv() => {
                match recv {
                    Ok(event) => {
                        send(stream, &IpcResponse::HotkeyEvent(event), MAX_RESPONSE).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
    }
}

#[cfg(feature = "byok")]
async fn serve_control_state_stream(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    server: &DaemonServer,
    approver: bool,
) -> io::Result<()> {
    let mut state = server.control().surface();
    let _approver = approver.then(|| server.control().register_approver());
    let cancel = server.cancellation_token();
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut hangup = [0_u8; 1];
    loop {
        let frame = IpcResponse::ControlState(state.borrow_and_update().clone());
        send(&mut writer, &frame, MAX_RESPONSE).await?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            // The client never sends again, so this only completes on hangup. A
            // closed window must stop counting as an approval surface at once.
            _ = reader.read(&mut hangup) => return Ok(()),
            changed = state.changed() => if changed.is_err() {
                return Ok(());
            },
        }
    }
}

#[cfg(feature = "byok")]
async fn serve_operator_watch_stream(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    server: &DaemonServer,
    task_id: JobRef,
    after_seq: u64,
    limit: Option<usize>,
) -> io::Result<()> {
    // Subscribe BEFORE reading the initial snapshot so no state/progress transition is missed.
    let mut updates = server.subscribe_operator_updates();
    let cancel = server.cancellation_token();
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut hangup = [0_u8; 1];
    let mut cursor = after_seq;
    let mut last_sent_state: Option<(super::TaskState, u64, u64)> = None;
    loop {
        let _ = updates.borrow_and_update();
        match server.operator_status_view(task_id, cursor, limit) {
            Ok(view) => {
                let done = view.state == super::TaskState::Finished
                    && view.next_cursor >= view.last_seq;
                let has_new = !view.events.is_empty()
                    || view.gap
                    || last_sent_state != Some((view.state, view.rev, view.last_seq));
                if has_new {
                    last_sent_state = Some((view.state, view.rev, view.last_seq));
                    cursor = view.next_cursor;
                    let more_buffered = view.next_cursor < view.last_seq;
                    send(&mut writer, &IpcResponse::OperatorTask(view), MAX_RESPONSE).await?;
                    if done {
                        return Ok(());
                    }
                    if more_buffered {
                        continue;
                    }
                } else if done {
                    return Ok(());
                }
            }
            Err((code, message)) => {
                let err = IpcResponse::Error { code, message };
                return send(&mut writer, &err, MAX_RESPONSE).await;
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            _ = reader.read(&mut hangup) => return Ok(()),
            changed = updates.changed() => if changed.is_err() {
                return Ok(());
            },
        }
    }
}

#[cfg(feature = "byok")]
async fn serve_browser_run(stream: impl AsyncRead + AsyncWrite + Unpin, server: &DaemonServer) -> io::Result<()> {
    struct Shown(crate::control::ControlHandle);
    impl Drop for Shown {
        fn drop(&mut self) {
            self.0.note_browser_run(false);
        }
    }
    let shown = Shown(server.control().clone());
    shown.0.note_browser_run(true);
    let cancel = server.cancellation_token();
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut hangup = [0_u8; 1];
    send(&mut writer, &IpcResponse::Accepted, MAX_RESPONSE).await?;
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {}
        // The client never sends again, so this only completes on hangup.
        _ = reader.read(&mut hangup) => {}
    }
    Ok(())
}

#[cfg(feature = "byok")]
async fn serve_audio_telemetry_stream(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    server: &DaemonServer,
) -> io::Result<()> {
    let Some(delivery) = server.delivery_service() else {
        let err = IpcResponse::Error {
            code: "delivery_unavailable".into(),
            message: "audio telemetry stream unavailable".into(),
        };
        return send(stream, &err, MAX_RESPONSE).await;
    };
    let mut rx = delivery.duplex_gate().subscribe_telemetry();
    let cancel = server.cancellation_token();
    loop {
        let tel = *rx.borrow_and_update();
        send(
            stream,
            &IpcResponse::AudioTelemetry {
                capture_level: tel.capture_level,
                speaking: tel.speaking,
                ptt_active: tel.ptt_active,
            },
            MAX_RESPONSE,
        )
        .await?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            changed = rx.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod accept_tests {
    use super::*;
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct Scripted(VecDeque<io::Result<u32>>);

    impl Accept for Scripted {
        type Stream = u32;
        async fn accept(&mut self) -> io::Result<u32> {
            match self.0.pop_front() {
                Some(next) => next,
                None => std::future::pending().await,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn accept_errors_do_not_end_the_service() {
        let mut script: VecDeque<_> = (0..40)
            .map(|_| Err(io::ErrorKind::ConnectionAborted.into()))
            .collect();
        script.push_front(Ok(1));
        script.push_back(Ok(2));
        let served = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let task = tokio::spawn({
            let (served, cancel) = (served.clone(), cancel.clone());
            async move {
                serve_until_cancelled(&mut Scripted(script), &cancel, |id| {
                    let served = served.clone();
                    async move {
                        served.fetch_add(id as usize, Ordering::SeqCst);
                        Ok(())
                    }
                })
                .await;
            }
        });
        let started = tokio::time::Instant::now();
        while served.load(Ordering::SeqCst) < 3 {
            assert!(!task.is_finished(), "one accept error ended the service");
            assert!(started.elapsed() < Duration::from_secs(120));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Paused between attempts instead of spinning on a persistent error.
        assert!(started.elapsed() > Duration::from_secs(20));
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_ends_the_service_even_while_backing_off() {
        let script = (0..1000)
            .map(|_| Err(io::ErrorKind::OutOfMemory.into()))
            .collect();
        let cancel = CancellationToken::new();
        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                serve_until_cancelled(&mut Scripted(script), &cancel, |_| async { Ok(()) }).await;
            }
        });
        tokio::time::sleep(Duration::from_secs(5)).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_millis(100), task)
            .await
            .expect("cancellation must not wait for the retry pause")
            .unwrap();
    }
}

#[cfg(test)]
mod core_tests {
    use std::sync::Arc;

    use cua_contract::{
        ActionPacing, Capabilities, ClientIdentity, CoexistencePolicy, CoreAction, Envelope,
        GrantOwner, InputDomain, OperationMode, SessionState,
    };
    use futures::future::BoxFuture;
    use futures::stream::BoxStream;
    use image::GenericImageView;
    use tokio::sync::Notify;

    use super::*;
    use crate::{
        control::CoreControlConfig,
        desktop::{
            CaptureRequest, DesktopBackend, DesktopError, FakeDesktop, InputEvent, MonitorInfo,
            Observation, Primitive, Receipt, Rect,
        },
    };

    fn endpoint_for_test() -> (PathBuf, Option<tempfile::TempDir>) {
        #[cfg(windows)]
        {
            let endpoint = PathBuf::from(format!(
                r"\\.\pipe\deskdive-core-test-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            (endpoint, None)
        }
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = dir.path().join("core.sock");
            (endpoint, Some(dir))
        }
    }

    fn small_desktop() -> FakeDesktop {
        FakeDesktop::with_monitors(vec![MonitorInfo {
            id: "primary".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 48,
            },
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }])
        .unwrap()
    }

    async fn start_core(
        desktop: Arc<dyn DesktopBackend>,
    ) -> (
        CoreDaemonServer,
        CoreLocalIpcClient,
        JoinHandle<io::Result<()>>,
        (Option<tempfile::TempDir>, tempfile::TempDir),
    ) {
        let lock_dir = tempfile::tempdir().unwrap();
        let config = CoreControlConfig {
            lock_root: Some(lock_dir.path().to_path_buf()),
            ..CoreControlConfig::default()
        };
        let control = CoreControlHandle::start(config, desktop).await.unwrap();
        let server = CoreDaemonServer::new(control, None);
        let (endpoint, guard) = endpoint_for_test();
        let handle = spawn_core_ipc_server(endpoint.clone(), server.clone()).unwrap();
        let client = CoreLocalIpcClient::new(endpoint).with_timeout(Duration::from_secs(5));
        (server, client, handle, (guard, lock_dir))
    }

    async fn shutdown_core(server: &CoreDaemonServer, handle: JoinHandle<io::Result<()>>) {
        server.cancellation_token().cancel();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn core_ipc_round_trip_lease_observe_submit_and_shutdown() {
        let (server, client, handle, _guard) = start_core(Arc::new(small_desktop())).await;

        assert_eq!(server.instance().pid, std::process::id());
        assert_eq!(server.instance().protocol_version, IPC_PROTOCOL_VERSION);
        assert_eq!(
            server.instance().nonce,
            server.control().service_instance_id()
        );

        let status = match client.request(CoreIpcRequest::Status).await.unwrap() {
            CoreIpcResponse::Status {
                session,
                coexistence,
                instance,
                capabilities,
                route,
            } => {
                assert_eq!(instance, *server.instance());
                assert_eq!(coexistence, CoexistencePolicy::default());
                assert!(!capabilities.ego_v1);
                assert_eq!(route, None);
                session
            }
            other => panic!("unexpected status reply: {other:?}"),
        };
        assert_eq!(status.state, SessionState::Ready);

        let observation_id = match client
            .request(CoreIpcRequest::Observe(CaptureRequest::default()))
            .await
            .unwrap()
        {
            CoreIpcResponse::Observation {
                observation_id,
                bounds,
                image,
                monitors,
                ..
            } => {
                assert_eq!(
                    bounds,
                    cua_contract::Rect {
                        x: 0,
                        y: 0,
                        width: 64,
                        height: 48,
                    }
                );
                assert_eq!(monitors.len(), 1);
                assert!(image.starts_with(&[0xff, 0xd8]));
                let decoded = image::load_from_memory(&image).unwrap();
                assert_eq!(decoded.dimensions(), (64, 48));
                observation_id
            }
            other => panic!("unexpected observe reply: {other:?}"),
        };

        let holder = ClientIdentity::new("worker-3", GrantOwner::Cli, Some(std::process::id()));
        let domain = InputDomain::local_desktop();
        let lease = match client
            .request(CoreIpcRequest::AcquireLease {
                holder: holder.clone(),
                domain: domain.clone(),
                ttl_ms: Some(5_000),
            })
            .await
            .unwrap()
        {
            CoreIpcResponse::LeaseGranted(lease) => {
                assert_eq!(lease.holder, holder);
                assert_eq!(lease.domain, domain);
                assert_eq!(
                    lease.service_instance_id,
                    server.control().service_instance_id()
                );
                assert_eq!(lease.ttl_ms, Some(5_000));
                lease
            }
            other => panic!("unexpected lease reply: {other:?}"),
        };

        let other_holder = ClientIdentity::new("other", GrantOwner::Mcp, None);
        assert!(matches!(
            client
                .request(CoreIpcRequest::AcquireLease {
                    holder: other_holder,
                    domain: domain.clone(),
                    ttl_ms: None,
                })
                .await
                .unwrap(),
            CoreIpcResponse::Busy {
                owner: GrantOwner::Cli
            }
        ));

        let policy = CoexistencePolicy {
            operation_mode: OperationMode::Foreground,
            auto_yield: true,
            deadband_px: 12,
        };
        assert_eq!(
            client
                .request(CoreIpcRequest::UpdateCoexistence(policy))
                .await
                .unwrap(),
            CoreIpcResponse::Accepted
        );
        match client.request(CoreIpcRequest::Status).await.unwrap() {
            CoreIpcResponse::Status { coexistence, .. } => assert_eq!(coexistence, policy),
            other => panic!("unexpected status reply: {other:?}"),
        }

        let envelope = Envelope {
            session_id: status.session_id.clone(),
            generation_id: status.generation_id,
            seq: 1,
            command_id: "inspect-1".into(),
            observation_id: Some(observation_id),
            scene_revision: status.scene_revision,
        };
        match client
            .request(CoreIpcRequest::Submit {
                lease: lease.clone(),
                envelope: envelope.clone(),
                action: CoreAction::Inspect { target: None },
            })
            .await
            .unwrap()
        {
            CoreIpcResponse::Submitted { receipt } => {
                assert_eq!(receipt.grounding_ms, None);
                assert!(receipt.observation_id > 0);
            }
            other => panic!("unexpected submit reply: {other:?}"),
        }

        // Lease validation errors keep their exact contract codes.
        let mut wrong_holder = lease.clone();
        wrong_holder.holder = ClientIdentity::new("intruder", GrantOwner::Cli, None);
        assert!(matches!(
            client
                .request(CoreIpcRequest::Submit {
                    lease: wrong_holder,
                    envelope: envelope.clone(),
                    action: CoreAction::Inspect { target: None },
                })
                .await
                .unwrap(),
            CoreIpcResponse::Error {
                code: IpcErrorCode::HolderMismatch,
                ..
            }
        ));

        let mut wrong_domain = lease.clone();
        wrong_domain.domain = InputDomain::new("remote:desktop");
        assert!(matches!(
            client
                .request(CoreIpcRequest::Submit {
                    lease: wrong_domain,
                    envelope: envelope.clone(),
                    action: CoreAction::Inspect { target: None },
                })
                .await
                .unwrap(),
            CoreIpcResponse::Error {
                code: IpcErrorCode::DomainMismatch,
                ..
            }
        ));

        let mut wrong_instance = lease.clone();
        wrong_instance.service_instance_id = uuid::Uuid::new_v4();
        assert!(matches!(
            client
                .request(CoreIpcRequest::Submit {
                    lease: wrong_instance,
                    envelope: envelope.clone(),
                    action: CoreAction::Inspect { target: None },
                })
                .await
                .unwrap(),
            CoreIpcResponse::Error {
                code: IpcErrorCode::InstanceMismatch,
                ..
            }
        ));

        let mut wrong_lease = lease.clone();
        wrong_lease.lease_id = cua_contract::GrantId(lease.lease_id.0.saturating_add(999));
        assert!(matches!(
            client
                .request(CoreIpcRequest::Submit {
                    lease: wrong_lease,
                    envelope: envelope.clone(),
                    action: CoreAction::Inspect { target: None },
                })
                .await
                .unwrap(),
            CoreIpcResponse::Error {
                code: IpcErrorCode::LeaseInvalid,
                ..
            }
        ));

        // Only the exact holder may release the lease.
        assert!(matches!(
            client
                .request(CoreIpcRequest::ReleaseLease {
                    lease_id: lease.lease_id,
                    holder: ClientIdentity::new("intruder", GrantOwner::Cli, None),
                })
                .await
                .unwrap(),
            CoreIpcResponse::Error {
                code: IpcErrorCode::HolderMismatch,
                ..
            }
        ));
        assert_eq!(
            client
                .request(CoreIpcRequest::ReleaseLease {
                    lease_id: lease.lease_id,
                    holder: holder.clone(),
                })
                .await
                .unwrap(),
            CoreIpcResponse::LeaseReleased
        );
        assert!(matches!(
            client
                .request(CoreIpcRequest::ReleaseLease {
                    lease_id: lease.lease_id,
                    holder,
                })
                .await
                .unwrap(),
            CoreIpcResponse::Error {
                code: IpcErrorCode::LeaseInvalid,
                ..
            }
        ));
        assert!(matches!(
            client
                .request(CoreIpcRequest::Submit {
                    lease,
                    envelope,
                    action: CoreAction::Inspect { target: None },
                })
                .await
                .unwrap(),
            CoreIpcResponse::Error {
                code: IpcErrorCode::LeaseInvalid,
                ..
            }
        ));

        assert_eq!(
            client.request(CoreIpcRequest::Pause).await.unwrap(),
            CoreIpcResponse::Accepted
        );
        assert!(matches!(
            client
                .request(CoreIpcRequest::Observe(CaptureRequest::default()))
                .await
                .unwrap(),
            CoreIpcResponse::Error {
                code: IpcErrorCode::Blocked,
                ..
            }
        ));
        assert_eq!(
            client.request(CoreIpcRequest::Resume).await.unwrap(),
            CoreIpcResponse::Accepted
        );

        assert_eq!(
            client.request(CoreIpcRequest::ResetSession).await.unwrap(),
            CoreIpcResponse::Accepted
        );
        match client.request(CoreIpcRequest::Status).await.unwrap() {
            CoreIpcResponse::Status { session, .. } => {
                assert_ne!(session.session_id, status.session_id);
            }
            other => panic!("unexpected status reply: {other:?}"),
        }

        match client.request(CoreIpcRequest::Stop).await.unwrap() {
            CoreIpcResponse::Stopped(report) => {
                assert!(report.cleanup_confirmed);
                assert_eq!(report.applied_prefix, 0);
                assert!(!report.in_flight_unknown);
            }
            other => panic!("expected Stopped(StopReport), got {other:?}"),
        }
        match client.request(CoreIpcRequest::Status).await.unwrap() {
            CoreIpcResponse::Status { session, .. } => {
                assert_eq!(session.state, SessionState::Terminated);
            }
            other => panic!("unexpected status reply: {other:?}"),
        }

        assert_eq!(
            client.request(CoreIpcRequest::Shutdown).await.unwrap(),
            CoreIpcResponse::Accepted
        );
        server.cancellation_token().cancelled().await;
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn core_ipc_rejects_wrong_protocol_and_legacy_frames_without_executing() {
        let (server, client, handle, _guard) = start_core(Arc::new(small_desktop())).await;

        let wrong_version = client
            .request_with_version(IPC_PROTOCOL_VERSION + 1, CoreIpcRequest::Status)
            .await
            .unwrap();
        assert!(matches!(
            wrong_version,
            CoreIpcResponse::Error {
                code: IpcErrorCode::ProtocolMismatch,
                ..
            }
        ));
        let wrong_version_mutation = client
            .request_with_version(1, CoreIpcRequest::Stop)
            .await
            .unwrap();
        assert!(matches!(
            wrong_version_mutation,
            CoreIpcResponse::Error {
                code: IpcErrorCode::ProtocolMismatch,
                ..
            }
        ));

        // Untagged legacy v2 frames and unknown variants are rejected, never executed.
        for raw in [
            rmp_serde::to_vec_named(&"stop").unwrap(),
            rmp_serde::to_vec_named(&"status").unwrap(),
            rmp_serde::to_vec_named(&serde_json::json!({
                "observe": {"monitor_id": null, "max_size": null}
            }))
            .unwrap(),
            rmp_serde::to_vec_named(&serde_json::json!({
                "protocol_version": IPC_PROTOCOL_VERSION,
                "request": "unknown_variant"
            }))
            .unwrap(),
            rmp_serde::to_vec_named(&serde_json::Value::Null).unwrap(),
            vec![0xc1],
        ] {
            let reply = client.send_raw_bytes(&raw).await.unwrap();
            assert_eq!(
                reply,
                CoreIpcResponse::Error {
                    code: IpcErrorCode::ProtocolMismatch,
                    message: "Incompatible or legacy IPC protocol frame".into(),
                }
            );
        }

        match client.request(CoreIpcRequest::Status).await.unwrap() {
            CoreIpcResponse::Status { session, .. } => {
                assert_eq!(session.state, SessionState::Ready);
            }
            other => panic!("unexpected status reply: {other:?}"),
        }

        shutdown_core(&server, handle).await;
    }

    struct BlockingApply {
        inner: FakeDesktop,
        entered: Arc<Notify>,
    }

    impl DesktopBackend for BlockingApply {
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            DesktopBackend::observe(&self.inner, request)
        }

        fn apply(
            &self,
            observation_id: u64,
            primitive: Primitive,
            cancellation_token: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            DesktopBackend::apply(&self.inner, observation_id, primitive, cancellation_token)
        }

        fn apply_paced(
            &self,
            observation_id: u64,
            primitive: Primitive,
            pacing: ActionPacing,
            cancellation_token: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            let entered = self.entered.clone();
            let dispatched = DesktopBackend::apply_paced(
                &self.inner,
                observation_id,
                primitive,
                pacing,
                cancellation_token.clone(),
            );
            Box::pin(async move {
                entered.notify_one();
                cancellation_token.cancelled().await;
                dispatched.await
            })
        }

        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            DesktopBackend::events(&self.inner)
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            DesktopBackend::release_all_inputs(&self.inner)
        }

        fn capabilities(&self) -> Capabilities {
            DesktopBackend::capabilities(&self.inner)
        }
    }

    #[tokio::test]
    async fn high_priority_stop_preempts_an_in_flight_submit_on_another_connection() {
        let entered = Arc::new(Notify::new());
        let desktop: Arc<dyn DesktopBackend> = Arc::new(BlockingApply {
            inner: small_desktop(),
            entered: entered.clone(),
        });
        let (server, client, handle, _guard) = start_core(desktop).await;

        let status = match client.request(CoreIpcRequest::Status).await.unwrap() {
            CoreIpcResponse::Status { session, .. } => session,
            other => panic!("unexpected status reply: {other:?}"),
        };
        let lease = match client
            .request(CoreIpcRequest::AcquireLease {
                holder: ClientIdentity::new("busy-writer", GrantOwner::Cli, None),
                domain: InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await
            .unwrap()
        {
            CoreIpcResponse::LeaseGranted(lease) => lease,
            other => panic!("unexpected lease reply: {other:?}"),
        };
        let envelope = Envelope {
            session_id: status.session_id,
            generation_id: status.generation_id,
            seq: 1,
            command_id: "slow-move".into(),
            observation_id: None,
            scene_revision: status.scene_revision,
        };
        let submit_client = client.clone();
        let submit = tokio::spawn(async move {
            submit_client
                .request(CoreIpcRequest::Submit {
                    lease,
                    envelope,
                    action: CoreAction::Move {
                        target: cua_contract::Target::Point(cua_contract::NormPoint { x: 0.5, y: 0.5 }),
                    },
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();

        // The request lane is occupied by the in-flight submit. Stop on a second
        // connection must still complete immediately on the control lane.
        let stop = tokio::time::timeout(Duration::from_secs(2), client.request(CoreIpcRequest::Stop))
            .await
            .expect("stop must not wait behind an in-flight submit")
            .unwrap();
        match stop {
            CoreIpcResponse::Stopped(report) => {
                assert!(report.cleanup_confirmed);
                assert_eq!(report.applied_prefix, 0);
                assert!(report.in_flight_unknown);
            }
            other => panic!("expected Stopped(StopReport), got {other:?}"),
        }

        let submit_reply = tokio::time::timeout(Duration::from_secs(2), submit)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            submit_reply,
            CoreIpcResponse::Error {
                code: IpcErrorCode::Blocked,
                ..
            }
        ));
        match client.request(CoreIpcRequest::Status).await.unwrap() {
            CoreIpcResponse::Status { session, .. } => {
                assert_eq!(session.state, SessionState::Terminated);
            }
            other => panic!("unexpected status reply: {other:?}"),
        }

        shutdown_core(&server, handle).await;
    }

    #[test]
    fn core_error_response_preserves_exact_contract_codes() {
        for (error, expected) in [
            (
                CoreControlError::LeaseRejected {
                    code: IpcErrorCode::LeaseInvalid,
                    message: "stale".into(),
                },
                IpcErrorCode::LeaseInvalid,
            ),
            (
                CoreControlError::LeaseRejected {
                    code: IpcErrorCode::LeaseExpired,
                    message: "expired".into(),
                },
                IpcErrorCode::LeaseExpired,
            ),
            (
                CoreControlError::LeaseRejected {
                    code: IpcErrorCode::HolderMismatch,
                    message: "holder".into(),
                },
                IpcErrorCode::HolderMismatch,
            ),
            (
                CoreControlError::LeaseRejected {
                    code: IpcErrorCode::DomainMismatch,
                    message: "domain".into(),
                },
                IpcErrorCode::DomainMismatch,
            ),
            (
                CoreControlError::LeaseRejected {
                    code: IpcErrorCode::InstanceMismatch,
                    message: "instance".into(),
                },
                IpcErrorCode::InstanceMismatch,
            ),
            (
                CoreControlError::InvalidRequest("bad".into()),
                IpcErrorCode::InvalidRequest,
            ),
            (
                CoreControlError::Blocked(SessionState::Paused),
                IpcErrorCode::Blocked,
            ),
            (
                CoreControlError::Unavailable,
                IpcErrorCode::ControlUnavailable,
            ),
        ] {
            assert!(matches!(
                core_error_response(error),
                CoreIpcResponse::Error { code, .. } if code == expected
            ));
        }
        assert!(matches!(
            core_error_response(CoreControlError::Busy(GrantOwner::Cli)),
            CoreIpcResponse::Busy {
                owner: GrantOwner::Cli
            }
        ));
    }

    #[cfg(feature = "byok")]
    #[tokio::test]
    async fn h10_delivery_event_stream_serves_feedback_without_delivery_sqlite() {
        let hub = crate::delivery::RuntimeEventHub::default();
        let dir = tempfile::tempdir().unwrap();
        let app = crate::config::AppConfig::default();
        let desktop: Arc<dyn DesktopBackend> = Arc::new(small_desktop());
        let overlay: Arc<dyn crate::overlay::Overlay> =
            Arc::new(crate::overlay::NoopOverlay::new());
        let models =
            crate::models::routing::build_models(&crate::models::RoutingConfig::default()).unwrap();
        let runtime = crate::control::ControlRuntime {
            event_hub: Some(hub.clone()),
            ..crate::control::ControlRuntime::default()
        };
        let control = crate::control::ControlHandle::start_with_runtime(
            crate::control::ControlConfig::from(&app),
            desktop.clone(),
            overlay.clone(),
            None,
            models,
            runtime,
        )
        .await
        .unwrap();
        let ledger =
            Arc::new(crate::telemetry::JsonlLedger::new(dir.path().join("telemetry")).unwrap());
        // Intentionally DO NOT call `.with_delivery(...)`: delivery SQLite is absent!
        let server = crate::daemon::DaemonServer::new_with_options(
            control,
            overlay,
            dir.path().join("deskdive.toml"),
            &app,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .unwrap();
        assert!(server.delivery().is_none());

        let (server_stream, mut client_stream) = tokio::io::duplex(64 * 1024);
        let server_clone = server.clone();
        let serve_task = tokio::spawn(async move {
            serve_delivery_event_stream(
                server_stream,
                &server_clone,
                String::new(),
                vec![
                    cua_contract::RuntimeEventTopic::PointerButton,
                    cua_contract::RuntimeEventTopic::SessionState,
                ],
                Vec::new(),
            )
            .await
        });

        // Give subscriber task a moment to attach to the broadcast channel.
        tokio::time::sleep(Duration::from_millis(20)).await;
        hub.publish(
            "real-session-h10",
            Some("mon-right".into()),
            cua_contract::RuntimeEventPayload::SessionState {
                state: cua_contract::OverlaySessionState::Working,
                reason: None,
            },
        );

        let frame = tokio::time::timeout(
            Duration::from_secs(2),
            receive::<IpcResponse>(&mut client_stream, MAX_RESPONSE),
        )
        .await
        .expect("stream frame timeout")
        .expect("stream decode");
        match frame {
            IpcResponse::RuntimeEventFrame(ev) => {
                assert_eq!(ev.session_id, "real-session-h10");
                assert_eq!(ev.monitor_id.as_deref(), Some("mon-right"));
                assert!(ev.seq >= 1);
            }
            other => panic!("expected RuntimeEventFrame without SQLite delivery, got {other:?}"),
        }

        server.cancellation_token().cancel();
        let _ = serve_task.await;
    }

    #[test]
    fn r2_h04_submit_ipc_timeout_exceeds_15s_for_slow_moves() {
        let client = CoreLocalIpcClient::new(PathBuf::from("dummy.sock"));
        assert_eq!(
            client.effective_timeout_for(&CoreIpcRequest::Status),
            IPC_CLIENT_TIMEOUT
        );
        let submit_req = CoreIpcRequest::Submit {
            lease: cua_contract::LeaseToken {
                lease_id: cua_contract::GrantId(1),
                holder: ClientIdentity::new("test", GrantOwner::Cli, None),
                domain: InputDomain::local_desktop(),
                service_instance_id: Uuid::new_v4(),
                epoch: cua_contract::ExecutionEpoch::default(),
                ttl_ms: Some(30_000),
            },
            envelope: Envelope {
                session_id: "s".into(),
                generation_id: 1,
                seq: 1,
                command_id: "slow".into(),
                observation_id: None,
                scene_revision: 0,
            },
            action: CoreAction::Move {
                target: cua_contract::Target::Point(cua_contract::NormPoint { x: 0.5, y: 0.5 }),
            },
        };
        assert!(
            client.effective_timeout_for(&submit_req) >= Duration::from_secs(60),
            "Submit IPC timeout must allow legitimate slow custom moves > 15s"
        );
    }

    #[cfg(feature = "byok")]
    #[test]
    fn observation_view_image_uses_msgpack_bin_via_serde_bytes() {
        let payload = vec![0xFFu8; 4096];
        let meta = crate::frame::build_wire_observation_meta(
            7,
            "s".into(),
            1,
            cua_contract::ExecutionEpoch::default(),
            0,
            None,
            cua_contract::Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            (64, 64),
            cua_contract::Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            (64, 64),
            cua_contract::ImageFormat::Jpeg,
            Vec::new(),
            None,
            None,
            None,
            false,
            false,
            None,
        );
        let msg = IpcResponse::ObservationView {
            meta,
            image: payload.clone(),
        };
        let encoded = rmp_serde::to_vec_named(&msg).expect("encode ObservationView");
        // Without serde_bytes, 4096 bytes of 0xFF serialize as a MessagePack array of
        // uint8 items (~8192 bytes). With serde_bytes, it serializes as a single bin
        // chunk (~4096 bytes + small metadata overhead).
        assert!(
            encoded.len() < payload.len() + 1024,
            "expected compact msgpack bin encoding, got {} bytes for {} byte image",
            encoded.len(),
            payload.len()
        );
        let decoded: IpcResponse =
            rmp_serde::from_slice(&encoded).expect("decode ObservationView");
        match decoded {
            IpcResponse::ObservationView { image, .. } => assert_eq!(image, payload),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn core_wire_request_tolerates_unknown_fields() {
        let wire: CoreClientWireRequest = serde_json::from_str(
            r#"{"protocol_version": 2, "future_field": "tolerated", "request": "status"}"#,
        )
        .expect("core wire request tolerates unknown fields");
        assert_eq!(wire.protocol_version, 2);
        assert!(wire.surface.is_none());
        assert_eq!(wire.request, CoreIpcRequest::Status);
    }

    #[cfg(feature = "byok")]
    #[test]
    fn ipc_wire_request_and_requests_tolerate_unknown_fields() {
        let status: IpcWireRequest = serde_json::from_str(
            r#"{"protocol_version": 2, "future_field": "tolerated", "request": "status"}"#,
        )
        .expect("ipc wire request tolerates unknown fields");
        assert_eq!(status.protocol_version, 2);
        assert_eq!(status.request, IpcRequest::Status);

        let prompt: IpcWireRequest = serde_json::from_str(
            r#"{
                "protocol_version": 2,
                "request": {
                    "prompt": {"text": "hello", "future_field": "tolerated"}
                }
            }"#,
        )
        .expect("ipc request struct variant tolerates unknown fields");
        assert_eq!(
            prompt.request,
            IpcRequest::Prompt {
                text: "hello".into()
            }
        );
    }
}
