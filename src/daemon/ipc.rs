use std::{io, path::PathBuf, time::Duration};

pub use divekit_local_ipc::{ClientStream as AttachLease, CoreLocalIpcClient, IPC_CLIENT_TIMEOUT};
#[cfg(feature = "byok")]
use divekit_local_ipc::{
    self as transport, CoreClientWireRequest, CoreWireSurface, MAX_REQUEST, MAX_RESPONSE,
    is_browser_request, receive_msgpack as receive, receive_raw as receive_bytes,
    request_or_disconnect, send_msgpack as send, serve_until_cancelled,
};
#[cfg(feature = "byok")]
use divekit_contract::{CoreIpcRequest, CoreIpcResponse, IPC_PROTOCOL_VERSION, IpcErrorCode};
#[cfg(feature = "byok")]
use divekit_contract::IpcWireEnvelope;
#[cfg(feature = "byok")]
use futures::future::BoxFuture;
#[cfg(feature = "byok")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "byok")]
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
#[cfg(feature = "byok")]
use tokio::task::JoinHandle;
#[cfg(feature = "byok")]
use uuid::Uuid;

#[cfg(feature = "byok")]
use super::{
    DaemonServer, DaemonStatus, DiscoverResponse, GrantOwner, JobRef, OperatorControl,
    OperatorControlV2, OperatorControlV2Response, OperatorRunAck, OperatorRunRequest,
    OperatorTaskContract, PromptReceipt, RuntimeSettings, RuntimeSettingsPatch, SteerAck,
    SteerReceipt, TaskView, UplinkInfo, UplinkProgressPage,
};
#[cfg(feature = "byok")]
use crate::{
    config::{MemoryProfileId, MemoryRevision},
    control::{Envelope, SessionResetOutcome, Update},
    desktop::{CaptureRequest, MonitorInfo, PointerState, Rect, WindowInfo},
};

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
    AttachLease { runtime_instance: Uuid },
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
    OperatorStartManaged { task_id: JobRef, contract: OperatorTaskContract },
    OperatorControlManaged(OperatorControl),
    OperatorWatch {
        task_id: JobRef,
        after_seq: u64,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Operator v2 unified run envelope (new session / same-session continue / queue / steer / handoff).
    OperatorRunV2(OperatorRunRequest),
    OperatorRunManagedV2(OperatorRunRequest),
    /// Operator v2 unified control envelope (`discover` / `list` / `status` / `inspect` / `artifact` / `wait` / `cancel`).
    OperatorControlV2(OperatorControlV2),
    /// Truly passive Form B observation view that never mutates the active writer's observation_id.
    ObserveViewPassive(divekit_contract::ObserveViewRequest),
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
        severity: kiki_dive_contract::DeliverySeverity,
    },
    /// Host-scoped structured artifact card admission (body stays local).
    DeliverySubmitArtifact {
        session_id: String,
        task_id: String,
        input_segment_id: String,
        call_key: String,
        title: String,
        kind: kiki_dive_contract::ArtifactKind,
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
        patch: Option<kiki_dive_contract::DeliveryPatch>,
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
        patch: Option<kiki_dive_contract::AudioInputPatch>,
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
        mic_mode: Option<kiki_dive_contract::MicMode>,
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
        topics: Vec<kiki_dive_contract::RuntimeEventTopic>,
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
        feedback: Option<divekit_contract::InputFeedbackConfig>,
    },
    /// Dedicated read-only streaming subscription to real-time `AudioDuplexGate`
    /// telemetry (`capture_level`, `speaking`, `ptt_active`) from a resident daemon.
    AudioSubscribeTelemetry,
    /// Apply a voice slot selection (`scope`, `slot`, `binding`, `selectionRevision`).
    VoiceApply(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload),
    /// Inspect current live `VoiceState` (bindings, residency, actual backend/device, operations).
    VoiceInspect,
    /// Unload, resume, or update idle TTL on a voice slot.
    VoiceUnload(kiki_dive_contract::voice_hub::SetVoiceResidencyRequest),
    /// Run a silent self-test inside the resident voice runtime (installed models or saved profiles).
    VoiceSelfTest(kiki_dive_contract::voice_hub::DaemonVoiceSelfTestPayload),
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
        meta: divekit_contract::ObservationMeta,
        #[serde(with = "serde_bytes")]
        image: Vec<u8>,
    },
    Recording(crate::recording::RecordingStatus),
    DeliveryAccepted {
        id: String,
        wants_stop: bool,
    },
    DeliveryWindow(kiki_dive_contract::UserMessageWindow),
    DeliveryArtifact(crate::delivery::ArtifactRecord),
    DeliveryHistory(Vec<crate::delivery::StoredMessageRecord>),
    DeliveryConfig(kiki_dive_contract::EffectiveDelivery),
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
    RuntimeEventFrame(kiki_dive_contract::RuntimeEvent),
    /// Initial subscribe or lag-recovery snapshot of a cached `user.message`
    /// window, restoring state without re-triggering live toasts.
    RuntimeEventSnapshot(kiki_dive_contract::RuntimeEvent),
    HotkeyEvent(crate::control::GlobalHotkeyEvent),
    ControlState(crate::control::ControlSurfaceState),
    AudioTelemetry {
        capture_level: f32,
        speaking: bool,
        #[serde(default)]
        ptt_active: bool,
    },
    VoiceState(kiki_dive_contract::voice_hub::VoiceState),
    VoiceSelectResult(kiki_dive_contract::voice_hub::SelectVoiceResult),
    VoiceResidencyResult(kiki_dive_contract::voice_hub::SetVoiceResidencyResult),
    VoiceOperation(kiki_dive_contract::voice_hub::VoiceOperation),
    VoiceError(kiki_dive_contract::voice_hub::VoiceError),
    VoiceSpeechFinal {
        session_epoch: u64,
        scope: kiki_dive_contract::voice_hub::VoiceScope,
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
    #[cfg(all(unix, feature = "byok"))]
    if let Some(dir) = crate::config::default_config_dir() {
        return transport::resolve_endpoint(dir.join("run").join("deskdive.sock"));
    }
    divekit_local_ipc::default_ipc_endpoint()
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
    pub event: kiki_dive_contract::RuntimeEvent,
    pub is_snapshot: bool,
}

#[cfg(feature = "byok")]
#[derive(Clone, Debug)]
pub struct LocalIpcClient {
    endpoint: PathBuf,
    timeout: Duration,
}

#[cfg(feature = "byok")]
impl IpcRequest {
    pub fn operator_start(task_id: JobRef, contract: OperatorTaskContract) -> Self {
        if contract.forbid_standalone_ego {
            Self::OperatorStartManaged { task_id, contract }
        } else {
            Self::OperatorStart { task_id, contract }
        }
    }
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
    /// subsequent sanitized [`kiki_dive_contract::RuntimeEvent`] frames from the daemon.
    pub async fn subscribe_delivery_events(
        &self,
        session_id: String,
        topics: Vec<kiki_dive_contract::RuntimeEventTopic>,
    ) -> io::Result<tokio::sync::mpsc::Receiver<kiki_dive_contract::RuntimeEvent>> {
        self.subscribe_events_drawing(session_id, topics, Vec::new()).await
    }

    /// [`Self::subscribe_delivery_events`] preserving whether each frame is an
    /// initial / lag-recovery snapshot or a live event emitted after subscribe.
    pub async fn subscribe_delivery_events_with_origin(
        &self,
        session_id: String,
        topics: Vec<kiki_dive_contract::RuntimeEventTopic>,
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
        topics: Vec<kiki_dive_contract::RuntimeEventTopic>,
        draws: Vec<String>,
    ) -> io::Result<tokio::sync::mpsc::Receiver<kiki_dive_contract::RuntimeEvent>> {
        self.subscribe_events_mapped(session_id, topics, draws, |item| item.event)
            .await
    }

    async fn subscribe_events_mapped<T: Send + 'static>(
        &self,
        session_id: String,
        topics: Vec<kiki_dive_contract::RuntimeEventTopic>,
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

    /// Hold a resident lease until this stream is dropped. EOF from the server
    /// means this particular instance has gone away; never reattach implicitly.
    pub async fn attach_lease(&self, runtime_instance: Uuid) -> io::Result<AttachLease> {
        tokio::time::timeout(self.timeout, async {
            let mut stream = transport::connect(&self.endpoint).await?;
            let wire = IpcWireRequest {
                protocol_version: crate::host::IPC_PROTOCOL_VERSION,
                request: IpcRequest::AttachLease { runtime_instance },
            };
            send(&mut stream, &wire, MAX_REQUEST).await?;
            match receive(&mut stream, MAX_RESPONSE).await? {
                IpcResponse::Accepted => Ok(stream),
                IpcResponse::Error { code, message } if code == "runtime_instance_mismatch" => {
                    Err(io::Error::new(io::ErrorKind::ConnectionAborted, format!("{code}: {message}")))
                }
                IpcResponse::Error { code, message } => Err(io::Error::other(format!("{code}: {message}"))),
                other => Err(io::Error::other(format!("unexpected attach response: {other:?}"))),
            }
        }).await?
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
        feedback: Option<divekit_contract::InputFeedbackConfig>,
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
    ) -> io::Result<tokio::sync::mpsc::Receiver<kiki_dive_contract::voice_hub::VoiceState>> {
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
        tokio::sync::mpsc::Receiver<(u64, kiki_dive_contract::voice_hub::VoiceScope, String, String)>,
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

/// Bind synchronously so a successful return means this instance owns the endpoint.
#[cfg(feature = "byok")]
pub fn spawn_ipc_server(
    endpoint: impl Into<PathBuf>,
    server: DaemonServer,
) -> io::Result<JoinHandle<io::Result<()>>> {
    let endpoint = endpoint.into();
    server.set_ipc_endpoint(endpoint.clone());
    let mut listener = transport::LocalListener::bind(endpoint, server.instance())?;
    server.start_managed_watchdog();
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
    if let IpcRequest::AttachLease { runtime_instance } = request {
        if runtime_instance != server.instance().nonce {
            return send(&mut stream, &IpcResponse::Error {
                code: "runtime_instance_mismatch".into(),
                message: "The requested resident instance has been replaced".into(),
            }, MAX_RESPONSE).await;
        }
        let _lease = server.attach_client()?;
        return acknowledge_until_disconnect(stream, &server).await;
    }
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
        // The desktop GUI's existing service link is itself an EOF-bound lease.
        let _lease = server.attach_client()?;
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
    let _lease = match request {
        IpcRequest::Status | IpcRequest::StatusCurrent => None,
        _ => server.keep_alive()?,
    };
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
            let err = IpcResponse::VoiceError(kiki_dive_contract::voice_hub::VoiceError::new(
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
        let err = IpcResponse::VoiceError(kiki_dive_contract::voice_hub::VoiceError::new(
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
            let err = IpcResponse::VoiceError(kiki_dive_contract::voice_hub::VoiceError::new(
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
        let err = IpcResponse::VoiceError(kiki_dive_contract::voice_hub::VoiceError::new(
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
    topics: Vec<kiki_dive_contract::RuntimeEventTopic>,
    draws: Vec<String>,
) -> io::Result<()> {
    use kiki_dive_contract::RuntimeEventTopic;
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
    let _lease = server.keep_alive()?;
    acknowledge_until_disconnect(stream, server).await
}

#[cfg(feature = "byok")]
async fn acknowledge_until_disconnect(stream: impl AsyncRead + AsyncWrite + Unpin, server: &DaemonServer) -> io::Result<()> {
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

#[cfg(all(test, feature = "byok"))]
mod tests {
    use super::*;
    use std::sync::Arc;
    use divekit_desktop::desktop::{DesktopBackend, FakeDesktop};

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
                    kiki_dive_contract::RuntimeEventTopic::PointerButton,
                    kiki_dive_contract::RuntimeEventTopic::SessionState,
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
            kiki_dive_contract::RuntimeEventPayload::SessionState {
                state: divekit_contract::OverlaySessionState::Working,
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
    fn observation_view_image_uses_msgpack_bin_via_serde_bytes() {
        let payload = vec![0xFFu8; 4096];
        let meta = divekit_frame::build_wire_observation_meta(
            7,
            "s".into(),
            1,
            divekit_contract::ExecutionEpoch::default(),
            0,
            None,
            divekit_contract::Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            (64, 64),
            divekit_contract::Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            (64, 64),
            divekit_contract::ImageFormat::Jpeg,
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
