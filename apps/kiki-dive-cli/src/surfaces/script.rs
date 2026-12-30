//! User-defined custom script surface adapter (`script:*`).
//!
//! - `capture_cmd`: runs asynchronously on a dedicated background task (Windows
//!   `CREATE_NO_WINDOW`) and accepts EITHER raw PNG/JPEG bytes on `stdout` OR a
//!   JSON object `{ image_path?, image_base64?, width?, height?, rotation? }`.
//!   Slow/failing/timed-out scripts transition this tile to `Stale`/`Offline`
//!   without ever blocking other tiles in the mosaic.
//! - `action_cmd` (optional): when present, receives unprojected actions as JSON
//!   on `stdin` (`{ tile, op, x, y, x2?, y2?, text?, key?, duration_ms?, width, height }`)
//!   and parses a JSON receipt from `stdout`. When omitted, the tile is
//!   automatically `HitRole::ReadOnly` and rejects clicks cleanly.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use cua_brain::skydive::{
    ControlDomain, HitRole, SessionFuture, SourceGeometry, SurfaceId, SurfaceKind, SurfaceRotation,
    TileBinding,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::plan::ScriptSourceConfig;
use super::{
    ControlSurface, EffectReceipt, ProviderObservation, RefreshCause, StopOwnedReceipt,
    SurfaceAction, SurfaceControl, SurfaceError, TileFrame, TileSource, TileState,
    decode_image_bytes_to_rgba, run_supervised_subprocess,
};

pub const DEFAULT_SCRIPT_INTERVAL_MS: u64 = 500;
pub const DEFAULT_SCRIPT_TIMEOUT_MS: u64 = 5_000;

struct InFlightGuard<'a>(&'a AtomicUsize);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ScriptActionController {
    tile_id: String,
    domain: ControlDomain,
    command: String,
    args: Vec<String>,
    timeout: Option<Duration>,
    wake: Arc<Notify>,
    has_acted: AtomicBool,
    in_flight_actions: AtomicUsize,
    in_flight_cancelled: AtomicBool,
    last_size: Mutex<(u32, u32)>,
}

impl SurfaceControl for ScriptActionController {
    fn domain(&self) -> &ControlDomain {
        &self.domain
    }

    fn has_held_state(&self) -> bool {
        self.has_acted.load(Ordering::Acquire)
            || self.in_flight_cancelled.load(Ordering::Acquire)
            || self.in_flight_actions.load(Ordering::Acquire) > 0
    }

    fn execute(
        &self,
        action: SurfaceAction,
        _observation: Option<&ProviderObservation>,
        source_size: (u32, u32),
        cancel: CancellationToken,
    ) -> SessionFuture<'_, Result<EffectReceipt, SurfaceError>> {
        Box::pin(async move {
            let effective_size = if source_size.0 > 0 && source_size.1 > 0 {
                if let Ok(mut guard) = self.last_size.lock() {
                    *guard = source_size;
                }
                source_size
            } else {
                self.last_size
                    .lock()
                    .map(|g| *g)
                    .unwrap_or((1, 1))
            };
            let is_release = matches!(action, SurfaceAction::ReleaseAll);
            let payload = build_action_stdin_json(&self.tile_id, &action, effective_size);
            let stdin_bytes = serde_json::to_vec(&payload).map_err(|err| {
                SurfaceError::new(
                    "script_serialize_failed",
                    format!("failed to serialize action payload: {err}"),
                )
            })?;

            // M4: Record attempted external side-effect AND live in-flight count BEFORE
            // spawning the subprocess so even if emergency_stop runs immediately after
            // cancelling the parent token (before this future unwinds), `stop_owned()`
            // still runs `release_all` and reports `in_flight_unknown = true` when unconfirmed.
            let _in_flight = if !is_release {
                self.has_acted.store(true, Ordering::Release);
                self.in_flight_actions.fetch_add(1, Ordering::AcqRel);
                Some(InFlightGuard(&self.in_flight_actions))
            } else {
                None
            };

            let output = match run_supervised_subprocess(
                &self.command,
                &self.args,
                Some(&stdin_bytes),
                self.timeout,
                &cancel,
            )
            .await
            {
                Ok(out) => out,
                Err(err) => {
                    if !is_release && matches!(err.code, "cancelled" | "timeout") {
                        self.in_flight_cancelled.store(true, Ordering::Release);
                    }
                    return Err(SurfaceError::new(format!("script_{}", err.code), err.message));
                }
            };

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(SurfaceError::new(
                    "script_action_failed",
                    format!(
                        "action_cmd exited with {}: {}",
                        output.status,
                        stderr.trim()
                    ),
                ));
            }

            self.wake.notify_one();
            let raw_stdout = String::from_utf8_lossy(&output.stdout);
            let trimmed = raw_stdout.trim();
            if trimmed.is_empty() {
                return Ok(EffectReceipt {
                    accepted: true,
                    effect: "exit_0_no_receipt".to_owned(),
                    detail: Some("action_cmd exited 0 without JSON receipt".to_owned()),
                    raw: None,
                });
            }
            let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
                SurfaceError::new(
                    "script_invalid_json",
                    format!("action_cmd returned invalid JSON: {err}"),
                )
            })?;
            let explicit_ok = parsed
                .get("ok")
                .or_else(|| parsed.get("accepted"))
                .and_then(Value::as_bool);
            if explicit_ok == Some(false) {
                let code = parsed
                    .get("code")
                    .or_else(|| parsed.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("script_action_rejected");
                let msg = parsed
                    .get("message")
                    .or_else(|| parsed.get("detail"))
                    .and_then(Value::as_str)
                    .unwrap_or("action_cmd reported failure");
                return Err(SurfaceError::new(code, msg));
            }
            if is_release && explicit_ok == Some(true) {
                self.has_acted.store(false, Ordering::Release);
                self.in_flight_cancelled.store(false, Ordering::Release);
            }
            let effect = parsed
                .get("effect")
                .and_then(Value::as_str)
                .unwrap_or(if explicit_ok == Some(true) {
                    "applied"
                } else {
                    "unconfirmed_receipt"
                })
                .to_owned();
            let detail = parsed
                .get("detail")
                .or_else(|| parsed.get("message"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            Ok(EffectReceipt {
                accepted: true,
                effect,
                detail,
                raw: Some(parsed),
            })
        })
    }

    fn stop_owned(&self) -> SessionFuture<'_, Result<StopOwnedReceipt, String>> {
        Box::pin(async move {
            let had_in_flight = self.in_flight_actions.load(Ordering::Acquire) > 0
                || self.in_flight_cancelled.load(Ordering::Acquire);
            if !self.has_acted.load(Ordering::Acquire) && !had_in_flight {
                return Ok(StopOwnedReceipt {
                    attempted: false,
                    confirmed: true,
                    in_flight_unknown: false,
                    detail: None,
                });
            }
            let size = self.last_size.lock().map(|g| *g).unwrap_or((1, 1));
            // Out-of-band emergency stop uses a fresh uncancelled token so normal
            // session shutdown cannot short-circuit release confirmation.
            let stop_cancel = CancellationToken::new();
            match self
                .execute(SurfaceAction::ReleaseAll, None, size, stop_cancel)
                .await
            {
                Ok(receipt) => {
                    let confirmed = receipt
                        .raw
                        .as_ref()
                        .and_then(|v| v.get("ok").or_else(|| v.get("accepted")))
                        .and_then(Value::as_bool)
                        == Some(true);
                    let still_in_flight = had_in_flight
                        || self.in_flight_actions.load(Ordering::Acquire) > 0
                        || self.in_flight_cancelled.load(Ordering::Acquire);
                    if confirmed {
                        self.has_acted.store(false, Ordering::Release);
                        self.in_flight_cancelled.store(false, Ordering::Release);
                    }
                    Ok(StopOwnedReceipt {
                        attempted: true,
                        confirmed,
                        in_flight_unknown: !confirmed && still_in_flight,
                        detail: if confirmed {
                            receipt.detail
                        } else {
                            Some(
                                "action_cmd exited without explicit ok/accepted=true confirmation for release_all"
                                    .to_owned(),
                            )
                        },
                    })
                }
                Err(err) => {
                    let still_in_flight = had_in_flight
                        || self.in_flight_actions.load(Ordering::Acquire) > 0
                        || self.in_flight_cancelled.load(Ordering::Acquire);
                    Ok(StopOwnedReceipt {
                        attempted: true,
                        confirmed: false,
                        in_flight_unknown: still_in_flight,
                        detail: Some(err.to_string()),
                    })
                }
            }
        })
    }
}

fn build_action_stdin_json(tile_id: &str, action: &SurfaceAction, source_size: (u32, u32)) -> Value {
    match action {
        SurfaceAction::Tap {
            x,
            y,
            button,
            count,
        } => json!({
            "tile": tile_id,
            "op": "tap",
            "x": x,
            "y": y,
            "button": button,
            "count": count,
            "width": source_size.0,
            "height": source_size.1,
        }),
        SurfaceAction::Swipe {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => json!({
            "tile": tile_id,
            "op": "swipe",
            "x": x1,
            "y": y1,
            "x2": x2,
            "y2": y2,
            "duration_ms": duration_ms,
            "width": source_size.0,
            "height": source_size.1,
        }),
        SurfaceAction::LongPress { x, y, duration_ms } => json!({
            "tile": tile_id,
            "op": "long_press",
            "x": x,
            "y": y,
            "duration_ms": duration_ms,
            "width": source_size.0,
            "height": source_size.1,
        }),
        SurfaceAction::Scroll {
            x,
            y,
            delta_x,
            delta_y,
        } => json!({
            "tile": tile_id,
            "op": "scroll",
            "x": x,
            "y": y,
            "delta_x": delta_x,
            "delta_y": delta_y,
            "width": source_size.0,
            "height": source_size.1,
        }),
        SurfaceAction::Key { key } => json!({
            "tile": tile_id,
            "op": "key",
            "key": key,
            "width": source_size.0,
            "height": source_size.1,
        }),
        SurfaceAction::Text { text } => json!({
            "tile": tile_id,
            "op": "text",
            "text": text,
            "width": source_size.0,
            "height": source_size.1,
        }),
        SurfaceAction::ReleaseAll => json!({
            "tile": tile_id,
            "op": "release_all",
            "width": source_size.0,
            "height": source_size.1,
        }),
    }
}

pub struct ScriptSource {
    surface_id: SurfaceId,
    domain: ControlDomain,
    label: String,
    rx: watch::Receiver<Arc<TileState>>,
    wake: Arc<Notify>,
    cancel: CancellationToken,
    controller: Option<ScriptActionController>,
}

impl ScriptSource {
    pub fn spawn(
        tile_id: &str,
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        cfg: ScriptSourceConfig,
        poll_interval_ms: Option<u64>,
        read_only: bool,
    ) -> Result<Self, String> {
        if cfg.capture_cmd.trim().is_empty() {
            return Err("script.capture_cmd must not be empty".to_owned());
        }
        let surface_id = SurfaceId::new(source_ref.trim());
        let domain = ControlDomain::new(format!("script:{}", tile_id));
        let resolved_label = label.unwrap_or_else(|| {
            super::plan::strip_prefix_ascii_ci(source_ref.trim(), "script:")
                .filter(|s| !s.is_empty())
                .unwrap_or("Script")
                .to_owned()
        });
        let interval = Duration::from_millis(
            poll_interval_ms
                .or(cfg.interval_ms)
                .unwrap_or(DEFAULT_SCRIPT_INTERVAL_MS)
                .max(1),
        );
        let timeout = match cfg.timeout_ms {
            Some(0) => None,
            Some(ms) => Some(Duration::from_millis(ms)),
            None => Some(Duration::from_millis(DEFAULT_SCRIPT_TIMEOUT_MS)),
        };

        let (tx, rx) = watch::channel(Arc::new(TileState::Starting));
        let wake = Arc::new(Notify::new());
        let cancel = CancellationToken::new();

        let controller = if read_only {
            None
        } else {
            cfg.action_cmd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|cmd| ScriptActionController {
                    tile_id: tile_id.to_owned(),
                    domain: domain.clone(),
                    command: cmd.to_owned(),
                    args: cfg.action_args.clone(),
                    timeout,
                    wake: Arc::clone(&wake),
                    has_acted: AtomicBool::new(false),
                    in_flight_actions: AtomicUsize::new(0),
                    in_flight_cancelled: AtomicBool::new(false),
                    last_size: Mutex::new((1, 1)),
                })
        };

        let task_cancel = cancel.clone();
        let task_wake = Arc::clone(&wake);
        let task_surface = surface_id.clone();
        let task_domain = domain.clone();
        let capture_cmd = cfg.capture_cmd;
        let capture_args = cfg.capture_args;
        tokio::spawn(async move {
            run_script_capture_loop(
                capture_cmd,
                capture_args,
                task_surface,
                task_domain,
                rotation,
                interval,
                timeout,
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
            rx,
            wake,
            cancel,
            controller,
        })
    }
}

impl Drop for ScriptSource {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl TileSource for ScriptSource {
    fn surface_id(&self) -> &SurfaceId {
        &self.surface_id
    }

    fn kind(&self) -> SurfaceKind {
        SurfaceKind::Custom
    }

    fn default_label(&self) -> String {
        self.label.clone()
    }

    fn default_role(&self) -> HitRole {
        if self.controller.is_some() {
            HitRole::Direct
        } else {
            HitRole::ReadOnly
        }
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

impl ControlSurface for ScriptSource {
    fn control(&self) -> Option<&dyn SurfaceControl> {
        self.controller.as_ref().map(|c| c as &dyn SurfaceControl)
    }
}

#[derive(Deserialize)]
struct CaptureScriptJson {
    #[serde(default)]
    image_path: Option<String>,
    #[serde(default)]
    image_base64: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    rotation: Option<i32>,
}

#[allow(clippy::too_many_arguments)]
async fn run_script_capture_loop(
    capture_cmd: String,
    capture_args: Vec<String>,
    surface_id: SurfaceId,
    domain: ControlDomain,
    default_rotation: SurfaceRotation,
    interval: Duration,
    timeout: Option<Duration>,
    tx: watch::Sender<Arc<TileState>>,
    wake: Arc<Notify>,
    cancel: CancellationToken,
) {
    let mut seq = 0u64;
    let incarnation = 1u64;
    let mut geometry_rev = 1u64;
    let mut last_geom: Option<(u32, u32, SurfaceRotation)> = None;
    let mut last_frame: Option<Arc<TileFrame>> = None;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        match capture_once(&capture_cmd, &capture_args, default_rotation, timeout, &cancel).await {
            Ok((img, logical_dims, rot)) => {
                let geom_key = (logical_dims.0, logical_dims.1, rot);
                if last_geom.is_some_and(|prev| prev != geom_key) {
                    geometry_rev += 1;
                }
                last_geom = Some(geom_key);
                seq += 1;
                let geom = SourceGeometry::full_screen(logical_dims.0, logical_dims.1)
                    .with_rotation(rot);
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
                    proof: ProviderObservation::Script { seq },
                });
                last_frame = Some(Arc::clone(&frame));
                let _ = tx.send(Arc::new(TileState::Live(frame)));
            }
            Err(reason) => {
                if let Some(ref prev) = last_frame {
                    let _ = tx.send(Arc::new(TileState::Stale {
                        last_frame: Some(Arc::clone(prev)),
                        reason,
                        since: Instant::now(),
                    }));
                } else {
                    let _ = tx.send(Arc::new(TileState::Offline {
                        reason,
                        since: Instant::now(),
                    }));
                }
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = wake.notified() => {}
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

async fn capture_once(
    command: &str,
    args: &[String],
    default_rotation: SurfaceRotation,
    timeout: Option<Duration>,
    cancel: &CancellationToken,
) -> Result<(image::RgbaImage, (u32, u32), SurfaceRotation), String> {
    let output = run_supervised_subprocess(command, args, None, timeout, cancel)
        .await
        .map_err(|err| format!("capture_cmd {}: {}", err.code, err.message))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "capture_cmd exited {}: {}",
            output.status,
            stderr.trim()
        ));
    }

    let raw = &output.stdout;
    if raw.len() >= 8
        && (raw.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
            || raw.starts_with(&[0xFF, 0xD8, 0xFF]))
    {
        let img = decode_image_bytes_to_rgba(raw)?;
        let dims = img.dimensions();
        return Ok((img, dims, default_rotation));
    }

    let parsed: CaptureScriptJson = serde_json::from_slice(raw)
        .map_err(|err| format!("capture_cmd stdout is neither PNG/JPEG nor valid JSON: {err}"))?;
    let bytes = if let Some(b64) = parsed.image_base64 {
        base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|err| format!("invalid image_base64 from capture_cmd: {err}"))?
    } else if let Some(path) = parsed.image_path {
        tokio::fs::read(PathBuf::from(path))
            .await
            .map_err(|err| format!("failed reading image_path from capture_cmd: {err}"))?
    } else {
        return Err("capture_cmd JSON must include `image_base64` or `image_path`".to_owned());
    };

    let img = decode_image_bytes_to_rgba(&bytes)?;
    let (iw, ih) = img.dimensions();
    let dims = (
        parsed.width.filter(|v| *v > 0).unwrap_or(iw),
        parsed.height.filter(|v| *v > 0).unwrap_or(ih),
    );
    let rot = parsed
        .rotation
        .and_then(SurfaceRotation::from_degrees)
        .unwrap_or(default_rotation);
    Ok((img, dims, rot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn script_source_captures_real_image_and_routes_action_and_readonly_when_unconfigured() {
        let python = if cfg!(windows) { "python" } else { "python3" };
        let mut probe = tokio::process::Command::new(python);
        probe.arg("--version");
        super::super::configure_hidden_command(&mut probe);
        if probe.output().await.is_err() {
            return;
        }

        // Write a tiny valid PNG to a temp file that the capture script outputs as raw PNG bytes.
        let dir = tempfile::tempdir().expect("tempdir");
        let img_path = dir.path().join("frame.png");
        let mut img = image::RgbaImage::from_pixel(320, 240, image::Rgba([20, 120, 200, 255]));
        img.put_pixel(10, 10, image::Rgba([255, 255, 255, 255]));
        img.save(&img_path).expect("save sample png");
        let action_log = dir.path().join("action_received.json");

        let capture_py = format!(
            "import sys; sys.stdout.buffer.write(open(r'{}', 'rb').read())",
            img_path.display()
        );
        let action_py = format!(
            "import json, sys; d = json.load(sys.stdin); open(r'{}', 'w').write(json.dumps(d)); json.dump({{'ok': True, 'effect': 'script_applied', 'echo_x': d['x'], 'echo_y': d['y']}}, sys.stdout)",
            action_log.display()
        );

        // 1) Controllable script source (with action_cmd).
        let src = ScriptSource::spawn(
            "SCR1",
            "script:demo",
            Some("DemoScript".to_owned()),
            SurfaceRotation::Deg0,
            ScriptSourceConfig {
                capture_cmd: python.to_owned(),
                capture_args: vec!["-c".to_owned(), capture_py.clone()],
                action_cmd: Some(python.to_owned()),
                action_args: vec!["-c".to_owned(), action_py],
                interval_ms: Some(100),
                timeout_ms: Some(5_000),
            },
            None,
            false,
        )
        .expect("spawn controllable script source");
        assert_eq!(src.default_role(), HitRole::Direct);
        assert!(src.control().is_some());

        let mut rx = src.latest();
        let live_frame = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = rx.borrow().clone();
                if let TileState::Live(frame) = state.as_ref() {
                    return Arc::clone(frame);
                }
                rx.changed().await.expect("watch channel open");
            }
        })
        .await
        .expect("script capture must produce Live frame");
        assert_eq!(live_frame.image.dimensions(), (320, 240));

        let receipt = src
            .control()
            .unwrap()
            .execute(
                SurfaceAction::Tap {
                    x: 123,
                    y: 45,
                    button: "left".to_owned(),
                    count: 1,
                },
                Some(&live_frame.proof),
                (320, 240),
                CancellationToken::new(),
            )
            .await
            .expect("script action should succeed");
        assert!(receipt.accepted);
        assert_eq!(receipt.effect, "script_applied");
        // Independent readback from disk confirms the script received exact coordinates.
        let recorded: Value =
            serde_json::from_str(&std::fs::read_to_string(&action_log).expect("read log"))
                .expect("valid recorded json");
        assert_eq!(recorded["tile"], "SCR1");
        assert_eq!(recorded["op"], "tap");
        assert_eq!(recorded["x"], 123);
        assert_eq!(recorded["y"], 45);
        assert_eq!(recorded["width"], 320);
        assert_eq!(recorded["height"], 240);
        src.shutdown().await;

        // 2) Read-only script source (no action_cmd) -> automatically HitRole::ReadOnly and control() == None.
        let ro = ScriptSource::spawn(
            "SCR2",
            "script:readonly",
            None,
            SurfaceRotation::Deg0,
            ScriptSourceConfig {
                capture_cmd: python.to_owned(),
                capture_args: vec!["-c".to_owned(), capture_py],
                action_cmd: None,
                action_args: Vec::new(),
                interval_ms: Some(100),
                timeout_ms: Some(5_000),
            },
            None,
            false,
        )
        .expect("spawn readonly script source");
        assert_eq!(ro.default_role(), HitRole::ReadOnly);
        assert!(ro.control().is_none());
        ro.shutdown().await;
    }
}
