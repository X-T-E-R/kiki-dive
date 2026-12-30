//! CPR Skydive strict-alignment client for RustCUA.
//!
//! This module implements the Skydive application protocol, CPR HTTP signaling
//! and control endpoints (P1–P4), command assembly and dispatch for all 33
//! `Command.Kind` variants, overlay/canvas state, SQLite task-state and
//! history persistence, and the three interchangeable WebRTC transport
//! implementations.

pub mod cpr_http;
pub mod dispatcher;
pub mod display;
pub mod focus;
pub mod ink;
pub mod protocol;
pub mod recorder;
pub mod replay;
pub mod session;
pub mod state_store;
pub mod surface;
pub mod tools;
pub mod transport;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use divekit_contract::ExecutionEpoch;

pub use cpr_http::{
    CprClientConfig, CprError, CprHttpClient, FeedbackCause, FeedbackReceipt, FeedbackRequest,
    PrimaryDotResponse, SecretString, SignalingAnswer, SkydiveMediaMode, WhamUsageResponse,
};
pub use dispatcher::{
    ActionGuardSink, AutoElapsedConfirmation, ConfirmationDecision, ConfirmationRequest,
    ConfirmationSink, DispatcherConfig, E1ControlSink, FailClosedConfirmation, OverlayRenderSink,
    SkydiveDispatcher, SleepModel, command_grants_surface_focus, parse_drag_points_unclamped,
};
pub use display::{
    DisplayController, DisplayListSnapshot, DisplayPolicy, DisplaySelectionError, DisplayStrategy,
    DisplayStripLayout, DisplaySwitchReceipt, DisplayThumbnailSlot, DisplayToolExecutor,
    MosaicTileRenderInput, MultiDisplayComposer, display_containing_point, list_displays_wire_tool,
    resolve_active_display, resolve_authorized_displays, switch_display_wire_tool,
};
pub use focus::{
    AllowedWindowPolicy, FocusBindReceipt, FocusController, FocusPauseReason, FocusResolution,
    FocusScope, FocusToolExecutor, FocusTracker, LetterboxLayout, RuntimeWindowRegistry,
    WindowDescriptor, WindowFocusToken, bind_target_window_wire_tool, focus_app_wire_tool,
    is_owned_by_root, match_app_score, matches_app_identity, sanitize_prompt_label,
    window_query_wire_tool,
};
pub use ink::{CanvasInfo, Ink, InkError, MAX_CANVASES, Tone, View};
pub use protocol::{
    CloseReason, CommandAccumulator, CommandKind, CommandResult, CommandStatus, CommandUpdate,
    ConfirmCancelEvent, GuardianWait, InboundEvent, InboundEventKind, MAX_SKYDIVE_SESSION_TOOLS,
    MonotonicClock, ParsedCommand, ReadyCommand, SkydiveAppBootstrap, TaskState, TaskStateCheckpoint,
    TaskStateMutation, TaskStateSnapshot, TaskStateTask, TelemetryRecord, ToolCallEvent,
    ToolResultStatus, canonical_event_type,
};
pub use recorder::{SessionMeta, SessionRecorder};
pub use replay::{
    ReplayCommandRecord, ReplayEvent, TraceReplayAudit, TraceReplaySummary,
    inspect_trace_for_replay, load_inbound_events_from_trace, replay_events_with_audit,
    replay_events_with_dispatcher, replay_events_with_hook, replay_events_with_pacing,
    replay_trace_file,
};
pub use session::{
    CapturedVideoFrame, ConfirmHub, ConfirmOutcome, ConfirmRequest,
    DEFAULT_MEDIA_FRESHNESS_MAX_AGE, DEFAULT_VIDEO_BITRATE_BPS, DEFAULT_VIDEO_FPS,
    DEFAULT_VIDEO_PATCH_BUDGET, DecoupledSessionConfig, DecoupledSessionOutcome, EmergencyStopPort,
    FrameBaseline, FrameCaptureTimings, FrameSource, MediaFreshness, OperatorSessionGuard,
    SessionFuture, SkydiveVideoConfig, UserTextFollowUp, VideoConfigError, run_decoupled_session,
};
pub use state_store::{RtcReservationRecord, SkydiveStateStore, StateStoreError};
pub use surface::{
    ActiveFocus, ControlDomain, ControlSessionId, CustomTileRect, DEFAULT_TILE_BORDER_PX,
    DEFAULT_TILE_HEADER_PX, Hit, HitRejectReason, HitRole, RouteTicket, SceneCompileOptions,
    SceneMap, SourceGeometry, SurfaceDispatch, SurfaceId, SurfaceInputRequest, SurfaceKind,
    SurfaceLayoutKind, SurfaceManageRequest, SurfaceRotation, SurfaceRouteDecision,
    SurfaceToolController, SurfaceToolExecutor, TOOL_SURFACE_INPUT, TOOL_SURFACE_MANAGE,
    TargetPoint, TileBinding, TileId, TileLayoutInput, TileMap, TileStatus, ToolScheduleClass,
    ViewTransform, classify_skydive_tool_call, compile_scene_map, compile_scene_map_checked,
    compute_slot_and_content, format_tile_header_label, index_scene_tiles, resolve_zoom_region,
    scene_has_valid_bounds, surface_input_wire_tool, surface_manage_wire_tool,
};
pub use tools::{
    FittedToolResultFrame, NegotiatedToolSet, SharedToolAuthorization, SkydiveToolCallRequest,
    SkydiveToolExecOutcome, SkydiveToolExecutor, ToolCallAdmission, ToolCallReceiptSummary,
    ToolCallTracker, ToolRouter, call_id_fits_minimal_result, canonicalize_json,
    fit_tool_result_submit_frame, fit_tool_result_submit_frame_with_id,
    is_native_reserved_tool_name, parse_tool_call_arguments, validate_projected_wire_tool,
};
pub use transport::{
    HANDSHAKE_DIAGNOSTICS_REFRESH_TIMEOUT, RtcHandshakeDiagnostics, RtcTrackSelection,
    RtcTransportConfig, SdpCandidateCounts, SkydiveRtcTransport, TransportError, TransportEvent,
    TransportStats, VideoPixelFormat, handshake_stage_rank, normalize_inbound_event_type,
    summarize_sdp_candidates,
};

use crate::contracts::E1ActionReceipt;
use protocol::{
    INPUT_SOURCE_TYPED, ModifierNames, SessionCreatedEvent, build_result_frame,
    build_input_text_append_json, build_session_closed_json, build_telemetry_report_json,
    confirm_cancel_target, new_event_id, parse_command, parse_inbound_event,
    verify_session_created,
};

/// Errors surfaced by the high-level Skydive client.
#[derive(Debug, Error)]
pub enum SkydiveError {
    #[error(transparent)]
    Cpr(#[from] CprError),
    #[error(transparent)]
    Protocol(#[from] protocol::ProtocolError),
    #[error(transparent)]
    Transport(#[from] transport::TransportError),
    #[error(transparent)]
    State(#[from] state_store::StateStoreError),
    #[error("Skydive session.created mismatch: expected {expected:?}, received {actual:?}")]
    SessionIdMismatch { expected: String, actual: String },
    #[error("Skydive handshake timed out waiting for {0}")]
    Timeout(&'static str),
    #[error("Skydive transport closed: {0}")]
    TransportClosed(String),
    #[error("Skydive P1 media mode echo mismatch: requested {expected:?}, received {echoed:?}")]
    MediaModeMismatch { expected: String, echoed: String },
    #[error("Skydive session recorder error: {0}")]
    Recorder(String),
}

/// Guardian safety review outcome parsed from `computer.safety.finished`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyOutcome {
    Allowed,
    Blocked,
    Cancelled,
    Unavailable,
    Unknown,
}

impl SafetyOutcome {
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).unwrap_or_default() {
            "allowed" => Self::Allowed,
            "blocked" => Self::Blocked,
            "cancelled" | "canceled" => Self::Cancelled,
            "unavailable" => Self::Unavailable,
            _ => Self::Unknown,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
            Self::Unavailable => "unavailable",
            Self::Unknown => "unknown",
        }
    }

    /// Only an explicit `allowed` outcome permits subsequent commands.
    #[must_use]
    pub const fn blocks_dispatch(self) -> bool {
        !matches!(self, Self::Allowed)
    }
}

/// Recorded outcome of the latest `computer.safety.finished` event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafetyOutcomeRecord {
    pub check_id: Option<String>,
    pub outcome: SafetyOutcome,
    pub reason: Option<String>,
    pub wait_ms: u64,
}

/// Lifecycle of one inbound `memory.attachment.*` transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachmentTransferStatus {
    Requested { update_id: Option<String> },
    Receiving { received_chunks: u64, received_bytes: u64 },
    Complete { total_chunks: u64, total_bytes: u64 },
    Unavailable { reason: String },
}

/// Tracked state of one attachment transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentTransferRecord {
    pub transfer_id: Option<String>,
    pub attachment_id: Option<String>,
    pub status: AttachmentTransferStatus,
}

/// Request describing the P1 bootstrap payload and handshake behavior.
#[derive(Clone, Debug)]
pub struct BootstrapRequest {
    pub model: String,
    pub messages: Vec<String>,
    pub submission_id: Option<String>,
    pub context: Option<String>,
    pub reasoning_effort: String,
    pub elapsed_credit: bool,
    pub platform: String,
    pub previews: bool,
    pub canvases: bool,
    pub ink: bool,
    pub symbolic_hotkeys: Vec<String>,
    pub command_extensions: Vec<String>,
    pub tools: Vec<Value>,
    pub dot_id: Option<String>,
    pub frame_telemetry: bool,
    pub history: Option<protocol::HistorySession>,
    pub state_snapshot: Option<TaskStateSnapshot>,
    pub state_checkpoint: Option<TaskStateCheckpoint>,
    pub reserving: Option<bool>,
    pub instant_connect: bool,
    pub use_primary_dot_lookup: bool,
    pub session_created_timeout: Duration,
}

impl Default for BootstrapRequest {
    fn default() -> Self {
        Self {
            model: "sd-fast".to_owned(),
            messages: Vec::new(),
            submission_id: None,
            context: None,
            reasoning_effort: "medium".to_owned(),
            elapsed_credit: true,
            platform: protocol::default_platform().to_owned(),
            previews: true,
            canvases: true,
            ink: true,
            symbolic_hotkeys: Vec::new(),
            command_extensions: vec!["confirm".to_owned(), "hangup".to_owned()],
            tools: Vec::new(),
            dot_id: None,
            frame_telemetry: true,
            history: None,
            state_snapshot: None,
            state_checkpoint: None,
            reserving: None,
            instant_connect: true,
            use_primary_dot_lookup: true,
            session_created_timeout: Duration::from_secs(8),
        }
    }
}

impl BootstrapRequest {
    #[must_use]
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_message(mut self, text: impl Into<String>) -> Self {
        self.messages.push(text.into());
        self
    }

    #[must_use]
    pub fn with_messages<I, S>(mut self, messages: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.messages = messages.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub fn with_submission_id(mut self, submission_id: impl Into<String>) -> Self {
        self.submission_id = Some(submission_id.into());
        self
    }

    #[must_use]
    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = Some(context.into());
        self
    }

    #[must_use]
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = effort.into();
        self
    }

    #[must_use]
    pub fn with_elapsed_credit(mut self, enabled: bool) -> Self {
        self.elapsed_credit = enabled;
        self
    }

    #[must_use]
    pub fn with_previews(mut self, enabled: bool) -> Self {
        self.previews = enabled;
        self
    }

    #[must_use]
    pub fn with_canvases(mut self, enabled: bool) -> Self {
        self.canvases = enabled;
        self
    }

    #[must_use]
    pub fn with_ink(mut self, enabled: bool) -> Self {
        self.ink = enabled;
        self
    }

    #[must_use]
    pub fn with_symbolic_hotkeys(mut self, hotkeys: Vec<String>) -> Self {
        self.symbolic_hotkeys = hotkeys;
        self
    }

    #[must_use]
    pub fn with_command_extensions(mut self, extensions: Vec<String>) -> Self {
        self.command_extensions = extensions;
        self
    }

    #[must_use]
    pub fn with_tools(mut self, tools: Vec<Value>) -> Self {
        self.tools = tools;
        self
    }

    #[must_use]
    pub fn with_dot_id(mut self, dot_id: impl Into<String>) -> Self {
        self.dot_id = Some(dot_id.into());
        self
    }

    #[must_use]
    pub fn with_history(mut self, history: protocol::HistorySession) -> Self {
        self.history = Some(history);
        self
    }

    #[must_use]
    pub fn with_state_snapshot(mut self, snapshot: TaskStateSnapshot) -> Self {
        self.state_snapshot = Some(snapshot);
        self
    }

    #[must_use]
    pub fn with_state_checkpoint(mut self, checkpoint: TaskStateCheckpoint) -> Self {
        self.state_checkpoint = Some(checkpoint);
        self
    }

    #[must_use]
    pub fn with_reserving(mut self, reserving: bool) -> Self {
        self.reserving = Some(reserving);
        self
    }

    #[must_use]
    pub fn with_instant_connect(mut self, enabled: bool) -> Self {
        self.instant_connect = enabled;
        self
    }

    #[must_use]
    pub fn with_primary_dot_lookup(mut self, enabled: bool) -> Self {
        self.use_primary_dot_lookup = enabled;
        self
    }

    #[must_use]
    pub fn with_session_created_timeout(mut self, timeout: Duration) -> Self {
        self.session_created_timeout = timeout;
        self
    }
}

/// Result of a successful Skydive handshake through `session.created`.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectOutcome {
    pub session_id: String,
    pub http_status: u16,
    pub echoed_media_mode: Option<String>,
    pub cache_expires_at: Option<String>,
    pub dot_id: Option<String>,
    pub answer_sdp: String,
    pub created: SessionCreatedEvent,
    pub negotiated_tools: NegotiatedToolSet,
}

/// Summary returned when a session loop terminates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub commands_executed: usize,
    pub results_sent: usize,
    pub close_reason: CloseReason,
    pub close_code: Option<String>,
}

struct ActiveSafetyCheck {
    check_id: Option<String>,
    started: Instant,
}

/// Action yielded by [`InboundProtocolEngine::ingest_event`] for the caller's
/// transport/execution shell (`SkydiveClient`, `run_decoupled_session`, or
/// offline `replay`).
#[derive(Debug)]
pub enum InboundAction {
    None,
    OutboundFrames(Vec<String>),
    KeyboardModifiers(ModifierNames),
    DispatchBatch {
        inbound_seq: u64,
        ready: Vec<ReadyCommand>,
        safety_blocked: bool,
    },
    AnnotationsClear,
    RequestKeyframe,
    StatusLabel(String),
    ConfirmCancel {
        inbound_seq: u64,
        target_command_id: Option<String>,
    },
    SafetyFinished {
        blocked: bool,
    },
    ToolCall(ToolCallEvent),
    InvalidEvent { client_event_id: String },
    InputAccepted {
        client_event_id: Option<String>,
        delivery: Option<String>,
    },
    SessionClosed {
        reason: CloseReason,
        raw_reason: String,
    },
}

/// Aggregated outcome of executing one ready command slice through
/// [`execute_ready_batch`].
#[derive(Clone, Debug)]
pub struct ExecutedBatch {
    pub results: Vec<CommandResult>,
    pub kinds: Vec<&'static str>,
    /// Negotiated wire names, reused when one stroke produces multiple ACKs.
    pub held_modifiers: Vec<String>,
    pub ack_frame: String,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped: usize,
    pub interrupted: usize,
    pub inspect_succeeded: bool,
    pub desktop_mutated: bool,
}

/// Single shared inbound Skydive protocol state machine used by
/// [`SkydiveClient::process_event`], [`run_decoupled_session`], and offline
/// [`replay_events_with_hook`].
pub struct InboundProtocolEngine {
    pub accumulator: CommandAccumulator,
    executed_ids: HashSet<String>,
    clock: MonotonicClock,
    inbound_seq: u64,
    closed: bool,
    close_reason: Option<CloseReason>,
    commands_executed: usize,
    commands_succeeded: usize,
    commands_failed: usize,
    commands_skipped: usize,
    commands_interrupted: usize,
    results_sent: usize,
    result_frames_sent: usize,
    unknown_events_ignored: usize,
    input_accepted_seen: bool,
    pending_guardian_waits: Vec<GuardianWait>,
    active_safety: Option<ActiveSafetyCheck>,
    last_safety_outcome: Option<SafetyOutcomeRecord>,
    safety_blocked: bool,
    attachments: HashMap<String, AttachmentTransferRecord>,
    history_pages_sent: usize,
    history_unavailable_count: usize,
    last_history_unavailable_reason: Option<String>,
}

impl InboundProtocolEngine {
    #[must_use]
    pub fn new(initial_epoch: ExecutionEpoch) -> Self {
        let mut accumulator = CommandAccumulator::new();
        accumulator.reset_for_epoch(initial_epoch);
        Self {
            accumulator,
            executed_ids: HashSet::new(),
            clock: MonotonicClock::new(),
            inbound_seq: 0,
            closed: false,
            close_reason: None,
            commands_executed: 0,
            commands_succeeded: 0,
            commands_failed: 0,
            commands_skipped: 0,
            commands_interrupted: 0,
            results_sent: 0,
            result_frames_sent: 0,
            unknown_events_ignored: 0,
            input_accepted_seen: false,
            pending_guardian_waits: Vec::new(),
            active_safety: None,
            last_safety_outcome: None,
            safety_blocked: false,
            attachments: HashMap::new(),
            history_pages_sent: 0,
            history_unavailable_count: 0,
            last_history_unavailable_reason: None,
        }
    }

    /// Retained for API compatibility; peer diagnostics are logged verbatim.
    #[must_use]
    pub fn with_diagnostic_secret(self, _secret: Option<SecretString>) -> Self {
        self
    }

    /// True when a guardian safety review blocked desktop/target dispatch.
    #[must_use]
    pub const fn is_safety_blocked(&self) -> bool {
        self.safety_blocked
    }

    /// True while a guardian safety check is currently active (in-flight).
    #[must_use]
    pub const fn has_active_safety_check(&self) -> bool {
        self.active_safety.is_some()
    }

    /// Processes one parsed inbound Skydive event using the single shared state
    /// machine: command assembly + deduplication, out-of-band `confirm.cancel`,
    /// guardian `safety.started`/`safety.finished`, `memory.history.request`,
    /// `memory.attachment.*`, `annotations.clear`, `inspect.started`, and
    /// `session.closed`.
    pub fn ingest_event(
        &mut self,
        event: &InboundEvent,
        state_store: Option<&Arc<Mutex<SkydiveStateStore>>>,
        confirm_hub: Option<&ConfirmHub>,
    ) -> InboundAction {
        match &event.kind {
            InboundEventKind::SessionCreated(created) => {
                InboundAction::KeyboardModifiers(ModifierNames::negotiate(
                    created.platform.as_deref().unwrap_or(protocol::default_platform()),
                    &created.keys,
                ))
            }
            InboundEventKind::ComputerCommands(_) => {
                self.inbound_seq = self.inbound_seq.saturating_add(1);
                let seq = self.inbound_seq;
                let raw_ready = self.accumulator.ingest_event_ordered(event, seq);
                let ready: Vec<ReadyCommand> = raw_ready
                    .into_iter()
                    .filter(|item| self.executed_ids.insert(item.command_id.clone()))
                    .collect();
                if let Some(hub) = confirm_hub {
                    for item in &ready {
                        if parse_command(&item.command)
                            .ok()
                            .is_some_and(|parsed| parsed.kind == CommandKind::CancelConfirmation)
                        {
                            let target = confirm_cancel_target(&item.command);
                            hub.cancel(item.inbound_order, target.as_deref());
                        }
                    }
                }
                if ready.is_empty() {
                    InboundAction::None
                } else {
                    InboundAction::DispatchBatch {
                        inbound_seq: seq,
                        ready,
                        safety_blocked: self.safety_blocked,
                    }
                }
            }
            InboundEventKind::ComputerConfirmCancel(cancel) => {
                self.inbound_seq = self.inbound_seq.saturating_add(1);
                let seq = self.inbound_seq;
                if let Some(hub) = confirm_hub {
                    hub.cancel((seq, 0), cancel.target_command_id.as_deref());
                }
                InboundAction::ConfirmCancel {
                    inbound_seq: seq,
                    target_command_id: cancel.target_command_id.clone(),
                }
            }
            InboundEventKind::AnnotationsClear => InboundAction::AnnotationsClear,
            InboundEventKind::ComputerInspectStarted(_) => InboundAction::RequestKeyframe,
            InboundEventKind::ComputerLabelUpdated(label) => {
                InboundAction::StatusLabel(label.text.clone().unwrap_or_default())
            }
            InboundEventKind::ComputerSafetyStarted(safety) => {
                self.active_safety = Some(ActiveSafetyCheck {
                    check_id: safety.check_id.clone(),
                    started: Instant::now(),
                });
                InboundAction::None
            }
            InboundEventKind::ComputerSafetyFinished(finished) => {
                let wait_ms = self
                    .active_safety
                    .as_ref()
                    .map(|active| {
                        u64::try_from(active.started.elapsed().as_millis()).unwrap_or(u64::MAX)
                    })
                    .unwrap_or(0);
                let check_id = finished.check_id.clone().or_else(|| {
                    self.active_safety
                        .as_ref()
                        .and_then(|active| active.check_id.clone())
                });
                let outcome = SafetyOutcome::parse(finished.outcome.as_deref());
                let reason = finished.reason.clone();
                self.pending_guardian_waits.push(GuardianWait {
                    check_id: check_id.clone().unwrap_or_else(|| "safety".to_owned()),
                    client_wait_ms: wait_ms,
                });
                self.safety_blocked = outcome.blocks_dispatch();
                self.last_safety_outcome = Some(SafetyOutcomeRecord {
                    check_id,
                    outcome,
                    reason,
                    wait_ms,
                });
                self.active_safety = None;
                if self.safety_blocked
                    && let Some(hub) = confirm_hub
                {
                    hub.resolve(None, false);
                }
                InboundAction::SafetyFinished {
                    blocked: self.safety_blocked,
                }
            }
            InboundEventKind::MemoryHistoryRequest => {
                let frame = self.build_memory_history_response(event, state_store);
                InboundAction::OutboundFrames(vec![frame])
            }
            InboundEventKind::MemoryAttachmentRequest => {
                let frame = self.handle_attachment_request(event);
                InboundAction::OutboundFrames(vec![frame])
            }
            InboundEventKind::MemoryAttachmentChunk => {
                self.handle_attachment_chunk(event);
                InboundAction::None
            }
            InboundEventKind::MemoryAttachmentUnavailable => {
                self.handle_attachment_unavailable(event);
                InboundAction::None
            }
            InboundEventKind::SessionClosed(closed) => {
                self.closed = true;
                let raw_reason = closed
                    .reason
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("server_closed")
                    .to_owned();
                let reason = closed
                    .reason
                    .as_deref()
                    .and_then(CloseReason::parse)
                    .unwrap_or(CloseReason::ServerClosed);
                self.close_reason = Some(reason);
                InboundAction::SessionClosed { reason, raw_reason }
            }
            InboundEventKind::ToolCall(call) => InboundAction::ToolCall(call.clone()),
            InboundEventKind::InputAccepted(accepted) => {
                if !self.input_accepted_seen {
                    self.input_accepted_seen = true;
                    tracing::debug!(
                        observed_at_ntp_ms = self.clock.next_ntp_ms(),
                        "Skydive input.accepted received (telemetry.report not sent automatically)"
                    );
                }
                InboundAction::InputAccepted {
                    client_event_id: accepted.client_event_id.clone(),
                    delivery: accepted.delivery.clone(),
                }
            }
            InboundEventKind::Error(err) => {
                tracing::warn!(
                    code = err.code.as_deref().unwrap_or(""),
                    remote_message = %err.message.as_deref().unwrap_or(""),
                    "Skydive protocol error event"
                );
                if err.code.as_deref() == Some("invalid_event")
                    && let Some(id) = &err.client_event_id
                {
                    InboundAction::InvalidEvent { client_event_id: id.clone() }
                } else {
                    InboundAction::None
                }
            }
            InboundEventKind::TelemetryFrame => {
                self.unknown_events_ignored += 1;
                InboundAction::None
            }
            InboundEventKind::Unknown(kind) => {
                tracing::debug!(event_type = %kind, "Ignoring unknown Skydive inbound event");
                self.unknown_events_ignored += 1;
                InboundAction::None
            }
            other => {
                tracing::debug!(
                    event_type = %event.event_type,
                    kind = ?std::mem::discriminant(other),
                    "ignoring known no-op Skydive inbound event"
                );
                InboundAction::None
            }
        }
    }

    pub fn record_batch_outcome(&mut self, batch: &ExecutedBatch) {
        self.commands_executed += batch.results.len();
        self.commands_succeeded += batch.succeeded;
        self.commands_failed += batch.failed + batch.interrupted;
        self.commands_skipped += batch.skipped;
        self.commands_interrupted += batch.interrupted;
    }

    pub fn record_ack_sent(&mut self, result_count: usize) {
        self.result_frames_sent += 1;
        self.results_sent += result_count;
    }

    pub fn take_guardian_waits(&mut self) -> Vec<GuardianWait> {
        std::mem::take(&mut self.pending_guardian_waits)
    }

    #[must_use]
    pub fn unknown_events_ignored(&self) -> usize {
        self.unknown_events_ignored
    }

    #[must_use]
    pub fn history_pages_sent(&self) -> usize {
        self.history_pages_sent
    }

    #[must_use]
    pub fn history_unavailable_count(&self) -> usize {
        self.history_unavailable_count
    }

    #[must_use]
    pub fn attachment_status(&self, key: &str) -> Option<&AttachmentTransferRecord> {
        self.attachments.get(key)
    }

    #[must_use]
    pub fn safety_blocks_commands(&self) -> bool {
        self.safety_blocked
    }

    fn build_memory_history_response(
        &mut self,
        event: &InboundEvent,
        state_store: Option<&Arc<Mutex<SkydiveStateStore>>>,
    ) -> String {
        let origin_revision = event.raw.get("origin_revision").and_then(Value::as_i64);
        let page_index = event
            .raw
            .get("page_index")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let stream = event.raw.get("stream").cloned().unwrap_or(Value::Null);
        let items_result = match state_store {
            Some(store) => {
                let guard = match store.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.history_items().map_err(|err| err.to_string())
            }
            None => Err("state_store_unavailable".to_owned()),
        };
        match items_result {
            Ok(items) => {
                const HISTORY_PAGE_SIZE: usize = 32;
                let start = usize::try_from(page_index)
                    .unwrap_or(usize::MAX)
                    .saturating_mul(HISTORY_PAGE_SIZE);
                let total = items.len();
                let mut page_items: Vec<Value> = Vec::new();
                for item in items.iter().skip(start).take(HISTORY_PAGE_SIZE) {
                    let Ok(value) = serde_json::to_value(item) else {
                        continue;
                    };
                    let mut candidate = page_items.clone();
                    candidate.push(value);
                    let candidate_frame = build_history_page_frame(
                        &stream,
                        origin_revision,
                        page_index,
                        &candidate,
                        true,
                        total,
                    );
                    if candidate_frame.len() > protocol::MAX_EVENT_BYTES {
                        break;
                    }
                    page_items = candidate;
                }
                let has_more = start.saturating_add(page_items.len()) < total;
                let frame = build_history_page_frame(
                    &stream,
                    origin_revision,
                    page_index,
                    &page_items,
                    has_more,
                    total,
                );
                if frame.len() > protocol::MAX_EVENT_BYTES {
                    self.record_history_unavailable("history_page_too_large");
                    return build_history_unavailable_frame(
                        &stream,
                        origin_revision,
                        page_index,
                        "history_page_too_large",
                    );
                }
                self.history_pages_sent += 1;
                frame
            }
            Err(reason) => {
                self.record_history_unavailable(&reason);
                build_history_unavailable_frame(&stream, origin_revision, page_index, &reason)
            }
        }
    }

    fn record_history_unavailable(&mut self, reason: &str) {
        self.history_unavailable_count += 1;
        self.last_history_unavailable_reason = Some(reason.to_owned());
    }

    fn attachment_key(event: &InboundEvent) -> Option<String> {
        event
            .raw
            .get("transfer_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                event
                    .raw
                    .get("attachment_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
    }

    fn handle_attachment_request(&mut self, event: &InboundEvent) -> String {
        let transfer_id = event
            .raw
            .get("transfer_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let attachment_id = event
            .raw
            .get("attachment_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let update_id = event
            .raw
            .get("update_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let key = transfer_id
            .clone()
            .or_else(|| attachment_id.clone())
            .unwrap_or_else(|| format!("attachment_{}", new_event_id()));
        self.attachments.insert(
            key,
            AttachmentTransferRecord {
                transfer_id: transfer_id.clone(),
                attachment_id: attachment_id.clone(),
                status: AttachmentTransferStatus::Unavailable {
                    reason: "attachment_unavailable".to_owned(),
                },
            },
        );
        json!({
            "type": "memory.attachment.unavailable",
            "event_id": new_event_id(),
            "transfer_id": transfer_id,
            "attachment_id": attachment_id,
            "update_id": update_id,
            "reason": "attachment_unavailable",
        })
        .to_string()
    }

    fn handle_attachment_chunk(&mut self, event: &InboundEvent) {
        let transfer_id = event
            .raw
            .get("transfer_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let attachment_id = event
            .raw
            .get("attachment_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let key = Self::attachment_key(event).unwrap_or_else(|| "attachment_chunk".to_owned());
        let index = event.raw.get("index").and_then(Value::as_u64);
        let count = event.raw.get("count").and_then(Value::as_u64);
        let data_len = event
            .raw
            .get("data")
            .and_then(Value::as_str)
            .map_or(0u64, |data| data.len() as u64);
        let entry = self
            .attachments
            .entry(key)
            .or_insert_with(|| AttachmentTransferRecord {
                transfer_id: transfer_id.clone(),
                attachment_id: attachment_id.clone(),
                status: AttachmentTransferStatus::Receiving {
                    received_chunks: 0,
                    received_bytes: 0,
                },
            });
        let next_status = match &entry.status {
            AttachmentTransferStatus::Requested { .. }
            | AttachmentTransferStatus::Receiving { .. } => {
                let (chunks, bytes) = match &entry.status {
                    AttachmentTransferStatus::Receiving {
                        received_chunks,
                        received_bytes,
                    } => (*received_chunks, *received_bytes),
                    _ => (0, 0),
                };
                let chunks = chunks.saturating_add(1);
                let bytes = bytes.saturating_add(data_len);
                if bytes > protocol::MAX_ATTACHMENT_UPDATE_BYTES as u64 {
                    AttachmentTransferStatus::Unavailable {
                        reason: "attachment_too_large".to_owned(),
                    }
                } else if let (Some(index), Some(count)) = (index, count)
                    && count > 0
                    && index.saturating_add(1) >= count
                {
                    AttachmentTransferStatus::Complete {
                        total_chunks: chunks,
                        total_bytes: bytes,
                    }
                } else {
                    AttachmentTransferStatus::Receiving {
                        received_chunks: chunks,
                        received_bytes: bytes,
                    }
                }
            }
            AttachmentTransferStatus::Complete { .. }
            | AttachmentTransferStatus::Unavailable { .. } => entry.status.clone(),
        };
        entry.status = next_status;
    }

    fn handle_attachment_unavailable(&mut self, event: &InboundEvent) {
        let transfer_id = event
            .raw
            .get("transfer_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let attachment_id = event
            .raw
            .get("attachment_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let reason = event
            .raw
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("attachment_unavailable")
            .to_owned();
        if let Some(key) = Self::attachment_key(event) {
            self.attachments.insert(
                key,
                AttachmentTransferRecord {
                    transfer_id,
                    attachment_id,
                    status: AttachmentTransferStatus::Unavailable { reason },
                },
            );
        }
    }
}

/// Shared ready-batch executor used by [`SkydiveClient::process_event`],
/// [`run_decoupled_session`], and offline [`replay_events_with_hook`].
///
/// Enforces guardian `safety_blocked` and optional live [`MediaFreshness`]
/// gating (`freefall/src/session.rs:417, 1178-1233`), always permitting
/// cleanup/control commands (`release`, `stop`, `hangup`, `confirm.cancel`,
/// `sleep`, `wait`, `inspect`, `clearAnnotations`, `canvasList`) even when
/// video delivery is stalled.
pub fn execute_ready_batch(
    dispatcher: &mut SkydiveDispatcher,
    ready: &[ReadyCommand],
    safety_blocked: bool,
    freshness: Option<(&MediaFreshness, Option<u64>)>,
) -> ExecutedBatch {
    execute_ready_batch_scoped(dispatcher, ready, safety_blocked, freshness, false)
}

fn execute_ready_batch_scoped(
    dispatcher: &mut SkydiveDispatcher,
    ready: &[ReadyCommand],
    safety_blocked: bool,
    freshness: Option<(&MediaFreshness, Option<u64>)>,
    observe_only: bool,
) -> ExecutedBatch {
    let results = if safety_blocked || observe_only {
        let _ = dispatcher.release_held_inputs_in_place();
        let mut out = Vec::with_capacity(ready.len());
        for item in ready {
            let allowed = parse_command(&item.command).is_ok_and(|parsed| {
                if observe_only {
                    !safety_blocked && parsed.kind == CommandKind::Inspect
                } else {
                    parsed.kind.is_always_allowed_cleanup()
                }
            });
            if allowed {
                let mut single = dispatcher.dispatch_slice(std::slice::from_ref(item));
                if let Some(res) = single.pop() {
                    out.push(res);
                }
            } else if observe_only && !safety_blocked {
                out.push(CommandResult::failed(&item.command_id, "observe_mode_read_only")
                    .with_message("Operator observe mode forbids desktop input."));
            } else {
                out.push(
                    CommandResult::failed(item.command_id.clone(), "safety_blocked")
                        .with_message("The latest guardian safety review blocked commands."),
                );
            }
        }
        out
    } else if let Some((media, ingress_epoch)) = freshness {
        dispatcher.dispatch_slice_guarded(ready, |_kind| media.authorize(ingress_epoch))
    } else {
        dispatcher.dispatch_slice(ready)
    };

    dispatcher.finish_batch();

    let mut kinds = Vec::with_capacity(ready.len());
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut interrupted = 0usize;
    let mut inspect_succeeded = false;
    let mut desktop_mutated = false;

    for (item, result) in ready.iter().zip(results.iter()) {
        let parsed_kind = parse_command(&item.command).ok().map(|parsed| parsed.kind);
        kinds.push(parsed_kind.map_or("unknown", CommandKind::as_str));
        match result.status {
            CommandStatus::Succeeded => {
                succeeded += 1;
                if parsed_kind.is_some_and(CommandKind::is_desktop_input) {
                    desktop_mutated = true;
                }
                if parsed_kind == Some(CommandKind::Inspect) {
                    inspect_succeeded = true;
                }
            }
            CommandStatus::Failed => {
                failed += 1;
            }
            CommandStatus::Interrupted => {
                interrupted += 1;
            }
            CommandStatus::Skipped => {
                skipped += 1;
            }
        }
    }

    let held_modifiers = dispatcher.wire_held_modifiers();
    let ack_frame = build_result_frame(&results, &held_modifiers);

    ExecutedBatch {
        results,
        kinds,
        held_modifiers,
        ack_frame,
        succeeded,
        failed,
        skipped,
        interrupted,
        inspect_succeeded,
        desktop_mutated,
    }
}

/// High-level Skydive session owner: signaling, handshake validation, event
/// dispatch, command results, telemetry, and graceful closure.
pub struct SkydiveClient {
    http: CprHttpClient,
    transport: Arc<dyn SkydiveRtcTransport>,
    dispatcher: SkydiveDispatcher,
    engine: InboundProtocolEngine,
    session_id: Option<String>,
    session_closed_sent: bool,
    primary_dot_used: Option<String>,
    negotiated_tools: NegotiatedToolSet,
    tool_executor: Option<Arc<dyn SkydiveToolExecutor>>,
    tool_tracker: ToolCallTracker,
    last_handshake_diagnostics: Option<RtcHandshakeDiagnostics>,
}

impl SkydiveClient {
    /// Wraps an already configured HTTP client, transport, and dispatcher.
    #[must_use]
    pub fn new(
        http: CprHttpClient,
        transport: Box<dyn SkydiveRtcTransport>,
        dispatcher: SkydiveDispatcher,
    ) -> Self {
        let engine = InboundProtocolEngine::new(dispatcher.epoch())
            .with_diagnostic_secret(Some(http.config().api_key.clone()));
        Self {
            http,
            transport: Arc::from(transport),
            dispatcher,
            engine,
            session_id: None,
            session_closed_sent: false,
            primary_dot_used: None,
            negotiated_tools: NegotiatedToolSet::default(),
            tool_executor: None,
            tool_tracker: ToolCallTracker::default(),
            last_handshake_diagnostics: None,
        }
    }

    /// Returns the latest redacted WebRTC handshake diagnostics snapshot captured
    /// during [`Self::connect`] / [`Self::connect_with_recorder`].
    #[must_use]
    pub fn last_handshake_diagnostics(&self) -> Option<&RtcHandshakeDiagnostics> {
        self.last_handshake_diagnostics.as_ref()
    }

    /// Attaches a custom `session.tools` executor for `tool.call` events handled
    /// directly via [`Self::process_event`].
    #[must_use]
    pub fn with_tool_executor(mut self, executor: Arc<dyn SkydiveToolExecutor>) -> Self {
        self.tool_executor = Some(executor);
        self
    }

    /// Active tool intersection confirmed by `session.created.session.tools`.
    #[must_use]
    pub fn negotiated_tools(&self) -> &NegotiatedToolSet {
        &self.negotiated_tools
    }

    /// Tracker holding tool call deduplication and `input.accepted` ACK state.
    #[must_use]
    pub fn tool_tracker(&self) -> &ToolCallTracker {
        &self.tool_tracker
    }

    /// Observe P1 dispatch and upstream confirmation even if negotiation later fails.
    pub fn set_signaling_observer(&mut self, observer: cpr_http::SignalingObserver) {
        self.http.signaling_observer = Some(observer);
    }

    #[must_use]
    pub fn with_max_tool_result_bytes(mut self, bytes: usize) -> Self {
        self.tool_tracker = self.tool_tracker.with_max_tool_result_bytes(bytes);
        self
    }

    #[must_use]
    pub fn http(&self) -> &CprHttpClient {
        &self.http
    }

    #[must_use]
    pub fn http_mut(&mut self) -> &mut CprHttpClient {
        &mut self.http
    }

    #[must_use]
    pub fn dispatcher(&self) -> &SkydiveDispatcher {
        &self.dispatcher
    }

    #[must_use]
    pub fn dispatcher_mut(&mut self) -> &mut SkydiveDispatcher {
        &mut self.dispatcher
    }

    /// Returns a shared handle to the underlying WebRTC transport.
    #[must_use]
    pub fn transport_arc(&self) -> Arc<dyn SkydiveRtcTransport> {
        Arc::clone(&self.transport)
    }

    /// Consumes the handshake wrapper and hands off `(http, transport, dispatcher)`
    /// to [`run_decoupled_session`].
    #[must_use]
    pub fn into_session_parts(
        self,
    ) -> (CprHttpClient, Arc<dyn SkydiveRtcTransport>, SkydiveDispatcher) {
        (self.http, self.transport, self.dispatcher)
    }

    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    #[must_use]
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.engine.close_reason
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.engine.closed
    }

    #[must_use]
    pub fn primary_dot_used(&self) -> Option<&str> {
        self.primary_dot_used.as_deref()
    }

    #[must_use]
    pub fn commands_executed(&self) -> usize {
        self.engine.commands_executed
    }

    /// Ready commands whose result status was `Succeeded`.
    #[must_use]
    pub fn commands_succeeded(&self) -> usize {
        self.engine.commands_succeeded
    }

    /// Ready commands whose result status was `Failed` or `Interrupted`.
    #[must_use]
    pub fn commands_failed(&self) -> usize {
        self.engine.commands_failed
    }

    /// Ready commands whose result status was `Skipped` (stop/hangup/safety fences).
    #[must_use]
    pub fn commands_skipped(&self) -> usize {
        self.engine.commands_skipped
    }

    #[must_use]
    pub fn results_sent(&self) -> usize {
        self.engine.results_sent
    }

    /// Number of `computer.command.results` frames successfully sent.
    #[must_use]
    pub fn result_frames_sent(&self) -> usize {
        self.engine.result_frames_sent
    }

    /// Latest guardian safety outcome recorded from `computer.safety.finished`.
    #[must_use]
    pub fn last_safety_outcome(&self) -> Option<&SafetyOutcomeRecord> {
        self.engine.last_safety_outcome.as_ref()
    }

    /// Check id of an in-flight `computer.safety.started` review.
    #[must_use]
    pub fn active_safety_check_id(&self) -> Option<&str> {
        self.engine
            .active_safety
            .as_ref()
            .and_then(|safety| safety.check_id.as_deref())
    }

    /// True while the latest guardian safety outcome blocks command dispatch.
    #[must_use]
    pub fn safety_blocks_commands(&self) -> bool {
        self.engine.safety_blocked
    }

    /// Tracks the latest state of one memory attachment transfer.
    #[must_use]
    pub fn attachment_status(&self, key: &str) -> Option<&AttachmentTransferRecord> {
        self.engine.attachments.get(key)
    }

    /// Number of tracked memory attachment transfers.
    #[must_use]
    pub fn attachment_transfer_count(&self) -> usize {
        self.engine.attachments.len()
    }

    #[must_use]
    pub fn history_pages_sent(&self) -> usize {
        self.engine.history_pages_sent
    }

    #[must_use]
    pub fn history_unavailable_count(&self) -> usize {
        self.engine.history_unavailable_count
    }

    #[must_use]
    pub fn last_history_unavailable_reason(&self) -> Option<&str> {
        self.engine.last_history_unavailable_reason.as_deref()
    }

    /// Returns the latest transport statistics snapshot.
    pub async fn stats(&self) -> Result<TransportStats, SkydiveError> {
        Ok(self.transport.stats().await?)
    }

    /// Receives the next raw transport event so callers can interleave periodic
    /// media pushing with [`Self::process_event`] inside a `select!` loop.
    pub async fn recv_transport_event(&mut self) -> Result<Option<TransportEvent>, SkydiveError> {
        Ok(self.transport.recv_event().await?)
    }

    /// Requests an immediate H.264 IDR keyframe on the video track.
    pub async fn request_keyframe(&mut self) -> Result<(), SkydiveError> {
        self.transport.request_keyframe().await?;
        Ok(())
    }

    /// Pushes one raw video frame (RGB24 or I420) onto the WebRTC `screen` track.
    pub async fn push_video_frame(
        &mut self,
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<(), SkydiveError> {
        self.transport
            .push_video_rgb_or_i420(format, width, height, data.to_vec())
            .await?;
        Ok(())
    }

    /// Performs the full handshake: optional P2 Primary Dot lookup, local offer,
    /// P1 `POST /realtime/sd`, remote answer, and strict `session.created`
    /// session-id verification.
    pub async fn connect(
        &mut self,
        request: &BootstrapRequest,
    ) -> Result<ConnectOutcome, SkydiveError> {
        self.connect_with_recorder(request, None).await
    }

    /// Same as [`Self::connect`], recording redacted signaling and `session.created`
    /// metadata to `recorder` when supplied.
    pub async fn connect_with_recorder(
        &mut self,
        request: &BootstrapRequest,
        recorder: Option<&SessionRecorder>,
    ) -> Result<ConnectOutcome, SkydiveError> {
        let handshake_started = Instant::now();
        let budget_ms = (!request.session_created_timeout.is_zero())
            .then(|| u64::try_from(request.session_created_timeout.as_millis()).unwrap_or(u64::MAX));
        let dot_id = match &request.dot_id {
            Some(id) => Some(id.clone()),
            None if request.use_primary_dot_lookup => self.http.primary_dot_id_optional().await,
            None => None,
        };
        let offer_sdp = self.transport.create_offer().await?;
        let mut handshake = RtcHandshakeDiagnostics::default();
        if let Some(snap) = self.transport.handshake_diagnostics() {
            handshake.merge_from(&snap);
        }
        if handshake.offer_candidates.is_none() {
            handshake.offer_candidates = Some(summarize_sdp_candidates(&offer_sdp));
        }
        if handshake_stage_rank(&handshake.last_stage) < handshake_stage_rank("offer_created") {
            handshake.last_stage = "offer_created".to_owned();
        }
        handshake.elapsed_ms = elapsed_ms_since(handshake_started);
        self.last_handshake_diagnostics = Some(handshake.clone());
        record_handshake_event(recorder, "offer_created", None, budget_ms, &handshake);

        let mut bootstrap = SkydiveAppBootstrap::new(&request.model, offer_sdp)
            .with_messages(request.messages.clone())
            .with_reasoning_effort(&request.reasoning_effort)
            .with_elapsed_credit(request.elapsed_credit)
            .with_platform(&request.platform)
            .with_previews(request.previews)
            .with_canvases(request.canvases)
            .with_ink(request.ink)
            .with_symbolic_hotkeys(request.symbolic_hotkeys.clone())
            .with_command_extensions(request.command_extensions.clone())
            .with_tools(request.tools.clone())
            .with_frame_telemetry(request.frame_telemetry)
            .with_instant_connect(request.instant_connect);
        if let Some(context) = &request.context {
            bootstrap = bootstrap.with_context(context);
        }
        if let Some(submission_id) = &request.submission_id {
            bootstrap = bootstrap.with_submission_id(submission_id);
        }
        if let Some(dot_id) = &dot_id {
            bootstrap = bootstrap.with_dot_id(dot_id);
        }
        if let Some(history) = &request.history {
            bootstrap = bootstrap.with_history(history.clone());
        }
        if let Some(snapshot) = &request.state_snapshot {
            bootstrap = bootstrap.with_state_snapshot(snapshot.clone());
        }
        if let Some(checkpoint) = &request.state_checkpoint {
            bootstrap = bootstrap.with_state_checkpoint(checkpoint.clone());
        }
        if let Some(reserving) = request.reserving {
            bootstrap = bootstrap.with_reserving(reserving);
        }
        let body = bootstrap.build_request_bytes()?;
        let answer = self.http.post_realtime_sd(&body).await?;
        if let Some(rec) = recorder {
            rec.update_meta(Some(answer.session_id.clone()));
            rec.record_event(
                "signaling",
                json!({
                    "http_status": answer.http_status,
                    "session_id": answer.session_id,
                    "media_mode": if self.http.sends_media_mode_header() {
                        self.http.media_mode().as_str()
                    } else {
                        "gateway_default"
                    },
                    "echoed_media_mode": answer.echoed_media_mode,
                    "cache_expires_at": answer.cache_expires_at,
                }),
            );
        }
        if self.http.sends_media_mode_header() {
            let requested = self.http.media_mode();
            match answer.echoed_media_mode.as_deref() {
                Some(echoed) if SkydiveMediaMode::parse_header(echoed) == Some(requested) => {}
                echoed => {
                    let _ = self.transport.close().await;
                    return Err(SkydiveError::MediaModeMismatch {
                        expected: requested.as_str().to_owned(),
                        echoed: echoed.unwrap_or("missing").to_owned(),
                    });
                }
            }
        } else {
            match answer.echoed_media_mode.as_deref() {
                Some(echoed) if SkydiveMediaMode::parse_header(echoed).is_some() => {}
                echoed => {
                    let _ = self.transport.close().await;
                    return Err(SkydiveError::MediaModeMismatch {
                        expected: "direct|cpr_relay".to_owned(),
                        echoed: echoed.unwrap_or("missing").to_owned(),
                    });
                }
            }
        }
        self.transport.set_answer(answer.sdp.clone()).await?;
        self.primary_dot_used = dot_id.clone();

        if let Some(snap) = self.transport.handshake_diagnostics() {
            handshake.merge_from(&snap);
        }
        if handshake.answer_candidates.is_none() {
            handshake.answer_candidates = Some(summarize_sdp_candidates(&answer.sdp));
        }
        if handshake_stage_rank(&handshake.last_stage) < handshake_stage_rank("answer_applied") {
            handshake.last_stage = "answer_applied".to_owned();
        }
        handshake.elapsed_ms = elapsed_ms_since(handshake_started);
        self.last_handshake_diagnostics = Some(handshake.clone());
        record_handshake_event(recorder, "answer_applied", None, budget_ms, &handshake);
        let mut last_transition_key = handshake.transition_key();
        let mut dc_open_recorded = handshake.data_channel_ready_state == "open";

        let deadline = (!request.session_created_timeout.is_zero())
            .then(|| tokio::time::Instant::now() + request.session_created_timeout);
        loop {
            let event = if let Some(deadline) = deadline {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    capture_latest_handshake(
                        self.transport.as_ref(),
                        &mut handshake,
                        handshake_started,
                    )
                    .await;
                    handshake.last_stage = "waiting_session_created".to_owned();
                    self.last_handshake_diagnostics = Some(handshake.clone());
                    record_handshake_event(recorder, "timeout", None, budget_ms, &handshake);
                    let _ = self.transport.close().await;
                    return Err(build_handshake_timeout_error(&handshake, budget_ms));
                }
                match tokio::time::timeout(remaining, self.transport.recv_event()).await {
                    Ok(Ok(Some(event))) => event,
                    Ok(Ok(None)) => {
                        self.engine.closed = true;
                        if let Some(snap) = self.transport.handshake_diagnostics() {
                            handshake.merge_from(&snap);
                        }
                        handshake.last_stage = "transport_closed".to_owned();
                        handshake.elapsed_ms = elapsed_ms_since(handshake_started);
                        self.last_handshake_diagnostics = Some(handshake.clone());
                        record_handshake_event(
                            recorder,
                            "transport_closed",
                            handshake.terminal_failure_reason(),
                            budget_ms,
                            &handshake,
                        );
                        return Err(SkydiveError::TransportClosed(format!(
                            "transport closed before session.created ({})",
                            handshake.summary_line(Some("transport_closed"), budget_ms)
                        )));
                    }
                    Ok(Err(err)) => return Err(SkydiveError::Transport(err)),
                    Err(_) => {
                        capture_latest_handshake(
                            self.transport.as_ref(),
                            &mut handshake,
                            handshake_started,
                        )
                        .await;
                        handshake.last_stage = "waiting_session_created".to_owned();
                        self.last_handshake_diagnostics = Some(handshake.clone());
                        record_handshake_event(recorder, "timeout", None, budget_ms, &handshake);
                        let _ = self.transport.close().await;
                        return Err(build_handshake_timeout_error(&handshake, budget_ms));
                    }
                }
            } else {
                match self.transport.recv_event().await {
                    Ok(Some(event)) => event,
                    Ok(None) => {
                        self.engine.closed = true;
                        if let Some(snap) = self.transport.handshake_diagnostics() {
                            handshake.merge_from(&snap);
                        }
                        handshake.last_stage = "transport_closed".to_owned();
                        handshake.elapsed_ms = elapsed_ms_since(handshake_started);
                        self.last_handshake_diagnostics = Some(handshake.clone());
                        record_handshake_event(
                            recorder,
                            "transport_closed",
                            handshake.terminal_failure_reason(),
                            budget_ms,
                            &handshake,
                        );
                        return Err(SkydiveError::TransportClosed(format!(
                            "transport closed before session.created ({})",
                            handshake.summary_line(Some("transport_closed"), budget_ms)
                        )));
                    }
                    Err(err) => return Err(SkydiveError::Transport(err)),
                }
            };
            match event {
                TransportEvent::DataMessage(raw) => {
                    let inbound = parse_inbound_event(&raw)?;
                    if handshake.first_inbound_event_type.is_none() {
                        handshake.first_inbound_event_type =
                            normalize_inbound_event_type(&inbound.event_type);
                    }
                    if let Some(rec) = recorder {
                        rec.record_inbound(&inbound.raw);
                    }
                    match &inbound.kind {
                        InboundEventKind::SessionCreated(created) => {
                            if let Err(err) = verify_session_created(&answer.session_id, &inbound)
                            {
                                let _ = self.transport.close().await;
                                return Err(match err {
                                    protocol::ProtocolError::SessionIdMismatch {
                                        expected,
                                        actual,
                                    } => SkydiveError::SessionIdMismatch { expected, actual },
                                    other => SkydiveError::Protocol(other),
                                });
                            }
                            capture_latest_handshake(
                                self.transport.as_ref(),
                                &mut handshake,
                                handshake_started,
                            )
                            .await;
                            handshake.last_stage = "session_created".to_owned();
                            handshake.elapsed_ms = elapsed_ms_since(handshake_started);
                            self.last_handshake_diagnostics = Some(handshake.clone());
                            record_handshake_event(
                                recorder,
                                "session_created",
                                None,
                                budget_ms,
                                &handshake,
                            );
                            let requested_tool_names: Vec<String> = request
                                .tools
                                .iter()
                                .filter_map(|item| item.get("name").and_then(Value::as_str))
                                .map(str::to_owned)
                                .collect();
                            let negotiated_tools = NegotiatedToolSet::reconcile(
                                &requested_tool_names,
                                &created.tools,
                            );
                            if !negotiated_tools.unconfirmed.is_empty()
                                || !negotiated_tools.unexpected_server_tools.is_empty()
                            {
                                tracing::warn!(
                                    active = ?negotiated_tools.active,
                                    unconfirmed = ?negotiated_tools.unconfirmed,
                                    unexpected = ?negotiated_tools.unexpected_server_tools,
                                    "Skydive session.created confirmed subset/mismatch of requested session.tools"
                                );
                            }
                            self.dispatcher.modifier_names = ModifierNames::negotiate(
                                created.platform.as_deref().unwrap_or(&request.platform),
                                &created.keys,
                            );
                            self.negotiated_tools = negotiated_tools.clone();
                            self.tool_tracker = ToolCallTracker::strict(negotiated_tools.clone())
                                .with_max_tool_result_bytes(self.tool_tracker.max_tool_result_bytes);
                            self.session_id = Some(answer.session_id.clone());
                            return Ok(ConnectOutcome {
                                session_id: answer.session_id,
                                http_status: answer.http_status,
                                echoed_media_mode: answer.echoed_media_mode,
                                cache_expires_at: answer.cache_expires_at,
                                dot_id,
                                answer_sdp: answer.sdp,
                                created: created.clone(),
                                negotiated_tools,
                            });
                        }
                        InboundEventKind::Error(err) => {
                            capture_latest_handshake(
                                self.transport.as_ref(),
                                &mut handshake,
                                handshake_started,
                            )
                            .await;
                            handshake.last_stage = "server_error".to_owned();
                            handshake.elapsed_ms = elapsed_ms_since(handshake_started);
                            self.last_handshake_diagnostics = Some(handshake.clone());
                            record_handshake_event(
                                recorder,
                                "server_error",
                                Some("server_error"),
                                budget_ms,
                                &handshake,
                            );
                            let _ = self.transport.close().await;
                            let message = err
                                .message
                                .as_deref()
                                .map(str::trim)
                                .filter(|m| !m.is_empty())
                                .unwrap_or("server error before session.created");
                            return Err(SkydiveError::TransportClosed(format!(
                                "{message} ({})",
                                handshake.summary_line(Some("server_error"), budget_ms)
                            )));
                        }
                        InboundEventKind::SessionClosed(closed) => {
                            self.engine.closed = true;
                            capture_latest_handshake(
                                self.transport.as_ref(),
                                &mut handshake,
                                handshake_started,
                            )
                            .await;
                            handshake.last_stage = "session_closed".to_owned();
                            handshake.elapsed_ms = elapsed_ms_since(handshake_started);
                            self.last_handshake_diagnostics = Some(handshake.clone());
                            record_handshake_event(
                                recorder,
                                "session_closed",
                                Some("remote_session_closed"),
                                budget_ms,
                                &handshake,
                            );
                            let _ = self.transport.close().await;
                            let reason = closed
                                .reason
                                .as_deref()
                                .map(str::trim)
                                .filter(|r| !r.is_empty())
                                .unwrap_or("unknown");
                            return Err(SkydiveError::TransportClosed(format!(
                                "session closed before session.created: {reason} ({})",
                                handshake.summary_line(Some("session_closed"), budget_ms)
                            )));
                        }
                        _ => {
                            tracing::debug!(
                                event_type = %inbound.event_type,
                                "ignoring inbound event before session.created"
                            );
                            handshake.elapsed_ms = elapsed_ms_since(handshake_started);
                            self.last_handshake_diagnostics = Some(handshake.clone());
                            let key = handshake.transition_key();
                            if key != last_transition_key {
                                last_transition_key = key;
                                record_handshake_event(
                                    recorder,
                                    "state_change",
                                    None,
                                    budget_ms,
                                    &handshake,
                                );
                            }
                        }
                    }
                }
                TransportEvent::HandshakeDiagnostics(snap) => {
                    if !handshake.merge_from(&snap) {
                        continue;
                    }
                    handshake.elapsed_ms = handshake
                        .elapsed_ms
                        .max(elapsed_ms_since(handshake_started));
                    self.last_handshake_diagnostics = Some(handshake.clone());
                    if let Some(cause) = handshake.terminal_failure_reason() {
                        record_handshake_event(
                            recorder,
                            "terminal_failure",
                            Some(cause),
                            budget_ms,
                            &handshake,
                        );
                        self.engine.closed = true;
                        let _ = self.transport.close().await;
                        return Err(SkydiveError::TransportClosed(format!(
                            "handshake terminal failure ({cause}): {}",
                            handshake.summary_line(Some("waiting_session_created"), budget_ms)
                        )));
                    }
                    let key = handshake.transition_key();
                    if key != last_transition_key {
                        last_transition_key = key;
                        let stage_tag = if handshake.data_channel_ready_state == "open"
                            && !dc_open_recorded
                        {
                            dc_open_recorded = true;
                            "dc_open"
                        } else {
                            "state_change"
                        };
                        record_handshake_event(recorder, stage_tag, None, budget_ms, &handshake);
                    }
                }
                TransportEvent::IceState(state) => {
                    let clean_state = state.trim().to_ascii_lowercase();
                    let is_stale_ice = matches!(
                        handshake.ice_connection_state.as_str(),
                        "connected" | "completed"
                    ) && matches!(clean_state.as_str(), "new" | "checking");
                    if !is_stale_ice {
                        handshake.ice_connection_state = clean_state.clone();
                    }
                    let candidate_stage = match clean_state.as_str() {
                        "checking" => Some("ice_checking"),
                        "connected" | "completed" => Some("ice_connected"),
                        "disconnected" => Some("ice_disconnected"),
                        "failed" => Some("ice_failed"),
                        "closed" => Some("ice_closed"),
                        _ => None,
                    };
                    if let Some(target_stage) = candidate_stage {
                        if handshake_stage_rank(target_stage)
                            >= handshake_stage_rank(&handshake.last_stage)
                        {
                            handshake.last_stage = target_stage.to_owned();
                        }
                    }
                    handshake.elapsed_ms = elapsed_ms_since(handshake_started);
                    self.last_handshake_diagnostics = Some(handshake.clone());
                    if let Some(rec) = recorder {
                        rec.record_event(
                            "ice.state",
                            json!({
                                "state": clean_state,
                                "diagnostics": &handshake,
                            }),
                        );
                    }
                    last_transition_key = handshake.transition_key();
                    if let Some(cause) = handshake.terminal_failure_reason() {
                        capture_latest_handshake(
                            self.transport.as_ref(),
                            &mut handshake,
                            handshake_started,
                        )
                        .await;
                        self.last_handshake_diagnostics = Some(handshake.clone());
                        record_handshake_event(
                            recorder,
                            "terminal_failure",
                            Some(cause),
                            budget_ms,
                            &handshake,
                        );
                        self.engine.closed = true;
                        let _ = self.transport.close().await;
                        return Err(SkydiveError::TransportClosed(format!(
                            "handshake terminal failure ({cause}): {}",
                            handshake.summary_line(Some("waiting_session_created"), budget_ms)
                        )));
                    }
                }
                TransportEvent::DataChannelOpen => {
                    if let Some(snap) = self.transport.handshake_diagnostics() {
                        handshake.merge_from(&snap);
                    }
                    if handshake.data_channel_ready_state != "closed" {
                        handshake.data_channel_ready_state = "open".to_owned();
                    }
                    if handshake_stage_rank(&handshake.last_stage) < handshake_stage_rank("dc_open")
                    {
                        handshake.last_stage = "dc_open".to_owned();
                    }
                    handshake.elapsed_ms = elapsed_ms_since(handshake_started);
                    self.last_handshake_diagnostics = Some(handshake.clone());
                    let key = handshake.transition_key();
                    if !dc_open_recorded || key != last_transition_key {
                        dc_open_recorded = true;
                        last_transition_key = key;
                        record_handshake_event(recorder, "dc_open", None, budget_ms, &handshake);
                    }
                }
                TransportEvent::DataChannelClosed => {
                    if let Some(snap) = self.transport.handshake_diagnostics() {
                        handshake.merge_from(&snap);
                    }
                    handshake.data_channel_ready_state = "closed".to_owned();
                    handshake.last_stage = "dc_closed".to_owned();
                    handshake.elapsed_ms = elapsed_ms_since(handshake_started);
                    self.last_handshake_diagnostics = Some(handshake.clone());
                    let cause = handshake.terminal_failure_reason().unwrap_or("dc_closed");
                    record_handshake_event(
                        recorder,
                        "terminal_failure",
                        Some(cause),
                        budget_ms,
                        &handshake,
                    );
                    self.engine.closed = true;
                    let _ = self.transport.close().await;
                    return Err(SkydiveError::TransportClosed(format!(
                        "handshake terminal failure ({cause}): {}",
                        handshake.summary_line(Some("waiting_session_created"), budget_ms)
                    )));
                }
                TransportEvent::Closed(reason) => {
                    self.engine.closed = true;
                    if let Some(snap) = self.transport.handshake_diagnostics() {
                        handshake.merge_from(&snap);
                    }
                    handshake.last_stage = "transport_closed".to_owned();
                    handshake.elapsed_ms = elapsed_ms_since(handshake_started);
                    self.last_handshake_diagnostics = Some(handshake.clone());
                    record_handshake_event(
                        recorder,
                        "transport_closed",
                        handshake.terminal_failure_reason(),
                        budget_ms,
                        &handshake,
                    );
                    return Err(SkydiveError::TransportClosed(format!(
                        "{reason} ({})",
                        handshake.summary_line(Some("transport_closed"), budget_ms)
                    )));
                }
                other => {
                    tracing::debug!(?other, "ignoring transport event before session.created");
                }
            }
        }
    }

    /// Processes one inbound data-channel message through the shared
    /// [`InboundProtocolEngine`], dispatching ready commands and sending
    /// outbound frames.
    ///
    /// Returns the outbound frames that were sent.
    pub async fn process_event(&mut self, raw: &str) -> Result<Vec<String>, SkydiveError> {
        let event = parse_inbound_event(raw)?;
        let mut outbound = Vec::new();
        let store = self.dispatcher.state_store();
        match self.engine.ingest_event(&event, store.as_ref(), None) {
            InboundAction::KeyboardModifiers(names) => self.dispatcher.modifier_names = names,
            InboundAction::DispatchBatch {
                ready,
                safety_blocked,
                ..
            } => {
                let batch = execute_ready_batch(&mut self.dispatcher, &ready, safety_blocked, None);
                self.engine.record_batch_outcome(&batch);
                if batch.inspect_succeeded {
                    self.transport.request_keyframe().await?;
                }
                let send_result = self.send_outbound_frame(batch.ack_frame.clone()).await;
                tracing::info!(
                    count = batch.results.len(),
                    kinds = %batch.kinds.join(","),
                    succeeded = batch.succeeded,
                    failed = batch.failed + batch.interrupted,
                    skipped = batch.skipped,
                    ack_sent = send_result.is_ok(),
                    "Skydive computer.commands batch processed"
                );
                send_result?;
                self.engine.record_ack_sent(batch.results.len());
                outbound.push(batch.ack_frame);
            }
            InboundAction::OutboundFrames(frames) => {
                for frame in frames {
                    self.send_outbound_frame(frame.clone()).await?;
                    outbound.push(frame);
                }
            }
            InboundAction::AnnotationsClear => {
                if let Err(err) = self.dispatcher.clear_annotations() {
                    tracing::warn!(%err, "overlay annotation clear failed");
                }
            }
            InboundAction::RequestKeyframe => {
                self.transport.request_keyframe().await?;
            }
            InboundAction::SafetyFinished { blocked } => {
                if blocked {
                    let _ = self.dispatcher.release_held_inputs_in_place();
                }
            }
            InboundAction::ToolCall(call) => {
                let admission = self.tool_tracker.admit(
                    call.call_id.as_deref(),
                    call.name.as_deref(),
                    call.arguments.as_ref(),
                    call.input_video_capture_ntp_ms,
                );
                match admission {
                    ToolCallAdmission::Execute(req) => {
                        let outcome = match self.tool_executor.as_ref() {
                            Some(exec) => exec.execute_tool(req.clone()).await,
                            None => SkydiveToolExecOutcome::failed(
                                "tool_executor_unavailable",
                                format!(
                                    "No SkydiveToolExecutor configured to run tool {:?}.",
                                    req.name
                                ),
                                false,
                            ),
                        };
                        let fitted = self.tool_tracker.record_decided(&req.call_id, &outcome)?;
                        self.send_outbound_frame(fitted.frame.clone()).await?;
                        outbound.push(fitted.frame);
                    }
                    ToolCallAdmission::ReplayFrame(fitted)
                    | ToolCallAdmission::RejectFrame(fitted) => {
                        self.send_outbound_frame(fitted.frame.clone()).await?;
                        outbound.push(fitted.frame);
                    }
                    ToolCallAdmission::CoalesceInFlight { .. } => {}
                    ToolCallAdmission::ProtocolError(reason) => {
                        return Err(protocol::ProtocolError::InvalidProtocol(reason).into());
                    }
                }
            }
            InboundAction::InvalidEvent { client_event_id } => {
                if let Some(fitted) = self.tool_tracker.recover_rejected_result(&client_event_id)? {
                    self.send_outbound_frame(fitted.frame.clone()).await?;
                    outbound.push(fitted.frame);
                }
            }
            InboundAction::InputAccepted {
                client_event_id,
                delivery,
            } => {
                if let Some(ref cid) = client_event_id {
                    self.tool_tracker
                        .acknowledge_client_event(cid, delivery.as_deref());
                }
            }
            InboundAction::None
            | InboundAction::StatusLabel(_)
            | InboundAction::ConfirmCancel { .. }
            | InboundAction::SessionClosed { .. } => {}
        }
        self.flush_guardian_waits(&mut outbound).await?;
        Ok(outbound)
    }

    /// Sends one outbound frame after enforcing the 65,536-byte event limit.
    async fn send_outbound_frame(&mut self, frame: String) -> Result<(), SkydiveError> {
        if frame.len() > protocol::MAX_EVENT_BYTES {
            return Err(SkydiveError::Protocol(
                protocol::ProtocolError::EventTooLarge { len: frame.len() },
            ));
        }
        self.transport.send_event(frame).await?;
        Ok(())
    }

    async fn flush_guardian_waits(&mut self, _outbound: &mut Vec<String>) -> Result<(), SkydiveError> {
        let mut waits = self.dispatcher.take_guardian_waits();
        waits.append(&mut self.engine.take_guardian_waits());
        if waits.is_empty() {
            return Ok(());
        }
        tracing::debug!(
            waits = waits.len(),
            "Skydive Guardian waits recorded locally (telemetry.report not sent automatically)"
        );
        Ok(())
    }

    /// Polls the transport until the session closes, dispatching all command
    /// events and sending results.
    pub async fn run_until_closed(&mut self) -> Result<SessionSummary, SkydiveError> {
        let mut close_code: Option<String> = None;
        loop {
            if self.engine.closed || self.dispatcher.close_reason().is_some() {
                break;
            }
            match self.transport.recv_event().await? {
                Some(TransportEvent::DataMessage(raw)) => {
                    let _ = self.process_event(&raw).await?;
                }
                Some(TransportEvent::Closed(reason)) => {
                    self.engine.closed = true;
                    self.engine
                        .close_reason
                        .get_or_insert(CloseReason::ServerClosed);
                    close_code = Some(reason);
                    break;
                }
                Some(
                    TransportEvent::DataChannelOpen
                    | TransportEvent::DataChannelClosed
                    | TransportEvent::IceState(_)
                    | TransportEvent::HandshakeDiagnostics(_)
                    | TransportEvent::Stats(_)
                    | TransportEvent::VideoDelivered { .. }
                    | TransportEvent::Log(_),
                ) => {}
                None => {
                    self.engine.closed = true;
                    self.engine
                        .close_reason
                        .get_or_insert(CloseReason::ServerClosed);
                    break;
                }
            }
        }
        if self.engine.close_reason.is_none() {
            self.engine.close_reason = self.dispatcher.close_reason();
        }
        let reason = self.engine.close_reason.unwrap_or(CloseReason::ServerClosed);
        if reason == CloseReason::ClientClosed {
            self.send_session_closed_best_effort(reason).await;
            self.engine.closed = true;
        }
        let _ = self.transport.close().await;
        Ok(SessionSummary {
            commands_executed: self.engine.commands_executed,
            results_sent: self.engine.results_sent,
            close_reason: reason,
            close_code,
        })
    }

    /// Sends an `input.text.append` event carrying a user prompt.
    pub async fn append_input_text(
        &mut self,
        text: &str,
        submission_id: Option<&str>,
    ) -> Result<(), SkydiveError> {
        let frame = build_input_text_append_json(text, INPUT_SOURCE_TYPED, submission_id);
        self.send_outbound_frame(frame).await?;
        Ok(())
    }

    /// Sends a bare `{"type":"audio_clear"}` event.
    pub async fn send_audio_clear(&mut self) -> Result<(), SkydiveError> {
        self.send_outbound_frame(protocol::AUDIO_CLEAR_FRAME.to_owned())
            .await?;
        Ok(())
    }

    /// Sends a `telemetry.report` event with the supplied records.
    pub async fn send_telemetry(
        &mut self,
        records: &[protocol::TelemetryRecord],
    ) -> Result<(), SkydiveError> {
        let report = build_telemetry_report_json(records);
        self.send_outbound_frame(report).await?;
        Ok(())
    }

    /// Latches the dispatcher, fences pending command drafts, and releases
    /// held inputs in place.
    pub fn emergency_stop(&mut self) -> Vec<E1ActionReceipt> {
        let receipts = self.dispatcher.emergency_stop();
        self.engine.accumulator.emergency_stop();
        self.engine
            .accumulator
            .reset_for_epoch(self.dispatcher.epoch());
        receipts
    }

    /// Resumes a latched dispatcher under a strictly newer epoch and resets
    /// command assembly to that epoch so pre-stop drafts stay tombstoned.
    pub fn resume_with_epoch(&mut self, epoch: ExecutionEpoch) -> bool {
        if self.dispatcher.resume_with_epoch(epoch) {
            self.engine.accumulator.reset_for_epoch(epoch);
            true
        } else {
            false
        }
    }

    /// Associates subsequent ready commands with a source video frame id.
    pub fn set_source_frame_id(&mut self, frame_id: Option<u64>) {
        self.engine.accumulator.set_source_frame_id(frame_id);
    }

    /// Shared interrupt flag set by [`SkydiveDispatcher::emergency_stop`] so
    /// asynchronous callers (Ctrl+C, HUD stop, inbound cancel/stop) can abort
    /// in-flight `sleep`/`wait` commands without exclusive access to the client.
    #[must_use]
    pub fn interrupt_flag(&self) -> Arc<AtomicBool> {
        self.dispatcher.interrupt_flag()
    }

    /// Registers a source frame id that was actually sent to the device and
    /// binds subsequent ready commands to it.
    pub fn register_sent_frame(&mut self, frame_id: u64) {
        self.dispatcher.register_sent_frame(frame_id);
        self.engine.accumulator.set_source_frame_id(Some(frame_id));
    }

    /// Sends `session.closed`, closes the transport, and records `reason`.
    pub async fn disconnect(&mut self, reason: CloseReason) -> Result<(), SkydiveError> {
        self.engine.close_reason = Some(reason);
        self.engine.closed = true;
        self.send_session_closed_best_effort(reason).await;
        self.transport.close().await?;
        Ok(())
    }

    async fn send_session_closed_best_effort(&mut self, reason: CloseReason) {
        if self.session_closed_sent {
            return;
        }
        self.session_closed_sent = true;
        let frame = build_session_closed_json(reason);
        if let Err(err) = self.send_outbound_frame(frame).await {
            tracing::debug!(%err, "failed to send session.closed frame");
        }
    }
}

fn elapsed_ms_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn capture_latest_handshake(
    transport: &dyn SkydiveRtcTransport,
    handshake: &mut RtcHandshakeDiagnostics,
    handshake_started: Instant,
) {
    if let Ok(Some(snap)) = transport.refresh_handshake_diagnostics().await {
        handshake.merge_from(&snap);
    } else if let Some(snap) = transport.handshake_diagnostics() {
        handshake.merge_from(&snap);
    }
    handshake.elapsed_ms = handshake
        .elapsed_ms
        .max(elapsed_ms_since(handshake_started));
}

fn record_handshake_event(
    recorder: Option<&SessionRecorder>,
    stage: &str,
    cause: Option<&str>,
    budget_ms: Option<u64>,
    diagnostics: &RtcHandshakeDiagnostics,
) {
    let Some(rec) = recorder else {
        return;
    };
    let is_failure_stage = matches!(
        stage,
        "timeout" | "terminal_failure" | "server_error" | "session_closed" | "transport_closed"
    );
    let mut payload = json!({
        "stage": stage,
        "diagnostics": diagnostics,
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(cause) = cause {
            obj.insert("cause".to_owned(), Value::String(cause.to_owned()));
        }
        if let Some(budget_ms) = budget_ms {
            obj.insert("budget_ms".to_owned(), json!(budget_ms));
        }
        if is_failure_stage {
            let hint_stage = match stage {
                "timeout" | "terminal_failure" => Some("waiting_session_created"),
                other => Some(other),
            };
            if let Some(next_step) = diagnostics.next_step_hint_for_stage(hint_stage) {
                obj.insert("next_step".to_owned(), Value::String(next_step.to_owned()));
            }
        }
    }
    rec.record_event("rtc.handshake", payload);
}

fn intern_handshake_timeout_stage(detail: String) -> &'static str {
    static POOL: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let pool = POOL.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = pool
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&existing) = guard.get(detail.as_str()) {
        return existing;
    }
    let leaked: &'static str = Box::leak(detail.into_boxed_str());
    guard.insert(leaked);
    leaked
}

fn build_handshake_timeout_error(
    diagnostics: &RtcHandshakeDiagnostics,
    budget_ms: Option<u64>,
) -> SkydiveError {
    let summary = diagnostics.summary_line(Some("waiting_session_created"), budget_ms);
    let stage = intern_handshake_timeout_stage(format!("session.created ({summary})"));
    SkydiveError::Timeout(stage)
}

fn build_history_page_frame(
    stream: &Value,
    origin_revision: Option<i64>,
    page_index: u64,
    items: &[Value],
    has_more: bool,
    total_items: usize,
) -> String {
    json!({
        "type": "memory.history.page",
        "event_id": new_event_id(),
        "origin_revision": origin_revision,
        "page_index": page_index,
        "stream": stream,
        "items": items,
        "total_items": total_items,
        "has_more": has_more,
        "unavailable": false,
    })
    .to_string()
}

fn build_history_unavailable_frame(
    stream: &Value,
    origin_revision: Option<i64>,
    page_index: u64,
    reason: &str,
) -> String {
    json!({
        "type": "memory.history.page",
        "event_id": new_event_id(),
        "origin_revision": origin_revision,
        "page_index": page_index,
        "stream": stream,
        "items": [],
        "total_items": 0,
        "has_more": false,
        "unavailable": true,
        "reason": reason,
    })
    .to_string()
}
