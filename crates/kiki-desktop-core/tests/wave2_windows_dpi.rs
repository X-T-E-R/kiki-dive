//! Falsifiable regression tests for Pack C / 63A §5.1 shell runtime geometry:
//! - Three-state zero-clip transparent capsule frames (Orb 52/68, Bar 280x44/296x60, Card 404x(152..520)/420x(h+16))
//! - Single-owner `SHADOW_PAD = 8` (never double-padded; ceil physical rounding at 150% / 225% DPI)
//! - Expand-from-anchor growth direction (down near top, up near bottom) without overwriting orb anchor
//! - Physical-pixel mixed-DPI monitor selection and clamping (P1-03)
//! - Explicit JSON `"position": null` on `CapsuleStateEvent` + verified hide readback (P1-01, 63A §5.1)

use kiki_desktop_core::capsule::{
    CapsuleStateEvent,
    layout::{
        COLLAPSED_SIZE, COLLAPSED_VISIBLE_SIZE, CapsuleState, EXPANDED_VISIBLE_MAX_H, EXPANDED_VISIBLE_MIN_H,
        EXPANDED_VISIBLE_SIZE, EXPANDED_W, HorizontalAnchor, MonitorWorkArea, ORB_SIZE, ORB_VISIBLE_SIZE, PhysicalRect,
        SHADOW_PAD, capsule_layout_metrics, capsule_physical_rect, capsule_physical_rect_from_origin,
        clamp_physical_rect, physical_size_for_dips, select_monitor_for_physical_rect,
    },
    verify_hidden_after_hide,
};

/// Exact mixed-DPI topology from `diffusion-audit-2026-12-22.md` P1-03:
/// primary `[0, 3840) x [0, 2080) @ 200%`, right `[3840, 7680) x [-709, 1371) @ 225%`.
fn audit_topology() -> (Vec<MonitorWorkArea>, MonitorWorkArea) {
    let primary = MonitorWorkArea::new(PhysicalRect::new(0, 0, 3840, 2080), 2.0);
    let right = MonitorWorkArea::new(PhysicalRect::new(3840, -709, 3840, 2080), 2.25);
    (vec![primary, right], primary)
}

fn assert_inside(rect: PhysicalRect, work: PhysicalRect) {
    assert!(
        i64::from(rect.x) >= i64::from(work.x),
        "rect {rect:?} left edge escaped work area {work:?}"
    );
    assert!(
        i64::from(rect.y) >= i64::from(work.y),
        "rect {rect:?} top edge escaped negative-origin work area {work:?}"
    );
    assert!(
        rect.right() <= work.right(),
        "rect {rect:?} right edge escaped work area {work:?}"
    );
    assert!(
        rect.bottom() <= work.bottom(),
        "rect {rect:?} bottom edge escaped work area {work:?}"
    );
}

fn physical_intersects(a: PhysicalRect, b: PhysicalRect) -> bool {
    let overlap_x = (a.right().min(b.right()) - i64::from(a.x).max(i64::from(b.x))).max(0);
    let overlap_y = (a.bottom().min(b.bottom()) - i64::from(a.y).max(i64::from(b.y))).max(0);
    overlap_x > 0 && overlap_y > 0
}

#[test]
fn p1_03_mixed_dpi_point_on_right_monitor_selects_right_with_zero_primary_overlap() {
    let (monitors, primary) = audit_topology();
    let right = monitors[1];

    // Physical point selection must pick the right monitor immediately.
    let point_rect = PhysicalRect::new(3900, 225, 1, 1);
    assert_eq!(
        select_monitor_for_physical_rect(&monitors, point_rect, primary),
        right
    );

    // Collapsed bar: 296 x 60 DIP at 225% => 666 x 135 physical pixels.
    let (rect, picked) = capsule_physical_rect(
        CapsuleState::Collapsed,
        HorizontalAnchor::Center,
        0.0,
        Some((3900, 225)),
        &monitors,
        primary,
    );
    assert_eq!(picked, right);
    assert_eq!(rect, PhysicalRect::new(3900, 225, 666, 135));
    assert_inside(rect, right.physical);
    assert!(rect.x >= 3840);
    assert!(!physical_intersects(rect, primary.physical));

    // Expanded card: 420 x 168 DIP at 225% => 945 x 378 physical pixels, horizontally centered
    // on the collapsed bar anchor (3900 + 333 - 472 = 3761) and clamped inside right monitor (>= 3840).
    let (expanded_rect, picked_expanded) = capsule_physical_rect(
        CapsuleState::Expanded,
        HorizontalAnchor::Center,
        0.0,
        Some((3900, 225)),
        &monitors,
        primary,
    );
    assert_eq!(picked_expanded, right);
    assert_eq!(expanded_rect, PhysicalRect::new(3840, 225, 945, 378));
    assert_inside(expanded_rect, right.physical);
    assert!(!physical_intersects(expanded_rect, primary.physical));

    assert_eq!(
        select_monitor_for_physical_rect(&monitors, rect, primary),
        right
    );
}

#[test]
fn p1_03_negative_y_drag_stays_on_right_and_clamps_above_top_to_minus_709() {
    let (monitors, primary) = audit_topology();
    let right = monitors[1];

    let (rect, picked) = capsule_physical_rect(
        CapsuleState::Collapsed,
        HorizontalAnchor::Center,
        0.0,
        Some((4200, -500)),
        &monitors,
        primary,
    );
    assert_eq!(picked, right);
    assert_eq!(rect, PhysicalRect::new(4200, -500, 666, 135));
    assert_inside(rect, right.physical);
    assert!(!physical_intersects(rect, primary.physical));

    let (clamped_top, picked_top) = capsule_physical_rect(
        CapsuleState::Collapsed,
        HorizontalAnchor::Center,
        0.0,
        Some((4200, -900)),
        &monitors,
        primary,
    );
    assert_eq!(picked_top, right);
    assert_eq!(clamped_top, PhysicalRect::new(4200, -709, 666, 135));
    assert_ne!(clamped_top.y, 0);
    assert_inside(clamped_top, right.physical);

    let (clamped_right, picked_right) = capsule_physical_rect(
        CapsuleState::Collapsed,
        HorizontalAnchor::Center,
        0.0,
        Some((7600, 100)),
        &monitors,
        primary,
    );
    assert_eq!(picked_right, right);
    assert_eq!(clamped_right, PhysicalRect::new(7014, 100, 666, 135));
    assert_inside(clamped_right, right.physical);

    let (on_primary, picked_primary) = capsule_physical_rect(
        CapsuleState::Collapsed,
        HorizontalAnchor::Center,
        0.0,
        Some((100, 100)),
        &monitors,
        primary,
    );
    assert_eq!(picked_primary, primary);
    assert_eq!(on_primary, PhysicalRect::new(100, 100, 592, 120));
    assert_inside(on_primary, primary.physical);
}

#[test]
fn p1_03_straddling_drag_refines_to_majority_physical_monitor_and_never_overlaps_primary() {
    let (monitors, primary) = audit_topology();
    let right = monitors[1];

    let (rect, picked) = capsule_physical_rect(
        CapsuleState::Collapsed,
        HorizontalAnchor::Center,
        0.0,
        Some((3835, 225)),
        &monitors,
        primary,
    );
    assert_eq!(picked, right);
    assert_eq!(rect, PhysicalRect::new(3840, 225, 666, 135));
    assert_inside(rect, right.physical);
    assert!(!physical_intersects(rect, primary.physical));
}

#[test]
fn p1_03_off_screen_drags_fall_back_to_nearest_monitor_by_physical_distance() {
    let (monitors, primary) = audit_topology();
    let right = monitors[1];

    let (above, picked_above) = capsule_physical_rect(
        CapsuleState::Collapsed,
        HorizontalAnchor::Center,
        0.0,
        Some((4200, -2000)),
        &monitors,
        primary,
    );
    assert_eq!(picked_above, right);
    assert_eq!(above, PhysicalRect::new(4200, -709, 666, 135));
    assert_inside(above, right.physical);

    let (far_right, picked_far_right) = capsule_physical_rect(
        CapsuleState::Collapsed,
        HorizontalAnchor::Center,
        0.0,
        Some((9000, 100)),
        &monitors,
        primary,
    );
    assert_eq!(picked_far_right, right);
    assert_eq!(far_right, PhysicalRect::new(7014, 100, 666, 135));
    assert_inside(far_right, right.physical);

    assert_eq!(
        select_monitor_for_physical_rect(&[], PhysicalRect::new(0, 0, 10, 10), primary),
        primary
    );

    let extreme_max = PhysicalRect::new(i32::MAX, i32::MAX, 666, 135);
    assert_eq!(
        clamp_physical_rect(extreme_max, right.physical),
        PhysicalRect::new(7014, 1236, 666, 135)
    );
}

#[test]
fn zero_clip_three_state_dimensions_and_dpi_ceil_match_63a_contract() {
    // 63A §5.1 visible sizes + single-owner SHADOW_PAD = 8 on each side.
    assert_eq!(SHADOW_PAD, 8.0);
    assert_eq!(ORB_VISIBLE_SIZE, (52.0, 52.0));
    assert_eq!(ORB_SIZE, (68.0, 68.0));
    assert_eq!(COLLAPSED_VISIBLE_SIZE, (280.0, 44.0));
    assert_eq!(COLLAPSED_SIZE, (296.0, 60.0));
    assert_eq!(EXPANDED_VISIBLE_MIN_H, 152.0);
    assert_eq!(EXPANDED_VISIBLE_MAX_H, 520.0);
    assert_eq!(EXPANDED_VISIBLE_SIZE, (404.0, 152.0));
    assert_eq!(EXPANDED_W, 420.0);

    // Exact 150% DPI check: 420 x 168 -> 630 x 252, and odd heights round UP (ceil) so 0 px clip.
    assert_eq!(physical_size_for_dips((EXPANDED_W, 168.0), 1.5), (630, 252));
    assert_eq!(physical_size_for_dips((420.0, 169.0), 1.5), (630, 254));
    assert_eq!(physical_size_for_dips(ORB_SIZE, 2.0), (136, 136));
    assert_eq!(physical_size_for_dips(COLLAPSED_SIZE, 2.25), (666, 135));
    assert_eq!(physical_size_for_dips((EXPANDED_W, 168.0), 2.25), (945, 378));

    // Metrics always report outer = visible + 16 DIP.
    let m_orb = capsule_layout_metrics(CapsuleState::Orb, 0.0, 1920.0, 1040.0);
    assert_eq!(
        (
            m_orb.visible_width_dip,
            m_orb.visible_height_dip,
            m_orb.outer_width_dip,
            m_orb.outer_height_dip
        ),
        (52.0, 52.0, 68.0, 68.0)
    );
    let m_exp = capsule_layout_metrics(CapsuleState::Expanded, 240.0, 1920.0, 1040.0);
    assert_eq!(
        (
            m_exp.visible_width_dip,
            m_exp.visible_height_dip,
            m_exp.outer_width_dip,
            m_exp.outer_height_dip
        ),
        (404.0, 240.0, 420.0, 256.0)
    );
    let m_exp_clamped_max = capsule_layout_metrics(CapsuleState::Expanded, 999.0, 1920.0, 1040.0);
    assert_eq!(
        (
            m_exp_clamped_max.visible_height_dip,
            m_exp_clamped_max.outer_height_dip
        ),
        (520.0, 536.0)
    );

    let (monitors, primary) = audit_topology();
    // Expanded height clamps to 168 and 536 in DIPs.
    let (expanded_min, _) = capsule_physical_rect(
        CapsuleState::Expanded,
        HorizontalAnchor::Center,
        1.0,
        None,
        &monitors,
        primary,
    );
    assert_eq!(expanded_min.h, 336);
    let (expanded_max, _) = capsule_physical_rect(
        CapsuleState::Expanded,
        HorizontalAnchor::Center,
        9999.0,
        None,
        &monitors,
        primary,
    );
    assert_eq!(expanded_max.h, 1072);
    assert_inside(expanded_max, primary.physical);
}

#[test]
fn expand_from_orb_origin_grows_down_near_top_and_up_near_bottom() {
    let (monitors, primary) = audit_topology();

    // Near top of primary (y = 80 px): more room below -> expands downward from top edge y = 80.
    let (exp_top, _, _) = capsule_physical_rect_from_origin(
        CapsuleState::Expanded,
        CapsuleState::Orb,
        HorizontalAnchor::Center,
        240.0,
        Some((1800, 80)),
        &monitors,
        primary,
    );
    assert_eq!(exp_top.y, 80);
    assert_inside(exp_top, primary.physical);

    // Near bottom of primary (y = 1900 px, orb bottom = 2036 px): more room above -> aligns bottom to 2036.
    let (exp_bottom, _, _) = capsule_physical_rect_from_origin(
        CapsuleState::Expanded,
        CapsuleState::Orb,
        HorizontalAnchor::Center,
        240.0,
        Some((1800, 1900)),
        &monitors,
        primary,
    );
    assert_eq!(exp_bottom.bottom(), 1900 + 136);
    assert_inside(exp_bottom, primary.physical);
}

#[test]
fn p1_01_capsule_state_event_serializes_explicit_null_position_and_verified_hide() {
    let reset = CapsuleStateEvent {
        visible: true,
        mode: CapsuleState::Orb,
        anchor: HorizontalAnchor::Center,
        position: None,
        layout_revision: 3,
        metrics: Some(capsule_layout_metrics(CapsuleState::Orb, 0.0, 1920.0, 1040.0)),
        in_screenshots: None,
    };
    let serialized = serde_json::to_string(&reset).expect("serialize reset state");
    assert!(
        serialized.contains("\"position\":null"),
        "resetting capsule position must emit explicit null, got: {serialized}"
    );
    let value = serde_json::to_value(reset).expect("serialize reset value");
    assert!(value.as_object().expect("object").contains_key("position"));
    assert!(value["position"].is_null());
    assert_eq!(value["layoutRevision"], serde_json::json!(3));
    assert_eq!(value["metrics"]["shadowPadDip"], serde_json::json!(8.0));

    // Legacy payloads remain deserializable.
    let legacy: CapsuleStateEvent =
        serde_json::from_str(r#"{"visible":true,"mode":"orb","anchor":"left"}"#)
            .expect("deserialize legacy payload");
    assert_eq!(legacy.position, None);
    assert_eq!(legacy.layout_revision, 0);
    assert_eq!(legacy.metrics, None);

    // Verified hide rejects failed hide or still-visible readback.
    assert!(verify_hidden_after_hide(Ok(()), Ok(false)).is_ok());
    assert!(verify_hidden_after_hide(Err("os err".into()), Ok(false)).is_err());
    assert!(verify_hidden_after_hide(Ok(()), Ok(true)).is_err());
}

#[test]
fn c07_expanded_drag_height_update_stays_at_dragged_origin_with_zero_jump() {
    let primary = MonitorWorkArea {
        physical: PhysicalRect::new(0, 0, 1920, 1040),
        scale_factor: 1.0,
    };
    let monitors = [primary];

    // Exact R2 counterexample: expanded card dragged to (500, 600) on 1920x1040@100%,
    // then ResizeObserver reports visible height 260 DIP (outer 420x276).
    // MUST stay at (500, 600) — zero 62px left jump, zero 216px up jump!
    let (rect, chosen, metrics) = capsule_physical_rect_from_origin(
        CapsuleState::Expanded,
        CapsuleState::Expanded,
        HorizontalAnchor::Center,
        260.0,
        Some((500, 600)),
        &monitors,
        primary,
    );
    assert_eq!(chosen, primary);
    assert_eq!(rect.x, 500, "expanded height update must not jump horizontally");
    assert_eq!(rect.y, 600, "expanded height update must not jump vertically");
    assert_eq!(rect.w, 420);
    assert_eq!(rect.h, 276);
    assert_eq!(metrics.visible_height_dip, 260.0);

    // Growing taller than remaining bottom space clamps cleanly inside work area without shifting X.
    let (clamped, _, _) = capsule_physical_rect_from_origin(
        CapsuleState::Expanded,
        CapsuleState::Expanded,
        HorizontalAnchor::Center,
        520.0,
        Some((500, 600)),
        &monitors,
        primary,
    );
    assert_eq!(clamped.x, 500);
    assert_eq!(clamped.h, 536);
    assert_eq!(clamped.y, 1040 - 536);
    assert_inside(clamped, primary.physical);
}
