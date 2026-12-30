//! Skydive v1 wire protocol: bootstrap payloads, inbound events, command
//! accumulation, and result/telemetry builders.
//!
//! Ported from `OpenDive/src/input/protocol.rs` (MIT) and aligned to the
//! official Swift `SkydiveAppBootstrap` / `SkydiveAppEvent` / `Command.Kind`
//! wire tables in `ENDPOINTS.md` §3.1–3.3 and the CPR R2 proof corrections.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use divekit_contract::{ExecutionEpoch, MouseButton};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;
use uuid::Uuid;

/// Maximum byte size of a single `SkydiveEvents/1` JSON event (65,536 B).
pub const MAX_EVENT_BYTES: usize = 65_536;
/// Conservative budget for the escaped computer-profile result envelope.
/// The service rejected 18,423 B of output below the SCTP limit; it does not
/// advertise a separate tool limit. A correlated rejection has a small fallback.
pub const DEFAULT_TOOL_RESULT_BYTES: usize = 8 * 1024;
/// Maximum serialized size of the bootstrap `session` object (8 MiB).
pub const MAX_SESSION_BYTES: usize = 8 * 1024 * 1024;
/// Maximum serialized size of the P1 offer request body (10 MiB).
pub const MAX_OFFER_BYTES: usize = 10 * 1024 * 1024;
/// Maximum UTF-8 byte size of the application context (32,768 B).
pub const MAX_CONTEXT_BYTES: usize = 32_768;
/// Maximum serialized size of a task state snapshot (7 MiB).
pub const MAX_SNAPSHOT_BYTES: usize = 7 * 1024 * 1024;
/// Maximum combined size of history attachments in one update (32 MiB).
pub const MAX_ATTACHMENT_UPDATE_BYTES: usize = 32 * 1024 * 1024;
/// Upstream Skydive Realtime v1 hard cap on `session.tools` array length.
pub use crate::tool_catalog::MAX_SKYDIVE_SESSION_TOOLS;
/// NTP-era offset between the Unix epoch and NTP epoch in milliseconds.
pub const NTP_UNIX_OFFSET_MS: i64 = 2_208_988_800_000;
/// Fixed data-channel frame requesting the peer to clear its audio buffer.
pub const AUDIO_CLEAR_FRAME: &str = r#"{"type":"audio_clear"}"#;
/// Default `input.text.append` source value produced by typed user steering.
pub const INPUT_SOURCE_TYPED: &str = "typed";

/// Default PC keyboard key names advertised in `computer.keyboard.keys`.
pub const KEYBOARD_KEYS: [&str; 18] = [
    "alt", "backspace", "ctrl", "delete", "down", "end", "enter", "escape", "home", "left",
    "pagedown", "pageup", "right", "shift", "space", "tab", "up", "win",
];

// Computer-profile defaults from LINUX_HARNESS_SPEC.md:127-130. Use the same
// keys for the offer and for peers that omit the keyboard echo.
fn platform_keys(platform: &str) -> &'static [&'static str] {
    if platform.eq_ignore_ascii_case("macos") {
        &[
            "backspace", "cmd", "ctrl", "delete", "down", "end", "enter", "escape", "fn", "home",
            "left", "option", "pagedown", "pageup", "right", "shift", "space", "tab", "up",
        ]
    } else {
        &KEYBOARD_KEYS
    }
}

/// Shape annotations supported by the overlay and advertised in `drawing.supported`.
pub const DRAWING_SHAPE_COMMANDS: [&str; 10] = [
    "box", "fill", "rect", "line", "platter", "circle", "arc", "polyline", "label", "angle",
];

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProtocolError {
    #[error("Skydive event exceeds its wire byte budget ({len} bytes).")]
    EventTooLarge { len: usize },
    #[error("Skydive event contains invalid JSON.")]
    InvalidJson(String),
    #[error("Skydive event does not match the v1 protocol.")]
    InvalidProtocol(String),
    #[error("The Skydive offer exceeds the 10 MiB limit.")]
    OfferTooLarge { len: usize },
    #[error("The Skydive session exceeds the 8 MiB limit.")]
    SessionTooLarge { len: usize },
    #[error("The Skydive application context exceeds the 32,768 byte limit.")]
    ContextTooLarge { len: usize },
    #[error("Skydive task snapshot exceeds the 7 MiB limit.")]
    SnapshotTooLarge { len: usize },
    #[error("Skydive state snapshot and state checkpoint are mutually exclusive.")]
    ExclusiveState,
    #[error("Invalid Skydive history session.")]
    InvalidHistorySession(String),
    #[error("Skydive history retention_days must be 14 or 30.")]
    InvalidRetention(u32),
    #[error("Skydive history event exceeds 64 KiB.")]
    HistoryEventTooLarge { len: usize },
    #[error("History attachments exceed the 32 MiB update limit.")]
    AttachmentUpdateTooLarge { len: usize },
    #[error("Skydive session.created did not match the WebRTC answer.")]
    SessionIdMismatch { expected: String, actual: String },
    #[error("Invalid Skydive command: {0}")]
    InvalidCommand(String),
    #[error("Skydive request serialization failed: {0}")]
    Serialize(String),
}

/// Wall-clock NTP timestamp in milliseconds.
#[must_use]
pub fn wall_ntp_ms() -> i64 {
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    unix_ms.saturating_add(NTP_UNIX_OFFSET_MS)
}

/// Non-decreasing monotonic NTP clock anchored to a single [`Instant`].
///
/// Result timestamps and telemetry records use this clock so timestamps never
/// move backwards when the wall clock is adjusted mid-session.
#[derive(Debug)]
pub struct MonotonicClock {
    origin: Instant,
    origin_ntp_ms: i64,
    last_ntp_ms: AtomicI64,
}

impl MonotonicClock {
    #[must_use]
    pub fn new() -> Self {
        let origin = Instant::now();
        let origin_ntp_ms = wall_ntp_ms();
        Self {
            origin,
            origin_ntp_ms,
            last_ntp_ms: AtomicI64::new(origin_ntp_ms),
        }
    }

    /// Monotonic NTP milliseconds without advancing the strict sequence.
    #[must_use]
    pub fn now_ntp_ms(&self) -> i64 {
        let elapsed = i64::try_from(self.origin.elapsed().as_millis()).unwrap_or(i64::MAX);
        self.origin_ntp_ms.saturating_add(elapsed)
    }

    /// Returns a strictly increasing NTP millisecond timestamp.
    pub fn next_ntp_ms(&self) -> i64 {
        let candidate = self.now_ntp_ms();
        let mut previous = self.last_ntp_ms.load(Ordering::Acquire);
        loop {
            let next = candidate.max(previous.saturating_add(1));
            match self.last_ntp_ms.compare_exchange_weak(
                previous,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(observed) => previous = observed,
            }
        }
    }

    /// Milliseconds elapsed since the clock was created.
    #[must_use]
    pub fn elapsed_ms(&self) -> i64 {
        i64::try_from(self.origin.elapsed().as_millis()).unwrap_or(i64::MAX)
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

/// Generates a compact unique event id such as `evt_1a2b3c4d5e6f`.
#[must_use]
pub fn new_event_id() -> String {
    let simple = Uuid::new_v4().simple().to_string();
    let short = simple.get(..12).unwrap_or(simple.as_str());
    format!("evt_{short}")
}

/// Generates a canonical 36-character UUIDv4 event id (used by `tool.result.submit`).
#[must_use]
pub fn new_uuid_event_id() -> String {
    Uuid::new_v4().to_string()
}

/// Outbound execution status for a `tool.result.submit` wire frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultStatus {
    Succeeded,
    Failed,
}

impl ToolResultStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

/// Builds an outbound `tool.result.submit` event JSON string with a canonical
/// UUID `event_id` and string `output`, measuring the final escaped UTF-8 frame.
pub fn build_tool_result_submit_json(
    event_id: &str,
    call_id: &str,
    status: ToolResultStatus,
    output: &str,
) -> Result<String, ProtocolError> {
    build_tool_result_with_budget(DEFAULT_TOOL_RESULT_BYTES, event_id, call_id, status, output)
}

pub(super) fn build_tool_result_with_budget(
    budget: usize,
    event_id: &str,
    call_id: &str,
    status: ToolResultStatus,
    output: &str,
) -> Result<String, ProtocolError> {
    if call_id.is_empty() || call_id.trim().is_empty() {
        return Err(ProtocolError::InvalidProtocol(
            "tool.result.submit requires a non-empty call_id.".to_owned(),
        ));
    }
    if event_id.is_empty() || event_id.trim().is_empty() {
        return Err(ProtocolError::InvalidProtocol(
            "tool.result.submit requires a non-empty event_id.".to_owned(),
        ));
    }
    let payload = json!({
        "type": "tool.result.submit",
        "event_id": event_id,
        "call_id": call_id,
        "status": status.as_str(),
        "output": output,
    });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|err| ProtocolError::Serialize(err.to_string()))?;
    if bytes.len() > MAX_EVENT_BYTES || (budget != 0 && bytes.len() > budget) {
        return Err(ProtocolError::EventTooLarge { len: bytes.len() });
    }
    String::from_utf8(bytes).map_err(|err| ProtocolError::Serialize(err.to_string()))
}

// ---------------------------------------------------------------------------
// Command kinds (33) and command parsing
// ---------------------------------------------------------------------------

/// All 33 `SkydiveAppEvent.Command.Kind` wire variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommandKind {
    Move,
    Click,
    Drag,
    Scroll,
    Press,
    Hold,
    Hotkey,
    Text,
    Release,
    Sleep,
    Wait,
    Stop,
    Hangup,
    Inspect,
    Confirm,
    CancelConfirmation,
    Box,
    Fill,
    Rect,
    Line,
    Platter,
    Circle,
    Arc,
    Polyline,
    Label,
    Canvas,
    Ink,
    Angle,
    CanvasList,
    ClearAnnotations,
    Activate,
    Dismiss,
    Finish,
}

impl CommandKind {
    /// The full 33-item catalog in official wire order.
    pub const ALL: [CommandKind; 33] = [
        CommandKind::Move,
        CommandKind::Click,
        CommandKind::Drag,
        CommandKind::Scroll,
        CommandKind::Press,
        CommandKind::Hold,
        CommandKind::Hotkey,
        CommandKind::Text,
        CommandKind::Release,
        CommandKind::Sleep,
        CommandKind::Wait,
        CommandKind::Stop,
        CommandKind::Hangup,
        CommandKind::Inspect,
        CommandKind::Confirm,
        CommandKind::CancelConfirmation,
        CommandKind::Box,
        CommandKind::Fill,
        CommandKind::Rect,
        CommandKind::Line,
        CommandKind::Platter,
        CommandKind::Circle,
        CommandKind::Arc,
        CommandKind::Polyline,
        CommandKind::Label,
        CommandKind::Canvas,
        CommandKind::Ink,
        CommandKind::Angle,
        CommandKind::CanvasList,
        CommandKind::ClearAnnotations,
        CommandKind::Activate,
        CommandKind::Dismiss,
        CommandKind::Finish,
    ];

    /// Parses a wire command kind, accepting the official camelCase names,
    /// OpenDive dotted aliases, `computer.` prefixes, and DSL aliases.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let stripped = trimmed.strip_prefix("computer.").unwrap_or(trimmed);
        Some(match stripped {
            "move" | "mouse.move" => Self::Move,
            "click" | "double_click" | "right_click" | "middle_click" | "mouse.click" => Self::Click,
            "drag" | "mouse.drag" => Self::Drag,
            "scroll" | "mouse.scroll" => Self::Scroll,
            "press" | "key" => Self::Press,
            "hold" => Self::Hold,
            "hotkey" | "keys" => Self::Hotkey,
            "text" | "type" => Self::Text,
            "release" => Self::Release,
            "sleep" => Self::Sleep,
            "wait" => Self::Wait,
            "stop" => Self::Stop,
            "hangup" => Self::Hangup,
            "inspect" => Self::Inspect,
            "confirm" => Self::Confirm,
            "cancelConfirmation" | "cancel_confirmation" | "confirm.cancel" | "cancel" => {
                Self::CancelConfirmation
            }
            "box" => Self::Box,
            "fill" => Self::Fill,
            "rect" => Self::Rect,
            "line" => Self::Line,
            "platter" => Self::Platter,
            "circle" => Self::Circle,
            "arc" => Self::Arc,
            "polyline" => Self::Polyline,
            "label" => Self::Label,
            "canvas" => Self::Canvas,
            "ink" => Self::Ink,
            "angle" => Self::Angle,
            "canvasList" | "canvas.list" | "canvas_list" => Self::CanvasList,
            "clearAnnotations" | "annotations.clear" | "annotations_clear" => {
                Self::ClearAnnotations
            }
            "activate" | "task.activate" => Self::Activate,
            "dismiss" | "task.dismiss" => Self::Dismiss,
            "finish" | "task.finish" | "done" => Self::Finish,
            _ => return None,
        })
    }

    /// Canonical wire name for the command kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Click => "click",
            Self::Drag => "drag",
            Self::Scroll => "scroll",
            Self::Press => "press",
            Self::Hold => "hold",
            Self::Hotkey => "hotkey",
            Self::Text => "text",
            Self::Release => "release",
            Self::Sleep => "sleep",
            Self::Wait => "wait",
            Self::Stop => "stop",
            Self::Hangup => "hangup",
            Self::Inspect => "inspect",
            Self::Confirm => "confirm",
            Self::CancelConfirmation => "cancelConfirmation",
            Self::Box => "box",
            Self::Fill => "fill",
            Self::Rect => "rect",
            Self::Line => "line",
            Self::Platter => "platter",
            Self::Circle => "circle",
            Self::Arc => "arc",
            Self::Polyline => "polyline",
            Self::Label => "label",
            Self::Canvas => "canvas",
            Self::Ink => "ink",
            Self::Angle => "angle",
            Self::CanvasList => "canvas.list",
            Self::ClearAnnotations => "annotations.clear",
            Self::Activate => "activate",
            Self::Dismiss => "dismiss",
            Self::Finish => "finish",
        }
    }

    /// True for the 14 annotation/drawing commands routed to the overlay.
    #[must_use]
    pub const fn is_overlay(self) -> bool {
        matches!(
            self,
            Self::Box
                | Self::Fill
                | Self::Rect
                | Self::Line
                | Self::Platter
                | Self::Circle
                | Self::Arc
                | Self::Polyline
                | Self::Label
                | Self::Canvas
                | Self::Ink
                | Self::Angle
                | Self::CanvasList
                | Self::ClearAnnotations
        )
    }

    /// True for pointer and keyboard commands that touch the physical desktop.
    #[must_use]
    pub const fn is_desktop_input(self) -> bool {
        matches!(
            self,
            Self::Move
                | Self::Click
                | Self::Drag
                | Self::Scroll
                | Self::Press
                | Self::Hold
                | Self::Hotkey
                | Self::Text
                | Self::Release
        )
    }

    /// True for desktop actions that depend on a verified current screen frame
    /// (excludes in-place cleanup like `Release`, `Stop`, `Hangup`).
    #[must_use]
    pub const fn requires_verified_frame(self) -> bool {
        self.is_desktop_input() && !matches!(self, Self::Release)
    }

    /// True for in-place cleanup and control commands that remain allowed even
    /// while guardian safety review blocks new desktop input
    /// (`freefall/src/session.rs:1183-1204`).
    #[must_use]
    pub const fn is_always_allowed_cleanup(self) -> bool {
        matches!(
            self,
            Self::Release | Self::Stop | Self::Hangup | Self::CancelConfirmation
        )
    }
}

/// Parsed `computer.commands` ready command object.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedCommand {
    pub kind: CommandKind,
    pub raw_kind: String,
    pub body: Value,
    pub implied_button: Option<MouseButton>,
    pub implied_count: Option<u8>,
}

impl ParsedCommand {
    /// Looks up a field on the command object, falling back to a nested `body` object.
    #[must_use]
    pub fn field(&self, key: &str) -> Option<&Value> {
        self.body.get(key).or_else(|| {
            self.body
                .get("body")
                .and_then(Value::as_object)
                .and_then(|body| body.get(key))
        })
    }

    /// First non-empty string value among `keys`.
    #[must_use]
    pub fn str_field(&self, keys: &[&str]) -> Option<&str> {
        for key in keys {
            if let Some(value) = self.field(key).and_then(Value::as_str) {
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
        None
    }

    /// First integer value among `keys`.
    #[must_use]
    pub fn i32_field(&self, keys: &[&str]) -> Option<i32> {
        for key in keys {
            if let Some(value) = self.field(key).and_then(Value::as_f64) {
                return Some(value.round() as i32);
            }
        }
        None
    }
}

/// Parses a ready command object (`{"type": "...", ...}`).
pub fn parse_command(command: &Value) -> Result<ParsedCommand, ProtocolError> {
    let raw_kind = command
        .get("type")
        .or_else(|| command.get("kind"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ProtocolError::InvalidCommand("missing command type".to_owned()))?;
    let kind = CommandKind::parse(raw_kind).ok_or_else(|| {
        ProtocolError::InvalidCommand(format!("unsupported command kind {raw_kind:?}"))
    })?;
    let stripped = raw_kind.strip_prefix("computer.").unwrap_or(raw_kind);
    let (implied_button, implied_count) = match stripped {
        "double_click" => (None, Some(2)),
        "right_click" => (Some(MouseButton::Right), Some(1)),
        "middle_click" => (Some(MouseButton::Middle), Some(1)),
        _ => (None, None),
    };
    Ok(ParsedCommand {
        kind,
        raw_kind: raw_kind.to_owned(),
        body: command.clone(),
        implied_button,
        implied_count,
    })
}

// ---------------------------------------------------------------------------
// Command accumulation
// ---------------------------------------------------------------------------

/// A fully materialized `ready` command returned by [`CommandAccumulator`].
#[derive(Clone, Debug, PartialEq)]
pub struct ReadyCommand {
    pub batch_seq: u64,
    pub command_id: String,
    pub command: Value,
    /// Execution epoch in force when the command became ready; the dispatcher
    /// rejects commands whose origin epoch is stale after a stop/resume.
    pub origin_epoch: ExecutionEpoch,
    /// Optional source video frame id associated with the command stream.
    pub source_frame_id: Option<u64>,
    /// Monotonic inbound `(message_seq, update_index)` ordering tuple used to
    /// align `ConfirmHub` registration and cancellation (`freefall/src/session.rs:986-994`).
    pub inbound_order: (u64, usize),
}

/// One entry of a `computer.commands` update list.
#[derive(Clone, Debug, PartialEq)]
pub struct CommandUpdate {
    pub op: String,
    pub command_id: Option<String>,
    pub id: Option<String>,
    pub command: Option<Value>,
    pub field: Option<String>,
    pub append: Option<String>,
}

impl CommandUpdate {
    /// Official Swift `Update.Keys` uses `id`; OpenDive used `command_id`.
    #[must_use]
    pub fn effective_id(&self) -> Option<&str> {
        self.command_id
            .as_deref()
            .or(self.id.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }
}

/// Reassembles streamed `computer.commands` updates
/// (`begin` -> `delta` -> `ready` | `cancelled`).
///
/// Invariants:
/// - `begin` / `delta` only mutate private drafts and never yield executable commands.
/// - `cancelled` removes the draft and records a tombstone so a late `ready`, `begin`
///   or `delta` carrying the same id can never resurrect the command.
/// - `ready` records the id in a completed set so each command id executes at most once.
/// - Every ready command carries the epoch and optional source frame id current
///   when it was assembled; `emergency_stop()` / `reset_for_epoch()` tombstone all
///   pending drafts so pre-stop drafts can never revive under a newer epoch.
pub struct CommandAccumulator {
    drafts: HashMap<String, Value>,
    cancelled_ids: HashSet<String>,
    completed_ids: HashSet<String>,
    epoch: ExecutionEpoch,
    source_frame_id: Option<u64>,
}

impl Default for CommandAccumulator {
    fn default() -> Self {
        Self {
            drafts: HashMap::new(),
            cancelled_ids: HashSet::new(),
            completed_ids: HashSet::new(),
            epoch: ExecutionEpoch(1),
            source_frame_id: None,
        }
    }
}

impl CommandAccumulator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current execution epoch stamped onto ready commands.
    #[must_use]
    pub fn epoch(&self) -> ExecutionEpoch {
        self.epoch
    }

    /// Optional source video frame id stamped onto ready commands.
    #[must_use]
    pub fn source_frame_id(&self) -> Option<u64> {
        self.source_frame_id
    }

    /// Associates subsequent ready commands with `frame_id`.
    pub fn set_source_frame_id(&mut self, frame_id: Option<u64>) {
        self.source_frame_id = frame_id;
    }

    /// Tombstones every unready draft; a late `ready` for those ids is dropped.
    fn cancel_pending_drafts(&mut self) {
        let draft_ids: Vec<String> = self.drafts.drain().map(|(id, _)| id).collect();
        for id in draft_ids {
            self.cancelled_ids.insert(id);
        }
    }

    /// Emergency stop fences command assembly: all in-flight drafts become
    /// cancelled tombstones and can never be resurrected.
    pub fn emergency_stop(&mut self) {
        self.cancel_pending_drafts();
    }

    /// Resets the accumulator to `new_epoch`, tombstoning all pending drafts so
    /// pre-stop drafts cannot execute under the new epoch.
    pub fn reset_for_epoch(&mut self, new_epoch: ExecutionEpoch) {
        self.cancel_pending_drafts();
        self.epoch = new_epoch;
        self.source_frame_id = None;
    }

    /// Number of commands cancelled (tombstoned) so far.
    #[must_use]
    pub fn cancelled_count(&self) -> usize {
        self.cancelled_ids.len()
    }

    /// Number of drafts currently being streamed.
    #[must_use]
    pub fn draft_count(&self) -> usize {
        self.drafts.len()
    }

    /// True if the command id was cancelled.
    #[must_use]
    pub fn is_cancelled(&self, command_id: &str) -> bool {
        self.cancelled_ids.contains(command_id)
    }

    /// True if the command id already executed.
    #[must_use]
    pub fn is_completed(&self, command_id: &str) -> bool {
        self.completed_ids.contains(command_id)
    }

    /// Returns all `ready` commands in this update batch, after applying every
    /// update in order, stamping each ready command with `(inbound_seq, update_index)`.
    pub fn ingest_ordered(&mut self, msg: &Value, inbound_seq: u64) -> Vec<ReadyCommand> {
        let batch_seq = msg.get("batch_seq").and_then(Value::as_u64).unwrap_or(0);
        let order_seq = if inbound_seq > 0 {
            inbound_seq
        } else {
            batch_seq
        };
        let mut out = Vec::new();
        let Some(updates) = msg.get("updates").and_then(Value::as_array) else {
            return out;
        };
        for (update_idx, update) in updates.iter().enumerate() {
            let op = update.get("op").and_then(Value::as_str).unwrap_or("");
            let Some(cid) = update
                .get("command_id")
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            match op {
                "begin" => {
                    if self.cancelled_ids.contains(&cid) || self.completed_ids.contains(&cid) {
                        continue;
                    }
                    if let Some(command) = update.get("command") {
                        self.drafts.insert(cid, command.clone());
                    }
                }
                "delta" => {
                    if self.cancelled_ids.contains(&cid) || self.completed_ids.contains(&cid) {
                        continue;
                    }
                    let Some(draft) = self.drafts.get_mut(&cid) else {
                        continue;
                    };
                    if let (Some(field), Some(append)) = (
                        update.get("field").and_then(Value::as_str),
                        update.get("append").and_then(Value::as_str),
                    ) {
                        if let Some(obj) = draft.as_object_mut() {
                            let entry = obj
                                .entry(field.to_owned())
                                .or_insert_with(|| Value::String(String::new()));
                            if let Some(existing) = entry.as_str() {
                                let mut merged = existing.to_owned();
                                merged.push_str(append);
                                *entry = Value::String(merged);
                            }
                        }
                    }
                }
                "cancelled" => {
                    self.drafts.remove(&cid);
                    self.cancelled_ids.insert(cid);
                }
                "ready" => {
                    if self.cancelled_ids.contains(&cid) || self.completed_ids.contains(&cid) {
                        self.drafts.remove(&cid);
                        continue;
                    }
                    let command = update
                        .get("command")
                        .cloned()
                        .or_else(|| self.drafts.remove(&cid));
                    if let Some(command) = command {
                        self.drafts.remove(&cid);
                        self.completed_ids.insert(cid.clone());
                        out.push(ReadyCommand {
                            batch_seq,
                            command_id: cid,
                            command,
                            origin_epoch: self.epoch,
                            source_frame_id: self.source_frame_id,
                            inbound_order: (order_seq, update_idx),
                        });
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// Returns all `ready` commands in this update batch, after applying every
    /// update in order.
    pub fn ingest(&mut self, msg: &Value) -> Vec<ReadyCommand> {
        self.ingest_ordered(msg, 0)
    }

    /// Convenience wrapper ingesting a parsed [`InboundEvent`] of any type.
    pub fn ingest_event(&mut self, event: &InboundEvent) -> Vec<ReadyCommand> {
        self.ingest_event_ordered(event, 0)
    }

    /// Same as [`Self::ingest_event`] with an explicit monotonic inbound sequence number.
    pub fn ingest_event_ordered(
        &mut self,
        event: &InboundEvent,
        inbound_seq: u64,
    ) -> Vec<ReadyCommand> {
        match &event.kind {
            InboundEventKind::ComputerCommands(_) => {
                self.source_frame_id = event
                    .raw
                    .get("frame_id")
                    .and_then(Value::as_u64)
                    .or_else(|| event.raw.get("source_frame_id").and_then(Value::as_u64))
                    .or(self.source_frame_id);
                self.ingest_ordered(&event.raw, inbound_seq)
            }
            _ => Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Results & telemetry builders
// ---------------------------------------------------------------------------

/// Terminal status of one executed command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandStatus {
    Succeeded,
    Failed,
    Skipped,
    Interrupted,
}

impl CommandStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Interrupted => "interrupted",
        }
    }
}

/// One entry of `computer.command.results`.
#[derive(Clone, Debug, PartialEq)]
pub struct CommandResult {
    pub command_id: String,
    pub status: CommandStatus,
    pub timestamp: Option<i64>,
    pub code: Option<String>,
    pub output: Option<Value>,
    pub message: Option<String>,
}

impl CommandResult {
    #[must_use]
    pub fn succeeded(command_id: impl Into<String>, timestamp: i64) -> Self {
        Self {
            command_id: command_id.into(),
            status: CommandStatus::Succeeded,
            timestamp: Some(timestamp),
            code: None,
            output: None,
            message: None,
        }
    }

    #[must_use]
    pub fn failed(command_id: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            command_id: command_id.into(),
            status: CommandStatus::Failed,
            timestamp: None,
            code: Some(code.into()),
            output: None,
            message: None,
        }
    }

    #[must_use]
    pub fn skipped(command_id: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            command_id: command_id.into(),
            status: CommandStatus::Skipped,
            timestamp: None,
            code: Some(code.into()),
            output: None,
            message: None,
        }
    }

    #[must_use]
    pub fn interrupted(command_id: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            command_id: command_id.into(),
            status: CommandStatus::Interrupted,
            timestamp: None,
            code: Some(code.into()),
            output: None,
            message: None,
        }
    }

    #[must_use]
    pub fn with_output(mut self, output: Value) -> Self {
        self.output = Some(output);
        self
    }

    #[must_use]
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }
}

// Collapse physical sides and platform aliases to the canonical lowercase wire modifier
// spelling (`ctrl`, `option`, `shift`, `cmd`, `fn`) for `computer.command.results.held_modifiers`.
// Live traces (`p1_final_trace.jsonl:712/719`, `skydive_phone.jsonl:86/97`,
// `skydive_trace_ps.jsonl:63/68`) show `/realtime/sd` rejecting `"alt"`, `"win"`, and
// uppercase `"Ctrl"` with `invalid_event` even on `platform: "windows"`; this projection
// removes those observed rejected spellings and aligns with the donor modifier enum.
fn wire_modifier_name(key: &str) -> Option<&'static str> {
    match super::dispatcher::canonical_held_key(key.trim()) {
        "Ctrl" | "RCtrl" | "⌃" => Some("ctrl"),
        "Alt" | "RAlt" | "⌥" => Some("option"),
        "Shift" | "RShift" | "⇧" => Some("shift"),
        "Win" | "RWin" | "⌘" => Some("cmd"),
        other => match other.to_ascii_lowercase().as_str() {
            "command" | "cmd" | "super" | "meta" | "win" => Some("cmd"),
            "option" | "opt" | "alt" => Some("option"),
            "control" | "ctrl" => Some("ctrl"),
            "shift" => Some("shift"),
            "function" | "fn" => Some("fn"),
            _ => None,
        },
    }
}

/// Canonical wire modifier set confirmed by the current computer profile.
#[derive(Debug)]
pub struct ModifierNames(HashSet<&'static str>);

impl ModifierNames {
    pub(super) fn negotiate(platform: &str, keys: &[String]) -> Self {
        let defaults = platform_keys(platform);
        let mut enabled = HashSet::new();
        let source: Vec<&str> = if keys.is_empty() {
            defaults.to_vec()
        } else {
            keys.iter().map(String::as_str).collect()
        };
        for key in source {
            if let Some(canonical) = wire_modifier_name(key) {
                enabled.insert(canonical);
            }
        }
        Self(enabled)
    }

    pub(super) fn project(&self, held: &[String]) -> Vec<String> {
        let mut modifiers = Vec::new();
        for key in held {
            if let Some(name) = wire_modifier_name(key)
                && self.0.contains(name)
                && !modifiers.iter().any(|existing| existing == name)
            {
                modifiers.push(name.to_owned());
            }
        }
        modifiers
    }
}

impl Default for ModifierNames {
    fn default() -> Self {
        Self::negotiate(default_platform(), &[])
    }
}

/// Builds a `computer.command.results` data-channel frame with the held
/// modifier ledger attached.
///
/// Aligned to live `/realtime/sd` validation (`p2_trace.jsonl:339,462,470,500,504`
/// and `freefall/src/protocol.rs:1224-1234`):
/// - `timestamp` is emitted ONLY on `succeeded` results;
/// - wire `status` is strictly `"succeeded"` or `"failed"` (local `Skipped` /
///   `Interrupted` results serialize as `"failed"` with their structured `code`,
///   avoiding upstream `invalid_event` rejections on bare `"skipped"` entries);
/// - `output` is emitted when present (e.g. confirm -> `{"review":"elapsed"}`,
///   canvas.list -> `{"canvases":[...]}`);
/// - `message` is local-only and NEVER emitted on the wire.
#[must_use]
pub fn build_command_results_json(results: &[CommandResult], held_modifiers: &[String]) -> String {
    build_result_frame(results, &ModifierNames::default().project(held_modifiers))
}

pub(super) fn build_result_frame(results: &[CommandResult], modifiers: &[String]) -> String {
    let items: Vec<Value> = results
        .iter()
        .map(|result| {
            let mut obj = Map::new();
            obj.insert("command_id".to_owned(), json!(result.command_id));
            match result.status {
                CommandStatus::Succeeded => {
                    obj.insert("status".to_owned(), json!("succeeded"));
                    if let Some(timestamp) = result.timestamp {
                        obj.insert("timestamp".to_owned(), json!(timestamp));
                    }
                }
                CommandStatus::Failed => {
                    obj.insert("status".to_owned(), json!("failed"));
                    let code = result.code.as_deref().unwrap_or("execution_failed");
                    obj.insert("code".to_owned(), json!(code));
                }
                CommandStatus::Skipped => {
                    obj.insert("status".to_owned(), json!("failed"));
                    let code = result.code.as_deref().unwrap_or("skipped");
                    obj.insert("code".to_owned(), json!(code));
                }
                CommandStatus::Interrupted => {
                    obj.insert("status".to_owned(), json!("failed"));
                    let code = result.code.as_deref().unwrap_or("interrupted");
                    obj.insert("code".to_owned(), json!(code));
                }
            }
            if let Some(output) = &result.output {
                obj.insert("output".to_owned(), output.clone());
            }
            Value::Object(obj)
        })
        .collect();
    json!({
        "type": "computer.command.results",
        "event_id": new_event_id(),
        "results": items,
        "held_modifiers": modifiers,
    })
    .to_string()
}

/// Guardian (safety review) wait telemetry payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardianWait {
    pub check_id: String,
    pub client_wait_ms: u64,
}

/// Telemetry record kinds in the `TelemetryReport` schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelemetryRecordKind {
    Startup,
    FirstAcceptedToken,
    Command,
    Guardian,
}

impl TelemetryRecordKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::FirstAcceptedToken => "firstAcceptedToken",
            Self::Command => "command",
            Self::Guardian => "guardian",
        }
    }
}

/// One record inside a `telemetry.report` event.
#[derive(Clone, Debug, PartialEq)]
pub struct TelemetryRecord {
    pub kind: TelemetryRecordKind,
    pub observed_at_ntp_ms: i64,
    pub data: Value,
}

impl TelemetryRecord {
    #[must_use]
    pub fn startup(observed_at_ntp_ms: i64, data: Value) -> Self {
        Self {
            kind: TelemetryRecordKind::Startup,
            observed_at_ntp_ms,
            data,
        }
    }

    #[must_use]
    pub fn first_accepted_token(observed_at_ntp_ms: i64) -> Self {
        Self {
            kind: TelemetryRecordKind::FirstAcceptedToken,
            observed_at_ntp_ms,
            data: json!({}),
        }
    }

    #[must_use]
    pub fn command(observed_at_ntp_ms: i64, data: Value) -> Self {
        Self {
            kind: TelemetryRecordKind::Command,
            observed_at_ntp_ms,
            data,
        }
    }

    #[must_use]
    pub fn guardian_wait(observed_at_ntp_ms: i64, wait: &GuardianWait) -> Self {
        Self {
            kind: TelemetryRecordKind::Guardian,
            observed_at_ntp_ms,
            data: json!({
                "check_id": wait.check_id,
                "client_wait_ms": wait.client_wait_ms,
            }),
        }
    }
}

/// Builds a `telemetry.report` data-channel event.
#[must_use]
pub fn build_telemetry_report_json(records: &[TelemetryRecord]) -> String {
    let items: Vec<Value> = records
        .iter()
        .map(|record| {
            json!({
                "type": record.kind.as_str(),
                "observed_at_ntp_ms": record.observed_at_ntp_ms,
                "data": record.data,
            })
        })
        .collect();
    json!({
        "type": "telemetry.report",
        "event_id": new_event_id(),
        "records": items,
    })
    .to_string()
}

/// Builds an `input.text.append` data-channel event, including `submission_id`
/// when the caller has one.
#[must_use]
pub fn build_input_text_append_json(
    text: &str,
    source: &str,
    submission_id: Option<&str>,
) -> String {
    let mut obj = Map::new();
    obj.insert("type".to_owned(), json!("input.text.append"));
    obj.insert("event_id".to_owned(), json!(new_event_id()));
    obj.insert("text".to_owned(), json!(text));
    obj.insert("source".to_owned(), json!(source));
    if let Some(submission_id) = submission_id.filter(|value| !value.is_empty()) {
        obj.insert("submission_id".to_owned(), json!(submission_id));
    }
    Value::Object(obj).to_string()
}

/// Session close reason matching `SkydiveAppEvent.CloseReason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    ClientClosed,
    Expired,
    ProtocolError,
    ServerClosed,
}

impl CloseReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClientClosed => "client_closed",
            Self::Expired => "expired",
            Self::ProtocolError => "protocol_error",
            Self::ServerClosed => "server_closed",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "client_closed" | "clientClosed" => Some(Self::ClientClosed),
            "expired" => Some(Self::Expired),
            "protocol_error" | "protocolError" => Some(Self::ProtocolError),
            "server_closed" | "serverClosed" => Some(Self::ServerClosed),
            _ => None,
        }
    }
}

/// Builds a `session.closed` data-channel event.
#[must_use]
pub fn build_session_closed_json(reason: CloseReason) -> String {
    json!({
        "type": "session.closed",
        "event_id": new_event_id(),
        "reason": reason.as_str(),
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Coordinate helpers
// ---------------------------------------------------------------------------

/// Resolves a coordinate token: `300` absolute, `+10` relative forward,
/// `-10` relative backward; `+0` / `-0` keep the current axis unchanged.
#[must_use]
pub fn resolve_axis_token(token: &str, current: i32) -> Option<i32> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('+') {
        let value: f64 = rest.trim().parse().ok()?;
        let delta = value.round() as i32;
        return Some(if delta == 0 {
            current
        } else {
            current.saturating_add(delta)
        });
    }
    if let Some(rest) = trimmed.strip_prefix('-') {
        let value: f64 = rest.trim().parse().ok()?;
        return Some(current.saturating_sub(value.round() as i32));
    }
    let value: f64 = trimmed.parse().ok()?;
    Some(value.round() as i32)
}

/// Resolves a wire coordinate (`{"absolute": n}`, `{"relative": n}`, number or
/// DSL token). `+0` keeps the axis unchanged.
#[must_use]
pub fn resolve_coord(v: Option<&Value>, current: i32) -> i32 {
    match v {
        Some(Value::Object(map)) => {
            if let Some(abs) = map.get("absolute").and_then(Value::as_f64) {
                abs.round() as i32
            } else if let Some(rel) = map.get("relative").and_then(Value::as_f64) {
                let delta = rel.round() as i32;
                if delta == 0 {
                    current
                } else {
                    current.saturating_add(delta)
                }
            } else {
                current
            }
        }
        Some(Value::String(text)) => resolve_axis_token(text, current).unwrap_or(current),
        Some(value) => value
            .as_f64()
            .map(|f| f.round() as i32)
            .unwrap_or(current),
        None => current,
    }
}

/// Parses a point from `{"x":..,"y":..}`, `[x, y]`, or `"x,y"` (`+0` keeps axis).
#[must_use]
pub fn parse_point(v: &Value) -> Option<(i32, i32)> {
    if let Some(text) = v.as_str() {
        let mut parts = text.split(',');
        let x = resolve_axis_token(parts.next()?, 0)?;
        let y = resolve_axis_token(parts.next()?, 0)?;
        if parts.next().is_some() {
            return None;
        }
        return Some((x, y));
    }
    if let Some(arr) = v.as_array() {
        if arr.len() < 2 {
            return None;
        }
        let x = resolve_coord(arr.first(), 0);
        let y = resolve_coord(arr.get(1), 0);
        return Some((x, y));
    }
    if let Some(obj) = v.as_object() {
        let x = resolve_coord(obj.get("x"), 0);
        let y = resolve_coord(obj.get("y"), 0);
        return Some((x, y));
    }
    None
}

/// Parses a point relative to a current position for `+0`-preserving deltas.
#[must_use]
pub fn parse_point_with_current(v: &Value, current: (i32, i32)) -> Option<(i32, i32)> {
    if let Some(text) = v.as_str() {
        let mut parts = text.split(',');
        let x = resolve_axis_token(parts.next()?, current.0)?;
        let y = resolve_axis_token(parts.next()?, current.1)?;
        if parts.next().is_some() {
            return None;
        }
        return Some((x, y));
    }
    if let Some(obj) = v.as_object() {
        let x = resolve_coord(obj.get("x"), current.0);
        let y = resolve_coord(obj.get("y"), current.1);
        return Some((x, y));
    }
    parse_point(v)
}

/// First numeric value among `keys` in a command object.
#[must_use]
pub fn read_i32_any(cmd: &Value, keys: &[&str]) -> Option<i32> {
    for key in keys {
        if let Some(value) = cmd.get(*key).and_then(Value::as_f64) {
            return Some(value.round() as i32);
        }
    }
    None
}

/// Extracts a string array from a JSON value.
#[must_use]
pub fn extract_str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Task state / history wire types
// ---------------------------------------------------------------------------

/// Lifecycle state of a Skydive task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Active,
    Queued,
    Done,
}

impl TaskState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Queued => "queued",
            Self::Done => "done",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "active" => Some(Self::Active),
            "queued" => Some(Self::Queued),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

/// One task record inside a [`TaskStateSnapshot`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskStateTask {
    pub id: String,
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deactivated: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_accessed: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_item_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl TaskStateTask {
    #[must_use]
    pub fn new(id: impl Into<String>, state: TaskState) -> Self {
        Self {
            id: id.into(),
            state,
            title: None,
            request: None,
            source: None,
            created: None,
            changed: None,
            activated: None,
            deactivated: None,
            reason: None,
            submission_id: None,
            last_accessed: None,
            origin_item_id: None,
            extra: Map::new(),
        }
    }
}

/// Full task state snapshot carried in bootstrap `state_snapshot`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskStateSnapshot {
    pub version: u32,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_task_id: Option<u64>,
    #[serde(default)]
    pub tasks: Vec<TaskStateTask>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_tasks: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_files: Vec<Value>,
}

impl Default for TaskStateSnapshot {
    fn default() -> Self {
        Self {
            version: 1,
            revision: 0,
            last_update_id: None,
            next_task_id: Some(1),
            tasks: Vec::new(),
            files: Vec::new(),
            items: Vec::new(),
            deferred_tasks: Vec::new(),
            deferred_files: Vec::new(),
        }
    }
}

/// Checkpoint carried in bootstrap `state_checkpoint`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStateCheckpoint {
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_id: Option<String>,
}

/// State mutation applied against an exact base revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskStateMutation {
    pub update_id: String,
    pub base_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_task_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upsert_tasks: Vec<TaskStateTask>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delete_task_ids: Vec<String>,
}

/// History session metadata; `id` must be a 36-character UUID and
/// `retention_days` must be 14 or 30.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySession {
    pub id: String,
    pub number: u64,
    #[serde(default)]
    pub resume: bool,
    pub retention_days: u32,
    #[serde(default)]
    pub remaining_items: u64,
    #[serde(default)]
    pub last_item_sequence: u64,
}

impl HistorySession {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if !is_canonical_uuid(&self.id) {
            return Err(ProtocolError::InvalidHistorySession(format!(
                "history session id {:?} is not a 36-character UUID",
                self.id
            )));
        }
        if !matches!(self.retention_days, 14 | 30) {
            return Err(ProtocolError::InvalidRetention(self.retention_days));
        }
        Ok(())
    }
}

/// True when `value` is a canonical hyphenated 36-character UUID.
#[must_use]
pub fn is_canonical_uuid(value: &str) -> bool {
    if value.len() != 36 {
        return false;
    }
    let bytes = value.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        let is_hyphen_position = matches!(index, 8 | 13 | 18 | 23);
        if is_hyphen_position {
            if *byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    Uuid::parse_str(value).is_ok()
}

/// One persisted history item record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryItemRecord {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub created: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}

/// Validates the official history item address shape
/// `^session[1-9][0-9]{0,18}/window(0|[1-9][0-9]{0,18})/item[0-9]{6}$`.
#[must_use]
pub fn is_valid_history_item_ref(reference: &str) -> bool {
    let Some(rest) = reference.strip_prefix("session") else {
        return false;
    };
    let Some((session_digits, rest)) = rest.split_once("/window") else {
        return false;
    };
    if !valid_canonical_decimal(session_digits) {
        return false;
    }
    let Some((window_digits, item_part)) = rest.split_once("/item") else {
        return false;
    };
    if !(window_digits == "0" || valid_canonical_decimal(window_digits)) {
        return false;
    }
    item_part.len() == 6 && item_part.bytes().all(|b| b.is_ascii_digit())
}

fn valid_canonical_decimal(value: &str) -> bool {
    if value.is_empty() || value.len() > 19 {
        return false;
    }
    let bytes = value.as_bytes();
    if !(b'1'..=b'9').contains(&bytes[0]) {
        return false;
    }
    bytes[1..].iter().all(|b| b.is_ascii_digit())
}

// ---------------------------------------------------------------------------
// Inbound event parsing (all 18 event families)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct SessionCreatedEvent {
    pub session_id: Option<String>,
    pub platform: Option<String>,
    pub capabilities: Vec<String>,
    pub keys: Vec<String>,
    pub drawing_supported: Vec<String>,
    pub sleep_mode: Option<String>,
    /// Tool names confirmed by the server in `session.created.session.tools`.
    pub tools: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionClosedEvent {
    pub reason: Option<String>,
    pub code: Option<String>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComputerCommandsEvent {
    pub batch_seq: u64,
    pub updates: Vec<CommandUpdate>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LabelUpdatedEvent {
    pub label_id: Option<String>,
    pub text: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SafetyEvent {
    pub check_id: Option<String>,
    pub action: Option<String>,
    pub title: Option<String>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SafetyFinishedEvent {
    pub check_id: Option<String>,
    pub outcome: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InspectStartedEvent {
    pub check_id: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InputNackEvent {
    pub code: Option<String>,
    pub message: Option<String>,
    pub submission_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallEvent {
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<Value>,
    pub input_video_capture_ntp_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolResultSubmitEvent {
    pub call_id: Option<String>,
    pub result: Option<Value>,
    pub status: Option<String>,
    pub output: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InputTextAppendEvent {
    pub text: String,
    pub source: Option<String>,
    pub submission_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InputAcceptedEvent {
    pub submission_id: Option<String>,
    pub text: Option<String>,
    pub client_event_id: Option<String>,
    pub delivery: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkydiveErrorEvent {
    pub client_event_id: Option<String>,
    pub code: Option<String>,
    pub message: Option<String>,
    pub command_id: Option<String>,
}

/// Top-level `computer.confirm.cancel` event payload (ported from `freefall/src/session.rs:95-101,911-919`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmCancelEvent {
    pub target_command_id: Option<String>,
}

/// Typed payload of every inbound `SkydiveEvents/1` event family.
#[derive(Clone, Debug, PartialEq)]
pub enum InboundEventKind {
    SessionCreated(SessionCreatedEvent),
    SessionClosed(SessionClosedEvent),
    ComputerCommands(ComputerCommandsEvent),
    ComputerCommandResults,
    ComputerConfirmCancel(ConfirmCancelEvent),
    ComputerLabelUpdated(LabelUpdatedEvent),
    ComputerSafetyStarted(SafetyEvent),
    ComputerSafetyFinished(SafetyFinishedEvent),
    ComputerInspectStarted(InspectStartedEvent),
    ComputerInputNack(InputNackEvent),
    ToolCall(ToolCallEvent),
    ToolResultSubmit(ToolResultSubmitEvent),
    InferenceTransport,
    InputTextAppend(InputTextAppendEvent),
    InputAccepted(InputAcceptedEvent),
    TelemetryReport,
    TelemetryFrame,
    MemoryHistoryRequest,
    MemoryHistoryPage,
    MemoryAttachmentRequest,
    MemoryAttachmentChunk,
    MemoryAttachmentUnavailable,
    MemoryUpdate,
    MemoryUpdateChunk,
    AnnotationsClear,
    AudioClear,
    Error(SkydiveErrorEvent),
    /// Unknown or future server event type, safely ignored instead of terminating the session.
    Unknown(String),
}

/// Parsed inbound event with its raw JSON retained for handlers that need extra fields.
#[derive(Clone, Debug, PartialEq)]
pub struct InboundEvent {
    pub event_type: String,
    pub event_id: Option<String>,
    pub raw: Value,
    pub kind: InboundEventKind,
}

fn opt_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Preserves exact raw characters without trimming (prevents `"call_1"` and
/// `"call_1 "` from colliding) while still rejecting empty/whitespace-only values.
fn raw_non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.trim().is_empty())
        .map(str::to_owned)
}

fn field_str(raw: &Value, key: &str) -> Option<String> {
    opt_str(raw.get(key))
}

fn extract_tool_names(value: Option<&Value>) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(name) = raw_non_empty_str(Some(item)) {
            out.push(name);
        } else if let Some(obj) = item.as_object() {
            if let Some(name) = raw_non_empty_str(obj.get("name")) {
                out.push(name);
            } else if let Some(name) = obj
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| raw_non_empty_str(f.get("name")))
            {
                out.push(name);
            }
        }
    }
    out
}

fn str_array(value: Option<&Value>) -> Vec<String> {
    extract_str_list(value)
}

/// Returns the canonical trimmed Skydive event `type` string shared by both
/// inbound protocol parsing and trace redaction/projection.
#[must_use]
pub fn canonical_event_type(value: &Value) -> Option<&str> {
    value
        .as_object()?
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Parses and validates one inbound data-channel message.
///
/// Rejects messages above 65,536 bytes, invalid JSON, and any object that does
/// not carry a recognized v1 `type`.
pub fn parse_inbound_event(raw: &str) -> Result<InboundEvent, ProtocolError> {
    if raw.len() > MAX_EVENT_BYTES {
        return Err(ProtocolError::EventTooLarge { len: raw.len() });
    }
    let value: Value =
        serde_json::from_str(raw).map_err(|err| ProtocolError::InvalidJson(err.to_string()))?;
    let Some(obj) = value.as_object() else {
        return Err(ProtocolError::InvalidProtocol(
            "Skydive event must be a JSON object.".to_owned(),
        ));
    };
    let event_type = canonical_event_type(&value)
        .ok_or_else(|| {
            ProtocolError::InvalidProtocol("Skydive event is missing a type.".to_owned())
        })?
        .to_owned();
    let event_id = field_str(&value, "event_id");
    let kind = match event_type.as_str() {
        "session.created" => {
            let session = value.get("session").unwrap_or(&Value::Null);
            let computer = session.get("computer").unwrap_or(&Value::Null);
            InboundEventKind::SessionCreated(SessionCreatedEvent {
                session_id: opt_str(session.get("id")),
                platform: opt_str(computer.get("platform")),
                capabilities: str_array(computer.get("capabilities")),
                keys: str_array(computer.get("keyboard").and_then(|k| k.get("keys"))),
                drawing_supported: str_array(computer.get("drawing").and_then(|d| d.get("supported"))),
                sleep_mode: opt_str(computer.get("timing").and_then(|t| t.get("sleep_mode"))),
                tools: extract_tool_names(session.get("tools")),
            })
        }
        "session.closed" | "closed" => InboundEventKind::SessionClosed(SessionClosedEvent {
            reason: field_str(&value, "reason"),
            code: field_str(&value, "code"),
            message: field_str(&value, "message"),
        }),
        "computer.commands" => {
            let batch_seq = value.get("batch_seq").and_then(Value::as_u64).unwrap_or(0);
            let updates = obj
                .get("updates")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|update| CommandUpdate {
                            op: update
                                .get("op")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            command_id: opt_str(update.get("command_id")),
                            id: opt_str(update.get("id")),
                            command: update.get("command").cloned(),
                            field: opt_str(update.get("field")),
                            append: update.get("append").and_then(Value::as_str).map(str::to_owned),
                        })
                        .collect()
                })
                .unwrap_or_default();
            InboundEventKind::ComputerCommands(ComputerCommandsEvent { batch_seq, updates })
        }
        "computer.command.results" => InboundEventKind::ComputerCommandResults,
        "computer.confirm.cancel" => InboundEventKind::ComputerConfirmCancel(ConfirmCancelEvent {
            target_command_id: confirm_cancel_target(&value),
        }),
        "computer.label.updated" => InboundEventKind::ComputerLabelUpdated(LabelUpdatedEvent {
            label_id: field_str(&value, "label_id"),
            text: field_str(&value, "title")
                .or_else(|| field_str(&value, "text"))
                .or_else(|| field_str(&value, "label")),
        }),
        "computer.safety.started" => InboundEventKind::ComputerSafetyStarted(SafetyEvent {
            check_id: field_str(&value, "check_id"),
            action: field_str(&value, "action"),
            title: field_str(&value, "title"),
            message: field_str(&value, "message"),
        }),
        "computer.safety.finished" => {
            InboundEventKind::ComputerSafetyFinished(SafetyFinishedEvent {
                check_id: field_str(&value, "check_id"),
                outcome: field_str(&value, "outcome"),
                reason: field_str(&value, "reason")
                    .or_else(|| field_str(&value, "explanation")),
            })
        }
        "computer.inspect.started" => InboundEventKind::ComputerInspectStarted(InspectStartedEvent {
            check_id: field_str(&value, "check_id"),
            reason: field_str(&value, "reason"),
        }),
        "computer.input.nack" => InboundEventKind::ComputerInputNack(InputNackEvent {
            code: field_str(&value, "code"),
            message: field_str(&value, "message"),
            submission_id: field_str(&value, "submission_id"),
        }),
        "tool.call" => InboundEventKind::ToolCall(ToolCallEvent {
            call_id: raw_non_empty_str(value.get("call_id")),
            name: raw_non_empty_str(value.get("name")),
            arguments: value.get("arguments").cloned(),
            input_video_capture_ntp_ms: value
                .get("input_video_capture_ntp_ms")
                .and_then(Value::as_i64),
        }),
        "tool.result.submit" => InboundEventKind::ToolResultSubmit(ToolResultSubmitEvent {
            call_id: raw_non_empty_str(value.get("call_id")),
            result: value.get("result").cloned(),
            status: field_str(&value, "status"),
            output: value.get("output").and_then(Value::as_str).map(str::to_owned),
        }),
        "inference_transport" => InboundEventKind::InferenceTransport,
        "input.text.append" => InboundEventKind::InputTextAppend(InputTextAppendEvent {
            text: field_str(&value, "text").unwrap_or_default(),
            source: field_str(&value, "source"),
            submission_id: field_str(&value, "submission_id"),
        }),
        "input.accepted" => InboundEventKind::InputAccepted(InputAcceptedEvent {
            submission_id: field_str(&value, "submission_id"),
            text: field_str(&value, "text"),
            client_event_id: raw_non_empty_str(value.get("client_event_id")),
            delivery: field_str(&value, "delivery"),
        }),
        "telemetry.report" => InboundEventKind::TelemetryReport,
        "telemetry.frame" => InboundEventKind::TelemetryFrame,
        "memory.history.request" => InboundEventKind::MemoryHistoryRequest,
        "memory.history.page" => InboundEventKind::MemoryHistoryPage,
        "memory.attachment.request" => InboundEventKind::MemoryAttachmentRequest,
        "memory.attachment.chunk" => InboundEventKind::MemoryAttachmentChunk,
        "memory.attachment.unavailable" => InboundEventKind::MemoryAttachmentUnavailable,
        "memoryUpdate" | "memory.update" => InboundEventKind::MemoryUpdate,
        "memoryUpdateChunk" | "memory.update.chunk" => InboundEventKind::MemoryUpdateChunk,
        "annotations.clear" | "clearAnnotations" => InboundEventKind::AnnotationsClear,
        "audio_clear" => InboundEventKind::AudioClear,
        "error" => InboundEventKind::Error(SkydiveErrorEvent {
            client_event_id: raw_non_empty_str(value.get("client_event_id"))
                .or_else(|| raw_non_empty_str(value.pointer("/error/client_event_id"))),
            code: field_str(&value, "code")
                .or_else(|| value.get("error").and_then(|e| opt_str(e.get("code")))),
            message: field_str(&value, "message")
                .or_else(|| value.get("error").and_then(|e| opt_str(e.get("message")))),
            command_id: field_str(&value, "command_id"),
        }),
        // Ported from `freefall/src/session.rs:841-843,970` (MIT): safely ignore
        // unknown inbound server events instead of killing the live session.
        other => InboundEventKind::Unknown(other.to_owned()),
    };
    Ok(InboundEvent {
        event_type,
        event_id,
        raw: value,
        kind,
    })
}

/// Extracts the target confirmation command/check id from a `computer.confirm.cancel`
/// event or command (ported from `freefall/src/session.rs:95-101`).
#[must_use]
pub fn confirm_cancel_target(cmd: &Value) -> Option<String> {
    let body = cmd.get("body").and_then(Value::as_object);
    [
        "target_command_id",
        "confirm_id",
        "check_id",
        "checkId",
        "command_id",
    ]
    .iter()
    .find_map(|key| {
        opt_str(cmd.get(*key)).or_else(|| body.and_then(|obj| opt_str(obj.get(*key))))
    })
}

/// Fails hard when a `session.created` event does not carry the exact session
/// id returned by the P1 WebRTC answer.
pub fn verify_session_created(
    expected_session_id: &str,
    created_event: &InboundEvent,
) -> Result<(), ProtocolError> {
    let expected = expected_session_id.trim();
    let InboundEventKind::SessionCreated(created) = &created_event.kind else {
        return Err(ProtocolError::InvalidProtocol(format!(
            "expected session.created but received {}",
            created_event.event_type
        )));
    };
    let actual = created.session_id.as_deref().unwrap_or("").trim();
    if expected.is_empty() || actual != expected {
        return Err(ProtocolError::SessionIdMismatch {
            expected: expected.to_owned(),
            actual: if actual.is_empty() {
                "<missing>".to_owned()
            } else {
                actual.to_owned()
            },
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Bootstrap payload builder
// ---------------------------------------------------------------------------

/// Reasoning effort values accepted by `computer.reasoning_effort`
/// (`LINUX_HARNESS_SPEC.md:132`: 9 discrete levels from `none` to `max`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReasoningEffort {
    None,
    Xlow,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    TwoXhigh,
    ThreeXhigh,
    Max,
}

impl ReasoningEffort {
    /// All 9 canonical effort levels in strictly ascending order.
    pub const ALL: [Self; 9] = [
        Self::None,
        Self::Xlow,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::TwoXhigh,
        Self::ThreeXhigh,
        Self::Max,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Xlow => "xlow",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::TwoXhigh => "2xhigh",
            Self::ThreeXhigh => "3xhigh",
            Self::Max => "max",
        }
    }

    /// Parses a canonical 9-level effort name, keeping backwards compatibility
    /// with legacy `"minimal"` configs by mapping `"minimal"` -> [`Self::Xlow`].
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "xlow" | "minimal" => Some(Self::Xlow),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "2xhigh" => Some(Self::TwoXhigh),
            "3xhigh" => Some(Self::ThreeXhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

/// Default platform identifier for `computer.platform`.
#[must_use]
pub fn default_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unknown"
    }
}

/// Full `SkydiveAppBootstrap` request body builder for `POST /realtime/sd`.
#[derive(Clone, Debug)]
pub struct SkydiveAppBootstrap {
    pub model: String,
    pub messages: Vec<String>,
    pub submission_id: Option<String>,
    pub context: Option<String>,
    pub reasoning_effort: String,
    pub elapsed_credit: bool,
    pub platform: String,
    pub inspect: bool,
    pub previews: bool,
    pub canvases: bool,
    pub ink: bool,
    pub symbolic_hotkeys: Vec<String>,
    pub command_extensions: Vec<String>,
    pub drawing_supported: Option<Vec<String>>,
    pub dot_id: Option<String>,
    pub frame_telemetry: bool,
    pub history: Option<HistorySession>,
    pub state_snapshot: Option<TaskStateSnapshot>,
    pub state_checkpoint: Option<TaskStateCheckpoint>,
    pub reserving: Option<bool>,
    pub tools: Vec<Value>,
    pub offer_sdp: String,
    pub instant_connect: bool,
}

impl SkydiveAppBootstrap {
    #[must_use]
    pub fn new(model: impl Into<String>, offer_sdp: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            messages: Vec::new(),
            submission_id: None,
            context: None,
            reasoning_effort: ReasoningEffort::default().as_str().to_owned(),
            elapsed_credit: true,
            platform: default_platform().to_owned(),
            inspect: true,
            previews: true,
            canvases: true,
            ink: true,
            symbolic_hotkeys: Vec::new(),
            command_extensions: vec!["confirm".to_owned(), "hangup".to_owned()],
            drawing_supported: None,
            dot_id: None,
            frame_telemetry: true,
            history: None,
            state_snapshot: None,
            state_checkpoint: None,
            reserving: None,
            tools: Vec::new(),
            offer_sdp: offer_sdp.into(),
            instant_connect: true,
        }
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
    pub fn with_message(mut self, text: impl Into<String>) -> Self {
        self.messages.push(text.into());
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
    pub fn with_elapsed_credit(mut self, elapsed_credit: bool) -> Self {
        self.elapsed_credit = elapsed_credit;
        self
    }

    #[must_use]
    pub fn with_platform(mut self, platform: impl Into<String>) -> Self {
        self.platform = platform.into();
        self
    }

    #[must_use]
    pub fn with_previews(mut self, previews: bool) -> Self {
        self.previews = previews;
        self
    }

    #[must_use]
    pub fn with_canvases(mut self, canvases: bool) -> Self {
        self.canvases = canvases;
        self
    }

    #[must_use]
    pub fn with_ink(mut self, ink: bool) -> Self {
        self.ink = ink;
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
    pub fn with_drawing_supported(mut self, supported: Vec<String>) -> Self {
        self.drawing_supported = Some(supported);
        self
    }

    #[must_use]
    pub fn with_dot_id(mut self, dot_id: impl Into<String>) -> Self {
        self.dot_id = Some(dot_id.into());
        self
    }

    #[must_use]
    pub fn with_frame_telemetry(mut self, enabled: bool) -> Self {
        self.frame_telemetry = enabled;
        self
    }

    #[must_use]
    pub fn with_history(mut self, history: HistorySession) -> Self {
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
    pub fn with_instant_connect(mut self, instant_connect: bool) -> Self {
        self.instant_connect = instant_connect;
        self
    }

    #[must_use]
    pub fn with_tools(mut self, tools: Vec<Value>) -> Self {
        self.tools = tools;
        self
    }

    /// Computes `computer.drawing.supported` from capability flags.
    #[must_use]
    pub fn resolved_drawing_supported(&self) -> Vec<String> {
        if let Some(explicit) = &self.drawing_supported {
            return explicit.clone();
        }
        let mut supported = Vec::new();
        if self.canvases {
            supported.push("canvas".to_owned());
            supported.push("canvas.list".to_owned());
        }
        if self.ink {
            supported.push("ink".to_owned());
            supported.push("annotations.clear".to_owned());
        }
        if self.ink || self.canvases {
            supported.extend(DRAWING_SHAPE_COMMANDS.iter().map(|s| (*s).to_owned()));
        }
        supported
    }

    fn build_input(&self, write_submission_inside: bool) -> Value {
        let messages: Vec<Value> = self
            .messages
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let mut msg = Map::new();
                msg.insert("type".to_owned(), json!("message"));
                msg.insert("role".to_owned(), json!("user"));
                msg.insert(
                    "content".to_owned(),
                    json!([{ "type": "input_text", "text": text }]),
                );
                if write_submission_inside
                    && index + 1 == self.messages.len()
                    && let Some(submission_id) = &self.submission_id
                {
                    msg.insert("submission_id".to_owned(), json!(submission_id));
                }
                Value::Object(msg)
            })
            .collect();
        Value::Array(messages)
    }

    /// Builds the `session` object, enforcing every documented size and
    /// consistency constraint.
    pub fn build_session_json(&self) -> Result<Value, ProtocolError> {
        if self.model.trim().is_empty() {
            return Err(ProtocolError::InvalidProtocol(
                "Skydive session.model is required.".to_owned(),
            ));
        }
        if self.reasoning_effort.trim().is_empty() {
            return Err(ProtocolError::InvalidProtocol(
                "Skydive computer.reasoning_effort is required.".to_owned(),
            ));
        }
        if let Some(context) = &self.context {
            if context.len() > MAX_CONTEXT_BYTES {
                return Err(ProtocolError::ContextTooLarge {
                    len: context.len(),
                });
            }
        }
        if let Some(history) = &self.history {
            history.validate()?;
        }
        if self.state_snapshot.is_some() && self.state_checkpoint.is_some() {
            return Err(ProtocolError::ExclusiveState);
        }
        if let Some(snapshot) = &self.state_snapshot {
            let bytes = serde_json::to_vec(snapshot)
                .map_err(|err| ProtocolError::Serialize(err.to_string()))?;
            if bytes.len() > MAX_SNAPSHOT_BYTES {
                return Err(ProtocolError::SnapshotTooLarge { len: bytes.len() });
            }
        }

        let mut computer = Map::new();
        computer.insert("platform".to_owned(), json!(self.platform));
        computer.insert("inspect".to_owned(), json!(self.inspect));
        let normalized_effort = ReasoningEffort::parse(&self.reasoning_effort)
            .map(ReasoningEffort::as_str)
            .unwrap_or_else(|| self.reasoning_effort.trim());
        computer.insert("reasoning_effort".to_owned(), json!(normalized_effort));
        computer.insert("command_extensions".to_owned(), json!(self.command_extensions));
        let previews: Vec<String> = if self.previews {
            vec!["label_text".to_owned()]
        } else {
            Vec::new()
        };
        computer.insert("previews".to_owned(), json!(previews));
        computer.insert(
            "keyboard".to_owned(),
            json!({
                "keys": platform_keys(&self.platform),
                "symbolic_hotkeys": self.symbolic_hotkeys,
            }),
        );
        computer.insert(
            "drawing".to_owned(),
            json!({ "supported": self.resolved_drawing_supported() }),
        );
        computer.insert(
            "timing".to_owned(),
            json!({
                "sleep_mode": if self.elapsed_credit { "elapsed_credit" } else { "relative" },
                "client_monotonic": true,
                "client_action_freshness": true,
            }),
        );

        let mut session = Map::new();
        session.insert("type".to_owned(), json!("skydive"));
        session.insert("model".to_owned(), json!(self.model));
        session.insert("frame_telemetry".to_owned(), json!(self.frame_telemetry));
        let inline_submission = !self.messages.is_empty() && self.submission_id.is_some();
        session.insert("input".to_owned(), self.build_input(inline_submission));
        if let Some(submission_id) = &self.submission_id {
            if self.messages.is_empty() {
                session.insert("submission_id".to_owned(), json!(submission_id));
            }
        }
        if let Some(context) = &self.context {
            session.insert("context".to_owned(), json!(context));
        }
        if let Some(dot_id) = &self.dot_id {
            session.insert("dot_id".to_owned(), json!(dot_id));
        }
        if let Some(history) = &self.history {
            session.insert("history".to_owned(), json!(history));
        }
        if let Some(snapshot) = &self.state_snapshot {
            session.insert("state_snapshot".to_owned(), json!(snapshot));
        }
        if let Some(checkpoint) = &self.state_checkpoint {
            session.insert("state_checkpoint".to_owned(), json!(checkpoint));
        }
        if let Some(reserving) = self.reserving {
            session.insert("reserving".to_owned(), json!(reserving));
        }
        if !self.tools.is_empty() {
            if self.tools.len() > MAX_SKYDIVE_SESSION_TOOLS {
                return Err(ProtocolError::InvalidProtocol(format!(
                    "session.tools contains {} tools, exceeding the Skydive v1 wire limit of {MAX_SKYDIVE_SESSION_TOOLS}.",
                    self.tools.len()
                )));
            }
            let mut seen_tool_names = HashSet::with_capacity(self.tools.len());
            for tool in &self.tools {
                let name = super::tools::validate_projected_wire_tool(tool)
                    .map_err(ProtocolError::InvalidProtocol)?;
                if !seen_tool_names.insert(name.clone()) {
                    return Err(ProtocolError::InvalidProtocol(format!(
                        "Duplicate tool name {name:?} in session.tools."
                    )));
                }
            }
            session.insert("tools".to_owned(), Value::Array(self.tools.clone()));
        }
        session.insert("computer".to_owned(), Value::Object(computer));

        let value = Value::Object(session);
        let serialized =
            serde_json::to_vec(&value).map_err(|err| ProtocolError::Serialize(err.to_string()))?;
        if serialized.len() > MAX_SESSION_BYTES {
            return Err(ProtocolError::SessionTooLarge {
                len: serialized.len(),
            });
        }
        Ok(value)
    }

    /// Builds the complete `{"session":..., "transport":...}` request body.
    pub fn build_json(&self) -> Result<Value, ProtocolError> {
        if self.offer_sdp.trim().is_empty() {
            return Err(ProtocolError::InvalidProtocol(
                "Skydive transport.sdp is required.".to_owned(),
            ));
        }
        let session = self.build_session_json()?;
        let mut transport = Map::new();
        transport.insert("type".to_owned(), json!("webrtc"));
        transport.insert("dcid".to_owned(), json!(0));
        transport.insert("sdp".to_owned(), json!(self.offer_sdp));
        if self.instant_connect {
            transport.insert("instant_connect".to_owned(), json!(true));
        }
        Ok(json!({
            "session": session,
            "transport": Value::Object(transport),
        }))
    }

    /// Serializes the complete offer request body, enforcing the 10 MiB offer limit.
    pub fn build_request_bytes(&self) -> Result<Vec<u8>, ProtocolError> {
        let value = self.build_json()?;
        let bytes =
            serde_json::to_vec(&value).map_err(|err| ProtocolError::Serialize(err.to_string()))?;
        if bytes.len() > MAX_OFFER_BYTES {
            return Err(ProtocolError::OfferTooLarge { len: bytes.len() });
        }
        Ok(bytes)
    }

    /// Serializes the offer request body to a JSON string.
    pub fn to_request_json(&self) -> Result<String, ProtocolError> {
        let bytes = self.build_request_bytes()?;
        String::from_utf8(bytes).map_err(|err| ProtocolError::Serialize(err.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_modifier_projection_normalizes_to_wire_enum_for_confirmed_families() {
        use crate::skydive::{InboundAction, InboundProtocolEngine};

        let held = [
            "RCtrl", "ctrl", "AltGr", "option", "ShiftLeft", "RWin", "cmd", "fn", "a",
        ]
        .map(str::to_owned);
        for (platform, keys, expected) in [
            ("macos", json!([]), json!(["ctrl", "option", "shift", "cmd", "fn"])),
            ("windows", Value::Null, json!(["ctrl", "option", "shift", "cmd"])),
            ("windows", json!(["alt", "ctrl", "shift", "win"]), json!(["ctrl", "option", "shift", "cmd"])),
            ("macos", json!(["win", "alt", "a"]), json!(["option", "cmd"])),
            ("windows", json!(["cmd", "opt"]), json!(["option", "cmd"])),
            ("macos", json!(["win", "cmd", "fn"]), json!(["cmd", "fn"])),
            ("windows", json!(["a", "tab"]), json!([])),
        ] {
            let raw = json!({
                "type": "session.created",
                "session": {"computer": {"platform": platform, "keyboard": {"keys": keys}}}
            });
            let event = parse_inbound_event(&raw.to_string()).unwrap();
            let mut engine = InboundProtocolEngine::new(ExecutionEpoch(1));
            let InboundAction::KeyboardModifiers(names) = engine.ingest_event(&event, None, None)
            else {
                panic!("expected negotiated keyboard");
            };
            assert_eq!(json!(names.project(&held)), expected);
        }
    }

    #[test]
    fn command_results_wire_never_emits_rejected_alt_win_or_bare_skipped() {
        let results = vec![
            CommandResult::failed("cmd_1", "invalid_coordinates"),
            CommandResult::skipped("cmd_2", "prior_command_failed"),
            CommandResult::interrupted("cmd_3", "interrupted"),
        ];
        let raw = build_command_results_json(
            &results,
            &["Ctrl".into(), "Alt".into(), "Win".into(), "Shift".into()],
        );
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            parsed["held_modifiers"],
            json!(["ctrl", "option", "cmd", "shift"]),
            "wire held_modifiers must normalize Windows alt/win to option/cmd"
        );
        let items = parsed["results"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["status"], "failed");
        assert_eq!(items[0]["code"], "invalid_coordinates");
        assert_eq!(items[1]["status"], "failed");
        assert_eq!(items[1]["code"], "prior_command_failed");
        assert_eq!(items[2]["status"], "failed");
        assert_eq!(items[2]["code"], "interrupted");
    }

    #[test]
    fn command_kind_catalog_has_33_unique_variants() {
        assert_eq!(CommandKind::ALL.len(), 33);
        let unique: HashSet<CommandKind> = CommandKind::ALL.into_iter().collect();
        assert_eq!(unique.len(), 33);
        for kind in CommandKind::ALL {
            assert_eq!(CommandKind::parse(kind.as_str()), Some(kind));
        }
    }

    #[test]
    fn wire_aliases_map_to_canonical_kinds() {
        let cases = [
            ("computer.click", CommandKind::Click),
            ("double_click", CommandKind::Click),
            ("right_click", CommandKind::Click),
            ("middle_click", CommandKind::Click),
            ("confirm.cancel", CommandKind::CancelConfirmation),
            ("cancelConfirmation", CommandKind::CancelConfirmation),
            ("canvas.list", CommandKind::CanvasList),
            ("canvasList", CommandKind::CanvasList),
            ("annotations.clear", CommandKind::ClearAnnotations),
            ("clearAnnotations", CommandKind::ClearAnnotations),
            ("task.activate", CommandKind::Activate),
            ("activate", CommandKind::Activate),
            ("task.dismiss", CommandKind::Dismiss),
            ("dismiss", CommandKind::Dismiss),
            ("task.finish", CommandKind::Finish),
            ("finish", CommandKind::Finish),
            ("type", CommandKind::Text),
            ("text", CommandKind::Text),
            ("key", CommandKind::Press),
            ("press", CommandKind::Press),
            ("keys", CommandKind::Hotkey),
            ("hotkey", CommandKind::Hotkey),
        ];
        for (raw, expected) in cases {
            assert_eq!(CommandKind::parse(raw), Some(expected), "alias {raw}");
        }
    }

    #[test]
    fn accumulator_fences_drafts_across_emergency_stop_and_epochs() {
        let mut acc = CommandAccumulator::new();
        assert_eq!(acc.epoch(), ExecutionEpoch(1));
        acc.set_source_frame_id(Some(42));
        let begin = json!({
            "batch_seq": 0,
            "updates": [
                {"op": "begin", "id": "draft_stop", "command": {"type": "click", "x": 1, "y": 2}},
                {"op": "begin", "id": "draft_frame", "command": {"type": "text", "text": "hi"}}
            ]
        });
        assert!(acc.ingest(&begin).is_empty());
        acc.emergency_stop();
        acc.reset_for_epoch(ExecutionEpoch(2));
        assert!(acc.is_cancelled("draft_stop"));
        assert!(acc.is_cancelled("draft_frame"));
        assert_eq!(acc.draft_count(), 0);
        // Pre-stop drafts cannot revive under the new epoch.
        let revive = json!({
            "batch_seq": 0,
            "updates": [
                {"op": "delta", "id": "draft_frame", "field": "text", "append": "!"},
                {"op": "ready", "id": "draft_frame", "command": {"type": "text", "text": "hi!"}},
                {"op": "ready", "id": "fresh", "command": {"type": "move", "x": 3, "y": 4}}
            ]
        });
        let ready = acc.ingest(&revive);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].command_id, "fresh");
        assert_eq!(ready[0].origin_epoch, ExecutionEpoch(2));
        assert_eq!(ready[0].source_frame_id, None);
        assert_eq!(ready[0].batch_seq, 0);
        acc.set_source_frame_id(Some(77));
        let with_frame = json!({
            "batch_seq": 3,
            "updates": [{"op": "ready", "id": "framed", "command": {"type": "move", "x": 1, "y": 1}}]
        });
        let ready = acc.ingest(&with_frame);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].source_frame_id, Some(77));
        assert_eq!(ready[0].batch_seq, 3);
    }

    #[test]
    fn accumulator_never_executes_drafts_or_resurrects_cancelled() {
        let mut acc = CommandAccumulator::new();
        let begin = json!({
            "batch_seq": 1,
            "updates": [
                {"op": "begin", "id": "c1", "command": {"type": "text", "text": "SKY-"}},
                {"op": "begin", "command_id": "c2", "command": {"type": "click", "x": 1, "y": 2}}
            ]
        });
        assert!(acc.ingest(&begin).is_empty());
        let delta = json!({
            "batch_seq": 1,
            "updates": [
                {"op": "delta", "id": "c1", "field": "text", "append": "3628"},
                {"op": "cancelled", "id": "c2"}
            ]
        });
        assert!(acc.ingest(&delta).is_empty());
        assert!(acc.is_cancelled("c2"));
        let ready = json!({
            "batch_seq": 1,
            "updates": [
                {"op": "ready", "id": "c1"},
                {"op": "ready", "id": "c2", "command": {"type": "click"}},
                {"op": "ready", "id": "c1", "command": {"type": "text", "text": "dup"}}
            ]
        });
        let out = acc.ingest(&ready);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].command_id, "c1");
        assert_eq!(out[0].command["text"], "SKY-3628");
        assert!(acc.is_completed("c1"));
        // Late resurrection attempts are dropped.
        let late = json!({
            "updates": [
                {"op": "begin", "id": "c2", "command": {"type": "click"}},
                {"op": "delta", "id": "c2", "field": "x", "append": "9"},
                {"op": "ready", "id": "c2", "command": {"type": "click"}}
            ]
        });
        assert!(acc.ingest(&late).is_empty());
    }

    #[test]
    fn coordinate_tokens_keep_axis_for_plus_zero() {
        assert_eq!(resolve_axis_token("300", 120), Some(300));
        assert_eq!(resolve_axis_token("+0", 120), Some(120));
        assert_eq!(resolve_axis_token("+15", 120), Some(135));
        assert_eq!(resolve_axis_token("-20", 120), Some(100));
        assert_eq!(resolve_axis_token("300,+0", 120), None);
        assert_eq!(
            parse_point(&json!("300,+0")),
            Some((300, 0))
        );
        assert_eq!(resolve_coord(Some(&json!({"relative": 0})), 77), 77);
        assert_eq!(resolve_coord(Some(&json!({"absolute": 42.6})), 77), 43);
        assert_eq!(resolve_coord(Some(&json!({"relative": -5})), 77), 72);
    }

    #[test]
    fn history_refs_match_official_regex() {
        assert!(is_valid_history_item_ref("session1/window0/item000001"));
        assert!(is_valid_history_item_ref("session42/window7/item000123"));
        assert!(!is_valid_history_item_ref("session0/window0/item000001"));
        assert!(!is_valid_history_item_ref("session1/window01/item000001"));
        assert!(!is_valid_history_item_ref("session1/window0/item00001"));
        assert!(!is_valid_history_item_ref("session1/window0/item000001x"));
    }

    #[test]
    fn reasoning_effort_covers_all_9_levels_and_legacy_minimal_alias() {
        let expected = [
            "none", "xlow", "low", "medium", "high", "xhigh", "2xhigh", "3xhigh", "max",
        ];
        assert_eq!(ReasoningEffort::ALL.len(), 9);
        for (variant, wire) in ReasoningEffort::ALL.iter().zip(expected.iter()) {
            assert_eq!(variant.as_str(), *wire);
            assert_eq!(ReasoningEffort::parse(wire), Some(*variant));
            let session = SkydiveAppBootstrap::new("sd-fast", "v=0\r\n")
                .with_reasoning_effort(*wire)
                .build_session_json()
                .expect("bootstrap session");
            assert_eq!(session["computer"]["reasoning_effort"], *wire);
        }
        assert_eq!(ReasoningEffort::parse("minimal"), Some(ReasoningEffort::Xlow));
        assert_eq!(ReasoningEffort::parse("MINIMAL"), Some(ReasoningEffort::Xlow));
        assert_eq!(ReasoningEffort::parse("3XHIGH"), Some(ReasoningEffort::ThreeXhigh));
        assert_eq!(ReasoningEffort::parse("bogus"), None);

        // Legacy "minimal" normalizes to canonical "xlow" on the wire.
        let legacy_session = SkydiveAppBootstrap::new("sd-fast", "v=0\r\n")
            .with_reasoning_effort("minimal")
            .build_session_json()
            .expect("legacy minimal bootstrap");
        assert_eq!(legacy_session["computer"]["reasoning_effort"], "xlow");
    }

    #[test]
    fn bootstrap_enforces_max_eight_session_tools_limit() {
        let make_tools = |count: usize| -> Vec<Value> {
            (0..count)
                .map(|idx| {
                    json!({
                        "type": "function",
                        "name": format!("custom_tool_{idx}"),
                        "description": "Synthetic test tool.",
                        "parameters": { "type": "object", "properties": {} }
                    })
                })
                .collect()
        };

        let ok_session = SkydiveAppBootstrap::new("sd-fast", "v=0\r\n")
            .with_tools(make_tools(MAX_SKYDIVE_SESSION_TOOLS))
            .build_session_json()
            .expect("8 session.tools must succeed");
        assert_eq!(
            ok_session["tools"].as_array().map(Vec::len),
            Some(MAX_SKYDIVE_SESSION_TOOLS)
        );

        let err = SkydiveAppBootstrap::new("sd-fast", "v=0\r\n")
            .with_tools(make_tools(MAX_SKYDIVE_SESSION_TOOLS + 1))
            .build_session_json()
            .expect_err("9 session.tools must be rejected locally");
        match err {
            ProtocolError::InvalidProtocol(msg) => {
                assert!(
                    msg.contains("9") && msg.contains("8"),
                    "unexpected error message: {msg}"
                );
            }
            other => panic!("expected ProtocolError::InvalidProtocol, got {other:?}"),
        }
    }

    #[test]
    fn bootstrap_rejects_unsupported_root_parameter_fields_and_allows_property_descriptions() {
        // Illegal root `description` and root `additionalProperties` must both fail
        // at the public `build_session_json` / `build_request_bytes` wire exit.
        for (bad_key, bad_val) in [
            ("description", json!("Root doc forbidden by Skydive v1")),
            ("additionalProperties", json!(false)),
        ] {
            let mut params = serde_json::Map::new();
            params.insert("type".to_owned(), json!("object"));
            params.insert(
                "properties".to_owned(),
                json!({ "text": { "type": "string", "description": "Valid property doc." } }),
            );
            params.insert("required".to_owned(), json!(["text"]));
            params.insert(bad_key.to_owned(), bad_val);
            let bad_tool = json!({
                "type": "function",
                "name": "send_user_message",
                "description": "Deliver message.",
                "parameters": Value::Object(params),
            });
            let bootstrap = SkydiveAppBootstrap::new("sd-fast", "v=0\r\n")
                .with_tools(vec![bad_tool]);
            let err = bootstrap
                .build_request_bytes()
                .expect_err("unsupported root parameter field must fail before network send");
            match err {
                ProtocolError::InvalidProtocol(msg) => {
                    assert!(
                        msg.contains(bad_key),
                        "error must name unsupported key {bad_key:?}: {msg}"
                    );
                }
                other => panic!("expected ProtocolError::InvalidProtocol, got {other:?}"),
            }
        }

        // Valid tool with property-level description (and only type/properties/required at root)
        // must serialize cleanly via `build_request_bytes`.
        let valid_tool = json!({
            "type": "function",
            "name": "send_user_message",
            "description": "Deliver message.",
            "parameters": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Message body." }
                },
                "required": ["text"]
            }
        });
        let bytes = SkydiveAppBootstrap::new("sd-fast", "v=0\r\n")
            .with_tools(vec![valid_tool])
            .build_request_bytes()
            .expect("valid tool with property-level description must serialize");
        let parsed: Value = serde_json::from_slice(&bytes).expect("valid JSON");
        let root_params = parsed["session"]["tools"][0]["parameters"]
            .as_object()
            .expect("root params object");
        assert!(root_params.get("description").is_none());
        assert!(root_params.get("additionalProperties").is_none());
        assert_eq!(
            parsed["session"]["tools"][0]["parameters"]["properties"]["text"]["description"],
            "Message body."
        );
    }
}
