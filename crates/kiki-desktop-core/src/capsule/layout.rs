//! Pure capsule layout, magnetic horizontal snapping, physical-pixel mixed-DPI
//! monitor selection, origin-aware expansion, and work-area clamping.
//!
//! Single source of truth for three-state capsule geometry (`63A §5.1`):
//! - `SHADOW_PAD = 8.0` DIP transparent margin added **once** by the host on all 4 sides.
//! - `Orb`: `52 x 52` visible / `68 x 68` outer HWND DIPs, docked at top by default.
//! - `Collapsed` (compact bar): `280 x 44` visible / `296 x 60` outer HWND DIPs, docked at bottom by default.
//! - `Expanded`: `404 x h` visible (`h` in `152..=520` DIPs) / `420 x (h + 16)` outer HWND DIPs;
//!   grows upward when more space is available above the trigger origin, or downward when more
//!   space is available below, without overwriting the trigger's saved anchor.
//! - All live window geometry and monitor selection is performed in **physical pixels** so
//!   mixed-DPI desktops with negative monitor origins never convert global origins through the
//!   wrong monitor's scale factor.

use serde::{Deserialize, Serialize};

pub const EDGE_MARGIN: f64 = 14.0;
pub const TOP_MARGIN: f64 = 14.0;
pub const BOTTOM_MARGIN: f64 = 26.0;

/// Transparent shadow padding kept around the visible capsule surface on all 4 sides.
/// Added strictly ONCE, here; the UI reports the card's visible height without it.
pub const SHADOW_PAD: f64 = 8.0;

pub const ORB_VISIBLE_SIZE: (f64, f64) = (52.0, 52.0);
/// Tight orb outer window size in DIPs: `52 x 52` visible orb + `8` shadow on each side (`68 x 68`).
pub const ORB_SIZE: (f64, f64) = (
    ORB_VISIBLE_SIZE.0 + SHADOW_PAD * 2.0,
    ORB_VISIBLE_SIZE.1 + SHADOW_PAD * 2.0,
);

pub const COLLAPSED_VISIBLE_SIZE: (f64, f64) = (280.0, 44.0);
/// Tight collapsed bar outer window size in DIPs: `280 x 44` visible bar + `8` shadow on each side (`296 x 60`).
pub const COLLAPSED_SIZE: (f64, f64) = (
    COLLAPSED_VISIBLE_SIZE.0 + SHADOW_PAD * 2.0,
    COLLAPSED_VISIBLE_SIZE.1 + SHADOW_PAD * 2.0,
);

pub const EXPANDED_VISIBLE_MIN_H: f64 = 152.0;
pub const EXPANDED_VISIBLE_MAX_H: f64 = 520.0;
pub const EXPANDED_VISIBLE_SIZE: (f64, f64) = (404.0, EXPANDED_VISIBLE_MIN_H);
/// Expanded outer window width in DIPs: `404` visible card + `8` shadow on each side (`420`).
pub const EXPANDED_W: f64 = EXPANDED_VISIBLE_SIZE.0 + SHADOW_PAD * 2.0;

/// Monitor-independent physical pixel rectangle in the Windows virtual desktop space.
///
/// `x`/`y` are signed because secondary monitors may sit at negative coordinates
/// (e.g. a 225% monitor starting at `y = -709`). Right/bottom edges are computed
/// with `i64` to avoid overflow on negative or extreme coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl PhysicalRect {
    #[must_use]
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    #[must_use]
    pub fn right(self) -> i64 {
        i64::from(self.x) + i64::from(self.w)
    }

    #[must_use]
    pub fn bottom(self) -> i64 {
        i64::from(self.y) + i64::from(self.h)
    }

    #[must_use]
    pub fn center_x(self) -> f64 {
        f64::from(self.x) + f64::from(self.w) * 0.5
    }

    /// Twice the exact horizontal center coordinate (integer arithmetic).
    fn center_x2(self) -> i128 {
        i128::from(self.x) * 2 + i128::from(self.w)
    }

    /// Twice the exact vertical center coordinate (integer arithmetic).
    fn center_y2(self) -> i128 {
        i128::from(self.y) * 2 + i128::from(self.h)
    }

    fn contains_doubled(self, px2: i128, py2: i128) -> bool {
        let left = i128::from(self.x) * 2;
        let right = left + i128::from(self.w) * 2;
        let top = i128::from(self.y) * 2;
        let bottom = top + i128::from(self.h) * 2;
        px2 >= left && px2 < right && py2 >= top && py2 < bottom
    }

    fn distance_squared_to_doubled(self, px2: i128, py2: i128) -> i128 {
        let left = i128::from(self.x) * 2;
        let right = left + i128::from(self.w) * 2;
        let top = i128::from(self.y) * 2;
        let bottom = top + i128::from(self.h) * 2;
        let dx = if px2 < left {
            left - px2
        } else if px2 > right {
            px2 - right
        } else {
            0
        };
        let dy = if py2 < top {
            top - py2
        } else if py2 > bottom {
            py2 - bottom
        } else {
            0
        };
        dx * dx + dy * dy
    }
}

/// A monitor work area described strictly in physical pixels plus its DPI scale factor.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonitorWorkArea {
    pub physical: PhysicalRect,
    pub scale_factor: f64,
}

impl MonitorWorkArea {
    #[must_use]
    pub fn new(physical: PhysicalRect, scale_factor: f64) -> Self {
        Self {
            physical,
            scale_factor: sanitize_scale_factor(scale_factor),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapsuleState {
    Orb,
    Collapsed,
    Expanded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HorizontalAnchor {
    Left,
    Center,
    Right,
}

/// The capsule's size in DIPs, with and without the shadow, for the UI to lay its content
/// out in exactly the window it got.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleLayoutMetrics {
    pub visible_width_dip: f64,
    pub visible_height_dip: f64,
    pub outer_width_dip: f64,
    pub outer_height_dip: f64,
    pub shadow_pad_dip: f64,
    pub max_visible_height_dip: f64,
}

#[must_use]
pub fn sanitize_scale_factor(scale_factor: f64) -> f64 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

/// Convert a DIP coordinate/offset to physical pixels using the target monitor's scale factor.
#[must_use]
pub fn physical_px(dips: f64, scale_factor: f64) -> i64 {
    if !dips.is_finite() {
        return 0;
    }
    (dips * sanitize_scale_factor(scale_factor)).round() as i64
}

/// Convert a DIP size to a non-zero physical pixel size on the target monitor, rounding up
/// (`ceil`) with epsilon guard so fractional DPI scales never clip 1px of content or shadow.
#[must_use]
pub fn physical_size_for_dips(size_dips: (f64, f64), scale_factor: f64) -> (u32, u32) {
    let sf = sanitize_scale_factor(scale_factor);
    let ceil_px = |v: f64| -> u32 {
        if !v.is_finite() || v <= 0.0 {
            return 1;
        }
        let scaled = v * sf;
        let px = (scaled - 1e-9).ceil().max(1.0) as i64;
        u32::try_from(px).unwrap_or(u32::MAX)
    };
    (ceil_px(size_dips.0), ceil_px(size_dips.1))
}

/// Clamp an `i64` physical coordinate back into the `i32` range without overflow.
#[must_use]
pub fn i64_to_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Compute outer HWND DIP dimensions and corresponding visible DIP metrics for `state`.
///
/// `visible_height_dip` is the card's natural height as the UI measured it (WITHOUT shadow pad).
/// This adds `SHADOW_PAD * 2.0` (`16 DIP`) strictly ONCE and clamps to the work area
/// (`work_w - 28`, `work_h - 40` for expanded).
#[must_use]
pub fn capsule_layout_metrics(
    state: CapsuleState,
    visible_height_dip: f64,
    work_w_dips: f64,
    work_h_dips: f64,
) -> CapsuleLayoutMetrics {
    let pad2 = SHADOW_PAD * 2.0;
    match state {
        CapsuleState::Orb => CapsuleLayoutMetrics {
            visible_width_dip: ORB_VISIBLE_SIZE.0,
            visible_height_dip: ORB_VISIBLE_SIZE.1,
            outer_width_dip: ORB_SIZE.0,
            outer_height_dip: ORB_SIZE.1,
            shadow_pad_dip: SHADOW_PAD,
            max_visible_height_dip: ORB_VISIBLE_SIZE.1,
        },
        CapsuleState::Collapsed => CapsuleLayoutMetrics {
            visible_width_dip: COLLAPSED_VISIBLE_SIZE.0,
            visible_height_dip: COLLAPSED_VISIBLE_SIZE.1,
            outer_width_dip: COLLAPSED_SIZE.0,
            outer_height_dip: COLLAPSED_SIZE.1,
            shadow_pad_dip: SHADOW_PAD,
            max_visible_height_dip: COLLAPSED_VISIBLE_SIZE.1,
        },
        CapsuleState::Expanded => {
            let max_outer_w = (work_w_dips - EDGE_MARGIN * 2.0).max(pad2 + 1.0);
            let outer_w = EXPANDED_W.min(max_outer_w);
            let max_outer_h = (work_h_dips - TOP_MARGIN - BOTTOM_MARGIN).max(pad2 + 1.0);
            let max_visible_h = EXPANDED_VISIBLE_MAX_H.min((max_outer_h - pad2).max(1.0));
            let requested_visible = if visible_height_dip.is_finite() && visible_height_dip > 0.0 {
                visible_height_dip.ceil()
            } else {
                EXPANDED_VISIBLE_MIN_H
            };
            let clamped_visible_h = requested_visible
                .clamp(EXPANDED_VISIBLE_MIN_H, EXPANDED_VISIBLE_MAX_H)
                .min(max_visible_h);
            let outer_h = (clamped_visible_h + pad2).min(max_outer_h);
            CapsuleLayoutMetrics {
                visible_width_dip: (outer_w - pad2).max(1.0),
                visible_height_dip: (outer_h - pad2).max(1.0),
                outer_width_dip: outer_w,
                outer_height_dip: outer_h,
                shadow_pad_dip: SHADOW_PAD,
                max_visible_height_dip: max_visible_h,
            }
        }
    }
}

/// Resolve the capsule's tight outer HWND size in DIPs for the given work-area DIP extents.
/// `visible_height_dip` is the natural visible border-box height (WITHOUT shadow pad).
#[must_use]
pub fn capsule_size_dips(
    state: CapsuleState,
    visible_height_dip: f64,
    work_w_dips: f64,
    work_h_dips: f64,
) -> (f64, f64) {
    let m = capsule_layout_metrics(state, visible_height_dip, work_w_dips, work_h_dips);
    (m.outer_width_dip, m.outer_height_dip)
}

/// Clamp a physical pixel rectangle strictly inside a physical work area.
///
/// All arithmetic is performed in `i64`/`i128` so negative origins (e.g.
/// `y = -709`) and extreme off-screen drags never overflow.
#[must_use]
pub fn clamp_physical_rect(rect: PhysicalRect, work: PhysicalRect) -> PhysicalRect {
    let work_x = i64::from(work.x);
    let work_y = i64::from(work.y);
    let work_right = work_x + i64::from(work.w);
    let work_bottom = work_y + i64::from(work.h);
    let w = i64::from(rect.w);
    let h = i64::from(rect.h);

    let x = if w >= work_right - work_x {
        work_x
    } else {
        i64::from(rect.x).clamp(work_x, work_right - w)
    };
    let y = if h >= work_bottom - work_y {
        work_y
    } else {
        i64::from(rect.y).clamp(work_y, work_bottom - h)
    };

    PhysicalRect {
        x: i64_to_i32(x),
        y: i64_to_i32(y),
        w: rect.w,
        h: rect.h,
    }
}

fn physical_intersection_area(a: PhysicalRect, b: PhysicalRect) -> i128 {
    let overlap_x = (a.right().min(b.right()) - i64::from(a.x).max(i64::from(b.x))).max(0);
    let overlap_y = (a.bottom().min(b.bottom()) - i64::from(a.y).max(i64::from(b.y))).max(0);
    i128::from(overlap_x) * i128::from(overlap_y)
}

/// Select the monitor that owns `rect` using **physical pixel** geometry:
/// 1. the monitor with the largest physical pixel intersection area with `rect`;
/// 2. when no monitor intersects `rect`, the monitor containing `rect`'s center point;
/// 3. otherwise, the monitor with the smallest physical squared Euclidean distance
///    from `rect`'s center to its work area.
///
/// Falls back to `primary_fallback` when `monitors` is empty. This never divides
/// global physical monitor origins by a monitor's scale factor, so mixed-DPI
/// desktops with negative origins cannot overlap onto the primary monitor.
#[must_use]
pub fn select_monitor_for_physical_rect(
    monitors: &[MonitorWorkArea],
    rect: PhysicalRect,
    primary_fallback: MonitorWorkArea,
) -> MonitorWorkArea {
    if monitors.is_empty() {
        return primary_fallback;
    }

    let mut best_area: i128 = 0;
    let mut best_monitor: Option<MonitorWorkArea> = None;
    for &monitor in monitors {
        let area = physical_intersection_area(rect, monitor.physical);
        if area > best_area {
            best_area = area;
            best_monitor = Some(monitor);
        }
    }
    if let Some(monitor) = best_monitor {
        return monitor;
    }

    let cx2 = rect.center_x2();
    let cy2 = rect.center_y2();
    if let Some(&monitor) = monitors
        .iter()
        .find(|monitor| monitor.physical.contains_doubled(cx2, cy2))
    {
        return monitor;
    }

    monitors
        .iter()
        .copied()
        .min_by_key(|monitor| monitor.physical.distance_squared_to_doubled(cx2, cy2))
        .unwrap_or(primary_fallback)
}

fn state_physical_size(
    state: CapsuleState,
    visible_height_dip: f64,
    monitor: MonitorWorkArea,
) -> (u32, u32) {
    let sf = sanitize_scale_factor(monitor.scale_factor);
    let work_w_dips = f64::from(monitor.physical.w) / sf;
    let work_h_dips = f64::from(monitor.physical.h) / sf;
    let (w_dips, h_dips) = capsule_size_dips(state, visible_height_dip, work_w_dips, work_h_dips);
    physical_size_for_dips((w_dips, h_dips), sf)
}

fn physical_rect_at_custom_point(
    state: CapsuleState,
    visible_height_dip: f64,
    px: i32,
    py: i32,
    monitor: MonitorWorkArea,
) -> PhysicalRect {
    let (w, h) = state_physical_size(state, visible_height_dip, monitor);
    PhysicalRect::new(px, py, w, h)
}

/// Compute the capsule's physical pixel rectangle and owning monitor while respecting
/// `origin_mode` when expanding (`63A §5.1`: expand grows upward when more space is above,
/// downward when more space is below; docked orb expands downward, docked bar expands upward).
#[must_use]
pub fn capsule_physical_rect_from_origin(
    state: CapsuleState,
    origin_mode: CapsuleState,
    anchor: HorizontalAnchor,
    visible_height_dip: f64,
    custom_physical_pos: Option<(i32, i32)>,
    monitors: &[MonitorWorkArea],
    primary: MonitorWorkArea,
) -> (PhysicalRect, MonitorWorkArea, CapsuleLayoutMetrics) {
    match custom_physical_pos {
        Some((px, py)) => {
            let point_rect = PhysicalRect::new(px, py, 1, 1);
            let mut monitor = select_monitor_for_physical_rect(monitors, point_rect, primary);
            if state == CapsuleState::Expanded && origin_mode == CapsuleState::Expanded {
                // C07: When the user already dragged the Expanded card to `(px, py)`,
                // subsequent height updates MUST anchor directly at `(px, py)` on the card's
                // current monitor (clamped inside its work area) instead of re-interpreting
                // `(px, py)` as a compact Collapsed bar and jumping left/up!
                let sf = sanitize_scale_factor(monitor.scale_factor);
                let mut metrics = capsule_layout_metrics(
                    state,
                    visible_height_dip,
                    f64::from(monitor.physical.w) / sf,
                    f64::from(monitor.physical.h) / sf,
                );
                let (mut exp_w, mut exp_h) =
                    physical_size_for_dips((metrics.outer_width_dip, metrics.outer_height_dip), sf);
                let mut rect = PhysicalRect::new(px, py, exp_w, exp_h);
                let refined = select_monitor_for_physical_rect(monitors, rect, monitor);
                if refined != monitor {
                    monitor = refined;
                    let sf_ref = sanitize_scale_factor(monitor.scale_factor);
                    metrics = capsule_layout_metrics(
                        state,
                        visible_height_dip,
                        f64::from(monitor.physical.w) / sf_ref,
                        f64::from(monitor.physical.h) / sf_ref,
                    );
                    (exp_w, exp_h) = physical_size_for_dips(
                        (metrics.outer_width_dip, metrics.outer_height_dip),
                        sf_ref,
                    );
                    rect = PhysicalRect::new(px, py, exp_w, exp_h);
                }
                return (clamp_physical_rect(rect, monitor.physical), monitor, metrics);
            }
            let trigger_mode = match origin_mode {
                CapsuleState::Orb => CapsuleState::Orb,
                CapsuleState::Collapsed | CapsuleState::Expanded => CapsuleState::Collapsed,
            };
            if state == CapsuleState::Expanded {
                let trigger_rect =
                    physical_rect_at_custom_point(trigger_mode, 0.0, px, py, monitor);
                let refined = select_monitor_for_physical_rect(monitors, trigger_rect, monitor);
                if refined != monitor {
                    monitor = refined;
                }
                let trigger_clamped = clamp_physical_rect(
                    physical_rect_at_custom_point(trigger_mode, 0.0, px, py, monitor),
                    monitor.physical,
                );
                let sf = sanitize_scale_factor(monitor.scale_factor);
                let work_w_dips = f64::from(monitor.physical.w) / sf;
                let work_h_dips = f64::from(monitor.physical.h) / sf;
                let metrics =
                    capsule_layout_metrics(state, visible_height_dip, work_w_dips, work_h_dips);
                let (exp_w, exp_h) =
                    physical_size_for_dips((metrics.outer_width_dip, metrics.outer_height_dip), sf);
                let space_above = (i64::from(trigger_clamped.y) - i64::from(monitor.physical.y)).max(0);
                let space_below = (monitor.physical.bottom() - trigger_clamped.bottom()).max(0);
                let exp_y = if space_above >= space_below {
                    // Grow upward from the trigger's bottom edge
                    trigger_clamped.bottom() - i64::from(exp_h)
                } else {
                    // Grow downward from the trigger's top edge
                    i64::from(trigger_clamped.y)
                };
                let exp_x =
                    (trigger_clamped.center_x() - f64::from(exp_w) * 0.5).round() as i64;
                let rect = PhysicalRect::new(i64_to_i32(exp_x), i64_to_i32(exp_y), exp_w, exp_h);
                return (clamp_physical_rect(rect, monitor.physical), monitor, metrics);
            }
            let mut rect = physical_rect_at_custom_point(state, visible_height_dip, px, py, monitor);
            let refined = select_monitor_for_physical_rect(monitors, rect, monitor);
            if refined != monitor {
                monitor = refined;
                rect = physical_rect_at_custom_point(state, visible_height_dip, px, py, monitor);
            }
            let sf = sanitize_scale_factor(monitor.scale_factor);
            let metrics = capsule_layout_metrics(
                state,
                visible_height_dip,
                f64::from(monitor.physical.w) / sf,
                f64::from(monitor.physical.h) / sf,
            );
            (clamp_physical_rect(rect, monitor.physical), monitor, metrics)
        }
        None => {
            let monitor = primary;
            let sf = sanitize_scale_factor(monitor.scale_factor);
            let work_w_dips = f64::from(monitor.physical.w) / sf;
            let work_h_dips = f64::from(monitor.physical.h) / sf;
            let metrics =
                capsule_layout_metrics(state, visible_height_dip, work_w_dips, work_h_dips);
            let (w_dips, h_dips) = (metrics.outer_width_dip, metrics.outer_height_dip);
            let (w, h) = physical_size_for_dips((w_dips, h_dips), sf);
            let x_dips = match anchor {
                HorizontalAnchor::Left => EDGE_MARGIN,
                HorizontalAnchor::Center => (work_w_dips - w_dips) * 0.5,
                HorizontalAnchor::Right => work_w_dips - w_dips - EDGE_MARGIN,
            };
            let y_dips = match state {
                CapsuleState::Orb => TOP_MARGIN,
                CapsuleState::Collapsed => work_h_dips - h_dips - BOTTOM_MARGIN,
                CapsuleState::Expanded => {
                    if origin_mode == CapsuleState::Orb {
                        TOP_MARGIN
                    } else {
                        work_h_dips - h_dips - BOTTOM_MARGIN
                    }
                }
            };
            let rect = PhysicalRect::new(
                i64_to_i32(i64::from(monitor.physical.x) + physical_px(x_dips, sf)),
                i64_to_i32(i64::from(monitor.physical.y) + physical_px(y_dips, sf)),
                w,
                h,
            );
            (clamp_physical_rect(rect, monitor.physical), monitor, metrics)
        }
    }
}

/// Compute the capsule's physical pixel rectangle and the monitor it belongs to.
///
/// Convenience wrapper over [`capsule_physical_rect_from_origin`] using `Collapsed` as default origin.
#[must_use]
pub fn capsule_physical_rect(
    state: CapsuleState,
    anchor: HorizontalAnchor,
    visible_height_dip: f64,
    custom_physical_pos: Option<(i32, i32)>,
    monitors: &[MonitorWorkArea],
    primary: MonitorWorkArea,
) -> (PhysicalRect, MonitorWorkArea) {
    let (rect, monitor, _) = capsule_physical_rect_from_origin(
        state,
        CapsuleState::Collapsed,
        anchor,
        visible_height_dip,
        custom_physical_pos,
        monitors,
        primary,
    );
    (rect, monitor)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the capsule docks on a 1920 x 1040 desktop at 100%.
    fn docked(
        state: CapsuleState,
        origin: CapsuleState,
        anchor: HorizontalAnchor,
        visible_height: f64,
    ) -> PhysicalRect {
        let monitor = MonitorWorkArea::new(PhysicalRect::new(0, 0, 1920, 1040), 1.0);
        capsule_physical_rect_from_origin(state, origin, anchor, visible_height, None, &[monitor], monitor).0
    }

    #[test]
    fn the_orb_docks_at_the_top_and_the_bar_at_the_bottom() {
        use CapsuleState::{Collapsed, Orb};
        let orb = docked(Orb, Orb, HorizontalAnchor::Center, 0.0);
        let bar = docked(Collapsed, Collapsed, HorizontalAnchor::Center, 0.0);
        assert_eq!(
            (f64::from(orb.y), bar.bottom()),
            (TOP_MARGIN, 1040 - BOTTOM_MARGIN as i64)
        );
        let left = docked(Collapsed, Collapsed, HorizontalAnchor::Left, 0.0);
        let right = docked(Collapsed, Collapsed, HorizontalAnchor::Right, 0.0);
        assert_eq!(
            (f64::from(left.x), right.right()),
            (EDGE_MARGIN, 1920 - EDGE_MARGIN as i64)
        );
        assert_eq!(bar.center_x(), 960.0);
    }

    #[test]
    fn the_card_grows_up_from_the_bar_and_down_from_the_orb() {
        use CapsuleState::{Collapsed, Expanded, Orb};
        let bar = docked(Collapsed, Collapsed, HorizontalAnchor::Center, 0.0);
        let card = docked(Expanded, Collapsed, HorizontalAnchor::Center, 200.0);
        assert_eq!(card.bottom(), bar.bottom());
        // The shadow's padding is added once.
        assert_eq!((card.w, card.h), (420, 216));

        let orb = docked(Orb, Orb, HorizontalAnchor::Center, 0.0);
        let card = docked(Expanded, Orb, HorizontalAnchor::Center, 240.0);
        assert_eq!((card.y, card.w, card.h), (orb.y, 420, 256));
    }

    #[test]
    fn dpi_150_percent_produces_exact_630x252_physical_px_for_min_expanded() {
        let primary = MonitorWorkArea::new(PhysicalRect::new(0, 0, 2880, 1560), 1.5);
        let (rect, _mon, metrics) = capsule_physical_rect_from_origin(
            CapsuleState::Expanded,
            CapsuleState::Collapsed,
            HorizontalAnchor::Center,
            152.0,
            None,
            &[primary],
            primary,
        );
        assert_eq!(metrics.visible_width_dip, 404.0);
        assert_eq!(metrics.visible_height_dip, 152.0);
        assert_eq!(metrics.outer_width_dip, 420.0);
        assert_eq!(metrics.outer_height_dip, 168.0);
        assert_eq!(metrics.shadow_pad_dip, 8.0);
        assert_eq!((rect.w, rect.h), (630, 252));
    }
}
