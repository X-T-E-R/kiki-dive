//! Capture / input separation, safe non-activating rescue, and write preflight
//! for NetEase UU Remote Win32 windows.
//!
//! Design boundary:
//! - Capture never requires or steals foreground focus, and an occluded
//!   screen-composite frame is ALWAYS rejected (`OccludedCapture`).
//! - Input requires explicit foreground focus (`InputMode::Foreground`);
//!   `InputMode::BackgroundStrict` fails closed with `Unsupported` because UU
//!   Remote has no strict background input path and we will not silently steal
//!   focus.
//! - Rescue never goes topmost (`HWND_TOPMOST`), never activates the window,
//!   and ALWAYS reads back actual bounds via `GetWindowRect` after moving.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use cua_contract::{ActionPacing, MouseButton, Rect};
use deskdive::desktop::{CaptureRequest, DesktopBackend, DesktopError, NormPoint, Primitive};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

thread_local! {
    static ACTIVE_BATCH_CANCEL: RefCell<Option<CancellationToken>> = const { RefCell::new(None) };
}

struct BatchCancelGuard {
    previous: Option<CancellationToken>,
}

impl BatchCancelGuard {
    fn enter(cancel: Option<&CancellationToken>) -> Self {
        let previous = ACTIVE_BATCH_CANCEL.with(|slot| slot.replace(cancel.cloned()));
        Self { previous }
    }

    fn suspend() -> Self {
        let previous = ACTIVE_BATCH_CANCEL.with(|slot| slot.replace(None));
        Self { previous }
    }
}

impl Drop for BatchCancelGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        let _ = ACTIVE_BATCH_CANCEL.try_with(|slot| {
            slot.replace(prev);
        });
    }
}

fn current_batch_cancel() -> Option<CancellationToken> {
    ACTIVE_BATCH_CANCEL
        .try_with(|slot| slot.borrow().clone())
        .ok()
        .flatten()
}

use crate::error::RemoteDriverError;
use crate::uu::frame_math::{BlackBarOptions, StreamContentRect, compute_stream_content_rect};
use crate::uu::topology::WindowInstanceId;

#[cfg(windows)]
pub use deskdive::desktop::win32::capture::{CaptureSource, FrameGeometry};

#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureSource {
    Window,
    Screen { occluded: bool },
}

#[cfg(not(windows))]
impl CaptureSource {
    #[must_use]
    pub fn occluded(self) -> bool {
        matches!(self, Self::Screen { occluded: true })
    }
}

#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameGeometry {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

/// Capture policy. Capture is completely separate from foreground input policy
/// and never calls `SetForegroundWindow` or activates the target window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    /// Non-activating capture; window surface is preferred and occluded screen
    /// composites are rejected.
    #[default]
    NonActivating,
    /// Reject every screen-composite frame even when unoccluded.
    WindowSurfaceOnly,
}

/// Input policy. UU Remote only supports foreground input; strict background
/// input is explicitly unsupported rather than silently stealing focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputMode {
    Foreground,
    BackgroundStrict,
}

/// Exact refusal message for [`InputMode::BackgroundStrict`].
pub const BACKGROUND_STRICT_UNSUPPORTED_MESSAGE: &str =
    "UU Remote does not support strict background input without foreground focus; will not steal focus silently";

/// Win32 `SetWindowPos` flags for safe rescue: non-topmost, non-activating, show.
pub const SWP_NOZORDER: u32 = 0x0004;
pub const SWP_NOACTIVATE: u32 = 0x0010;
pub const SWP_SHOWWINDOW: u32 = 0x0040;
/// Combined safe rescue flags (`SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW`).
pub const SAFE_RESCUE_FLAGS: u32 = SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW;
/// Safe `hwndInsertAfter` value: `0` (never `HWND_TOPMOST = -1`).
pub const SAFE_RESCUE_INSERT_AFTER: isize = 0;
/// Sentinel for the forbidden topmost insertion value, retained for assertions.
pub const HWND_TOPMOST_SENTINEL: isize = -1;
/// Non-activating restore command for iconic windows (`SW_SHOWNOACTIVATE = 4`).
pub const SW_SHOWNOACTIVATE: i32 = 4;
/// Sentinel for the forbidden activating restore command (`SW_RESTORE = 9`).
pub const SW_RESTORE_SENTINEL: i32 = 9;

/// Validated capture result with pixels, truthful source, geometry, and trimmed
/// stream content rectangle.
#[derive(Clone, Debug)]
pub struct UuCapturedFrame {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub source: CaptureSource,
    pub geometry: Option<FrameGeometry>,
    pub backend: String,
    pub content: StreamContentRect,
    pub stage_rect: Option<Rect>,
}

/// Returns true when `source` is a screen-composite capture marked occluded.
#[must_use]
pub fn is_occluded_capture(source: CaptureSource) -> bool {
    matches!(source, CaptureSource::Screen { occluded: true })
}

/// Validates a captured frame and computes its trimmed stream content rect.
///
/// Rejects `CaptureSource::Screen { occluded: true }` with
/// [`RemoteDriverError::OccludedCapture`] so occluded desktop pixels are never
/// treated as remote content. Rejects empty/truncated pixel buffers.
pub fn validate_captured_frame(
    source: CaptureSource,
    width: u32,
    height: u32,
    rgba: &[u8],
    opts: &BlackBarOptions,
) -> Result<UuCapturedFrame, RemoteDriverError> {
    validate_captured_frame_with_mode(
        source,
        width,
        height,
        rgba,
        opts,
        CaptureMode::NonActivating,
    )
}

/// Same as [`validate_captured_frame`] with an explicit [`CaptureMode`].
pub fn validate_captured_frame_with_mode(
    source: CaptureSource,
    width: u32,
    height: u32,
    rgba: &[u8],
    opts: &BlackBarOptions,
    mode: CaptureMode,
) -> Result<UuCapturedFrame, RemoteDriverError> {
    if is_occluded_capture(source) {
        return Err(RemoteDriverError::OccludedCapture(format!(
            "capture source was occluded at frame time ({width}x{height}); refusing to treat occluded screen pixels as remote content"
        )));
    }
    if mode == CaptureMode::WindowSurfaceOnly && matches!(source, CaptureSource::Screen { .. }) {
        return Err(RemoteDriverError::Unsupported(
            "screen-composite capture rejected by WindowSurfaceOnly capture mode".to_owned(),
        ));
    }
    if width == 0 || height == 0 {
        return Err(RemoteDriverError::ExecutionFailed(format!(
            "captured frame has empty dimensions {width}x{height}"
        )));
    }
    let required = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            RemoteDriverError::ExecutionFailed(format!(
                "captured frame dimensions overflow buffer size: {width}x{height}"
            ))
        })?;
    let pixels = rgba.get(..required).ok_or_else(|| {
        RemoteDriverError::ExecutionFailed(format!(
            "captured frame RGBA buffer truncated: expected {required} bytes for {width}x{height}, got {}",
            rgba.len()
        ))
    })?;
    let content = compute_stream_content_rect(pixels, width, height, opts);
    Ok(UuCapturedFrame {
        rgba: pixels.to_vec(),
        width,
        height,
        source,
        geometry: None,
        backend: "validated".to_owned(),
        content,
        stage_rect: None,
    })
}

/// Crops a tightly packed RGBA image to a pixel rectangle.
pub fn crop_rgba(
    rgba: &[u8],
    width: u32,
    height: u32,
    rect: Rect,
) -> Result<(Vec<u8>, u32, u32), RemoteDriverError> {
    if width == 0 || height == 0 || rect.width == 0 || rect.height == 0 {
        return Err(RemoteDriverError::InvalidArguments(
            "crop_rgba requires non-empty frame and crop dimensions".to_owned(),
        ));
    }
    if rect.x < 0 || rect.y < 0 {
        return Err(RemoteDriverError::InvalidArguments(
            "crop_rgba requires non-negative crop origin".to_owned(),
        ));
    }
    let x = u32::try_from(rect.x).unwrap_or(u32::MAX);
    let y = u32::try_from(rect.y).unwrap_or(u32::MAX);
    let Some(right) = x.checked_add(rect.width) else {
        return Err(RemoteDriverError::InvalidArguments(
            "crop_rgba right edge overflowed".to_owned(),
        ));
    };
    let Some(bottom) = y.checked_add(rect.height) else {
        return Err(RemoteDriverError::InvalidArguments(
            "crop_rgba bottom edge overflowed".to_owned(),
        ));
    };
    if right > width || bottom > height {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "crop rect {rect:?} lies outside {width}x{height} frame; re-observe captured frame before cropping"
        )));
    }
    let src_stride = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| RemoteDriverError::InvalidArguments("frame stride overflow".to_owned()))?;
    let row_bytes = (rect.width as usize)
        .checked_mul(4)
        .ok_or_else(|| RemoteDriverError::InvalidArguments("crop row overflow".to_owned()))?;
    let total = (rect.height as usize)
        .checked_mul(row_bytes)
        .ok_or_else(|| RemoteDriverError::InvalidArguments("crop buffer overflow".to_owned()))?;
    let mut out = Vec::with_capacity(total);
    for row in 0..rect.height {
        let src_row = (y + row) as usize;
        let src_start = src_row
            .checked_mul(src_stride)
            .and_then(|base| base.checked_add((x as usize).checked_mul(4)?))
            .ok_or_else(|| RemoteDriverError::InvalidArguments("crop offset overflow".to_owned()))?;
        let src_end = src_start
            .checked_add(row_bytes)
            .ok_or_else(|| RemoteDriverError::InvalidArguments("crop end overflow".to_owned()))?;
        let slice = rgba.get(src_start..src_end).ok_or_else(|| {
            RemoteDriverError::ExecutionFailed(format!(
                "crop source buffer truncated at row {src_row}"
            ))
        })?;
        out.extend_from_slice(slice);
    }
    Ok((out, rect.width, rect.height))
}

/// One input event delivered to the local desktop / target window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UuInputEvent {
    MouseMove { x: i32, y: i32 },
    MouseDown { button: MouseButton },
    MouseUp { button: MouseButton },
    KeyDown { vk: u16 },
    KeyUp { vk: u16 },
}

/// One input currently held by this driver (pressed but not yet released).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HeldInput {
    MouseButton { button: MouseButton },
    VirtualKey { vk: u16 },
}

impl HeldInput {
    /// Matching release event for this held input.
    #[must_use]
    pub const fn release_event(self) -> UuInputEvent {
        match self {
            Self::MouseButton { button } => UuInputEvent::MouseUp { button },
            Self::VirtualKey { vk } => UuInputEvent::KeyUp { vk },
        }
    }
}

/// Explicit ledger of inputs pressed by THIS driver and not yet released.
///
/// Only inputs recorded here are ever released on focus loss, UIPI rejection,
/// cancellation/revocation, or batch completion. Inputs held by a human or any
/// other process are never tracked and therefore never released.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldInputTracker {
    entries: Vec<HeldInput>,
}

impl HeldInputTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that this driver pressed `input` (ignores duplicates, preserving
    /// original press order).
    pub fn record_press(&mut self, input: HeldInput) {
        if !self.entries.contains(&input) {
            self.entries.push(input);
        }
    }

    /// Removes `input` from the held ledger, returning `true` if it was present.
    pub fn record_release(&mut self, input: HeldInput) -> bool {
        let Some(index) = self.entries.iter().position(|held| *held == input) else {
            return false;
        };
        self.entries.remove(index);
        true
    }

    /// Updates the ledger from a delivered input event: down presses are
    /// recorded, matching up releases are removed, mouse moves are ignored.
    pub fn apply_event(&mut self, event: &UuInputEvent) {
        match *event {
            UuInputEvent::MouseDown { button } => {
                self.record_press(HeldInput::MouseButton { button });
            }
            UuInputEvent::MouseUp { button } => {
                self.record_release(HeldInput::MouseButton { button });
            }
            UuInputEvent::KeyDown { vk } => {
                self.record_press(HeldInput::VirtualKey { vk });
            }
            UuInputEvent::KeyUp { vk } => {
                self.record_release(HeldInput::VirtualKey { vk });
            }
            UuInputEvent::MouseMove { .. } => {}
        }
    }

    /// Currently held inputs in press order.
    #[must_use]
    pub fn held(&self) -> &[HeldInput] {
        &self.entries
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Own held inputs in LIFO release order (most recently pressed first).
    #[must_use]
    pub fn release_order(&self) -> Vec<HeldInput> {
        let mut out = self.entries.clone();
        out.reverse();
        out
    }

    /// Drains own held inputs in LIFO release order and clears the ledger.
    pub fn drain_release_order(&mut self) -> Vec<HeldInput> {
        let mut out = std::mem::take(&mut self.entries);
        out.reverse();
        out
    }
}

/// Releases ONLY the inputs currently held in `ops`, in LIFO order, sending one
/// matching `MouseUp` / `KeyUp` event per held input. Inputs not recorded as
/// held by this driver are never released.
pub fn release_held_inputs_via_ops(
    ops: &dyn UuWindowOps,
) -> Result<Vec<HeldInput>, RemoteDriverError> {
    // Releasing already-held inputs must never be blocked by an already-cancelled
    // outer batch token; suspend any ambient batch cancellation during cleanup.
    let _suspend_cancel = BatchCancelGuard::suspend();
    let release_order: Vec<HeldInput> = ops.held_inputs().into_iter().rev().collect();
    let mut released = Vec::with_capacity(release_order.len());
    let mut first_error: Option<RemoteDriverError> = None;
    for input in release_order {
        match ops.send_input(input.release_event()) {
            Ok(()) => released.push(input),
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok(released)
}

/// One step in a foreground-locked UU input batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UuInputStep {
    Move { x: i32, y: i32 },
    MouseDown { button: MouseButton },
    MouseUp { button: MouseButton },
    Click { x: i32, y: i32, button: MouseButton },
    KeyDown { vk: u16 },
    KeyUp { vk: u16 },
    KeyTap { vk: u16 },
}

/// Coordinate mode for mapping user coordinates into a trimmed stream content
/// rectangle (matching `frame-math.mjs:258-366`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinateMode {
    #[default]
    Normalized1000,
    Normalized01,
    TargetPixels,
}

fn clamp_i32(value: i32, min: i32, max: i32) -> i32 {
    value.max(min).min(max)
}

fn clamp_f64(value: f64, min: f64, max: f64) -> f64 {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

/// Maps a point in the trimmed stream content rectangle to physical screen
/// coordinates using the captured frame's geometry and content rect.
///
/// Fails closed when the content rectangle lies outside the captured frame
/// geometry, requiring a fresh observation instead of using stale geometry.
pub fn map_content_point_to_screen(
    frame_geometry: FrameGeometry,
    content_rect: Rect,
    x: i32,
    y: i32,
    mode: CoordinateMode,
) -> Result<(i32, i32), RemoteDriverError> {
    if frame_geometry.width <= 0 || frame_geometry.height <= 0 {
        return Err(RemoteDriverError::ExecutionFailed(
            "captured frame geometry is empty; re-observe the window before mapping input"
                .to_owned(),
        ));
    }
    if content_rect.width == 0 || content_rect.height == 0 {
        return Err(RemoteDriverError::ExecutionFailed(
            "stream content rect is empty; re-observe the captured frame before mapping input"
                .to_owned(),
        ));
    }
    let content_right = i64::from(content_rect.x) + i64::from(content_rect.width);
    let content_bottom = i64::from(content_rect.y) + i64::from(content_rect.height);
    if content_rect.x < 0
        || content_rect.y < 0
        || content_right > i64::from(frame_geometry.width)
        || content_bottom > i64::from(frame_geometry.height)
    {
        return Err(RemoteDriverError::ExecutionFailed(format!(
            "stream content rect {content_rect:?} lies outside frame geometry {}x{}; re-observe the window before mapping input",
            frame_geometry.width, frame_geometry.height
        )));
    }

    let content_w = i64::from(content_rect.width);
    let content_h = i64::from(content_rect.height);
    let (target_x, target_y) = match mode {
        CoordinateMode::Normalized1000 => {
            let u = f64::from(clamp_i32(x, 0, 1000)) / 1000.0;
            let v = f64::from(clamp_i32(y, 0, 1000)) / 1000.0;
            let fx = if content_w > 1 {
                u * (content_w - 1) as f64
            } else {
                0.0
            };
            let fy = if content_h > 1 {
                v * (content_h - 1) as f64
            } else {
                0.0
            };
            let tx = if content_w <= 1 {
                0
            } else {
                clamp_i32(fx.round() as i32, 0, (content_w - 1) as i32)
            };
            let ty = if content_h <= 1 {
                0
            } else {
                clamp_i32(fy.round() as i32, 0, (content_h - 1) as i32)
            };
            (tx, ty)
        }
        CoordinateMode::Normalized01 => {
            let u = clamp_f64(f64::from(x), 0.0, 1.0);
            let v = clamp_f64(f64::from(y), 0.0, 1.0);
            let fx = if content_w > 1 {
                u * (content_w - 1) as f64
            } else {
                0.0
            };
            let fy = if content_h > 1 {
                v * (content_h - 1) as f64
            } else {
                0.0
            };
            let tx = if content_w <= 1 {
                0
            } else {
                clamp_i32(fx.round() as i32, 0, (content_w - 1) as i32)
            };
            let ty = if content_h <= 1 {
                0
            } else {
                clamp_i32(fy.round() as i32, 0, (content_h - 1) as i32)
            };
            (tx, ty)
        }
        CoordinateMode::TargetPixels => {
            let tx = if content_w <= 1 {
                0
            } else {
                clamp_i32(x, 0, (content_w - 1) as i32)
            };
            let ty = if content_h <= 1 {
                0
            } else {
                clamp_i32(y, 0, (content_h - 1) as i32)
            };
            (tx, ty)
        }
    };

    let screen_x = i64::from(frame_geometry.left)
        + i64::from(content_rect.x)
        + i64::from(target_x);
    let screen_y = i64::from(frame_geometry.top)
        + i64::from(content_rect.y)
        + i64::from(target_y);
    let screen_x = i32::try_from(screen_x).map_err(|_| {
        RemoteDriverError::ExecutionFailed("mapped screen x exceeds i32 range".to_owned())
    })?;
    let screen_y = i32::try_from(screen_y).map_err(|_| {
        RemoteDriverError::ExecutionFailed("mapped screen y exceeds i32 range".to_owned())
    })?;
    Ok((screen_x, screen_y))
}

/// Maps stage/content coordinates to physical screen coordinates using the
/// frame geometry and trimmed stream content rect from `frame_math`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StageCoordinateMapper {
    pub frame_geometry: FrameGeometry,
    pub content_rect: Rect,
    pub coordinate_mode: CoordinateMode,
}

impl StageCoordinateMapper {
    #[must_use]
    pub fn new(
        frame_geometry: FrameGeometry,
        content_rect: Rect,
        coordinate_mode: CoordinateMode,
    ) -> Self {
        Self {
            frame_geometry,
            content_rect,
            coordinate_mode,
        }
    }

    /// Builds a mapper from a validated capture result.
    pub fn from_captured_frame(
        frame: &UuCapturedFrame,
        coordinate_mode: CoordinateMode,
    ) -> Result<Self, RemoteDriverError> {
        let frame_geometry = frame.geometry.ok_or_else(|| {
            RemoteDriverError::ExecutionFailed(
                "captured frame has no screen geometry; re-observe before mapping input"
                    .to_owned(),
            )
        })?;
        Ok(Self {
            frame_geometry,
            content_rect: frame.content.rect,
            coordinate_mode,
        })
    }

    /// Maps one point using this mapper's coordinate mode.
    pub fn to_screen(&self, x: i32, y: i32) -> Result<(i32, i32), RemoteDriverError> {
        map_content_point_to_screen(
            self.frame_geometry,
            self.content_rect,
            x,
            y,
            self.coordinate_mode,
        )
    }
}

/// Foreground-locked write session that runs preflight -> coordinate mapping ->
/// per-step focus/UIPI checks -> delivery/held tracking -> precise LIFO release
/// of only this driver's own held inputs.
pub struct UuInputSession<'a> {
    ops: &'a dyn UuWindowOps,
    expected: WindowInstanceId,
    stage_hwnd: isize,
    mode: InputMode,
    mapper: Option<StageCoordinateMapper>,
}

impl<'a> UuInputSession<'a> {
    #[must_use]
    pub fn new(
        ops: &'a dyn UuWindowOps,
        expected: WindowInstanceId,
        stage_hwnd: isize,
        mode: InputMode,
    ) -> Self {
        Self {
            ops,
            expected,
            stage_hwnd,
            mode,
            mapper: None,
        }
    }

    #[must_use]
    pub fn with_mapper(mut self, mapper: StageCoordinateMapper) -> Self {
        self.mapper = Some(mapper);
        self
    }

    /// Runs the full batch against this session's ops/target.
    pub fn execute(
        &self,
        steps: &[UuInputStep],
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<UuInputEvent>, RemoteDriverError> {
        execute_input_batch(
            self.ops,
            &self.expected,
            self.stage_hwnd,
            self.mode,
            self.mapper.as_ref(),
            steps,
            cancel,
        )
    }
}

fn plan_input_events(
    mapper: Option<&StageCoordinateMapper>,
    steps: &[UuInputStep],
) -> Result<Vec<UuInputEvent>, RemoteDriverError> {
    let mut planned = Vec::new();
    for step in steps {
        match *step {
            UuInputStep::Move { x, y } => {
                let mapper = mapper.ok_or_else(|| {
                    RemoteDriverError::InvalidArguments(
                        "Move step requires a StageCoordinateMapper from frame_math/capture geometry"
                            .to_owned(),
                    )
                })?;
                let (sx, sy) = mapper.to_screen(x, y)?;
                planned.push(UuInputEvent::MouseMove { x: sx, y: sy });
            }
            UuInputStep::MouseDown { button } => {
                planned.push(UuInputEvent::MouseDown { button });
            }
            UuInputStep::MouseUp { button } => {
                planned.push(UuInputEvent::MouseUp { button });
            }
            UuInputStep::Click { x, y, button } => {
                let mapper = mapper.ok_or_else(|| {
                    RemoteDriverError::InvalidArguments(
                        "Click step requires a StageCoordinateMapper from frame_math/capture geometry"
                            .to_owned(),
                    )
                })?;
                let (sx, sy) = mapper.to_screen(x, y)?;
                planned.push(UuInputEvent::MouseMove { x: sx, y: sy });
                planned.push(UuInputEvent::MouseDown { button });
                planned.push(UuInputEvent::MouseUp { button });
            }
            UuInputStep::KeyDown { vk } => planned.push(UuInputEvent::KeyDown { vk }),
            UuInputStep::KeyUp { vk } => planned.push(UuInputEvent::KeyUp { vk }),
            UuInputStep::KeyTap { vk } => {
                planned.push(UuInputEvent::KeyDown { vk });
                planned.push(UuInputEvent::KeyUp { vk });
            }
        }
    }
    Ok(planned)
}

/// Real step-dispatch entry for UU foreground input that **preserves** currently held
/// mouse buttons/keys across a normal step boundary so multi-step batches such as
/// `[MouseDown, Wait, Move, MouseUp]` stay continuously held until an explicit `MouseUp`,
/// `ReleaseAll`, cancellation, focus loss, instance mismatch, UIPI rejection, or error.
pub fn execute_input_steps_preserving_held(
    ops: &dyn UuWindowOps,
    expected: &WindowInstanceId,
    expected_stage_hwnd: isize,
    mode: InputMode,
    mapper: Option<&StageCoordinateMapper>,
    steps: &[UuInputStep],
    cancel: Option<&CancellationToken>,
) -> Result<Vec<UuInputEvent>, RemoteDriverError> {
    if let Err(err) = verify_write_preflight(ops, expected, expected_stage_hwnd, mode) {
        if !ops.held_inputs().is_empty() {
            let _ = ops.release_held_inputs();
        }
        return Err(err);
    }

    let planned = match plan_input_events(mapper, steps) {
        Ok(planned) => planned,
        Err(err) => {
            if !ops.held_inputs().is_empty() {
                let _ = ops.release_held_inputs();
            }
            return Err(err);
        }
    };
    let mut delivered = Vec::with_capacity(planned.len());
    let cancel_guard = BatchCancelGuard::enter(cancel);
    for event in planned {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            drop(cancel_guard);
            ops.release_held_inputs()?;
            return Err(RemoteDriverError::Cancelled {
                operation: "uu_input_batch".to_owned(),
            });
        }
        verify_batch_step_focus(ops, expected, expected_stage_hwnd)?;
        if let Err(err) = ops.send_input_cancellable(event, cancel) {
            drop(cancel_guard);
            return match ops.release_held_inputs() {
                Ok(_) => Err(err),
                Err(release_err) => Err(RemoteDriverError::ExecutionFailed(format!(
                    "input delivery failed ({err}) and releasing own held inputs also failed: {release_err}"
                ))),
            };
        }
        delivered.push(event);
    }
    drop(cancel_guard);
    Ok(delivered)
}

/// Real batch execution entry for UU foreground input:
/// 1. [`verify_write_preflight`] (`InputMode`, [`WindowInstanceId`], foreground,
///    inner stage validity, UIPI).
/// 2. Maps coordinate steps through [`StageCoordinateMapper`] (`frame_math` /
///    captured frame geometry).
/// 3. Before every delivered event runs [`verify_batch_step_focus`] (focus,
///    instance, stage, UIPI, optional cancellation/revocation).
/// 4. Delivers each event via [`UuWindowOps::send_input`], which records own
///    held buttons/keys in the held-input tracker.
/// 5. On focus loss, UIPI rejection, cancellation/revocation, delivery failure,
///    or normal completion, releases ONLY inputs actually held by this driver
///    in LIFO order.
pub fn execute_input_batch(
    ops: &dyn UuWindowOps,
    expected: &WindowInstanceId,
    expected_stage_hwnd: isize,
    mode: InputMode,
    mapper: Option<&StageCoordinateMapper>,
    steps: &[UuInputStep],
    cancel: Option<&CancellationToken>,
) -> Result<Vec<UuInputEvent>, RemoteDriverError> {
    let delivered = execute_input_steps_preserving_held(
        ops,
        expected,
        expected_stage_hwnd,
        mode,
        mapper,
        steps,
        cancel,
    )?;
    // End of standalone batch: release any still-held own inputs (e.g. unmatched down).
    ops.release_held_inputs()?;
    Ok(delivered)
}

/// Crops a captured RGBA frame to the exact intersection with `stage_rect` in
/// screen coordinates and returns the cropped pixels plus the updated
/// [`FrameGeometry`] describing the actual cropped screen region.
///
/// Fails closed (requiring re-observation) when `stage_rect` has no intersection
/// with the captured frame geometry or the crop cannot be performed; it NEVER
/// falls back to an uncropped frame while pretending to still target the old
/// stage.
pub fn crop_frame_to_stage(
    rgba: &[u8],
    width: u32,
    height: u32,
    geometry: FrameGeometry,
    stage_rect: Rect,
) -> Result<(Vec<u8>, u32, u32, FrameGeometry), RemoteDriverError> {
    if width == 0 || height == 0 || geometry.width <= 0 || geometry.height <= 0 {
        return Err(RemoteDriverError::ExecutionFailed(
            "captured frame has empty dimensions or geometry; re-observe before cropping"
                .to_owned(),
        ));
    }
    let Ok(geom_w) = u32::try_from(geometry.width) else {
        return Err(RemoteDriverError::ExecutionFailed(
            "captured frame geometry width exceeds u32; re-observe before cropping".to_owned(),
        ));
    };
    let Ok(geom_h) = u32::try_from(geometry.height) else {
        return Err(RemoteDriverError::ExecutionFailed(
            "captured frame geometry height exceeds u32; re-observe before cropping".to_owned(),
        ));
    };
    if width != geom_w || height != geom_h {
        return Err(RemoteDriverError::ExecutionFailed(format!(
            "captured frame pixels {width}x{height} do not match frame geometry {geom_w}x{geom_h}; re-observe before cropping"
        )));
    }
    if stage_rect.width == 0 || stage_rect.height == 0 {
        return Err(RemoteDriverError::ExecutionFailed(format!(
            "stage rect {stage_rect:?} is empty; re-observe window topology"
        )));
    }

    let frame_left = i64::from(geometry.left);
    let frame_top = i64::from(geometry.top);
    let frame_right = frame_left + i64::from(geometry.width);
    let frame_bottom = frame_top + i64::from(geometry.height);

    let stage_left = i64::from(stage_rect.x);
    let stage_top = i64::from(stage_rect.y);
    let stage_right = stage_left + i64::from(stage_rect.width);
    let stage_bottom = stage_top + i64::from(stage_rect.height);

    let left = frame_left.max(stage_left);
    let top = frame_top.max(stage_top);
    let right = frame_right.min(stage_right);
    let bottom = frame_bottom.min(stage_bottom);
    if right <= left || bottom <= top {
        return Err(RemoteDriverError::ExecutionFailed(format!(
            "stage rect {stage_rect:?} has no intersection with captured frame geometry {geometry:?}; re-observe window topology and capture before cropping"
        )));
    }

    let local_x = u32::try_from(left - frame_left).map_err(|_| {
        RemoteDriverError::ExecutionFailed(
            "stage crop local_x overflowed; re-observe before cropping".to_owned(),
        )
    })?;
    let local_y = u32::try_from(top - frame_top).map_err(|_| {
        RemoteDriverError::ExecutionFailed(
            "stage crop local_y overflowed; re-observe before cropping".to_owned(),
        )
    })?;
    let crop_w = u32::try_from(right - left).map_err(|_| {
        RemoteDriverError::ExecutionFailed(
            "stage crop width overflowed; re-observe before cropping".to_owned(),
        )
    })?;
    let crop_h = u32::try_from(bottom - top).map_err(|_| {
        RemoteDriverError::ExecutionFailed(
            "stage crop height overflowed; re-observe before cropping".to_owned(),
        )
    })?;
    let local_x_i32 = i32::try_from(local_x).map_err(|_| {
        RemoteDriverError::ExecutionFailed(
            "stage crop local_x exceeds i32; re-observe before cropping".to_owned(),
        )
    })?;
    let local_y_i32 = i32::try_from(local_y).map_err(|_| {
        RemoteDriverError::ExecutionFailed(
            "stage crop local_y exceeds i32; re-observe before cropping".to_owned(),
        )
    })?;
    let rect = Rect {
        x: local_x_i32,
        y: local_y_i32,
        width: crop_w,
        height: crop_h,
    };
    let (cropped, cropped_w, cropped_h) = crop_rgba(rgba, width, height, rect)?;
    let new_geometry = FrameGeometry {
        left: i32::try_from(left).map_err(|_| {
            RemoteDriverError::ExecutionFailed(
                "stage crop left exceeds i32; re-observe before cropping".to_owned(),
            )
        })?,
        top: i32::try_from(top).map_err(|_| {
            RemoteDriverError::ExecutionFailed(
                "stage crop top exceeds i32; re-observe before cropping".to_owned(),
            )
        })?,
        width: i32::try_from(cropped_w).map_err(|_| {
            RemoteDriverError::ExecutionFailed(
                "stage crop width exceeds i32; re-observe before cropping".to_owned(),
            )
        })?,
        height: i32::try_from(cropped_h).map_err(|_| {
            RemoteDriverError::ExecutionFailed(
                "stage crop height exceeds i32; re-observe before cropping".to_owned(),
            )
        })?,
    };
    Ok((cropped, cropped_w, cropped_h, new_geometry))
}

#[cfg(windows)]
fn map_capture_error(error: deskdive::desktop::win32::capture::CaptureError) -> RemoteDriverError {
    use deskdive::desktop::win32::capture::CaptureError;
    match error {
        CaptureError::MinimizedWindow { hwnd } => RemoteDriverError::ExecutionFailed(format!(
            "window {hwnd:#x} is minimized and has no rendered content"
        )),
        CaptureError::InvalidWindow { hwnd } => RemoteDriverError::TargetStopped {
            target_id: format!("uu:{hwnd}"),
            reason: "window is not a valid window".to_owned(),
        },
        CaptureError::InvalidBounds { hwnd } => RemoteDriverError::ExecutionFailed(format!(
            "window {hwnd:#x} has invalid bounds"
        )),
        CaptureError::Backend(detail) => {
            RemoteDriverError::ExecutionFailed(format!("window capture failed: {detail}"))
        }
    }
}

/// Captures one UU Remote window or its inner stage without activating it.
///
/// On Windows this delegates to [`capture_uu_window_with_extensions`] using
/// `deskdive::desktop::win32::a11y_host::WgcDxgiCaptureHost` (DXGI -> WGC ->
/// PrintWindow/GDI ladder) and rejects occluded screen-composite frames via
/// [`validate_captured_frame`].
pub fn capture_uu_window(
    hwnd: isize,
    stage_rect: Option<Rect>,
    opts: &BlackBarOptions,
) -> Result<UuCapturedFrame, RemoteDriverError> {
    #[cfg(windows)]
    {
        let ext = deskdive::desktop::win32::a11y_host::WgcDxgiCaptureHost;
        capture_uu_window_with_extensions(hwnd, stage_rect, opts, &ext)
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, stage_rect, opts);
        Err(RemoteDriverError::Unsupported(
            "Win32 UU window capture is only supported on Windows".to_owned(),
        ))
    }
}

/// Captures one UU Remote window through `deskdive`'s Win32 capture ladder with
/// an explicit [`deskdive::desktop::win32::capture::WindowCaptureExtensions`] provider.
#[cfg(windows)]
pub fn capture_uu_window_with_extensions(
    hwnd: isize,
    stage_rect: Option<Rect>,
    opts: &BlackBarOptions,
    extensions: &dyn deskdive::desktop::win32::capture::WindowCaptureExtensions,
) -> Result<UuCapturedFrame, RemoteDriverError> {
    if hwnd == 0 {
        return Err(RemoteDriverError::InvalidArguments(
            "capture_uu_window requires a non-zero hwnd".to_owned(),
        ));
    }
    let captured =
        deskdive::desktop::win32::capture::capture_window_with_extensions(hwnd, extensions)
            .map_err(map_capture_error)?;
    let mut geometry = captured.geometry;
    let source = captured.source;
    let backend = captured.backend;
    let image_width = captured.image.width();
    let image_height = captured.image.height();
    let mut rgba = captured.image.into_raw();
    let mut width = image_width;
    let mut height = image_height;
    let mut actual_stage_rect = stage_rect;
    if let Some(rect) = stage_rect {
        let (cropped, cropped_w, cropped_h, cropped_geometry) =
            crop_frame_to_stage(&rgba, width, height, geometry, rect)?;
        rgba = cropped;
        width = cropped_w;
        height = cropped_h;
        geometry = cropped_geometry;
        actual_stage_rect = Some(Rect {
            x: cropped_geometry.left,
            y: cropped_geometry.top,
            width: u32::try_from(cropped_geometry.width).unwrap_or(0),
            height: u32::try_from(cropped_geometry.height).unwrap_or(0),
        });
    }
    let mut frame = validate_captured_frame(source, width, height, &rgba, opts)?;
    frame.geometry = Some(geometry);
    frame.backend = backend.to_owned();
    frame.stage_rect = actual_stage_rect;
    Ok(frame)
}

/// Encodes tightly packed RGBA pixels as PNG bytes.
pub fn encode_rgba_png(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, RemoteDriverError> {
    let required = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            RemoteDriverError::InvalidArguments(format!(
                "RGBA dimensions overflow: {width}x{height}"
            ))
        })?;
    if width == 0 || height == 0 || rgba.len() < required {
        return Err(RemoteDriverError::InvalidArguments(format!(
            "RGBA buffer truncated or empty for {width}x{height} PNG encoding"
        )));
    }
    let image = image::RgbaImage::from_raw(width, height, rgba[..required].to_vec())
        .ok_or_else(|| {
            RemoteDriverError::ExecutionFailed("failed to construct RGBA image for PNG".to_owned())
        })?;
    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|err| RemoteDriverError::ExecutionFailed(format!("PNG encode failed: {err}")))?;
    Ok(out)
}

/// Captures a non-activating PNG thumbnail for a live UU window, optionally
/// cropped to `stage_rect`. Returns `None` when capture is unavailable, the
/// window is minimized, or a screen-composite frame is occluded; never steals
/// focus to obtain a thumbnail.
#[must_use]
pub fn capture_uu_window_png(
    hwnd: isize,
    stage_rect: Option<Rect>,
    opts: &BlackBarOptions,
) -> Option<Vec<u8>> {
    let frame = capture_uu_window(hwnd, stage_rect, opts).ok()?;
    encode_rgba_png(&frame.rgba, frame.width, frame.height).ok()
}

/// Non-activating rescue move request passed to [`UuWindowOps::apply_rescue_move`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RescueWindowSpec {
    pub hwnd: isize,
    pub target_bounds: Rect,
    pub restore_if_iconic: bool,
    /// Must be [`SW_SHOWNOACTIVATE`] (4); activating `SW_RESTORE` (9) is forbidden.
    pub iconic_restore_cmd: i32,
    /// Must remain `0`; `HWND_TOPMOST` (`-1`) is explicitly forbidden.
    pub insert_after: isize,
    /// Must retain `SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW`.
    pub flags: u32,
}

/// Testable Win32 window operations boundary so rescue, foreground, stage,
/// UIPI preflight, and owned-input delivery/release can be verified without
/// creating or popping real GUI windows in tests.
pub trait UuWindowOps: Send + Sync {
    fn window_instance(&self, hwnd: isize) -> Option<WindowInstanceId>;
    fn foreground_hwnd(&self) -> isize;
    fn is_window(&self, hwnd: isize) -> bool;
    fn check_uipi(&self, hwnd: isize) -> Result<(), RemoteDriverError>;
    fn apply_rescue_move(&self, spec: &RescueWindowSpec) -> Result<(), RemoteDriverError>;
    /// Always reads back actual bounds after a move (`GetWindowRect` in production).
    fn window_bounds(&self, hwnd: isize) -> Result<Rect, RemoteDriverError>;
    /// Delivers one input event to the local desktop / target window and updates
    /// the held-input ledger on success.
    fn send_input(&self, event: UuInputEvent) -> Result<(), RemoteDriverError>;
    /// Delivers one input event while propagating an optional caller
    /// cancellation token into any in-flight backend motion.
    fn send_input_cancellable(
        &self,
        event: UuInputEvent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), RemoteDriverError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(RemoteDriverError::Cancelled {
                operation: "uu_input".to_owned(),
            });
        }
        self.send_input(event)
    }
    /// Returns inputs currently held by this driver in press order.
    fn held_inputs(&self) -> Vec<HeldInput>;
    /// Releases ONLY inputs currently held by this driver in LIFO order.
    fn release_held_inputs(&self) -> Result<Vec<HeldInput>, RemoteDriverError>;
}

/// Ownership annotations for the window driver's physical held ledger. A single
/// desktop can back several UU windows, each with multiple preview gestures.
#[derive(Default)]
pub struct UuInputOwners(Mutex<Vec<(HeldInput, String, String)>>);

pub struct ScopedUuInputs<'a> {
    pub ops: &'a dyn UuWindowOps,
    pub owners: &'a UuInputOwners,
    pub target: Option<&'a str>,
    pub owner: Option<&'a str>,
}

impl ScopedUuInputs<'_> {
    fn matches(&self, target: &str, owner: &str) -> bool {
        self.target.is_none_or(|t| t == target) && self.owner.is_none_or(|o| o == owner)
    }
}

impl UuWindowOps for ScopedUuInputs<'_> {
    fn window_instance(&self, hwnd: isize) -> Option<WindowInstanceId> {
        self.ops.window_instance(hwnd)
    }
    fn foreground_hwnd(&self) -> isize { self.ops.foreground_hwnd() }
    fn is_window(&self, hwnd: isize) -> bool { self.ops.is_window(hwnd) }
    fn check_uipi(&self, hwnd: isize) -> Result<(), RemoteDriverError> { self.ops.check_uipi(hwnd) }
    fn apply_rescue_move(&self, spec: &RescueWindowSpec) -> Result<(), RemoteDriverError> {
        self.ops.apply_rescue_move(spec)
    }
    fn window_bounds(&self, hwnd: isize) -> Result<Rect, RemoteDriverError> {
        self.ops.window_bounds(hwnd)
    }
    fn send_input(&self, event: UuInputEvent) -> Result<(), RemoteDriverError> {
        self.send_input_cancellable(event, None)
    }
    fn send_input_cancellable(&self, event: UuInputEvent, cancel: Option<&CancellationToken>) -> Result<(), RemoteDriverError> {
        let input = match event {
            UuInputEvent::MouseDown { button } | UuInputEvent::MouseUp { button } => HeldInput::MouseButton { button },
            UuInputEvent::KeyDown { vk } | UuInputEvent::KeyUp { vk } => HeldInput::VirtualKey { vk },
            UuInputEvent::MouseMove { .. } => return self.ops.send_input_cancellable(event, cancel),
        };
        let mut owners = self.owners.0.lock().unwrap_or_else(|e| e.into_inner());
        let ours = |(i, t, o): &(HeldInput, String, String)| *i == input && self.matches(t, o);
        if event == input.release_event() {
            if !owners.iter().any(|entry| entry.0 == input && !ours(entry)) {
                self.ops.send_input_cancellable(event, cancel)?;
            }
            owners.retain(|entry| !ours(entry));
        } else {
            self.ops.send_input_cancellable(event, cancel)?;
            if !owners.iter().any(ours) {
                owners.push((input, self.target.unwrap_or_default().to_owned(), self.owner.unwrap_or_default().to_owned()));
            }
        }
        Ok(())
    }
    fn held_inputs(&self) -> Vec<HeldInput> {
        let owners = self.owners.0.lock().unwrap_or_else(|e| e.into_inner());
        self.ops.held_inputs().into_iter().filter(|input| {
            owners.iter().any(|(i, target, owner)| i == input && self.matches(target, owner))
        }).collect()
    }
    fn release_held_inputs(&self) -> Result<Vec<HeldInput>, RemoteDriverError> {
        if self.target.is_none() && self.owner.is_none() {
            let mut owners = self.owners.0.lock().unwrap_or_else(|e| e.into_inner());
            let result = self.ops.release_held_inputs();
            let remaining = self.ops.held_inputs();
            owners.retain(|(input, _, _)| remaining.contains(input));
            result
        } else {
            release_held_inputs_via_ops(self)
        }
    }
}

/// Rescues an offscreen/minimized window via [`UuWindowOps`]:
/// - never goes topmost (`insert_after == 0`)
/// - never activates (`SWP_NOACTIVATE`)
/// - restores first if iconic using non-activating [`SW_SHOWNOACTIVATE`] (4)
/// - ALWAYS performs bounds readback via `window_bounds` (`GetWindowRect` in
///   production) even when foreground changed, then verifies foreground did not
///   change
/// - ALWAYS returns actual readback bounds, never the target request echoed back.
pub fn rescue_window_with_ops(
    ops: &dyn UuWindowOps,
    hwnd: isize,
    target_bounds: Rect,
) -> Result<Rect, RemoteDriverError> {
    if hwnd == 0 {
        return Err(RemoteDriverError::InvalidArguments(
            "rescue_window requires a non-zero hwnd".to_owned(),
        ));
    }
    if target_bounds.width == 0 || target_bounds.height == 0 {
        return Err(RemoteDriverError::InvalidArguments(
            "rescue_window requires non-empty target bounds".to_owned(),
        ));
    }
    i32::try_from(target_bounds.width).map_err(|_| {
        RemoteDriverError::InvalidArguments("rescue target width exceeds i32".to_owned())
    })?;
    i32::try_from(target_bounds.height).map_err(|_| {
        RemoteDriverError::InvalidArguments("rescue target height exceeds i32".to_owned())
    })?;

    let foreground_before = ops.foreground_hwnd();
    let spec = RescueWindowSpec {
        hwnd,
        target_bounds,
        restore_if_iconic: true,
        iconic_restore_cmd: SW_SHOWNOACTIVATE,
        insert_after: SAFE_RESCUE_INSERT_AFTER,
        flags: SAFE_RESCUE_FLAGS,
    };
    ops.apply_rescue_move(&spec)?;
    // Always execute the actual bounds readback (`GetWindowRect`) after moving,
    // even if a focus check subsequently fails.
    let bounds_result = ops.window_bounds(hwnd);
    let foreground_after = ops.foreground_hwnd();
    if foreground_after != foreground_before {
        let readback_note = match &bounds_result {
            Ok(bounds) => format!("; readback bounds after rescue={bounds:?}"),
            Err(err) => format!("; readback bounds after rescue failed: {err}"),
        };
        return Err(RemoteDriverError::FocusFailed {
            hwnd,
            foreground_hwnd: foreground_after,
            reason: format!(
                "window rescue changed foreground from {foreground_before:#x} to {foreground_after:#x}; refusing activation{readback_note}"
            ),
        });
    }
    bounds_result
}

/// Rescues an offscreen/minimized window on Windows using non-activating
/// `ShowWindow(hwnd, SW_SHOWNOACTIVATE)` (never `SW_RESTORE`) and
/// `SetWindowPos(hwnd, 0, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW)`,
/// ALWAYS reading back actual window bounds via `GetWindowRect`.
pub fn rescue_window_safe(hwnd: isize, target_bounds: Rect) -> Result<Rect, RemoteDriverError> {
    rescue_window_with_ops(&SystemUuWindowOps::default(), hwnd, target_bounds)
}

/// Maps a Win32 virtual-key code to the canonical key name understood by the
/// same-source `deskdive::desktop::DesktopBackend` key path. Returns an error
/// for keys the desktop backend cannot address instead of injecting a
/// different key.
pub fn win32_vk_to_desktop_key(vk: u16) -> Result<String, RemoteDriverError> {
    match vk {
        0x08 => Ok("Backspace".to_owned()),
        0x09 => Ok("Tab".to_owned()),
        0x0D => Ok("Enter".to_owned()),
        0x10 | 0xA0 => Ok("Shift".to_owned()),
        0x11 | 0xA2 => Ok("Ctrl".to_owned()),
        0x12 | 0xA4 => Ok("Alt".to_owned()),
        0x14 => Ok("CapsLock".to_owned()),
        0x1B => Ok("Escape".to_owned()),
        0x20 => Ok("Space".to_owned()),
        0x21 => Ok("PageUp".to_owned()),
        0x22 => Ok("PageDown".to_owned()),
        0x23 => Ok("End".to_owned()),
        0x24 => Ok("Home".to_owned()),
        0x25 => Ok("Left".to_owned()),
        0x26 => Ok("Up".to_owned()),
        0x27 => Ok("Right".to_owned()),
        0x28 => Ok("Down".to_owned()),
        0x2D => Ok("Insert".to_owned()),
        0x2E => Ok("Delete".to_owned()),
        0x30..=0x39 | 0x41..=0x5A => {
            let ch = char::from_u32(u32::from(vk)).ok_or_else(|| {
                RemoteDriverError::InvalidArguments(format!("invalid Win32 virtual key {vk:#x}"))
            })?;
            Ok(ch.to_string())
        }
        0x5B => Ok("Win".to_owned()),
        0x5C => Ok("RWin".to_owned()),
        0x70..=0x87 => Ok(format!("F{}", vk - 0x70 + 1)),
        0xA1 => Ok("RShift".to_owned()),
        0xA3 => Ok("RCtrl".to_owned()),
        0xA5 => Ok("RAlt".to_owned()),
        0xBA => Ok(";".to_owned()),
        0xBB => Ok("=".to_owned()),
        0xBC => Ok(",".to_owned()),
        0xBD => Ok("-".to_owned()),
        0xBE => Ok(".".to_owned()),
        0xBF => Ok("/".to_owned()),
        0xC0 => Ok("`".to_owned()),
        0xDB => Ok("[".to_owned()),
        0xDC => Ok("\\".to_owned()),
        0xDD => Ok("]".to_owned()),
        0xDE => Ok("'".to_owned()),
        _ => Err(RemoteDriverError::Unsupported(format!(
            "Win32 virtual key {vk:#x} has no deskdive desktop key-name mapping"
        ))),
    }
}

/// Resolves a logical desktop key name (or explicit `vk:0xNN` / `0xNN` hex code)
/// to a Win32 virtual key code strictly verified against [`win32_vk_to_desktop_key`].
///
/// Single source of truth for UU key validation: any key whose VK is not mapped by
/// [`win32_vk_to_desktop_key`] (e.g. `Numpad1` / `0x61`, `Pause`, `PrintScreen`) is
/// rejected before dispatch so a multi-key chord can never emit partial key-downs.
pub fn desktop_key_name_to_supported_win32_vk(key: &str) -> Result<u16, RemoteDriverError> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(RemoteDriverError::InvalidArguments(
            "empty UU key name".to_owned(),
        ));
    }
    let vk = if let Some(hex) = trimmed
        .strip_prefix("vk:0x")
        .or_else(|| trimmed.strip_prefix("VK:0x"))
        .or_else(|| trimmed.strip_prefix("0x"))
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        let parsed = u16::from_str_radix(hex, 16).map_err(|_| {
            RemoteDriverError::InvalidArguments(format!("invalid Win32 virtual key '{trimmed}'"))
        })?;
        if parsed == 0 {
            return Err(RemoteDriverError::InvalidArguments(format!(
                "invalid Win32 virtual key '{trimmed}'"
            )));
        }
        parsed
    } else if trimmed.len() == 1 {
        let b = trimmed.as_bytes()[0].to_ascii_uppercase();
        if b.is_ascii_alphanumeric() {
            u16::from(b)
        } else {
            match b {
                b'-' => 0xBD,
                b'=' => 0xBB,
                b'[' => 0xDB,
                b']' => 0xDD,
                b'\\' => 0xDC,
                b';' => 0xBA,
                b'\'' => 0xDE,
                b',' => 0xBC,
                b'.' => 0xBE,
                b'/' => 0xBF,
                b'`' => 0xC0,
                b' ' => 0x20,
                _ => {
                    return Err(RemoteDriverError::Unsupported(format!(
                        "unsupported UU key '{trimmed}'"
                    )));
                }
            }
        }
    } else {
        let lower = trimmed.to_ascii_lowercase();
        if let Some(fnum) = lower.strip_prefix('f')
            && let Ok(n) = fnum.parse::<u16>()
            && (1..=24).contains(&n)
        {
            0x6F + n
        } else {
            match lower.as_str() {
                "enter" | "return" => 0x0D,
                "tab" => 0x09,
                "esc" | "escape" => 0x1B,
                "space" | "spacebar" => 0x20,
                "backspace" | "bksp" => 0x08,
                "delete" | "del" => 0x2E,
                "insert" | "ins" => 0x2D,
                "capslock" | "caps" => 0x14,
                "left" | "arrowleft" => 0x25,
                "up" | "arrowup" => 0x26,
                "right" | "arrowright" => 0x27,
                "down" | "arrowdown" => 0x28,
                "home" => 0x24,
                "end" => 0x23,
                "pageup" | "pgup" => 0x21,
                "pagedown" | "pgdn" => 0x22,
                "ctrl" | "control" => 0x11,
                "lctrl" | "leftcontrol" => 0xA2,
                "rctrl" | "rightcontrol" => 0xA3,
                "shift" => 0x10,
                "lshift" | "leftshift" => 0xA0,
                "rshift" | "rightshift" => 0xA1,
                "alt" | "menu" => 0x12,
                "lalt" | "leftalt" => 0xA4,
                "ralt" | "rightalt" => 0xA5,
                "win" | "meta" | "super" | "lwin" | "cmd" | "command" => 0x5B,
                "rwin" => 0x5C,
                "minus" => 0xBD,
                "equal" | "equals" | "plus" => 0xBB,
                "lbracket" | "bracketleft" => 0xDB,
                "rbracket" | "bracketright" => 0xDD,
                "backslash" => 0xDC,
                "semicolon" => 0xBA,
                "quote" | "apostrophe" => 0xDE,
                "comma" => 0xBC,
                "period" | "dot" => 0xBE,
                "slash" => 0xBF,
                "grave" | "backquote" | "tilde" => 0xC0,
                _ => {
                    return Err(RemoteDriverError::Unsupported(format!(
                        "unsupported UU key '{trimmed}'"
                    )));
                }
            }
        }
    };
    win32_vk_to_desktop_key(vk)?;
    Ok(vk)
}

fn map_desktop_error(context: &str, error: DesktopError) -> RemoteDriverError {
    match error {
        DesktopError::Cancelled => RemoteDriverError::Cancelled {
            operation: context.to_owned(),
        },
        DesktopError::Unavailable(detail) => RemoteDriverError::Unsupported(format!(
            "{context}: same-source desktop backend unavailable: {detail}"
        )),
        DesktopError::InvalidInput(detail) => {
            RemoteDriverError::InvalidArguments(format!("{context}: {detail}"))
        }
        DesktopError::StaleObservation(id) => RemoteDriverError::ExecutionFailed(format!(
            "{context}: desktop observation {id} no longer matches display geometry"
        )),
        DesktopError::Backend(detail) => RemoteDriverError::ExecutionFailed(format!(
            "{context}: same-source desktop backend failed: {detail}"
        )),
    }
}

/// Drives a same-source `DesktopBackend` future to completion from a
/// synchronous boundary (`UuWindowOps::send_input`).
fn block_on_sync_runtime<F, T>(fut: F) -> Result<T, RemoteDriverError>
where
    F: std::future::Future<Output = T> + Send,
    T: Send,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Ok(tokio::task::block_in_place(|| handle.block_on(fut)))
        }
        Ok(_) => std::thread::scope(|scope| {
            let join = scope.spawn(move || -> Result<T, RemoteDriverError> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| {
                        RemoteDriverError::ExecutionFailed(format!(
                            "failed to start helper runtime for UU desktop dispatch: {err}"
                        ))
                    })?;
                Ok(runtime.block_on(fut))
            });
            match join.join() {
                Ok(result) => result,
                Err(_) => Err(RemoteDriverError::ExecutionFailed(
                    "UU desktop dispatch helper thread panicked".to_owned(),
                )),
            }
        }),
        Err(_) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| {
                    RemoteDriverError::ExecutionFailed(format!(
                        "failed to start runtime for UU desktop dispatch: {err}"
                    ))
                })?;
            Ok(runtime.block_on(fut))
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct CachedObservation {
    observation_id: u64,
    bounds: Rect,
}

/// Production implementation of [`UuWindowOps`].
///
/// Window/foreground/UIPI/rescue operations use Win32 directly; input dispatch
/// delegates to the same-source `deskdive::desktop::DesktopBackend` (lazily
/// `deskdive::desktop::platform_desktop()` or injected via
/// [`Self::with_desktop_backend`]) so there is no hand-rolled parallel input
/// injection stack.
#[derive(Clone)]
pub struct SystemUuWindowOps {
    desktop: Arc<Mutex<Option<Arc<dyn DesktopBackend>>>>,
    held: Arc<Mutex<HeldInputTracker>>,
    cached_observation: Arc<Mutex<Option<CachedObservation>>>,
    pacing: ActionPacing,
}

impl Default for SystemUuWindowOps {
    fn default() -> Self {
        Self {
            desktop: Arc::new(Mutex::new(None)),
            held: Arc::new(Mutex::new(HeldInputTracker::default())),
            cached_observation: Arc::new(Mutex::new(None)),
            pacing: ActionPacing::Fast,
        }
    }
}

impl std::fmt::Debug for SystemUuWindowOps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let desktop_attached = self
            .desktop
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false);
        let held = self
            .held
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        f.debug_struct("SystemUuWindowOps")
            .field("desktop_attached", &desktop_attached)
            .field("pacing", &self.pacing)
            .field("held", &held)
            .finish()
    }
}

impl SystemUuWindowOps {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses an explicit same-source desktop backend (e.g. `Win32Desktop` or
    /// `deskdive::desktop::FakeDesktop`) for input dispatch.
    #[must_use]
    pub fn with_desktop_backend(desktop: Arc<dyn DesktopBackend>) -> Self {
        let ops = Self::new();
        *ops.desktop.lock().unwrap_or_else(|p| p.into_inner()) = Some(desktop);
        ops
    }

    /// Configures cursor/action pacing passed to `DesktopBackend::apply_paced`.
    #[must_use]
    pub fn with_pacing(mut self, pacing: ActionPacing) -> Self {
        self.pacing = pacing;
        self
    }

    fn desktop_backend(&self) -> Result<Arc<dyn DesktopBackend>, RemoteDriverError> {
        let mut guard = self.desktop.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(backend) = guard.as_ref() {
            return Ok(Arc::clone(backend));
        }
        let backend = deskdive::desktop::platform_desktop()
            .map_err(|err| map_desktop_error("uu_desktop_init", err))?;
        *guard = Some(Arc::clone(&backend));
        Ok(backend)
    }

    fn ensure_desktop_observation(
        &self,
        desktop: &Arc<dyn DesktopBackend>,
        force_refresh: bool,
        cancel: &CancellationToken,
    ) -> Result<CachedObservation, RemoteDriverError> {
        if cancel.is_cancelled() {
            return Err(RemoteDriverError::Cancelled {
                operation: "uu_observe".to_owned(),
            });
        }
        if !force_refresh {
            if let Some(cached) = *self
                .cached_observation
                .lock()
                .unwrap_or_else(|p| p.into_inner())
            {
                return Ok(cached);
            }
        }
        let observation =
            block_on_sync_runtime(async { desktop.observe(CaptureRequest::default()).await })?
                .map_err(|err| map_desktop_error("uu_observe", err))?;
        let cached = CachedObservation {
            observation_id: observation.observation_id,
            bounds: observation.bounds,
        };
        *self
            .cached_observation
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(cached);
        Ok(cached)
    }

    fn dispatch_desktop_primitive(
        &self,
        desktop: &Arc<dyn DesktopBackend>,
        needs_observation: bool,
        cancel: Option<&CancellationToken>,
        build: impl Fn(Option<CachedObservation>) -> Result<Primitive, RemoteDriverError>,
    ) -> Result<(), RemoteDriverError> {
        let token = cancel
            .cloned()
            .or_else(current_batch_cancel)
            .unwrap_or_default();
        if token.is_cancelled() {
            return Err(RemoteDriverError::Cancelled {
                operation: "uu_input".to_owned(),
            });
        }
        let pacing = self.pacing;
        let mut force_refresh = false;
        for attempt in 0..2 {
            let (observation_id, primitive) = if needs_observation {
                let observation =
                    self.ensure_desktop_observation(desktop, force_refresh, &token)?;
                let primitive = build(Some(observation))?;
                (observation.observation_id, primitive)
            } else {
                (0, build(None)?)
            };
            if token.is_cancelled() {
                return Err(RemoteDriverError::Cancelled {
                    operation: "uu_input".to_owned(),
                });
            }
            let apply_token = token.clone();
            let result = block_on_sync_runtime(async {
                desktop
                    .apply_paced(observation_id, primitive, pacing, apply_token)
                    .await
            })?;
            match result {
                Ok(_) => return Ok(()),
                Err(DesktopError::StaleObservation(_)) if attempt == 0 => {
                    force_refresh = true;
                    *self
                        .cached_observation
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = None;
                }
                Err(err) => return Err(map_desktop_error("uu_input", err)),
            }
        }
        Err(RemoteDriverError::ExecutionFailed(
            "UU input dispatch failed after refreshing desktop observation".to_owned(),
        ))
    }

    fn send_input_with_cancel(
        &self,
        event: UuInputEvent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), RemoteDriverError> {
        let desktop = self.desktop_backend()?;
        match event {
            UuInputEvent::MouseMove { x, y } => {
                self.dispatch_desktop_primitive(&desktop, true, cancel, |observation| {
                    let observation = observation.ok_or_else(|| {
                        RemoteDriverError::ExecutionFailed(
                            "missing observation for UU mouse move".to_owned(),
                        )
                    })?;
                    let point =
                        NormPoint::from_pixel(observation.bounds, x, y).map_err(|err| {
                            RemoteDriverError::InvalidArguments(format!(
                                "UU mouse move ({x}, {y}) lies outside virtual desktop bounds {:?}: {err}",
                                observation.bounds
                            ))
                        })?;
                    Ok(Primitive::Move { point })
                })?;
            }
            UuInputEvent::MouseDown { button } => {
                self.dispatch_desktop_primitive(&desktop, true, cancel, |_| {
                    Ok(Primitive::Press { button })
                })?;
            }
            UuInputEvent::MouseUp { button } => {
                // `Primitive::Release` is dispatched by `DesktopBackend` as an
                // in-place button-up without moving the pointer (matching
                // `deskdive::desktop::win32::input::release_button_in_place`).
                self.dispatch_desktop_primitive(&desktop, false, cancel, |_| {
                    Ok(Primitive::Release { button })
                })?;
            }
            UuInputEvent::KeyDown { vk } => {
                let key = win32_vk_to_desktop_key(vk)?;
                self.dispatch_desktop_primitive(&desktop, true, cancel, move |_| {
                    Ok(Primitive::KeyDown { key: key.clone() })
                })?;
            }
            UuInputEvent::KeyUp { vk } => {
                let key = win32_vk_to_desktop_key(vk)?;
                self.dispatch_desktop_primitive(&desktop, false, cancel, move |_| {
                    Ok(Primitive::KeyUp { key: key.clone() })
                })?;
            }
        }
        // Only inputs successfully delivered by this driver enter the held
        // ledger; matching Up events remove them again.
        self.held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .apply_event(&event);
        Ok(())
    }
}

impl UuWindowOps for SystemUuWindowOps {
    fn window_instance(&self, hwnd: isize) -> Option<WindowInstanceId> {
        crate::uu::topology::live_window_instance(hwnd)
    }

    fn foreground_hwnd(&self) -> isize {
        #[cfg(windows)]
        {
            // SAFETY: `GetForegroundWindow` takes no arguments and only reads the
            // current foreground window handle.
            let fg = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
            fg as isize
        }
        #[cfg(not(windows))]
        {
            0
        }
    }

    fn is_window(&self, hwnd: isize) -> bool {
        #[cfg(windows)]
        {
            if hwnd == 0 {
                return false;
            }
            // SAFETY: `IsWindow` validates a handle value without dereferencing it.
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(hwnd as _) != 0 }
        }
        #[cfg(not(windows))]
        {
            let _ = hwnd;
            false
        }
    }

    fn check_uipi(&self, hwnd: isize) -> Result<(), RemoteDriverError> {
        #[cfg(windows)]
        {
            deskdive::desktop::win32::uipi::check_target_integrity(hwnd, "uu_remote_input")
                .map_err(|err| RemoteDriverError::UipiBlocked {
                    hwnd,
                    reason: err.to_string(),
                })
        }
        #[cfg(not(windows))]
        {
            let _ = hwnd;
            Ok(())
        }
    }

    fn send_input(&self, event: UuInputEvent) -> Result<(), RemoteDriverError> {
        self.send_input_with_cancel(event, None)
    }

    fn send_input_cancellable(
        &self,
        event: UuInputEvent,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), RemoteDriverError> {
        self.send_input_with_cancel(event, cancel)
    }

    fn held_inputs(&self) -> Vec<HeldInput> {
        self.held
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .held()
            .to_vec()
    }

    fn release_held_inputs(&self) -> Result<Vec<HeldInput>, RemoteDriverError> {
        release_held_inputs_via_ops(self)
    }

    fn apply_rescue_move(&self, spec: &RescueWindowSpec) -> Result<(), RemoteDriverError> {
        #[cfg(windows)]
        {
            use std::ptr::null_mut;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                IsIconic, IsWindow, SetWindowPos, ShowWindow,
            };

            if spec.hwnd == 0 {
                return Err(RemoteDriverError::InvalidArguments(
                    "rescue requires a non-zero hwnd".to_owned(),
                ));
            }
            if spec.insert_after != SAFE_RESCUE_INSERT_AFTER {
                return Err(RemoteDriverError::InvalidArguments(format!(
                    "rescue refuses insert_after={} (HWND_TOPMOST is forbidden)",
                    spec.insert_after
                )));
            }
            if spec.flags & SWP_NOZORDER == 0
                || spec.flags & SWP_NOACTIVATE == 0
                || spec.flags & SWP_SHOWWINDOW == 0
            {
                return Err(RemoteDriverError::InvalidArguments(
                    "rescue requires SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW".to_owned(),
                ));
            }
            if spec.restore_if_iconic && spec.iconic_restore_cmd != SW_SHOWNOACTIVATE {
                return Err(RemoteDriverError::InvalidArguments(format!(
                    "rescue refuses iconic_restore_cmd={} (SW_RESTORE={} is forbidden); use SW_SHOWNOACTIVATE={}",
                    spec.iconic_restore_cmd, SW_RESTORE_SENTINEL, SW_SHOWNOACTIVATE
                )));
            }
            let cx = i32::try_from(spec.target_bounds.width).map_err(|_| {
                RemoteDriverError::InvalidArguments("rescue target width exceeds i32".to_owned())
            })?;
            let cy = i32::try_from(spec.target_bounds.height).map_err(|_| {
                RemoteDriverError::InvalidArguments("rescue target height exceeds i32".to_owned())
            })?;
            let hwnd = spec.hwnd as _;
            // SAFETY: `IsWindow` validates the handle value without dereferencing it.
            if unsafe { IsWindow(hwnd) } == 0 {
                return Err(RemoteDriverError::TargetStopped {
                    target_id: format!("uu:{}", spec.hwnd),
                    reason: "window no longer exists before rescue".to_owned(),
                });
            }
            // SAFETY: `IsIconic` only reads minimized state for a valid handle.
            if spec.restore_if_iconic && unsafe { IsIconic(hwnd) } != 0 {
                // SAFETY: `ShowWindow(hwnd, SW_SHOWNOACTIVATE)` restores an iconic
                // live window WITHOUT activating or stealing foreground focus.
                unsafe {
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
            // SAFETY: `SetWindowPos` targets a validated live window with a null
            // insert-after (never HWND_TOPMOST), non-activating/non-reordering flags,
            // and plain integer coordinates/sizes.
            let ok = unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    spec.target_bounds.x,
                    spec.target_bounds.y,
                    cx,
                    cy,
                    spec.flags,
                )
            };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                return Err(RemoteDriverError::ExecutionFailed(format!(
                    "SetWindowPos failed for hwnd {:#x}: {err}",
                    spec.hwnd
                )));
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = spec;
            Err(RemoteDriverError::Unsupported(
                "Win32 window rescue is only supported on Windows".to_owned(),
            ))
        }
    }

    fn window_bounds(&self, hwnd: isize) -> Result<Rect, RemoteDriverError> {
        #[cfg(windows)]
        {
            let mut rect = windows_sys::Win32::Foundation::RECT::default();
            // SAFETY: `rect` is a valid out pointer for `GetWindowRect` on a handle value.
            if unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd as _, &mut rect)
            } == 0
            {
                return Err(RemoteDriverError::TargetStopped {
                    target_id: format!("uu:{hwnd}"),
                    reason: "GetWindowRect bounds readback failed; window may have closed"
                        .to_owned(),
                });
            }
            Ok(Rect {
                x: rect.left,
                y: rect.top,
                width: rect.right.saturating_sub(rect.left).max(0) as u32,
                height: rect.bottom.saturating_sub(rect.top).max(0) as u32,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = hwnd;
            Err(RemoteDriverError::Unsupported(
                "Win32 window bounds readback is only supported on Windows".to_owned(),
            ))
        }
    }
}

/// Pre-dispatch write preflight verifying:
/// 1. `InputMode` is foreground-capable (`BackgroundStrict` fails with `Unsupported`)
/// 2. window identity matches `expected` (`WindowInstanceId` defeats HWND reuse)
/// 3. foreground window equals expected HWND
/// 4. inner stage HWND still exists
/// 5. UIPI permits input to the target window (and stage when distinct)
pub fn verify_write_preflight(
    ops: &dyn UuWindowOps,
    expected: &WindowInstanceId,
    expected_stage_hwnd: isize,
    mode: InputMode,
) -> Result<(), RemoteDriverError> {
    if mode == InputMode::BackgroundStrict {
        return Err(RemoteDriverError::Unsupported(
            BACKGROUND_STRICT_UNSUPPORTED_MESSAGE.to_owned(),
        ));
    }
    match ops.window_instance(expected.hwnd) {
        Some(actual) if actual == *expected => {}
        Some(actual) => {
            return Err(RemoteDriverError::TargetStopped {
                target_id: format!("uu:{}", expected.hwnd),
                reason: format!(
                    "window instance mismatch for hwnd {:#x}: expected pid={} start={} gen={}, live pid={} start={} gen={} (HWND reuse detected)",
                    expected.hwnd,
                    expected.pid,
                    expected.process_start_time_100ns,
                    expected.instance_generation,
                    actual.pid,
                    actual.process_start_time_100ns,
                    actual.instance_generation
                ),
            });
        }
        None => {
            return Err(RemoteDriverError::TargetStopped {
                target_id: format!("uu:{}", expected.hwnd),
                reason: "bound window instance no longer exists".to_owned(),
            });
        }
    }
    let foreground_hwnd = ops.foreground_hwnd();
    if foreground_hwnd != expected.hwnd {
        return Err(RemoteDriverError::FocusFailed {
            hwnd: expected.hwnd,
            foreground_hwnd,
            reason: "target window is not foreground; refusing to inject input or steal focus"
                .to_owned(),
        });
    }
    if expected_stage_hwnd != 0 && expected_stage_hwnd != expected.hwnd {
        if !ops.is_window(expected_stage_hwnd) {
            return Err(RemoteDriverError::TargetStopped {
                target_id: format!("uu:{}", expected.hwnd),
                reason: format!("stage child window {expected_stage_hwnd:#x} is no longer valid"),
            });
        }
    }
    ops.check_uipi(expected.hwnd)?;
    if expected_stage_hwnd != 0 && expected_stage_hwnd != expected.hwnd {
        ops.check_uipi(expected_stage_hwnd)?;
    }
    Ok(())
}

/// Mid-batch focus check. If the target window loses foreground focus, changes
/// window instance (HWND reuse), loses its stage child, or UIPI blocks input
/// mid-batch, releases ONLY the inputs actually held by this driver in LIFO
/// order and returns `FocusFailed` / `UipiBlocked`.
pub fn verify_batch_step_focus(
    ops: &dyn UuWindowOps,
    expected: &WindowInstanceId,
    expected_stage_hwnd: isize,
) -> Result<(), RemoteDriverError> {
    let foreground_hwnd = ops.foreground_hwnd();
    let live_instance = ops.window_instance(expected.hwnd);
    let focus_lost = foreground_hwnd != expected.hwnd;
    let instance_changed = live_instance.as_ref() != Some(expected);
    let stage_lost = expected_stage_hwnd != 0
        && expected_stage_hwnd != expected.hwnd
        && !ops.is_window(expected_stage_hwnd);

    if !focus_lost && !instance_changed && !stage_lost {
        let mut uipi_err: Option<RemoteDriverError> = None;
        if let Err(err) = ops.check_uipi(expected.hwnd) {
            uipi_err = Some(err);
        } else if expected_stage_hwnd != 0 && expected_stage_hwnd != expected.hwnd
            && let Err(err) = ops.check_uipi(expected_stage_hwnd)
        {
            uipi_err = Some(err);
        }
        if let Some(err) = uipi_err {
            let release_note = match ops.release_held_inputs() {
                Ok(released) => format!(
                    "aborted remaining steps and released {} own held input(s) in LIFO order",
                    released.len()
                ),
                Err(release_err) => format!(
                    "aborted remaining steps; releasing own held inputs failed: {release_err}"
                ),
            };
            return Err(match err {
                RemoteDriverError::UipiBlocked { hwnd, reason } => {
                    RemoteDriverError::UipiBlocked {
                        hwnd,
                        reason: format!("{reason} mid-batch; {release_note}"),
                    }
                }
                other => other,
            });
        }
        return Ok(());
    }

    let release_result = ops.release_held_inputs();
    let mut reason = if focus_lost {
        format!(
            "target window {:#x} lost foreground focus mid-batch (foreground hwnd={foreground_hwnd:#x}); aborted remaining steps and released own held inputs",
            expected.hwnd
        )
    } else if instance_changed {
        format!(
            "target window {:#x} instance changed or vanished mid-batch (HWND reuse detected); aborted remaining steps and released own held inputs",
            expected.hwnd
        )
    } else {
        format!(
            "stage child window {expected_stage_hwnd:#x} vanished mid-batch; aborted remaining steps and released own held inputs"
        )
    };
    match release_result {
        Ok(released) => {
            reason.push_str(&format!(
                " ({} own held input(s) released)",
                released.len()
            ));
        }
        Err(err) => reason.push_str(&format!(" (release_held_inputs error: {err})")),
    }
    Err(RemoteDriverError::FocusFailed {
        hwnd: expected.hwnd,
        foreground_hwnd,
        reason,
    })
}

/// Alias for [`verify_batch_step_focus`] clarifying its mid-batch role.
pub fn check_mid_batch_focus(
    ops: &dyn UuWindowOps,
    expected: &WindowInstanceId,
    expected_stage_hwnd: isize,
) -> Result<(), RemoteDriverError> {
    verify_batch_step_focus(ops, expected, expected_stage_hwnd)
}

#[cfg(all(test, windows))]
mod wgc_capture_tests {
    use super::*;
    use deskdive::desktop::win32::a11y_host::WgcDxgiCaptureHost;
    use deskdive::desktop::win32::capture::WindowCaptureExtensions;

    #[test]
    fn wgc_dxgi_capture_host_is_wired_as_window_capture_extensions_and_rejects_invalid_hwnd() {
        // Compile-time + runtime check that `WgcDxgiCaptureHost` implements `WindowCaptureExtensions`
        // across `deskdive` without COM version mismatch.
        let ext: &dyn WindowCaptureExtensions = &WgcDxgiCaptureHost;
        let opts = BlackBarOptions::default();

        // Zero hwnd is rejected before touching Win32.
        let zero_err = capture_uu_window(0, None, &opts).expect_err("hwnd=0 must fail");
        assert!(matches!(zero_err, RemoteDriverError::InvalidArguments(_)));

        // Non-existent hwnd fails cleanly via `TargetStopped` with WgcDxgiCaptureHost attached.
        let bogus_err = capture_uu_window_with_extensions(0x7FFF_0123, None, &opts, ext)
            .expect_err("bogus hwnd must fail");
        assert!(matches!(bogus_err, RemoteDriverError::TargetStopped { .. }));

        // Occluded screen-composite source is strictly rejected (`OccludedCapture`),
        // WindowSurfaceOnly rejects even unoccluded screen-composite, while Window source
        // passes with its pixels and source tag intact.
        let rgba = vec![80u8; 16 * 16 * 4];
        let occluded_err = validate_captured_frame(
            CaptureSource::Screen { occluded: true },
            16,
            16,
            &rgba,
            &opts,
        )
        .expect_err("occluded screen composite source must be rejected");
        assert!(matches!(occluded_err, RemoteDriverError::OccludedCapture(_)));

        let surface_only_err = validate_captured_frame_with_mode(
            CaptureSource::Screen { occluded: false },
            16,
            16,
            &rgba,
            &opts,
            CaptureMode::WindowSurfaceOnly,
        )
        .expect_err("WindowSurfaceOnly must reject screen-composite fallback");
        assert!(matches!(surface_only_err, RemoteDriverError::Unsupported(_)));

        let win_frame = validate_captured_frame(CaptureSource::Window, 16, 16, &rgba, &opts)
            .expect("window source must succeed");
        assert_eq!(win_frame.source, CaptureSource::Window);
        assert_eq!((win_frame.width, win_frame.height), (16, 16));
    }
}

#[cfg(test)]
mod r3_05_preserving_held_tests {
    use super::*;
    use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

    struct HoldTrackingOps {
        instance: WindowInstanceId,
        foreground: AtomicIsize,
        events: std::sync::Mutex<Vec<(UuInputEvent, Vec<HeldInput>)>>,
        held: std::sync::Mutex<HeldInputTracker>,
        release_calls: AtomicUsize,
    }

    impl UuWindowOps for HoldTrackingOps {
        fn window_instance(&self, hwnd: isize) -> Option<WindowInstanceId> {
            (hwnd == self.instance.hwnd).then_some(self.instance)
        }
        fn foreground_hwnd(&self) -> isize {
            self.foreground.load(Ordering::SeqCst)
        }
        fn is_window(&self, hwnd: isize) -> bool {
            hwnd == self.instance.hwnd
        }
        fn check_uipi(&self, _hwnd: isize) -> Result<(), RemoteDriverError> {
            Ok(())
        }
        fn apply_rescue_move(&self, _spec: &RescueWindowSpec) -> Result<(), RemoteDriverError> {
            Ok(())
        }
        fn window_bounds(&self, _hwnd: isize) -> Result<Rect, RemoteDriverError> {
            Ok(Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            })
        }
        fn send_input(&self, event: UuInputEvent) -> Result<(), RemoteDriverError> {
            let snapshot = {
                let mut tracker = self.held.lock().unwrap();
                tracker.apply_event(&event);
                tracker.held().to_vec()
            };
            self.events.lock().unwrap().push((event, snapshot));
            Ok(())
        }
        fn held_inputs(&self) -> Vec<HeldInput> {
            self.held.lock().unwrap().held().to_vec()
        }
        fn release_held_inputs(&self) -> Result<Vec<HeldInput>, RemoteDriverError> {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.held.lock().unwrap().drain_release_order())
        }
    }

    #[test]
    fn r3_05_preserving_held_keeps_mouse_down_across_steps_and_releases_on_focus_loss() {
        let inst = WindowInstanceId {
            hwnd: 5001,
            pid: 77,
            process_start_time_100ns: 12345,
            instance_generation: 1,
        };
        let ops = HoldTrackingOps {
            instance: inst,
            foreground: AtomicIsize::new(5001),
            events: std::sync::Mutex::new(Vec::new()),
            held: std::sync::Mutex::new(HeldInputTracker::new()),
            release_calls: AtomicUsize::new(0),
        };
        let mapper = StageCoordinateMapper::new(
            FrameGeometry {
                left: 0,
                top: 0,
                width: 800,
                height: 600,
            },
            Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            CoordinateMode::TargetPixels,
        );

        // Step 1: MouseDown -> button stays held, release_held_inputs NOT called.
        execute_input_steps_preserving_held(
            &ops,
            &inst,
            5001,
            InputMode::Foreground,
            Some(&mapper),
            &[
                UuInputStep::Move { x: 100, y: 100 },
                UuInputStep::MouseDown {
                    button: MouseButton::Left,
                },
            ],
            None,
        )
        .expect("mouse down");
        assert_eq!(
            ops.held_inputs(),
            vec![HeldInput::MouseButton {
                button: MouseButton::Left
            }]
        );
        assert_eq!(ops.release_calls.load(Ordering::SeqCst), 0);

        // Step 2: Move -> button is STILL held during MouseMove!
        execute_input_steps_preserving_held(
            &ops,
            &inst,
            5001,
            InputMode::Foreground,
            Some(&mapper),
            &[UuInputStep::Move { x: 250, y: 260 }],
            None,
        )
        .expect("move while held");
        assert_eq!(
            ops.held_inputs(),
            vec![HeldInput::MouseButton {
                button: MouseButton::Left
            }]
        );
        assert_eq!(ops.release_calls.load(Ordering::SeqCst), 0);

        // Step 3: MouseUp -> releases button cleanly (single UP event).
        execute_input_steps_preserving_held(
            &ops,
            &inst,
            5001,
            InputMode::Foreground,
            Some(&mapper),
            &[UuInputStep::MouseUp {
                button: MouseButton::Left,
            }],
            None,
        )
        .expect("mouse up");
        assert!(ops.held_inputs().is_empty());

        let events = ops.events.lock().unwrap().clone();
        let move_while_held = events.iter().any(|(ev, held)| {
            matches!(ev, UuInputEvent::MouseMove { x: 250, y: 260 })
                && held.contains(&HeldInput::MouseButton {
                    button: MouseButton::Left,
                })
        });
        assert!(move_while_held, "MouseMove must observe Left held: {events:?}");
        let up_count = events
            .iter()
            .filter(|(ev, _)| matches!(ev, UuInputEvent::MouseUp { button: MouseButton::Left }))
            .count();
        assert_eq!(up_count, 1, "exactly one MouseUp must be emitted");

        // Negative control: focus loss mid-gesture releases own held input immediately.
        execute_input_steps_preserving_held(
            &ops,
            &inst,
            5001,
            InputMode::Foreground,
            Some(&mapper),
            &[UuInputStep::MouseDown {
                button: MouseButton::Left,
            }],
            None,
        )
        .expect("second down");
        ops.foreground.store(9999, Ordering::SeqCst);
        let err = execute_input_steps_preserving_held(
            &ops,
            &inst,
            5001,
            InputMode::Foreground,
            Some(&mapper),
            &[UuInputStep::Move { x: 300, y: 300 }],
            None,
        )
        .expect_err("focus loss must fail");
        assert!(matches!(err, RemoteDriverError::FocusFailed { .. }));
        assert!(
            ops.held_inputs().is_empty(),
            "focus loss must release own held input immediately"
        );
        assert_eq!(ops.release_calls.load(Ordering::SeqCst), 1);
    }
}
