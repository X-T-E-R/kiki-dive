#![cfg(target_os = "windows")]

use std::time::Instant;

use cua_a11y::win32_host::{SNAPSHOT_MAX_ELEMENTS, Win32AutomationHost};
use cua_a11y::xa11y_core::capture::CaptureOptions;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

#[test]
fn foreground_bounded_capture_honors_xa11y_capture_options_without_stealing_focus() {
    let fg_before = unsafe { GetForegroundWindow() }.0 as isize;
    assert!(
        fg_before != 0,
        "a foreground window is required for Windows UIA verification"
    );
    let host = Win32AutomationHost::new().expect("Win32AutomationHost::new");
    host.check_uipi_target(fg_before, "p1_a11y_budget_test")
        .expect("foreground window must pass UIPI preflight");

    // Full observation (saved-ref uniqueness contract) remains intact on the same host.
    let t0 = Instant::now();
    let full = host.snapshot_window(fg_before).expect("snapshot_window");
    let full_elapsed = t0.elapsed();
    assert!(!full.is_empty() && full.len() <= SNAPSHOT_MAX_ELEMENTS);

    // Root-inclusive donor budget: max_nodes=1 returns only the root and reads no children.
    let root_only = host
        .snapshot_window_bounded(fg_before, &CaptureOptions::new().max_depth(2).max_nodes(1))
        .expect("snapshot_window_bounded(depth=2, max_nodes=1)");
    assert_eq!(root_only.nodes.len(), 1, "max_nodes=1 must return only the root");
    assert_eq!(root_only.root().depth, 0);
    assert!(root_only.truncated.by_nodes);

    // Out-of-range max_nodes=0 is clamped to the root-inclusive minimum of 1.
    let clamped = host
        .snapshot_window_bounded(fg_before, &CaptureOptions::new().max_depth(10).max_nodes(0))
        .expect("snapshot_window_bounded(max_nodes=0) must clamp to 1");
    assert_eq!(clamped.nodes.len(), 1);

    // Depth=0 exposes only the root and marks the donor depth truncation.
    let depth_zero = host
        .snapshot_window_bounded(fg_before, &CaptureOptions::new().max_depth(0).max_nodes(64))
        .expect("snapshot_window_bounded(depth=0)");
    assert_eq!(depth_zero.nodes.len(), 1);
    assert!(depth_zero.truncated.by_depth);

    // Depth-limited donor capture keeps every node at or above the root within depth 2.
    let depth_two = host
        .snapshot_window_bounded(fg_before, &CaptureOptions::new().max_depth(2).max_nodes(64))
        .expect("snapshot_window_bounded(depth=2, max_nodes=64)");
    let depth_two_reached = depth_two.nodes.iter().map(|node| node.depth).max().unwrap_or(0);
    assert!(depth_two.nodes.len() <= 64);
    assert!(depth_two_reached <= 2, "depth=2 reached {}", depth_two_reached);

    // Regular bounded capture honors both donor max_depth=10 and max_nodes=64.
    let t1 = Instant::now();
    let bounded = host
        .snapshot_window_bounded(fg_before, &CaptureOptions::new().max_depth(10).max_nodes(64))
        .expect("snapshot_window_bounded(depth=10, max_nodes=64)");
    let bounded_elapsed = t1.elapsed();
    let reached = bounded.nodes.iter().map(|node| node.depth).max().unwrap_or(0);
    assert!(
        bounded.nodes.len() <= 64,
        "max_nodes=64 returned {} nodes",
        bounded.nodes.len()
    );
    assert!(reached <= 10, "max_depth=10 reached depth {}", reached);
    // Handles returned by the donor walk remain valid in the host's shared provider.
    bounded
        .root()
        .element
        .identity()
        .expect("captured root identity resolves on the shared WindowsProvider");

    let fg_after = unsafe { GetForegroundWindow() }.0 as isize;
    assert_eq!(
        fg_before, fg_after,
        "bounded UIA capture must not steal foreground focus"
    );

    eprintln!(
        "BP-S2 UIA capture: full={} nodes in {:?}, bounded(d10,n64)={} nodes depth={} in {:?}, bounded(d2,n64)={} nodes depth={}, root_only={} node",
        full.len(),
        full_elapsed,
        bounded.nodes.len(),
        reached,
        bounded_elapsed,
        depth_two.nodes.len(),
        depth_two_reached,
        root_only.nodes.len()
    );
}
