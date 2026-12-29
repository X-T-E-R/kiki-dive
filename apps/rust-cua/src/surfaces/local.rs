//! Local desktop surface adapter wrapping [`crate::native_capture::HybridSkydiveFrameSource`]
//! in single-screen mode (zero double-strip compositing) while preserving the
//! authoritative E1 `observation_id`, `source_bounds`, `roi_bounds`, and E1
//! emergency-stop path (`SKYDIVE_UNIVERSAL_SURFACE_MAPPING_63A.md` §1.3 & §2.1).

use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_brain::skydive::{
    ControlDomain, FrameSource, HitRole, SessionFuture, SourceGeometry, SurfaceId, SurfaceKind,
    SurfaceRotation, TileBinding, VideoPixelFormat,
};
use cua_contract::Rect;
use image::RgbaImage;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::native_capture::HybridSkydiveFrameSource;

use super::{
    ControlSurface, ProviderObservation, RefreshCause, SurfaceControl, TileFrame, TileSource,
    TileState,
};

pub struct LocalDesktopSource {
    surface_id: SurfaceId,
    domain: ControlDomain,
    label: String,
    rx: watch::Receiver<Arc<TileState>>,
    wake: Arc<Notify>,
    cancel: CancellationToken,
}

impl LocalDesktopSource {
    /// Spawns a dedicated async capture task over an existing single-display
    /// [`HybridSkydiveFrameSource`]. E1 input execution remains owned by
    /// `SkydiveDispatcher` using the real E1 `observation_id` carried in
    /// [`ProviderObservation::LocalE1`].
    pub fn spawn(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        hybrid: Arc<HybridSkydiveFrameSource>,
        capture_size: (u32, u32),
        interval: Duration,
    ) -> Self {
        let surface_id = SurfaceId::new(source_ref.trim());
        let domain = ControlDomain::new("local:desktop");
        let resolved_label = label.unwrap_or_else(|| "Desktop".to_owned());
        let (tx, rx) = watch::channel(Arc::new(TileState::Starting));
        let wake = Arc::new(Notify::new());
        let cancel = CancellationToken::new();

        let task_cancel = cancel.clone();
        let task_wake = Arc::clone(&wake);
        let task_surface = surface_id.clone();
        let task_domain = domain.clone();
        tokio::spawn(async move {
            run_local_capture_loop(
                hybrid,
                task_surface,
                task_domain,
                rotation,
                (capture_size.0.max(2) & !1, capture_size.1.max(2) & !1),
                interval.max(Duration::from_millis(33)),
                tx,
                task_wake,
                task_cancel,
            )
            .await;
        });

        Self {
            surface_id,
            domain,
            label: resolved_label,
            rx,
            wake,
            cancel,
        }
    }
}

impl Drop for LocalDesktopSource {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl TileSource for LocalDesktopSource {
    fn surface_id(&self) -> &SurfaceId {
        &self.surface_id
    }

    fn kind(&self) -> SurfaceKind {
        SurfaceKind::LocalDesktop
    }

    fn default_label(&self) -> String {
        self.label.clone()
    }

    fn default_role(&self) -> HitRole {
        HitRole::Direct
    }

    fn domain(&self) -> &ControlDomain {
        &self.domain
    }

    fn latest(&self) -> watch::Receiver<Arc<TileState>> {
        self.rx.clone()
    }

    fn request_refresh(&self, _cause: RefreshCause) {
        self.wake.notify_one();
    }

    fn shutdown(&self) -> SessionFuture<'_, ()> {
        self.cancel.cancel();
        Box::pin(async {})
    }
}

impl ControlSurface for LocalDesktopSource {
    fn control(&self) -> Option<&dyn SurfaceControl> {
        // Local desktop actions are routed to E1 via `SurfaceRouteDecision::LocalDesktop`
        // inside `SkydiveDispatcher` so Win32 plan.rs and ActionGuard stay intact.
        None
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_local_capture_loop(
    hybrid: Arc<HybridSkydiveFrameSource>,
    surface_id: SurfaceId,
    domain: ControlDomain,
    rotation: SurfaceRotation,
    capture_size: (u32, u32),
    interval: Duration,
    tx: watch::Sender<Arc<TileState>>,
    wake: Arc<Notify>,
    cancel: CancellationToken,
) {
    let mut seq = 0u64;
    let incarnation = 1u64;
    let mut geometry_rev = 1u64;
    let mut last_bounds: Option<(Rect, Rect)> = None;
    let mut last_e1_obs_id: u64 = 0;
    let mut last_frame: Option<Arc<TileFrame>> = None;

    // First capture establishes an authoritative E1 observation id (`capture_baseline`),
    // subsequent ticks use `capture_passive` without mutating E1's authoritative id.
    let mut need_baseline = true;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let capture_res = if need_baseline {
            hybrid.capture_baseline(capture_size.0, capture_size.1).await
        } else {
            hybrid.capture_passive(capture_size.0, capture_size.1).await
        };

        match capture_res {
            Ok(captured) => {
                if let Some(paused) = captured.focus_paused {
                    let _ = tx.send(Arc::new(TileState::Stale {
                        last_frame: last_frame.clone(),
                        reason: format!("desktop_focus_paused: {}", paused.as_str()),
                        since: Instant::now(),
                    }));
                } else if captured.target_changed {
                    need_baseline = true;
                } else if captured.is_repeat {
                    // Static screen repeat: keep existing live pixels fresh without re-decoding.
                    if let Some(prev) = last_frame.as_ref() {
                        let refreshed = Arc::new(TileFrame {
                            binding: prev.binding.clone(),
                            seq: prev.seq + 1,
                            received_at: Instant::now(),
                            captured_at_ms: prev.captured_at_ms,
                            image: Arc::clone(&prev.image),
                            geometry: Arc::clone(&prev.geometry),
                            proof: prev.proof.clone(),
                        });
                        last_frame = Some(Arc::clone(&refreshed));
                        let _ = tx.send(Arc::new(TileState::Live(refreshed)));
                    }
                } else if let Some(img) = decode_captured_to_rgba(
                    captured.pixel_format,
                    captured.frame_width,
                    captured.frame_height,
                    &captured.data,
                ) {
                    if need_baseline && captured.observation_id > 0 {
                        last_e1_obs_id = captured.observation_id;
                        need_baseline = false;
                    } else if captured.observation_id > 0 {
                        last_e1_obs_id = captured.observation_id;
                    }
                    let src_bounds = captured.source_bounds.unwrap_or(captured.bounds);
                    let roi_bounds = captured.bounds;
                    if last_bounds.is_some_and(|prev| prev != (src_bounds, roi_bounds)) {
                        geometry_rev += 1;
                    }
                    last_bounds = Some((src_bounds, roi_bounds));
                    seq += 1;
                    let geom = SourceGeometry {
                        source_bounds: src_bounds,
                        roi: roi_bounds,
                        rotation,
                        display_scale_milli: 1000,
                    };
                    let frame = Arc::new(TileFrame {
                        binding: TileBinding {
                            surface: surface_id.clone(),
                            domain: domain.clone(),
                            incarnation,
                            geometry_rev,
                        },
                        seq,
                        received_at: Instant::now(),
                        captured_at_ms: cua_devices::now_unix_ms(),
                        image: Arc::new(img),
                        geometry: Arc::new(geom),
                        proof: ProviderObservation::LocalE1 {
                            observation_id: last_e1_obs_id,
                            source_bounds: src_bounds,
                            roi_bounds,
                        },
                    });
                    last_frame = Some(Arc::clone(&frame));
                    let _ = tx.send(Arc::new(TileState::Live(frame)));
                }
            }
            Err(err) => {
                if let Some(ref prev) = last_frame {
                    let _ = tx.send(Arc::new(TileState::Stale {
                        last_frame: Some(Arc::clone(prev)),
                        reason: err,
                        since: Instant::now(),
                    }));
                } else {
                    let _ = tx.send(Arc::new(TileState::Offline {
                        reason: err,
                        since: Instant::now(),
                    }));
                }
                need_baseline = true;
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = wake.notified() => {}
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

fn decode_captured_to_rgba(
    fmt: VideoPixelFormat,
    width: u32,
    height: u32,
    data: &[u8],
) -> Option<RgbaImage> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return None;
    }
    match fmt {
        VideoPixelFormat::Rgb24 => {
            if data.len() < w * h * 3 {
                return None;
            }
            let mut rgba = Vec::with_capacity(w * h * 4);
            for px in data[..w * h * 3].chunks_exact(3) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            RgbaImage::from_raw(width, height, rgba)
        }
        VideoPixelFormat::I420 => {
            #[cfg(windows)]
            {
                crate::native_capture::i420_to_rgba_bytes_pub(data, width, height)
                    .ok()
                    .and_then(|rgba| RgbaImage::from_raw(width, height, rgba))
            }
            #[cfg(not(windows))]
            {
                let _ = data;
                None
            }
        }
    }
}
