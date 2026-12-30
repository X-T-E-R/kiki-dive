//! Read-only camera / external video surface adapter (`camera:ffmpeg:*`,
//! `camera:file:*`, `camera:test:*`). Strictly `HitRole::ReadOnly` with zero
//! control port; background task publishes frames via `tokio::sync::watch` so
//! disconnects or slow streams never block the mosaic compositor.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_brain::skydive::{
    ControlDomain, HitRole, SessionFuture, SourceGeometry, SurfaceId, SurfaceKind, SurfaceRotation,
    TileBinding,
};
use image::{Rgba, RgbaImage};
use tokio::io::AsyncReadExt;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::{
    ControlSurface, ProviderObservation, RefreshCause, SurfaceControl, TileFrame, TileSource,
    TileState, configure_hidden_command, decode_image_bytes_to_rgba,
};

#[derive(Clone, Debug)]
pub enum CameraBackend {
    /// Streams MJPEG frames from ffmpeg (`CREATE_NO_WINDOW` + Win32 Job on Windows).
    Ffmpeg { input: String, fps: u32 },
    /// Loads a local PNG/JPEG file (reloading if modified) for deterministic offline scenes.
    File { path: PathBuf },
    /// Explicitly requested synthetic test card (`camera:test:<name>` ONLY; never a fallback for unknown refs).
    TestPattern { label: String, width: u32, height: u32 },
    /// Unresolvable / unsupported `camera:*` ref reported honestly as `Offline` (AS3).
    Unavailable { reason: String },
}

pub struct CameraSource {
    surface_id: SurfaceId,
    domain: ControlDomain,
    label: String,
    supports_refresh: bool,
    rx: watch::Receiver<Arc<TileState>>,
    wake: Arc<Notify>,
    cancel: CancellationToken,
}

impl CameraSource {
    /// Parses a `camera:*` source ref and spawns its independent async capture loop.
    pub fn spawn(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        interval: Duration,
    ) -> Result<Self, String> {
        let rest = super::plan::strip_prefix_ascii_ci(source_ref.trim(), "camera:")
            .ok_or_else(|| "expected camera:* source ref".to_owned())?;

        let (backend, default_label) =
            if let Some(input) = super::plan::strip_prefix_ascii_ci(rest, "ffmpeg:") {
                if input.trim().is_empty() {
                    return Err("camera:ffmpeg:<device_or_url> requires a non-empty input".to_owned());
                }
                (
                    CameraBackend::Ffmpeg {
                        input: input.trim().to_owned(),
                        fps: (1000 / interval.as_millis().max(33) as u64).clamp(1, 30) as u32,
                    },
                    "Camera".to_owned(),
                )
            } else if let Some(path) = super::plan::strip_prefix_ascii_ci(rest, "file:") {
                if path.trim().is_empty() {
                    return Err("camera:file:<path> requires a non-empty file path".to_owned());
                }
                (
                    CameraBackend::File {
                        path: PathBuf::from(path.trim()),
                    },
                    "CamFile".to_owned(),
                )
            } else if let Some(name) = super::plan::strip_prefix_ascii_ci(rest, "test:") {
                let clean = if name.trim().is_empty() {
                    "TestCam"
                } else {
                    name.trim()
                };
                (
                    CameraBackend::TestPattern {
                        label: clean.to_owned(),
                        width: 640,
                        height: 360,
                    },
                    clean.to_owned(),
                )
            } else {
                // AS3: Never fabricate a synthetic Live test card or leak raw credentials
                // from unknown `camera:*` refs (e.g. `camera:desk` or `camera:rtsp://user:pass@...`).
                // Report honestly as Offline until configured with `camera:ffmpeg:*`, `camera:file:*`,
                // or an explicit `camera:test:*`.
                (
                    CameraBackend::Unavailable {
                        reason: "unsupported camera source prefix (use camera:ffmpeg:<input>, camera:file:<path>, or camera:test:<name>)".to_owned(),
                    },
                    "Camera".to_owned(),
                )
            };

        // Never expose raw URLs / credentials in surface_id, domain, or default label (AS3).
        let sanitized_ref = sanitize_camera_ref(source_ref);
        let surface_id = SurfaceId::new(sanitized_ref.clone());
        let domain = ControlDomain::new(format!("readonly:{sanitized_ref}"));
        let resolved_label = label
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_label);
        let (tx, rx) = watch::channel(Arc::new(TileState::Starting));
        let wake = Arc::new(Notify::new());
        let cancel = CancellationToken::new();

        let supports_refresh = !matches!(backend, CameraBackend::Unavailable { .. });
        let task_cancel = cancel.clone();
        let task_wake = Arc::clone(&wake);
        let task_surface = surface_id.clone();
        let task_domain = domain.clone();
        tokio::spawn(async move {
            run_camera_loop(
                backend,
                task_surface,
                task_domain,
                rotation,
                interval.max(Duration::from_millis(50)),
                tx,
                task_wake,
                task_cancel,
            )
            .await;
        });

        Ok(Self {
            surface_id,
            domain,
            label: resolved_label,
            supports_refresh,
            rx,
            wake,
            cancel,
        })
    }
}

impl Drop for CameraSource {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl TileSource for CameraSource {
    fn surface_id(&self) -> &SurfaceId {
        &self.surface_id
    }

    fn kind(&self) -> SurfaceKind {
        SurfaceKind::Camera
    }

    fn default_label(&self) -> String {
        self.label.clone()
    }

    fn default_role(&self) -> HitRole {
        HitRole::ReadOnly
    }

    fn domain(&self) -> &ControlDomain {
        &self.domain
    }

    fn latest(&self) -> watch::Receiver<Arc<TileState>> {
        self.rx.clone()
    }

    fn request_refresh(&self, _cause: RefreshCause) {
        if self.supports_refresh {
            self.wake.notify_one();
        }
    }

    fn supports_refresh(&self) -> bool {
        self.supports_refresh
    }

    fn shutdown(&self) -> SessionFuture<'_, ()> {
        self.cancel.cancel();
        Box::pin(async {})
    }
}

impl ControlSurface for CameraSource {
    fn control(&self) -> Option<&dyn SurfaceControl> {
        // Cameras are strictly observation-only; never fabricate a fake clickable controller.
        None
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_camera_loop(
    backend: CameraBackend,
    surface_id: SurfaceId,
    domain: ControlDomain,
    rotation: SurfaceRotation,
    interval: Duration,
    tx: watch::Sender<Arc<TileState>>,
    wake: Arc<Notify>,
    cancel: CancellationToken,
) {
    let mut seq = 0u64;
    let mut incarnation = 1u64;
    let mut geometry_rev = 1u64;
    let mut last_dims: Option<(u32, u32)> = None;

    match backend {
        CameraBackend::Unavailable { reason } => {
            let _ = tx.send(Arc::new(TileState::Offline {
                reason,
                since: Instant::now(),
            }));
            cancel.cancelled().await;
        }
        CameraBackend::TestPattern {
            label: _,
            width,
            height,
        } => loop {
            seq += 1;
            let img = generate_test_pattern(width, height, seq);
            let geom = SourceGeometry::full_screen(width, height).with_rotation(rotation);
            let frame = Arc::new(TileFrame {
                binding: TileBinding {
                    surface: surface_id.clone(),
                    domain: domain.clone(),
                    incarnation,
                    geometry_rev,
                },
                seq,
                received_at: Instant::now(),
                captured_at_ms: divekit_devices::now_unix_ms(),
                image: Arc::new(img),
                geometry: Arc::new(geom),
                proof: ProviderObservation::Camera { seq },
            });
            let _ = tx.send(Arc::new(TileState::Live(frame)));
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = wake.notified() => {}
                _ = tokio::time::sleep(interval) => {}
            }
        },
        CameraBackend::File { path } => loop {
            match tokio::fs::read(&path).await {
                Ok(bytes) => match decode_image_bytes_to_rgba(&bytes) {
                    Ok(img) => {
                        let dims = img.dimensions();
                        if last_dims.is_some_and(|prev| prev != dims) {
                            geometry_rev += 1;
                        }
                        last_dims = Some(dims);
                        seq += 1;
                        let geom =
                            SourceGeometry::full_screen(dims.0, dims.1).with_rotation(rotation);
                        let frame = Arc::new(TileFrame {
                            binding: TileBinding {
                                surface: surface_id.clone(),
                                domain: domain.clone(),
                                incarnation,
                                geometry_rev,
                            },
                            seq,
                            received_at: Instant::now(),
                            captured_at_ms: divekit_devices::now_unix_ms(),
                            image: Arc::new(img),
                            geometry: Arc::new(geom),
                            proof: ProviderObservation::Camera { seq },
                        });
                        let _ = tx.send(Arc::new(TileState::Live(frame)));
                    }
                    Err(err) => {
                        let _ = tx.send(Arc::new(TileState::Offline {
                            reason: format!("camera file decode failed: {err}"),
                            since: Instant::now(),
                        }));
                    }
                },
                Err(err) => {
                    let _ = tx.send(Arc::new(TileState::Offline {
                        reason: format!("camera file unreadable: {err}"),
                        since: Instant::now(),
                    }));
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = wake.notified() => {}
                _ = tokio::time::sleep(interval) => {}
            }
        },
        CameraBackend::Ffmpeg { input, fps } => loop {
            if cancel.is_cancelled() {
                break;
            }
            let mut cmd = tokio::process::Command::new("ffmpeg");
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                &input,
                "-r",
                &fps.to_string(),
                "-f",
                "image2pipe",
                "-vcodec",
                "mjpeg",
                "-q:v",
                "5",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
            configure_hidden_command(&mut cmd);

            match cmd.spawn() {
                Ok(mut child) => {
                    #[cfg(windows)]
                    let _job = attach_child_to_win_job(&child);
                    if let Some(mut stdout) = child.stdout.take() {
                        let mut buf = Vec::with_capacity(128 * 1024);
                        let mut chunk = [0u8; 16 * 1024];
                        loop {
                            let read_res = tokio::select! {
                                _ = cancel.cancelled() => break,
                                res = stdout.read(&mut chunk) => res,
                            };
                            match read_res {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    while let Some(jpeg) = extract_next_jpeg(&mut buf) {
                                        if let Ok(img) = decode_image_bytes_to_rgba(&jpeg) {
                                            let dims = img.dimensions();
                                            if last_dims.is_some_and(|prev| prev != dims) {
                                                geometry_rev += 1;
                                            }
                                            last_dims = Some(dims);
                                            seq += 1;
                                            let geom = SourceGeometry::full_screen(dims.0, dims.1)
                                                .with_rotation(rotation);
                                            let frame = Arc::new(TileFrame {
                                                binding: TileBinding {
                                                    surface: surface_id.clone(),
                                                    domain: domain.clone(),
                                                    incarnation,
                                                    geometry_rev,
                                                },
                                                seq,
                                                received_at: Instant::now(),
                                                captured_at_ms: divekit_devices::now_unix_ms(),
                                                image: Arc::new(img),
                                                geometry: Arc::new(geom),
                                                proof: ProviderObservation::Camera { seq },
                                            });
                                            let _ = tx.send(Arc::new(TileState::Live(frame)));
                                        }
                                    }
                                    if buf.len() > 8 * 1024 * 1024 {
                                        buf.clear();
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                    }
                    let _ = child.kill().await;
                    let _ = tx.send(Arc::new(TileState::Offline {
                        reason: "ffmpeg stream disconnected".to_owned(),
                        since: Instant::now(),
                    }));
                    incarnation += 1;
                }
                Err(err) => {
                    let _ = tx.send(Arc::new(TileState::Offline {
                        reason: format!("ffmpeg unavailable: {err}"),
                        since: Instant::now(),
                    }));
                }
            }

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        },
    }
}

fn sanitize_camera_ref(raw: &str) -> String {
    super::plan::redact_source_ref(raw)
}

#[cfg(windows)]
fn attach_child_to_win_job(child: &tokio::process::Child) -> Option<cua_targets::win_process::WinJobObject> {
    let raw = child.raw_handle()?;
    let job = cua_targets::win_process::WinJobObject::new().ok()?;
    let _ = job.assign_raw_handle(raw);
    Some(job)
}

fn extract_next_jpeg(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let start = buf.windows(2).position(|w| w == [0xFF, 0xD8])?;
    if start > 0 {
        buf.drain(..start);
    }
    let end = buf[2..].windows(2).position(|w| w == [0xFF, 0xD9])? + 4;
    let frame = buf[..end].to_vec();
    buf.drain(..end);
    Some(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_brain::skydive::TileStatus;

    #[tokio::test]
    async fn as3_unknown_camera_ref_reports_offline_and_redacts_rtsp_credentials() {
        let unknown = CameraSource::spawn(
            "camera:desk",
            None,
            SurfaceRotation::Deg0,
            Duration::from_millis(50),
        )
        .expect("spawn unknown camera");
        assert!(unknown.control().is_none());
        let mut rx = unknown.latest();
        let status = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let s = rx.borrow().status();
                if s != TileStatus::Starting {
                    return s;
                }
                rx.changed().await.expect("watch open");
            }
        })
        .await
        .expect("status settles");
        assert_eq!(
            status,
            TileStatus::Offline,
            "unknown `camera:desk` must report Offline, never fake test card Live"
        );
        unknown.shutdown().await;

        let rtsp = CameraSource::spawn(
            "camera:ffmpeg:rtsp://alice:s3cr3t@10.0.0.5:554/stream1",
            None,
            SurfaceRotation::Deg0,
            Duration::from_millis(200),
        )
        .expect("spawn rtsp camera");
        let label = rtsp.default_label();
        let sid = rtsp.surface_id().as_str();
        let dom = rtsp.domain().as_str();
        for field in [label.as_str(), sid, dom] {
            assert!(!field.contains("alice"), "credential leaked in {field:?}");
            assert!(!field.contains("s3cr3t"), "credential leaked in {field:?}");
        }
        rtsp.shutdown().await;

        // R2 AS3: Mixed-case `Camera:ffmpeg:Rtsp://...` and unsupported `Rtsp://...`
        // MUST redact credentials in BOTH normal fields and error outputs!
        let mixed = CameraSource::spawn(
            "Camera:ffmpeg:Rtsp://admin:SuperSecret99@10.0.0.9:554/live",
            None,
            SurfaceRotation::Deg0,
            Duration::from_millis(200),
        )
        .expect("spawn mixed-case rtsp camera");
        for field in [
            mixed.default_label().as_str(),
            mixed.surface_id().as_str(),
            mixed.domain().as_str(),
        ] {
            assert!(
                !field.contains("SuperSecret99") && !field.contains("admin:"),
                "R2 AS3 regression: mixed-case camera leaked credential in {field:?}"
            );
        }
        mixed.shutdown().await;

        let bad_cam_err = CameraSource::spawn(
            "Rtsp://admin:SuperSecret99@10.0.0.9:554/live",
            None,
            SurfaceRotation::Deg0,
            Duration::from_millis(200),
        )
        .err()
        .expect("non-camera prefix must error");
        assert!(
            !bad_cam_err.contains("SuperSecret99") && !bad_cam_err.contains("admin:"),
            "R2 AS3 regression: CameraSource::spawn error leaked credential: {bad_cam_err}"
        );

        let plan_err = super::super::SurfacePlan::from_spec_str(
            "Rtsp://admin:SuperSecret99@10.0.0.9:554/live",
        )
        .expect_err("unsupported rtsp spec must fail");
        assert!(
            !plan_err.contains("SuperSecret99") && !plan_err.contains("admin:"),
            "R2 AS3 regression: SurfacePlan::from_spec_str error leaked credential: {plan_err}"
        );

        // R2-delta AS3: `;` / `@` prefix errors MUST NOT echo raw user input (e.g. RTSP
        // credentials in semicolon-parameterized URLs like `;trackID=1`).
        let semi_err = super::super::SurfacePlan::from_spec_str(
            "Camera:ffmpeg:Rtsp://alice:SuperSecret99@127.0.0.1:1/stream;trackID=1",
        )
        .expect_err("semicolon RTSP shorthand must fail cleanly without credential echo");
        assert!(
            !semi_err.contains("SuperSecret99") && !semi_err.contains("alice"),
            "R2-delta AS3 regression: semicolon spec error leaked credential: {semi_err}"
        );
        let ratio_err = super::super::SurfacePlan::from_spec_str(
            "split@SecretRatio99;display:primary",
        )
        .expect_err("invalid split_ratio must fail without echoing raw token");
        assert!(
            !ratio_err.contains("SecretRatio99"),
            "R2-delta AS3 regression: split_ratio error echoed raw token: {ratio_err}"
        );
    }
}

fn generate_test_pattern(width: u32, height: u32, seq: u64) -> RgbaImage {
    let mut img = RgbaImage::new(width, height);
    let bars = [
        Rgba([38, 70, 83, 255]),
        Rgba([42, 157, 143, 255]),
        Rgba([233, 196, 106, 255]),
        Rgba([244, 162, 97, 255]),
        Rgba([231, 111, 81, 255]),
        Rgba([69, 123, 157, 255]),
    ];
    let bar_w = (width / bars.len() as u32).max(1);
    let sweep_x = ((seq * 11) % u64::from(width.max(1))) as u32;
    for y in 0..height {
        for x in 0..width {
            let idx = ((x / bar_w) as usize).min(bars.len() - 1);
            let mut px = bars[idx];
            if x >= sweep_x && x < sweep_x.saturating_add(10) {
                px = Rgba([248, 250, 252, 255]);
            }
            img.put_pixel(x, y, px);
        }
    }
    img
}
