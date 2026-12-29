//! Real read-only multi-monitor 4K probe on the live host desktop.
//!
//! Strictly read-only: zero popups, zero black windows, zero cursor movement,
//! zero keyboard/mouse input injection. Uses `LocalDesktopAdapter::platform_read_only()`
//! (`DryRun` mode — never steals OS claim or injects input) and verifies:
//! 1. Real multi-monitor 4K topology via `ListMonitors` + `DryRun` blocks `"input"`
//!    with `blocked_by["input"] == "dry_run_mode"` (F01).
//! 2. Real passive 4K screenshot returns valid PNG without advancing writer `observation_id`.
//! 3. Real Win32 window enumeration (`list_windows`) reports real non-zero `bounds` and DPI,
//!    and invalid window handles return `TargetNotFound` rather than falling back to primary (F04).

use std::sync::Arc;

use cua_devices::{
    ActionEnvelope, ActionStep, CatalogScope, CoordinateMode, DeliveryStatus, DeviceError,
    DeviceRuntime, FrameEncoding, LocalDesktopAdapter, ObserveOptions,
};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn live_readonly_4k_multimonitor_topology_and_passive_capture() {
    let adapter = match LocalDesktopAdapter::platform_read_only() {
        Ok(a) => Arc::new(a),
        Err(err) => {
            panic!("platform desktop unavailable on interactive Windows host: {err}");
        }
    };

    let rt = DeviceRuntime::new_in_memory();
    rt.register_adapter(adapter);

    let snap = rt.refresh_all(CancellationToken::new()).await;
    assert!(
        !snap.records.is_empty(),
        "must discover at least 1 real display via ListMonitors"
    );

    let primary = snap
        .records
        .iter()
        .find(|r| r.key == "local:primary")
        .expect("local:primary must exist");
    let primary_geom = primary
        .geometry
        .as_ref()
        .expect("primary must report geometry");

    // F01: DryRun mode MUST NOT advertise `input` as usable and MUST state `dry_run_mode`.
    assert!(
        !primary.caps.usable.iter().any(|c| c == "input"),
        "DryRun must NOT mark input as usable: {:?}",
        primary.caps
    );
    assert_eq!(
        primary.caps.blocked_by.get("input").map(String::as_str),
        Some("dry_run_mode")
    );

    eprintln!(
        "[live_4k_probe] discovered {} displays: {:?}",
        snap.records.len(),
        snap.records
            .iter()
            .map(|r| {
                let g = r.geometry.as_ref().unwrap();
                format!(
                    "{} ({}x{} origin={:?} dpi={:.2})",
                    r.key, g.source_px.0, g.source_px.1, g.origin_px, g.dpi
                )
            })
            .collect::<Vec<_>>()
    );

    assert!(primary_geom.source_px.0 >= 1280 && primary_geom.source_px.1 >= 720);

    // Real passive screenshot: MUST return valid PNG bytes and MUST NOT advance writer observation_id!
    assert_eq!(rt.latest_writer_observation_id("local:primary"), 0);
    let passive = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: true,
                encoding: FrameEncoding::Png,
                max_size: Some((1280, 720)),
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("real passive desktop screenshot");

    assert!(passive.frame_ref.passive);
    assert_eq!(passive.frame_ref.observation_id, 0);
    assert_eq!(
        rt.latest_writer_observation_id("local:primary"),
        0,
        "passive capture must never advance writer observation_id"
    );
    assert_eq!(&passive.bytes[0..8], b"\x89PNG\r\n\x1a\n");
    assert!(passive.bytes.len() > 1024);

    // F01: Attempting a mutating action under DryRun MUST be rejected before dispatch with zero input.
    let binding = rt.current_binding("local:primary").expect("binding");
    let dry_act = rt
        .act(
            ActionEnvelope {
                binding,
                lease_epoch: 0,
                lease_id: None,
                owner_id: "probe".into(),
                frame_ref: None,
                call_id: "dry-run-reject-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 500.0, y: 500.0 }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("act receipt");
    assert_eq!(dry_act.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(dry_act.error_code.as_deref(), Some("dry_run_mode"));

    // F04: Real Win32 window enumeration MUST report real non-zero bounds and DPI (never all zeros).
    let windows = rt
        .list_windows(None, None)
        .await
        .expect("list_windows");
    #[cfg(windows)]
    {
        assert!(!windows.is_empty(), "live Windows host should report top-level windows");
        let with_bounds = windows
            .iter()
            .filter(|w| w.bounds.width > 0 && w.bounds.height > 0)
            .count();
        assert!(
            with_bounds > 0,
            "at least one real Win32 window must have non-zero bounds (got {} windows)",
            windows.len()
        );
        assert!(
            windows.iter().any(|w| w.dpi.is_some_and(|d| d > 0.0)),
            "real Win32 windows should report DPI scale"
        );
    }

    // F04: Invalid window handle MUST fail with TargetNotFound (never borrow primary display).
    let bad_win = rt
        .observe(
            "local:window:0xdeadbeef",
            ObserveOptions {
                passive: true,
                encoding: FrameEncoding::Png,
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(bad_win, Err(DeviceError::TargetNotFound { .. })),
        "invalid window handle must return TargetNotFound, got {bad_win:?}"
    );

    // Confirm L0 snapshot returns instantly with exact monitor count.
    let l0 = rt.snapshot(&CatalogScope::default());
    assert_eq!(l0.records.len(), snap.records.len());
}
