//! Humanized Android touch engine (L1–L3):
//! - L1: `TouchTransport = Auto | ScrcpyTouch | UhidTouch | Adb`, strict pre-DOWN
//!   single-channel locking, dynamic Q16 pressure, and UHID 8 B / 14 B virtual touch.
//! - L2: Four profiles (`Stealth | Balanced | Fast | Raw`), explicit swipe intents
//!   (`Read` min-jerk settle, `Fling` `u^1.7` inertia, `Drag` exact endpoints),
//!   absolute-clock `tokio::time::sleep_until` scheduling, zero 180–720 ms mechanical
//!   clamp on explicit durations, and zero default thinking delays.
//! - L3: Strict `0x20..=0x7E` `INJECT_TEXT` vs clipboard paste, CE1/CE2/CE3 invariants
//!   (zero full-string ADB replay after partial ASCII send, honest ACK separation, RAII
//!   cleanup), and safe `ClipboardRestorePolicy = IfUnchanged | Off` restoration.

#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use std::collections::HashMap;
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use std::sync::{Mutex, RwLock};
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use tokio_util::sync::CancellationToken;

#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use crate::adb::AndroidAdbClient;
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use crate::error::AndroidError;
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use crate::scrcpy::protocol::{TouchAction, pressure_to_q16};
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use crate::scrcpy::session::{ClipboardSnapshot, ReleaseAllReceipt, ScrcpyControlHandle};
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use crate::scrcpy::uhid::{
    UhidDescriptorVersion, UhidState, UhidTouchCapability, map_logical_to_uhid_natural,
    q16_to_uhid_pressure,
};

#[cfg(not(all(feature = "adb", feature = "scrcpy-v4")))]
fn pressure_to_q16(pressure: f32) -> u16 {
    if !pressure.is_finite() || pressure <= 0.0 {
        return 0;
    }
    if pressure >= 1.0 {
        return u16::MAX;
    }
    let scaled = (f64::from(pressure) * 65_536.0).floor();
    if scaled >= 65_535.0 {
        u16::MAX
    } else if scaled <= 0.0 {
        0
    } else {
        scaled as u16
    }
}

/// Seedable PRNG backed by `fastrand::Rng` for humanized touch trajectories.
#[derive(Clone, Debug)]
pub struct TouchRng {
    rng: fastrand::Rng,
}

impl Default for TouchRng {
    fn default() -> Self {
        Self::from_entropy()
    }
}

impl TouchRng {
    #[must_use]
    pub fn seeded(seed: u64) -> Self {
        Self {
            rng: fastrand::Rng::with_seed(seed),
        }
    }

    #[must_use]
    pub fn from_entropy() -> Self {
        Self {
            rng: fastrand::Rng::new(),
        }
    }

    /// Returns a uniform `f64` in `(0.0, 1.0)`.
    pub fn next_f64(&mut self) -> f64 {
        self.rng.f64().max(f64::MIN_POSITIVE)
    }

    /// Box-Muller Gaussian sample with given `mean` and `std`.
    pub fn sample_gaussian(&mut self, mean: f64, std: f64) -> f64 {
        let u = self.next_f64();
        let v = self.next_f64();
        mean + std * (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()
    }
}

/// Dual coordinate-space geometry separating physical active display size (`device_size`,
/// used by callers, HyperOS bottom-edge checks, and `adb shell input`) from the encoded
/// scrcpy video stream size (`video_size`, required by scrcpy v4 `PositionMapper.map`)
/// plus display rotation / ID metadata for UHID natural-orientation mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayGeometry {
    pub device_width: u32,
    pub device_height: u32,
    pub video_width: u32,
    pub video_height: u32,
    pub geometry_rev: u64,
    #[serde(default)]
    pub display_id: u32,
    /// Display rotation in degrees (`0`, `90`, `180`, `270`).
    #[serde(default)]
    pub rotation_deg: u16,
}

/// Resolves orientation-matched physical touch dimensions (`device_size`) given the base
/// `wm size` dimensions and the current scrcpy video frame dimensions.
#[must_use]
pub const fn resolve_physical_touch_dims(
    base_device_size: (u32, u32),
    video_size: (u32, u32),
) -> (u32, u32) {
    let (base_w, base_h) = base_device_size;
    let (video_w, video_h) = video_size;
    if base_w == 0 || base_h == 0 {
        return video_size;
    }
    if video_w == 0 || video_h == 0 {
        return base_device_size;
    }
    if (video_w > video_h) != (base_w > base_h) {
        (base_h, base_w)
    } else {
        (base_w, base_h)
    }
}

impl DisplayGeometry {
    /// Builds an orientation-aligned [`DisplayGeometry`] from base physical display size
    /// (`wm size`) and current scrcpy video stream size + revision.
    #[must_use]
    pub const fn new(
        base_device_size: (u32, u32),
        video_size: (u32, u32),
        geometry_rev: u64,
    ) -> Self {
        let (dw, dh) = resolve_physical_touch_dims(base_device_size, video_size);
        let vw = if video_size.0 > 0 { video_size.0 } else { dw };
        let vh = if video_size.1 > 0 { video_size.1 } else { dh };
        Self {
            device_width: dw,
            device_height: dh,
            video_width: vw,
            video_height: vh,
            geometry_rev,
            display_id: 0,
            rotation_deg: 0,
        }
    }

    #[must_use]
    pub const fn with_display_and_rotation(mut self, display_id: u32, rotation_deg: u16) -> Self {
        self.display_id = display_id;
        self.rotation_deg = rotation_deg % 360;
        self
    }

    /// Maps a point `(x, y)` in physical `device_size` coordinates into scrcpy `video_size`
    /// coordinates (`(vx, vy, video_width, video_height)`).
    #[must_use]
    pub fn map_device_to_video(&self, x: i32, y: i32) -> (i32, i32, u32, u32) {
        let dw = self.device_width.max(1);
        let dh = self.device_height.max(1);
        let vw = self.video_width.max(1);
        let vh = self.video_height.max(1);
        let cx = x.clamp(0, (dw as i32).saturating_sub(1));
        let cy = y.clamp(0, (dh as i32).saturating_sub(1));
        if dw == vw && dh == vh {
            return (cx, cy, vw, vh);
        }
        let vx = ((cx as f64) * (vw as f64) / (dw as f64))
            .round()
            .clamp(0.0, (vw as i32).saturating_sub(1) as f64) as i32;
        let vy = ((cy as f64) * (vh as f64) / (dh as f64))
            .round()
            .clamp(0.0, (vh as i32).saturating_sub(1) as f64) as i32;
        (vx, vy, vw, vh)
    }
}

/// Orthogonal touch transport selection policy (decided strictly before `DOWN`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchTransport {
    /// Defaults to `ScrcpyTouch`; promotes to `UhidTouch` ONLY when device-level
    /// receiver-tested `UhidTouchCapability` confirms `xy == true` for this display/rotation.
    #[default]
    Auto,
    ScrcpyTouch,
    UhidTouch,
    Adb,
}

/// Four-tier motion profile (orthogonal to [`TouchTransport`]).
/// Live human interactive input bypasses synthetic jitter/dwell (`Raw`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanizeProfile {
    /// High-smoothness curve up to 120 Hz, 3 settle frames on `Read`, micro-roll inside box.
    Stealth,
    /// Balanced natural trajectories up to 60 Hz, 1 lead + 2 tail settle frames on `Read`.
    #[default]
    Balanced,
    /// Fast 40 ms tap / 200 ms read, strips micro-tremor and extra settle while keeping speed intent.
    Fast,
    /// Direct passthrough: exact coordinates, zero synthetic jitter/dwell, protocol baseline pressure.
    Raw,
}

/// Explicit swipe motion intent separating stop-cleanly reading from inertial flinging and dragging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwipeKind {
    /// Reading scroll: `min_jerk(u) = u^3(10 - 15u + 6u^2)` converging cleanly to endpoint before UP.
    #[default]
    Read,
    /// Inertial fling: `u^1.7` acceleration with final moving MOVE right before UP (no tail settle).
    Fling,
    /// Exact drag-and-drop: fixed start/end coordinates without endpoint jitter or fling inertia.
    Drag,
}

/// Clipboard restoration policy for non-ASCII / clipboard-pasted text input (L3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardRestorePolicy {
    /// Snapshot prior text via `GET_CLIPBOARD(0)`, paste once, and restore ONLY if clipboard
    /// still holds our pasted text after confirmed delivery.
    #[default]
    IfUnchanged,
    /// Skip snapshot and skip restoration completely (zero extra clipboard writes).
    Off,
}

/// Independent outcome of clipboard restoration after a paste operation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum ClipboardRestoreOutcome {
    #[default]
    NotApplicable,
    Disabled,
    RestoredTextVerified,
    SkippedNoSnapshot,
    SkippedUnchanged,
    SkippedUserModified,
    SkippedConsumptionUnknown,
    SkippedReadCorrelationLost,
    Failed(String),
}

/// Bounding rectangle in screen pixels (`[x, y, width, height]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchBox {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Optional contact dimensions (in UHID logical `0..=32767` scale) passed only from real input
/// or explicit calibration tests; NEVER synthesized from pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactExtent {
    pub width: u16,
    pub height: u16,
}

/// Lifecycle phase of one keyframe in a touch trajectory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GesturePhase {
    Down,
    #[default]
    Move,
    Up,
}

/// One timed keyframe in a touch trajectory carrying phase, Q16 pressure, and optional extent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GestureKeyframe {
    pub x: i32,
    pub y: i32,
    pub time_ms: u32,
    #[serde(default)]
    pub phase: GesturePhase,
    #[serde(default)]
    pub pressure_q16: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_extent: Option<ContactExtent>,
}

/// Planned tap gesture (DOWN + optional hold MOVE(s) + UP).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TapGesturePlan {
    pub x: i32,
    pub y: i32,
    pub hold_ms: u32,
    pub raw: bool,
    pub points: Vec<GestureKeyframe>,
}

/// Planned curved/humanized (or straight raw) swipe gesture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwipeGesturePlan {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
    pub duration_ms: u32,
    pub raw: bool,
    pub kind: SwipeKind,
    pub points: Vec<GestureKeyframe>,
}

/// Cardinal swipe directions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwipeDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Configurable humanized touch, transport, and clipboard-restore parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HumanInputConfig {
    /// Safe inner inset ratio for box sampling (default `0.28` -> inner 44%x44% core).
    pub inset_ratio: f64,
    /// Gaussian sigma relative to box dimension (default `0.12`).
    pub sigma_ratio: f64,
    /// Maximum spread from box center in pixels (`0` = uncapped, default `96`).
    pub max_offset_px: u32,
    /// Minimum tap dwell ms (default `55`).
    pub tap_hold_min_ms: u32,
    /// Maximum tap dwell ms (default `125`).
    pub tap_hold_max_ms: u32,
    /// Endpoint jitter in pixels for humanized swipes (default `6.0`).
    pub swipe_jitter_px: f64,
    /// Legacy boolean synced with `profile == HumanizeProfile::Raw`.
    pub raw: bool,
    /// Motion profile (`Stealth | Balanced | Fast | Raw`).
    #[serde(default)]
    pub profile: HumanizeProfile,
    /// Orthogonal touch transport (`Auto | ScrcpyTouch | UhidTouch | Adb`).
    #[serde(default)]
    pub transport: TouchTransport,
    /// Clipboard restoration policy (`IfUnchanged | Off`).
    #[serde(default)]
    pub clipboard_restore: ClipboardRestorePolicy,
    /// Budget (ms) to await `GET_CLIPBOARD(0)` snapshot/re-read (default `150`).
    #[serde(default = "default_clipboard_get_timeout_ms")]
    pub clipboard_get_timeout_ms: u64,
    /// Budget (ms) to allow foreground app paste consumption before restoring clipboard (default `250`, `0` = immediate once ACKed).
    #[serde(default = "default_clipboard_consume_wait_ms")]
    pub clipboard_consume_wait_ms: u64,
    /// Nominal touch pressure `p` in `(0.0, 1.0]` for synthesized pressure envelopes (default `0.4`).
    #[serde(default = "default_base_pressure")]
    pub base_pressure: f32,
    /// Target synthesis sampling cadence in Hz (`60` for Balanced, `120` for Stealth).
    #[serde(default = "default_target_refresh_hz")]
    pub target_refresh_hz: u32,
}

const fn default_clipboard_get_timeout_ms() -> u64 {
    150
}

const fn default_clipboard_consume_wait_ms() -> u64 {
    250
}

const fn default_base_pressure() -> f32 {
    0.4
}

const fn default_target_refresh_hz() -> u32 {
    60
}

impl Default for HumanInputConfig {
    fn default() -> Self {
        Self {
            inset_ratio: 0.28,
            sigma_ratio: 0.12,
            max_offset_px: 96,
            tap_hold_min_ms: 55,
            tap_hold_max_ms: 125,
            swipe_jitter_px: 6.0,
            raw: false,
            profile: HumanizeProfile::Balanced,
            transport: TouchTransport::Auto,
            clipboard_restore: ClipboardRestorePolicy::IfUnchanged,
            clipboard_get_timeout_ms: default_clipboard_get_timeout_ms(),
            clipboard_consume_wait_ms: default_clipboard_consume_wait_ms(),
            base_pressure: default_base_pressure(),
            target_refresh_hz: default_target_refresh_hz(),
        }
    }
}

impl HumanInputConfig {
    /// Direct raw passthrough config (zero random jitter/displacement).
    #[must_use]
    pub fn raw_passthrough() -> Self {
        Self::for_profile(HumanizeProfile::Raw)
    }

    /// Builds a config tuned to one of the four [`HumanizeProfile`] presets.
    #[must_use]
    pub fn for_profile(profile: HumanizeProfile) -> Self {
        match profile {
            HumanizeProfile::Stealth => Self {
                profile,
                raw: false,
                target_refresh_hz: 120,
                ..Self::default()
            },
            HumanizeProfile::Balanced => Self {
                profile,
                raw: false,
                target_refresh_hz: 60,
                ..Self::default()
            },
            HumanizeProfile::Fast => Self {
                profile,
                raw: false,
                tap_hold_min_ms: 30,
                tap_hold_max_ms: 55,
                swipe_jitter_px: 2.0,
                target_refresh_hz: 60,
                ..Self::default()
            },
            HumanizeProfile::Raw => Self {
                profile,
                raw: true,
                swipe_jitter_px: 0.0,
                ..Self::default()
            },
        }
    }

    /// Effective profile honoring legacy `raw: true` flag as [`HumanizeProfile::Raw`].
    #[must_use]
    pub const fn effective_profile(&self) -> HumanizeProfile {
        if self.raw {
            HumanizeProfile::Raw
        } else {
            self.profile
        }
    }
}

/// Configurable HyperOS / Android bottom navigation-edge routing policy.
///
/// Default formula: `margin = max(96, round(0.042 * screen_height))` -> `101 px` at `2400 px`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BottomEdgePolicy {
    pub enabled: bool,
    pub min_margin_px: u32,
    pub height_ratio: f64,
}

impl Default for BottomEdgePolicy {
    /// Disabled by default: normal bottom-bar touches stay on scrcpy unless explicitly
    /// opted-in per device (e.g. [`Self::hyperos_compat`]).
    fn default() -> Self {
        Self::disabled()
    }
}

impl BottomEdgePolicy {
    /// Disables bottom-edge ADB routing completely (default).
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            min_margin_px: 0,
            height_ratio: 0.0,
        }
    }

    /// Explicit opt-in HyperOS / gesture-bar compatibility policy routing bottom-edge
    /// single-finger touches to ADB when a specific device requires it.
    #[must_use]
    pub const fn hyperos_compat() -> Self {
        Self {
            enabled: true,
            min_margin_px: 96,
            height_ratio: 0.042,
        }
    }

    /// Computes the bottom-edge margin height in pixels for `screen_height`.
    #[must_use]
    pub fn margin_px(&self, screen_height: u32) -> u32 {
        if !self.enabled {
            return 0;
        }
        let sh = screen_height.max(1) as f64;
        let scaled = (sh * self.height_ratio).round().max(0.0) as u32;
        self.min_margin_px.max(scaled)
    }

    /// Returns `true` when `y` falls within the bottom-edge zone `[height - margin, height)`.
    #[must_use]
    pub fn is_in_bottom_edge(&self, y: i32, screen_height: u32) -> bool {
        if !self.enabled {
            return false;
        }
        let sh = screen_height.max(1);
        let margin = self.margin_px(sh);
        y >= sh.saturating_sub(margin) as i32
    }
}

/// Minimum-jerk easing `s(u) = u^3 (10 - 15u + 6u^2)` (zero start/end velocity & acceleration).
#[must_use]
pub fn min_jerk(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    u * u * u * (10.0 - 15.0 * u + 6.0 * u * u)
}

/// Inertial fling easing `s(u) = u^1.7` (accelerating into release).
#[must_use]
pub fn ease_in_fling(u: f64) -> f64 {
    u.clamp(0.0, 1.0).powf(1.7)
}

/// Truncated Gaussian sampling inside the safe core of `bounds`.
///
/// When `config.effective_profile() == Raw`, deterministically returns the exact center.
#[must_use]
pub fn sample_point_in_box(
    bounds: TouchBox,
    config: &HumanInputConfig,
    rng: &mut TouchRng,
) -> (i32, i32) {
    let x = bounds.x as f64;
    let y = bounds.y as f64;
    let w = bounds.width as f64;
    let h = bounds.height as f64;
    let cx = x + w / 2.0;
    let cy = y + h / 2.0;
    if config.effective_profile() == HumanizeProfile::Raw {
        return (cx.round() as i32, cy.round() as i32);
    }

    let inset = config.inset_ratio.clamp(0.0, 0.45);
    let mut min_x = (x + w * inset).ceil();
    let mut max_x = (x + w * (1.0 - inset)).floor();
    let mut min_y = (y + h * inset).ceil();
    let mut max_y = (y + h * (1.0 - inset)).floor();

    let has_cap = config.max_offset_px > 0;
    let cap = config.max_offset_px as f64;
    if has_cap {
        min_x = min_x.max((cx - cap).ceil());
        max_x = max_x.min((cx + cap).floor());
        min_y = min_y.max((cy - cap).ceil());
        max_y = max_y.min((cy + cap).floor());
    }

    let std_x = if has_cap {
        (w * config.sigma_ratio).max(1.0).min((cap * 0.55).max(1.0))
    } else {
        (w * config.sigma_ratio).max(1.0)
    };
    let std_y = if has_cap {
        (h * config.sigma_ratio).max(1.0).min((cap * 0.55).max(1.0))
    } else {
        (h * config.sigma_ratio).max(1.0)
    };

    let px = if min_x <= max_x {
        rng.sample_gaussian(cx, std_x).clamp(min_x, max_x).round() as i32
    } else {
        cx.round() as i32
    };
    let py = if min_y <= max_y {
        rng.sample_gaussian(cy, std_y).clamp(min_y, max_y).round() as i32
    } else {
        cy.round() as i32
    };
    (px, py)
}

/// Builds a tap plan with profile-aware hold duration, micro-roll (<= 1 px), and dynamic pressure.
///
/// Explicit `hold_ms_override` is ALWAYS honored directly without clamping.
#[must_use]
pub fn build_human_tap_keyframes(
    x: i32,
    y: i32,
    screen_width: u32,
    screen_height: u32,
    hold_ms_override: Option<u32>,
    config: &HumanInputConfig,
    rng: &mut TouchRng,
) -> TapGesturePlan {
    let sw = screen_width.max(1) as i32;
    let sh = screen_height.max(1) as i32;
    let profile = config.effective_profile();

    if profile == HumanizeProfile::Raw {
        let px = x.clamp(0, sw - 1);
        let py = y.clamp(0, sh - 1);
        let hold = hold_ms_override.unwrap_or(0);
        return TapGesturePlan {
            x: px,
            y: py,
            hold_ms: hold,
            raw: true,
            points: vec![
                GestureKeyframe {
                    x: px,
                    y: py,
                    time_ms: 0,
                    phase: GesturePhase::Down,
                    pressure_q16: u16::MAX,
                    contact_extent: None,
                },
                GestureKeyframe {
                    x: px,
                    y: py,
                    time_ms: hold,
                    phase: GesturePhase::Up,
                    pressure_q16: 0,
                    contact_extent: None,
                },
            ],
        };
    }

    let min_x = if sw > 2 { 1 } else { 0 };
    let min_y = if sh > 2 { 1 } else { 0 };
    let max_x = if sw > 2 { sw - 2 } else { sw - 1 };
    let max_y = if sh > 2 { sh - 2 } else { sh - 1 };
    let x0 = x.clamp(min_x, max_x);
    let y0 = y.clamp(min_y, max_y);

    let hold_ms = if let Some(explicit) = hold_ms_override {
        explicit
    } else if profile == HumanizeProfile::Fast {
        40
    } else {
        let lo = config.tap_hold_min_ms.min(config.tap_hold_max_ms);
        let hi = config.tap_hold_min_ms.max(config.tap_hold_max_ms);
        let sample = (80.0_f64.ln() + rng.sample_gaussian(0.0, 0.19)).exp();
        sample.clamp(lo as f64, hi as f64).round() as u32
    };

    let base_p = config.base_pressure.clamp(0.05, 1.0);
    let p_down = pressure_to_q16(base_p * 0.7).max(1);
    let p_hold = pressure_to_q16(base_p).max(1);

    let (x1, y1) = if profile == HumanizeProfile::Fast {
        (x0, y0)
    } else {
        let dx = rng.sample_gaussian(0.0, 0.76).clamp(-1.0, 1.0).round() as i32;
        let dy = rng.sample_gaussian(0.0, 0.76).clamp(-1.0, 1.0).round() as i32;
        ((x0 + dx).clamp(min_x, max_x), (y0 + dy).clamp(min_y, max_y))
    };

    let mut points = Vec::with_capacity(4);
    points.push(GestureKeyframe {
        x: x0,
        y: y0,
        time_ms: 0,
        phase: GesturePhase::Down,
        pressure_q16: p_down,
        contact_extent: None,
    });
    // Emit an intermediate hold MOVE frame for Balanced/Stealth when dwell allows so pressure
    // ramps from 0.7p -> p smoothly without drifting > 1 px.
    if matches!(profile, HumanizeProfile::Balanced | HumanizeProfile::Stealth) && hold_ms >= 24 {
        let mid_t = hold_ms / 2;
        let p_mid = pressure_to_q16(
            (base_p * (1.0 + rng.sample_gaussian(0.0, 0.04).clamp(-0.08, 0.08) as f32))
                .clamp(0.05, 1.0),
        )
        .max(1);
        points.push(GestureKeyframe {
            x: x0,
            y: y0,
            time_ms: mid_t,
            phase: GesturePhase::Move,
            pressure_q16: p_mid,
            contact_extent: None,
        });
        if profile == HumanizeProfile::Stealth && hold_ms >= 48 {
            let late_t = (hold_ms * 3) / 4;
            points.push(GestureKeyframe {
                x: x1,
                y: y1,
                time_ms: late_t,
                phase: GesturePhase::Move,
                pressure_q16: p_hold,
                contact_extent: None,
            });
        }
    }
    points.push(GestureKeyframe {
        x: x1,
        y: y1,
        time_ms: hold_ms,
        phase: GesturePhase::Up,
        pressure_q16: 0,
        contact_extent: None,
    });

    TapGesturePlan {
        x: x0,
        y: y0,
        hold_ms,
        raw: false,
        points,
    }
}

/// Builds a swipe trajectory honoring [`SwipeKind`] (`Read` min-jerk + settle, `Fling` `u^1.7`
/// inertia with zero tail settle, `Drag` exact endpoints + settle) and [`HumanizeProfile`].
///
/// Explicit `duration_ms_override` is ALWAYS preserved without the legacy 180–720 ms clamp.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_swipe_keyframes_with_kind(
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    screen_width: u32,
    screen_height: u32,
    duration_ms_override: Option<u32>,
    kind: SwipeKind,
    config: &HumanInputConfig,
    rng: &mut TouchRng,
) -> SwipeGesturePlan {
    let sw = screen_width.max(1) as i32;
    let sh = screen_height.max(1) as i32;
    let profile = config.effective_profile();

    let default_ms = match (profile, kind) {
        (HumanizeProfile::Raw, _) => 240,
        (HumanizeProfile::Fast, SwipeKind::Fling) => 150,
        (HumanizeProfile::Fast, _) => 200,
        (_, SwipeKind::Fling) => 180,
        (_, SwipeKind::Drag) => 260,
        (_, SwipeKind::Read) => 280,
    };
    let total_ms = duration_ms_override.unwrap_or(default_ms);

    let hz = match profile {
        HumanizeProfile::Stealth => config.target_refresh_hz.clamp(60, 120),
        _ => config.target_refresh_hz.clamp(30, 60),
    };
    let frame_ms = (1000.0 / f64::from(hz)).max(8.0);

    if profile == HumanizeProfile::Raw {
        let sx = x1.clamp(0, sw - 1);
        let sy = y1.clamp(0, sh - 1);
        let ex = x2.clamp(0, sw - 1);
        let ey = y2.clamp(0, sh - 1);
        let steps = if total_ms == 0 {
            1usize
        } else {
            ((f64::from(total_ms) / frame_ms).round() as usize).clamp(1, 240)
        };
        let mut points = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let t = i as f64 / steps as f64;
            let phase = if i == 0 {
                GesturePhase::Down
            } else if i == steps {
                GesturePhase::Up
            } else {
                GesturePhase::Move
            };
            points.push(GestureKeyframe {
                x: (sx as f64 + (ex - sx) as f64 * t).round() as i32,
                y: (sy as f64 + (ey - sy) as f64 * t).round() as i32,
                time_ms: (f64::from(total_ms) * t).round() as u32,
                phase,
                pressure_q16: if phase == GesturePhase::Up { 0 } else { u16::MAX },
                contact_extent: None,
            });
        }
        return SwipeGesturePlan {
            x1: sx,
            y1: sy,
            x2: ex,
            y2: ey,
            duration_ms: total_ms,
            raw: true,
            kind,
            points,
        };
    }

    let exact_endpoints = kind == SwipeKind::Drag;
    let margin_x = if exact_endpoints {
        0
    } else {
        ((sw - 1) / 4).clamp(0, 8)
    };
    let margin_y = if exact_endpoints {
        0
    } else {
        ((sh - 1) / 4).clamp(0, 8)
    };
    let clamp_x = |v: f64| -> i32 {
        v.round()
            .clamp(margin_x as f64, (sw - 1 - margin_x).max(margin_x) as f64) as i32
    };
    let clamp_y = |v: f64| -> i32 {
        v.round()
            .clamp(margin_y as f64, (sh - 1 - margin_y).max(margin_y) as f64) as i32
    };

    let jitter = if exact_endpoints || profile == HumanizeProfile::Fast {
        0.0
    } else {
        config.swipe_jitter_px.max(0.0)
    };
    let sx = if jitter == 0.0 {
        x1.clamp(0, sw - 1)
    } else {
        clamp_x(x1 as f64 + rng.sample_gaussian(0.0, jitter * 0.45).clamp(-jitter, jitter))
    };
    let sy = if jitter == 0.0 {
        y1.clamp(0, sh - 1)
    } else {
        clamp_y(y1 as f64 + rng.sample_gaussian(0.0, jitter * 0.45).clamp(-jitter, jitter))
    };
    let ex = if jitter == 0.0 {
        x2.clamp(0, sw - 1)
    } else {
        clamp_x(x2 as f64 + rng.sample_gaussian(0.0, jitter * 0.45).clamp(-jitter, jitter))
    };
    let ey = if jitter == 0.0 {
        y2.clamp(0, sh - 1)
    } else {
        clamp_y(y2 as f64 + rng.sample_gaussian(0.0, jitter * 0.45).clamp(-jitter, jitter))
    };

    let dx = (ex - sx) as f64;
    let dy = (ey - sy) as f64;
    let dist = dx.hypot(dy).max(1.0);
    let tx = dx / dist;
    let ty = dy / dist;
    let nx = -dy / dist;
    let ny = dx / dist;

    let arch_scale = if exact_endpoints {
        0.015
    } else if profile == HumanizeProfile::Fast {
        0.02
    } else {
        0.035 + rng.next_f64() * 0.045
    };
    let arch_sign = if rng.next_f64() < 0.5 { -1.0 } else { 1.0 };
    let arch = dist * arch_scale * arch_sign;
    let k1 = 0.27 + rng.next_f64() * 0.12;
    let k2 = 0.62 + rng.next_f64() * 0.12;
    let a1 = 0.78 + rng.next_f64() * 0.18;
    let a2 = 0.96 + rng.next_f64() * 0.18;
    let p1x = sx as f64 + dx * k1 + nx * arch * a1;
    let p1y = sy as f64 + dy * k1 + ny * arch * a1;
    let p2x = sx as f64 + dx * k2 + nx * arch * a2;
    let p2y = sy as f64 + dy * k2 + ny * arch * a2;

    let base_p = config.base_pressure.clamp(0.05, 1.0);
    let p_down = pressure_to_q16(base_p * 0.7).max(1);
    let p_tail = pressure_to_q16(base_p * 0.7).max(1);

    // Budget frame slots strictly inside `total_ms`: ultra-short durations shrink settle
    // and interior frames first without secretly inflating duration.
    let max_slots = ((f64::from(total_ms) / frame_ms).floor() as usize).max(2);
    let (lead_settle, tail_settle) = match (profile, kind) {
        (HumanizeProfile::Fast, _) | (_, SwipeKind::Fling) => (0usize, 0usize),
        (HumanizeProfile::Stealth, SwipeKind::Read | SwipeKind::Drag) => {
            if max_slots >= 8 {
                (1, 3)
            } else if max_slots >= 5 {
                (0, 2)
            } else {
                (0, 0)
            }
        }
        (HumanizeProfile::Balanced, SwipeKind::Read | SwipeKind::Drag) => {
            if max_slots >= 6 {
                (1, 2)
            } else if max_slots >= 4 {
                (0, 1)
            } else {
                (0, 0)
            }
        }
        (HumanizeProfile::Raw, _) => (0, 0),
    };

    let move_steps = max_slots
        .saturating_sub(lead_settle + tail_settle + 1)
        .clamp(2, 180);
    let total_intervals = lead_settle + move_steps + tail_settle + 1; // +1 for final UP
    let dt = f64::from(total_ms) / total_intervals as f64;

    let mut points = Vec::with_capacity(total_intervals + 1);
    points.push(GestureKeyframe {
        x: sx,
        y: sy,
        time_ms: 0,
        phase: GesturePhase::Down,
        pressure_q16: p_down,
        contact_extent: None,
    });

    let mut slot_idx = 0usize;
    for _ in 0..lead_settle {
        slot_idx += 1;
        let t_ms = (dt * slot_idx as f64).round() as u32;
        points.push(GestureKeyframe {
            x: sx,
            y: sy,
            time_ms: t_ms.min(total_ms),
            phase: GesturePhase::Move,
            pressure_q16: pressure_to_q16(base_p).max(1),
            contact_extent: None,
        });
    }

    let add_tremor = !exact_endpoints && profile != HumanizeProfile::Fast;
    for i in 1..=move_steps {
        slot_idx += 1;
        let frac = i as f64 / move_steps as f64;
        let s = match kind {
            SwipeKind::Read | SwipeKind::Drag => min_jerk(frac),
            SwipeKind::Fling => ease_in_fling(frac),
        };
        let ms = 1.0 - s;
        let bx = ms.powi(3) * sx as f64
            + 3.0 * ms.powi(2) * s * p1x
            + 3.0 * ms * s.powi(2) * p2x
            + s.powi(3) * ex as f64;
        let by = ms.powi(3) * sy as f64
            + 3.0 * ms.powi(2) * s * p1y
            + 3.0 * ms * s.powi(2) * p2y
            + s.powi(3) * ey as f64;

        let (px, py) = if i == move_steps {
            (ex, ey)
        } else if add_tremor {
            let env = (std::f64::consts::PI * frac).sin();
            let tremor_n = env * rng.sample_gaussian(0.0, 1.0).clamp(-2.5, 2.5);
            let tremor_t = env * rng.sample_gaussian(0.0, 0.5).clamp(-1.5, 1.5);
            (
                clamp_x(bx + nx * tremor_n + tx * tremor_t),
                clamp_y(by + ny * tremor_n + ty * tremor_t),
            )
        } else {
            (clamp_x(bx), clamp_y(by))
        };

        let p_val = (base_p * (1.0 - 0.25 * frac as f32)).clamp(0.05, 1.0);
        let t_ms = (dt * slot_idx as f64).round() as u32;
        points.push(GestureKeyframe {
            x: px,
            y: py,
            time_ms: t_ms.min(total_ms),
            phase: GesturePhase::Move,
            pressure_q16: pressure_to_q16(p_val).max(1),
            contact_extent: None,
        });
    }

    // For `Read` and `Drag`, hold stationary at `(ex, ey)` before lifting so Android
    // VelocityTracker decays to ~0 and does NOT trigger unwanted fling inertia.
    for _ in 0..tail_settle {
        slot_idx += 1;
        let t_ms = (dt * slot_idx as f64).round() as u32;
        points.push(GestureKeyframe {
            x: ex,
            y: ey,
            time_ms: t_ms.min(total_ms),
            phase: GesturePhase::Move,
            pressure_q16: p_tail,
            contact_extent: None,
        });
    }

    // Final UP frame at exact `total_ms` with `pressure_q16 = 0`.
    points.push(GestureKeyframe {
        x: ex,
        y: ey,
        time_ms: total_ms,
        phase: GesturePhase::Up,
        pressure_q16: 0,
        contact_extent: None,
    });

    SwipeGesturePlan {
        x1: sx,
        y1: sy,
        x2: ex,
        y2: ey,
        duration_ms: total_ms,
        raw: false,
        kind,
        points,
    }
}

/// Builds a cubic-Bezier curved humanized swipe (`SwipeKind::Read`) or an exact straight raw swipe.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_human_swipe_keyframes(
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    screen_width: u32,
    screen_height: u32,
    duration_ms_override: Option<u32>,
    config: &HumanInputConfig,
    rng: &mut TouchRng,
) -> SwipeGesturePlan {
    build_swipe_keyframes_with_kind(
        x1,
        y1,
        x2,
        y2,
        screen_width,
        screen_height,
        duration_ms_override,
        SwipeKind::Read,
        config,
        rng,
    )
}

/// Resolves cardinal swipe direction into screen-pixel start/end coordinates.
#[must_use]
pub fn resolve_direction_endpoints(
    direction: SwipeDirection,
    width: u32,
    height: u32,
    distance_ratio: Option<f64>,
    rng: &mut TouchRng,
) -> (i32, i32, i32, i32) {
    let w = width.max(1) as f64;
    let h = height.max(1) as f64;
    let mut u = |a: f64, b: f64| a + (b - a) * rng.next_f64();
    let v_ratio = distance_ratio.unwrap_or_else(|| u(0.36, 0.50)).clamp(0.15, 0.78);
    let h_ratio = distance_ratio.unwrap_or_else(|| u(0.45, 0.62)).clamp(0.15, 0.80);
    match direction {
        SwipeDirection::Up => {
            let x1 = u(0.44, 0.64) * w;
            let y1 = u(0.70, 0.80) * h;
            let x2 = x1 + u(-0.05, 0.05) * w;
            let y2 = y1 - v_ratio * h;
            (x1.round() as i32, y1.round() as i32, x2.round() as i32, y2.round() as i32)
        }
        SwipeDirection::Down => {
            let x1 = u(0.44, 0.64) * w;
            let y1 = u(0.24, 0.34) * h;
            let x2 = x1 + u(-0.05, 0.05) * w;
            let y2 = y1 + v_ratio * h;
            (x1.round() as i32, y1.round() as i32, x2.round() as i32, y2.round() as i32)
        }
        SwipeDirection::Left => {
            let x1 = u(0.76, 0.86) * w;
            let y1 = u(0.44, 0.58) * h;
            let x2 = x1 - h_ratio * w;
            let y2 = y1 + u(-0.04, 0.04) * h;
            (x1.round() as i32, y1.round() as i32, x2.round() as i32, y2.round() as i32)
        }
        SwipeDirection::Right => {
            let x1 = u(0.14, 0.24) * w;
            let y1 = u(0.44, 0.58) * h;
            let x2 = x1 + h_ratio * w;
            let y2 = y1 + u(-0.04, 0.04) * h;
            (x1.round() as i32, y1.round() as i32, x2.round() as i32, y2.round() as i32)
        }
    }
}

/// Samples a human-like inter-action delay in milliseconds (opt-in helper; never inserted automatically).
#[must_use]
pub fn sample_human_delay_ms(min_ms: u64, max_ms: u64, rng: &mut TouchRng) -> u64 {
    let lo = min_ms.min(max_ms);
    let hi = min_ms.max(max_ms);
    lo + (((hi - lo) as f64) * rng.next_f64().powf(1.4)).round() as u64
}

/// Chosen transport channel locked for an entire Android gesture before `DOWN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputChannel {
    ScrcpyV4,
    UhidTouch,
    AdbInputFallback,
}

impl InputChannel {
    #[must_use]
    pub const fn as_transport(self) -> TouchTransport {
        match self {
            Self::ScrcpyV4 => TouchTransport::ScrcpyTouch,
            Self::UhidTouch => TouchTransport::UhidTouch,
            Self::AdbInputFallback => TouchTransport::Adb,
        }
    }
}

/// Receipt returned by touch/swipe/long-press operations carrying full transport & timing provenance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GestureReceipt {
    pub channel: InputChannel,
    pub start_x: i32,
    pub start_y: i32,
    pub end_x: i32,
    pub end_y: i32,
    pub duration_ms: u32,
    pub raw: bool,
    #[serde(default)]
    pub requested_transport: TouchTransport,
    #[serde(default)]
    pub actual_transport: TouchTransport,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub session_epoch: u64,
    #[serde(default)]
    pub geometry_rev: u64,
    #[serde(default)]
    pub planned_ms: u32,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub last_sent_phase: GesturePhase,
}

/// Text input delivery channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextInputChannel {
    ScrcpyInjectText,
    ScrcpyClipboardPaste,
    AdbInputText,
}

/// Receipt of text entry keeping wire delivery (`ok`), clipboard ACK (`acked`), and
/// clipboard restoration (`restore`) strictly separate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextInputReceipt {
    pub ok: bool,
    pub acked: bool,
    pub channel: TextInputChannel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    /// Text delivery never proves UI insertion on its own; callers should confirm visually.
    pub needs_visual_verification: bool,
    /// Independent outcome of prior clipboard restoration (`IfUnchanged` / `Off`).
    #[serde(default)]
    pub restore: ClipboardRestoreOutcome,
    /// Snapshotted pre-paste clipboard text when `ClipboardRestorePolicy::IfUnchanged` captured
    /// a valid `TextOnly` value; callers may pass this to
    /// [`AndroidInputRouter::restore_clipboard_if_unchanged`] ONLY after independent consumption evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_clipboard: Option<String>,
}

/// Named options for tap operations (eliminates adjacent-boolean miswiring bugs).
#[derive(Clone, Debug, Default)]
pub struct TapOptions {
    pub profile: Option<HumanizeProfile>,
    pub transport: Option<TouchTransport>,
    pub hold_ms: Option<u32>,
    pub bounds: Option<TouchBox>,
    pub rotation_deg: u16,
}

/// Named options for swipe/scroll/drag operations.
#[derive(Clone, Debug, Default)]
pub struct SwipeOptions {
    pub kind: SwipeKind,
    pub profile: Option<HumanizeProfile>,
    pub transport: Option<TouchTransport>,
    pub duration_ms: Option<u32>,
    pub rotation_deg: u16,
}

/// Named options for explicit long-press operations.
#[derive(Clone, Debug, Default)]
pub struct LongPressOptions {
    pub profile: Option<HumanizeProfile>,
    pub transport: Option<TouchTransport>,
    pub rotation_deg: u16,
}

/// Returns `true` strictly for single-line printable ASCII (`0x20..=0x7E`),
/// excluding `\r`, `\n`, `\t`, CJK, emoji, and control bytes.
#[must_use]
pub fn is_strict_printable_ascii(text: &str) -> bool {
    text.bytes().all(|b| (0x20..=0x7E).contains(&b))
}

#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
#[derive(Clone, Debug)]
struct BufferedAdbGesture {
    start_x: i32,
    start_y: i32,
    last_x: i32,
    last_y: i32,
    geometry_rev: u64,
    started_at: Instant,
}

#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
#[derive(Clone, Debug)]
enum LockedPointerGesture {
    Scrcpy {
        geom: DisplayGeometry,
    },
    Uhid {
        geom: DisplayGeometry,
        descriptor: UhidDescriptorVersion,
    },
    AdbBuffered(BufferedAdbGesture),
}

/// Coordinates scrcpy v4 + UHID + ADB input with strict pre-DOWN single-channel locking,
/// dual physical/video coordinate mapping, HyperOS bottom-edge routing, 4-tier motion
/// profiles, absolute-clock `sleep_until` playback, safe clipboard restore, and `release_all()`.
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
pub struct AndroidInputRouter {
    serial: String,
    device_key: String,
    android_build: String,
    display_id: u32,
    adb: AndroidAdbClient,
    scrcpy_control: Option<ScrcpyControlHandle>,
    bottom_edge: RwLock<BottomEdgePolicy>,
    human_config: RwLock<HumanInputConfig>,
    uhid_capability: RwLock<Option<UhidTouchCapability>>,
    server_sha256: String,
    session_epoch: u64,
    rng: Mutex<TouchRng>,
    active_gestures: Mutex<HashMap<u8, LockedPointerGesture>>,
}

#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
impl AndroidInputRouter {
    #[must_use]
    pub fn new(
        serial: impl Into<String>,
        adb: AndroidAdbClient,
        scrcpy_control: Option<ScrcpyControlHandle>,
    ) -> Self {
        let serial = serial.into();
        let device_key = format!("phone:{serial}");
        Self {
            serial,
            device_key,
            android_build: String::new(),
            display_id: 0,
            adb,
            scrcpy_control,
            bottom_edge: RwLock::new(BottomEdgePolicy::default()),
            human_config: RwLock::new(HumanInputConfig::default()),
            uhid_capability: RwLock::new(None),
            server_sha256: String::new(),
            session_epoch: 0,
            rng: Mutex::new(TouchRng::from_entropy()),
            active_gestures: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn with_device_key(mut self, device_key: impl Into<String>) -> Self {
        self.device_key = device_key.into();
        self
    }

    #[must_use]
    pub fn with_android_build(mut self, android_build: impl Into<String>) -> Self {
        self.android_build = android_build.into();
        self
    }

    #[must_use]
    pub fn with_display_id(mut self, display_id: u32) -> Self {
        self.display_id = display_id;
        self
    }

    #[must_use]
    pub fn with_bottom_edge_policy(self, policy: BottomEdgePolicy) -> Self {
        self.set_bottom_edge_policy(policy);
        self
    }

    #[must_use]
    pub fn with_human_config(self, config: HumanInputConfig) -> Self {
        self.set_human_config(config);
        self
    }

    #[must_use]
    pub fn with_uhid_capability(self, cap: UhidTouchCapability) -> Self {
        self.set_uhid_capability(Some(cap));
        self
    }

    #[must_use]
    pub fn with_session_epoch(mut self, session_epoch: u64) -> Self {
        self.session_epoch = session_epoch;
        self
    }

    #[must_use]
    pub fn with_server_sha256(mut self, sha256: impl Into<String>) -> Self {
        self.server_sha256 = sha256.into();
        self
    }

    #[must_use]
    pub fn with_rng(mut self, rng: TouchRng) -> Self {
        self.rng = Mutex::new(rng);
        self
    }

    /// Hot-updates [`HumanInputConfig`] for subsequent gestures without disturbing an active gesture.
    pub fn set_human_config(&self, config: HumanInputConfig) {
        *self
            .human_config
            .write()
            .unwrap_or_else(|e| e.into_inner()) = config;
    }

    /// Returns a snapshot of the active [`HumanInputConfig`].
    #[must_use]
    pub fn human_config(&self) -> HumanInputConfig {
        self.human_config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Hot-updates [`BottomEdgePolicy`] for subsequent gestures.
    pub fn set_bottom_edge_policy(&self, policy: BottomEdgePolicy) {
        *self.bottom_edge.write().unwrap_or_else(|e| e.into_inner()) = policy;
    }

    /// Returns a snapshot of the active [`BottomEdgePolicy`].
    #[must_use]
    pub fn bottom_edge_policy(&self) -> BottomEdgePolicy {
        *self.bottom_edge.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Hot-updates the receiver-tested [`UhidTouchCapability`] evidence for `Auto` promotion.
    pub fn set_uhid_capability(&self, cap: Option<UhidTouchCapability>) {
        *self
            .uhid_capability
            .write()
            .unwrap_or_else(|e| e.into_inner()) = cap;
    }

    /// Returns a snapshot of the recorded [`UhidTouchCapability`].
    #[must_use]
    pub fn uhid_capability(&self) -> Option<UhidTouchCapability> {
        self.uhid_capability
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the attached scrcpy control handle if available.
    #[must_use]
    pub fn scrcpy_control(&self) -> Option<&ScrcpyControlHandle> {
        self.scrcpy_control.as_ref()
    }

    /// Resolves orientation-matched physical (`device_size`) and encoded (`video_size`)
    /// coordinate spaces using the live scrcpy video geometry when available.
    #[must_use]
    pub fn resolve_geometry(&self, device_width: u32, device_height: u32) -> DisplayGeometry {
        if let Some(ctrl) = self.scrcpy_control.as_ref() {
            let vg = ctrl.video_geometry();
            if vg.width > 0 && vg.height > 0 {
                return DisplayGeometry::new(
                    (device_width, device_height),
                    (vg.width, vg.height),
                    vg.geometry_rev,
                );
            }
        }
        DisplayGeometry::new((device_width, device_height), (device_width, device_height), 0)
    }

    /// Selects the single channel for a gesture BEFORE sending `DOWN` (legacy bool API).
    #[must_use]
    pub fn select_channel_before_down(
        &self,
        y_points: &[i32],
        device_height: u32,
        force_adb: bool,
    ) -> InputChannel {
        if force_adb {
            return InputChannel::AdbInputFallback;
        }
        let requested = self.human_config().transport;
        let geom = DisplayGeometry::new((1, device_height), (1, device_height), 0);
        match self.select_channel_before_down_for_transport(requested, y_points, &geom, 1) {
            Ok((ch, _, _)) => ch,
            Err(_) => InputChannel::AdbInputFallback,
        }
    }

    /// Selects the single channel + optional UHID descriptor BEFORE sending `DOWN`,
    /// enforcing orthogonal [`TouchTransport`] rules:
    /// - Explicit `ScrcpyTouch` / `UhidTouch` / `Adb` NEVER silently swap to another transport.
    /// - `Auto` defaults to `ScrcpyTouch` and promotes to `UhidTouch` ONLY when receiver-tested
    ///   `UhidTouchCapability` confirms `xy == true` for this display/rotation/contacts.
    pub fn select_channel_before_down_for_transport(
        &self,
        requested: TouchTransport,
        y_points: &[i32],
        geom: &DisplayGeometry,
        required_contacts: u8,
    ) -> Result<(InputChannel, Option<UhidDescriptorVersion>, String), AndroidError> {
        let bottom_edge = self.bottom_edge_policy();
        let in_bottom = y_points
            .iter()
            .any(|&y| bottom_edge.is_in_bottom_edge(y, geom.device_height));

        match requested {
            TouchTransport::Adb => {
                if required_contacts > 1 {
                    return Err(AndroidError::InjectEventsBlocked {
                        target_id: format!("phone:{}", self.serial),
                        reason: "multi-touch cannot use ADB transport".to_owned(),
                    });
                }
                Ok((InputChannel::AdbInputFallback, None, "explicit_adb".to_owned()))
            }
            TouchTransport::ScrcpyTouch => {
                let Some(ctrl) = self.scrcpy_control.as_ref() else {
                    return Err(AndroidError::Transport(
                        "explicit scrcpy_touch requested but scrcpy control channel is unavailable"
                            .to_owned(),
                    ));
                };
                if ctrl.is_closed() {
                    return Err(AndroidError::Transport(
                        "explicit scrcpy_touch requested but scrcpy control channel is closed"
                            .to_owned(),
                    ));
                }
                if ctrl.is_inject_events_blocked() {
                    return Err(AndroidError::InjectEventsBlocked {
                        target_id: format!("phone:{}", self.serial),
                        reason: "explicit scrcpy_touch blocked by INJECT_EVENTS".to_owned(),
                    });
                }
                Ok((InputChannel::ScrcpyV4, None, "explicit_scrcpy_touch".to_owned()))
            }
            TouchTransport::UhidTouch => {
                if required_contacts > 1 {
                    return Err(AndroidError::InvalidArguments(
                        "UHID virtual touch currently supports single-contact gestures only"
                            .to_owned(),
                    ));
                }
                let Some(ctrl) = self.scrcpy_control.as_ref() else {
                    return Err(AndroidError::Transport(
                        "explicit uhid_touch requested but scrcpy control channel is unavailable"
                            .to_owned(),
                    ));
                };
                if ctrl.is_closed() {
                    return Err(AndroidError::Transport(
                        "explicit uhid_touch requested but scrcpy control channel is closed"
                            .to_owned(),
                    ));
                }
                let desc = match ctrl.uhid_state() {
                    UhidState::Mapped { descriptor, .. } => descriptor,
                    other => {
                        return Err(AndroidError::Protocol(format!(
                            "explicit uhid_touch requires confirmed kernel/display UhidState::Mapped, found {other:?}"
                        )));
                    }
                };
                Ok((
                    InputChannel::UhidTouch,
                    Some(desc),
                    format!("explicit_uhid_touch({desc:?})"),
                ))
            }
            TouchTransport::Auto => {
                let Some(ctrl) = self.scrcpy_control.as_ref() else {
                    return Ok((
                        InputChannel::AdbInputFallback,
                        None,
                        "auto_fallback_no_scrcpy".to_owned(),
                    ));
                };
                if ctrl.is_closed() {
                    return Ok((
                        InputChannel::AdbInputFallback,
                        None,
                        "auto_fallback_scrcpy_closed".to_owned(),
                    ));
                }
                if ctrl.is_inject_events_blocked() {
                    return Ok((
                        InputChannel::AdbInputFallback,
                        None,
                        "auto_fallback_inject_events_blocked".to_owned(),
                    ));
                }
                if in_bottom && required_contacts <= 1 {
                    return Ok((
                        InputChannel::AdbInputFallback,
                        None,
                        "auto_bottom_edge_compat".to_owned(),
                    ));
                }
                if let Some(cap) = self.uhid_capability()
                    && cap.can_auto_promote(
                        &self.device_key,
                        &self.android_build,
                        &self.server_sha256,
                        geom.display_id,
                        geom.rotation_deg,
                        required_contacts,
                    )
                    && matches!(
                        ctrl.uhid_state(),
                        UhidState::Mapped { descriptor, display_id, .. }
                            if descriptor == cap.descriptor_version && display_id == geom.display_id
                    )
                {
                    return Ok((
                        InputChannel::UhidTouch,
                        Some(cap.descriptor_version),
                        format!("auto_promoted_uhid({:?})", cap.descriptor_version),
                    ));
                }
                Ok((
                    InputChannel::ScrcpyV4,
                    None,
                    "auto_default_scrcpy_touch".to_owned(),
                ))
            }
        }
    }

    fn send_uhid_keyframe(
        ctrl: &ScrcpyControlHandle,
        descriptor: UhidDescriptorVersion,
        geom: &DisplayGeometry,
        pt: &GestureKeyframe,
        tip_down: bool,
    ) -> Result<(), AndroidError> {
        let (tx, ty) = map_logical_to_uhid_natural(
            pt.x,
            pt.y,
            geom.device_width,
            geom.device_height,
            geom.rotation_deg,
        );
        match descriptor {
            UhidDescriptorVersion::Baseline8B => ctrl.send_uhid_touch_8b(tip_down, 0, tx, ty),
            UhidDescriptorVersion::Extended14B => {
                let p = if tip_down {
                    q16_to_uhid_pressure(pt.pressure_q16)
                } else {
                    0
                };
                let (w, h) = pt.contact_extent.map_or((0, 0), |e| (e.width, e.height));
                ctrl.send_uhid_touch_14b(tip_down, 0, tx, ty, p, w, h)
            }
        }
    }

    /// Begins a streamed pointer gesture (e.g. live preview drag) and locks its channel
    /// atomically at `DOWN`. Subsequent `pointer_move` / `pointer_up` calls NEVER switch channels.
    pub fn pointer_down(
        &self,
        pointer_slot: u8,
        x: i32,
        y: i32,
        screen_width: u32,
        screen_height: u32,
        force_adb: bool,
    ) -> Result<InputChannel, AndroidError> {
        let geom = self.resolve_geometry(screen_width, screen_height);

        if pointer_slot > 0 {
            if force_adb {
                return Err(AndroidError::InjectEventsBlocked {
                    target_id: format!("phone:{}", self.serial),
                    reason: "multi-touch pointer_slot > 0 cannot use force_adb fallback"
                        .to_owned(),
                });
            }
            {
                let active = self
                    .active_gestures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if active
                    .values()
                    .any(|g| matches!(g, LockedPointerGesture::AdbBuffered(_)))
                {
                    return Err(AndroidError::InjectEventsBlocked {
                        target_id: format!("phone:{}", self.serial),
                        reason: "multi-touch rejected: primary gesture is locked to ADB fallback (cannot split multi-touch across ADB + scrcpy)"
                            .to_owned(),
                    });
                }
            }
            let Some(ctrl) = self.scrcpy_control.as_ref() else {
                return Err(AndroidError::InjectEventsBlocked {
                    target_id: format!("phone:{}", self.serial),
                    reason: "multi-touch pointer_slot > 0 requires scrcpy v4 control channel"
                        .to_owned(),
                });
            };
            if ctrl.is_inject_events_blocked() {
                return Err(AndroidError::InjectEventsBlocked {
                    target_id: format!("phone:{}", self.serial),
                    reason: "multi-touch cannot fall back to ADB when INJECT_EVENTS is blocked"
                        .to_owned(),
                });
            }
            let (vx, vy, vw, vh) = geom.map_device_to_video(x, y);
            ctrl.send_touch(TouchAction::Down, pointer_slot, vx, vy, vw, vh, 1)?;
            self.active_gestures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(pointer_slot, LockedPointerGesture::Scrcpy { geom });
            return Ok(InputChannel::ScrcpyV4);
        }

        let other_scrcpy_active = {
            let active = self
                .active_gestures
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            active.iter().any(|(&slot, g)| {
                slot != pointer_slot && matches!(g, LockedPointerGesture::Scrcpy { .. })
            })
        };

        let (channel, uhid_desc) = if other_scrcpy_active {
            if force_adb {
                return Err(AndroidError::InjectEventsBlocked {
                    target_id: format!("phone:{}", self.serial),
                    reason: "cannot use force_adb while another scrcpy pointer slot is active (single-channel multi-touch invariant)"
                        .to_owned(),
                });
            }
            let Some(ctrl) = self.scrcpy_control.as_ref() else {
                return Err(AndroidError::InjectEventsBlocked {
                    target_id: format!("phone:{}", self.serial),
                    reason: "cannot fall back to ADB while another scrcpy pointer slot is active"
                        .to_owned(),
                });
            };
            if ctrl.is_inject_events_blocked() || ctrl.is_closed() {
                return Err(AndroidError::InjectEventsBlocked {
                    target_id: format!("phone:{}", self.serial),
                    reason: "scrcpy control unavailable while another pointer slot is active; refusing mixed ADB/scrcpy multi-touch"
                        .to_owned(),
                });
            }
            (InputChannel::ScrcpyV4, None)
        } else {
            let requested = if force_adb {
                TouchTransport::Adb
            } else {
                self.human_config().transport
            };
            let (ch, desc, _) =
                self.select_channel_before_down_for_transport(requested, &[y], &geom, 1)?;
            (ch, desc)
        };

        match channel {
            InputChannel::ScrcpyV4 => {
                let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
                    AndroidError::Transport("scrcpy control unavailable".to_owned())
                })?;
                let (vx, vy, vw, vh) = geom.map_device_to_video(x, y);
                ctrl.send_touch(TouchAction::Down, pointer_slot, vx, vy, vw, vh, 1)?;
                self.active_gestures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(pointer_slot, LockedPointerGesture::Scrcpy { geom });
            }
            InputChannel::UhidTouch => {
                let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
                    AndroidError::Transport("scrcpy control unavailable for UHID".to_owned())
                })?;
                let descriptor = uhid_desc.unwrap_or(UhidDescriptorVersion::Baseline8B);
                let kf = GestureKeyframe {
                    x,
                    y,
                    time_ms: 0,
                    phase: GesturePhase::Down,
                    pressure_q16: u16::MAX,
                    contact_extent: None,
                };
                Self::send_uhid_keyframe(ctrl, descriptor, &geom, &kf, true)?;
                self.active_gestures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        pointer_slot,
                        LockedPointerGesture::Uhid { geom, descriptor },
                    );
            }
            InputChannel::AdbInputFallback => {
                self.active_gestures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        pointer_slot,
                        LockedPointerGesture::AdbBuffered(BufferedAdbGesture {
                            start_x: x,
                            start_y: y,
                            last_x: x,
                            last_y: y,
                            geometry_rev: geom.geometry_rev,
                            started_at: Instant::now(),
                        }),
                    );
            }
        }
        Ok(channel)
    }

    /// Continues a locked pointer gesture strictly on the channel chosen at `DOWN`.
    pub fn pointer_move(
        &self,
        pointer_slot: u8,
        x: i32,
        y: i32,
    ) -> Result<InputChannel, AndroidError> {
        let mut guard = self
            .active_gestures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(gesture) = guard.get_mut(&pointer_slot) else {
            return Err(AndroidError::InvalidArguments(format!(
                "pointer_move on slot {pointer_slot} without an active pointer_down"
            )));
        };
        match gesture {
            LockedPointerGesture::Scrcpy { geom } => {
                let locked_geom = *geom;
                let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
                    AndroidError::Transport("scrcpy control unavailable".to_owned())
                })?;
                let live_geom = ctrl.video_geometry();
                if locked_geom.geometry_rev > 0 && live_geom.geometry_rev != locked_geom.geometry_rev
                {
                    let (rx, ry, rw, rh) = if live_geom.width > 0 && live_geom.height > 0 {
                        let (vx, vy, _, _) = locked_geom.map_device_to_video(x, y);
                        (
                            vx.clamp(0, live_geom.width.saturating_sub(1) as i32),
                            vy.clamp(0, live_geom.height.saturating_sub(1) as i32),
                            live_geom.width,
                            live_geom.height,
                        )
                    } else {
                        locked_geom.map_device_to_video(x, y)
                    };
                    match ctrl.send_touch(TouchAction::Up, pointer_slot, rx, ry, rw, rh, 0) {
                        Ok(()) => {
                            guard.remove(&pointer_slot);
                            drop(guard);
                            return Err(AndroidError::Protocol(format!(
                                "display geometry revision changed ({} -> {}) during active pointer_move; release queued for slot {pointer_slot}",
                                locked_geom.geometry_rev, live_geom.geometry_rev
                            )));
                        }
                        Err(send_err) => {
                            drop(guard);
                            return Err(AndroidError::Transport(format!(
                                "display geometry revision changed ({} -> {}) during active pointer_move, and release delivery for slot {pointer_slot} is unknown: {send_err}",
                                locked_geom.geometry_rev, live_geom.geometry_rev
                            )));
                        }
                    }
                }
                drop(guard);
                let (vx, vy, vw, vh) = locked_geom.map_device_to_video(x, y);
                ctrl.send_touch(TouchAction::Move, pointer_slot, vx, vy, vw, vh, 1)?;
                Ok(InputChannel::ScrcpyV4)
            }
            LockedPointerGesture::Uhid { geom, descriptor } => {
                let locked_geom = *geom;
                let desc = *descriptor;
                let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
                    AndroidError::Transport("scrcpy control unavailable for UHID".to_owned())
                })?;
                let live_geom = ctrl.video_geometry();
                if locked_geom.geometry_rev > 0 && live_geom.geometry_rev != locked_geom.geometry_rev
                {
                    let up_kf = GestureKeyframe {
                        x,
                        y,
                        time_ms: 0,
                        phase: GesturePhase::Up,
                        pressure_q16: 0,
                        contact_extent: None,
                    };
                    let _ = Self::send_uhid_keyframe(ctrl, desc, &locked_geom, &up_kf, false);
                    guard.remove(&pointer_slot);
                    return Err(AndroidError::Protocol(format!(
                        "display geometry revision changed ({} -> {}) during UHID pointer_move; released contact",
                        locked_geom.geometry_rev, live_geom.geometry_rev
                    )));
                }
                drop(guard);
                let move_kf = GestureKeyframe {
                    x,
                    y,
                    time_ms: 0,
                    phase: GesturePhase::Move,
                    pressure_q16: u16::MAX,
                    contact_extent: None,
                };
                Self::send_uhid_keyframe(ctrl, desc, &locked_geom, &move_kf, true)?;
                Ok(InputChannel::UhidTouch)
            }
            LockedPointerGesture::AdbBuffered(buf) => {
                let locked_rev = buf.geometry_rev;
                if locked_rev > 0
                    && let Some(ctrl) = self.scrcpy_control.as_ref()
                {
                    let live_rev = ctrl.video_geometry().geometry_rev;
                    if live_rev != locked_rev {
                        guard.remove(&pointer_slot);
                        return Err(AndroidError::Protocol(format!(
                            "display geometry revision changed ({locked_rev} -> {live_rev}) during buffered ADB gesture; gesture discarded"
                        )));
                    }
                }
                buf.last_x = x;
                buf.last_y = y;
                Ok(InputChannel::AdbInputFallback)
            }
        }
    }

    /// Completes a locked pointer gesture strictly on the channel chosen at `DOWN`.
    pub async fn pointer_up(
        &self,
        pointer_slot: u8,
        x: i32,
        y: i32,
        cancel: CancellationToken,
    ) -> Result<InputChannel, AndroidError> {
        let gesture = self
            .active_gestures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&pointer_slot)
            .ok_or_else(|| {
                AndroidError::InvalidArguments(format!(
                    "pointer_up on slot {pointer_slot} without an active pointer_down"
                ))
            })?;
        match gesture {
            LockedPointerGesture::Scrcpy { geom } => {
                let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
                    AndroidError::Transport("scrcpy control unavailable".to_owned())
                })?;
                let live_geom = ctrl.video_geometry();
                let (vx, vy, vw, vh) = if geom.geometry_rev > 0
                    && live_geom.geometry_rev != geom.geometry_rev
                    && live_geom.width > 0
                    && live_geom.height > 0
                {
                    let (mapped_x, mapped_y, _, _) = geom.map_device_to_video(x, y);
                    (
                        mapped_x.clamp(0, live_geom.width.saturating_sub(1) as i32),
                        mapped_y.clamp(0, live_geom.height.saturating_sub(1) as i32),
                        live_geom.width,
                        live_geom.height,
                    )
                } else {
                    geom.map_device_to_video(x, y)
                };
                ctrl.send_touch(TouchAction::Up, pointer_slot, vx, vy, vw, vh, 0)?;
                Ok(InputChannel::ScrcpyV4)
            }
            LockedPointerGesture::Uhid { geom, descriptor } => {
                let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
                    AndroidError::Transport("scrcpy control unavailable for UHID".to_owned())
                })?;
                let up_kf = GestureKeyframe {
                    x,
                    y,
                    time_ms: 0,
                    phase: GesturePhase::Up,
                    pressure_q16: 0,
                    contact_extent: None,
                };
                Self::send_uhid_keyframe(ctrl, descriptor, &geom, &up_kf, false)?;
                Ok(InputChannel::UhidTouch)
            }
            LockedPointerGesture::AdbBuffered(buf) => {
                if cancel.is_cancelled() {
                    return Err(AndroidError::Cancelled {
                        operation: "pointer_up".to_owned(),
                    });
                }
                if buf.geometry_rev > 0
                    && let Some(ctrl) = self.scrcpy_control.as_ref()
                {
                    let live_rev = ctrl.video_geometry().geometry_rev;
                    if live_rev != buf.geometry_rev {
                        return Err(AndroidError::Protocol(format!(
                            "display geometry revision changed ({} -> {}) before ADB pointer_up; buffered gesture discarded without dispatching tap/swipe",
                            buf.geometry_rev, live_rev
                        )));
                    }
                }
                let dist = ((x - buf.start_x) as f64).hypot((y - buf.start_y) as f64);
                let elapsed_ms = buf.started_at.elapsed().as_millis() as u32;
                if dist >= 12.0 {
                    let dur = elapsed_ms.clamp(90, 5_000);
                    self.adb
                        .input_swipe(
                            &self.serial,
                            buf.start_x.max(0) as u32,
                            buf.start_y.max(0) as u32,
                            x.max(0) as u32,
                            y.max(0) as u32,
                            dur,
                            cancel,
                        )
                        .await?;
                } else if elapsed_ms >= 250 {
                    self.adb
                        .input_swipe(
                            &self.serial,
                            buf.start_x.max(0) as u32,
                            buf.start_y.max(0) as u32,
                            buf.start_x.max(0) as u32,
                            buf.start_y.max(0) as u32,
                            elapsed_ms,
                            cancel,
                        )
                        .await?;
                } else {
                    self.adb
                        .input_tap(&self.serial, x.max(0) as u32, y.max(0) as u32, cancel)
                        .await?;
                }
                Ok(InputChannel::AdbInputFallback)
            }
        }
    }

    /// Sends a scroll wheel event mapped from physical `device_size` coordinates to scrcpy `video_size`.
    #[allow(clippy::too_many_arguments)]
    pub fn scroll(
        &self,
        x: i32,
        y: i32,
        screen_width: u32,
        screen_height: u32,
        h_scroll: f64,
        v_scroll: f64,
        cancel: &CancellationToken,
    ) -> Result<(), AndroidError> {
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "scroll".to_owned(),
            });
        }
        let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
            AndroidError::Transport("scrcpy control unavailable for scroll".to_owned())
        })?;
        let geom = self.resolve_geometry(screen_width, screen_height);
        let (vx, vy, vw, vh) = geom.map_device_to_video(x, y);
        ctrl.send_scroll(vx, vy, vw, vh, h_scroll, v_scroll, 0)
    }

    /// Plays a keyframe sequence strictly on one pre-locked channel using absolute-clock
    /// `tokio::time::sleep_until` scheduling (zero drift accumulation, zero mid-gesture rerouting).
    async fn play_keyframes_on_channel(
        &self,
        op_name: &str,
        channel: InputChannel,
        uhid_desc: Option<UhidDescriptorVersion>,
        geom: &DisplayGeometry,
        points: &[GestureKeyframe],
        cancel: CancellationToken,
    ) -> Result<(u64, GesturePhase), AndroidError> {
        let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
            AndroidError::Transport("scrcpy control unavailable".to_owned())
        })?;
        let started_wall = Instant::now();
        let start_tick = tokio::time::Instant::now();
        let mut last_phase = GesturePhase::Down;

        for (idx, pt) in points.iter().enumerate() {
            if idx > 0 && pt.time_ms > 0 {
                let target_tick = start_tick + Duration::from_millis(u64::from(pt.time_ms));
                if target_tick > tokio::time::Instant::now() {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let _ = ctrl.release_all_and_flush(Duration::from_millis(200)).await;
                            return Err(AndroidError::Cancelled { operation: op_name.to_owned() });
                        }
                        _ = tokio::time::sleep_until(target_tick) => {}
                    }
                }
            }
            if cancel.is_cancelled() {
                if idx > 0 {
                    let _ = ctrl.release_all_and_flush(Duration::from_millis(200)).await;
                }
                return Err(AndroidError::Cancelled {
                    operation: op_name.to_owned(),
                });
            }

            let action = match pt.phase {
                GesturePhase::Down => TouchAction::Down,
                GesturePhase::Move => TouchAction::Move,
                GesturePhase::Up => TouchAction::Up,
            };

            match channel {
                InputChannel::ScrcpyV4 => {
                    let (vx, vy, vw, vh) = geom.map_device_to_video(pt.x, pt.y);
                    let buttons = if action == TouchAction::Up { 0 } else { 1 };
                    ctrl.send_touch_with_pressure(
                        action,
                        0,
                        vx,
                        vy,
                        vw,
                        vh,
                        pt.pressure_q16,
                        buttons,
                    )?;
                }
                InputChannel::UhidTouch => {
                    let desc = uhid_desc.unwrap_or(UhidDescriptorVersion::Baseline8B);
                    let tip_down = action != TouchAction::Up;
                    Self::send_uhid_keyframe(ctrl, desc, geom, pt, tip_down)?;
                }
                InputChannel::AdbInputFallback => {
                    unreachable!("play_keyframes_on_channel only runs for scrcpy/UHID channels")
                }
            }
            last_phase = pt.phase;
        }

        Ok((started_wall.elapsed().as_millis() as u64, last_phase))
    }

    /// Executes a tap using named [`TapOptions`] (preferred API).
    pub async fn tap_with_options(
        &self,
        x: i32,
        y: i32,
        screen_width: u32,
        screen_height: u32,
        options: TapOptions,
        cancel: CancellationToken,
    ) -> Result<GestureReceipt, AndroidError> {
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "tap".to_owned(),
            });
        }
        let geom = self
            .resolve_geometry(screen_width, screen_height)
            .with_display_and_rotation(self.display_id, options.rotation_deg);
        let mut cfg = self.human_config();
        if let Some(p) = options.profile {
            cfg.profile = p;
            cfg.raw = p == HumanizeProfile::Raw;
        }
        let requested_transport = options.transport.unwrap_or(cfg.transport);

        let (tx, ty) = if let Some(bounds) = options.bounds {
            let mut rng = self.rng.lock().unwrap_or_else(|e| e.into_inner());
            sample_point_in_box(bounds, &cfg, &mut rng)
        } else {
            (x, y)
        };

        let plan = {
            let mut rng = self.rng.lock().unwrap_or_else(|e| e.into_inner());
            build_human_tap_keyframes(
                tx,
                ty,
                geom.device_width,
                geom.device_height,
                options.hold_ms,
                &cfg,
                &mut rng,
            )
        };
        let p0 = plan.points[0];
        let p_end = *plan.points.last().unwrap_or(&p0);
        let (channel, uhid_desc, reason) = self.select_channel_before_down_for_transport(
            requested_transport,
            &[p0.y, p_end.y],
            &geom,
            1,
        )?;

        let (elapsed_ms, last_sent_phase) = match channel {
            InputChannel::AdbInputFallback => {
                let started = Instant::now();
                if plan.raw && plan.hold_ms == 0 {
                    self.adb
                        .input_tap(&self.serial, p0.x.max(0) as u32, p0.y.max(0) as u32, cancel)
                        .await?;
                } else {
                    self.adb
                        .input_swipe(
                            &self.serial,
                            p0.x.max(0) as u32,
                            p0.y.max(0) as u32,
                            p_end.x.max(0) as u32,
                            p_end.y.max(0) as u32,
                            plan.hold_ms.max(50),
                            cancel,
                        )
                        .await?;
                }
                (started.elapsed().as_millis() as u64, GesturePhase::Up)
            }
            InputChannel::ScrcpyV4 | InputChannel::UhidTouch => {
                self.play_keyframes_on_channel("tap", channel, uhid_desc, &geom, &plan.points, cancel)
                    .await?
            }
        };

        Ok(GestureReceipt {
            channel,
            start_x: p0.x,
            start_y: p0.y,
            end_x: p_end.x,
            end_y: p_end.y,
            duration_ms: plan.hold_ms,
            raw: plan.raw,
            requested_transport,
            actual_transport: channel.as_transport(),
            reason,
            session_epoch: self.session_epoch,
            geometry_rev: geom.geometry_rev,
            planned_ms: plan.hold_ms,
            elapsed_ms,
            last_sent_phase,
        })
    }

    /// Executes a complete tap (compatibility wrapper delegating to [`Self::tap_with_options`]).
    #[allow(clippy::too_many_arguments)]
    pub async fn tap(
        &self,
        x: i32,
        y: i32,
        screen_width: u32,
        screen_height: u32,
        raw_override: Option<bool>,
        force_adb: bool,
        cancel: CancellationToken,
    ) -> Result<GestureReceipt, AndroidError> {
        let profile = raw_override.map(|r| {
            if r {
                HumanizeProfile::Raw
            } else {
                HumanizeProfile::Balanced
            }
        });
        let transport = if force_adb {
            Some(TouchTransport::Adb)
        } else {
            None
        };
        self.tap_with_options(
            x,
            y,
            screen_width,
            screen_height,
            TapOptions {
                profile,
                transport,
                hold_ms: None,
                bounds: None,
                rotation_deg: 0,
            },
            cancel,
        )
        .await
    }

    /// Executes a true long press using named [`LongPressOptions`].
    pub async fn long_press_with_options(
        &self,
        x: i32,
        y: i32,
        screen_width: u32,
        screen_height: u32,
        duration_ms: u32,
        options: LongPressOptions,
        cancel: CancellationToken,
    ) -> Result<GestureReceipt, AndroidError> {
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "long_press".to_owned(),
            });
        }
        let geom = self
            .resolve_geometry(screen_width, screen_height)
            .with_display_and_rotation(self.display_id, options.rotation_deg);
        let px = x.clamp(0, (geom.device_width as i32).saturating_sub(1));
        let py = y.clamp(0, (geom.device_height as i32).saturating_sub(1));
        let hold_ms = duration_ms.max(1);
        let cfg = self.human_config();
        let requested_transport = options.transport.unwrap_or(cfg.transport);
        let (channel, uhid_desc, reason) = self.select_channel_before_down_for_transport(
            requested_transport,
            &[py],
            &geom,
            1,
        )?;
        let is_raw = options
            .profile
            .unwrap_or_else(|| cfg.effective_profile())
            == HumanizeProfile::Raw;
        let base_p = if is_raw {
            u16::MAX
        } else {
            pressure_to_q16(cfg.base_pressure.clamp(0.05, 1.0)).max(1)
        };
        let points = vec![
            GestureKeyframe {
                x: px,
                y: py,
                time_ms: 0,
                phase: GesturePhase::Down,
                pressure_q16: base_p,
                contact_extent: None,
            },
            GestureKeyframe {
                x: px,
                y: py,
                time_ms: hold_ms,
                phase: GesturePhase::Up,
                pressure_q16: 0,
                contact_extent: None,
            },
        ];

        let (elapsed_ms, last_sent_phase) = match channel {
            InputChannel::AdbInputFallback => {
                let started = Instant::now();
                self.adb
                    .input_swipe(
                        &self.serial,
                        px as u32,
                        py as u32,
                        px as u32,
                        py as u32,
                        hold_ms,
                        cancel,
                    )
                    .await?;
                (started.elapsed().as_millis() as u64, GesturePhase::Up)
            }
            InputChannel::ScrcpyV4 | InputChannel::UhidTouch => {
                self.play_keyframes_on_channel(
                    "long_press",
                    channel,
                    uhid_desc,
                    &geom,
                    &points,
                    cancel,
                )
                .await?
            }
        };

        Ok(GestureReceipt {
            channel,
            start_x: px,
            start_y: py,
            end_x: px,
            end_y: py,
            duration_ms: hold_ms,
            raw: true,
            requested_transport,
            actual_transport: channel.as_transport(),
            reason,
            session_epoch: self.session_epoch,
            geometry_rev: geom.geometry_rev,
            planned_ms: hold_ms,
            elapsed_ms,
            last_sent_phase,
        })
    }

    /// Executes a true long press held for `duration_ms` (compatibility wrapper).
    #[allow(clippy::too_many_arguments)]
    pub async fn long_press(
        &self,
        x: i32,
        y: i32,
        screen_width: u32,
        screen_height: u32,
        duration_ms: u32,
        force_adb: bool,
        cancel: CancellationToken,
    ) -> Result<GestureReceipt, AndroidError> {
        self.long_press_with_options(
            x,
            y,
            screen_width,
            screen_height,
            duration_ms,
            LongPressOptions {
                profile: None,
                transport: force_adb.then_some(TouchTransport::Adb),
                rotation_deg: 0,
            },
            cancel,
        )
        .await
    }

    /// Taps a bounding box inside its safe Gaussian core (or exact center when `raw = true`).
    pub async fn tap_box(
        &self,
        bounds: TouchBox,
        screen_width: u32,
        screen_height: u32,
        raw_override: Option<bool>,
        force_adb: bool,
        cancel: CancellationToken,
    ) -> Result<GestureReceipt, AndroidError> {
        let profile = raw_override.map(|r| {
            if r {
                HumanizeProfile::Raw
            } else {
                HumanizeProfile::Balanced
            }
        });
        self.tap_with_options(
            bounds.x,
            bounds.y,
            screen_width,
            screen_height,
            TapOptions {
                profile,
                transport: force_adb.then_some(TouchTransport::Adb),
                hold_ms: None,
                bounds: Some(bounds),
                rotation_deg: 0,
            },
            cancel,
        )
        .await
    }

    /// Executes a swipe/scroll/drag using named [`SwipeOptions`] and absolute-clock `sleep_until`.
    #[allow(clippy::too_many_arguments)]
    pub async fn swipe_with_options(
        &self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        screen_width: u32,
        screen_height: u32,
        options: SwipeOptions,
        cancel: CancellationToken,
    ) -> Result<GestureReceipt, AndroidError> {
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "swipe".to_owned(),
            });
        }
        let geom = self
            .resolve_geometry(screen_width, screen_height)
            .with_display_and_rotation(self.display_id, options.rotation_deg);
        let mut cfg = self.human_config();
        if let Some(p) = options.profile {
            cfg.profile = p;
            cfg.raw = p == HumanizeProfile::Raw;
        }
        let requested_transport = options.transport.unwrap_or(cfg.transport);

        let plan = {
            let mut rng = self.rng.lock().unwrap_or_else(|e| e.into_inner());
            build_swipe_keyframes_with_kind(
                x1,
                y1,
                x2,
                y2,
                geom.device_width,
                geom.device_height,
                options.duration_ms,
                options.kind,
                &cfg,
                &mut rng,
            )
        };
        let (channel, uhid_desc, reason) = self.select_channel_before_down_for_transport(
            requested_transport,
            &[plan.y1, plan.y2],
            &geom,
            1,
        )?;

        let (elapsed_ms, last_sent_phase) = match channel {
            InputChannel::AdbInputFallback => {
                let started = Instant::now();
                self.adb
                    .input_swipe(
                        &self.serial,
                        plan.x1.max(0) as u32,
                        plan.y1.max(0) as u32,
                        plan.x2.max(0) as u32,
                        plan.y2.max(0) as u32,
                        plan.duration_ms,
                        cancel,
                    )
                    .await?;
                (started.elapsed().as_millis() as u64, GesturePhase::Up)
            }
            InputChannel::ScrcpyV4 | InputChannel::UhidTouch => {
                self.play_keyframes_on_channel(
                    "swipe",
                    channel,
                    uhid_desc,
                    &geom,
                    &plan.points,
                    cancel,
                )
                .await?
            }
        };

        Ok(GestureReceipt {
            channel,
            start_x: plan.x1,
            start_y: plan.y1,
            end_x: plan.x2,
            end_y: plan.y2,
            duration_ms: plan.duration_ms,
            raw: plan.raw,
            requested_transport,
            actual_transport: channel.as_transport(),
            reason,
            session_epoch: self.session_epoch,
            geometry_rev: geom.geometry_rev,
            planned_ms: plan.duration_ms,
            elapsed_ms,
            last_sent_phase,
        })
    }

    /// Executes a complete swipe locked to ONE channel before `DOWN` (compatibility wrapper).
    #[allow(clippy::too_many_arguments)]
    pub async fn swipe(
        &self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        screen_width: u32,
        screen_height: u32,
        duration_ms: Option<u32>,
        raw_override: Option<bool>,
        force_adb: bool,
        cancel: CancellationToken,
    ) -> Result<GestureReceipt, AndroidError> {
        let profile = raw_override.map(|r| {
            if r {
                HumanizeProfile::Raw
            } else {
                HumanizeProfile::Balanced
            }
        });
        self.swipe_with_options(
            x1,
            y1,
            x2,
            y2,
            screen_width,
            screen_height,
            SwipeOptions {
                kind: SwipeKind::Read,
                profile,
                transport: force_adb.then_some(TouchTransport::Adb),
                duration_ms,
                rotation_deg: 0,
            },
            cancel,
        )
        .await
    }

    /// Inputs ASCII or Chinese/Unicode text (L3).
    ///
    /// - Strict printable ASCII (`0x20..=0x7E`, excluding `\r/\n/\t`) over scrcpy uses chunked
    ///   `inject_text_flushed` so mid-stream disconnect after chunk 1 NEVER replays over ADB.
    /// - Non-ASCII / newlines / tabs / `force_paste` uses `SET_CLIPBOARD(seq, paste=true)`
    ///   serialized per device session, with optional `ClipboardRestorePolicy::IfUnchanged`
    ///   snapshot + safe conditional restoration (never overwriting user edits or unconfirmed reads).
    pub async fn type_text(
        &self,
        text: &str,
        force_paste: bool,
        wait_ack_timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<TextInputReceipt, AndroidError> {
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "type_text".to_owned(),
            });
        }
        if text.is_empty() {
            return Err(AndroidError::InvalidArguments(
                "text must not be empty".to_owned(),
            ));
        }

        // Only restore temporary IME changes previously caused by this tool (zero ADB calls otherwise).
        if self.adb.has_pending_temporary_ime_change(&self.serial) {
            let _ = self
                .adb
                .ensure_clean_ime_if_tool_changed(&self.serial, cancel.clone())
                .await;
        }

        let is_ascii_printable = !force_paste && is_strict_printable_ascii(text);
        let cfg = self.human_config();

        if let Some(ctrl) = self.scrcpy_control.as_ref() {
            if is_ascii_printable {
                match ctrl
                    .inject_text_flushed_cancellable(text, Duration::from_secs(2), cancel.clone())
                    .await
                {
                    Ok(_) => {
                        return Ok(TextInputReceipt {
                            ok: true,
                            acked: false,
                            channel: TextInputChannel::ScrcpyInjectText,
                            sequence: None,
                            needs_visual_verification: true,
                            restore: ClipboardRestoreOutcome::NotApplicable,
                            previous_clipboard: None,
                        });
                    }
                    Err(inject_err) => {
                        // CE1: NEVER replay full string over ADB once >=1 chunk was dispatched!
                        if inject_err.any_dispatched
                            || !matches!(inject_err.error, AndroidError::Transport(_))
                            || text.contains("%s")
                        {
                            return Err(inject_err.error);
                        }
                        // Zero packets dispatched on closed scrcpy: fall through to lossless ADB ASCII below.
                    }
                }
            } else {
                let clip_lock = ctrl.clipboard_op_lock();
                let _clip_guard = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Err(AndroidError::Cancelled {
                            operation: "type_text".to_owned(),
                        });
                    }
                    g = clip_lock.lock() => g,
                };

                let restore_policy = cfg.clipboard_restore;
                let get_timeout = Duration::from_millis(cfg.clipboard_get_timeout_ms.max(1));

                let snapshot = match restore_policy {
                    ClipboardRestorePolicy::Off => None,
                    ClipboardRestorePolicy::IfUnchanged => {
                        match ctrl.get_clipboard(get_timeout).await {
                            Ok(snap) => Some(snap),
                            Err(_) => Some(ClipboardSnapshot::Unavailable(
                                "clipboard_get_failed".to_owned(),
                            )),
                        }
                    }
                };

                let clip = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Err(AndroidError::Cancelled {
                            operation: "scrcpy_set_clipboard".to_owned(),
                        });
                    }
                    res = ctrl.set_clipboard(text, true, wait_ack_timeout) => res?,
                };

                // Decision §79-87 (A04): `AckClipboard` ONLY proves scrcpy server queued/handled
                // `SET_CLIPBOARD`; it is NEVER proof that the target app actually consumed the
                // clipboard. Never sleep 250 ms and overwrite the clipboard blindly! Report
                // `SkippedConsumptionUnknown` and hand `previous_clipboard` back so callers may
                // invoke `restore_clipboard_if_unchanged(..., consumption_verified: true, ...)`
                // ONLY after independent consumption evidence.
                let (restore, previous_clipboard) = match (restore_policy, snapshot) {
                    (ClipboardRestorePolicy::Off, _) => (ClipboardRestoreOutcome::Disabled, None),
                    (ClipboardRestorePolicy::IfUnchanged, None) => {
                        (ClipboardRestoreOutcome::SkippedNoSnapshot, None)
                    }
                    (
                        ClipboardRestorePolicy::IfUnchanged,
                        Some(ClipboardSnapshot::Unavailable(reason)),
                    ) => {
                        if reason == "clipboard_read_correlation_lost" {
                            (ClipboardRestoreOutcome::SkippedReadCorrelationLost, None)
                        } else {
                            (ClipboardRestoreOutcome::SkippedNoSnapshot, None)
                        }
                    }
                    (ClipboardRestorePolicy::IfUnchanged, Some(ClipboardSnapshot::TextOnly(old))) => {
                        if old == text {
                            (ClipboardRestoreOutcome::SkippedUnchanged, None)
                        } else {
                            (ClipboardRestoreOutcome::SkippedConsumptionUnknown, Some(old))
                        }
                    }
                };

                return Ok(TextInputReceipt {
                    ok: clip.ok,
                    acked: clip.acked,
                    channel: TextInputChannel::ScrcpyClipboardPaste,
                    sequence: Some(clip.sequence),
                    needs_visual_verification: true,
                    restore,
                    previous_clipboard,
                });
            }
        }

        // No live scrcpy control channel (or zero-dispatch ASCII fallback):
        // reject non-ASCII or literal `%s` (ADB input text space-escape ambiguity) before spawning ADB.
        if !is_strict_printable_ascii(text) || text.contains("%s") {
            return Err(AndroidError::UnsupportedUnicodeText(
                "text contains non-ASCII, control/newline, or ambiguous '%s' sequence that requires scrcpy clipboard paste"
                    .to_owned(),
            ));
        }

        self.adb.input_text(&self.serial, text, cancel).await?;
        Ok(TextInputReceipt {
            ok: true,
            acked: false,
            channel: TextInputChannel::AdbInputText,
            sequence: None,
            needs_visual_verification: true,
            restore: ClipboardRestoreOutcome::NotApplicable,
            previous_clipboard: None,
        })
    }

    /// Restores a previously snapshotted clipboard text ONLY when:
    /// 1. `consumption_verified == true` (independent receiver/visual confirmation that the target
    ///    app actually consumed the pasted text — never inferred from `AckClipboard` or sleep);
    /// 2. `cancel` has not fired and the control channel write epoch has not been revoked;
    /// 3. live `GET_CLIPBOARD` still matches `expected_pasted` (user/app did not write a third value);
    /// 4. post-write `GET_CLIPBOARD` readback confirms `original_text` is actually present.
    pub async fn restore_clipboard_if_unchanged(
        &self,
        expected_pasted: &str,
        original_text: &str,
        consumption_verified: bool,
        wait_ack_timeout: Duration,
        cancel: CancellationToken,
    ) -> ClipboardRestoreOutcome {
        if !consumption_verified {
            return ClipboardRestoreOutcome::SkippedConsumptionUnknown;
        }
        if original_text == expected_pasted {
            return ClipboardRestoreOutcome::SkippedUnchanged;
        }
        let cfg = self.human_config();
        if cfg.clipboard_restore == ClipboardRestorePolicy::Off {
            return ClipboardRestoreOutcome::Disabled;
        }
        let Some(ctrl) = self.scrcpy_control.as_ref() else {
            return ClipboardRestoreOutcome::Failed("scrcpy_control_unavailable".to_owned());
        };
        if cancel.is_cancelled() {
            return ClipboardRestoreOutcome::SkippedConsumptionUnknown;
        }
        let clip_lock = ctrl.clipboard_op_lock();
        let _clip_guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return ClipboardRestoreOutcome::SkippedConsumptionUnknown,
            g = clip_lock.lock() => g,
        };
        let start_epoch = ctrl.current_write_epoch();
        let get_timeout = Duration::from_millis(cfg.clipboard_get_timeout_ms.max(1));
        let current_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return ClipboardRestoreOutcome::SkippedConsumptionUnknown,
            r = ctrl.get_clipboard(get_timeout) => r,
        };
        // Re-check cancellation and write-epoch AFTER awaiting GET_CLIPBOARD so a mid-wait
        // human takeover or lease revocation NEVER writes back over the clipboard.
        if cancel.is_cancelled() || ctrl.current_write_epoch() != start_epoch {
            return ClipboardRestoreOutcome::SkippedConsumptionUnknown;
        }
        match current_res {
            Ok(ClipboardSnapshot::TextOnly(current)) => {
                if current != expected_pasted {
                    return ClipboardRestoreOutcome::SkippedUserModified;
                }
                match ctrl.set_clipboard(original_text, false, wait_ack_timeout).await {
                    Ok(set_receipt) if !set_receipt.acked => {
                        ClipboardRestoreOutcome::Failed("restore_set_unacked".to_owned())
                    }
                    Ok(_) => match ctrl.get_clipboard(get_timeout).await {
                        Ok(ClipboardSnapshot::TextOnly(after)) if after == original_text => {
                            ClipboardRestoreOutcome::RestoredTextVerified
                        }
                        Ok(ClipboardSnapshot::TextOnly(_)) => {
                            ClipboardRestoreOutcome::Failed("restore_readback_mismatch".to_owned())
                        }
                        Ok(ClipboardSnapshot::Unavailable(r)) => ClipboardRestoreOutcome::Failed(r),
                        Err(e) => ClipboardRestoreOutcome::Failed(e.to_string()),
                    },
                    Err(e) => ClipboardRestoreOutcome::Failed(e.to_string()),
                }
            }
            Ok(ClipboardSnapshot::Unavailable(reason)) => {
                if reason == "clipboard_read_correlation_lost" {
                    ClipboardRestoreOutcome::SkippedReadCorrelationLost
                } else {
                    ClipboardRestoreOutcome::Failed(reason)
                }
            }
            Err(e) => ClipboardRestoreOutcome::Failed(e.to_string()),
        }
    }

    /// Releases ONLY held pointers/keys/UHID contacts owned by `only_epoch` (or all when `None`),
    /// avoiding releasing a newer owner's contacts during late cleanup.
    pub async fn release_all_for_epoch(&self, only_epoch: Option<u64>) -> ReleaseAllReceipt {
        if only_epoch.is_none() {
            self.active_gestures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        match self.scrcpy_control.as_ref() {
            Some(ctrl) => {
                ctrl.release_all_for_epoch(only_epoch, Duration::from_millis(300))
                    .await
            }
            None => ReleaseAllReceipt {
                released_pointer_slots: Vec::new(),
                released_keycodes: Vec::new(),
                delivered: true,
                unknown_delivery: false,
            },
        }
    }

    /// Clears all active gesture locks, sends UP for every active pointer slot, keycode,
    /// and UHID contact, and awaits real TCP write + flush confirmation on the scrcpy socket.
    pub async fn release_all(&self) -> ReleaseAllReceipt {
        self.active_gestures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        match self.scrcpy_control.as_ref() {
            Some(ctrl) => ctrl.release_all().await,
            None => ReleaseAllReceipt {
                released_pointer_slots: Vec::new(),
                released_keycodes: Vec::new(),
                delivered: true,
                unknown_delivery: false,
            },
        }
    }

    /// Clears all active gesture locks and flushes every held UP packet over TCP.
    pub async fn release_all_and_flush(&self, timeout: Duration) -> ReleaseAllReceipt {
        self.active_gestures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        match self.scrcpy_control.as_ref() {
            Some(ctrl) => ctrl.release_all_and_flush(timeout).await,
            None => ReleaseAllReceipt {
                released_pointer_slots: Vec::new(),
                released_keycodes: Vec::new(),
                delivered: true,
                unknown_delivery: false,
            },
        }
    }
}
