//! Android phone surface adapter directly reusing [`cua_targets::AndroidPhoneAdapter`]
//! (`screenshot_png`, `tap`, `swipe`, `input_text`, `keyevent`) with an independent
//! async refresh task and `tokio::sync::watch` frame slot so slow ADB calls or USB
//! disconnects never block other mosaic tiles.

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use cua_brain::skydive::{
    ControlDomain, HitRole, SessionFuture, SourceGeometry, SurfaceId, SurfaceKind, SurfaceRotation,
    TileBinding,
};
use cua_targets::AndroidPhoneAdapter;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::{
    ControlSurface, EffectReceipt, ProviderObservation, RefreshCause, SurfaceAction,
    SurfaceControl, SurfaceError, TileFrame, TileSource, TileState, decode_image_bytes_to_rgba,
};

pub const DEFAULT_PHONE_POLL_INTERVAL_MS: u64 = 450;

enum PhoneSelector {
    Auto,
    Exact(String),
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
                        .swipe(&serial, sx as u32, sy as u32, ex as u32, ey as u32, 260, cancel)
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

pub struct AndroidPhoneSource {
    surface_id: SurfaceId,
    domain: ControlDomain,
    label: String,
    read_only: bool,
    rx: watch::Receiver<Arc<TileState>>,
    wake: Arc<Notify>,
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
        let wake = Arc::new(Notify::new());
        let cancel = CancellationToken::new();

        let controller = PhoneControlHandle {
            domain: domain.clone(),
            adapter: Arc::clone(&adapter),
            bound_serial: Arc::clone(&bound_serial),
            wake: Arc::clone(&wake),
        };

        let task_cancel = cancel.clone();
        let task_wake = Arc::clone(&wake);
        let task_surface = surface_id.clone();
        let task_domain = domain.clone();
        tokio::spawn(async move {
            run_phone_capture_loop(
                adapter,
                selector,
                bound_serial,
                task_surface,
                task_domain,
                rotation,
                interval.max(Duration::from_millis(120)),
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
            read_only,
            rx,
            wake,
            cancel,
            controller,
        })
    }
}

impl Drop for AndroidPhoneSource {
    fn drop(&mut self) {
        self.cancel.cancel();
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

    fn request_refresh(&self, _cause: RefreshCause) {
        self.wake.notify_one();
    }

    fn shutdown(&self) -> SessionFuture<'_, ()> {
        self.cancel.cancel();
        Box::pin(async {})
    }
}

impl ControlSurface for AndroidPhoneSource {
    fn control(&self) -> Option<&dyn SurfaceControl> {
        (!self.read_only).then_some(&self.controller as &dyn SurfaceControl)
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
    tx: watch::Sender<Arc<TileState>>,
    wake: Arc<Notify>,
    cancel: CancellationToken,
) {
    let mut seq = 0u64;
    let mut incarnation = 1u64;
    let mut geometry_rev = 1u64;
    let mut last_dims: Option<(u32, u32)> = None;
    let mut was_offline = false;
    let mut active_serial: Option<String> = match &selector {
        PhoneSelector::Exact(s) => Some(s.clone()),
        PhoneSelector::Auto => None,
    };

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
                    } else {
                        let _ = tx.send(Arc::new(TileState::Offline {
                            reason: "no online Android device found via ADB".to_owned(),
                            since: Instant::now(),
                        }));
                        was_offline = true;
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = wake.notified() => {}
                            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        }
                        continue;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Arc::new(TileState::Offline {
                        reason: err.to_string(),
                        since: Instant::now(),
                    }));
                    was_offline = true;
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

        match adapter.screenshot_png(serial, cancel.clone()).await {
            Ok(shot) => match decode_image_bytes_to_rgba(&shot.png_bytes) {
                Ok(img) => {
                    if was_offline {
                        incarnation += 1;
                        was_offline = false;
                    }
                    let dims = (shot.width, shot.height);
                    if last_dims.is_some_and(|prev| prev != dims) {
                        geometry_rev += 1;
                    }
                    last_dims = Some(dims);
                    seq += 1;
                    let geom = SourceGeometry::full_screen(dims.0, dims.1).with_rotation(rotation);
                    let frame = Arc::new(TileFrame {
                        binding: TileBinding {
                            surface: surface_id.clone(),
                            domain: domain.clone(),
                            incarnation,
                            geometry_rev,
                        },
                        seq,
                        received_at: Instant::now(),
                        image: Arc::new(img),
                        geometry: Arc::new(geom),
                        proof: ProviderObservation::AndroidPhone {
                            serial: serial.clone(),
                            seq,
                        },
                    });
                    let _ = tx.send(Arc::new(TileState::Live(frame)));
                }
                Err(err) => {
                    let _ = tx.send(Arc::new(TileState::Offline {
                        reason: format!("phone screenshot decode failed: {err}"),
                        since: Instant::now(),
                    }));
                    was_offline = true;
                }
            },
            Err(err) => {
                // M1: Once `phone:auto` locks onto a concrete device serial, keep that
                // binding on disconnect and report Offline rather than silently swapping
                // to a different connected phone!
                let _ = tx.send(Arc::new(TileState::Offline {
                    reason: err.to_string(),
                    since: Instant::now(),
                }));
                was_offline = true;
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = wake.notified() => {}
            _ = tokio::time::sleep(interval) => {}
        }
    }
}
