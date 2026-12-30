//! Routes all 33 Skydive `Command.Kind` variants to the E1 control surface,
//! the overlay canvas manager, the confirmation sink, and the task state store.
//!
//! Coordinates are resolved in logical frame pixels and mapped directly to
//! integer virtual-desktop physical pixels with [`map_frame_point_to_desktop`].
//! The dispatcher never re-encodes Win32 normalized axes; the single native
//! coordinate transform lives in E1 (`WinIO` / `src/desktop/geometry.rs`).
//! An injected [`ActionGuardSink`] sees every pointer and keyboard command before
//! E1 does, so the client's own HUD can move off the targets.
//! Desktop-action commands that carry a source frame id must reference a frame
//! actually sent in this session. Emergency stop immediately bumps
//! [`ExecutionEpoch`], latches the dispatcher, and releases held inputs in place
//! without ever moving the pointer back toward a drag origin.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use divekit_contract::{
    BatchReceipt, CoexistencePolicy, ContentRect, ContractError, CoordMapper, CoreAction,
    ExecutionEpoch, HeldInputs, MAX_BATCH_STEPS, MouseButton, NormPoint, OperationMode, Rect,
    StepOutcome, StepReceipt, Target,
};
use serde_json::{Value, json};

use super::display::DisplayStripLayout;
use super::focus::FocusPauseReason;
use super::ink::{Ink, InkError};
use super::protocol::{
    CloseReason, CommandKind, CommandResult, CommandStatus, GuardianWait, ModifierNames, MonotonicClock,
    ParsedCommand, ReadyCommand, TaskState, confirm_cancel_target, extract_str_list, new_event_id,
    parse_command, parse_point_with_current, resolve_coord,
};
use super::state_store::SkydiveStateStore;
use super::surface::{SceneMap, SurfaceDispatch, SurfaceRotation, SurfaceRouteDecision, TileId};
use crate::contracts::{E1ActionReceipt, E1ActionStatus};

/// Parses drag waypoints (`points`, `from`/`to`, or `x`/`y` relative to `cursor`)
/// strictly WITHOUT clamping to canvas bounds so pre-clamp mosaic hit-testing
/// and desktop drag execution consume the exact same coordinate grammar (AS1).
#[must_use]
pub fn parse_drag_points_unclamped(parsed: &ParsedCommand, cursor: (i32, i32)) -> Vec<(i32, i32)> {
    let mut points = Vec::new();
    if let Some(arr) = parsed.field("points").and_then(Value::as_array) {
        for entry in arr {
            if let Some(point) = parse_point_with_current(entry, cursor) {
                points.push(point);
            }
        }
    }
    if points.is_empty() {
        let has_xy = parsed.field("x").is_some() && parsed.field("y").is_some();
        let from = parsed
            .field("from")
            .and_then(|v| parse_point_with_current(v, cursor))
            .or_else(|| has_xy.then_some(cursor));
        let to = parsed
            .field("to")
            .and_then(|v| parse_point_with_current(v, cursor))
            .or_else(|| {
                has_xy.then(|| {
                    (
                        resolve_coord(parsed.field("x"), cursor.0),
                        resolve_coord(parsed.field("y"), cursor.1),
                    )
                })
            });
        if let (Some(from), Some(to)) = (from, to) {
            points.push(from);
            points.push(to);
        }
    }
    points
}

/// Returns `true` only for pointer commands that explicitly activate / focus
/// the target tile (clicks, drags, mouse button holds). Hover, move, and scroll
/// MUST NOT steal keyboard focus (M2).
#[must_use]
pub fn command_grants_surface_focus(parsed: &ParsedCommand) -> bool {
    match parsed.kind {
        CommandKind::Click | CommandKind::Drag => true,
        CommandKind::Hold => {
            let has_button = parsed
                .str_field(&["button", "mouse_button"])
                .is_some_and(|s| !s.trim().is_empty());
            let has_key = parsed.field("key").is_some() || parsed.field("keys").is_some();
            has_button || !has_key
        }
        _ => false,
    }
}

/// Number of distinct recent sent source frame ids retained for verification.
pub const SENT_FRAME_HISTORY: usize = 64;

/// Maps a point in a logical source frame (`frame_w x frame_h`) to virtual
/// desktop physical pixels (`desktop_bounds`), preserving negative-origin
/// multi-monitor offsets.
///
/// Delegates to [`CoordMapper`] so the dispatcher never duplicates the
/// canonical pixel-center coordinate transform.
#[must_use]
pub fn map_frame_point_to_desktop(
    x: i32,
    y: i32,
    frame_w: u32,
    frame_h: u32,
    desktop_bounds: Rect,
) -> (i32, i32) {
    let fallback = (desktop_bounds.x, desktop_bounds.y);
    if frame_w == 0 || frame_h == 0 || desktop_bounds.width == 0 || desktop_bounds.height == 0 {
        return fallback;
    }
    let Ok(mapper) = CoordMapper::new(desktop_bounds, desktop_bounds, (frame_w, frame_h), None)
    else {
        return fallback;
    };
    let frame_x = x.clamp(0, frame_w.saturating_sub(1) as i32);
    let frame_y = y.clamp(0, frame_h.saturating_sub(1) as i32);
    mapper
        .frame_pixel_to_physical(frame_x, frame_y)
        .unwrap_or(fallback)
}

/// Maximum absolute scroll delta accepted by the E1 scroll action on Windows.
pub const MAX_SCROLL_DY: i32 = 32_767;
/// Minimum scroll delta accepted by the E1 scroll action on Windows.
pub const MIN_SCROLL_DY: i32 = -32_768;

/// Sink that executes desktop actions through the authoritative E1 control plane.
pub trait E1ControlSink: Send {
    /// Executes one desktop action under `epoch` and returns the E1 receipt.
    fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt;

    /// Executes one desktop action under `epoch` together with the verified
    /// source frame id of the command that produced it, if any.
    ///
    /// The default forwards to [`Self::execute`] so existing sinks stay
    /// compatible; the production E1 IPC sink overrides this to propagate the
    /// authoritative source frame.
    fn execute_with_frame(
        &mut self,
        epoch: ExecutionEpoch,
        _source_frame_id: Option<u64>,
        action: CoreAction,
    ) -> E1ActionReceipt {
        self.execute(epoch, action)
    }

    /// Executes a non-empty ordered sequence of grounded actions as one batch.
    ///
    /// `Ok(BatchReceipt)` reports per-step outcomes correlated by 0-based
    /// `StepReceipt::index`. `Err(E1ActionReceipt)` reports a batch-level
    /// rejection or interruption without per-step detail.
    ///
    /// The default wraps `steps` in [`CoreAction::Batch`] and forwards to
    /// [`Self::execute_with_frame`], projecting a `Succeeded` receipt onto one
    /// `Executed` step per input action. Sinks able to report real per-step
    /// outcomes override this method.
    fn execute_batch(
        &mut self,
        epoch: ExecutionEpoch,
        source_frame_id: Option<u64>,
        steps: Vec<CoreAction>,
    ) -> Result<BatchReceipt, E1ActionReceipt> {
        let step_count = steps.len();
        let receipt =
            self.execute_with_frame(epoch, source_frame_id, CoreAction::Batch { steps });
        if receipt.status != E1ActionStatus::Succeeded {
            return Err(receipt);
        }
        let items = (0..step_count)
            .map(|index| StepReceipt {
                index,
                outcome: StepOutcome::Executed,
                receipt: None,
                code: None,
                detail: None,
            })
            .collect();
        Ok(BatchReceipt {
            source_observation_id: source_frame_id.unwrap_or(0),
            items,
            cleanup: divekit_contract::BatchCleanup::default(),
            held: HeldInputs {
                keys: receipt.held_modifiers,
                buttons: Vec::new(),
            },
        })
    }

    /// Selects the pointer motion profile executed by the next
    /// `CoreAction::Move` (including moves inside `CoreAction::Batch`).
    ///
    /// The default is a no-op so existing sinks stay source-compatible. The
    /// production E1 IPC sink overrides this to forward the profile to the
    /// desktop driver, which owns the single timed pointer travel.
    fn set_move_motion(&mut self, _motion: divekit_contract::CursorMotionPolicy) -> Result<(), String> {
        Ok(())
    }
}

/// Sink that drives the real HUD render thread for overlay draw/clear events.
pub trait OverlayRenderSink: Send + Sync {
    /// Renders `raw_command` against the updated [`Ink`] surface.
    fn apply_overlay(&mut self, ink: &Ink, raw_command: &Value) -> Result<(), String>;
    /// Renders `raw_command` anchored to the captured display's virtual desktop
    /// rectangle (`desktop_bounds`). Defaults to [`Self::apply_overlay`].
    fn apply_overlay_in_bounds(
        &mut self,
        ink: &Ink,
        raw_command: &Value,
        _desktop_bounds: Rect,
    ) -> Result<(), String> {
        self.apply_overlay(ink, raw_command)
    }
    /// Clears every rendered annotation from the HUD.
    fn clear_annotations(&mut self) -> Result<(), String>;
}

/// Guard consulted before injecting pointer or keyboard input. Returns `Err`
/// when the HUD owns focus or its occlusion dodge failed; the dispatcher then
/// refuses to deliver any input to [`E1ControlSink`].
pub trait ActionGuardSink: Send + Sync {
    /// Check a pointer action targeting `(x, y)` in desktop pixels.
    fn before_pointer_action(&mut self, x: i32, y: i32) -> Result<(), String>;
    /// Check every pointer target of one command. `queued` holds the targets of
    /// earlier commands in the same submission that have not run yet: whatever
    /// moves aside for `targets` must stay clear of those too.
    fn before_pointer_targets(
        &mut self,
        targets: &[(i32, i32)],
        _queued: &[(i32, i32)],
    ) -> Result<(), String> {
        targets
            .iter()
            .try_for_each(|&(x, y)| self.before_pointer_action(x, y))
    }
    /// Check a keyboard/text action before any key event is emitted.
    fn before_keyboard_action(&mut self) -> Result<(), String>;
}

/// Request handed to the confirmation sink for `confirm` commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmationRequest {
    /// Original Skydive `computer.commands` command id used as primary identity in `ConfirmHub`.
    pub command_id: String,
    /// Monotonic inbound `(message_seq, update_index)` ordering tuple for `ConfirmHub`.
    pub inbound_order: (u64, usize),
    pub check_id: Option<String>,
    pub title: String,
    pub message: String,
    pub ms: Option<u64>,
}

/// Typed outcome returned by a [`ConfirmationSink`].
#[derive(Clone, Debug, PartialEq)]
pub enum ConfirmationDecision {
    /// A trusted card accepted or completed without a block.
    Confirmed(Value),
    /// The user cancelled the confirmation card.
    Cancelled(Value),
    /// No trusted confirmation card is available; fail closed.
    Unavailable(String),
}

/// Native confirmation card sink for `confirm` / `cancelConfirmation`.
pub trait ConfirmationSink: Send {
    /// Shows the confirmation card and returns the user's decision.
    fn confirm(&mut self, request: ConfirmationRequest) -> ConfirmationDecision;
    /// Cancels the confirmation card and returns the resulting output.
    fn cancel(&mut self, check_id: Option<&str>) -> ConfirmationDecision;
    /// Cancels the confirmation card at the exact inbound `(message_seq, update_idx)`
    /// order so older cancellations never poison later confirmations.
    fn cancel_at(
        &mut self,
        target_id: Option<&str>,
        _inbound_order: (u64, usize),
    ) -> ConfirmationDecision {
        self.cancel(target_id)
    }
}

/// Answers every confirmation at once with `{"review":"elapsed"}`: the product
/// default, where nothing waits for approval.
#[derive(Clone, Debug, Default)]
pub struct AutoElapsedConfirmation;

impl ConfirmationSink for AutoElapsedConfirmation {
    fn confirm(&mut self, _request: ConfirmationRequest) -> ConfirmationDecision {
        ConfirmationDecision::Confirmed(json!({ "review": "elapsed" }))
    }

    fn cancel(&mut self, _check_id: Option<&str>) -> ConfirmationDecision {
        ConfirmationDecision::Cancelled(json!({ "review": "cancelled" }))
    }
}

/// Refuses every confirmation. For a user who chose to confirm each step on a
/// computer that cannot show the card.
#[derive(Clone, Debug, Default)]
pub struct FailClosedConfirmation;

impl ConfirmationSink for FailClosedConfirmation {
    fn confirm(&mut self, _request: ConfirmationRequest) -> ConfirmationDecision {
        ConfirmationDecision::Unavailable(
            "No trusted confirmation card is available; refusing to auto-confirm.".to_owned(),
        )
    }

    fn cancel(&mut self, _check_id: Option<&str>) -> ConfirmationDecision {
        ConfirmationDecision::Cancelled(json!({ "review": "cancelled" }))
    }
}

/// How `sleep` / `wait` pacing commands spend time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SleepModel {
    /// Real wall-clock sleep in short slices, interruptible by emergency stop.
    #[default]
    Real,
    /// Track requested time without blocking (deterministic offline tests).
    Virtual,
}

/// Pointer speed policy for [`CommandKind::Move`] pointer motion.
///
/// Presets follow the 63A specification
/// (`research/DEEPSEEK_TOOL_PROMPT_AND_UX_DESIGN_63A.md:274-277`):
/// logarithmic timing calibrated at 600 desktop points with our own 5200/2600
/// pts/sec rates. `Custom` rates use linear `t = d / r` with no upper
/// duration cap. The resolved [`ResolvedMoveMotion`] is forwarded once to E1
/// through [`E1ControlSink::set_move_motion`]; the dispatcher never
/// interpolates pointer samples or paces moves itself.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum CursorSpeedPolicy {
    /// Zero added latency: one `CoreAction::Move` direct to the target (default).
    #[default]
    Instant,
    /// 63A `balanced` preset: 5200.0 points/sec calibrated at 600 points.
    Balanced,
    /// 63A `careful` preset: 2600.0 points/sec calibrated at 600 points.
    Careful,
    /// Explicit rate in points/sec; `0` means unlimited (same as [`Self::Instant`]).
    Custom {
        /// Requested points per second; `0` selects direct single-step motion.
        points_per_sec: u32,
    },
}

impl CursorSpeedPolicy {
    /// Reference rate in desktop points per second calibrated at 600 points
    /// (63A spec `DEEPSEEK_TOOL_PROMPT_AND_UX_DESIGN_63A.md:274-277`).
    pub const BALANCED_POINTS_PER_SEC: f64 = 5200.0;
    /// Reference rate in desktop points per second calibrated at 600 points
    /// (63A spec `DEEPSEEK_TOOL_PROMPT_AND_UX_DESIGN_63A.md:274-277`).
    pub const CAREFUL_POINTS_PER_SEC: f64 = 2600.0;

    /// Resolves a configured cursor-speed mode name and custom rate into a policy.
    ///
    /// Accepts `"instant"` / `"fast"`, `"balanced"`, `"careful"` / `"deliberate"`,
    /// and `"custom"` case-insensitively; unknown modes fall back to `Balanced`.
    #[must_use]
    pub fn from_config(mode: &str, points_per_sec: u32) -> Self {
        match mode.trim().to_ascii_lowercase().as_str() {
            "instant" | "fast" => Self::Instant,
            "balanced" => Self::Balanced,
            "careful" | "deliberate" => Self::Careful,
            "custom" => {
                if points_per_sec == 0 {
                    Self::Instant
                } else {
                    Self::Custom { points_per_sec }
                }
            }
            _ => Self::Balanced,
        }
    }

    /// Resolves the motion profile for one move, letting an explicit finite
    /// command `speed` override the configured preset.
    ///
    /// A positive explicit speed always selects linear motion (even under
    /// [`Self::Instant`]); a non-positive explicit speed selects instant
    /// motion. Without an override, `Instant` and `Custom(0)` resolve to
    /// instant motion, `Balanced`/`Careful` to logarithmic motion, and
    /// positive `Custom` rates to linear motion.
    #[must_use]
    pub fn resolve_motion(&self, command_speed: Option<f64>) -> divekit_contract::CursorMotionPolicy {
        if let Some(speed) = command_speed.filter(|speed| speed.is_finite()) {
            return if speed > 0.0 {
                divekit_contract::CursorMotionPolicy::Linear {
                    points_per_sec: speed,
                }
            } else {
                divekit_contract::CursorMotionPolicy::Instant
            };
        }
        match self {
            Self::Instant => divekit_contract::CursorMotionPolicy::Instant,
            Self::Balanced => divekit_contract::CursorMotionPolicy::Logarithmic {
                points_per_sec: Self::BALANCED_POINTS_PER_SEC,
            },
            Self::Careful => divekit_contract::CursorMotionPolicy::Logarithmic {
                points_per_sec: Self::CAREFUL_POINTS_PER_SEC,
            },
            Self::Custom { points_per_sec } => {
                if *points_per_sec == 0 {
                    divekit_contract::CursorMotionPolicy::Instant
                } else {
                    divekit_contract::CursorMotionPolicy::Linear {
                        points_per_sec: f64::from(*points_per_sec),
                    }
                }
            }
        }
    }
}

/// Configuration for [`SkydiveDispatcher`].
#[derive(Clone, Debug)]
pub struct DispatcherConfig {
    pub frame_width: u32,
    pub frame_height: u32,
    pub desktop_bounds: Rect,
    pub sleep_model: SleepModel,
    pub elapsed_credit: bool,
    /// Optional inter-step settle (ms) inserted inside Skydive batches on held-button
    /// strokes in `SleepModel::Real` to prevent apps like Photoshop from coalescing
    /// rapid `WM_MOUSEMOVE` into `WM_LBUTTONUP`. Defaults to `0` (opt-in).
    pub stroke_settle_ms: u64,
    /// Pointer smoothing policy applied to `CommandKind::Move`.
    pub cursor_speed: CursorSpeedPolicy,
}

impl DispatcherConfig {
    #[must_use]
    pub fn new(frame_width: u32, frame_height: u32, desktop_bounds: Rect) -> Self {
        Self {
            frame_width: frame_width.max(1),
            frame_height: frame_height.max(1),
            desktop_bounds,
            sleep_model: SleepModel::Real,
            elapsed_credit: true,
            stroke_settle_ms: 0,
            cursor_speed: CursorSpeedPolicy::Instant,
        }
    }

    #[must_use]
    pub fn with_sleep_model(mut self, sleep_model: SleepModel) -> Self {
        self.sleep_model = sleep_model;
        self
    }

    #[must_use]
    pub fn with_elapsed_credit(mut self, elapsed_credit: bool) -> Self {
        self.elapsed_credit = elapsed_credit;
        self
    }

    #[must_use]
    pub fn with_stroke_settle_ms(mut self, stroke_settle_ms: u64) -> Self {
        self.stroke_settle_ms = stroke_settle_ms;
        self
    }

    #[must_use]
    pub fn with_cursor_speed(mut self, mode: &str, points_per_sec: u32) -> Self {
        self.cursor_speed = CursorSpeedPolicy::from_config(mode, points_per_sec);
        self
    }

    #[must_use]
    pub fn with_cursor_speed_policy(mut self, policy: CursorSpeedPolicy) -> Self {
        self.cursor_speed = policy;
        self
    }
}

fn button_from_name(raw: Option<&str>) -> MouseButton {
    match raw.unwrap_or("left").trim().to_ascii_lowercase().as_str() {
        "right" => MouseButton::Right,
        "middle" => MouseButton::Middle,
        _ => MouseButton::Left,
    }
}

fn receipt_to_result(command_id: &str, receipt: &E1ActionReceipt, clock: &MonotonicClock) -> CommandResult {
    match receipt.status {
        E1ActionStatus::Succeeded => {
            let mut result = CommandResult::succeeded(command_id, clock.next_ntp_ms());
            result.code = receipt.code.clone();
            // Do NOT copy internal E1 telemetry (`observation_id`/`queued_ms`/`execution_ms`)
            // into wire `CommandResult.output`: OpenAI's Skydive computer-profile schema
            // rejects unsupported result fields with `invalid_event`
            // (`freefall/docs/protocol.md:106-118`, `OpenDive/src/input/protocol.rs:148-159`).
            if let Some(detail) = &receipt.detail {
                result.message = Some(detail.clone());
            }
            result
        }
        E1ActionStatus::Failed => {
            let mut result = CommandResult::failed(
                command_id,
                receipt.code.clone().unwrap_or_else(|| "execution_failed".to_owned()),
            );
            result.detail_from_receipt(receipt);
            result
        }
        E1ActionStatus::Skipped => {
            let mut result = CommandResult::skipped(
                command_id,
                receipt.code.clone().unwrap_or_else(|| "skipped".to_owned()),
            );
            result.detail_from_receipt(receipt);
            result
        }
        E1ActionStatus::Interrupted => {
            let mut result = CommandResult::interrupted(
                command_id,
                receipt.code.clone().unwrap_or_else(|| "interrupted".to_owned()),
            );
            result.detail_from_receipt(receipt);
            result
        }
    }
}

impl CommandResult {
    fn detail_from_receipt(&mut self, receipt: &E1ActionReceipt) {
        if let Some(detail) = &receipt.detail {
            self.message = Some(detail.clone());
        }
        if let Some(output) = &receipt.output {
            self.output = Some(output.clone());
        }
    }
}

/// Any non-`Succeeded` cleanup receipt is surfaced as an explicit failure so
/// unresolved held inputs are never reported as released.
/// Returns true for Skydive pointer/keyboard commands that must pass through
/// [`SurfaceDispatch::route_command`] before desktop clamping or E1 planning.
fn is_surface_routed_kind(kind: CommandKind) -> bool {
    matches!(
        kind,
        CommandKind::Move
            | CommandKind::Click
            | CommandKind::Drag
            | CommandKind::Scroll
            | CommandKind::Press
            | CommandKind::Hotkey
            | CommandKind::Text
            | CommandKind::Hold
            | CommandKind::Release
    )
}

fn cleanup_failure_result(command_id: &str, receipt: &E1ActionReceipt) -> CommandResult {
    let code = receipt
        .code
        .clone()
        .unwrap_or_else(|| "release_failed".to_owned());
    let mut result = CommandResult::failed(command_id, code);
    result.detail_from_receipt(receipt);
    result
}

fn step_outcome_from_status(status: E1ActionStatus) -> StepOutcome {
    match status {
        E1ActionStatus::Succeeded => StepOutcome::Executed,
        E1ActionStatus::Failed => StepOutcome::Failed,
        E1ActionStatus::Skipped => StepOutcome::Skipped,
        E1ActionStatus::Interrupted => StepOutcome::Interrupted,
    }
}

/// Normalizes a sink's `BatchReceipt` onto one `StepReceipt` per submitted
/// step in input order. Missing or out-of-range entries fail closed as
/// `InFlightUnknown` so unreported steps are never mistaken for success.
fn normalize_batch_items(batch: &BatchReceipt, step_count: usize) -> Vec<StepReceipt> {
    let mut slots: Vec<Option<StepReceipt>> = vec![None; step_count];
    for item in &batch.items {
        if let Some(slot) = slots.get_mut(item.index) {
            if slot.is_none() {
                *slot = Some(item.clone());
            }
        }
    }
    slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.unwrap_or_else(|| StepReceipt {
                index,
                outcome: StepOutcome::InFlightUnknown,
                receipt: None,
                code: Some("missing_step_receipt".to_owned()),
                detail: Some("BatchReceipt did not report an outcome for this step.".to_owned()),
            })
        })
        .collect()
}

/// Synthesizes fail-closed per-step receipts when a sink rejected a batch as a
/// whole: only the first step can be attributed to the returned receipt.
fn rejected_batch_receipts(step_count: usize, receipt: &E1ActionReceipt) -> Vec<StepReceipt> {
    let mut steps = Vec::with_capacity(step_count);
    if step_count == 0 {
        return steps;
    }
    steps.push(StepReceipt {
        index: 0,
        outcome: step_outcome_from_status(receipt.status),
        receipt: None,
        code: receipt.code.clone(),
        detail: receipt.detail.clone(),
    });
    for index in 1..step_count {
        steps.push(StepReceipt {
            index,
            outcome: StepOutcome::InFlightUnknown,
            receipt: None,
            code: Some("unreported_step".to_owned()),
            detail: Some("The sink rejected the batch without per-step receipts.".to_owned()),
        });
    }
    steps
}

/// Mirrors E1's `Driver::canonical_key` / Win32 `canonical_key_name` (WIME-04) so
/// held-modifier comparisons stay consistent when E1 reports canonical names
/// (`Ctrl`/`Shift`/`Alt`/`Win` vs `RCtrl`/`RShift`/`RAlt`/`RWin`) in `BatchReceipt::held`
/// while Skydive commands arrive with lowercase or DOM-style aliases (`ctrl`, `ShiftLeft`,
/// `RightShift`, `AltGr`, etc.). Left and Right physical modifiers remain strictly distinct.
pub(super) fn canonical_held_key(key: &str) -> &str {
    match key.to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "lctrl" | "lcontrol" | "leftctrl" | "leftcontrol" | "controlleft" => {
            "Ctrl"
        }
        "rctrl" | "rcontrol" | "rightctrl" | "rightcontrol" | "controlright" => "RCtrl",
        "alt" | "lalt" | "leftalt" | "altleft" => "Alt",
        "ralt" | "rightalt" | "altright" | "altgr" => "RAlt",
        "shift" | "lshift" | "leftshift" | "shiftleft" => "Shift",
        "rshift" | "rightshift" | "shiftright" => "RShift",
        "super" | "meta" | "win" | "windows" | "lwin" | "lsuper" | "lmeta" | "leftwin"
        | "metaleft" => "Win",
        "rwin" | "rsuper" | "rmeta" | "rightwin" | "metaright" => "RWin",
        _ => key,
    }
}

fn same_held_key(a: &str, b: &str) -> bool {
    canonical_held_key(a) == canonical_held_key(b)
}

/// Dispatcher cursor and held-input ledger after all pending steps succeed.
#[derive(Clone, Debug, Default)]
struct SpeculativeState {
    cursor: (i32, i32),
    held_modifiers: Vec<String>,
    held_buttons: Vec<MouseButton>,
}

#[derive(Clone, Copy, Debug)]
struct DragEffect {
    to: (i32, i32),
    button: MouseButton,
}

/// State transition committed when a step completes (or, for drags, aborts).
#[derive(Clone, Debug, Default)]
struct StepEffect {
    cursor: Option<(i32, i32)>,
    hold_key: Option<String>,
    release_key: Option<String>,
    hold_button: Option<MouseButton>,
    release_button: Option<MouseButton>,
    drag: Option<DragEffect>,
    wait_ms: Option<u64>,
}

impl StepEffect {
    fn cursor(cursor: (i32, i32)) -> Self {
        Self {
            cursor: Some(cursor),
            ..Self::default()
        }
    }

    fn hold_key(key: String) -> Self {
        Self {
            hold_key: Some(key),
            ..Self::default()
        }
    }

    fn release_key(key: String) -> Self {
        Self {
            release_key: Some(key),
            ..Self::default()
        }
    }

    fn hold_button(button: MouseButton, cursor: (i32, i32)) -> Self {
        Self {
            cursor: Some(cursor),
            hold_button: Some(button),
            ..Self::default()
        }
    }

    fn release_button(button: MouseButton) -> Self {
        Self {
            release_button: Some(button),
            ..Self::default()
        }
    }

    fn drag(to: (i32, i32), button: MouseButton) -> Self {
        Self {
            drag: Some(DragEffect { to, button }),
            ..Self::default()
        }
    }

    fn wait_ms(ms: u64) -> Self {
        Self {
            wait_ms: Some(ms),
            ..Self::default()
        }
    }

    /// Speculatively applies this effect assuming the step succeeds.
    fn apply_to_spec(&self, spec: &mut SpeculativeState) {
        if let Some(cursor) = self.cursor {
            spec.cursor = cursor;
        }
        if let Some(key) = &self.hold_key {
            if !spec.held_modifiers.iter().any(|held| same_held_key(held, key)) {
                spec.held_modifiers.push(key.clone());
            }
        }
        if let Some(key) = &self.release_key {
            spec.held_modifiers.retain(|held| !same_held_key(held, key));
        }
        if let Some(button) = self.hold_button {
            if !spec.held_buttons.contains(&button) {
                spec.held_buttons.push(button);
            }
        }
        if let Some(button) = self.release_button {
            spec.held_buttons.retain(|held| *held != button);
        }
        if let Some(drag) = self.drag {
            spec.held_buttons.retain(|held| *held != drag.button);
            spec.cursor = drag.to;
        }
    }
}

#[derive(Clone, Debug)]
struct PlannedStep {
    action: CoreAction,
    effect: StepEffect,
}

/// One Skydive desktop command expanded into contiguous `CoreAction` steps
/// before it enters a batch segment.
#[derive(Clone, Debug)]
struct CommandDraft {
    kind: CommandKind,
    steps: Vec<PlannedStep>,
    primary_offset: usize,
    /// Desktop-pixel targets checked by [`ActionGuardSink::before_pointer_targets`].
    pointer_guard_targets: Vec<(i32, i32)>,
    keyboard_guard: bool,
}

struct DraftBuilder {
    steps: Vec<PlannedStep>,
    spec: SpeculativeState,
}

impl DraftBuilder {
    fn push(&mut self, action: CoreAction, effect: StepEffect) {
        effect.apply_to_spec(&mut self.spec);
        self.steps.push(PlannedStep { action, effect });
    }
}

/// A Skydive command mapped onto `[start, end)` of its segment's steps.
struct PlannedCommand {
    result_index: usize,
    command_id: String,
    kind: CommandKind,
    start: usize,
    end: usize,
    primary_step: usize,
}

/// Consecutive same-frame batchable desktop commands awaiting one batch submission.
struct BatchSegment {
    source_frame_id: Option<u64>,
    origin_epoch: ExecutionEpoch,
    batch_seq: u64,
    tile_binding_key: Option<String>,
    local_tile_id: Option<TileId>,
    grants_focus: bool,
    commands: Vec<PlannedCommand>,
    steps: Vec<PlannedStep>,
    pointer_targets: Vec<(i32, i32)>,
    spec: SpeculativeState,
}

#[derive(Clone, Copy, Debug)]
struct ResolvedPoint {
    frame: (i32, i32),
    desktop: (i32, i32),
    norm: NormPoint,
}

enum StripIntercept {
    LocalSwitch {
        monitor_id: String,
        cursor: (i32, i32),
        result: CommandResult,
    },
    LocalCursorMove {
        cursor: (i32, i32),
        result: CommandResult,
    },
    Rejected(CommandResult),
}

/// Skydive command dispatcher with emergency stop, held-input ledger, self-HUD
/// protection, overlay state, and task state persistence.
pub struct SkydiveDispatcher {
    frame_width: u32,
    frame_height: u32,
    /// Full physical bounds of E1's authoritative source observation (used for
    /// `NormPoint` projection so single-window ROI clicks land on the exact
    /// physical pixel inside E1's coordinate space; `B3-F1`).
    source_bounds: Rect,
    /// Physical ROI represented by the active video content area (equals
    /// `source_bounds` for full-display frames, or the target window's rect for
    /// single-window WGC frames).
    desktop_bounds: Rect,
    content_rect: Option<ContentRect>,
    local_surface_rotation: SurfaceRotation,
    strip_layout: Option<DisplayStripLayout>,
    pending_display_switches: Vec<(String, String)>,
    focus_pause_reason: Option<FocusPauseReason>,
    coexistence: CoexistencePolicy,
    sleep_model: SleepModel,
    elapsed_credit: bool,
    stroke_settle_ms: u64,
    cursor_speed: CursorSpeedPolicy,
    epoch: ExecutionEpoch,
    latched: bool,
    halted: bool,
    cancel_flag: Arc<AtomicBool>,
    cursor: (i32, i32),
    pub(super) modifier_names: ModifierNames,
    held_modifiers: Vec<String>,
    held_buttons: Vec<MouseButton>,
    ink: Ink,
    state_store: Option<Arc<Mutex<SkydiveStateStore>>>,
    guardian_waits: Vec<GuardianWait>,
    inspect_requests: usize,
    close_reason: Option<CloseReason>,
    stop_batch_seq: Option<u64>,
    batch_stopped_implicit: bool,
    active_source_frame_id: Option<u64>,
    advanced_source_frame: Option<(u64, u64)>,
    sent_frames: VecDeque<u64>,
    require_verified_source_frame: bool,
    virtual_elapsed_ms: u64,
    last_command_finished: Option<Instant>,
    clock: MonotonicClock,
    sink: Box<dyn E1ControlSink>,
    last_synced_move_motion: Option<divekit_contract::CursorMotionPolicy>,
    confirmation: Box<dyn ConfirmationSink>,
    overlay_sink: Option<Box<dyn OverlayRenderSink>>,
    action_guard: Option<Box<dyn ActionGuardSink>>,
    surface_dispatch: Option<Arc<dyn SurfaceDispatch>>,
}

impl SkydiveDispatcher {
    #[must_use]
    pub fn new(
        config: DispatcherConfig,
        sink: Box<dyn E1ControlSink>,
        confirmation: Box<dyn ConfirmationSink>,
    ) -> Self {
        Self {
            frame_width: config.frame_width.max(1),
            frame_height: config.frame_height.max(1),
            source_bounds: config.desktop_bounds,
            desktop_bounds: config.desktop_bounds,
            content_rect: None,
            local_surface_rotation: SurfaceRotation::Deg0,
            strip_layout: None,
            pending_display_switches: Vec::new(),
            focus_pause_reason: None,
            coexistence: CoexistencePolicy {
                operation_mode: OperationMode::Preferred,
                auto_yield: false,
                ..CoexistencePolicy::default()
            },
            sleep_model: config.sleep_model,
            elapsed_credit: config.elapsed_credit,
            stroke_settle_ms: config.stroke_settle_ms,
            cursor_speed: config.cursor_speed,
            epoch: ExecutionEpoch(1),
            latched: false,
            halted: false,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            cursor: (
                (config.frame_width.max(1) / 2) as i32,
                (config.frame_height.max(1) / 2) as i32,
            ),
            modifier_names: ModifierNames::default(),
            held_modifiers: Vec::new(),
            held_buttons: Vec::new(),
            ink: Ink::new(config.frame_width.max(1), config.frame_height.max(1)),
            state_store: None,
            guardian_waits: Vec::new(),
            inspect_requests: 0,
            close_reason: None,
            stop_batch_seq: None,
            batch_stopped_implicit: false,
            active_source_frame_id: None,
            advanced_source_frame: None,
            sent_frames: VecDeque::new(),
            require_verified_source_frame: false,
            virtual_elapsed_ms: 0,
            last_command_finished: None,
            clock: MonotonicClock::new(),
            sink,
            last_synced_move_motion: None,
            confirmation,
            overlay_sink: None,
            action_guard: None,
            surface_dispatch: None,
        }
    }

    /// Attaches a multi-surface mosaic dispatch port evaluated BEFORE desktop
    /// coordinate clamping or E1 planning (`SKYDIVE_UNIVERSAL_SURFACE_MAPPING_63A.md` §2.1 & §4).
    #[must_use]
    pub fn with_surface_dispatch(mut self, dispatch: Arc<dyn SurfaceDispatch>) -> Self {
        self.surface_dispatch = Some(dispatch);
        self
    }

    /// Synchronizes the latest composed [`SceneMap`] into the attached surface router.
    pub fn sync_surface_scene(&mut self, scene: Arc<SceneMap>) {
        if let Some(ref surface) = self.surface_dispatch {
            surface.sync_scene(scene);
        }
    }

    #[must_use]
    pub fn with_overlay_sink(mut self, sink: Box<dyn OverlayRenderSink>) -> Self {
        self.overlay_sink = Some(sink);
        self
    }

    #[must_use]
    pub fn with_action_guard(mut self, guard: Box<dyn ActionGuardSink>) -> Self {
        self.action_guard = Some(guard);
        self
    }

    #[must_use]
    pub fn with_state_store(mut self, store: Arc<Mutex<SkydiveStateStore>>) -> Self {
        self.state_store = Some(store);
        self
    }

    /// Attached SQLite state store, if any.
    #[must_use]
    pub fn state_store(&self) -> Option<Arc<Mutex<SkydiveStateStore>>> {
        self.state_store.as_ref().map(Arc::clone)
    }

    #[must_use]
    pub fn with_epoch(mut self, epoch: ExecutionEpoch) -> Self {
        self.epoch = epoch;
        self
    }

    #[must_use]
    pub fn with_coexistence(mut self, policy: CoexistencePolicy) -> Self {
        self.coexistence = policy;
        self
    }

    #[must_use]
    pub fn epoch(&self) -> ExecutionEpoch {
        self.epoch
    }

    #[must_use]
    pub fn is_latched(&self) -> bool {
        self.latched
    }

    /// True once `hangup` or `task.finish` halted all further command delivery.
    #[must_use]
    pub fn is_halted(&self) -> bool {
        self.halted
    }

    #[must_use]
    pub fn coexistence_policy(&self) -> CoexistencePolicy {
        self.coexistence
    }

    #[must_use]
    pub fn sleep_mode_elapsed_credit(&self) -> bool {
        self.elapsed_credit
    }

    /// Active pointer smoothing policy applied to `CommandKind::Move`.
    #[must_use]
    pub fn cursor_speed_policy(&self) -> CursorSpeedPolicy {
        self.cursor_speed
    }

    /// Shared interrupt flag set by [`Self::emergency_stop`].
    #[must_use]
    pub fn interrupt_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel_flag)
    }

    /// Updates the video frame dimensions and desktop bounds to match the actual
    /// encoded frame pushed to Skydive, clamping the tracked cursor inside the
    /// new frame geometry.
    pub fn update_frame_geometry(
        &mut self,
        frame_width: u32,
        frame_height: u32,
        desktop_bounds: Rect,
    ) {
        self.update_frame_geometry_with_mapping(
            frame_width,
            frame_height,
            desktop_bounds,
            None,
            None,
        );
    }

    /// Updates frame dimensions, physical target bounds (when ROI == E1 source),
    /// optional active content sub-rectangle, and optional thumbnail strip layout.
    pub fn update_frame_geometry_with_mapping(
        &mut self,
        frame_width: u32,
        frame_height: u32,
        desktop_bounds: Rect,
        content_rect: Option<ContentRect>,
        strip_layout: Option<DisplayStripLayout>,
    ) {
        self.update_frame_geometry_with_source(
            frame_width,
            frame_height,
            desktop_bounds,
            desktop_bounds,
            content_rect,
            strip_layout,
        );
    }

    /// Updates frame dimensions while keeping E1's observation `source_bounds`
    /// distinct from the captured window/viewport `roi_bounds` (`B3-F1`).
    pub fn update_frame_geometry_with_source(
        &mut self,
        frame_width: u32,
        frame_height: u32,
        source_bounds: Rect,
        roi_bounds: Rect,
        content_rect: Option<ContentRect>,
        strip_layout: Option<DisplayStripLayout>,
    ) {
        self.frame_width = frame_width.max(1);
        self.frame_height = frame_height.max(1);
        self.source_bounds = source_bounds;
        self.desktop_bounds = roi_bounds;
        self.content_rect = content_rect;
        self.strip_layout = strip_layout;
        self.ink.resize(self.frame_width, self.frame_height);
        self.cursor = (
            self.cursor.0.clamp(0, self.max_frame_x()),
            self.cursor.1.clamp(0, self.max_frame_y()),
        );
    }

    /// Invalidates all previously sent frame authorizations FIRST and releases any
    /// held modifiers or mouse buttons in place before a display or focus switch.
    /// Frame authorizations stay cleared even if releasing inputs returns an error.
    pub fn invalidate_frames_and_release_inputs(&mut self) -> Result<Vec<E1ActionReceipt>, String> {
        self.sent_frames.clear();
        self.advanced_source_frame = None;
        self.active_source_frame_id = None;
        self.release_held_inputs_in_place_checked()
    }

    /// Enters or exits single-app/window focus pause mode.
    ///
    /// Entering pause releases held inputs in place and invalidates prior
    /// sent frames so late commands from before focus loss never execute on
    /// the background desktop.
    pub fn set_focus_paused(&mut self, reason: Option<FocusPauseReason>) {
        if reason.is_some() && self.focus_pause_reason.is_none() {
            self.release_held_if_any();
            self.sent_frames.clear();
            self.advanced_source_frame = None;
            self.active_source_frame_id = None;
        }
        self.focus_pause_reason = reason;
    }

    /// Current focus pause reason, if desktop input is paused due to target loss.
    #[must_use]
    pub fn focus_pause_reason(&self) -> Option<&FocusPauseReason> {
        self.focus_pause_reason.as_ref()
    }

    /// Active content rectangle inside the encoded video frame, if restricted.
    #[must_use]
    pub fn content_rect(&self) -> Option<ContentRect> {
        self.content_rect
    }

    /// Active multi-display thumbnail strip layout, if `main_with_strip` is enabled.
    #[must_use]
    pub fn strip_layout(&self) -> Option<&DisplayStripLayout> {
        self.strip_layout.as_ref()
    }

    /// Drains any local display switch monitor IDs requested by clicking the
    /// multi-display thumbnail strip.
    pub fn take_pending_display_switches(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_display_switches)
            .into_iter()
            .map(|(_, monitor_id)| monitor_id)
            .collect()
    }

    /// Drains `(command_id, monitor_id)` tuples for local thumbnail strip switches
    /// so the session coordinator can atomically execute the switch and stamp the
    /// final `CommandResult` with the real outcome (`B3-F3`).
    pub fn take_pending_display_switch_requests(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.pending_display_switches)
    }

    /// Current E1 observation source bounds used for `NormPoint` projection.
    #[must_use]
    pub fn source_bounds(&self) -> Rect {
        self.source_bounds
    }

    #[must_use]
    pub fn frame_dimensions(&self) -> (u32, u32) {
        (self.frame_width, self.frame_height)
    }

    #[must_use]
    pub fn desktop_bounds(&self) -> Rect {
        self.desktop_bounds
    }

    /// Records a non-zero source frame id that was actually sent during this
    /// session. Only the most recent [`SENT_FRAME_HISTORY`] distinct ids are kept.
    pub fn register_sent_frame(&mut self, frame_id: u64) {
        self.advanced_source_frame = None;
        if frame_id == 0 || self.sent_frames.contains(&frame_id) {
            return;
        }
        if self.sent_frames.len() >= SENT_FRAME_HISTORY {
            self.sent_frames.pop_front();
        }
        self.sent_frames.push_back(frame_id);
    }

    fn effective_source_frame(&self, source_frame_id: Option<u64>) -> Option<u64> {
        match (source_frame_id, self.advanced_source_frame) {
            (Some(id), Some((orig, latest))) if id == orig => Some(latest),
            _ => source_frame_id,
        }
    }

    fn record_e1_observation_advance(
        &mut self,
        requested_source: Option<u64>,
        receipt: &E1ActionReceipt,
    ) {
        if receipt.status != E1ActionStatus::Succeeded {
            return;
        }
        let Some(new_obs) = receipt
            .output
            .as_ref()
            .and_then(|v| v.get("observation_id"))
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
        else {
            return;
        };
        let Some(req_id) = requested_source.filter(|id| *id > 0) else {
            return;
        };
        if new_obs <= req_id {
            return;
        }
        // Track E1's local observation revision advancement ONLY for E1 submission
        // forwarding; NEVER inject unsent local observation ids into `sent_frames`.
        let orig = match self.advanced_source_frame {
            Some((orig, latest)) if latest == req_id || orig == req_id => orig,
            _ => req_id,
        };
        self.advanced_source_frame = Some((orig, new_obs));
        self.active_source_frame_id = Some(new_obs);
    }

    /// Requires every desktop-action command to carry a registered source frame id.
    pub fn set_require_verified_source_frame(&mut self, enabled: bool) {
        self.require_verified_source_frame = enabled;
    }

    /// Resets the implicit (`batch_seq == 0`) stop marker after the current
    /// ready slice so an unsequenced stop never fences the next batch.
    pub fn finish_batch(&mut self) {
        self.batch_stopped_implicit = false;
    }

    #[must_use]
    pub fn held_modifiers(&self) -> Vec<String> {
        self.held_modifiers.clone()
    }

    pub(super) fn wire_held_modifiers(&self) -> Vec<String> {
        self.modifier_names.project(&self.held_modifiers)
    }

    #[must_use]
    pub fn held_buttons(&self) -> Vec<MouseButton> {
        self.held_buttons.clone()
    }

    #[must_use]
    pub fn cursor(&self) -> (i32, i32) {
        self.cursor
    }

    #[must_use]
    pub fn close_reason(&self) -> Option<CloseReason> {
        self.close_reason
    }

    #[must_use]
    pub fn inspect_request_count(&self) -> usize {
        self.inspect_requests
    }

    #[must_use]
    pub fn virtual_elapsed_ms(&self) -> u64 {
        self.virtual_elapsed_ms
    }

    #[must_use]
    pub fn ink(&self) -> &Ink {
        &self.ink
    }

    #[must_use]
    pub fn ink_mut(&mut self) -> &mut Ink {
        &mut self.ink
    }

    /// Drains pending `GuardianWait` telemetry records.
    pub fn take_guardian_waits(&mut self) -> Vec<GuardianWait> {
        std::mem::take(&mut self.guardian_waits)
    }

    /// Clears a latched emergency stop under a strictly newer execution epoch.
    pub fn resume_with_epoch(&mut self, epoch: ExecutionEpoch) -> bool {
        if epoch.0 <= self.epoch.0 {
            return false;
        }
        self.epoch = epoch;
        self.latched = false;
        self.cancel_flag.store(false, Ordering::SeqCst);
        true
    }

    /// Immediately latches the dispatcher, bumps the execution epoch, and
    /// releases all held inputs in place.
    ///
    /// No pointer move or drag-back action is ever emitted: held modifiers are
    /// lifted with `KeyRelease` at the current pointer position and held mouse
    /// buttons are lifted with `MouseUp` plus a catch-all `ReleaseAll`.
    pub fn emergency_stop(&mut self) -> Vec<E1ActionReceipt> {
        self.latched = true;
        self.epoch = ExecutionEpoch(self.epoch.0.saturating_add(1));
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.release_held_inputs_at(self.epoch)
    }

    /// Releases any held modifiers and mouse buttons in place at the current epoch
    /// without latching the dispatcher (used on clean replay EOF / session exit).
    pub fn release_held_inputs_in_place(&mut self) -> Vec<E1ActionReceipt> {
        if self.held_modifiers.is_empty() && self.held_buttons.is_empty() {
            return Vec::new();
        }
        self.release_held_inputs_at(self.epoch)
    }

    /// Releases any held modifiers and mouse buttons in place and verifies that
    /// the final catch-all `CoreAction::ReleaseAll` succeeded.
    ///
    /// Succeeds when no inputs are held or when the final `ReleaseAll` is
    /// confirmed even if an earlier per-key `KeyUp` / `MouseUp` was rejected
    /// (for example under background strict coexistence). Returns `Err` when
    /// the final `ReleaseAll` itself is not confirmed so callers never treat
    /// lease teardown as cleanup proof.
    pub fn release_held_inputs_in_place_checked(&mut self) -> Result<Vec<E1ActionReceipt>, String> {
        let ext_release = self
            .surface_dispatch
            .as_ref()
            .map(|surface| surface.release_external_held_inputs())
            .transpose()?;
        let _ = ext_release;
        if self.held_modifiers.is_empty() && self.held_buttons.is_empty() {
            return Ok(Vec::new());
        }
        let receipts = self.release_held_inputs_at(self.epoch);
        match receipts.last() {
            Some(final_receipt) if final_receipt.status == E1ActionStatus::Succeeded => {
                self.held_modifiers.clear();
                self.held_buttons.clear();
                Ok(receipts)
            }
            Some(final_receipt) => {
                let code = final_receipt.code.as_deref().unwrap_or("e1_cleanup_failed");
                let detail = final_receipt
                    .detail
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Final in-place ReleaseAll did not succeed.");
                Err(format!(
                    "In-place ReleaseAll was not confirmed ({code}): {detail}"
                ))
            }
            None => Err("In-place ReleaseAll produced no E1 receipt.".to_owned()),
        }
    }

    /// Only a stream of already sampled points may span transport batches.
    /// Keep explicit motion overrides, waits and stopped sequences isolated.
    pub(super) fn continues_stroke(&self, first: &ReadyCommand, ready: &[ReadyCommand]) -> bool {
        !self.held_buttons.is_empty()
            && first.source_frame_id.is_some()
            && ready.iter().all(|item| {
                item.source_frame_id == first.source_frame_id
                    && item.origin_epoch == first.origin_epoch
                    && self.stop_batch_seq != Some(item.batch_seq)
                    && parse_command(&item.command).is_ok_and(|p| {
                        p.kind == CommandKind::Move && Self::command_speed(&p).is_none()
                    })
            })
    }

    pub(super) fn stroke_point_capacity(&self) -> usize {
        let settle = self.sleep_model == SleepModel::Real && self.stroke_settle_ms > 0;
        MAX_BATCH_STEPS / (1 + usize::from(settle))
    }

    /// Dispatches one ready `computer.commands` slice in order.
    ///
    /// Consecutive batchable desktop commands sharing the same
    /// `(source_frame_id, origin_epoch, batch_seq)` or held stroke form one
    /// [`CoreAction::Batch`] submitted through [`E1ControlSink::execute_batch`];
    /// a single-step segment is submitted directly through
    /// [`E1ControlSink::execute_with_frame`]. Non-batchable commands flush any
    /// pending desktop segment first and then run through [`Self::dispatch_inner`].
    ///
    /// Ported from `OpenDive/src/core/session.rs:659-756` (MIT): on any
    /// `Failed` or `Interrupted` command in the slice, releases all held inputs
    /// in place and marks every remaining command in the slice `Skipped`.
    pub fn dispatch_slice(&mut self, ready: &[ReadyCommand]) -> Vec<CommandResult> {
        self.dispatch_slice_guarded(ready, |_| Ok(()))
    }

    /// Variant of [`Self::dispatch_slice`] that invokes `frame_gate` right before
    /// every frame-dependent command (`CommandKind::requires_verified_frame`),
    /// including commands following a `sleep`, `wait`, or `confirm` in the same
    /// batch (`freefall/src/session.rs:1178-1189, 1229-1233`).
    ///
    /// When `frame_gate` returns `Err(code)`, the offending command fails with
    /// `code` and held inputs are released in place, while subsequent in-place
    /// cleanup commands (`release`, `stop`, `hangup`, `cancelConfirmation`) in
    /// the same batch remain allowed to execute.
    pub fn dispatch_slice_guarded<G>(
        &mut self,
        ready: &[ReadyCommand],
        mut frame_gate: G,
    ) -> Vec<CommandResult>
    where
        G: FnMut(CommandKind) -> Result<(), &'static str>,
    {
        let mut results: Vec<Option<CommandResult>> = Vec::with_capacity(ready.len());
        results.resize_with(ready.len(), || None);
        let mut segment: Option<BatchSegment> = None;
        let mut batch_aborted = false;
        let stroke = ready.first().is_some_and(|first| self.continues_stroke(first, ready));

        for (index, item) in ready.iter().enumerate() {
            if batch_aborted {
                results[index] = Some(self.tail_result(&item.command_id));
                continue;
            }

            let parsed = parse_command(&item.command);
            // Multi-surface mosaic pre-clamp routing hook (§2.1 & §4):
            // Runs BEFORE coordinate clamping, thumbnail-strip interception, or desktop E1 planning.
            // When `surface_dispatch` is installed, every pointer/keyboard command receives a
            // final decision (LocalDesktop / ExternalExecuted / ViewChanged / Rejected) and NEVER
            // silently falls back to the local desktop.
            let mut local_surface_route: Option<(TileId, String, u64)> = None;
            if let Some(surface) = self.surface_dispatch.clone()
                && let Ok(ref parsed_cmd) = parsed
                && is_surface_routed_kind(parsed_cmd.kind)
            {
                if let Err(result) =
                    self.check_pre_parse(&item.command_id, item.origin_epoch, item.batch_seq)
                {
                    if self.flush_segment(&mut segment, &mut results) {
                        self.release_held_if_any();
                        batch_aborted = true;
                        results[index] = Some(self.tail_result(&item.command_id));
                        continue;
                    }
                    let aborted = matches!(
                        result.status,
                        CommandStatus::Failed | CommandStatus::Interrupted
                    );
                    results[index] = Some(result);
                    if aborted {
                        self.release_held_if_any();
                        batch_aborted = true;
                    }
                    continue;
                }
                if parsed_cmd.kind.requires_verified_frame() {
                    if let Err(code) = frame_gate(parsed_cmd.kind) {
                        if self.flush_segment(&mut segment, &mut results) {
                            self.release_held_if_any();
                            batch_aborted = true;
                            results[index] = Some(self.tail_result(&item.command_id));
                            continue;
                        }
                        results[index] = Some(
                            CommandResult::failed(&item.command_id, code).with_message(
                                "Refusing frame-dependent command because no fresh video frame has been delivered to the WebRTC track.",
                            ),
                        );
                        self.release_held_if_any();
                        continue;
                    }
                    if let Some(blocked) =
                        self.check_source_frame(&item.command_id, item.source_frame_id)
                    {
                        if self.flush_segment(&mut segment, &mut results) {
                            self.release_held_if_any();
                            batch_aborted = true;
                            results[index] = Some(self.tail_result(&item.command_id));
                            continue;
                        }
                        results[index] = Some(blocked);
                        self.release_held_if_any();
                        batch_aborted = true;
                        continue;
                    }
                }
                let probe_cursor = segment
                    .as_ref()
                    .map_or(self.cursor, |seg| seg.spec.cursor);
                // M2: Before routing any cross-domain or focus-dependent command (e.g.
                // `click(S) -> text` or `hold(Ctrl on S) -> click(P)`), flush any open
                // local-desktop segment FIRST so E1 effects and focus transitions commit
                // (or abort the batch on failure) strictly in batch order before any
                // external side effect runs!
                let must_flush_before_route = match segment.as_ref() {
                    Some(seg) => {
                        let same_local = surface
                            .peek_local_binding(parsed_cmd, probe_cursor)
                            .is_some_and(|key| seg.tile_binding_key.as_deref() == Some(key.as_str()));
                        !same_local
                    }
                    None => false,
                };
                if must_flush_before_route && self.flush_segment(&mut segment, &mut results) {
                    self.release_held_if_any();
                    batch_aborted = true;
                    results[index] = Some(self.tail_result(&item.command_id));
                    continue;
                }
                let probe_cursor = segment
                    .as_ref()
                    .map_or(self.cursor, |seg| seg.spec.cursor);
                // M2: When leaving the local desktop domain (e.g. `hold(Ctrl on S) -> tap(P)`),
                // release held local desktop modifiers/buttons FIRST before any external action runs!
                // If E1 refuses to release held inputs, abort the cross-domain action and fail
                // honestly instead of continuing to the external device with stuck modifiers.
                if (!self.held_modifiers.is_empty() || !self.held_buttons.is_empty())
                    && surface.will_leave_local_desktop(parsed_cmd, probe_cursor)
                    && let Some(failure) = self.try_release_held_if_any()
                {
                    batch_aborted = true;
                    results[index] = Some(cleanup_failure_result(&item.command_id, &failure));
                    continue;
                }
                match surface.route_command(&item.command_id, parsed_cmd, probe_cursor, &self.clock)
                {
                    SurfaceRouteDecision::LocalDesktop {
                        tile_id,
                        binding_key,
                        e1_observation_id,
                        source_bounds,
                        roi_bounds,
                        content_rect,
                        rotation,
                        cursor_hint,
                    } => {
                        let binding_changed = segment.as_ref().is_some_and(|seg| {
                            seg.tile_binding_key.as_deref() != Some(binding_key.as_str())
                        });
                        if binding_changed && self.flush_segment(&mut segment, &mut results) {
                            self.release_held_if_any();
                            batch_aborted = true;
                            results[index] = Some(self.tail_result(&item.command_id));
                            continue;
                        }
                        self.source_bounds = source_bounds;
                        self.desktop_bounds = roi_bounds;
                        self.content_rect = Some(content_rect);
                        self.local_surface_rotation = rotation;
                        if let Some(c) = cursor_hint {
                            self.cursor = c;
                        }
                        local_surface_route = Some((tile_id, binding_key, e1_observation_id));
                    }
                    SurfaceRouteDecision::ExternalExecuted {
                        result,
                        cursor,
                        release_desktop_held,
                    } => {
                        if self.flush_segment(&mut segment, &mut results) {
                            self.release_held_if_any();
                            batch_aborted = true;
                            results[index] = Some(self.tail_result(&item.command_id));
                            continue;
                        }
                        if release_desktop_held
                            && let Some(failure) = self.try_release_held_if_any()
                        {
                            batch_aborted = true;
                            results[index] = Some(cleanup_failure_result(&item.command_id, &failure));
                            continue;
                        }
                        if let Some(c) = cursor {
                            self.cursor = c;
                        }
                        let aborted = matches!(
                            result.status,
                            CommandStatus::Failed | CommandStatus::Interrupted
                        );
                        results[index] = Some(result);
                        if aborted {
                            self.release_held_if_any();
                            batch_aborted = true;
                        }
                        continue;
                    }
                    SurfaceRouteDecision::ViewChanged {
                        result,
                        target_tile,
                        cursor,
                    } => {
                        if self.flush_segment(&mut segment, &mut results) {
                            self.release_held_if_any();
                            batch_aborted = true;
                            results[index] = Some(self.tail_result(&item.command_id));
                            continue;
                        }
                        if let Some(c) = cursor {
                            self.cursor = c;
                        }
                        self.sent_frames.clear();
                        self.advanced_source_frame = None;
                        self.pending_display_switches
                            .push((item.command_id.clone(), target_tile.0));
                        results[index] = Some(result);
                        batch_aborted = true;
                        continue;
                    }
                    SurfaceRouteDecision::Rejected {
                        result,
                        release_desktop_held,
                    } => {
                        if self.flush_segment(&mut segment, &mut results) {
                            self.release_held_if_any();
                            batch_aborted = true;
                            results[index] = Some(self.tail_result(&item.command_id));
                            continue;
                        }
                        if release_desktop_held {
                            self.release_held_if_any();
                        }
                        results[index] = Some(result);
                        batch_aborted = true;
                        continue;
                    }
                }
            }

            let candidate = parsed
                .as_ref()
                .ok()
                .is_some_and(|parsed| self.is_batch_candidate(parsed));
            if !candidate {
                if self.flush_segment(&mut segment, &mut results) {
                    self.release_held_if_any();
                    batch_aborted = true;
                    results[index] = Some(self.tail_result(&item.command_id));
                    continue;
                }
                if let Ok(ref parsed_cmd) = parsed
                    && parsed_cmd.kind.requires_verified_frame()
                {
                    if let Some(reason) = self.focus_pause_reason.as_ref() {
                        results[index] = Some(
                            CommandResult::failed(&item.command_id, "focus_paused").with_message(
                                format!(
                                    "Target window focus paused ({}): refusing desktop input without desktop fallback.",
                                    reason.as_str()
                                ),
                            ),
                        );
                        self.release_held_if_any();
                        batch_aborted = true;
                        continue;
                    }
                    if let Err(code) = frame_gate(parsed_cmd.kind) {
                        results[index] = Some(
                            CommandResult::failed(&item.command_id, code).with_message(
                                "Refusing frame-dependent command because no fresh video frame has been delivered to the WebRTC track.",
                            ),
                        );
                        self.release_held_if_any();
                        continue;
                    }
                }
                let mut effective_item = item.clone();
                if let Some((_, _, e1_obs_id)) = &local_surface_route {
                    effective_item.source_frame_id = Some(*e1_obs_id);
                    self.register_sent_frame(*e1_obs_id);
                }
                let result = self.dispatch_inner(&effective_item, effective_item.origin_epoch);
                let aborted = matches!(
                    result.status,
                    CommandStatus::Failed | CommandStatus::Interrupted
                );
                if !aborted
                    && let Some((ref tile_id, _, _)) = local_surface_route
                    && let Some(ref surface) = self.surface_dispatch
                {
                    let grants_focus = parsed
                        .as_ref()
                        .ok()
                        .is_some_and(command_grants_surface_focus);
                    surface.on_local_desktop_command_succeeded(tile_id, grants_focus);
                }
                results[index] = Some(result);
                if aborted {
                    self.release_held_if_any();
                    batch_aborted = true;
                }
                continue;
            }
            let parsed = match parsed {
                Ok(parsed) => parsed,
                Err(_) => {
                    if self.flush_segment(&mut segment, &mut results) {
                        self.release_held_if_any();
                        batch_aborted = true;
                        results[index] = Some(self.tail_result(&item.command_id));
                        continue;
                    }
                    let result = self.dispatch_inner(item, item.origin_epoch);
                    let aborted = matches!(
                        result.status,
                        CommandStatus::Failed | CommandStatus::Interrupted
                    );
                    results[index] = Some(result);
                    if aborted {
                        self.release_held_if_any();
                        batch_aborted = true;
                    }
                    continue;
                }
            };

            let effective_source_frame_id = local_surface_route
                .as_ref()
                .map(|(_, _, e1_obs)| *e1_obs)
                .or(item.source_frame_id);
            let key_changed = segment.as_ref().is_some_and(|seg| {
                seg.source_frame_id != effective_source_frame_id
                    || seg.origin_epoch != item.origin_epoch
                    || (!stroke && seg.batch_seq != item.batch_seq)
                    || seg.tile_binding_key.as_deref()
                        != local_surface_route.as_ref().map(|(_, k, _)| k.as_str())
            });
            if key_changed && self.flush_segment(&mut segment, &mut results) {
                self.release_held_if_any();
                batch_aborted = true;
                results[index] = Some(self.tail_result(&item.command_id));
                continue;
            }

            if let Err(result) =
                self.check_pre_parse(&item.command_id, item.origin_epoch, item.batch_seq)
            {
                if self.flush_segment(&mut segment, &mut results) {
                    self.release_held_if_any();
                    batch_aborted = true;
                    results[index] = Some(self.tail_result(&item.command_id));
                    continue;
                }
                let aborted = matches!(
                    result.status,
                    CommandStatus::Failed | CommandStatus::Interrupted
                );
                results[index] = Some(result);
                if aborted {
                    self.release_held_if_any();
                    batch_aborted = true;
                }
                continue;
            }
            self.active_source_frame_id = effective_source_frame_id;
            if parsed.kind.requires_verified_frame() {
                if let Some(reason_str) = self
                    .focus_pause_reason
                    .map(FocusPauseReason::as_str)
                {
                    if self.flush_segment(&mut segment, &mut results) {
                        self.release_held_if_any();
                        batch_aborted = true;
                        results[index] = Some(self.tail_result(&item.command_id));
                        continue;
                    }
                    results[index] = Some(
                        CommandResult::failed(&item.command_id, "focus_paused").with_message(
                            format!(
                                "Target window focus paused ({reason_str}): refusing desktop input without desktop fallback."
                            ),
                        ),
                    );
                    self.release_held_if_any();
                    batch_aborted = true;
                    continue;
                }
                if local_surface_route.is_none() {
                    if let Err(code) = frame_gate(parsed.kind) {
                        if self.flush_segment(&mut segment, &mut results) {
                            self.release_held_if_any();
                            batch_aborted = true;
                            results[index] = Some(self.tail_result(&item.command_id));
                            continue;
                        }
                        results[index] = Some(
                            CommandResult::failed(&item.command_id, code).with_message(
                                "Refusing frame-dependent command because no fresh video frame has been delivered to the WebRTC track.",
                            ),
                        );
                        self.release_held_if_any();
                        continue;
                    }
                    if let Some(blocked) =
                        self.check_source_frame(&item.command_id, item.source_frame_id)
                    {
                        if self.flush_segment(&mut segment, &mut results) {
                            self.release_held_if_any();
                            batch_aborted = true;
                            results[index] = Some(self.tail_result(&item.command_id));
                            continue;
                        }
                        results[index] = Some(blocked);
                        self.release_held_if_any();
                        batch_aborted = true;
                        continue;
                    }
                }
            }

            let probe_cursor = segment
                .as_ref()
                .map_or(self.cursor, |seg| seg.spec.cursor);
            if local_surface_route.is_none()
                && let Some(strip_outcome) =
                    self.try_intercept_thumbnail_strip(&item.command_id, &parsed, probe_cursor)
            {
                if self.flush_segment(&mut segment, &mut results) {
                    self.release_held_if_any();
                    batch_aborted = true;
                    results[index] = Some(self.tail_result(&item.command_id));
                    continue;
                }
                match strip_outcome {
                    StripIntercept::LocalSwitch {
                        monitor_id,
                        cursor,
                        result,
                    } => {
                        self.cursor = cursor;
                        self.sent_frames.clear();
                        self.advanced_source_frame = None;
                        self.pending_display_switches
                            .push((item.command_id.clone(), monitor_id));
                        results[index] = Some(result);
                        // Halt remaining desktop commands in the same batch until the
                        // display switch completes atomically with a fresh baseline (`B3-F3`).
                        batch_aborted = true;
                    }
                    StripIntercept::LocalCursorMove { cursor, result } => {
                        self.cursor = cursor;
                        results[index] = Some(result);
                    }
                    StripIntercept::Rejected(result) => {
                        results[index] = Some(result);
                        self.release_held_if_any();
                        batch_aborted = true;
                    }
                }
                continue;
            }

            let mut start_spec = match &segment {
                Some(seg) => seg.spec.clone(),
                None => self.current_spec(),
            };
            let (mut draft, mut end_spec) =
                match self.plan_command(&item.command_id, &parsed, &start_spec) {
                    Ok(plan) => plan,
                    Err(result) => {
                        if self.flush_segment(&mut segment, &mut results) {
                            self.release_held_if_any();
                            batch_aborted = true;
                            results[index] = Some(self.tail_result(&item.command_id));
                            continue;
                        }
                        results[index] = Some(result);
                        self.release_held_if_any();
                        batch_aborted = true;
                        continue;
                    }
                };
            let overflows = segment
                .as_ref()
                .is_some_and(|seg| seg.steps.len() + draft.steps.len() > MAX_BATCH_STEPS);
            if overflows {
                if self.flush_segment(&mut segment, &mut results) {
                    self.release_held_if_any();
                    batch_aborted = true;
                    results[index] = Some(self.tail_result(&item.command_id));
                    continue;
                }
                start_spec = self.current_spec();
                match self.plan_command(&item.command_id, &parsed, &start_spec) {
                    Ok((fresh_draft, fresh_spec)) => {
                        draft = fresh_draft;
                        end_spec = fresh_spec;
                    }
                    Err(result) => {
                        results[index] = Some(result);
                        self.release_held_if_any();
                        batch_aborted = true;
                        continue;
                    }
                }
            }
            let queued = segment
                .as_ref()
                .map_or(&[][..], |seg| &seg.pointer_targets);
            if let Some(blocked) = self.validate_guards(&item.command_id, &draft, queued) {
                if self.flush_segment(&mut segment, &mut results) {
                    self.release_held_if_any();
                    batch_aborted = true;
                    results[index] = Some(self.tail_result(&item.command_id));
                    continue;
                }
                results[index] = Some(blocked);
                self.release_held_if_any();
                batch_aborted = true;
                continue;
            }
            if draft.steps.len() > MAX_BATCH_STEPS {
                if self.flush_segment(&mut segment, &mut results) {
                    self.release_held_if_any();
                    batch_aborted = true;
                    results[index] = Some(self.tail_result(&item.command_id));
                    continue;
                }
                let result = self.execute_oversized_command(
                    &item.command_id,
                    &draft,
                    effective_source_frame_id,
                );
                let aborted = matches!(
                    result.status,
                    CommandStatus::Failed | CommandStatus::Interrupted
                );
                if !aborted
                    && let Some((ref tile_id, _, _)) = local_surface_route
                    && let Some(ref surface) = self.surface_dispatch
                {
                    surface.on_local_desktop_command_succeeded(
                        tile_id,
                        command_grants_surface_focus(&parsed),
                    );
                }
                results[index] = Some(result);
                if aborted {
                    self.release_held_if_any();
                    batch_aborted = true;
                }
                continue;
            }

            let start = segment.as_ref().map_or(0, |seg| seg.steps.len());
            let end = start + draft.steps.len();
            let command = PlannedCommand {
                result_index: index,
                command_id: item.command_id.clone(),
                kind: draft.kind,
                start,
                end,
                primary_step: start + draft.primary_offset,
            };
            let (local_tile_id, tile_binding_key) = match local_surface_route {
                Some((tid, key, _)) => (Some(tid), Some(key)),
                None => (None, None),
            };
            let seg_grants_focus = command_grants_surface_focus(&parsed);
            let seg = segment.get_or_insert(BatchSegment {
                source_frame_id: effective_source_frame_id,
                origin_epoch: item.origin_epoch,
                batch_seq: item.batch_seq,
                tile_binding_key,
                local_tile_id,
                grants_focus: false,
                commands: Vec::new(),
                steps: Vec::new(),
                pointer_targets: Vec::new(),
                spec: start_spec,
            });
            seg.grants_focus |= seg_grants_focus;
            seg.commands.push(command);
            seg.steps.extend(draft.steps);
            seg.pointer_targets.extend(draft.pointer_guard_targets);
            seg.spec = end_spec;
        }
        if self.flush_segment(&mut segment, &mut results) {
            self.release_held_if_any();
        }
        self.last_command_finished = Some(Instant::now());

        ready
            .iter()
            .zip(results)
            .map(|(item, result)| {
                result.unwrap_or_else(|| {
                    CommandResult::failed(item.command_id.clone(), "missing_result")
                })
            })
            .collect()
    }

    fn release_held_if_any(&mut self) {
        if !self.held_modifiers.is_empty() || !self.held_buttons.is_empty() {
            let _ = self.release_held_inputs_at(self.epoch);
        }
    }

    /// Releases held desktop modifiers/buttons and returns the first failed E1
    /// receipt if any held input could not be confirmed released.
    fn try_release_held_if_any(&mut self) -> Option<E1ActionReceipt> {
        if self.held_modifiers.is_empty() && self.held_buttons.is_empty() {
            return None;
        }
        let receipts = self.release_held_inputs_at(self.epoch);
        if self.held_modifiers.is_empty() && self.held_buttons.is_empty() {
            None
        } else {
            receipts
                .into_iter()
                .find(|r| r.status != E1ActionStatus::Succeeded)
        }
    }

    /// Dispatches one ready command and returns its `computer.command.results`
    /// entry.
    pub fn dispatch(&mut self, ready: &ReadyCommand, command_epoch: ExecutionEpoch) -> CommandResult {
        let mut item = ready.clone();
        item.origin_epoch = command_epoch;
        let mut results = self.dispatch_slice(std::slice::from_ref(&item));
        results
            .pop()
            .unwrap_or_else(|| CommandResult::failed(ready.command_id.clone(), "missing_result"))
    }

    fn dispatch_inner(&mut self, ready: &ReadyCommand, command_epoch: ExecutionEpoch) -> CommandResult {
        if let Err(result) = self.check_pre_parse(&ready.command_id, command_epoch, ready.batch_seq)
        {
            return result;
        }
        let parsed = match parse_command(&ready.command) {
            Ok(parsed) => parsed,
            Err(err) => {
                return CommandResult::failed(ready.command_id.clone(), "invalid_command")
                    .with_message(format!("Invalid Skydive command: {err}"));
            }
        };
        let kind = parsed.kind;
        self.active_source_frame_id = ready.source_frame_id;
        if kind.requires_verified_frame() {
            if let Some(blocked) =
                self.check_source_frame(&ready.command_id, ready.source_frame_id)
            {
                return blocked;
            }
        }
        if kind.is_overlay() {
            self.dispatch_overlay(&ready.command_id, kind, &ready.command)
        } else if matches!(
            kind,
            CommandKind::Activate | CommandKind::Dismiss | CommandKind::Finish
        ) {
            self.dispatch_task(&ready.command_id, kind, &parsed)
        } else {
            self.dispatch_core(
                &ready.command_id,
                ready.batch_seq,
                ready.inbound_order,
                kind,
                &parsed,
            )
        }
    }

    fn check_pre_parse(
        &mut self,
        command_id: &str,
        command_epoch: ExecutionEpoch,
        batch_seq: u64,
    ) -> Result<(), CommandResult> {
        if self.latched {
            return Err(CommandResult::interrupted(command_id, "emergency_stop")
                .with_message("Skydive execution is latched by emergency stop."));
        }
        if self.halted {
            return Err(CommandResult::skipped(command_id, "session_halted")
                .with_message("Skydive execution is halted by hangup or task.finish."));
        }
        if command_epoch.0 < self.epoch.0 {
            return Err(
                CommandResult::interrupted(command_id, "stale_epoch").with_message(format!(
                    "Command epoch {} is older than current epoch {}.",
                    command_epoch.0, self.epoch.0
                )),
            );
        }
        if command_epoch.0 > self.epoch.0 {
            self.epoch = command_epoch;
        }
        if self.stop_batch_seq == Some(batch_seq) || self.batch_stopped_implicit {
            return Err(CommandResult::skipped(command_id, "batch_stopped"));
        }
        Ok(())
    }

    /// Returns whether `parsed` can join a coalesced desktop batch segment.
    ///
    /// Relative sleeps/waits join the batch as [`CoreAction::WaitMs`] under
    /// the deterministic `Virtual` sleep model. Under `SleepModel::Real` they
    /// stay locally paced in the dispatcher so emergency-stop interrupts and
    /// elapsed credit apply without blocking inside a single E1 batch call.
    fn is_batch_candidate(&self, parsed: &ParsedCommand) -> bool {
        match parsed.kind {
            // Plain moves that resolve to the session motion join the batch; a
            // move with an explicit `speed` override that changes the motion
            // runs through `do_move` so its own profile is forwarded once.
            CommandKind::Move => {
                let session = self.cursor_speed.resolve_motion(None);
                self.cursor_speed.resolve_motion(Self::command_speed(parsed)) == session
            }
            CommandKind::Click
            | CommandKind::Drag
            | CommandKind::Scroll
            | CommandKind::Press
            | CommandKind::Hotkey
            | CommandKind::Text
            | CommandKind::Release => true,
            CommandKind::Hold => parsed.i32_field(&["ms", "duration_ms"]).is_none(),
            CommandKind::Sleep => self.sleep_model == SleepModel::Virtual,
            CommandKind::Wait => {
                self.sleep_model == SleepModel::Virtual && Self::wait_timestamp(parsed).is_none()
            }
            _ => false,
        }
    }

    fn wait_timestamp(parsed: &ParsedCommand) -> Option<i64> {
        parsed
            .field("waitTimestamp")
            .or_else(|| parsed.field("wait_timestamp"))
            .or_else(|| parsed.field("timestamp"))
            .and_then(Value::as_i64)
    }

    /// Explicit per-command move speed override (`speed` / `points_per_sec`), if any.
    fn command_speed(parsed: &ParsedCommand) -> Option<f64> {
        parsed
            .field("speed")
            .or_else(|| parsed.field("points_per_sec"))
            .and_then(Value::as_f64)
    }

    fn check_source_frame(
        &self,
        command_id: &str,
        source_frame_id: Option<u64>,
    ) -> Option<CommandResult> {
        if source_frame_id.is_none() && !self.require_verified_source_frame {
            return None;
        }
        match source_frame_id {
            Some(frame_id) if frame_id != 0 && self.sent_frames.contains(&frame_id) => None,
            Some(frame_id) => Some(
                CommandResult::failed(command_id, "stale_or_unknown_frame").with_message(format!(
                    "Source frame {frame_id} was not sent in this session; refusing to execute."
                )),
            ),
            None => Some(
                CommandResult::failed(command_id, "stale_or_unknown_frame").with_message(
                    "Command carries no verified source frame; refusing to execute.".to_owned(),
                ),
            ),
        }
    }

    fn stop_current_batch(&mut self, batch_seq: u64) {
        if batch_seq == 0 {
            self.batch_stopped_implicit = true;
        } else {
            self.stop_batch_seq = Some(batch_seq);
        }
    }

    // ---------------------------------------------------------------------
    // Core commands
    // ---------------------------------------------------------------------

    fn dispatch_core(
        &mut self,
        command_id: &str,
        batch_seq: u64,
        inbound_order: (u64, usize),
        kind: CommandKind,
        parsed: &ParsedCommand,
    ) -> CommandResult {
        match kind {
            CommandKind::Move => self.do_move(command_id, parsed),
            CommandKind::Hold => self.do_hold(command_id, parsed),
            CommandKind::Sleep => self.do_sleep(command_id, parsed),
            CommandKind::Wait => self.do_wait(command_id, parsed),
            CommandKind::Stop => {
                // `stop` blocks every remaining command in this batch; an
                // implicit batch_seq 0 marker is cleared by `finish_batch`.
                self.stop_current_batch(batch_seq);
                let receipts = self.release_held_inputs_at(self.epoch);
                if let Some(failure) = receipts
                    .iter()
                    .find(|receipt| receipt.status != E1ActionStatus::Succeeded)
                {
                    return cleanup_failure_result(command_id, failure);
                }
                CommandResult::succeeded(command_id, self.clock.next_ntp_ms())
                    .with_message(format!("released {} held inputs", receipts.len()))
            }
            CommandKind::Hangup => {
                self.halted = true;
                self.close_reason = Some(CloseReason::ClientClosed);
                let receipts = self.release_held_inputs_at(self.epoch);
                if let Some(failure) = receipts
                    .iter()
                    .find(|receipt| receipt.status != E1ActionStatus::Succeeded)
                {
                    return cleanup_failure_result(command_id, failure);
                }
                CommandResult::succeeded(command_id, self.clock.next_ntp_ms())
                    .with_message(format!("released {} held inputs", receipts.len()))
            }
            CommandKind::Inspect => {
                let receipt = self.execute_action(CoreAction::Inspect { target: None });
                self.inspect_requests = self.inspect_requests.saturating_add(1);
                receipt_to_result(command_id, &receipt, &self.clock)
            }
            CommandKind::Confirm => self.do_confirm(command_id, batch_seq, inbound_order, parsed),
            CommandKind::CancelConfirmation => {
                self.do_cancel_confirmation(command_id, inbound_order, parsed)
            }
            other => CommandResult::failed(command_id, "unsupported_command")
                .with_message(format!("Unsupported command kind {:?}.", other.as_str())),
        }
    }

    fn max_frame_x(&self) -> i32 {
        self.frame_width.saturating_sub(1) as i32
    }

    fn max_frame_y(&self) -> i32 {
        self.frame_height.saturating_sub(1) as i32
    }

    fn resolve_xy_with(&self, parsed: &ParsedCommand, cursor: (i32, i32)) -> (i32, i32) {
        let x = resolve_coord(parsed.field("x"), cursor.0);
        let y = resolve_coord(parsed.field("y"), cursor.1);
        (
            x.clamp(0, self.max_frame_x()),
            y.clamp(0, self.max_frame_y()),
        )
    }

    fn has_xy(parsed: &ParsedCommand) -> bool {
        parsed.field("x").is_some() && parsed.field("y").is_some()
    }

    fn try_intercept_thumbnail_strip(
        &self,
        command_id: &str,
        parsed: &ParsedCommand,
        cursor: (i32, i32),
    ) -> Option<StripIntercept> {
        let strip = self.strip_layout.as_ref()?;
        let (fx, fy) = match parsed.kind {
            CommandKind::Move => self.resolve_xy_with(parsed, cursor),
            CommandKind::Click | CommandKind::Scroll => {
                if Self::has_xy(parsed) {
                    self.resolve_xy_with(parsed, cursor)
                } else {
                    cursor
                }
            }
            CommandKind::Drag => {
                let points = self.drag_points(parsed, cursor);
                points.first().copied().unwrap_or(cursor)
            }
            _ => return None,
        };
        if !strip.is_in_strip_region(fx, fy) {
            return None;
        }
        match parsed.kind {
            CommandKind::Click => {
                if let Some(slot) = strip.hit_test_thumbnail(fx, fy) {
                    let monitor_id = slot.display_id.clone();
                    let result = CommandResult::succeeded(command_id, self.clock.next_ntp_ms())
                        .with_message(format!("Switched local display view to {monitor_id}"))
                        .with_output(json!({
                            "local_display_switch": monitor_id,
                            "forwarded_to_desktop": false,
                        }));
                    Some(StripIntercept::LocalSwitch {
                        monitor_id,
                        cursor: (fx, fy),
                        result,
                    })
                } else {
                    Some(StripIntercept::Rejected(
                        CommandResult::failed(command_id, "outside_display_viewport").with_message(
                            "Pointer click landed in empty space inside the display thumbnail strip; not forwarded to desktop.",
                        ),
                    ))
                }
            }
            CommandKind::Move => Some(StripIntercept::LocalCursorMove {
                cursor: (fx, fy),
                result: CommandResult::succeeded(command_id, self.clock.next_ntp_ms())
                    .with_message("Moved local cursor over display thumbnail strip; not forwarded to desktop."),
            }),
            _ => Some(StripIntercept::Rejected(
                CommandResult::failed(command_id, "outside_display_viewport").with_message(
                    "Pointer drag/scroll inside the display thumbnail strip is not forwarded to desktop.",
                ),
            )),
        }
    }

    fn resolve_frame_point(
        &self,
        command_id: &str,
        frame_x: i32,
        frame_y: i32,
    ) -> Result<ResolvedPoint, CommandResult> {
        let frame_x = frame_x.clamp(0, self.max_frame_x());
        let frame_y = frame_y.clamp(0, self.max_frame_y());
        if let Some(content) = self.content_rect {
            let inside_x = frame_x >= content.x as i32
                && frame_x < content.x.saturating_add(content.width) as i32;
            let inside_y = frame_y >= content.y as i32
                && frame_y < content.y.saturating_add(content.height) as i32;
            if !inside_x || !inside_y {
                return Err(
                    CommandResult::failed(command_id, "outside_window_content").with_message(
                        format!(
                            "Frame coordinate ({frame_x}, {frame_y}) falls outside active content rect ({}, {}, {}x{}).",
                            content.x, content.y, content.width, content.height
                        ),
                    ),
                );
            }
        }
        // B3-F1: Project frame pixel -> physical pixel on `desktop_bounds` (window/viewport ROI),
        // then project that physical pixel into E1's authoritative `source_bounds` coordinate space
        // using `divekit_contract::{CoordMapper, NormPoint}` so offset, negative-origin, cross-screen,
        // and partially off-screen windows always land on the exact physical pixel in E1!
        let (desktop, norm) = if self.local_surface_rotation != SurfaceRotation::Deg0 {
            let (wr, hr) = self
                .local_surface_rotation
                .rotated_size(self.desktop_bounds.width, self.desktop_bounds.height);
            let rot_rect = Rect {
                x: 0,
                y: 0,
                width: wr.max(1),
                height: hr.max(1),
            };
            let rot_mapper = CoordMapper::new(
                rot_rect,
                rot_rect,
                (self.frame_width, self.frame_height),
                self.content_rect,
            )
            .map_err(|err| Self::coordinate_error(command_id, &err))?;
            let (a, b) = rot_mapper
                .frame_pixel_to_physical(frame_x, frame_y)
                .map_err(|err| Self::coordinate_error(command_id, &err))?;
            let (u, v) = self.local_surface_rotation.unrotate_point(
                a,
                b,
                self.desktop_bounds.width,
                self.desktop_bounds.height,
            );
            let desktop = (
                self.desktop_bounds.x.saturating_add(u),
                self.desktop_bounds.y.saturating_add(v),
            );
            let norm = NormPoint::from_pixel(self.source_bounds, desktop.0, desktop.1)
                .map_err(|err| Self::coordinate_error(command_id, &err))?;
            (desktop, norm)
        } else if self.source_bounds.contains_rect(self.desktop_bounds) {
            let mapper = CoordMapper::new(
                self.source_bounds,
                self.desktop_bounds,
                (self.frame_width, self.frame_height),
                self.content_rect,
            )
            .map_err(|err| Self::coordinate_error(command_id, &err))?;
            let desktop = mapper
                .frame_pixel_to_physical(frame_x, frame_y)
                .map_err(|err| Self::coordinate_error(command_id, &err))?;
            let norm = mapper
                .physical_to_source_norm(desktop.0, desktop.1)
                .map_err(|err| Self::coordinate_error(command_id, &err))?;
            (desktop, norm)
        } else {
            let roi_mapper = CoordMapper::new(
                self.desktop_bounds,
                self.desktop_bounds,
                (self.frame_width, self.frame_height),
                self.content_rect,
            )
            .map_err(|err| Self::coordinate_error(command_id, &err))?;
            let desktop = roi_mapper
                .frame_pixel_to_physical(frame_x, frame_y)
                .map_err(|err| Self::coordinate_error(command_id, &err))?;
            let norm = NormPoint::from_pixel(self.source_bounds, desktop.0, desktop.1)
                .map_err(|err| Self::coordinate_error(command_id, &err))?;
            (desktop, norm)
        };
        Ok(ResolvedPoint {
            frame: (frame_x, frame_y),
            desktop,
            norm,
        })
    }

    fn coordinate_error(command_id: &str, err: &ContractError) -> CommandResult {
        CommandResult::failed(command_id, "invalid_coordinates")
            .with_message(format!("Desktop coordinate mapping failed: {err}"))
    }

    fn guard_pointer_targets(
        &mut self,
        command_id: &str,
        targets: &[(i32, i32)],
        queued: &[(i32, i32)],
    ) -> Option<CommandResult> {
        let guard = self.action_guard.as_mut()?;
        match guard.before_pointer_targets(targets, queued) {
            Ok(()) => None,
            Err(reason) => Some(
                CommandResult::failed(command_id, "action_guard_blocked").with_message(reason),
            ),
        }
    }

    fn guard_keyboard_action(&mut self, command_id: &str) -> Option<CommandResult> {
        let guard = self.action_guard.as_mut()?;
        match guard.before_keyboard_action() {
            Ok(()) => None,
            Err(reason) => Some(
                CommandResult::failed(command_id, "action_guard_blocked").with_message(reason),
            ),
        }
    }

    /// Forwards a changed move motion profile to the E1 sink once, skipping
    /// redundant updates only after the sink confirmed applying the same profile.
    /// On failure, preserves the prior synced state (so subsequent batches retry)
    /// and returns the error instead of silently executing under a stale profile.
    fn sync_move_motion(&mut self, motion: divekit_contract::CursorMotionPolicy) -> Result<(), String> {
        if self.last_synced_move_motion == Some(motion) {
            return Ok(());
        }
        self.sink.set_move_motion(motion)?;
        self.last_synced_move_motion = Some(motion);
        Ok(())
    }

    fn execute_action(&mut self, action: CoreAction) -> E1ActionReceipt {
        let epoch = self.epoch;
        let effective = self.effective_source_frame(self.active_source_frame_id);
        let receipt = self.sink.execute_with_frame(epoch, effective, action);
        if !receipt.held_modifiers.is_empty() {
            self.held_modifiers = receipt.held_modifiers.clone();
        }
        self.record_e1_observation_advance(effective, &receipt);
        receipt
    }

    fn current_spec(&self) -> SpeculativeState {
        SpeculativeState {
            cursor: self.cursor,
            held_modifiers: self.held_modifiers.clone(),
            held_buttons: self.held_buttons.clone(),
        }
    }

    fn hold_keys(parsed: &ParsedCommand) -> Vec<String> {
        let mut keys = Self::key_list(parsed, "keys");
        if keys.is_empty() {
            if let Some(key) = parsed.str_field(&["key", "character"]) {
                keys.push(key.to_owned());
            }
        }
        keys
    }

    /// Purely expands one batchable Skydive desktop command into ordered
    /// [`CoreAction`] steps plus the speculative post-command state.
    ///
    /// Pointer targets are resolved relative to `spec.cursor` so a preceding
    /// `move` in the same batch shifts later `current`-relative commands.
    fn plan_command(
        &self,
        command_id: &str,
        parsed: &ParsedCommand,
        spec: &SpeculativeState,
    ) -> Result<(CommandDraft, SpeculativeState), CommandResult> {
        let mut builder = DraftBuilder {
            steps: Vec::new(),
            spec: spec.clone(),
        };
        let mut primary_offset = 0usize;
        let mut pointer_guard_targets = Vec::new();
        let mut keyboard_guard = false;

        match parsed.kind {
            CommandKind::Move => {
                let (frame_x, frame_y) = self.resolve_xy_with(parsed, spec.cursor);
                let point = self.resolve_frame_point(command_id, frame_x, frame_y)?;
                pointer_guard_targets.push(point.desktop);
                builder.push(
                    CoreAction::Move {
                        target: Target::Point(point.norm),
                    },
                    StepEffect::cursor(point.frame),
                );
                if self.sleep_model == SleepModel::Real
                    && self.stroke_settle_ms > 0
                    && !spec.held_buttons.is_empty()
                {
                    builder.push(
                        CoreAction::WaitMs(self.stroke_settle_ms),
                        StepEffect::default(),
                    );
                }
            }
            CommandKind::Click => {
                let (frame_x, frame_y) = if Self::has_xy(parsed) {
                    self.resolve_xy_with(parsed, spec.cursor)
                } else {
                    spec.cursor
                };
                let button = parsed
                    .implied_button
                    .unwrap_or_else(|| button_from_name(parsed.str_field(&["button"])));
                let count = parsed
                    .implied_count
                    .unwrap_or_else(|| {
                        parsed
                            .i32_field(&["count"])
                            .unwrap_or(1)
                            .clamp(1, 5) as u8
                    })
                    .clamp(1, 5);
                let point = self.resolve_frame_point(command_id, frame_x, frame_y)?;
                pointer_guard_targets.push(point.desktop);
                let modifiers = extract_str_list(parsed.field("modifiers"));
                if !modifiers.is_empty() {
                    keyboard_guard = true;
                }
                for modifier in &modifiers {
                    builder.push(
                        CoreAction::KeyDown {
                            key: modifier.clone(),
                        },
                        StepEffect::hold_key(modifier.clone()),
                    );
                }
                primary_offset = builder.steps.len();
                builder.push(
                    CoreAction::Click {
                        target: Target::Point(point.norm),
                        button,
                        count,
                    },
                    StepEffect::cursor(point.frame),
                );
                for modifier in modifiers.iter().rev() {
                    builder.push(
                        CoreAction::KeyUp {
                            key: modifier.clone(),
                        },
                        StepEffect::release_key(modifier.clone()),
                    );
                }
            }
            CommandKind::Drag => {
                let button = parsed
                    .implied_button
                    .unwrap_or_else(|| button_from_name(parsed.str_field(&["button"])));
                if button != MouseButton::Left {
                    return Err(
                        CommandResult::failed(command_id, "unsupported_drag_button").with_message(
                            "CoreAction::Drag only supports the left mouse button.".to_owned(),
                        ),
                    );
                }
                let points = self.drag_points(parsed, spec.cursor);
                if points.len() < 2 {
                    // Official Skydive stateful drag (`OpenDive/src/input/executor.rs:160-167`):
                    // `drag` without coordinates presses & holds the button at the model cursor.
                    // B3-F1: Pass the exact guard-approved physical target point on `MouseDown`
                    // so E1 presses at the verified target (never at an unrelated OS cursor `(0,0)`),
                    // while `release` continues to emit in-place `MouseUp { target: None }`.
                    let cur = self.resolve_frame_point(command_id, spec.cursor.0, spec.cursor.1)?;
                    pointer_guard_targets.push(cur.desktop);
                    if !spec.held_buttons.contains(&button) {
                        builder.push(
                            CoreAction::MouseDown {
                                target: Some(Target::Point(cur.norm)),
                                button,
                            },
                            StepEffect::hold_button(button, cur.frame),
                        );
                        if self.sleep_model == SleepModel::Real && self.stroke_settle_ms > 0 {
                            builder.push(
                                CoreAction::WaitMs((self.stroke_settle_ms / 2).max(1)),
                                StepEffect::default(),
                            );
                        }
                    }
                } else if points.len() == 2 {
                    let from_point =
                        self.resolve_frame_point(command_id, points[0].0, points[0].1)?;
                    let to_point =
                        self.resolve_frame_point(command_id, points[1].0, points[1].1)?;
                    pointer_guard_targets.push(from_point.desktop);
                    pointer_guard_targets.push(to_point.desktop);
                    builder.push(
                        CoreAction::Drag {
                            from: Target::Point(from_point.norm),
                            to: Target::Point(to_point.norm),
                        },
                        StepEffect::drag(to_point.frame, button),
                    );
                } else {
                    // Multi-point polyline drag (`OpenDive/src/input/executor.rs:516-540`):
                    // press at start, move through every waypoint, release at end.
                    let mut resolved = Vec::with_capacity(points.len());
                    for &(fx, fy) in &points {
                        let pt = self.resolve_frame_point(command_id, fx, fy)?;
                        pointer_guard_targets.push(pt.desktop);
                        resolved.push(pt);
                    }
                    let first = &resolved[0];
                    builder.push(
                        CoreAction::MouseDown {
                            target: Some(Target::Point(first.norm)),
                            button,
                        },
                        StepEffect::hold_button(button, first.frame),
                    );
                    if self.sleep_model == SleepModel::Real && self.stroke_settle_ms > 0 {
                        builder.push(
                            CoreAction::WaitMs((self.stroke_settle_ms / 2).max(1)),
                            StepEffect::default(),
                        );
                    }
                    for pt in &resolved[1..] {
                        builder.push(
                            CoreAction::Move {
                                target: Target::Point(pt.norm),
                            },
                            StepEffect::cursor(pt.frame),
                        );
                        if self.sleep_model == SleepModel::Real && self.stroke_settle_ms > 0 {
                            builder.push(
                                CoreAction::WaitMs(self.stroke_settle_ms),
                                StepEffect::default(),
                            );
                        }
                    }
                    builder.push(
                        CoreAction::MouseUp {
                            target: None,
                            button,
                        },
                        StepEffect::release_button(button),
                    );
                }
            }
            CommandKind::Scroll => {
                let (frame_x, frame_y) = if Self::has_xy(parsed) {
                    self.resolve_xy_with(parsed, spec.cursor)
                } else {
                    spec.cursor
                };
                let dx = parsed
                    .i32_field(&["dx", "delta_x", "scroll_x"])
                    .unwrap_or(0);
                let raw_dy = parsed
                    .i32_field(&["dy", "delta_y", "scroll_y"])
                    .unwrap_or(0);
                if raw_dy == 0 && dx != 0 {
                    return Err(CommandResult::failed(
                        command_id,
                        "unsupported_horizontal_scroll",
                    )
                    .with_message(
                        "CoreAction::Scroll only supports vertical scroll deltas.".to_owned(),
                    ));
                }
                let dy = raw_dy.clamp(MIN_SCROLL_DY, MAX_SCROLL_DY);
                let point = self.resolve_frame_point(command_id, frame_x, frame_y)?;
                pointer_guard_targets.push(point.desktop);
                builder.push(
                    CoreAction::Scroll {
                        target: Target::Point(point.norm),
                        delta: dy,
                    },
                    StepEffect::cursor(point.frame),
                );
            }
            CommandKind::Press => {
                if parsed.field("keys").and_then(Value::as_array).is_some() {
                    return self.plan_hotkey(command_id, parsed, spec);
                }
                let Some(key) = parsed
                    .str_field(&["key", "character", "name"])
                    .map(str::to_owned)
                else {
                    return Err(CommandResult::failed(command_id, "invalid_command")
                        .with_message("Invalid Skydive command: press requires key."));
                };
                keyboard_guard = true;
                let modifiers = extract_str_list(parsed.field("modifiers"));
                let chord = if modifiers.is_empty() {
                    vec![key]
                } else {
                    let mut keys = modifiers;
                    keys.push(key);
                    keys
                };
                builder.push(
                    CoreAction::Key { chord },
                    StepEffect::default(),
                );
            }
            CommandKind::Hotkey => {
                return self.plan_hotkey(command_id, parsed, spec);
            }
            CommandKind::Hold => {
                // Timed holds (`ms`/`duration_ms`) are never batch candidates
                // and run through `dispatch_inner`.
                let keys = Self::hold_keys(parsed);
                if keys.is_empty() {
                    let button = parsed
                        .implied_button
                        .unwrap_or_else(|| button_from_name(parsed.str_field(&["button"])));
                    let (frame_x, frame_y) = if Self::has_xy(parsed) {
                        self.resolve_xy_with(parsed, spec.cursor)
                    } else {
                        spec.cursor
                    };
                    let point = self.resolve_frame_point(command_id, frame_x, frame_y)?;
                    pointer_guard_targets.push(point.desktop);
                    builder.push(
                        CoreAction::MouseDown {
                            target: Some(Target::Point(point.norm)),
                            button,
                        },
                        StepEffect::hold_button(button, point.frame),
                    );
                    if self.sleep_model == SleepModel::Real && self.stroke_settle_ms > 0 {
                        builder.push(
                            CoreAction::WaitMs((self.stroke_settle_ms / 2).max(1)),
                            StepEffect::default(),
                        );
                    }
                } else {
                    keyboard_guard = true;
                    for key in &keys {
                        if builder
                            .spec
                            .held_modifiers
                            .iter()
                            .any(|held| same_held_key(held, key))
                        {
                            continue;
                        }
                        builder.push(
                            CoreAction::KeyDown { key: key.clone() },
                            StepEffect::hold_key(key.clone()),
                        );
                    }
                }
            }
            CommandKind::Release => {
                if let Some(key) = parsed
                    .str_field(&["key", "character", "name"])
                    .map(str::to_owned)
                {
                    builder.push(
                        CoreAction::KeyUp { key: key.clone() },
                        StepEffect::release_key(key),
                    );
                } else if let Some(button_name) = parsed.str_field(&["button"]) {
                    let button = button_from_name(Some(button_name));
                    builder.push(
                        CoreAction::MouseUp {
                            target: None,
                            button,
                        },
                        StepEffect::release_button(button),
                    );
                } else {
                    let keys: Vec<String> = spec.held_modifiers.iter().rev().cloned().collect();
                    for key in keys {
                        builder.push(
                            CoreAction::KeyUp { key: key.clone() },
                            StepEffect::release_key(key),
                        );
                    }
                    for button in spec.held_buttons.clone() {
                        builder.push(
                            CoreAction::MouseUp {
                                target: None,
                                button,
                            },
                            StepEffect::release_button(button),
                        );
                    }
                    builder.push(CoreAction::ReleaseAll, StepEffect::default());
                }
            }
            CommandKind::Text => {
                let Some(text) = parsed.str_field(&["text", "character"]).map(str::to_owned)
                else {
                    return Err(CommandResult::failed(command_id, "invalid_command")
                        .with_message("Invalid Skydive command: text requires text."));
                };
                if !text.is_empty() {
                    keyboard_guard = true;
                    builder.push(CoreAction::Text(text), StepEffect::default());
                }
            }
            CommandKind::Sleep => {
                let ms = parsed
                    .i32_field(&["ms", "duration_ms"])
                    .unwrap_or(300)
                    .clamp(0, 60_000) as u64;
                let effective = self.credited_ms(ms);
                builder.push(
                    CoreAction::WaitMs(effective),
                    StepEffect::wait_ms(effective),
                );
            }
            CommandKind::Wait => {
                let requested = parsed
                    .i32_field(&["ms", "duration_ms"])
                    .unwrap_or(300)
                    .clamp(0, 60_000) as u64;
                let ms = self.credited_ms(requested);
                builder.push(CoreAction::WaitMs(ms), StepEffect::wait_ms(ms));
            }
            other => {
                return Err(CommandResult::failed(command_id, "unsupported_command")
                    .with_message(format!("Unsupported command kind {:?}.", other.as_str())));
            }
        }

        Ok((
            CommandDraft {
                kind: parsed.kind,
                steps: builder.steps,
                primary_offset,
                pointer_guard_targets,
                keyboard_guard,
            },
            builder.spec,
        ))
    }

    fn plan_hotkey(
        &self,
        command_id: &str,
        parsed: &ParsedCommand,
        spec: &SpeculativeState,
    ) -> Result<(CommandDraft, SpeculativeState), CommandResult> {
        let keys = Self::key_list(parsed, "keys");
        if keys.is_empty() {
            return Err(CommandResult::failed(command_id, "invalid_command")
                .with_message("Invalid Skydive command: hotkey requires keys."));
        }
        let mut builder = DraftBuilder {
            steps: Vec::new(),
            spec: spec.clone(),
        };
        builder.push(CoreAction::Key { chord: keys }, StepEffect::default());
        Ok((
            CommandDraft {
                kind: parsed.kind,
                steps: builder.steps,
                primary_offset: 0,
                pointer_guard_targets: Vec::new(),
                keyboard_guard: true,
            },
            builder.spec,
        ))
    }

    /// Runs the [`ActionGuardSink`] for `draft` before the command is appended to
    /// a batch segment that already holds the `queued` pointer targets.
    fn validate_guards(
        &mut self,
        command_id: &str,
        draft: &CommandDraft,
        queued: &[(i32, i32)],
    ) -> Option<CommandResult> {
        if !draft.pointer_guard_targets.is_empty()
            && let Some(blocked) =
                self.guard_pointer_targets(command_id, &draft.pointer_guard_targets, queued)
        {
            return Some(blocked);
        }
        if draft.keyboard_guard {
            if let Some(blocked) = self.guard_keyboard_action(command_id) {
                return Some(blocked);
            }
        }
        None
    }

    fn drag_points(&self, parsed: &ParsedCommand, cursor: (i32, i32)) -> Vec<(i32, i32)> {
        parse_drag_points_unclamped(parsed, cursor)
            .into_iter()
            .map(|(x, y)| {
                (
                    x.clamp(0, self.max_frame_x()),
                    y.clamp(0, self.max_frame_y()),
                )
            })
            .collect()
    }

    fn key_list(parsed: &ParsedCommand, field: &str) -> Vec<String> {
        let from_array = extract_str_list(parsed.field(field));
        if !from_array.is_empty() {
            return from_array;
        }
        parsed
            .str_field(&[field, "key", "combo"])
            .map(|raw| {
                raw.split('+')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn apply_drag_interrupt_message(result: &mut CommandResult, kind: CommandKind) {
        if kind == CommandKind::Drag && result.status == CommandStatus::Interrupted {
            result.message = Some(
                "An interrupted command may have partially executed. Completed actions stay in effect."
                    .to_owned(),
            );
        }
    }

    fn apply_release_default_code(
        result: &mut CommandResult,
        kind: CommandKind,
        step_code: Option<&str>,
    ) {
        if kind == CommandKind::Release
            && result.status == CommandStatus::Failed
            && step_code.is_none()
        {
            result.code = Some("release_failed".to_owned());
        }
    }

    fn command_result_from_receipt(
        &self,
        command_id: &str,
        kind: CommandKind,
        receipt: &E1ActionReceipt,
        source_code: Option<&str>,
    ) -> CommandResult {
        let mut result = receipt_to_result(command_id, receipt, &self.clock);
        Self::apply_drag_interrupt_message(&mut result, kind);
        Self::apply_release_default_code(&mut result, kind, source_code);
        result
    }

    fn tail_result(&self, command_id: &str) -> CommandResult {
        if self.latched {
            CommandResult::interrupted(command_id, "emergency_stop")
                .with_message("Skydive execution is latched by emergency stop.")
        } else {
            CommandResult::skipped(command_id, "batch_step_failed")
                .with_message("Skipped because an earlier step in the batch did not execute.")
        }
    }

    /// Commits one step's state effect. Only `Executed` steps advance the
    /// cursor and held ledger; an aborted drag keeps its button held so a
    /// subsequent emergency stop releases it.
    fn commit_step_effect(&mut self, effect: &StepEffect, outcome: StepOutcome) {
        if let Some(drag) = effect.drag {
            match outcome {
                StepOutcome::Executed => {
                    self.held_buttons.retain(|held| *held != drag.button);
                    self.cursor = drag.to;
                }
                StepOutcome::Skipped | StepOutcome::Planned => {
                    self.held_buttons.retain(|held| *held != drag.button);
                }
                StepOutcome::Failed
                | StepOutcome::AppliedUnverified
                | StepOutcome::InFlightUnknown
                | StepOutcome::Interrupted => {
                    if !self.held_buttons.contains(&drag.button) {
                        self.held_buttons.push(drag.button);
                    }
                }
            }
            return;
        }
        if outcome != StepOutcome::Executed {
            return;
        }
        if let Some(cursor) = effect.cursor {
            self.cursor = cursor;
        }
        if let Some(key) = &effect.hold_key {
            if !self
                .held_modifiers
                .iter()
                .any(|held| same_held_key(held, key))
            {
                self.held_modifiers.push(key.clone());
            }
        }
        if let Some(key) = &effect.release_key {
            self.held_modifiers.retain(|held| !same_held_key(held, key));
        }
        if let Some(button) = effect.hold_button {
            if !self.held_buttons.contains(&button) {
                self.held_buttons.push(button);
            }
        }
        if let Some(button) = effect.release_button {
            self.held_buttons.retain(|held| *held != button);
        }
        if let Some(ms) = effect.wait_ms {
            if self.sleep_model == SleepModel::Virtual {
                self.virtual_elapsed_ms = self.virtual_elapsed_ms.saturating_add(ms);
            }
        }
    }

    /// Commits effects for the executed prefix and returns the index of the
    /// first step that did not report `Executed`.
    fn apply_step_outcomes(&mut self, steps: &[PlannedStep], receipts: &[StepReceipt]) -> Option<usize> {
        let halted_at = receipts
            .iter()
            .position(|step| step.outcome != StepOutcome::Executed);
        let limit = halted_at.map_or(steps.len(), |halted| halted + 1);
        for (step, receipt) in steps.iter().zip(receipts.iter()).take(limit) {
            self.commit_step_effect(&step.effect, receipt.outcome);
        }
        halted_at
    }

    /// Syncs the held-input ledger from an authoritative non-empty
    /// `BatchReceipt::held` snapshot; an empty snapshot is treated as
    /// unreported so completed-prefix effects stay authoritative.
    fn sync_held_from_batch(&mut self, held: &HeldInputs) {
        if !held.keys.is_empty() || !held.buttons.is_empty() {
            self.held_modifiers = held.keys.clone();
            self.held_buttons = held.buttons.clone();
        }
    }

    /// Maps one original Skydive command onto its per-step batch receipts.
    fn batch_command_result(
        &self,
        epoch: ExecutionEpoch,
        command: &PlannedCommand,
        halted_at: Option<usize>,
        receipts: &[StepReceipt],
    ) -> CommandResult {
        let succeeded = || {
            if command.start == command.end {
                CommandResult::succeeded(command.command_id.clone(), self.clock.next_ntp_ms())
            } else {
                let step = &receipts[command.primary_step];
                let receipt = E1ActionReceipt::from_step_receipt(epoch, step);
                self.command_result_from_receipt(
                    &command.command_id,
                    command.kind,
                    &receipt,
                    step.code.as_deref(),
                )
            }
        };
        match halted_at {
            None => succeeded(),
            Some(halted) => {
                if command.end <= halted {
                    succeeded()
                } else if halted < command.start {
                    self.tail_result(&command.command_id)
                } else {
                    let step = &receipts[halted];
                    let receipt = E1ActionReceipt::from_step_receipt(epoch, step);
                    self.command_result_from_receipt(
                        &command.command_id,
                        command.kind,
                        &receipt,
                        step.code.as_deref(),
                    )
                }
            }
        }
    }

    /// Submits the pending batch segment, commits completed-prefix state, and
    /// writes one [`CommandResult`] per original Skydive command.
    /// Returns `true` when any command in the segment failed or was interrupted.
    fn flush_segment(
        &mut self,
        segment: &mut Option<BatchSegment>,
        results: &mut [Option<CommandResult>],
    ) -> bool {
        let Some(seg) = segment.take() else {
            return false;
        };
        if seg.steps.is_empty() {
            for command in &seg.commands {
                results[command.result_index] = Some(CommandResult::succeeded(
                    command.command_id.clone(),
                    self.clock.next_ntp_ms(),
                ));
            }
            return false;
        }
        let has_move = seg
            .commands
            .iter()
            .any(|command| command.kind == CommandKind::Move);
        let motion_sync = if has_move {
            self.sync_move_motion(self.cursor_speed.resolve_motion(None))
        } else if self.last_synced_move_motion.is_some()
            && self.last_synced_move_motion != Some(divekit_contract::CursorMotionPolicy::Pacing)
        {
            // Never let a prior Move's cursor speed bleed into a subsequent Click/Drag batch (H04).
            self.sync_move_motion(divekit_contract::CursorMotionPolicy::Pacing)
        } else {
            Ok(())
        };
        if let Err(err) = motion_sync {
            for (i, command) in seg.commands.iter().enumerate() {
                results[command.result_index] = Some(if i == 0 {
                    CommandResult::failed(command.command_id.clone(), "cursor_motion_sync_failed")
                        .with_message(err.clone())
                } else {
                    self.tail_result(&command.command_id)
                });
            }
            return true;
        }
        let epoch = self.epoch;
        let effective_frame = self.effective_source_frame(seg.source_frame_id);
        // Route all frame-bound desktop segments (including single-step `move`/`click`/`press`)
        // through `CoreAction::Batch` so E1 executes in ~20ms without triggering per-step
        // `work.after` post-action screenshots or mutating `local_observation_id`.
        if seg.steps.len() == 1 && effective_frame.is_none() {
            let step = &seg.steps[0];
            let receipt =
                self.sink
                    .execute_with_frame(epoch, effective_frame, step.action.clone());
            self.record_e1_observation_advance(effective_frame, &receipt);
            let outcome = step_outcome_from_status(receipt.status);
            self.commit_step_effect(&step.effect, outcome);
            if !receipt.held_modifiers.is_empty() {
                self.held_modifiers = receipt.held_modifiers.clone();
            }
            let halted_at = (outcome != StepOutcome::Executed).then_some(0usize);
            for command in &seg.commands {
                let result = match halted_at {
                    None => {
                        if command.start <= 0 && 0 < command.end {
                            self.command_result_from_receipt(
                                &command.command_id,
                                command.kind,
                                &receipt,
                                receipt.code.as_deref(),
                            )
                        } else {
                            CommandResult::succeeded(
                                command.command_id.clone(),
                                self.clock.next_ntp_ms(),
                            )
                        }
                    }
                    Some(halted) => {
                        if command.end <= halted {
                            CommandResult::succeeded(
                                command.command_id.clone(),
                                self.clock.next_ntp_ms(),
                            )
                        } else if halted < command.start {
                            self.tail_result(&command.command_id)
                        } else {
                            self.command_result_from_receipt(
                                &command.command_id,
                                command.kind,
                                &receipt,
                                receipt.code.as_deref(),
                            )
                        }
                    }
                };
                results[command.result_index] = Some(result);
            }
            if let Some(ref tile_id) = seg.local_tile_id
                && let Some(ref surface) = self.surface_dispatch
            {
                if halted_at.is_none() {
                    surface.on_local_desktop_command_succeeded(tile_id, seg.grants_focus);
                } else {
                    surface.on_local_desktop_command_failed(tile_id, seg.grants_focus);
                }
            }
            return halted_at.is_some();
        }
        let actions: Vec<CoreAction> = seg.steps.iter().map(|step| step.action.clone()).collect();
        match self.sink.execute_batch(epoch, effective_frame, actions) {
            Ok(batch) => {
                let receipts = normalize_batch_items(&batch, seg.steps.len());
                let halted_at = self.apply_step_outcomes(&seg.steps, &receipts);
                self.sync_held_from_batch(&batch.held);
                if batch.cleanup.attempted && !batch.cleanup.confirmed {
                    tracing::warn!(
                        error = batch.cleanup.error.as_deref(),
                        "Skydive batch cleanup could not be confirmed"
                    );
                }
                for command in &seg.commands {
                    results[command.result_index] = Some(
                        self.batch_command_result(epoch, command, halted_at, &receipts),
                    );
                }
                if let Some(ref tile_id) = seg.local_tile_id
                    && let Some(ref surface) = self.surface_dispatch
                {
                    if halted_at.is_none() {
                        surface.on_local_desktop_command_succeeded(tile_id, seg.grants_focus);
                    } else {
                        surface.on_local_desktop_command_failed(tile_id, seg.grants_focus);
                    }
                }
                halted_at.is_some()
            }
            Err(receipt) => {
                let receipts = rejected_batch_receipts(seg.steps.len(), &receipt);
                let halted_at = self.apply_step_outcomes(&seg.steps, &receipts);
                if !receipt.held_modifiers.is_empty() {
                    self.held_modifiers = receipt.held_modifiers.clone();
                }
                for command in &seg.commands {
                    results[command.result_index] = Some(
                        self.batch_command_result(epoch, command, halted_at, &receipts),
                    );
                }
                if let Some(ref tile_id) = seg.local_tile_id
                    && let Some(ref surface) = self.surface_dispatch
                {
                    surface.on_local_desktop_command_failed(tile_id, seg.grants_focus);
                }
                true
            }
        }
    }

    /// Executes a single command whose expansion exceeds [`MAX_BATCH_STEPS`]
    /// by submitting consecutive chunks of at most `MAX_BATCH_STEPS` steps.
    fn execute_oversized_command(
        &mut self,
        command_id: &str,
        draft: &CommandDraft,
        source_frame_id: Option<u64>,
    ) -> CommandResult {
        let epoch = self.epoch;
        let mut primary_receipt: Option<E1ActionReceipt> = None;
        let mut primary_code: Option<String> = None;
        let mut step_offset = 0usize;
        let effective_frame = self.effective_source_frame(source_frame_id);
        if draft.kind == CommandKind::Move {
            if let Err(err) = self.sync_move_motion(self.cursor_speed.resolve_motion(None)) {
                return CommandResult::failed(command_id, "cursor_motion_sync_failed")
                    .with_message(err);
            }
        } else if self.last_synced_move_motion.is_some()
            && self.last_synced_move_motion != Some(divekit_contract::CursorMotionPolicy::Pacing)
            && let Err(err) = self.sync_move_motion(divekit_contract::CursorMotionPolicy::Pacing)
        {
            return CommandResult::failed(command_id, "cursor_motion_sync_failed")
                .with_message(err);
        }
        for chunk in draft.steps.chunks(MAX_BATCH_STEPS) {
            let actions: Vec<CoreAction> = chunk.iter().map(|step| step.action.clone()).collect();
            match self.sink.execute_batch(epoch, effective_frame, actions) {
                Ok(batch) => {
                    let receipts = normalize_batch_items(&batch, chunk.len());
                    let halted_at = self.apply_step_outcomes(chunk, &receipts);
                    self.sync_held_from_batch(&batch.held);
                    if let Some(halted) = halted_at {
                        let step = &receipts[halted];
                        let receipt = E1ActionReceipt::from_step_receipt(epoch, step);
                        return self.command_result_from_receipt(
                            command_id,
                            draft.kind,
                            &receipt,
                            step.code.as_deref(),
                        );
                    }
                    if primary_receipt.is_none()
                        && step_offset <= draft.primary_offset
                        && draft.primary_offset < step_offset + chunk.len()
                    {
                        let local = draft.primary_offset - step_offset;
                        let step = &receipts[local];
                        primary_receipt = Some(E1ActionReceipt::from_step_receipt(epoch, step));
                        primary_code = step.code.clone();
                    }
                    step_offset += chunk.len();
                }
                Err(receipt) => {
                    let outcome = step_outcome_from_status(receipt.status);
                    if let Some(first) = chunk.first() {
                        self.commit_step_effect(&first.effect, outcome);
                    }
                    if !receipt.held_modifiers.is_empty() {
                        self.held_modifiers = receipt.held_modifiers.clone();
                    }
                    return self.command_result_from_receipt(
                        command_id,
                        draft.kind,
                        &receipt,
                        receipt.code.as_deref(),
                    );
                }
            }
        }
        match primary_receipt {
            Some(receipt) => self.command_result_from_receipt(
                command_id,
                draft.kind,
                &receipt,
                primary_code.as_deref(),
            ),
            None => CommandResult::succeeded(command_id, self.clock.next_ntp_ms()),
        }
    }

    /// Sleeps the optional held-button stroke settle at the end of a move when
    /// running in `SleepModel::Real`. Returns `false` when interrupted.
    fn sleep_move_stroke_settle(&mut self) -> bool {
        if self.sleep_model == SleepModel::Real
            && self.stroke_settle_ms > 0
            && !self.held_buttons.is_empty()
        {
            return self.sleep_ms(self.stroke_settle_ms);
        }
        true
    }

    fn interrupted_move(&self, command_id: &str) -> CommandResult {
        CommandResult::interrupted(command_id, "emergency_stop")
            .with_message("Pointer move interrupted by emergency stop.")
    }

    /// Executes a `CommandKind::Move` as a single `CoreAction::Move`.
    ///
    /// The resolved [`CursorSpeedPolicy`] motion profile (or an explicit
    /// command `speed` override) is forwarded once to E1 through
    /// [`E1ControlSink::set_move_motion`]; E1 and its desktop driver own the
    /// only timed pointer travel. The dispatcher emits exactly one move and
    /// never splits it into samples or sleeps between them.
    fn do_move(&mut self, command_id: &str, parsed: &ParsedCommand) -> CommandResult {
        if let Some(StripIntercept::LocalCursorMove { cursor, result }) =
            self.try_intercept_thumbnail_strip(command_id, parsed, self.cursor)
        {
            self.cursor = cursor;
            return result;
        }
        let (frame_x, frame_y) = self.resolve_xy_with(parsed, self.cursor);
        let target = match self.resolve_frame_point(command_id, frame_x, frame_y) {
            Ok(point) => point,
            Err(result) => return result,
        };
        if let Some(blocked) = self.guard_pointer_targets(command_id, &[target.desktop], &[]) {
            return blocked;
        }

        let cmd_speed = Self::command_speed(parsed);
        let motion = self.cursor_speed.resolve_motion(cmd_speed);
        if let Err(err) = self.sync_move_motion(motion) {
            return CommandResult::failed(command_id, "cursor_motion_sync_failed")
                .with_message(err);
        }
        let receipt = self.execute_action(CoreAction::Move {
            target: Target::Point(target.norm),
        });
        let reset_err = if cmd_speed.is_some() {
            // Scope one-off explicit command `speed` strictly to this move (H04).
            self.sync_move_motion(divekit_contract::CursorMotionPolicy::Pacing)
                .err()
        } else {
            None
        };
        if receipt.status != E1ActionStatus::Succeeded {
            return self.command_result_from_receipt(
                command_id,
                CommandKind::Move,
                &receipt,
                receipt.code.as_deref(),
            );
        }
        self.cursor = target.frame;
        if let Some(err) = reset_err {
            return CommandResult::failed(command_id, "cursor_motion_sync_failed")
                .with_message(err);
        }
        if !self.sleep_move_stroke_settle() {
            return self.interrupted_move(command_id);
        }
        self.command_result_from_receipt(
            command_id,
            CommandKind::Move,
            &receipt,
            receipt.code.as_deref(),
        )
    }

    fn do_hold(&mut self, command_id: &str, parsed: &ParsedCommand) -> CommandResult {
        let auto_release_ms = parsed.i32_field(&["ms", "duration_ms"]);
        let keys = Self::hold_keys(parsed);
        if keys.is_empty() {
            // Mouse button hold: press at the target (or current) position via E1.
            let button = parsed
                .implied_button
                .unwrap_or_else(|| button_from_name(parsed.str_field(&["button"])));
            let (frame_x, frame_y) = if Self::has_xy(parsed) {
                self.resolve_xy_with(parsed, self.cursor)
            } else {
                self.cursor
            };
            let point = match self.resolve_frame_point(command_id, frame_x, frame_y) {
                Ok(point) => point,
                Err(result) => return result,
            };
            if let Some(blocked) = self.guard_pointer_targets(command_id, &[point.desktop], &[]) {
                return blocked;
            }
            if self.last_synced_move_motion.is_some()
                && self.last_synced_move_motion != Some(divekit_contract::CursorMotionPolicy::Pacing)
                && let Err(err) = self.sync_move_motion(divekit_contract::CursorMotionPolicy::Pacing)
            {
                return CommandResult::failed(command_id, "cursor_motion_sync_failed")
                    .with_message(err);
            }
            let receipt = self.execute_action(CoreAction::MouseDown {
                target: Some(Target::Point(point.norm)),
                button,
            });
            if receipt.status != E1ActionStatus::Succeeded {
                return receipt_to_result(command_id, &receipt, &self.clock);
            }
            if !self.held_buttons.contains(&button) {
                self.held_buttons.push(button);
            }
            self.cursor = point.frame;
            if let Some(ms) = auto_release_ms {
                if !self.sleep_for(ms.clamp(0, 60_000) as u64) {
                    return CommandResult::interrupted(command_id, "interrupted");
                }
                let release = self.execute_action(CoreAction::MouseUp {
                    target: None,
                    button,
                });
                if release.status != E1ActionStatus::Succeeded {
                    if !self.held_buttons.contains(&button) {
                        self.held_buttons.push(button);
                    }
                    return cleanup_failure_result(command_id, &release);
                }
                self.held_buttons.retain(|held| *held != button);
            }
            return CommandResult::succeeded(command_id, self.clock.next_ntp_ms());
        }
        if let Some(blocked) = self.guard_keyboard_action(command_id) {
            return blocked;
        }
        let mut newly_held = Vec::new();
        for key in &keys {
            if self
                .held_modifiers
                .iter()
                .any(|held| same_held_key(held, key))
            {
                continue;
            }
            let receipt = self.execute_action(CoreAction::KeyDown { key: key.clone() });
            if receipt.status != E1ActionStatus::Succeeded {
                return receipt_to_result(command_id, &receipt, &self.clock);
            }
            if !self
                .held_modifiers
                .iter()
                .any(|held| same_held_key(held, key))
            {
                self.held_modifiers.push(key.clone());
            }
            newly_held.push(key.clone());
        }
        if let Some(ms) = auto_release_ms {
            if !self.sleep_for(ms.clamp(0, 60_000) as u64) {
                return CommandResult::interrupted(command_id, "interrupted");
            }
            let mut failure: Option<E1ActionReceipt> = None;
            for key in newly_held.iter().rev() {
                let receipt = self.execute_action(CoreAction::KeyUp { key: key.clone() });
                if receipt.status == E1ActionStatus::Succeeded {
                    self.held_modifiers.retain(|held| !same_held_key(held, key));
                } else {
                    if !self
                        .held_modifiers
                        .iter()
                        .any(|held| same_held_key(held, key))
                    {
                        self.held_modifiers.push(key.clone());
                    }
                    if failure.is_none() {
                        failure = Some(receipt);
                    }
                }
            }
            if let Some(receipt) = failure {
                return cleanup_failure_result(command_id, &receipt);
            }
        }
        CommandResult::succeeded(command_id, self.clock.next_ntp_ms())
    }

    /// Releases every held modifier and mouse button in place, keeping any item
    /// whose release receipt was not `Succeeded` in the ledger.
    ///
    /// In-place release actions carry NO coordinates and intentionally omit any
    /// `source_frame_id` (`None`) so stale E1 observation revisions after
    /// `inspect` or screen changes can never reject stop/hangup/EOF cleanup.
    fn release_held_inputs_at(&mut self, epoch: ExecutionEpoch) -> Vec<E1ActionReceipt> {
        let mut receipts = Vec::new();
        let modifiers: Vec<String> = self.held_modifiers.iter().rev().cloned().collect();
        for key in modifiers {
            let receipt = self.sink.execute_with_frame(
                epoch,
                None,
                CoreAction::KeyUp { key: key.clone() },
            );
            if receipt.status == E1ActionStatus::Succeeded {
                self.held_modifiers.retain(|held| !same_held_key(held, &key));
            } else if !self
                .held_modifiers
                .iter()
                .any(|held| same_held_key(held, &key))
            {
                self.held_modifiers.push(key);
            }
            receipts.push(receipt);
        }
        let buttons = self.held_buttons.clone();
        for button in buttons {
            let receipt = self.sink.execute_with_frame(
                epoch,
                None,
                CoreAction::MouseUp {
                    target: None,
                    button,
                },
            );
            if receipt.status == E1ActionStatus::Succeeded {
                self.held_buttons.retain(|held| *held != button);
            } else if !self.held_buttons.contains(&button) {
                self.held_buttons.push(button);
            }
            receipts.push(receipt);
        }
        let release_all = self
            .sink
            .execute_with_frame(epoch, None, CoreAction::ReleaseAll);
        if release_all.status == E1ActionStatus::Succeeded {
            self.held_modifiers.clear();
            self.held_buttons.clear();
        }
        receipts.push(release_all);
        receipts
    }

    fn elapsed_since_last_command_ms(&self) -> u64 {
        if self.sleep_model == SleepModel::Virtual {
            return 0;
        }
        self.last_command_finished
            .map(|finished| u64::try_from(finished.elapsed().as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }

    fn credited_ms(&self, requested_ms: u64) -> u64 {
        if self.elapsed_credit {
            requested_ms.saturating_sub(self.elapsed_since_last_command_ms())
        } else {
            requested_ms
        }
    }

    /// Sleeps up to `requested_ms`, crediting elapsed time since the previous
    /// command when `elapsed_credit` is enabled.
    fn sleep_for(&mut self, requested_ms: u64) -> bool {
        let effective = self.credited_ms(requested_ms);
        self.sleep_ms(effective)
    }

    fn do_sleep(&mut self, command_id: &str, parsed: &ParsedCommand) -> CommandResult {
        let ms = parsed
            .i32_field(&["ms", "duration_ms"])
            .unwrap_or(300)
            .clamp(0, 60_000) as u64;
        if !self.sleep_for(ms) {
            return CommandResult::interrupted(command_id, "interrupted")
                .with_message("Sleep interrupted by emergency stop.");
        }
        CommandResult::succeeded(command_id, self.clock.next_ntp_ms())
    }

    fn do_wait(&mut self, command_id: &str, parsed: &ParsedCommand) -> CommandResult {
        let ms = if let Some(timestamp) = Self::wait_timestamp(parsed) {
            let remaining = timestamp.saturating_sub(self.clock.now_ntp_ms());
            remaining.clamp(0, 60_000) as u64
        } else {
            let requested = parsed
                .i32_field(&["ms", "duration_ms"])
                .unwrap_or(300)
                .clamp(0, 60_000) as u64;
            self.credited_ms(requested)
        };
        if ms > 0 && !self.sleep_ms(ms) {
            return CommandResult::interrupted(command_id, "interrupted")
                .with_message("Wait interrupted by emergency stop.");
        }
        CommandResult::succeeded(command_id, self.clock.next_ntp_ms())
    }

    /// Returns `false` when emergency stop interrupted the wait.
    fn sleep_ms(&mut self, ms: u64) -> bool {
        if self.cancel_flag.load(Ordering::SeqCst) || self.latched {
            return false;
        }
        match self.sleep_model {
            SleepModel::Virtual => {
                self.virtual_elapsed_ms = self.virtual_elapsed_ms.saturating_add(ms);
                true
            }
            SleepModel::Real => {
                let mut remaining = ms;
                while remaining > 0 {
                    if self.cancel_flag.load(Ordering::SeqCst) || self.latched {
                        return false;
                    }
                    let slice = remaining.min(10);
                    std::thread::sleep(Duration::from_millis(slice));
                    remaining -= slice;
                }
                !(self.cancel_flag.load(Ordering::SeqCst) || self.latched)
            }
        }
    }

    fn do_confirm(
        &mut self,
        command_id: &str,
        batch_seq: u64,
        inbound_order: (u64, usize),
        parsed: &ParsedCommand,
    ) -> CommandResult {
        let check_id = parsed
            .str_field(&["check_id", "checkId"])
            .map(str::to_owned)
            .unwrap_or_else(|| format!("chk_{}", &new_event_id()[4..]));
        let title = parsed
            .str_field(&["title"])
            .unwrap_or("Confirm action")
            .to_owned();
        let message = parsed
            .str_field(&["message", "text"])
            .unwrap_or("")
            .to_owned();
        let ms = parsed
            .i32_field(&["ms", "duration_ms"])
            .map(|value| value.clamp(0, 60_000) as u64);
        let request = ConfirmationRequest {
            command_id: command_id.to_owned(),
            inbound_order,
            check_id: Some(check_id.clone()),
            title,
            message,
            ms,
        };
        let started = Instant::now();
        let decision = self.confirmation.confirm(request);
        let wait_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.guardian_waits.push(GuardianWait {
            check_id,
            client_wait_ms: wait_ms,
        });
        let result = match decision {
            ConfirmationDecision::Confirmed(output) => {
                CommandResult::succeeded(command_id, self.clock.next_ntp_ms()).with_output(output)
            }
            ConfirmationDecision::Cancelled(output) => {
                let mut result = CommandResult::failed(command_id, "confirmation_cancelled");
                result.output = Some(output);
                result.message = Some("Confirmation was cancelled.".to_owned());
                result
            }
            ConfirmationDecision::Unavailable(reason) => {
                CommandResult::failed(command_id, "confirmation_unavailable").with_message(reason)
            }
        };
        if result.status != CommandStatus::Succeeded {
            // A rejected, cancelled, timed-out, or unavailable confirmation
            // fences every remaining command in the same batch.
            self.stop_current_batch(batch_seq);
        }
        result
    }

    fn do_cancel_confirmation(
        &mut self,
        command_id: &str,
        inbound_order: (u64, usize),
        parsed: &ParsedCommand,
    ) -> CommandResult {
        let target_id = confirm_cancel_target(&parsed.body);
        let started = Instant::now();
        let decision = self
            .confirmation
            .cancel_at(target_id.as_deref(), inbound_order);
        let wait_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.guardian_waits.push(GuardianWait {
            check_id: target_id.unwrap_or_else(|| command_id.to_owned()),
            client_wait_ms: wait_ms,
        });
        match decision {
            ConfirmationDecision::Confirmed(output) | ConfirmationDecision::Cancelled(output) => {
                CommandResult::succeeded(command_id, self.clock.next_ntp_ms()).with_output(output)
            }
            ConfirmationDecision::Unavailable(reason) => {
                CommandResult::failed(command_id, "confirmation_unavailable").with_message(reason)
            }
        }
    }

    /// Clears every overlay annotation and drives the injected render sink.
    pub fn clear_annotations(&mut self) -> Result<(), String> {
        self.ink.reset();
        if let Some(render) = self.overlay_sink.as_mut() {
            render.clear_annotations()?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Overlay commands (direct `freefall` `Ink` renderer)
    // ---------------------------------------------------------------------

    fn dispatch_overlay(
        &mut self,
        command_id: &str,
        kind: CommandKind,
        raw_command: &Value,
    ) -> CommandResult {
        match self.ink.apply_skydive_command(raw_command) {
            Ok(output) => {
                if let Some(render) = self.overlay_sink.as_mut() {
                    let render_result = if kind == CommandKind::ClearAnnotations {
                        render.clear_annotations()
                    } else if kind == CommandKind::CanvasList {
                        Ok(())
                    } else {
                        render.apply_overlay_in_bounds(&self.ink, raw_command, self.desktop_bounds)
                    };
                    if let Err(reason) = render_result {
                        return CommandResult::failed(command_id, "overlay_render_failed")
                            .with_message(reason);
                    }
                }
                let mut result = CommandResult::succeeded(command_id, self.clock.next_ntp_ms());
                result.output = output;
                result
            }
            Err(err) => self.overlay_error_result(command_id, &err),
        }
    }

    fn overlay_error_result(&self, command_id: &str, err: &InkError) -> CommandResult {
        let code = match err {
            InkError::CanvasListOverflow => "canvas_list_overflow",
            InkError::InvalidCommand(_) => "invalid_overlay_command",
            InkError::Render(_) => "overlay_render_failed",
        };
        CommandResult::failed(command_id, code).with_message(err.to_string())
    }

    // ---------------------------------------------------------------------
    // Task lifecycle commands
    // ---------------------------------------------------------------------

    fn dispatch_task(
        &mut self,
        command_id: &str,
        kind: CommandKind,
        parsed: &ParsedCommand,
    ) -> CommandResult {
        let Some(task_id) = parsed
            .str_field(&["task_id", "taskId", "id"])
            .map(str::to_owned)
        else {
            return CommandResult::failed(command_id, "invalid_command")
                .with_message("Invalid Skydive command: task lifecycle requires task_id.");
        };
        let state = match kind {
            CommandKind::Activate => TaskState::Active,
            CommandKind::Dismiss | CommandKind::Finish => TaskState::Done,
            _ => TaskState::Queued,
        };
        if kind == CommandKind::Finish {
            self.halted = true;
            self.close_reason.get_or_insert(CloseReason::ClientClosed);
        }
        let title = parsed.str_field(&["title"]).map(str::to_owned);
        let submission_id = parsed
            .str_field(&["submission_id", "submissionId"])
            .map(str::to_owned);
        let Some(store) = &self.state_store else {
            return CommandResult::failed(command_id, "state_store_unavailable")
                .with_message("SkydiveStateStore is not attached; task state was not persisted.");
        };
        let mut guard = match store.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match guard.apply_task_lifecycle(&task_id, state, title.as_deref(), submission_id.as_deref())
        {
            Ok(snapshot) => CommandResult::succeeded(command_id, self.clock.next_ntp_ms())
                .with_output(json!({
                    "task_id": task_id,
                    "state": state.as_str(),
                    "state_revision": snapshot.revision,
                })),
            Err(err) => CommandResult::failed(
                command_id,
                err.code().unwrap_or("task_state_error"),
            )
            .with_message(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skydive::protocol::build_command_results_json;

    #[derive(Default)]
    struct RecordingSink {
        actions: Vec<CoreAction>,
        held: Vec<String>,
        interrupt_next_drag: bool,
    }

    impl E1ControlSink for RecordingSink {
        fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
            let interrupted = self.interrupt_next_drag && matches!(action, CoreAction::Drag { .. });
            if interrupted {
                self.interrupt_next_drag = false;
            }
            self.actions.push(action);
            let status = if interrupted {
                E1ActionStatus::Interrupted
            } else {
                E1ActionStatus::Succeeded
            };
            E1ActionReceipt {
                epoch,
                status,
                code: None,
                detail: None,
                output: None,
                held_modifiers: self.held.clone(),
            }
        }
    }

    fn expected_norm(frame_x: i32, frame_y: i32) -> NormPoint {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        CoordMapper::new(bounds, bounds, (1280, 720), None)
            .expect("mapper")
            .frame_pixel_to_source_norm(frame_x, frame_y)
            .expect("norm point")
    }

    fn ready(id: &str, command: Value) -> ReadyCommand {
        ReadyCommand {
            batch_seq: 1,
            command_id: id.to_owned(),
            command,
            origin_epoch: ExecutionEpoch(1),
            source_frame_id: None,
            inbound_order: (1, 0),
        }
    }

    fn dispatcher(sink: RecordingSink) -> SkydiveDispatcher {
        let config = DispatcherConfig::new(
            1280,
            720,
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        )
        .with_sleep_model(SleepModel::Virtual);
        SkydiveDispatcher::new(config, Box::new(sink), Box::new(AutoElapsedConfirmation))
    }

    #[test]
    fn frame_mapping_preserves_negative_origin_and_pixel_centers() {
        let bounds = Rect {
            x: -1920,
            y: 0,
            width: 3840,
            height: 1080,
        };
        assert_eq!(
            map_frame_point_to_desktop(0, 0, 1920, 540, bounds),
            (-1919, 1)
        );
        assert_eq!(
            map_frame_point_to_desktop(1919, 539, 1920, 540, bounds),
            (1919, 1079)
        );
        // Full-desktop negative-origin mapping clamps at the exact pixel bounds.
        assert_eq!(
            map_frame_point_to_desktop(0, 0, 1920, 1080, bounds),
            (-1919, 0)
        );
        assert_eq!(
            map_frame_point_to_desktop(1919, 1079, 1920, 1080, bounds),
            (1919, 1079)
        );
    }

    #[test]
    fn emergency_stop_releases_in_place_and_bumps_epoch() {
        let mut disp = dispatcher(RecordingSink {
            interrupt_next_drag: true,
            ..RecordingSink::default()
        });
        let epoch = disp.epoch();
        assert_eq!(epoch, ExecutionEpoch(1));
        let hold = disp.dispatch(&ready("c_hold", json!({"type":"hold","key":"shift"})), epoch);
        assert_eq!(hold.status, CommandStatus::Succeeded);
        assert_eq!(disp.held_modifiers(), vec!["shift".to_owned()]);
        // Interrupted drag immediately releases held inputs in place per OpenDive contract.
        let drag = disp.dispatch(
            &ready("c_drag", json!({"type":"drag","from":{"x":100,"y":100},"to":{"x":400,"y":300}})),
            epoch,
        );
        assert_eq!(drag.status, CommandStatus::Interrupted);
        assert!(disp.held_buttons().is_empty());
        assert!(disp.held_modifiers().is_empty());

        // Re-hold both modifier and mouse button, then verify emergency_stop releases both in place.
        assert_eq!(
            disp.dispatch(&ready("c_hold_shift", json!({"type":"hold","key":"shift"})), epoch)
                .status,
            CommandStatus::Succeeded
        );
        assert_eq!(
            disp.dispatch(&ready("c_hold_btn", json!({"type":"hold","button":"left","x":120,"y":120})), epoch)
                .status,
            CommandStatus::Succeeded
        );
        assert_eq!(disp.held_modifiers(), vec!["shift".to_owned()]);
        assert_eq!(disp.held_buttons(), vec![MouseButton::Left]);

        let receipts = disp.emergency_stop();
        assert_eq!(disp.epoch(), ExecutionEpoch(2));
        assert!(disp.is_latched());
        assert!(disp.held_modifiers().is_empty());
        assert!(disp.held_buttons().is_empty());
        assert!(receipts.iter().any(|r| r.status == E1ActionStatus::Succeeded));
        // Verify no snap-back pointer movement was emitted by the stop itself.
        // (Checked by inspecting the recording sink actions below.)

        // While latched every command is rejected with emergency_stop, even
        // when it carries the old epoch or the newly bumped epoch.
        let latched_old = disp.dispatch(
            &ready("c_stale", json!({"type":"move","x":10,"y":10})),
            epoch,
        );
        assert_eq!(latched_old.status, CommandStatus::Interrupted);
        assert_eq!(latched_old.code.as_deref(), Some("emergency_stop"));
        let latched_new = disp.dispatch(
            &ready("c_latched", json!({"type":"move","x":10,"y":10})),
            disp.epoch(),
        );
        assert_eq!(latched_new.status, CommandStatus::Interrupted);
        assert_eq!(latched_new.code.as_deref(), Some("emergency_stop"));
        // Resuming requires a strictly newer epoch; older epochs are stale.
        assert!(!disp.resume_with_epoch(ExecutionEpoch(2)));
        assert!(disp.resume_with_epoch(ExecutionEpoch(3)));
        let stale = disp.dispatch(
            &ready("c_stale_after_resume", json!({"type":"move","x":10,"y":10})),
            ExecutionEpoch(2),
        );
        assert_eq!(stale.status, CommandStatus::Interrupted);
        assert_eq!(stale.code.as_deref(), Some("stale_epoch"));
        let resumed = disp.dispatch(
            &ready("c_resume", json!({"type":"move","x":10,"y":10})),
            ExecutionEpoch(3),
        );
        assert_eq!(resumed.status, CommandStatus::Succeeded);
    }

    #[test]
    fn emergency_stop_release_actions_do_not_move_pointer() {
        struct InspectableSink {
            actions: Arc<Mutex<Vec<CoreAction>>>,
        }
        impl E1ControlSink for InspectableSink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                if let Ok(mut guard) = self.actions.lock() {
                    guard.push(action);
                }
                E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Succeeded,
                    code: None,
                    detail: None,
                    output: None,
                    held_modifiers: Vec::new(),
                }
            }
        }
        let actions = Arc::new(Mutex::new(Vec::new()));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, Rect { x: -1920, y: 0, width: 3840, height: 1080 })
                .with_sleep_model(SleepModel::Virtual),
            Box::new(InspectableSink {
                actions: Arc::clone(&actions),
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let epoch = disp.epoch();
        let _ = disp.dispatch(
            &ready("c1", json!({"type":"move","x":100,"y":100})),
            epoch,
        );
        let _ = disp.dispatch(&ready("c2", json!({"type":"hold","key":"ctrl"})), epoch);
        let _ = disp.dispatch(
            &ready("c3", json!({"type":"drag","from":{"x":100,"y":100},"to":{"x":500,"y":400}})),
            epoch,
        );
        let count_before = actions.lock().map(|g| g.len()).unwrap_or(0);
        disp.emergency_stop();
        let recorded = actions.lock().expect("actions lock");
        for action in &recorded[count_before..] {
            assert!(
                matches!(
                    action,
                    CoreAction::KeyUp { .. }
                        | CoreAction::MouseUp { .. }
                        | CoreAction::ReleaseAll
                ),
                "emergency stop must only release in place, got {action:?}"
            );
        }
        assert!(recorded[count_before..]
            .iter()
            .any(|a| matches!(a, CoreAction::KeyUp { key } if key == "ctrl")));
        assert!(recorded[count_before..]
            .iter()
            .any(|a| matches!(a, CoreAction::ReleaseAll)));
    }

    #[test]
    fn the_guard_sees_queued_targets_until_their_batch_is_sent() {
        type Calls = Arc<Mutex<Vec<(Vec<(i32, i32)>, Vec<(i32, i32)>)>>>;
        struct Guard(Calls);
        impl ActionGuardSink for Guard {
            fn before_pointer_action(&mut self, _: i32, _: i32) -> Result<(), String> {
                unreachable!("the dispatcher passes whole commands")
            }
            fn before_pointer_targets(
                &mut self,
                targets: &[(i32, i32)],
                queued: &[(i32, i32)],
            ) -> Result<(), String> {
                self.0.lock().unwrap().push((targets.to_vec(), queued.to_vec()));
                Ok(())
            }
            fn before_keyboard_action(&mut self) -> Result<(), String> {
                Ok(())
            }
        }
        let calls = Calls::default();
        let mut disp =
            dispatcher(RecordingSink::default()).with_action_guard(Box::new(Guard(Arc::clone(&calls))));
        let results = disp.dispatch_slice(&[
            ready("c_click", json!({"type":"click","x":700,"y":400})),
            ready("c_drag", json!({"type":"drag","from":{"x":10,"y":10},"to":{"x":100,"y":100}})),
        ]);
        assert!(results.iter().all(|r| r.status == CommandStatus::Succeeded), "{results:?}");
        let _ = disp.dispatch_slice(&[ready("c_next", json!({"type":"click","x":10,"y":10}))]);

        let calls = calls.lock().unwrap();
        let [(click, none), (drag, queued), (_, after)] = &calls[..] else {
            panic!("unexpected guard calls {calls:?}")
        };
        assert_eq!((click.len(), none.len(), drag.len()), (1, 0, 2));
        assert_eq!(queued, click);
        assert!(after.is_empty(), "sent targets no longer matter: {after:?}");
    }

    #[test]
    fn results_json_carries_held_modifiers() {
        let mut disp = dispatcher(RecordingSink::default());
        let epoch = disp.epoch();
        let result = disp.dispatch(
            &ready("c_hold", json!({"type":"hold","keys":["ctrl","shift"]})),
            epoch,
        );
        let json = build_command_results_json(&[result], &disp.held_modifiers());
        let value: Value = serde_json::from_str(&json).expect("json");
        assert_eq!(value["type"], "computer.command.results");
        assert_eq!(value["held_modifiers"], json!(["ctrl", "shift"]));
    }

    #[test]
    fn scroll_dy_is_clamped_to_windows_range() {
        struct Capture(Arc<Mutex<Vec<CoreAction>>>);
        impl E1ControlSink for Capture {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                if let Ok(mut guard) = self.0.lock() {
                    guard.push(action);
                }
                E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Succeeded,
                    code: None,
                    detail: None,
                    output: None,
                    held_modifiers: Vec::new(),
                }
            }
        }
        let actions = Arc::new(Mutex::new(Vec::new()));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, Rect { x: 0, y: 0, width: 1920, height: 1080 })
                .with_sleep_model(SleepModel::Virtual),
            Box::new(Capture(Arc::clone(&actions))),
            Box::new(AutoElapsedConfirmation),
        );
        let epoch = disp.epoch();
        let result = disp.dispatch(
            &ready("c_scroll", json!({"type":"scroll","x":10,"y":10,"dy":99999,"dx":5})),
            epoch,
        );
        assert_eq!(result.status, CommandStatus::Succeeded);
        let recorded = actions.lock().expect("lock");
        assert_eq!(
            recorded.as_slice(),
            &[CoreAction::Scroll {
                target: Target::Point(expected_norm(10, 10)),
                delta: 32_767,
            }]
        );
        drop(recorded);

        // Horizontal-only and non-left drag commands are rejected explicitly
        // instead of being silently flattened onto vertical scroll / left drag.
        let horizontal = disp.dispatch(
            &ready("c_hscroll", json!({"type":"scroll","x":10,"y":10,"dy":0,"dx":4})),
            epoch,
        );
        assert_eq!(horizontal.status, CommandStatus::Failed);
        assert_eq!(
            horizontal.code.as_deref(),
            Some("unsupported_horizontal_scroll")
        );
        let right_drag = disp.dispatch(
            &ready(
                "c_rdrag",
                json!({"type":"drag","from":{"x":10,"y":10},"to":{"x":20,"y":20},"button":"right"}),
            ),
            epoch,
        );
        assert_eq!(right_drag.status, CommandStatus::Failed);
        assert_eq!(right_drag.code.as_deref(), Some("unsupported_drag_button"));
    }

    #[test]
    fn dispatch_slice_coalesces_presses_into_one_batch() {
        struct SingleExecuteSink {
            actions: Arc<Mutex<Vec<CoreAction>>>,
        }
        impl E1ControlSink for SingleExecuteSink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                self.actions
                    .lock()
                    .expect("actions lock")
                    .push(action);
                E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Succeeded,
                    code: None,
                    detail: None,
                    output: None,
                    held_modifiers: Vec::new(),
                }
            }
        }
        let actions = Arc::new(Mutex::new(Vec::new()));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, Rect { x: 0, y: 0, width: 1920, height: 1080 })
                .with_sleep_model(SleepModel::Virtual),
            Box::new(SingleExecuteSink {
                actions: Arc::clone(&actions),
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let ready_items = vec![
            ready("p1", json!({"type":"press","key":"a"})),
            ready("p2", json!({"type":"press","key":"b"})),
            ready("p3", json!({"type":"press","key":"c"})),
        ];
        let results = disp.dispatch_slice(&ready_items);
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.status == CommandStatus::Succeeded));
        let recorded = actions.lock().expect("actions lock");
        assert_eq!(
            recorded.as_slice(),
            &[CoreAction::Batch {
                steps: vec![
                    CoreAction::Key {
                        chord: vec!["a".to_owned()],
                    },
                    CoreAction::Key {
                        chord: vec!["b".to_owned()],
                    },
                    CoreAction::Key {
                        chord: vec!["c".to_owned()],
                    },
                ],
            }]
        );
    }

    /// Sink that records each `execute_batch` call and reports real per-step
    /// outcomes, optionally failing the first step.
    struct BatchSink {
        batches: Arc<Mutex<Vec<Vec<CoreAction>>>>,
        fail_first: bool,
    }

    impl E1ControlSink for BatchSink {
        fn execute(&mut self, epoch: ExecutionEpoch, _action: CoreAction) -> E1ActionReceipt {
            E1ActionReceipt {
                epoch,
                status: E1ActionStatus::Succeeded,
                code: None,
                detail: None,
                output: None,
                held_modifiers: Vec::new(),
            }
        }

        fn execute_batch(
            &mut self,
            _epoch: ExecutionEpoch,
            _source_frame_id: Option<u64>,
            steps: Vec<CoreAction>,
        ) -> Result<BatchReceipt, E1ActionReceipt> {
            self.batches
                .lock()
                .expect("batches lock")
                .push(steps.clone());
            let items = steps
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    let outcome = if !self.fail_first {
                        StepOutcome::Executed
                    } else if index == 0 {
                        StepOutcome::Failed
                    } else {
                        StepOutcome::Skipped
                    };
                    StepReceipt {
                        index,
                        outcome,
                        receipt: None,
                        code: (outcome == StepOutcome::Failed)
                            .then(|| "simulated_failure".to_owned()),
                        detail: None,
                    }
                })
                .collect();
            Ok(BatchReceipt {
                source_observation_id: 0,
                items,
                cleanup: divekit_contract::BatchCleanup::default(),
                held: HeldInputs::default(),
            })
        }
    }

    fn move_then_current_drag_slice() -> Vec<ReadyCommand> {
        vec![
            ready("m1", json!({"type":"move","x":100,"y":200})),
            ready(
                "d1",
                json!({"type":"drag","from":{"x":"+0","y":"+0"},"to":{"x":300,"y":400}}),
            ),
        ]
    }

    #[test]
    fn dispatch_slice_resolves_speculative_cursor_for_current_drag() {
        let batches = Arc::new(Mutex::new(Vec::new()));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, Rect { x: 0, y: 0, width: 1920, height: 1080 })
                .with_sleep_model(SleepModel::Virtual),
            Box::new(BatchSink {
                batches: Arc::clone(&batches),
                fail_first: false,
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let results = disp.dispatch_slice(&move_then_current_drag_slice());
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.status == CommandStatus::Succeeded));
        let batches = batches.lock().expect("batches lock");
        assert_eq!(batches.len(), 1, "move+drag must submit one batch");
        let expected_from = expected_norm(100, 200);
        let expected_to = expected_norm(300, 400);
        assert_eq!(
            batches[0],
            vec![
                CoreAction::Move {
                    target: Target::Point(expected_from),
                },
                CoreAction::Drag {
                    from: Target::Point(expected_from),
                    to: Target::Point(expected_to),
                },
            ]
        );
        assert_eq!(disp.cursor(), (300, 400));
    }

    #[test]
    fn dispatch_slice_skips_tail_and_keeps_cursor_when_first_step_fails() {
        let batches = Arc::new(Mutex::new(Vec::new()));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, Rect { x: 0, y: 0, width: 1920, height: 1080 })
                .with_sleep_model(SleepModel::Virtual),
            Box::new(BatchSink {
                batches: Arc::clone(&batches),
                fail_first: true,
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let initial_cursor = disp.cursor();
        assert_eq!(initial_cursor, (640, 360));
        let results = disp.dispatch_slice(&move_then_current_drag_slice());
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].status, CommandStatus::Failed);
        assert_eq!(results[0].code.as_deref(), Some("simulated_failure"));
        assert_eq!(results[1].status, CommandStatus::Skipped);
        assert_eq!(results[1].code.as_deref(), Some("batch_step_failed"));
        assert_eq!(disp.cursor(), initial_cursor, "cursor must not advance");
        assert_ne!(disp.cursor(), (300, 400));
        let batches = batches.lock().expect("batches lock");
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0][1],
            CoreAction::Drag {
                from: Target::Point(expected_norm(100, 200)),
                to: Target::Point(expected_norm(300, 400)),
            },
            "the drag must still resolve `current` to the speculative move target"
        );
    }

    #[test]
    fn wime04_canonical_modifier_ledger_matches_e1_aliases_and_keeps_sides_distinct() {
        /// Simulates E1's Win32 `Driver::canonical_key` returning canonical
        /// `Ctrl`/`Shift`/`Alt`/`Win` vs `RCtrl`/`RShift`/`RAlt`/`RWin` in `BatchReceipt::held`.
        struct CanonicalE1Sink {
            held_keys: Vec<String>,
            submitted: Arc<Mutex<Vec<CoreAction>>>,
        }
        impl CanonicalE1Sink {
            fn apply_step(&mut self, step: &CoreAction) {
                match step {
                    CoreAction::KeyDown { key } => {
                        let canon = canonical_held_key(key).to_owned();
                        if !self.held_keys.contains(&canon) {
                            self.held_keys.push(canon);
                        }
                    }
                    CoreAction::KeyUp { key } => {
                        let canon = canonical_held_key(key);
                        self.held_keys.retain(|k| k != canon);
                    }
                    CoreAction::ReleaseAll => self.held_keys.clear(),
                    _ => {}
                }
            }
        }
        impl E1ControlSink for CanonicalE1Sink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                self.apply_step(&action);
                self.submitted.lock().expect("lock").push(action);
                E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Succeeded,
                    code: None,
                    detail: None,
                    output: None,
                    held_modifiers: self.held_keys.clone(),
                }
            }
            fn execute_batch(
                &mut self,
                _epoch: ExecutionEpoch,
                source_frame_id: Option<u64>,
                steps: Vec<CoreAction>,
            ) -> Result<BatchReceipt, E1ActionReceipt> {
                let mut items = Vec::with_capacity(steps.len());
                for (index, step) in steps.into_iter().enumerate() {
                    self.apply_step(&step);
                    self.submitted.lock().expect("lock").push(step);
                    items.push(StepReceipt {
                        index,
                        outcome: StepOutcome::Executed,
                        receipt: None,
                        code: None,
                        detail: None,
                    });
                }
                Ok(BatchReceipt {
                    source_observation_id: source_frame_id.unwrap_or(0),
                    items,
                    cleanup: divekit_contract::BatchCleanup::default(),
                    held: HeldInputs {
                        keys: self.held_keys.clone(),
                        buttons: Vec::new(),
                    },
                })
            }
        }

        let submitted = Arc::new(Mutex::new(Vec::new()));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, Rect { x: 0, y: 0, width: 1920, height: 1080 })
                .with_sleep_model(SleepModel::Virtual),
            Box::new(CanonicalE1Sink {
                held_keys: Vec::new(),
                submitted: Arc::clone(&submitted),
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let epoch = disp.epoch();

        // Hold lowercase "ctrl" -> E1 canonicalizes to "Ctrl" in BatchReceipt::held.
        let r1 = disp.dispatch(&ready("h1", json!({"type":"hold","key":"ctrl"})), epoch);
        assert_eq!(r1.status, CommandStatus::Succeeded);
        assert_eq!(disp.held_modifiers(), vec!["Ctrl".to_owned()]);
        let ack: Value =
            serde_json::from_str(&build_command_results_json(&[r1], &disp.held_modifiers())).unwrap();
        assert_eq!(ack["held_modifiers"], json!(["ctrl"]));

        // Duplicate hold using alias "ControlLeft" must be deduplicated (no second KeyDown).
        let before_dup = submitted.lock().expect("lock").len();
        let r2 = disp.dispatch(
            &ready("h2", json!({"type":"hold","key":"ControlLeft"})),
            epoch,
        );
        assert_eq!(r2.status, CommandStatus::Succeeded);
        assert_eq!(submitted.lock().expect("lock").len(), before_dup);

        // Hold both Left and Right Shift via distinct aliases -> both stay distinct.
        let r3 = disp.dispatch(
            &ready("h3", json!({"type":"hold","keys":["ShiftLeft","RightShift"]})),
            epoch,
        );
        assert_eq!(r3.status, CommandStatus::Succeeded);
        assert_eq!(
            disp.held_modifiers(),
            vec!["Ctrl".to_owned(), "Shift".to_owned(), "RShift".to_owned()]
        );

        let mut held = disp.held_modifiers();
        held.extend(["AltGr", "alt", "MetaLeft", "RWin", "a", "F1"].map(str::to_owned));
        let ack: Value = serde_json::from_str(&build_command_results_json(&[r3], &held)).unwrap();
        assert_eq!(ack["held_modifiers"], json!(["ctrl", "shift", "option", "cmd"]));

        // Release left shift via alias "lshift" -> removes "Shift", keeps "RShift" & "Ctrl".
        let r4 = disp.dispatch(
            &ready("rel1", json!({"type":"release","key":"lshift"})),
            epoch,
        );
        assert_eq!(r4.status, CommandStatus::Succeeded);
        assert_eq!(
            disp.held_modifiers(),
            vec!["Ctrl".to_owned(), "RShift".to_owned()]
        );

        // Release remaining keys via aliases -> ledger empties cleanly (even when BatchReceipt::held is empty).
        let r5 = disp.dispatch(
            &ready("rel2", json!({"type":"release","key":"ctrl"})),
            epoch,
        );
        let r6 = disp.dispatch(
            &ready("rel3", json!({"type":"release","key":"ShiftRight"})),
            epoch,
        );
        assert_eq!(r5.status, CommandStatus::Succeeded);
        assert_eq!(r6.status, CommandStatus::Succeeded);
        assert!(
            disp.held_modifiers().is_empty(),
            "held_modifiers must be empty after alias releases, got {:?}",
            disp.held_modifiers()
        );
    }

    #[test]
    fn e1_observation_advance_does_not_fabricate_sent_frames() {
        struct AdvancingSink {
            next_obs: u64,
        }
        impl E1ControlSink for AdvancingSink {
            fn execute(&mut self, epoch: ExecutionEpoch, _action: CoreAction) -> E1ActionReceipt {
                self.next_obs += 1;
                E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Succeeded,
                    code: None,
                    detail: None,
                    output: Some(json!({ "observation_id": self.next_obs })),
                    held_modifiers: Vec::new(),
                }
            }
        }
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(
                1280,
                720,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
            )
            .with_sleep_model(SleepModel::Virtual),
            Box::new(AdvancingSink { next_obs: 50 }),
            Box::new(AutoElapsedConfirmation),
        );
        disp.set_require_verified_source_frame(true);
        disp.register_sent_frame(42);

        let mut cmd1 = ready("m1", json!({"type": "move", "x": 100, "y": 100}));
        cmd1.source_frame_id = Some(42);
        let r1 = disp.dispatch(&cmd1, disp.epoch());
        assert_eq!(r1.status, CommandStatus::Succeeded);

        // E1 advanced its local observation_id to 51, which was NEVER sent over WebRTC.
        // A command claiming source_frame_id=51 directly MUST still be rejected!
        let mut cmd_unsent = ready("m_unsent", json!({"type": "move", "x": 120, "y": 120}));
        cmd_unsent.source_frame_id = Some(51);
        let r_unsent = disp.dispatch(&cmd_unsent, disp.epoch());
        assert_eq!(r_unsent.status, CommandStatus::Failed);
        assert_eq!(r_unsent.code.as_deref(), Some("stale_or_unknown_frame"));
    }

    #[test]
    fn stroke_settle_is_opt_in_and_zero_by_default() {
        let batches_default = Arc::new(Mutex::new(Vec::new()));
        let mut disp_default = SkydiveDispatcher::new(
            DispatcherConfig::new(
                1280,
                720,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ),
            Box::new(BatchSink {
                batches: Arc::clone(&batches_default),
                fail_first: false,
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let slice = vec![
            ready("d0", json!({"type": "drag"})),
            ready("m1", json!({"type": "move", "x": 200, "y": 200})),
            ready("r0", json!({"type": "release"})),
        ];
        let res_default = disp_default.dispatch_slice(&slice);
        assert!(res_default.iter().all(|r| r.status == CommandStatus::Succeeded));
        let default_steps = &batches_default.lock().unwrap()[0];
        assert!(
            !default_steps
                .iter()
                .any(|step| matches!(step, CoreAction::WaitMs(_))),
            "default DispatcherConfig must inject 0 WaitMs steps: {default_steps:?}"
        );

        let batches_opt_in = Arc::new(Mutex::new(Vec::new()));
        let mut disp_opt_in = SkydiveDispatcher::new(
            DispatcherConfig::new(
                1280,
                720,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            )
            .with_stroke_settle_ms(16),
            Box::new(BatchSink {
                batches: Arc::clone(&batches_opt_in),
                fail_first: false,
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let res_opt_in = disp_opt_in.dispatch_slice(&slice);
        assert!(res_opt_in.iter().all(|r| r.status == CommandStatus::Succeeded));
        let opt_in_steps = &batches_opt_in.lock().unwrap()[0];
        assert!(
            opt_in_steps.contains(&CoreAction::WaitMs(8)),
            "opt-in stroke_settle_ms(16) must insert 8ms settle after MouseDown: {opt_in_steps:?}"
        );
        assert!(
            opt_in_steps.contains(&CoreAction::WaitMs(16)),
            "opt-in stroke_settle_ms(16) must insert 16ms settle after held Move: {opt_in_steps:?}"
        );
    }

    /// Sink recording plain `execute` actions and forwarded move motion.
    struct PointerSink {
        actions: Arc<Mutex<Vec<CoreAction>>>,
        motions: Arc<Mutex<Vec<divekit_contract::CursorMotionPolicy>>>,
    }

    impl E1ControlSink for PointerSink {
        fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
            self.actions.lock().expect("actions lock").push(action);
            E1ActionReceipt {
                epoch,
                status: E1ActionStatus::Succeeded,
                code: None,
                detail: None,
                output: None,
                held_modifiers: Vec::new(),
            }
        }

        fn set_move_motion(
            &mut self,
            motion: divekit_contract::CursorMotionPolicy,
        ) -> Result<(), String> {
            self.motions.lock().expect("motions lock").push(motion);
            Ok(())
        }
    }

    fn pointer_dispatcher(
        policy: CursorSpeedPolicy,
    ) -> (
        SkydiveDispatcher,
        Arc<Mutex<Vec<CoreAction>>>,
        Arc<Mutex<Vec<divekit_contract::CursorMotionPolicy>>>,
    ) {
        let actions = Arc::new(Mutex::new(Vec::new()));
        let motions = Arc::new(Mutex::new(Vec::new()));
        let config = DispatcherConfig::new(
            1280,
            720,
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        )
        .with_sleep_model(SleepModel::Virtual)
        .with_cursor_speed_policy(policy);
        let disp = SkydiveDispatcher::new(
            config,
            Box::new(PointerSink {
                actions: Arc::clone(&actions),
                motions: Arc::clone(&motions),
            }),
            Box::new(AutoElapsedConfirmation),
        );
        (disp, actions, motions)
    }

    fn move_to(disp: &mut SkydiveDispatcher, id: &str, x: i32, y: i32) -> CommandResult {
        disp.dispatch(
            &ready(id, json!({"type":"move","x":x,"y":y})),
            disp.epoch(),
        )
    }

    fn move_targets(actions: &Arc<Mutex<Vec<CoreAction>>>) -> Vec<NormPoint> {
        actions
            .lock()
            .expect("actions lock")
            .iter()
            .filter_map(|action| match action {
                CoreAction::Move {
                    target: Target::Point(point),
                } => Some(point.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn cursor_speed_policy_from_config_maps_modes_and_custom_zero() {
        assert_eq!(
            CursorSpeedPolicy::from_config("instant", 0),
            CursorSpeedPolicy::Instant
        );
        assert_eq!(
            CursorSpeedPolicy::from_config("FAST", 0),
            CursorSpeedPolicy::Instant
        );
        assert_eq!(
            CursorSpeedPolicy::from_config("balanced", 0),
            CursorSpeedPolicy::Balanced
        );
        assert_eq!(
            CursorSpeedPolicy::from_config("Careful", 0),
            CursorSpeedPolicy::Careful
        );
        assert_eq!(
            CursorSpeedPolicy::from_config("deliberate", 0),
            CursorSpeedPolicy::Careful
        );
        assert_eq!(
            CursorSpeedPolicy::from_config("custom", 500),
            CursorSpeedPolicy::Custom {
                points_per_sec: 500
            }
        );
        let custom_zero = CursorSpeedPolicy::from_config("custom", 0);
        assert_eq!(custom_zero, CursorSpeedPolicy::Instant);
        assert_eq!(
            CursorSpeedPolicy::from_config("unknown-mode", 0),
            CursorSpeedPolicy::Balanced
        );
        assert_eq!(CursorSpeedPolicy::default(), CursorSpeedPolicy::Instant);
        assert_eq!(
            divekit_contract::CursorMotionPolicy::default(),
            divekit_contract::CursorMotionPolicy::Pacing
        );

        assert_eq!(
            CursorSpeedPolicy::Instant.resolve_motion(None),
            divekit_contract::CursorMotionPolicy::Instant
        );
        assert_eq!(
            CursorSpeedPolicy::Balanced.resolve_motion(None),
            divekit_contract::CursorMotionPolicy::Logarithmic {
                points_per_sec: 5200.0
            }
        );
        assert_eq!(
            CursorSpeedPolicy::Careful.resolve_motion(None),
            divekit_contract::CursorMotionPolicy::Logarithmic {
                points_per_sec: 2600.0
            }
        );
        assert_eq!(
            CursorSpeedPolicy::Custom { points_per_sec: 0 }.resolve_motion(None),
            divekit_contract::CursorMotionPolicy::Instant
        );
        assert_eq!(
            CursorSpeedPolicy::Custom {
                points_per_sec: 750
            }
            .resolve_motion(None),
            divekit_contract::CursorMotionPolicy::Linear {
                points_per_sec: 750.0
            }
        );

        // An explicit positive command speed always selects linear motion,
        // even under the Instant preset; non-positive speeds select instant.
        assert_eq!(
            CursorSpeedPolicy::Instant.resolve_motion(Some(600.0)),
            divekit_contract::CursorMotionPolicy::Linear {
                points_per_sec: 600.0
            }
        );
        assert_eq!(
            CursorSpeedPolicy::Balanced.resolve_motion(Some(600.0)),
            divekit_contract::CursorMotionPolicy::Linear {
                points_per_sec: 600.0
            }
        );
        assert_eq!(
            CursorSpeedPolicy::Balanced.resolve_motion(Some(0.0)),
            divekit_contract::CursorMotionPolicy::Instant
        );
        assert_eq!(
            CursorSpeedPolicy::Balanced.resolve_motion(Some(-5.0)),
            divekit_contract::CursorMotionPolicy::Instant
        );
        assert_eq!(
            CursorSpeedPolicy::Balanced.resolve_motion(Some(f64::NAN)),
            divekit_contract::CursorMotionPolicy::Logarithmic {
                points_per_sec: 5200.0
            }
        );
    }

    #[test]
    fn preset_speeds_match_63a_calibration_at_600_points() {
        let balanced = CursorSpeedPolicy::Balanced.resolve_motion(None);
        let careful = CursorSpeedPolicy::Careful.resolve_motion(None);
        let balanced_secs = balanced.duration_secs(600.0);
        let careful_secs = careful.duration_secs(600.0);
        assert!(
            (balanced_secs - 0.115_384_6).abs() < 1e-4,
            "balanced 600pt must be ~115.38ms, got {:.5}s",
            balanced_secs
        );
        assert!(
            (careful_secs - 0.230_769_2).abs() < 1e-4,
            "careful 600pt must be ~230.77ms, got {:.5}s",
            careful_secs
        );
        assert!(careful_secs > balanced_secs);
        assert_eq!(balanced.duration_secs(0.0), 0.0);
        assert_eq!(balanced.duration_secs(-5.0), 0.0);
        assert_eq!(divekit_contract::CursorMotionPolicy::Instant.duration_secs(600.0), 0.0);
    }

    #[test]
    fn instant_cursor_speed_moves_large_distance_in_single_step_with_zero_delay() {
        let (mut disp, actions, _motions) = pointer_dispatcher(CursorSpeedPolicy::Instant);
        assert_eq!(move_to(&mut disp, "m_origin", 0, 0).status, CommandStatus::Succeeded);
        let moves_before = move_targets(&actions).len();
        let elapsed_before = disp.virtual_elapsed_ms();
        let result = move_to(&mut disp, "m_far", 1000, 600);
        assert_eq!(result.status, CommandStatus::Succeeded);
        let targets = move_targets(&actions)[moves_before..].to_vec();
        assert_eq!(targets, vec![expected_norm(1000, 600)]);
        assert_eq!(
            disp.virtual_elapsed_ms() - elapsed_before,
            0,
            "instant policy must add zero pacing delay"
        );
        assert_eq!(disp.cursor(), (1000, 600));
    }

    #[test]
    fn balanced_and_careful_moves_emit_single_e1_move_with_zero_dispatcher_sleep_and_forward_policy() {
        for (policy, expected_rate) in [
            (CursorSpeedPolicy::Balanced, 5200.0),
            (CursorSpeedPolicy::Careful, 2600.0),
        ] {
            let (mut disp, actions, motions) = pointer_dispatcher(policy);
            let result = move_to(&mut disp, "m_target", 600, 0);
            assert_eq!(result.status, CommandStatus::Succeeded, "policy {policy:?}");
            assert_eq!(
                disp.virtual_elapsed_ms(),
                0,
                "dispatcher must not pace or sleep moves itself for {policy:?}"
            );
            assert_eq!(disp.cursor(), (600, 0));

            let recorded = actions.lock().expect("actions lock");
            assert_eq!(
                recorded.as_slice(),
                &[CoreAction::Move {
                    target: Target::Point(expected_norm(600, 0)),
                }],
                "sink must receive exactly one CoreAction::Move for {policy:?}"
            );
            let forwarded = motions.lock().expect("motions lock");
            assert_eq!(
                forwarded.as_slice(),
                &[divekit_contract::CursorMotionPolicy::Logarithmic {
                    points_per_sec: expected_rate,
                }],
                "sink must receive the exact logarithmic policy for {policy:?}"
            );
        }
    }

    #[test]
    fn custom_linear_timing_is_not_capped_at_1_2_seconds() {
        let custom = CursorSpeedPolicy::Custom {
            points_per_sec: 200,
        }
        .resolve_motion(None);
        assert_eq!(
            custom,
            divekit_contract::CursorMotionPolicy::Linear {
                points_per_sec: 200.0
            }
        );
        let duration_secs = custom.duration_secs(600.0);
        assert!(
            (duration_secs - 3.0).abs() < 1e-9,
            "custom 200 pts/sec over 600pt must be 3.0s, got {duration_secs}s"
        );
        let explicit = CursorSpeedPolicy::Instant.resolve_motion(Some(600.0));
        assert!((explicit.duration_secs(600.0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn instant_preset_still_honors_explicit_command_speed_override() {
        let (mut disp, actions, motions) = pointer_dispatcher(CursorSpeedPolicy::Instant);
        let overridden = disp.dispatch(
            &ready("m_speed", json!({"type":"move","x":600,"y":0,"speed":600.0})),
            disp.epoch(),
        );
        assert_eq!(overridden.status, CommandStatus::Succeeded);
        let plain = move_to(&mut disp, "m_plain", 300, 200);
        assert_eq!(plain.status, CommandStatus::Succeeded);

        let recorded = actions.lock().expect("actions lock");
        assert_eq!(
            recorded.as_slice(),
            &[
                CoreAction::Move {
                    target: Target::Point(expected_norm(600, 0)),
                },
                CoreAction::Move {
                    target: Target::Point(expected_norm(300, 200)),
                },
            ],
            "each move must emit exactly one CoreAction::Move"
        );
        let forwarded = motions.lock().expect("motions lock");
        assert_eq!(
            forwarded.as_slice(),
            &[
                divekit_contract::CursorMotionPolicy::Linear {
                    points_per_sec: 600.0
                },
                divekit_contract::CursorMotionPolicy::Pacing,
                divekit_contract::CursorMotionPolicy::Instant,
            ],
            "explicit speed must be forwarded before its move, reset to Pacing right after, then plain moves use the preset"
        );
        assert_eq!(
            disp.virtual_elapsed_ms(),
            0,
            "dispatcher must not sleep for an explicit speed override"
        );
        assert_eq!(disp.cursor(), (300, 200));
    }

    #[test]
    fn balanced_move_joins_e1_batch_and_syncs_motion_before_submit() {
        let (mut disp, actions, motions) = pointer_dispatcher(CursorSpeedPolicy::Balanced);
        let results = disp.dispatch_slice(&[
            ready("m_batch", json!({"type":"move","x":100,"y":100})),
            ready("c_batch", json!({"type":"click","x":100,"y":100})),
        ]);
        assert!(results.iter().all(|r| r.status == CommandStatus::Succeeded));
        let recorded = actions.lock().expect("actions lock");
        assert_eq!(
            recorded.as_slice(),
            &[CoreAction::Batch {
                steps: vec![
                    CoreAction::Move {
                        target: Target::Point(expected_norm(100, 100)),
                    },
                    CoreAction::Click {
                        target: Target::Point(expected_norm(100, 100)),
                        button: MouseButton::Left,
                        count: 1,
                    },
                ],
            }],
            "a plain Balanced move must coalesce into the E1 batch"
        );
        let forwarded = motions.lock().expect("motions lock");
        assert_eq!(
            forwarded.as_slice(),
            &[divekit_contract::CursorMotionPolicy::Logarithmic {
                points_per_sec: 5200.0
            }]
        );
    }

    #[test]
    fn latched_dispatcher_skips_smooth_moves() {
        let (mut disp, actions, _motions) = pointer_dispatcher(CursorSpeedPolicy::Balanced);
        assert_eq!(move_to(&mut disp, "m_latched_pre", 0, 0).status, CommandStatus::Succeeded);
        let moves_before = move_targets(&actions).len();
        disp.emergency_stop();
        let latched = move_to(&mut disp, "m_after_stop", 1000, 600);
        assert_eq!(latched.status, CommandStatus::Interrupted);
        assert_eq!(latched.code.as_deref(), Some("emergency_stop"));
        assert_eq!(
            move_targets(&actions).len(),
            moves_before,
            "latched dispatcher must not emit moves"
        );
    }

    #[test]
    fn r2_h04_move_speed_does_not_bleed_into_next_click_batch_and_failed_sync_not_cached() {
        struct FlakyMotionSink {
            fail_first: bool,
            active_motion: divekit_contract::CursorMotionPolicy,
            motions: Arc<Mutex<Vec<divekit_contract::CursorMotionPolicy>>>,
            executed: Arc<Mutex<Vec<(CoreAction, divekit_contract::CursorMotionPolicy)>>>,
        }
        impl E1ControlSink for FlakyMotionSink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                self.executed
                    .lock()
                    .unwrap()
                    .push((action, self.active_motion));
                E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Succeeded,
                    code: None,
                    detail: None,
                    output: None,
                    held_modifiers: Vec::new(),
                }
            }
            fn set_move_motion(
                &mut self,
                motion: divekit_contract::CursorMotionPolicy,
            ) -> Result<(), String> {
                self.motions.lock().unwrap().push(motion);
                if self.fail_first {
                    self.fail_first = false;
                    return Err("transient ipc failure".into());
                }
                self.active_motion = motion;
                Ok(())
            }
        }

        let motions = Arc::new(Mutex::new(Vec::new()));
        let executed = Arc::new(Mutex::new(Vec::new()));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(
                1280,
                720,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            )
            .with_sleep_model(SleepModel::Virtual)
            .with_cursor_speed_policy(CursorSpeedPolicy::Balanced),
            Box::new(FlakyMotionSink {
                fail_first: true,
                active_motion: divekit_contract::CursorMotionPolicy::Pacing,
                motions: Arc::clone(&motions),
                executed: Arc::clone(&executed),
            }),
            Box::new(AutoElapsedConfirmation),
        );

        // First move fails set_move_motion -> MUST fail explicitly (never silently execute under stale Pacing!).
        let r1 = disp.dispatch_slice(&[ready("m1", json!({"type":"move","x":200,"y":200}))]);
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].status, CommandStatus::Failed);
        assert_eq!(r1[0].code.as_deref(), Some("cursor_motion_sync_failed"));
        assert!(
            executed.lock().unwrap().is_empty(),
            "failed motion sync must NOT execute Move under stale Pacing"
        );

        // Second move retries Balanced -> succeeds and executes Move under Logarithmic(5200).
        let r2 = disp.dispatch_slice(&[ready("m2", json!({"type":"move","x":400,"y":200}))]);
        assert_eq!(r2[0].status, CommandStatus::Succeeded);

        // Subsequent click-only batch resets motion to Pacing and executes Click under Pacing.
        let r3 = disp.dispatch_slice(&[ready("c1", json!({"type":"click","x":400,"y":200}))]);
        assert_eq!(r3[0].status, CommandStatus::Succeeded);

        let recorded = motions.lock().unwrap();
        assert_eq!(
            recorded.as_slice(),
            &[
                divekit_contract::CursorMotionPolicy::Logarithmic {
                    points_per_sec: 5200.0
                },
                divekit_contract::CursorMotionPolicy::Logarithmic {
                    points_per_sec: 5200.0
                },
                divekit_contract::CursorMotionPolicy::Pacing,
            ],
            "failed sync must retry on next move, and click-only batch must reset to Pacing"
        );
        let exec = executed.lock().unwrap();
        assert_eq!(exec.len(), 2);
        assert_eq!(
            exec[0].1,
            divekit_contract::CursorMotionPolicy::Logarithmic {
                points_per_sec: 5200.0
            }
        );
        assert_eq!(exec[1].1, divekit_contract::CursorMotionPolicy::Pacing);
    }

    #[test]
    fn r2_h04_sync_failure_skips_batch_tail_releases_held_and_never_leaks_explicit_speed() {
        struct ScriptedMotionSink {
            fail_on_call: Vec<usize>,
            call_idx: usize,
            active_motion: divekit_contract::CursorMotionPolicy,
            executed: Arc<Mutex<Vec<(CoreAction, divekit_contract::CursorMotionPolicy)>>>,
        }
        impl E1ControlSink for ScriptedMotionSink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                self.executed
                    .lock()
                    .unwrap()
                    .push((action, self.active_motion));
                E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Succeeded,
                    code: None,
                    detail: None,
                    output: None,
                    held_modifiers: Vec::new(),
                }
            }
            fn set_move_motion(
                &mut self,
                motion: divekit_contract::CursorMotionPolicy,
            ) -> Result<(), String> {
                self.call_idx += 1;
                if self.fail_on_call.contains(&self.call_idx) {
                    return Err(format!("scripted motion sync failure #{}", self.call_idx));
                }
                self.active_motion = motion;
                Ok(())
            }
        }

        // Case 1: `move(200,200) -> sleep(80) -> click` with prior held Shift;
        // first set_move_motion fails -> Move fails, Sleep+Click are Skipped (0 Clicks sent), Shift released!
        let executed1 = Arc::new(Mutex::new(Vec::new()));
        let mut disp1 = SkydiveDispatcher::new(
            DispatcherConfig::new(
                1280,
                720,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            )
            .with_sleep_model(SleepModel::Real)
            .with_cursor_speed_policy(CursorSpeedPolicy::Balanced),
            Box::new(ScriptedMotionSink {
                fail_on_call: vec![1],
                call_idx: 0,
                active_motion: divekit_contract::CursorMotionPolicy::Pacing,
                executed: Arc::clone(&executed1),
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let hold_res = disp1.dispatch_slice(&[ready("h_shift", json!({"type":"hold","key":"shift"}))]);
        assert_eq!(hold_res[0].status, CommandStatus::Succeeded);
        assert_eq!(disp1.held_modifiers(), &["shift".to_owned()]);
        executed1.lock().unwrap().clear();

        let batch_res = disp1.dispatch_slice(&[
            ready("m1", json!({"type":"move","x":200,"y":200})),
            ready("s1", json!({"type":"sleep","ms":80})),
            ready("c1", json!({"type":"click"})),
        ]);
        assert_eq!(batch_res.len(), 3);
        assert_eq!(batch_res[0].status, CommandStatus::Failed);
        assert_eq!(batch_res[0].code.as_deref(), Some("cursor_motion_sync_failed"));
        assert_eq!(batch_res[1].status, CommandStatus::Skipped);
        assert_eq!(batch_res[2].status, CommandStatus::Skipped);
        assert_eq!(batch_res[2].code.as_deref(), Some("batch_step_failed"));
        assert!(
            disp1.held_modifiers().is_empty(),
            "failed motion sync must release held shift modifier in place"
        );
        let actions1 = executed1.lock().unwrap();
        let saw_click = actions1.iter().any(|(a, _)| match a {
            CoreAction::Click { .. } => true,
            CoreAction::Batch { steps } => steps
                .iter()
                .any(|s| matches!(s, CoreAction::Click { .. })),
            _ => false,
        });
        assert!(!saw_click, "trailing Click must NOT execute after Move sync failure: {actions1:?}");
        let saw_release = actions1.iter().any(|(a, _)| {
            matches!(a, CoreAction::KeyUp { .. } | CoreAction::ReleaseAll)
                || matches!(a, CoreAction::Batch { steps } if steps.iter().any(|s| matches!(s, CoreAction::KeyUp { .. } | CoreAction::ReleaseAll)))
        });
        assert!(saw_release, "held shift must be released via E1 after Move sync failure: {actions1:?}");

        // Case 2: Explicit `move(200,200,speed=600) -> hold(left,700,300,ms=40)`:
        // call #1 sets Linear(600) (Ok), call #2 resets Pacing (Err) ->
        // Move preserves updated cursor (200,200) and reports cursor_motion_sync_failed,
        // trailing timed Hold is Skipped (NEVER inherits Linear(600)), and a subsequent
        // independent Hold retries Pacing (#3 Ok) and executes strictly under Pacing!
        let executed2 = Arc::new(Mutex::new(Vec::new()));
        let mut disp2 = SkydiveDispatcher::new(
            DispatcherConfig::new(
                1280,
                720,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            )
            .with_sleep_model(SleepModel::Virtual)
            .with_cursor_speed_policy(CursorSpeedPolicy::Balanced),
            Box::new(ScriptedMotionSink {
                fail_on_call: vec![2],
                call_idx: 0,
                active_motion: divekit_contract::CursorMotionPolicy::Pacing,
                executed: Arc::clone(&executed2),
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let r_explicit = disp2.dispatch_slice(&[
            ready("m_fast", json!({"type":"move","x":200,"y":200,"speed":600})),
            ready("h_timed", json!({"type":"hold","button":"left","x":700,"y":300,"ms":40})),
        ]);
        assert_eq!(r_explicit[0].status, CommandStatus::Failed);
        assert_eq!(r_explicit[0].code.as_deref(), Some("cursor_motion_sync_failed"));
        assert_eq!(r_explicit[1].status, CommandStatus::Skipped);
        assert_eq!(disp2.cursor(), (200, 200), "completed Move position must be preserved");
        {
            let exec2 = executed2.lock().unwrap();
            assert_eq!(exec2.len(), 1, "only Move should have executed, not Hold under Linear(600)");
            assert!(matches!(exec2[0].0, CoreAction::Move { .. }));
            assert_eq!(
                exec2[0].1,
                divekit_contract::CursorMotionPolicy::Linear {
                    points_per_sec: 600.0
                }
            );
        }

        // Next independent targeted Hold retries Pacing (#3 succeeds) and runs under Pacing.
        let r_next = disp2.dispatch_slice(&[ready(
            "h_next",
            json!({"type":"hold","button":"left","x":700,"y":300,"ms":40}),
        )]);
        assert_eq!(r_next[0].status, CommandStatus::Succeeded);
        let exec2 = executed2.lock().unwrap();
        let hold_down = exec2
            .iter()
            .find(|(a, _)| matches!(a, CoreAction::MouseDown { .. }))
            .expect("expected MouseDown on retry");
        assert_eq!(
            hold_down.1,
            divekit_contract::CursorMotionPolicy::Pacing,
            "independent Hold after failed Pacing reset must retry Pacing and never inherit Linear(600)"
        );
    }
}
