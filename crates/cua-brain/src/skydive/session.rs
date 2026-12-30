//! Non-blocking decoupled Skydive live session runtime.
//!
//! Ported from `freefall/src/session.rs:1-2,44-238,738-1362` (MIT) and
//! `OpenDive/src/core/session.rs:626-776` (MIT):
//! - Dedicated async receiver task continuously drains `SkydiveRtcTransport::recv_event`,
//!   records raw inbound events to `SessionRecorder`, resolves `computer.confirm.cancel`
//!   immediately via [`ConfirmHub`] before enqueueing, safely ignores `telemetry.frame`
//!   and unknown server events, and never blocks on desktop execution or sleeps.
//! - Dedicated async frame pump pushes the initial authoritative `Observe` baseline
//!   immediately and streams periodic `ObservePassive` previews (250 ms) without ever
//!   mutating E1's `local_observation_id`, refreshing the authoritative baseline on
//!   demand after desktop execution or `inspect`.
//! - Dedicated ordered executor thread processes one `computer.commands` slice at a time,
//!   deduplicates ready `command_id`s, aligns `SkydiveDispatcher` frame geometry with the
//!   actual encoded video frame, executes batches via `CoreAction::Batch`, sends a single
//!   aggregated `computer.command.results` ACK, and records every command outcome.
//! - Out-of-band emergency stop fires on a separate cancellation + E1 stop port without
//!   waiting behind any in-flight command, sleep, or confirmation dialog.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use divekit_contract::{ContentRect, Rect, StopReport};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::dispatcher::SkydiveDispatcher;
use super::display::DisplayStripLayout;
use super::focus::FocusPauseReason;
use super::surface::{SceneMap, ToolScheduleClass, classify_skydive_tool_call};
use super::protocol::{
    CloseReason, CommandResult, CommandStatus, MAX_EVENT_BYTES, ModifierNames, ProtocolError,
    ReadyCommand, build_result_frame, build_session_closed_json, parse_inbound_event,
};
use super::recorder::SessionRecorder;
use super::tools::{
    NegotiatedToolSet, SharedToolAuthorization, SkydiveToolCallRequest, SkydiveToolExecOutcome,
    SkydiveToolExecutor, ToolCallAdmission, ToolCallTracker,
};
use super::transport::{SkydiveRtcTransport, TransportEvent, VideoPixelFormat};
use super::{InboundAction, InboundProtocolEngine, SkydiveError, execute_ready_batch_scoped};

/// Default target video FPS for Skydive streaming (single source of truth).
pub const DEFAULT_VIDEO_FPS: u32 = 15;
/// Default interval between passive video frame pushes (`1 / DEFAULT_VIDEO_FPS`).
pub const DEFAULT_FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / DEFAULT_VIDEO_FPS as u64);
/// Default maximum video frame dimensions pushed to Skydive.
pub const DEFAULT_MAX_VIDEO_DIMENSIONS: (u32, u32) = (1280, 720);
/// Default H.264 target bitrate in bits per second.
pub const DEFAULT_VIDEO_BITRATE_BPS: u32 = 3_000_000;
/// Default maximum age of the latest confirmed WebRTC video-track delivery before
/// frame-dependent commands are gated. Relaxed to 30 s (and disableable via `None`)
/// so minor network jitter or static-frame periods do not falsely reject clicks,
/// while display/focus transition epochs (`B3-F3`) remain strictly enforced.
pub const DEFAULT_MEDIA_FRESHNESS_MAX_AGE: Duration = Duration::from_secs(30);
/// Bounded capacity of the ordered command work queue between receiver and executor.
const WORK_QUEUE_CAPACITY: usize = 256;

/// Default video patch tile size in pixels (`ceil(w/32) * ceil(h/32)`).
pub const DEFAULT_VIDEO_PATCH_SIZE: u32 = 32;
/// Default video patch budget (`ceil(1280/32) * ceil(720/32) = 40 * 23 = 920`).
pub const DEFAULT_VIDEO_PATCH_BUDGET: u64 = 920;
/// Default maximum concurrent asynchronous `tool.call` executions per session.
pub const DEFAULT_TOOL_CONCURRENCY_LIMIT: usize = 32;

/// Validation errors for [`SkydiveVideoConfig`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum VideoConfigError {
    #[error("Skydive video width must be an even integer >= 2 (got {0})")]
    InvalidWidth(u32),
    #[error("Skydive video height must be an even integer >= 2 (got {0})")]
    InvalidHeight(u32),
    #[error("Skydive video fps must be in 1..=30 (got {0})")]
    InvalidFps(u32),
    #[error("Skydive video bitrate_bps must be >= 100000 (got {0})")]
    InvalidBitrate(u32),
    #[error("Skydive video dimensions {width}x{height} require {patches} patches, exceeding budget {budget}")]
    PatchBudgetExceeded {
        patches: u64,
        budget: u64,
        width: u32,
        height: u32,
    },
}

/// Configurable Skydive video encoding & pacing parameters (single source of truth
/// shared across capture, frame pump, OpenH264 encoder, and `manifest.json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkydiveVideoConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub intra_frame_period: u32,
}

impl Default for SkydiveVideoConfig {
    fn default() -> Self {
        Self {
            width: DEFAULT_MAX_VIDEO_DIMENSIONS.0,
            height: DEFAULT_MAX_VIDEO_DIMENSIONS.1,
            fps: DEFAULT_VIDEO_FPS,
            bitrate_bps: DEFAULT_VIDEO_BITRATE_BPS,
            intra_frame_period: DEFAULT_VIDEO_FPS * 2,
        }
    }
}

impl SkydiveVideoConfig {
    /// Strictly validates video parameters without silently rewriting invalid input.
    ///
    /// - `width` and `height`: even integers `>= 2`
    /// - `fps`: `1..=60`
    /// - `bitrate_bps`: `0` (auto encoder bitrate) or `>= 100_000`
    /// - `intra_frame_period`: `0` (auto = `fps * 2`) or any positive frame count
    pub fn validate(&self) -> Result<(), VideoConfigError> {
        if self.width < 2 || self.width % 2 != 0 {
            return Err(VideoConfigError::InvalidWidth(self.width));
        }
        if self.height < 2 || self.height % 2 != 0 {
            return Err(VideoConfigError::InvalidHeight(self.height));
        }
        if self.fps == 0 || self.fps > 60 {
            return Err(VideoConfigError::InvalidFps(self.fps));
        }
        if self.bitrate_bps != 0 && self.bitrate_bps < 100_000 {
            return Err(VideoConfigError::InvalidBitrate(self.bitrate_bps));
        }
        Ok(())
    }

    /// Effective H.264 intra-frame (keyframe) interval in frames (`0` means auto = `fps * 2`).
    #[must_use]
    pub fn effective_intra_frame_period(&self) -> u32 {
        if self.intra_frame_period == 0 {
            self.fps.clamp(1, 60) * 2
        } else {
            self.intra_frame_period
        }
    }

    /// Computes the actual patch count `ceil(width / 32) * ceil(height / 32)`.
    #[must_use]
    pub fn patch_count(&self) -> u64 {
        u64::from(self.width.div_ceil(DEFAULT_VIDEO_PATCH_SIZE))
            * u64::from(self.height.div_ceil(DEFAULT_VIDEO_PATCH_SIZE))
    }

    /// Validates that `patch_count()` fits within `max_patches`.
    pub fn check_patch_budget(&self, max_patches: u64) -> Result<u64, VideoConfigError> {
        let patches = self.patch_count();
        if patches > max_patches {
            return Err(VideoConfigError::PatchBudgetExceeded {
                patches,
                budget: max_patches,
                width: self.width,
                height: self.height,
            });
        }
        Ok(patches)
    }

    /// Proportionally scales even `(width, height)` down so `patch_count() <= max_patches`.
    #[must_use]
    pub fn fit_within_patch_budget(self, max_patches: u64) -> Self {
        let mut cfg = self.normalized();
        if max_patches == 0 || cfg.patch_count() <= max_patches {
            return cfg;
        }
        let ratio = (max_patches as f64 / cfg.patch_count() as f64).sqrt();
        let mut w = (((cfg.width as f64 * ratio).floor() as u32) & !1).max(2);
        let mut h = (((cfg.height as f64 * ratio).floor() as u32) & !1).max(2);
        while u64::from(w.div_ceil(DEFAULT_VIDEO_PATCH_SIZE))
            * u64::from(h.div_ceil(DEFAULT_VIDEO_PATCH_SIZE))
            > max_patches
            && (w > 2 || h > 2)
        {
            if w >= h && w > 2 {
                w -= 2;
            } else if h > 2 {
                h -= 2;
            } else {
                break;
            }
        }
        cfg.width = w;
        cfg.height = h;
        cfg
    }

    /// Clamps dimensions to positive even numbers and FPS to `1..=60`.
    /// Preserves `bitrate_bps == 0` (auto encoder bitrate).
    #[must_use]
    pub fn normalized(self) -> Self {
        let width = (self.width.max(2) & !1).max(2);
        let height = (self.height.max(2) & !1).max(2);
        let fps = self.fps.clamp(1, 60);
        let bitrate_bps = if self.bitrate_bps == 0 {
            0
        } else {
            self.bitrate_bps.max(100_000)
        };
        let intra_frame_period = if self.intra_frame_period == 0 {
            fps * 2
        } else {
            self.intra_frame_period
        };
        Self {
            width,
            height,
            fps,
            bitrate_bps,
            intra_frame_period,
        }
    }

    #[must_use]
    pub fn frame_interval(&self) -> Duration {
        let fps = u64::from(self.fps.clamp(1, 60));
        Duration::from_nanos(1_000_000_000 / fps)
    }
}

// ---------------------------------------------------------------------------
// ConfirmHub (ported from `freefall/src/session.rs:44-238` MIT)
// ---------------------------------------------------------------------------

/// Confirmation prompt parsed from an inbound `computer.confirm` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmRequest {
    pub command_id: String,
    pub title: String,
    pub detail: Option<String>,
}

fn clean_single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_detail_text(text: &str) -> String {
    text.lines()
        .map(clean_single_line)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[must_use]
pub fn confirm_title(cmd: &Value) -> String {
    const TITLE_KEYS: &[&str] = &[
        "title",
        "prompt",
        "text",
        "message",
        "description",
        "action",
    ];
    TITLE_KEYS
        .iter()
        .find_map(|key| cmd[*key].as_str().map(clean_single_line))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Action confirmation requested".to_owned())
}

fn confirm_detail(cmd: &Value, title: &str) -> Option<String> {
    const DETAIL_KEYS: &[&str] = &[
        "description",
        "message",
        "body",
        "detail",
        "reason",
        "text",
        "action",
    ];
    DETAIL_KEYS
        .iter()
        .find_map(|key| cmd[*key].as_str().map(clean_detail_text))
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case(title))
}

impl ConfirmRequest {
    #[must_use]
    pub fn from_command(command_id: &str, cmd: &Value) -> Self {
        let title = confirm_title(cmd);
        let detail = confirm_detail(cmd, &title);
        Self {
            command_id: command_id.to_owned(),
            title,
            detail,
        }
    }
}

/// Terminal outcome of a pending confirmation tracked by [`ConfirmHub`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmOutcome {
    Approved,
    Denied,
    Canceled,
    TimedOut,
}

impl ConfirmOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Canceled => "canceled",
            Self::TimedOut => "timed_out",
        }
    }
}

struct PendingConfirm {
    command_id: String,
    alias_id: Option<String>,
    seq: (u64, usize),
    responder: oneshot::Sender<ConfirmOutcome>,
}

#[derive(Default)]
struct ConfirmHubState {
    latest_cancel_seq: (u64, usize),
    canceled_ids: HashSet<String>,
    pending: Option<PendingConfirm>,
}

/// Coordinates out-of-band `computer.confirm.cancel` and user approval/denial
/// between the non-blocking receive loop and the ordered command executor.
#[derive(Default)]
pub struct ConfirmHub {
    state: Mutex<ConfirmHubState>,
}

impl ConfirmHub {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &self,
        command_id: &str,
        seq: (u64, usize),
    ) -> Result<oneshot::Receiver<ConfirmOutcome>, ConfirmOutcome> {
        self.register_with_alias(command_id, None, seq)
    }

    /// Registers a pending confirmation keyed primarily by the inbound Skydive
    /// `command_id` and its true inbound `(message_seq, update_index)` ordering,
    /// with an optional secondary `check_id` alias.
    pub fn register_with_alias(
        &self,
        command_id: &str,
        alias_id: Option<&str>,
        seq: (u64, usize),
    ) -> Result<oneshot::Receiver<ConfirmOutcome>, ConfirmOutcome> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let alias_canceled = alias_id.is_some_and(|alias| state.canceled_ids.remove(alias));
        if seq < state.latest_cancel_seq || state.canceled_ids.remove(command_id) || alias_canceled {
            return Err(ConfirmOutcome::Canceled);
        }
        let (tx, rx) = oneshot::channel();
        if let Some(prev) = state.pending.replace(PendingConfirm {
            command_id: command_id.to_owned(),
            alias_id: alias_id.map(str::to_owned),
            seq,
            responder: tx,
        }) {
            let _ = prev.responder.send(ConfirmOutcome::Canceled);
        }
        Ok(rx)
    }

    pub fn resolve(&self, command_id: Option<&str>, approved: bool) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = state.pending.as_ref().is_some_and(|pending| {
            command_id.is_none_or(|id| {
                pending.command_id == id || pending.alias_id.as_deref() == Some(id)
            })
        });
        if !matches {
            return false;
        }
        if let Some(pending) = state.pending.take() {
            let outcome = if approved {
                ConfirmOutcome::Approved
            } else {
                ConfirmOutcome::Denied
            };
            let _ = pending.responder.send(outcome);
            return true;
        }
        false
    }

    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending
            .is_some()
    }

    /// Cancels a matching pending confirmation (or records a tombstone if the
    /// cancel arrives before the confirmation reaches the executor).
    pub fn cancel(&self, seq: (u64, usize), target_id: Option<&str>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(target_id) = target_id {
            if state.pending.as_ref().is_some_and(|pending| {
                (pending.command_id == target_id || pending.alias_id.as_deref() == Some(target_id))
                    && pending.seq < seq
            }) {
                if let Some(pending) = state.pending.take() {
                    let _ = pending.responder.send(ConfirmOutcome::Canceled);
                }
            } else {
                state.canceled_ids.insert(target_id.to_owned());
            }
            return;
        }
        if seq > state.latest_cancel_seq {
            state.latest_cancel_seq = seq;
        }
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.seq < seq)
            && let Some(pending) = state.pending.take()
        {
            let _ = pending.responder.send(ConfirmOutcome::Canceled);
        }
    }

    pub fn clear(&self, command_id: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.pending.as_ref().is_some_and(|pending| {
            pending.command_id == command_id || pending.alias_id.as_deref() == Some(command_id)
        }) {
            state.pending = None;
        }
    }
}

// ---------------------------------------------------------------------------
// MediaFreshness (ported from `freefall/src/session.rs:340-403` MIT)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MediaFreshnessState {
    epoch: u64,
    /// Minimum delivery epoch valid for the current target generation (`B3-F3`).
    /// Bumped on every display/focus switch so stale freshness from the previous
    /// screen/window can never authorize a late command on the new target.
    min_valid_epoch: u64,
    last_delivered_at: Option<Instant>,
    /// Highest cumulative pushed video frame sequence observed by this session.
    pushed_frames: u64,
    /// Highest `frames_sent` confirmed by `TransportEvent::VideoDelivered`.
    max_delivered_frames: u64,
    /// Wall-clock instant of the highest confirmed `VideoDelivered`.
    max_delivered_at: Option<Instant>,
    /// Minimum `frames_sent` that MUST be confirmed by `VideoDelivered` before
    /// the current target generation can accept frame-dependent input (`B3-F3`).
    required_frames_sent: u64,
    /// True from the instant a target transition starts until the new target's
    /// authoritative baseline frame has been pushed to the transport.
    awaiting_new_target_push: bool,
    /// Number of target-mutating tool calls already enqueued in `SessionWork`
    /// ahead of subsequent inbound commands, awaiting execution.
    pending_enqueued_transitions: usize,
}

/// Tracks confirmed WebRTC video-track delivery freshness (`freefall/src/session.rs:340-403`).
///
/// Strictly separated from E1's `observation_id`: only real video track write
/// completions (`TransportEvent::VideoDelivered`) whose `frames_sent` reaches
/// the active target generation's baseline frame sequence advance `epoch` and
/// `last_delivered_at` (`B3-F3`).
pub struct MediaFreshness {
    max_age: Duration,
    state: Mutex<MediaFreshnessState>,
}

impl MediaFreshness {
    #[must_use]
    pub fn new(max_age: Duration) -> Self {
        Self {
            max_age,
            state: Mutex::new(MediaFreshnessState::default()),
        }
    }

    fn lock_for_transition(state: &mut MediaFreshnessState) {
        state.last_delivered_at = None;
        state.min_valid_epoch = state.epoch.saturating_add(1);
        state.awaiting_new_target_push = true;
    }

    /// Locks freshness immediately at data-channel ingress when a target-mutating
    /// tool is enqueued onto `SessionWork`, preventing any subsequent command in
    /// the same burst from inheriting the previous target's delivery epoch (`B3-F3`).
    pub fn enqueue_target_transition(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_enqueued_transitions = state.pending_enqueued_transitions.saturating_add(1);
        Self::lock_for_transition(&mut state);
    }

    /// Balances [`Self::enqueue_target_transition`] when the ordered executor
    /// dequeues that `TargetToolCall` while keeping `awaiting_new_target_push` set.
    pub fn begin_dequeued_transition(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_enqueued_transitions = state.pending_enqueued_transitions.saturating_sub(1);
        Self::lock_for_transition(&mut state);
    }

    /// Invalidates prior-target delivery freshness at the start of an atomic
    /// display/focus target transition so no command stamped before the new
    /// target's video frame is actually delivered can execute (`B3-F3`).
    pub fn invalidate_for_transition(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::lock_for_transition(&mut state);
    }

    /// Records a passive video frame pushed on the current target generation.
    pub fn record_pushed_frame(&self, frame_seq: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pushed_frames = state.pushed_frames.max(frame_seq);
    }

    /// Records that the authoritative baseline frame for the new target generation
    /// was pushed at cumulative frame sequence `frame_seq` (`B3-F3`).
    ///
    /// Keeps freshness locked until `TransportEvent::VideoDelivered` confirms
    /// `frames_sent >= frame_seq` (or unlocks immediately if that confirmation
    /// already arrived while `push_video_*` was returning and no newer transition
    /// is queued).
    pub fn mark_target_frame_pushed(&self, frame_seq: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pushed_frames = state.pushed_frames.max(frame_seq);
        state.awaiting_new_target_push = false;
        state.required_frames_sent = state.required_frames_sent.max(frame_seq);
        if state.pending_enqueued_transitions == 0
            && state.max_delivered_frames >= state.required_frames_sent
            && state.required_frames_sent > 0
        {
            state.epoch = state.epoch.saturating_add(1).max(state.min_valid_epoch);
            state.last_delivered_at = state.max_delivered_at.or_else(|| Some(Instant::now()));
        }
    }

    /// Records one confirmed WebRTC video sample delivery carrying cumulative
    /// `frames_sent` at `Instant::now()`.
    ///
    /// Stale `VideoDelivered` events from pre-switch frames (`frames_sent < required_frames_sent`)
    /// or events arriving while a transition is still awaiting its new baseline push
    /// never advance `epoch` or unlock `last_delivered_at` (`B3-F3`).
    pub fn record_delivery_frame(&self, frames_sent: u64) -> u64 {
        self.record_delivery_frame_at(frames_sent, Instant::now())
    }

    /// Deterministic variant of [`Self::record_delivery_frame`] at explicit `now`.
    pub fn record_delivery_frame_at(&self, frames_sent: u64, now: Instant) -> u64 {
        if frames_sent == 0 {
            return self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .epoch;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if frames_sent >= state.max_delivered_frames {
            state.max_delivered_frames = frames_sent;
            state.max_delivered_at = Some(now);
        }
        if state.awaiting_new_target_push
            || state.pending_enqueued_transitions > 0
            || state.max_delivered_frames < state.required_frames_sent
        {
            return state.epoch;
        }
        state.epoch = state.epoch.saturating_add(1).max(state.min_valid_epoch);
        state.last_delivered_at = Some(now);
        state.epoch
    }

    /// Records one confirmed WebRTC video sample delivery at `Instant::now()`.
    pub fn record_delivery(&self) -> u64 {
        self.record_delivery_at(Instant::now())
    }

    /// Records one confirmed WebRTC video sample delivery at an explicit instant.
    pub fn record_delivery_at(&self, now: Instant) -> u64 {
        let next_frame = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .max_delivered_frames
                .saturating_add(1)
                .max(state.required_frames_sent)
        };
        self.record_delivery_frame_at(next_frame, now)
    }

    /// Returns the current delivery epoch when media is fresh at `Instant::now()`.
    #[must_use]
    pub fn fresh_epoch(&self) -> Option<u64> {
        self.fresh_epoch_at(Instant::now())
    }

    /// Returns the current delivery epoch when media is fresh at `now`.
    #[must_use]
    pub fn fresh_epoch_at(&self, now: Instant) -> Option<u64> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.awaiting_new_target_push
            || state.pending_enqueued_transitions > 0
            || state.epoch < state.min_valid_epoch
            || state.max_delivered_frames < state.required_frames_sent
        {
            return None;
        }
        let delivered = state.last_delivered_at?;
        if now.saturating_duration_since(delivered) <= self.max_age {
            Some(state.epoch)
        } else {
            None
        }
    }

    /// Authorizes a frame-dependent command at `Instant::now()` given the
    /// `ingress_epoch` stamped when the batch arrived on the data channel.
    pub fn authorize(&self, ingress_epoch: Option<u64>) -> Result<(), &'static str> {
        self.authorize_at(ingress_epoch, Instant::now())
    }

    /// Deterministic variant of [`Self::authorize`] at explicit `now`.
    ///
    /// Commands that arrived when no fresh video frame had been delivered
    /// (`ingress_epoch` is `None` or `< min_valid_epoch`) are never retroactively
    /// approved by a frame that completes delivery later while queued (`B3-F3`).
    pub fn authorize_at(
        &self,
        ingress_epoch: Option<u64>,
        now: Instant,
    ) -> Result<(), &'static str> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.awaiting_new_target_push
            || state.pending_enqueued_transitions > 0
            || state.epoch < state.min_valid_epoch
            || state.max_delivered_frames < state.required_frames_sent
        {
            return Err("no_video_frame_delivered");
        }
        let Some(delivered) = state.last_delivered_at else {
            return Err("no_video_frame_delivered");
        };
        match ingress_epoch {
            Some(epoch) if epoch > 0 && epoch >= state.min_valid_epoch => {
                if now.saturating_duration_since(delivered) <= self.max_age {
                    Ok(())
                } else {
                    Err("media_stream_stalled")
                }
            }
            _ => Err("media_stream_stalled"),
        }
    }
}

// ---------------------------------------------------------------------------
// Narrow ports for video capture and out-of-band emergency stop
// ---------------------------------------------------------------------------

/// Local-only timing telemetry for one captured video frame (recorded in
/// `SessionRecorder` JSONL; never sent over the Skydive protocol wire).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameCaptureTimings {
    pub backend: String,
    pub capture_ms: u64,
    pub resize_ms: u64,
    pub convert_ms: u64,
}

/// One captured desktop video frame (RGB24, I420, static repeat, or focus-paused sentinel)
/// with exact geometry metadata.
#[derive(Clone, Debug)]
pub struct CapturedVideoFrame {
    pub observation_id: u64,
    /// Full physical bounds of E1's authoritative source observation when different
    /// from [`Self::bounds`] (e.g. single-window WGC capture inside a monitor/desktop
    /// E1 observation; `B3-F1`). `None` means `source_bounds == bounds`.
    pub source_bounds: Option<Rect>,
    /// Physical ROI bounds represented by the active video content area.
    pub bounds: Rect,
    pub frame_width: u32,
    pub frame_height: u32,
    pub pixel_format: VideoPixelFormat,
    pub data: Vec<u8>,
    pub is_repeat: bool,
    pub timings: Option<FrameCaptureTimings>,
    /// Optional active video content rect inside the frame (single-window letterbox
    /// or multi-display main viewport).
    pub content_rect: Option<ContentRect>,
    /// Optional multi-display thumbnail strip hit-test layout (`main_with_strip`).
    pub strip_layout: Option<DisplayStripLayout>,
    /// Optional immutable multi-surface mosaic [`SceneMap`] paired 1:1 with this frame.
    /// `None` on standard single/multi-display desktop sessions.
    pub scene_map: Option<Arc<SceneMap>>,
    /// When `Some`, target window/app/display is lost/paused: zero pixels are sent
    /// to WebRTC and desktop input is paused without falling back to the desktop.
    pub focus_paused: Option<FocusPauseReason>,
    /// Signals that passive capture detected a target change (popup appear/disappear,
    /// window move/resize, DPI shift, or `FollowPointer` crossing displays) requiring
    /// an atomic safe generation transition (`B3-F3`).
    pub target_changed: bool,
    /// When `FollowPointer` crossed to another authorized display, carries the new
    /// monitor ID so the ordered executor performs the safe switch atomically.
    pub pending_monitor_switch: Option<String>,
}

impl CapturedVideoFrame {
    /// Builds a fresh RGB24 frame.
    #[must_use]
    pub fn rgb24(
        observation_id: u64,
        bounds: Rect,
        frame_width: u32,
        frame_height: u32,
        data: Vec<u8>,
    ) -> Self {
        Self {
            observation_id,
            source_bounds: None,
            bounds,
            frame_width,
            frame_height,
            pixel_format: VideoPixelFormat::Rgb24,
            data,
            is_repeat: false,
            timings: None,
            content_rect: None,
            strip_layout: None,
            scene_map: None,
            focus_paused: None,
            target_changed: false,
            pending_monitor_switch: None,
        }
    }

    /// Builds a fresh tightly packed I420 frame.
    #[must_use]
    pub fn i420(
        observation_id: u32,
        bounds: Rect,
        frame_width: u32,
        frame_height: u32,
        data: Vec<u8>,
    ) -> Self {
        Self {
            observation_id: u64::from(observation_id),
            source_bounds: None,
            bounds,
            frame_width,
            frame_height,
            pixel_format: VideoPixelFormat::I420,
            data,
            is_repeat: false,
            timings: None,
            content_rect: None,
            strip_layout: None,
            scene_map: None,
            focus_paused: None,
            target_changed: false,
            pending_monitor_switch: None,
        }
    }

    /// Marks this frame as a static repeat of the previously pushed frame
    /// (zero pixel payload re-upload over worker stdin).
    #[must_use]
    pub fn repeat(bounds: Rect, frame_width: u32, frame_height: u32) -> Self {
        Self {
            observation_id: 0,
            source_bounds: None,
            bounds,
            frame_width,
            frame_height,
            pixel_format: VideoPixelFormat::I420,
            data: Vec::new(),
            is_repeat: true,
            timings: None,
            content_rect: None,
            strip_layout: None,
            scene_map: None,
            focus_paused: None,
            target_changed: false,
            pending_monitor_switch: None,
        }
    }

    /// Builds a focus-paused sentinel frame that suppresses WebRTC video
    /// streaming and pauses desktop input (zero full-desktop fallback).
    #[must_use]
    pub fn paused(reason: FocusPauseReason) -> Self {
        Self {
            observation_id: 0,
            source_bounds: None,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            frame_width: 0,
            frame_height: 0,
            pixel_format: VideoPixelFormat::I420,
            data: Vec::new(),
            is_repeat: false,
            timings: None,
            content_rect: None,
            strip_layout: None,
            scene_map: None,
            focus_paused: Some(reason),
            target_changed: false,
            pending_monitor_switch: None,
        }
    }

    /// Builds a sentinel signaling that passive observation detected a target
    /// change (e.g. `FollowPointer` crossed displays or popup/geometry shifted)
    /// that must go through the atomic safe generation transition (`B3-F3`).
    #[must_use]
    pub fn target_transition(pending_monitor_switch: Option<String>) -> Self {
        Self {
            observation_id: 0,
            source_bounds: None,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            frame_width: 0,
            frame_height: 0,
            pixel_format: VideoPixelFormat::I420,
            data: Vec::new(),
            is_repeat: false,
            timings: None,
            content_rect: None,
            strip_layout: None,
            scene_map: None,
            focus_paused: None,
            target_changed: true,
            pending_monitor_switch,
        }
    }

    /// Attaches the full E1 observation source bounds when distinct from `bounds` (`B3-F1`).
    #[must_use]
    pub fn with_source_bounds(mut self, source_bounds: Rect) -> Self {
        self.source_bounds = Some(source_bounds);
        self
    }

    /// Marks this frame as belonging to a changed target requiring a fresh baseline.
    #[must_use]
    pub fn with_target_changed(mut self, changed: bool) -> Self {
        self.target_changed = changed;
        self
    }

    /// Attaches local capture/resize/color-conversion timing telemetry.
    #[must_use]
    pub fn with_timings(mut self, timings: FrameCaptureTimings) -> Self {
        self.timings = Some(timings);
        self
    }

    /// Attaches an active content sub-rectangle inside the frame.
    #[must_use]
    pub fn with_content_rect(mut self, content_rect: ContentRect) -> Self {
        self.content_rect = Some(content_rect);
        self
    }

    /// Attaches a multi-display thumbnail strip layout (`main_with_strip`).
    #[must_use]
    pub fn with_strip_layout(mut self, strip_layout: DisplayStripLayout) -> Self {
        self.strip_layout = Some(strip_layout);
        self
    }

    /// Attaches an immutable multi-surface mosaic [`SceneMap`].
    #[must_use]
    pub fn with_scene_map(mut self, scene_map: Arc<SceneMap>) -> Self {
        self.scene_map = Some(scene_map);
        self
    }
}

/// Active authoritative baseline frame known to E1 and Skydive.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameBaseline {
    pub observation_id: u64,
    pub source_bounds: Rect,
    pub bounds: Rect,
    pub frame_width: u32,
    pub frame_height: u32,
    pub content_rect: Option<ContentRect>,
    pub strip_layout: Option<DisplayStripLayout>,
    pub scene_map: Option<Arc<SceneMap>>,
}

/// Boxed future helper for session ports.
pub type SessionFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Desktop frame capture port injected by the host (`kikidive`).
pub trait FrameSource: Send + Sync {
    /// Captures an authoritative execution baseline (`CoreIpcRequest::Observe`),
    /// advancing E1's `local_observation_id`.
    fn capture_baseline(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>>;

    /// Captures a passive video streaming frame (`CoreIpcRequest::ObservePassive`),
    /// never mutating E1's `local_observation_id`.
    fn capture_passive(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>>;

    /// Switches the active captured monitor when running in multi-display mode.
    fn switch_display(&self, _monitor_id: &str) -> SessionFuture<'_, Result<(), String>> {
        Box::pin(async { Err("display_switch_unsupported".to_owned()) })
    }
}

/// Out-of-band emergency stop port backed by a dedicated E1 IPC connection.
pub trait EmergencyStopPort: Send + Sync {
    /// Immediately stops E1 and releases all held inputs in place.
    fn emergency_stop(&self) -> SessionFuture<'_, Result<StopReport, String>>;
}

/// Live user follow-up text injected directly into an active Skydive session's
/// WebRTC data channel (`input.text.append`), returning real delivery outcome.
pub struct UserTextFollowUp {
    pub text: String,
    pub submission_id: String,
    pub reply: oneshot::Sender<Result<(), String>>,
}

/// Optional Operator-mode session guard (design §4):
/// - enforces physical zero-input in `observe` mode;
/// - blocks stale native/surface inputs while a steer revision (`task_rev > ack_rev`) is unacknowledged;
/// - closes the session gracefully (`operator_completed`) once a terminal `send_user_message`
///   (`continue_work: false`) has been accepted and its `tool.result.submit` sent.
#[derive(Clone)]
pub struct OperatorSessionGuard {
    pub task_rev: Arc<AtomicU64>,
    pub ack_rev: Arc<AtomicU64>,
    pub observe_only: bool,
    pub is_terminal_accepted: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl OperatorSessionGuard {
    #[must_use]
    pub fn blocks_input(&self) -> bool {
        self.observe_only
            || self.task_rev.load(Ordering::Acquire) > self.ack_rev.load(Ordering::Acquire)
    }
}

/// Runtime options for [`run_decoupled_session`].
#[derive(Clone)]
pub struct DecoupledSessionConfig {
    pub frame_interval: Duration,
    pub max_video_width: u32,
    pub max_video_height: u32,
    pub timeout: Option<Duration>,
    /// Maximum age of the latest confirmed WebRTC video delivery before gating
    /// frame-dependent commands (`freefall/src/session.rs:340-403`).
    pub media_freshness_max_age: Option<Duration>,
    /// Negotiated `session.tools` set confirmed by `session.created`.
    pub negotiated_tools: Option<NegotiatedToolSet>,
    /// Active credential used only to scrub upstream error echoes.
    pub diagnostic_secret: Option<super::SecretString>,
    /// Optional live shared authorization handle supporting mid-session tool
    /// revocation (`B3-F6`). Takes precedence over `negotiated_tools` when set.
    pub tool_authorization: Option<SharedToolAuthorization>,
    /// Async executor for inbound `tool.call` events.
    pub tool_executor: Option<Arc<dyn SkydiveToolExecutor>>,
    /// Maximum number of concurrent in-flight `tool.call` executions.
    pub tool_concurrency_limit: usize,
    /// Escaped tool-result wire budget; zero uses the event channel limit.
    pub max_tool_result_bytes: usize,
    /// Video patch budget enforced on every pushed frame (`DEFAULT_MAX_VIDEO_PATCHES` = 920
    /// by default; set `None` only to explicitly opt out; `B3-F9`).
    pub max_patch_budget: Option<u64>,
    /// Whether desktop observation and outbound video frame capture are enabled.
    /// When `false` (`desktop_input = false`), zero E1 observations and zero outbound
    /// video frames are produced unless `has_video_source == Some(true)` (e.g. phone/camera mosaic).
    pub desktop_capture_enabled: bool,
    /// Optional explicit video uplink override decoupled from local desktop capture (§1.3).
    /// `None` preserves legacy behavior (`has_video_source == desktop_capture_enabled`).
    pub has_video_source: Option<bool>,
    /// Optional live channel delivering user follow-up messages onto this active
    /// Skydive session's WebRTC data channel (`input.text.append`).
    pub user_text_rx: Option<Arc<tokio::sync::Mutex<Option<mpsc::UnboundedReceiver<UserTextFollowUp>>>>>,
    /// Optional Operator-mode guard (`None` for ordinary interactive SkyDive sessions).
    pub operator_guard: Option<OperatorSessionGuard>,
}

impl std::fmt::Debug for DecoupledSessionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecoupledSessionConfig")
            .field("frame_interval", &self.frame_interval)
            .field("max_video_width", &self.max_video_width)
            .field("max_video_height", &self.max_video_height)
            .field("timeout", &self.timeout)
            .field("media_freshness_max_age", &self.media_freshness_max_age)
            .field("negotiated_tools", &self.negotiated_tools)
            .field("has_shared_tool_auth", &self.tool_authorization.is_some())
            .field("has_tool_executor", &self.tool_executor.is_some())
            .field("tool_concurrency_limit", &self.tool_concurrency_limit)
            .field("max_tool_result_bytes", &self.max_tool_result_bytes)
            .field("max_patch_budget", &self.max_patch_budget)
            .field("desktop_capture_enabled", &self.desktop_capture_enabled)
            .field("has_video_source", &self.has_video_source)
            .field("has_user_text_rx", &self.user_text_rx.is_some())
            .field("has_operator_guard", &self.operator_guard.is_some())
            .finish()
    }
}

impl Default for DecoupledSessionConfig {
    fn default() -> Self {
        Self {
            frame_interval: DEFAULT_FRAME_INTERVAL,
            max_video_width: DEFAULT_MAX_VIDEO_DIMENSIONS.0,
            max_video_height: DEFAULT_MAX_VIDEO_DIMENSIONS.1,
            timeout: None,
            media_freshness_max_age: Some(DEFAULT_MEDIA_FRESHNESS_MAX_AGE),
            negotiated_tools: None,
            diagnostic_secret: None,
            tool_authorization: None,
            tool_executor: None,
            tool_concurrency_limit: DEFAULT_TOOL_CONCURRENCY_LIMIT,
            max_tool_result_bytes: super::protocol::DEFAULT_TOOL_RESULT_BYTES,
            max_patch_budget: Some(DEFAULT_VIDEO_PATCH_BUDGET),
            desktop_capture_enabled: true,
            has_video_source: None,
            user_text_rx: None,
            operator_guard: None,
        }
    }
}

/// Counters and terminal reason returned when [`run_decoupled_session`] completes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecoupledSessionOutcome {
    pub commands_executed: usize,
    pub commands_succeeded: usize,
    pub commands_failed: usize,
    pub commands_skipped: usize,
    pub result_frames_sent: usize,
    pub frames_pushed: usize,
    pub unknown_events_ignored: usize,
    pub tool_calls_executed: usize,
    pub tool_results_sent: usize,
    pub tool_results_acked: usize,
    pub display_switches: usize,
    pub focus_pauses: usize,
    pub close_reason: String,
    pub stop_cleanup_confirmed: Option<bool>,
    pub stop_cleanup_error: Option<String>,
}

enum SessionWork {
    KeyboardModifiers(ModifierNames),
    RemoteBatch {
        seq: u64,
        ready: Vec<ReadyCommand>,
        safety_blocked: bool,
        ingress_media_epoch: Option<u64>,
        received_at: Instant,
    },
    TargetToolCall {
        req: SkydiveToolCallRequest,
        reply_tx: oneshot::Sender<SkydiveToolExecOutcome>,
    },
    OrderedToolCall {
        req: SkydiveToolCallRequest,
        reply_tx: oneshot::Sender<SkydiveToolExecOutcome>,
    },
    RemoteClear,
    ReleaseHeldInputs,
    FocusPaused(Option<FocusPauseReason>),
    RefreshTargetBaseline {
        switch_monitor_id: Option<String>,
    },
    StatusLabel(String),
    Shutdown,
}

struct TransitionGateGuard(Arc<AtomicBool>);

impl TransitionGateGuard {
    fn enter(flag: &Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(Arc::clone(flag))
    }
}

impl Drop for TransitionGateGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct SessionCounters {
    commands_executed: AtomicUsize,
    commands_succeeded: AtomicUsize,
    commands_failed: AtomicUsize,
    commands_skipped: AtomicUsize,
    result_frames_sent: AtomicUsize,
    frames_pushed: AtomicUsize,
    unknown_events_ignored: AtomicUsize,
    tool_calls_executed: AtomicUsize,
    tool_results_sent: AtomicUsize,
    tool_results_acked: AtomicUsize,
    display_switches: AtomicUsize,
    focus_pauses: AtomicUsize,
}

/// Runs the fully decoupled 3-task Skydive session loop over an already-connected
/// `transport` (after `session.created` has been verified).
///
/// - `stop_signal`: external cancellation token (Ctrl+C, HUD stop, or test trigger).
/// - `confirm_hub`: shared confirmation hub notified before queueing on `computer.confirm.cancel`.
/// - `recorder`: optional async redacted session recorder.
#[allow(clippy::too_many_arguments)]
pub async fn run_decoupled_session(
    transport: Arc<dyn SkydiveRtcTransport>,
    mut dispatcher: SkydiveDispatcher,
    frame_source: Arc<dyn FrameSource>,
    emergency_stop: Arc<dyn EmergencyStopPort>,
    confirm_hub: Arc<ConfirmHub>,
    recorder: Option<Arc<SessionRecorder>>,
    stop_signal: CancellationToken,
    config: DecoupledSessionConfig,
) -> Result<DecoupledSessionOutcome, SkydiveError> {
    let session_cancel = CancellationToken::new();
    let cancel_flag = dispatcher.interrupt_flag();
    let counters = Arc::new(SessionCounters::default());
    let baseline: Arc<RwLock<Option<FrameBaseline>>> = Arc::new(RwLock::new(None));
    let frame_wake = Arc::new(Notify::new());
    let inspect_idr_pending = Arc::new(AtomicBool::new(false));
    let close_reason_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let emergency_triggered = Arc::new(AtomicBool::new(false));
    let has_pushed_video = Arc::new(AtomicBool::new(false));
    let media_freshness = config
        .media_freshness_max_age
        .map(|max_age| Arc::new(MediaFreshness::new(max_age)));
    let state_store = dispatcher.state_store();
    let initial_epoch = dispatcher.epoch();
    let focus_paused_state: Arc<Mutex<Option<FocusPauseReason>>> = Arc::new(Mutex::new(None));
    let transition_gate = Arc::new(AtomicBool::new(false));
    let video_push_lock = Arc::new(tokio::sync::Mutex::new(()));
    let shared_tool_auth = if let Some(auth) = config.tool_authorization.clone() {
        auth
    } else if let Some(negotiated) = config.negotiated_tools.clone() {
        SharedToolAuthorization::new(negotiated)
    } else {
        SharedToolAuthorization::new(NegotiatedToolSet::default())
    };
    let tool_tracker = Arc::new(Mutex::new(
        ToolCallTracker::with_shared_auth(shared_tool_auth.clone())
            .with_max_tool_result_bytes(config.max_tool_result_bytes),
    ));
    let tool_executor = config.tool_executor.clone();
    let tool_semaphore = Arc::new(Semaphore::new(config.tool_concurrency_limit.max(1)));
    let tool_tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let max_patch_budget = config.max_patch_budget;

    let (work_tx, mut work_rx) = mpsc::channel::<SessionWork>(WORK_QUEUE_CAPACITY);

    let video_capture_enabled = config
        .has_video_source
        .unwrap_or(config.desktop_capture_enabled);

    // Push initial authoritative baseline frame whenever video capture is enabled.
    if video_capture_enabled {
        match push_baseline_frame(
            &transport,
            &frame_source,
            &baseline,
            &has_pushed_video,
            &focus_paused_state,
            &video_push_lock,
            &counters,
            media_freshness.as_deref(),
            recorder.as_deref(),
            config.max_video_width,
            config.max_video_height,
            max_patch_budget,
            false,
        )
        .await
        {
            Err(err) => {
                tracing::warn!(%err, "Initial Skydive baseline frame capture failed");
            }
            Ok(Some(paused_reason)) => {
                dispatcher.set_focus_paused(Some(paused_reason));
            }
            Ok(None) => {
                if let Ok(guard) = baseline.read()
                    && let Some(base) = guard.clone()
                {
                    dispatcher.update_frame_geometry_with_source(
                        base.frame_width,
                        base.frame_height,
                        base.source_bounds,
                        base.bounds,
                        base.content_rect,
                        base.strip_layout.clone(),
                    );
                    if let Some(ref scene) = base.scene_map {
                        dispatcher.sync_surface_scene(Arc::clone(scene));
                    }
                    dispatcher.register_sent_frame(base.observation_id);
                }
            }
        }
    }

    let rt_handle = tokio::runtime::Handle::current();

    // -----------------------------------------------------------------------
    // Task 1: Dedicated ordered command & target-transition executor thread
    // -----------------------------------------------------------------------
    let exec_transport = Arc::clone(&transport);
    let exec_source = Arc::clone(&frame_source);
    let exec_baseline = Arc::clone(&baseline);
    let exec_has_pushed = Arc::clone(&has_pushed_video);
    let exec_focus_paused = Arc::clone(&focus_paused_state);
    let exec_transition_gate = Arc::clone(&transition_gate);
    let exec_video_push_lock = Arc::clone(&video_push_lock);
    let exec_frame_wake = Arc::clone(&frame_wake);
    let exec_inspect_idr = Arc::clone(&inspect_idr_pending);
    let exec_counters = Arc::clone(&counters);
    let exec_recorder = recorder.clone();
    let exec_cancel = session_cancel.clone();
    let exec_close_reason = Arc::clone(&close_reason_slot);
    let exec_freshness = media_freshness.clone();
    let exec_tool_executor = tool_executor.clone();
    let exec_tool_auth = shared_tool_auth.clone();
    let exec_max_w = config.max_video_width;
    let exec_max_h = config.max_video_height;
    let exec_max_patch_budget = max_patch_budget;
    let exec_desktop_capture = video_capture_enabled;
    let exec_operator_guard = config.operator_guard.clone();

    let exec_join = tokio::task::spawn_blocking(move || {
        let mut last_synced_baseline: Option<FrameBaseline> =
            exec_baseline.read().ok().and_then(|g| g.clone());
        let mut last_registered_baseline: Option<u64> =
            last_synced_baseline.as_ref().map(|b| b.observation_id);

        let clear_shared_generation = |baseline: &Arc<RwLock<Option<FrameBaseline>>>,
                                       has_pushed: &Arc<AtomicBool>,
                                       freshness: &Option<Arc<MediaFreshness>>| {
            if let Ok(mut guard) = baseline.write() {
                *guard = None;
            }
            has_pushed.store(false, Ordering::Release);
            if let Some(f) = freshness {
                f.invalidate_for_transition();
            }
        };

        let mut deferred = None;
        let mut pre_close_cleanup_error: Option<String> = None;
        while let Some(work) = deferred.take().or_else(|| work_rx.blocking_recv()) {
            if exec_cancel.is_cancelled() {
                break;
            }
            match work {
                SessionWork::Shutdown => break,
                SessionWork::KeyboardModifiers(names) => dispatcher.modifier_names = names,
                SessionWork::StatusLabel(text) => {
                    if !text.is_empty() {
                        tracing::info!(label = %text, "Skydive label updated");
                    }
                    if let Some(ref rec) = exec_recorder {
                        rec.record_event("label.updated", json!({ "text": text }));
                    }
                }
                SessionWork::RemoteClear => {
                    if let Err(err) = dispatcher.clear_annotations() {
                        tracing::warn!(%err, "Skydive overlay annotation clear failed");
                    }
                }
                SessionWork::ReleaseHeldInputs => {
                    let _ = dispatcher.release_held_inputs_in_place();
                }
                SessionWork::FocusPaused(reason) => {
                    if reason.is_some() {
                        clear_shared_generation(&exec_baseline, &exec_has_pushed, &exec_freshness);
                        last_registered_baseline = None;
                        last_synced_baseline = None;
                    }
                    dispatcher.set_focus_paused(reason);
                }
                SessionWork::OrderedToolCall { req, reply_tx } => {
                    if let Some(ref guard) = exec_operator_guard
                        && guard.blocks_input()
                    {
                        let _ = dispatcher.release_held_inputs_in_place();
                        let (code, msg) = if guard.observe_only {
                            (
                                "observe_mode_no_input",
                                "Operator observe mode forbids all device input.".to_owned(),
                            )
                        } else {
                            (
                                "steer_ack_required",
                                format!(
                                    "Input blocked until latest steering rev {} is acknowledged via send_user_message.",
                                    guard.task_rev.load(Ordering::Acquire)
                                ),
                            )
                        };
                        let _ = reply_tx.send(SkydiveToolExecOutcome::failed(code, msg, false));
                        continue;
                    }
                    if !exec_tool_auth.is_authorized(&req.name) {
                        let _ = reply_tx.send(SkydiveToolExecOutcome::failed(
                            "tool_revoked",
                            format!("Tool {:?} authorization was revoked before execution.", req.name),
                            false,
                        ));
                        continue;
                    }
                    let Some(ref executor) = exec_tool_executor else {
                        let _ = reply_tx.send(SkydiveToolExecOutcome::failed(
                            "tool_executor_unavailable",
                            format!("No SkydiveToolExecutor configured for tool {:?}.", req.name),
                            false,
                        ));
                        continue;
                    };
                    let outcome = rt_handle.block_on(executor.execute_tool(req));
                    if matches!(outcome, SkydiveToolExecOutcome::Succeeded { .. })
                        && !exec_cancel.is_cancelled()
                    {
                        exec_frame_wake.notify_one();
                    }
                    let _ = reply_tx.send(outcome);
                }
                SessionWork::TargetToolCall { req, reply_tx } => {
                    if let Some(ref guard) = exec_operator_guard
                        && guard.blocks_input()
                        && req.name == "surface_manage"
                        && req
                            .arguments
                            .get("op")
                            .and_then(Value::as_str)
                            .is_some_and(|op| op.eq_ignore_ascii_case("focus"))
                    {
                        let _ = dispatcher.release_held_inputs_in_place();
                        let (code, msg) = if guard.observe_only {
                            (
                                "observe_mode_no_input",
                                "Operator observe mode forbids changing input focus.".to_owned(),
                            )
                        } else {
                            (
                                "steer_ack_required",
                                format!(
                                    "Focus switch blocked until latest steering rev {} is acknowledged via send_user_message.",
                                    guard.task_rev.load(Ordering::Acquire)
                                ),
                            )
                        };
                        let _ = reply_tx.send(SkydiveToolExecOutcome::failed(code, msg, false));
                        continue;
                    }
                    if let Some(ref f) = exec_freshness {
                        f.begin_dequeued_transition();
                    }
                    // Re-check live authorization right before executing (`B3-F6`).
                    if !exec_tool_auth.is_authorized(&req.name) {
                        let _ = reply_tx.send(SkydiveToolExecOutcome::failed(
                            "tool_revoked",
                            format!("Tool {:?} authorization was revoked before execution.", req.name),
                            false,
                        ));
                        continue;
                    }
                    let Some(ref executor) = exec_tool_executor else {
                        let _ = reply_tx.send(SkydiveToolExecOutcome::failed(
                            "tool_executor_unavailable",
                            format!("No SkydiveToolExecutor configured for tool {:?}.", req.name),
                            false,
                        ));
                        continue;
                    };

                    // Atomic target transition (`B3-F3`):
                    // 1) Gate passive pump -> 2) release inputs checked -> 3) clear baseline
                    // & freshness generation -> 4) execute target switch -> 5) push fresh
                    // authoritative IDR baseline -> 6) stamp real receipt & reopen input.
                    let _gate = TransitionGateGuard::enter(&exec_transition_gate);
                    let released_count = match dispatcher.invalidate_frames_and_release_inputs() {
                        Ok(receipts) => receipts.len(),
                        Err(err) => {
                            clear_shared_generation(
                                &exec_baseline,
                                &exec_has_pushed,
                                &exec_freshness,
                            );
                            last_registered_baseline = None;
                            last_synced_baseline = None;
                            dispatcher.set_focus_paused(Some(FocusPauseReason::TargetNotBound));
                            let _ = reply_tx.send(SkydiveToolExecOutcome::failed(
                                "input_release_failed",
                                format!("Failed confirming in-place input release before target switch: {err}"),
                                false,
                            ));
                            continue;
                        }
                    };
                    clear_shared_generation(&exec_baseline, &exec_has_pushed, &exec_freshness);
                    last_registered_baseline = None;
                    last_synced_baseline = None;

                    let mut outcome = rt_handle.block_on(executor.execute_tool(req.clone()));
                    if !matches!(outcome, SkydiveToolExecOutcome::Succeeded { .. }) {
                        // Target change failed; stay paused/unregistered until a valid baseline is restored.
                        dispatcher.set_focus_paused(Some(FocusPauseReason::TargetNotBound));
                        let _ = reply_tx.send(outcome);
                        continue;
                    }

                    if req.name == "switch_display" {
                        exec_counters
                            .display_switches
                            .fetch_add(1, Ordering::Relaxed);
                        if let Some(ref rec) = exec_recorder {
                            let target_id = req
                                .arguments
                                .get("display_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            rec.record_event(
                                "display.switched",
                                json!({ "monitor_id": target_id, "source": "tool" }),
                            );
                        }
                    }

                    if !exec_desktop_capture {
                        // Desktop capture is explicitly disabled (GAP-06): never invoke
                        // E1 baseline capture/observe after focus or target tool calls.
                        let _ = reply_tx.send(outcome);
                        continue;
                    }

                    match rt_handle.block_on(push_baseline_frame(
                        &exec_transport,
                        &exec_source,
                        &exec_baseline,
                        &exec_has_pushed,
                        &exec_focus_paused,
                        &exec_video_push_lock,
                        &exec_counters,
                        exec_freshness.as_deref(),
                        exec_recorder.as_deref(),
                        exec_max_w,
                        exec_max_h,
                        exec_max_patch_budget,
                        true,
                    )) {
                        Ok(Some(paused_reason)) => {
                            dispatcher.set_focus_paused(Some(paused_reason));
                            if let SkydiveToolExecOutcome::Succeeded { ref mut output, .. } = outcome
                                && let Ok(mut parsed) = serde_json::from_str::<Value>(output)
                                && let Some(obj) = parsed.as_object_mut()
                            {
                                obj.insert(
                                    "released_inputs_count".to_owned(),
                                    Value::from(released_count),
                                );
                                obj.insert("observation_id".to_owned(), Value::from(0u64));
                                obj.insert(
                                    "paused_reason".to_owned(),
                                    Value::String(paused_reason.as_str().to_owned()),
                                );
                                *output = parsed.to_string();
                            }
                        }
                        Ok(None) => {
                            dispatcher.set_focus_paused(None);
                            if let Ok(guard) = exec_baseline.read()
                                && let Some(base) = guard.clone()
                            {
                                dispatcher.update_frame_geometry_with_source(
                                    base.frame_width,
                                    base.frame_height,
                                    base.source_bounds,
                                    base.bounds,
                                    base.content_rect,
                                    base.strip_layout.clone(),
                                );
                                if let Some(ref scene) = base.scene_map {
                                    dispatcher.sync_surface_scene(Arc::clone(scene));
                                }
                                dispatcher.register_sent_frame(base.observation_id);
                                last_registered_baseline = Some(base.observation_id);
                                if let SkydiveToolExecOutcome::Succeeded {
                                    ref mut output, ..
                                } = outcome
                                    && let Ok(mut parsed) = serde_json::from_str::<Value>(output)
                                    && let Some(obj) = parsed.as_object_mut()
                                {
                                    obj.insert(
                                        "released_inputs_count".to_owned(),
                                        Value::from(released_count),
                                    );
                                    obj.insert(
                                        "observation_id".to_owned(),
                                        Value::from(base.observation_id),
                                    );
                                    obj.insert(
                                        "frame_width".to_owned(),
                                        Value::from(base.frame_width),
                                    );
                                    obj.insert(
                                        "frame_height".to_owned(),
                                        Value::from(base.frame_height),
                                    );
                                    *output = parsed.to_string();
                                }
                                last_synced_baseline = Some(base);
                            }
                        }
                        Err(err) => {
                            clear_shared_generation(
                                &exec_baseline,
                                &exec_has_pushed,
                                &exec_freshness,
                            );
                            dispatcher.set_focus_paused(Some(FocusPauseReason::TargetNotBound));
                            outcome = SkydiveToolExecOutcome::failed(
                                "baseline_refresh_failed",
                                format!("Target switched but authoritative baseline capture failed: {err}"),
                                true,
                            );
                        }
                    }
                    let _ = reply_tx.send(outcome);
                }
                SessionWork::RefreshTargetBaseline { switch_monitor_id } => {
                    let _gate = TransitionGateGuard::enter(&exec_transition_gate);
                    if let Err(err) = dispatcher.invalidate_frames_and_release_inputs() {
                        tracing::warn!(%err, "Failed releasing held inputs before target refresh; keeping inputs blocked");
                        clear_shared_generation(&exec_baseline, &exec_has_pushed, &exec_freshness);
                        last_registered_baseline = None;
                        last_synced_baseline = None;
                        dispatcher.set_focus_paused(Some(FocusPauseReason::TargetNotBound));
                        continue;
                    }
                    clear_shared_generation(&exec_baseline, &exec_has_pushed, &exec_freshness);
                    last_registered_baseline = None;
                    last_synced_baseline = None;
                    if let Some(ref monitor_id) = switch_monitor_id {
                        match rt_handle.block_on(exec_source.switch_display(monitor_id)) {
                            Ok(()) => {
                                exec_counters
                                    .display_switches
                                    .fetch_add(1, Ordering::Relaxed);
                                if let Some(ref rec) = exec_recorder {
                                    rec.record_event(
                                        "display.switched",
                                        json!({ "monitor_id": monitor_id, "source": "local" }),
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    monitor_id = %monitor_id,
                                    %err,
                                    "Skydive display switch failed; keeping inputs blocked"
                                );
                                dispatcher.set_focus_paused(Some(FocusPauseReason::TargetNotBound));
                                continue;
                            }
                        }
                    }
                    if !exec_desktop_capture {
                        continue;
                    }
                    match rt_handle.block_on(push_baseline_frame(
                        &exec_transport,
                        &exec_source,
                        &exec_baseline,
                        &exec_has_pushed,
                        &exec_focus_paused,
                        &exec_video_push_lock,
                        &exec_counters,
                        exec_freshness.as_deref(),
                        exec_recorder.as_deref(),
                        exec_max_w,
                        exec_max_h,
                        exec_max_patch_budget,
                        true,
                    )) {
                        Ok(Some(paused_reason)) => {
                            dispatcher.set_focus_paused(Some(paused_reason));
                        }
                        Ok(None) => {
                            dispatcher.set_focus_paused(None);
                            if let Ok(guard) = exec_baseline.read()
                                && let Some(base) = guard.clone()
                            {
                                dispatcher.update_frame_geometry_with_source(
                                    base.frame_width,
                                    base.frame_height,
                                    base.source_bounds,
                                    base.bounds,
                                    base.content_rect,
                                    base.strip_layout.clone(),
                                );
                                if let Some(ref scene) = base.scene_map {
                                    dispatcher.sync_surface_scene(Arc::clone(scene));
                                }
                                dispatcher.register_sent_frame(base.observation_id);
                                last_registered_baseline = Some(base.observation_id);
                                last_synced_baseline = Some(base);
                            }
                        }
                        Err(err) => {
                            tracing::warn!(%err, "Baseline refresh after target switch failed; keeping inputs blocked");
                            clear_shared_generation(
                                &exec_baseline,
                                &exec_has_pushed,
                                &exec_freshness,
                            );
                            dispatcher.set_focus_paused(Some(FocusPauseReason::TargetNotBound));
                        }
                    }
                }
                SessionWork::RemoteBatch {
                    seq,
                    mut ready,
                    safety_blocked,
                    ingress_media_epoch,
                    received_at,
                } => {
                    // Observe batches still need per-command ACKs, including mixed Inspect/write batches.
                    let observe_only = exec_operator_guard.as_ref().is_some_and(|g| g.observe_only);
                    if let Some(ref guard) = exec_operator_guard
                        && !observe_only && guard.blocks_input()
                    {
                        let _ = dispatcher.release_held_inputs_in_place();
                        if let Some(ref rec) = exec_recorder {
                            rec.record_event(
                                "operator.input_blocked",
                                json!({
                                    "seq": seq,
                                    "observe_only": guard.observe_only,
                                    "task_rev": guard.task_rev.load(Ordering::Acquire),
                                    "ack_rev": guard.ack_rev.load(Ordering::Acquire),
                                }),
                            );
                        }
                        continue;
                    }
                    let dequeue_at = Instant::now();
                    // Drain only the already queued part of one held stroke. The first
                    // edge, transition or different baseline stays next in FIFO order.
                    let mut last_seq = seq;
                    if !safety_blocked && dispatcher.continues_stroke(&ready[0], &ready) {
                        while let Ok(next) = work_rx.try_recv() {
                            match next {
                                SessionWork::RemoteBatch {
                                    seq: next_seq,
                                    ready: points,
                                    safety_blocked: false,
                                    ingress_media_epoch: next_epoch,
                                    ..
                                } if next_epoch == ingress_media_epoch
                                    && ready.len() + points.len() <= dispatcher.stroke_point_capacity()
                                    && dispatcher.continues_stroke(&ready[0], &points) =>
                                {
                                    last_seq = next_seq;
                                    ready.extend(points);
                                }
                                other => {
                                    deferred = Some(other);
                                    break;
                                }
                            }
                        }
                    }
                    let queue_wait_ms =
                        u64::try_from(dequeue_at.saturating_duration_since(received_at).as_millis())
                            .unwrap_or(u64::MAX);
                    let current_base = exec_baseline.read().ok().and_then(|guard| guard.clone());
                    if let Some(base) = current_base {
                        if last_synced_baseline.as_ref() != Some(&base) {
                            dispatcher.update_frame_geometry_with_source(
                                base.frame_width,
                                base.frame_height,
                                base.source_bounds,
                                base.bounds,
                                base.content_rect,
                                base.strip_layout.clone(),
                            );
                            if let Some(ref scene) = base.scene_map {
                                dispatcher.sync_surface_scene(Arc::clone(scene));
                            }
                            last_synced_baseline = Some(base.clone());
                        }
                        if last_registered_baseline != Some(base.observation_id) {
                            dispatcher.register_sent_frame(base.observation_id);
                            last_registered_baseline = Some(base.observation_id);
                        }
                    }

                    let dispatch_started = Instant::now();
                    let freshness_arg = exec_freshness
                        .as_deref()
                        .map(|f| (f, ingress_media_epoch));
                    let mut batch = execute_ready_batch_scoped(
                        &mut dispatcher,
                        &ready,
                        safety_blocked,
                        freshness_arg,
                        observe_only,
                    );
                    let dispatch_ms =
                        u64::try_from(dispatch_started.elapsed().as_millis()).unwrap_or(u64::MAX);

                    // Execute any local multi-display thumbnail switch ATOMICALLY BEFORE
                    // sending `computer.command.results` so the returned CommandResult
                    // reflects the real release/switch/recapture outcome (`B3-F3`).
                    let pending_switches = dispatcher.take_pending_display_switch_requests();
                    if let Some((switch_cmd_id, target_monitor)) = pending_switches.last().cloned()
                    {
                        let _gate = TransitionGateGuard::enter(&exec_transition_gate);
                        let switch_outcome: Result<(u64, usize), String> = (|| {
                            let released = dispatcher
                                .invalidate_frames_and_release_inputs()
                                .map_err(|err| format!("input_release_failed: {err}"))?;
                            clear_shared_generation(
                                &exec_baseline,
                                &exec_has_pushed,
                                &exec_freshness,
                            );
                            last_registered_baseline = None;
                            last_synced_baseline = None;

                            rt_handle
                                .block_on(exec_source.switch_display(&target_monitor))
                                .map_err(|err| format!("display_switch_failed: {err}"))?;
                            exec_counters
                                .display_switches
                                .fetch_add(1, Ordering::Relaxed);
                            if let Some(ref rec) = exec_recorder {
                                rec.record_event(
                                    "display.switched",
                                    json!({
                                        "command_id": switch_cmd_id,
                                        "monitor_id": target_monitor,
                                        "source": "thumbnail_strip",
                                    }),
                                );
                            }
                            if !exec_desktop_capture {
                                Ok((0, released.len()))
                            } else {
                                match rt_handle.block_on(push_baseline_frame(
                                    &exec_transport,
                                    &exec_source,
                                    &exec_baseline,
                                    &exec_has_pushed,
                                    &exec_focus_paused,
                                    &exec_video_push_lock,
                                    &exec_counters,
                                    exec_freshness.as_deref(),
                                    exec_recorder.as_deref(),
                                    exec_max_w,
                                    exec_max_h,
                                    exec_max_patch_budget,
                                    true,
                                )) {
                                    Ok(Some(paused_reason)) => {
                                        dispatcher.set_focus_paused(Some(paused_reason));
                                        Err(format!(
                                            "baseline_paused_after_switch: {}",
                                            paused_reason.as_str()
                                        ))
                                    }
                                    Ok(None) => {
                                        dispatcher.set_focus_paused(None);
                                        if let Ok(guard) = exec_baseline.read()
                                            && let Some(base) = guard.clone()
                                        {
                                            let obs_id = base.observation_id;
                                            dispatcher.update_frame_geometry_with_source(
                                                base.frame_width,
                                                base.frame_height,
                                                base.source_bounds,
                                                base.bounds,
                                                base.content_rect,
                                                base.strip_layout.clone(),
                                            );
                                            if let Some(ref scene) = base.scene_map {
                                                dispatcher.sync_surface_scene(Arc::clone(scene));
                                            }
                                            dispatcher.register_sent_frame(obs_id);
                                            last_registered_baseline = Some(obs_id);
                                            last_synced_baseline = Some(base);
                                            Ok((obs_id, released.len()))
                                        } else {
                                            Err("baseline_missing_after_switch".to_owned())
                                        }
                                    }
                                    Err(err) => Err(format!("baseline_refresh_failed: {err}")),
                                }
                            }
                        })();

                        let mut mutated_result = false;
                        for res in &mut batch.results {
                            if res.command_id == switch_cmd_id {
                                mutated_result = true;
                                match &switch_outcome {
                                    Ok((obs_id, released_count)) => {
                                        *res = CommandResult::succeeded(
                                            &switch_cmd_id,
                                            res.timestamp.unwrap_or(0),
                                        )
                                        .with_message(format!(
                                            "Switched local display view to {target_monitor}"
                                        ))
                                        .with_output(json!({
                                            "local_display_switch": target_monitor,
                                            "forwarded_to_desktop": false,
                                            "observation_id": obs_id,
                                            "released_inputs_count": released_count,
                                        }));
                                    }
                                    Err(err) => {
                                        clear_shared_generation(
                                            &exec_baseline,
                                            &exec_has_pushed,
                                            &exec_freshness,
                                        );
                                        dispatcher
                                            .set_focus_paused(Some(FocusPauseReason::TargetNotBound));
                                        *res = CommandResult::failed(
                                            &switch_cmd_id,
                                            "display_switch_failed",
                                        )
                                        .with_message(err.clone());
                                    }
                                }
                            }
                        }
                        if mutated_result {
                            batch.succeeded = batch
                                .results
                                .iter()
                                .filter(|r| r.status == CommandStatus::Succeeded)
                                .count();
                            batch.failed = batch
                                .results
                                .iter()
                                .filter(|r| r.status == CommandStatus::Failed)
                                .count();
                            batch.skipped = batch
                                .results
                                .iter()
                                .filter(|r| r.status == CommandStatus::Skipped)
                                .count();
                            batch.interrupted = batch
                                .results
                                .iter()
                                .filter(|r| r.status == CommandStatus::Interrupted)
                                .count();
                            batch.ack_frame =
                                build_result_frame(&batch.results, &batch.held_modifiers);
                        }
                    }

                    exec_counters
                        .commands_executed
                        .fetch_add(batch.results.len(), Ordering::Relaxed);
                    exec_counters
                        .commands_succeeded
                        .fetch_add(batch.succeeded, Ordering::Relaxed);
                    exec_counters
                        .commands_failed
                        .fetch_add(batch.failed + batch.interrupted, Ordering::Relaxed);
                    exec_counters
                        .commands_skipped
                        .fetch_add(batch.skipped, Ordering::Relaxed);

                    for ((item, result), kind_name) in ready
                        .iter()
                        .zip(batch.results.iter())
                        .zip(batch.kinds.iter().copied())
                    {
                        if matches!(
                            result.status,
                            CommandStatus::Failed | CommandStatus::Interrupted
                        ) {
                            tracing::warn!(
                                batch_seq = item.inbound_order.0,
                                command_id = %result.command_id,
                                kind = kind_name,
                                status = result.status.as_str(),
                                code = result.code.as_deref().unwrap_or(""),
                                detail = result.message.as_deref().unwrap_or(""),
                                "Skydive command did not succeed"
                            );
                        }
                        if let Some(ref rec) = exec_recorder {
                            rec.record_command_exec(json!({
                                "batch_seq": item.inbound_order.0,
                                "command_id": result.command_id,
                                "kind": kind_name,
                                "command": item.command,
                                "status": result.status.as_str(),
                                "code": result.code,
                                "detail": result.message,
                                "output": result.output,
                                "timestamp": result.timestamp,
                                "source_frame_id": item.source_frame_id,
                            }));
                        }
                    }

                    let ack_started = Instant::now();
                    let send_ack = |frame: String| {
                        if frame.len() > MAX_EVENT_BYTES {
                            tracing::error!(len = frame.len(), "computer.command.results exceeded MAX_EVENT_BYTES");
                            return false;
                        }
                        if let Some(ref rec) = exec_recorder
                            && let Ok(val) = serde_json::from_str::<Value>(&frame)
                        {
                            rec.record_outbound(&val);
                        }
                        if let Err(err) = rt_handle.block_on(exec_transport.send_event(frame)) {
                            tracing::warn!(%err, "Failed to send computer.command.results");
                            return false;
                        }
                        exec_counters.result_frames_sent.fetch_add(1, Ordering::Relaxed);
                        true
                    };
                    let ack_ok = if seq == last_seq {
                        send_ack(batch.ack_frame)
                    } else {
                        // Same E1 transaction, original per-message ACKs and command IDs.
                        let mut sent = true;
                        let mut results = batch.results.as_slice();
                        for part in ready.chunk_by(|a, b| a.inbound_order.0 == b.inbound_order.0) {
                            let (group, tail) = results.split_at(part.len());
                            sent &= send_ack(build_result_frame(group, &batch.held_modifiers));
                            results = tail;
                        }
                        sent
                    };
                    let ack_send_ms =
                        u64::try_from(ack_started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let total_ms =
                        u64::try_from(received_at.elapsed().as_millis()).unwrap_or(u64::MAX);

                    if let Some(ref rec) = exec_recorder {
                        rec.record_event(
                            "cmd.batch",
                            json!({
                                "batch_seq": seq,
                                "last_batch_seq": last_seq,
                                "count": batch.results.len(),
                                "kinds": batch.kinds,
                                "succeeded": batch.succeeded,
                                "failed": batch.failed + batch.interrupted,
                                "skipped": batch.skipped,
                                "ack_sent": ack_ok,
                                "queue_wait_ms": queue_wait_ms,
                                "dispatch_ms": dispatch_ms,
                                "ack_send_ms": ack_send_ms,
                                "total_ms": total_ms,
                            }),
                        );
                    }

                    tracing::info!(
                        batch_seq = seq,
                        count = batch.results.len(),
                        kinds = %batch.kinds.join(","),
                        succeeded = batch.succeeded,
                        failed = batch.failed + batch.interrupted,
                        skipped = batch.skipped,
                        ack_sent = ack_ok,
                        queue_wait_ms,
                        dispatch_ms,
                        ack_send_ms,
                        total_ms,
                        "Skydive computer.commands batch processed"
                    );

                    // P0 decoupling: NEVER block the ordered command executor on screen capture!
                    // Coalesce freshness wake-ups into the dedicated frame pump via `Notify`,
                    // and only arm the one-shot IDR flag for `inspect` (`OpenDive` pattern).
                    if !exec_cancel.is_cancelled() {
                        if batch.inspect_succeeded {
                            exec_inspect_idr.store(true, Ordering::Release);
                            exec_frame_wake.notify_one();
                        } else if batch.desktop_mutated {
                            exec_frame_wake.notify_one();
                        }
                    }

                    // Hangup or task.finish closes the session cleanly after ACK is sent.
                    if dispatcher.close_reason().is_some() {
                        // Lift any still-held modifiers/buttons in place BEFORE drain and
                        // close (`hangup` already released its own, so this is a zero-action
                        // no-op when nothing remains held; never double-releases).
                        if let Err(err) = dispatcher.release_held_inputs_in_place_checked() {
                            tracing::warn!(%err, "Skydive pre-close in-place input release unconfirmed");
                            if pre_close_cleanup_error.is_none() {
                                pre_close_cleanup_error = Some(err);
                            }
                        }
                        // Event-driven drain instead of a blind 250ms sleep: returns as
                        // soon as transport confirms buffered messages drained (0ms when
                        // already drained), and aborts immediately if peer closes the data
                        // channel / transport or another stop source cancels the session.
                        rt_handle.block_on(async {
                            tokio::select! {
                                biased;
                                _ = exec_cancel.cancelled() => {}
                                res = exec_transport.flush_before_close(Duration::from_millis(250)) => {
                                    if let Err(err) = res {
                                        tracing::debug!(%err, "Skydive pre-close transport flush failed (non-fatal)");
                                    }
                                }
                            }
                        });
                        set_close_reason(&exec_close_reason, "client_closed");
                        exec_cancel.cancel();
                        break;
                    }
                }
            }
        }
        // Release any held inputs cleanly in place when executor exits and
        // surface unconfirmed final ReleaseAll errors back to the session caller.
        let mut cleanup_res = dispatcher.release_held_inputs_in_place_checked();
        if cleanup_res.is_ok()
            && let Some(pre_close_err) = pre_close_cleanup_error
        {
            cleanup_res = Err(pre_close_err);
        }
        (dispatcher, cleanup_res)
    });

    // -----------------------------------------------------------------------
    // Task 2: Dedicated non-blocking frame pump (sole owner of passive frames)
    // -----------------------------------------------------------------------
    let pump_transport = Arc::clone(&transport);
    let pump_source = Arc::clone(&frame_source);
    let pump_baseline = Arc::clone(&baseline);
    let pump_focus_paused = Arc::clone(&focus_paused_state);
    let pump_transition_gate = Arc::clone(&transition_gate);
    let pump_video_push_lock = Arc::clone(&video_push_lock);
    let pump_freshness = media_freshness.clone();
    let pump_work_tx = work_tx.clone();
    let pump_wake = Arc::clone(&frame_wake);
    let pump_inspect_idr = Arc::clone(&inspect_idr_pending);
    let pump_has_pushed = Arc::clone(&has_pushed_video);
    let pump_counters = Arc::clone(&counters);
    let pump_recorder = recorder.clone();
    let pump_cancel = session_cancel.clone();
    let pump_interval = config.frame_interval.max(Duration::from_millis(16));
    let pump_max_w = config.max_video_width;
    let pump_max_h = config.max_video_height;
    let pump_max_patch_budget = max_patch_budget;

    let pump_desktop_capture = video_capture_enabled;
    let pump_task = tokio::spawn(async move {
        if !pump_desktop_capture {
            pump_cancel.cancelled().await;
            return;
        }
        let min_wake_gap = (pump_interval / 2).min(Duration::from_millis(16));
        let mut last_push = tokio::time::Instant::now();
        let mut next_tick = last_push + pump_interval;
        loop {
            let triggered_by_wake = tokio::select! {
                biased;
                _ = pump_cancel.cancelled() => break,
                _ = pump_wake.notified() => true,
                _ = tokio::time::sleep_until(next_tick) => false,
            };
            if pump_cancel.is_cancelled() {
                break;
            }
            if pump_transition_gate.load(Ordering::Acquire) {
                next_tick = tokio::time::Instant::now() + min_wake_gap;
                continue;
            }
            // Coalesce bursty wake-ups so rapid desktop strokes do not starve steady pacing.
            if triggered_by_wake && !pump_inspect_idr.load(Ordering::Acquire) {
                let elapsed = last_push.elapsed();
                if elapsed < min_wake_gap {
                    tokio::select! {
                        biased;
                        _ = pump_cancel.cancelled() => break,
                        _ = tokio::time::sleep(min_wake_gap - elapsed) => {}
                    }
                }
            }
            if pump_transition_gate.load(Ordering::Acquire) {
                next_tick = tokio::time::Instant::now() + min_wake_gap;
                continue;
            }
            let tick_started = tokio::time::Instant::now();
            let request_keyframe = pump_inspect_idr.swap(false, Ordering::AcqRel);
            match push_passive_frame(
                &pump_transport,
                &pump_source,
                &pump_baseline,
                &pump_has_pushed,
                &pump_focus_paused,
                &pump_transition_gate,
                &pump_video_push_lock,
                &pump_counters,
                pump_freshness.as_deref(),
                pump_recorder.as_deref(),
                pump_max_w,
                pump_max_h,
                pump_max_patch_budget,
                request_keyframe,
            )
            .await
            {
                Ok(PassivePushOutcome::FocusPaused(reason)) => {
                    let _ = pump_work_tx.send(SessionWork::FocusPaused(Some(reason))).await;
                }
                Ok(PassivePushOutcome::NeedsBaselineRefresh { switch_monitor_id }) => {
                    let _ = pump_work_tx
                        .send(SessionWork::RefreshTargetBaseline { switch_monitor_id })
                        .await;
                }
                Ok(PassivePushOutcome::Noop) => {}
                Err(err) => {
                    if request_keyframe {
                        // Restore one-shot IDR request so the next successful frame carries it.
                        pump_inspect_idr.store(true, Ordering::Release);
                    }
                    tracing::debug!(%err, "Passive Skydive frame push failed");
                }
            }
            let finished_at = tokio::time::Instant::now();
            last_push = finished_at;
            // Subtract capture/push time from period (`freefall/src/session.rs:671-735`);
            // clamp overdue deadlines to `finished_at` without bursting catch-up ticks.
            let target_next = tick_started + pump_interval;
            next_tick = if target_next > finished_at {
                target_next
            } else {
                finished_at + Duration::from_millis(1)
            };
        }
    });

    // -----------------------------------------------------------------------
    // Task 3: Dedicated non-blocking receiver loop (never waits on execution!)
    // -----------------------------------------------------------------------
    let recv_transport = Arc::clone(&transport);
    let recv_confirm = Arc::clone(&confirm_hub);
    let recv_recorder = recorder.clone();
    let recv_wake = Arc::clone(&frame_wake);
    let recv_inspect_idr = Arc::clone(&inspect_idr_pending);
    let recv_counters = Arc::clone(&counters);
    let recv_cancel = session_cancel.clone();
    let recv_close_reason = Arc::clone(&close_reason_slot);
    let recv_work_tx = work_tx.clone();
    let recv_baseline = Arc::clone(&baseline);
    let recv_freshness = media_freshness.clone();
    let recv_state_store = state_store;
    let recv_tool_tracker = Arc::clone(&tool_tracker);
    let recv_tool_auth = shared_tool_auth.clone();
    let recv_tool_executor = tool_executor;
    let recv_tool_semaphore = Arc::clone(&tool_semaphore);
    let recv_tool_tasks = Arc::clone(&tool_tasks);
    let recv_operator_guard = config.operator_guard.clone();

    let recv_task = tokio::spawn(async move {
        let mut engine = InboundProtocolEngine::new(initial_epoch)
            .with_diagnostic_secret(config.diagnostic_secret);
        let mut last_unknown_count = 0usize;
        let mut last_delivered_frames = 0u64;
        loop {
            let next_event = tokio::select! {
                biased;
                _ = recv_cancel.cancelled() => break,
                res = recv_transport.recv_event() => res,
            };
            let event = match next_event {
                Ok(Some(event)) => event,
                Ok(None) => {
                    set_close_reason(&recv_close_reason, "transport_closed");
                    recv_cancel.cancel();
                    break;
                }
                Err(err) => {
                    tracing::warn!(%err, "Skydive transport recv_event failed");
                    set_close_reason(&recv_close_reason, "transport_error");
                    recv_cancel.cancel();
                    break;
                }
            };

            match event {
                TransportEvent::VideoDelivered { frames_sent } => {
                    if frames_sent >= last_delivered_frames {
                        last_delivered_frames = frames_sent;
                    }
                    if let Some(ref freshness) = recv_freshness {
                        freshness.record_delivery_frame(frames_sent);
                    }
                }
                TransportEvent::DataMessage(raw) => {
                    let parsed = match parse_inbound_event(&raw) {
                        Ok(parsed) => parsed,
                        Err(err) => {
                            tracing::warn!(%err, "Ignoring malformed Skydive data-channel JSON");
                            continue;
                        }
                    };
                    if let Some(ref rec) = recv_recorder {
                        rec.record_inbound(&parsed.raw);
                    }
                    let live_obs_id = recv_baseline
                        .read()
                        .ok()
                        .and_then(|guard| guard.as_ref().map(|base| base.observation_id));
                    engine.accumulator.set_source_frame_id(live_obs_id);
                    let action = engine.ingest_event(
                        &parsed,
                        recv_state_store.as_ref(),
                        Some(&recv_confirm),
                    );
                    let cur_unknown = engine.unknown_events_ignored();
                    if cur_unknown > last_unknown_count {
                        recv_counters
                            .unknown_events_ignored
                            .fetch_add(cur_unknown - last_unknown_count, Ordering::Relaxed);
                        last_unknown_count = cur_unknown;
                    }
                    match action {
                        InboundAction::KeyboardModifiers(names) => {
                            if recv_work_tx
                                .send(SessionWork::KeyboardModifiers(names))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        InboundAction::SessionClosed { raw_reason, .. } => {
                            tracing::info!(reason = %raw_reason, "Skydive session.closed received");
                            set_close_reason(&recv_close_reason, &raw_reason);
                            recv_cancel.cancel();
                            break;
                        }
                        InboundAction::DispatchBatch {
                            inbound_seq,
                            ready,
                            safety_blocked,
                        } => {
                            let ingress_media_epoch = recv_freshness
                                .as_deref()
                                .and_then(MediaFreshness::fresh_epoch);
                            if recv_work_tx
                                .send(SessionWork::RemoteBatch {
                                    seq: inbound_seq,
                                    ready,
                                    safety_blocked,
                                    ingress_media_epoch,
                                    received_at: Instant::now(),
                                })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        InboundAction::OutboundFrames(frames) => {
                            for frame in frames {
                                if frame.len() > MAX_EVENT_BYTES {
                                    tracing::error!(
                                        len = frame.len(),
                                        "Skydive outbound response exceeded MAX_EVENT_BYTES"
                                    );
                                    continue;
                                }
                                if let Some(ref rec) = recv_recorder
                                    && let Ok(val) = serde_json::from_str::<Value>(&frame)
                                {
                                    rec.record_outbound(&val);
                                }
                                if let Err(err) = recv_transport.send_event(frame).await {
                                    tracing::warn!(%err, "Failed to send Skydive outbound response frame");
                                }
                            }
                        }
                        InboundAction::AnnotationsClear => {
                            let _ = recv_work_tx.send(SessionWork::RemoteClear).await;
                        }
                        InboundAction::RequestKeyframe => {
                            recv_inspect_idr.store(true, Ordering::Release);
                            recv_wake.notify_one();
                        }
                        InboundAction::StatusLabel(text) => {
                            let _ = recv_work_tx.send(SessionWork::StatusLabel(text)).await;
                        }
                        InboundAction::SafetyFinished { blocked } => {
                            if blocked {
                                let _ = recv_work_tx.send(SessionWork::ReleaseHeldInputs).await;
                            }
                        }
                        InboundAction::ToolCall(call) => {
                            let admission = {
                                let mut tracker = recv_tool_tracker
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                tracker.admit(
                                    call.call_id.as_deref(),
                                    call.name.as_deref(),
                                    call.arguments.as_ref(),
                                    call.input_video_capture_ntp_ms,
                                )
                            };
                            match admission {
                                ToolCallAdmission::Execute(req) => {
                                    let schedule_class =
                                        classify_skydive_tool_call(&req.name, &req.arguments);
                                    // B3-F3 & §6: Mutating/input tools obey guardian safety state
                                    // and run serially through the ordered SessionWork arbitrator.
                                    if matches!(
                                        schedule_class,
                                        ToolScheduleClass::Transition
                                            | ToolScheduleClass::OrderedInput
                                    ) && (engine.is_safety_blocked()
                                        || engine.has_active_safety_check())
                                    {
                                        let blocked = SkydiveToolExecOutcome::failed(
                                            "safety_blocked",
                                            format!(
                                                "Refusing target-changing tool {:?} while safety check is active or blocked.",
                                                req.name
                                            ),
                                            false,
                                        );
                                        let fitted_opt = {
                                            let mut tracker = recv_tool_tracker
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            tracker.record_decided(&req.call_id, &blocked).ok()
                                        };
                                        if let Some(fitted) = fitted_opt {
                                            if let Some(ref rec) = recv_recorder
                                                && let Ok(val) =
                                                    serde_json::from_str::<Value>(&fitted.frame)
                                            {
                                                rec.record_outbound(&val);
                                            }
                                            if let Err(err) =
                                                recv_transport.send_event(fitted.frame).await
                                            {
                                                recv_tool_tracker
                                                    .lock()
                                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                                    .mark_send_failed(&req.call_id);
                                                tracing::warn!(%err, call_id = %req.call_id, "Failed sending safety-blocked tool.result.submit");
                                                set_close_reason(
                                                    &recv_close_reason,
                                                    "tool_result_send_failed",
                                                );
                                                recv_cancel.cancel();
                                                break;
                                            }
                                            recv_counters
                                                .tool_results_sent
                                                .fetch_add(1, Ordering::Relaxed);
                                        }
                                        continue;
                                    }

                                    // B3-F7: Bound concurrent tool tasks at ingress via try_acquire;
                                    // when saturated, immediately emit an associable `tool_executor_busy`
                                    // failure instead of spawning unbounded queued tasks.
                                    let permit = match Arc::clone(&recv_tool_semaphore)
                                        .try_acquire_owned()
                                    {
                                        Ok(p) => p,
                                        Err(_) => {
                                            let busy = SkydiveToolExecOutcome::failed(
                                                "tool_executor_busy",
                                                format!(
                                                    "Tool concurrency limit reached; refusing {:?} without execution.",
                                                    req.name
                                                ),
                                                false,
                                            );
                                            let fitted_opt = {
                                                let mut tracker = recv_tool_tracker
                                                    .lock()
                                                    .unwrap_or_else(
                                                        std::sync::PoisonError::into_inner,
                                                    );
                                                tracker.record_decided(&req.call_id, &busy).ok()
                                            };
                                            if let Some(fitted) = fitted_opt {
                                                if let Some(ref rec) = recv_recorder
                                                    && let Ok(val) =
                                                        serde_json::from_str::<Value>(&fitted.frame)
                                                {
                                                    rec.record_outbound(&val);
                                                }
                                                if let Err(err) =
                                                    recv_transport.send_event(fitted.frame).await
                                                {
                                                    recv_tool_tracker
                                                        .lock()
                                                        .unwrap_or_else(
                                                            std::sync::PoisonError::into_inner,
                                                        )
                                                        .mark_send_failed(&req.call_id);
                                                    tracing::warn!(%err, call_id = %req.call_id, "Failed sending busy tool.result.submit");
                                                    set_close_reason(
                                                        &recv_close_reason,
                                                        "tool_result_send_failed",
                                                    );
                                                    recv_cancel.cancel();
                                                    break;
                                                }
                                                recv_counters
                                                    .tool_results_sent
                                                    .fetch_add(1, Ordering::Relaxed);
                                            }
                                            continue;
                                        }
                                    };

                                    recv_counters
                                        .tool_calls_executed
                                        .fetch_add(1, Ordering::Relaxed);
                                    let task_transport = Arc::clone(&recv_transport);
                                    let task_tracker = Arc::clone(&recv_tool_tracker);
                                    let task_auth = recv_tool_auth.clone();
                                    let task_executor = recv_tool_executor.clone();
                                    let task_recorder = recv_recorder.clone();
                                    let task_counters = Arc::clone(&recv_counters);
                                    let task_cancel = recv_cancel.clone();
                                    let task_close_reason = Arc::clone(&recv_close_reason);
                                    let task_operator_guard = recv_operator_guard.clone();

                                    // B3-F3: For target-mutating tools, lock MediaFreshness and
                                    // enqueue `SessionWork::TargetToolCall` synchronously inside
                                    // `recv_task` BEFORE polling the next inbound message so no
                                    // immediately following `computer.commands` can overtake the
                                    // target switch in the FIFO work channel.
                                    let mut target_reply_rx: Option<
                                        oneshot::Receiver<SkydiveToolExecOutcome>,
                                    > = None;
                                    let mut target_enqueue_closed = false;
                                    if matches!(
                                        schedule_class,
                                        ToolScheduleClass::Transition
                                            | ToolScheduleClass::OrderedInput
                                    ) && recv_tool_auth.is_authorized(&req.name)
                                        && recv_tool_executor.is_some()
                                    {
                                        if schedule_class == ToolScheduleClass::Transition
                                            && let Some(ref f) = recv_freshness
                                        {
                                            f.enqueue_target_transition();
                                        }
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        let work_item =
                                            if schedule_class == ToolScheduleClass::Transition {
                                                SessionWork::TargetToolCall {
                                                    req: req.clone(),
                                                    reply_tx,
                                                }
                                            } else {
                                                SessionWork::OrderedToolCall {
                                                    req: req.clone(),
                                                    reply_tx,
                                                }
                                            };
                                        let sent = tokio::select! {
                                            biased;
                                            _ = recv_cancel.cancelled() => false,
                                            res = recv_work_tx.send(work_item) => res.is_ok(),
                                        };
                                        if sent {
                                            target_reply_rx = Some(reply_rx);
                                        } else {
                                            target_enqueue_closed = true;
                                        }
                                    }

                                    let handle = tokio::spawn(async move {
                                        let _permit = permit;
                                        let outcome = if target_enqueue_closed {
                                            SkydiveToolExecOutcome::failed(
                                                "session_closing",
                                                "Session executor closed before target tool could run.",
                                                false,
                                            )
                                        } else if let Some(reply_rx) = target_reply_rx {
                                            tokio::select! {
                                                biased;
                                                _ = task_cancel.cancelled() => return,
                                                res = reply_rx => match res {
                                                    Ok(out) => out,
                                                    Err(_) => SkydiveToolExecOutcome::failed(
                                                        "session_closing",
                                                        "Session executor dropped target tool reply.",
                                                        false,
                                                    ),
                                                },
                                            }
                                        } else if !task_auth.is_authorized(&req.name) {
                                            SkydiveToolExecOutcome::failed(
                                                "tool_revoked",
                                                format!(
                                                    "Tool {:?} authorization was revoked before execution.",
                                                    req.name
                                                ),
                                                false,
                                            )
                                        } else {
                                            match task_executor {
                                                Some(exec) => tokio::select! {
                                                    biased;
                                                    _ = task_cancel.cancelled() => return,
                                                    out = exec.execute_tool(req.clone()) => out,
                                                },
                                                None => SkydiveToolExecOutcome::failed(
                                                    "tool_executor_unavailable",
                                                    format!(
                                                        "No SkydiveToolExecutor configured for tool {:?}.",
                                                        req.name
                                                    ),
                                                    false,
                                                ),
                                            }
                                        };

                                        let fitted = {
                                            let mut tracker = task_tracker
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                                            tracker.record_decided(&req.call_id, &outcome)
                                        };
                                        let fitted = match fitted {
                                            Ok(frame) => frame,
                                            Err(err) => {
                                                tracing::warn!(
                                                    %err,
                                                    call_id = %req.call_id,
                                                    "Failed to build tool.result.submit frame"
                                                );
                                                task_tracker
                                                    .lock()
                                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                                    .mark_send_failed(&req.call_id);
                                                return;
                                            }
                                        };
                                        if task_cancel.is_cancelled() {
                                            return;
                                        }
                                        if let Some(ref rec) = task_recorder
                                            && let Ok(val) =
                                                serde_json::from_str::<Value>(&fitted.frame)
                                        {
                                            rec.record_outbound(&val);
                                        }
                                        // Returning a tool result (including final user delivery
                                        // tools such as `send_user_message`) NEVER hangs up the
                                        // live Skydive session. On transport write failure (`B3-F7`),
                                        // mark delivery undetermined and terminate the broken session.
                                        match task_transport.send_event(fitted.frame).await {
                                            Ok(()) => {
                                                task_counters
                                                    .tool_results_sent
                                                    .fetch_add(1, Ordering::Relaxed);
                                                // In Operator mode ONLY, accepting a terminal
                                                // `send_user_message` (`continue_work: false`)
                                                // ends the session gracefully after the tool
                                                // result frame is transmitted.
                                                if let Some(ref guard) = task_operator_guard
                                                    && req.name == "send_user_message"
                                                    && (guard.is_terminal_accepted)()
                                                {
                                                    set_close_reason(
                                                        &task_close_reason,
                                                        "operator_completed",
                                                    );
                                                    task_cancel.cancel();
                                                }
                                            }
                                            Err(err) => {
                                                task_tracker
                                                    .lock()
                                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                                    .mark_send_failed(&req.call_id);
                                                if let Some(ref rec) = task_recorder {
                                                    rec.record_event(
                                                        "tool.result.send_failed",
                                                        json!({
                                                            "call_id": req.call_id,
                                                            "event_id": fitted.event_id,
                                                            "undetermined": true,
                                                            "error": err.to_string(),
                                                        }),
                                                    );
                                                }
                                                tracing::warn!(
                                                    %err,
                                                    call_id = %req.call_id,
                                                    "Failed sending tool.result.submit; marking undetermined and closing transport"
                                                );
                                                set_close_reason(
                                                    &task_close_reason,
                                                    "tool_result_send_failed",
                                                );
                                                task_cancel.cancel();
                                            }
                                        }
                                    });
                                    let mut tasks = recv_tool_tasks
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    tasks.retain(|h| !h.is_finished());
                                    tasks.push(handle);
                                }
                                ToolCallAdmission::ReplayFrame(fitted)
                                | ToolCallAdmission::RejectFrame(fitted) => {
                                    if let Some(ref rec) = recv_recorder
                                        && let Ok(val) = serde_json::from_str::<Value>(&fitted.frame)
                                    {
                                        rec.record_outbound(&val);
                                    }
                                    match recv_transport.send_event(fitted.frame).await {
                                        Ok(()) => {
                                            recv_counters
                                                .tool_results_sent
                                                .fetch_add(1, Ordering::Relaxed);
                                        }
                                        Err(err) => {
                                            recv_tool_tracker
                                                .lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                                .mark_send_failed(&fitted.call_id);
                                            tracing::warn!(
                                                %err,
                                                call_id = %fitted.call_id,
                                                "Failed sending cached/rejected tool.result.submit; closing transport"
                                            );
                                            set_close_reason(
                                                &recv_close_reason,
                                                "tool_result_send_failed",
                                            );
                                            recv_cancel.cancel();
                                            break;
                                        }
                                    }
                                }
                                ToolCallAdmission::CoalesceInFlight { call_id } => {
                                    tracing::debug!(
                                        call_id = %call_id,
                                        "Coalescing duplicate in-flight Skydive tool.call"
                                    );
                                }
                                ToolCallAdmission::ProtocolError(reason) => {
                                    set_close_reason(&recv_close_reason, "tool_call_unanswerable");
                                    recv_cancel.cancel();
                                    return Err(SkydiveError::Protocol(ProtocolError::InvalidProtocol(reason)));
                                }
                            }
                        }
                        InboundAction::InvalidEvent { client_event_id } => {
                            let recovery = recv_tool_tracker
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .recover_rejected_result(&client_event_id);
                            let fitted = match recovery {
                                Ok(Some(frame)) => frame,
                                Ok(None) => continue,
                                Err(err) => {
                                    set_close_reason(&recv_close_reason, "tool_result_rejected");
                                    recv_cancel.cancel();
                                    return Err(SkydiveError::Protocol(err));
                                }
                            };
                            if let Some(ref rec) = recv_recorder
                                && let Ok(val) = serde_json::from_str::<Value>(&fitted.frame)
                            {
                                rec.record_outbound(&val);
                            }
                            if let Err(err) = recv_transport.send_event(fitted.frame).await {
                                recv_tool_tracker.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .mark_send_failed(&fitted.call_id);
                                set_close_reason(&recv_close_reason, "tool_result_send_failed");
                                recv_cancel.cancel();
                                return Err(SkydiveError::Transport(err));
                            }
                            recv_counters.tool_results_sent.fetch_add(1, Ordering::Relaxed);
                        }
                        InboundAction::InputAccepted {
                            client_event_id,
                            delivery,
                        } => {
                            if let Some(ref cid) = client_event_id {
                                let matched = {
                                    let mut tracker = recv_tool_tracker
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    tracker.acknowledge_client_event(cid, delivery.as_deref())
                                };
                                if let Some(call_id) = matched {
                                    recv_counters
                                        .tool_results_acked
                                        .fetch_add(1, Ordering::Relaxed);
                                    if let Some(ref rec) = recv_recorder {
                                        rec.record_event(
                                            "tool.result.accepted",
                                            json!({
                                                "call_id": call_id,
                                                "client_event_id": cid,
                                                "delivery": delivery,
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                        InboundAction::None | InboundAction::ConfirmCancel { .. } => {}
                    }
                }
                TransportEvent::DataChannelClosed => {
                    set_close_reason(&recv_close_reason, "data_channel_closed");
                    recv_cancel.cancel();
                    break;
                }
                TransportEvent::Closed(reason) => {
                    tracing::info!(%reason, "Skydive transport closed");
                    set_close_reason(&recv_close_reason, "transport_closed");
                    recv_cancel.cancel();
                    break;
                }
                TransportEvent::IceState(state) => {
                    if let Some(ref rec) = recv_recorder {
                        rec.record_event("ice.state", json!({ "state": state }));
                    }
                }
                TransportEvent::Stats(stats) => {
                    if stats.frames_sent > last_delivered_frames {
                        last_delivered_frames = stats.frames_sent;
                        if let Some(ref freshness) = recv_freshness {
                            freshness.record_delivery();
                        }
                    }
                    if let Some(ref rec) = recv_recorder {
                        rec.record_event("rtc.stats", json!(stats));
                    }
                }
                TransportEvent::DataChannelOpen
                | TransportEvent::HandshakeDiagnostics(_)
                | TransportEvent::Log(_) => {}
            }
        }
        Ok(())
    });

    // -----------------------------------------------------------------------
    // Task 4: Optional live user follow-up text pump (`input.text.append`)
    // -----------------------------------------------------------------------
    let followup_rx = if let Some(slot) = &config.user_text_rx {
        slot.lock().await.take()
    } else {
        None
    };
    let followup_transport = Arc::clone(&transport);
    let followup_recorder = recorder.clone();
    let followup_cancel = session_cancel.clone();
    let followup_work_tx = work_tx.clone();
    let followup_is_operator = config.operator_guard.is_some();
    let followup_task = tokio::spawn(async move {
        let Some(mut rx) = followup_rx else {
            return;
        };
        loop {
            let msg = tokio::select! {
                biased;
                _ = followup_cancel.cancelled() => break,
                next = rx.recv() => match next {
                    Some(msg) => msg,
                    None => break,
                },
            };
            if followup_is_operator {
                // Immediately release any held inputs when an Operator steer arrives.
                let _ = followup_work_tx.try_send(SessionWork::ReleaseHeldInputs);
            }
            let frame = super::protocol::build_input_text_append_json(
                &msg.text,
                "user",
                Some(&msg.submission_id),
            );
            if let Some(ref rec) = followup_recorder
                && let Ok(val) = serde_json::from_str::<Value>(&frame)
            {
                rec.record_outbound(&val);
            }
            let result = followup_transport
                .send_event(frame)
                .await
                .map_err(|err| err.to_string());
            let _ = msg.reply.send(result);
        }
    });

    // -----------------------------------------------------------------------
    // Out-of-band stop & optional timeout monitor
    // -----------------------------------------------------------------------
    let mut stop_cleanup_confirmed: Option<bool> = None;
    let mut stop_cleanup_error: Option<String> = None;

    let timeout_fut = async {
        match config.timeout {
            Some(dur) => tokio::time::sleep(dur).await,
            None => std::future::pending::<()>().await,
        }
    };

    tokio::select! {
        _ = session_cancel.cancelled() => {
            // A remote close or protocol failure must also wake a pending confirmation.
            cancel_flag.store(true, Ordering::SeqCst);
            confirm_hub.cancel((u64::MAX, usize::MAX), None);
        }
        _ = stop_signal.cancelled() => {
            // Immediate out-of-band emergency stop: never waits on executor or confirm!
            emergency_triggered.store(true, Ordering::SeqCst);
            cancel_flag.store(true, Ordering::SeqCst);
            confirm_hub.cancel((u64::MAX, usize::MAX), None);
            set_close_reason(&close_reason_slot, "emergency_stop");
            session_cancel.cancel();
            match emergency_stop.emergency_stop().await {
                Ok(report) => {
                    stop_cleanup_confirmed = Some(report.cleanup_confirmed);
                    stop_cleanup_error = report.cleanup_error;
                }
                Err(err) => {
                    stop_cleanup_confirmed = Some(false);
                    stop_cleanup_error = Some(err);
                }
            }
        }
        _ = timeout_fut => {
            cancel_flag.store(true, Ordering::SeqCst);
            confirm_hub.cancel((u64::MAX, usize::MAX), None);
            set_close_reason(&close_reason_slot, "timeout");
            session_cancel.cancel();
        }
    }

    // Signal shutdown to all tasks and wait for clean teardown.
    session_cancel.cancel();
    let _ = work_tx.try_send(SessionWork::Shutdown);
    drop(work_tx);

    // Send best-effort session.closed frame before closing transport.
    let close_frame = build_session_closed_json(CloseReason::ClientClosed);
    let _ = transport.send_event(close_frame).await;
    let _ = transport.close().await;

    let _ = pump_task.await;
    let receive_result = recv_task.await;
    let _ = followup_task.await;
    // Drain and abort any in-flight tool tasks during session teardown (`B3-F3`).
    let pending_tool_handles: Vec<tokio::task::JoinHandle<()>> = {
        let mut guard = tool_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *guard)
    };
    for handle in pending_tool_handles {
        handle.abort();
        let _ = handle.await;
    }
    let exec_cleanup_res = match exec_join.await {
        Ok((_dispatcher, cleanup_res)) => cleanup_res,
        Err(join_err) => Err(format!("Skydive command executor task failed: {join_err}")),
    };
    if stop_cleanup_confirmed.is_none()
        && let Err(detail) = exec_cleanup_res
    {
        stop_cleanup_confirmed = Some(false);
        stop_cleanup_error = Some(detail);
    }

    let close_reason = close_reason_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_else(|| "client_closed".to_owned());

    let outcome = DecoupledSessionOutcome {
        commands_executed: counters.commands_executed.load(Ordering::Relaxed),
        commands_succeeded: counters.commands_succeeded.load(Ordering::Relaxed),
        commands_failed: counters.commands_failed.load(Ordering::Relaxed),
        commands_skipped: counters.commands_skipped.load(Ordering::Relaxed),
        result_frames_sent: counters.result_frames_sent.load(Ordering::Relaxed),
        frames_pushed: counters.frames_pushed.load(Ordering::Relaxed),
        unknown_events_ignored: counters.unknown_events_ignored.load(Ordering::Relaxed),
        tool_calls_executed: counters.tool_calls_executed.load(Ordering::Relaxed),
        tool_results_sent: counters.tool_results_sent.load(Ordering::Relaxed),
        tool_results_acked: counters.tool_results_acked.load(Ordering::Relaxed),
        display_switches: counters.display_switches.load(Ordering::Relaxed),
        focus_pauses: counters.focus_pauses.load(Ordering::Relaxed),
        close_reason,
        stop_cleanup_confirmed,
        stop_cleanup_error,
    };

    if let Some(ref rec) = recorder {
        rec.finalize(json!({
            "commands_executed": outcome.commands_executed,
            "commands_succeeded": outcome.commands_succeeded,
            "commands_failed": outcome.commands_failed,
            "commands_skipped": outcome.commands_skipped,
            "result_frames_sent": outcome.result_frames_sent,
            "frames_pushed": outcome.frames_pushed,
            "unknown_events_ignored": outcome.unknown_events_ignored,
            "tool_calls_executed": outcome.tool_calls_executed,
            "tool_results_sent": outcome.tool_results_sent,
            "tool_results_acked": outcome.tool_results_acked,
            "display_switches": outcome.display_switches,
            "focus_pauses": outcome.focus_pauses,
            "close_reason": outcome.close_reason,
            "emergency_stop": emergency_triggered.load(Ordering::SeqCst),
        }))
        .map_err(SkydiveError::Recorder)?;
    }

    receive_result.map_err(|e| SkydiveError::TransportClosed(e.to_string()))??;
    Ok(outcome)
}

enum PassivePushOutcome {
    Noop,
    FocusPaused(FocusPauseReason),
    NeedsBaselineRefresh { switch_monitor_id: Option<String> },
}

fn validate_pushed_frame_budget(
    frame_width: u32,
    frame_height: u32,
    max_width: u32,
    max_height: u32,
    max_patch_budget: Option<u64>,
) -> Result<(), String> {
    if frame_width == 0 || frame_height == 0 {
        return Err("Refusing to push empty video frame dimensions.".to_owned());
    }
    if frame_width > max_width || frame_height > max_height {
        return Err(format!(
            "Video frame {frame_width}x{frame_height} exceeds configured max dimensions {max_width}x{max_height}."
        ));
    }
    if let Some(budget) = max_patch_budget {
        let patches = (SkydiveVideoConfig {
            width: frame_width,
            height: frame_height,
            ..SkydiveVideoConfig::default()
        })
        .patch_count();
        if patches > budget {
            return Err(format!(
                "Video frame {frame_width}x{frame_height} requires {patches} patches, exceeding budget {budget}."
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn push_baseline_frame(
    transport: &Arc<dyn SkydiveRtcTransport>,
    source: &Arc<dyn FrameSource>,
    baseline: &Arc<RwLock<Option<FrameBaseline>>>,
    has_pushed_video: &Arc<AtomicBool>,
    focus_paused_state: &Arc<Mutex<Option<FocusPauseReason>>>,
    video_push_lock: &Arc<tokio::sync::Mutex<()>>,
    counters: &Arc<SessionCounters>,
    freshness: Option<&MediaFreshness>,
    recorder: Option<&SessionRecorder>,
    max_width: u32,
    max_height: u32,
    max_patch_budget: Option<u64>,
    request_keyframe: bool,
) -> Result<Option<FocusPauseReason>, String> {
    let frame = source.capture_baseline(max_width, max_height).await?;
    if let Some(reason) = frame.focus_paused {
        has_pushed_video.store(false, Ordering::Release);
        let transitioned = {
            let mut slot = focus_paused_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.as_ref() != Some(&reason) {
                *slot = Some(reason);
                true
            } else {
                false
            }
        };
        if transitioned {
            counters.focus_pauses.fetch_add(1, Ordering::Relaxed);
            if let Some(rec) = recorder {
                rec.record_event("focus.paused", json!({ "reason": reason.as_str() }));
            }
        }
        return Ok(Some(reason));
    }

    validate_pushed_frame_budget(
        frame.frame_width,
        frame.frame_height,
        max_width,
        max_height,
        max_patch_budget,
    )?;

    let push_started = Instant::now();
    let frame_seq = {
        let _push_guard = video_push_lock.lock().await;
        if request_keyframe {
            let _ = transport.request_keyframe().await;
        }
        transport
            .push_video_rgb_or_i420(
                frame.pixel_format,
                frame.frame_width,
                frame.frame_height,
                frame.data,
            )
            .await
            .map_err(|err| format!("push_video_rgb_or_i420 failed: {err}"))?;
        has_pushed_video.store(true, Ordering::Release);
        (counters.frames_pushed.fetch_add(1, Ordering::AcqRel) + 1) as u64
    };
    {
        let mut slot = focus_paused_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
    }
    let push_ms = u64::try_from(push_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let source_bounds = frame.source_bounds.unwrap_or(frame.bounds);
    let has_strip = frame.strip_layout.is_some();
    let has_content = frame.content_rect.is_some();
    if let Ok(mut guard) = baseline.write() {
        *guard = Some(FrameBaseline {
            observation_id: frame.observation_id,
            source_bounds,
            bounds: frame.bounds,
            frame_width: frame.frame_width,
            frame_height: frame.frame_height,
            content_rect: frame.content_rect,
            strip_layout: frame.strip_layout,
            scene_map: frame.scene_map,
        });
    }
    if let Some(fresh) = freshness {
        fresh.mark_target_frame_pushed(frame_seq);
    }
    if let Some(rec) = recorder {
        let timings = build_frame_timings_json(
            frame.timings.as_ref(),
            frame.pixel_format,
            false,
            request_keyframe,
            push_ms,
            has_strip,
            has_content,
        );
        rec.record_frame_pushed_with_timings(
            frame.observation_id,
            frame.frame_width,
            frame.frame_height,
            [
                frame.bounds.x,
                frame.bounds.y,
                frame.bounds.width as i32,
                frame.bounds.height as i32,
            ],
            true,
            Some(timings),
        );
    }
    Ok(None)
}

/// Pushes one passive video frame. Never clears `focus_paused_state` before
/// succeeding, never errors on static post-pause repeat, and routes any target,
/// display, popup, or geometry change through an atomic baseline refresh (`B3-F3`).
#[allow(clippy::too_many_arguments)]
async fn push_passive_frame(
    transport: &Arc<dyn SkydiveRtcTransport>,
    source: &Arc<dyn FrameSource>,
    baseline: &Arc<RwLock<Option<FrameBaseline>>>,
    has_pushed_video: &Arc<AtomicBool>,
    focus_paused_state: &Arc<Mutex<Option<FocusPauseReason>>>,
    transition_gate: &Arc<AtomicBool>,
    video_push_lock: &Arc<tokio::sync::Mutex<()>>,
    counters: &Arc<SessionCounters>,
    freshness: Option<&MediaFreshness>,
    recorder: Option<&SessionRecorder>,
    max_width: u32,
    max_height: u32,
    max_patch_budget: Option<u64>,
    request_keyframe: bool,
) -> Result<PassivePushOutcome, String> {
    let pre_capture_obs_id = baseline
        .read()
        .ok()
        .and_then(|guard| guard.as_ref().map(|base| base.observation_id));
    let frame = source.capture_passive(max_width, max_height).await?;
    // Discard any passive frame captured across an atomic target transition so
    // pre-switch pixels can neither push onto the new stream nor trigger a
    // spurious second baseline invalidation (`B3-F3`).
    let post_capture_obs_id = baseline
        .read()
        .ok()
        .and_then(|guard| guard.as_ref().map(|base| base.observation_id));
    if transition_gate.load(Ordering::Acquire) || post_capture_obs_id != pre_capture_obs_id {
        return Ok(PassivePushOutcome::Noop);
    }
    if let Some(reason) = frame.focus_paused {
        // NEVER push desktop pixels or stale repeats while target focus/display is lost.
        has_pushed_video.store(false, Ordering::Release);
        let transitioned = {
            let mut slot = focus_paused_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.as_ref() != Some(&reason) {
                *slot = Some(reason);
                true
            } else {
                false
            }
        };
        if transitioned {
            counters.focus_pauses.fetch_add(1, Ordering::Relaxed);
            if let Some(rec) = recorder {
                rec.record_event("focus.paused", json!({ "reason": reason.as_str() }));
            }
            return Ok(PassivePushOutcome::FocusPaused(reason));
        }
        return Ok(PassivePushOutcome::Noop);
    }

    let currently_paused = focus_paused_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some();

    // B3-F3: Recovery from pause (even if static repeat!), FollowPointer display
    // switch, popup appear/disappear, or window move/resize/DPI shift MUST go
    // through the atomic RefreshTargetBaseline transition (releasing inputs,
    // invalidating old observation_id/freshness, and pushing a fresh IDR baseline).
    if currently_paused || frame.target_changed || frame.pending_monitor_switch.is_some() {
        return Ok(PassivePushOutcome::NeedsBaselineRefresh {
            switch_monitor_id: frame.pending_monitor_switch,
        });
    }

    let geometry_changed = baseline.read().ok().is_some_and(|guard| match &*guard {
        Some(base) => {
            let incoming_source = frame.source_bounds.unwrap_or(base.source_bounds);
            base.bounds != frame.bounds
                || base.source_bounds != incoming_source
                || base.frame_width != frame.frame_width
                || base.frame_height != frame.frame_height
                || base.content_rect != frame.content_rect
                || base.strip_layout != frame.strip_layout
        }
        None => true,
    });
    if geometry_changed {
        return Ok(PassivePushOutcome::NeedsBaselineRefresh {
            switch_monitor_id: None,
        });
    }

    validate_pushed_frame_budget(
        frame.frame_width,
        frame.frame_height,
        max_width,
        max_height,
        max_patch_budget,
    )?;

    let push_started = Instant::now();
    let (use_repeat, frame_seq) = {
        let _push_guard = video_push_lock.lock().await;
        // Re-check transition gate while holding the push serializer so a passive
        // frame can never interleave on the wire after a target transition began.
        let latest_obs_id = baseline
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().map(|base| base.observation_id));
        if transition_gate.load(Ordering::Acquire) || latest_obs_id != pre_capture_obs_id {
            return Ok(PassivePushOutcome::Noop);
        }
        if request_keyframe {
            let _ = transport.request_keyframe().await;
        }
        let use_repeat = frame.is_repeat && has_pushed_video.load(Ordering::Acquire);
        if use_repeat {
            transport
                .push_video_repeat()
                .await
                .map_err(|err| format!("push_video_repeat failed: {err}"))?;
        } else if !frame.data.is_empty() {
            transport
                .push_video_rgb_or_i420(
                    frame.pixel_format,
                    frame.frame_width,
                    frame.frame_height,
                    frame.data,
                )
                .await
                .map_err(|err| format!("push_video_rgb_or_i420 failed: {err}"))?;
            has_pushed_video.store(true, Ordering::Release);
        } else {
            return Ok(PassivePushOutcome::NeedsBaselineRefresh {
                switch_monitor_id: None,
            });
        }
        let seq = (counters.frames_pushed.fetch_add(1, Ordering::AcqRel) + 1) as u64;
        (use_repeat, seq)
    };
    if let Some(fresh) = freshness {
        fresh.record_pushed_frame(frame_seq);
    }
    let push_ms = u64::try_from(push_started.elapsed().as_millis()).unwrap_or(u64::MAX);

    if let Some(rec) = recorder {
        let timings = build_frame_timings_json(
            frame.timings.as_ref(),
            frame.pixel_format,
            use_repeat,
            request_keyframe,
            push_ms,
            frame.strip_layout.is_some(),
            frame.content_rect.is_some(),
        );
        rec.record_frame_pushed_with_timings(
            frame.observation_id,
            frame.frame_width,
            frame.frame_height,
            [
                frame.bounds.x,
                frame.bounds.y,
                frame.bounds.width as i32,
                frame.bounds.height as i32,
            ],
            false,
            Some(timings),
        );
    }
    Ok(PassivePushOutcome::Noop)
}

fn build_frame_timings_json(
    timings: Option<&FrameCaptureTimings>,
    pixel_format: VideoPixelFormat,
    is_repeat: bool,
    keyframe_requested: bool,
    push_ms: u64,
    has_strip_layout: bool,
    has_content_rect: bool,
) -> Value {
    let fmt = match pixel_format {
        VideoPixelFormat::Rgb24 => "rgb24",
        VideoPixelFormat::I420 => "i420",
    };
    match timings {
        Some(t) => json!({
            "backend": t.backend,
            "pixel_format": fmt,
            "is_repeat": is_repeat,
            "keyframe_requested": keyframe_requested,
            "has_strip_layout": has_strip_layout,
            "has_content_rect": has_content_rect,
            "capture_ms": t.capture_ms,
            "resize_ms": t.resize_ms,
            "convert_ms": t.convert_ms,
            "push_ms": push_ms,
        }),
        None => json!({
            "pixel_format": fmt,
            "is_repeat": is_repeat,
            "keyframe_requested": keyframe_requested,
            "has_strip_layout": has_strip_layout,
            "has_content_rect": has_content_rect,
            "push_ms": push_ms,
        }),
    }
}

fn set_close_reason(slot: &Mutex<Option<String>>, reason: &str) {
    let mut guard = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_none() {
        *guard = Some(reason.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirm_hub_cancels_pending_and_remembers_early_target_cancel() {
        let hub = ConfirmHub::new();
        // Cancel arriving before register tombstones the target id.
        hub.cancel((2, 0), Some("cmd_early"));
        assert_eq!(
            hub.register("cmd_early", (1, 0)).unwrap_err(),
            ConfirmOutcome::Canceled
        );

        // Active pending confirm cancelled out-of-band by higher sequence.
        let mut rx = hub.register("cmd_live", (3, 0)).expect("register");
        assert!(hub.has_pending());
        hub.cancel((4, 0), Some("cmd_live"));
        assert_eq!(rx.try_recv().expect("outcome"), ConfirmOutcome::Canceled);
        assert!(!hub.has_pending());
    }

    #[test]
    fn confirm_hub_resolves_approval_and_denial() {
        let hub = ConfirmHub::new();
        let mut rx = hub.register("cmd_ok", (1, 0)).expect("register");
        assert!(hub.resolve(Some("cmd_ok"), true));
        assert_eq!(rx.try_recv().expect("approved"), ConfirmOutcome::Approved);

        let mut rx2 = hub.register("cmd_no", (2, 0)).expect("register");
        assert!(hub.resolve(None, false));
        assert_eq!(rx2.try_recv().expect("denied"), ConfirmOutcome::Denied);
    }

    #[tokio::test]
    async fn p0_slow_passive_capture_never_blocks_ordered_command_acks() {
        use std::sync::atomic::AtomicU64;
        use divekit_contract::{
            BatchCleanup, BatchReceipt, CoreAction, ExecutionEpoch, ExecutionReceipt, HeldInputs,
            StepOutcome, StepReceipt,
        };
        use crate::contracts::{E1ActionReceipt, E1ActionStatus};
        use crate::skydive::dispatcher::{DispatcherConfig, E1ControlSink, FailClosedConfirmation};
        use crate::skydive::transport::{
            RtcTrackSelection, TransportFuture, TransportStats,
        };

        struct FastSink {
            batches: Arc<Mutex<Vec<Vec<CoreAction>>>>,
            queued: std::sync::mpsc::Receiver<()>,
        }
        impl E1ControlSink for FastSink {
            fn execute(
                &mut self,
                epoch: ExecutionEpoch,
                action: CoreAction,
            ) -> E1ActionReceipt {
                let _ = action;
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
                source_frame_id: Option<u64>,
                steps: Vec<CoreAction>,
            ) -> Result<BatchReceipt, E1ActionReceipt> {
                let obs = source_frame_id.unwrap_or(1);
                if self.batches.lock().unwrap().is_empty() {
                    self.queued.recv_timeout(Duration::from_secs(2)).expect("queued stroke");
                }
                let mut held = HeldInputs::default();
                if !steps.iter().any(|s| matches!(s, CoreAction::MouseUp { .. })) {
                    held.buttons.push(divekit_contract::MouseButton::Left);
                    held.keys = vec!["Win".into(), "RWin".into(), "Alt".into()];
                }
                let step_count = steps.len();
                self.batches.lock().unwrap().push(steps);
                let items = (0..step_count)
                    .map(|index| StepReceipt {
                        index,
                        outcome: StepOutcome::Executed,
                        receipt: Some(ExecutionReceipt {
                            observation_id: obs,
                            queued_ms: 0,
                            grounding_ms: None,
                            execution_ms: 0,
                        }),
                        code: None,
                        detail: None,
                    })
                    .collect();
                Ok(BatchReceipt {
                    source_observation_id: obs,
                    items,
                    cleanup: BatchCleanup::default(),
                    held,
                })
            }
        }

        struct SlowCaptureSource {
            passive_delay: Duration,
            passive_calls: AtomicU64,
        }
        impl FrameSource for SlowCaptureSource {
            fn capture_baseline(
                &self,
                w: u32,
                h: u32,
            ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
                Box::pin(async move {
                    let bounds = Rect { x: 0, y: 0, width: 1280, height: 720 };
                    Ok(CapturedVideoFrame::rgb24(7, bounds, w, h, vec![0u8; (w * h * 3) as usize]))
                })
            }
            fn capture_passive(
                &self,
                w: u32,
                h: u32,
            ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
                Box::pin(async move {
                    self.passive_calls.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(self.passive_delay).await;
                    let bounds = Rect { x: 0, y: 0, width: 1280, height: 720 };
                    Ok(CapturedVideoFrame::repeat(bounds, w, h))
                })
            }
        }

        struct NoopStop;
        impl EmergencyStopPort for NoopStop {
            fn emergency_stop(&self) -> SessionFuture<'_, Result<StopReport, String>> {
                Box::pin(async {
                    Ok(StopReport {
                        latched_epoch: ExecutionEpoch(1),
                        applied_prefix: 0,
                        in_flight_unknown: false,
                        cleanup_confirmed: true,
                        cleanup_error: None,
                    })
                })
            }
        }

        struct ScriptedTransport {
            tx: mpsc::UnboundedSender<TransportEvent>,
            rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<TransportEvent>>,
            frames_delivered: AtomicU64,
            baseline_delivered: Arc<Notify>,
            acks: Mutex<Vec<(String, Instant)>>,
            done_notify: Arc<Notify>,
            expected_acks: usize,
            queued: std::sync::mpsc::Sender<()>,
        }
        impl SkydiveRtcTransport for ScriptedTransport {
            fn selection(&self) -> RtcTrackSelection {
                RtcTrackSelection::NativeRust
            }
            fn create_offer(&self) -> TransportFuture<'_, String> {
                Box::pin(async { Ok(String::new()) })
            }
            fn set_answer(&self, _sdp: String) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
                Box::pin(async move {
                    let mut guard = self.acks.lock().unwrap();
                    guard.push((json, Instant::now()));
                    if guard.len() >= self.expected_acks {
                        self.done_notify.notify_one();
                    }
                    Ok(())
                })
            }
            fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
                Box::pin(async move {
                    let event = self.rx.lock().await.recv().await;
                    if matches!(event, Some(TransportEvent::Log(_))) {
                        self.queued.send(()).unwrap();
                    }
                    Ok(event)
                })
            }
            fn push_video_rgb_or_i420(
                &self,
                _f: VideoPixelFormat,
                _w: u32,
                _h: u32,
                _d: Vec<u8>,
            ) -> TransportFuture<'_, ()> {
                Box::pin(async move {
                    let frames_sent = self.frames_delivered.fetch_add(1, Ordering::Relaxed) + 1;
                    let _ = self.tx.send(TransportEvent::VideoDelivered { frames_sent });
                    if frames_sent == 1 {
                        self.baseline_delivered.notify_one();
                    }
                    Ok(())
                })
            }
            fn push_audio_pcm16(&self, _s: Vec<i16>) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn request_keyframe(&self) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn stats(&self) -> TransportFuture<'_, TransportStats> {
                Box::pin(async { Ok(TransportStats::default()) })
            }
            fn close(&self) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let done_notify = Arc::new(Notify::new());
        let baseline_delivered = Arc::new(Notify::new());
        let (queued, queued_rx) = std::sync::mpsc::channel();
        let batches = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(ScriptedTransport {
            queued,
            tx: tx.clone(),
            rx: tokio::sync::Mutex::new(rx),
            frames_delivered: AtomicU64::new(0),
            baseline_delivered: Arc::clone(&baseline_delivered),
            acks: Mutex::new(Vec::new()),
            done_notify: Arc::clone(&done_notify),
            expected_acks: 6,
        });
        let source = Arc::new(SlowCaptureSource {
            passive_delay: Duration::from_millis(600),
            passive_calls: AtomicU64::new(0),
        });
        let dispatcher = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, Rect { x: 0, y: 0, width: 1280, height: 720 })
                .with_stroke_settle_ms(16),
            Box::new(FastSink { batches: Arc::clone(&batches), queued: queued_rx }),
            Box::new(FailClosedConfirmation),
        );
        let cancel = CancellationToken::new();
        let cancel_on_done = cancel.clone();

        let started = Arc::new(Mutex::new(Instant::now()));
        let sender_started = Arc::clone(&started);
        let sender = tokio::spawn(async move {
            baseline_delivered.notified().await;
            *sender_started.lock().unwrap() = Instant::now();
            let created = json!({
                "type": "session.created",
                "session": {"computer": {"keyboard": {"keys": ["cmd", "ctrl"]}}}
            });
            tx.send(TransportEvent::DataMessage(created.to_string())).unwrap();
            for i in 0..6u32 {
                let command = match i {
                    0 => json!({"type":"computer.drag", "button":"left"}),
                    5 => json!({"type":"computer.release"}),
                    _ => json!({"type":"computer.move", "x":{"absolute":100 + i * 20}, "y":{"absolute":200}}),
                };
                let ev = json!({
                    "type": "computer.commands", "batch_seq": i + 1,
                    "updates": [{"op":"ready", "command_id":format!("cmd_{i}"), "command":command}]
                });
                tx.send(TransportEvent::DataMessage(ev.to_string())).unwrap();
            }
            tx.send(TransportEvent::Log("stroke queued".into())).unwrap();
        });

        let waiter = tokio::spawn(async move {
            done_notify.notified().await;
            cancel_on_done.cancel();
        });

        let outcome = run_decoupled_session(
            transport.clone(),
            dispatcher,
            source,
            Arc::new(NoopStop),
            Arc::new(ConfirmHub::new()),
            None,
            cancel,
            DecoupledSessionConfig {
                frame_interval: Duration::from_millis(66),
                max_video_width: 1280,
                max_video_height: 720,
                timeout: Some(Duration::from_secs(5)),
                media_freshness_max_age: Some(DEFAULT_MEDIA_FRESHNESS_MAX_AGE),
                ..DecoupledSessionConfig::default()
            },
        )
        .await
        .expect("session completes");
        let _ = sender.await;
        let _ = waiter.await;

        let acks = transport.acks.lock().unwrap();
        let result_acks: Vec<_> = acks
            .iter()
            .filter(|(raw, _)| raw.contains("computer.command.results"))
            .collect();
        assert_eq!(outcome.commands_succeeded, 6);
        assert_eq!(result_acks.len(), 6);
        let batches = batches.lock().unwrap();
        assert_eq!(batches.len(), 3, "press, queued stroke, release: {batches:?}");
        assert!(batches[0].iter().any(|s| matches!(s, CoreAction::MouseDown { .. })));
        assert!(batches[2].iter().any(|s| matches!(s, CoreAction::MouseUp { .. })));
        assert_eq!(batches[1].len(), 8);
        let points: Vec<_> = batches[1].chunks_exact(2).map(|pair| match pair {
            [CoreAction::Move { target: divekit_contract::Target::Point(p) }, CoreAction::WaitMs(16)] => {
                p.to_pixel(Rect { x: 0, y: 0, width: 1280, height: 720 }).unwrap()
            }
            other => panic!("expected sampled point and configured settle: {other:?}"),
        }).collect();
        assert_eq!(points, [(120, 200), (140, 200), (160, 200), (180, 200)]);
        // Every ACK must arrive far faster than a single 600 ms passive capture!
        let batch_started = *started.lock().unwrap();
        let all_acks_elapsed = result_acks.last().unwrap().1.duration_since(batch_started);
        assert!(
            all_acks_elapsed < Duration::from_millis(300),
            "6 ordered batches must not wait behind 600ms passive capture, took {all_acks_elapsed:?}"
        );
        for (idx, (raw, _)) in result_acks.iter().enumerate() {
            let frame: Value = serde_json::from_str(raw).unwrap();
            let expected = if idx == 5 { json!([]) } else { json!(["cmd"]) };
            assert_eq!(frame["held_modifiers"], expected);
            assert!(
                raw.contains(&format!("cmd_{idx}")),
                "ACK #{idx} out of order: {raw}"
            );
        }
    }

    #[tokio::test]
    async fn decoupled_session_handles_history_attachments_and_media_freshness_gating() {
        use std::sync::atomic::AtomicU64;
        use divekit_contract::{CoreAction, ExecutionEpoch};
        use crate::contracts::{E1ActionReceipt, E1ActionStatus};
        use crate::skydive::dispatcher::{DispatcherConfig, E1ControlSink, FailClosedConfirmation};
        use crate::skydive::state_store::SkydiveStateStore;
        use crate::skydive::transport::{RtcTrackSelection, TransportFuture, TransportStats};

        struct RecordingSink {
            actions: Arc<Mutex<Vec<CoreAction>>>,
        }
        impl E1ControlSink for RecordingSink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                self.actions.lock().unwrap().push(action);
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

        struct SilentFrameSource;
        impl FrameSource for SilentFrameSource {
            fn capture_baseline(
                &self,
                w: u32,
                h: u32,
            ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
                Box::pin(async move {
                    let bounds = Rect { x: 0, y: 0, width: 1280, height: 720 };
                    Ok(CapturedVideoFrame::rgb24(1, bounds, w, h, vec![0u8; (w * h * 3) as usize]))
                })
            }
            fn capture_passive(
                &self,
                _w: u32,
                _h: u32,
            ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
                Box::pin(async move { Err("stalled capture".to_owned()) })
            }
        }

        struct NoopStop;
        impl EmergencyStopPort for NoopStop {
            fn emergency_stop(&self) -> SessionFuture<'_, Result<StopReport, String>> {
                Box::pin(async {
                    Ok(StopReport {
                        latched_epoch: ExecutionEpoch(1),
                        applied_prefix: 0,
                        in_flight_unknown: false,
                        cleanup_confirmed: true,
                        cleanup_error: None,
                    })
                })
            }
        }

        struct ManualDeliveryTransport {
            rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<TransportEvent>>,
            outbound: Mutex<Vec<String>>,
            notify: Arc<Notify>,
        }
        impl SkydiveRtcTransport for ManualDeliveryTransport {
            fn selection(&self) -> RtcTrackSelection {
                RtcTrackSelection::NativeRust
            }
            fn create_offer(&self) -> TransportFuture<'_, String> {
                Box::pin(async { Ok(String::new()) })
            }
            fn set_answer(&self, _sdp: String) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
                Box::pin(async move {
                    self.outbound.lock().unwrap().push(json);
                    self.notify.notify_waiters();
                    Ok(())
                })
            }
            fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
                Box::pin(async move { Ok(self.rx.lock().await.recv().await) })
            }
            fn push_video_rgb_or_i420(
                &self,
                _f: VideoPixelFormat,
                _w: u32,
                _h: u32,
                _d: Vec<u8>,
            ) -> TransportFuture<'_, ()> {
                // Intentionally does NOT emit `VideoDelivered` on pipe write:
                // only explicit `TransportEvent::VideoDelivered` proves track delivery.
                Box::pin(async { Ok(()) })
            }
            fn push_audio_pcm16(&self, _s: Vec<i16>) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn request_keyframe(&self) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn stats(&self) -> TransportFuture<'_, TransportStats> {
                Box::pin(async { Ok(TransportStats::default()) })
            }
            fn close(&self) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
        }

        // 1. Deterministic MediaFreshness unit assertions.
        let t0 = Instant::now();
        let mf = MediaFreshness::new(Duration::from_millis(50));
        assert_eq!(mf.authorize_at(None, t0), Err("no_video_frame_delivered"));
        let e1 = mf.record_delivery_at(t0);
        assert_eq!(mf.fresh_epoch_at(t0), Some(e1));
        assert_eq!(mf.authorize_at(Some(e1), t0 + Duration::from_millis(20)), Ok(()));
        assert_eq!(
            mf.authorize_at(Some(e1), t0 + Duration::from_millis(80)),
            Err("media_stream_stalled")
        );
        let e2 = mf.record_delivery_at(t0 + Duration::from_millis(90));
        assert_eq!(mf.authorize_at(Some(e2), t0 + Duration::from_millis(100)), Ok(()));

        // 2. Full `run_decoupled_session` test: history + attachment + freshness gating & recovery.
        let store_dir = tempfile::tempdir().expect("tempdir");
        let store = SkydiveStateStore::open(&store_dir.path().join("state.sqlite")).expect("open sqlite");
        let store = Arc::new(Mutex::new(store));
        let actions = Arc::new(Mutex::new(Vec::new()));
        let dispatcher = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, Rect { x: 0, y: 0, width: 1280, height: 720 }),
            Box::new(RecordingSink {
                actions: Arc::clone(&actions),
            }),
            Box::new(FailClosedConfirmation),
        )
        .with_state_store(Arc::clone(&store));

        let (tx, rx) = mpsc::unbounded_channel();
        let notify = Arc::new(Notify::new());
        let transport = Arc::new(ManualDeliveryTransport {
            rx: tokio::sync::Mutex::new(rx),
            outbound: Mutex::new(Vec::new()),
            notify: Arc::clone(&notify),
        });
        let cancel = CancellationToken::new();

        // Driver task feeds: history request, attachment request, stalled move + release,
        // then VideoDelivered, then recovered move, then closes session.
        let driver_tx = tx.clone();
        let driver_transport = Arc::clone(&transport);
        let driver_notify = Arc::clone(&notify);
        let driver_frames = AtomicU64::new(0);
        let driver = tokio::spawn(async move {
            let wait_for_substring = |needle: &'static str| {
                let transport = Arc::clone(&driver_transport);
                let notify = Arc::clone(&driver_notify);
                async move {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                    loop {
                        if transport
                            .outbound
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|msg| msg.contains(needle))
                        {
                            return;
                        }
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "timed out waiting for outbound message containing {needle:?}"
                        );
                        let _ = tokio::time::timeout(Duration::from_millis(50), notify.notified())
                            .await;
                    }
                }
            };

            // (a) memory.history.request & memory.attachment.request in live session
            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({"type": "memory.history.request", "page_index": 0, "stream": "main"})
                        .to_string(),
                ))
                .unwrap();
            wait_for_substring("memory.history.page").await;

            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({
                        "type": "memory.attachment.request",
                        "transfer_id": "tr_live_1",
                        "attachment_id": "att_live_1"
                    })
                    .to_string(),
                ))
                .unwrap();
            wait_for_substring("memory.attachment.unavailable").await;

            // (b) Before any VideoDelivered: move is rejected (`no_video_frame_delivered`),
            //     while `release` is ALWAYS allowed!
            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({
                        "type": "computer.commands",
                        "batch_seq": 1,
                        "updates": [
                            {"op": "ready", "command_id": "c_undelivered_move", "command": {"type": "move", "x": 100, "y": 100}},
                            {"op": "ready", "command_id": "c_undelivered_release", "command": {"type": "release"}}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap();
            wait_for_substring("c_undelivered_move").await;

            // (c) Deliver one real video frame -> move succeeds!
            let f1 = driver_frames.fetch_add(1, Ordering::Relaxed) + 1;
            driver_tx
                .send(TransportEvent::VideoDelivered { frames_sent: f1 })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(15)).await;
            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({
                        "type": "computer.commands",
                        "batch_seq": 2,
                        "updates": [
                            {"op": "ready", "command_id": "c_fresh_move", "command": {"type": "move", "x": 200, "y": 200}}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap();
            wait_for_substring("c_fresh_move").await;

            // (d) Stall beyond max_age (80 ms > 60 ms) -> move is rejected (`media_stream_stalled`),
            //     while `stop` still succeeds!
            tokio::time::sleep(Duration::from_millis(90)).await;
            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({
                        "type": "computer.commands",
                        "batch_seq": 3,
                        "updates": [
                            {"op": "ready", "command_id": "c_stalled_move", "command": {"type": "move", "x": 300, "y": 300}},
                            {"op": "ready", "command_id": "c_stalled_stop", "command": {"type": "stop"}}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap();
            wait_for_substring("c_stalled_move").await;

            // (e) Resume video delivery -> move succeeds again!
            let f2 = driver_frames.fetch_add(1, Ordering::Relaxed) + 1;
            driver_tx
                .send(TransportEvent::VideoDelivered { frames_sent: f2 })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(15)).await;
            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({
                        "type": "computer.commands",
                        "batch_seq": 4,
                        "updates": [
                            {"op": "ready", "command_id": "c_recovered_move", "command": {"type": "move", "x": 400, "y": 400}}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap();
            wait_for_substring("c_recovered_move").await;

            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({"type": "session.closed", "reason": "server_closed"}).to_string(),
                ))
                .unwrap();
        });

        let outcome = run_decoupled_session(
            transport.clone(),
            dispatcher,
            Arc::new(SilentFrameSource),
            Arc::new(NoopStop),
            Arc::new(ConfirmHub::new()),
            None,
            cancel,
            DecoupledSessionConfig {
                frame_interval: Duration::from_secs(60),
                max_video_width: 1280,
                max_video_height: 720,
                timeout: Some(Duration::from_secs(5)),
                media_freshness_max_age: Some(Duration::from_millis(60)),
                ..DecoupledSessionConfig::default()
            },
        )
        .await
        .expect("session completes");
        driver.await.expect("driver completes");

        let outbound = transport.outbound.lock().unwrap();
        let all_outbound = outbound.join("\n");
        assert!(all_outbound.contains("\"type\":\"memory.history.page\""), "{all_outbound}");
        assert!(
            all_outbound.contains("\"type\":\"memory.attachment.unavailable\""),
            "{all_outbound}"
        );
        assert!(
            all_outbound.contains("no_video_frame_delivered"),
            "undelivered move must fail with no_video_frame_delivered: {all_outbound}"
        );
        assert!(
            all_outbound.contains("media_stream_stalled"),
            "stalled move must fail with media_stream_stalled: {all_outbound}"
        );
        // 4 succeeded (c_undelivered_release, c_fresh_move, c_stalled_stop, c_recovered_move),
        // 2 failed (c_undelivered_move, c_stalled_move).
        assert_eq!(outcome.commands_succeeded, 4, "outbound: {all_outbound}");
        assert_eq!(outcome.commands_failed, 2, "outbound: {all_outbound}");

        let recorded_actions = actions.lock().unwrap();
        let move_count = recorded_actions
            .iter()
            .flat_map(|a| match a {
                CoreAction::Batch { steps } => steps.as_slice(),
                single => std::slice::from_ref(single),
            })
            .filter(|a| matches!(a, CoreAction::Move { .. }))
            .count();
        assert_eq!(
            move_count, 2,
            "only c_fresh_move and c_recovered_move may reach E1: {recorded_actions:?}"
        );
    }

    #[tokio::test]
    async fn media_freshness_rejects_none_ingress_retroactive_frame_and_mid_batch_sleep_stall() {
        use divekit_contract::{CoreAction, ExecutionEpoch};
        use crate::contracts::{E1ActionReceipt, E1ActionStatus};
        use crate::skydive::dispatcher::{
            DispatcherConfig, E1ControlSink, FailClosedConfirmation, SleepModel,
        };
        use crate::skydive::transport::{RtcTrackSelection, TransportFuture, TransportStats};

        // 1. Deterministic unit check: `ingress_epoch == None` is NEVER retroactively approved
        //    by a later delivery; default 5s max_age rejects after 5250ms stall.
        let t0 = Instant::now();
        let mf_5s = MediaFreshness::new(Duration::from_secs(5));
        assert_eq!(mf_5s.fresh_epoch_at(t0), None);
        assert_eq!(mf_5s.authorize_at(None, t0), Err("no_video_frame_delivered"));
        let e1 = mf_5s.record_delivery_at(t0 + Duration::from_millis(10));
        assert_eq!(
            mf_5s.authorize_at(None, t0 + Duration::from_millis(10)),
            Err("media_stream_stalled"),
            "batch stamped None at ingress must NOT be retroactively approved by later frame"
        );
        assert_eq!(
            mf_5s.authorize_at(Some(e1), t0 + Duration::from_millis(100)),
            Ok(())
        );
        assert_eq!(
            mf_5s.authorize_at(Some(e1), t0 + Duration::from_millis(5260)),
            Err("media_stream_stalled"),
            "frame-dependent command after 5250ms sleep without new frames must fail"
        );

        // 2. Real decoupled session:
        //    (a) Queue a batch while NO video frame has been delivered (behind a 140ms sleep),
        //        deliver a frame before it dequeues -> queued Move MUST still be rejected (0 Moves).
        //    (b) After fresh delivery, send `[sleep 200ms, move]` under 100ms max_age with no
        //        new frames during sleep -> Move MUST fail with `media_stream_stalled` (0 Moves).
        //    (c) Hold Ctrl, then close with a failing final ReleaseAll -> `stop_cleanup_confirmed == Some(false)`.
        struct RecordingSink {
            actions: Arc<Mutex<Vec<CoreAction>>>,
            fail_release_all: Arc<AtomicBool>,
        }
        impl E1ControlSink for RecordingSink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                self.actions.lock().unwrap().push(action.clone());
                if matches!(action, CoreAction::ReleaseAll)
                    && self.fail_release_all.load(Ordering::SeqCst)
                {
                    return E1ActionReceipt {
                        epoch,
                        status: E1ActionStatus::Failed,
                        code: Some("e1_cleanup_failed".to_owned()),
                        detail: Some("release_all denied".to_owned()),
                        output: None,
                        held_modifiers: Vec::new(),
                    };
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
        struct SilentFrameSource;
        impl FrameSource for SilentFrameSource {
            fn capture_baseline(
                &self,
                w: u32,
                h: u32,
            ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
                Box::pin(async move {
                    let bounds = Rect {
                        x: 0,
                        y: 0,
                        width: 1280,
                        height: 720,
                    };
                    Ok(CapturedVideoFrame::rgb24(
                        1,
                        bounds,
                        w,
                        h,
                        vec![0u8; (w * h * 3) as usize],
                    ))
                })
            }
            fn capture_passive(
                &self,
                _w: u32,
                _h: u32,
            ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
                Box::pin(async { Err("silent test frame source".to_owned()) })
            }
        }
        struct NoopStop;
        impl EmergencyStopPort for NoopStop {
            fn emergency_stop(&self) -> SessionFuture<'_, Result<StopReport, String>> {
                Box::pin(async {
                    Ok(StopReport {
                        latched_epoch: ExecutionEpoch(1),
                        applied_prefix: 0,
                        in_flight_unknown: false,
                        cleanup_confirmed: true,
                        cleanup_error: None,
                    })
                })
            }
        }
        struct ManualTransport {
            rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<TransportEvent>>,
            outbound: Mutex<Vec<String>>,
            notify: Arc<Notify>,
        }
        impl SkydiveRtcTransport for ManualTransport {
            fn selection(&self) -> RtcTrackSelection {
                RtcTrackSelection::NativeRust
            }
            fn create_offer(&self) -> TransportFuture<'_, String> {
                Box::pin(async { Ok(String::new()) })
            }
            fn set_answer(&self, _sdp: String) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn send_event(&self, json_text: String) -> TransportFuture<'_, ()> {
                self.outbound.lock().unwrap().push(json_text);
                self.notify.notify_waiters();
                Box::pin(async { Ok(()) })
            }
            fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
                Box::pin(async move { Ok(self.rx.lock().await.recv().await) })
            }
            fn push_video_rgb_or_i420(
                &self,
                _format: VideoPixelFormat,
                _width: u32,
                _height: u32,
                _data: Vec<u8>,
            ) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn push_audio_pcm16(&self, _samples: Vec<i16>) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn request_keyframe(&self) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn stats(&self) -> TransportFuture<'_, TransportStats> {
                Box::pin(async { Ok(TransportStats::default()) })
            }
            fn close(&self) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
        }

        let actions = Arc::new(Mutex::new(Vec::new()));
        let fail_release_all = Arc::new(AtomicBool::new(false));
        let mut dispatcher = SkydiveDispatcher::new(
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
            .with_sleep_model(SleepModel::Real),
            Box::new(RecordingSink {
                actions: Arc::clone(&actions),
                fail_release_all: Arc::clone(&fail_release_all),
            }),
            Box::new(FailClosedConfirmation),
        );
        dispatcher.set_require_verified_source_frame(false);

        let (tx, rx) = mpsc::unbounded_channel();
        let notify = Arc::new(Notify::new());
        let transport = Arc::new(ManualTransport {
            rx: tokio::sync::Mutex::new(rx),
            outbound: Mutex::new(Vec::new()),
            notify: Arc::clone(&notify),
        });
        let cancel = CancellationToken::new();

        let driver_tx = tx.clone();
        let driver_transport = Arc::clone(&transport);
        let driver_notify = Arc::clone(&notify);
        let driver_fail_release = Arc::clone(&fail_release_all);
        let driver = tokio::spawn(async move {
            let wait_for = |needle: &'static str| {
                let transport = Arc::clone(&driver_transport);
                let notify = Arc::clone(&driver_notify);
                async move {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        if transport
                            .outbound
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|msg| msg.contains(needle))
                        {
                            return;
                        }
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "timed out waiting for {needle:?}"
                        );
                        let _ = tokio::time::timeout(Duration::from_millis(25), notify.notified())
                            .await;
                    }
                }
            };

            // (a) Occupy executor with sleep 140ms, queue `c_retro_move` while NO frame delivered,
            //     then deliver frame #1 before `c_retro_move` dequeues.
            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({
                        "type": "computer.commands",
                        "batch_seq": 1,
                        "updates": [{"op": "ready", "command_id": "c_blocker_sleep", "command": {"type": "sleep", "ms": 140}}]
                    })
                    .to_string(),
                ))
                .unwrap();
            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({
                        "type": "computer.commands",
                        "batch_seq": 2,
                        "updates": [{"op": "ready", "command_id": "c_retro_move", "command": {"type": "move", "x": 100, "y": 100}}]
                    })
                    .to_string(),
                ))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            driver_tx
                .send(TransportEvent::VideoDelivered { frames_sent: 1 })
                .unwrap();
            wait_for("c_retro_move").await;

            // (b) Deliver fresh frame #2, immediately send `[sleep 200ms, c_post_sleep_move]`
            //     under max_age = 100ms with NO new frames during sleep.
            driver_tx
                .send(TransportEvent::VideoDelivered { frames_sent: 2 })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(15)).await;
            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({
                        "type": "computer.commands",
                        "batch_seq": 3,
                        "updates": [
                            {"op": "ready", "command_id": "c_mid_sleep", "command": {"type": "sleep", "ms": 200}},
                            {"op": "ready", "command_id": "c_post_sleep_move", "command": {"type": "move", "x": 200, "y": 200}}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap();
            wait_for("c_post_sleep_move").await;

            // (c) Deliver fresh frame #3, hold Ctrl, then close with failing final ReleaseAll.
            driver_tx
                .send(TransportEvent::VideoDelivered { frames_sent: 3 })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(15)).await;
            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({
                        "type": "computer.commands",
                        "batch_seq": 4,
                        "updates": [{"op": "ready", "command_id": "c_hold_exit", "command": {"type": "hold", "key": "ctrl"}}]
                    })
                    .to_string(),
                ))
                .unwrap();
            wait_for("c_hold_exit").await;
            driver_fail_release.store(true, Ordering::SeqCst);
            driver_tx
                .send(TransportEvent::DataMessage(
                    json!({"type": "session.closed", "reason": "server_closed"}).to_string(),
                ))
                .unwrap();
        });

        let outcome = run_decoupled_session(
            transport.clone(),
            dispatcher,
            Arc::new(SilentFrameSource),
            Arc::new(NoopStop),
            Arc::new(ConfirmHub::new()),
            None,
            cancel,
            DecoupledSessionConfig {
                frame_interval: Duration::from_secs(60),
                max_video_width: 1280,
                max_video_height: 720,
                timeout: Some(Duration::from_secs(10)),
                media_freshness_max_age: Some(Duration::from_millis(100)),
                ..DecoupledSessionConfig::default()
            },
        )
        .await
        .expect("session completes");
        driver.await.expect("driver completes");

        let outbound = transport.outbound.lock().unwrap();
        let find_result = |cmd_id: &str| -> Option<Value> {
            outbound.iter().find_map(|raw| {
                let frame: Value = serde_json::from_str(raw).ok()?;
                frame
                    .get("results")?
                    .as_array()?
                    .iter()
                    .find(|item| item.get("command_id").and_then(Value::as_str) == Some(cmd_id))
                    .cloned()
            })
        };
        let retro = find_result("c_retro_move").expect("c_retro_move result present");
        assert_eq!(retro["status"], "failed", "retro: {retro}");
        assert_eq!(retro["code"], "media_stream_stalled", "retro: {retro}");
        let post_sleep =
            find_result("c_post_sleep_move").expect("c_post_sleep_move result present");
        assert_eq!(post_sleep["status"], "failed", "post_sleep: {post_sleep}");
        assert_eq!(
            post_sleep["code"], "media_stream_stalled",
            "post_sleep: {post_sleep}"
        );
        let recorded_actions = actions.lock().unwrap();
        let move_count = recorded_actions
            .iter()
            .flat_map(|a| match a {
                CoreAction::Batch { steps } => steps.as_slice(),
                single => std::slice::from_ref(single),
            })
            .filter(|a| matches!(a, CoreAction::Move { .. }))
            .count();
        assert_eq!(
            move_count, 0,
            "neither retroactive nor post-sleep Move may reach E1: {recorded_actions:?}"
        );
        assert_eq!(
            outcome.stop_cleanup_confirmed,
            Some(false),
            "unconfirmed final ReleaseAll on normal exit must surface as stop_cleanup_confirmed=Some(false)"
        );
        assert!(
            outcome
                .stop_cleanup_error
                .as_deref()
                .is_some_and(|e| e.contains("e1_cleanup_failed")),
            "expected e1_cleanup_failed detail, got {:?}",
            outcome.stop_cleanup_error
        );
    }

    #[test]
    fn video_config_accepts_60_fps_and_zero_auto_bitrate_without_clamping_to_30() {
        let cfg = SkydiveVideoConfig {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_bps: 0,
            intra_frame_period: 0,
        };
        assert_eq!(cfg.validate(), Ok(()));
        let norm = cfg.normalized();
        assert_eq!(norm.fps, 60);
        assert_eq!(norm.bitrate_bps, 0);
        assert_eq!(norm.intra_frame_period, 120);
        assert_eq!(cfg.frame_interval(), Duration::from_nanos(1_000_000_000 / 60));
    }

    #[tokio::test]
    async fn desktop_capture_disabled_emits_zero_frames_and_routes_user_text_followup() {
        use crate::contracts::{E1ActionReceipt, E1ActionStatus};
        use crate::skydive::dispatcher::{DispatcherConfig, E1ControlSink, FailClosedConfirmation};
        use crate::skydive::transport::{RtcTrackSelection, TransportFuture, TransportStats};
        use divekit_contract::{CoreAction, ExecutionEpoch};

        struct NoopSink;
        impl E1ControlSink for NoopSink {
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
        }

        struct RecordingTransport {
            rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<TransportEvent>>,
            outbound: Mutex<Vec<String>>,
            video_pushes: AtomicUsize,
        }
        impl SkydiveRtcTransport for RecordingTransport {
            fn selection(&self) -> RtcTrackSelection {
                RtcTrackSelection::NativeRust
            }
            fn create_offer(&self) -> TransportFuture<'_, String> {
                Box::pin(async { Ok(String::new()) })
            }
            fn set_answer(&self, _sdp: String) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn send_event(&self, json_text: String) -> TransportFuture<'_, ()> {
                self.outbound.lock().unwrap().push(json_text);
                Box::pin(async { Ok(()) })
            }
            fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
                Box::pin(async move { Ok(self.rx.lock().await.recv().await) })
            }
            fn push_video_rgb_or_i420(
                &self,
                _format: VideoPixelFormat,
                _width: u32,
                _height: u32,
                _data: Vec<u8>,
            ) -> TransportFuture<'_, ()> {
                self.video_pushes.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn push_audio_pcm16(&self, _samples: Vec<i16>) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn request_keyframe(&self) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn stats(&self) -> TransportFuture<'_, TransportStats> {
                Box::pin(async { Ok(TransportStats::default()) })
            }
            fn close(&self) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
        }

        struct CountingFrameSource(Arc<AtomicUsize>);
        impl FrameSource for CountingFrameSource {
            fn capture_baseline(
                &self,
                _max_w: u32,
                _max_h: u32,
            ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
                let calls = Arc::clone(&self.0);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err("capture_baseline must never be called when desktop_capture_enabled=false".to_owned())
                })
            }
            fn capture_passive(
                &self,
                _max_w: u32,
                _max_h: u32,
            ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
                let calls = Arc::clone(&self.0);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err("capture_passive must never be called when desktop_capture_enabled=false".to_owned())
                })
            }
        }

        struct LocalNoopStop;
        impl EmergencyStopPort for LocalNoopStop {
            fn emergency_stop(&self) -> SessionFuture<'_, Result<StopReport, String>> {
                Box::pin(async {
                    Ok(StopReport {
                        latched_epoch: ExecutionEpoch(1),
                        applied_prefix: 0,
                        in_flight_unknown: false,
                        cleanup_confirmed: true,
                        cleanup_error: None,
                    })
                })
            }
        }

        struct RecordingFocusToolExecutor(Arc<AtomicUsize>);
        impl SkydiveToolExecutor for RecordingFocusToolExecutor {
            fn wire_tools(&self) -> Vec<Value> {
                vec![json!({
                    "type": "function",
                    "name": "focus_app",
                    "description": "Focus a target application window.",
                    "parameters": {
                        "type": "object",
                        "properties": { "app": { "type": "string" } },
                        "required": ["app"],
                        "additionalProperties": false
                    }
                })]
            }

            fn execute_tool<'a>(
                &'a self,
                call: SkydiveToolCallRequest,
            ) -> SessionFuture<'a, SkydiveToolExecOutcome> {
                let calls = Arc::clone(&self.0);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    SkydiveToolExecOutcome::succeeded_json(
                        &json!({ "ok": true, "tool": call.name }),
                        false,
                    )
                })
            }
        }

        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let transport = Arc::new(RecordingTransport {
            rx: tokio::sync::Mutex::new(ev_rx),
            outbound: Mutex::new(Vec::new()),
            video_pushes: AtomicUsize::new(0),
        });
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        };
        let dispatcher = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, bounds),
            Box::new(NoopSink),
            Box::new(FailClosedConfirmation),
        );
        let capture_calls = Arc::new(AtomicUsize::new(0));
        let focus_tool_calls = Arc::new(AtomicUsize::new(0));
        let (text_tx, text_rx) = mpsc::unbounded_channel();
        let stop = CancellationToken::new();
        let stop_driver = stop.clone();
        let focus_calls_driver = Arc::clone(&focus_tool_calls);
        let driver = tokio::spawn(async move {
            let (reply_tx, reply_rx) = oneshot::channel();
            text_tx
                .send(UserTextFollowUp {
                    text: "第二句续发内容".to_owned(),
                    submission_id: "sub-r1-followup".to_owned(),
                    reply: reply_tx,
                })
                .expect("send follow-up");
            let sent = reply_rx.await.expect("followup reply");
            assert!(sent.is_ok(), "followup delivery failed: {sent:?}");

            // Trigger a focus switch (`focus_app`) while desktop_capture_enabled=false:
            // must succeed and execute 0 E1 capture_baseline/observe calls (GAP-06).
            ev_tx
                .send(TransportEvent::DataMessage(
                    json!({
                        "type": "tool.call",
                        "call_id": "call-focus-r2",
                        "name": "focus_app",
                        "arguments": { "app": "notepad" }
                    })
                    .to_string(),
                ))
                .expect("send focus_app call");
            for _ in 0..40 {
                if focus_calls_driver.load(Ordering::SeqCst) >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
            stop_driver.cancel();
        });

        let outcome = run_decoupled_session(
            transport.clone(),
            dispatcher,
            Arc::new(CountingFrameSource(Arc::clone(&capture_calls))),
            Arc::new(LocalNoopStop),
            Arc::new(ConfirmHub::new()),
            None,
            stop,
            DecoupledSessionConfig {
                desktop_capture_enabled: false,
                tool_executor: Some(Arc::new(RecordingFocusToolExecutor(Arc::clone(
                    &focus_tool_calls,
                )))),
                user_text_rx: Some(Arc::new(tokio::sync::Mutex::new(Some(text_rx)))),
                ..DecoupledSessionConfig::default()
            },
        )
        .await
        .expect("decoupled session finishes");
        driver.await.expect("driver");

        assert_eq!(
            focus_tool_calls.load(Ordering::SeqCst),
            1,
            "focus_app tool call must execute"
        );
        assert_eq!(
            capture_calls.load(Ordering::SeqCst),
            0,
            "focus switch with desktop_capture_enabled=false must trigger 0 E1 capture/observe calls"
        );
        assert_eq!(transport.video_pushes.load(Ordering::SeqCst), 0);
        assert_eq!(outcome.frames_pushed, 0);
        let outbound = transport.outbound.lock().unwrap();
        assert!(
            outbound.iter().any(|raw| {
                serde_json::from_str::<Value>(raw).is_ok_and(|v| {
                    v.get("type").and_then(Value::as_str) == Some("input.text.append")
                        && v.get("text").and_then(Value::as_str) == Some("第二句续发内容")
                        && v.get("submission_id").and_then(Value::as_str) == Some("sub-r1-followup")
                })
            }),
            "expected outbound input.text.append frame, got: {outbound:?}"
        );
    }

    mod p2_2_close {
        use super::*;
        use divekit_contract::{CoreAction, ExecutionEpoch};
        use crate::contracts::{E1ActionReceipt, E1ActionStatus};
        use crate::skydive::SkydiveStateStore;
        use crate::skydive::dispatcher::{DispatcherConfig, E1ControlSink, FailClosedConfirmation};
        use crate::skydive::transport::{RtcTrackSelection, TransportFuture, TransportStats};

        type ActionLog = Arc<Mutex<Vec<(CoreAction, Instant)>>>;

        struct RecordingSink {
            actions: ActionLog,
        }

        impl RecordingSink {
            fn push(&self, action: CoreAction) {
                let now = Instant::now();
                match action {
                    CoreAction::Batch { steps } => {
                        for step in steps {
                            self.push(step);
                        }
                    }
                    other => self.actions.lock().unwrap().push((other, now)),
                }
            }
        }

        impl E1ControlSink for RecordingSink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                self.push(action);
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

        struct NoopStop;
        impl EmergencyStopPort for NoopStop {
            fn emergency_stop(&self) -> SessionFuture<'_, Result<StopReport, String>> {
                Box::pin(async {
                    Ok(StopReport {
                        latched_epoch: ExecutionEpoch(1),
                        applied_prefix: 0,
                        in_flight_unknown: false,
                        cleanup_confirmed: true,
                        cleanup_error: None,
                    })
                })
            }
        }

        struct UnusedSource;
        impl FrameSource for UnusedSource {
            fn capture_baseline(
                &self,
                w: u32,
                h: u32,
            ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
                Box::pin(async move {
                    Err(format!("unexpected capture_baseline in headless close test ({w}x{h})"))
                })
            }
            fn capture_passive(
                &self,
                w: u32,
                h: u32,
            ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
                Box::pin(async move {
                    Err(format!("unexpected capture_passive in headless close test ({w}x{h})"))
                })
            }
        }

        /// Transport without `flush_before_close` override: exercises the default
        /// trait method and records independently observed outbound frames.
        struct CloseTransport {
            rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<TransportEvent>>,
            sent: Mutex<Vec<(String, Instant)>>,
            closed_at: Mutex<Option<Instant>>,
            close_calls: AtomicUsize,
        }

        impl SkydiveRtcTransport for CloseTransport {
            fn selection(&self) -> RtcTrackSelection {
                RtcTrackSelection::NativeRust
            }
            fn create_offer(&self) -> TransportFuture<'_, String> {
                Box::pin(async { Ok(String::new()) })
            }
            fn set_answer(&self, _sdp: String) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
                Box::pin(async move {
                    self.sent.lock().unwrap().push((json, Instant::now()));
                    Ok(())
                })
            }
            fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
                Box::pin(async move { Ok(self.rx.lock().await.recv().await) })
            }
            fn push_video_rgb_or_i420(
                &self,
                _format: VideoPixelFormat,
                _width: u32,
                _height: u32,
                _data: Vec<u8>,
            ) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn push_audio_pcm16(&self, _samples: Vec<i16>) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn request_keyframe(&self) -> TransportFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
            fn stats(&self) -> TransportFuture<'_, TransportStats> {
                Box::pin(async { Ok(TransportStats::default()) })
            }
            fn close(&self) -> TransportFuture<'_, ()> {
                Box::pin(async move {
                    self.close_calls.fetch_add(1, Ordering::SeqCst);
                    let mut guard = self.closed_at.lock().unwrap();
                    if guard.is_none() {
                        *guard = Some(Instant::now());
                    }
                    Ok(())
                })
            }
        }

        /// Wraps `CloseTransport` with a controllable `flush_before_close` that
        /// simulates a non-zero transport drain duration (respecting `max_wait`).
        struct DelayedFlushTransport {
            inner: CloseTransport,
            flush_delay: Duration,
            flush_calls: AtomicUsize,
            flush_entered_at: Mutex<Vec<Instant>>,
            actions: ActionLog,
            release_all_seen_at_flush_start: Mutex<Vec<usize>>,
        }

        impl SkydiveRtcTransport for DelayedFlushTransport {
            fn selection(&self) -> RtcTrackSelection {
                self.inner.selection()
            }
            fn create_offer(&self) -> TransportFuture<'_, String> {
                self.inner.create_offer()
            }
            fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()> {
                self.inner.set_answer(sdp)
            }
            fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
                self.inner.send_event(json)
            }
            fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
                self.inner.recv_event()
            }
            fn push_video_rgb_or_i420(
                &self,
                format: VideoPixelFormat,
                width: u32,
                height: u32,
                data: Vec<u8>,
            ) -> TransportFuture<'_, ()> {
                self.inner
                    .push_video_rgb_or_i420(format, width, height, data)
            }
            fn push_audio_pcm16(&self, samples: Vec<i16>) -> TransportFuture<'_, ()> {
                self.inner.push_audio_pcm16(samples)
            }
            fn request_keyframe(&self) -> TransportFuture<'_, ()> {
                self.inner.request_keyframe()
            }
            fn stats(&self) -> TransportFuture<'_, TransportStats> {
                self.inner.stats()
            }
            fn flush_before_close(&self, max_wait: Duration) -> TransportFuture<'_, ()> {
                self.flush_calls.fetch_add(1, Ordering::SeqCst);
                self.flush_entered_at.lock().unwrap().push(Instant::now());
                let release_all_seen = self
                    .actions
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(a, _)| matches!(a, CoreAction::ReleaseAll))
                    .count();
                self.release_all_seen_at_flush_start
                    .lock()
                    .unwrap()
                    .push(release_all_seen);
                let delay = self.flush_delay.min(max_wait);
                Box::pin(async move {
                    tokio::time::sleep(delay).await;
                    Ok(())
                })
            }
            fn close(&self) -> TransportFuture<'_, ()> {
                self.inner.close()
            }
        }

        fn make_dispatcher(actions: ActionLog) -> SkydiveDispatcher {
            let cfg = DispatcherConfig::new(
                1280,
                720,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
            )
            .with_stroke_settle_ms(0);
            let dispatcher = SkydiveDispatcher::new(
                cfg,
                Box::new(RecordingSink { actions }),
                Box::new(FailClosedConfirmation),
            );
            let store = SkydiveStateStore::open_in_memory().expect("open in-memory store");
            dispatcher.with_state_store(Arc::new(Mutex::new(store)))
        }

        fn headless_config() -> DecoupledSessionConfig {
            DecoupledSessionConfig {
                desktop_capture_enabled: false,
                has_video_source: Some(false),
                media_freshness_max_age: None,
                timeout: Some(Duration::from_secs(5)),
                ..DecoupledSessionConfig::default()
            }
        }

        fn send_session_created(tx: &mpsc::UnboundedSender<TransportEvent>) {
            let created = json!({
                "type": "session.created",
                "session": {"computer": {"keyboard": {"keys": ["ctrl", "shift"]}}}
            });
            tx.send(TransportEvent::DataMessage(created.to_string()))
                .expect("send session.created");
        }

        fn send_batch(
            tx: &mpsc::UnboundedSender<TransportEvent>,
            seq: u64,
            command_id: &str,
            command: Value,
        ) {
            let frame = json!({
                "type": "computer.commands",
                "batch_seq": seq,
                "updates": [{"op": "ready", "command_id": command_id, "command": command}],
            });
            tx.send(TransportEvent::DataMessage(frame.to_string()))
                .expect("send command batch");
        }

        async fn wait_for_ack(
            sent: &Mutex<Vec<(String, Instant)>>,
            command_id: &str,
        ) -> (usize, Instant, Value) {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                {
                    let guard = sent.lock().unwrap();
                    for (idx, (raw, at)) in guard.iter().enumerate() {
                        let Ok(v) = serde_json::from_str::<Value>(raw) else {
                            continue;
                        };
                        if v.get("type").and_then(Value::as_str) != Some("computer.command.results")
                        {
                            continue;
                        }
                        if let Some(results) = v.get("results").and_then(Value::as_array)
                            && let Some(item) = results.iter().find(|r| {
                                r.get("command_id").and_then(Value::as_str) == Some(command_id)
                            })
                        {
                            return (idx, *at, item.clone());
                        }
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for ACK of {command_id}"
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }

        fn assert_released_once_before_close(actions: &ActionLog, closed_at: Instant) {
            let guard = actions.lock().unwrap();
            let key_downs = guard
                .iter()
                .filter(|(a, _)| matches!(a, CoreAction::KeyDown { .. }))
                .count();
            let key_ups = guard
                .iter()
                .filter(|(a, _)| matches!(a, CoreAction::KeyUp { .. }))
                .count();
            let release_alls: Vec<Instant> = guard
                .iter()
                .filter(|(a, _)| matches!(a, CoreAction::ReleaseAll))
                .map(|(_, t)| *t)
                .collect();
            assert!(key_downs >= 1, "Ctrl KeyDown must have been executed first");
            assert_eq!(key_ups, 1, "held Ctrl must be lifted in place exactly once");
            assert_eq!(
                release_alls.len(),
                1,
                "catch-all ReleaseAll must run exactly once (no duplicate release)"
            );
            assert!(
                release_alls[0] < closed_at,
                "in-place release must complete before transport.close()"
            );
        }

        async fn run_fast_close_case(label: &str, close_cmd: Value, expect_task_done: bool) {
            let actions: ActionLog = Arc::new(Mutex::new(Vec::new()));
            let dispatcher = make_dispatcher(Arc::clone(&actions));
            let (tx, rx) = mpsc::unbounded_channel();
            let transport = Arc::new(CloseTransport {
                rx: tokio::sync::Mutex::new(rx),
                sent: Mutex::new(Vec::new()),
                closed_at: Mutex::new(None),
                close_calls: AtomicUsize::new(0),
            });

            let session_transport: Arc<dyn SkydiveRtcTransport> = transport.clone();
            let session_handle = tokio::spawn(run_decoupled_session(
                session_transport,
                dispatcher,
                Arc::new(UnusedSource),
                Arc::new(NoopStop),
                Arc::new(ConfirmHub::new()),
                None,
                CancellationToken::new(),
                headless_config(),
            ));

            send_session_created(&tx);
            send_batch(
                &tx,
                1,
                "cmd_hold",
                json!({"type": "hold", "key": "Ctrl"}),
            );
            let (_, _, hold_item) = wait_for_ack(&transport.sent, "cmd_hold").await;
            assert_eq!(
                hold_item.get("status").and_then(Value::as_str),
                Some("succeeded"),
                "pre-close hold command must succeed"
            );

            let close_started = Instant::now();
            send_batch(&tx, 2, "cmd_close", close_cmd);
            let outcome = tokio::time::timeout(Duration::from_secs(3), session_handle)
                .await
                .expect("session finishes promptly without 250ms blind sleep")
                .expect("session task join")
                .expect("run_decoupled_session Ok");
            let elapsed = close_started.elapsed();
            eprintln!(
                "P2-2 {label} close: total command-to-clean-return = {:.3} ms",
                elapsed.as_secs_f64() * 1000.0
            );

            assert!(
                elapsed < Duration::from_millis(50),
                "timely-drain close must complete far faster than legacy 250ms sleep (<50ms target), took {:.3} ms",
                elapsed.as_secs_f64() * 1000.0
            );
            assert_eq!(outcome.close_reason, "client_closed");
            assert_eq!(outcome.commands_succeeded, 2);
            assert_eq!(outcome.commands_failed, 0);
            assert_eq!(outcome.result_frames_sent, 2);
            assert_eq!(
                outcome.stop_cleanup_error, None,
                "in-place input cleanup must be confirmed"
            );

            // Independent peer-side verification of outbound frame order and ACK.
            let (ack_idx, ack_at, close_item) =
                wait_for_ack(&transport.sent, "cmd_close").await;
            assert_eq!(
                close_item.get("status").and_then(Value::as_str),
                Some("succeeded")
            );
            if expect_task_done {
                assert_eq!(
                    close_item.pointer("/output/state").and_then(Value::as_str),
                    Some("done"),
                    "task.finish must persist Done state before ACK"
                );
            }
            let sent_guard = transport.sent.lock().unwrap();
            let closed_idx = sent_guard
                .iter()
                .position(|(raw, _)| {
                    serde_json::from_str::<Value>(raw).is_ok_and(|v| {
                        v.get("type").and_then(Value::as_str) == Some("session.closed")
                    })
                })
                .expect("best-effort session.closed frame sent before close");
            assert!(
                ack_idx < closed_idx,
                "final command ACK must be sent before session.closed"
            );
            drop(sent_guard);

            let closed_at = transport
                .closed_at
                .lock()
                .unwrap()
                .expect("transport.close called");
            assert_eq!(transport.close_calls.load(Ordering::SeqCst), 1);
            assert!(
                ack_at < closed_at,
                "final command ACK reached transport before transport.close()"
            );
            assert_released_once_before_close(&actions, closed_at);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn p2_2_hangup_close_drains_without_250ms_sleep_and_delivers_ack() {
            run_fast_close_case("hangup", json!({"type": "hangup"}), false).await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn p2_2_task_finish_close_drains_without_250ms_sleep_and_delivers_ack() {
            run_fast_close_case(
                "task.finish",
                json!({"type": "task.finish", "task_id": "task-p2-2"}),
                true,
            )
            .await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn p2_2_nonzero_drain_is_awaited_after_ack_and_after_in_place_release() {
            let actions: ActionLog = Arc::new(Mutex::new(Vec::new()));
            let dispatcher = make_dispatcher(Arc::clone(&actions));
            let (tx, rx) = mpsc::unbounded_channel();
            let inner = CloseTransport {
                rx: tokio::sync::Mutex::new(rx),
                sent: Mutex::new(Vec::new()),
                closed_at: Mutex::new(None),
                close_calls: AtomicUsize::new(0),
            };
            let transport = Arc::new(DelayedFlushTransport {
                inner,
                flush_delay: Duration::from_millis(80),
                flush_calls: AtomicUsize::new(0),
                flush_entered_at: Mutex::new(Vec::new()),
                actions: Arc::clone(&actions),
                release_all_seen_at_flush_start: Mutex::new(Vec::new()),
            });

            let session_transport: Arc<dyn SkydiveRtcTransport> = transport.clone();
            let session_handle = tokio::spawn(run_decoupled_session(
                session_transport,
                dispatcher,
                Arc::new(UnusedSource),
                Arc::new(NoopStop),
                Arc::new(ConfirmHub::new()),
                None,
                CancellationToken::new(),
                headless_config(),
            ));

            send_session_created(&tx);
            send_batch(
                &tx,
                1,
                "cmd_hold",
                json!({"type": "hold", "key": "Ctrl"}),
            );
            let (_, _, hold_item) = wait_for_ack(&transport.inner.sent, "cmd_hold").await;
            assert_eq!(hold_item.get("status").and_then(Value::as_str), Some("succeeded"));

            let close_started = Instant::now();
            send_batch(
                &tx,
                2,
                "cmd_close",
                json!({"type": "task.finish", "task_id": "task-drain"}),
            );
            let outcome = tokio::time::timeout(Duration::from_secs(3), session_handle)
                .await
                .expect("session finishes after drain")
                .expect("session task join")
                .expect("run_decoupled_session Ok");
            let elapsed = close_started.elapsed();
            eprintln!(
                "P2-2 slow-drain positive control (80ms drain): total close = {:.3} ms",
                elapsed.as_secs_f64() * 1000.0
            );

            assert_eq!(transport.flush_calls.load(Ordering::SeqCst), 1);
            assert!(
                elapsed >= Duration::from_millis(75),
                "session must genuinely await non-empty drain instead of skipping it (took {:.3} ms)",
                elapsed.as_secs_f64() * 1000.0
            );
            assert!(
                elapsed < Duration::from_millis(200),
                "80ms drain close must still beat legacy fixed 250ms sleep (took {:.3} ms)",
                elapsed.as_secs_f64() * 1000.0
            );
            assert_eq!(outcome.close_reason, "client_closed");
            assert_eq!(outcome.stop_cleanup_error, None);

            let flush_at = transport.flush_entered_at.lock().unwrap()[0];
            let (_, ack_at, _) = wait_for_ack(&transport.inner.sent, "cmd_close").await;
            assert!(ack_at < flush_at, "final ACK must be sent before flush wait begins");
            assert_eq!(
                transport.release_all_seen_at_flush_start.lock().unwrap()[0],
                1,
                "in-place input release must complete before flush wait begins"
            );

            let closed_at = transport.inner.closed_at.lock().unwrap().expect("closed");
            assert!(closed_at >= flush_at, "transport closes only after flush completes");
            assert_released_once_before_close(&actions, closed_at);
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn p2_2_peer_datachannel_close_aborts_pending_flush_immediately() {
            let actions: ActionLog = Arc::new(Mutex::new(Vec::new()));
            let dispatcher = make_dispatcher(Arc::clone(&actions));
            let (tx, rx) = mpsc::unbounded_channel();
            let inner = CloseTransport {
                rx: tokio::sync::Mutex::new(rx),
                sent: Mutex::new(Vec::new()),
                closed_at: Mutex::new(None),
                close_calls: AtomicUsize::new(0),
            };
            let transport = Arc::new(DelayedFlushTransport {
                inner,
                flush_delay: Duration::from_secs(5),
                flush_calls: AtomicUsize::new(0),
                flush_entered_at: Mutex::new(Vec::new()),
                actions: Arc::clone(&actions),
                release_all_seen_at_flush_start: Mutex::new(Vec::new()),
            });

            let session_transport: Arc<dyn SkydiveRtcTransport> = transport.clone();
            let session_handle = tokio::spawn(run_decoupled_session(
                session_transport,
                dispatcher,
                Arc::new(UnusedSource),
                Arc::new(NoopStop),
                Arc::new(ConfirmHub::new()),
                None,
                CancellationToken::new(),
                headless_config(),
            ));

            send_session_created(&tx);
            send_batch(
                &tx,
                1,
                "cmd_hold",
                json!({"type": "hold", "key": "Ctrl"}),
            );
            let (_, _, _) = wait_for_ack(&transport.inner.sent, "cmd_hold").await;

            send_batch(
                &tx,
                2,
                "cmd_close",
                json!({"type": "task.finish", "task_id": "task-dc-close"}),
            );

            // Wait until executor has entered the pending flush wait.
            let flush_wait_deadline = Instant::now() + Duration::from_secs(2);
            while transport.flush_calls.load(Ordering::SeqCst) == 0 {
                assert!(Instant::now() < flush_wait_deadline, "flush_before_close never entered");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }

            let dc_closed_sent_at = Instant::now();
            tx.send(TransportEvent::DataChannelClosed)
                .expect("peer DataChannelClosed");

            let outcome = tokio::time::timeout(Duration::from_secs(3), session_handle)
                .await
                .expect("session finishes on DataChannelClosed")
                .expect("session task join")
                .expect("run_decoupled_session Ok");
            let abort_elapsed = dc_closed_sent_at.elapsed();
            eprintln!(
                "P2-2 peer DataChannelClosed during pending flush: abort-to-clean-return = {:.3} ms",
                abort_elapsed.as_secs_f64() * 1000.0
            );

            assert!(
                abort_elapsed < Duration::from_millis(100),
                "DataChannelClosed must interrupt pending flush immediately, not ride out max_wait (took {:.3} ms)",
                abort_elapsed.as_secs_f64() * 1000.0
            );
            assert_eq!(outcome.close_reason, "data_channel_closed");
            assert_eq!(outcome.stop_cleanup_error, None);

            let (_, ack_at, _) = wait_for_ack(&transport.inner.sent, "cmd_close").await;
            assert!(
                ack_at <= dc_closed_sent_at,
                "final command ACK must be delivered before peer closed data channel"
            );
            let closed_at = transport.inner.closed_at.lock().unwrap().expect("closed");
            assert_released_once_before_close(&actions, closed_at);
        }
    }
}
