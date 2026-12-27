//! Live hardware verification against two Android phones configured via
//! `KIKI_LIVE_PHONE_A` (default `DEMO_PHONE_01`) and `KIKI_LIVE_PHONE_B`
//! (default `DEMO_PHONE_02`).
//!
//! Marked `#[ignore = "live android hardware e2e"]` so default `cargo test` NEVER
//! touches physical phones. Run explicitly via:
//! `cargo test -p cua-devices-android --test live_xiaomi_e2e -- --ignored --nocapture --test-threads=1`
//!
//! Strictly non-destructive:
//! - Uses ONLY `com.android.settings` (safe non-Tier-S system app) and asserts
//!   `com.android.settings` is truly settled in foreground before sending any scroll or a11y dump.
//! - Uses RAII `SleepRestoreGuard` so phones that started asleep are deterministically
//!   restored to sleep even if an assertion panics.
//! - Continuously drains both `FullH264` and `KeyframesOnly` subscribers in parallel.
//! - Verifies zero `adb forward` residue on normal shutdown AND on outer timeout abort
//!   during `start_device_session`.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use cua_devices_android::adb::{AdbDiscoveryOptions, AndroidAdbClient, resolve_phone_target};
use cua_devices_android::scrcpy::assets::{
    ScrcpyAssetDiscoveryOptions, ScrcpyAssetSource, resolve_scrcpy_v4_asset,
};
use cua_devices_android::scrcpy::protocol::{ScrcpyLaunchConfig, TouchAction};
use cua_devices_android::scrcpy::session::{ScrcpyV4Session, SubscriberConfig};
use cua_devices_android::win_process::configure_hidden_std_command;
use cua_devices_android::{AndroidError, ForegroundState, VisionGuard, VisionPolicy};
use tokio_util::sync::CancellationToken;

fn live_phone_a() -> String {
    std::env::var("KIKI_LIVE_PHONE_A")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "DEMO_PHONE_01".to_owned())
}

fn live_phone_b() -> String {
    std::env::var("KIKI_LIVE_PHONE_B")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "DEMO_PHONE_02".to_owned())
}

/// RAII guard that synchronously sends `input keyevent 223` (SLEEP) on Drop for any
/// phone that started asleep, preventing leaked awake screens even on test panic.
struct SleepRestoreGuard {
    adb_path: PathBuf,
    serials_to_sleep: Vec<String>,
}

impl SleepRestoreGuard {
    fn new(adb_path: PathBuf) -> Self {
        Self {
            adb_path,
            serials_to_sleep: Vec::new(),
        }
    }

    fn record(&mut self, serial: &str, was_awake: bool) {
        if !was_awake && !self.serials_to_sleep.iter().any(|s| s == serial) {
            self.serials_to_sleep.push(serial.to_owned());
        }
    }

    /// Explicitly restores every initially-asleep phone via `adb.sleep()` and verifies via
    /// independent `dumpsys power` readback that the screen actually returned to `!awake`.
    ///
    /// Removes each serial ONLY after independent readback confirms `!awake`, and continues
    /// restoring remaining devices even if an earlier device errors or stays awake.
    async fn restore_and_verify(&mut self, adb: &AndroidAdbClient) {
        let pending = self.serials_to_sleep.clone();
        let mut failures: Vec<String> = Vec::new();
        for serial in pending {
            match adb.sleep(&serial, CancellationToken::new()).await {
                Ok(st) if !st.awake => {
                    self.serials_to_sleep.retain(|s| s != &serial);
                    println!(
                        "[LIVE RESTORE] {serial} confirmed back to sleep (wakefulness={})",
                        st.wakefulness
                    );
                }
                Ok(st) => {
                    failures.push(format!(
                        "{serial}: independent dumpsys power readback remained awake ({st:?})"
                    ));
                }
                Err(err) => {
                    failures.push(format!("{serial}: adb.sleep failed: {err}"));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "failed to restore sleep on one or more phones: {}",
            failures.join("; ")
        );
    }
}

impl Drop for SleepRestoreGuard {
    fn drop(&mut self) {
        for serial in &self.serials_to_sleep {
            let mut cmd = std::process::Command::new(&self.adb_path);
            cmd.args(["-s", serial, "shell", "input", "keyevent", "223"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            configure_hidden_std_command(&mut cmd);
            match cmd.status() {
                Ok(status) if status.success() => {}
                Ok(status) => {
                    eprintln!(
                        "[LIVE RESTORE WARN] SleepRestoreGuard on {serial} exited with {status}"
                    );
                }
                Err(err) => {
                    eprintln!(
                        "[LIVE RESTORE WARN] SleepRestoreGuard failed spawning adb for {serial}: {err}"
                    );
                }
            }
        }
    }
}

async fn list_adb_forwards(adb: &AndroidAdbClient) -> Vec<String> {
    let out = adb
        .executor()
        .run_adb(
            &["forward".to_owned(), "--list".to_owned()],
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .expect("adb forward --list");
    assert!(out.succeeded(), "adb forward --list must exit 0");
    let mut lines: Vec<String> = out
        .stdout_string()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

/// Wakes phone, unlocks non-secure keyguard, launches `com.android.settings`, and
/// polls until `current_foreground` confirms `Settled { package: "com.android.settings", .. }`.
async fn ensure_settings_foreground(
    adb: &AndroidAdbClient,
    serial: &str,
    cancel: &CancellationToken,
) -> ForegroundState {
    let wake = adb
        .wake(serial, true, cancel.clone())
        .await
        .unwrap_or_else(|e| panic!("wake failed on {serial}: {e}"));
    assert!(
        wake.unlocked,
        "phone {serial} must unlock before Settings verification (reason={:?}, state={:?})",
        wake.reason, wake.state
    );
    adb.launch_app(serial, "com.android.settings", cancel.clone())
        .await
        .unwrap_or_else(|e| panic!("launch com.android.settings failed on {serial}: {e}"));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let fg = adb
            .current_foreground(serial, cancel.clone())
            .await
            .unwrap_or_else(|e| panic!("current_foreground failed on {serial}: {e}"));
        if matches!(fg, ForegroundState::Settled { ref package, .. } if package == "com.android.settings")
        {
            return fg;
        }
        assert!(
            Instant::now() < deadline,
            "com.android.settings never settled in foreground on {serial} (last fg={fg:?})"
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

fn percentile_ms(samples: &mut [f64], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let idx = (((samples.len() - 1) as f64) * pct).round() as usize;
    samples[idx.min(samples.len() - 1)]
}

#[derive(Debug)]
struct StreamBenchmarkReport {
    label: String,
    serial: String,
    device_name: String,
    video_dims: (u32, u32),
    codec_profile: String,
    control_ready: bool,
    has_valid_frame: bool,
    first_frame_latency_ms: Option<u64>,
    duration_secs: f64,
    h264_frames_received: usize,
    h264_keyframes_received: usize,
    bytes_received: usize,
    measured_h264_recv_fps: f64,
    kbps: f64,
    interval_p50_ms: f64,
    interval_p95_ms: f64,
    interval_max_ms: f64,
    peak_queued_bytes: usize,
    keyframe_observer_frames: usize,
    motion_swipes_completed: usize,
    focus_lost_during_motion: bool,
}

impl StreamBenchmarkReport {
    fn summary_line(&self) -> String {
        format!(
            "[{}] serial={} name={:?} dims={}x{} profile={} ctrl_ready={} valid_frame={} first_frame_ms={:?} dur={:.2}s h264_recv_frames={} keys={} bytes={} h264_recv_fps={:.2} bitrate={:.0}kbps p50={:.2}ms p95={:.2}ms max={:.2}ms peak_q={}B kf_sub_frames={} swipes={} focus_lost={}",
            self.label,
            self.serial,
            self.device_name,
            self.video_dims.0,
            self.video_dims.1,
            self.codec_profile,
            self.control_ready,
            self.has_valid_frame,
            self.first_frame_latency_ms,
            self.duration_secs,
            self.h264_frames_received,
            self.h264_keyframes_received,
            self.bytes_received,
            self.measured_h264_recv_fps,
            self.kbps,
            self.interval_p50_ms,
            self.interval_p95_ms,
            self.interval_max_ms,
            self.peak_queued_bytes,
            self.keyframe_observer_frames,
            self.motion_swipes_completed,
            self.focus_lost_during_motion,
        )
    }
}

/// Samples a live scrcpy v4 session with BOTH a full-rate H.264 subscriber and a continuously
/// drained `KeyframesOnly` tile subscriber in parallel.
///
/// When `drive_motion = true`, uses the real live `session.video_geometry()` dimensions (never
/// clamped floor sizes) and re-checks `current_foreground == com.android.settings` before EVERY
/// touch DOWN, aborting immediately on focus loss.
async fn sample_session_metrics(
    label: &str,
    adb: &AndroidAdbClient,
    session: &ScrcpyV4Session,
    window: Duration,
    drive_motion: bool,
) -> StreamBenchmarkReport {
    let mut fast = session.subscribe_video(SubscriberConfig::full_rate_h264("bench-60fps"));
    let mut kf_sub = session.subscribe_video(SubscriberConfig::keyframes_only("bench-keyframes"));

    // Drain all pre-window historical replay frames from BOTH subscribers and record the
    // high-water sequence number so historical replayed IDRs can NEVER count as new window IDRs.
    let mut pre_window_seq = 0u64;
    while let Some(f) = fast.try_recv() {
        pre_window_seq = pre_window_seq.max(f.seq);
    }
    while let Some(f) = kf_sub.try_recv() {
        pre_window_seq = pre_window_seq.max(f.seq);
    }
    let window_start = Instant::now();

    let bench_cancel = CancellationToken::new();
    let kf_cancel = bench_cancel.clone();
    let kf_task = tokio::spawn(async move {
        let mut count = 0usize;
        loop {
            tokio::select! {
                biased;
                _ = kf_cancel.cancelled() => break,
                maybe = kf_sub.recv() => match maybe {
                    Some(f) => {
                        assert!(f.is_keyframe, "KeyframesOnly subscriber must only yield IDR keyframes");
                        if f.seq > pre_window_seq && f.received_at >= window_start {
                            count += 1;
                        }
                    }
                    None => break,
                }
            }
        }
        count
    });

    if drive_motion {
        let ctrl = session
            .control()
            .expect("control handle required for motion benchmark");
        // Request a fresh IDR keyframe during active sampling and assert the control write succeeds.
        ctrl.reset_video()
            .expect("reset_video() must succeed before active motion sampling");
    }

    let motion_task = if drive_motion {
        let ctrl = session
            .control()
            .expect("control handle required for motion benchmark")
            .clone();
        let adb_clone = adb.clone();
        let serial = session.info().serial.clone();
        let mc = bench_cancel.clone();
        Some(tokio::spawn(async move {
            let mut swipes_completed = 0usize;
            let mut focus_lost = false;
            let mut down_dir = true;
            while !mc.is_cancelled() {
                // Re-verify `com.android.settings` foreground BEFORE every touch DOWN!
                let fg = match adb_clone.current_foreground(&serial, mc.clone()).await {
                    Ok(fg) => fg,
                    Err(_) => break,
                };
                if !matches!(fg, ForegroundState::Settled { ref package, .. } if package == "com.android.settings")
                {
                    focus_lost = true;
                    break;
                }

                let geom = ctrl.video_geometry();
                assert!(
                    geom.width > 0 && geom.height > 0,
                    "live scrcpy video_geometry must be non-zero on {serial}"
                );
                let (w, h) = (geom.width, geom.height);
                let cx = (w / 2) as i32;
                let y_top = (h as f64 * 0.30) as i32;
                let y_bot = (h as f64 * 0.72) as i32;
                let (y0, y1) = if down_dir { (y_bot, y_top) } else { (y_top, y_bot) };
                down_dir = !down_dir;
                ctrl.send_touch(TouchAction::Down, 0, cx, y0, w, h, 1)
                    .expect("send_touch Down");
                let steps = 28i32;
                for i in 1..=steps {
                    if mc.is_cancelled() {
                        break;
                    }
                    let y = y0 + (y1 - y0) * i / steps;
                    ctrl.send_touch(TouchAction::Move, 0, cx, y, w, h, 1)
                        .expect("send_touch Move");
                    tokio::time::sleep(Duration::from_millis(12)).await;
                }
                ctrl.send_touch(TouchAction::Up, 0, cx, y1, w, h, 0)
                    .expect("send_touch Up");
                swipes_completed += 1;
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            let _ = ctrl.release_all_and_flush(Duration::from_millis(200)).await;
            (swipes_completed, focus_lost)
        }))
    } else {
        None
    };

    let started = Instant::now();
    let deadline = started + window;
    let mut frames = 0usize;
    let mut keyframes = 0usize;
    let mut bytes = 0usize;
    let mut peak_queued = 0usize;
    let mut prev_ts: Option<Instant> = None;
    let mut intervals_ms: Vec<f64> = Vec::new();

    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem.min(Duration::from_millis(200)), fast.recv()).await {
            Ok(Some(frame)) => {
                if frame.seq <= pre_window_seq {
                    continue;
                }
                frames += 1;
                if frame.is_keyframe {
                    keyframes += 1;
                }
                bytes += frame.annex_b.len();
                peak_queued = peak_queued.max(fast.queued_bytes());
                if let Some(prev) = prev_ts {
                    intervals_ms.push(
                        frame.received_at.saturating_duration_since(prev).as_secs_f64() * 1000.0,
                    );
                }
                prev_ts = Some(frame.received_at);
            }
            Ok(None) => break,
            Err(_) => {}
        }
    }

    bench_cancel.cancel();
    let (motion_swipes_completed, focus_lost_during_motion) = if let Some(task) = motion_task {
        task.await.expect("motion task must not panic")
    } else {
        (0, false)
    };
    let kf_frames = kf_task.await.expect("keyframe observer task must not panic");

    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    let info = session.info();
    StreamBenchmarkReport {
        label: label.to_owned(),
        serial: info.serial.clone(),
        device_name: info.device_name.clone(),
        video_dims: (info.width, info.height),
        codec_profile: info.codec_profile.clone(),
        control_ready: info.control_ready,
        has_valid_frame: info.has_valid_frame,
        first_frame_latency_ms: info.first_frame_latency_ms,
        duration_secs: elapsed,
        h264_frames_received: frames,
        h264_keyframes_received: keyframes,
        bytes_received: bytes,
        measured_h264_recv_fps: frames as f64 / elapsed,
        kbps: (bytes as f64 * 8.0) / (elapsed * 1000.0),
        interval_p50_ms: percentile_ms(&mut intervals_ms, 0.50),
        interval_p95_ms: percentile_ms(&mut intervals_ms, 0.95),
        interval_max_ms: percentile_ms(&mut intervals_ms, 1.00),
        peak_queued_bytes: peak_queued,
        keyframe_observer_frames: kf_frames,
        motion_swipes_completed,
        focus_lost_during_motion,
    }
}

#[tokio::test]
#[ignore = "live android hardware e2e"]
async fn live_dual_xiaomi_identity_geometry_screen_state_and_tier_s_symmetry() {
    let (adb, resolved) = AndroidAdbClient::discover(&AdbDiscoveryOptions::default())
        .expect("adb must be installed on host");
    println!(
        "[LIVE] ADB resolved: {} ({:?})",
        resolved.path.display(),
        resolved.source
    );
    let mut sleep_guard = SleepRestoreGuard::new(resolved.path.clone());

    let cancel = CancellationToken::new();
    let devices = adb
        .discover_canonical_devices(cancel.clone())
        .await
        .expect("discover_canonical_devices");
    assert!(devices.len() >= 2);

    let phone_a = live_phone_a();
    let phone_b = live_phone_b();
    let p12 = devices
        .iter()
        .find(|d| d.canonical_serial == phone_a)
        .unwrap_or_else(|| panic!("Phone A ({phone_a}) must be connected"));
    let p14 = devices
        .iter()
        .find(|d| d.canonical_serial == phone_b)
        .unwrap_or_else(|| panic!("Phone B ({phone_b}) must be connected"));
    assert_ne!(p12.input_domain, p14.input_domain);
    assert!(p12.hardware_verified && p14.hardware_verified);

    let auto_err = resolve_phone_target("phone:auto", &devices, None, None)
        .expect_err("phone:auto with 2 online Xiaomis must return AmbiguousTarget");
    assert!(matches!(auto_err, AndroidError::AmbiguousTarget { .. }));

    for serial in [phone_a.as_str(), phone_b.as_str()] {
        let size = adb
            .query_display_size(serial, cancel.clone())
            .await
            .expect("wm size");
        let state = adb
            .screen_state(serial, cancel.clone())
            .await
            .expect("screen_state");
        sleep_guard.record(serial, state.awake);
        let ime = adb
            .query_ime(serial, cancel.clone())
            .await
            .expect("query_ime");
        let fg = adb
            .current_foreground(serial, cancel.clone())
            .await
            .expect("current_foreground");
        println!(
            "[LIVE] {serial}: wm_size={size:?} awake={} locked={} secure={:?} ime={} fg={fg:?}",
            state.awake, state.locked, state.secure, ime.current
        );
        assert!(size.0 >= 1080 && size.1 >= 2400);
    }

    // Wake Phone A, confirm `com.android.settings` is truly settled, and verify live a11y symmetry!
    let guard = VisionGuard::new(VisionPolicy::default());
    let fg = ensure_settings_foreground(&adb, &phone_a, &cancel).await;
    println!("[LIVE] Phone A settled foreground: {fg:?}");

    // Positive control: live focus (override = None!) on com.android.settings -> nodes > 0, count == 1!
    let dump = adb
        .dump_accessibility_tree(&phone_a, &guard, None, cancel.clone())
        .await
        .expect("Settings a11y dump must succeed on live focus");
    println!(
        "[LIVE] Phone A Settings a11y dump: nodes={} a11y_requests_count={}",
        dump.nodes.len(),
        guard.a11y_requests_count()
    );
    assert!(!dump.nodes.is_empty());
    let count_after_settings = guard.a11y_requests_count();
    assert!(count_after_settings >= 1);

    // Negative controls at the exact same observer: Tier S overrides tighten gate -> count unchanged!
    for tier_s_pkg in ["com.taobao.taobao", "com.tencent.mm", "com.eg.android.AlipayGphone"] {
        let err = adb
            .dump_accessibility_tree(
                &phone_a,
                &guard,
                Some(ForegroundState::settled(tier_s_pkg)),
                cancel.clone(),
            )
            .await
            .expect_err("Tier S MUST be blocked");
        assert!(matches!(err, AndroidError::TierSBlocked { .. }));
    }
    assert_eq!(guard.a11y_requests_count(), count_after_settings);
    sleep_guard.restore_and_verify(&adb).await;
}

#[tokio::test]
#[ignore = "live android hardware e2e"]
async fn live_dual_xiaomi_scrcpy_v4_bidirectional_single_and_concurrent_60fps_benchmark() {
    let (adb, resolved) = AndroidAdbClient::discover(&AdbDiscoveryOptions::default())
        .expect("adb must be installed");
    let mut sleep_guard = SleepRestoreGuard::new(resolved.path.clone());

    let asset = resolve_scrcpy_v4_asset(&ScrcpyAssetDiscoveryOptions::default())
        .expect("Dive bundled scrcpy-server-v4.0.jar must verify SHA-256");
    assert_eq!(asset.source, ScrcpyAssetSource::DiveBundled);
    println!(
        "[LIVE] Using Dive scrcpy v{} asset: {} (sha256_verified={})",
        asset.version.raw,
        asset.path.display(),
        asset.sha256_verified
    );

    let baseline_forwards = list_adb_forwards(&adb).await;
    println!(
        "[LIVE] Baseline adb forwards ({}): {:?}",
        baseline_forwards.len(),
        baseline_forwards
    );

    let phone_a = live_phone_a();
    let phone_b = live_phone_b();
    let cancel = CancellationToken::new();
    for serial in [phone_a.as_str(), phone_b.as_str()] {
        let st = adb.screen_state(serial, cancel.clone()).await.unwrap();
        sleep_guard.record(serial, st.awake);
        let _ = ensure_settings_foreground(&adb, serial, &cancel).await;
    }

    let cfg = ScrcpyLaunchConfig::read_only_preview();

    // 1. Single-device benchmarks (static + active motion in confirmed Settings)
    for serial in [phone_a.as_str(), phone_b.as_str()] {
        let session = ScrcpyV4Session::start_device_session(
            &adb,
            serial,
            &asset.path,
            cfg.clone(),
            cancel.clone(),
        )
        .await
        .unwrap_or_else(|e| panic!("scrcpy v4 startup failed on {serial}: {e}"));

        let static_rep = sample_session_metrics(
            "SINGLE-STATIC",
            &adb,
            &session,
            Duration::from_secs(3),
            false,
        )
        .await;
        println!("{}", static_rep.summary_line());

        // Independent touch-effect proof: capture Settings screenshot before & after a verified
        // downward scrcpy scroll swipe, decode both PNGs, crop out top status bar + bottom nav bar
        // (y in 20%..85%), and assert real pixel displacement inside the Settings list content area.
        let fg_check = adb.current_foreground(serial, cancel.clone()).await.unwrap();
        assert!(
            matches!(fg_check, ForegroundState::Settled { ref package, .. } if package == "com.android.settings"),
            "Settings must remain foreground before touch verification on {serial} (got {fg_check:?})"
        );
        let png_before = adb.screenshot_png(serial, cancel.clone()).await.unwrap();
        {
            let ctrl = session.control().expect("control handle");
            let geom = ctrl.video_geometry();
            assert!(geom.width > 0 && geom.height > 0);
            let cx = (geom.width / 2) as i32;
            let y0 = (geom.height as f64 * 0.75) as i32;
            let y1 = (geom.height as f64 * 0.25) as i32;
            ctrl.send_touch(TouchAction::Down, 0, cx, y0, geom.width, geom.height, 1)
                .unwrap();
            for i in 1..=20 {
                let y = y0 + (y1 - y0) * i / 20;
                ctrl.send_touch(TouchAction::Move, 0, cx, y, geom.width, geom.height, 1)
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
            ctrl.send_touch(TouchAction::Up, 0, cx, y1, geom.width, geom.height, 0)
                .unwrap();
            let flush = ctrl.release_all_and_flush(Duration::from_millis(200)).await;
            assert!(
                flush.delivered && !flush.unknown_delivery,
                "scrcpy Settings scroll UP must confirm TCP flush on {serial} (got {flush:?})"
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        let png_after = adb.screenshot_png(serial, cancel.clone()).await.unwrap();
        let img_before = image::load_from_memory_with_format(
            &png_before.png_bytes,
            image::ImageFormat::Png,
        )
        .expect("decode before PNG")
        .to_rgba8();
        let img_after = image::load_from_memory_with_format(
            &png_after.png_bytes,
            image::ImageFormat::Png,
        )
        .expect("decode after PNG")
        .to_rgba8();
        assert_eq!(img_before.dimensions(), img_after.dimensions());
        let (img_w, img_h) = img_before.dimensions();
        let y_start = (img_h * 20) / 100;
        let y_end = (img_h * 85) / 100;
        let mut changed_px = 0usize;
        let mut total_px = 0usize;
        for y in y_start..y_end {
            for x in 0..img_w {
                let a = img_before.get_pixel(x, y).0;
                let b = img_after.get_pixel(x, y).0;
                let diff = (a[0] as i32 - b[0] as i32).abs()
                    + (a[1] as i32 - b[1] as i32).abs()
                    + (a[2] as i32 - b[2] as i32).abs();
                if diff > 15 {
                    changed_px += 1;
                }
                total_px += 1;
            }
        }
        let changed_ratio = changed_px as f64 / total_px.max(1) as f64;
        println!(
            "[LIVE SCROLL VERIFY] {serial}: content crop y={y_start}..{y_end} ({img_w}x{img_h}) changed={changed_px}/{total_px} ({:.2}%)",
            changed_ratio * 100.0
        );
        assert!(
            changed_ratio >= 0.02,
            "independent content-crop screencap on {serial} must show real Settings list scroll (>=2% changed in y=20%..85%, got {:.2}%)",
            changed_ratio * 100.0
        );

        let motion_rep = sample_session_metrics(
            "SINGLE-MOTION",
            &adb,
            &session,
            Duration::from_secs(6),
            true,
        )
        .await;
        println!("{}", motion_rep.summary_line());

        assert!(motion_rep.control_ready);
        assert!(motion_rep.video_dims.0 > 0 && motion_rep.video_dims.1 > 0);
        assert!(!motion_rep.focus_lost_during_motion, "Settings lost focus during SINGLE-MOTION on {serial}");
        assert!(motion_rep.motion_swipes_completed >= 1);
        assert!(
            motion_rep.keyframe_observer_frames > 0,
            "KeyframesOnly subscriber must observe > 0 live IDR keyframes on {serial}"
        );
        assert!(
            motion_rep.h264_frames_received >= 30,
            "active motion benchmark on {serial} should stream smoothly (got {} frames)",
            motion_rep.h264_frames_received
        );

        let cleanup = session.shutdown().await;
        println!("[LIVE SINGLE CLEANUP] {serial}: {cleanup:?}");
        assert!(cleanup.remove_succeeded);

        let after_forwards = list_adb_forwards(&adb).await;
        assert_eq!(
            after_forwards, baseline_forwards,
            "single session shutdown on {serial} must leave zero forward residue"
        );
    }

    // 2. Concurrent dual-device active-motion benchmark
    let (s12_res, s14_res) = tokio::join!(
        ScrcpyV4Session::start_device_session(
            &adb,
            &phone_a,
            &asset.path,
            cfg.clone(),
            cancel.clone()
        ),
        ScrcpyV4Session::start_device_session(
            &adb,
            &phone_b,
            &asset.path,
            cfg.clone(),
            cancel.clone()
        ),
    );
    let s12 = s12_res.expect("concurrent 12S Ultra start");
    let s14 = s14_res.expect("concurrent 14 Ultra start");

    let (r12, r14) = tokio::join!(
        sample_session_metrics("CONCURRENT-MOTION-12S", &adb, &s12, Duration::from_secs(8), true),
        sample_session_metrics("CONCURRENT-MOTION-14U", &adb, &s14, Duration::from_secs(8), true),
    );
    println!("{}", r12.summary_line());
    println!("{}", r14.summary_line());

    assert!(r12.control_ready && r14.control_ready);
    assert!(!r12.focus_lost_during_motion && !r14.focus_lost_during_motion);
    assert!(r12.motion_swipes_completed >= 1 && r14.motion_swipes_completed >= 1);
    assert!(
        r12.keyframe_observer_frames > 0 && r14.keyframe_observer_frames > 0,
        "both phones must deliver > 0 live IDR frames to KeyframesOnly observer"
    );
    assert!(r12.h264_frames_received >= 40 && r14.h264_frames_received >= 40);

    let (c12, c14) = tokio::join!(s12.shutdown(), s14.shutdown());
    println!("[LIVE CONCURRENT CLEANUP] 12S={c12:?} 14U={c14:?}");
    assert!(c12.remove_succeeded && c14.remove_succeeded);

    let final_forwards = list_adb_forwards(&adb).await;
    assert_eq!(
        final_forwards, baseline_forwards,
        "concurrent dual-Xiaomi shutdown must leave ZERO adb forward residue"
    );
    println!(
        "[LIVE] Final adb forwards exactly match baseline ({} entries).",
        final_forwards.len()
    );
    sleep_guard.restore_and_verify(&adb).await;
}

#[tokio::test]
#[ignore = "live android hardware e2e"]
async fn live_xiaomi_start_outer_timeout_abort_leaves_zero_forward_residue() {
    let (adb, _resolved) = AndroidAdbClient::discover(&AdbDiscoveryOptions::default())
        .expect("adb must be installed");
    let asset = resolve_scrcpy_v4_asset(&ScrcpyAssetDiscoveryOptions::default())
        .expect("Dive bundled scrcpy-server-v4.0.jar must verify SHA-256");

    let baseline_forwards = list_adb_forwards(&adb).await;
    let cfg = ScrcpyLaunchConfig::read_only_preview();

    let phone_a = live_phone_a();
    // Poll `adb forward --list` concurrently while `start_device_session` is running, and drop
    // the startup future IMMEDIATELY upon observing a brand-new `localabstract:scrcpy_*` forward
    // targeting `phone_a`. This proves we truly hit the post-forward-allocation abort
    // window rather than passing on premature failure or normal completion.
    let mut observed_and_aborted = None;
    for attempt in 0..3 {
        let cancel = CancellationToken::new();
        let mut saw_new_forward: Option<String> = None;
        let mut completed_early: Option<Result<ScrcpyV4Session, AndroidError>> = None;

        {
            let start_fut = ScrcpyV4Session::start_device_session(
                &adb,
                &phone_a,
                &asset.path,
                cfg.clone(),
                cancel,
            );
            tokio::pin!(start_fut);

            let poll_deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < poll_deadline {
                tokio::select! {
                    res = &mut start_fut => {
                        completed_early = Some(res);
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(20)) => {
                        let current = list_adb_forwards(&adb).await;
                        if let Some(new_entry) = current.into_iter().find(|line| {
                            line.starts_with(phone_a.as_str())
                                && line.contains("localabstract:scrcpy_")
                                && !baseline_forwards.iter().any(|b| b == line)
                        }) {
                            saw_new_forward = Some(new_entry);
                            break;
                        }
                    }
                }
            }
            // Leaving this block drops the pinned `start_fut` and runs `ScrcpyCleanupGuard::drop`!
        }

        if let Some(Ok(sess)) = completed_early {
            let _ = sess.shutdown().await;
            println!("[LIVE ABORT CHECK] attempt {attempt}: start finished before poll observed forward, retrying");
            continue;
        }
        if let Some(Err(err)) = completed_early {
            panic!("start_device_session failed before forward allocation on attempt {attempt}: {err}");
        }

        if let Some(entry) = saw_new_forward {
            observed_and_aborted = Some(entry);
            break;
        }
    }

    let aborted_entry = observed_and_aborted.expect(
        "must observe an active newly allocated localabstract:scrcpy_* forward before dropping start_device_session",
    );

    // Wait briefly for Drop cleanup to finish, then assert exact return to baseline!
    let mut after_forwards = list_adb_forwards(&adb).await;
    for _ in 0..10 {
        if after_forwards == baseline_forwards {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        after_forwards = list_adb_forwards(&adb).await;
    }
    assert_eq!(
        after_forwards, baseline_forwards,
        "dropping start_device_session after observing forward '{aborted_entry}' MUST leave zero forward residue"
    );
    println!(
        "[LIVE ABORT CHECK] Observed live forward '{aborted_entry}', dropped start future, verified ZERO residue ({} baseline entries preserved).",
        baseline_forwards.len()
    );
}
