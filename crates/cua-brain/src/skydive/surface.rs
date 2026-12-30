//! Universal Composable Multi-Surface Mosaic ("拼好机") geometry, deterministic
//! layout compiler, strict non-clamping hit-testing/unprojection, routing
//! tickets, action dispatch port, and flat Skydive meta-tools (`surface_manage`
//! and `surface_input`).
//!
//! Architectural invariants (`SKYDIVE_UNIVERSAL_SURFACE_MAPPING_63A.md` §2–§6):
//! - `cua-brain` owns only immutable geometry, routing metadata, hit-test math,
//!   and narrow ports; device adapters (`AndroidPhoneAdapter`, `UuRemoteBusClient`,
//!   local E1, cameras) live in `apps/kiki-dive-cli/src/surfaces/` so `cua-brain`
//!   never depends on `cua-targets`.
//! - Every composed frame is paired with an immutable [`SceneMap`] carrying
//!   exact z-ordered [`TileMap`] rectangles, active [`ContentRect`] regions,
//!   source dimensions, rotation, [`HitRole`], and [`TileBinding`] identity.
//! - Hit-testing NEVER clamps out-of-bounds coordinates onto an adjacent device
//!   and NEVER falls back to the local desktop on header/letterbox/gap/read-only/
//!   stale/offline/human-takeover/cross-tile-drag rejection.
//! - Unprojection delegates pixel-center sampling to
//!   [`divekit_contract::CoordMapper::frame_pixel_to_physical`] and closed `[0, 1000]`
//!   tool coordinates to [`divekit_contract::CoordMapper::norm1000_to_physical`],
//!   followed by exact inverse clockwise rotation and ROI origin offset.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use divekit_contract::{ContentRect, CoordMapper, Rect};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::focus::LetterboxLayout;
use super::protocol::{CommandResult, MonotonicClock, ParsedCommand};
use super::session::SessionFuture;
use super::tools::{SkydiveToolCallRequest, SkydiveToolExecOutcome, SkydiveToolExecutor};

/// Canonical flat Skydive meta-tool names for multi-surface mosaic sessions
/// (single source of truth in `tool_catalog.rs`).
pub use crate::tool_catalog::{TOOL_SURFACE_INPUT, TOOL_SURFACE_MANAGE};

/// Default mosaic chrome dimensions (2px outer border + 20px high-contrast top label band).
pub const DEFAULT_TILE_BORDER_PX: u32 = 2;
pub const DEFAULT_TILE_HEADER_PX: u32 = 20;

/// Stable identifier of an observed source viewport (never exposed as raw serial/URL).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SurfaceId(pub String);

impl SurfaceId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Stable short slot identifier inside one [`SceneMap`] (e.g. `S1`, `P1`, `CAM1`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TileId(pub String);

impl TileId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Shared physical/logical execution domain serialized together (e.g. local E1
/// desktop + Win32 foreground windows, or one physical Android phone).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ControlDomain(pub String);

impl ControlDomain {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Monotonic identity of one control-address epoch/session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ControlSessionId(pub u64);

/// High-level surface category used for layout defaults, badges, and context prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceKind {
    LocalDesktop,
    AndroidPhone,
    RemoteDesktop,
    Camera,
    Custom,
}

impl SurfaceKind {
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::LocalDesktop => "Desktop",
            Self::AndroidPhone => "Phone",
            Self::RemoteDesktop => "Remote",
            Self::Camera => "Cam",
            Self::Custom => "Surface",
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalDesktop => "local_desktop",
            Self::AndroidPhone => "android_phone",
            Self::RemoteDesktop => "remote_desktop",
            Self::Camera => "camera",
            Self::Custom => "custom",
        }
    }
}

/// Clockwise rotation applied before compositing onto the canvas.
/// Unprojection applies the exact inverse transform.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SurfaceRotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl SurfaceRotation {
    #[must_use]
    pub const fn degrees(self) -> u16 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 90,
            Self::Deg180 => 180,
            Self::Deg270 => 270,
        }
    }

    #[must_use]
    pub fn from_degrees(deg: i32) -> Option<Self> {
        match deg.rem_euclid(360) {
            0 => Some(Self::Deg0),
            90 => Some(Self::Deg90),
            180 => Some(Self::Deg180),
            270 => Some(Self::Deg270),
            _ => None,
        }
    }

    /// Dimensions `(Wr, Hr)` after applying this clockwise rotation to `(w, h)`.
    #[must_use]
    pub const fn rotated_size(self, w: u32, h: u32) -> (u32, u32) {
        match self {
            Self::Deg0 | Self::Deg180 => (w, h),
            Self::Deg90 | Self::Deg270 => (h, w),
        }
    }

    /// Inverse clockwise rotation from rotated local pixel `(a, b)` inside
    /// `0..Wr, 0..Hr` back to unrotated ROI local pixel `(u, v)` inside `0..w, 0..h`.
    #[must_use]
    pub fn unrotate_point(self, a: i32, b: i32, orig_w: u32, orig_h: u32) -> (i32, i32) {
        let w = i64::from(orig_w.max(1));
        let h = i64::from(orig_h.max(1));
        let a = i64::from(a);
        let b = i64::from(b);
        let (u, v) = match self {
            Self::Deg0 => (a, b),
            Self::Deg90 => (b, (h - 1 - a).clamp(0, h - 1)),
            Self::Deg180 => ((w - 1 - a).clamp(0, w - 1), (h - 1 - b).clamp(0, h - 1)),
            Self::Deg270 => ((w - 1 - b).clamp(0, w - 1), a),
        };
        (u as i32, v as i32)
    }
}

/// Interactive permission role of a tile inside the scene.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitRole {
    /// Direct native/tool pointer + keyboard (when focused) control.
    #[default]
    Direct,
    /// Click selects/focuses this tile without forwarding input to the device
    /// (used by thumbnail strip slots and explicit zoom buttons).
    SelectOnly,
    /// Observation-only surface (e.g. camera, human-taken-over remote, observe mode).
    ReadOnly,
    /// Produces bounded proposals rather than direct actuation (future robotics/HMI).
    ProposalOnly,
}

impl HitRole {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::SelectOnly => "select_only",
            Self::ReadOnly => "read_only",
            Self::ProposalOnly => "proposal_only",
        }
    }
}

/// Observable lifecycle and control-permission state rendered onto a tile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TileStatus {
    #[default]
    Starting,
    Live,
    Stale,
    Offline,
    HumanTakeover,
    Revoked,
}

impl TileStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Live => "live",
            Self::Stale => "stale",
            Self::Offline => "offline",
            Self::HumanTakeover => "human_takeover",
            Self::Revoked => "revoked",
        }
    }

    #[must_use]
    pub const fn badge_text(self) -> Option<&'static str> {
        match self {
            Self::Starting => Some("STARTING"),
            Self::Live => None,
            Self::Stale => Some("STALE"),
            Self::Offline => Some("OFFLINE"),
            Self::HumanTakeover => Some("HUMAN"),
            Self::Revoked => Some("REVOKED"),
        }
    }
}

/// Strong binding identity tying a tile's slot to one exact device incarnation
/// and source geometry revision.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TileBinding {
    pub surface: SurfaceId,
    pub domain: ControlDomain,
    pub incarnation: u64,
    pub geometry_rev: u64,
}

/// Canonical source coordinate geometry before compositing into a tile slot.
///
/// Any change in `source_bounds`, `roi`, `rotation`, or `display_scale_milli`
/// MUST bump `TileBinding::geometry_rev` even when the aspect ratio is identical
/// (e.g. Android changing from 1080×2400 to 1440×3200, §3.2 example 3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceGeometry {
    /// Full authoritative source bounds (e.g. desktop virtual bounds or device full screen).
    pub source_bounds: Rect,
    /// Active source ROI rendered inside the tile (equal to `source_bounds` unless zoomed/window-bound).
    pub roi: Rect,
    /// Clockwise rotation applied when presenting `roi` inside the canvas tile.
    pub rotation: SurfaceRotation,
    /// Fixed-point milli-scale (1000 = 1.0x) to detect DPI/scale changes deterministically.
    pub display_scale_milli: u32,
}

impl SourceGeometry {
    #[must_use]
    pub fn full_screen(width: u32, height: u32) -> Self {
        let rect = Rect {
            x: 0,
            y: 0,
            width: width.max(1),
            height: height.max(1),
        };
        Self {
            source_bounds: rect,
            roi: rect,
            rotation: SurfaceRotation::Deg0,
            display_scale_milli: 1000,
        }
    }

    #[must_use]
    pub fn with_rotation(mut self, rotation: SurfaceRotation) -> Self {
        self.rotation = rotation;
        self
    }

    #[must_use]
    pub fn with_roi(mut self, roi: Rect) -> Self {
        self.roi = roi;
        self
    }

    /// Rotated dimensions `(Wr, Hr)` presented into the canvas slot.
    #[must_use]
    pub const fn presented_size(&self) -> (u32, u32) {
        self.rotation.rotated_size(self.roi.width, self.roi.height)
    }
}

/// Exact mapping transform stored inside [`TileMap`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewTransform {
    pub source: SourceGeometry,
    /// True if horizontal mirror was applied before presentation (reversed on unprojection).
    pub mirror_x: bool,
}

impl ViewTransform {
    #[must_use]
    pub fn new(source: SourceGeometry) -> Self {
        Self {
            source,
            mirror_x: false,
        }
    }

    #[must_use]
    pub fn with_mirror_x(mut self, mirror_x: bool) -> Self {
        self.mirror_x = mirror_x;
        self
    }
}

/// Deterministic layout modes supported by the mosaic compiler (§3.1 + custom).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceLayoutKind {
    /// Automatic selection: 1 tile -> `Single`, homogeneous -> `Grid`, heterogeneous -> `Split`.
    #[default]
    Auto,
    /// Single source centered in full canvas.
    Single,
    /// Homogeneous equal-cell grid (e.g. 4 phones -> 4×1).
    Grid,
    /// Heterogeneous split (main tile left; right side grouped by orientation).
    Split,
    /// Virtual multi-display compatible layout (main top + bottom `SelectOnly` thumbnail strip).
    Strip,
    /// User-defined arbitrary tile rectangles + z-order (supports PIP / overlays / layout_script).
    Custom,
}

impl SurfaceLayoutKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Single => "single",
            Self::Grid => "grid",
            Self::Split => "split",
            Self::Strip => "strip",
            Self::Custom => "custom",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "single" => Some(Self::Single),
            "grid" => Some(Self::Grid),
            "split" => Some(Self::Split),
            "strip" | "main_with_strip" => Some(Self::Strip),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// Explicit per-tile rectangle for `SurfaceLayoutKind::Custom` or `layout_script`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CustomTileRect {
    /// Normalized `[0.0..=1.0]` coordinates relative to the composed canvas.
    Normalized { x: f64, y: f64, w: f64, h: f64 },
    /// Exact integer canvas pixels.
    Pixels { x: u32, y: u32, w: u32, h: u32 },
}

impl CustomTileRect {
    /// Resolves and strictly validates this rectangle inside `canvas = (cw, ch)`.
    /// Rejects negative, NaN/Inf, zero-size, or out-of-canvas rectangles without clamping.
    pub fn resolve(self, canvas: (u32, u32)) -> Result<ContentRect, String> {
        let (cw, ch) = canvas;
        match self {
            Self::Normalized { x, y, w, h } => {
                if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() {
                    return Err("custom normalized rect contains non-finite value".to_owned());
                }
                if x < 0.0 || y < 0.0 || w <= 0.0 || h <= 0.0 {
                    return Err(format!(
                        "custom normalized rect ({x}, {y}, {w}, {h}) must have x>=0, y>=0, w>0, h>0"
                    ));
                }
                if x + w > 1.0 + 1e-6 || y + h > 1.0 + 1e-6 {
                    return Err(format!(
                        "custom normalized rect ({x}, {y}, {w}, {h}) exceeds [0, 1] canvas bounds"
                    ));
                }
                let x0 = (x * f64::from(cw)).round() as u32;
                let y0 = (y * f64::from(ch)).round() as u32;
                let x1 = ((x + w) * f64::from(cw)).round().min(f64::from(cw)) as u32;
                let y1 = ((y + h) * f64::from(ch)).round().min(f64::from(ch)) as u32;
                let rw = x1.saturating_sub(x0);
                let rh = y1.saturating_sub(y0);
                if rw < 2 || rh < 2 || x0.saturating_add(rw) > cw || y0.saturating_add(rh) > ch {
                    return Err(format!(
                        "custom normalized rect ({x}, {y}, {w}, {h}) resolved to invalid rect ({x0}, {y0}, {rw}x{rh}) on {cw}x{ch}"
                    ));
                }
                Ok(ContentRect {
                    x: x0,
                    y: y0,
                    width: rw,
                    height: rh,
                })
            }
            Self::Pixels { x, y, w, h } => {
                if w < 2 || h < 2 {
                    return Err(format!(
                        "custom pixel rect ({x}, {y}, {w}x{h}) must be at least 2x2"
                    ));
                }
                if u64::from(x) + u64::from(w) > u64::from(cw)
                    || u64::from(y) + u64::from(h) > u64::from(ch)
                {
                    return Err(format!(
                        "custom pixel rect ({x}, {y}, {w}x{h}) exceeds canvas {cw}x{ch}"
                    ));
                }
                Ok(ContentRect {
                    x,
                    y,
                    width: w,
                    height: h,
                })
            }
        }
    }
}

/// Input descriptor for compiling one tile inside [`compile_scene_map`].
#[derive(Clone, Debug, PartialEq)]
pub struct TileLayoutInput {
    pub tile: TileId,
    pub label: String,
    pub kind: SurfaceKind,
    pub binding: TileBinding,
    pub role: HitRole,
    pub status: TileStatus,
    pub transform: ViewTransform,
    /// Optional explicit z-order (higher draws and hits first; defaults to 0).
    pub z: i32,
    /// Explicit rectangle used when `layout == SurfaceLayoutKind::Custom` or from `layout_script`.
    pub custom_rect: Option<CustomTileRect>,
    /// Per-tile header height override (`Some(0)` hides the label bar; `None` uses options default).
    pub header_px: Option<u32>,
}

/// Configuration for [`compile_scene_map`].
#[derive(Clone, Debug, PartialEq)]
pub struct SceneCompileOptions {
    pub session: ControlSessionId,
    pub layout_rev: u64,
    pub baseline_id: u64,
    pub canvas: (u32, u32),
    pub layout: SurfaceLayoutKind,
    pub main_tile: Option<TileId>,
    /// Optional explicit left-pane width ratio `(0.15..=0.85)` for `Split`.
    pub split_ratio: Option<f64>,
    /// Border thickness inside each tile outer rect (default 2px; 0 for borderless single).
    pub border_px: u32,
    /// Top label band height inside each tile outer rect (default 20px; 0 for headerless single).
    pub header_px: u32,
}

impl SceneCompileOptions {
    #[must_use]
    pub fn new(canvas: (u32, u32)) -> Self {
        Self {
            session: ControlSessionId(1),
            layout_rev: 1,
            baseline_id: 1,
            canvas: ((canvas.0.max(2)) & !1, (canvas.1.max(2)) & !1),
            layout: SurfaceLayoutKind::Auto,
            main_tile: None,
            split_ratio: None,
            border_px: DEFAULT_TILE_BORDER_PX,
            header_px: DEFAULT_TILE_HEADER_PX,
        }
    }

    /// Headerless / borderless full-canvas layout (used for single-source or §3.2 example 1).
    #[must_use]
    pub fn borderless(mut self) -> Self {
        self.border_px = 0;
        self.header_px = 0;
        self
    }
}

/// One compiled, immutable tile rectangle and hit-test contract inside [`SceneMap`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TileMap {
    pub tile: TileId,
    pub label: String,
    pub kind: SurfaceKind,
    pub binding: TileBinding,
    pub z: i32,
    /// Border thickness inside `outer` (0 hides the border so clickable content is never obscured).
    pub border_px: u32,
    /// Full tile footprint including border, header label band, and letterbox padding.
    pub outer: ContentRect,
    /// Top header label band rect inside `outer` (height 0 when headerless).
    pub header: ContentRect,
    /// Active unpadded video pixel rect inside `outer`. Only points inside `content` hit.
    pub content: ContentRect,
    pub role: HitRole,
    pub status: TileStatus,
    pub transform: ViewTransform,
}

impl TileMap {
    #[must_use]
    pub fn contains_outer(&self, x: i32, y: i32) -> bool {
        rect_contains(self.outer, x, y)
    }

    #[must_use]
    pub fn contains_content(&self, x: i32, y: i32) -> bool {
        rect_contains(self.content, x, y)
    }

    /// Maps an integer canvas pixel `(x, y)` strictly inside `self.content` back
    /// to target source physical pixels using [`CoordMapper::frame_pixel_to_physical`]
    /// and exact inverse rotation/mirroring.
    pub fn unproject_canvas_point(
        &self,
        canvas: (u32, u32),
        x: i32,
        y: i32,
    ) -> Result<TargetPoint, HitRejectReason> {
        if !self.contains_content(x, y) {
            return Err(HitRejectReason::OutsideTileContent);
        }
        let roi = self.transform.source.roi;
        let (wr, hr) = self.transform.source.presented_size();
        if wr == 0 || hr == 0 || self.content.width == 0 || self.content.height == 0 {
            return Err(HitRejectReason::OutsideTileContent);
        }
        let rot_rect = Rect {
            x: 0,
            y: 0,
            width: wr,
            height: hr,
        };
        let mapper = CoordMapper::new(rot_rect, rot_rect, canvas, Some(self.content))
            .map_err(|_| HitRejectReason::OutsideTileContent)?;
        let (mut a, b) = mapper
            .frame_pixel_to_physical(x, y)
            .map_err(|_| HitRejectReason::OutsideTileContent)?;
        if self.transform.mirror_x {
            a = (i64::from(wr) - 1 - i64::from(a)).clamp(0, i64::from(wr) - 1) as i32;
        }
        let (u, v) = self
            .transform
            .source
            .rotation
            .unrotate_point(a, b, roi.width, roi.height);
        Ok(TargetPoint {
            x: roi.x.saturating_add(u),
            y: roi.y.saturating_add(v),
            canvas_x: x,
            canvas_y: y,
            roi_local_x: u,
            roi_local_y: v,
        })
    }

    /// Maps normalized `[0, 1000]` coordinates within this tile's active content
    /// into target source physical pixels using [`CoordMapper::norm1000_to_physical`],
    /// returning both the target pixel and the corresponding canvas pixel for occlusion checks.
    pub fn unproject_norm1000(
        &self,
        canvas: (u32, u32),
        nx: f64,
        ny: f64,
    ) -> Result<TargetPoint, HitRejectReason> {
        if !nx.is_finite()
            || !ny.is_finite()
            || !(0.0..=1000.0).contains(&nx)
            || !(0.0..=1000.0).contains(&ny)
        {
            return Err(HitRejectReason::OutsideTileContent);
        }
        let roi = self.transform.source.roi;
        let (wr, hr) = self.transform.source.presented_size();
        if wr == 0 || hr == 0 || self.content.width == 0 || self.content.height == 0 {
            return Err(HitRejectReason::OutsideTileContent);
        }
        let rot_rect = Rect {
            x: 0,
            y: 0,
            width: wr,
            height: hr,
        };
        let mapper = CoordMapper::new(rot_rect, rot_rect, canvas, Some(self.content))
            .map_err(|_| HitRejectReason::OutsideTileContent)?;
        let (mut a, b) = mapper
            .norm1000_to_physical(nx, ny)
            .map_err(|_| HitRejectReason::OutsideTileContent)?;
        if self.transform.mirror_x {
            a = (i64::from(wr) - 1 - i64::from(a)).clamp(0, i64::from(wr) - 1) as i32;
        }
        let (u, v) = self
            .transform
            .source
            .rotation
            .unrotate_point(a, b, roi.width, roi.height);
        let cx = self.content.x as i32
            + ((nx / 1000.0) * f64::from(self.content.width.saturating_sub(1))).round() as i32;
        let cy = self.content.y as i32
            + ((ny / 1000.0) * f64::from(self.content.height.saturating_sub(1))).round() as i32;
        Ok(TargetPoint {
            x: roi.x.saturating_add(u),
            y: roi.y.saturating_add(v),
            canvas_x: cx,
            canvas_y: cy,
            roi_local_x: u,
            roi_local_y: v,
        })
    }
}

/// Immutable scene routing snapshot paired 1:1 with composed mosaic video frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SceneMap {
    pub session: ControlSessionId,
    pub layout_rev: u64,
    pub baseline_id: u64,
    pub layout: SurfaceLayoutKind,
    pub canvas: (u32, u32),
    pub tiles: Arc<[TileMap]>,
}

/// Authoritative routing ticket minted from one [`SceneMap`] hit or focus binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteTicket {
    pub session: ControlSessionId,
    pub layout_rev: u64,
    pub baseline_id: u64,
    pub binding: TileBinding,
    pub tile: TileId,
    pub focus_rev: Option<u64>,
    pub lease_rev: u64,
}

/// Active keyboard focus ownership inside one control session (§4 & §5.1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveFocus {
    pub tile: TileId,
    pub binding: TileBinding,
    pub focus_rev: u64,
    pub lease_rev: u64,
}

/// Unprojected physical/source pixel coordinate inside a target surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetPoint {
    /// Target coordinate including ROI origin (`roi.x + roi_local_x`).
    pub x: i32,
    /// Target coordinate including ROI origin (`roi.y + roi_local_y`).
    pub y: i32,
    /// Original canvas pixel that produced this target point.
    pub canvas_x: i32,
    pub canvas_y: i32,
    /// Unrotated coordinate relative to `roi` origin (`0..roi.width`, `0..roi.height`).
    pub roi_local_x: i32,
    pub roi_local_y: i32,
}

/// Explicit rejection codes returned instead of clamping or falling back to desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitRejectReason {
    OutsideCanvas,
    OutsideTileContent,
    ReadOnlySurface,
    SelectOnlySurface,
    ProposalOnlySurface,
    SurfaceStarting,
    SurfaceStale,
    SurfaceOffline,
    HumanTakeover,
    SurfaceRevoked,
    CrossTileDrag,
    OccludedDrag,
    FocusRequired,
    StaleBinding,
    UnboundSurface,
}

impl HitRejectReason {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::OutsideCanvas => "outside_canvas",
            Self::OutsideTileContent => "outside_tile_content",
            Self::ReadOnlySurface => "read_only_surface",
            Self::SelectOnlySurface => "select_only_surface",
            Self::ProposalOnlySurface => "proposal_only_surface",
            Self::SurfaceStarting => "surface_starting",
            Self::SurfaceStale => "surface_stale",
            Self::SurfaceOffline => "surface_offline",
            Self::HumanTakeover => "human_takeover",
            Self::SurfaceRevoked => "surface_revoked",
            Self::CrossTileDrag => "cross_tile_drag",
            Self::OccludedDrag => "occluded_drag",
            Self::FocusRequired => "focus_required",
            Self::StaleBinding => "stale_binding",
            Self::UnboundSurface => "unbound_surface",
        }
    }
}

/// Result of deterministic hit-testing one canvas point against [`SceneMap`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hit {
    Input {
        ticket: RouteTicket,
        point: TargetPoint,
        kind: SurfaceKind,
    },
    Select {
        tile: TileId,
        binding: TileBinding,
    },
    Reject {
        reason: HitRejectReason,
        tile: Option<TileId>,
    },
}

impl SceneMap {
    #[must_use]
    pub fn tile(&self, id: &str) -> Option<&TileMap> {
        self.tiles
            .iter()
            .find(|t| t.tile.as_str().eq_ignore_ascii_case(id))
    }

    #[must_use]
    pub fn contains_canvas_point(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && (x as u32) < self.canvas.0 && (y as u32) < self.canvas.1
    }

    /// Returns the topmost (highest `z`, later-in-list tiebreak) tile whose
    /// `outer` rect contains `(x, y)`.
    #[must_use]
    pub fn topmost_tile_at(&self, x: i32, y: i32) -> Option<&TileMap> {
        if !self.contains_canvas_point(x, y) {
            return None;
        }
        let mut best: Option<(usize, &TileMap)> = None;
        for (idx, tile) in self.tiles.iter().enumerate() {
            if !tile.contains_outer(x, y) {
                continue;
            }
            let replace = match best {
                None => true,
                Some((best_idx, best_tile)) => {
                    tile.z > best_tile.z || (tile.z == best_tile.z && idx > best_idx)
                }
            };
            if replace {
                best = Some((idx, tile));
            }
        }
        best.map(|(_, tile)| tile)
    }

    /// Strict non-clamping hit-test for one canvas point `(x, y)`.
    #[must_use]
    pub fn hit_test(&self, x: i32, y: i32, lease_rev: u64) -> Hit {
        if !self.contains_canvas_point(x, y) {
            return Hit::Reject {
                reason: HitRejectReason::OutsideCanvas,
                tile: None,
            };
        }
        let Some(tile) = self.topmost_tile_at(x, y) else {
            return Hit::Reject {
                reason: HitRejectReason::OutsideTileContent,
                tile: None,
            };
        };

        // Topmost outer rect owns occlusion: header, border, letterbox, or read-only
        // tile NEVER penetrates through to an underlying tile (§3.1 & §4).
        match tile.role {
            HitRole::SelectOnly => {
                if tile.contains_content(x, y) || rect_contains(tile.header, x, y) {
                    return Hit::Select {
                        tile: tile.tile.clone(),
                        binding: tile.binding.clone(),
                    };
                }
                return Hit::Reject {
                    reason: HitRejectReason::OutsideTileContent,
                    tile: Some(tile.tile.clone()),
                };
            }
            HitRole::ReadOnly => {
                return Hit::Reject {
                    reason: HitRejectReason::ReadOnlySurface,
                    tile: Some(tile.tile.clone()),
                };
            }
            HitRole::ProposalOnly => {
                return Hit::Reject {
                    reason: HitRejectReason::ProposalOnlySurface,
                    tile: Some(tile.tile.clone()),
                };
            }
            HitRole::Direct => {}
        }

        match tile.status {
            TileStatus::Live => {}
            TileStatus::Starting => {
                return Hit::Reject {
                    reason: HitRejectReason::SurfaceStarting,
                    tile: Some(tile.tile.clone()),
                };
            }
            TileStatus::Stale => {
                return Hit::Reject {
                    reason: HitRejectReason::SurfaceStale,
                    tile: Some(tile.tile.clone()),
                };
            }
            TileStatus::Offline => {
                return Hit::Reject {
                    reason: HitRejectReason::SurfaceOffline,
                    tile: Some(tile.tile.clone()),
                };
            }
            TileStatus::HumanTakeover => {
                return Hit::Reject {
                    reason: HitRejectReason::HumanTakeover,
                    tile: Some(tile.tile.clone()),
                };
            }
            TileStatus::Revoked => {
                return Hit::Reject {
                    reason: HitRejectReason::SurfaceRevoked,
                    tile: Some(tile.tile.clone()),
                };
            }
        }

        match tile.unproject_canvas_point(self.canvas, x, y) {
            Ok(point) => Hit::Input {
                ticket: RouteTicket {
                    session: self.session,
                    layout_rev: self.layout_rev,
                    baseline_id: self.baseline_id,
                    binding: tile.binding.clone(),
                    tile: tile.tile.clone(),
                    focus_rev: None,
                    lease_rev,
                },
                point,
                kind: tile.kind,
            },
            Err(reason) => Hit::Reject {
                reason,
                tile: Some(tile.tile.clone()),
            },
        }
    }

    /// Validates an entire drag polyline: every vertex must hit the exact same
    /// [`TileBinding`] as `Hit::Input`, and no segment may intersect any higher-z
    /// occluding tile's `outer` rectangle (§4).
    pub fn hit_test_drag(
        &self,
        points: &[(i32, i32)],
        lease_rev: u64,
    ) -> Result<(RouteTicket, SurfaceKind, Vec<TargetPoint>), (HitRejectReason, Option<TileId>)> {
        if points.len() < 2 {
            return Err((HitRejectReason::OutsideTileContent, None));
        }
        let mut first_ticket: Option<RouteTicket> = None;
        let mut first_kind = SurfaceKind::Custom;
        let mut mapped = Vec::with_capacity(points.len());

        for &(x, y) in points {
            match self.hit_test(x, y, lease_rev) {
                Hit::Input {
                    ticket,
                    point,
                    kind,
                } => {
                    if let Some(ref base) = first_ticket {
                        if base.binding != ticket.binding || base.tile != ticket.tile {
                            return Err((HitRejectReason::CrossTileDrag, Some(base.tile.clone())));
                        }
                    } else {
                        first_ticket = Some(ticket);
                        first_kind = kind;
                    }
                    mapped.push(point);
                }
                Hit::Select { tile, .. } => {
                    let reason = if first_ticket.is_some() {
                        HitRejectReason::CrossTileDrag
                    } else {
                        HitRejectReason::SelectOnlySurface
                    };
                    return Err((reason, Some(tile)));
                }
                Hit::Reject { reason, tile } => {
                    let effective = if first_ticket.is_some()
                        && matches!(
                            reason,
                            HitRejectReason::ReadOnlySurface
                                | HitRejectReason::SurfaceOffline
                                | HitRejectReason::SurfaceStale
                                | HitRejectReason::HumanTakeover
                        ) {
                        HitRejectReason::CrossTileDrag
                    } else {
                        reason
                    };
                    return Err((effective, tile));
                }
            }
        }

        let ticket = first_ticket.ok_or((HitRejectReason::OutsideTileContent, None))?;
        let target_idx = self
            .tiles
            .iter()
            .position(|t| t.tile == ticket.tile)
            .ok_or((HitRejectReason::UnboundSurface, Some(ticket.tile.clone())))?;
        let target_z = self.tiles[target_idx].z;

        // Check every segment against any higher-z (or later-order equal-z) occluder outer rect.
        for pair in points.windows(2) {
            let p0 = pair[0];
            let p1 = pair[1];
            for (idx, other) in self.tiles.iter().enumerate() {
                if idx == target_idx {
                    continue;
                }
                if other.z > target_z || (other.z == target_z && idx > target_idx) {
                    if segment_intersects_rect(p0, p1, other.outer) {
                        return Err((HitRejectReason::OccludedDrag, Some(other.tile.clone())));
                    }
                }
            }
        }

        Ok((ticket, first_kind, mapped))
    }

    /// Checks whether a canvas point belonging to `tile_id` is occluded by a
    /// higher-z tile (used so `surface_input` norm1000 tool calls cannot click
    /// through an overlying PIP or overlay tile, §6).
    #[must_use]
    pub fn is_tile_point_occluded(&self, tile_id: &TileId, canvas_x: i32, canvas_y: i32) -> bool {
        let Some(top) = self.topmost_tile_at(canvas_x, canvas_y) else {
            return true;
        };
        &top.tile != tile_id
    }
}

/// Deterministic layout compiler with strict validation for `Custom` and `layout_script`
/// rectangles (§3.1, §3.2, custom layout).
pub fn compile_scene_map_checked(
    inputs: &[TileLayoutInput],
    options: &SceneCompileOptions,
) -> Result<SceneMap, String> {
    let cw = (options.canvas.0.max(2)) & !1;
    let ch = (options.canvas.1.max(2)) & !1;
    if inputs.is_empty() {
        return Ok(SceneMap {
            session: options.session,
            layout_rev: options.layout_rev,
            baseline_id: options.baseline_id,
            layout: SurfaceLayoutKind::Single,
            canvas: (cw, ch),
            tiles: Arc::from([]),
        });
    }

    let resolved_layout = match options.layout {
        SurfaceLayoutKind::Auto => {
            if inputs.iter().all(|t| t.custom_rect.is_some()) {
                SurfaceLayoutKind::Custom
            } else {
                resolve_auto_layout(inputs)
            }
        }
        explicit => explicit,
    };

    let tiles = match resolved_layout {
        SurfaceLayoutKind::Single => {
            let chosen = select_main_index(inputs, options.main_tile.as_ref());
            let tile = build_tile_map(
                &inputs[chosen],
                ContentRect::full(cw, ch),
                options.border_px,
                options.header_px,
                None,
            );
            vec![tile]
        }
        SurfaceLayoutKind::Grid => {
            compile_grid_into(inputs, ContentRect::full(cw, ch), options.border_px, options.header_px)
        }
        SurfaceLayoutKind::Split => compile_split(inputs, (cw, ch), options),
        SurfaceLayoutKind::Strip => compile_strip(inputs, (cw, ch), options),
        SurfaceLayoutKind::Custom => compile_custom(inputs, (cw, ch), options)?,
        SurfaceLayoutKind::Auto => unreachable!(),
    };

    let scene = SceneMap {
        session: options.session,
        layout_rev: options.layout_rev,
        baseline_id: options.baseline_id,
        layout: resolved_layout,
        canvas: (cw, ch),
        tiles: Arc::from(tiles),
    };
    if !scene_has_valid_bounds(&scene) {
        return Err("compiled scene map contains invalid tile bounds or duplicate tile IDs".to_owned());
    }
    Ok(scene)
}

/// Deterministic layout compiler producing an immutable [`SceneMap`] (§3.1 & §3.2).
/// For `SurfaceLayoutKind::Custom`, prefers [`compile_scene_map_checked`] to handle
/// out-of-bounds validation errors explicitly.
#[must_use]
pub fn compile_scene_map(
    inputs: &[TileLayoutInput],
    options: &SceneCompileOptions,
) -> SceneMap {
    match compile_scene_map_checked(inputs, options) {
        Ok(scene) => scene,
        Err(_) => {
            let mut fallback = options.clone();
            fallback.layout = SurfaceLayoutKind::Auto;
            let stripped: Vec<TileLayoutInput> = inputs
                .iter()
                .cloned()
                .map(|mut t| {
                    t.custom_rect = None;
                    t
                })
                .collect();
            compile_scene_map_checked(&stripped, &fallback).unwrap_or(SceneMap {
                session: options.session,
                layout_rev: options.layout_rev,
                baseline_id: options.baseline_id,
                layout: SurfaceLayoutKind::Single,
                canvas: ((options.canvas.0.max(2)) & !1, (options.canvas.1.max(2)) & !1),
                tiles: Arc::from([]),
            })
        }
    }
}

fn compile_custom(
    inputs: &[TileLayoutInput],
    canvas: (u32, u32),
    options: &SceneCompileOptions,
) -> Result<Vec<TileMap>, String> {
    let mut out = Vec::with_capacity(inputs.len());
    let mut seen_ids = HashSet::new();
    for input in inputs {
        if !seen_ids.insert(input.tile.as_str().to_ascii_lowercase()) {
            return Err(format!("duplicate tile id {:?} in custom layout", input.tile.as_str()));
        }
        let rect_spec = input.custom_rect.ok_or_else(|| {
            format!(
                "tile {:?} is missing `rect` or `rect_px` in custom layout",
                input.tile.as_str()
            )
        })?;
        let outer = rect_spec.resolve(canvas).map_err(|err| {
            format!("tile {:?} invalid custom rect: {err}", input.tile.as_str())
        })?;
        let tile_header = input.header_px.unwrap_or(options.header_px);
        out.push(build_tile_map(input, outer, options.border_px, tile_header, None));
    }
    Ok(out)
}

fn resolve_auto_layout(inputs: &[TileLayoutInput]) -> SurfaceLayoutKind {
    if inputs.len() <= 1 {
        return SurfaceLayoutKind::Single;
    }
    let first_kind = inputs[0].kind;
    let first_portrait = is_portrait(&inputs[0]);
    let homogeneous = inputs
        .iter()
        .all(|t| t.kind == first_kind && is_portrait(t) == first_portrait);
    if homogeneous {
        SurfaceLayoutKind::Grid
    } else {
        SurfaceLayoutKind::Split
    }
}

fn is_portrait(input: &TileLayoutInput) -> bool {
    let (w, h) = input.transform.source.presented_size();
    h > w
}

fn select_main_index(inputs: &[TileLayoutInput], main_tile: Option<&TileId>) -> usize {
    if let Some(target) = main_tile
        && let Some(pos) = inputs
            .iter()
            .position(|t| t.tile.as_str().eq_ignore_ascii_case(target.as_str()))
    {
        return pos;
    }
    0
}

fn compile_grid_into(
    inputs: &[TileLayoutInput],
    area: ContentRect,
    border_px: u32,
    header_px: u32,
) -> Vec<TileMap> {
    let n = inputs.len();
    if n == 0 || area.width < 2 || area.height < 2 {
        return Vec::new();
    }

    // Enumerate columns c = 1..=N, rows r = ceil(N/c); maximize:
    // 1) min_i min(1, content_w / src_w, content_h / src_h)
    // 2) total effective content pixels sum_i (content_w * content_h)
    // 3) fewer empty cells (r*c - N)
    // 4) smaller column count c
    let mut best_cols = 1usize;
    let mut best_score: Option<(f64, u64, usize, usize)> = None;

    for cols in 1..=n {
        let rows = n.div_ceil(cols);
        let mut min_scale = f64::INFINITY;
        let mut total_area = 0u64;
        for (idx, input) in inputs.iter().enumerate() {
            let row = idx / cols;
            let col = idx % cols;
            let cell = grid_cell_rect(area, cols, rows, col, row);
            let (_, content) = compute_slot_and_content(
                cell,
                input.transform.source.presented_size(),
                border_px,
                header_px,
            );
            let (sw, sh) = input.transform.source.presented_size();
            let sx = f64::from(content.width) / f64::from(sw.max(1));
            let sy = f64::from(content.height) / f64::from(sh.max(1));
            let eff = sx.min(sy).min(1.0);
            if eff < min_scale {
                min_scale = eff;
            }
            total_area = total_area
                .saturating_add(u64::from(content.width).saturating_mul(u64::from(content.height)));
        }
        let empty = rows * cols - n;
        let better = match best_score {
            None => true,
            Some((b_scale, b_area, b_empty, b_cols)) => {
                if (min_scale - b_scale).abs() > 1e-9 {
                    min_scale > b_scale
                } else if total_area != b_area {
                    total_area > b_area
                } else if empty != b_empty {
                    empty < b_empty
                } else {
                    cols < b_cols
                }
            }
        };
        if better {
            best_score = Some((min_scale, total_area, empty, cols));
            best_cols = cols;
        }
    }

    let rows = n.div_ceil(best_cols);
    let mut out = Vec::with_capacity(n);
    for (idx, input) in inputs.iter().enumerate() {
        let row = idx / best_cols;
        let col = idx % best_cols;
        let cell = grid_cell_rect(area, best_cols, rows, col, row);
        out.push(build_tile_map(input, cell, border_px, header_px, None));
    }
    out
}

fn grid_cell_rect(area: ContentRect, cols: usize, rows: usize, col: usize, row: usize) -> ContentRect {
    let x0 = area.x + ((u64::from(area.width) * col as u64) / cols as u64) as u32;
    let x1 = area.x + ((u64::from(area.width) * (col + 1) as u64) / cols as u64) as u32;
    let y0 = area.y + ((u64::from(area.height) * row as u64) / rows as u64) as u32;
    let y1 = area.y + ((u64::from(area.height) * (row + 1) as u64) / rows as u64) as u32;
    ContentRect {
        x: x0,
        y: y0,
        width: x1.saturating_sub(x0),
        height: y1.saturating_sub(y0),
    }
}

fn compile_split(
    inputs: &[TileLayoutInput],
    canvas: (u32, u32),
    options: &SceneCompileOptions,
) -> Vec<TileMap> {
    let (cw, ch) = canvas;
    if inputs.len() == 1 {
        return vec![build_tile_map(
            &inputs[0],
            ContentRect::full(cw, ch),
            options.border_px,
            options.header_px,
            None,
        )];
    }

    let main_idx = select_main_index(inputs, options.main_tile.as_ref());
    let main_input = &inputs[main_idx];
    let right_inputs: Vec<&TileLayoutInput> = inputs
        .iter()
        .enumerate()
        .filter_map(|(idx, t)| (idx != main_idx).then_some(t))
        .collect();

    // §3.1: 1 landscape main + 1 portrait phone defaults to 3:1; other combinations default to 1:1.
    let default_ratio = if right_inputs.len() == 1
        && !is_portrait(main_input)
        && is_portrait(right_inputs[0])
    {
        0.75
    } else {
        0.5
    };
    let ratio = options
        .split_ratio
        .filter(|r| r.is_finite() && *r > 0.0 && *r < 1.0)
        .unwrap_or(default_ratio);

    let left_w = ((f64::from(cw) * ratio).round() as u32)
        .clamp(4, cw.saturating_sub(4).max(4));
    let right_w = cw.saturating_sub(left_w);

    let mut out = Vec::with_capacity(inputs.len());
    out.push(build_tile_map(
        main_input,
        ContentRect {
            x: 0,
            y: 0,
            width: left_w,
            height: ch,
        },
        options.border_px,
        options.header_px,
        None,
    ));

    // Group right-column inputs into contiguous runs sharing orientation (square counts as landscape).
    let mut groups: Vec<Vec<TileLayoutInput>> = Vec::new();
    for item in right_inputs {
        let portrait = is_portrait(item);
        let push_same = groups
            .last()
            .and_then(|g| g.first())
            .is_some_and(|first| is_portrait(first) == portrait);
        if push_same {
            if let Some(last) = groups.last_mut() {
                last.push(item.clone());
            }
        } else {
            groups.push(vec![item.clone()]);
        }
    }

    let total_right = inputs.len().saturating_sub(1).max(1) as u64;
    let mut acc_count = 0u64;
    for group in &groups {
        let y0 = ((u64::from(ch) * acc_count) / total_right) as u32;
        acc_count += group.len() as u64;
        let y1 = ((u64::from(ch) * acc_count) / total_right) as u32;
        let band = ContentRect {
            x: left_w,
            y: y0,
            width: right_w,
            height: y1.saturating_sub(y0),
        };
        out.extend(compile_grid_into(
            group,
            band,
            options.border_px,
            options.header_px,
        ));
    }
    out
}

fn compile_strip(
    inputs: &[TileLayoutInput],
    canvas: (u32, u32),
    options: &SceneCompileOptions,
) -> Vec<TileMap> {
    let (cw, ch) = canvas;
    if inputs.len() <= 1 {
        return vec![build_tile_map(
            &inputs[0],
            ContentRect::full(cw, ch),
            options.border_px,
            options.header_px,
            None,
        )];
    }

    let main_idx = select_main_index(inputs, options.main_tile.as_ref());
    // Full fixed width for the strip so portrait main sources never collapse the strip width (§3.1).
    let max_strip = ((ch / 3).min(176) & !1).max(40).min(ch.saturating_sub(48) & !1);
    let desired_strip = (((f64::from(ch) * 0.18).round() as u32) + 1) & !1;
    let strip_h = desired_strip.clamp(40.min(max_strip), max_strip.max(40));
    let main_h = ch.saturating_sub(strip_h);

    let mut out = Vec::with_capacity(inputs.len() + 1);
    out.push(build_tile_map(
        &inputs[main_idx],
        ContentRect {
            x: 0,
            y: 0,
            width: cw,
            height: main_h,
        },
        options.border_px,
        options.header_px,
        None,
    ));

    let strip_area = ContentRect {
        x: 0,
        y: main_h,
        width: cw,
        height: strip_h,
    };
    let n = inputs.len();
    for (idx, input) in inputs.iter().enumerate() {
        let cell = grid_cell_rect(strip_area, n, 1, idx, 0);
        let mut thumb = build_tile_map(
            input,
            cell,
            options.border_px.min(1),
            options.header_px.min(16),
            Some(HitRole::SelectOnly),
        );
        // Distinct strip slot tile id preserves the target tile id on Select while avoiding duplicate Direct ids.
        thumb.z = thumb.z.saturating_add(1);
        out.push(thumb);
    }
    out
}

fn build_tile_map(
    input: &TileLayoutInput,
    outer: ContentRect,
    border_px: u32,
    header_px: u32,
    role_override: Option<HitRole>,
) -> TileMap {
    let effective_header = input.header_px.unwrap_or(header_px);
    let (header, content) = compute_slot_and_content(
        outer,
        input.transform.source.presented_size(),
        border_px,
        effective_header,
    );
    TileMap {
        tile: input.tile.clone(),
        label: input.label.clone(),
        kind: input.kind,
        binding: input.binding.clone(),
        z: input.z,
        border_px,
        outer,
        header,
        content,
        role: role_override.unwrap_or(input.role),
        status: input.status,
        transform: input.transform.clone(),
    }
}

/// Computes the exact header band and letterboxed active content rect inside `outer` (§3.2).
///
/// For `outer = (x, y, w, h)` with `border_px = 2, header_px = 20`:
/// - `header = (x + 2, y + 2, w - 4, 20)`
/// - image slot = `(x + 2, y + 22, w - 4, h - 24)`
/// - odd slot dimensions are shrunk inward to even before calling [`LetterboxLayout::compute`],
///   then translated back by the slot origin.
#[must_use]
pub fn compute_slot_and_content(
    outer: ContentRect,
    source_size: (u32, u32),
    border_px: u32,
    header_px: u32,
) -> (ContentRect, ContentRect) {
    let bx = border_px.min(outer.width / 2);
    let by = border_px.min(outer.height / 2);
    let inner_w = outer.width.saturating_sub(bx * 2);
    let inner_h = outer.height.saturating_sub(by * 2);

    let effective_header = if header_px > 0 && inner_h > header_px + 2 {
        header_px
    } else {
        0
    };
    let header = ContentRect {
        x: outer.x.saturating_add(bx),
        y: outer.y.saturating_add(by),
        width: inner_w,
        height: effective_header,
    };

    let slot_x = outer.x.saturating_add(bx);
    let slot_y = outer.y.saturating_add(by).saturating_add(effective_header);
    let slot_w = inner_w;
    let slot_h = inner_h.saturating_sub(effective_header);
    if slot_w < 2 || slot_h < 2 {
        return (
            header,
            ContentRect {
                x: slot_x,
                y: slot_y,
                width: 0,
                height: 0,
            },
        );
    }

    // Shrink odd slot sizes inward to even so `LetterboxLayout::compute` never exceeds the slot.
    let even_w = slot_w & !1;
    let even_h = slot_h & !1;
    let layout = LetterboxLayout::compute(source_size.0, source_size.1, even_w, even_h);
    let content = ContentRect {
        x: slot_x.saturating_add(layout.content_rect.x),
        y: slot_y.saturating_add(layout.content_rect.y),
        width: layout.content_rect.width,
        height: layout.content_rect.height,
    };
    (header, content)
}

#[must_use]
fn rect_contains(rect: ContentRect, x: i32, y: i32) -> bool {
    if x < 0 || y < 0 || rect.width == 0 || rect.height == 0 {
        return false;
    }
    let ux = x as u32;
    let uy = y as u32;
    ux >= rect.x
        && uy >= rect.y
        && ux < rect.x.saturating_add(rect.width)
        && uy < rect.y.saturating_add(rect.height)
}

/// Exact integer-endpoint Liang-Barsky segment vs half-open rectangle intersection.
fn segment_intersects_rect(p0: (i32, i32), p1: (i32, i32), rect: ContentRect) -> bool {
    if rect.width == 0 || rect.height == 0 {
        return false;
    }
    let x_min = f64::from(rect.x);
    let y_min = f64::from(rect.y);
    let x_max = f64::from(rect.x.saturating_add(rect.width)) - 1e-6;
    let y_max = f64::from(rect.y.saturating_add(rect.height)) - 1e-6;

    let x0 = f64::from(p0.0);
    let y0 = f64::from(p0.1);
    let dx = f64::from(p1.0 - p0.0);
    let dy = f64::from(p1.1 - p0.1);

    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    let checks = [
        (-dx, x0 - x_min),
        (dx, x_max - x0),
        (-dy, y0 - y_min),
        (dy, y_max - y0),
    ];
    for (p, q) in checks {
        if p.abs() < 1e-12 {
            if q < 0.0 {
                return false;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return false;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return false;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    t0 <= t1
}

// ---------------------------------------------------------------------------
// Dispatcher pre-clamp surface routing port (§2.1 & §4)
// ---------------------------------------------------------------------------

/// Decision returned by [`SurfaceDispatch::route_command`] before desktop
/// coordinate clamping or E1 planning runs.
#[derive(Clone, Debug)]
pub enum SurfaceRouteDecision {
    /// Target belongs to a local desktop tile; let [`SkydiveDispatcher`] plan
    /// and execute it through E1 using this tile's exact geometry and real E1
    /// `observation_id` (NEVER the composite frame number).
    LocalDesktop {
        tile_id: TileId,
        binding_key: String,
        e1_observation_id: u64,
        source_bounds: Rect,
        roi_bounds: Rect,
        content_rect: ContentRect,
        rotation: SurfaceRotation,
        /// Optional local-only release of external control domains required before E1 input.
        cursor_hint: Option<(i32, i32)>,
    },
    /// Command targeted an external surface (phone/remote) and was executed
    /// synchronously within the ordered `SessionWork` executor.
    ExternalExecuted {
        result: CommandResult,
        cursor: Option<(i32, i32)>,
        /// True when focus moved to an external domain and desktop held inputs must be released first.
        release_desktop_held: bool,
    },
    /// Command hit a `SelectOnly` tile (e.g. strip thumbnail) requesting a view switch.
    ViewChanged {
        result: CommandResult,
        target_tile: TileId,
        cursor: Option<(i32, i32)>,
    },
    /// Command was deterministically rejected (`outside_tile_content`, `read_only_surface`,
    /// `surface_stale`, `surface_offline`, `human_takeover`, `focus_required`, `cross_tile_drag`).
    /// Must NEVER fall back to the local desktop.
    Rejected {
        result: CommandResult,
        release_desktop_held: bool,
    },
}

/// Narrow synchronous port injected into [`super::dispatcher::SkydiveDispatcher`]
/// when a multi-surface mosaic scene is active.
pub trait SurfaceDispatch: Send + Sync {
    /// Updates the router's view of the active [`SceneMap`] when the session pushes a new baseline.
    fn sync_scene(&self, _scene: Arc<SceneMap>) {}

    /// Pure read-only lookahead returning the local desktop `binding_key` if `parsed`
    /// is a side-effect-free pointer action landing on a local desktop tile without
    /// changing focus or domains. Used by [`SkydiveDispatcher`] to flush any open
    /// local desktop segment BEFORE executing cross-domain or focus-dependent commands (M2).
    fn peek_local_binding(&self, _parsed: &ParsedCommand, _cursor: (i32, i32)) -> Option<String> {
        None
    }

    /// Pure read-only lookahead returning `true` when `parsed` is about to leave the
    /// local desktop domain (e.g. a pointer/drag command targeting an external tile or
    /// an explicit `Release`) so [`SkydiveDispatcher`] releases local held modifiers/buttons
    /// BEFORE invoking any external side effect (M2).
    fn will_leave_local_desktop(&self, _parsed: &ParsedCommand, _cursor: (i32, i32)) -> bool {
        false
    }

    /// Evaluates `parsed` before coordinate clamping or desktop planning.
    /// Returns a final [`SurfaceRouteDecision`] (never falls back to desktop via `None`).
    fn route_command(
        &self,
        command_id: &str,
        parsed: &ParsedCommand,
        cursor: (i32, i32),
        clock: &MonotonicClock,
    ) -> SurfaceRouteDecision;

    /// Called after a local-desktop command succeeded on `tile_id`. Only pointer
    /// click/drag/press commands pass `grants_focus = true` (hover/move/scroll
    /// pass `false` so they never steal keyboard focus, M2).
    fn on_local_desktop_command_succeeded(&self, _tile_id: &TileId, _grants_focus: bool) {}

    /// Called when a local-desktop segment fails in E1 so the router clears stale
    /// keyboard focus and any active pointer-hold state instead of leaking subsequent
    /// batches to a previous focus owner (M2/M3).
    fn on_local_desktop_command_failed(&self, _tile_id: &TileId, _attempted_focus: bool) {}

    /// Releases any held keys/buttons on external control domains (e.g. before
    /// switching focus, on batch abort, or on session transition).
    fn release_external_held_inputs(&self) -> Result<usize, String> {
        Ok(0)
    }

    /// Returns the currently focused tile id, if any.
    fn active_focus(&self) -> Option<ActiveFocus> {
        None
    }
}

// ---------------------------------------------------------------------------
// Flat Skydive meta-tools: `surface_manage` + `surface_input` (§6)
// ---------------------------------------------------------------------------

/// Classification of a tool call for `session.rs` execution scheduling (§6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolScheduleClass {
    /// Concurrent read-only query (`surface_manage(op=list)`, `list_displays`, etc.).
    ReadOnly,
    /// Ordered execution inside `SessionWork` without clearing full-screen baseline
    /// (`surface_input`, semantic page actions).
    OrderedInput,
    /// Atomic scene/target transition inside `SessionWork` with input release + new IDR baseline
    /// (`surface_manage(op=focus|zoom|restore|layout|reconnect)`, `switch_display`, `focus_app`, ...).
    Transition,
}

/// Classifies a Skydive tool call by operation semantics rather than tool name alone (§6).
#[must_use]
pub fn classify_skydive_tool_call(name: &str, arguments: &Value) -> ToolScheduleClass {
    match name {
        TOOL_SURFACE_MANAGE => {
            let op = arguments
                .get("op")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase());
            match op.as_deref() {
                Some("focus" | "zoom" | "restore" | "layout" | "reconnect") => {
                    ToolScheduleClass::Transition
                }
                _ => ToolScheduleClass::ReadOnly,
            }
        }
        TOOL_SURFACE_INPUT
        | "phone_tap"
        | "phone_swipe"
        | "phone_text"
        | "phone_keyevent"
        | "remote_action"
        | "remote_takeover" => ToolScheduleClass::OrderedInput,
        "switch_display" | "focus_app" | "bind_target_window" | "focus_window" | "unfocus" => {
            ToolScheduleClass::Transition
        }
        _ => ToolScheduleClass::ReadOnly,
    }
}

/// Request payload for `surface_manage`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceManageRequest {
    pub op: String,
    pub tile: Option<String>,
    pub layout: Option<String>,
    pub region: Option<String>,
    pub rev: Option<u64>,
    pub page: Option<u32>,
}

/// Request payload for `surface_input`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceInputRequest {
    pub tile: String,
    pub token: String,
    pub op: String,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub x2: Option<f64>,
    pub y2: Option<f64>,
    pub value: Option<String>,
    pub scale: Option<f64>,
    pub duration_ms: Option<u32>,
}

/// Host controller backing [`SurfaceToolExecutor`] (`surface_manage` and `surface_input`).
pub trait SurfaceToolController: Send + Sync {
    fn manage(
        &self,
        req: SurfaceManageRequest,
    ) -> SessionFuture<'_, Result<Value, (String, String)>>;

    fn input(
        &self,
        req: SurfaceInputRequest,
    ) -> SessionFuture<'_, Result<Value, (String, String)>>;
}

/// Flat wire schema for `surface_manage` (no nested objects/arrays; survives Skydive projection).
#[must_use]
pub fn surface_manage_wire_tool() -> Value {
    json!({
        "type": "function",
        "name": TOOL_SURFACE_MANAGE,
        "description": "Manage multi-surface mosaic views. op: list | focus | zoom | restore | layout | reconnect. Always call list first to inspect tile ids, roles, focus, rev, and tokens; mutating ops require rev.",
        "parameters": {
            "type": "object",
            "properties": {
                "op": {
                    "type": "string",
                    "description": "Operation: list | focus | zoom | restore | layout | reconnect"
                },
                "tile": {
                    "type": "string",
                    "description": "Target tile short id (e.g. S1, P1, CAM1) for focus/zoom/reconnect."
                },
                "layout": {
                    "type": "string",
                    "description": "Target layout for op=layout: split | grid | strip | single."
                },
                "region": {
                    "type": "string",
                    "description": "Zoom crop preset for op=zoom: full | top | center | bottom | top_left | top_right | bottom_left | bottom_right."
                },
                "rev": {
                    "type": "integer",
                    "description": "Current scene rev returned by surface_manage(list). Required for ops other than list."
                },
                "page": {
                    "type": "integer",
                    "description": "Optional 1-based page number for op=list."
                }
            },
            "required": ["op"]
        }
    })
}

/// Flat wire schema for `surface_input` (tile + versioned token + tile-local 0..1000 coords).
#[must_use]
pub fn surface_input_wire_tool() -> Value {
    json!({
        "type": "function",
        "name": TOOL_SURFACE_INPUT,
        "description": "Send explicit targeted input to a controllable mosaic tile using tile id and token from surface_manage(list). Coordinates x/y/x2/y2 are normalized 0..1000 within that tile's active content.",
        "parameters": {
            "type": "object",
            "properties": {
                "tile": {
                    "type": "string",
                    "description": "Target tile short id (e.g. S1, P1)."
                },
                "token": {
                    "type": "string",
                    "description": "Versioned tile token from surface_manage(list)."
                },
                "op": {
                    "type": "string",
                    "description": "Input operation: tap | swipe | long_press | key | text."
                },
                "x": {
                    "type": "number",
                    "description": "Start/target X normalized 0..1000 within the tile's active content."
                },
                "y": {
                    "type": "number",
                    "description": "Start/target Y normalized 0..1000 within the tile's active content."
                },
                "x2": {
                    "type": "number",
                    "description": "Swipe end X normalized 0..1000."
                },
                "y2": {
                    "type": "number",
                    "description": "Swipe end Y normalized 0..1000."
                },
                "value": {
                    "type": "string",
                    "description": "Key name/keycode for op=key or text string for op=text."
                },
                "duration_ms": {
                    "type": "integer",
                    "description": "Optional duration in milliseconds for swipe/long_press."
                }
            },
            "required": ["tile", "token", "op"]
        }
    })
}

/// [`SkydiveToolExecutor`] exposing `surface_manage` and `surface_input`.
pub struct SurfaceToolExecutor {
    controller: Arc<dyn SurfaceToolController>,
    include_input: bool,
}

impl SurfaceToolExecutor {
    #[must_use]
    pub fn new(controller: Arc<dyn SurfaceToolController>, include_input: bool) -> Self {
        Self {
            controller,
            include_input,
        }
    }
}

impl SkydiveToolExecutor for SurfaceToolExecutor {
    fn wire_tools(&self) -> Vec<Value> {
        let mut out = vec![surface_manage_wire_tool()];
        if self.include_input {
            out.push(surface_input_wire_tool());
        }
        out
    }

    fn execute_tool<'a>(
        &'a self,
        call: SkydiveToolCallRequest,
    ) -> SessionFuture<'a, SkydiveToolExecOutcome> {
        Box::pin(async move {
            match call.name.as_str() {
                TOOL_SURFACE_MANAGE => {
                    let Some(obj) = call.arguments.as_object() else {
                        return SkydiveToolExecOutcome::failed(
                            "invalid_arguments",
                            "surface_manage arguments must be a JSON object",
                            false,
                        );
                    };
                    let Some(op) = obj
                        .get("op")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return SkydiveToolExecOutcome::failed(
                            "invalid_arguments",
                            "surface_manage requires non-empty string field 'op'",
                            false,
                        );
                    };
                    let req = SurfaceManageRequest {
                        op: op.to_ascii_lowercase(),
                        tile: obj
                            .get("tile")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty()),
                        layout: obj
                            .get("layout")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty()),
                        region: obj
                            .get("region")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty()),
                        rev: obj.get("rev").and_then(Value::as_u64),
                        page: obj
                            .get("page")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok()),
                    };
                    match self.controller.manage(req).await {
                        Ok(val) => SkydiveToolExecOutcome::succeeded_json(&val, false),
                        Err((code, msg)) => SkydiveToolExecOutcome::failed(code, msg, false),
                    }
                }
                TOOL_SURFACE_INPUT if self.include_input => {
                    let Some(obj) = call.arguments.as_object() else {
                        return SkydiveToolExecOutcome::failed(
                            "invalid_arguments",
                            "surface_input arguments must be a JSON object",
                            false,
                        );
                    };
                    let Some(tile) = obj
                        .get("tile")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return SkydiveToolExecOutcome::failed(
                            "invalid_arguments",
                            "surface_input requires non-empty string field 'tile'",
                            false,
                        );
                    };
                    let Some(token) = obj
                        .get("token")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return SkydiveToolExecOutcome::failed(
                            "invalid_arguments",
                            "surface_input requires non-empty string field 'token'",
                            false,
                        );
                    };
                    let Some(op) = obj
                        .get("op")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return SkydiveToolExecOutcome::failed(
                            "invalid_arguments",
                            "surface_input requires non-empty string field 'op'",
                            false,
                        );
                    };
                    let req = SurfaceInputRequest {
                        tile: tile.to_owned(),
                        token: token.to_owned(),
                        op: op.to_ascii_lowercase(),
                        x: obj.get("x").and_then(Value::as_f64),
                        y: obj.get("y").and_then(Value::as_f64),
                        x2: obj.get("x2").and_then(Value::as_f64),
                        y2: obj.get("y2").and_then(Value::as_f64),
                        value: obj
                            .get("value")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        scale: obj.get("scale").and_then(Value::as_f64),
                        duration_ms: obj
                            .get("duration_ms")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok()),
                    };
                    match self.controller.input(req).await {
                        Ok(val) => SkydiveToolExecOutcome::succeeded_json(&val, false),
                        Err((code, msg)) => SkydiveToolExecOutcome::failed(code, msg, false),
                    }
                }
                other => SkydiveToolExecOutcome::failed(
                    "tool_not_registered",
                    format!("SurfaceToolExecutor does not handle tool {other:?}."),
                    false,
                ),
            }
        })
    }
}

/// Computes a deterministic crop [`Rect`] inside `source_bounds` for `surface_manage(op=zoom, region=...)`.
#[must_use]
pub fn resolve_zoom_region(source_bounds: Rect, region: Option<&str>) -> Rect {
    let w = source_bounds.width.max(2);
    let h = source_bounds.height.max(2);
    let half_w = (w / 2).max(1);
    let half_h = (h / 2).max(1);
    match region
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
        .unwrap_or("full")
    {
        "top" => Rect {
            x: source_bounds.x,
            y: source_bounds.y,
            width: w,
            height: half_h,
        },
        "bottom" => Rect {
            x: source_bounds.x,
            y: source_bounds.y.saturating_add((h - half_h) as i32),
            width: w,
            height: half_h,
        },
        "center" => Rect {
            x: source_bounds.x.saturating_add(((w - half_w) / 2) as i32),
            y: source_bounds.y.saturating_add(((h - half_h) / 2) as i32),
            width: half_w,
            height: half_h,
        },
        "top_left" => Rect {
            x: source_bounds.x,
            y: source_bounds.y,
            width: half_w,
            height: half_h,
        },
        "top_right" => Rect {
            x: source_bounds.x.saturating_add((w - half_w) as i32),
            y: source_bounds.y,
            width: half_w,
            height: half_h,
        },
        "bottom_left" => Rect {
            x: source_bounds.x,
            y: source_bounds.y.saturating_add((h - half_h) as i32),
            width: half_w,
            height: half_h,
        },
        "bottom_right" => Rect {
            x: source_bounds.x.saturating_add((w - half_w) as i32),
            y: source_bounds.y.saturating_add((h - half_h) as i32),
            width: half_w,
            height: half_h,
        },
        _ => source_bounds,
    }
}

/// Validates that no two compiled tiles with the same `z` overlap in `outer` bounds
/// and that every tile stays inside `scene.canvas`.
#[must_use]
pub fn scene_has_valid_bounds(scene: &SceneMap) -> bool {
    let mut seen_ids = HashSet::new();
    for tile in scene.tiles.iter() {
        let r = tile.outer;
        if r.x.saturating_add(r.width) > scene.canvas.0
            || r.y.saturating_add(r.height) > scene.canvas.1
        {
            return false;
        }
        let c = tile.content;
        if c.width > 0
            && c.height > 0
            && (c.x < r.x
                || c.y < r.y
                || c.x.saturating_add(c.width) > r.x.saturating_add(r.width)
                || c.y.saturating_add(c.height) > r.y.saturating_add(r.height))
        {
            return false;
        }
        // In `strip` mode the main tile and its strip thumbnail share the logical TileId;
        // in other modes TileIds must be unique.
        if scene.layout != SurfaceLayoutKind::Strip && !seen_ids.insert(tile.tile.clone()) {
            return false;
        }
    }
    true
}

/// Helper building compact badge text for one tile header band (§3.2).
#[must_use]
pub fn format_tile_header_label(tile: &TileMap, is_focused: bool) -> String {
    let mut tags: Vec<&str> = Vec::new();
    if let Some(badge) = tile.status.badge_text() {
        tags.push(badge);
    }
    if tile.role == HitRole::ReadOnly && tile.status != TileStatus::HumanTakeover {
        tags.push("RO");
    } else if tile.role == HitRole::ProposalOnly {
        tags.push("PROP");
    } else if is_focused && tile.role == HitRole::Direct && tile.status == TileStatus::Live {
        tags.push("KBD");
    }
    if tags.is_empty() {
        format!("[{}: {}]", tile.tile.as_str(), tile.label)
    } else {
        format!("[{}: {} · {}]", tile.tile.as_str(), tile.label, tags.join(" · "))
    }
}

/// Compact map from tile id to its active `TileMap` (for quick lookups in compositors).
#[must_use]
pub fn index_scene_tiles(scene: &SceneMap) -> HashMap<TileId, TileMap> {
    let mut map = HashMap::new();
    for tile in scene.tiles.iter() {
        map.entry(tile.tile.clone()).or_insert_with(|| tile.clone());
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone_tile(id: &str, w: u32, h: u32, incarnation: u64, geom_rev: u64) -> TileLayoutInput {
        TileLayoutInput {
            tile: TileId::new(id),
            label: format!("Phone-{id}"),
            kind: SurfaceKind::AndroidPhone,
            binding: TileBinding {
                surface: SurfaceId::new(format!("phone:{id}")),
                domain: ControlDomain::new(format!("domain:{id}")),
                incarnation,
                geometry_rev: geom_rev,
            },
            role: HitRole::Direct,
            status: TileStatus::Live,
            transform: ViewTransform::new(SourceGeometry::full_screen(w, h)),
            z: 0,
            custom_rect: None,
            header_px: None,
        }
    }

    fn desktop_tile(id: &str, w: u32, h: u32) -> TileLayoutInput {
        TileLayoutInput {
            tile: TileId::new(id),
            label: "Desktop".to_owned(),
            kind: SurfaceKind::LocalDesktop,
            binding: TileBinding {
                surface: SurfaceId::new("display:primary"),
                domain: ControlDomain::new("local:desktop"),
                incarnation: 1,
                geometry_rev: 1,
            },
            role: HitRole::Direct,
            status: TileStatus::Live,
            transform: ViewTransform::new(SourceGeometry::full_screen(w, h)),
            z: 0,
            custom_rect: None,
            header_px: None,
        }
    }

    #[test]
    fn spec_3_2_example_1_single_phone_borderless_unprojection() {
        // §3.2 Example 1: borderless 1080x2400 -> 1280x720, content 324x720, x in [478, 802).
        let inputs = [phone_tile("P1", 1080, 2400, 1, 1)];
        let opts = SceneCompileOptions::new((1280, 720)).borderless();
        let scene = compile_scene_map(&inputs, &opts);
        assert!(scene_has_valid_bounds(&scene));
        assert_eq!(scene.tiles.len(), 1);
        let p1 = &scene.tiles[0];
        assert_eq!(
            p1.content,
            ContentRect {
                x: 478,
                y: 0,
                width: 324,
                height: 720,
            }
        );

        // Positive hit: (640, 360) -> (541, 1201).
        match scene.hit_test(640, 360, 1) {
            Hit::Input { point, ticket, .. } => {
                assert_eq!((point.x, point.y), (541, 1201));
                assert_eq!(ticket.tile, TileId::new("P1"));
            }
            other => panic!("expected Hit::Input, got {other:?}"),
        }

        // Exact letterbox boundary rejection: x=477 and x=802 MUST reject (no clamping!).
        assert_eq!(
            scene.hit_test(477, 360, 1),
            Hit::Reject {
                reason: HitRejectReason::OutsideTileContent,
                tile: Some(TileId::new("P1")),
            }
        );
        assert_eq!(
            scene.hit_test(802, 360, 1),
            Hit::Reject {
                reason: HitRejectReason::OutsideTileContent,
                tile: Some(TileId::new("P1")),
            }
        );
        assert_eq!(
            scene.hit_test(-1, 360, 1),
            Hit::Reject {
                reason: HitRejectReason::OutsideCanvas,
                tile: None,
            }
        );
    }

    #[test]
    fn spec_3_2_example_2_split_3_to_1_and_four_phones_4x1() {
        // §3.2 Example 2: 3:1 split desktop + phone on 1280x720.
        let inputs = [
            desktop_tile("S1", 1920, 1080),
            phone_tile("P1", 1080, 2400, 1, 1),
        ];
        let opts = SceneCompileOptions::new((1280, 720));
        let scene = compile_scene_map(&inputs, &opts);
        assert_eq!(scene.layout, SurfaceLayoutKind::Split);
        assert!(scene_has_valid_bounds(&scene));
        let s1 = scene.tile("S1").expect("S1");
        let p1 = scene.tile("P1").expect("P1");
        assert_eq!(
            s1.outer,
            ContentRect {
                x: 0,
                y: 0,
                width: 960,
                height: 720
            }
        );
        assert_eq!(
            p1.outer,
            ContentRect {
                x: 960,
                y: 0,
                width: 320,
                height: 720
            }
        );
        assert_eq!(
            p1.content,
            ContentRect {
                x: 963,
                y: 22,
                width: 313,
                height: 696
            }
        );

        // Positive hit: (1119, 370) -> (540, 1201).
        match scene.hit_test(1119, 370, 1) {
            Hit::Input { point, ticket, .. } => {
                assert_eq!((point.x, point.y), (540, 1201));
                assert_eq!(ticket.tile, TileId::new("P1"));
            }
            other => panic!("expected Hit::Input on P1, got {other:?}"),
        }

        // Exact boundary rejections: x=962, x=1276, y=21 (header), y=718 (bottom border).
        for (bx, by) in [(962, 370), (1276, 370), (1119, 21), (1119, 718)] {
            assert_eq!(
                scene.hit_test(bx, by, 1),
                Hit::Reject {
                    reason: HitRejectReason::OutsideTileContent,
                    tile: Some(TileId::new("P1")),
                },
                "boundary ({bx}, {by}) must reject"
            );
        }

        // Four identical portrait phones on 1280x720 MUST pick 4x1 grid, each content 313x696.
        let four = [
            phone_tile("P1", 1080, 2400, 1, 1),
            phone_tile("P2", 1080, 2400, 1, 1),
            phone_tile("P3", 1080, 2400, 1, 1),
            phone_tile("P4", 1080, 2400, 1, 1),
        ];
        let grid_scene = compile_scene_map(&four, &SceneCompileOptions::new((1280, 720)));
        assert_eq!(grid_scene.layout, SurfaceLayoutKind::Grid);
        assert_eq!(grid_scene.tiles.len(), 4);
        for (i, tile) in grid_scene.tiles.iter().enumerate() {
            assert_eq!(tile.outer.x, (i as u32) * 320);
            assert_eq!(tile.outer.width, 320);
            assert_eq!(tile.outer.height, 720);
            assert_eq!((tile.content.width, tile.content.height), (313, 696));
        }
    }

    #[test]
    fn spec_3_2_example_3_same_aspect_resolution_change_invalidates_mapping() {
        let base_inputs = [
            desktop_tile("S1", 1920, 1080),
            phone_tile("P1", 1080, 2400, 1, 1),
        ];
        let scene_1080 = compile_scene_map(&base_inputs, &SceneCompileOptions::new((1280, 720)));

        let hi_inputs = [
            desktop_tile("S1", 1920, 1080),
            phone_tile("P1", 1440, 3200, 1, 2),
        ];
        let scene_1440 = compile_scene_map(&hi_inputs, &SceneCompileOptions::new((1280, 720)));

        // Identical canvas rect, different geometry_rev and unprojected coordinates.
        assert_eq!(
            scene_1080.tile("P1").unwrap().content,
            scene_1440.tile("P1").unwrap().content
        );
        assert_ne!(
            scene_1080.tile("P1").unwrap().binding.geometry_rev,
            scene_1440.tile("P1").unwrap().binding.geometry_rev
        );

        let Hit::Input { point: p_old, .. } = scene_1080.hit_test(1119, 370, 1) else {
            panic!("expected hit on 1080");
        };
        let Hit::Input { point: p_new, .. } = scene_1440.hit_test(1119, 370, 1) else {
            panic!("expected hit on 1440");
        };
        assert_eq!((p_old.x, p_old.y), (540, 1201));
        assert_eq!((p_new.x, p_new.y), (720, 1602));
    }

    #[test]
    fn rotation_0_90_180_270_inverse_unprojection_round_trips_corners() {
        // Source ROI: 100x200 at origin (10, 20).
        let roi = Rect {
            x: 10,
            y: 20,
            width: 100,
            height: 200,
        };
        for rot in [
            SurfaceRotation::Deg0,
            SurfaceRotation::Deg90,
            SurfaceRotation::Deg180,
            SurfaceRotation::Deg270,
        ] {
            let (wr, hr) = rot.rotated_size(roi.width, roi.height);
            let mut input = phone_tile("P1", roi.width, roi.height, 1, 1);
            input.transform = ViewTransform::new(SourceGeometry {
                source_bounds: roi,
                roi,
                rotation: rot,
                display_scale_milli: 1000,
            });
            // 1:1 canvas matching rotated size with borderless chrome.
            let opts = SceneCompileOptions::new((wr, hr)).borderless();
            let scene = compile_scene_map(&[input], &opts);
            let tile = &scene.tiles[0];
            assert_eq!((tile.content.width, tile.content.height), (wr, hr));

            // Top-left presented pixel (0, 0) unrotates to exact expected corner.
            let tl = tile.unproject_canvas_point((wr, hr), 0, 0).unwrap();
            let expected_tl = match rot {
                SurfaceRotation::Deg0 => (10, 20),
                SurfaceRotation::Deg90 => (10, 20 + 199),
                SurfaceRotation::Deg180 => (10 + 99, 20 + 199),
                SurfaceRotation::Deg270 => (10 + 99, 20),
            };
            assert_eq!((tl.x, tl.y), expected_tl, "rotation {rot:?} top-left");

            // Bottom-right presented pixel (wr-1, hr-1).
            let br = tile
                .unproject_canvas_point((wr, hr), (wr - 1) as i32, (hr - 1) as i32)
                .unwrap();
            let expected_br = match rot {
                SurfaceRotation::Deg0 => (10 + 99, 20 + 199),
                SurfaceRotation::Deg90 => (10 + 99, 20),
                SurfaceRotation::Deg180 => (10, 20),
                SurfaceRotation::Deg270 => (10, 20 + 199),
            };
            assert_eq!((br.x, br.y), expected_br, "rotation {rot:?} bottom-right");
        }
    }

    #[test]
    fn readonly_offline_stale_cross_tile_and_pip_occluded_drag_rejected() {
        let mut cam = TileLayoutInput {
            tile: TileId::new("CAM1"),
            label: "Desk".to_owned(),
            kind: SurfaceKind::Camera,
            binding: TileBinding {
                surface: SurfaceId::new("camera:desk"),
                domain: ControlDomain::new("camera:desk"),
                incarnation: 1,
                geometry_rev: 1,
            },
            role: HitRole::ReadOnly,
            status: TileStatus::Live,
            transform: ViewTransform::new(SourceGeometry::full_screen(1280, 720)),
            z: 0,
            custom_rect: None,
            header_px: None,
        };
        let mut stale_phone = phone_tile("P1", 1080, 2400, 1, 1);
        stale_phone.status = TileStatus::Stale;

        let scene = compile_scene_map(
            &[desktop_tile("S1", 1920, 1080), stale_phone, cam.clone()],
            &SceneCompileOptions::new((1280, 720)),
        );

        // Positive control: desktop S1 center hits S1.
        let s1 = scene.tile("S1").unwrap();
        let s1_mid = (
            (s1.content.x + s1.content.width / 2) as i32,
            (s1.content.y + s1.content.height / 2) as i32,
        );
        assert!(matches!(scene.hit_test(s1_mid.0, s1_mid.1, 1), Hit::Input { .. }));

        // Stale P1 rejects with SurfaceStale (never falls back to S1).
        let p1 = scene.tile("P1").unwrap();
        let p1_mid = (
            (p1.content.x + p1.content.width / 2) as i32,
            (p1.content.y + p1.content.height / 2) as i32,
        );
        assert_eq!(
            scene.hit_test(p1_mid.0, p1_mid.1, 1),
            Hit::Reject {
                reason: HitRejectReason::SurfaceStale,
                tile: Some(TileId::new("P1")),
            }
        );

        // Read-only CAM1 rejects with ReadOnlySurface.
        let cam_tile = scene.tile("CAM1").unwrap();
        let cam_mid = (
            (cam_tile.content.x + cam_tile.content.width / 2) as i32,
            (cam_tile.content.y + cam_tile.content.height / 2) as i32,
        );
        assert_eq!(
            scene.hit_test(cam_mid.0, cam_mid.1, 1),
            Hit::Reject {
                reason: HitRejectReason::ReadOnlySurface,
                tile: Some(TileId::new("CAM1")),
            }
        );

        // Cross-tile drag from S1 to P1 (even if P1 is live) MUST reject with CrossTileDrag.
        let live_scene = compile_scene_map(
            &[desktop_tile("S1", 1920, 1080), phone_tile("P1", 1080, 2400, 1, 1)],
            &SceneCompileOptions::new((1280, 720)),
        );
        let s1_l = live_scene.tile("S1").unwrap();
        let p1_l = live_scene.tile("P1").unwrap();
        let a = (
            (s1_l.content.x + s1_l.content.width / 2) as i32,
            (s1_l.content.y + s1_l.content.height / 2) as i32,
        );
        let b = (
            (p1_l.content.x + p1_l.content.width / 2) as i32,
            (p1_l.content.y + p1_l.content.height / 2) as i32,
        );
        assert_eq!(
            live_scene.hit_test_drag(&[a, b], 1),
            Err((HitRejectReason::CrossTileDrag, Some(TileId::new("S1"))))
        );
        // Same-tile drag on S1 succeeds (positive control).
        assert!(
            live_scene
                .hit_test_drag(&[a, (a.0 + 20, a.1 + 10)], 1)
                .is_ok()
        );

        // Drag whose endpoints are both on S1 but segment crosses a higher-z ReadOnly PIP MUST reject.
        cam.z = 10;
        let bg = build_tile_map(
            &desktop_tile("S1", 1280, 720),
            ContentRect::full(1280, 720),
            0,
            0,
            None,
        );
        let pip = build_tile_map(
            &cam,
            ContentRect {
                x: 500,
                y: 200,
                width: 280,
                height: 200,
            },
            2,
            20,
            None,
        );
        let pip_scene = SceneMap {
            session: ControlSessionId(1),
            layout_rev: 1,
            baseline_id: 1,
            layout: SurfaceLayoutKind::Single,
            canvas: (1280, 720),
            tiles: Arc::from([bg, pip]),
        };
        // Clicking inside PIP rejects with ReadOnlySurface (never penetrates to S1 underneath!).
        assert_eq!(
            pip_scene.hit_test(600, 300, 1),
            Hit::Reject {
                reason: HitRejectReason::ReadOnlySurface,
                tile: Some(TileId::new("CAM1")),
            }
        );
        // Dragging across PIP from (400, 300) to (850, 300) rejects with OccludedDrag!
        assert_eq!(
            pip_scene.hit_test_drag(&[(400, 300), (850, 300)], 1),
            Err((HitRejectReason::OccludedDrag, Some(TileId::new("CAM1"))))
        );
        // Dragging clear of PIP at y=100 succeeds.
        assert!(pip_scene.hit_test_drag(&[(400, 100), (850, 100)], 1).is_ok());
    }

    #[test]
    fn tool_schedule_classification_distinguishes_list_input_and_transition() {
        assert_eq!(
            classify_skydive_tool_call(TOOL_SURFACE_MANAGE, &json!({"op": "list"})),
            ToolScheduleClass::ReadOnly
        );
        assert_eq!(
            classify_skydive_tool_call(TOOL_SURFACE_MANAGE, &json!({"op": "focus", "tile": "P1", "rev": 1})),
            ToolScheduleClass::Transition
        );
        assert_eq!(
            classify_skydive_tool_call(TOOL_SURFACE_MANAGE, &json!({"op": "zoom", "tile": "P1", "rev": 1})),
            ToolScheduleClass::Transition
        );
        assert_eq!(
            classify_skydive_tool_call(TOOL_SURFACE_INPUT, &json!({"tile": "P1", "token": "t", "op": "tap", "x": 500, "y": 500})),
            ToolScheduleClass::OrderedInput
        );
    }

    #[test]
    fn custom_layout_normalized_and_pixel_rects_with_z_order_pip_occlusion_and_validation() {
        let mut bg = desktop_tile("S1", 1920, 1080);
        bg.custom_rect = Some(CustomTileRect::Normalized {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        });
        bg.header_px = Some(0);
        bg.z = 0;

        let mut pip = TileLayoutInput {
            tile: TileId::new("CAM1"),
            label: "PIP".to_owned(),
            kind: SurfaceKind::Camera,
            binding: TileBinding {
                surface: SurfaceId::new("camera:pip"),
                domain: ControlDomain::new("camera:pip"),
                incarnation: 1,
                geometry_rev: 1,
            },
            role: HitRole::ReadOnly,
            status: TileStatus::Live,
            transform: ViewTransform::new(SourceGeometry::full_screen(640, 360)),
            z: 5,
            custom_rect: Some(CustomTileRect::Pixels {
                x: 900,
                y: 480,
                w: 360,
                h: 220,
            }),
            header_px: Some(18),
        };

        let mut opts = SceneCompileOptions::new((1280, 720));
        opts.layout = SurfaceLayoutKind::Custom;
        let scene = compile_scene_map_checked(&[bg.clone(), pip.clone()], &opts)
            .expect("valid custom PIP scene");
        assert_eq!(scene.layout, SurfaceLayoutKind::Custom);
        assert_eq!(scene.tile("S1").unwrap().header.height, 0);
        assert_eq!(scene.tile("CAM1").unwrap().header.height, 18);

        // Positive hit on S1 clear of PIP.
        assert!(matches!(scene.hit_test(200, 200, 1), Hit::Input { .. }));
        // Hit inside PIP outer (including its header & border) rejects ReadOnlySurface, never penetrates S1.
        assert_eq!(
            scene.hit_test(905, 485, 1),
            Hit::Reject {
                reason: HitRejectReason::ReadOnlySurface,
                tile: Some(TileId::new("CAM1")),
            }
        );
        assert_eq!(
            scene.hit_test(1050, 580, 1),
            Hit::Reject {
                reason: HitRejectReason::ReadOnlySurface,
                tile: Some(TileId::new("CAM1")),
            }
        );

        // Out-of-bounds custom rect MUST fail explicitly instead of silently clamping.
        pip.custom_rect = Some(CustomTileRect::Pixels {
            x: 1000,
            y: 600,
            w: 400,
            h: 200,
        });
        assert!(compile_scene_map_checked(&[bg.clone(), pip.clone()], &opts).is_err());

        pip.custom_rect = Some(CustomTileRect::Normalized {
            x: 0.8,
            y: 0.0,
            w: 0.3,
            h: 0.5,
        });
        assert!(compile_scene_map_checked(&[bg, pip], &opts).is_err());
    }

    #[test]
    fn split_ratio_0_1_not_overclamped_and_tool_schedule_hardened() {
        let a = TileLayoutInput {
            tile: TileId::new("A"),
            label: "Desktop".to_owned(),
            kind: SurfaceKind::LocalDesktop,
            binding: TileBinding {
                surface: SurfaceId::new("display:primary"),
                domain: ControlDomain::new("local:desktop"),
                incarnation: 1,
                geometry_rev: 1,
            },
            role: HitRole::Direct,
            status: TileStatus::Live,
            transform: ViewTransform::new(SourceGeometry::full_screen(1920, 1080)),
            z: 0,
            custom_rect: None,
            header_px: None,
        };
        let b = TileLayoutInput {
            tile: TileId::new("B"),
            label: "Phone".to_owned(),
            kind: SurfaceKind::AndroidPhone,
            binding: TileBinding {
                surface: SurfaceId::new("phone:sim-1"),
                domain: ControlDomain::new("phone:sim-1"),
                incarnation: 1,
                geometry_rev: 1,
            },
            role: HitRole::Direct,
            status: TileStatus::Live,
            transform: ViewTransform::new(SourceGeometry::full_screen(1080, 2400)),
            z: 0,
            custom_rect: None,
            header_px: None,
        };
        let mut opts = SceneCompileOptions::new((1280, 720));
        opts.layout = SurfaceLayoutKind::Split;
        opts.split_ratio = Some(0.1);
        let scene = compile_scene_map_checked(&[a.clone(), b.clone()], &opts).expect("split 0.1");
        assert_eq!(scene.tile("A").unwrap().outer.width, 128);
        assert_eq!(scene.tile("B").unwrap().outer.width, 1152);

        // R4-20: explicit split_ratio 0.05 / 0.95 must NOT be secretly clamped to 0.1 / 0.9.
        let mut wide_opts = SceneCompileOptions::new((2000, 1000));
        wide_opts.layout = SurfaceLayoutKind::Split;
        wide_opts.split_ratio = Some(0.05);
        let narrow_left = compile_scene_map_checked(&[a.clone(), b.clone()], &wide_opts)
            .expect("split 0.05");
        assert_eq!(narrow_left.tile("A").unwrap().outer.width, 100);
        assert_eq!(narrow_left.tile("B").unwrap().outer.width, 1900);

        wide_opts.split_ratio = Some(0.95);
        let wide_left = compile_scene_map_checked(&[a, b], &wide_opts).expect("split 0.95");
        assert_eq!(wide_left.tile("A").unwrap().outer.width, 1900);
        assert_eq!(wide_left.tile("B").unwrap().outer.width, 100);

        // Unknown surface_manage op must NOT enter Transition (avoid pausing video on typos).
        assert_eq!(
            classify_skydive_tool_call(TOOL_SURFACE_MANAGE, &serde_json::json!({"op": "bogus"})),
            ToolScheduleClass::ReadOnly
        );
        // Mutating phone/remote device tools must serialize as OrderedInput, never ReadOnly.
        assert_eq!(
            classify_skydive_tool_call("phone_tap", &serde_json::json!({"x": 10, "y": 20})),
            ToolScheduleClass::OrderedInput
        );
        assert_eq!(
            classify_skydive_tool_call("remote_action", &serde_json::json!({"op": "click"})),
            ToolScheduleClass::OrderedInput
        );

        // Unimplemented `pinch` / `scale` must not be advertised in `surface_input` wire schema.
        let wire = surface_input_wire_tool();
        let op_desc = wire["parameters"]["properties"]["op"]["description"]
            .as_str()
            .expect("op description");
        assert!(!op_desc.contains("pinch"));
        assert!(wire["parameters"]["properties"].get("scale").is_none());
    }
}
