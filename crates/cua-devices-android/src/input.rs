//! Humanized Android touch engine, `raw` direct passthrough mode, HyperOS
//! bottom-edge single-channel gesture locking, multi-touch honesty, Chinese
//! clipboard ACK text input, and deterministic `release_all()`.
//!
//! Aligned with `kiki-phone/lib/human-input.mjs:16-198`,
//! `kiki-phone/lib/phone-run.mjs:223,346-441,518-554`, and
//! `kiki-phone/lib/scrcpy-stream.mjs:99-104,877,963-985,1809-1836`.

#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use std::collections::HashMap;
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use std::sync::Mutex;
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
use crate::scrcpy::protocol::TouchAction;
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
use crate::scrcpy::session::{ReleaseAllReceipt, ScrcpyControlHandle};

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
/// scrcpy video stream size (`video_size`, required by scrcpy v4 `PositionMapper.map`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayGeometry {
    pub device_width: u32,
    pub device_height: u32,
    pub video_width: u32,
    pub video_height: u32,
    pub geometry_rev: u64,
}

/// Resolves orientation-matched physical touch dimensions (`device_size`) given the base
/// `wm size` dimensions and the current scrcpy video frame dimensions
/// (`apps/rust-cua/src/surfaces/phone_stream.rs:536-553`).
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
        }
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

/// Bounding rectangle in screen pixels (`[x, y, width, height]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchBox {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// One timed keyframe in a touch trajectory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GestureKeyframe {
    pub x: i32,
    pub y: i32,
    pub time_ms: u32,
}

/// Planned tap gesture (2 keyframes: DOWN at `t=0`, micro-roll UP at `t=hold_ms`).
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
    pub points: Vec<GestureKeyframe>,
}

/// Cardinal swipe directions matching `human-input.mjs:150-190`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwipeDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Configurable humanized touch parameters (`raw: true` disables all jitter/offset/micro-roll).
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
    /// When `true`, outputs exact coordinates with zero synthetic jitter or dwell
    /// (mandatory for real-time human drags!).
    pub raw: bool,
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
        }
    }
}

impl HumanInputConfig {
    /// Direct raw passthrough config (zero random jitter/displacement).
    #[must_use]
    pub fn raw_passthrough() -> Self {
        Self {
            raw: true,
            ..Self::default()
        }
    }
}

/// Configurable HyperOS / Android bottom navigation-edge routing policy.
///
/// Default formula matches `scrcpy-stream.mjs:99-104`:
/// `margin = max(96, round(0.042 * screen_height))` -> `101 px` at `2400 px` height.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BottomEdgePolicy {
    pub enabled: bool,
    pub min_margin_px: u32,
    pub height_ratio: f64,
}

impl Default for BottomEdgePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            min_margin_px: 96,
            height_ratio: 0.042,
        }
    }
}

impl BottomEdgePolicy {
    /// Disables bottom-edge ADB routing completely.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            min_margin_px: 0,
            height_ratio: 0.0,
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

/// Truncated Gaussian sampling inside the safe core of `bounds` (`human-input.mjs:16-41`).
///
/// When `config.raw == true`, deterministically returns the exact center `(x + w/2, y + h/2)`.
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
    if config.raw {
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

/// Builds a 2-keyframe tap plan (`human-input.mjs:46-68`).
///
/// When `config.raw == true`, emits exact `(x, y)` with `hold_ms = hold_ms_override.unwrap_or(0)`
/// and zero micro-roll displacement.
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
    if config.raw {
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
                },
                GestureKeyframe {
                    x: px,
                    y: py,
                    time_ms: hold,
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

    let lo = config.tap_hold_min_ms.min(config.tap_hold_max_ms);
    let hi = config.tap_hold_min_ms.max(config.tap_hold_max_ms);
    let raw_hold = hold_ms_override
        .map(f64::from)
        .unwrap_or_else(|| (80.0_f64.ln() + rng.sample_gaussian(0.0, 0.19)).exp());
    let hold_ms = raw_hold.clamp(lo as f64, hi as f64).round() as u32;

    let dx = rng.sample_gaussian(0.0, 0.76).clamp(-1.0, 1.0).round() as i32;
    let dy = rng.sample_gaussian(0.0, 0.76).clamp(-1.0, 1.0).round() as i32;
    let x1 = (x0 + dx).clamp(min_x, max_x);
    let y1 = (y0 + dy).clamp(min_y, max_y);

    TapGesturePlan {
        x: x0,
        y: y0,
        hold_ms,
        raw: false,
        points: vec![
            GestureKeyframe {
                x: x0,
                y: y0,
                time_ms: 0,
            },
            GestureKeyframe {
                x: x1,
                y: y1,
                time_ms: hold_ms,
            },
        ],
    }
}

/// Builds a cubic-Bezier curved humanized swipe or an exact straight raw swipe (`human-input.mjs:75-148`).
#[must_use]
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
    let sw = screen_width.max(1) as i32;
    let sh = screen_height.max(1) as i32;

    if config.raw {
        let sx = x1.clamp(0, sw - 1);
        let sy = y1.clamp(0, sh - 1);
        let ex = x2.clamp(0, sw - 1);
        let ey = y2.clamp(0, sh - 1);
        let total_ms = duration_ms_override.unwrap_or(240);
        let steps = if total_ms == 0 {
            1usize
        } else {
            ((total_ms / 16) as usize).clamp(1, 240)
        };
        let mut points = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let t = i as f64 / steps as f64;
            points.push(GestureKeyframe {
                x: (sx as f64 + (ex - sx) as f64 * t).round() as i32,
                y: (sy as f64 + (ey - sy) as f64 * t).round() as i32,
                time_ms: ((total_ms as f64) * t).round() as u32,
            });
        }
        return SwipeGesturePlan {
            x1: sx,
            y1: sy,
            x2: ex,
            y2: ey,
            duration_ms: total_ms,
            raw: true,
            points,
        };
    }

    let margin_x = ((sw - 1) / 4).clamp(0, 8);
    let margin_y = ((sh - 1) / 4).clamp(0, 8);
    let clamp_x = |v: f64| -> i32 { v.round().clamp(margin_x as f64, (sw - 1 - margin_x).max(margin_x) as f64) as i32 };
    let clamp_y = |v: f64| -> i32 { v.round().clamp(margin_y as f64, (sh - 1 - margin_y).max(margin_y) as f64) as i32 };

    let jitter = config.swipe_jitter_px.max(0.0);
    let sx = clamp_x(x1 as f64 + rng.sample_gaussian(0.0, jitter * 0.45).clamp(-jitter, jitter));
    let sy = clamp_y(y1 as f64 + rng.sample_gaussian(0.0, jitter * 0.45).clamp(-jitter, jitter));
    let ex = clamp_x(x2 as f64 + rng.sample_gaussian(0.0, jitter * 0.45).clamp(-jitter, jitter));
    let ey = clamp_y(y2 as f64 + rng.sample_gaussian(0.0, jitter * 0.45).clamp(-jitter, jitter));

    let dx = (ex - sx) as f64;
    let dy = (ey - sy) as f64;
    let dist = dx.hypot(dy).max(1.0);
    let norm_dist = dist * (1080.0 / (sw as f64).max(320.0));
    let total_ms = duration_ms_override
        .map(f64::from)
        .unwrap_or_else(|| 240.0 + norm_dist * 0.16 + rng.sample_gaussian(0.0, 35.0))
        .clamp(180.0, 720.0)
        .round() as u32;
    let steps = ((total_ms as f64 / 48.0).round() as usize).clamp(6, 12);

    let tx = dx / dist;
    let ty = dy / dist;
    let nx = -dy / dist;
    let ny = dx / dist;
    let arch_sign = if rng.next_f64() < 0.5 { -1.0 } else { 1.0 };
    let arch = dist * (0.035 + rng.next_f64() * 0.045) * arch_sign;
    let k1 = 0.27 + rng.next_f64() * 0.12;
    let k2 = 0.62 + rng.next_f64() * 0.12;
    let a1 = 0.78 + rng.next_f64() * 0.18;
    let a2 = 0.96 + rng.next_f64() * 0.18;
    let p1x = sx as f64 + dx * k1 + nx * arch * a1;
    let p1y = sy as f64 + dy * k1 + ny * arch * a1;
    let p2x = sx as f64 + dx * k2 + nx * arch * a2;
    let p2y = sy as f64 + dy * k2 + ny * arch * a2;

    let skew_exp = 0.80 + rng.next_f64() * 0.16;
    let ease_in_out_cubic = |t: f64| -> f64 {
        if t < 0.5 {
            4.0 * t * t * t
        } else {
            1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
        }
    };

    let step_ms = total_ms as f64 / steps as f64;
    let min_gap = ((step_ms * 0.25).floor() as u32).clamp(1, 8);
    let mut points = Vec::with_capacity(steps + 1);
    points.push(GestureKeyframe {
        x: sx,
        y: sy,
        time_ms: 0,
    });

    let mut last_time = 0u32;
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let warped = t.powf(skew_exp);
        let u = if i == 1 {
            ease_in_out_cubic(warped).max(0.05)
        } else if i == steps {
            1.0
        } else {
            ease_in_out_cubic(warped)
        };
        let mu = 1.0 - u;
        let bx = mu.powi(3) * sx as f64
            + 3.0 * mu.powi(2) * u * p1x
            + 3.0 * mu * u.powi(2) * p2x
            + u.powi(3) * ex as f64;
        let by = mu.powi(3) * sy as f64
            + 3.0 * mu.powi(2) * u * p1y
            + 3.0 * mu * u.powi(2) * p2y
            + u.powi(3) * ey as f64;

        let env = if i == steps {
            0.0
        } else {
            (std::f64::consts::PI * t).sin()
        };
        let tremor_n = env * rng.sample_gaussian(0.0, 1.35).clamp(-3.5, 3.5);
        let tremor_t = env * rng.sample_gaussian(0.0, 0.75).clamp(-2.0, 2.0);

        let time_ms = if i == steps {
            total_ms
        } else {
            let min_next = last_time.saturating_add(min_gap);
            let max_next = total_ms
                .saturating_sub(((steps - i) as u32).saturating_mul(min_gap))
                .max(min_next);
            let jittered = i as f64 * step_ms
                + rng
                    .sample_gaussian(0.0, step_ms * 0.14)
                    .clamp(-step_ms * 0.28, step_ms * 0.28);
            (jittered.round() as u32).clamp(min_next, max_next)
        };
        last_time = time_ms;
        points.push(GestureKeyframe {
            x: clamp_x(bx + nx * tremor_n + tx * tremor_t),
            y: clamp_y(by + ny * tremor_n + ty * tremor_t),
            time_ms,
        });
    }

    SwipeGesturePlan {
        x1: sx,
        y1: sy,
        x2: ex,
        y2: ey,
        duration_ms: total_ms,
        raw: false,
        points,
    }
}

/// Resolves cardinal swipe direction into screen-pixel start/end coordinates (`human-input.mjs:150-190`).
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

/// Samples a human-like inter-action delay in milliseconds (`human-input.mjs:192-198`).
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
    AdbInputFallback,
}

/// Receipt returned by touch/swipe/long-press operations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GestureReceipt {
    pub channel: InputChannel,
    pub start_x: i32,
    pub start_y: i32,
    pub end_x: i32,
    pub end_y: i32,
    pub duration_ms: u32,
    pub raw: bool,
}

/// Text input delivery channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextInputChannel {
    ScrcpyInjectText,
    ScrcpyClipboardPaste,
    AdbInputText,
}

/// Receipt of text entry keeping wire delivery (`ok`) and clipboard ACK (`acked`) strictly separate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextInputReceipt {
    pub ok: bool,
    pub acked: bool,
    pub channel: TextInputChannel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    /// Text delivery never proves UI insertion on its own; callers should confirm visually.
    pub needs_visual_verification: bool,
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
    Scrcpy { geom: DisplayGeometry },
    AdbBuffered(BufferedAdbGesture),
}

/// Coordinates scrcpy v4 + ADB input with strict pre-DOWN single-channel locking,
/// dual physical/video coordinate mapping, HyperOS bottom-edge routing, humanized/raw touch,
/// true long-press, Chinese clipboard ACK, and deterministic `release_all()`.
#[cfg(all(feature = "adb", feature = "scrcpy-v4"))]
pub struct AndroidInputRouter {
    serial: String,
    adb: AndroidAdbClient,
    scrcpy_control: Option<ScrcpyControlHandle>,
    bottom_edge: BottomEdgePolicy,
    human_config: HumanInputConfig,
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
        Self {
            serial: serial.into(),
            adb,
            scrcpy_control,
            bottom_edge: BottomEdgePolicy::default(),
            human_config: HumanInputConfig::default(),
            rng: Mutex::new(TouchRng::from_entropy()),
            active_gestures: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn with_bottom_edge_policy(mut self, policy: BottomEdgePolicy) -> Self {
        self.bottom_edge = policy;
        self
    }

    #[must_use]
    pub fn with_human_config(mut self, config: HumanInputConfig) -> Self {
        self.human_config = config;
        self
    }

    #[must_use]
    pub fn with_rng(mut self, rng: TouchRng) -> Self {
        self.rng = Mutex::new(rng);
        self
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

    /// Selects the single channel for a gesture BEFORE sending `DOWN`, evaluating
    /// [`BottomEdgePolicy`] in physical `device_size` coordinates.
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
        let Some(ctrl) = self.scrcpy_control.as_ref() else {
            return InputChannel::AdbInputFallback;
        };
        if ctrl.is_inject_events_blocked() || ctrl.is_closed() {
            return InputChannel::AdbInputFallback;
        }
        if y_points
            .iter()
            .any(|&y| self.bottom_edge.is_in_bottom_edge(y, device_height))
        {
            return InputChannel::AdbInputFallback;
        }
        InputChannel::ScrcpyV4
    }

    /// Begins a streamed pointer gesture (e.g. live preview drag) and locks its channel
    /// atomically at `DOWN`. Subsequent `pointer_move` / `pointer_up` calls NEVER switch channels.
    ///
    /// Coordinates `(x, y)` and `(screen_width, screen_height)` are in physical `device_size`
    /// pixels and are automatically scaled to live scrcpy `video_size` on the scrcpy wire.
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

        // Multi-touch requires scrcpy for ALL active fingers; never silently degrade or split
        // secondary fingers onto scrcpy while a primary finger is locked to ADB fallback.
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

        // If any OTHER pointer slot is already active on scrcpy (e.g. slot 1 held while slot 0
        // re-enters near the bottom edge), keep the ENTIRE multi-touch gesture single-channel on
        // scrcpy v4 instead of splitting an ADB `input tap` out of the active multi-touch gesture.
        let other_scrcpy_active = {
            let active = self
                .active_gestures
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            active
                .iter()
                .any(|(&slot, g)| slot != pointer_slot && matches!(g, LockedPointerGesture::Scrcpy { .. }))
        };

        let channel = if other_scrcpy_active {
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
            InputChannel::ScrcpyV4
        } else {
            self.select_channel_before_down(&[y], geom.device_height, force_adb)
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
    /// If display geometry changed (`geometry_rev` advanced) mid-gesture, releases the
    /// old pointer binding using the current live `video_size` and returns an error
    /// rather than injecting rotated coordinates.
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
                if locked_geom.geometry_rev > 0 && live_geom.geometry_rev != locked_geom.geometry_rev {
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
                    // Preserve real long-press duration via stationary ADB swipe instead of instant tap.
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

    /// Executes a complete tap (humanized by default; exact when `raw_override == Some(true)`
    /// or `human_config.raw == true`), locking ONE channel before `DOWN`.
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
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "tap".to_owned(),
            });
        }
        let geom = self.resolve_geometry(screen_width, screen_height);
        let mut cfg = self.human_config.clone();
        if let Some(raw) = raw_override {
            cfg.raw = raw;
        }
        let plan = {
            let mut rng = self.rng.lock().unwrap_or_else(|e| e.into_inner());
            build_human_tap_keyframes(
                x,
                y,
                geom.device_width,
                geom.device_height,
                None,
                &cfg,
                &mut rng,
            )
        };
        let p0 = plan.points[0];
        let p1 = *plan.points.last().unwrap_or(&p0);
        let channel = self.select_channel_before_down(&[p0.y, p1.y], geom.device_height, force_adb);

        match channel {
            InputChannel::AdbInputFallback => {
                if cfg.raw {
                    self.adb
                        .input_tap(&self.serial, p0.x.max(0) as u32, p0.y.max(0) as u32, cancel)
                        .await?;
                } else {
                    self.adb
                        .input_swipe(
                            &self.serial,
                            p0.x.max(0) as u32,
                            p0.y.max(0) as u32,
                            p1.x.max(0) as u32,
                            p1.y.max(0) as u32,
                            plan.hold_ms.max(50),
                            cancel,
                        )
                        .await?;
                }
            }
            InputChannel::ScrcpyV4 => {
                let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
                    AndroidError::Transport("scrcpy control unavailable".to_owned())
                })?;
                let (vx0, vy0, vw, vh) = geom.map_device_to_video(p0.x, p0.y);
                let (vx1, vy1, _, _) = geom.map_device_to_video(p1.x, p1.y);
                ctrl.send_touch(TouchAction::Down, 0, vx0, vy0, vw, vh, 1)?;
                if plan.hold_ms > 0 {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            let _ = ctrl.release_all_and_flush(Duration::from_millis(200)).await;
                            return Err(AndroidError::Cancelled { operation: "tap".to_owned() });
                        }
                        _ = tokio::time::sleep(Duration::from_millis(u64::from(plan.hold_ms))) => {}
                    }
                }
                ctrl.send_touch(TouchAction::Up, 0, vx1, vy1, vw, vh, 0)?;
            }
        }

        Ok(GestureReceipt {
            channel,
            start_x: p0.x,
            start_y: p0.y,
            end_x: p1.x,
            end_y: p1.y,
            duration_ms: plan.hold_ms,
            raw: cfg.raw,
        })
    }

    /// Executes a true long press held for `duration_ms` on either scrcpy v4 (`DOWN` -> hold -> `UP`)
    /// or ADB fallback (`input swipe x y x y duration_ms`, never silently degraded to `input tap`).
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
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "long_press".to_owned(),
            });
        }
        let geom = self.resolve_geometry(screen_width, screen_height);
        let px = x.clamp(0, (geom.device_width as i32).saturating_sub(1));
        let py = y.clamp(0, (geom.device_height as i32).saturating_sub(1));
        let hold_ms = duration_ms.max(1);
        let channel = self.select_channel_before_down(&[py], geom.device_height, force_adb);

        match channel {
            InputChannel::AdbInputFallback => {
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
            }
            InputChannel::ScrcpyV4 => {
                let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
                    AndroidError::Transport("scrcpy control unavailable".to_owned())
                })?;
                let (vx, vy, vw, vh) = geom.map_device_to_video(px, py);
                ctrl.send_touch(TouchAction::Down, 0, vx, vy, vw, vh, 1)?;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = ctrl.release_all_and_flush(Duration::from_millis(200)).await;
                        return Err(AndroidError::Cancelled { operation: "long_press".to_owned() });
                    }
                    _ = tokio::time::sleep(Duration::from_millis(u64::from(hold_ms))) => {}
                }
                ctrl.send_touch(TouchAction::Up, 0, vx, vy, vw, vh, 0)?;
            }
        }

        Ok(GestureReceipt {
            channel,
            start_x: px,
            start_y: py,
            end_x: px,
            end_y: py,
            duration_ms: hold_ms,
            raw: true,
        })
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
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "tap_box".to_owned(),
            });
        }
        let mut cfg = self.human_config.clone();
        if let Some(raw) = raw_override {
            cfg.raw = raw;
        }
        let (px, py) = {
            let mut rng = self.rng.lock().unwrap_or_else(|e| e.into_inner());
            sample_point_in_box(bounds, &cfg, &mut rng)
        };
        self.tap(
            px,
            py,
            screen_width,
            screen_height,
            Some(cfg.raw),
            force_adb,
            cancel,
        )
        .await
    }

    /// Executes a complete swipe locked to ONE channel before `DOWN`.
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
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "swipe".to_owned(),
            });
        }
        let geom = self.resolve_geometry(screen_width, screen_height);
        let mut cfg = self.human_config.clone();
        if let Some(raw) = raw_override {
            cfg.raw = raw;
        }
        let plan = {
            let mut rng = self.rng.lock().unwrap_or_else(|e| e.into_inner());
            build_human_swipe_keyframes(
                x1,
                y1,
                x2,
                y2,
                geom.device_width,
                geom.device_height,
                duration_ms,
                &cfg,
                &mut rng,
            )
        };
        let channel =
            self.select_channel_before_down(&[plan.y1, plan.y2], geom.device_height, force_adb);

        match channel {
            InputChannel::AdbInputFallback => {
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
            }
            InputChannel::ScrcpyV4 => {
                let ctrl = self.scrcpy_control.as_ref().ok_or_else(|| {
                    AndroidError::Transport("scrcpy control unavailable".to_owned())
                })?;
                let mut prev_time = 0u32;
                for (idx, pt) in plan.points.iter().enumerate() {
                    let (vx, vy, vw, vh) = geom.map_device_to_video(pt.x, pt.y);
                    if idx == 0 {
                        ctrl.send_touch(TouchAction::Down, 0, vx, vy, vw, vh, 1)?;
                    } else {
                        let delta = pt.time_ms.saturating_sub(prev_time);
                        if delta > 0 {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    let _ = ctrl.release_all_and_flush(Duration::from_millis(200)).await;
                                    return Err(AndroidError::Cancelled { operation: "swipe".to_owned() });
                                }
                                _ = tokio::time::sleep(Duration::from_millis(u64::from(delta))) => {}
                            }
                        }
                        let action = if idx + 1 == plan.points.len() {
                            TouchAction::Up
                        } else {
                            TouchAction::Move
                        };
                        let buttons = if action == TouchAction::Up { 0 } else { 1 };
                        ctrl.send_touch(action, 0, vx, vy, vw, vh, buttons)?;
                    }
                    prev_time = pt.time_ms;
                }
            }
        }

        Ok(GestureReceipt {
            channel,
            start_x: plan.x1,
            start_y: plan.y1,
            end_x: plan.x2,
            end_y: plan.y2,
            duration_ms: plan.duration_ms,
            raw: cfg.raw,
        })
    }

    /// Inputs ASCII or Chinese/Unicode text.
    ///
    /// - Printable ASCII (when `!force_paste` and scrcpy control is present): `INJECT_TEXT`.
    /// - Chinese / Unicode (or `force_paste`): `SET_CLIPBOARD(seq, paste=true)` + wait ACK.
    ///   `ok` and `acked` are reported separately; NEVER blindly re-pastes on missing ACK!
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
        let is_ascii_printable = !force_paste
            && text
                .bytes()
                .all(|b| matches!(b, 0x20..=0x7E | b'\r' | b'\n' | b'\t'));

        if let Some(ctrl) = self.scrcpy_control.as_ref() {
            if is_ascii_printable {
                ctrl.inject_text(text)?;
                return Ok(TextInputReceipt {
                    ok: true,
                    acked: false,
                    channel: TextInputChannel::ScrcpyInjectText,
                    sequence: None,
                    needs_visual_verification: true,
                });
            }
            let clip = ctrl.set_clipboard(text, true, wait_ack_timeout).await?;
            return Ok(TextInputReceipt {
                ok: clip.ok,
                acked: clip.acked,
                channel: TextInputChannel::ScrcpyClipboardPaste,
                sequence: Some(clip.sequence),
                needs_visual_verification: true,
            });
        }

        self.adb.input_text(&self.serial, text, cancel).await?;
        Ok(TextInputReceipt {
            ok: true,
            acked: false,
            channel: TextInputChannel::AdbInputText,
            sequence: None,
            needs_visual_verification: true,
        })
    }

    /// Clears all active gesture locks, sends UP for every active pointer slot and keycode,
    /// and awaits real TCP write + flush confirmation on the scrcpy control socket.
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
