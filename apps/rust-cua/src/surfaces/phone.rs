//! Android phone surface adapter combining windowless `scrcpy-server` + `openh264`
//! hardware H.264 streaming (~15 fps) with seamless fallback to
//! [`cua_targets::AndroidPhoneAdapter`] (`screenshot_png`, `tap`, `swipe`, `input_text`,
//! `keyevent`). Runs in an independent async task publishing into `tokio::sync::watch`
//! so slow ADB calls or USB disconnects never block other mosaic tiles
//! (`SKYDIVE_UNIVERSAL_SURFACE_MAPPING_63A.md` §7.1).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use cua_brain::skydive::{
    ControlDomain, HitRole, SessionFuture, SourceGeometry, SurfaceId, SurfaceKind, SurfaceRotation,
    TileBinding,
};
use cua_targets::AndroidPhoneAdapter;
use image::RgbaImage;
use tokio::sync::{Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::phone_stream::{
    ActiveScrcpyResources, PhoneStreamConfig, StreamSessionEvent, StreamSessionStats,
    discover_scrcpy_installation, resolve_physical_touch_dims,
    run_scrcpy_stream_session_with_resources,
};
use super::{
    ControlSurface, EffectReceipt, ProviderObservation, RefreshCause, SurfaceAction,
    SurfaceControl, SurfaceError, TileFrame, TileSource, TileState, decode_image_bytes_to_rgba,
};

pub const DEFAULT_PHONE_POLL_INTERVAL_MS: u64 = 450;
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(4);

enum PhoneSelector {
    Auto,
    Exact(String),
}

/// Internal seam allowing offline tests to exercise stream startup, frame publishing,
/// mid-stream reconfiguration, reconnect interruption, disconnect fallback, and
/// cancellation teardown without a physical phone.
pub(crate) trait PhoneStreamBackend: Send + Sync {
    fn run_stream<'a>(
        &'a self,
        adapter: &'a AndroidPhoneAdapter,
        serial: &'a str,
        config: &'a PhoneStreamConfig,
        resources: ActiveScrcpyResources,
        cancel: &'a CancellationToken,
        events_tx: mpsc::Sender<StreamSessionEvent>,
    ) -> SessionFuture<'a, Result<StreamSessionStats, String>>;
}

struct ScrcpyPhoneStreamBackend;

impl PhoneStreamBackend for ScrcpyPhoneStreamBackend {
    fn run_stream<'a>(
        &'a self,
        adapter: &'a AndroidPhoneAdapter,
        serial: &'a str,
        config: &'a PhoneStreamConfig,
        resources: ActiveScrcpyResources,
        cancel: &'a CancellationToken,
        events_tx: mpsc::Sender<StreamSessionEvent>,
    ) -> SessionFuture<'a, Result<StreamSessionStats, String>> {
        Box::pin(async move {
            let adb_path = adapter
                .adb_path()
                .ok_or_else(|| "adapter has no system adb executable path".to_owned())?;
            let installation = discover_scrcpy_installation(Some(adb_path), cancel)
                .await
                .ok_or_else(|| "scrcpy-server was not found on host".to_owned())?;
            run_scrcpy_stream_session_with_resources(
                adb_path,
                &installation,
                serial,
                config,
                resources,
                cancel,
                events_tx,
            )
            .await
        })
    }
}

/// Resolves the PNG fallback poll sleep interval. `0` means no extra sleep between captures.
fn resolve_fallback_poll_interval(requested: Duration) -> Duration {
    if let Ok(raw) = std::env::var("KIKI_PHONE_POLL_INTERVAL_MS")
        && let Ok(ms) = raw.trim().parse::<u64>()
    {
        return Duration::from_millis(ms);
    }
    requested
}

struct PhoneControlHandle {
    domain: ControlDomain,
    adapter: Arc<AndroidPhoneAdapter>,
    bound_serial: Arc<RwLock<Option<String>>>,
    wake: Arc<Notify>,
}

impl SurfaceControl for PhoneControlHandle {
    fn domain(&self) -> &ControlDomain {
        &self.domain
    }

    fn execute(
        &self,
        action: SurfaceAction,
        observation: Option<&ProviderObservation>,
        source_size: (u32, u32),
        cancel: CancellationToken,
    ) -> SessionFuture<'_, Result<EffectReceipt, SurfaceError>> {
        let observed_serial = match observation {
            Some(ProviderObservation::AndroidPhone { serial, .. }) => Some(serial.clone()),
            _ => None,
        };
        Box::pin(async move {
            let serial = match observed_serial {
                Some(serial) => serial,
                None => self
                    .bound_serial
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .ok_or_else(|| {
                        SurfaceError::new(
                            "surface_offline",
                            "no online Android device bound to this phone tile",
                        )
                    })?,
            };

            let res = match action {
                SurfaceAction::Tap {
                    x,
                    y,
                    button,
                    count,
                } => {
                    if button.eq_ignore_ascii_case("right") {
                        self.adapter
                            .keyevent(&serial, "KEYCODE_BACK", cancel)
                            .await
                            .map(|_| EffectReceipt::applied("phone_back"))
                    } else {
                        let px = x.max(0) as u32;
                        let py = y.max(0) as u32;
                        let taps = count.clamp(1, 2);
                        for _ in 0..taps {
                            self.adapter.tap(&serial, px, py, cancel.clone()).await?;
                        }
                        Ok(EffectReceipt::applied(format!("phone_tap({px},{py})")))
                    }
                }
                SurfaceAction::Swipe {
                    x1,
                    y1,
                    x2,
                    y2,
                    duration_ms,
                } => {
                    let dur = duration_ms.clamp(50, 10_000);
                    self.adapter
                        .swipe(
                            &serial,
                            x1.max(0) as u32,
                            y1.max(0) as u32,
                            x2.max(0) as u32,
                            y2.max(0) as u32,
                            dur,
                            cancel,
                        )
                        .await
                        .map(|_| EffectReceipt::applied("phone_swipe"))
                }
                SurfaceAction::LongPress { x, y, duration_ms } => {
                    let px = x.max(0) as u32;
                    let py = y.max(0) as u32;
                    let dur = duration_ms.clamp(350, 5_000);
                    self.adapter
                        .swipe(&serial, px, py, px, py, dur, cancel)
                        .await
                        .map(|_| EffectReceipt::applied(format!("phone_long_press({px},{py})")))
                }
                SurfaceAction::Scroll {
                    x,
                    y,
                    delta_x,
                    delta_y,
                } => {
                    // Translate wheel delta into a bounded swipe strictly inside safe content margins
                    // (staying clear of Android edge navigation gestures, §7.1).
                    let w = i32::try_from(source_size.0.max(100)).unwrap_or(1080);
                    let h = i32::try_from(source_size.1.max(100)).unwrap_or(2400);
                    let margin_x = (w / 10).max(24);
                    let margin_y = (h / 10).max(48);
                    let sx = x.clamp(margin_x, (w - margin_x).max(margin_x));
                    let sy = y.clamp(margin_y, (h - margin_y).max(margin_y));
                    let step_y = (h / 4).clamp(120, 600);
                    let step_x = (w / 4).clamp(80, 400);
                    // Positive delta_y scrolls content down -> finger drags upward (smaller y).
                    let dy = if delta_y > 0 {
                        -step_y
                    } else if delta_y < 0 {
                        step_y
                    } else {
                        0
                    };
                    let dx = if delta_x > 0 {
                        -step_x
                    } else if delta_x < 0 {
                        step_x
                    } else {
                        0
                    };
                    let ex = (sx + dx).clamp(margin_x, (w - margin_x).max(margin_x));
                    let ey = (sy + dy).clamp(margin_y, (h - margin_y).max(margin_y));
                    self.adapter
                        .swipe(
                            &serial,
                            sx as u32,
                            sy as u32,
                            ex as u32,
                            ey as u32,
                            260,
                            cancel,
                        )
                        .await
                        .map(|_| EffectReceipt::applied("phone_scroll_swipe"))
                }
                SurfaceAction::Key { key } => {
                    let mapped = map_skydive_key_to_android(&key);
                    self.adapter
                        .keyevent(&serial, mapped, cancel)
                        .await
                        .map(|_| EffectReceipt::applied(format!("phone_key({mapped})")))
                }
                SurfaceAction::Text { text } => self
                    .adapter
                    .text(&serial, &text, cancel)
                    .await
                    .map(|_| EffectReceipt::applied("phone_text")),
                SurfaceAction::ReleaseAll => Ok(EffectReceipt::applied("phone_release_noop")),
            };

            match res {
                Ok(receipt) => {
                    self.wake.notify_one();
                    Ok(receipt)
                }
                Err(err) => Err(SurfaceError::new(err.code(), err.to_string())),
            }
        })
    }
}

fn map_skydive_key_to_android(key: &str) -> &str {
    let trimmed = key.trim();
    if trimmed.starts_with("KEYCODE_") || trimmed.chars().all(|c| c.is_ascii_digit()) {
        return trimmed;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "escape" | "esc" | "back" => "KEYCODE_BACK",
        "home" => "KEYCODE_HOME",
        "enter" | "return" => "KEYCODE_ENTER",
        "backspace" | "delete" | "del" => "KEYCODE_DEL",
        "tab" => "KEYCODE_TAB",
        "space" => "KEYCODE_SPACE",
        "up" | "arrowup" => "KEYCODE_DPAD_UP",
        "down" | "arrowdown" => "KEYCODE_DPAD_DOWN",
        "left" | "arrowleft" => "KEYCODE_DPAD_LEFT",
        "right" | "arrowright" => "KEYCODE_DPAD_RIGHT",
        "recents" | "app_switch" | "appswitch" => "KEYCODE_APP_SWITCH",
        "menu" => "KEYCODE_MENU",
        "power" => "KEYCODE_POWER",
        "volume_up" | "volumeup" => "KEYCODE_VOLUME_UP",
        "volume_down" | "volumedown" => "KEYCODE_VOLUME_DOWN",
        _ => trimmed,
    }
}

struct TaskExitSignal(watch::Sender<bool>);

impl Drop for TaskExitSignal {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

pub struct AndroidPhoneSource {
    surface_id: SurfaceId,
    domain: ControlDomain,
    label: String,
    read_only: bool,
    rx: watch::Receiver<Arc<TileState>>,
    wake: Arc<Notify>,
    retry_stream_now: Arc<AtomicBool>,
    active_session_cancel: Arc<Mutex<Option<CancellationToken>>>,
    active_resources: ActiveScrcpyResources,
    task_exited_rx: watch::Receiver<bool>,
    cancel: CancellationToken,
    controller: PhoneControlHandle,
}

impl AndroidPhoneSource {
    pub fn spawn(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        adapter: Arc<AndroidPhoneAdapter>,
        interval: Duration,
        read_only: bool,
    ) -> Result<Self, String> {
        Self::spawn_with_stream_backend(
            source_ref,
            label,
            rotation,
            adapter,
            resolve_fallback_poll_interval(interval),
            read_only,
            PhoneStreamConfig::from_env(),
            Arc::new(ScrcpyPhoneStreamBackend),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_stream_backend(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        adapter: Arc<AndroidPhoneAdapter>,
        interval: Duration,
        read_only: bool,
        stream_config: PhoneStreamConfig,
        stream_backend: Arc<dyn PhoneStreamBackend>,
    ) -> Result<Self, String> {
        let trimmed = source_ref.trim();
        let selector = if trimmed.eq_ignore_ascii_case("phone")
            || trimmed.eq_ignore_ascii_case("phone:auto")
        {
            PhoneSelector::Auto
        } else if let Some(serial) = super::plan::strip_prefix_ascii_ci(trimmed, "phone:") {
            let s = serial.trim();
            if s.is_empty() || s.eq_ignore_ascii_case("auto") {
                PhoneSelector::Auto
            } else {
                PhoneSelector::Exact(s.to_owned())
            }
        } else {
            return Err("expected phone:* source ref".to_owned());
        };

        let surface_id = SurfaceId::new(trimmed);
        let domain = match &selector {
            PhoneSelector::Auto => ControlDomain::new(format!("android:{trimmed}")),
            PhoneSelector::Exact(s) => ControlDomain::new(format!("android:{s}")),
        };
        let resolved_label = label.unwrap_or_else(|| "Phone".to_owned());
        let bound_serial = Arc::new(RwLock::new(match &selector {
            PhoneSelector::Exact(s) => Some(s.clone()),
            PhoneSelector::Auto => None,
        }));
        let (tx, rx) = watch::channel(Arc::new(TileState::Starting));
        let (task_exited_tx, task_exited_rx) = watch::channel(false);
        let wake = Arc::new(Notify::new());
        let retry_stream_now = Arc::new(AtomicBool::new(false));
        let active_session_cancel = Arc::new(Mutex::new(None));
        let active_resources = ActiveScrcpyResources::new();
        let cancel = CancellationToken::new();

        let controller = PhoneControlHandle {
            domain: domain.clone(),
            adapter: Arc::clone(&adapter),
            bound_serial: Arc::clone(&bound_serial),
            wake: Arc::clone(&wake),
        };

        let task_cancel = cancel.clone();
        let task_wake = Arc::clone(&wake);
        let task_retry_stream = Arc::clone(&retry_stream_now);
        let task_session_cancel = Arc::clone(&active_session_cancel);
        let task_resources = active_resources.clone();
        let task_surface = surface_id.clone();
        let task_domain = domain.clone();
        tokio::spawn(async move {
            let _exit_signal = TaskExitSignal(task_exited_tx);
            run_phone_capture_loop(
                adapter,
                selector,
                bound_serial,
                task_surface,
                task_domain,
                rotation,
                interval,
                stream_config,
                stream_backend,
                task_resources,
                tx,
                task_wake,
                task_retry_stream,
                task_session_cancel,
                task_cancel,
            )
            .await;
        });

        Ok(Self {
            surface_id,
            domain,
            label: resolved_label,
            read_only,
            rx,
            wake,
            retry_stream_now,
            active_session_cancel,
            active_resources,
            task_exited_rx,
            cancel,
            controller,
        })
    }
}

impl Drop for AndroidPhoneSource {
    fn drop(&mut self) {
        self.cancel.cancel();
        // F4: Synchronously tear down active `scrcpy-server` child and `adb forward --remove`
        // so direct Drop without `shutdown().await` (e.g. CLI handshake HTTP 400 early return)
        // still completes forward removal before process exit.
        let _ = self.active_resources.cleanup_sync();
    }
}

impl TileSource for AndroidPhoneSource {
    fn surface_id(&self) -> &SurfaceId {
        &self.surface_id
    }

    fn kind(&self) -> SurfaceKind {
        SurfaceKind::AndroidPhone
    }

    fn default_label(&self) -> String {
        self.label.clone()
    }

    fn default_role(&self) -> HitRole {
        if self.read_only {
            HitRole::ReadOnly
        } else {
            HitRole::Direct
        }
    }

    fn domain(&self) -> &ControlDomain {
        &self.domain
    }

    fn latest(&self) -> watch::Receiver<Arc<TileState>> {
        self.rx.clone()
    }

    fn request_refresh(&self, cause: RefreshCause) {
        if matches!(cause, RefreshCause::Reconnect | RefreshCause::StaleRecovery) {
            self.retry_stream_now.store(true, Ordering::Release);
            // F3: Interrupt any in-flight stream session immediately so explicit reconnect
            // tears down and re-establishes a fresh connection while keeping the locked serial.
            if let Some(tok) = self
                .active_session_cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                tok.cancel();
            }
        }
        self.wake.notify_one();
    }

    fn capture_native_png(
        &self,
        cancel: CancellationToken,
    ) -> SessionFuture<'_, Option<Vec<u8>>> {
        let adapter = Arc::clone(&self.controller.adapter);
        let serial = self
            .controller
            .bound_serial
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Box::pin(async move {
            let serial = serial?;
            match adapter.screenshot_png(&serial, cancel).await {
                Ok(shot) => Some(shot.png_bytes),
                Err(err) => {
                    tracing::debug!(
                        serial = %serial,
                        %err,
                        "native high-resolution Android screenshot unavailable; falling back to surface tile frame"
                    );
                    None
                }
            }
        })
    }

    fn shutdown(&self) -> SessionFuture<'_, ()> {
        self.cancel.cancel();
        let mut exited_rx = self.task_exited_rx.clone();
        let resources = self.active_resources.clone();
        Box::pin(async move {
            // F4: Wait for the capture task and its teardown to finish before returning from shutdown().
            let _ = tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, async {
                while !*exited_rx.borrow() {
                    if exited_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
            let _ = resources.cleanup_async().await;
        })
    }
}

impl ControlSurface for AndroidPhoneSource {
    fn control(&self) -> Option<&dyn SurfaceControl> {
        (!self.read_only).then_some(&self.controller as &dyn SurfaceControl)
    }
}

struct FramePublisher<'a> {
    surface_id: &'a SurfaceId,
    domain: &'a ControlDomain,
    rotation: SurfaceRotation,
    tx: &'a watch::Sender<Arc<TileState>>,
    seq: u64,
    incarnation: u64,
    geometry_rev: u64,
    last_dims: Option<(u32, u32)>,
    was_offline: bool,
    last_live: Option<Arc<TileFrame>>,
}

impl<'a> FramePublisher<'a> {
    fn new(
        surface_id: &'a SurfaceId,
        domain: &'a ControlDomain,
        rotation: SurfaceRotation,
        tx: &'a watch::Sender<Arc<TileState>>,
    ) -> Self {
        Self {
            surface_id,
            domain,
            rotation,
            tx,
            seq: 0,
            incarnation: 1,
            geometry_rev: 1,
            last_dims: None,
            was_offline: false,
            last_live: None,
        }
    }

    fn publish_live(&mut self, serial: &str, image: RgbaImage, touch_dims: (u32, u32)) {
        if self.was_offline {
            self.incarnation += 1;
            self.was_offline = false;
        }
        if self.last_dims.is_some_and(|prev| prev != touch_dims) {
            self.geometry_rev += 1;
        }
        self.last_dims = Some(touch_dims);
        self.seq += 1;
        let geom =
            SourceGeometry::full_screen(touch_dims.0, touch_dims.1).with_rotation(self.rotation);
        let frame = Arc::new(TileFrame {
            binding: TileBinding {
                surface: self.surface_id.clone(),
                domain: self.domain.clone(),
                incarnation: self.incarnation,
                geometry_rev: self.geometry_rev,
            },
            seq: self.seq,
            received_at: Instant::now(),
            image: Arc::new(image),
            geometry: Arc::new(geom),
            proof: ProviderObservation::AndroidPhone {
                serial: serial.to_owned(),
                seq: self.seq,
            },
        });
        self.last_live = Some(Arc::clone(&frame));
        let _ = self.tx.send(Arc::new(TileState::Live(frame)));
    }

    fn refresh_keepalive(&mut self) {
        let Some(prev) = self.last_live.as_ref() else {
            return;
        };
        let refreshed = Arc::new(TileFrame {
            binding: prev.binding.clone(),
            seq: prev.seq,
            received_at: Instant::now(),
            image: Arc::clone(&prev.image),
            geometry: Arc::clone(&prev.geometry),
            proof: prev.proof.clone(),
        });
        self.last_live = Some(Arc::clone(&refreshed));
        let _ = self.tx.send(Arc::new(TileState::Live(refreshed)));
    }

    fn publish_offline(&mut self, reason: String) {
        self.was_offline = true;
        let _ = self.tx.send(Arc::new(TileState::Offline {
            reason,
            since: Instant::now(),
        }));
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_phone_capture_loop(
    adapter: Arc<AndroidPhoneAdapter>,
    selector: PhoneSelector,
    bound_serial: Arc<RwLock<Option<String>>>,
    surface_id: SurfaceId,
    domain: ControlDomain,
    rotation: SurfaceRotation,
    interval: Duration,
    stream_config: PhoneStreamConfig,
    stream_backend: Arc<dyn PhoneStreamBackend>,
    active_resources: ActiveScrcpyResources,
    tx: watch::Sender<Arc<TileState>>,
    wake: Arc<Notify>,
    retry_stream_now: Arc<AtomicBool>,
    active_session_cancel: Arc<Mutex<Option<CancellationToken>>>,
    cancel: CancellationToken,
) {
    let mut publisher = FramePublisher::new(&surface_id, &domain, rotation, &tx);
    let mut active_serial: Option<String> = match &selector {
        PhoneSelector::Exact(s) => Some(s.clone()),
        PhoneSelector::Auto => None,
    };
    let mut cached_display_size: Option<(u32, u32)> = None;
    let mut need_display_refresh = true;
    let mut next_stream_retry: Option<Instant> = None;

    loop {
        if cancel.is_cancelled() {
            break;
        }

        // Resolve serial for `phone:auto` when unbound.
        if active_serial.is_none() {
            match adapter.discover_devices(cancel.clone()).await {
                Ok(devices) => {
                    if let Some(online) = devices.into_iter().find(|d| d.is_adb_online()) {
                        active_serial = Some(online.serial.clone());
                        *bound_serial.write().unwrap_or_else(|e| e.into_inner()) =
                            Some(online.serial);
                        need_display_refresh = true;
                    } else {
                        publisher.publish_offline(
                            "no online Android device found via ADB".to_owned(),
                        );
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = wake.notified() => {}
                            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        }
                        continue;
                    }
                }
                Err(err) => {
                    publisher.publish_offline(err.to_string());
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                    continue;
                }
            }
        }

        let Some(ref serial) = active_serial else {
            continue;
        };

        if retry_stream_now.swap(false, Ordering::AcqRel) {
            next_stream_retry = None;
            need_display_refresh = true;
        }

        let stream_due = stream_config.enabled
            && next_stream_retry.is_none_or(|deadline| Instant::now() >= deadline);

        if stream_due {
            // F5: Query active `wm size` on startup, reconnect, or offline recovery.
            // Never carry forward stale cached dimensions if the refresh fails.
            if need_display_refresh || cached_display_size.is_none() {
                cached_display_size = None;
                match adapter.query_display_size(serial, cancel.clone()).await {
                    Ok(sz) => {
                        cached_display_size = Some(sz);
                        need_display_refresh = false;
                    }
                    Err(err) if stream_config.max_size > 0 => {
                        // F5: Immediately revoke any stale Live binding BEFORE awaiting
                        // fallback `screencap` so old tokens cannot fire out-of-bounds
                        // inputs while PNG capture is in flight.
                        publisher.publish_offline(format!(
                            "display size refresh failed; awaiting fallback screenshot: {err}"
                        ));
                        if let Ok(shot) = adapter.screenshot_png(serial, cancel.clone()).await
                            && let Ok(img) = decode_image_bytes_to_rgba(&shot.png_bytes)
                        {
                            let dims = (shot.width, shot.height);
                            cached_display_size = Some(dims);
                            need_display_refresh = false;
                            publisher.publish_live(serial, img, dims);
                        }
                    }
                    Err(_) => {}
                }
            }

            if cancel.is_cancelled() {
                break;
            }

            if cached_display_size.is_some() || stream_config.max_size == 0 {
                let session_cancel = cancel.child_token();
                *active_session_cancel
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(session_cancel.clone());

                let (events_tx, mut events_rx) = mpsc::channel::<StreamSessionEvent>(8);
                let serial_for_consumer = serial.clone();
                let adapter_for_consumer = Arc::clone(&adapter);
                let cancel_for_consumer = session_cancel.clone();
                let scaled_stream = stream_config.max_size > 0;
                let mut current_display_size = cached_display_size;
                let mut last_queried_epoch = 0u64;

                let stream_fut = stream_backend.run_stream(
                    &adapter,
                    serial,
                    &stream_config,
                    active_resources.clone(),
                    &session_cancel,
                    events_tx,
                );
                let consume_fut = async {
                    while let Some(ev) = events_rx.recv().await {
                        match ev {
                            StreamSessionEvent::Frame {
                                image,
                                reconfig_epoch,
                            } => {
                                // F5: Re-query `wm size` whenever the encoder reconfigured
                                // mid-stream (new SessionMeta or CONFIG) before publishing
                                // the new frame so same-aspect Override changes bump geometry_rev.
                                if reconfig_epoch > last_queried_epoch {
                                    if !scaled_stream {
                                        current_display_size = None;
                                        last_queried_epoch = reconfig_epoch;
                                    } else {
                                        match adapter_for_consumer
                                            .query_display_size(
                                                &serial_for_consumer,
                                                cancel_for_consumer.clone(),
                                            )
                                            .await
                                        {
                                            Ok(sz) => {
                                                current_display_size = Some(sz);
                                                last_queried_epoch = reconfig_epoch;
                                            }
                                            Err(err) => {
                                                // F5: Immediately revoke the stale Live binding
                                                // BEFORE awaiting fallback `screencap` so old
                                                // tokens cannot fire out-of-bounds inputs while
                                                // PNG capture is in flight. Never advance
                                                // `last_queried_epoch` unless an accurate
                                                // observation succeeds.
                                                current_display_size = None;
                                                publisher.publish_offline(format!(
                                                    "display size refresh failed after stream reconfiguration: {err}"
                                                ));
                                                if let Ok(shot) = adapter_for_consumer
                                                    .screenshot_png(
                                                        &serial_for_consumer,
                                                        cancel_for_consumer.clone(),
                                                    )
                                                    .await
                                                    && let Ok(png_img) =
                                                        decode_image_bytes_to_rgba(&shot.png_bytes)
                                                {
                                                    let dims = (shot.width, shot.height);
                                                    current_display_size = Some(dims);
                                                    last_queried_epoch = reconfig_epoch;
                                                    publisher.publish_live(
                                                        &serial_for_consumer,
                                                        png_img,
                                                        dims,
                                                    );
                                                }
                                                continue;
                                            }
                                        }
                                    }
                                }
                                if scaled_stream && current_display_size.is_none() {
                                    continue;
                                }
                                let touch_dims = resolve_physical_touch_dims(
                                    current_display_size,
                                    image.dimensions(),
                                );
                                publisher.publish_live(&serial_for_consumer, image, touch_dims);
                            }
                            StreamSessionEvent::Keepalive => {
                                if !scaled_stream || current_display_size.is_some() {
                                    publisher.refresh_keepalive();
                                } else {
                                    // Still screen with unknown active dimensions after a failed
                                    // reconfig query: end this stream so the outer loop re-probes.
                                    cancel_for_consumer.cancel();
                                    break;
                                }
                            }
                        }
                    }
                    current_display_size
                };

                let (stream_res, updated_display_size) = tokio::join!(stream_fut, consume_fut);
                cached_display_size = updated_display_size;

                *active_session_cancel
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;

                if cancel.is_cancelled() {
                    break;
                }

                // F3: Explicit reconnect interrupted this session — immediately reconnect to
                // the SAME locked serial without falling into retry cooldown.
                if retry_stream_now.swap(false, Ordering::AcqRel) {
                    need_display_refresh = true;
                    next_stream_retry = None;
                    continue;
                }

                match stream_res {
                    Ok(stats) => {
                        tracing::debug!(
                            serial = %serial,
                            frames = stats.frames_decoded,
                            reason = %stats.end_reason,
                            "scrcpy H.264 stream ended; falling back to adb screencap polling"
                        );
                    }
                    Err(err) => {
                        tracing::debug!(
                            serial = %serial,
                            error = %err,
                            "scrcpy H.264 stream unavailable; falling back to adb screencap polling"
                        );
                    }
                }
                need_display_refresh = true;
                next_stream_retry = if stream_config.retry_cooldown.is_zero() {
                    None
                } else {
                    Some(Instant::now() + stream_config.retry_cooldown)
                };
            }
        }

        // Seamless fallback: `adb exec-out screencap -p` polling.
        match adapter.screenshot_png(serial, cancel.clone()).await {
            Ok(shot) => match decode_image_bytes_to_rgba(&shot.png_bytes) {
                Ok(img) => {
                    let dims = (shot.width, shot.height);
                    cached_display_size = Some(dims);
                    publisher.publish_live(serial, img, dims);
                }
                Err(err) => {
                    need_display_refresh = true;
                    publisher.publish_offline(format!("phone screenshot decode failed: {err}"));
                }
            },
            Err(err) => {
                // M1: Once `phone:auto` locks onto a concrete device serial, keep that
                // binding on disconnect and report Offline rather than silently swapping
                // to a different connected phone!
                need_display_refresh = true;
                publisher.publish_offline(err.to_string());
            }
        }

        if interval.is_zero() {
            if cancel.is_cancelled() {
                break;
            }
            tokio::task::yield_now().await;
        } else {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = wake.notified() => {}
                _ = tokio::time::sleep(interval) => {}
            }
        }
    }

    let _ = active_resources.cleanup_async().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU32;

    use cua_brain::skydive::{
        FrameSource, MonotonicClock, SurfaceDispatch, SurfaceInputRequest, SurfaceLayoutKind,
        SurfaceManageRequest, SurfaceRouteDecision, SurfaceToolController, TileId, TileStatus,
    };
    use cua_targets::{AdbCommandOutput, AdbExecutor, TargetError};
    use futures::future::BoxFuture;
    use image::Rgba;

    use crate::surfaces::{RegisteredSurface, SurfaceRouter, SurfaceRouterConfig};

    fn make_valid_png(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba(color));
        let mut bytes = Vec::new();
        let mut cur = std::io::Cursor::new(&mut bytes);
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cur, image::ImageFormat::Png)
            .expect("encode png");
        bytes
    }

    struct MockAdb {
        devices_stdout: Mutex<String>,
        wm_size_stdout: Mutex<String>,
        fail_next_wm_size: AtomicU32,
        png_by_serial: Mutex<std::collections::HashMap<String, Vec<u8>>>,
        screencap_started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        screencap_release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        recorded_taps: Mutex<Vec<(String, u32, u32)>>,
        recorded_swipes: Mutex<Vec<(String, u32, u32, u32, u32)>>,
        screencap_calls: AtomicU32,
        wm_size_calls: AtomicU32,
    }

    impl MockAdb {
        fn new(serial: &str, wm_size: &str, png: Option<Vec<u8>>) -> Self {
            let mut png_map = std::collections::HashMap::new();
            if let Some(bytes) = png {
                png_map.insert(serial.to_owned(), bytes);
            }
            Self {
                devices_stdout: Mutex::new(format!(
                    "List of devices attached\n{serial}\tdevice model:TestPhone\n"
                )),
                wm_size_stdout: Mutex::new(wm_size.to_owned()),
                fail_next_wm_size: AtomicU32::new(0),
                png_by_serial: Mutex::new(png_map),
                screencap_started: Mutex::new(None),
                screencap_release: Mutex::new(None),
                recorded_taps: Mutex::new(Vec::new()),
                recorded_swipes: Mutex::new(Vec::new()),
                screencap_calls: AtomicU32::new(0),
                wm_size_calls: AtomicU32::new(0),
            }
        }

        /// Installs a deterministic gate on the next `screencap` call: notifies `started_rx`
        /// as soon as `screencap` begins and blocks returning the PNG until `release_tx` fires.
        fn arm_screencap_gate(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            *self.screencap_started.lock().unwrap() = Some(started_tx);
            *self.screencap_release.lock().unwrap() = Some(release_rx);
            (started_rx, release_tx)
        }
    }

    impl AdbExecutor for MockAdb {
        fn run_adb<'a>(
            &'a self,
            args: &'a [String],
            _timeout: Duration,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<AdbCommandOutput, TargetError>> {
            let args_vec = args.to_vec();
            Box::pin(async move {
                if args_vec.first().map(String::as_str) == Some("devices") {
                    let stdout = self.devices_stdout.lock().unwrap().as_bytes().to_vec();
                    return Ok(AdbCommandOutput {
                        status_code: Some(0),
                        stdout,
                        stderr: String::new(),
                        stdout_exceeded_limit: false,
                    });
                }
                if args_vec.len() >= 5 && args_vec[2] == "shell" && args_vec[3] == "wm" {
                    self.wm_size_calls.fetch_add(1, Ordering::SeqCst);
                    if self
                        .fail_next_wm_size
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                            if v > 0 { Some(v - 1) } else { None }
                        })
                        .is_ok()
                    {
                        return Ok(AdbCommandOutput {
                            status_code: Some(1),
                            stdout: Vec::new(),
                            stderr: "injected wm size failure".to_owned(),
                            stdout_exceeded_limit: false,
                        });
                    }
                    let stdout = self.wm_size_stdout.lock().unwrap().as_bytes().to_vec();
                    return Ok(AdbCommandOutput {
                        status_code: Some(0),
                        stdout,
                        stderr: String::new(),
                        stdout_exceeded_limit: false,
                    });
                }
                if args_vec.len() >= 5 && args_vec[2] == "exec-out" && args_vec[3] == "screencap" {
                    self.screencap_calls.fetch_add(1, Ordering::SeqCst);
                    if let Some(tx) = self.screencap_started.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let gate_rx = self.screencap_release.lock().unwrap().take();
                    if let Some(rx) = gate_rx {
                        let _ = rx.await;
                    }
                    let serial = &args_vec[1];
                    if let Some(bytes) = self.png_by_serial.lock().unwrap().get(serial).cloned() {
                        return Ok(AdbCommandOutput {
                            status_code: Some(0),
                            stdout: bytes,
                            stderr: String::new(),
                            stdout_exceeded_limit: false,
                        });
                    }
                    return Ok(AdbCommandOutput {
                        status_code: Some(1),
                        stdout: Vec::new(),
                        stderr: format!("device '{serial}' offline"),
                        stdout_exceeded_limit: false,
                    });
                }
                if args_vec.len() >= 7
                    && args_vec[2] == "shell"
                    && args_vec[3] == "input"
                    && args_vec[4] == "tap"
                {
                    let serial = args_vec[1].clone();
                    let x = args_vec[5].parse::<u32>().expect("tap x");
                    let y = args_vec[6].parse::<u32>().expect("tap y");
                    self.recorded_taps.lock().unwrap().push((serial, x, y));
                    return Ok(AdbCommandOutput {
                        status_code: Some(0),
                        stdout: Vec::new(),
                        stderr: String::new(),
                        stdout_exceeded_limit: false,
                    });
                }
                if args_vec.len() >= 9
                    && args_vec[2] == "shell"
                    && args_vec[3] == "input"
                    && args_vec[4] == "swipe"
                {
                    let serial = args_vec[1].clone();
                    let x1 = args_vec[5].parse::<u32>().expect("x1");
                    let y1 = args_vec[6].parse::<u32>().expect("y1");
                    let x2 = args_vec[7].parse::<u32>().expect("x2");
                    let y2 = args_vec[8].parse::<u32>().expect("y2");
                    self.recorded_swipes
                        .lock()
                        .unwrap()
                        .push((serial, x1, y1, x2, y2));
                    return Ok(AdbCommandOutput {
                        status_code: Some(0),
                        stdout: Vec::new(),
                        stderr: String::new(),
                        stdout_exceeded_limit: false,
                    });
                }
                Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                })
            })
        }
    }

    struct ScaledStreamBackend {
        frame_dims: (u32, u32),
        cleaned_up: Arc<AtomicBool>,
    }

    impl PhoneStreamBackend for ScaledStreamBackend {
        fn run_stream<'a>(
            &'a self,
            _adapter: &'a AndroidPhoneAdapter,
            _serial: &'a str,
            _config: &'a PhoneStreamConfig,
            _resources: ActiveScrcpyResources,
            cancel: &'a CancellationToken,
            events_tx: mpsc::Sender<StreamSessionEvent>,
        ) -> SessionFuture<'a, Result<StreamSessionStats, String>> {
            Box::pin(async move {
                let img = RgbaImage::from_pixel(
                    self.frame_dims.0,
                    self.frame_dims.1,
                    Rgba([10, 200, 30, 255]),
                );
                let _ = events_tx
                    .send(StreamSessionEvent::Frame {
                        image: img,
                        reconfig_epoch: 0,
                    })
                    .await;
                cancel.cancelled().await;
                self.cleaned_up.store(true, Ordering::SeqCst);
                Ok(StreamSessionStats {
                    frames_decoded: 1,
                    first_frame_latency: Some(Duration::from_millis(10)),
                    elapsed: Duration::from_millis(20),
                    last_frame_dims: Some(self.frame_dims),
                    end_reason: "cancelled".to_owned(),
                })
            })
        }
    }

    struct FailingStreamBackend {
        attempts: AtomicU32,
    }

    impl PhoneStreamBackend for FailingStreamBackend {
        fn run_stream<'a>(
            &'a self,
            _adapter: &'a AndroidPhoneAdapter,
            _serial: &'a str,
            _config: &'a PhoneStreamConfig,
            _resources: ActiveScrcpyResources,
            _cancel: &'a CancellationToken,
            _events_tx: mpsc::Sender<StreamSessionEvent>,
        ) -> SessionFuture<'a, Result<StreamSessionStats, String>> {
            Box::pin(async move {
                self.attempts.fetch_add(1, Ordering::SeqCst);
                Err("simulated scrcpy-server unavailable".to_owned())
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scaled_324x720_stream_unprojects_center_click_to_1440x3200_physical_touch() {
        let mock_adb = Arc::new(MockAdb::new(
            "device-demo-01",
            "Physical size: 1440x3200\n",
            None,
        ));
        let adapter = Arc::new(AndroidPhoneAdapter::with_executor(
            Arc::clone(&mock_adb) as Arc<dyn AdbExecutor>,
        ));
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let backend = Arc::new(ScaledStreamBackend {
            frame_dims: (324, 720),
            cleaned_up: Arc::clone(&cleaned_up),
        });

        let source = Arc::new(
            AndroidPhoneSource::spawn_with_stream_backend(
                "phone:device-demo-01",
                Some("Demo Phone".to_owned()),
                SurfaceRotation::Deg0,
                adapter,
                Duration::from_millis(200),
                false,
                PhoneStreamConfig::default(),
                backend,
            )
            .expect("spawn phone source"),
        );

        let mut rx = source.latest();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(rx.borrow().as_ref(), TileState::Live(_)) {
                    break;
                }
                rx.changed().await.expect("watch open");
            }
        })
        .await
        .expect("timed out waiting for live stream frame");

        {
            let state = rx.borrow();
            let frame = state.latest_frame().expect("live frame");
            assert_eq!(frame.image.dimensions(), (324, 720));
            assert_eq!(frame.geometry.source_bounds.width, 1440);
            assert_eq!(frame.geometry.source_bounds.height, 3200);
        }

        let router_cancel = CancellationToken::new();
        let router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (1280, 720),
                layout: SurfaceLayoutKind::Single,
                main_tile: None,
                split_ratio: None,
                border_px: 0,
                header_px: 0,
                layout_script: None,
            },
            vec![RegisteredSurface {
                tile_id: TileId::new("p1"),
                label: "Demo Phone".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: Some(0),
                stale_after: Some(Duration::from_secs(8)),
                surface: Arc::clone(&source) as Arc<dyn ControlSurface>,
                rx: source.latest(),
            }],
            None,
            router_cancel,
        )
        .await
        .expect("build router");

        let scene = router.current_scene();
        let tile = scene.tile("p1").expect("tile p1");
        let center_x = (tile.content.x + tile.content.width / 2) as i32;
        let center_y = (tile.content.y + tile.content.height / 2) as i32;

        let click = cua_brain::skydive::protocol::parse_command(&serde_json::json!({
            "type": "click",
            "x": center_x,
            "y": center_y,
            "button": "left"
        }))
        .expect("parse click");
        let clock = MonotonicClock::new();
        let decision = router.route_command("cmd-center-tap", &click, (0, 0), &clock);
        assert!(
            matches!(decision, SurfaceRouteDecision::ExternalExecuted { .. }),
            "expected ExternalExecuted, got {decision:?}"
        );

        let taps = mock_adb.recorded_taps.lock().unwrap().clone();
        assert_eq!(taps.len(), 1, "expected exactly 1 adb tap");
        let (serial, tx, ty) = &taps[0];
        assert_eq!(serial, "device-demo-01");
        assert!(
            (*tx as i32 - 720).abs() <= 5 && (*ty as i32 - 1600).abs() <= 5,
            "center tap must unproject to physical (720, 1600), not scaled (162, 360); got ({tx}, {ty})"
        );
        assert_eq!(mock_adb.screencap_calls.load(Ordering::SeqCst), 0);

        // F4: `shutdown().await` MUST wait until stream teardown completes BEFORE returning.
        source.shutdown().await;
        assert!(
            cleaned_up.load(Ordering::SeqCst),
            "shutdown().await must complete teardown before returning"
        );
    }

    #[tokio::test]
    async fn stream_failure_falls_back_seamlessly_to_png_polling_and_preserves_m1_offline_lock() {
        let png = make_valid_png(1080, 2400, [40, 80, 160, 255]);
        let other_png = make_valid_png(720, 1280, [200, 30, 30, 255]);
        let mock_adb = Arc::new(MockAdb::new(
            "device-demo-01",
            "Physical size: 1440x3200\nOverride size: 1080x2400\n",
            Some(png),
        ));
        // Provide a healthy PNG for a second phone so any M1 bug that silently swaps serials
        // would produce a Live frame for `device-demo-02` instead of staying Offline!
        mock_adb
            .png_by_serial
            .lock()
            .unwrap()
            .insert("device-demo-02".to_owned(), other_png);
        let adapter = Arc::new(AndroidPhoneAdapter::with_executor(
            Arc::clone(&mock_adb) as Arc<dyn AdbExecutor>,
        ));
        let failing_backend = Arc::new(FailingStreamBackend {
            attempts: AtomicU32::new(0),
        });

        let source = AndroidPhoneSource::spawn_with_stream_backend(
            "phone:auto",
            Some("Auto Phone".to_owned()),
            SurfaceRotation::Deg0,
            adapter,
            Duration::ZERO, // verify 0ms poll interval works without hidden 16ms floor
            false,
            PhoneStreamConfig {
                retry_cooldown: Duration::from_secs(60),
                ..PhoneStreamConfig::default()
            },
            Arc::clone(&failing_backend) as Arc<dyn PhoneStreamBackend>,
        )
        .expect("spawn auto phone");

        let mut rx = source.latest();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(rx.borrow().as_ref(), TileState::Live(_)) {
                    break;
                }
                rx.changed().await.expect("watch open");
            }
        })
        .await
        .expect("must fall back to PNG polling and become Live");

        assert_eq!(failing_backend.attempts.load(Ordering::SeqCst), 1);
        assert!(mock_adb.screencap_calls.load(Ordering::SeqCst) >= 1);
        {
            let state = rx.borrow();
            let frame = state.latest_frame().expect("live png frame");
            assert_eq!(frame.geometry.source_bounds.width, 1080);
            assert_eq!(frame.geometry.source_bounds.height, 2400);
            assert!(matches!(
                &frame.proof,
                ProviderObservation::AndroidPhone { serial, .. } if serial == "device-demo-01"
            ));
        }

        // M1 contract: disconnect `device-demo-01` while `device-demo-02` is online and healthy;
        // `phone:auto` MUST stay Offline and NEVER switch to `device-demo-02` across multiple polls.
        *mock_adb.devices_stdout.lock().unwrap() =
            "List of devices attached\ndevice-demo-02\tdevice model:OtherPhone\n".to_owned();
        mock_adb
            .png_by_serial
            .lock()
            .unwrap()
            .remove("device-demo-01");
        source.request_refresh(RefreshCause::Inspect);

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if rx.borrow().status() == TileStatus::Offline {
                    break;
                }
                rx.changed().await.expect("watch open");
            }
        })
        .await
        .expect("locked phone:auto must report Offline on disconnect");

        // Wait several cycles to confirm it stays Offline and never swaps to healthy device-demo-02.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(rx.borrow().status(), TileStatus::Offline);

        source.shutdown().await;
    }

    /// F3 regression (controller/router layer): explicit `surface_manage(op="reconnect")`
    /// MUST interrupt an in-flight stream session immediately and re-establish a fresh
    /// connection locked to the SAME serial (M1 preserved).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f3_explicit_reconnect_interrupts_inflight_stream_and_keeps_locked_serial() {
        struct CountingStreamBackend {
            sessions_started: AtomicU32,
            serials_seen: Mutex<Vec<String>>,
        }

        impl PhoneStreamBackend for CountingStreamBackend {
            fn run_stream<'a>(
                &'a self,
                _adapter: &'a AndroidPhoneAdapter,
                serial: &'a str,
                _config: &'a PhoneStreamConfig,
                _resources: ActiveScrcpyResources,
                cancel: &'a CancellationToken,
                events_tx: mpsc::Sender<StreamSessionEvent>,
            ) -> SessionFuture<'a, Result<StreamSessionStats, String>> {
                let s = serial.to_owned();
                Box::pin(async move {
                    let n = self.sessions_started.fetch_add(1, Ordering::SeqCst) + 1;
                    self.serials_seen.lock().unwrap().push(s);
                    let color = if n == 1 {
                        [10, 200, 10, 255]
                    } else {
                        [20, 80, 240, 255]
                    };
                    let _ = events_tx
                        .send(StreamSessionEvent::Frame {
                            image: RgbaImage::from_pixel(324, 720, Rgba(color)),
                            reconfig_epoch: 0,
                        })
                        .await;
                    cancel.cancelled().await;
                    Ok(StreamSessionStats {
                        frames_decoded: 1,
                        first_frame_latency: Some(Duration::from_millis(5)),
                        elapsed: Duration::from_millis(10),
                        last_frame_dims: Some((324, 720)),
                        end_reason: "cancelled".to_owned(),
                    })
                })
            }
        }

        let mock_adb = Arc::new(MockAdb::new(
            "device-demo-01",
            "Physical size: 1440x3200\n",
            None,
        ));
        let adapter = Arc::new(AndroidPhoneAdapter::with_executor(
            Arc::clone(&mock_adb) as Arc<dyn AdbExecutor>,
        ));
        let backend = Arc::new(CountingStreamBackend {
            sessions_started: AtomicU32::new(0),
            serials_seen: Mutex::new(Vec::new()),
        });

        let source = Arc::new(
            AndroidPhoneSource::spawn_with_stream_backend(
                "phone:auto",
                Some("Demo Phone".to_owned()),
                SurfaceRotation::Deg0,
                adapter,
                Duration::from_millis(100),
                false,
                PhoneStreamConfig::default(),
                Arc::clone(&backend) as Arc<dyn PhoneStreamBackend>,
            )
            .expect("spawn"),
        );

        let mut rx = source.latest();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(rx.borrow().as_ref(), TileState::Live(_)) {
                rx.changed().await.expect("open");
            }
        })
        .await
        .expect("initial live frame");
        assert_eq!(backend.sessions_started.load(Ordering::SeqCst), 1);

        // Plug a second phone into ADB before triggering explicit reconnect; M1 must keep serial 1.
        *mock_adb.devices_stdout.lock().unwrap() =
            "List of devices attached\ndevice-demo-02\tdevice\ndevice-demo-01\tdevice\n".to_owned();

        let router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (1280, 720),
                layout: SurfaceLayoutKind::Single,
                main_tile: None,
                split_ratio: None,
                border_px: 0,
                header_px: 0,
                layout_script: None,
            },
            vec![RegisteredSurface {
                tile_id: TileId::new("p1"),
                label: "Demo Phone".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: Some(0),
                stale_after: Some(Duration::from_secs(8)),
                surface: Arc::clone(&source) as Arc<dyn ControlSurface>,
                rx: source.latest(),
            }],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("router");

        let list = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list");
        let rev = list["rev"].as_u64().expect("scene rev");

        let _ = router
            .manage(SurfaceManageRequest {
                op: "reconnect".to_owned(),
                tile: Some("p1".to_owned()),
                layout: None,
                region: None,
                rev: Some(rev),
                page: None,
            })
            .await
            .expect("reconnect");

        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.sessions_started.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("explicit reconnect must interrupt in-flight stream and start session #2");

        let seen = backend.serials_seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec!["device-demo-01".to_owned(), "device-demo-01".to_owned()],
            "reconnect must keep original locked serial"
        );
        router.shutdown().await;
    }

    /// F4 regression: dropping `SurfaceRouter` WITHOUT calling `router.shutdown().await`
    /// (mirroring CLI handshake HTTP 400 early return) MUST synchronously emit and complete
    /// `adb forward --remove` before `Drop` returns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f4_direct_drop_without_shutdown_completes_adb_forward_remove_synchronously() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let log_file = tmp.path().join("drop_remove.log");

        #[cfg(windows)]
        let fake_adb = {
            let p = tmp.path().join("fake_adb.cmd");
            std::fs::write(
                &p,
                format!("@echo off\r\necho %*>>\"{}\"\r\n", log_file.display()),
            )
            .expect("write cmd");
            p
        };
        #[cfg(not(windows))]
        let fake_adb = {
            use std::os::unix::fs::PermissionsExt as _;
            let p = tmp.path().join("fake_adb.sh");
            std::fs::write(
                &p,
                format!("#!/bin/sh\necho \"$@\" >> \"{}\"\n", log_file.display()),
            )
            .expect("write sh");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            p
        };

        struct PortRegisteringBackend {
            adb_path: PathBuf,
            port: u16,
        }

        impl PhoneStreamBackend for PortRegisteringBackend {
            fn run_stream<'a>(
                &'a self,
                _adapter: &'a AndroidPhoneAdapter,
                serial: &'a str,
                _config: &'a PhoneStreamConfig,
                resources: ActiveScrcpyResources,
                cancel: &'a CancellationToken,
                events_tx: mpsc::Sender<StreamSessionEvent>,
            ) -> SessionFuture<'a, Result<StreamSessionStats, String>> {
                let adb = self.adb_path.clone();
                let s = serial.to_owned();
                let port = self.port;
                Box::pin(async move {
                    resources.register_port(adb, s, port);
                    let _ = events_tx
                        .send(StreamSessionEvent::Frame {
                            image: RgbaImage::from_pixel(324, 720, Rgba([50, 50, 200, 255])),
                            reconfig_epoch: 0,
                        })
                        .await;
                    cancel.cancelled().await;
                    let _ = resources.cleanup_async().await;
                    Ok(StreamSessionStats {
                        frames_decoded: 1,
                        first_frame_latency: Some(Duration::from_millis(5)),
                        elapsed: Duration::from_millis(10),
                        last_frame_dims: Some((324, 720)),
                        end_reason: "cancelled".to_owned(),
                    })
                })
            }
        }

        let mock_adb = Arc::new(MockAdb::new(
            "device-demo-01",
            "Physical size: 1440x3200\n",
            None,
        ));
        let adapter = Arc::new(AndroidPhoneAdapter::with_executor(
            Arc::clone(&mock_adb) as Arc<dyn AdbExecutor>,
        ));
        let backend = Arc::new(PortRegisteringBackend {
            adb_path: fake_adb,
            port: 55123,
        });

        let source = Arc::new(
            AndroidPhoneSource::spawn_with_stream_backend(
                "phone:device-demo-01",
                Some("Demo Phone".to_owned()),
                SurfaceRotation::Deg0,
                adapter,
                Duration::from_millis(100),
                false,
                PhoneStreamConfig::default(),
                backend,
            )
            .expect("spawn"),
        );

        let mut rx = source.latest();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(rx.borrow().as_ref(), TileState::Live(_)) {
                rx.changed().await.expect("open");
            }
        })
        .await
        .expect("live frame");
        drop(rx);

        let router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (1280, 720),
                layout: SurfaceLayoutKind::Single,
                main_tile: None,
                split_ratio: None,
                border_px: 0,
                header_px: 0,
                layout_script: None,
            },
            vec![RegisteredSurface {
                tile_id: TileId::new("p1"),
                label: "Demo Phone".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: Some(0),
                stale_after: Some(Duration::from_secs(8)),
                surface: source as Arc<dyn ControlSurface>,
                rx: watch::channel(Arc::new(TileState::Starting)).1,
            }],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("router");

        // Drop router directly WITHOUT calling `router.shutdown().await` (same as CLI 400 early exit).
        drop(router);

        // Immediately after drop returns — zero sleep — `adb forward --remove` must already be on disk!
        let logged = std::fs::read_to_string(&log_file)
            .expect("direct Drop without shutdown must have already executed forward --remove");
        assert!(
            logged.contains("-s device-demo-01 forward --remove tcp:55123"),
            "expected immediate forward --remove on direct Drop, got: {logged:?}"
        );
    }

    /// F5 regression: mid-stream same-aspect Override size change (1440x3200 -> 1080x2400)
    /// AND rotation (1080x2400 -> 2400x1080) MUST re-query `wm size`, increment `geometry_rev`,
    /// invalidate stale tokens, and map norm1000 (900, 900) to (971, 2159) — never out-of-bounds
    /// (1295, 2879)!
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f5_mid_stream_override_size_change_and_rotation_bump_geometry_rev_and_reproject_coords()
    {
        struct ReconfigStreamBackend {
            rx_cmd: Mutex<Option<mpsc::Receiver<(u32, u32, u64)>>>,
        }

        impl PhoneStreamBackend for ReconfigStreamBackend {
            fn run_stream<'a>(
                &'a self,
                _adapter: &'a AndroidPhoneAdapter,
                _serial: &'a str,
                _config: &'a PhoneStreamConfig,
                _resources: ActiveScrcpyResources,
                cancel: &'a CancellationToken,
                events_tx: mpsc::Sender<StreamSessionEvent>,
            ) -> SessionFuture<'a, Result<StreamSessionStats, String>> {
                let mut rx = self.rx_cmd.lock().unwrap().take().expect("rx_cmd");
                Box::pin(async move {
                    let mut count = 0u64;
                    loop {
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            item = rx.recv() => {
                                let Some((w, h, epoch)) = item else { break; };
                                count += 1;
                                let _ = events_tx
                                    .send(StreamSessionEvent::Frame {
                                        image: RgbaImage::from_pixel(w, h, Rgba([60, 120, 200, 255])),
                                        reconfig_epoch: epoch,
                                    })
                                    .await;
                            }
                        }
                    }
                    Ok(StreamSessionStats {
                        frames_decoded: count,
                        first_frame_latency: Some(Duration::from_millis(5)),
                        elapsed: Duration::from_millis(50),
                        last_frame_dims: Some((324, 720)),
                        end_reason: "cancelled".to_owned(),
                    })
                })
            }
        }

        let mock_adb = Arc::new(MockAdb::new(
            "device-demo-01",
            "Physical size: 1440x3200\n",
            None,
        ));
        let adapter = Arc::new(AndroidPhoneAdapter::with_executor(
            Arc::clone(&mock_adb) as Arc<dyn AdbExecutor>,
        ));
        let (cmd_tx, cmd_rx) = mpsc::channel::<(u32, u32, u64)>(8);
        let backend = Arc::new(ReconfigStreamBackend {
            rx_cmd: Mutex::new(Some(cmd_rx)),
        });

        let source = Arc::new(
            AndroidPhoneSource::spawn_with_stream_backend(
                "phone:device-demo-01",
                Some("Demo Phone".to_owned()),
                SurfaceRotation::Deg0,
                adapter,
                Duration::from_millis(100),
                false,
                PhoneStreamConfig::default(),
                backend,
            )
            .expect("spawn"),
        );

        let router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (1280, 720),
                layout: SurfaceLayoutKind::Single,
                main_tile: None,
                split_ratio: None,
                border_px: 0,
                header_px: 0,
                layout_script: None,
            },
            vec![RegisteredSurface {
                tile_id: TileId::new("p1"),
                label: "Demo Phone".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: Some(0),
                stale_after: Some(Duration::from_secs(8)),
                surface: Arc::clone(&source) as Arc<dyn ControlSurface>,
                rx: source.latest(),
            }],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("router");

        // Phase 1: 1440x3200 physical, 5 frames under epoch 0 -> must query `wm size` ONLY once!
        for _ in 0..5 {
            cmd_tx.send((324, 720, 0)).await.expect("send epoch 0 frame");
        }
        let mut rx = source.latest();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(f) = rx.borrow().latest_frame()
                    && f.seq == 5
                {
                    break;
                }
                rx.changed().await.expect("open");
            }
        })
        .await
        .expect("5 frames in epoch 0");
        assert_eq!(
            mock_adb.wm_size_calls.load(Ordering::SeqCst),
            1,
            "steady frames within one reconfig_epoch must NOT spam `wm size`"
        );

        let _ = router.capture_baseline(1280, 720).await.expect("base 1");
        let list1 = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list 1");
        let token1 = list1["tiles"][0]["token"].as_str().expect("token1").to_owned();
        let rev1 = list1["rev"].as_u64().expect("rev1");
        let geom1 = router.current_scene().tile("p1").unwrap().transform.source.roi;
        assert_eq!((geom1.width, geom1.height), (1440, 3200));

        // Phase 2a: Device switches to same-aspect Override size 1080x2400 mid-stream (epoch 1),
        // AND the FIRST `wm size` query fails (exit 1, no PNG available).
        // MUST NOT publish under stale 1440x3200 coords or accept old token1 -> must go Offline!
        *mock_adb.wm_size_stdout.lock().unwrap() =
            "Physical size: 1440x3200\nOverride size: 1080x2400\n".to_owned();
        mock_adb.fail_next_wm_size.store(1, Ordering::SeqCst);
        cmd_tx.send((324, 720, 1)).await.expect("send epoch 1 frame 1 (wm fails)");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(rx.borrow().as_ref(), TileState::Offline { .. }) {
                rx.changed().await.expect("open");
            }
        })
        .await
        .expect("failed wm size on reconfig with no PNG must drop to Offline");

        let _ = router.capture_baseline(1280, 720).await.expect("base offline");
        let rejected_while_uncertain = router
            .input(SurfaceInputRequest {
                tile: "p1".to_owned(),
                token: token1.clone(),
                op: "tap".to_owned(),
                x: Some(900.0),
                y: Some(900.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await;
        assert!(
            rejected_while_uncertain.is_err(),
            "stale token1 MUST be rejected while reconfig display size is unknown"
        );
        assert!(
            mock_adb.recorded_taps.lock().unwrap().is_empty(),
            "no out-of-bounds tap (1295,2879) may be sent when wm size failed"
        );

        // Phase 2b: Next 5 frames in the SAME epoch 1 arrive after `wm size` recovers.
        // Because `last_queried_epoch` was NOT advanced on failure, frame 1 re-queries `wm size`
        // once, updates to 1080x2400, bumps geometry_rev, and the remaining 4 frames do ZERO adb!
        for _ in 0..5 {
            cmd_tx.send((324, 720, 1)).await.expect("send epoch 1 recovery frame");
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(f) = rx.borrow().latest_frame()
                    && f.seq == 10
                {
                    break;
                }
                rx.changed().await.expect("open");
            }
        })
        .await
        .expect("5 recovered frames in epoch 1");
        assert_eq!(
            mock_adb.wm_size_calls.load(Ordering::SeqCst),
            3,
            "expected startup(1) + failed reconfig(1) + recovered reconfig(1) = 3 queries total"
        );

        let _ = router.capture_baseline(1280, 720).await.expect("base 2");
        let list2 = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list 2");
        let token2 = list2["tiles"][0]["token"].as_str().expect("token2").to_owned();
        let rev2 = list2["rev"].as_u64().expect("rev2");
        let tile2 = router.current_scene().tile("p1").unwrap().clone();
        assert_eq!(
            (tile2.transform.source.roi.width, tile2.transform.source.roi.height),
            (1080, 2400),
            "Override size change must update SourceGeometry to 1080x2400"
        );
        assert!(tile2.binding.geometry_rev >= 2, "geometry_rev must increment");
        assert!(rev2 > rev1, "scene rev must increment on Override size change");
        assert_ne!(token1, token2, "token must rotate on Override size change");

        // Stale token1 MUST still be rejected after recovery.
        let stale_res = router
            .input(SurfaceInputRequest {
                tile: "p1".to_owned(),
                token: token1,
                op: "tap".to_owned(),
                x: Some(900.0),
                y: Some(900.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await;
        assert!(
            stale_res.is_err(),
            "old token from 1440x3200 must be rejected after Override change to 1080x2400"
        );

        // Fresh token2 norm1000 (900, 900) MUST map to (971, 2159) inside 1080x2400 (NOT 1295, 2879!).
        let _ = router
            .input(SurfaceInputRequest {
                tile: "p1".to_owned(),
                token: token2,
                op: "tap".to_owned(),
                x: Some(900.0),
                y: Some(900.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("tap with fresh token2");
        // `tap` grants keyboard focus which bumps scene_rev; refresh token before swipe.
        let list2b = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list 2b");
        let token2b = list2b["tiles"][0]["token"].as_str().expect("token2b").to_owned();
        let _ = router
            .input(SurfaceInputRequest {
                tile: "p1".to_owned(),
                token: token2b,
                op: "swipe".to_owned(),
                x: Some(900.0),
                y: Some(900.0),
                x2: Some(100.0),
                y2: Some(100.0),
                value: None,
                scale: None,
                duration_ms: Some(300),
            })
            .await
            .expect("swipe with fresh token2b");

        let taps = mock_adb.recorded_taps.lock().unwrap().clone();
        assert_eq!(taps.len(), 1);
        assert_eq!(
            (taps[0].1, taps[0].2),
            (971, 2159),
            "norm1000 (900,900) on Override 1080x2400 must hit (971,2159), got {:?}",
            taps[0]
        );
        let swipes = mock_adb.recorded_swipes.lock().unwrap().clone();
        assert_eq!(swipes.len(), 1);
        assert_eq!(
            (swipes[0].1, swipes[0].2),
            (971, 2159),
            "swipe start on Override 1080x2400 must start at (971,2159), got {:?}",
            swipes[0]
        );

        // Phase 3: Rotate to landscape (720x324) under Override 1080x2400 -> 2400x1080.
        let prev_geom_rev = tile2.binding.geometry_rev;
        cmd_tx.send((720, 324, 2)).await.expect("send landscape");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(f) = rx.borrow().latest_frame()
                    && f.seq == 11
                {
                    break;
                }
                rx.changed().await.expect("open");
            }
        })
        .await
        .expect("frame 11");
        let _ = router.capture_baseline(1280, 720).await.expect("base 3");
        let tile3 = router.current_scene().tile("p1").unwrap().clone();
        assert_eq!(
            (tile3.transform.source.roi.width, tile3.transform.source.roi.height),
            (2400, 1080)
        );
        assert_eq!(tile3.binding.geometry_rev, prev_geom_rev + 1);

        // Verify `wm size` was NOT spammed per-frame (startup 1 + failed 1 + recovered 1 + rotate 1 = 4).
        assert_eq!(mock_adb.wm_size_calls.load(Ordering::SeqCst), 4);

        router.shutdown().await;
    }

    /// F5 reconnect-failure regression: on explicit `manage(op="reconnect")`, if `wm size` fails
    /// once after an Override size change (1440x3200 -> 1080x2400), the loop MUST NOT reuse the
    /// stale cached 1440x3200 dimensions; it falls back to the accurate 1080x2400 PNG observation
    /// (updating geometry_rev, rejecting old tokens, and projecting taps to (971,2159)).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f5_reconnect_wm_size_failure_never_reuses_stale_dims() {
        struct MultiSessionBackend {
            sessions: AtomicU32,
        }

        impl PhoneStreamBackend for MultiSessionBackend {
            fn run_stream<'a>(
                &'a self,
                _adapter: &'a AndroidPhoneAdapter,
                _serial: &'a str,
                _config: &'a PhoneStreamConfig,
                _resources: ActiveScrcpyResources,
                cancel: &'a CancellationToken,
                events_tx: mpsc::Sender<StreamSessionEvent>,
            ) -> SessionFuture<'a, Result<StreamSessionStats, String>> {
                self.sessions.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    let _ = events_tx
                        .send(StreamSessionEvent::Frame {
                            image: RgbaImage::from_pixel(324, 720, Rgba([40, 160, 220, 255])),
                            reconfig_epoch: 0,
                        })
                        .await;
                    cancel.cancelled().await;
                    Ok(StreamSessionStats {
                        frames_decoded: 1,
                        first_frame_latency: Some(Duration::from_millis(5)),
                        elapsed: Duration::from_millis(20),
                        last_frame_dims: Some((324, 720)),
                        end_reason: "cancelled".to_owned(),
                    })
                })
            }
        }

        let mock_adb = Arc::new(MockAdb::new(
            "device-demo-01",
            "Physical size: 1440x3200\n",
            Some(make_valid_png(1080, 2400, [20, 200, 100, 255])),
        ));
        let adapter = Arc::new(AndroidPhoneAdapter::with_executor(
            Arc::clone(&mock_adb) as Arc<dyn AdbExecutor>,
        ));
        let backend = Arc::new(MultiSessionBackend {
            sessions: AtomicU32::new(0),
        });

        let source = Arc::new(
            AndroidPhoneSource::spawn_with_stream_backend(
                "phone:device-demo-01",
                Some("Demo Phone".to_owned()),
                SurfaceRotation::Deg0,
                adapter,
                Duration::from_millis(60),
                false,
                PhoneStreamConfig::default(),
                Arc::clone(&backend) as Arc<dyn PhoneStreamBackend>,
            )
            .expect("spawn"),
        );

        let mut rx = source.latest();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(rx.borrow().as_ref(), TileState::Live(_)) {
                rx.changed().await.expect("open");
            }
        })
        .await
        .expect("initial live frame");

        let router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (1280, 720),
                layout: SurfaceLayoutKind::Single,
                main_tile: None,
                split_ratio: None,
                border_px: 0,
                header_px: 0,
                layout_script: None,
            },
            vec![RegisteredSurface {
                tile_id: TileId::new("p1"),
                label: "Demo Phone".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: Some(0),
                stale_after: Some(Duration::from_secs(8)),
                surface: Arc::clone(&source) as Arc<dyn ControlSurface>,
                rx: source.latest(),
            }],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("router");

        let _ = router.capture_baseline(1280, 720).await.expect("base 1");
        let list1 = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list 1");
        let token1 = list1["tiles"][0]["token"].as_str().expect("token1").to_owned();
        let rev1 = list1["rev"].as_u64().expect("rev1");
        assert_eq!(
            (
                router.current_scene().tile("p1").unwrap().transform.source.roi.width,
                router.current_scene().tile("p1").unwrap().transform.source.roi.height,
            ),
            (1440, 3200)
        );

        // Switch Override to 1080x2400 AND inject a single `wm size` failure right before reconnect.
        // Hold the fallback 1080x2400 PNG open to prove the stale Live binding is revoked BEFORE
        // PNG returns (closing the in-flight PNG window where old tokens previously fired 1295,2879).
        *mock_adb.wm_size_stdout.lock().unwrap() =
            "Physical size: 1440x3200\nOverride size: 1080x2400\n".to_owned();
        mock_adb.fail_next_wm_size.store(1, Ordering::SeqCst);
        let (png_started_rx, png_release_tx) = mock_adb.arm_screencap_gate();

        let _ = router
            .manage(SurfaceManageRequest {
                op: "reconnect".to_owned(),
                tile: Some("p1".to_owned()),
                layout: None,
                region: None,
                rev: Some(rev1),
                page: None,
            })
            .await
            .expect("reconnect");

        // Wait until `screencap` has genuinely started and is still in flight (`pngbegan=true, pngdone=false`).
        tokio::time::timeout(Duration::from_secs(2), png_started_rx)
            .await
            .expect("fallback screencap must start after wm size failure")
            .expect("started signal");

        // Recompose scene while PNG is in flight and attempt to submit old token1.
        let _ = router
            .capture_baseline(1280, 720)
            .await
            .expect("base during inflight png");
        let inflight_err = router
            .input(SurfaceInputRequest {
                tile: "p1".to_owned(),
                token: token1.clone(),
                op: "tap".to_owned(),
                x: Some(900.0),
                y: Some(900.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await;
        assert!(
            inflight_err.is_err(),
            "stale token1 MUST be rejected while reconnect fallback PNG is in flight"
        );
        assert!(
            mock_adb.recorded_taps.lock().unwrap().is_empty(),
            "independent adb sink must record 0 taps during inflight reconnect PNG window"
        );

        // Release the accurate 1080x2400 PNG and verify full recovery.
        let _ = png_release_tx.send(());

        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.sessions.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("session #2 must start using accurate PNG dims rather than stale cache");

        let _ = router.capture_baseline(1280, 720).await.expect("base 2");
        let tile2 = router.current_scene().tile("p1").unwrap().clone();
        assert_eq!(
            (tile2.transform.source.roi.width, tile2.transform.source.roi.height),
            (1080, 2400),
            "reconnect with failed wm size must fall back to accurate 1080x2400 PNG, never stale 1440x3200"
        );
        assert!(tile2.binding.geometry_rev >= 2);

        // Old token1 from 1440x3200 MUST still be rejected after recovery.
        let stale_err = router
            .input(SurfaceInputRequest {
                tile: "p1".to_owned(),
                token: token1,
                op: "tap".to_owned(),
                x: Some(900.0),
                y: Some(900.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await;
        assert!(stale_err.is_err(), "stale token1 must be rejected after reconnect");

        let list2 = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list 2");
        let token2 = list2["tiles"][0]["token"].as_str().expect("token2").to_owned();
        let _ = router
            .input(SurfaceInputRequest {
                tile: "p1".to_owned(),
                token: token2,
                op: "tap".to_owned(),
                x: Some(900.0),
                y: Some(900.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("fresh token2 tap");
        let taps = mock_adb.recorded_taps.lock().unwrap().clone();
        assert_eq!(taps.len(), 1);
        assert_eq!((taps[0].1, taps[0].2), (971, 2159));

        router.shutdown().await;
    }

    /// F5 mid-stream slow-PNG window regression: on same-aspect Override change (1440x3200 ->
    /// 1080x2400) where `wm size` fails once and fallback `screencap` is still in flight
    /// (`pngbegan=true, pngdone=false`), the stale 1440x3200 Live binding MUST ALREADY be
    /// revoked BEFORE PNG returns: recomposing and submitting the old token during the in-flight
    /// PNG window must be rejected with 0 adb taps; once PNG finishes, `geometry_rev` increments,
    /// the old token stays rejected, and a fresh token hits `(971, 2159)`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f5_mid_stream_reconfig_wm_size_failure_revokes_live_before_slow_png_returns() {
        struct ControlledReconfigBackend {
            rx_cmd: Mutex<Option<mpsc::Receiver<(u32, u32, u64)>>>,
        }

        impl PhoneStreamBackend for ControlledReconfigBackend {
            fn run_stream<'a>(
                &'a self,
                _adapter: &'a AndroidPhoneAdapter,
                _serial: &'a str,
                _config: &'a PhoneStreamConfig,
                _resources: ActiveScrcpyResources,
                cancel: &'a CancellationToken,
                events_tx: mpsc::Sender<StreamSessionEvent>,
            ) -> SessionFuture<'a, Result<StreamSessionStats, String>> {
                let mut rx = self.rx_cmd.lock().unwrap().take().expect("rx_cmd");
                Box::pin(async move {
                    let mut count = 0u64;
                    loop {
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            item = rx.recv() => {
                                let Some((w, h, epoch)) = item else { break; };
                                count += 1;
                                let _ = events_tx
                                    .send(StreamSessionEvent::Frame {
                                        image: RgbaImage::from_pixel(w, h, Rgba([80, 120, 210, 255])),
                                        reconfig_epoch: epoch,
                                    })
                                    .await;
                            }
                        }
                    }
                    Ok(StreamSessionStats {
                        frames_decoded: count,
                        first_frame_latency: Some(Duration::from_millis(5)),
                        elapsed: Duration::from_millis(50),
                        last_frame_dims: Some((324, 720)),
                        end_reason: "cancelled".to_owned(),
                    })
                })
            }
        }

        let mock_adb = Arc::new(MockAdb::new(
            "device-demo-01",
            "Physical size: 1440x3200\n",
            Some(make_valid_png(1080, 2400, [30, 190, 90, 255])),
        ));
        let adapter = Arc::new(AndroidPhoneAdapter::with_executor(
            Arc::clone(&mock_adb) as Arc<dyn AdbExecutor>,
        ));
        let (cmd_tx, cmd_rx) = mpsc::channel::<(u32, u32, u64)>(8);
        let backend = Arc::new(ControlledReconfigBackend {
            rx_cmd: Mutex::new(Some(cmd_rx)),
        });

        let source = Arc::new(
            AndroidPhoneSource::spawn_with_stream_backend(
                "phone:device-demo-01",
                Some("Demo Phone".to_owned()),
                SurfaceRotation::Deg0,
                adapter,
                Duration::from_millis(80),
                false,
                PhoneStreamConfig::default(),
                backend,
            )
            .expect("spawn"),
        );

        let router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (1280, 720),
                layout: SurfaceLayoutKind::Single,
                main_tile: None,
                split_ratio: None,
                border_px: 0,
                header_px: 0,
                layout_script: None,
            },
            vec![RegisteredSurface {
                tile_id: TileId::new("p1"),
                label: "Demo Phone".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: Some(0),
                stale_after: Some(Duration::from_secs(8)),
                surface: Arc::clone(&source) as Arc<dyn ControlSurface>,
                rx: source.latest(),
            }],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("router");

        // Initial 1440x3200 Live frame; save token1 without tapping first.
        cmd_tx.send((324, 720, 0)).await.expect("frame 1");
        let mut rx = source.latest();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(rx.borrow().as_ref(), TileState::Live(_)) {
                rx.changed().await.expect("open");
            }
        })
        .await
        .expect("initial live");

        let _ = router.capture_baseline(1280, 720).await.expect("base 1");
        let list1 = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list 1");
        let token1 = list1["tiles"][0]["token"].as_str().expect("token1").to_owned();

        // Trigger mid-stream Override change (1080x2400) with a failed `wm size` and gated slow PNG.
        *mock_adb.wm_size_stdout.lock().unwrap() =
            "Physical size: 1440x3200\nOverride size: 1080x2400\n".to_owned();
        mock_adb.fail_next_wm_size.store(1, Ordering::SeqCst);
        let (png_started_rx, png_release_tx) = mock_adb.arm_screencap_gate();

        cmd_tx.send((324, 720, 1)).await.expect("reconfig frame");

        // Wait until `screencap` has genuinely started and is blocked mid-flight.
        tokio::time::timeout(Duration::from_secs(2), png_started_rx)
            .await
            .expect("fallback screencap must start after mid-stream wm size failure")
            .expect("started signal");

        // Recompose scene while PNG is still in flight and attempt to tap with stale token1.
        let _ = router
            .capture_baseline(1280, 720)
            .await
            .expect("base while png in flight");
        assert!(
            matches!(rx.borrow().as_ref(), TileState::Offline { .. }),
            "tile state must already be Offline while fallback PNG is in flight"
        );
        let inflight_err = router
            .input(SurfaceInputRequest {
                tile: "p1".to_owned(),
                token: token1.clone(),
                op: "tap".to_owned(),
                x: Some(900.0),
                y: Some(900.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await;
        assert!(
            inflight_err.is_err(),
            "stale token1 MUST be rejected while mid-stream fallback PNG is in flight"
        );
        assert!(
            mock_adb.recorded_taps.lock().unwrap().is_empty(),
            "independent adb sink must record 0 out-of-bounds taps during inflight PNG window"
        );

        // Release the accurate 1080x2400 PNG and verify recovery.
        let _ = png_release_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(rx.borrow().as_ref(), TileState::Live(_)) {
                rx.changed().await.expect("open");
            }
        })
        .await
        .expect("live frame after fallback PNG completes");

        let _ = router.capture_baseline(1280, 720).await.expect("base 2");
        let tile2 = router.current_scene().tile("p1").unwrap().clone();
        assert_eq!(
            (tile2.transform.source.roi.width, tile2.transform.source.roi.height),
            (1080, 2400)
        );
        assert!(tile2.binding.geometry_rev >= 2);

        // Old token1 MUST remain rejected after recovery.
        assert!(
            router
                .input(SurfaceInputRequest {
                    tile: "p1".to_owned(),
                    token: token1,
                    op: "tap".to_owned(),
                    x: Some(900.0),
                    y: Some(900.0),
                    x2: None,
                    y2: None,
                    value: None,
                    scale: None,
                    duration_ms: None,
                })
                .await
                .is_err()
        );

        // Fresh token2 MUST project (900,900) to (971,2159).
        let list2 = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list 2");
        let token2 = list2["tiles"][0]["token"].as_str().expect("token2").to_owned();
        let _ = router
            .input(SurfaceInputRequest {
                tile: "p1".to_owned(),
                token: token2,
                op: "tap".to_owned(),
                x: Some(900.0),
                y: Some(900.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("fresh token2 tap");

        let taps = mock_adb.recorded_taps.lock().unwrap().clone();
        assert_eq!(taps.len(), 1);
        assert_eq!((taps[0].1, taps[0].2), (971, 2159));

        router.shutdown().await;
    }
}
