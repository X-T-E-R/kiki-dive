//! Multi-display selection, authorization allowlists, pixel composition
//! (`MultiDisplayComposer`), and standard `list_displays` / `switch_display`
//! Skydive tools.
//!
//! Ported from `donors/lucky-skydive/Sources/DesktopCapture/{DisplaySelection.swift,MultiDisplayComposer.swift}`
//! and aligned with `SETTINGS_IA_REDESIGN_63A.md` §4.5:
//! - Three strategies: `main_with_strip` (default), `primary_only`, `follow_pointer`.
//! - Strict `allowed_monitor_ids` allowlist applies equally to the main viewport
//!   and the bottom thumbnail strip.
//! - Never treats `monitor_id = None` as "primary display": always resolves an
//!   explicit authorized `MonitorInfo` ID.
//! - Clicking inside the bottom thumbnail strip switches the local active display
//!   without ever forwarding the click to desktop applications.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use divekit_contract::{ContentRect, MonitorInfo, Rect};
use fast_image_resize::{
    FilterType as FirFilterType, PixelType as FirPixelType, ResizeAlg as FirResizeAlg,
    ResizeOptions as FirResizeOptions, Resizer as FirResizer,
    images::{Image as FirImage, ImageRef as FirImageRef},
};
use image::{Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use super::session::{SessionFuture, SkydiveVideoConfig};
use super::surface::{
    HitRole, SceneMap, SurfaceRotation, TileId, TileMap, TileStatus, format_tile_header_label,
};
use super::tools::{SkydiveToolCallRequest, SkydiveToolExecOutcome, SkydiveToolExecutor};

/// Multi-display streaming strategy (`SETTINGS_IA_REDESIGN_63A.md` §4.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayStrategy {
    /// Stream only one authorized primary/selected display.
    PrimaryOnly,
    /// Stream the active display above a bottom thumbnail strip of all authorized displays (default).
    #[default]
    MainWithStrip,
    /// Automatically follow the authorized display containing the pointer.
    FollowPointer,
}

impl DisplayStrategy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrimaryOnly => "primary_only",
            Self::MainWithStrip => "main_with_strip",
            Self::FollowPointer => "follow_pointer",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "primary_only" => Some(Self::PrimaryOnly),
            "main_with_strip" => Some(Self::MainWithStrip),
            "follow_pointer" => Some(Self::FollowPointer),
            _ => None,
        }
    }
}

/// Policy governing which displays Skydive may capture, composite, and control.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayPolicy {
    pub strategy: DisplayStrategy,
    /// Explicitly chosen active monitor id, if any.
    pub active_monitor_id: Option<String>,
    /// Explicit authorization allowlist. `None` allows all detected displays;
    /// `Some(vec![])` authorizes zero displays (fail-closed).
    pub allowed_monitor_ids: Option<Vec<String>>,
}

impl DisplayPolicy {
    #[must_use]
    pub fn primary_only() -> Self {
        Self {
            strategy: DisplayStrategy::PrimaryOnly,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn all_displays() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_strategy(mut self, strategy: DisplayStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    #[must_use]
    pub fn with_active_monitor(mut self, monitor_id: impl Into<String>) -> Self {
        self.active_monitor_id = Some(monitor_id.into());
        self
    }

    #[must_use]
    pub fn with_allowed_monitors<I, S>(mut self, ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_monitor_ids = Some(ids.into_iter().map(Into::into).collect());
        self
    }

    /// True when `monitor_id` is authorized under `allowed_monitor_ids`.
    #[must_use]
    pub fn is_monitor_allowed(&self, monitor_id: &str) -> bool {
        match &self.allowed_monitor_ids {
            None => true,
            Some(allowed) => allowed
                .iter()
                .any(|entry| entry.eq_ignore_ascii_case(monitor_id)),
        }
    }
}

/// Errors produced when resolving or switching displays.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum DisplaySelectionError {
    #[error("no displays were reported by the desktop topology")]
    NoDisplaysAvailable,
    #[error("no displays match the configured allowed_monitor_ids allowlist")]
    NoAuthorizedDisplays,
    #[error("display {0:?} is not authorized by allowed_monitor_ids")]
    DisplayNotAllowed(String),
    #[error("display {0:?} was not found in the active display topology")]
    DisplayNotFound(String),
}

/// Filters `monitors` through `policy.allowed_monitor_ids`, preserving topology order.
/// Both the primary viewport and thumbnail strip MUST draw strictly from this list.
#[must_use]
pub fn resolve_authorized_displays(
    monitors: &[MonitorInfo],
    policy: &DisplayPolicy,
) -> Vec<MonitorInfo> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for monitor in monitors {
        if !policy.is_monitor_allowed(&monitor.id) {
            continue;
        }
        let key = monitor.id.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(monitor.clone());
        }
    }
    out
}

/// Finds the monitor whose physical `bounds` contains `(x, y)` (supports negative
/// secondary monitor origins and portrait monitors).
#[must_use]
pub fn display_containing_point(
    monitors: &[MonitorInfo],
    x: i32,
    y: i32,
) -> Option<&MonitorInfo> {
    monitors.iter().find(|m| m.bounds.contains(x, y))
}

/// Resolves the concrete authorized active display according to `policy` and the
/// optional physical pointer position. Never returns `None` as a substitute for
/// the primary monitor.
pub fn resolve_active_display(
    monitors: &[MonitorInfo],
    pointer_pixel: Option<(i32, i32)>,
    policy: &DisplayPolicy,
) -> Result<MonitorInfo, DisplaySelectionError> {
    if monitors.is_empty() {
        return Err(DisplaySelectionError::NoDisplaysAvailable);
    }
    let authorized = resolve_authorized_displays(monitors, policy);
    if authorized.is_empty() {
        return Err(DisplaySelectionError::NoAuthorizedDisplays);
    }

    if policy.strategy == DisplayStrategy::FollowPointer
        && let Some((px, py)) = pointer_pixel
        && let Some(pointer_disp) = display_containing_point(&authorized, px, py)
    {
        return Ok(pointer_disp.clone());
    }

    if let Some(requested_id) = policy
        .active_monitor_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        if !policy.is_monitor_allowed(requested_id) {
            return Err(DisplaySelectionError::DisplayNotAllowed(
                requested_id.to_owned(),
            ));
        }
        if let Some(matched) = authorized
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(requested_id))
        {
            return Ok(matched.clone());
        }
        return Err(DisplaySelectionError::DisplayNotFound(
            requested_id.to_owned(),
        ));
    }

    if let Some(primary) = authorized.iter().find(|m| m.primary) {
        return Ok(primary.clone());
    }
    Ok(authorized[0].clone())
}

// ---------------------------------------------------------------------------
// MultiDisplayComposer (ported from `lucky-skydive/Sources/DesktopCapture/MultiDisplayComposer.swift`)
// ---------------------------------------------------------------------------

/// One thumbnail tile inside the bottom display strip.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayThumbnailSlot {
    pub display_id: String,
    pub display_name: String,
    pub bounds: Rect,
    pub scale_factor: f64,
    pub is_primary: bool,
    /// Exact top-left rectangle in composite video frame pixels.
    pub thumbnail_rect: ContentRect,
    pub is_active_primary: bool,
    pub has_mouse_pointer: bool,
}

impl DisplayThumbnailSlot {
    #[must_use]
    pub fn contains_point(&self, x: i32, y: i32) -> bool {
        if x < 0 || y < 0 {
            return false;
        }
        let ux = x as u32;
        let uy = y as u32;
        ux >= self.thumbnail_rect.x
            && uy >= self.thumbnail_rect.y
            && ux < self.thumbnail_rect.x.saturating_add(self.thumbnail_rect.width)
            && uy < self.thumbnail_rect.y.saturating_add(self.thumbnail_rect.height)
    }
}

/// Geometry & thumbnail strip metadata for `main_with_strip` composition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayStripLayout {
    pub primary_viewport_size: (u32, u32),
    pub composite_size: (u32, u32),
    pub strip_height: u32,
    pub slots: Vec<DisplayThumbnailSlot>,
}

impl DisplayStripLayout {
    /// Active content rectangle occupied by the main display viewport (above the strip).
    #[must_use]
    pub const fn primary_content_rect(&self) -> ContentRect {
        ContentRect {
            x: 0,
            y: 0,
            width: self.primary_viewport_size.0,
            height: self.primary_viewport_size.1,
        }
    }

    /// True when `(x, y)` lies anywhere in the bottom thumbnail strip area
    /// (`y >= primary_viewport_size.1`). Pointer commands inside this region must
    /// NEVER pass through to desktop applications.
    #[must_use]
    pub const fn is_in_strip_region(&self, _x: i32, y: i32) -> bool {
        self.strip_height > 0 && y >= self.primary_viewport_size.1 as i32
    }

    /// Returns the thumbnail slot hit by composite frame coordinate `(x, y)`.
    #[must_use]
    pub fn hit_test_thumbnail(&self, x: i32, y: i32) -> Option<&DisplayThumbnailSlot> {
        self.slots.iter().find(|slot| slot.contains_point(x, y))
    }

    /// Prompt summary matching `lucky-skydive`'s `DisplayStripLayout.promptDescription()`.
    #[must_use]
    pub fn prompt_description(&self) -> String {
        if self.slots.len() <= 1 {
            return String::new();
        }
        let mut lines = Vec::with_capacity(self.slots.len());
        for (idx, slot) in self.slots.iter().enumerate() {
            let r = slot.thumbnail_rect;
            let mut flags = Vec::new();
            if slot.is_active_primary {
                flags.push("ACTIVE_VIEW");
            }
            if slot.has_mouse_pointer {
                flags.push("MOUSE_DISPLAY (red outline)");
            }
            let suffix = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join(", "))
            };
            lines.push(format!(
                "- Display #{} \"{}\" (id: {}): bounds=({},{},{}x{}), thumbnail_rect=({},{},{},{}){}",
                idx + 1,
                slot.display_name,
                slot.display_id,
                slot.bounds.x,
                slot.bounds.y,
                slot.bounds.width,
                slot.bounds.height,
                r.x,
                r.y,
                r.x + r.width,
                r.y + r.height,
                suffix,
            ));
        }
        format!(
            "## Multi-Display Strip Composition\n\
             - The main viewport occupies y: 0..{}.\n\
             - A thumbnail strip of all {} authorized displays is appended at the bottom (y: {}..{}).\n\
             - A red outline marks the display containing the mouse cursor. Call `switch_display` (or click a thumbnail) to switch focus to another display.\n{}",
            self.primary_viewport_size.1,
            self.slots.len(),
            self.primary_viewport_size.1,
            self.composite_size.1,
            lines.join("\n"),
        )
    }
}

/// Composites a primary display image with a bottom thumbnail strip of all
/// authorized displays (red outline around the mouse display, cobalt outline
/// around the active primary display).
pub struct MultiDisplayComposer;

impl MultiDisplayComposer {
    /// Computes the exact primary viewport dimensions and bottom strip layout so
    /// the FINAL composited image `(cw, ch)` strictly satisfies:
    /// - `cw <= max_composite.0`, `ch <= max_composite.1` (both even, `>= 2`)
    /// - `SkydiveVideoConfig::patch_count(cw, ch) <= budget` when `max_patch_budget` is set (`B3-F9`).
    #[must_use]
    pub fn compute_layout_within(
        max_composite: (u32, u32),
        primary_source_size: (u32, u32),
        authorized_displays: &[MonitorInfo],
        active_primary_id: &str,
        pointer_display_id: Option<&str>,
        max_patch_budget: Option<u64>,
    ) -> ((u32, u32), DisplayStripLayout) {
        let (cap_w, cap_h) = match max_patch_budget {
            Some(budget) => {
                let fitted = SkydiveVideoConfig {
                    width: max_composite.0.max(2) & !1,
                    height: max_composite.1.max(2) & !1,
                    ..SkydiveVideoConfig::default()
                }
                .fit_within_patch_budget(budget);
                (fitted.width.max(2) & !1, fitted.height.max(2) & !1)
            }
            None => (max_composite.0.max(2) & !1, max_composite.1.max(2) & !1),
        };
        if authorized_displays.len() <= 1 {
            let primary_size = fit_even_aspect(
                primary_source_size.0.max(2),
                primary_source_size.1.max(2),
                cap_w,
                cap_h,
            );
            return (
                primary_size,
                DisplayStripLayout {
                    primary_viewport_size: primary_size,
                    composite_size: primary_size,
                    strip_height: 0,
                    slots: Vec::new(),
                },
            );
        }

        let max_strip = ((cap_h / 3).min(176) & !1)
            .max(24)
            .min(cap_h.saturating_sub(32) & !1);
        let desired_strip = (((f64::from(cap_h) * 0.16).round() as u32) + 1) & !1;
        let strip_h = desired_strip.clamp(24.min(max_strip), max_strip.max(2));
        let primary_max_h = cap_h.saturating_sub(strip_h).max(2) & !1;
        let primary_size = fit_even_aspect(
            primary_source_size.0.max(2),
            primary_source_size.1.max(2),
            cap_w,
            primary_max_h,
        );
        let remaining_h = cap_h.saturating_sub(primary_size.1) & !1;
        let effective_strip_h = strip_h.min(remaining_h);
        let layout = Self::compute_layout_with_strip_height(
            primary_size,
            effective_strip_h,
            authorized_displays,
            active_primary_id,
            pointer_display_id,
        );
        (primary_size, layout)
    }

    /// Computes the deterministic strip geometry, preserving even output height
    /// for I420 / OpenH264 compatibility.
    #[must_use]
    pub fn compute_layout(
        primary_size: (u32, u32),
        authorized_displays: &[MonitorInfo],
        active_primary_id: &str,
        pointer_display_id: Option<&str>,
    ) -> DisplayStripLayout {
        let (_pw, ph) = primary_size;
        if authorized_displays.len() <= 1 || primary_size.0 == 0 || ph == 0 {
            return DisplayStripLayout {
                primary_viewport_size: primary_size,
                composite_size: primary_size,
                strip_height: 0,
                slots: Vec::new(),
            };
        }
        let raw_strip = ((f64::from(ph) * 0.16).round() as u32).clamp(48, 176);
        let strip_height = (raw_strip + (raw_strip % 2)).clamp(48, 176);
        Self::compute_layout_with_strip_height(
            primary_size,
            strip_height,
            authorized_displays,
            active_primary_id,
            pointer_display_id,
        )
    }

    fn compute_layout_with_strip_height(
        primary_size: (u32, u32),
        strip_height: u32,
        authorized_displays: &[MonitorInfo],
        active_primary_id: &str,
        pointer_display_id: Option<&str>,
    ) -> DisplayStripLayout {
        let (pw, ph) = primary_size;
        if authorized_displays.len() <= 1 || pw == 0 || ph == 0 || strip_height < 16 {
            return DisplayStripLayout {
                primary_viewport_size: primary_size,
                composite_size: primary_size,
                strip_height: 0,
                slots: Vec::new(),
            };
        }

        let padding: f64 = (f64::from(strip_height) * 0.12).clamp(4.0, 12.0).floor();
        let gap: f64 = padding;
        let thumb_max_h = (f64::from(strip_height) - padding * 2.0).max(12.0);
        let count_f = authorized_displays.len() as f64;
        let available_w =
            (f64::from(pw) - padding * 2.0 - gap * (count_f - 1.0)).max(count_f * 16.0);
        let per_slot_max_w = (available_w / count_f).max(20.0);

        let mut thumb_sizes: Vec<(u32, u32)> = Vec::with_capacity(authorized_displays.len());
        for disp in authorized_displays {
            let aspect = if disp.bounds.height > 0 {
                f64::from(disp.bounds.width) / f64::from(disp.bounds.height)
            } else {
                16.0 / 9.0
            };
            let mut w = thumb_max_h * aspect;
            let mut h = thumb_max_h;
            if w > per_slot_max_w {
                w = per_slot_max_w;
                h = w / aspect.max(0.3);
            }
            let max_slot_w = pw.saturating_sub((padding as u32) * 2).max(12);
            let max_slot_h = strip_height.saturating_sub((padding as u32) * 2).max(12);
            let rw = (w.round() as u32).max(12).min(max_slot_w);
            let rh = (h.round() as u32).max(12).min(max_slot_h);
            thumb_sizes.push((rw, rh));
        }

        let total_row_w: f64 = thumb_sizes.iter().map(|(w, _)| f64::from(*w)).sum::<f64>()
            + gap * (count_f - 1.0);
        let mut cursor_x = ((f64::from(pw) - total_row_w) * 0.5).round().max(padding) as u32;
        let mut slots = Vec::with_capacity(authorized_displays.len());

        for (idx, disp) in authorized_displays.iter().enumerate() {
            let (tw, th) = thumb_sizes[idx];
            let y = ph
                + padding as u32
                + (((thumb_max_h - f64::from(th)) * 0.5).round().max(0.0) as u32);
            let rect = ContentRect {
                x: cursor_x.min(pw.saturating_sub(tw)),
                y: y.min(ph + strip_height - th),
                width: tw,
                height: th,
            };
            let display_name = if disp.primary {
                format!("Display {} (Primary)", idx + 1)
            } else {
                format!("Display {}", idx + 1)
            };
            slots.push(DisplayThumbnailSlot {
                display_id: disp.id.clone(),
                display_name,
                bounds: disp.bounds,
                scale_factor: disp.scale_factor,
                is_primary: disp.primary,
                thumbnail_rect: rect,
                is_active_primary: disp.id.eq_ignore_ascii_case(active_primary_id),
                has_mouse_pointer: pointer_display_id
                    .is_some_and(|pid| disp.id.eq_ignore_ascii_case(pid)),
            });
            cursor_x = cursor_x.saturating_add(tw).saturating_add(gap as u32);
        }

        DisplayStripLayout {
            primary_viewport_size: primary_size,
            composite_size: (pw, ph + strip_height),
            strip_height,
            slots,
        }
    }

    /// Produces a real composited RGBA image guaranteed to stay strictly within
    /// `max_composite` dimensions AND optional `max_patch_budget` (`B3-F9`).
    #[must_use]
    pub fn compose_rgba_within(
        primary_image: &RgbaImage,
        primary_display: &MonitorInfo,
        authorized_displays: &[MonitorInfo],
        thumbnails_by_id: &HashMap<String, RgbaImage>,
        pointer_display_id: Option<&str>,
        max_composite: (u32, u32),
        max_patch_budget: Option<u64>,
    ) -> Option<(RgbaImage, DisplayStripLayout)> {
        let (target_primary, layout) = Self::compute_layout_within(
            max_composite,
            primary_image.dimensions(),
            authorized_displays,
            &primary_display.id,
            pointer_display_id,
            max_patch_budget,
        );
        if layout.slots.is_empty() {
            return None;
        }
        let fitted_primary: Cow<'_, RgbaImage> = if primary_image.dimensions() == target_primary {
            Cow::Borrowed(primary_image)
        } else {
            Cow::Owned(resize_rgba_bilinear(
                primary_image,
                target_primary.0,
                target_primary.1,
            ))
        };
        Self::render_with_layout(fitted_primary.as_ref(), &layout, thumbnails_by_id)
    }

    /// Produces a real composited RGBA image (`primary` on top + dark strip with
    /// resized thumbnails and pointer/active borders at the bottom).
    #[must_use]
    pub fn compose_rgba(
        primary_image: &RgbaImage,
        primary_display: &MonitorInfo,
        authorized_displays: &[MonitorInfo],
        thumbnails_by_id: &HashMap<String, RgbaImage>,
        pointer_display_id: Option<&str>,
    ) -> Option<(RgbaImage, DisplayStripLayout)> {
        let primary_size = primary_image.dimensions();
        let layout = Self::compute_layout(
            primary_size,
            authorized_displays,
            &primary_display.id,
            pointer_display_id,
        );
        if layout.slots.is_empty() {
            return None;
        }
        Self::render_with_layout(primary_image, &layout, thumbnails_by_id)
    }

    fn render_with_layout(
        primary_image: &RgbaImage,
        layout: &DisplayStripLayout,
        thumbnails_by_id: &HashMap<String, RgbaImage>,
    ) -> Option<(RgbaImage, DisplayStripLayout)> {
        let primary_size = primary_image.dimensions();
        let (cw, ch) = layout.composite_size;
        let backdrop = Rgba([15u8, 20u8, 33u8, 255u8]);
        let mut canvas = RgbaImage::from_pixel(cw, ch, backdrop);

        // Copy primary viewport at top (y: 0..primary_h).
        let row_bytes = (primary_size.0 as usize) * 4;
        let src_raw = primary_image.as_raw();
        let dst_raw: &mut [u8] = canvas.as_mut();
        for y in 0..primary_size.1 as usize {
            let offset = y * row_bytes;
            dst_raw[offset..offset + row_bytes]
                .copy_from_slice(&src_raw[offset..offset + row_bytes]);
        }

        // 1px subtle separator line at y == primary_h.
        let sep_y = primary_size.1;
        if sep_y < ch {
            let sep_color = Rgba([58u8, 66u8, 82u8, 255u8]);
            for x in 0..cw {
                canvas.put_pixel(x, sep_y, sep_color);
            }
        }

        // Draw each authorized display thumbnail and its status outline.
        let placeholder = Rgba([41u8, 51u8, 71u8, 255u8]);
        for slot in &layout.slots {
            let r = slot.thumbnail_rect;
            if let Some(src_thumb) = thumbnails_by_id
                .get(&slot.display_id)
                .or_else(|| {
                    thumbnails_by_id
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&slot.display_id))
                        .map(|(_, v)| v)
                })
            {
                let scaled: Cow<'_, RgbaImage> =
                    if src_thumb.dimensions() == (r.width, r.height) {
                        Cow::Borrowed(src_thumb)
                    } else {
                        Cow::Owned(resize_rgba_bilinear(src_thumb, r.width, r.height))
                    };
                for dy in 0..r.height {
                    for dx in 0..r.width {
                        let px = r.x + dx;
                        let py = r.y + dy;
                        if px < cw && py < ch {
                            canvas.put_pixel(px, py, *scaled.get_pixel(dx, dy));
                        }
                    }
                }
            } else {
                for dy in 0..r.height {
                    for dx in 0..r.width {
                        let px = r.x + dx;
                        let py = r.y + dy;
                        if px < cw && py < ch {
                            canvas.put_pixel(px, py, placeholder);
                        }
                    }
                }
            }

            let (border_color, thickness): (Rgba<u8>, u32) = if slot.has_mouse_pointer {
                (Rgba([255, 59, 48, 255]), 3)
            } else if slot.is_active_primary {
                (Rgba([53, 102, 240, 255]), 2)
            } else {
                (Rgba([140, 152, 174, 255]), 1)
            };
            draw_rect_border(&mut canvas, r, border_color, thickness);
        }

        Some((canvas, layout.clone()))
    }

    /// Convenience wrapper producing tightly packed RGB24 bytes ready for
    /// [`super::session::CapturedVideoFrame::rgb24`].
    #[must_use]
    pub fn compose_rgb24(
        primary_image: &RgbaImage,
        primary_display: &MonitorInfo,
        authorized_displays: &[MonitorInfo],
        thumbnails_by_id: &HashMap<String, RgbaImage>,
        pointer_display_id: Option<&str>,
    ) -> Option<(Vec<u8>, u32, u32, DisplayStripLayout)> {
        let (rgba, layout) = Self::compose_rgba(
            primary_image,
            primary_display,
            authorized_displays,
            thumbnails_by_id,
            pointer_display_id,
        )?;
        let (w, h) = rgba.dimensions();
        let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
        for pixel in rgba.pixels() {
            rgb.push(pixel.0[0]);
            rgb.push(pixel.0[1]);
            rgb.push(pixel.0[2]);
        }
        Some((rgb, w, h, layout))
    }

    /// Renders a multi-surface mosaic [`SceneMap`] into a fixed-size RGBA canvas
    /// with crisp 2px status/focus borders, 20px high-contrast header label bands,
    /// aspect-preserved tile content, and explicit `Starting / Stale / Offline /
    /// HumanTakeover / Revoked` visual cues (§3.2 & §3.3).
    #[must_use]
    pub fn render_mosaic_rgba(
        scene: &SceneMap,
        tile_inputs: &HashMap<TileId, MosaicTileRenderInput<'_>>,
        active_focus: Option<&TileId>,
    ) -> RgbaImage {
        let (cw, ch) = (scene.canvas.0.max(2), scene.canvas.1.max(2));
        let backdrop = Rgba([12u8, 16u8, 24u8, 255u8]);
        let mut canvas = RgbaImage::from_pixel(cw, ch, backdrop);

        // Paint tiles in ascending z-order (preserving original index on tie) so
        // higher-z tiles completely occlude lower tiles including chrome & padding.
        let mut order: Vec<(usize, &TileMap)> = scene.tiles.iter().enumerate().collect();
        order.sort_by_key(|(idx, tile)| (tile.z, *idx));

        for (_, tile) in order {
            let is_focused = active_focus.is_some_and(|f| f == &tile.tile)
                && tile.role == HitRole::Direct
                && tile.status == TileStatus::Live;

            // Fill opaque outer tile region first so letterbox/header/border never leak lower tiles.
            let tile_bg = Rgba([18u8, 22u8, 30u8, 255u8]);
            fill_rect(&mut canvas, tile.outer, tile_bg);

            let input = tile_inputs.get(&tile.tile);
            render_tile_content(&mut canvas, tile, input);

            // High-contrast top header label band (when height > 0).
            if tile.header.width > 0 && tile.header.height > 0 {
                let header_bg = match tile.status {
                    TileStatus::HumanTakeover => Rgba([120, 53, 15, 255]),
                    TileStatus::Stale => Rgba([92, 58, 20, 255]),
                    TileStatus::Offline | TileStatus::Revoked => Rgba([82, 26, 32, 255]),
                    TileStatus::Starting => Rgba([36, 44, 58, 255]),
                    TileStatus::Live if is_focused => Rgba([24, 72, 148, 255]),
                    TileStatus::Live if tile.role == HitRole::ReadOnly => Rgba([30, 41, 59, 255]),
                    TileStatus::Live => Rgba([22, 29, 42, 255]),
                };
                fill_rect(&mut canvas, tile.header, header_bg);

                let full_label = format_tile_header_label(tile, is_focused);
                let label_text = if let Some(note) = input.and_then(|i| i.status_note.as_deref()) {
                    if !note.is_empty() && tile.status != TileStatus::Live {
                        format!("{full_label} {note}")
                    } else {
                        full_label
                    }
                } else {
                    full_label
                };
                let font_size = ((tile.header.height as f32) * 0.62).clamp(9.0, 14.0);
                let avail_w = tile.header.width.saturating_sub(8);
                let fitted = fit_header_text_px(&label_text, tile.tile.as_str(), font_size, avail_w);
                let text_y = tile
                    .header
                    .y
                    .saturating_add(tile.header.height.saturating_sub(font_size.ceil() as u32) / 2);
                super::ink::draw_label_text_rgba(
                    &mut canvas,
                    tile.header.x.saturating_add(4),
                    text_y,
                    font_size,
                    &fitted,
                    Rgba([244, 248, 255, 255]),
                    tile.header.x.saturating_add(tile.header.width),
                    tile.header.y.saturating_add(tile.header.height),
                );
            }

            // Crisp inner border around `outer` matching status & keyboard focus;
            // respects `tile.border_px == 0` so borderless tiles never obscure clickable content.
            if tile.border_px > 0 {
                let border_color = match tile.status {
                    TileStatus::HumanTakeover => Rgba([245, 158, 11, 255]),
                    TileStatus::Stale => Rgba([217, 119, 6, 255]),
                    TileStatus::Offline | TileStatus::Revoked => Rgba([220, 68, 76, 255]),
                    TileStatus::Starting => Rgba([100, 116, 139, 255]),
                    TileStatus::Live if is_focused => Rgba([56, 189, 248, 255]),
                    TileStatus::Live if tile.role == HitRole::SelectOnly => Rgba([140, 152, 174, 255]),
                    TileStatus::Live if tile.role == HitRole::ReadOnly => Rgba([96, 112, 136, 255]),
                    TileStatus::Live => Rgba([71, 85, 105, 255]),
                };
                let thickness = tile.border_px.min(tile.outer.width / 2).min(tile.outer.height / 2);
                draw_inner_rect_border(&mut canvas, tile.outer, border_color, thickness);
            }
        }

        canvas
    }
}

/// Per-tile pixel input supplied to [`MultiDisplayComposer::render_mosaic_rgba`].
#[derive(Clone, Copy, Debug, Default)]
pub struct MosaicTileRenderInput<'a> {
    pub image: Option<&'a RgbaImage>,
    /// Optional compact live age/status suffix (e.g. `"2.3s"`).
    pub status_note: Option<&'a str>,
}

fn render_tile_content(
    canvas: &mut RgbaImage,
    tile: &TileMap,
    input: Option<&MosaicTileRenderInput<'_>>,
) {
    let c = tile.content;
    if c.width == 0 || c.height == 0 {
        return;
    }

    let allow_pixels = !matches!(
        tile.status,
        TileStatus::Starting | TileStatus::Offline | TileStatus::Revoked
    );

    if allow_pixels
        && let Some(src_img) = input.and_then(|i| i.image)
        && src_img.width() > 0
        && src_img.height() > 0
    {
        let rotated_owned = match tile.transform.source.rotation {
            SurfaceRotation::Deg0 => None,
            SurfaceRotation::Deg90 => Some(image::imageops::rotate90(src_img)),
            SurfaceRotation::Deg180 => Some(image::imageops::rotate180(src_img)),
            SurfaceRotation::Deg270 => Some(image::imageops::rotate270(src_img)),
        };
        let oriented: &RgbaImage = rotated_owned.as_ref().unwrap_or(src_img);
        let scaled_owned = if oriented.dimensions() == (c.width, c.height) {
            None
        } else {
            Some(resize_rgba_bilinear(oriented, c.width, c.height))
        };
        let scaled: &RgbaImage = scaled_owned.as_ref().unwrap_or(oriented);
        let (cw, ch) = canvas.dimensions();
        let dim_stale = tile.status == TileStatus::Stale;
        for dy in 0..c.height {
            let py = c.y.saturating_add(dy);
            if py >= ch {
                break;
            }
            for dx in 0..c.width {
                let px = c.x.saturating_add(dx);
                if px >= cw {
                    break;
                }
                let mut pix = *scaled.get_pixel(dx, dy);
                if dim_stale {
                    // Desaturate and dim stale frames so outdated UI is unmistakably marked.
                    let luma = ((u16::from(pix.0[0]) * 3
                        + u16::from(pix.0[1]) * 6
                        + u16::from(pix.0[2]))
                        / 10) as u8;
                    pix.0[0] = (u16::from(luma) * 55 / 100) as u8;
                    pix.0[1] = (u16::from(luma) * 50 / 100) as u8;
                    pix.0[2] = (u16::from(luma) * 45 / 100) as u8;
                }
                canvas.put_pixel(px, py, pix);
            }
        }
        if tile.status == TileStatus::Stale {
            draw_center_badge(canvas, c, "STALE", Rgba([245, 180, 65, 255]));
        }
        return;
    }

    // Placeholder gray/slate block for Starting / Offline / Revoked / Stale-without-frame.
    let fill = match tile.status {
        TileStatus::Offline | TileStatus::Revoked => Rgba([34, 30, 36, 255]),
        TileStatus::Stale => Rgba([44, 38, 32, 255]),
        _ => Rgba([36, 44, 56, 255]),
    };
    fill_rect(canvas, c, fill);
    let badge = tile.status.badge_text().unwrap_or("NO SIGNAL");
    draw_center_badge(canvas, c, badge, Rgba([226, 232, 240, 255]));
}

thread_local! {
    static THREAD_RESIZER: RefCell<FirResizer> = RefCell::new(FirResizer::new());
}

/// Matches `src/frame.rs` opaque scan so alpha premultiplication is skipped on
/// fully opaque desktop frames while transparent pixels still resample cleanly.
#[inline]
fn is_fully_opaque_rgba(source: &RgbaImage) -> bool {
    const ALPHA_MASK_U64: u64 = 0xff00_0000_ff00_0000;
    let raw = source.as_raw();
    let mut blocks = raw.chunks_exact(64);
    for block in &mut blocks {
        let w0 = u64::from_le_bytes(block[0..8].try_into().unwrap_or([0u8; 8]));
        let w1 = u64::from_le_bytes(block[8..16].try_into().unwrap_or([0u8; 8]));
        let w2 = u64::from_le_bytes(block[16..24].try_into().unwrap_or([0u8; 8]));
        let w3 = u64::from_le_bytes(block[24..32].try_into().unwrap_or([0u8; 8]));
        let w4 = u64::from_le_bytes(block[32..40].try_into().unwrap_or([0u8; 8]));
        let w5 = u64::from_le_bytes(block[40..48].try_into().unwrap_or([0u8; 8]));
        let w6 = u64::from_le_bytes(block[48..56].try_into().unwrap_or([0u8; 8]));
        let w7 = u64::from_le_bytes(block[56..64].try_into().unwrap_or([0u8; 8]));
        if ((w0 & w1 & w2 & w3 & w4 & w5 & w6 & w7) & ALPHA_MASK_U64) != ALPHA_MASK_U64 {
            return false;
        }
    }
    blocks.remainder().chunks_exact(4).all(|px| px[3] == 255)
}

/// SIMD `fast_image_resize` bilinear replacement for legacy
/// `image::imageops::resize(..., FilterType::Triangle)`. Reuses a thread-local
/// `Resizer` and skips alpha premultiplication only when the source is opaque.
fn resize_rgba_bilinear(source: &RgbaImage, dst_w: u32, dst_h: u32) -> RgbaImage {
    if dst_w == 0 || dst_h == 0 {
        return RgbaImage::new(dst_w, dst_h);
    }
    let (src_w, src_h) = source.dimensions();
    if src_w == 0 || src_h == 0 {
        return RgbaImage::new(dst_w, dst_h);
    }
    let fallback = |src: &RgbaImage| {
        image::imageops::resize(
            src,
            dst_w,
            dst_h,
            image::imageops::FilterType::Triangle,
        )
    };
    let Some(total_bytes) = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|px| px.checked_mul(4))
    else {
        return fallback(source);
    };
    let mut dst_buf = vec![0u8; total_bytes];
    let Ok(mut dst) = FirImage::from_slice_u8(dst_w, dst_h, &mut dst_buf, FirPixelType::U8x4) else {
        return fallback(source);
    };
    let Ok(src_ref) = FirImageRef::new(src_w, src_h, source.as_raw(), FirPixelType::U8x4) else {
        return fallback(source);
    };
    let opaque = is_fully_opaque_rgba(source);
    let options = FirResizeOptions::new()
        .resize_alg(FirResizeAlg::Convolution(FirFilterType::Bilinear))
        .use_alpha(!opaque);
    let resized = THREAD_RESIZER.with(|cell| {
        let mut resizer = cell.borrow_mut();
        resizer.resize(&src_ref, &mut dst, &options)
    });
    if resized.is_err() {
        return fallback(source);
    }
    RgbaImage::from_raw(dst_w, dst_h, dst_buf).unwrap_or_else(|| fallback(source))
}

fn fill_rect(canvas: &mut RgbaImage, r: ContentRect, color: Rgba<u8>) {
    let (cw, ch) = canvas.dimensions();
    let x1 = r.x.saturating_add(r.width).min(cw);
    let y1 = r.y.saturating_add(r.height).min(ch);
    for y in r.y.min(ch)..y1 {
        for x in r.x.min(cw)..x1 {
            canvas.put_pixel(x, y, color);
        }
    }
}

fn draw_inner_rect_border(canvas: &mut RgbaImage, r: ContentRect, color: Rgba<u8>, thickness: u32) {
    if r.width == 0 || r.height == 0 || thickness == 0 {
        return;
    }
    let (cw, ch) = canvas.dimensions();
    let x0 = r.x.min(cw);
    let y0 = r.y.min(ch);
    let x1 = r.x.saturating_add(r.width).min(cw);
    let y1 = r.y.saturating_add(r.height).min(ch);
    for t in 0..thickness {
        let top = y0.saturating_add(t);
        let bot = y1.saturating_sub(1 + t);
        if top < y1 {
            for x in x0..x1 {
                canvas.put_pixel(x, top, color);
            }
        }
        if bot >= y0 && bot < y1 {
            for x in x0..x1 {
                canvas.put_pixel(x, bot, color);
            }
        }
        let left = x0.saturating_add(t);
        let right = x1.saturating_sub(1 + t);
        if left < x1 {
            for y in y0..y1 {
                canvas.put_pixel(left, y, color);
            }
        }
        if right >= x0 && right < x1 {
            for y in y0..y1 {
                canvas.put_pixel(right, y, color);
            }
        }
    }
}

fn draw_center_badge(canvas: &mut RgbaImage, rect: ContentRect, text: &str, fg: Rgba<u8>) {
    let font_size = 11.0_f32;
    let text_w = super::ink::measure_label_text_width(font_size, text);
    let badge_w = text_w.saturating_add(12);
    let badge_h = 18u32;
    if rect.width < badge_w || rect.height < badge_h {
        return;
    }
    let bx = rect.x + (rect.width.saturating_sub(badge_w)) / 2;
    let by = rect.y + (rect.height.saturating_sub(badge_h)) / 2;
    fill_rect(
        canvas,
        ContentRect {
            x: bx,
            y: by,
            width: badge_w,
            height: badge_h,
        },
        Rgba([14, 18, 26, 255]),
    );
    super::ink::draw_label_text_rgba(
        canvas,
        bx.saturating_add(6),
        by.saturating_add(3),
        font_size,
        text,
        fg,
        bx.saturating_add(badge_w),
        by.saturating_add(badge_h),
    );
}

fn fit_header_text_px(full: &str, tile_id: &str, font_size: f32, max_width: u32) -> String {
    if max_width == 0 {
        return String::new();
    }
    if super::ink::measure_label_text_width(font_size, full) <= max_width {
        return full.to_owned();
    }
    if let Some(dot_pos) = full.find('·') {
        let suffix = full[dot_pos..].trim();
        let compact = format!("[{tile_id} {suffix}");
        if super::ink::measure_label_text_width(font_size, &compact) <= max_width {
            return compact;
        }
    }
    let mut out = String::new();
    for ch in full.chars() {
        out.push(ch);
        if super::ink::measure_label_text_width(font_size, &out) > max_width {
            out.pop();
            break;
        }
    }
    out
}

fn draw_rect_border(canvas: &mut RgbaImage, r: ContentRect, color: Rgba<u8>, thickness: u32) {
    let (cw, ch) = canvas.dimensions();
    let x0 = r.x.saturating_sub(thickness);
    let y0 = r.y.saturating_sub(thickness);
    let x1 = r.x.saturating_add(r.width).saturating_add(thickness).min(cw);
    let y1 = r.y.saturating_add(r.height).saturating_add(thickness).min(ch);

    for t in 0..thickness {
        let top_y = y0.saturating_add(t);
        let bot_y = y1.saturating_sub(1 + t);
        for x in x0..x1 {
            if top_y < ch {
                canvas.put_pixel(x, top_y, color);
            }
            if bot_y < ch {
                canvas.put_pixel(x, bot_y, color);
            }
        }
        let left_x = x0.saturating_add(t);
        let right_x = x1.saturating_sub(1 + t);
        for y in y0..y1 {
            if left_x < cw {
                canvas.put_pixel(left_x, y, color);
            }
            if right_x < cw {
                canvas.put_pixel(right_x, y, color);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Standard `list_displays` / `switch_display` tool declarations & executor
// ---------------------------------------------------------------------------

/// Receipt returned after safely switching the active display (release held
/// inputs -> invalidate old frames -> rebind physical bounds & observation_id).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplaySwitchReceipt {
    pub display_id: String,
    pub bounds: Rect,
    pub observation_id: u64,
    pub frame_width: u32,
    pub frame_height: u32,
    pub released_inputs_count: usize,
}

/// Snapshot of display topology and current policy returned by [`DisplayController`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayListSnapshot {
    pub strategy: DisplayStrategy,
    pub active_display_id: Option<String>,
    pub pointer_display_id: Option<String>,
    pub allowed_monitor_ids: Option<Vec<String>>,
    pub displays: Vec<MonitorInfo>,
}

/// Host port backing `list_displays` and `switch_display` (implemented by the
/// live session coordinator or tests).
pub trait DisplayController: Send + Sync {
    fn list_displays(&self) -> SessionFuture<'_, Result<DisplayListSnapshot, String>>;
    fn switch_display(
        &self,
        display_id: String,
    ) -> SessionFuture<'_, Result<DisplaySwitchReceipt, String>>;
}

/// Pre-projected flat Skydive wire tool declaration for `list_displays`.
#[must_use]
pub fn list_displays_wire_tool() -> Value {
    json!({
        "type": "function",
        "name": "list_displays",
        "description": "List authorized displays with their physical bounds, scale factor, primary status, active view flag, and mouse pointer location.",
        "parameters": {
            "type": "object",
            "properties": {},
            "required": []
        }
    })
}

/// Pre-projected flat Skydive wire tool declaration for `switch_display`.
#[must_use]
pub fn switch_display_wire_tool() -> Value {
    json!({
        "type": "function",
        "name": "switch_display",
        "description": "Switch the active Skydive primary display viewport to another authorized display_id. Releases held inputs, invalidates prior frames, and rebinds bounds before resuming.",
        "parameters": {
            "type": "object",
            "properties": {
                "display_id": {
                    "type": "string",
                    "description": "Exact authorized display id returned by list_displays."
                }
            },
            "required": ["display_id"]
        }
    })
}

fn fit_even_aspect(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let max_w = max_w.max(2) & !1;
    let max_h = max_h.max(2) & !1;
    let sx = f64::from(max_w) / f64::from(src_w.max(1));
    let sy = f64::from(max_h) / f64::from(src_h.max(1));
    let scale = sx.min(sy).min(1.0);
    let w = (((f64::from(src_w) * scale).floor() as u32) & !1).clamp(2, max_w);
    let h = (((f64::from(src_h) * scale).floor() as u32) & !1).clamp(2, max_h);
    (w, h)
}

/// [`SkydiveToolExecutor`] implementing `list_displays` and `switch_display`.
pub struct DisplayToolExecutor {
    controller: Arc<dyn DisplayController>,
}

impl DisplayToolExecutor {
    #[must_use]
    pub fn new(controller: Arc<dyn DisplayController>) -> Self {
        Self { controller }
    }
}

impl SkydiveToolExecutor for DisplayToolExecutor {
    fn wire_tools(&self) -> Vec<Value> {
        vec![list_displays_wire_tool(), switch_display_wire_tool()]
    }

    fn execute_tool<'a>(
        &'a self,
        call: SkydiveToolCallRequest,
    ) -> SessionFuture<'a, SkydiveToolExecOutcome> {
        Box::pin(async move {
            let Some(args_obj) = call.arguments.as_object() else {
                return SkydiveToolExecOutcome::failed(
                    "invalid_arguments",
                    "Tool arguments must be a JSON object.",
                    false,
                );
            };
            match call.name.as_str() {
                "list_displays" => {
                    if !args_obj.is_empty() {
                        let extra: Vec<&str> = args_obj.keys().map(String::as_str).collect();
                        return SkydiveToolExecOutcome::failed(
                            "invalid_arguments",
                            format!("list_displays accepts no parameters; unexpected fields: {extra:?}."),
                            false,
                        );
                    }
                    match self.controller.list_displays().await {
                        Ok(snap) => {
                            let items: Vec<Value> = snap
                                .displays
                                .iter()
                                .enumerate()
                                .map(|(idx, m)| {
                                    json!({
                                        "index": idx + 1,
                                        "id": m.id,
                                        "bounds": {
                                            "x": m.bounds.x,
                                            "y": m.bounds.y,
                                            "width": m.bounds.width,
                                            "height": m.bounds.height,
                                        },
                                        "scale_factor": m.scale_factor,
                                        "primary": m.primary,
                                        "active": snap.active_display_id.as_deref()
                                            .is_some_and(|id| id.eq_ignore_ascii_case(&m.id)),
                                        "has_pointer": snap.pointer_display_id.as_deref()
                                            .is_some_and(|id| id.eq_ignore_ascii_case(&m.id)),
                                    })
                                })
                                .collect();
                            let payload = json!({
                                "strategy": snap.strategy.as_str(),
                                "active_display_id": snap.active_display_id,
                                "pointer_display_id": snap.pointer_display_id,
                                "allowed_monitor_ids": snap.allowed_monitor_ids,
                                "displays": items,
                            });
                            SkydiveToolExecOutcome::succeeded_json(&payload, true)
                        }
                        Err(err) => {
                            SkydiveToolExecOutcome::failed("list_displays_failed", err, false)
                        }
                    }
                }
                "switch_display" => {
                    for key in args_obj.keys() {
                        if key != "display_id" {
                            return SkydiveToolExecOutcome::failed(
                                "invalid_arguments",
                                format!("switch_display received unexpected parameter {key:?}."),
                                false,
                            );
                        }
                    }
                    let Some(display_id) = args_obj
                        .get("display_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                    else {
                        return SkydiveToolExecOutcome::failed(
                            "invalid_arguments",
                            "switch_display requires a non-empty string field `display_id`.",
                            false,
                        );
                    };
                    match self.controller.switch_display(display_id).await {
                        Ok(receipt) => {
                            let payload = json!({
                                "switched": true,
                                "display_id": receipt.display_id,
                                "bounds": {
                                    "x": receipt.bounds.x,
                                    "y": receipt.bounds.y,
                                    "width": receipt.bounds.width,
                                    "height": receipt.bounds.height,
                                },
                                "observation_id": receipt.observation_id,
                                "frame_width": receipt.frame_width,
                                "frame_height": receipt.frame_height,
                                "released_inputs_count": receipt.released_inputs_count,
                            });
                            SkydiveToolExecOutcome::succeeded_json(&payload, false)
                        }
                        Err(err) => {
                            let code = if err.starts_with("display_not_authorized") {
                                "display_not_authorized"
                            } else if err.starts_with("display_not_found") {
                                "display_not_found"
                            } else {
                                "switch_display_failed"
                            };
                            SkydiveToolExecOutcome::failed(code, err, false)
                        }
                    }
                }
                other => SkydiveToolExecOutcome::failed(
                    "unknown_display_tool",
                    format!("Unsupported display tool {other:?}."),
                    false,
                ),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_monitors() -> Vec<MonitorInfo> {
        vec![
            MonitorInfo {
                id: r"\\.\DISPLAY1".to_owned(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            },
            MonitorInfo {
                id: r"\\.\DISPLAY2".to_owned(),
                bounds: Rect {
                    x: -1080,
                    y: -200,
                    width: 1080,
                    height: 1920,
                },
                scale_factor: 1.25,
                primary: false,
                work_area: None,
            },
            MonitorInfo {
                id: r"\\.\DISPLAY3".to_owned(),
                bounds: Rect {
                    x: 1920,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
                scale_factor: 1.0,
                primary: false,
                work_area: None,
            },
        ]
    }

    #[test]
    fn allowlist_restricts_both_active_display_and_thumbnail_strip() {
        let monitors = sample_monitors();
        let policy = DisplayPolicy::primary_only()
            .with_strategy(DisplayStrategy::MainWithStrip)
            .with_allowed_monitors([r"\\.\DISPLAY1", r"\\.\DISPLAY2"]);
        let auth = resolve_authorized_displays(&monitors, &policy);
        assert_eq!(auth.len(), 2);
        assert!(auth.iter().all(|m| m.id != r"\\.\DISPLAY3"));

        let layout = MultiDisplayComposer::compute_layout(
            (1280, 720),
            &auth,
            r"\\.\DISPLAY1",
            Some(r"\\.\DISPLAY2"),
        );
        assert_eq!(layout.slots.len(), 2);
        assert_eq!(layout.composite_size.0 % 2, 0);
        assert_eq!(layout.composite_size.1 % 2, 0);
        assert!(layout.slots[1].has_mouse_pointer);
        assert!(layout.slots[0].is_active_primary);
        assert!(
            resolve_active_display(
                &monitors,
                None,
                &policy.clone().with_active_monitor(r"\\.\DISPLAY3")
            )
            .is_err()
        );
    }

    #[test]
    fn follow_pointer_selects_negative_origin_portrait_display() {
        let monitors = sample_monitors();
        let policy = DisplayPolicy::primary_only().with_strategy(DisplayStrategy::FollowPointer);
        let picked = resolve_active_display(&monitors, Some((-500, 400)), &policy).unwrap();
        assert_eq!(picked.id, r"\\.\DISPLAY2");
    }

    #[test]
    fn as2_cjk_label_renders_with_cosmic_text_and_zero_border_draws_no_frame() {
        use super::super::surface::{
            ControlDomain, HitRole, SceneCompileOptions, SourceGeometry, SurfaceId, SurfaceKind,
            SurfaceLayoutKind, TileBinding, TileId, TileLayoutInput, TileStatus, ViewTransform,
            compile_scene_map_checked,
        };

        let make_input = |label: &str| TileLayoutInput {
            tile: TileId::new("A"),
            label: label.to_owned(),
            kind: SurfaceKind::LocalDesktop,
            binding: TileBinding {
                surface: SurfaceId::new("display:primary"),
                domain: ControlDomain::new("local:desktop"),
                incarnation: 1,
                geometry_rev: 1,
            },
            role: HitRole::Direct,
            status: TileStatus::Live,
            transform: ViewTransform::new(SourceGeometry::full_screen(320, 180)),
            z: 0,
            custom_rect: None,
            header_px: Some(20),
        };

        let mut opts = SceneCompileOptions::new((320, 200));
        opts.layout = SurfaceLayoutKind::Single;
        opts.border_px = 0;
        opts.header_px = 20;

        let scene_zh = compile_scene_map_checked(&[make_input("主机")], &opts).expect("zh scene");
        let scene_qq = compile_scene_map_checked(&[make_input("??")], &opts).expect("qq scene");
        assert_eq!(scene_zh.tile("A").unwrap().border_px, 0);

        let content_color = Rgba([10, 80, 200, 255]);
        let img = RgbaImage::from_pixel(320, 180, content_color);
        let mut inputs = HashMap::new();
        inputs.insert(
            TileId::new("A"),
            MosaicTileRenderInput {
                image: Some(&img),
                status_note: None,
            },
        );

        let rendered_zh = MultiDisplayComposer::render_mosaic_rgba(&scene_zh, &inputs, None);
        let rendered_qq = MultiDisplayComposer::render_mosaic_rgba(&scene_qq, &inputs, None);

        // Header strip must differ from `??` fallback (proving cosmic-text renders UTF-8 CJK).
        let mut header_diffs = 0usize;
        for y in 0..20 {
            for x in 0..160 {
                if rendered_zh.get_pixel(x, y) != rendered_qq.get_pixel(x, y) {
                    header_diffs += 1;
                }
            }
        }
        assert!(
            header_diffs > 10,
            "expected UTF-8 CJK header `[A: 主机]` to render distinct pixels from `[A: ??]`, got {header_diffs} diffs"
        );

        // With `border_px = 0`, content edge pixels must NOT be overwritten by a forced 2px border!
        let content = scene_zh.tile("A").unwrap().content;
        assert_eq!(
            *rendered_zh.get_pixel(content.x, content.y + content.height / 2),
            content_color
        );
        assert_eq!(
            *rendered_zh.get_pixel(content.x + content.width - 1, content.y + content.height - 1),
            content_color
        );
    }

    fn quadrant_rgba(w: u32, h: u32, colors: [[u8; 4]; 4]) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, y| {
            let idx = (usize::from(y >= h / 2) * 2) + usize::from(x >= w / 2);
            Rgba(colors[idx])
        })
    }

    fn assert_rgb_close(actual: Rgba<u8>, expected: [u8; 4], tol: i32) {
        for ch in 0..3 {
            let a = i32::from(actual.0[ch]);
            let e = i32::from(expected[ch]);
            assert!(
                (a - e).abs() <= tol,
                "channel {ch} mismatch: got {:?}, expected {:?} (tol {tol})",
                actual,
                Rgba(expected)
            );
        }
        assert_eq!(actual.0[3], 255, "expected opaque alpha in composite");
    }

    #[test]
    fn p1_5a_fir_resize_bilinear_geometry_alpha_and_perf() {
        let src = quadrant_rgba(
            3840,
            2160,
            [
                [220, 30, 30, 255],
                [30, 200, 40, 255],
                [30, 60, 220, 255],
                [230, 230, 230, 255],
            ],
        );

        // Warm thread-local resizer once, then compare same-input FIR vs legacy Triangle.
        let warm = resize_rgba_bilinear(&src, 1600, 900);
        assert_eq!(warm.dimensions(), (1600, 900));
        std::hint::black_box(&warm);

        let mut fir_times = Vec::new();
        let mut tri_times = Vec::new();
        for _ in 0..8 {
            let t0 = std::time::Instant::now();
            let fir_out = resize_rgba_bilinear(std::hint::black_box(&src), 1600, 900);
            fir_times.push(t0.elapsed());
            std::hint::black_box(&fir_out);

            let t1 = std::time::Instant::now();
            let tri_out = image::imageops::resize(
                std::hint::black_box(&src),
                1600,
                900,
                image::imageops::FilterType::Triangle,
            );
            tri_times.push(t1.elapsed());
            std::hint::black_box(&tri_out);
        }
        fir_times.sort();
        tri_times.sort();
        let fir_p50 = fir_times[4];
        let tri_p50 = tri_times[4];
        eprintln!(
            "P1-5a 4K(3840x2160)->1600x900 p50: FIR Bilinear = {:.3} ms, imageops Triangle = {:.3} ms",
            fir_p50.as_secs_f64() * 1000.0,
            tri_p50.as_secs_f64() * 1000.0
        );

        let fir_out = resize_rgba_bilinear(&src, 1600, 900);
        let tri_out = image::imageops::resize(
            &src,
            1600,
            900,
            image::imageops::FilterType::Triangle,
        );
        assert_eq!(fir_out.dimensions(), (1600, 900));
        assert!(!fir_out.as_raw().is_empty());

        // Quadrant centers preserve orientation and source colors.
        assert_rgb_close(*fir_out.get_pixel(400, 225), [220, 30, 30, 255], 2);
        assert_rgb_close(*fir_out.get_pixel(1200, 225), [30, 200, 40, 255], 2);
        assert_rgb_close(*fir_out.get_pixel(400, 675), [30, 60, 220, 255], 2);
        assert_rgb_close(*fir_out.get_pixel(1200, 675), [230, 230, 230, 255], 2);

        let mut abs_sum = 0u64;
        for (a, b) in fir_out.as_raw().chunks_exact(4).zip(tri_out.as_raw().chunks_exact(4)) {
            for ch in 0..3 {
                abs_sum += u64::from(a[ch].abs_diff(b[ch]));
            }
        }
        let mae = abs_sum as f64 / (1600.0 * 900.0 * 3.0);
        assert!(
            mae < 5.0,
            "FIR bilinear should stay visually/structurally close to Triangle, MAE={mae}"
        );

        // Opaque fast-path detection across both 64B blocks and non-multiple tails.
        let mut small = RgbaImage::from_pixel(13, 7, Rgba([10, 20, 30, 255]));
        assert!(is_fully_opaque_rgba(&small));
        small.put_pixel(12, 6, Rgba([10, 20, 30, 254]));
        assert!(!is_fully_opaque_rgba(&small));

        // Transparent RGBA: alpha channel is preserved and premultiplied so RGB
        // from fully transparent pixels does not bleed into opaque regions.
        let alpha_src = RgbaImage::from_fn(80, 40, |x, _y| {
            if x < 40 {
                Rgba([250, 10, 10, 0])
            } else {
                Rgba([10, 20, 250, 255])
            }
        });
        assert!(!is_fully_opaque_rgba(&alpha_src));
        let scaled_alpha = resize_rgba_bilinear(&alpha_src, 37, 23);
        assert_eq!(scaled_alpha.dimensions(), (37, 23));
        let transparent_px = scaled_alpha.get_pixel(3, 11);
        assert!(transparent_px.0[3] < 20, "expected near-zero alpha, got {transparent_px:?}");
        let opaque_px = scaled_alpha.get_pixel(33, 11);
        assert!(opaque_px.0[3] > 235, "expected near-opaque alpha, got {opaque_px:?}");
        assert!(
            opaque_px.0[2] > 230,
            "opaque blue must not be contaminated by transparent red: {opaque_px:?}"
        );

        let zero_w = resize_rgba_bilinear(&src, 0, 12);
        assert_eq!(zero_w.dimensions(), (0, 12));
    }

    #[test]
    fn p1_5a_compose_rgba_within_and_render_with_layout_fir_geometry() {
        let monitors = sample_monitors();
        let max_composite = (1600, 1000);
        let max_patch_budget = Some(5000);
        let (target_primary, expected_layout) = MultiDisplayComposer::compute_layout_within(
            max_composite,
            (3840, 2160),
            &monitors,
            &monitors[0].id,
            Some(&monitors[1].id),
            max_patch_budget,
        );
        assert_ne!((3840, 2160), target_primary, "test must exercise primary resize branch");
        assert_eq!(expected_layout.slots.len(), 3);

        let primary_4k = quadrant_rgba(
            3840,
            2160,
            [
                [220, 30, 30, 255],
                [30, 200, 40, 255],
                [30, 60, 220, 255],
                [230, 230, 230, 255],
            ],
        );
        let thumb_colors = [
            [200, 100, 50, 255],
            [50, 160, 120, 255],
            [120, 90, 200, 255],
        ];
        let mut thumbs_by_id = HashMap::new();
        for (idx, disp) in monitors.iter().enumerate() {
            // Non-slot size exercises thumbnail FIR resize branch.
            thumbs_by_id.insert(
                disp.id.clone(),
                RgbaImage::from_pixel(640, 480, Rgba(thumb_colors[idx])),
            );
        }

        let (canvas, layout) = MultiDisplayComposer::compose_rgba_within(
            &primary_4k,
            &monitors[0],
            &monitors,
            &thumbs_by_id,
            Some(&monitors[1].id),
            max_composite,
            max_patch_budget,
        )
        .expect("composite produced");

        assert_eq!(canvas.dimensions(), layout.composite_size);
        assert!(layout.composite_size.0 <= max_composite.0);
        assert!(layout.composite_size.1 <= max_composite.1);
        assert_eq!(layout.primary_viewport_size, target_primary);
        assert_eq!(layout.slots.len(), 3);
        assert!(layout.slots[1].has_mouse_pointer);

        // Primary viewport preserves quadrant geometry after 4K downscale.
        let pw = layout.primary_viewport_size.0;
        let ph = layout.primary_viewport_size.1;
        assert_rgb_close(*canvas.get_pixel(pw / 4, ph / 4), [220, 30, 30, 255], 2);
        assert_rgb_close(*canvas.get_pixel(pw * 3 / 4, ph / 4), [30, 200, 40, 255], 2);
        assert_rgb_close(*canvas.get_pixel(pw / 4, ph * 3 / 4), [30, 60, 220, 255], 2);
        assert_rgb_close(*canvas.get_pixel(pw * 3 / 4, ph * 3 / 4), [230, 230, 230, 255], 2);

        // Separator line remains at y == primary_height when strip is present.
        if ph < canvas.height() {
            assert_eq!(
                *canvas.get_pixel(pw / 2, ph),
                Rgba([58, 66, 82, 255]),
                "separator line position must match layout geometry"
            );
        }

        // Thumbnail interiors contain resized per-monitor colors, not placeholders.
        for (idx, slot) in layout.slots.iter().enumerate() {
            let r = slot.thumbnail_rect;
            assert!(r.width >= 4 && r.height >= 4);
            let center = canvas.get_pixel(r.x + r.width / 2, r.y + r.height / 2);
            assert_rgb_close(*center, thumb_colors[idx], 2);
            assert_ne!(
                layout.slots[idx].thumbnail_rect.width, 0,
                "slot rect non-empty"
            );
        }

        // Same-size primary hits Cow::Borrowed (zero clone) and matches direct render.
        let primary_exact = RgbaImage::from_pixel(pw, ph, Rgba([77, 88, 99, 255]));
        let (canvas_borrowed, layout_borrowed) = MultiDisplayComposer::compose_rgba_within(
            &primary_exact,
            &monitors[0],
            &monitors,
            &thumbs_by_id,
            Some(&monitors[1].id),
            max_composite,
            max_patch_budget,
        )
        .expect("composite borrowed");
        assert_eq!(layout_borrowed.primary_viewport_size, target_primary);
        assert_eq!(pw, target_primary.0);
        assert_eq!(ph, target_primary.1);
        assert_rgb_close(*canvas_borrowed.get_pixel(pw / 2, ph / 2), [77, 88, 99, 255], 0);

        let direct = MultiDisplayComposer::render_with_layout(
            &primary_exact,
            &layout,
            &thumbs_by_id,
        )
        .expect("direct render");
        assert_eq!(canvas_borrowed, direct.0);
    }

    #[test]
    fn p1_5a_render_tile_content_fir_scaling_rotation_and_stale_geometry() {
        use super::super::surface::{
            ControlDomain, HitRole, SceneCompileOptions, SourceGeometry, SurfaceId, SurfaceKind,
            SurfaceLayoutKind, TileBinding, TileId, TileLayoutInput, TileStatus, ViewTransform,
            compile_scene_map_checked,
        };

        let make_input = || TileLayoutInput {
            tile: TileId::new("A"),
            label: "A".to_owned(),
            kind: SurfaceKind::LocalDesktop,
            binding: TileBinding {
                surface: SurfaceId::new("display:primary"),
                domain: ControlDomain::new("local:desktop"),
                incarnation: 1,
                geometry_rev: 1,
            },
            role: HitRole::Direct,
            status: TileStatus::Live,
            transform: ViewTransform::new(SourceGeometry::full_screen(1000, 700)),
            z: 0,
            custom_rect: None,
            header_px: Some(20),
        };

        let mut opts = SceneCompileOptions::new((480, 360));
        opts.layout = SurfaceLayoutKind::Single;
        opts.border_px = 2;
        let scene = compile_scene_map_checked(&[make_input()], &opts).expect("scene");
        let tile = scene.tiles[0].clone();
        let c = tile.content;
        assert!(c.width >= 40 && c.height >= 40);
        assert_ne!((c.width, c.height), (1000, 700));

        let src = quadrant_rgba(
            1000,
            700,
            [
                [210, 20, 20, 255],
                [20, 200, 30, 255],
                [20, 40, 210, 255],
                [235, 235, 235, 255],
            ],
        );

        let mut canvas = RgbaImage::from_pixel(scene.canvas.0, scene.canvas.1, Rgba([1, 2, 3, 255]));
        render_tile_content(
            &mut canvas,
            &tile,
            Some(&MosaicTileRenderInput {
                image: Some(&src),
                status_note: None,
            }),
        );
        assert_eq!(canvas.dimensions(), (scene.canvas.0, scene.canvas.1));
        assert_rgb_close(*canvas.get_pixel(c.x + c.width / 4, c.y + c.height / 4), [210, 20, 20, 255], 2);
        assert_rgb_close(*canvas.get_pixel(c.x + c.width * 3 / 4, c.y + c.height / 4), [20, 200, 30, 255], 2);
        assert_rgb_close(*canvas.get_pixel(c.x + c.width / 4, c.y + c.height * 3 / 4), [20, 40, 210, 255], 2);
        assert_rgb_close(
            *canvas.get_pixel(c.x + c.width * 3 / 4, c.y + c.height * 3 / 4),
            [235, 235, 235, 255],
            2,
        );

        // Rotation path: compare against rotated reference geometry before resize.
        let mut rot_tile = tile.clone();
        rot_tile.transform.source.rotation = SurfaceRotation::Deg90;
        let rotated_ref = image::imageops::rotate90(&src);
        let mut rot_canvas =
            RgbaImage::from_pixel(scene.canvas.0, scene.canvas.1, Rgba([1, 2, 3, 255]));
        render_tile_content(
            &mut rot_canvas,
            &rot_tile,
            Some(&MosaicTileRenderInput {
                image: Some(&src),
                status_note: None,
            }),
        );
        let rw = rotated_ref.width();
        let rh = rotated_ref.height();
        assert_rgb_close(
            *rot_canvas.get_pixel(c.x + c.width / 4, c.y + c.height / 4),
            rotated_ref.get_pixel(rw / 4, rh / 4).0,
            2,
        );
        assert_rgb_close(
            *rot_canvas.get_pixel(c.x + c.width * 3 / 4, c.y + c.height / 4),
            rotated_ref.get_pixel(rw * 3 / 4, rh / 4).0,
            2,
        );
        assert_rgb_close(
            *rot_canvas.get_pixel(c.x + c.width / 4, c.y + c.height * 3 / 4),
            rotated_ref.get_pixel(rw / 4, rh * 3 / 4).0,
            2,
        );

        // Same-size borrow path (no resize allocation) and stale dimming path.
        let exact_src = RgbaImage::from_pixel(c.width, c.height, Rgba([11, 123, 231, 255]));
        let mut exact_canvas =
            RgbaImage::from_pixel(scene.canvas.0, scene.canvas.1, Rgba([1, 2, 3, 255]));
        render_tile_content(
            &mut exact_canvas,
            &tile,
            Some(&MosaicTileRenderInput {
                image: Some(&exact_src),
                status_note: None,
            }),
        );
        assert_rgb_close(
            *exact_canvas.get_pixel(c.x + c.width / 4, c.y + c.height / 4),
            [11, 123, 231, 255],
            0,
        );

        let mut stale_tile = tile.clone();
        stale_tile.status = TileStatus::Stale;
        let mut stale_canvas =
            RgbaImage::from_pixel(scene.canvas.0, scene.canvas.1, Rgba([1, 2, 3, 255]));
        render_tile_content(
            &mut stale_canvas,
            &stale_tile,
            Some(&MosaicTileRenderInput {
                image: Some(&exact_src),
                status_note: None,
            }),
        );
        let live_px = exact_canvas.get_pixel(c.x + 3, c.y + 3);
        let stale_px = stale_canvas.get_pixel(c.x + 3, c.y + 3);
        assert!(
            stale_px.0[2] < live_px.0[2],
            "stale content must be dimmed: live={live_px:?}, stale={stale_px:?}"
        );
    }
}
