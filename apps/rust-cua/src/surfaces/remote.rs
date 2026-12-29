//! Remote desktop surface adapter for SkyDive Mosaic ("拼好机").
//!
//! - Primary native path: [`RemoteTargetSource::spawn_from_device_runtime`] observes
//!   and controls UU Remote, Proxmox VE RFB/QMP, VNC, and V42 targets directly through
//!   the process-shared [`cua_devices::DeviceRuntime`].
//! - Legacy migration compatibility bridge: [`RemoteTargetSource::spawn`] keeps
//!   external `kiki.cua.provider.v1` HTTP bus providers working when no native target
//!   matches. Both transports share one single capture/state loop and never retry or
//!   fall back after an unknown delivery outcome.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use cua_brain::skydive::{
    ControlDomain, HitRole, SessionFuture, SourceGeometry, SurfaceId, SurfaceKind, SurfaceRotation,
    TileBinding,
};
use cua_contract::{MouseButton, Rect};
use cua_devices::{
    ActionEnvelope, ActionStep, CatalogScope, ControlHolder, CoordinateMode, DeliveryStatus,
    DeviceError, DeviceKind, DeviceRuntime, FrameEncoding, FrameRef, ObserveOptions,
};
use cua_targets::{
    RemoteTargetAction, TargetError, UuObserveRequest, UuRemoteBusClient, UuRemoteBusTarget,
};
use image::RgbaImage;
use serde_json::Value;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::{
    ControlSurface, EffectReceipt, ProviderObservation, RefreshCause, SurfaceAction,
    SurfaceControl, SurfaceError, TileFrame, TileSource, TileState, decode_image_bytes_to_rgba,
};

pub const DEFAULT_REMOTE_POLL_INTERVAL_MS: u64 = 350;

fn effective_poll_interval(interval: Duration) -> Duration {
    if interval.is_zero() {
        Duration::from_millis(DEFAULT_REMOTE_POLL_INTERVAL_MS)
    } else {
        interval
    }
}

pub(crate) fn is_remote_desktop_kind(kind: DeviceKind) -> bool {
    matches!(
        kind,
        DeviceKind::UuRemote | DeviceKind::PveVm | DeviceKind::VncDesktop | DeviceKind::V42Desktop
    )
}

fn parse_mouse_button(button: &str) -> MouseButton {
    match button.trim().to_ascii_lowercase().as_str() {
        "right" => MouseButton::Right,
        "middle" => MouseButton::Middle,
        _ => MouseButton::Left,
    }
}

enum RemoteTransport {
    DeviceRuntime {
        runtime: Arc<DeviceRuntime>,
        latest_frame_ref: Arc<RwLock<Option<FrameRef>>>,
        owner_id: String,
        call_seq: AtomicU64,
    },
    LegacyBus {
        client: Arc<UuRemoteBusClient>,
    },
}

struct ObservedSample {
    image: Option<RgbaImage>,
    logical_size: (u32, u32),
    crop_bounds: Option<Rect>,
    content_rect: Option<Rect>,
    screenshot_id: Option<String>,
    takeover: bool,
    no_frame_reason: &'static str,
}

enum PollError {
    HumanTakeover(String),
    Offline(String),
}

impl RemoteTransport {
    async fn resolve_auto_target(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, String> {
        match self {
            Self::DeviceRuntime { runtime, .. } => {
                let snapshot = runtime.snapshot(&CatalogScope::default());
                Ok(snapshot
                    .records
                    .iter()
                    .find(|r| is_remote_desktop_kind(r.kind))
                    .map(|r| r.key.clone()))
            }
            Self::LegacyBus { client } => client
                .list_targets(cancel.clone())
                .await
                .map(|targets| targets.into_iter().next().map(|t| t.id))
                .map_err(|err| err.to_string()),
        }
    }

    async fn observe_once(
        &self,
        target_id: &str,
        cancel: &CancellationToken,
    ) -> Result<ObservedSample, PollError> {
        match self {
            Self::DeviceRuntime {
                runtime,
                latest_frame_ref,
                ..
            } => {
                let takeover = runtime
                    .snapshot(&CatalogScope::default())
                    .records
                    .iter()
                    .find(|r| r.key == target_id)
                    .is_some_and(|r| r.control.holder == ControlHolder::Human);

                let opts = ObserveOptions {
                    passive: false,
                    encoding: FrameEncoding::RgbaRaw,
                    quality: None,
                    max_size: None,
                    roi: None,
                    include_accessibility: false,
                };
                match runtime.observe(target_id, opts, cancel.clone()).await {
                    Ok(obs) => {
                        let decoded = match obs.encoding {
                            FrameEncoding::RgbaRaw => {
                                RgbaImage::from_raw(obs.width, obs.height, obs.bytes.to_vec())
                            }
                            FrameEncoding::Png | FrameEncoding::Jpeg => {
                                decode_image_bytes_to_rgba(&obs.bytes).ok()
                            }
                        };
                        let logical_w = obs.frame_ref.transform.source_px.0.max(obs.width);
                        let logical_h = obs.frame_ref.transform.source_px.1.max(obs.height);
                        let crop_bounds = obs.frame_ref.transform.crop_bounds;
                        let content_rect = Some(obs.frame_ref.transform.content_rect);
                        let screenshot_id = Some(obs.frame_ref.observation_id.to_string());
                        if decoded.is_some() {
                            *latest_frame_ref.write().unwrap_or_else(|e| e.into_inner()) =
                                Some(obs.frame_ref);
                        }
                        Ok(ObservedSample {
                            image: decoded,
                            logical_size: (logical_w, logical_h),
                            crop_bounds,
                            content_rect,
                            screenshot_id,
                            takeover,
                            no_frame_reason: "DeviceRuntime observe returned undecodable frame",
                        })
                    }
                    Err(DeviceError::HumanTakeoverActive { domain, reason }) => Err(
                        PollError::HumanTakeover(format!("human takeover active on {domain}: {reason}")),
                    ),
                    Err(err) => Err(PollError::Offline(err.to_string())),
                }
            }
            Self::LegacyBus { client } => {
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
                        let decoded = obs
                            .get("imageBase64")
                            .or_else(|| obs.get("image_base64"))
                            .and_then(Value::as_str)
                            .and_then(|raw_b64| {
                                base64::engine::general_purpose::STANDARD
                                    .decode(raw_b64.trim())
                                    .ok()
                            })
                            .and_then(|bytes| decode_image_bytes_to_rgba(&bytes).ok());
                        let (iw, ih) = decoded.as_ref().map(RgbaImage::dimensions).unwrap_or((0, 0));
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
                        let screenshot_id = obs
                            .get("screenshotId")
                            .or_else(|| obs.get("screenshot_id"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        Ok(ObservedSample {
                            image: decoded,
                            logical_size: (logical_w, logical_h),
                            crop_bounds: parse_crop_bounds(&obs),
                            content_rect: None,
                            screenshot_id,
                            takeover,
                            no_frame_reason: "remote observe returned no decodable image",
                        })
                    }
                    Err(TargetError::HumanTakeover { target_id }) => Err(
                        PollError::HumanTakeover(format!("human takeover active on {target_id}")),
                    ),
                    Err(err) => Err(PollError::Offline(err.to_string())),
                }
            }
        }
    }

    async fn execute_action(
        &self,
        target_id: &str,
        screenshot_id: Option<&str>,
        action: SurfaceAction,
        cancel: CancellationToken,
    ) -> Result<EffectReceipt, SurfaceError> {
        match self {
            Self::DeviceRuntime {
                runtime,
                latest_frame_ref,
                owner_id,
                call_seq,
            } => {
                let step = map_surface_action_to_device_step(action);
                let frame_ref = latest_frame_ref
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .ok_or_else(|| {
                        SurfaceError::new(
                            "surface_offline",
                            format!("no observed DeviceRuntime frame yet for '{target_id}'"),
                        )
                    })?;

                let lease = runtime
                    .claim_async(&[target_id.to_owned()], owner_id, false)
                    .await
                    .map_err(map_device_error)?;

                let seq_id = call_seq.fetch_add(1, Ordering::Relaxed) + 1;
                let envelope = ActionEnvelope {
                    binding: frame_ref.binding.clone(),
                    lease_epoch: lease.epoch,
                    lease_id: Some(lease.lease_id),
                    owner_id: owner_id.clone(),
                    frame_ref: Some(frame_ref),
                    call_id: format!("{owner_id}:{seq_id}"),
                    coordinate_mode: CoordinateMode::TargetPixels,
                    steps: vec![step],
                    observe_after: false,
                    override_soft_takeover: false,
                };

                // Dispatch once; never replay or fall back to another transport after
                // unknown delivery.
                let act_res = runtime.act(envelope, cancel).await;
                let _ = runtime.release_lease(lease.lease_id).await;

                match act_res {
                    Ok(receipt) => match receipt.delivery_status {
                        DeliveryStatus::Accepted | DeliveryStatus::ExecutedWithEvidence => {
                            Ok(EffectReceipt {
                                accepted: true,
                                effect: receipt.outcome,
                                detail: Some(format!("device_runtime_act({target_id})")),
                                raw: None,
                            })
                        }
                        DeliveryStatus::Unknown => {
                            let code = receipt
                                .error_code
                                .unwrap_or_else(|| "unknown_delivery".to_owned());
                            let message = receipt.error_message.unwrap_or_else(|| {
                                format!(
                                    "remote action delivery status unknown for '{target_id}' (no replay)"
                                )
                            });
                            Err(SurfaceError::new(code, message))
                        }
                        DeliveryStatus::NotDispatched => {
                            let code = receipt
                                .error_code
                                .unwrap_or_else(|| "not_dispatched".to_owned());
                            let message = receipt.error_message.unwrap_or_else(|| {
                                format!("remote action was not dispatched for '{target_id}'")
                            });
                            Err(SurfaceError::new(code, message))
                        }
                    },
                    Err(err) => Err(map_device_error(err)),
                }
            }
            Self::LegacyBus { client } => {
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
                    Arc::clone(client),
                    target_id.to_owned(),
                    "uu_remote".to_owned(),
                );
                match bus_target
                    .execute_action_with_screenshot_id(remote_action, screenshot_id, cancel)
                    .await
                {
                    Ok(val) => {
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
            }
        }
    }
}

fn map_surface_action_to_device_step(action: SurfaceAction) -> ActionStep {
    match action {
        SurfaceAction::Tap {
            x,
            y,
            button,
            count,
        } => ActionStep::Click {
            x: f64::from(x),
            y: f64::from(y),
            button: parse_mouse_button(&button),
            count: u8::try_from(count.max(1)).unwrap_or(u8::MAX),
            modifiers: Vec::new(),
        },
        SurfaceAction::Swipe {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => ActionStep::Drag {
            start_x: f64::from(x1),
            start_y: f64::from(y1),
            end_x: f64::from(x2),
            end_y: f64::from(y2),
            button: MouseButton::Left,
            duration_ms: (duration_ms > 0).then_some(u64::from(duration_ms)),
        },
        SurfaceAction::LongPress { x, y, duration_ms } => ActionStep::LongPress {
            x: f64::from(x),
            y: f64::from(y),
            duration_ms: u64::from(duration_ms),
        },
        SurfaceAction::Scroll {
            x,
            y,
            delta_x,
            delta_y,
        } => ActionStep::Scroll {
            x: f64::from(x),
            y: f64::from(y),
            delta_x: f64::from(delta_x),
            delta_y: f64::from(delta_y),
        },
        SurfaceAction::Key { key } => ActionStep::Key { keys: vec![key] },
        SurfaceAction::Text { text } => ActionStep::Type {
            text,
            submit: false,
        },
        SurfaceAction::ReleaseAll => ActionStep::ReleaseAll,
    }
}

fn map_device_error(err: DeviceError) -> SurfaceError {
    match err {
        DeviceError::HumanTakeoverActive { domain, reason } => SurfaceError::new(
            "human_takeover",
            format!("remote target '{domain}' is under human takeover: {reason}"),
        ),
        other => SurfaceError::new(other.code(), other.to_string()),
    }
}

struct RemoteControlHandle {
    domain: ControlDomain,
    transport: Arc<RemoteTransport>,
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
                                "no active remote target bound on remote desktop surface",
                            )
                        })?;
                    (tid, None)
                }
            };
            let receipt = self
                .transport
                .execute_action(&target_id, screenshot_id.as_deref(), action, cancel)
                .await?;
            self.wake.notify_one();
            Ok(receipt)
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
    /// Legacy compatibility constructor for external `kiki.cua.provider.v1` bus providers.
    pub fn spawn(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        client: Arc<UuRemoteBusClient>,
        explicit_target_id: Option<String>,
        interval: Duration,
        read_only: bool,
    ) -> Self {
        Self::spawn_with_transport(
            source_ref,
            label,
            rotation,
            Arc::new(RemoteTransport::LegacyBus { client }),
            explicit_target_id,
            interval,
            read_only,
        )
    }

    /// Primary native `cua-devices` constructor delegating remote desktop observation and
    /// input directly to [`DeviceRuntime`] (UU Remote / PVE / VNC / V42) without
    /// traversing the legacy `kiki.cua.provider.v1` HTTP bus.
    pub fn spawn_from_device_runtime(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        runtime: Arc<DeviceRuntime>,
        explicit_target_id: Option<String>,
        interval: Duration,
        read_only: bool,
    ) -> Self {
        let owner_id = format!("surface-remote:{}", source_ref.trim());
        Self::spawn_with_transport(
            source_ref,
            label,
            rotation,
            Arc::new(RemoteTransport::DeviceRuntime {
                runtime,
                latest_frame_ref: Arc::new(RwLock::new(None)),
                owner_id,
                call_seq: AtomicU64::new(0),
            }),
            explicit_target_id,
            interval,
            read_only,
        )
    }

    fn spawn_with_transport(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        transport: Arc<RemoteTransport>,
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
            transport: Arc::clone(&transport),
            target_id: Arc::clone(&bound_target),
            wake: Arc::clone(&wake),
        };

        let task_cancel = cancel.clone();
        let task_wake = Arc::clone(&wake);
        let task_surface = surface_id.clone();
        let task_domain = domain.clone();
        tokio::spawn(async move {
            run_capture_loop(
                transport,
                explicit_target_id,
                bound_target,
                task_surface,
                task_domain,
                rotation,
                effective_poll_interval(interval),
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
async fn run_capture_loop(
    transport: Arc<RemoteTransport>,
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
    let mut active_target = explicit_target;
    let mut last_frame: Option<Arc<TileFrame>> = None;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        if active_target.is_none() {
            match transport.resolve_auto_target(&cancel).await {
                Ok(Some(found)) => {
                    active_target = Some(found.clone());
                    *bound_target.write().unwrap_or_else(|e| e.into_inner()) = Some(found);
                }
                Ok(None) => {
                    let _ = tx.send(Arc::new(TileState::Offline {
                        reason: "no remote desktop targets available".to_owned(),
                        since: Instant::now(),
                    }));
                    was_offline = true;
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = wake.notified() => {}
                        _ = tokio::time::sleep(interval) => {}
                    }
                    continue;
                }
                Err(reason) => {
                    let _ = tx.send(Arc::new(TileState::Offline {
                        reason,
                        since: Instant::now(),
                    }));
                    was_offline = true;
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = wake.notified() => {}
                        _ = tokio::time::sleep(interval) => {}
                    }
                    continue;
                }
            }
        }

        let Some(ref target_id) = active_target else {
            continue;
        };

        match transport.observe_once(target_id, &cancel).await {
            Ok(sample) => {
                if let Some(img) = sample.image {
                    if was_offline {
                        incarnation += 1;
                        was_offline = false;
                    }
                    let (logical_w, logical_h) = sample.logical_size;
                    let dims = (logical_w, logical_h);
                    if last_dims.is_some_and(|prev| prev != dims) {
                        geometry_rev += 1;
                    }
                    last_dims = Some(dims);
                    seq += 1;
                    let roi = sample.crop_bounds.or(sample.content_rect).unwrap_or(Rect {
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
                            screenshot_id: sample.screenshot_id,
                            logical_size: dims,
                            crop_bounds: sample.crop_bounds,
                        },
                    });
                    last_frame = Some(Arc::clone(&frame));
                    if sample.takeover {
                        let _ = tx.send(Arc::new(TileState::HumanTakeover {
                            last_frame: Some(frame),
                            reason: "human_takeover_active".to_owned(),
                        }));
                    } else {
                        let _ = tx.send(Arc::new(TileState::Live(frame)));
                    }
                } else if sample.takeover {
                    let _ = tx.send(Arc::new(TileState::HumanTakeover {
                        last_frame: last_frame.clone(),
                        reason: "human_takeover_active".to_owned(),
                    }));
                } else {
                    let _ = tx.send(Arc::new(TileState::Stale {
                        last_frame: last_frame.clone(),
                        reason: sample.no_frame_reason.to_owned(),
                        since: Instant::now(),
                    }));
                }
            }
            Err(PollError::HumanTakeover(reason)) => {
                let _ = tx.send(Arc::new(TileState::HumanTakeover {
                    last_frame: last_frame.clone(),
                    reason,
                }));
            }
            Err(PollError::Offline(reason)) => {
                // Keep bound target identity on disconnect rather than silently switching hosts.
                let _ = tx.send(Arc::new(TileState::Offline {
                    reason,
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

#[cfg(test)]
mod device_runtime_remote_tests {
    use super::*;
    use crate::surfaces::{SurfaceAssemblyContext, SurfacePlan, assemble_surface_router};
    use cua_brain::skydive::{
        FrameSource, SurfaceInputRequest, SurfaceManageRequest, SurfaceToolController,
    };
    use cua_contract::{ActorOrigin, canonical_domains_for_target};
    use cua_devices::{
        AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome, CapabilityState,
        ConnectionPhase, ConnectionState, ControlState, DeviceAdapter, FrameTransform,
        TargetGeometry, TargetOrigin, TargetPresence, TargetRecord, WriteFence,
    };
    use futures::future::BoxFuture;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    struct FakeRemoteAdapter {
        target_key: String,
        kind: DeviceKind,
        pixel_rgba: [u8; 4],
        actions: Arc<Mutex<Vec<(String, ActionStep)>>>,
        obs_id: AtomicU64,
        return_unknown_delivery: Arc<AtomicBool>,
    }

    fn fake_geometry() -> TargetGeometry {
        TargetGeometry {
            rev: 1,
            source_px: (64, 48),
            logical_px: (64, 48),
            origin_px: (0, 0),
            crop: None,
            content_rect: Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 48,
            },
            rotation: 0,
            dpi: 96.0,
            display_id: None,
        }
    }

    impl DeviceAdapter for FakeRemoteAdapter {
        fn adapter_id(&self) -> &'static str {
            "fake_remote"
        }

        fn owns_target(&self, target_key: &str) -> bool {
            target_key == self.target_key
        }

        fn discover_targets(
            &self,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            let key = self.target_key.clone();
            let kind = self.kind;
            Box::pin(async move {
                Ok(vec![TargetRecord {
                    input_domains: canonical_domains_for_target(&key),
                    key,
                    aliases: Vec::new(),
                    kind,
                    label: "Lab Remote".to_owned(),
                    origin: TargetOrigin::Saved,
                    saved: true,
                    endpoints: Vec::new(),
                    presence: TargetPresence::Online,
                    connection: ConnectionState {
                        phase: ConnectionPhase::Ready,
                        generation: 1,
                        live_ref: Some("native-live".to_owned()),
                        transport: Some("rfb".to_owned()),
                        reason: None,
                    },
                    caps: CapabilityState {
                        supported: vec!["observe".into(), "act".into()],
                        usable: vec!["observe".into(), "act".into()],
                        blocked_by: Default::default(),
                    },
                    last_verified_at_ms: Some(cua_contract::now_unix_ms()),
                    stale_since_ms: None,
                    geometry: Some(fake_geometry()),
                    control: ControlState::default(),
                    revision: 1,
                }])
            })
        }

        fn connect(
            &self,
            _target_key: &str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::UnsupportedCapability {
                    capability: "connect".to_owned(),
                })
            })
        }

        fn disconnect(
            &self,
            _target_key: &str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }

        fn observe(
            &self,
            _target_key: &str,
            _options: &ObserveOptions,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            let id = self.obs_id.fetch_add(1, Ordering::Relaxed) + 1;
            let px = self.pixel_rgba;
            Box::pin(async move {
                let mut raw = Vec::with_capacity(64 * 48 * 4);
                for _ in 0..(64 * 48) {
                    raw.extend_from_slice(&px);
                }
                Ok(AdapterObserveOutput {
                    observation_id: id,
                    source_seq: id,
                    captured_at_ms: cua_contract::now_unix_ms(),
                    encoding: FrameEncoding::RgbaRaw,
                    width: 64,
                    height: 48,
                    geometry: fake_geometry(),
                    bytes: Arc::from(raw.into_boxed_slice()),
                    pointer: None,
                    active_window_title: None,
                    crop_applied: None,
                })
            })
        }

        fn execute_steps(
            &self,
            target_key: &str,
            _geometry: &TargetGeometry,
            _observation_id: u64,
            _frame_transform: Option<&FrameTransform>,
            _write_fence: Option<&WriteFence>,
            _coordinate_mode: CoordinateMode,
            steps: &[ActionStep],
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            let actions = Arc::clone(&self.actions);
            let key = target_key.to_owned();
            let steps_owned = steps.to_vec();
            let count = steps_owned.len();
            let unknown = self.return_unknown_delivery.load(Ordering::Acquire);
            Box::pin(async move {
                for step in steps_owned {
                    actions.lock().unwrap().push((key.clone(), step));
                }
                if unknown {
                    AdapterStepOutcome::UncertainAfterDispatch {
                        completed_steps: 0,
                        first_unknown_step: 0,
                        error_code: "transport_reset_after_write".to_owned(),
                        error_message: "socket closed after write".to_owned(),
                    }
                } else {
                    AdapterStepOutcome::Executed {
                        completed_steps: count,
                    }
                }
            })
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn d01_real_surface_assembly_mounts_native_remote_without_legacy_provider() {
        let actions = Arc::new(Mutex::new(Vec::new()));
        let unknown_flag = Arc::new(AtomicBool::new(false));
        let runtime = DeviceRuntime::new_in_memory();
        let key = "pve:lab-pve:103".to_owned();
        let expected_pixel = [0x12u8, 0x34, 0x56, 0xFF];
        runtime.register_adapter(Arc::new(FakeRemoteAdapter {
            target_key: key.clone(),
            kind: DeviceKind::PveVm,
            pixel_rgba: expected_pixel,
            actions: Arc::clone(&actions),
            obs_id: AtomicU64::new(0),
            return_unknown_delivery: Arc::clone(&unknown_flag),
        }));
        let snap = runtime.refresh_all(CancellationToken::new()).await;
        assert_eq!(snap.records.len(), 1);

        // Shut off legacy kiki.cua.provider.v1 completely (empty providers + empty temp bus dir).
        let empty_bus_dir = tempfile::tempdir().expect("empty bus dir");
        let plan = SurfacePlan::from_spec_str("remote:pve:lab-pve:103").expect("plan");
        let router = assemble_surface_router(
            &plan,
            (640, 360),
            SurfaceAssemblyContext {
                local_desktop: None,
                local_emergency_stop: None,
                android_enabled: false,
                phone_adapter: None,
                wireless_phones: Vec::new(),
                remote_enabled: true,
                device_runtime: Some(Arc::clone(&runtime)),
                config_path: None,
                remote_providers: Some(Vec::new()),
                remote_bus_dir_override: Some(empty_bus_dir.path().to_path_buf()),
            },
            CancellationToken::new(),
        )
        .await
        .expect("assemble native remote router");

        // Must NOT fall back to OfflineStubSource.
        assert!(
            router.sole_required_remote_offline().is_none(),
            "native DeviceRuntime remote target must not assemble as OfflineStubSource"
        );
        assert!(
            router.has_controllable_tile(),
            "assembled native remote tile must be controllable"
        );

        // Wait for live frame through the real SurfaceRouter and verify real pixels.
        let live_img = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some((_obs_id, _num, false, Some(img))) =
                    router.operator_tile_snapshot_with_image("R1")
                {
                    return img;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("assembled native remote tile must deliver live pixels");
        assert_eq!(live_img.dimensions(), (64, 48));
        assert_eq!(live_img.get_pixel(16, 12).0, expected_pixel);

        // Publish a real baseline scene through SurfaceRouter, then fetch the scene token via
        // SurfaceRouter::manage(list) and deliver a tap through SurfaceRouter::input.
        let baseline = router.capture_baseline(640, 360).await.expect("baseline");
        assert!(baseline.scene_map.is_some());
        let list_val = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list surfaces");
        let token = list_val["tiles"][0]["token"]
            .as_str()
            .expect("live remote tile must mint input token")
            .to_owned();

        let input_res = router
            .input(SurfaceInputRequest {
                tile: "R1".to_owned(),
                token: token.clone(),
                op: "tap".to_owned(),
                x: Some(500.0),
                y: Some(500.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("tap via assembled SurfaceRouter");
        assert_eq!(input_res["accepted"], true);

        // Verify the action actually reached the bound native target receiver.
        {
            let recorded = actions.lock().unwrap();
            assert_eq!(recorded.len(), 1, "expected exactly 1 delivered action");
            assert_eq!(recorded[0].0, key);
            assert!(
                matches!(recorded[0].1, ActionStep::Click { .. }),
                "expected Click step, got {:?}",
                recorded[0].1
            );
        }

        // Refresh the scene token after focus transfer so the second tap reaches execute_action.
        let list_after = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list surfaces after tap");
        let fresh_token = list_after["tiles"][0]["token"]
            .as_str()
            .expect("fresh token after tap")
            .to_owned();

        // Unknown delivery must fail cleanly and NEVER replay a second time.
        unknown_flag.store(true, Ordering::Release);
        let err = router
            .input(SurfaceInputRequest {
                tile: "R1".to_owned(),
                token: fresh_token,
                op: "tap".to_owned(),
                x: Some(250.0),
                y: Some(250.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect_err("unknown delivery must not report success");
        assert!(
            err.0 == "transport_reset_after_write"
                || err.1.contains("transport_reset_after_write"),
            "expected unknown-delivery failure detail, got {err:?}"
        );
        assert_eq!(
            actions.lock().unwrap().len(),
            2,
            "unknown delivery must not replay a second dispatch"
        );

        router.shutdown().await;
    }

    #[tokio::test]
    async fn device_runtime_remote_surface_observes_acts_and_honors_human_takeover() {
        let actions = Arc::new(Mutex::new(Vec::new()));
        let runtime = DeviceRuntime::new_in_memory();
        let key = "vnc:lab.local:5900".to_owned();
        runtime.register_adapter(Arc::new(FakeRemoteAdapter {
            target_key: key.clone(),
            kind: DeviceKind::VncDesktop,
            pixel_rgba: [128, 128, 128, 255],
            actions: Arc::clone(&actions),
            obs_id: AtomicU64::new(0),
            return_unknown_delivery: Arc::new(AtomicBool::new(false)),
        }));
        let snap = runtime.refresh_all(CancellationToken::new()).await;
        assert_eq!(snap.records.len(), 1);

        // Sub-120ms poll interval must NOT be artificially clamped.
        assert_eq!(
            effective_poll_interval(Duration::from_millis(25)),
            Duration::from_millis(25)
        );
        assert_eq!(
            effective_poll_interval(Duration::ZERO),
            Duration::from_millis(DEFAULT_REMOTE_POLL_INTERVAL_MS)
        );

        let source = RemoteTargetSource::spawn_from_device_runtime(
            "remote:vnc:lab.local:5900",
            Some("Lab VNC".to_owned()),
            SurfaceRotation::Deg0,
            Arc::clone(&runtime),
            Some(key.clone()),
            Duration::from_millis(20),
            false,
        );

        let mut rx = source.latest();
        let frame = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let TileState::Live(f) = rx.borrow().as_ref() {
                    return Arc::clone(f);
                }
                rx.changed().await.expect("watch open");
            }
        })
        .await
        .expect("live frame observed");
        assert_eq!(frame.image.dimensions(), (64, 48));

        let ctrl = source.control().expect("writable remote surface");
        let receipt = ctrl
            .execute(
                SurfaceAction::Tap {
                    x: 10,
                    y: 12,
                    button: "left".to_owned(),
                    count: 1,
                },
                Some(&frame.proof),
                (64, 48),
                CancellationToken::new(),
            )
            .await
            .expect("tap via DeviceRuntime");
        assert!(receipt.accepted);
        assert_eq!(actions.lock().unwrap().len(), 1);

        // Engage human takeover on the runtime and verify both tile state and control refusal.
        runtime
            .takeover(
                &key,
                ActorOrigin::Human,
                cua_devices::ControlKind::ManualLock,
                "user_override",
                None,
            )
            .await
            .expect("engage takeover");
        source.request_refresh(RefreshCause::Inspect);

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(rx.borrow().as_ref(), TileState::HumanTakeover { .. }) {
                    return;
                }
                rx.changed().await.expect("watch open");
            }
        })
        .await
        .expect("tile transitions to HumanTakeover");

        let err = ctrl
            .execute(
                SurfaceAction::Key {
                    key: "Return".to_owned(),
                },
                Some(&frame.proof),
                (64, 48),
                CancellationToken::new(),
            )
            .await
            .expect_err("act must fail during human takeover");
        assert_eq!(err.code, "human_takeover");
    }
}
