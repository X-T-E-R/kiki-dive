//! Remote desktop surface adapter reusing [`cua_targets::UuRemoteBusClient`]
//! (`kiki.cua.provider.v1`: NetEase UU Remote, Proxmox VE RFB/QMP, VNC, V42).
//!
//! - Preserves exact `screenshotId`, `logicalSize`, and `cropBounds` from `/v1/observe`.
//! - Sends `/v1/act` with `coordinateMode = "target_pixels"` and the latest valid
//!   `screenshotId` (`SKYDIVE_UNIVERSAL_SURFACE_MAPPING_63A.md` §7.2).
//! - Detects `takeoverActive` / `TargetError::HumanTakeover` and immediately
//!   transitions the tile to [`TileState::HumanTakeover`] (`HUMAN` read-only badge).

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use cua_brain::skydive::{
    ControlDomain, HitRole, SessionFuture, SourceGeometry, SurfaceId, SurfaceKind, SurfaceRotation,
    TileBinding,
};
use cua_contract::Rect;
use cua_targets::{
    RemoteTargetAction, TargetError, UuObserveRequest, UuRemoteBusClient, UuRemoteBusTarget,
};
use serde_json::Value;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::{
    ControlSurface, EffectReceipt, ProviderObservation, RefreshCause, SurfaceAction,
    SurfaceControl, SurfaceError, TileFrame, TileSource, TileState, decode_image_bytes_to_rgba,
};

pub const DEFAULT_REMOTE_POLL_INTERVAL_MS: u64 = 350;

struct RemoteControlHandle {
    domain: ControlDomain,
    client: Arc<UuRemoteBusClient>,
    target_id: Arc<RwLock<Option<String>>>,
    wake: Arc<Notify>,
}

impl SurfaceControl for RemoteControlHandle {
    fn domain(&self) -> &ControlDomain {
        &self.domain
    }

    fn execute(
        &self,
        action: SurfaceAction,
        observation: Option<&ProviderObservation>,
        _source_size: (u32, u32),
        cancel: CancellationToken,
    ) -> SessionFuture<'_, Result<EffectReceipt, SurfaceError>> {
        let observed = match observation {
            Some(ProviderObservation::RemoteBus {
                target_id,
                screenshot_id,
                ..
            }) => Some((target_id.clone(), screenshot_id.clone())),
            _ => None,
        };
        Box::pin(async move {
            let (target_id, screenshot_id) = match observed {
                Some(pair) => pair,
                None => {
                    let tid = self
                        .target_id
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                        .ok_or_else(|| {
                            SurfaceError::new(
                                "surface_offline",
                                "no active remote target bound on kiki.cua.provider.v1 bus",
                            )
                        })?;
                    (tid, None)
                }
            };

            // AS1: Reuse canonical `cua_targets::uu_remote::UuRemoteBusTarget` action encoding
            // with `screenshot_id` rather than duplicating bus JSON mapping, and refuse
            // unsupported `long_press` instead of silently firing a single click.
            let remote_action = match action {
                SurfaceAction::Tap {
                    x,
                    y,
                    button,
                    count,
                } => RemoteTargetAction::Click {
                    x,
                    y,
                    button,
                    count: count.max(1) as u8,
                },
                SurfaceAction::Swipe {
                    x1,
                    y1,
                    x2,
                    y2,
                    duration_ms: _,
                } => RemoteTargetAction::Drag {
                    x: x1,
                    y: y1,
                    to_x: x2,
                    to_y: y2,
                    button: "left".to_owned(),
                },
                SurfaceAction::LongPress { .. } => {
                    return Err(SurfaceError::new(
                        "unsupported_action",
                        "remote desktop provider bus does not support long_press",
                    ));
                }
                SurfaceAction::Scroll {
                    x,
                    y,
                    delta_x,
                    delta_y,
                } => RemoteTargetAction::Scroll {
                    x,
                    y,
                    delta_x,
                    delta_y,
                },
                SurfaceAction::Key { key } => RemoteTargetAction::KeyPress { key },
                SurfaceAction::Text { text } => RemoteTargetAction::TypeText { text },
                SurfaceAction::ReleaseAll => {
                    return Ok(EffectReceipt::applied("remote_release_noop"));
                }
            };

            let bus_target = UuRemoteBusTarget::new(
                Arc::clone(&self.client),
                target_id.clone(),
                "uu_remote".to_owned(),
            );
            match bus_target
                .execute_action_with_screenshot_id(remote_action, screenshot_id.as_deref(), cancel)
                .await
            {
                Ok(val) => {
                    self.wake.notify_one();
                    let effect = val
                        .get("effect")
                        .and_then(Value::as_str)
                        .unwrap_or("applied")
                        .to_owned();
                    Ok(EffectReceipt {
                        accepted: true,
                        effect,
                        detail: Some(format!("remote_act({target_id})")),
                        raw: Some(val),
                    })
                }
                Err(TargetError::HumanTakeover { target_id }) => Err(SurfaceError::new(
                    "human_takeover",
                    format!("remote target '{target_id}' is under human takeover"),
                )),
                Err(err) => Err(SurfaceError::new(err.code(), err.to_string())),
            }
        })
    }
}

pub struct RemoteTargetSource {
    surface_id: SurfaceId,
    domain: ControlDomain,
    label: String,
    read_only: bool,
    rx: watch::Receiver<Arc<TileState>>,
    wake: Arc<Notify>,
    cancel: CancellationToken,
    controller: RemoteControlHandle,
}

impl RemoteTargetSource {
    pub fn spawn(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        client: Arc<UuRemoteBusClient>,
        explicit_target_id: Option<String>,
        interval: Duration,
        read_only: bool,
    ) -> Self {
        let surface_id = SurfaceId::new(source_ref.trim());
        let domain = ControlDomain::new(format!(
            "remote:{}",
            explicit_target_id.as_deref().unwrap_or(source_ref.trim())
        ));
        let resolved_label = label.unwrap_or_else(|| {
            explicit_target_id
                .clone()
                .unwrap_or_else(|| "Remote".to_owned())
        });
        let bound_target = Arc::new(RwLock::new(explicit_target_id.clone()));
        let (tx, rx) = watch::channel(Arc::new(TileState::Starting));
        let wake = Arc::new(Notify::new());
        let cancel = CancellationToken::new();

        let controller = RemoteControlHandle {
            domain: domain.clone(),
            client: Arc::clone(&client),
            target_id: Arc::clone(&bound_target),
            wake: Arc::clone(&wake),
        };

        let task_cancel = cancel.clone();
        let task_wake = Arc::clone(&wake);
        let task_surface = surface_id.clone();
        let task_domain = domain.clone();
        tokio::spawn(async move {
            run_remote_capture_loop(
                client,
                explicit_target_id,
                bound_target,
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

        Self {
            surface_id,
            domain,
            label: resolved_label,
            read_only,
            rx,
            wake,
            cancel,
            controller,
        }
    }
}

impl Drop for RemoteTargetSource {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl TileSource for RemoteTargetSource {
    fn surface_id(&self) -> &SurfaceId {
        &self.surface_id
    }

    fn kind(&self) -> SurfaceKind {
        SurfaceKind::RemoteDesktop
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

impl ControlSurface for RemoteTargetSource {
    fn control(&self) -> Option<&dyn SurfaceControl> {
        (!self.read_only).then_some(&self.controller as &dyn SurfaceControl)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_capture_loop(
    client: Arc<UuRemoteBusClient>,
    explicit_target: Option<String>,
    bound_target: Arc<RwLock<Option<String>>>,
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
    let mut active_target = explicit_target.clone();
    let mut last_frame: Option<Arc<TileFrame>> = None;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        if active_target.is_none() {
            match client.list_targets(cancel.clone()).await {
                Ok(targets) => {
                    if let Some(first) = targets.into_iter().next() {
                        active_target = Some(first.id.clone());
                        *bound_target.write().unwrap_or_else(|e| e.into_inner()) = Some(first.id);
                    } else {
                        let _ = tx.send(Arc::new(TileState::Offline {
                            reason: "no remote desktop targets on provider bus".to_owned(),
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

        let Some(ref target_id) = active_target else {
            continue;
        };

        let mut req = UuObserveRequest::for_target(target_id);
        req.overlay = Some("none".to_owned());

        match client.observe(&req, cancel.clone()).await {
            Ok(obs) => {
                let takeover = obs
                    .get("takeoverActive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || obs
                        .get("controlledBy")
                        .and_then(Value::as_str)
                        .is_some_and(|v| v.eq_ignore_ascii_case("human"));
                let b64 = obs
                    .get("imageBase64")
                    .or_else(|| obs.get("image_base64"))
                    .and_then(Value::as_str);
                if let Some(raw_b64) = b64
                    && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(raw_b64.trim())
                    && let Ok(img) = decode_image_bytes_to_rgba(&bytes)
                {
                    if was_offline {
                        incarnation += 1;
                        was_offline = false;
                    }
                    let (iw, ih) = img.dimensions();
                    let logical_w = obs
                        .pointer("/logicalSize/width")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                        .filter(|v| *v > 0)
                        .unwrap_or(iw);
                    let logical_h = obs
                        .pointer("/logicalSize/height")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                        .filter(|v| *v > 0)
                        .unwrap_or(ih);
                    let dims = (logical_w, logical_h);
                    if last_dims.is_some_and(|prev| prev != dims) {
                        geometry_rev += 1;
                    }
                    last_dims = Some(dims);
                    seq += 1;
                    let screenshot_id = obs
                        .get("screenshotId")
                        .or_else(|| obs.get("screenshot_id"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let crop_bounds = parse_crop_bounds(&obs);
                    let roi = crop_bounds.unwrap_or(Rect {
                        x: 0,
                        y: 0,
                        width: logical_w,
                        height: logical_h,
                    });
                    let geom = SourceGeometry {
                        source_bounds: Rect {
                            x: 0,
                            y: 0,
                            width: logical_w,
                            height: logical_h,
                        },
                        roi,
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
                        image: Arc::new(img),
                        geometry: Arc::new(geom),
                        proof: ProviderObservation::RemoteBus {
                            target_id: target_id.clone(),
                            screenshot_id,
                            logical_size: dims,
                            crop_bounds,
                        },
                    });
                    last_frame = Some(Arc::clone(&frame));
                    if takeover {
                        let _ = tx.send(Arc::new(TileState::HumanTakeover {
                            last_frame: Some(frame),
                            reason: "human_takeover_active".to_owned(),
                        }));
                    } else {
                        let _ = tx.send(Arc::new(TileState::Live(frame)));
                    }
                } else if takeover {
                    let _ = tx.send(Arc::new(TileState::HumanTakeover {
                        last_frame: last_frame.clone(),
                        reason: "human_takeover_active".to_owned(),
                    }));
                } else {
                    let _ = tx.send(Arc::new(TileState::Stale {
                        last_frame: last_frame.clone(),
                        reason: "remote observe returned no decodable image".to_owned(),
                        since: Instant::now(),
                    }));
                }
            }
            Err(TargetError::HumanTakeover { target_id }) => {
                let _ = tx.send(Arc::new(TileState::HumanTakeover {
                    last_frame: last_frame.clone(),
                    reason: format!("human takeover active on {target_id}"),
                }));
            }
            Err(err) => {
                // M1: Once `remote:auto` locks onto a concrete target, keep that binding
                // on disconnect and report Offline rather than silently switching to another host!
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

fn parse_crop_bounds(obs: &Value) -> Option<Rect> {
    let crop = obs.get("cropBounds")?.as_object()?;
    let x = i32::try_from(crop.get("x")?.as_i64()?).ok()?;
    let y = i32::try_from(crop.get("y")?.as_i64()?).ok()?;
    let width = u32::try_from(crop.get("width")?.as_u64()?).ok()?;
    let height = u32::try_from(crop.get("height")?.as_u64()?).ok()?;
    (width > 0 && height > 0).then_some(Rect {
        x,
        y,
        width,
        height,
    })
}
