//! Unified Android phone surface & runtime bridge for `apps/rust-cua`.
//!
//! All live scrcpy v4 streaming, shared on-demand OpenH264 RGBA decoding, single-session
//! locking, domain arbitration, lease enforcement, and L1–L4 anti-detect touch/clipboard/vision
//! control are owned strictly by the single authoritative [`cua_devices::DeviceRuntime`]
//! (either in-process inside the resident daemon or attached cross-process via
//! [`cua_devices::DeviceIpcClient`] + `run/device-ipc.runtime.json`).
//!
//! This module contains ONLY thin adapters over that single runtime:
//! - [`PhoneRuntimeHandle`]: attaches to the in-process `DeviceRuntime` or cross-process
//!   `DeviceIpcClient` and executes every action through `claim -> act(ActionEnvelope) -> release_lease`;
//! - [`DeviceRuntimePhoneBridge`]: bridges `cua_targets::AndroidPhoneAdapter` (BYOK tools)
//!   onto [`PhoneRuntimeHandle`] with single-pass `screenshot_payload`, wireless connect, and
//!   structured `PhoneActionReceipt` honesty;
//! - [`AndroidPhoneSource`]: thin Mosaic `TileSource` / `ControlSurface` consuming frames and
//!   forwarding `SurfaceAction` strictly through [`PhoneRuntimeHandle`].

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use cua_brain::skydive::{
    ControlDomain, HitRole, SessionFuture, SourceGeometry, SurfaceId, SurfaceKind, SurfaceRotation,
    TileBinding,
};
use cua_contract::MouseButton;
use cua_devices::ipc::DeviceIpcClient;
use cua_devices::model::{
    ActionEnvelope, ActionReceipt, ActionStep, Binding, CatalogScope, ConnectionPhase,
    CoordinateMode, DeliveryStatus, DeviceError, DeviceKind, FrameEncoding, LifecycleOp,
    LifecycleRequest, ObserveOptions, ObservedFrame, TargetPresence, TargetRecord,
};
use cua_devices::{AndroidDeviceAdapter, DeviceRuntime};
use cua_targets::{
    AndroidDeviceRecord, AndroidPhoneAdapter, PhoneActionReceipt, PhoneRuntimeBridge,
    PhoneScreenshot, TargetDeviceState, TargetError,
};
use futures::future::BoxFuture;
use image::RgbaImage;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::{
    ControlSurface, EffectReceipt, ProviderObservation, RefreshCause, SurfaceAction,
    SurfaceControl, SurfaceError, TileFrame, TileSource, TileState, decode_image_bytes_to_rgba,
};

pub const DEFAULT_PHONE_POLL_INTERVAL_MS: u64 = 450;
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(4);
const STREAM_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const FIRST_FRAME_FALLBACK_BUDGET: Duration = Duration::from_millis(1_500);

static CALL_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_call_id(prefix: &str) -> String {
    let seq = CALL_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{}-{seq}", std::process::id())
}

/// Authoritative handle to the single `cua-devices` phone runtime — either the in-process
/// resident daemon's [`DeviceRuntime`] or a cross-process [`DeviceIpcClient`] attached via
/// `run/device-ipc.runtime.json`.
#[derive(Clone)]
pub enum PhoneRuntimeHandle {
    InProcess(Arc<DeviceRuntime>),
    Ipc(Arc<DeviceIpcClient>),
}

impl PhoneRuntimeHandle {
    /// Resolves the authoritative phone runtime in strict priority order:
    /// 1. In-process resident daemon `DeviceRuntime` (`shared_device_runtime()`),
    /// 2. Running external resident daemon via `run/device-ipc.runtime.json` (`DeviceIpcClient`),
    /// 3. Single process-local `DeviceRuntime` installed into `SHARED_DEVICE_RUNTIME` when no
    ///    resident daemon is running (standalone embedded CLI / offline test).
    ///
    /// Resolves the active configuration file via `deskdive::config::resolve_readable_config_toml`
    /// (`config.toml` primary with read-only legacy `deskdive.toml` fallback), never hardcoding
    /// `deskdive.toml`.
    #[must_use]
    pub fn attach_or_local() -> Self {
        Self::attach_or_local_for_config(None)
    }

    /// Resolves the authoritative phone runtime for an optional explicit configuration file
    /// (such as `--config <other>/config.toml`). When `config_path` is `Some`, prefers an
    /// in-process shared runtime matching that exact config path, else attaches to that
    /// config directory's `run/device-ipc.runtime.json` or bootstraps a local runtime from it
    /// (never falling back to the default config directory).
    #[must_use]
    pub fn attach_or_local_for_config(config_path: Option<&std::path::Path>) -> Self {
        if let Some(rt) = crate::resident_daemon::shared_device_runtime_for_config(config_path) {
            return Self::InProcess(rt);
        }
        if let Some(explicit) = config_path {
            let install_shared = crate::resident_daemon::shared_device_runtime().is_none();
            return Self::attach_for_config(explicit, install_shared);
        }
        let cfg_dir = deskdive::config::default_config_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let cfg_path = deskdive::config::resolve_readable_config_toml(&cfg_dir)
            .map(|(p, _)| p)
            .unwrap_or_else(|| cfg_dir.join(deskdive::config::PRIMARY_CONFIG_FILE_NAME));
        Self::attach_for_config(&cfg_path, true)
    }

    /// Attaches to an external resident daemon discovered from `cfg_path`'s sibling
    /// `run/device-ipc.runtime.json`, or bootstraps a local [`DeviceRuntime`] from `cfg_path`.
    #[must_use]
    pub fn attach_for_config(cfg_path: &std::path::Path, install_shared: bool) -> Self {
        let rt_file = crate::device_runtime_file::resolve_device_runtime_file_path(cfg_path);
        if let Ok(raw) = std::fs::read_to_string(&rt_file)
            && let Ok(disc) =
                serde_json::from_str::<crate::device_runtime_file::DeviceIpcRuntimeDiscovery>(&raw)
            && !disc.endpoint.trim().is_empty()
        {
            let mut client = DeviceIpcClient::new(disc.endpoint);
            if !disc.host_token.trim().is_empty() {
                client = client.with_host_token(disc.host_token);
            }
            return Self::Ipc(Arc::new(client));
        }

        // No daemon running anywhere on this config path: bootstrap ONE shared local DeviceRuntime
        // so all callers in this standalone process still share a single arbiter & adapter.
        let rt = DeviceRuntime::new_in_memory();
        let store = cua_devices::TomlConfigDeviceStore::for_config_path(cfg_path.to_path_buf());
        let initial_cfg = crate::resident_daemon::load_android_adapter_config(cfg_path, &store);
        rt.register_android_adapter(Arc::new(AndroidDeviceAdapter::with_config(initial_cfg)));
        if install_shared {
            crate::resident_daemon::install_shared_device_runtime_for_config(
                Arc::clone(&rt),
                Some(cfg_path.to_path_buf()),
            );
        }
        Self::InProcess(rt)
    }

    /// Wraps a specific [`AndroidDeviceAdapter`] inside a [`DeviceRuntime`] (primarily for
    /// deterministic isolated unit tests).
    #[must_use]
    pub fn from_android_adapter(adapter: Arc<AndroidDeviceAdapter>) -> Self {
        let rt = DeviceRuntime::new_in_memory();
        rt.register_android_adapter(adapter);
        Self::InProcess(rt)
    }

    #[must_use]
    pub fn in_process_runtime(&self) -> Option<&Arc<DeviceRuntime>> {
        match self {
            Self::InProcess(rt) => Some(rt),
            Self::Ipc(_) => None,
        }
    }

    pub async fn discover_phone_records(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<TargetRecord>, DeviceError> {
        match self {
            Self::InProcess(rt) => {
                let _ = rt.refresh_adapter("android-phone", cancel).await;
                let snap = rt.snapshot(&CatalogScope::default());
                Ok(snap
                    .records
                    .into_iter()
                    .filter(|r| r.kind == DeviceKind::AndroidPhone)
                    .collect())
            }
            Self::Ipc(client) => {
                let _ = client
                    .lifecycle(LifecycleRequest {
                        target: "phone:auto".to_owned(),
                        op: LifecycleOp::Refresh,
                        owner: format!("rust-cua-{}", std::process::id()),
                        call_id: next_call_id("phone-refresh"),
                        scope: "default".to_owned(),
                        address: None,
                        ssh_host: None,
                        credential_ref: None,
                        session_id: None,
                        wait_ms: Some(1_200),
                    })
                    .await;
                let snap = client.snapshot(CatalogScope::default()).await?;
                Ok(snap
                    .records
                    .into_iter()
                    .filter(|r| r.kind == DeviceKind::AndroidPhone)
                    .collect())
            }
        }
    }

    pub async fn connect_wireless(
        &self,
        address: &str,
        cancel: CancellationToken,
    ) -> Result<TargetRecord, DeviceError> {
        let key = format!("phone:{address}");
        let req = LifecycleRequest {
            target: key.clone(),
            op: LifecycleOp::Connect,
            owner: format!("rust-cua-wireless-{}", std::process::id()),
            call_id: next_call_id("phone-wireless"),
            scope: "default".to_owned(),
            address: Some(address.to_owned()),
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(5_000),
        };
        match self {
            Self::InProcess(rt) => {
                rt.lifecycle(req, cancel.clone()).await?;
                let records = self.discover_phone_records(cancel).await?;
                find_phone_record(&records, address).cloned().ok_or_else(|| {
                    DeviceError::TargetNotFound {
                        target: format!("phone:{address}"),
                    }
                })
            }
            Self::Ipc(client) => {
                client.lifecycle(req).await?;
                let snap = client.snapshot(CatalogScope::default()).await?;
                let phones: Vec<TargetRecord> = snap
                    .records
                    .into_iter()
                    .filter(|r| r.kind == DeviceKind::AndroidPhone)
                    .collect();
                find_phone_record(&phones, address).cloned().ok_or_else(|| {
                    DeviceError::TargetNotFound {
                        target: format!("phone:{address}"),
                    }
                })
            }
        }
    }

    pub async fn ensure_connected_record(
        &self,
        target_or_serial: &str,
        cancel: CancellationToken,
    ) -> Result<(uuid::Uuid, TargetRecord), DeviceError> {
        let key = normalize_phone_target_key(target_or_serial);
        let snap = match self {
            Self::InProcess(rt) => {
                let s = rt.snapshot(&CatalogScope::default());
                if find_phone_record(&s.records, target_or_serial).is_none() {
                    let _ = rt.refresh_adapter("android-phone", cancel.clone()).await;
                    rt.snapshot(&CatalogScope::default())
                } else {
                    s
                }
            }
            Self::Ipc(client) => client.snapshot(CatalogScope::default()).await?,
        };
        if let Some(rec) = find_phone_record(&snap.records, target_or_serial)
            && rec.presence == TargetPresence::Online
            && rec.connection.phase == ConnectionPhase::Ready
            && rec.geometry.is_some()
        {
            return Ok((snap.runtime_instance, rec.clone()));
        }

        let req = LifecycleRequest {
            target: key.clone(),
            op: LifecycleOp::Connect,
            owner: format!("rust-cua-connect-{}", std::process::id()),
            call_id: next_call_id("phone-connect"),
            scope: "default".to_owned(),
            address: cua_targets::is_wireless_address(target_or_serial)
                .then(|| target_or_serial.to_owned()),
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(5_000),
        };
        match self {
            Self::InProcess(rt) => {
                rt.lifecycle(req, cancel).await?;
                let snap2 = rt.snapshot(&CatalogScope::default());
                let rec = find_phone_record(&snap2.records, target_or_serial)
                    .cloned()
                    .ok_or_else(|| DeviceError::TargetNotFound { target: key })?;
                Ok((snap2.runtime_instance, rec))
            }
            Self::Ipc(client) => {
                client.lifecycle(req).await?;
                let snap2 = client.snapshot(CatalogScope::default()).await?;
                let rec = find_phone_record(&snap2.records, target_or_serial)
                    .cloned()
                    .ok_or_else(|| DeviceError::TargetNotFound { target: key })?;
                Ok((snap2.runtime_instance, rec))
            }
        }
    }

    pub async fn observe(
        &self,
        target_or_serial: &str,
        options: ObserveOptions,
        cancel: CancellationToken,
    ) -> Result<ObservedFrame, DeviceError> {
        let (_rt_id, rec) = self
            .ensure_connected_record(target_or_serial, cancel.clone())
            .await?;
        match self {
            Self::InProcess(rt) => rt.observe(&rec.key, options, cancel).await,
            Self::Ipc(client) => {
                let wire = client.observe(&rec.key, options).await?;
                Ok(ObservedFrame {
                    frame_ref: wire.frame_ref,
                    encoding: wire.encoding,
                    width: wire.width,
                    height: wire.height,
                    bytes: wire.bytes,
                    pointer: wire.pointer,
                    active_window_title: wire.active_window_title,
                })
            }
        }
    }

    /// Executes `steps` strictly through the single authoritative `DeviceRuntime` (or
    /// `DeviceIpcClient`): `claim` -> `act(ActionEnvelope)` -> `release_lease`.
    pub async fn execute_steps(
        &self,
        target_or_serial: &str,
        owner_id: &str,
        steps: Vec<ActionStep>,
        cancel: CancellationToken,
    ) -> Result<ActionReceipt, DeviceError> {
        let (runtime_instance, rec) = self
            .ensure_connected_record(target_or_serial, cancel.clone())
            .await?;
        let canonical = rec.key.clone();
        let geom_rev = rec.geometry.as_ref().map_or(1, |g| g.rev.max(1));
        let binding = Binding {
            runtime_instance,
            key: canonical.clone(),
            connection_generation: rec.connection.generation,
            geometry_rev: geom_rev,
        };

        match self {
            Self::InProcess(rt) => {
                let lease = rt.claim(std::slice::from_ref(&canonical), owner_id, false)?;
                let envelope = ActionEnvelope {
                    binding,
                    lease_epoch: lease.epoch,
                    lease_id: Some(lease.lease_id),
                    owner_id: owner_id.to_owned(),
                    frame_ref: None,
                    call_id: next_call_id("phone-act"),
                    coordinate_mode: CoordinateMode::TargetPixels,
                    steps,
                    observe_after: false,
                    override_soft_takeover: false,
                };
                let act_res = rt.act(envelope, cancel).await;
                let rel_res = rt.release_lease(lease.lease_id).await;
                match (act_res, rel_res) {
                    (Ok(receipt), Ok(())) => Ok(receipt),
                    (Ok(receipt), Err(rel_err)) => {
                        if receipt.error_code.is_some()
                            || receipt.delivery_status == DeliveryStatus::Unknown
                        {
                            Ok(receipt)
                        } else {
                            Err(rel_err)
                        }
                    }
                    (Err(err), _) => Err(err),
                }
            }
            Self::Ipc(client) => {
                let lease = client
                    .claim(vec![canonical.clone()], owner_id.to_owned(), false)
                    .await?;
                let envelope = ActionEnvelope {
                    binding,
                    lease_epoch: lease.epoch,
                    lease_id: Some(lease.lease_id),
                    owner_id: owner_id.to_owned(),
                    frame_ref: None,
                    call_id: next_call_id("phone-act"),
                    coordinate_mode: CoordinateMode::TargetPixels,
                    steps,
                    observe_after: false,
                    override_soft_takeover: false,
                };
                let act_res = client.act(envelope).await;
                let rel_res = client.release_lease(lease.lease_id).await;
                match (act_res, rel_res) {
                    (Ok(receipt), Ok(())) => Ok(receipt),
                    (Ok(receipt), Err(rel_err)) => {
                        if receipt.error_code.is_some()
                            || receipt.delivery_status == DeliveryStatus::Unknown
                        {
                            Ok(receipt)
                        } else {
                            Err(rel_err)
                        }
                    }
                    (Err(err), _) => Err(err),
                }
            }
        }
    }
}

fn normalize_phone_target_key(target_or_serial: &str) -> String {
    let trimmed = target_or_serial.trim();
    if super::plan::strip_prefix_ascii_ci(trimmed, "phone:").is_some() {
        trimmed.to_owned()
    } else if let Some(rest) = super::plan::strip_prefix_ascii_ci(trimmed, "android:") {
        format!("phone:{rest}")
    } else {
        format!("phone:{trimmed}")
    }
}

fn strip_phone_prefix(key: &str) -> &str {
    super::plan::strip_prefix_ascii_ci(key, "phone:")
        .or_else(|| super::plan::strip_prefix_ascii_ci(key, "android:"))
        .unwrap_or(key)
}

fn find_phone_record<'a>(
    records: &'a [TargetRecord],
    target_or_serial: &str,
) -> Option<&'a TargetRecord> {
    let raw = target_or_serial.trim();
    let bare = strip_phone_prefix(raw);
    records.iter().find(|r| {
        r.kind == DeviceKind::AndroidPhone
            && (r.key == raw
                || strip_phone_prefix(&r.key) == bare
                || r.aliases.iter().any(|a| a == bare || a == raw)
                || r.connection.live_ref.as_deref() == Some(bare)
                || r.endpoints.iter().any(|e| e.address == bare))
    })
}

fn target_record_to_android_record(rec: &TargetRecord) -> AndroidDeviceRecord {
    let serial = rec
        .connection
        .live_ref
        .clone()
        .or_else(|| rec.endpoints.first().map(|e| e.address.clone()))
        .unwrap_or_else(|| strip_phone_prefix(&rec.key).to_owned());
    let (raw_state, state) = match rec.presence {
        TargetPresence::Online => ("device".to_owned(), TargetDeviceState::OnlineObserved),
        _ => ("offline".to_owned(), TargetDeviceState::Offline),
    };
    let screen_off = rec.connection.reason.as_deref() == Some("screen_off");
    let (screen_on, awake) = if rec.presence == TargetPresence::Online {
        if screen_off {
            (Some(false), Some(false))
        } else {
            (Some(true), Some(true))
        }
    } else {
        (None, None)
    };
    AndroidDeviceRecord {
        serial,
        raw_state,
        state,
        product: None,
        model: (!rec.label.is_empty()).then(|| rec.label.clone()),
        device: None,
        transport_id: None,
        screen_on,
        awake,
    }
}

/// Bridges [`cua_targets::AndroidPhoneAdapter`] (BYOK phone tools) onto the single shared
/// [`PhoneRuntimeHandle`] so every BYOK action traverses `DeviceRuntime` (`claim -> act -> release`)
/// and every BYOK screenshot preserves separate physical vs preview dimensions.
pub struct DeviceRuntimePhoneBridge {
    runtime: PhoneRuntimeHandle,
}

impl DeviceRuntimePhoneBridge {
    #[must_use]
    pub fn new(runtime: PhoneRuntimeHandle) -> Self {
        Self { runtime }
    }
}

/// Builds a unified [`AndroidPhoneAdapter`] backed by `runtime` when ADB is available on the host
/// (or when attached to an active daemon IPC / test runtime).
#[must_use]
pub fn build_unified_phone_adapter_if_available(
    runtime: PhoneRuntimeHandle,
    wireless_phones: Vec<String>,
) -> Option<AndroidPhoneAdapter> {
    let available = match &runtime {
        PhoneRuntimeHandle::Ipc(_) => true,
        PhoneRuntimeHandle::InProcess(rt) => {
            rt.android_adapter()
                .is_some_and(|_| {
                    cua_devices_android::adb::AndroidAdbClient::discover(
                        &cua_devices_android::adb::AdbDiscoveryOptions::default(),
                    )
                    .is_some()
                })
                || !rt
                    .snapshot(&CatalogScope::default())
                    .records
                    .iter()
                    .filter(|r| r.kind == DeviceKind::AndroidPhone)
                    .collect::<Vec<_>>()
                    .is_empty()
        }
    };
    if !available {
        return None;
    }
    let bridge = Arc::new(DeviceRuntimePhoneBridge::new(runtime));
    Some(AndroidPhoneAdapter::from_runtime_bridge(bridge).with_wireless_addresses(wireless_phones))
}

fn map_device_err_to_target(serial: &str, err: DeviceError) -> TargetError {
    match err {
        DeviceError::Cancelled { reason } => TargetError::Cancelled { operation: reason },
        DeviceError::InvalidRequest { message } => TargetError::InvalidArguments(message),
        DeviceError::TargetNotFound { target } => TargetError::Offline {
            target_id: format!("android:{serial}"),
            reason: target,
        },
        DeviceError::ResourceBusy { detail } => TargetError::Transport(format!("device_busy: {detail}")),
        other => TargetError::Transport(other.to_string()),
    }
}

fn action_receipt_to_phone_receipt(receipt: ActionReceipt) -> PhoneActionReceipt {
    let confirmed = matches!(
        receipt.delivery_status,
        DeliveryStatus::Accepted | DeliveryStatus::ExecutedWithEvidence
    ) && receipt.error_code.is_none();
    if confirmed {
        PhoneActionReceipt::confirmed()
    } else {
        PhoneActionReceipt {
            ok: false,
            acked: false,
            delivery_status: match receipt.delivery_status {
                DeliveryStatus::NotDispatched => "not_dispatched".to_owned(),
                DeliveryStatus::Accepted => "accepted".to_owned(),
                DeliveryStatus::ExecutedWithEvidence => "executed_with_evidence".to_owned(),
                DeliveryStatus::Unknown => "uncertain_after_dispatch".to_owned(),
            },
            error_code: receipt.error_code.or_else(|| Some("delivery_unconfirmed".to_owned())),
            error_message: receipt.error_message.or(Some(receipt.outcome)),
        }
    }
}

fn map_device_err_to_surface(err: DeviceError) -> SurfaceError {
    match err {
        DeviceError::Cancelled { reason } => SurfaceError::new("cancelled", reason),
        DeviceError::InvalidRequest { message } => SurfaceError::new("invalid_arguments", message),
        DeviceError::TargetNotFound { target } => SurfaceError::new("surface_offline", target),
        DeviceError::ResourceBusy { detail } => SurfaceError::new("human_takeover_active", detail),
        DeviceError::EmergencyStopLatched { epoch } => SurfaceError::new(
            "human_takeover_active",
            format!("emergency stop latched (epoch={epoch})"),
        ),
        DeviceError::EpochRevoked {
            current_epoch,
            supplied_epoch,
        } => SurfaceError::new(
            "surface_revoked",
            format!("lease epoch revoked ({supplied_epoch} < {current_epoch})"),
        ),
        DeviceError::AdapterFailure { message } if message.contains("release_unconfirmed") => {
            SurfaceError::new("release_unconfirmed", message)
        }
        DeviceError::AdapterFailure { message } if message.contains("device_busy") => {
            SurfaceError::new("device_busy", message)
        }
        other => SurfaceError::new("execution_failed", other.to_string()),
    }
}

impl PhoneRuntimeBridge for DeviceRuntimePhoneBridge {
    fn discover_devices<'a>(
        &'a self,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<AndroidDeviceRecord>, TargetError>> {
        Box::pin(async move {
            let records = self
                .runtime
                .discover_phone_records(cancel)
                .await
                .map_err(|e| map_device_err_to_target("auto", e))?;
            Ok(records.iter().map(target_record_to_android_record).collect())
        })
    }

    fn connect_wireless<'a>(
        &'a self,
        address: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AndroidDeviceRecord, TargetError>> {
        Box::pin(async move {
            let rec = self
                .runtime
                .connect_wireless(address, cancel)
                .await
                .map_err(|e| map_device_err_to_target(address, e))?;
            Ok(target_record_to_android_record(&rec))
        })
    }

    fn screenshot_png<'a>(
        &'a self,
        serial: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneScreenshot, TargetError>> {
        Box::pin(async move {
            let frame = self
                .runtime
                .observe(
                    serial,
                    ObserveOptions {
                        passive: false,
                        encoding: FrameEncoding::Png,
                        quality: None,
                        max_size: None,
                        roi: None,
                        include_accessibility: false,
                    },
                    cancel,
                )
                .await
                .map_err(|e| map_device_err_to_target(serial, e))?;
            Ok(PhoneScreenshot {
                serial: serial.to_owned(),
                width: frame.width,
                height: frame.height,
                png_bytes: frame.bytes.to_vec(),
            })
        })
    }

    fn screenshot_payload<'a>(
        &'a self,
        serial: &'a str,
        max_edge: u32,
        quality: u8,
        format: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Option<Value>, TargetError>> {
        let fmt_norm = format.trim().to_ascii_lowercase();
        Box::pin(async move {
            let (encoding, mime_type) = match fmt_norm.as_str() {
                "jpeg" => (FrameEncoding::Jpeg, "image/jpeg"),
                "png" => (FrameEncoding::Png, "image/png"),
                other => {
                    return Err(TargetError::InvalidArguments(format!(
                        "unsupported format '{other}': expected \"jpeg\" or \"png\""
                    )));
                }
            };
            let frame = self
                .runtime
                .observe(
                    serial,
                    ObserveOptions {
                        passive: false,
                        encoding,
                        quality: Some(quality),
                        max_size: (max_edge > 0).then_some((max_edge, max_edge)),
                        roi: None,
                        include_accessibility: false,
                    },
                    cancel,
                )
                .await
                .map_err(|e| map_device_err_to_target(serial, e))?;
            // A05: Report physical device pixels in `width`/`height` (for tap/swipe coordinates)
            // and actual encoded image pixels in `image_width`/`image_height`.
            let (phys_w, phys_h) = frame.frame_ref.transform.source_px;
            let width = if phys_w > 0 { phys_w } else { frame.width };
            let height = if phys_h > 0 { phys_h } else { frame.height };
            let encoded_b64 = base64::engine::general_purpose::STANDARD.encode(&frame.bytes);
            let mut payload = json!({
                "serial": serial,
                "width": width,
                "height": height,
                "image_width": frame.width,
                "image_height": frame.height,
                "bytes_len": frame.bytes.len(),
                "mime_type": mime_type,
                "image_base64": encoded_b64,
                "source_seq": frame.frame_ref.source_seq,
                "captured_at_ms": frame.frame_ref.captured_at_ms,
                "rotation": frame.frame_ref.transform.rotation,
            });
            if encoding == FrameEncoding::Png {
                payload["png_base64"] = payload["image_base64"].clone();
            }
            Ok(Some(payload))
        })
    }

    fn tap<'a>(
        &'a self,
        serial: &'a str,
        x: u32,
        y: u32,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
        Box::pin(async move {
            let receipt = self
                .runtime
                .execute_steps(
                    serial,
                    "byok-phone-tool",
                    vec![ActionStep::Click {
                        x: f64::from(x),
                        y: f64::from(y),
                        button: MouseButton::Left,
                        count: 1,
                        modifiers: Vec::new(),
                    }],
                    cancel,
                )
                .await
                .map_err(|e| map_device_err_to_target(serial, e))?;
            Ok(action_receipt_to_phone_receipt(receipt))
        })
    }

    fn swipe<'a>(
        &'a self,
        serial: &'a str,
        x1: u32,
        y1: u32,
        x2: u32,
        y2: u32,
        duration_ms: u32,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
        Box::pin(async move {
            let receipt = self
                .runtime
                .execute_steps(
                    serial,
                    "byok-phone-tool",
                    vec![ActionStep::Drag {
                        start_x: f64::from(x1),
                        start_y: f64::from(y1),
                        end_x: f64::from(x2),
                        end_y: f64::from(y2),
                        button: MouseButton::Left,
                        duration_ms: Some(u64::from(duration_ms)),
                    }],
                    cancel,
                )
                .await
                .map_err(|e| map_device_err_to_target(serial, e))?;
            Ok(action_receipt_to_phone_receipt(receipt))
        })
    }

    fn text<'a>(
        &'a self,
        serial: &'a str,
        text: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
        Box::pin(async move {
            let receipt = self
                .runtime
                .execute_steps(
                    serial,
                    "byok-phone-tool",
                    vec![ActionStep::Type {
                        text: text.to_owned(),
                        submit: false,
                    }],
                    cancel,
                )
                .await
                .map_err(|e| map_device_err_to_target(serial, e))?;
            Ok(action_receipt_to_phone_receipt(receipt))
        })
    }

    fn keyevent<'a>(
        &'a self,
        serial: &'a str,
        keycode: &'a str,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
        Box::pin(async move {
            let receipt = self
                .runtime
                .execute_steps(
                    serial,
                    "byok-phone-tool",
                    vec![ActionStep::Key {
                        keys: vec![keycode.to_owned()],
                    }],
                    cancel,
                )
                .await
                .map_err(|e| map_device_err_to_target(serial, e))?;
            Ok(action_receipt_to_phone_receipt(receipt))
        })
    }
}

enum PhoneSelector {
    Auto,
    Exact(String),
}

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
    runtime: PhoneRuntimeHandle,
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

            let (steps, applied_summary): (Vec<ActionStep>, String) = match &action {
                SurfaceAction::Tap {
                    x,
                    y,
                    button,
                    count,
                } => {
                    if button.eq_ignore_ascii_case("right") {
                        (
                            vec![ActionStep::Key {
                                keys: vec!["KEYCODE_BACK".to_owned()],
                            }],
                            "phone_back".to_owned(),
                        )
                    } else {
                        (
                            vec![ActionStep::Click {
                                x: f64::from(*x),
                                y: f64::from(*y),
                                button: MouseButton::Left,
                                count: (*count).clamp(1, 2) as u8,
                                modifiers: Vec::new(),
                            }],
                            format!("phone_tap({x},{y})"),
                        )
                    }
                }
                SurfaceAction::Swipe {
                    x1,
                    y1,
                    x2,
                    y2,
                    duration_ms,
                } => (
                    vec![ActionStep::Drag {
                        start_x: f64::from(*x1),
                        start_y: f64::from(*y1),
                        end_x: f64::from(*x2),
                        end_y: f64::from(*y2),
                        button: MouseButton::Left,
                        duration_ms: Some(u64::from((*duration_ms).clamp(50, 10_000))),
                    }],
                    "phone_swipe".to_owned(),
                ),
                SurfaceAction::LongPress { x, y, duration_ms } => (
                    vec![ActionStep::LongPress {
                        x: f64::from(*x),
                        y: f64::from(*y),
                        duration_ms: u64::from((*duration_ms).clamp(350, 5_000)),
                    }],
                    format!("phone_long_press({x},{y})"),
                ),
                SurfaceAction::Scroll {
                    x,
                    y,
                    delta_x,
                    delta_y,
                } => {
                    let (sx, sy, ex, ey) =
                        compute_safe_scroll_swipe(source_size, *x, *y, *delta_x, *delta_y);
                    (
                        vec![ActionStep::Scroll {
                            x: f64::from(sx),
                            y: f64::from(sy),
                            delta_x: f64::from(sx - ex),
                            delta_y: f64::from(sy - ey),
                        }],
                        "phone_scroll_swipe".to_owned(),
                    )
                }
                SurfaceAction::Key { key } => {
                    let mapped = map_skydive_key_to_android(key).to_owned();
                    let label = format!("phone_key({mapped})");
                    (vec![ActionStep::Key { keys: vec![mapped] }], label)
                }
                SurfaceAction::Text { text } => {
                    if text.is_empty() {
                        return Err(SurfaceError::new(
                            "invalid_arguments",
                            "text must not be empty",
                        ));
                    }
                    (
                        vec![ActionStep::Type {
                            text: text.clone(),
                            submit: false,
                        }],
                        "phone_text".to_owned(),
                    )
                }
                SurfaceAction::ReleaseAll => (vec![ActionStep::ReleaseAll], "phone_release".to_owned()),
            };

            // Unified single-runtime path: every action executes strictly through
            // `DeviceRuntime` / `DeviceIpcClient` with lease & domain arbitration (no legacy bypass).
            let owner = format!("mosaic-phone-{}", self.domain.0);
            match self
                .runtime
                .execute_steps(&serial, &owner, steps, cancel.clone())
                .await
            {
                Ok(receipt) => {
                    let confirmed = matches!(
                        receipt.delivery_status,
                        DeliveryStatus::Accepted | DeliveryStatus::ExecutedWithEvidence
                    ) && receipt.error_code.is_none();
                    if confirmed {
                        self.wake.notify_one();
                        Ok(EffectReceipt::applied(applied_summary))
                    } else {
                        let code = receipt
                            .error_code
                            .unwrap_or_else(|| "execution_failed".to_owned());
                        let msg = receipt.error_message.unwrap_or(receipt.outcome);
                        Err(SurfaceError::new(code, msg))
                    }
                }
                Err(err) => Err(map_device_err_to_surface(err)),
            }
        })
    }
}

fn compute_safe_scroll_swipe(
    source_size: (u32, u32),
    x: i32,
    y: i32,
    delta_x: i32,
    delta_y: i32,
) -> (i32, i32, i32, i32) {
    let w = i32::try_from(source_size.0.max(100)).unwrap_or(1080);
    let h = i32::try_from(source_size.1.max(100)).unwrap_or(2400);
    let margin_x = (w / 10).max(24);
    let margin_y = (h / 10).max(48);
    let sx = x.clamp(margin_x, (w - margin_x).max(margin_x));
    let sy = y.clamp(margin_y, (h - margin_y).max(margin_y));
    let step_y = (h / 4).clamp(120, 600);
    let step_x = (w / 4).clamp(80, 400);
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
    (sx, sy, ex, ey)
}

pub(crate) fn map_skydive_key_to_android(key: &str) -> &str {
    let trimmed = key.trim();
    if trimmed.starts_with("KEYCODE_") || trimmed.chars().all(|c| c.is_ascii_digit()) {
        return trimmed;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "escape" | "esc" | "back" => "KEYCODE_BACK",
        "home" => "KEYCODE_HOME",
        "enter" | "return" => "KEYCODE_ENTER",
        "backspace" | "del" => "KEYCODE_DEL",
        "delete" | "forward_del" => "KEYCODE_FORWARD_DEL",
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
    task_exited_rx: watch::Receiver<bool>,
    cancel: CancellationToken,
    controller: PhoneControlHandle,
}

impl AndroidPhoneSource {
    pub fn spawn(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        interval: Duration,
        read_only: bool,
    ) -> Result<Self, String> {
        Self::spawn_with_runtime(
            source_ref,
            label,
            rotation,
            PhoneRuntimeHandle::attach_or_local(),
            resolve_fallback_poll_interval(interval),
            read_only,
        )
    }

    pub fn spawn_with_device_adapter(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        device_adapter: Arc<AndroidDeviceAdapter>,
        interval: Duration,
        read_only: bool,
    ) -> Result<Self, String> {
        Self::spawn_with_runtime(
            source_ref,
            label,
            rotation,
            PhoneRuntimeHandle::from_android_adapter(device_adapter),
            interval,
            read_only,
        )
    }

    pub fn spawn_with_runtime(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        runtime: PhoneRuntimeHandle,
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
        let (task_exited_tx, task_exited_rx) = watch::channel(false);
        let wake = Arc::new(Notify::new());
        let retry_stream_now = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();

        let controller = PhoneControlHandle {
            domain: domain.clone(),
            runtime: runtime.clone(),
            bound_serial: Arc::clone(&bound_serial),
            wake: Arc::clone(&wake),
        };

        let task_cancel = cancel.clone();
        let task_wake = Arc::clone(&wake);
        let task_retry_stream = Arc::clone(&retry_stream_now);
        let task_surface = surface_id.clone();
        let task_domain = domain.clone();
        tokio::spawn(async move {
            let _exit_signal = TaskExitSignal(task_exited_tx);
            run_unified_phone_capture_loop(
                runtime,
                selector,
                bound_serial,
                task_surface,
                task_domain,
                rotation,
                interval,
                tx,
                task_wake,
                task_retry_stream,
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
            task_exited_rx,
            cancel,
            controller,
        })
    }
}

impl Drop for AndroidPhoneSource {
    fn drop(&mut self) {
        // A02: Only cancels THIS tile's capture task; never cancels the shared scrcpy session
        // owned by `DeviceRuntime`.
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

    fn request_refresh(&self, cause: RefreshCause) {
        if matches!(cause, RefreshCause::Reconnect | RefreshCause::StaleRecovery) {
            self.retry_stream_now.store(true, Ordering::Release);
        }
        self.wake.notify_one();
    }

    fn capture_native_png(
        &self,
        cancel: CancellationToken,
    ) -> SessionFuture<'_, Option<Vec<u8>>> {
        let runtime = self.controller.runtime.clone();
        let serial = self
            .controller
            .bound_serial
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Box::pin(async move {
            let serial = serial?;
            // A05: `max_size: None` requests true native full resolution through `DeviceRuntime`
            // (which falls back to coalesced `adb screencap` whenever video < physical).
            match runtime
                .observe(
                    &serial,
                    ObserveOptions {
                        passive: false,
                        encoding: FrameEncoding::Png,
                        quality: None,
                        max_size: None,
                        roi: None,
                        include_accessibility: false,
                    },
                    cancel.clone(),
                )
                .await
            {
                Ok(frame) => Some(frame.bytes.to_vec()),
                Err(err) => {
                    tracing::debug!(
                        serial = %serial,
                        %err,
                        "native high-resolution Android screenshot unavailable"
                    );
                    None
                }
            }
        })
    }

    fn shutdown(&self) -> SessionFuture<'_, ()> {
        self.cancel.cancel();
        let mut exited_rx = self.task_exited_rx.clone();
        Box::pin(async move {
            let _ = tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, async {
                while !*exited_rx.borrow() {
                    if exited_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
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
    last_source_geom_rev: u64,
    last_source_seq: Option<u64>,
    last_frame_hash: Option<u64>,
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
            last_source_geom_rev: 0,
            last_source_seq: None,
            last_frame_hash: None,
            was_offline: false,
            last_live: None,
        }
    }

    fn publish_live(
        &mut self,
        serial: &str,
        image: RgbaImage,
        touch_dims: (u32, u32),
        source_seq: Option<u64>,
        source_geom_rev: Option<u64>,
    ) {
        let geom_changed = self.last_dims.is_some_and(|prev| prev != touch_dims)
            || source_geom_rev.is_some_and(|rev| {
                self.last_source_geom_rev > 0 && rev != self.last_source_geom_rev
            });
        let content_hash = xxhash_rust::xxh3::xxh3_64(image.as_raw());
        // A05: Never fabricate a bumped `seq` or fresh `Instant::now()` when the incoming frame
        // has the exact same pixels and source sequence (and neither offline nor geometry changed).
        if !self.was_offline
            && !geom_changed
            && self.last_live.is_some()
            && self.last_frame_hash == Some(content_hash)
            && (source_seq.is_none() || self.last_source_seq == source_seq)
        {
            return;
        }
        if self.was_offline {
            self.incarnation += 1;
            self.was_offline = false;
        }
        if geom_changed {
            self.geometry_rev += 1;
        }
        self.last_dims = Some(touch_dims);
        if let Some(rev) = source_geom_rev {
            self.last_source_geom_rev = rev;
        }
        self.last_source_seq = source_seq;
        self.last_frame_hash = Some(content_hash);
        self.seq = source_seq.filter(|&s| s > self.seq).unwrap_or(self.seq + 1);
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

    fn publish_offline(&mut self, reason: String) {
        self.was_offline = true;
        let _ = self.tx.send(Arc::new(TileState::Offline {
            reason,
            since: Instant::now(),
        }));
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_unified_phone_capture_loop(
    runtime: PhoneRuntimeHandle,
    selector: PhoneSelector,
    bound_serial: Arc<RwLock<Option<String>>>,
    surface_id: SurfaceId,
    domain: ControlDomain,
    rotation: SurfaceRotation,
    interval: Duration,
    tx: watch::Sender<Arc<TileState>>,
    wake: Arc<Notify>,
    retry_stream_now: Arc<AtomicBool>,
    cancel: CancellationToken,
) {
    let mut publisher = FramePublisher::new(&surface_id, &domain, rotation, &tx);
    // Once pinned to an exact device (either explicitly or by initial single-device `auto`
    // resolution), `pinned_serial` NEVER drifts to a different phone if the bound phone disconnects!
    let mut pinned_serial: Option<String> = match &selector {
        PhoneSelector::Exact(s) => Some(s.clone()),
        PhoneSelector::Auto => None,
    };

    loop {
        if cancel.is_cancelled() {
            break;
        }

        let force_reconnect = retry_stream_now.swap(false, Ordering::AcqRel);

        // 1. Resolve `phone:auto` honestly with ZERO silent fallback when 2+ phones are online.
        if pinned_serial.is_none() {
            match runtime.discover_phone_records(cancel.clone()).await {
                Ok(records) => {
                    let online: Vec<&TargetRecord> = records
                        .iter()
                        .filter(|r| r.presence == TargetPresence::Online)
                        .collect();
                    match online.len() {
                        0 => {
                            publisher.publish_offline("no online Android phone found".to_owned());
                            wait_or_cancel(
                                interval.max(Duration::from_millis(50)),
                                &wake,
                                &cancel,
                            )
                            .await;
                            continue;
                        }
                        1 => {
                            let s = target_record_to_android_record(online[0]).serial;
                            pinned_serial = Some(s.clone());
                            *bound_serial.write().unwrap_or_else(|e| e.into_inner()) = Some(s);
                        }
                        _ => {
                            let ids: Vec<String> =
                                online.iter().map(|r| r.key.clone()).collect();
                            publisher.publish_offline(format!(
                                "ambiguous Android target: multiple phones online ({}); specify phone:<serial>",
                                ids.join(", ")
                            ));
                            wait_or_cancel(
                                interval.max(Duration::from_millis(100)),
                                &wake,
                                &cancel,
                            )
                            .await;
                            continue;
                        }
                    }
                }
                Err(err) => {
                    publisher.publish_offline(format!("android discovery failed: {err}"));
                    wait_or_cancel(interval.max(Duration::from_millis(50)), &wake, &cancel).await;
                    continue;
                }
            }
        }

        let Some(ref serial) = pinned_serial else {
            continue;
        };

        // 2. If running in-process with a live scrcpy session, subscribe via refcounted
        //    `ensure_pixel_decoder()` (dropping `_pixel_sub` cleanly stops OpenH264 when 0
        //    consumers remain, without cancelling the shared session!).
        if let Some(rt) = runtime.in_process_runtime()
            && let Some(android_adapter) = rt.android_adapter()
        {
            let key = normalize_phone_target_key(serial);
            if force_reconnect {
                let _ = runtime
                    .ensure_connected_record(serial, cancel.clone())
                    .await;
            }
            if let Some(scrcpy) = android_adapter.active_scrcpy_session(&key)
                && !scrcpy.is_closed()
            {
                let mut pixel_sub = scrcpy.ensure_pixel_decoder();
                let mut last_seq = 0u64;
                if let Some(frame) = scrcpy.latest_decoded_frame() {
                    last_seq = frame.seq;
                    let touch_dims = rt
                        .snapshot(&CatalogScope::default())
                        .records
                        .into_iter()
                        .find(|r| r.key == key || strip_phone_prefix(&r.key) == serial.as_str())
                        .and_then(|r| r.geometry.map(|g| g.source_px))
                        .unwrap_or((frame.video_width, frame.video_height));
                    publisher.publish_live(
                        serial,
                        (*frame.rgba).clone(),
                        touch_dims,
                        Some(frame.seq),
                        Some(scrcpy.video_geometry().geometry_rev.max(frame.geometry_rev)),
                    );
                }

                let stream_started = Instant::now();
                let mut single_frame_fallback_done = false;
                while !cancel.is_cancelled()
                    && !retry_stream_now.load(Ordering::Acquire)
                    && !scrcpy.is_closed()
                {
                    let wait_dur = if publisher.last_live.is_none() && !single_frame_fallback_done {
                        FIRST_FRAME_FALLBACK_BUDGET
                            .saturating_sub(stream_started.elapsed())
                            .max(Duration::from_millis(50))
                    } else {
                        STREAM_KEEPALIVE_INTERVAL
                    };
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = wake.notified() => {
                            if retry_stream_now.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        changed = pixel_sub.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            if let Some(frame) = scrcpy.latest_decoded_frame()
                                && frame.seq > last_seq
                            {
                                last_seq = frame.seq;
                                let touch_dims = rt
                                    .snapshot(&CatalogScope::default())
                                    .records
                                    .into_iter()
                                    .find(|r| r.key == key || strip_phone_prefix(&r.key) == serial.as_str())
                                    .and_then(|r| r.geometry.map(|g| g.source_px))
                                    .unwrap_or((frame.video_width, frame.video_height));
                                publisher.publish_live(
                                    serial,
                                    (*frame.rgba).clone(),
                                    touch_dims,
                                    Some(frame.seq),
                                    Some(scrcpy.video_geometry().geometry_rev.max(frame.geometry_rev)),
                                );
                            }
                        }
                        _ = tokio::time::sleep(wait_dur) => {
                            if scrcpy.is_closed() {
                                break;
                            }
                            if publisher.last_live.is_none() && !single_frame_fallback_done {
                                // A05: Connected stream produced no decodable first frame within
                                // budget — capture a single frame via `runtime.observe` instead of
                                // idling blank forever.
                                single_frame_fallback_done = true;
                                if let Ok(obs) = runtime
                                    .observe(
                                        serial,
                                        ObserveOptions {
                                            passive: true,
                                            encoding: FrameEncoding::Png,
                                            quality: None,
                                            max_size: Some((1080, 1080)),
                                            roi: None,
                                            include_accessibility: false,
                                        },
                                        cancel.clone(),
                                    )
                                    .await
                                    && let Ok(rgba) = decode_image_bytes_to_rgba(&obs.bytes)
                                {
                                    let dims = obs.frame_ref.transform.source_px;
                                    let touch_dims = if dims.0 > 0 && dims.1 > 0 {
                                        dims
                                    } else {
                                        (obs.width, obs.height)
                                    };
                                    publisher.publish_live(
                                        serial,
                                        rgba,
                                        touch_dims,
                                        Some(obs.frame_ref.source_seq),
                                        Some(u64::from(obs.frame_ref.binding.geometry_rev)),
                                    );
                                }
                            }
                            // A05: Never overwrite `received_at` with `Instant::now()` when no
                            // genuinely new video frame arrived from scrcpy.
                        }
                    }
                }
                // Dropping `pixel_sub` automatically decrements decoder refcount; if scrcpy closed,
                // report offline on the next iteration without drifting `pinned_serial`.
                if scrcpy.is_closed() {
                    publisher.publish_offline(format!("phone '{serial}' stream closed"));
                }
                continue;
            }
        }

        // 3. Unified `DeviceRuntime` / `DeviceIpcClient` single-frame observe path (no legacy bypass).
        match runtime
            .observe(
                serial,
                ObserveOptions {
                    passive: true,
                    encoding: FrameEncoding::Png,
                    quality: None,
                    max_size: Some((1080, 1080)),
                    roi: None,
                    include_accessibility: false,
                },
                cancel.clone(),
            )
            .await
        {
            Ok(obs) => match decode_image_bytes_to_rgba(&obs.bytes) {
                Ok(rgba) => {
                    let dims = obs.frame_ref.transform.source_px;
                    let touch_dims = if dims.0 > 0 && dims.1 > 0 {
                        dims
                    } else {
                        (obs.width, obs.height)
                    };
                    publisher.publish_live(
                        serial,
                        rgba,
                        touch_dims,
                        Some(obs.frame_ref.source_seq),
                        Some(u64::from(obs.frame_ref.binding.geometry_rev)),
                    );
                }
                Err(err) => {
                    publisher.publish_offline(format!("phone frame decode failed: {err}"));
                }
            },
            Err(err) => {
                publisher.publish_offline(format!("phone '{serial}' observe failed: {err}"));
            }
        }
        wait_or_cancel(interval, &wake, &cancel).await;
    }
}

async fn wait_or_cancel(delay: Duration, wake: &Notify, cancel: &CancellationToken) {
    if delay.is_zero() {
        tokio::task::yield_now().await;
        return;
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {}
        _ = wake.notified() => {}
        _ = tokio::time::sleep(delay) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use cua_devices::AndroidAdapterConfig;
    use cua_devices_android::adb::{AdbCommandOutput, AdbExecutor, AndroidAdbClient};
    use cua_devices_android::error::AndroidError;
    use cua_devices_android::scrcpy::protocol::{
        PACKET_FLAG_CONFIG, PACKET_FLAG_KEY_FRAME, PACKET_FLAG_SESSION, ScrcpyLaunchConfig,
    };
    use cua_devices_android::scrcpy::session::ScrcpyV4Session;
    use cua_targets::{PHONE_TEXT_TOOL, TargetToolRunner as _};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct TestMockAdb {
        calls: Arc<Mutex<Vec<Vec<String>>>>,
        handler: Arc<dyn Fn(&[String]) -> Result<AdbCommandOutput, AndroidError> + Send + Sync>,
    }

    impl TestMockAdb {
        fn new(
            handler: impl Fn(&[String]) -> Result<AdbCommandOutput, AndroidError>
            + Send
            + Sync
            + 'static,
        ) -> (AndroidAdbClient, Arc<Mutex<Vec<Vec<String>>>>) {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let exec = Arc::new(Self {
                calls: Arc::clone(&calls),
                handler: Arc::new(handler),
            });
            (AndroidAdbClient::with_executor(exec), calls)
        }
    }

    impl AdbExecutor for TestMockAdb {
        fn run_adb<'a>(
            &'a self,
            args: &'a [String],
            _stdin: Option<&'a [u8]>,
            _timeout: Duration,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
            let owned = args.to_vec();
            Box::pin(async move {
                self.calls.lock().unwrap().push(owned.clone());
                (self.handler)(&owned)
            })
        }
    }

    fn ok_adb(stdout: &str) -> Result<AdbCommandOutput, AndroidError> {
        Ok(AdbCommandOutput {
            status_code: Some(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: String::new(),
            stdout_exceeded_limit: false,
        })
    }

    async fn spawn_dual_socket_mock(
        drop_after_first_ctrl_read: bool,
    ) -> (
        std::net::SocketAddr,
        Arc<Mutex<Vec<Vec<u8>>>>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let pkts = Arc::new(Mutex::new(Vec::new()));
        let pkts_bg = Arc::clone(&pkts);
        let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let Ok((mut vs, _)) = listener.accept().await else {
                return;
            };
            let _ = vs.set_nodelay(true);
            let _ = vs.write_all(&[0x00]).await;
            let Ok((mut cs, _)) = listener.accept().await else {
                return;
            };
            let _ = cs.set_nodelay(true);

            let mut hdr = vec![0u8; 68];
            hdr[..9].copy_from_slice(b"MockPhone");
            hdr[64..68].copy_from_slice(b"h264");
            let _ = vs.write_all(&hdr).await;

            let mut sess = [0u8; 12];
            sess[0..8].copy_from_slice(&(PACKET_FLAG_SESSION | 1080u64).to_be_bytes());
            sess[8..12].copy_from_slice(&2400u32.to_be_bytes());
            let _ = vs.write_all(&sess).await;

            let sps = vec![
                0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2a, 0x00, 0x00, 0x00, 0x01, 0x68, 0xee,
            ];
            let mut cfg_hdr = [0u8; 12];
            cfg_hdr[0..8].copy_from_slice(&PACKET_FLAG_CONFIG.to_be_bytes());
            cfg_hdr[8..12].copy_from_slice(&(sps.len() as u32).to_be_bytes());
            let _ = vs.write_all(&cfg_hdr).await;
            let _ = vs.write_all(&sps).await;

            let idr = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x01];
            let mut key_hdr = [0u8; 12];
            key_hdr[0..8].copy_from_slice(&(PACKET_FLAG_KEY_FRAME | 1000u64).to_be_bytes());
            key_hdr[8..12].copy_from_slice(&(idr.len() as u32).to_be_bytes());
            let _ = vs.write_all(&key_hdr).await;
            let _ = vs.write_all(&idr).await;

            let mut buf = [0u8; 4096];
            loop {
                tokio::select! {
                    biased;
                    _ = &mut kill_rx => break,
                    n = cs.read(&mut buf) => {
                        match n {
                            Ok(0) | Err(_) => break,
                            Ok(read_n) => {
                                pkts_bg.lock().unwrap().push(buf[..read_n].to_vec());
                                if drop_after_first_ctrl_read {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            drop(cs);
            drop(vs);
        });
        (addr, pkts, kill_tx)
    }

    #[test]
    fn key_mapping_distinguishes_backspace_and_forward_delete() {
        assert_eq!(map_skydive_key_to_android("backspace"), "KEYCODE_DEL");
        assert_eq!(map_skydive_key_to_android("del"), "KEYCODE_DEL");
        assert_eq!(map_skydive_key_to_android("delete"), "KEYCODE_FORWARD_DEL");
        assert_eq!(
            map_skydive_key_to_android("forward_del"),
            "KEYCODE_FORWARD_DEL"
        );
    }

    #[tokio::test]
    async fn unified_r2_ce1_ce2_ce3_surface_and_byok_through_single_device_runtime() {
        // --- CE2: Unacked clipboard paste fails honestly in BOTH Mosaic surface AND BYOK bridge ---
        let (addr_ce2, _pkts_ce2, _kill_ce2) = spawn_dual_socket_mock(false).await;
        let (adb_ce2, adb_calls_ce2) = TestMockAdb::new(|args| {
            if args.first().map(String::as_str) == Some("devices") {
                return ok_adb("List of devices attached\nUNI_01\tdevice model:Mi14\n");
            }
            if args.iter().any(|a| a == "size") {
                return ok_adb("Physical size: 1080x2400\n");
            }
            if args.iter().any(|a| a == "power") {
                return ok_adb("Display Power: state=ON\nmWakefulness=Awake\n");
            }
            ok_adb("")
        });
        let sess_ce2 = Arc::new(
            ScrcpyV4Session::connect_dual_socket_tcp(
                "UNI_01",
                addr_ce2,
                ScrcpyLaunchConfig::active_control(),
                Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
            .expect("connect mock"),
        );
        let adapter_ce2 = Arc::new(AndroidDeviceAdapter::with_adb_client_and_config(
            adb_ce2.clone(),
            AndroidAdapterConfig {
                text_ack_timeout_ms: 60,
                ..AndroidAdapterConfig::default()
            },
        ));
        adapter_ce2.attach_scrcpy_session_for_test("phone:UNI_01", "UNI_01", adb_ce2, Arc::clone(&sess_ce2));
        let rt_handle = PhoneRuntimeHandle::from_android_adapter(Arc::clone(&adapter_ce2));
        rt_handle
            .in_process_runtime()
            .unwrap()
            .refresh_adapter("android-phone", CancellationToken::new())
            .await
            .expect("refresh");

        // 1. BYOK phone_text via unified DeviceRuntimePhoneBridge MUST return ok:false, acked:false!
        let byok = AndroidPhoneAdapter::from_runtime_bridge(Arc::new(
            DeviceRuntimePhoneBridge::new(rt_handle.clone()),
        ));
        let byok_res = byok
            .invoke(
                PHONE_TEXT_TOOL,
                json!({"serial": "UNI_01", "text": "中文未确认"}),
                CancellationToken::new(),
            )
            .await
            .expect("phone_text structured receipt");
        assert_eq!(byok_res["ok"], json!(false), "BYOK must NOT return ok:true on unacked paste: {byok_res}");
        assert_eq!(byok_res["acked"], json!(false));
        assert_eq!(byok_res["error_code"], json!("clipboard_paste_unacked"));

        // 2. Mosaic AndroidPhoneSource::control() MUST return Err("clipboard_paste_unacked")!
        let src = AndroidPhoneSource::spawn_with_runtime(
            "phone:UNI_01",
            Some("UniPhone".to_owned()),
            SurfaceRotation::Deg0,
            rt_handle.clone(),
            Duration::from_secs(60),
            false,
        )
        .expect("spawn source");
        let ctrl = src.control().expect("writable control");
        let surf_err = ctrl
            .execute(
                SurfaceAction::Text {
                    text: "中文表面未确认".to_owned(),
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect_err("Mosaic SurfaceAction::Text must fail on unacked clipboard paste");
        assert_eq!(surf_err.code, "clipboard_paste_unacked");

        // 3. A01 CLI + Operator mutual exclusion on the SAME DeviceRuntime lease domain!
        let rt = rt_handle.in_process_runtime().unwrap();
        let cli_lease = rt
            .claim(&["phone:UNI_01".to_owned()], "kikidive-cli-owner", false)
            .expect("CLI acquires lease");
        let conflict = ctrl
            .execute(
                SurfaceAction::Key {
                    key: "Back".to_owned(),
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect_err("concurrent Mosaic/Operator write while CLI holds lease MUST fail");
        assert_eq!(conflict.code, "human_takeover_active");
        rt.release_lease(cli_lease.lease_id)
            .await
            .expect("release CLI lease");

        // After CLI releases lease, Mosaic write succeeds cleanly!
        let ok_key = ctrl
            .execute(
                SurfaceAction::Key {
                    key: "Back".to_owned(),
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect("write succeeds after lease release");
        assert!(ok_key.accepted);

        assert!(
            adb_calls_ce2
                .lock()
                .unwrap()
                .iter()
                .all(|a| !a.windows(2).any(|w| w[0] == "shell" && w[1] == "input")),
            "unified runtime path must dispatch over scrcpy without adb shell input"
        );
        src.shutdown().await;
        sess_ce2.shutdown().await;

        // --- CE1: Mid-flight chunked ASCII failure must NEVER replay prefix over ADB ---
        let (addr_ce1, _pkts_ce1, _kill_ce1) = spawn_dual_socket_mock(true).await;
        let (adb_ce1, adb_calls_ce1) = TestMockAdb::new(|args| {
            if args.first().map(String::as_str) == Some("devices") {
                return ok_adb("List of devices attached\nCE1_01\tdevice model:Mi14\n");
            }
            if args.iter().any(|a| a == "size") {
                return ok_adb("Physical size: 1080x2400\n");
            }
            ok_adb("")
        });
        let sess_ce1 = Arc::new(
            ScrcpyV4Session::connect_dual_socket_tcp(
                "CE1_01",
                addr_ce1,
                ScrcpyLaunchConfig::active_control(),
                Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
            .expect("connect ce1"),
        );
        let adapter_ce1 = Arc::new(AndroidDeviceAdapter::with_adb_client(adb_ce1.clone()));
        adapter_ce1.attach_scrcpy_session_for_test("phone:CE1_01", "CE1_01", adb_ce1, Arc::clone(&sess_ce1));
        let rt_ce1 = PhoneRuntimeHandle::from_android_adapter(adapter_ce1);
        rt_ce1
            .in_process_runtime()
            .unwrap()
            .refresh_adapter("android-phone", CancellationToken::new())
            .await
            .expect("refresh ce1");
        let long_ascii = "A".repeat(700); // > 300B chunk size -> forces >= 3 chunks
        let ce1_receipt = rt_ce1
            .execute_steps(
                "CE1_01",
                "ce1-owner",
                vec![ActionStep::Type {
                    text: long_ascii,
                    submit: false,
                }],
                CancellationToken::new(),
            )
            .await
            .expect("ce1 receipt");
        assert_eq!(
            ce1_receipt.delivery_status,
            DeliveryStatus::Unknown,
            "CE1 mid-flight chunk failure must return Unknown, got {ce1_receipt:?}"
        );
        assert!(
            adb_calls_ce1
                .lock()
                .unwrap()
                .iter()
                .all(|a| !a.windows(2).any(|w| w[0] == "shell" && w[1] == "input")),
            "CE1 must NEVER replay already-dispatched ASCII prefix over ADB"
        );
        sess_ce1.shutdown().await;

        // --- CE3: Severed control socket with held pointer returns release_unconfirmed ---
        let (addr_ce3, _pkts_ce3, kill_ce3) = spawn_dual_socket_mock(false).await;
        let (adb_ce3, _) = TestMockAdb::new(|args| {
            if args.first().map(String::as_str) == Some("devices") {
                return ok_adb("List of devices attached\nCE3_01\tdevice model:Mi14\n");
            }
            if args.iter().any(|a| a == "size") {
                return ok_adb("Physical size: 1080x2400\n");
            }
            ok_adb("")
        });
        let sess_ce3 = Arc::new(
            ScrcpyV4Session::connect_dual_socket_tcp(
                "CE3_01",
                addr_ce3,
                ScrcpyLaunchConfig::active_control(),
                Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
            .expect("connect ce3"),
        );
        let adapter_ce3 = Arc::new(AndroidDeviceAdapter::with_adb_client(adb_ce3.clone()));
        adapter_ce3.attach_scrcpy_session_for_test("phone:CE3_01", "CE3_01", adb_ce3, Arc::clone(&sess_ce3));
        let rt_ce3 = PhoneRuntimeHandle::from_android_adapter(adapter_ce3);
        rt_ce3
            .in_process_runtime()
            .unwrap()
            .refresh_adapter("android-phone", CancellationToken::new())
            .await
            .expect("refresh ce3");

        // Hold pointer 0 down as `ce3-owner` through the authoritative DeviceRuntime, then
        // sever server sockets before releasing!
        let rt_inner = rt_ce3.in_process_runtime().unwrap();
        let snap_ce3 = rt_inner.snapshot(&CatalogScope::default());
        let rec_ce3 = snap_ce3
            .records
            .iter()
            .find(|r| r.key == "phone:CE3_01")
            .expect("CE3_01 record");
        let binding_ce3 = Binding {
            runtime_instance: snap_ce3.runtime_instance,
            key: rec_ce3.key.clone(),
            connection_generation: rec_ce3.connection.generation,
            geometry_rev: rec_ce3.geometry.as_ref().map_or(1, |g| g.rev.max(1)),
        };
        let lease_ce3 = rt_inner
            .claim(std::slice::from_ref(&rec_ce3.key), "ce3-owner", false)
            .expect("claim ce3");
        let down_res = rt_inner
            .act(
                ActionEnvelope {
                    binding: binding_ce3.clone(),
                    lease_epoch: lease_ce3.epoch,
                    lease_id: Some(lease_ce3.lease_id),
                    owner_id: "ce3-owner".to_owned(),
                    frame_ref: None,
                    call_id: "ce3-down".to_owned(),
                    coordinate_mode: CoordinateMode::TargetPixels,
                    steps: vec![ActionStep::MouseDown {
                        x: Some(500.0),
                        y: Some(1000.0),
                        button: cua_contract::MouseButton::Left,
                    }],
                    observe_after: false,
                    override_soft_takeover: false,
                },
                CancellationToken::new(),
            )
            .await
            .expect("ce3 down act");
        assert_eq!(down_res.delivery_status, DeliveryStatus::Accepted);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = kill_ce3.send(());
        tokio::time::sleep(Duration::from_millis(80)).await;

        let ce3_res = rt_inner
            .act(
                ActionEnvelope {
                    binding: binding_ce3,
                    lease_epoch: lease_ce3.epoch,
                    lease_id: Some(lease_ce3.lease_id),
                    owner_id: "ce3-owner".to_owned(),
                    frame_ref: None,
                    call_id: "ce3-release".to_owned(),
                    coordinate_mode: CoordinateMode::TargetPixels,
                    steps: vec![ActionStep::ReleaseAll],
                    observe_after: false,
                    override_soft_takeover: false,
                },
                CancellationToken::new(),
            )
            .await;
        let _ = rt_inner.release_lease(lease_ce3.lease_id).await;
        let saw_unconfirmed = match ce3_res {
            Ok(r) => {
                r.delivery_status == DeliveryStatus::Unknown
                    && r.error_code.as_deref() == Some("release_unconfirmed")
            }
            Err(e) => e.to_string().contains("release_unconfirmed"),
        };
        assert!(saw_unconfirmed, "CE3 severed socket ReleaseAll must report release_unconfirmed");
        sess_ce3.shutdown().await;
    }

    #[tokio::test]
    async fn unified_r2_a01_auto_ambiguity_does_not_pick_first_and_disconnect_does_not_drift() {
        let (adb, _) = TestMockAdb::new(|args| {
            if args.first().map(String::as_str) == Some("devices") {
                return ok_adb(
                    "List of devices attached\nPHONE_A\tdevice model:Mi12S\nPHONE_B\tdevice model:Mi14\n",
                );
            }
            if args.iter().any(|a| a == "size") {
                return ok_adb("Physical size: 1080x2400\n");
            }
            ok_adb("")
        });
        let adapter = Arc::new(AndroidDeviceAdapter::with_adb_client(adb));
        let rt_handle = PhoneRuntimeHandle::from_android_adapter(adapter);

        let src = AndroidPhoneSource::spawn_with_runtime(
            "phone:auto",
            Some("AutoPhone".to_owned()),
            SurfaceRotation::Deg0,
            rt_handle,
            Duration::from_millis(50),
            true,
        )
        .expect("spawn auto source");

        let mut rx = src.latest();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut saw_ambiguous = false;
        while tokio::time::Instant::now() < deadline {
            if let TileState::Offline { ref reason, .. } = **rx.borrow()
                && reason.contains("ambiguous")
            {
                saw_ambiguous = true;
                break;
            }
            if tokio::time::timeout(Duration::from_millis(200), rx.changed())
                .await
                .is_err()
            {
                break;
            }
        }
        assert!(
            saw_ambiguous,
            "phone:auto with 2 online phones MUST report ambiguous offline instead of picking first phone"
        );
        src.shutdown().await;
    }

    #[tokio::test]
    async fn unified_r2_a01_a04_a05_config_toml_ipc_clipboard_honesty_and_frame_dedup() {
        use cua_devices::ipc::DeviceIpcServer;
        use cua_devices_android::scrcpy::protocol::{ControlMsgType, DeviceMsgType};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        // 1. A01: `attach_for_config` discovers external resident daemon from `<dir>/config.toml`'s
        //    sibling `run/device-ipc.runtime.json` without ever touching legacy `deskdive.toml`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("config.toml");
        std::fs::write(&cfg_path, "version = 1\n").expect("write config.toml");

        let (adb, _) = TestMockAdb::new(|args| {
            if args.first().map(String::as_str) == Some("devices") {
                return ok_adb("List of devices attached\nIPC_PHONE_01\tdevice model:Mi14\n");
            }
            if args.iter().any(|a| a == "size") {
                return ok_adb("Physical size: 1080x2400\n");
            }
            ok_adb("")
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr_ack = listener.local_addr().expect("addr");
        let (_kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let Ok((mut vs, _)) = listener.accept().await else {
                return;
            };
            let _ = vs.set_nodelay(true);
            let _ = vs.write_all(&[0x00]).await;
            let Ok((mut cs, _)) = listener.accept().await else {
                return;
            };
            let _ = cs.set_nodelay(true);
            let mut hdr = vec![0u8; 68];
            hdr[..9].copy_from_slice(b"MockPhone");
            hdr[64..68].copy_from_slice(b"h264");
            let _ = vs.write_all(&hdr).await;
            let mut sess = [0u8; 12];
            sess[0..8].copy_from_slice(&(PACKET_FLAG_SESSION | 1080u64).to_be_bytes());
            sess[8..12].copy_from_slice(&2400u32.to_be_bytes());
            let _ = vs.write_all(&sess).await;

            loop {
                let mut typ = [0u8; 1];
                let n = tokio::select! {
                    biased;
                    _ = &mut kill_rx => break,
                    r = cs.read_exact(&mut typ) => r,
                };
                if n.is_err() {
                    break;
                }
                if typ[0] == ControlMsgType::SetClipboard as u8 {
                    let mut h = [0u8; 13];
                    if cs.read_exact(&mut h).await.is_err() {
                        break;
                    }
                    let seq = u64::from_be_bytes(h[0..8].try_into().unwrap());
                    let len = u32::from_be_bytes(h[9..13].try_into().unwrap()) as usize;
                    let mut body = vec![0u8; len];
                    if cs.read_exact(&mut body).await.is_err() {
                        break;
                    }
                    let mut ack = [0u8; 9];
                    ack[0] = DeviceMsgType::AckClipboard as u8;
                    ack[1..9].copy_from_slice(&seq.to_be_bytes());
                    let _ = cs.write_all(&ack).await;
                } else if typ[0] == ControlMsgType::GetClipboard as u8 {
                    let mut rest = [0u8; 1];
                    if cs.read_exact(&mut rest).await.is_err() {
                        break;
                    }
                    let resp = [DeviceMsgType::Clipboard as u8, 0, 0, 0, 0];
                    let _ = cs.write_all(&resp).await;
                } else {
                    break;
                }
            }
        });

        let sess_ack = Arc::new(
            ScrcpyV4Session::connect_dual_socket_tcp(
                "IPC_PHONE_01",
                addr_ack,
                ScrcpyLaunchConfig::active_control(),
                Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
            .expect("connect mock scrcpy"),
        );
        let mut fast_cfg = cua_devices::AndroidAdapterConfig::default();
        fast_cfg.humanize_profile = cua_devices_android::input::HumanizeProfile::Fast;
        fast_cfg.clipboard_restore = cua_devices_android::input::ClipboardRestorePolicy::Off;
        let dev_adapter = Arc::new(AndroidDeviceAdapter::with_adb_client_and_config(
            adb.clone(),
            fast_cfg,
        ));
        dev_adapter.attach_scrcpy_session_for_test(
            "phone:IPC_PHONE_01",
            "IPC_PHONE_01",
            adb,
            Arc::clone(&sess_ack),
        );
        let daemon_rt = DeviceRuntime::new_in_memory();
        daemon_rt.register_android_adapter(Arc::clone(&dev_adapter));
        daemon_rt
            .refresh_adapter("android-phone", CancellationToken::new())
            .await
            .expect("discover IPC phone");

        let endpoint = format!(
            "\\\\.\\pipe\\kikidive-r2-a01-test-{}-{}",
            std::process::id(),
            CALL_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let server_cancel = CancellationToken::new();
        let server_handle = DeviceIpcServer::new(
            std::path::PathBuf::from(&endpoint),
            Arc::clone(&daemon_rt),
            server_cancel.clone(),
        )
        .with_host_control_token("r2-host-token")
        .spawn()
        .expect("spawn device IPC server");

        let rt_file = crate::device_runtime_file::resolve_device_runtime_file_path(&cfg_path);
        std::fs::create_dir_all(rt_file.parent().unwrap()).expect("mkdir run");
        std::fs::write(
            &rt_file,
            serde_json::to_string(&crate::device_runtime_file::DeviceIpcRuntimeDiscovery {
                schema_version: 1,
                endpoint: endpoint.clone(),
                protocol_version: 1,
                runtime_instance: daemon_rt.runtime_instance().to_string(),
                pid: std::process::id(),
                host_token: "r2-host-token".to_owned(),
            })
            .unwrap(),
        )
        .expect("write runtime discovery");

        let attached = PhoneRuntimeHandle::attach_for_config(&cfg_path, false);
        assert!(
            matches!(attached, PhoneRuntimeHandle::Ipc(_)),
            "attach_for_config must attach to external IPC daemon discovered from config.toml"
        );
        assert!(
            !tmp.path().join("deskdive.toml").exists(),
            "must never create or require legacy deskdive.toml"
        );

        // 2. A04 over real cross-process IPC: ACKed clipboard paste confirms protocol-level
        //    delivery — underlying IPC ActionReceipt returns DeliveryStatus::Accepted with no
        //    error_code, and BYOK phone_text returns ok=true, effect_confirmed=true, acked=true,
        //    delivery_status="confirmed".
        let ipc_receipt = attached
            .execute_steps(
                "IPC_PHONE_01",
                "ipc-a04-check",
                vec![ActionStep::Type {
                    text: "中文跨进程粘贴".to_owned(),
                    submit: false,
                }],
                CancellationToken::new(),
            )
            .await
            .expect("IPC execute_steps ACKed clipboard paste");
        assert_eq!(ipc_receipt.delivery_status, DeliveryStatus::Accepted);
        assert_eq!(ipc_receipt.error_code, None);

        let byok = AndroidPhoneAdapter::from_runtime_bridge(Arc::new(
            DeviceRuntimePhoneBridge::new(attached),
        ));
        let text_res = byok
            .invoke(
                PHONE_TEXT_TOOL,
                json!({"serial": "IPC_PHONE_01", "text": "中文跨进程粘贴"}),
                CancellationToken::new(),
            )
            .await
            .expect("BYOK phone_text structured receipt");
        assert_eq!(text_res["ok"], json!(true), "ACKed clipboard paste must return ok=true: {text_res}");
        assert_eq!(text_res["effect_confirmed"], json!(true));
        assert_eq!(text_res["acked"], json!(true));
        assert_eq!(text_res["delivery_status"], json!("confirmed"));
        assert!(
            text_res.get("error_code").is_none(),
            "ACKed clipboard paste must not include error_code: {text_res}"
        );

        // 3. A05: FramePublisher MUST NOT fabricate bumped `seq` or overwrite `received_at` when
        //    receiving an identical image & source_seq.
        let sid = SurfaceId::new("phone:IPC_PHONE_01");
        let dom = ControlDomain::new("android:IPC_PHONE_01");
        let (tx, rx) = watch::channel(Arc::new(TileState::Starting));
        let mut pubr = FramePublisher::new(&sid, &dom, SurfaceRotation::Deg0, &tx);
        let img1 = RgbaImage::from_pixel(16, 16, image::Rgba([10, 20, 30, 255]));
        pubr.publish_live("IPC_PHONE_01", img1.clone(), (1080, 2400), Some(7), Some(1));
        let first = match &**rx.borrow() {
            TileState::Live(f) => Arc::clone(f),
            other => panic!("expected Live, got {other:?}"),
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        pubr.publish_live("IPC_PHONE_01", img1, (1080, 2400), Some(7), Some(1));
        let after_dup = match &**rx.borrow() {
            TileState::Live(f) => Arc::clone(f),
            other => panic!("expected Live, got {other:?}"),
        };
        assert_eq!(after_dup.seq, first.seq, "duplicate frame must NOT bump seq");
        assert_eq!(
            after_dup.received_at, first.received_at,
            "duplicate frame must NOT fabricate new received_at"
        );

        let img2 = RgbaImage::from_pixel(16, 16, image::Rgba([90, 80, 70, 255]));
        pubr.publish_live("IPC_PHONE_01", img2, (1080, 2400), Some(8), Some(1));
        let second = match &**rx.borrow() {
            TileState::Live(f) => Arc::clone(f),
            other => panic!("expected Live, got {other:?}"),
        };
        assert_eq!(second.seq, 8, "changed frame must advance seq");

        server_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server_handle).await;
        sess_ack.shutdown().await;
    }
}
