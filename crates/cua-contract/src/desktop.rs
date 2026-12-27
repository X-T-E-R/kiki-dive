// Ported from donors/DeskDive/src/desktop/mod.rs:171-231,244-307,358-383
// Ported from donors/DeskDive/src/desktop/geometry.rs:30-35 (Rect::contains)
// Ported from donors/DeskDive/src/models/mod.rs:248-254 (Target)

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRequest {
    /// None selects the virtual desktop.
    pub monitor_id: Option<String>,
    /// Maximum output (width, height) in pixels, preserving aspect ratio.
    pub max_size: Option<(u32, u32)>,
}

/// Virtual desktop pixels. Monitors may extend left of or above the origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x.abs_diff(self.x) < self.width && y.abs_diff(self.y) < self.height
    }
}

/// Each axis spans [0, 1] from the first to the last pixel of the observation.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: String,
    pub bounds: Rect,
    /// Physical pixels per logical unit.
    pub scale_factor: f64,
    pub primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_area: Option<Rect>,
}

impl MonitorInfo {
    /// Signed offset from the desktop coordinate origin in physical pixels.
    pub fn virtual_origin(&self) -> (i32, i32) {
        (self.bounds.x, self.bounds.y)
    }

    /// Logical bounds local to this display. Keep the physical origin separate
    /// so fractional DPI never scales another display's offset.
    pub fn logical_bounds(&self) -> Rect {
        let logical = |pixels| (f64::from(pixels) / self.scale_factor).round().max(1.) as u32;
        Rect {
            x: 0,
            y: 0,
            width: logical(self.bounds.width),
            height: logical(self.bounds.height),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: String,
    pub title: String,
    pub app: Option<String>,
    /// Whether the focused control is known to accept text edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editable: Option<bool>,
    pub bounds: Option<Rect>,
}

/// A sampled pointer position, held buttons and wheel delta since the last sample.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PointerState {
    pub point: NormPoint,
    pub left: bool,
    pub right: bool,
    pub scroll: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Primitive {
    Move {
        point: NormPoint,
    },
    Click {
        point: NormPoint,
        button: MouseButton,
        count: u8,
    },
    Press {
        button: MouseButton,
    },
    Release {
        button: MouseButton,
    },
    Drag {
        from: NormPoint,
        to: NormPoint,
        button: MouseButton,
    },
    Scroll {
        target: NormPoint,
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
    Text(String),
}

/// Single canonical pointer travel policy shared between SkyDive dispatcher,
/// E1 IPC, and the desktop driver (zero mirror types or duplicate curves).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorMotionPolicy {
    /// Default desktop pacing (Calm/Standard/Fast 90..220 ms ease).
    #[default]
    Pacing,
    /// Zero added latency: single direct jump to target pixel.
    Instant,
    /// 63A §4.3 logarithmic timing: `t = (600 / points_per_sec) * log2(1 + d / 150) / log2(5)`.
    Logarithmic { points_per_sec: f64 },
    /// Linear timing: `t = d / points_per_sec` (no upper duration cap).
    Linear { points_per_sec: f64 },
}

impl CursorMotionPolicy {
    /// Duration in seconds for a move across `logical_distance` desktop points.
    #[must_use]
    pub fn duration_secs(self, logical_distance: f64) -> f64 {
        if !logical_distance.is_finite() || logical_distance <= 0.0 {
            return 0.0;
        }
        match self {
            Self::Pacing | Self::Instant => 0.0,
            Self::Logarithmic { points_per_sec } => {
                if !points_per_sec.is_finite() || points_per_sec <= 0.0 {
                    return 0.0;
                }
                (600.0 / points_per_sec) * (1.0 + logical_distance / 150.0).log2()
                    / 5.0_f64.log2()
            }
            Self::Linear { points_per_sec } => {
                if !points_per_sec.is_finite() || points_per_sec <= 0.0 {
                    return 0.0;
                }
                logical_distance / points_per_sec
            }
        }
    }
}

/// A point is already grounded in the source observation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Point(NormPoint),
    Query(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InterventionSource {
    XInput2,
    Win32LowLevelHook,
    QuartzEventTap,
    Fake,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterventionCapability {
    pub source: InterventionSource,
    pub relinquishment_bound: Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub capture: bool,
    pub capture_exclusion: bool,
    pub input_injection: bool,
    pub physical_input_monitoring: bool,
    /// Requires proof of physical origin and exclusive chord consumption.
    #[serde(default)]
    pub keyboard_confirmation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intervention: Option<InterventionCapability>,
}

/// Lightweight display topology snapshot enumerated without capturing screen pixels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayTopology {
    /// Virtual desktop bounding rectangle across all active displays.
    pub bounds: Rect,
    /// Active displays with physical bounds, work area, and scale factor.
    pub monitors: Vec<MonitorInfo>,
    /// Current pointer state normalized against `bounds`, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<PointerState>,
    /// Deterministic hash over display geometry, DPI, and ordering so callers
    /// can invalidate cached coordinates immediately on hot-plug/DPI/rotation changes.
    #[serde(default)]
    pub topology_hash: u64,
}
