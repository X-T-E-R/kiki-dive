//! Regression & counterexample suite for P0-1..P0-5 and P1-1 base performance overhaul.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use divekit_contract::{
    AxNodeSummary, AxStatus, AxSummary, CaptureRequest, ClientIdentity, CoexistencePolicy,
    CoreAction, CoreIpcRequest, CoreIpcResponse, Envelope, GrantOwner, ImageFormat, InputDomain,
    JpegSubsampling, ObserveViewRequest, PngCompression, PngFilter, Rect, ResizeFilter,
    SessionState, StepOutcome,
};
use divekit_frame::{
        SharedSourceFramePool, encode_jpeg_rgba, encode_png_rgba, render_view_raster_with_filter,
        resize_rgba, sampled_pixel_hash,
    };
use divekit_desktop::CoreDaemonServer;
use kiki_dive_runtime::{
    control::{
        CoreControlConfig, CoreControlError, CoreControlHandle, CoreResultMsg, ExecutionMode,
    },
    desktop::{
        Capabilities, DesktopBackend, DesktopError, FakeDesktop, InputEvent, Observation,
        Primitive, Receipt, StagedObservation,
    },
};
use futures::{future::BoxFuture, stream::BoxStream};
use image::{Rgba, RgbaImage};
use tokio_util::sync::CancellationToken;

/// Desktop wrapper that slows staged capture to expose action-queue blocking
/// and counts raw screen captures + records pushed `max_depth` for a11y.
#[derive(Clone)]
struct InstrumentedDesktop {
    inner: FakeDesktop,
    capture_delay: Duration,
    ax_delay: Duration,
    capture_calls: Arc<AtomicUsize>,
    ax_calls: Arc<AtomicUsize>,
    observed_ax_depth: Arc<AtomicU32>,
    observed_ax_nodes: Arc<AtomicU32>,
    observed_ax_config: Arc<Mutex<Option<divekit_contract::EffectiveA11yConfig>>>,
    stale_first_ax: bool,
    staged_started: Arc<tokio::sync::Notify>,
    release_staged: Arc<Mutex<Option<tokio::sync::Notify>>>,
}

impl InstrumentedDesktop {
    fn new(capture_delay: Duration, ax_delay: Duration) -> Self {
        Self::with_inner(FakeDesktop::new(), capture_delay, ax_delay)
    }

    fn with_inner(inner: FakeDesktop, capture_delay: Duration, ax_delay: Duration) -> Self {
        Self {
            inner,
            capture_delay,
            ax_delay,
            capture_calls: Arc::new(AtomicUsize::new(0)),
            ax_calls: Arc::new(AtomicUsize::new(0)),
            observed_ax_depth: Arc::new(AtomicU32::new(0)),
            observed_ax_nodes: Arc::new(AtomicU32::new(0)),
            observed_ax_config: Arc::new(Mutex::new(None)),
            stale_first_ax: false,
            staged_started: Arc::new(tokio::sync::Notify::new()),
            release_staged: Arc::new(Mutex::new(None)),
        }
    }

    fn with_stale_first_ax(mut self) -> Self {
        self.stale_first_ax = true;
        self
    }

    fn arm_staged_gate(&self) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        *self.release_staged.lock().unwrap() = Some(tokio::sync::Notify::new());
        gate
    }
}

impl DesktopBackend for InstrumentedDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.capture_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.observe(request)
    }

    fn observe_passive(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.capture_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.observe_passive(request)
    }

    fn display_topology(&self) -> BoxFuture<'_, Result<divekit_contract::DisplayTopology, DesktopError>> {
        self.inner.display_topology()
    }

    fn supports_staged_observe(&self) -> bool {
        true
    }

    fn capture_staged(&self, request: CaptureRequest) -> BoxFuture<'_, Result<StagedObservation, DesktopError>> {
        self.capture_calls.fetch_add(1, Ordering::SeqCst);
        let inner = self.inner.clone();
        let delay = self.capture_delay;
        let started = self.staged_started.clone();
        let has_gate = self.release_staged.lock().unwrap().is_some();
        Box::pin(async move {
            let staged = inner.capture_staged(request).await?;
            started.notify_waiters();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if has_gate {
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            Ok(staged)
        })
    }

    fn commit_staged(&self, staged: StagedObservation) -> Result<Observation, DesktopError> {
        let mut obs = self.inner.commit_staged(staged)?;
        if obs.active_window.is_none() {
            obs.active_window = Some(divekit_contract::WindowInfo {
                id: "0x0000000000001234".into(),
                title: "TestWindow".into(),
                app: Some("test.exe".into()),
                bounds: Some(obs.bounds),
                editable: Some(false),
            });
        }
        Ok(obs)
    }

    fn foreground_window_id_hint(&self) -> Option<String> {
        Some("0x0000000000001234".into())
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.inner.apply(observation_id, primitive, cancellation_token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.inner.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn source_frame_pool(&self) -> Option<Arc<SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn accessibility_summary_bounded(
        &self,
        window_id: Option<&str>,
        max_nodes: u32,
        max_depth: Option<u32>,
    ) -> BoxFuture<'_, AxSummary> {
        let call_idx = self.ax_calls.fetch_add(1, Ordering::SeqCst);
        self.observed_ax_nodes.store(max_nodes, Ordering::SeqCst);
        self.observed_ax_depth
            .store(max_depth.unwrap_or(0), Ordering::SeqCst);
        let delay = self.ax_delay;
        let resolved_window = if self.stale_first_ax && call_idx == 0 {
            Some("0x9999".to_string())
        } else {
            // Simulate Win32 `a11y_host.rs` canonical `{:#x}` formatting vs `{hwnd:p}` pointer formatting.
            let _ = window_id;
            Some("0x1234".to_string())
        };
        let label = if self.stale_first_ax && call_idx == 0 {
            "STALE"
        } else {
            "FRESH"
        };
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            AxSummary {
                status: AxStatus::Ok,
                window_id: resolved_window,
                window_title: Some("Test".into()),
                sampled_at_ms: 1,
                detail: None,
                nodes: vec![AxNodeSummary {
                    node_ref: "n1".into(),
                    role: "button".into(),
                    label: Some(label.into()),
                    value: None,
                    states: vec![],
                    bounds: None,
                    is_password: false,
                }],
            }
        })
    }

    fn accessibility_summary_with_config(
        &self,
        window_id: Option<&str>,
        config: divekit_contract::EffectiveA11yConfig,
    ) -> BoxFuture<'_, AxSummary> {
        *self.observed_ax_config.lock().unwrap() = Some(config);
        self.accessibility_summary_bounded(window_id, config.max_nodes, Some(config.max_depth))
    }
}

#[test]
fn p0_2_fir_preserves_alpha_and_lossless_png_sub_roundtrips() {
    // Translucent gradient image (non-opaque alpha must stay accurate).
    let mut img = RgbaImage::new(64, 48);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = Rgba([
            (x * 4) as u8,
            (y * 5) as u8,
            ((x + y) * 2) as u8,
            if x < 32 { 128 } else { 255 },
        ]);
    }
    let resized = resize_rgba(&img, 32, 24, ResizeFilter::FastBilinear).expect("FIR resize");
    assert_eq!(resized.dimensions(), (32, 24));
    assert!(resized.get_pixel(4, 12)[3] < 200, "translucent half must keep alpha");
    assert_eq!(resized.get_pixel(28, 12)[3], 255, "opaque half must stay opaque");

    // 1x1 edge case must succeed.
    let one = resize_rgba(&img, 1, 1, ResizeFilter::FastBilinear).expect("1x1 resize");
    assert_eq!(one.dimensions(), (1, 1));

    // Lossless PNG Fast + Sub roundtrips bit-for-bit identically.
    let png = encode_png_rgba(&img, PngCompression::Fast, PngFilter::Sub).expect("png sub");
    let decoded = image::load_from_memory(&png).expect("decode png").to_rgba8();
    assert_eq!(decoded.as_raw(), img.as_raw());
    assert_eq!(sampled_pixel_hash(&decoded), sampled_pixel_hash(&img));

    // SIMD JPEG S444 & S420 both decode to identical dimensions.
    let jpg444 = encode_jpeg_rgba(&img, 85, JpegSubsampling::S444).expect("jpeg 444");
    let jpg420 = encode_jpeg_rgba(&img, 85, JpegSubsampling::S420).expect("jpeg 420");
    assert_eq!(
        image::load_from_memory(&jpg444).unwrap().to_rgba8().dimensions(),
        (64, 48)
    );
    assert_eq!(
        image::load_from_memory(&jpg420).unwrap().to_rgba8().dimensions(),
        (64, 48)
    );

    // Zero max_size rejected cleanly.
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 48,
    };
    assert!(render_view_raster_with_filter(&img, bounds, None, Some((0, 24)), ResizeFilter::FastBilinear).is_err());
}

#[test]
fn p0_3_msgpack_serde_bytes_wire_compact_and_legacy_seq_compatible() {
    let payload: Vec<u8> = (0..1_000_000usize).map(|i| (i.wrapping_mul(31) & 0xff) as u8).collect();
    let resp = CoreIpcResponse::Observation {
        observation_id: 7,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        image: payload.clone(),
        monitors: vec![],
        active_window: None,
        pointer: None,
    };
    let start = Instant::now();
    let encoded = rmp_serde::to_vec_named(&resp).expect("pack");
    let decoded: CoreIpcResponse = rmp_serde::from_slice(&encoded).expect("unpack");
    let elapsed = start.elapsed();

    assert_eq!(decoded, resp);
    // MessagePack bin header adds < 256 bytes over raw 1 MB payload (legacy array would be ~1.5 MB).
    assert!(
        encoded.len() < payload.len() + 1024,
        "expected compact bin framing, got {} bytes for {} payload",
        encoded.len(),
        payload.len()
    );
    assert!(elapsed < Duration::from_millis(200), "pack+unpack unexpectedly slow: {elapsed:?}");

    // Backward compatibility: new reader must still deserialize legacy MessagePack array-of-u8.
    #[derive(serde::Serialize)]
    #[serde(rename_all = "snake_case")]
    enum LegacyResp {
        Observation {
            observation_id: u64,
            bounds: Rect,
            image: Vec<u8>,
            monitors: Vec<divekit_contract::MonitorInfo>,
            active_window: Option<divekit_contract::WindowInfo>,
            pointer: Option<divekit_contract::PointerState>,
        },
    }
    let legacy = LegacyResp::Observation {
        observation_id: 9,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        },
        image: vec![1, 2, 3, 250, 255],
        monitors: vec![],
        active_window: None,
        pointer: None,
    };
    let legacy_wire = rmp_serde::to_vec_named(&legacy).expect("pack legacy");
    let decoded_legacy: CoreIpcResponse = rmp_serde::from_slice(&legacy_wire).expect("new reader reads legacy array");
    match decoded_legacy {
        CoreIpcResponse::Observation { observation_id, image, .. } => {
            assert_eq!(observation_id, 9);
            assert_eq!(image, vec![1, 2, 3, 250, 255]);
        }
        other => panic!("unexpected variant: {other:?}"),
    }

    // Truncated wire frame must fail cleanly.
    let truncated = &encoded[..encoded.len() / 2];
    assert!(rmp_serde::from_slice::<CoreIpcResponse>(truncated).is_err());
}

#[tokio::test]
async fn p0_1_list_monitors_uses_zero_captures() {
    let dir = tempfile::tempdir().unwrap();
    let desktop = Arc::new(InstrumentedDesktop::new(Duration::ZERO, Duration::ZERO));
    let mut cfg = CoreControlConfig::default();
    cfg.execution_mode = ExecutionMode::DryRun;
    cfg.lock_root = Some(dir.path().to_path_buf());
    let control = CoreControlHandle::start(cfg, desktop.clone()).await.unwrap();
    let server = CoreDaemonServer::new(control, None);

    let CoreIpcResponse::Monitors(topo) = server.request(CoreIpcRequest::ListMonitors).await else {
        panic!("expected CoreIpcResponse::Monitors");
    };
    assert_eq!(topo.monitors.len(), 1);
    assert_eq!(topo.bounds.width, 1280);
    assert_ne!(topo.topology_hash, 0);
    assert_eq!(
        desktop.capture_calls.load(Ordering::SeqCst),
        0,
        "ListMonitors must invoke zero screen captures"
    );
}

#[tokio::test]
async fn p0_4_zero_wait_bypasses_timer_while_positive_wait_and_stop_hold() {
    let dir = tempfile::tempdir().unwrap();
    let desktop = Arc::new(FakeDesktop::new());
    let mut cfg = CoreControlConfig::default();
    cfg.execution_mode = ExecutionMode::Standard;
    cfg.coexistence = CoexistencePolicy::default();
    cfg.lock_root = Some(dir.path().to_path_buf());
    let control = CoreControlHandle::start(cfg, desktop).await.unwrap();

    let obs = control.observe(CaptureRequest::default()).await.unwrap();
    let holder = ClientIdentity::new("p04-test", GrantOwner::Cli, Some(1));
    let lease = control
        .acquire_lease(holder, InputDomain::local_desktop(), Some(Duration::from_secs(10)))
        .await
        .unwrap()
        .unwrap();

    // 32-step WaitMs(0) batch should complete without 32 * 15ms Windows timer stalls.
    let status = control.status().await.unwrap();
    let start = Instant::now();
    let res = control
        .submit_with_lease(
            lease.clone(),
            Envelope {
                session_id: status.session_id.clone(),
                generation_id: status.generation_id,
                seq: status.next_seq,
                command_id: "batch-32-zero".into(),
                observation_id: Some(obs.observation_id),
                scene_revision: status.scene_revision,
            },
            CoreAction::Batch {
                steps: vec![CoreAction::WaitMs(0); 32],
            },
        )
        .await
        .unwrap();
    let elapsed_zero = start.elapsed();
    let CoreResultMsg::Batch(receipt) = res else {
        panic!("expected Batch receipt");
    };
    assert_eq!(receipt.items.len(), 32);
    assert!(receipt.items.iter().all(|s| s.outcome == StepOutcome::Executed));
    assert!(
        elapsed_zero < Duration::from_millis(80),
        "32x WaitMs(0) should bypass 15ms timer wheel; took {elapsed_zero:?}"
    );

    // Positive WaitMs(45) must NOT be shortened.
    let status2 = control.status().await.unwrap();
    let start_pos = Instant::now();
    let res2 = control
        .submit_with_lease(
            lease.clone(),
            Envelope {
                session_id: status2.session_id.clone(),
                generation_id: status2.generation_id,
                seq: status2.next_seq,
                command_id: "batch-pos-45".into(),
                observation_id: Some(obs.observation_id),
                scene_revision: status2.scene_revision,
            },
            CoreAction::Batch {
                steps: vec![CoreAction::WaitMs(45)],
            },
        )
        .await
        .unwrap();
    let elapsed_pos = start_pos.elapsed();
    assert!(matches!(res2, CoreResultMsg::Batch(_)));
    assert!(
        elapsed_pos >= Duration::from_millis(35),
        "positive WaitMs(45) must still wait; took {elapsed_pos:?}"
    );

    // Stop during a long batch must interrupt immediately.
    let status3 = control.status().await.unwrap();
    let control_for_stop = control.clone();
    let batch_fut = control.submit_with_lease(
        lease,
        Envelope {
            session_id: status3.session_id,
            generation_id: status3.generation_id,
            seq: status3.next_seq,
            command_id: "batch-stop-mid".into(),
            observation_id: Some(obs.observation_id),
            scene_revision: status3.scene_revision,
        },
        CoreAction::Batch {
            steps: vec![CoreAction::WaitMs(0), CoreAction::WaitMs(500), CoreAction::WaitMs(0)],
        },
    );
    let stop_fut = async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        control_for_stop.stop_with_report().await.unwrap()
    };
    let (batch_res, stop_report) = tokio::join!(batch_fut, stop_fut);
    assert!(matches!(batch_res, Err(CoreControlError::Blocked(SessionState::Terminated))));
    assert!(stop_report.cleanup_confirmed);
}

#[tokio::test]
async fn p0_5_active_observe_does_not_block_actions_and_stop_drops_uncommitted_frame() {
    let dir = tempfile::tempdir().unwrap();
    let desktop = Arc::new(InstrumentedDesktop::new(Duration::from_millis(90), Duration::ZERO));
    let mut cfg = CoreControlConfig::default();
    cfg.execution_mode = ExecutionMode::Standard;
    cfg.lock_root = Some(dir.path().to_path_buf());
    let control = CoreControlHandle::start(cfg, desktop.clone()).await.unwrap();

    let holder = ClientIdentity::new("p05-test", GrantOwner::Cli, Some(1));
    let lease = control
        .acquire_lease(holder, InputDomain::local_desktop(), Some(Duration::from_secs(10)))
        .await
        .unwrap()
        .unwrap();

    // 1. Race slow 90ms active observe against WaitMs(0) action: action must NOT queue behind observe.
    let status = control.status().await.unwrap();
    let obs_handle = {
        let c = control.clone();
        tokio::spawn(async move { c.observe(CaptureRequest::default()).await })
    };
    desktop.staged_started.notified().await;

    let act_start = Instant::now();
    let act_res = control
        .submit_with_lease(
            lease,
            Envelope {
                session_id: status.session_id,
                generation_id: status.generation_id,
                seq: status.next_seq,
                command_id: "race-wait-0".into(),
                observation_id: None,
                scene_revision: status.scene_revision,
            },
            CoreAction::WaitMs(0),
        )
        .await
        .unwrap();
    let act_elapsed = act_start.elapsed();
    let CoreResultMsg::Executed { timings, .. } = act_res else {
        panic!("expected Executed receipt");
    };
    assert!(
        act_elapsed < Duration::from_millis(40),
        "action was blocked by concurrent active observe: {act_elapsed:?}"
    );
    assert!(
        timings.queued < Duration::from_millis(15),
        "action queued_ms too high during active observe: {:?}",
        timings.queued
    );
    let obs = obs_handle.await.unwrap().unwrap();
    assert!(obs.observation_id > 0);

    // 2. Stop between capture_staged and publish must drop frame without mutating pool or history.
    let pool_len_before = desktop.inner.source_frame_pool().unwrap().len();
    let history_len_before = desktop.inner.observation_metadata().len();
    let _gate = desktop.arm_staged_gate();
    let obs_stop_handle = {
        let c = control.clone();
        tokio::spawn(async move { c.observe(CaptureRequest::default()).await })
    };
    desktop.staged_started.notified().await;
    control.stop().await.unwrap();
    let stopped_obs = obs_stop_handle.await.unwrap();
    assert!(
        matches!(stopped_obs, Err(CoreControlError::Blocked(SessionState::Terminated))),
        "expected Blocked when Stop intervenes before publish, got {stopped_obs:?}"
    );
    assert_eq!(
        desktop.inner.source_frame_pool().unwrap().len(),
        pool_len_before,
        "dropped frame must not mutate source frame pool"
    );
    assert_eq!(
        desktop.inner.observation_metadata().len(),
        history_len_before,
        "dropped frame must not mutate observation history"
    );
    assert_eq!(control.status().await.unwrap().observation_id, None);
}

#[tokio::test]
async fn p1_1_observe_view_pushes_depth_and_returns_png_sampled_hash_only_for_png() {
    let dir = tempfile::tempdir().unwrap();
    let desktop = Arc::new(InstrumentedDesktop::new(Duration::ZERO, Duration::from_millis(5)));
    let mut cfg = CoreControlConfig::default();
    cfg.execution_mode = ExecutionMode::DryRun;
    cfg.lock_root = Some(dir.path().to_path_buf());
    let control = CoreControlHandle::start(cfg, desktop.clone()).await.unwrap();

    // PNG view populates sampled_pixel_hash and pushes max_depth into accessibility_summary_bounded.
    let (png_meta, png_bytes) = control
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((640, 360)),
            },
            format: ImageFormat::Png,
            include_accessibility: true,
            max_accessibility_nodes: Some(12),
            max_accessibility_depth: Some(4),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(desktop.observed_ax_nodes.load(Ordering::SeqCst), 12);
    assert_eq!(desktop.observed_ax_depth.load(Ordering::SeqCst), 4);
    assert!(png_meta.same_frame_zoom_available);
    let decoded = image::load_from_memory(&png_bytes).unwrap().to_rgba8();
    assert_eq!(
        png_meta.sampled_pixel_hash.as_deref(),
        Some(sampled_pixel_hash(&decoded).as_str())
    );

    // Lossy JPEG view MUST NOT populate sampled_pixel_hash (bridge computes hash on decoded JPEG).
    let (jpg_meta, _) = control
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((640, 360)),
            },
            format: ImageFormat::Jpeg,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(jpg_meta.sampled_pixel_hash, None);
}

#[tokio::test]
async fn p1_1_parallel_capture_ax_reuses_same_hwnd_and_discards_stale_hwnd() {
    // 1. Same active window -> prefetched AX matches obs.active_window, called once.
    let dir1 = tempfile::tempdir().unwrap();
    let matching_desktop = Arc::new(InstrumentedDesktop::new(
        Duration::from_millis(20),
        Duration::from_millis(5),
    ));
    let mut cfg1 = CoreControlConfig::default();
    cfg1.execution_mode = ExecutionMode::DryRun;
    cfg1.lock_root = Some(dir1.path().to_path_buf());
    let control1 = CoreControlHandle::start(cfg1, matching_desktop.clone())
        .await
        .unwrap();
    let (meta_same, _) = control1
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((320, 180)),
            },
            format: ImageFormat::Png,
            include_accessibility: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        meta_same.accessibility.as_ref().and_then(|a| a.window_id.as_deref()),
        Some("0x1234"),
        "AX summary must bind the captured active window (hex-normalized)"
    );
    assert_eq!(
        matching_desktop.ax_calls.load(Ordering::SeqCst),
        1,
        "matching prefetched AX must be reused without a duplicate UIA walk"
    );

    // 2. Foreground HWND drift during capture -> stale prefetched AX MUST be discarded & resampled.
    let dir2 = tempfile::tempdir().unwrap();
    let stale_desktop = Arc::new(
        InstrumentedDesktop::new(Duration::from_millis(20), Duration::from_millis(5))
            .with_stale_first_ax(),
    );
    let mut cfg2 = CoreControlConfig::default();
    cfg2.execution_mode = ExecutionMode::DryRun;
    cfg2.lock_root = Some(dir2.path().to_path_buf());
    let control2 = CoreControlHandle::start(cfg2, stale_desktop.clone())
        .await
        .unwrap();
    let (meta_resamp, _) = control2
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((320, 180)),
            },
            format: ImageFormat::Png,
            include_accessibility: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let ax = meta_resamp.accessibility.expect("accessibility summary");
    assert_ne!(
        ax.window_id.as_deref(),
        Some("0x9999"),
        "stale prefetched HWND must never be returned"
    );
    assert_eq!(ax.window_id.as_deref(), Some("0x1234"));
    assert_eq!(ax.nodes[0].label.as_deref(), Some("FRESH"));
    assert_eq!(
        stale_desktop.ax_calls.load(Ordering::SeqCst),
        2,
        "HWND mismatch must trigger exactly one fresh resample"
    );
}

#[test]
fn bp_l1_cropped_zoom_has_zero_border_bleed_and_premultiplied_alpha() {
    // 3840x2160 opaque red vs opaque green canvas with identical pure-blue center ROI
    // (960, 540, 1920, 1080). Scaling to 1280x720 must produce 0 border-bleed pixels
    // and identical sampled_pixel_hash across both canvases.
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 3840,
        height: 2160,
    };
    let roi = Rect {
        x: 960,
        y: 540,
        width: 1920,
        height: 1080,
    };
    let make_canvas = |outer: [u8; 4]| {
        let mut img = RgbaImage::from_pixel(3840, 2160, Rgba(outer));
        for y in 540..1620 {
            for x in 960..2880 {
                img.put_pixel(x, y, Rgba([0, 0, 255, 255]));
            }
        }
        img
    };
    let red_canvas = make_canvas([255, 0, 0, 255]);
    let green_canvas = make_canvas([0, 255, 0, 255]);

    let (out_red, roi_red) = render_view_raster_with_filter(
        &red_canvas,
        bounds,
        Some(roi),
        Some((1280, 720)),
        ResizeFilter::FastBilinear,
    )
    .expect("render red-canvas ROI");
    let (out_green, roi_green) = render_view_raster_with_filter(
        &green_canvas,
        bounds,
        Some(roi),
        Some((1280, 720)),
        ResizeFilter::FastBilinear,
    )
    .expect("render green-canvas ROI");

    assert_eq!(roi_red, roi);
    assert_eq!(roi_green, roi);
    assert_eq!(out_red.dimensions(), (1280, 720));
    assert_eq!(out_green.dimensions(), (1280, 720));
    let diff_pixels = out_red
        .pixels()
        .zip(out_green.pixels())
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(diff_pixels, 0, "outer pixels bled into cropped ROI border");
    assert_eq!(*out_red.get_pixel(0, 0), Rgba([0, 0, 255, 255]));
    assert_eq!(*out_red.get_pixel(0, 360), Rgba([0, 0, 255, 255]));
    assert_eq!(*out_red.get_pixel(1279, 719), Rgba([0, 0, 255, 255]));
    assert_eq!(sampled_pixel_hash(&out_red), sampled_pixel_hash(&out_green));

    // Premultiplied alpha boundary check: 2x1 transparent red + opaque blue -> 1x1 must be [0,0,255,128].
    let mut mix = RgbaImage::new(2, 1);
    mix.put_pixel(0, 0, Rgba([255, 0, 0, 0]));
    mix.put_pixel(1, 0, Rgba([0, 0, 255, 255]));
    let down = resize_rgba(&mix, 1, 1, ResizeFilter::FastBilinear).expect("premul 2x1->1x1");
    assert_eq!(*down.get_pixel(0, 0), Rgba([0, 0, 255, 128]));
}

#[tokio::test]
async fn bp_l2_invalid_max_size_rejected_before_capture_without_mutating_owner_pool_or_history() {
    let dir = tempfile::tempdir().unwrap();
    let desktop = Arc::new(InstrumentedDesktop::new(Duration::ZERO, Duration::ZERO));
    let mut cfg = CoreControlConfig::default();
    cfg.execution_mode = ExecutionMode::DryRun;
    cfg.lock_root = Some(dir.path().to_path_buf());
    let control = CoreControlHandle::start(cfg, desktop.clone()).await.unwrap();
    let pool = desktop.source_frame_pool().expect("source frame pool");

    // 1. Fresh owner: max_size=(0, 720) must reject before capture, leaving ID=None, pool=0, captures=0.
    let err = control
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((0, 720)),
            },
            source_id: None,
            roi: None,
            format: ImageFormat::Png,
            ..Default::default()
        })
        .await
        .expect_err("zero width max_size must fail");
    assert!(
        matches!(err, CoreControlError::InvalidRequest(_)),
        "expected InvalidRequest, got {err:?}"
    );
    assert_eq!(control.status().await.unwrap().observation_id, None);
    assert_eq!(pool.len(), 0);
    assert_eq!(desktop.inner.observation_metadata().len(), 0);
    assert_eq!(desktop.capture_calls.load(Ordering::SeqCst), 0);

    // 2. After one valid observation (id=1), a later invalid max_size=(1280, 0) must keep id=1 and pool=1.
    let (meta, _) = control
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((320, 180)),
            },
            format: ImageFormat::Png,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(meta.observation_id, 1);
    assert_eq!(pool.len(), 1);
    let history_before = desktop.inner.observation_metadata().len();
    assert_eq!(history_before, 1);

    let err2 = control
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((1280, 0)),
            },
            source_id: None,
            roi: None,
            format: ImageFormat::Png,
            ..Default::default()
        })
        .await
        .expect_err("zero height max_size must fail");
    assert!(matches!(err2, CoreControlError::InvalidRequest(_)));
    assert_eq!(control.status().await.unwrap().observation_id, Some(1));
    assert_eq!(pool.len(), 1);
    assert_eq!(desktop.inner.observation_metadata().len(), history_before);
    assert_eq!(desktop.capture_calls.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn bp_s1_app_config_flows_to_observed_media_and_a11y_budget() {
    let app = kiki_dive_runtime::config::AppConfig::from_toml_str(
        r#"
        version = 1
        [routing]

        [ui.media_transform]
        max_edge_px = 1600

        [channels.byok.media]
        jpeg_quality = 92

        [channels.byok.a11y]
        max_depth = 4
        max_nodes = 18
        text_cap_chars = 36
        timeout_ms = 650
        "#,
    )
    .expect("parse AppConfig with ui.media_transform and channels.byok");

    let media = app
        .resolve_media(Some("byok"), None, None)
        .expect("resolve byok media");
    let a11y = app
        .config_resolver()
        .resolve_a11y(Some("byok"), None)
        .expect("resolve byok a11y");
    assert_eq!(media.max_size(), Some((1600, 1600)));
    assert_eq!(media.jpeg_quality, 92);
    assert_eq!(a11y.max_depth, 4);
    assert_eq!(a11y.max_nodes, 18);
    assert_eq!(a11y.text_cap_chars, 36);
    assert_eq!(a11y.timeout_ms, 650);

    // Feed resolved config into a real CoreControlHandle::observe_view over a 3840x2160 frame.
    let dir = tempfile::tempdir().unwrap();
    let frame_4k = RgbaImage::from_pixel(3840, 2160, Rgba([40, 90, 160, 255]));
    let fake = FakeDesktop::with_monitors(vec![divekit_contract::MonitorInfo {
        id: "primary".into(),
        bounds: Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        },
        scale_factor: 1.0,
        primary: true,
        work_area: None,
    }])
    .unwrap();
    fake.set_frame(frame_4k).unwrap();
    let desktop = Arc::new(InstrumentedDesktop::with_inner(
        fake,
        Duration::ZERO,
        Duration::ZERO,
    ));
    let mut cfg = CoreControlConfig::default();
    cfg.execution_mode = ExecutionMode::DryRun;
    cfg.lock_root = Some(dir.path().to_path_buf());
    let control = CoreControlHandle::start(cfg, desktop.clone()).await.unwrap();

    let req = ObserveViewRequest {
        capture: CaptureRequest {
            monitor_id: None,
            max_size: media.max_size(),
        },
        format: media.format,
        quality: Some(media.jpeg_quality),
        include_accessibility: true,
        max_accessibility_nodes: Some(a11y.max_nodes),
        max_accessibility_depth: Some(a11y.max_depth),
        accessibility_text_cap_chars: Some(a11y.text_cap_chars),
        accessibility_timeout_ms: Some(a11y.timeout_ms),
        resize_filter: Some(media.resize_filter),
        png_compression: Some(media.png_compression),
        png_filter: Some(media.png_filter),
        jpeg_subsampling: Some(media.jpeg_subsampling),
        ..Default::default()
    };
    let (meta, bytes) = control.observe_view(req).await.unwrap();
    assert_eq!(meta.geometry.image_width, 1600);
    assert_eq!(meta.geometry.image_height, 900);
    assert_eq!(meta.format, ImageFormat::Jpeg);
    assert_eq!(
        image::load_from_memory(&bytes).unwrap().to_rgba8().dimensions(),
        (1600, 900)
    );
    let received_a11y = desktop
        .observed_ax_config
        .lock()
        .unwrap()
        .expect("accessibility_summary_with_config must be invoked");
    assert_eq!(received_a11y, a11y);
}

#[cfg(feature = "byok")]
#[test]
fn bp_s1_explicit_global_max_edge_1920_takes_effect_while_omitted_stays_unbounded() {
    let legacy = kiki_dive_runtime::config::AppConfig::from_toml_str("version = 1\n[routing]\n")
        .expect("parse legacy config without ui.media_transform");
    let legacy_media = legacy.resolve_media(Some("byok"), None, None).unwrap();
    assert_eq!(legacy_media.max_edge, None);
    assert_eq!(legacy_media.max_size(), None);

    let full_6400 = RgbaImage::from_pixel(6400, 3200, Rgba([20, 40, 80, 255]));
    for (edge, expected_dims) in [
        (1919u32, (1919u32, 960u32)),
        (1920u32, (1920u32, 960u32)),
        (1921u32, (1921u32, 961u32)),
    ] {
        let toml = format!(
            "version = 1\n[routing]\n[ui.media_transform]\nmax_edge_px = {edge}\n"
        );
        let app = kiki_dive_runtime::config::AppConfig::from_toml_str(&toml)
            .expect("parse config with explicit ui.media_transform.max_edge_px");
        let media = app.resolve_media(Some("byok"), None, None).unwrap();
        assert_eq!(media.max_edge, Some(edge));
        assert_eq!(media.max_size(), Some((edge, edge)));
        let (rendered, _) = divekit_frame::render_view_raster_with_filter(
            &full_6400,
            Rect {
                x: 0,
                y: 0,
                width: 6400,
                height: 3200,
            },
            None,
            media.max_size(),
            media.resize_filter,
        )
        .expect("render 6400x3200 with explicit max_edge_px");
        assert_eq!(
            rendered.dimensions(),
            expected_dims,
            "explicit max_edge_px={edge} must scale 6400x3200 to {expected_dims:?}"
        );
    }
}

#[cfg(feature = "byok")]
#[test]
fn bp_l4_jpeg_quality_100_validates_resolves_and_encodes_cleanly() {
    let app = kiki_dive_runtime::config::AppConfig::from_toml_str(
        r#"
        version = 1
        [routing]

        [ui.media_transform.channel_overrides.byok]
        jpeg_quality = 100
        "#,
    )
    .expect("parse AppConfig with byok jpeg_quality = 100");
    app.validate().expect("AppConfig::validate must accept jpeg_quality = 100");
    let media = app
        .resolve_media(Some("byok"), None, None)
        .expect("ConfigResolver must accept jpeg_quality = 100");
    assert_eq!(media.jpeg_quality, 100);

    let frame = RgbaImage::from_fn(640, 360, |x, y| {
        Rgba([
            ((x * 7 + y * 3) % 256) as u8,
            ((x * 5 + y * 11) % 256) as u8,
            ((x * 13 + y * 17) % 256) as u8,
            255,
        ])
    });
    for q in [1u8, 96u8, 98u8, 100u8] {
        let bytes = divekit_frame::encode_jpeg_rgba(&frame, q, media.jpeg_subsampling)
            .expect("encode_jpeg_rgba must succeed across 1..=100");
        assert!(bytes.starts_with(&[0xFF, 0xD8, 0xFF]), "q={q} must emit valid JPEG");
        let decoded = image::load_from_memory(&bytes).expect("decode JPEG");
        assert_eq!((decoded.width(), decoded.height()), (640, 360));
    }
}

#[test]
fn bp_s4_fir_rayon_matches_scalar_reference_for_opaque_and_alpha() {
    use fast_image_resize::{
        CpuExtensions, FilterType as FirFilterType, PixelType as FirPixelType,
        ResizeAlg as FirResizeAlg, ResizeOptions as FirResizeOptions, Resizer as FirResizer,
        images::{CroppedImage as FirCroppedImage, Image as FirImage, ImageRef as FirImageRef},
    };

    let opaque_4k = RgbaImage::from_fn(3840, 2160, |x, y| {
        Rgba([
            ((x * 7 + y * 3) % 256) as u8,
            ((x * 5 + y * 11) % 256) as u8,
            ((x * 13 + y * 17) % 256) as u8,
            255,
        ])
    });
    let mut alpha_4k = opaque_4k.clone();
    for y in 0..2160u32 {
        for x in 0..3840u32 {
            let p = alpha_4k.get_pixel_mut(x, y);
            p[3] = ((x + y) % 256) as u8;
        }
    }

    let cases: [(&RgbaImage, Option<(u32, u32, u32, u32)>, u32, u32, bool); 4] = [
        (&opaque_4k, None, 1280, 720, false),
        (&alpha_4k, None, 1280, 720, true),
        (&opaque_4k, Some((960, 540, 1920, 1080)), 1280, 720, false),
        (&alpha_4k, Some((701, 413, 1997, 1111)), 1278, 711, true),
    ];

    let mut scalar_resizer = FirResizer::new();
    // SAFETY: CpuExtensions::None is always supported on every CPU.
    unsafe { scalar_resizer.set_cpu_extensions(CpuExtensions::None) };

    for (src, crop, dst_w, dst_h, use_alpha) in cases {
        let actual = divekit_frame::resize_rgba_cropped(
            src,
            crop,
            dst_w,
            dst_h,
            divekit_contract::ResizeFilter::FastBilinear,
        )
        .expect("resize_rgba_cropped");

        let src_ref =
            FirImageRef::new(src.width(), src.height(), src.as_raw(), FirPixelType::U8x4).unwrap();
        let mut dst = FirImage::new(dst_w, dst_h, FirPixelType::U8x4);
        let opts = FirResizeOptions::new()
            .resize_alg(FirResizeAlg::Convolution(FirFilterType::Bilinear))
            .use_alpha(use_alpha);
        if let Some((cx, cy, cw, ch)) = crop {
            let cropped = FirCroppedImage::new(&src_ref, cx, cy, cw, ch).unwrap();
            scalar_resizer.resize(&cropped, &mut dst, &opts).unwrap();
        } else {
            scalar_resizer.resize(&src_ref, &mut dst, &opts).unwrap();
        }
        assert_eq!(
            actual.as_raw(),
            dst.buffer(),
            "FIR rayon resize diverged from scalar FIR reference for crop={crop:?} dst={dst_w}x{dst_h} alpha={use_alpha}"
        );
    }
}
