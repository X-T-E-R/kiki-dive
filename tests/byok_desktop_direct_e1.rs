#![cfg(feature = "byok")]
//! Squad B E1 deterministic verification for `DesktopDirect`:
//! pure frame/adaptive-settle/window-bounds logic, Win32 snapshot-token and
//! cursor-composition helpers, and the real Form B `DaemonServer::core_request`
//! path against an in-memory `FakeDesktop` (zero GUI windows or real input).

use std::sync::Arc;
use std::time::Duration;

use divekit_contract::{
    CaptureRequest, ClientIdentity, CoreAction, CoreIpcRequest, CoreIpcResponse,
    CursorCompositionMode, DesktopDirect, DesktopDirectCapabilities, DesktopDirectResponse,
    Envelope, ExecutionMode, GrantOwner, ImageFormat, IpcErrorCode, LeaseToken, MouseButton,
    NormPoint, ObserveViewRequest, Rect, SettleOutcome, StepOutcome, Target, WindowInfo,
    WindowStateAction,
};
use divekit_frame::{
        FrameSignature, RoiComparison, compare_roi_pixels, frame_signature_luma_mad,
    };
use kiki_dive_runtime::{
    config::AppConfig,
    control::{
        ControlConfig, ControlHandle, ControlRuntime, ControlStatus,
        desktop_ops::{
            AdaptiveSettleBaseline, AdaptiveSettleConfig, AdaptiveSettleDecision,
            AdaptiveSettleEvaluator, DesktopDirectHostMode,
        },
    },
    daemon::DaemonServer,
    desktop::{
        DesktopBackend, FakeDesktop, FocusCandidate, MonitorInfo,
        focus::{map_fractional_bounds, monitor_fractional_bounds},
    },
    models::routing::build_models,
    overlay::{
        FakeOverlay, HudPresentation, NoopOverlay, Overlay, OverlayEvent, ReviewActivation,
        TrustedPresentation,
    },
    telemetry::JsonlLedger,
};
use image::{Rgba, RgbaImage};

// ---------------------------------------------------------------------------
// Pure frame diff helpers
// ---------------------------------------------------------------------------

#[test]
fn equal_luminance_rgb_roi_change_is_not_masked_by_luma_mad() {
    // (255,0,0) and (0,130,4) quantize to the same luma under FrameSignature's
    // 256-level weight, so luma MAD is 0.0 while raw pixels differ.
    let a = RgbaImage::from_pixel(1, 1, Rgba([255, 0, 0, 255]));
    let b = RgbaImage::from_pixel(1, 1, Rgba([0, 130, 4, 255]));
    let sig_a = FrameSignature::new(&a);
    let sig_b = FrameSignature::new(&b);
    assert_eq!(frame_signature_luma_mad(&sig_a, &sig_b), 0.0, "luma-only signal is blind to equal-luminance color change");
    let bounds = Rect { x: 0, y: 0, width: 1, height: 1 };
    assert_eq!(
        compare_roi_pixels(&a, bounds, &b, bounds, bounds),
        RoiComparison::MeaningfulChange
    );
    assert_eq!(
        compare_roi_pixels(&a, bounds, &a, bounds, bounds),
        RoiComparison::Unchanged
    );
}

#[test]
fn compare_roi_pixels_geometry_mismatch_is_inconclusive() {
    let a = RgbaImage::from_pixel(4, 4, Rgba([10, 10, 10, 255]));
    let b = RgbaImage::from_pixel(4, 4, Rgba([200, 10, 10, 255]));
    let bounds = Rect { x: 0, y: 0, width: 4, height: 4 };
    let shifted = Rect { x: 1, y: 0, width: 4, height: 4 };
    assert_eq!(
        compare_roi_pixels(&a, bounds, &b, shifted, bounds),
        RoiComparison::Inconclusive
    );
    let smaller = RgbaImage::from_pixel(2, 2, Rgba([200, 10, 10, 255]));
    assert_eq!(
        compare_roi_pixels(&a, bounds, &smaller, bounds, bounds),
        RoiComparison::Inconclusive
    );
}

// ---------------------------------------------------------------------------
// Pure adaptive settle state machine
// ---------------------------------------------------------------------------

fn frame(color: [u8; 4], size: u32) -> RgbaImage {
    RgbaImage::from_pixel(size, size, Rgba(color))
}

fn baseline(size: u32, color: [u8; 4]) -> AdaptiveSettleBaseline {
    let f = frame(color, size);
    AdaptiveSettleBaseline {
        signature: FrameSignature::new(&f),
        frame: f,
        bounds: Rect { x: 0, y: 0, width: size, height: size },
        window_id: None,
        window_title: None,
        target_roi: None,
    }
}

fn sample(
    evaluator: &mut AdaptiveSettleEvaluator,
    elapsed_ms: u64,
    image: &RgbaImage,
    window_id: Option<&str>,
    window_title: Option<&str>,
) -> AdaptiveSettleDecision {
    evaluator.on_sample(
        elapsed_ms,
        FrameSignature::new(image),
        image.clone(),
        Rect { x: 0, y: 0, width: image.width(), height: image.height() },
        window_id,
        window_title,
    )
}

#[test]
fn adaptive_settle_stable_after_two_quiet_samples_and_stable_window() {
    let white = frame([255, 255, 255, 255], 8);
    let cfg = AdaptiveSettleConfig { stable_ms: 70, nochange_ms: 200, max_wait_ms: 400, sample_ms: 32 };
    let mut eval = AdaptiveSettleEvaluator::new(cfg, baseline(8, [0, 0, 0, 255]));

    let first = sample(&mut eval, 0, &white, None, None);
    assert_eq!(first.settle, None);
    assert!(first.changed);
    assert!(first.meaningful_change);

    let second = sample(&mut eval, 70, &white, None, None);
    assert_eq!(second.settle, Some(SettleOutcome::Stable));
    assert!(second.changed);
    assert!(second.meaningful_change);
    assert_eq!(second.samples, 2);
}

#[test]
fn adaptive_settle_nochange_after_nochange_window() {
    let black = frame([0, 0, 0, 255], 8);
    let cfg = AdaptiveSettleConfig { stable_ms: 70, nochange_ms: 200, max_wait_ms: 400, sample_ms: 32 };
    let mut eval = AdaptiveSettleEvaluator::new(cfg, baseline(8, [0, 0, 0, 255]));
    assert_eq!(sample(&mut eval, 0, &black, None, None).settle, None);
    assert_eq!(sample(&mut eval, 100, &black, None, None).settle, None);
    let done = sample(&mut eval, 200, &black, None, None);
    assert_eq!(done.settle, Some(SettleOutcome::NoChange));
    assert!(!done.changed);
    assert!(!done.meaningful_change);
}

#[test]
fn adaptive_settle_animating_when_motion_persists_to_max_wait() {
    let white = frame([255, 255, 255, 255], 8);
    let black = frame([0, 0, 0, 255], 8);
    let cfg = AdaptiveSettleConfig { stable_ms: 70, nochange_ms: 200, max_wait_ms: 400, sample_ms: 32 };
    let mut eval = AdaptiveSettleEvaluator::new(cfg, baseline(8, [0, 0, 0, 255]));
    let mut decision = None;
    let times = [0u64, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 400];
    for (index, t) in times.into_iter().enumerate() {
        let current = if index % 2 == 0 { &white } else { &black };
        decision = Some(sample(&mut eval, t, current, None, None));
    }
    let final_decision = decision.unwrap();
    assert_eq!(final_decision.settle, Some(SettleOutcome::Animating));
    assert_eq!(final_decision.samples, times.len() as u32);
}

#[test]
fn adaptive_settle_unknown_on_capture_failure_or_geometry_mismatch() {
    let cfg = AdaptiveSettleConfig::default();
    let mut eval = AdaptiveSettleEvaluator::new(cfg, baseline(8, [0, 0, 0, 255]));
    let failed = eval.on_capture_failure(10);
    assert_eq!(failed.settle, Some(SettleOutcome::Unknown));

    let mut eval = AdaptiveSettleEvaluator::new(cfg, baseline(8, [0, 0, 0, 255]));
    let small = frame([255, 255, 255, 255], 4);
    let mismatch = sample(&mut eval, 0, &small, None, None);
    assert_eq!(mismatch.settle, Some(SettleOutcome::Unknown));
}

#[test]
fn adaptive_settle_window_title_change_counts_as_meaningful_change() {
    let black = frame([0, 0, 0, 255], 8);
    let cfg = AdaptiveSettleConfig { stable_ms: 70, nochange_ms: 200, max_wait_ms: 400, sample_ms: 32 };
    let mut base = baseline(8, [0, 0, 0, 255]);
    base.window_id = Some("0x100".into());
    base.window_title = Some("Old".into());
    let mut eval = AdaptiveSettleEvaluator::new(cfg, base);
    let first = sample(&mut eval, 0, &black, Some("0x100"), Some("New"));
    assert!(first.window_changed);
    assert!(first.meaningful_change);
    let second = sample(&mut eval, 70, &black, Some("0x100"), Some("New"));
    assert_eq!(second.settle, Some(SettleOutcome::Stable));
}

#[test]
fn adaptive_settle_target_roi_ignores_unrelated_motion_and_sees_equal_luma_color() {
    let roi = Rect { x: 0, y: 0, width: 4, height: 4 };
    let mut base = baseline(8, [0, 0, 0, 255]);
    base.target_roi = Some(roi);
    let cfg = AdaptiveSettleConfig { stable_ms: 20, nochange_ms: 50, max_wait_ms: 200, sample_ms: 10 };
    let mut eval = AdaptiveSettleEvaluator::new(cfg, base);

    // Full-frame motion outside the target ROI is corroborating only.
    let mut unrelated = frame([0, 0, 0, 255], 8);
    for y in 0..8 {
        for x in 4..8 {
            unrelated.put_pixel(x, y, Rgba([255, 255, 255, 255]));
        }
    }
    let first = sample(&mut eval, 0, &unrelated, None, None);
    assert!(!first.changed);
    assert!(!first.meaningful_change);
    assert!(!first.roi_changed);
    assert_eq!(first.settle, None);
    let done = sample(&mut eval, 50, &unrelated, None, None);
    assert_eq!(done.settle, Some(SettleOutcome::NoChange));
    assert!(!done.meaningful_change);

    // Equal-luminance RGB change inside the ROI is still a meaningful change.
    let mut color_base = baseline(4, [255, 0, 0, 255]);
    color_base.target_roi = Some(Rect { x: 0, y: 0, width: 4, height: 4 });
    let mut color_eval = AdaptiveSettleEvaluator::new(cfg, color_base);
    let equal_luma = frame([0, 130, 4, 255], 4);
    let first = sample(&mut color_eval, 0, &equal_luma, None, None);
    assert!(first.changed);
    assert!(first.meaningful_change);
    assert!(first.roi_changed);
    assert_eq!(first.settle, None);
    let stable = sample(&mut color_eval, 20, &equal_luma, None, None);
    assert_eq!(stable.settle, Some(SettleOutcome::Stable));
}

// ---------------------------------------------------------------------------
// Pure fractional window bounds
// ---------------------------------------------------------------------------

#[test]
fn fractional_bounds_cover_negative_origin_and_validate_inputs() {
    let work = Rect { x: 0, y: 0, width: 1920, height: 1040 };
    assert_eq!(
        map_fractional_bounds(work, 0, 500, 100, 250),
        Ok(Rect { x: 0, y: 520, width: 192, height: 260 })
    );

    let left = Rect { x: -1920, y: 0, width: 1920, height: 1040 };
    assert_eq!(
        map_fractional_bounds(left, 0, 0, 500, 500),
        Ok(Rect { x: -1920, y: 0, width: 960, height: 520 })
    );
    assert_eq!(
        map_fractional_bounds(left, 999, 999, 1, 1),
        Ok(Rect { x: -2, y: 1038, width: 2, height: 2 })
    );

    assert!(map_fractional_bounds(work, 0, 0, 0, 10).is_err());
    assert!(map_fractional_bounds(work, 0, 0, 10, 0).is_err());
    assert!(map_fractional_bounds(work, 950, 0, 51, 10).is_err());
    assert!(map_fractional_bounds(work, 0, 990, 10, 11).is_err());

    let monitor = MonitorInfo {
        id: "main".into(),
        bounds: Rect { x: 0, y: 0, width: 1000, height: 1000 },
        scale_factor: 1.0,
        primary: true,
        work_area: Some(work),
    };
    assert_eq!(
        monitor_fractional_bounds(&monitor, 0, 500, 100, 250),
        Ok(Rect { x: 0, y: 520, width: 192, height: 260 })
    );
}

// ---------------------------------------------------------------------------
// Win32-only deterministic helpers (no UIA calls, no GUI, synthetic sprites)
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod win32_helpers {
    use super::*;

    use divekit_desktop::desktop::win32::{
        a11y_host::{
            ElementLookup, ExecutionScope, SNAPSHOT_HISTORY_LIMIT, SnapshotHandleStore,
            direct_outcome_for_focus, direct_outcome_for_set, format_snapshot_token,
            parse_snapshot_token,
        },
        gdi::{CursorSnapshot, CursorSprite, composite_cursor_rgba},
    };

    #[test]
    fn snapshot_tokens_roundtrip_and_reject_malformed_inputs() {
        assert_eq!(format_snapshot_token(1, 0), "s00000001:0");
        assert_eq!(format_snapshot_token(0x0a0b0c0d, 42), "s0a0b0c0d:42");
        assert_eq!(parse_snapshot_token("s00000001:0"), Some((1, 0)));
        assert_eq!(parse_snapshot_token("s0a0b0c0d:42"), Some((0x0a0b0c0d, 42)));
        for bad in [
            "",
            "garbage",
            "s00000000:0",
            "s0000001:0",
            "s000000001:0",
            "s00000001:",
            "s00000001:-1",
            "s00000001:x",
            "s00000001:0x",
            "x00000001:0",
            "s0000000g:0",
            "s00000001:1_0",
        ] {
            assert_eq!(parse_snapshot_token(bad), None, "malformed token accepted: {bad:?}");
        }
    }

    #[test]
    fn snapshot_store_resolves_tokens_labels_staleness_and_eviction() {
        let mut store = SnapshotHandleStore::new();
        let seq = store.begin_snapshot(0x100, 42);
        let save = store
            .record_element(seq, 0, 0x100, 42, Some(43), 1001, "button", Some("Save"), false, None)
            .unwrap();
        let cancel = store
            .record_element(seq, 1, 0x100, 42, Some(43), 1002, "button", Some("Cancel"), false, None)
            .unwrap();
        let dup_a = store
            .record_element(seq, 2, 0x100, 42, None, 1003, "edit", Some("Duplicate"), false, None)
            .unwrap();
        let dup_b = store
            .record_element(seq, 3, 0x100, 42, None, 1004, "edit", Some("Duplicate"), true, None)
            .unwrap();
        assert_eq!(save, format_snapshot_token(seq, 0));
        assert_eq!(
            store.candidates_for(Some(0x100), Some(42)),
            vec![save.clone(), cancel.clone(), dup_a.clone(), dup_b.clone()]
        );
        assert!(store.candidates_for(None, None).is_empty());

        match store.resolve_element(&save, Some(0x100), Some(42)) {
            ElementLookup::Found(entry) => {
                assert_eq!(entry.handle, 1001);
                assert_eq!(entry.element_pid, Some(43));
            }
            other => panic!("expected Found, got {other:?}"),
        }
        match store.resolve_element("Save", Some(0x100), Some(42)) {
            ElementLookup::Found(entry) => assert_eq!(entry.token, save),
            other => panic!("expected label Found, got {other:?}"),
        }
        match store.resolve_element("Duplicate", Some(0x100), Some(42)) {
            ElementLookup::Ambiguous { candidates } => assert_eq!(candidates, vec![dup_a, dup_b]),
            other => panic!("expected Ambiguous, got {other:?}"),
        }
        assert!(matches!(
            store.resolve_element("Missing", Some(0x100), Some(42)),
            ElementLookup::NotFound
        ));
        match store.resolve_element(&save, Some(0x200), Some(42)) {
            ElementLookup::Stale { reason, .. } => assert_eq!(reason, "window_changed"),
            other => panic!("expected Stale window_changed, got {other:?}"),
        }
        match store.resolve_element(&save, Some(0x100), Some(99)) {
            ElementLookup::Stale { reason, .. } => assert_eq!(reason, "process_changed"),
            other => panic!("expected Stale process_changed, got {other:?}"),
        }
        match store.resolve_element(&format_snapshot_token(seq, 99), Some(0x100), Some(42)) {
            ElementLookup::Stale { reason, candidates } => {
                assert_eq!(reason, "element_removed");
                assert_eq!(candidates.len(), 4);
            }
            other => panic!("expected Stale element_removed, got {other:?}"),
        }

        // Evict the original snapshot past the bounded history.
        let mut latest_token = String::new();
        for _ in 0..SNAPSHOT_HISTORY_LIMIT {
            let next = store.begin_snapshot(0x100, 42);
            latest_token = store
                .record_element(next, 0, 0x100, 42, None, 2000 + u64::from(next), "button", Some("Latest"), false, None)
                .unwrap();
        }
        match store.resolve_element(&save, Some(0x100), Some(42)) {
            ElementLookup::Stale { reason, candidates } => {
                assert_eq!(reason, "snapshot_expired");
                assert_eq!(candidates, vec![latest_token.clone()]);
            }
            other => panic!("expected Stale snapshot_expired, got {other:?}"),
        }
        match store.resolve_element("Latest", Some(0x100), Some(42)) {
            ElementLookup::Found(entry) => assert_eq!(entry.token, latest_token),
            other => panic!("expected latest label Found, got {other:?}"),
        }
    }

    #[test]
    fn ui_set_and_focus_outcome_builders_enforce_redaction_and_readback() {
        let secret = "hunter2-super-secret";
        let password = direct_outcome_for_set("s00000001:0", true, secret, true, Some(secret));
        assert!(password.ok);
        assert_eq!(password.state, "executed");
        assert_eq!(password.executed, 1);
        assert_eq!(password.effect, "unverifiable");
        assert_eq!(password.readback, None);
        assert_eq!(password.matched, None);
        let json = serde_json::to_string(&password).unwrap();
        assert!(!json.contains(secret), "password leaked into outcome JSON: {json}");

        let matched = direct_outcome_for_set("s00000001:1", false, "hello", true, Some("hello"));
        assert!(matched.ok);
        assert_eq!(matched.effect, "confirmed");
        assert_eq!(matched.matched, Some(true));
        assert_eq!(matched.readback.as_deref(), Some("hello"));

        let mismatch = direct_outcome_for_set("s00000001:2", false, "hello", true, Some("hell0"));
        assert!(!mismatch.ok);
        assert_eq!(mismatch.state, "executed");
        assert_eq!(mismatch.executed, 1);
        assert_eq!(mismatch.effect, "suspected_noop");
        assert_eq!(mismatch.matched, Some(false));
        assert_eq!(mismatch.readback.as_deref(), Some("hell0"));
        assert_eq!(mismatch.error.as_ref().map(|e| e.code.as_str()), Some("readback_mismatch"));

        let unreadable = direct_outcome_for_set("s00000001:3", false, "hello", true, None);
        assert!(unreadable.ok);
        assert_eq!(unreadable.effect, "unverifiable");
        assert_eq!(unreadable.matched, None);
        assert_eq!(unreadable.readback, None);

        let undelivered = direct_outcome_for_set("s00000001:4", false, "hello", false, None);
        assert!(!undelivered.ok);
        assert_eq!(undelivered.state, "not_executed");
        assert_eq!(undelivered.executed, 0);
        assert_eq!(undelivered.error.as_ref().map(|e| e.code.as_str()), Some("unsupported_action"));

        let focused = direct_outcome_for_focus("s00000001:5", true);
        assert!(focused.ok);
        assert_eq!(focused.focused, Some(true));
        assert_eq!(focused.effect, "confirmed");
        assert_eq!(focused.executed, 1);

        let not_focused = direct_outcome_for_focus("s00000001:6", false);
        assert!(!not_focused.ok);
        assert_eq!(not_focused.focused, Some(false));
        assert_eq!(not_focused.effect, "unverifiable");
        assert_eq!(not_focused.executed, 1);
        assert_eq!(not_focused.state, "executed");
        assert_eq!(not_focused.error.as_ref().map(|e| e.code.as_str()), Some("focus_not_confirmed"));
    }

    fn solid_sprite(size: u32, color: [u8; 4], hotspot: (i32, i32)) -> CursorSprite {
        CursorSprite {
            width: size,
            height: size,
            hotspot_x: hotspot.0,
            hotspot_y: hotspot.1,
            rgba: color.iter().cycle().copied().take((size * size * 4) as usize).collect(),
        }
    }

    #[test]
    fn native_cursor_composites_at_hotspot_without_mutating_source() {
        let original = RgbaImage::from_pixel(10, 10, Rgba([0, 0, 0, 255]));
        let mut image = original.clone();
        let cursor = CursorSnapshot {
            visible: true,
            x: 5,
            y: 5,
            kind: "arrow".into(),
            sprite: Some(solid_sprite(2, [255, 0, 0, 255], (0, 0))),
        };
        composite_cursor_rgba(
            &mut image,
            Rect { x: 0, y: 0, width: 10, height: 10 },
            &cursor,
            CursorCompositionMode::Native,
        );
        assert_eq!(original.as_raw(), RgbaImage::from_pixel(10, 10, Rgba([0, 0, 0, 255])).as_raw());
        assert_eq!(image.get_pixel(5, 5).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(6, 6).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(4, 4).0, [0, 0, 0, 255]);
    }

    #[test]
    fn cursor_off_hidden_out_of_roi_and_edge_clipping_are_safe() {
        let original = RgbaImage::from_pixel(10, 10, Rgba([10, 20, 30, 255]));
        let sprite = solid_sprite(2, [255, 255, 0, 255], (1, 1));

        let mut off = original.clone();
        let cursor = CursorSnapshot { visible: true, x: 5, y: 5, kind: "arrow".into(), sprite: Some(sprite.clone()) };
        composite_cursor_rgba(
            &mut off,
            Rect { x: 0, y: 0, width: 10, height: 10 },
            &cursor,
            CursorCompositionMode::Off,
        );
        assert_eq!(off.as_raw(), original.as_raw());

        let mut hidden = original.clone();
        let hidden_cursor = CursorSnapshot { visible: false, x: 5, y: 5, kind: "hidden".into(), sprite: Some(sprite.clone()) };
        composite_cursor_rgba(
            &mut hidden,
            Rect { x: 0, y: 0, width: 10, height: 10 },
            &hidden_cursor,
            CursorCompositionMode::Native,
        );
        assert_eq!(hidden.as_raw(), original.as_raw());

        let mut outside = original.clone();
        let outside_cursor = CursorSnapshot { visible: true, x: -50, y: -50, kind: "arrow".into(), sprite: Some(sprite.clone()) };
        composite_cursor_rgba(
            &mut outside,
            Rect { x: 0, y: 0, width: 10, height: 10 },
            &outside_cursor,
            CursorCompositionMode::Native,
        );
        assert_eq!(outside.as_raw(), original.as_raw());

        // Hotspot at (0,0) places a 2x2 sprite at (-1,-1): only (0,0) is in bounds.
        let mut clipped = original.clone();
        let edge_cursor = CursorSnapshot { visible: true, x: 0, y: 0, kind: "arrow".into(), sprite: Some(sprite) };
        composite_cursor_rgba(
            &mut clipped,
            Rect { x: 0, y: 0, width: 10, height: 10 },
            &edge_cursor,
            CursorCompositionMode::Native,
        );
        assert_eq!(clipped.get_pixel(0, 0).0, [255, 255, 0, 255]);
        assert_eq!(clipped.get_pixel(1, 1).0, [10, 20, 30, 255]);
    }

    #[test]
    fn high_contrast_cursor_rims_with_dark_outline_and_bright_core() {
        let mut image = RgbaImage::from_pixel(14, 14, Rgba([128, 128, 128, 255]));
        let cursor = CursorSnapshot {
            visible: true,
            x: 7,
            y: 7,
            kind: "arrow".into(),
            sprite: Some(solid_sprite(3, [255, 255, 255, 255], (1, 1))),
        };
        composite_cursor_rgba(
            &mut image,
            Rect { x: 0, y: 0, width: 14, height: 14 },
            &cursor,
            CursorCompositionMode::HighContrast,
        );
        let pixels: Vec<[u8; 4]> = image.pixels().map(|p| p.0).collect();
        assert!(pixels.contains(&[255, 255, 255, 255]), "bright cursor core missing");
        assert!(pixels.contains(&[0, 0, 0, 255]), "dark contrast outline missing");
        assert!(pixels.contains(&[128, 128, 128, 255]), "background should remain outside marker");
    }

    #[test]
    fn window_filter_and_state_labels_classify_windows_honestly() {
        use divekit_desktop::desktop::win32::{WindowFilterInput, window_state_label};
        let ordinary = WindowFilterInput {
            visible: true,
            minimized: false,
            cloaked: false,
            is_own_pill: false,
            has_title: true,
            has_process_identity: true,
            has_class_identity: true,
            width: 800,
            height: 600,
        };
        assert!(ordinary.include());
        assert!(!WindowFilterInput { is_own_pill: true, ..ordinary }.include());
        assert!(!WindowFilterInput { cloaked: true, ..ordinary }.include());
        assert!(WindowFilterInput { visible: false, minimized: true, ..ordinary }.include());
        assert!(!WindowFilterInput { visible: false, minimized: false, ..ordinary }.include());
        let untitled = WindowFilterInput { has_title: false, ..ordinary };
        assert!(untitled.include());
        assert!(!WindowFilterInput { width: 0, ..untitled }.include());
        assert!(!WindowFilterInput { height: 0, ..untitled }.include());
        assert!(WindowFilterInput { has_process_identity: false, ..untitled }.include());
        assert!(WindowFilterInput { has_class_identity: false, ..untitled }.include());
        assert!(
            !WindowFilterInput {
                has_process_identity: false,
                has_class_identity: false,
                ..untitled
            }
            .include()
        );
        assert_eq!(window_state_label(true, false), "minimized");
        assert_eq!(window_state_label(false, true), "maximized");
        assert_eq!(window_state_label(false, false), "normal");
    }

    #[test]
    fn scoped_snapshot_tokens_reject_scope_drift_and_process_restart() {
        let scope = ExecutionScope {
            session_id: "s1".into(),
            generation_id: 1,
            execution_epoch: divekit_contract::ExecutionEpoch(1),
            observation_id: Some(10),
        };
        let mut store = SnapshotHandleStore::new();
        let seq = store.begin_snapshot_scoped(scope.clone(), 0x100, 42);
        let token = store
            .record_element(seq, 0, 0x100, 42, None, 1001, "button", Some("OK"), false, None)
            .unwrap();
        assert!(matches!(
            store.resolve_element_scoped(&token, Some(0x100), Some(42), &scope),
            ElementLookup::Found(_)
        ));
        for (mutated, reason) in [
            (
                ExecutionScope {
                    generation_id: 2,
                    ..scope.clone()
                },
                "generation_changed",
            ),
            (
                ExecutionScope {
                    execution_epoch: divekit_contract::ExecutionEpoch(2),
                    ..scope.clone()
                },
                "epoch_changed",
            ),
            (
                ExecutionScope {
                    session_id: "s2".into(),
                    ..scope.clone()
                },
                "session_changed",
            ),
            (
                ExecutionScope {
                    observation_id: Some(11),
                    ..scope.clone()
                },
                "observation_changed",
            ),
            (
                ExecutionScope {
                    observation_id: None,
                    ..scope.clone()
                },
                "observation_changed",
            ),
        ] {
            let lookup = store.resolve_element_scoped(&token, Some(0x100), Some(42), &mutated);
            assert!(
                matches!(lookup, ElementLookup::Stale { reason: actual, .. } if actual == reason),
                "expected stale {reason}, got {lookup:?}"
            );
        }
        let restarted_seq = {
            let mut restarted = SnapshotHandleStore::new();
            let restarted_seq = restarted.begin_snapshot_scoped(scope.clone(), 0x100, 42);
            let restarted_token = restarted
                .record_element(
                    restarted_seq,
                    0,
                    0x100,
                    42,
                    None,
                    1001,
                    "button",
                    Some("OK"),
                    false,
                    None,
                )
                .unwrap();
            assert_ne!(restarted_seq, seq);
            assert_ne!(restarted_token, token);
            assert!(matches!(
                restarted.resolve_element_scoped(&token, Some(0x100), Some(42), &scope),
                ElementLookup::Stale {
                    reason: "snapshot_expired",
                    ..
                }
            ));
            restarted_seq
        };
        assert_ne!(restarted_seq, seq);
    }
}

// ---------------------------------------------------------------------------
// Real Form B DaemonServer::core_request end-to-end on FakeDesktop
// ---------------------------------------------------------------------------

fn test_config(execution_mode: ExecutionMode) -> ControlConfig {
    ControlConfig {
        deadband_px: 6.,
        double_escape_window: Duration::from_millis(400),
        review_timeout: Duration::from_secs(10),
        model_timeout: Duration::from_secs(30),
        execution_mode,
        start_powered_on: false,
        ..Default::default()
    }
}

async fn setup_server(
    execution_mode: ExecutionMode,
) -> (FakeDesktop, ControlHandle, DaemonServer, tempfile::TempDir) {
    setup_server_with_overlay(execution_mode, Arc::new(NoopOverlay::new())).await
}

async fn setup_server_with_overlay(
    execution_mode: ExecutionMode,
    overlay: Arc<dyn Overlay>,
) -> (FakeDesktop, ControlHandle, DaemonServer, tempfile::TempDir) {
    let fake = FakeDesktop::with_monitors(vec![MonitorInfo {
        id: "primary".into(),
        bounds: Rect { x: 0, y: 0, width: 32, height: 24 },
        scale_factor: 1.0,
        primary: true,
        work_area: None,
    }])
    .unwrap();
    fake.set_frame(RgbaImage::from_fn(32, 24, |x, y| {
        Rgba([(x * 7) as u8, (y * 9) as u8, 120, 255])
    }))
    .unwrap();
    fake.set_windows(Some(vec![FocusCandidate {
        id: "0x100".into(),
        title: "Editor".into(),
        app: Some("app.exe".into()),
        class: Some("EditorClass".into()),
    }]));
    fake.set_active_window(Some(WindowInfo {
        id: "0x100".into(),
        title: "Editor".into(),
        app: Some("app.exe".into()),
        editable: None,
        bounds: Some(Rect { x: 0, y: 0, width: 32, height: 24 }),
    }));
    let desktop: Arc<dyn DesktopBackend> = Arc::new(fake.clone());
    let dir = tempfile::tempdir().unwrap();
    let control = ControlHandle::start_with_runtime_and_direct_mode(
        test_config(execution_mode),
        desktop,
        overlay.clone(),
        None,
        build_models(&Default::default()).unwrap(),
        ControlRuntime::default(),
        DesktopDirectHostMode::Backend,
    )
    .await
    .unwrap();
    let server = DaemonServer::new(
        control.clone(),
        overlay,
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).unwrap(),
    )
    .unwrap();
    (fake, control, server, dir)
}

async fn acquire_lease(server: &DaemonServer) -> LeaseToken {
    let response = server
        .core_request(CoreIpcRequest::AcquireLease {
            holder: ClientIdentity::new("e1-test", GrantOwner::Cli, Some(4242)),
            domain: divekit_contract::InputDomain::local_desktop(),
            ttl_ms: None,
        })
        .await;
    match response {
        CoreIpcResponse::LeaseGranted(lease) => lease,
        other => panic!("expected LeaseGranted, got {other:?}"),
    }
}

async fn status(server: &DaemonServer) -> ControlStatus {
    match server.core_request(CoreIpcRequest::Status).await {
        CoreIpcResponse::Status { session, .. } => session,
        other => panic!("expected Status, got {other:?}"),
    }
}

fn envelope(status: &ControlStatus, command_id: &str) -> Envelope {
    Envelope {
        session_id: status.session_id.clone(),
        generation_id: status.generation_id,
        seq: status.next_seq,
        command_id: command_id.to_owned(),
        observation_id: None,
        scene_revision: status.scene_revision,
    }
}

async fn send_direct(
    server: &DaemonServer,
    lease: Option<LeaseToken>,
    envelope: Option<Envelope>,
    request: DesktopDirect,
) -> CoreIpcResponse {
    server
        .core_request(CoreIpcRequest::DesktopDirect { lease, envelope, request })
        .await
}

fn expect_outcome(response: CoreIpcResponse) -> divekit_contract::DesktopDirectOutcome {
    match response {
        CoreIpcResponse::DesktopDirect(DesktopDirectResponse::Outcome(outcome)) => outcome,
        other => panic!("expected DesktopDirect::Outcome, got {other:?}"),
    }
}

fn png_observe_request() -> ObserveViewRequest {
    ObserveViewRequest {
        capture: CaptureRequest { monitor_id: None, max_size: None },
        roi: None,
        format: ImageFormat::Png,
        include_accessibility: false,
        ..Default::default()
    }
}

#[tokio::test]
async fn desktop_direct_end_to_end_router_lease_mode_view_and_settle() {
    let (fake, control, server, _dir) = setup_server(ExecutionMode::Standard).await;
    let lease = acquire_lease(&server).await;
    // Capabilities reflect the trait-backend host honestly.
    match server.core_request(CoreIpcRequest::DesktopDirectCapabilities).await {
        CoreIpcResponse::DesktopDirectCapabilities(DesktopDirectCapabilities {
            launch_app,
            open_url,
            list_windows,
            focus_window,
            set_window_state,
            set_window_bounds,
            ui_press,
            ui_set,
            ui_focus,
            cursor_composition,
            adaptive_settle,
        }) => {
            assert!(list_windows && focus_window && !cursor_composition && adaptive_settle);
            assert!(!(launch_app || open_url || set_window_state || set_window_bounds || ui_press || ui_set || ui_focus));
        }
        other => panic!("expected DesktopDirectCapabilities, got {other:?}"),
    }

    // Read-only ListWindows with query filter and foreground fallback.
    let listed = expect_outcome(
        send_direct(&server, None, None, DesktopDirect::ListWindows { query: Some("edit".into()) }).await,
    );
    assert!(listed.ok);
    assert_eq!(listed.route, "window");
    assert_eq!(listed.state, "executed");
    assert_eq!(listed.executed, 0);
    assert_eq!(listed.windows.len(), 1);
    assert_eq!(listed.windows[0].id, "0x100");
    assert_eq!(listed.windows[0].title, "Editor");
    assert_eq!(listed.windows[0].app, "app.exe");
    assert_eq!(listed.foreground.as_deref(), Some("0x100"));
    let empty = expect_outcome(
        send_direct(&server, None, None, DesktopDirect::ListWindows { query: Some("no-such-window".into()) }).await,
    );
    assert!(empty.ok);
    assert!(empty.windows.is_empty());

    // Mutating direct request requires an active lease.
    match send_direct(
        &server,
        None,
        None,
        DesktopDirect::SetWindowState { window: "0x100".into(), state: WindowStateAction::Maximize },
    )
    .await
    {
        CoreIpcResponse::Error { code, .. } => assert_eq!(code, IpcErrorCode::LeaseInvalid),
        other => panic!("expected LeaseInvalid error, got {other:?}"),
    }

    // FocusWindow confirms against the observed active window.
    let st = status(&server).await;
    let focused = expect_outcome(
        send_direct(
            &server,
            Some(lease.clone()),
            Some(envelope(&st, "focus-1")),
            DesktopDirect::FocusWindow { window: "0x100".into() },
        )
        .await,
    );
    assert!(focused.ok, "focus should confirm via active window: {focused:?}");
    assert_eq!(focused.route, "window");
    assert_eq!(focused.state, "executed");
    assert_eq!(focused.executed, 0, "already-active target must not re-activate");
    assert_eq!(focused.effect, "confirmed");
    assert_eq!(focused.previous_id.as_deref(), Some("0x100"));

    // DryRun plans without touching the host.
    control.set_execution_mode(ExecutionMode::DryRun).await.unwrap();
    let st = status(&server).await;
    let planned = expect_outcome(
        send_direct(
            &server,
            Some(lease.clone()),
            Some(envelope(&st, "dry-1")),
            DesktopDirect::SetWindowState { window: "0x100".into(), state: WindowStateAction::Maximize },
        )
        .await,
    );
    assert!(planned.ok);
    assert_eq!(planned.route, "window");
    assert_eq!(planned.state, "planned");
    assert_eq!(planned.executed, 0);
    assert_eq!(planned.effect, "unverifiable");
    assert!(planned.evidence.iter().any(|e| e.kind == "dry_run"));

    // Guide refuses mutating direct requests.
    control.set_execution_mode(ExecutionMode::Guide).await.unwrap();
    let st = status(&server).await;
    let refused = expect_outcome(
        send_direct(
            &server,
            Some(lease.clone()),
            Some(envelope(&st, "guide-1")),
            DesktopDirect::FocusWindow { window: "0x100".into() },
        )
        .await,
    );
    assert!(!refused.ok);
    assert_eq!(refused.state, "not_executed");
    assert_eq!(refused.executed, 0);
    assert_eq!(refused.effect, "refused");
    assert_eq!(refused.error.as_ref().map(|e| e.code.as_str()), Some("guide_mode"));
    control.set_execution_mode(ExecutionMode::Standard).await.unwrap();

    // Stale envelope is rejected with RevisionConflict.
    let st = status(&server).await;
    let mut stale_envelope = envelope(&st, "stale-1");
    stale_envelope.generation_id += 1;
    match send_direct(
        &server,
        Some(lease.clone()),
        Some(stale_envelope),
        DesktopDirect::FocusWindow { window: "0x100".into() },
    )
    .await
    {
        CoreIpcResponse::Error { code, .. } => assert_eq!(code, IpcErrorCode::RevisionConflict),
        other => panic!("expected RevisionConflict, got {other:?}"),
    }

    // ObserveView composites cursor (hidden in Backend mode) and encodes PNG once.
    let view = match send_direct(
        &server,
        None,
        None,
        DesktopDirect::ObserveView {
            request: png_observe_request(),
            cursor_mode: CursorCompositionMode::Native,
        },
    )
    .await
    {
        CoreIpcResponse::DesktopDirect(DesktopDirectResponse::ObservationView {
            meta,
            image,
            cursor_kind,
            pointer_visible,
        }) => (meta, image, cursor_kind, pointer_visible),
        other => panic!("expected ObservationView, got {other:?}"),
    };
    let (meta, image, cursor_kind, pointer_visible) = view;
    assert!(!pointer_visible);
    assert_eq!(cursor_kind, None);
    assert_eq!(meta.geometry.source_bounds, Rect { x: 0, y: 0, width: 32, height: 24 });
    assert_eq!(meta.geometry.roi, Rect { x: 0, y: 0, width: 32, height: 24 });
    assert_eq!((meta.geometry.image_width, meta.geometry.image_height), (32, 24));
    assert_eq!(meta.format, ImageFormat::Png);
    let decoded = image::load_from_memory(&image).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (32, 24));

    // WaitSettle with unchanged FakeDesktop frame returns NoChange after >=2 samples.
    let before = control.observe(CaptureRequest::default()).await.unwrap();
    let settled = match send_direct(
        &server,
        None,
        None,
        DesktopDirect::WaitSettle {
            before_observation_id: before.observation_id,
            target_roi: None,
            stable_ms: 20,
            nochange_ms: 40,
            max_wait_ms: 200,
            sample_ms: 10,
            observe: png_observe_request(),
            cursor_mode: CursorCompositionMode::Off,
        },
    )
    .await
    {
        CoreIpcResponse::DesktopDirect(DesktopDirectResponse::SettledObservation {
            settle,
            changed,
            meaningful_change,
            roi_changed,
            full_changed: _,
            window_changed,
            samples,
            elapsed_ms,
            meta,
            image,
            cursor_kind,
            pointer_visible,
        }) => (
            settle,
            changed,
            meaningful_change,
            roi_changed,
            window_changed,
            samples,
            elapsed_ms,
            meta,
            image,
            cursor_kind,
            pointer_visible,
        ),
        other => panic!("expected SettledObservation, got {other:?}"),
    };
    assert_eq!(settled.0, SettleOutcome::NoChange);
    assert!(!settled.1);
    assert!(!settled.2);
    assert!(!settled.3);
    assert!(!settled.4);
    assert!(settled.5 >= 2, "expected at least two quiet samples, got {}", settled.5);
    assert!(settled.6 >= 35, "expected nochange wait near 40ms, got {}ms", settled.6);
    assert_eq!(settled.7.geometry.roi, Rect { x: 0, y: 0, width: 32, height: 24 });
    assert_eq!(settled.9, None);
    assert!(!settled.10);
    let settled_image = image::load_from_memory(&settled.8).unwrap();
    assert_eq!((settled_image.width(), settled_image.height()), (32, 24));

    // max_wait_ms == 0 captures once immediately and reports no change for the static frame.
    let before_zero = control.observe(CaptureRequest::default()).await.unwrap();
    let immediate = match send_direct(
        &server,
        None,
        None,
        DesktopDirect::WaitSettle {
            before_observation_id: before_zero.observation_id,
            target_roi: None,
            stable_ms: 20,
            nochange_ms: 40,
            max_wait_ms: 0,
            sample_ms: 10,
            observe: png_observe_request(),
            cursor_mode: CursorCompositionMode::Native,
        },
    )
    .await
    {
        CoreIpcResponse::DesktopDirect(DesktopDirectResponse::SettledObservation {
            settle,
            changed,
            samples,
            elapsed_ms,
            image,
            ..
        }) => (settle, changed, samples, elapsed_ms, image),
        other => panic!("expected SettledObservation, got {other:?}"),
    };
    assert_eq!(immediate.0, SettleOutcome::NoChange);
    assert!(!immediate.1);
    assert_eq!(immediate.2, 1);
    assert_eq!(immediate.3, 0);
    assert_eq!(image::load_from_memory(&immediate.4).unwrap().width(), 32);

    // Missing before_observation_id falls back to one fresh capture with Unknown.
    let missing = match send_direct(
        &server,
        None,
        None,
        DesktopDirect::WaitSettle {
            before_observation_id: u64::MAX,
            target_roi: None,
            stable_ms: 20,
            nochange_ms: 40,
            max_wait_ms: 200,
            sample_ms: 10,
            observe: png_observe_request(),
            cursor_mode: CursorCompositionMode::Off,
        },
    )
    .await
    {
        CoreIpcResponse::DesktopDirect(DesktopDirectResponse::SettledObservation { settle, samples, image, .. }) => {
            (settle, samples, image)
        }
        other => panic!("expected SettledObservation, got {other:?}"),
    };
    assert_eq!(missing.0, SettleOutcome::Unknown);
    assert_eq!(missing.1, 1);
    assert_eq!(image::load_from_memory(&missing.2).unwrap().width(), 32);

    // FakeDesktop frame mutation after the baseline is observed as a meaningful change.
    let before_change = control.observe(CaptureRequest::default()).await.unwrap();
    fake.set_frame(RgbaImage::from_pixel(32, 24, Rgba([250, 250, 250, 255]))).unwrap();
    let changed = match send_direct(
        &server,
        None,
        None,
        DesktopDirect::WaitSettle {
            before_observation_id: before_change.observation_id,
            target_roi: None,
            stable_ms: 20,
            nochange_ms: 40,
            max_wait_ms: 120,
            sample_ms: 10,
            observe: png_observe_request(),
            cursor_mode: CursorCompositionMode::Off,
        },
    )
    .await
    {
        CoreIpcResponse::DesktopDirect(DesktopDirectResponse::SettledObservation {
            settle,
            changed,
            meaningful_change,
            window_changed,
            image,
            ..
        }) => (settle, changed, meaningful_change, window_changed, image),
        other => panic!("expected SettledObservation for changed frame, got {other:?}"),
    };
    assert_eq!(changed.0, SettleOutcome::Stable);
    assert!(changed.1);
    assert!(changed.2);
    assert!(!changed.3);
    let changed_image = image::load_from_memory(&changed.4).unwrap().to_rgba8();
    assert_eq!(changed_image.get_pixel(0, 0).0, [250, 250, 250, 255]);
}

#[tokio::test]
async fn wait_settle_reports_same_frame_roi_full_and_window_diffs_separately() {
    let (fake, control, server, _dir) = setup_server(ExecutionMode::Standard).await;

    // 1. Out-of-ROI change (C132/A200): target_roi at top-left stays identical while
    //    bottom-right mutates. Must report roi_changed=false, full_changed=true,
    //    window_changed=false on the authoritative final raw frame without
    //    prolonging wait to max_wait_ms.
    let base = RgbaImage::from_pixel(32, 24, Rgba([40, 40, 40, 255]));
    fake.set_frame(base.clone()).unwrap();
    let before = control.observe(CaptureRequest::default()).await.unwrap();

    let mut elsewhere = base.clone();
    for y in 14..24 {
        for x in 20..32 {
            elsewhere.put_pixel(x, y, Rgba([220, 30, 30, 255]));
        }
    }
    fake.set_frame(elsewhere).unwrap();

    let target_roi = Rect {
        x: 0,
        y: 0,
        width: 8,
        height: 8,
    };
    let out_of_roi = match send_direct(
        &server,
        None,
        None,
        DesktopDirect::WaitSettle {
            before_observation_id: before.observation_id,
            target_roi: Some(target_roi),
            stable_ms: 20,
            nochange_ms: 30,
            max_wait_ms: 250,
            sample_ms: 10,
            observe: png_observe_request(),
            cursor_mode: CursorCompositionMode::Off,
        },
    )
    .await
    {
        CoreIpcResponse::DesktopDirect(DesktopDirectResponse::SettledObservation {
            settle,
            changed,
            meaningful_change,
            roi_changed,
            full_changed,
            window_changed,
            elapsed_ms,
            image,
            ..
        }) => (
            settle,
            changed,
            meaningful_change,
            roi_changed,
            full_changed,
            window_changed,
            elapsed_ms,
            image,
        ),
        other => panic!("expected SettledObservation, got {other:?}"),
    };
    assert!(!out_of_roi.3, "ROI itself did not change");
    assert_eq!(
        out_of_roi.4,
        Some(true),
        "full_changed must be Some(true) on same final raw frame"
    );
    assert!(!out_of_roi.5, "window did not change");
    assert!(out_of_roi.1 && out_of_roi.2, "changed/meaningful_change reflects full diff");
    assert_ne!(
        out_of_roi.0,
        SettleOutcome::NoChange,
        "settle must not claim NoChange when final raw frame actually changed"
    );
    assert!(
        out_of_roi.6 < 200,
        "out-of-ROI change must not stall settle wait until max_wait_ms, got {}ms",
        out_of_roi.6
    );
    let delivered = image::load_from_memory(&out_of_roi.7).unwrap().to_rgba8();
    assert_eq!(delivered.get_pixel(24, 18).0, [220, 30, 30, 255]);

    // 2. Window-only change (A192): pixels identical, active window switches.
    let before_win = control.observe(CaptureRequest::default()).await.unwrap();
    fake.set_active_window(Some(divekit_contract::WindowInfo {
        id: "win-ps".into(),
        title: "Adobe Photoshop".into(),
        app: Some("Photoshop.exe".into()),
        bounds: Some(Rect {
            x: 0,
            y: 0,
            width: 32,
            height: 24,
        }),
        editable: Some(false),
    }));
    let win_only = match send_direct(
        &server,
        None,
        None,
        DesktopDirect::WaitSettle {
            before_observation_id: before_win.observation_id,
            target_roi: Some(target_roi),
            stable_ms: 20,
            nochange_ms: 30,
            max_wait_ms: 120,
            sample_ms: 10,
            observe: png_observe_request(),
            cursor_mode: CursorCompositionMode::Off,
        },
    )
    .await
    {
        CoreIpcResponse::DesktopDirect(DesktopDirectResponse::SettledObservation {
            roi_changed,
            full_changed,
            window_changed,
            ..
        }) => (roi_changed, full_changed, window_changed),
        other => panic!("expected SettledObservation, got {other:?}"),
    };
    assert!(!win_only.0, "no ROI pixel change");
    assert_eq!(win_only.1, Some(false), "no full-frame pixel change");
    assert!(win_only.2, "window_changed must be true");

    // 3. Missing baseline (F4d): must distinguish unmeasured (`full_changed == None`)
    //    from measured unchanged (`Some(false)`).
    let missing_baseline = match send_direct(
        &server,
        None,
        None,
        DesktopDirect::WaitSettle {
            before_observation_id: 999_999,
            target_roi: Some(target_roi),
            stable_ms: 20,
            nochange_ms: 30,
            max_wait_ms: 120,
            sample_ms: 10,
            observe: png_observe_request(),
            cursor_mode: CursorCompositionMode::Off,
        },
    )
    .await
    {
        CoreIpcResponse::DesktopDirect(DesktopDirectResponse::SettledObservation {
            settle,
            full_changed,
            ..
        }) => (settle, full_changed),
        other => panic!("expected SettledObservation, got {other:?}"),
    };
    assert_eq!(missing_baseline.0, SettleOutcome::Unknown);
    assert_eq!(
        missing_baseline.1, None,
        "missing baseline must report unmeasured full_changed=None, never Some(false)"
    );
}

#[tokio::test]
async fn desktop_direct_stop_cancels_inflight_wait_settle_promptly() {
    let (fake, control, server, _dir) = setup_server(ExecutionMode::Standard).await;
    let _ = fake;
    let before = control.observe(CaptureRequest::default()).await.unwrap();

    let task = tokio::spawn({
        let server = server.clone();
        async move {
            send_direct(
                &server,
                None,
                None,
                DesktopDirect::WaitSettle {
                    before_observation_id: before.observation_id,
                    target_roi: None,
                    stable_ms: 5_000,
                    nochange_ms: 5_000,
                    max_wait_ms: 5_000,
                    sample_ms: 50,
                    observe: png_observe_request(),
                    cursor_mode: CursorCompositionMode::Off,
                },
            )
            .await
        }
    });

    tokio::time::sleep(Duration::from_millis(60)).await;
    match server.core_request(CoreIpcRequest::Stop).await {
        CoreIpcResponse::Stopped(_) => {}
        other => panic!("expected Stopped, got {other:?}"),
    }
    let response = tokio::time::timeout(Duration::from_millis(800), task)
        .await
        .expect("WaitSettle did not settle promptly after Stop")
        .unwrap();
    match response {
        CoreIpcResponse::Error { code, .. } => assert_eq!(code, IpcErrorCode::Blocked),
        other => panic!("expected cancelled WaitSettle error Blocked, got {other:?}"),
    }
}


async fn wait_for_review_prompt(overlay: &FakeOverlay) -> (u64, u64) {
    for _ in 0..300 {
        if let HudPresentation::Trusted(TrustedPresentation::DesktopReview { prompt, .. }) =
            overlay.presentation()
        {
            return (prompt.review_id, prompt.presentation_id);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("review prompt did not appear: {:?}", overlay.presentation());
}

async fn wait_for_state(server: &DaemonServer, expected: divekit_contract::SessionState) {
    for _ in 0..300 {
        if status(server).await.state == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "state did not reach {expected:?}, last {:?}",
        status(server).await.state
    );
}

fn three_windows() -> Vec<FocusCandidate> {
    vec![
        FocusCandidate {
            id: "0x100".into(),
            title: "Editor".into(),
            app: Some("app.exe".into()),
            class: Some("EditorClass".into()),
        },
        FocusCandidate {
            id: "0x200".into(),
            title: "Terminal".into(),
            app: Some("terminal.exe".into()),
            class: Some("TerminalClass".into()),
        },
        FocusCandidate {
            id: "0x300".into(),
            title: "Notes".into(),
            app: Some("notes.exe".into()),
            class: Some("NotesClass".into()),
        },
    ]
}

#[tokio::test]
async fn desktop_direct_mutating_idempotency_replays_and_rejects_conflict_and_seq_reuse() {
    let (fake, control, server, _dir) = setup_server(ExecutionMode::Standard).await;
    fake.set_windows(Some(three_windows()));
    let lease = acquire_lease(&server).await;

    let st = status(&server).await;
    let env = envelope(&st, "focus-idem-1");
    let first = expect_outcome(
        send_direct(
            &server,
            Some(lease.clone()),
            Some(env.clone()),
            DesktopDirect::FocusWindow {
                window: "0x200".into(),
            },
        )
        .await,
    );
    assert!(first.ok, "{first:?}");
    assert_eq!(first.executed, 1);
    assert_eq!(first.effect, "confirmed");
    assert_eq!(first.previous_id.as_deref(), Some("0x100"));
    assert_eq!(first.window.as_ref().map(|w| w.id.as_str()), Some("0x200"));
    let post_first = status(&server).await;
    assert_eq!(post_first.next_seq, st.next_seq + 1);

    // Identical replay returns the cached outcome without touching the desktop.
    fake.set_active_window(Some(WindowInfo {
        id: "0x100".into(),
        title: "Editor".into(),
        app: Some("app.exe".into()),
        editable: None,
        bounds: Some(Rect { x: 0, y: 0, width: 32, height: 24 }),
    }));
    let replay = expect_outcome(
        send_direct(
            &server,
            Some(lease.clone()),
            Some(env.clone()),
            DesktopDirect::FocusWindow {
                window: "0x200".into(),
            },
        )
        .await,
    );
    assert_eq!(replay, first);
    let active = control
        .observe(CaptureRequest::default())
        .await
        .unwrap()
        .active_window
        .map(|w| w.id);
    assert_eq!(active.as_deref(), Some("0x100"), "replay must not re-run focus");

    // Same command ID with a different payload is a revision conflict.
    let st = status(&server).await;
    let conflict = send_direct(
        &server,
        Some(lease.clone()),
        Some(envelope(&st, "focus-idem-1")),
        DesktopDirect::FocusWindow {
            window: "0x300".into(),
        },
    )
    .await;
    match conflict {
        CoreIpcResponse::Error { code, .. } => assert_eq!(code, IpcErrorCode::RevisionConflict),
        other => panic!("expected RevisionConflict on payload change, got {other:?}"),
    }

    // A fresh command ID reusing an already-consumed seq is rejected.
    let st = status(&server).await;
    let mut old_seq = envelope(&st, "focus-idem-new");
    old_seq.seq = env.seq;
    let reused = send_direct(
        &server,
        Some(lease.clone()),
        Some(old_seq),
        DesktopDirect::FocusWindow {
            window: "0x200".into(),
        },
    )
    .await;
    match reused {
        CoreIpcResponse::Error { code, .. } => assert_eq!(code, IpcErrorCode::RevisionConflict),
        other => panic!("expected RevisionConflict on seq reuse, got {other:?}"),
    }

    // A fresh command ID with the next seq executes normally.
    let st = status(&server).await;
    let fresh = expect_outcome(
        send_direct(
            &server,
            Some(lease.clone()),
            Some(envelope(&st, "focus-idem-2")),
            DesktopDirect::FocusWindow {
                window: "0x300".into(),
            },
        )
        .await,
    );
    assert!(fresh.ok, "{fresh:?}");
    assert_eq!(fresh.executed, 1);
    assert_eq!(fresh.previous_id.as_deref(), Some("0x100"));
    assert_eq!(fresh.window.as_ref().map(|w| w.id.as_str()), Some("0x300"));
}

#[tokio::test]
async fn step_confirm_refuses_when_overlay_cannot_confirm_and_replays_refusal() {
    let (fake, _control, server, _dir) = setup_server(ExecutionMode::StepConfirm).await;
    fake.set_windows(Some(three_windows()));
    let lease = acquire_lease(&server).await;
    let st = status(&server).await;
    let env = envelope(&st, "step-refuse-1");
    let outcome = expect_outcome(
        send_direct(
            &server,
            Some(lease.clone()),
            Some(env.clone()),
            DesktopDirect::FocusWindow {
                window: "0x200".into(),
            },
        )
        .await,
    );
    assert!(!outcome.ok);
    assert_eq!(outcome.state, "not_executed");
    assert_eq!(outcome.executed, 0);
    assert_eq!(outcome.effect, "refused");
    assert_eq!(
        outcome.error.as_ref().map(|e| e.code.as_str()),
        Some("confirmation_required")
    );
    let after = status(&server).await;
    assert_eq!(after.state, divekit_contract::SessionState::Ready);
    assert_eq!(after.next_seq, st.next_seq + 1);
    let listed = expect_outcome(
        send_direct(&server, None, None, DesktopDirect::ListWindows { query: None }).await,
    );
    assert_eq!(listed.foreground.as_deref(), Some("0x100"));
    let replay = expect_outcome(
        send_direct(
            &server,
            Some(lease),
            Some(env),
            DesktopDirect::FocusWindow {
                window: "0x200".into(),
            },
        )
        .await,
    );
    assert_eq!(replay, outcome);
    assert_eq!(status(&server).await.next_seq, after.next_seq);
}

#[tokio::test]
async fn step_confirm_approval_executes_once_and_cancel_does_not_execute() {
    let overlay = Arc::new(FakeOverlay::new());
    let overlay_dyn: Arc<dyn Overlay> = overlay.clone();
    let (fake, control, server, _dir) =
        setup_server_with_overlay(ExecutionMode::StepConfirm, overlay_dyn).await;
    fake.set_windows(Some(three_windows()));
    let lease = acquire_lease(&server).await;

    let st = status(&server).await;
    let env = envelope(&st, "review-approve-1");
    let task = tokio::spawn({
        let server = server.clone();
        let lease = lease.clone();
        let env = env.clone();
        async move {
            send_direct(
                &server,
                Some(lease),
                Some(env),
                DesktopDirect::FocusWindow {
                    window: "0x200".into(),
                },
            )
            .await
        }
    });
    let (review_id, presentation_id) = wait_for_review_prompt(&overlay).await;
    assert_eq!(
        status(&server).await.state,
        divekit_contract::SessionState::Reviewing
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    overlay.emit(OverlayEvent::ConfirmClicked(ReviewActivation {
        review_id,
        presentation_id,
        verified_origin: true,
    }));
    let response = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("approved direct action did not settle")
        .unwrap();
    let approved = expect_outcome(response);
    assert!(approved.ok, "{approved:?}");
    assert_eq!(approved.state, "executed");
    assert_eq!(approved.executed, 1);
    assert_eq!(approved.effect, "confirmed");
    assert_eq!(approved.previous_id.as_deref(), Some("0x100"));
    assert_eq!(approved.window.as_ref().map(|w| w.id.as_str()), Some("0x200"));
    assert_eq!(status(&server).await.state, divekit_contract::SessionState::Ready);
    let active = control
        .observe(CaptureRequest::default())
        .await
        .unwrap()
        .active_window
        .map(|w| w.id);
    assert_eq!(active.as_deref(), Some("0x200"));

    // Replaying the approved command returns the cached outcome without a second focus.
    fake.set_active_window(Some(WindowInfo {
        id: "0x100".into(),
        title: "Editor".into(),
        app: Some("app.exe".into()),
        editable: None,
        bounds: Some(Rect { x: 0, y: 0, width: 32, height: 24 }),
    }));
    let replay = expect_outcome(
        send_direct(
            &server,
            Some(lease.clone()),
            Some(env),
            DesktopDirect::FocusWindow {
                window: "0x200".into(),
            },
        )
        .await,
    );
    assert_eq!(replay, approved);
    let active = control
        .observe(CaptureRequest::default())
        .await
        .unwrap()
        .active_window
        .map(|w| w.id);
    assert_eq!(active.as_deref(), Some("0x100"));

    // Rejecting a fresh review leaves the desktop untouched.
    let st = status(&server).await;
    let cancel_env = envelope(&st, "review-cancel-1");
    let task = tokio::spawn({
        let server = server.clone();
        let lease = lease.clone();
        let env = cancel_env.clone();
        async move {
            send_direct(
                &server,
                Some(lease),
                Some(env),
                DesktopDirect::FocusWindow {
                    window: "0x300".into(),
                },
            )
            .await
        }
    });
    let (review_id, _) = wait_for_review_prompt(&overlay).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    overlay.emit(OverlayEvent::CancelClicked(review_id));
    let response = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("cancelled direct action did not settle")
        .unwrap();
    let cancelled = expect_outcome(response);
    assert!(!cancelled.ok);
    assert_eq!(cancelled.state, "not_executed");
    assert_eq!(cancelled.executed, 0);
    assert_eq!(cancelled.effect, "refused");
    assert_eq!(
        cancelled.error.as_ref().map(|e| e.code.as_str()),
        Some("confirmation_cancelled")
    );
    let listed = expect_outcome(
        send_direct(&server, None, None, DesktopDirect::ListWindows { query: None }).await,
    );
    assert_eq!(listed.foreground.as_deref(), Some("0x100"));
}

#[tokio::test]
async fn cancel_active_preempts_inflight_batch_releases_held_inputs_with_positive_control() {
    let (fake, control, server, _dir) = setup_server(ExecutionMode::Standard).await;
    let lease = acquire_lease(&server).await;
    let point = Target::Point(NormPoint { x: 0.5, y: 0.5 });

    // Positive control: identical MouseDown + WaitMs + Click batch without cancellation
    // executes every step (same input as the cancelled branch below, D09).
    let obs = control.observe(CaptureRequest::default()).await.unwrap();
    let st = status(&server).await;
    let positive = server
        .core_request(CoreIpcRequest::Submit {
            lease: lease.clone(),
            envelope: Envelope {
                session_id: st.session_id.clone(),
                generation_id: st.generation_id,
                seq: st.next_seq,
                command_id: "batch-ok".into(),
                observation_id: Some(obs.observation_id),
                scene_revision: st.scene_revision,
            },
            action: CoreAction::Batch {
                steps: vec![
                    CoreAction::KeyDown {
                        key: "Shift".into(),
                    },
                    CoreAction::WaitMs(120),
                    CoreAction::Click {
                        target: point.clone(),
                        button: MouseButton::Left,
                        count: 1,
                    },
                    CoreAction::KeyUp {
                        key: "Shift".into(),
                    },
                ],
            },
        })
        .await;
    let positive_receipt = match positive {
        CoreIpcResponse::BatchSubmitted { receipt } => receipt,
        other => panic!("expected BatchSubmitted, got {other:?}"),
    };
    assert_eq!(positive_receipt.items.len(), 4);
    assert!(
        positive_receipt
            .items
            .iter()
            .all(|item| item.outcome == StepOutcome::Executed),
        "{positive_receipt:?}"
    );
    let click_before = fake
        .recorded()
        .iter()
        .filter(|primitive| matches!(primitive, divekit_contract::Primitive::Click { .. }))
        .count();
    assert!(click_before >= 1, "positive control click was not dispatched");
    wait_for_state(&server, divekit_contract::SessionState::Ready).await;

    // Cancel mid-batch on the same MouseDown + WaitMs + Click + MouseUp sequence.
    let obs = control.observe(CaptureRequest::default()).await.unwrap();
    let st = status(&server).await;
    let batch_task = tokio::spawn({
        let server = server.clone();
        let lease = lease.clone();
        let point = point.clone();
        async move {
            server
                .core_request(CoreIpcRequest::Submit {
                    lease,
                    envelope: Envelope {
                        session_id: st.session_id.clone(),
                        generation_id: st.generation_id,
                        seq: st.next_seq,
                        command_id: "batch-cancel".into(),
                        observation_id: Some(obs.observation_id),
                        scene_revision: st.scene_revision,
                    },
                    action: CoreAction::Batch {
                        steps: vec![
                            CoreAction::KeyDown {
                                key: "Shift".into(),
                            },
                            CoreAction::WaitMs(260),
                            CoreAction::Click {
                                target: point,
                                button: MouseButton::Left,
                                count: 1,
                            },
                            CoreAction::KeyUp {
                                key: "Shift".into(),
                            },
                        ],
                    },
                })
                .await
        }
    });
    let mut held = false;
    for _ in 0..300 {
        if !fake.held_keys().is_empty() {
            held = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(held, "KeyDown(Shift) was not applied before CancelActive");
    let cancel = server
        .core_request(CoreIpcRequest::CancelActive {
            lease: Some(lease.clone()),
        })
        .await;
    match cancel {
        CoreIpcResponse::ActiveCancelled {
            cancelled,
            cleanup_confirmed,
        } => {
            assert!(cancelled, "active batch should report cancelled");
            assert!(cleanup_confirmed, "held input release should be confirmed");
        }
        other => panic!("expected ActiveCancelled, got {other:?}"),
    }
    let response = tokio::time::timeout(Duration::from_millis(1500), batch_task)
        .await
        .expect("cancelled batch did not settle")
        .unwrap();
    let receipt = match response {
        CoreIpcResponse::BatchSubmitted { receipt } => receipt,
        other => panic!("expected BatchSubmitted, got {other:?}"),
    };
    assert_eq!(receipt.items[0].outcome, StepOutcome::Executed);
    assert_eq!(receipt.items[1].outcome, StepOutcome::Interrupted);
    assert_eq!(receipt.items[1].code.as_deref(), Some("cancelled"));
    assert_eq!(receipt.items[2].outcome, StepOutcome::Skipped);
    assert!(receipt.held.buttons.is_empty(), "{:?}", receipt.held);
    assert!(receipt.held.keys.is_empty(), "{:?}", receipt.held);
    assert!(receipt.cleanup.confirmed, "{:?}", receipt.cleanup);
    assert!(fake.held_keys().is_empty(), "held inputs must be released");
    let click_after = fake
        .recorded()
        .iter()
        .filter(|primitive| matches!(primitive, divekit_contract::Primitive::Click { .. }))
        .count();
    assert_eq!(click_after, click_before, "click after cancellation must not land");
    wait_for_state(&server, divekit_contract::SessionState::Ready).await;
}

#[tokio::test]
async fn d09_leaseless_cancel_cannot_preempt_active_holder_and_same_session_withdraws_pending_direct() {
    // Part 1 (Standard mode): Session A runs Shift + WaitMs(200) + Click + KeyUp(Shift).
    // A lease-less CancelActive(None) (e.g. from pure text Q&A session B) MUST be rejected
    // as Busy and MUST NOT cancel A or release Shift.
    {
        let (fake, control, server, _dir) = setup_server(ExecutionMode::Standard).await;
        let lease = acquire_lease(&server).await;
        let point = Target::Point(NormPoint { x: 0.5, y: 0.5 });
        let obs = control.observe(CaptureRequest::default()).await.unwrap();
        let st = status(&server).await;
        let batch_task = tokio::spawn({
            let server = server.clone();
            let lease = lease.clone();
            async move {
                server
                    .core_request(CoreIpcRequest::Submit {
                        lease,
                        envelope: Envelope {
                            session_id: st.session_id.clone(),
                            generation_id: st.generation_id,
                            seq: st.next_seq,
                            command_id: "session-a-batch".into(),
                            observation_id: Some(obs.observation_id),
                            scene_revision: st.scene_revision,
                        },
                        action: CoreAction::Batch {
                            steps: vec![
                                CoreAction::KeyDown {
                                    key: "Shift".into(),
                                },
                                CoreAction::WaitMs(200),
                                CoreAction::Click {
                                    target: point,
                                    button: MouseButton::Left,
                                    count: 1,
                                },
                                CoreAction::KeyUp {
                                    key: "Shift".into(),
                                },
                            ],
                        },
                    })
                    .await
            }
        });
        let mut shift_held = false;
        for _ in 0..300 {
            if !fake.held_keys().is_empty() {
                shift_held = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(shift_held, "Session A must hold Shift during batch");
        let foreign_cancel = server
            .core_request(CoreIpcRequest::CancelActive { lease: None })
            .await;
        assert!(
            matches!(foreign_cancel, CoreIpcResponse::Busy { .. }),
            "expected Busy for lease-less cancel, got {foreign_cancel:?}"
        );
        let a_resp = tokio::time::timeout(Duration::from_millis(2000), batch_task)
            .await
            .expect("session A batch settled")
            .unwrap();
        let a_receipt = match a_resp {
            CoreIpcResponse::BatchSubmitted { receipt } => receipt,
            other => panic!("expected BatchSubmitted, got {other:?}"),
        };
        assert!(
            a_receipt
                .items
                .iter()
                .all(|item| item.outcome == StepOutcome::Executed),
            "foreign lease-less cancel must not interrupt session A: {a_receipt:?}"
        );
        wait_for_state(&server, divekit_contract::SessionState::Ready).await;
    }

    // Part 2 (StepConfirm mode): pending direct action cannot be cancelled by a foreign
    // lease-less caller, MUST be withdrawn immediately by same-session CancelActive(Some(lease)),
    // leaves old approval inert, and lets the same session continue right away.
    let overlay = Arc::new(FakeOverlay::new());
    let overlay_dyn: Arc<dyn Overlay> = overlay.clone();
    let (fake, control, server, _dir) =
        setup_server_with_overlay(ExecutionMode::StepConfirm, overlay_dyn).await;
    fake.set_windows(Some(three_windows()));
    let lease = acquire_lease(&server).await;

    let st = status(&server).await;
    let env = envelope(&st, "direct-step-confirm-withdraw");
    let direct_task = tokio::spawn({
        let server = server.clone();
        let lease = lease.clone();
        async move {
            send_direct(
                &server,
                Some(lease),
                Some(env),
                DesktopDirect::FocusWindow {
                    window: "0x200".into(),
                },
            )
            .await
        }
    });
    let (review_id, presentation_id) = wait_for_review_prompt(&overlay).await;
    // Foreign lease-less cancel still cannot withdraw Session A's pending review card.
    let foreign_withdraw = server
        .core_request(CoreIpcRequest::CancelActive { lease: None })
        .await;
    assert!(
        matches!(foreign_withdraw, CoreIpcResponse::Busy { .. }),
        "expected Busy for foreign withdraw, got {foreign_withdraw:?}"
    );

    // Same-session redirect cancels and withdraws pending.direct immediately.
    let own_cancel = server
        .core_request(CoreIpcRequest::CancelActive {
            lease: Some(lease.clone()),
        })
        .await;
    match own_cancel {
        CoreIpcResponse::ActiveCancelled { cancelled, .. } => {
            assert!(cancelled, "withdrawing pending.direct must report cancelled=true");
        }
        other => panic!("expected ActiveCancelled, got {other:?}"),
    }
    let withdrawn = expect_outcome(
        tokio::time::timeout(Duration::from_millis(1000), direct_task)
            .await
            .expect("withdrawn pending direct must settle immediately")
            .unwrap(),
    );
    assert!(!withdrawn.ok);
    assert_eq!(withdrawn.state, "not_executed");
    assert_eq!(withdrawn.executed, 0);
    assert_eq!(
        withdrawn.error.as_ref().map(|e| e.code.as_str()),
        Some("cancelled")
    );
    // Stale approval of the withdrawn review_id must execute zero actions (0x100 stays active).
    overlay.emit(OverlayEvent::ConfirmClicked(ReviewActivation {
        review_id,
        presentation_id,
        verified_origin: true,
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let active_after_stale = control
        .observe(CaptureRequest::default())
        .await
        .unwrap()
        .active_window
        .map(|w| w.id);
    assert_eq!(
        active_after_stale.as_deref(),
        Some("0x100"),
        "stale approval after withdrawal must execute zero actions"
    );
    wait_for_state(&server, divekit_contract::SessionState::Ready).await;

    // Session A can immediately continue with a new direct action and confirm it.
    let st2 = status(&server).await;
    let env2 = envelope(&st2, "direct-step-confirm-after-withdraw");
    let followup_task = tokio::spawn({
        let server = server.clone();
        let lease = lease.clone();
        async move {
            send_direct(
                &server,
                Some(lease),
                Some(env2),
                DesktopDirect::FocusWindow {
                    window: "0x200".into(),
                },
            )
            .await
        }
    });
    let (review_id_2, presentation_id_2) = wait_for_review_prompt(&overlay).await;
    assert_ne!(review_id_2, review_id);
    tokio::time::sleep(Duration::from_millis(50)).await;
    overlay.emit(OverlayEvent::ConfirmClicked(ReviewActivation {
        review_id: review_id_2,
        presentation_id: presentation_id_2,
        verified_origin: true,
    }));
    let followup = expect_outcome(
        tokio::time::timeout(Duration::from_secs(2), followup_task)
            .await
            .expect("follow-up direct settled")
            .unwrap(),
    );
    assert!(followup.ok, "{followup:?}");
    assert_eq!(followup.executed, 1);
    let active_after_confirm = control
        .observe(CaptureRequest::default())
        .await
        .unwrap()
        .active_window
        .map(|w| w.id);
    assert_eq!(active_after_confirm.as_deref(), Some("0x200"));
}
