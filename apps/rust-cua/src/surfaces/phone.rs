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
use cua_devices_android::input::resolve_physical_touch_dims;
use cua_devices_android::scrcpy::session::LatestDecodedFrame;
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
    format!("{prefix}-{}-{seq}", uuid::Uuid::new_v4().simple())
}

/// Authoritative handle to the single `cua-devices` phone runtime — either the in-process
/// resident daemon's [`DeviceRuntime`], a cross-process [`DeviceIpcClient`], or a unified
/// [`cua_devices::host::DeviceHost`] (Owned under the per-user domain lock or Attached).
#[derive(Clone)]
pub enum PhoneRuntimeHandle {
    InProcess(Arc<DeviceRuntime>),
    Ipc(Arc<DeviceIpcClient>),
    Host(Arc<cua_devices::host::DeviceHost>),
}

impl PhoneRuntimeHandle {
    /// Resolves the authoritative phone runtime via `DeviceHost::open_or_attach` in strict order:
    /// 1. In-process resident daemon `DeviceRuntime` (`shared_device_runtime_for_config`),
    /// 2. Live physical-domain owner attached over IPC (`DeviceHostMode::Attached`),
    /// 3. Sole physical-domain owner under the per-user lock (`DeviceHostMode::Owned`).
    ///
    /// Never silently constructs a lock-free second owner when another owner holds the
    /// domain lock or IPC attach fails (R6-01 / D4).
    pub async fn open_or_attach_for_config(
        config_path: Option<&std::path::Path>,
    ) -> Result<Self, DeviceError> {
        if let Some(rt) = crate::resident_daemon::shared_device_runtime_for_config(config_path) {
            return Ok(Self::InProcess(rt));
        }
        let cfg_path = match config_path {
            Some(explicit) => explicit.to_path_buf(),
            None => {
                let cfg_dir = deskdive::config::default_config_dir()
                    .unwrap_or_else(|| std::path::PathBuf::from("."));
                deskdive::config::resolve_readable_config_toml(&cfg_dir)
                    .map(|(p, _)| p)
                    .unwrap_or_else(|| cfg_dir.join(deskdive::config::PRIMARY_CONFIG_FILE_NAME))
            }
        };
        let install_shared = config_path.is_none()
            || crate::resident_daemon::shared_device_runtime().is_none();
        Self::open_or_attach_with_config(&cfg_path, install_shared).await
    }

    /// Attaches to an external resident daemon or acquires the single per-user physical-domain
    /// lock via [`cua_devices::host::DeviceHost::open_or_attach`].
    pub async fn open_or_attach_with_config(
        cfg_path: &std::path::Path,
        install_shared: bool,
    ) -> Result<Self, DeviceError> {
        if let Some(rt) = crate::resident_daemon::shared_device_runtime_for_config(Some(cfg_path)) {
            return Ok(Self::InProcess(rt));
        }
        let cfg_owned = cfg_path.to_path_buf();
        let discovery_path = crate::device_runtime_file::resolve_device_runtime_file_path(cfg_path);
        let lock_base_path =
            crate::device_runtime_file::resolve_device_host_lock_base_override();
        let ipc_endpoint = lock_base_path.as_ref().map(|lock_base| {
            let suffix = uuid::Uuid::new_v4().simple();
            if cfg!(windows) {
                format!(r"\\.\pipe\kiki-dive-device-isolated-{suffix}")
            } else {
                lock_base
                    .with_file_name(format!("device-ipc-{suffix}.sock"))
                    .to_string_lossy()
                    .into_owned()
            }
        });
        let host_cfg = cua_devices::host::DeviceHostConfig {
            lock_base_path,
            discovery_path: Some(discovery_path),
            config_path: Some(cfg_owned.clone()),
            ipc_endpoint,
            on_owner_dispose: Some(Arc::new(
                crate::resident_daemon::clear_shared_device_runtime_if_instance,
            )),
            ..cua_devices::host::DeviceHostConfig::default()
        };
        let host = cua_devices::host::DeviceHost::open_or_attach(
            move |instance, runtime_config| {
                let rt = crate::resident_daemon::build_device_runtime_for_host_closure(
                    instance,
                    runtime_config,
                    &cfg_owned,
                );
                if install_shared {
                    crate::resident_daemon::install_shared_device_runtime_for_config(
                        Arc::clone(&rt),
                        Some(cfg_owned),
                    );
                }
                rt
            },
            host_cfg,
        )
        .await?;
        Ok(Self::Host(Arc::new(host)))
    }

    /// Deterministically disposes an owned/attached [`DeviceHost`] when this handle wraps one.
    pub async fn dispose(&self) {
        if let Self::Host(host) = self {
            let _ = host.dispose().await;
        }
    }

    /// Returns `true` when this handle operates over cross-process device IPC (either direct
    /// [`Self::Ipc`] or [`Self::Host`] in `Attached` mode).
    #[must_use]
    pub fn is_ipc(&self) -> bool {
        match self {
            Self::InProcess(_) => false,
            Self::Ipc(_) => true,
            Self::Host(host) => host.ipc_client().is_some(),
        }
    }

    /// Returns an automation-scoped [`DeviceIpcClient`] (no `host_token` attached;
    /// `DeviceIpcClient::act` sends `ActorOrigin::Agent` so automation never impersonates
    /// trusted human host controls, D3).
    fn ipc_client_agent(&self) -> Option<DeviceIpcClient> {
        match self {
            Self::InProcess(_) => None,
            Self::Ipc(client) => Some((**client).clone()),
            Self::Host(host) => host.ipc_client().cloned(),
        }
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
            Self::Host(host) => host.runtime(),
        }
    }

    pub async fn discover_phone_records(&self, cancel: CancellationToken) -> Result<Vec<TargetRecord>, DeviceError> {
        Ok(self
            .catalog_records(true, cancel)
            .await?
            .into_iter()
            .filter(|r| r.kind == DeviceKind::AndroidPhone)
            .collect())
    }

    pub(crate) async fn catalog_records(
        &self,
        refresh_phones: bool,
        cancel: CancellationToken,
    ) -> Result<Vec<TargetRecord>, DeviceError> {
        if let Some(rt) = self.in_process_runtime() {
            if refresh_phones {
                let _ = rt.refresh_adapter("android-phone", cancel).await;
            }
            return Ok(rt.snapshot(&CatalogScope::default()).records);
        }
        let client = self.ipc_client_agent().ok_or_else(|| {
            DeviceError::AdapterFailure {
                message: "phone runtime handle has neither in-process runtime nor IPC client".into(),
            }
        })?;
        if refresh_phones {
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
        }
        Ok(client.snapshot(CatalogScope::default()).await?.records)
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
        if let Some(rt) = self.in_process_runtime() {
            rt.lifecycle(req, cancel.clone()).await?;
            let records = self.discover_phone_records(cancel).await?;
            return find_phone_record(&records, address).cloned().ok_or_else(|| {
                DeviceError::TargetNotFound {
                    target: format!("phone:{address}"),
                }
            });
        }
        let client = self.ipc_client_agent().ok_or_else(|| {
            DeviceError::AdapterFailure {
                message: "phone runtime handle has neither in-process runtime nor IPC client".into(),
            }
        })?;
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

    pub async fn ensure_connected_record(
        &self,
        target_or_serial: &str,
        cancel: CancellationToken,
    ) -> Result<(uuid::Uuid, TargetRecord), DeviceError> {
        self.connected_record(target_or_serial, cancel, true).await
    }

    async fn connected_record(
        &self,
        target_or_serial: &str,
        cancel: CancellationToken,
        allow_connect: bool,
    ) -> Result<(uuid::Uuid, TargetRecord), DeviceError> {
        let key = normalize_phone_target_key(target_or_serial);
        let snap = if let Some(rt) = self.in_process_runtime() {
            let s = rt.snapshot(&CatalogScope::default());
            if allow_connect && find_phone_record(&s.records, target_or_serial).is_none() {
                let _ = rt.refresh_adapter("android-phone", cancel.clone()).await;
                rt.snapshot(&CatalogScope::default())
            } else {
                s
            }
        } else {
            let client = self.ipc_client_agent().ok_or_else(|| {
                DeviceError::AdapterFailure {
                    message: "phone runtime handle has neither in-process runtime nor IPC client".into(),
                }
            })?;
            client.snapshot(CatalogScope::default()).await?
        };
        if let Some(rec) = find_phone_record(&snap.records, target_or_serial)
            && rec.presence == TargetPresence::Online
            && rec.connection.phase == ConnectionPhase::Ready
            && rec.geometry.is_some()
        {
            return Ok((snap.runtime_instance, rec.clone()));
        }
        if !allow_connect {
            return Err(DeviceError::StaleObservation {
                reason: format!("original phone connection '{key}' is unavailable for release"),
            });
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
        if let Some(rt) = self.in_process_runtime() {
            rt.lifecycle(req, cancel).await?;
            let snap2 = rt.snapshot(&CatalogScope::default());
            let rec = find_phone_record(&snap2.records, target_or_serial)
                .cloned()
                .ok_or_else(|| DeviceError::TargetNotFound { target: key })?;
            return Ok((snap2.runtime_instance, rec));
        }
        let client = self.ipc_client_agent().ok_or_else(|| {
            DeviceError::AdapterFailure {
                message: "phone runtime handle has neither in-process runtime nor IPC client".into(),
            }
        })?;
        client.lifecycle(req).await?;
        let snap2 = client.snapshot(CatalogScope::default()).await?;
        let rec = find_phone_record(&snap2.records, target_or_serial)
            .cloned()
            .ok_or_else(|| DeviceError::TargetNotFound { target: key })?;
        Ok((snap2.runtime_instance, rec))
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
        if let Some(rt) = self.in_process_runtime() {
            return rt.observe(&rec.key, options, cancel).await;
        }
        let client = self.ipc_client_agent().ok_or_else(|| {
            DeviceError::AdapterFailure {
                message: "phone runtime handle has neither in-process runtime nor IPC client".into(),
            }
        })?;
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

    /// Executes `steps` strictly through the single authoritative `DeviceRuntime` (or
    /// `DeviceIpcClient`): `claim` -> `act(ActionEnvelope)` -> `release_lease`.
    pub async fn execute_steps(
        &self,
        target_or_serial: &str,
        owner_id: &str,
        steps: Vec<ActionStep>,
        cancel: CancellationToken,
    ) -> Result<ActionReceipt, DeviceError> {
        self.execute_steps_with_lease_mode(target_or_serial, owner_id, false, steps, cancel)
            .await
    }

    /// Executes `steps` strictly through the single authoritative `DeviceRuntime` (or
    /// `DeviceIpcClient`).
    ///
    /// - When `borrow_existing_lease == false` (standalone CLI/chat): acquires an
    ///   ephemeral lease (`claim`), dispatches `act`, and releases via `release_lease`.
    /// - When `borrow_existing_lease == true` (inside an outer Operator v2 task holding
    ///   `operator:<task_id>`): dispatches `act` with `lease_id: None, lease_epoch: 0`
    ///   so `DeviceRuntime` borrows the outer active write grant without re-claiming or
    ///   prematurely releasing it.
    pub async fn execute_steps_with_lease_mode(
        &self,
        target_or_serial: &str,
        owner_id: &str,
        borrow_existing_lease: bool,
        steps: Vec<ActionStep>,
        cancel: CancellationToken,
    ) -> Result<ActionReceipt, DeviceError> {
        self.execute_steps_with_binding(
            target_or_serial,
            owner_id,
            borrow_existing_lease,
            None,
            None,
            steps,
            cancel,
        )
        .await
    }

    /// Executes `steps` with optional tile-frame geometry binding verification (R4-11).
    /// When `observed_binding` or `observed_dims` is supplied (coordinate actions), verifies
    /// the live device geometry still matches the tile frame the coordinates were unprojected
    /// from and passes `observed_binding` directly instead of silently rebinding to a rotated
    /// geometry. `ReleaseAll` callers pass `None` so cleanup always succeeds.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_steps_with_binding(
        &self,
        target_or_serial: &str,
        owner_id: &str,
        borrow_existing_lease: bool,
        observed_binding: Option<Binding>,
        observed_dims: Option<(u32, u32)>,
        steps: Vec<ActionStep>,
        cancel: CancellationToken,
    ) -> Result<ActionReceipt, DeviceError> {
        let release = matches!(steps.as_slice(), [ActionStep::ReleaseAll]);
        let confirmation = steps.iter().any(|step| matches!(step, ActionStep::ConfirmPaste { .. }));
        let (runtime_instance, rec) = self
            .connected_record(target_or_serial, cancel.clone(), !release && !confirmation)
            .await?;
        let canonical = rec.key.clone();
        // R4-11: Check BOTH live decoded scrcpy video geometry (when in-process) AND catalog
        // geometry so a rotation that already happened in scrcpy before catalog refresh is caught!
        let live_scrcpy_geom = self
            .in_process_runtime()
            .and_then(|rt| rt.android_adapter())
            .and_then(|a| a.active_scrcpy_session(&canonical))
            .filter(|s| !s.is_closed())
            .map(|s| s.video_geometry());
        let catalog_geom_rev = rec.geometry.as_ref().map_or(0, |g| g.rev);
        let live_dims = rec.geometry.as_ref().map(|g| {
            live_scrcpy_geom.map_or(g.source_px, |vg| {
                resolve_physical_touch_dims(g.source_px, (vg.width, vg.height))
            })
        });
        let live_geom_rev = live_scrcpy_geom.map_or(catalog_geom_rev, |vg| {
            catalog_geom_rev.max(u32::try_from(vg.geometry_rev).unwrap_or(u32::MAX))
        });
        if !release && let Some(expected_dims) = observed_dims
            && let Some(actual_dims) = live_dims
            && actual_dims != (0, 0)
            && actual_dims != expected_dims
        {
            return Err(DeviceError::StaleObservation {
                reason: format!(
                    "phone '{}' geometry changed from {}x{} to {}x{}; refresh required before clicking",
                    canonical,
                    expected_dims.0,
                    expected_dims.1,
                    actual_dims.0,
                    actual_dims.1
                ),
            });
        }
        let binding = if let Some(mut obs_binding) = observed_binding {
            if release {
                // Keep the original runtime, key and generation; only geometry is irrelevant.
                obs_binding.geometry_rev = catalog_geom_rev;
            } else if obs_binding.geometry_rev > 0 && obs_binding.geometry_rev != live_geom_rev {
                return Err(DeviceError::StaleObservation {
                    reason: format!(
                        "phone '{}' geometry_rev advanced from {} to {}; refresh required before clicking",
                        canonical, obs_binding.geometry_rev, live_geom_rev
                    ),
                });
            }
            obs_binding
        } else {
            Binding {
                runtime_instance,
                key: canonical.clone(),
                connection_generation: rec.connection.generation,
                // DeviceRuntime validates the catalog ticket even for ReleaseAll.
                geometry_rev: catalog_geom_rev,
            }
        };

        let envelope = ActionEnvelope {
            binding,
            lease_epoch: if borrow_existing_lease { 0 } else { rec.control.epoch },
            lease_id: None,
            owner_id: owner_id.to_owned(),
            frame_ref: None,
            call_id: next_call_id("phone-act"),
            coordinate_mode: CoordinateMode::TargetPixels,
            steps,
            observe_after: false,
            override_human_takeover: None,
        };
        self.dispatch_agent_action(envelope, cancel).await
    }

    /// CLI, BYOK and tiles use the same write authority for Type and explicit paste confirmation.
    pub(crate) async fn dispatch_agent_action(
        &self,
        envelope: ActionEnvelope,
        cancel: CancellationToken,
    ) -> Result<ActionReceipt, DeviceError> {
        // D3: Automation phone actions explicitly run as `ActorOrigin::Agent` (`rt.act` /
        // `client.act` with host_token stripped) so they NEVER bypass manual locks.
        if let Some(rt) = self.in_process_runtime() {
            return rt
                .act_with_origin(envelope, cancel, cua_devices::ActorOrigin::Agent)
                .await;
        }
        let client = self.ipc_client_agent().ok_or_else(|| {
            DeviceError::AdapterFailure {
                message: "phone runtime handle has neither in-process runtime nor IPC client".into(),
            }
        })?;
        client
            .act_with_origin(envelope, cua_devices::ActorOrigin::Agent)
            .await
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

pub(crate) fn strip_phone_prefix(key: &str) -> &str {
    super::plan::strip_prefix_ascii_ci(key, "phone:")
        .or_else(|| super::plan::strip_prefix_ascii_ci(key, "android:"))
        .unwrap_or(key)
}

/// Deterministically picks one online Android phone serial for `phone:auto` when one or
/// more devices are online: prefers an already-ready (`ConnectionPhase::Ready`) device,
/// then sorts stably by serial/key to avoid random jitter across polls.
#[must_use]
pub(crate) fn select_auto_phone_serial(records: &[TargetRecord]) -> Option<String> {
    records
        .iter()
        .filter(|r| r.kind == DeviceKind::AndroidPhone && r.presence == TargetPresence::Online)
        .filter_map(|r| {
            let serial = match r.input_domains.as_slice() {
                [cua_contract::PhysicalDomainKey::Phone(serial)] => serial.as_str(),
                _ => strip_phone_prefix(&r.key),
            };
            (!serial.eq_ignore_ascii_case("auto") && !cua_devices_android::adb::is_wireless_tcp_address(serial))
                .then_some((r.connection.phase != ConnectionPhase::Ready, serial))
        })
        .min()
        .map(|(_, serial)| serial.to_owned())
}

pub(crate) fn find_phone_record<'a>(records: &'a [TargetRecord], target_or_serial: &str) -> Option<&'a TargetRecord> {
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
    let serial = strip_phone_prefix(&rec.key).to_owned();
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
    lease_owner_id: Option<String>,
}

impl DeviceRuntimePhoneBridge {
    #[must_use]
    pub fn new(runtime: PhoneRuntimeHandle) -> Self {
        Self {
            runtime,
            lease_owner_id: None,
        }
    }

    #[must_use]
    pub fn with_lease_owner(mut self, lease_owner_id: Option<String>) -> Self {
        self.lease_owner_id = lease_owner_id.filter(|s| !s.trim().is_empty());
        self
    }

    fn effective_owner_and_borrow(&self) -> (&str, bool) {
        match self.lease_owner_id.as_deref() {
            Some(owner) => (owner, true),
            None => ("byok-phone-tool", false),
        }
    }
}

/// Builds a unified [`AndroidPhoneAdapter`] backed by `runtime` when ADB is available on the host
/// (or when attached to an active daemon IPC / test runtime).
#[must_use]
pub fn build_unified_phone_adapter_if_available(
    runtime: PhoneRuntimeHandle,
    wireless_phones: Vec<String>,
) -> Option<AndroidPhoneAdapter> {
    build_unified_phone_adapter_with_owner_if_available(runtime, wireless_phones, None)
}

/// Same as [`build_unified_phone_adapter_if_available`], propagating an optional outer
/// `lease_owner_id` (e.g. `operator:<task_id>`) so BYOK phone tools borrow the outer
/// Operator v2 write lease instead of re-claiming and self-locking.
#[must_use]
pub fn build_unified_phone_adapter_with_owner_if_available(
    runtime: PhoneRuntimeHandle,
    wireless_phones: Vec<String>,
    lease_owner_id: Option<String>,
) -> Option<AndroidPhoneAdapter> {
    let available = if let Some(rt) = runtime.in_process_runtime() {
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
    } else {
        runtime.is_ipc()
    };
    if !available {
        return None;
    }
    let bridge = Arc::new(DeviceRuntimePhoneBridge::new(runtime).with_lease_owner(lease_owner_id));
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
        DeviceError::HumanTakeoverActive { domain, .. } => {
            TargetError::HumanTakeover { target_id: domain }
        }
        DeviceError::ResourceBusy { detail } => {
            TargetError::Transport(format!("resource_busy: {detail}"))
        }
        DeviceError::EmergencyStopLatched { epoch } => {
            TargetError::Transport(format!("emergency_stop_latched (epoch={epoch})"))
        }
        other => TargetError::Transport(other.to_string()),
    }
}

fn action_receipt_to_phone_receipt(receipt: ActionReceipt) -> PhoneActionReceipt {
    let confirmed = matches!(
        receipt.delivery_status,
        DeliveryStatus::Accepted | DeliveryStatus::ExecutedWithEvidence
    ) && receipt.error_code.is_none();
    if confirmed && receipt.cleanup_unconfirmed.is_none() {
        return PhoneActionReceipt::confirmed();
    }
    let delivery_status = match receipt.delivery_status {
        DeliveryStatus::NotDispatched => "not_dispatched",
        DeliveryStatus::Accepted => "accepted",
        DeliveryStatus::ExecutedWithEvidence => "executed_with_evidence",
        DeliveryStatus::Unknown => "uncertain_after_dispatch",
    };
    let mut message = receipt.error_message.unwrap_or(receipt.outcome);
    let fallback = if let Some(reason) = receipt.cleanup_unconfirmed {
        message = format!(
            "{delivery_status}, completed_steps={}: {message}; cleanup_unconfirmed: {reason}",
            receipt.completed_steps
        );
        "cleanup_unconfirmed"
    } else {
        "delivery_unconfirmed"
    };
    PhoneActionReceipt {
        ok: false,
        acked: confirmed,
        delivery_status: delivery_status.to_owned(),
        error_code: Some(receipt.error_code.unwrap_or_else(|| fallback.to_owned())),
        error_message: Some(message),
    }
}

fn map_device_err_to_surface(err: DeviceError) -> SurfaceError {
    match err {
        DeviceError::DeliveryUnknownAfterSend { message } => {
            SurfaceError::new("delivery_unknown_after_send", message).with_delivery(DeliveryStatus::Unknown)
        }
        DeviceError::Cancelled { reason } => SurfaceError::new("cancelled", reason),
        DeviceError::InvalidRequest { message } => SurfaceError::new("invalid_arguments", message),
        DeviceError::TargetNotFound { target } => SurfaceError::new("surface_offline", target),
        DeviceError::HumanTakeoverActive { domain, reason } => SurfaceError::new(
            "human_takeover_active",
            format!("human takeover active on {domain}: {reason}"),
        ),
        DeviceError::ResourceBusy { detail } => SurfaceError::new("resource_busy", detail),
        DeviceError::EmergencyStopLatched { epoch } => SurfaceError::new(
            "emergency_stop_latched",
            format!("emergency stop latched (epoch={epoch})"),
        ),
        DeviceError::StaleObservation { reason } => SurfaceError::new("stale_observation", reason),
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
            let (owner, borrow) = self.effective_owner_and_borrow();
            let receipt = self
                .runtime
                .execute_steps_with_lease_mode(
                    serial,
                    owner,
                    borrow,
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
            let (owner, borrow) = self.effective_owner_and_borrow();
            let receipt = self
                .runtime
                .execute_steps_with_lease_mode(
                    serial,
                    owner,
                    borrow,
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
            let (owner, borrow) = self.effective_owner_and_borrow();
            let receipt = self
                .runtime
                .execute_steps_with_lease_mode(
                    serial,
                    owner,
                    borrow,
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
            let (owner, borrow) = self.effective_owner_and_borrow();
            let receipt = self
                .runtime
                .execute_steps_with_lease_mode(
                    serial,
                    owner,
                    borrow,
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
    lease_owner_id: Option<String>,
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
        let (observed_serial, observed_binding, observed_dims) = match observation {
            Some(ProviderObservation::AndroidPhone {
                serial,
                binding,
                source_dims,
                ..
            }) => (Some(serial.clone()), binding.clone(), Some(*source_dims)),
            _ => (None, None, None),
        };
        let is_coord_action = matches!(
            action,
            SurfaceAction::Tap { .. }
                | SurfaceAction::Swipe { .. }
                | SurfaceAction::LongPress { .. }
                | SurfaceAction::Scroll { .. }
        );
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
                                count: (*count).clamp(1, u32::from(u8::MAX)) as u8,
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
                        duration_ms: Some(u64::from((*duration_ms).max(1))),
                    }],
                    "phone_swipe".to_owned(),
                ),
                SurfaceAction::LongPress { x, y, duration_ms } => (
                    vec![ActionStep::LongPress {
                        x: f64::from(*x),
                        y: f64::from(*y),
                        duration_ms: u64::from((*duration_ms).max(1)),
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
            let (owner, borrow_existing_lease) = match self.lease_owner_id.as_deref() {
                Some(owner) => (owner.to_owned(), true),
                None => (format!("mosaic-phone-{}", self.domain.0), false),
            };
            // R4-11: Carry the exact tile-frame geometry binding for coordinate actions so
            // rotated/stale frames trigger refresh instead of clicking wrong coordinates;
            // `ReleaseAll` and non-coordinate actions bypass geometry checks so cleanup succeeds.
            let (check_binding, check_dims) = if is_coord_action {
                (observed_binding, observed_dims)
            } else if matches!(action, SurfaceAction::ReleaseAll) {
                (observed_binding, None)
            } else {
                (None, None)
            };
            match self
                .runtime
                .execute_steps_with_binding(
                    &serial,
                    &owner,
                    borrow_existing_lease,
                    check_binding,
                    check_dims,
                    steps,
                    cancel.clone(),
                )
                .await
            {
                Ok(receipt) => {
                    // R3-03: Surface `cleanup_unconfirmed` honestly instead of swallowing it as clean `ok: true`.
                    if let Some(detail) = receipt
                        .cleanup_unconfirmed
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.wake.notify_one();
                        return Err(SurfaceError::new(
                            "cleanup_unconfirmed",
                            format!(
                                "executed {} step(s) ({applied_summary}) but transient lease cleanup was unconfirmed: {detail}",
                                receipt.completed_steps,
                            ),
                        ).with_delivery(receipt.delivery_status));
                    }
                    let confirmed = matches!(
                        receipt.delivery_status,
                        DeliveryStatus::Accepted | DeliveryStatus::ExecutedWithEvidence
                    ) && receipt.error_code.is_none();
                    if confirmed {
                        self.wake.notify_one();
                        let mut effect = EffectReceipt::applied(applied_summary);
                        if let Some(paste) = receipt.paste {
                            effect.raw = Some(json!({"paste": paste}));
                        }
                        Ok(effect)
                    } else {
                        let code = receipt
                            .error_code
                            .unwrap_or_else(|| "execution_failed".to_owned());
                        let msg = receipt.error_message.unwrap_or(receipt.outcome);
                        Err(SurfaceError::new(code, msg).with_delivery(receipt.delivery_status))
                    }
                }
                Err(err) => {
                    if matches!(err, DeviceError::StaleObservation { .. }) {
                        self.wake.notify_one();
                    }
                    Err(map_device_err_to_surface(err))
                }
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
        Self::spawn_with_runtime_and_owner(
            source_ref,
            label,
            rotation,
            runtime,
            interval,
            read_only,
            None,
        )
    }

    pub fn spawn_with_runtime_and_owner(
        source_ref: &str,
        label: Option<String>,
        rotation: SurfaceRotation,
        runtime: PhoneRuntimeHandle,
        interval: Duration,
        read_only: bool,
        lease_owner_id: Option<String>,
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
            lease_owner_id: lease_owner_id.filter(|s| !s.trim().is_empty()),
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

    fn publish_decoded(&mut self, rt: &DeviceRuntime, serial: &str, frame: &LatestDecodedFrame) {
        let snap = rt.snapshot(&CatalogScope::default());
        let Some(rec) = find_phone_record(&snap.records, serial) else {
            return self.publish_offline(format!("phone '{serial}' left the catalog"));
        };
        let touch_dims = resolve_physical_touch_dims(
            rec.geometry.as_ref().map_or((0, 0), |g| g.source_px),
            (frame.video_width, frame.video_height),
        );
        let binding = Binding {
            runtime_instance: snap.runtime_instance,
            key: rec.key.clone(),
            connection_generation: rec.connection.generation,
            geometry_rev: rec.geometry.as_ref().map_or(0, |g| g.rev),
        };
        let captured_ms = cua_devices::now_unix_ms()
            .saturating_sub(u64::try_from(frame.received_at.elapsed().as_millis()).unwrap_or(0));
        self.publish_live(
            strip_phone_prefix(&rec.key),
            (*frame.rgba).clone(),
            touch_dims,
            Some(frame.seq),
            Some(frame.geometry_rev),
            Some(binding),
            Some(captured_ms),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_live(
        &mut self,
        serial: &str,
        image: RgbaImage,
        touch_dims: (u32, u32),
        source_seq: Option<u64>,
        source_geom_rev: Option<u64>,
        source_binding: Option<Binding>,
        captured_at_ms: Option<u64>,
    ) {
        let geom_changed = self.last_dims.is_some_and(|prev| prev != touch_dims)
            || self.last_live.as_ref().is_some_and(|frame| {
                matches!(&frame.proof, ProviderObservation::AndroidPhone { binding, .. } if binding != &source_binding)
            })
            || source_geom_rev.is_some_and(|rev| {
                self.last_source_geom_rev > 0 && rev != self.last_source_geom_rev
            });
        let content_hash = xxhash_rust::xxh3::xxh3_64(image.as_raw());
        // Static-screen keepalive: when pixels and source sequence are unchanged (and neither
        // offline nor geometry changed), preserve `seq` and `captured_at_ms` without bumping
        // them while refreshing `received_at` so a live static screen never ages into `Stale`.
        if !self.was_offline
            && !geom_changed
            && self.last_live.is_some()
            && self.last_frame_hash == Some(content_hash)
            && (source_seq.is_none() || self.last_source_seq == source_seq)
        {
            self.refresh_keepalive();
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
            captured_at_ms: captured_at_ms.unwrap_or_else(cua_devices::now_unix_ms),
            image: Arc::new(image),
            geometry: Arc::new(geom),
            proof: ProviderObservation::AndroidPhone {
                serial: serial.to_owned(),
                seq: source_seq.unwrap_or(self.seq),
                binding: source_binding,
                source_dims: touch_dims,
            },
        });
        self.last_live = Some(Arc::clone(&frame));
        let _ = self.tx.send(Arc::new(TileState::Live(frame)));
    }

    fn refresh_keepalive(&mut self) {
        if let Some(prev) = self.last_live.as_ref() {
            let refreshed = Arc::new(TileFrame {
                binding: prev.binding.clone(),
                seq: prev.seq,
                received_at: Instant::now(),
                captured_at_ms: prev.captured_at_ms,
                image: Arc::clone(&prev.image),
                geometry: Arc::clone(&prev.geometry),
                proof: prev.proof.clone(),
            });
            self.last_live = Some(Arc::clone(&refreshed));
            let _ = self.tx.send(Arc::new(TileState::Live(refreshed)));
        }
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

        // 1. Resolve `phone:auto` deterministically (prefer ready device, else sorted first
        //    online phone) and pin `pinned_serial` so bound control never drifts.
        if pinned_serial.is_none() {
            match runtime.discover_phone_records(cancel.clone()).await {
                Ok(records) => {
                    if let Some(chosen) = select_auto_phone_serial(&records) {
                        pinned_serial = Some(chosen.clone());
                        *bound_serial.write().unwrap_or_else(|e| e.into_inner()) = Some(chosen);
                    } else {
                        publisher.publish_offline("no online Android phone found".to_owned());
                        wait_or_cancel(
                            interval.max(Duration::from_millis(50)),
                            &wake,
                            &cancel,
                        )
                        .await;
                        continue;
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
                    publisher.publish_decoded(rt, serial, &frame);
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
                                publisher.publish_decoded(rt, serial, &frame);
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
                                        Some(obs.frame_ref.binding),
                                        Some(obs.frame_ref.captured_at_ms),
                                    );
                                }
                            } else if publisher.last_live.is_some() {
                                // Live scrcpy connection on a static screen: refresh `received_at`
                                // without bumping `seq` so explicit staleness timers do not drop
                                // an alive static phone frame to Stale.
                                publisher.refresh_keepalive();
                            }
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
                        Some(obs.frame_ref.binding),
                        Some(obs.frame_ref.captured_at_ms),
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

    #[tokio::test]
    async fn w3b_r4_11_rotation_keeps_release_on_catalog_binding() {
        let (addr, _packets, _kill) = spawn_dual_socket_mock(false).await;
        let (adb, _) = TestMockAdb::new(|args| {
            if args.first().map(String::as_str) == Some("devices") {
                return ok_adb("List of devices attached\nROT_01\tdevice model:Mi14\n");
            }
            if args.iter().any(|s| s == "size") {
                return ok_adb("Physical size: 1080x2400\n");
            }
            ok_adb("")
        });
        let session = Arc::new(
            ScrcpyV4Session::connect_dual_socket_tcp(
                "ROT_01",
                addr,
                ScrcpyLaunchConfig::active_control(),
                Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        );
        let adapter = Arc::new(AndroidDeviceAdapter::with_adb_client(adb.clone()));
        adapter.attach_scrcpy_session_for_test("phone:ROT_01", "ROT_01", adb, session.clone());
        let runtime = PhoneRuntimeHandle::from_android_adapter(adapter.clone());
        let rt = runtime.in_process_runtime().unwrap();
        rt.refresh_adapter("android-phone", CancellationToken::new())
            .await
            .unwrap();
        let original = rt.current_binding("phone:ROT_01").unwrap();
        assert_eq!(original.geometry_rev, 1);
        let src = AndroidPhoneSource::spawn_with_runtime(
            "phone:ROT_01",
            None,
            SurfaceRotation::Deg0,
            runtime.clone(),
            Duration::from_secs(60),
            false,
        )
        .unwrap();
        adapter.notify_display_rotation("phone:ROT_01", 180).unwrap();
        assert!(session.video_geometry().geometry_rev > 1);
        assert_eq!(rt.current_binding("phone:ROT_01").unwrap(), original);
        let ctrl = src.control().unwrap();
        let stale = ctrl
            .execute(
                SurfaceAction::Tap {
                    x: 7,
                    y: 9,
                    button: "left".into(),
                    count: 1,
                },
                Some(&ProviderObservation::AndroidPhone {
                    serial: "ROT_01".into(),
                    seq: 1,
                    binding: Some(original.clone()),
                    source_dims: (1080, 2400),
                }),
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(stale.code, "stale_observation");
        assert!(
            ctrl.execute(SurfaceAction::ReleaseAll, None, (1080, 2400), CancellationToken::new())
                .await
                .unwrap()
                .accepted
        );
        let mut obsolete = original;
        obsolete.connection_generation += 1;
        let failed = ctrl
            .execute(
                SurfaceAction::ReleaseAll,
                Some(&ProviderObservation::AndroidPhone {
                    serial: "ROT_01".into(),
                    seq: 1,
                    binding: Some(obsolete),
                    source_dims: (1080, 2400),
                }),
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(failed.code, "stale_observation");
        src.shutdown().await;
        session.shutdown().await;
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
        assert_eq!(conflict.code, "resource_busy");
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
                    override_human_takeover: Some(false),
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
                    override_human_takeover: Some(false),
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
        let mut png_bytes = Vec::new();
        let img = RgbaImage::from_pixel(16, 16, image::Rgba([11, 22, 33, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .expect("encode png");
        let (adb, _) = TestMockAdb::new(move |args| {
            if args.first().map(String::as_str) == Some("devices") {
                // Intentionally unsorted order (PHONE_B first) to verify deterministic sorted selection.
                return ok_adb(
                    "List of devices attached\nPHONE_B\tdevice model:Mi14\nPHONE_A\tdevice model:Mi12S\n",
                );
            }
            if args.iter().any(|a| a == "size") {
                return ok_adb("Physical size: 1080x2400\n");
            }
            if args.iter().any(|a| a == "screencap") {
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: png_bytes.clone(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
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
        let mut bound_serial = None;
        while tokio::time::Instant::now() < deadline {
            if let TileState::Live(ref frame) = **rx.borrow()
                && let ProviderObservation::AndroidPhone { ref serial, .. } = frame.proof
            {
                bound_serial = Some(serial.clone());
                break;
            }
            if tokio::time::timeout(Duration::from_millis(200), rx.changed())
                .await
                .is_err()
            {
                break;
            }
        }
        assert_eq!(
            bound_serial.as_deref(),
            Some("PHONE_A"),
            "phone:auto with multiple online phones must deterministically select & pin sorted first online serial"
        );
        src.shutdown().await;
    }

    struct ClipboardFixture {
        tmp: tempfile::TempDir,
        session: Arc<ScrcpyV4Session>,
        cancel: CancellationToken,
        server: tokio::task::JoinHandle<std::io::Result<()>>,
        clipboard: Arc<Mutex<String>>,
        writes: Arc<Mutex<Vec<(String, bool)>>>,
        consume: Arc<Notify>,
        editor: watch::Receiver<String>,
    }

    impl ClipboardFixture {
        async fn shutdown(self) {
            self.cancel.cancel();
            tokio::time::timeout(Duration::from_secs(2), self.server).await.unwrap().unwrap().unwrap();
            self.session.shutdown().await;
        }
    }

    async fn clipboard_fixture(policy: cua_devices_android::input::ClipboardRestorePolicy) -> ClipboardFixture {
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
        let server_cancel = CancellationToken::new();
        let stop = server_cancel.clone();
        let clipboard = Arc::new(Mutex::new(String::from("saved")));
        let writes = Arc::new(Mutex::new(Vec::new()));
        let consume = Arc::new(Notify::new());
        let (editor_tx, editor) = watch::channel(String::new());
        let phone_clipboard = clipboard.clone();
        let set_log = writes.clone();
        let process_paste = consume.clone();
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

            let mut paste_pending = false;
            loop {
                let mut typ = [0u8; 1];
                let n = tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    _ = process_paste.notified(), if paste_pending => {
                        paste_pending = false;
                        editor_tx.send_replace(phone_clipboard.lock().unwrap().clone());
                        continue;
                    }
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
                    let text = String::from_utf8(body).unwrap();
                    paste_pending = h[8] != 0;
                    *phone_clipboard.lock().unwrap() = text.clone();
                    set_log.lock().unwrap().push((text, paste_pending));
                    let mut ack = [0u8; 9];
                    ack[0] = DeviceMsgType::AckClipboard as u8;
                    ack[1..9].copy_from_slice(&seq.to_be_bytes());
                    let _ = cs.write_all(&ack).await;
                } else if typ[0] == ControlMsgType::GetClipboard as u8 {
                    let mut rest = [0u8; 1];
                    if cs.read_exact(&mut rest).await.is_err() {
                        break;
                    }
                    let current = phone_clipboard.lock().unwrap().clone();
                    let mut resp = vec![DeviceMsgType::Clipboard as u8];
                    resp.extend_from_slice(&(current.len() as u32).to_be_bytes());
                    resp.extend_from_slice(current.as_bytes());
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
        fast_cfg.clipboard_restore = policy;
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
        let desc = crate::device_runtime_file::DeviceRuntimeDescriptor {
            schema_version: 1,
            started_at_ms: cua_devices::now_unix_ms(),
            endpoint: endpoint.clone(),
            transport: if cfg!(windows) { "named_pipe" } else { "unix_socket" }.to_owned(),
            token: None,
            host_token: Some("r2-host-token".to_owned()),
            runtime_instance: daemon_rt.runtime_instance(),
            pid: std::process::id(),
            protocol_version: 1,
            capabilities: Vec::new(),
            config_path: Some(cfg_path.to_string_lossy().into_owned()),
        };
        desc.write_atomic(&rt_file).expect("write runtime discovery");
        ClipboardFixture {
            tmp, session: sess_ack, cancel: server_cancel, server: server_handle,
            clipboard, writes, consume, editor,
        }
    }

    impl ClipboardFixture {
        async fn cli_act(&self, actions: Value) -> Result<Value, crate::error::Error> {
            use crate::cua_cli::{ActArgs, CliTargetState, execute_device_runtime_act, resolve_act_actions};
            use clap::Parser;
            #[derive(Parser)]
            struct Act {
                #[command(flatten)]
                args: ActArgs,
            }
            let target = "phone:IPC_PHONE_01";
            let args = Act::try_parse_from(["act", "--target", target, "--actions", &actions.to_string()]).unwrap().args;
            let steps = resolve_act_actions(&args)?;
            let main_pipe = std::path::PathBuf::from(format!(r"\\.\pipe\no-e1-{}", uuid::Uuid::new_v4()));
            execute_device_runtime_act(target, &steps, &CliTargetState::default(), &args, &main_pipe,
                Some(&self.tmp.path().join("config.toml"))).await
        }

        async fn read_editor(&mut self, expected: &str) {
            assert_eq!(*self.clipboard.lock().unwrap(), expected);
            self.consume.notify_one();
            tokio::time::timeout(Duration::from_secs(2), self.editor.changed()).await.unwrap().unwrap();
            assert_eq!(*self.editor.borrow(), expected);
        }
    }

    async fn check_stopped_paste(actions: Value, text: &str, completed: usize) {
        let mut phone = clipboard_fixture(cua_devices_android::input::ClipboardRestorePolicy::IfUnchanged).await;
        let detail = phone.cli_act(actions).await.unwrap_err().to_string();
        assert!(detail.contains("text_paste_needs_visual_verification"), "{detail}");
        assert!(detail.contains(&format!("completed_steps={completed}")), "{detail}");
        assert_eq!(*phone.writes.lock().unwrap(), [(text.to_owned(), true)]);
        assert!(phone.editor.borrow().is_empty());
        phone.read_editor(text).await;
        let raw = detail.split_once("; paste=").unwrap().1;
        let paste = serde_json::Deserializer::from_str(raw).into_iter::<Value>().next().unwrap().unwrap();
        assert_eq!(paste["step_index"], 0);
        let confirm = |p: &Value| json!([{"kind":"confirm_paste", "paste":p, "consumed":true}]);
        let mut wrong = paste.clone();
        wrong["step_index"] = json!(completed + 1);
        assert!(phone.cli_act(confirm(&wrong)).await.unwrap_err().to_string().contains("stale_paste"));
        assert_eq!(phone.writes.lock().unwrap().len(), 1);
        let restored = phone.cli_act(confirm(&paste)).await.unwrap();
        assert_eq!(restored["ok"], true);
        assert_eq!(*phone.clipboard.lock().unwrap(), "saved");
        assert_eq!(phone.writes.lock().unwrap()[1], ("saved".into(), false));

        let no_paste = phone.cli_act(json!([
            {"kind":"click","x":10,"y":20,"button":"right"}, {"kind":"type","text":"未投递"}
        ])).await.unwrap_err().to_string();
        assert!(no_paste.contains("unsupported_touch_modifier") && !no_paste.contains("paste="), "{no_paste}");
        let normal = phone.cli_act(json!([{"kind":"type","text":"己"}])).await.unwrap();
        phone.read_editor("己").await;
        let tag = &normal["paste"];
        assert_eq!(tag["call_id"], normal["call_id"]);
        assert!(crate::cua_cli::parse_actions_spec(&json!([{"kind":"confirm_paste","paste":tag,"consume":true}]).to_string()).is_err());
        *phone.clipboard.lock().unwrap() = "third".into();
        let skipped = phone.cli_act(confirm(tag)).await.unwrap_err().to_string();
        assert!(skipped.contains("clipboard_user_modified"), "{skipped}");
        assert_eq!(*phone.clipboard.lock().unwrap(), "third");
        assert_eq!(phone.writes.lock().unwrap().len(), 3);
        phone.shutdown().await;
    }

    #[tokio::test]
    async fn r3_01_cli_submit_deferral_returns_dispatched_type() {
        check_stopped_paste(json!([
            {"kind":"type","text":"乙","submit":true}, {"kind":"type","text":"丙"}
        ]), "乙", 0).await;
    }

    #[tokio::test]
    async fn r3_01_cli_enter_deferral_returns_dispatched_type() {
        check_stopped_paste(json!([
            {"kind":"type","text":"丁"}, {"kind":"key","key":"Enter"}, {"kind":"type","text":"戊"}
        ]), "丁", 1).await;
    }

    #[tokio::test]
    async fn unified_r2_a01_a04_a05_config_toml_ipc_clipboard_honesty_and_frame_dedup() {
        let fixture = clipboard_fixture(cua_devices_android::input::ClipboardRestorePolicy::Off).await;
        let tmp = &fixture.tmp;
        let cfg_path = tmp.path().join("config.toml");
        let attached = PhoneRuntimeHandle::open_or_attach_with_config(&cfg_path, false)
            .await
            .expect("open_or_attach_with_config must attach to live IPC daemon");
        assert!(
            attached.is_ipc(),
            "open_or_attach_with_config must attach to external IPC daemon discovered from config.toml"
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

        // 3. Static-screen keepalive: FramePublisher MUST keep `seq` unchanged while
        //    refreshing `received_at` when receiving identical pixels so static phone screens
        //    never age into `Stale`.
        let sid = SurfaceId::new("phone:IPC_PHONE_01");
        let dom = ControlDomain::new("android:IPC_PHONE_01");
        let (tx, rx) = watch::channel(Arc::new(TileState::Starting));
        let mut pubr = FramePublisher::new(&sid, &dom, SurfaceRotation::Deg0, &tx);
        let img1 = RgbaImage::from_pixel(16, 16, image::Rgba([10, 20, 30, 255]));
        pubr.publish_live("IPC_PHONE_01", img1.clone(), (1080, 2400), Some(7), Some(1), None, None);
        let first = match &**rx.borrow() {
            TileState::Live(f) => Arc::clone(f),
            other => panic!("expected Live, got {other:?}"),
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        pubr.publish_live("IPC_PHONE_01", img1, (1080, 2400), Some(7), Some(1), None, None);
        let after_dup = match &**rx.borrow() {
            TileState::Live(f) => Arc::clone(f),
            other => panic!("expected Live, got {other:?}"),
        };
        assert_eq!(after_dup.seq, first.seq, "duplicate frame must NOT bump seq");
        assert!(
            after_dup.received_at > first.received_at,
            "duplicate static frame MUST refresh received_at keepalive timestamp"
        );

        let img2 = RgbaImage::from_pixel(16, 16, image::Rgba([90, 80, 70, 255]));
        pubr.publish_live("IPC_PHONE_01", img2, (1080, 2400), Some(8), Some(1), None, None);
        let second = match &**rx.borrow() {
            TileState::Live(f) => Arc::clone(f),
            other => panic!("expected Live, got {other:?}"),
        };
        assert_eq!(second.seq, 8, "changed frame must advance seq");

        fixture.shutdown().await;
    }

    #[tokio::test]
    async fn operator_lease_borrow_phone_in_process_and_ipc_skydive_and_byok() {
        use cua_contract::{DomainArbiter as _, DomainReservation, PhysicalDomainKey};
        use cua_devices::ipc::DeviceIpcServer;
        use cua_devices::{ActorOrigin, ControlKind};
        use cua_targets::TargetToolRunner as _;

        let serial = "OP_PHONE_01";
        let phone_key = format!("phone:{serial}");
        let phone_domain = PhysicalDomainKey::Phone(serial.to_owned());
        let operator_owner = "operator:61b569ff-e144-4802-aa73-1361ef7facb2";

        let (addr, pkts, _kill) = spawn_dual_socket_mock(false).await;
        let (adb, _adb_calls) = TestMockAdb::new(|args| {
            if args.first().map(String::as_str) == Some("devices") {
                return ok_adb("List of devices attached\nOP_PHONE_01\tdevice model:Mi12SUltra\n");
            }
            if args.iter().any(|a| a == "size") {
                return ok_adb("Physical size: 1080x2400\n");
            }
            ok_adb("")
        });
        let sess = Arc::new(
            ScrcpyV4Session::connect_dual_socket_tcp(
                serial,
                addr,
                ScrcpyLaunchConfig::active_control(),
                Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await
            .expect("connect mock scrcpy"),
        );
        let mut fast_cfg = cua_devices::AndroidAdapterConfig::default();
        fast_cfg.humanize_profile = cua_devices_android::input::HumanizeProfile::Fast;
        let dev_adapter = Arc::new(AndroidDeviceAdapter::with_adb_client_and_config(
            adb.clone(),
            fast_cfg,
        ));
        dev_adapter.attach_scrcpy_session_for_test(
            &phone_key,
            serial,
            adb,
            Arc::clone(&sess),
        );

        let daemon_rt = DeviceRuntime::new_in_memory();
        daemon_rt.register_android_adapter(Arc::clone(&dev_adapter));
        daemon_rt
            .refresh_adapter("android-phone", CancellationToken::new())
            .await
            .expect("refresh android adapter");

        // Spin up real cross-process DeviceIpcServer bound to the same DeviceRuntime / arbiter.
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("config.toml");
        std::fs::write(&cfg_path, "").expect("write config");
        let endpoint = format!(
            "\\\\.\\pipe\\kikidive-op-lease-phone-{}-{}",
            std::process::id(),
            CALL_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let server_cancel = CancellationToken::new();
        let server_handle = DeviceIpcServer::new(
            std::path::PathBuf::from(&endpoint),
            Arc::clone(&daemon_rt),
            server_cancel.clone(),
        )
        .with_host_control_token("op-phone-host-token")
        .spawn()
        .expect("spawn device IPC server");
        let rt_file = crate::device_runtime_file::resolve_device_runtime_file_path(&cfg_path);
        std::fs::create_dir_all(rt_file.parent().unwrap()).expect("mkdir run");
        let desc = crate::device_runtime_file::DeviceRuntimeDescriptor {
            schema_version: 1,
            started_at_ms: cua_devices::now_unix_ms(),
            endpoint: endpoint.clone(),
            transport: if cfg!(windows) { "named_pipe" } else { "unix_socket" }.to_owned(),
            token: None,
            host_token: Some("op-phone-host-token".to_owned()),
            runtime_instance: daemon_rt.runtime_instance(),
            pid: std::process::id(),
            protocol_version: 1,
            capabilities: Vec::new(),
            config_path: Some(cfg_path.to_string_lossy().into_owned()),
        };
        desc.write_atomic(&rt_file).expect("write discovery");

        let inproc_handle = PhoneRuntimeHandle::InProcess(Arc::clone(&daemon_rt));
        let ipc_handle = PhoneRuntimeHandle::open_or_attach_with_config(&cfg_path, false)
            .await
            .expect("attach to live IPC daemon");
        assert!(ipc_handle.is_ipc());

        let total_rx_bytes = || -> usize { pkts.lock().unwrap().iter().map(Vec::len).sum() };
        let wait_rx_gt = |prev: usize| {
            let pkts = Arc::clone(&pkts);
            async move {
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let cur: usize = pkts.lock().unwrap().iter().map(Vec::len).sum();
                        if cur > prev {
                            return cur;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("expected scrcpy control bytes on receiver")
            }
        };

        // Simulate `operator_v2.rs:302` holding the outer write grant on the shared arbiter.
        let arbiter = daemon_rt.arbiter().as_contract();
        let outer = arbiter
            .try_acquire(
                operator_owner,
                &[DomainReservation::write(phone_domain.clone())],
            )
            .expect("operator acquires outer phone write grant");

        // 1. Positive (SkyDive AndroidPhoneSource In-Process + IPC): 2 consecutive actions + ReleaseAll succeed and keep outer grant alive.
        for (label, handle) in [("inproc", inproc_handle.clone()), ("ipc", ipc_handle.clone())] {
            let src = AndroidPhoneSource::spawn_with_runtime_and_owner(
                &phone_key,
                Some(format!("OpPhone-{label}")),
                SurfaceRotation::Deg0,
                handle,
                Duration::from_secs(60),
                false,
                Some(operator_owner.to_owned()),
            )
            .expect("spawn phone source with operator owner");
            let ctrl = src.control().expect("writable phone control");

            let before1 = total_rx_bytes();
            let tap1 = ctrl
                .execute(
                    SurfaceAction::Tap {
                        x: 300,
                        y: 600,
                        button: "left".to_owned(),
                        count: 1,
                    },
                    None,
                    (1080, 2400),
                    CancellationToken::new(),
                )
                .await
                .unwrap_or_else(|e| panic!("{label} tap1 failed: {e:?}"));
            assert!(tap1.accepted);
            let after1 = wait_rx_gt(before1).await;

            let key2 = ctrl
                .execute(
                    SurfaceAction::Key {
                        key: "Back".to_owned(),
                    },
                    None,
                    (1080, 2400),
                    CancellationToken::new(),
                )
                .await
                .unwrap_or_else(|e| panic!("{label} key2 failed: {e:?}"));
            assert!(key2.accepted);
            let _after2 = wait_rx_gt(after1).await;

            let rel = ctrl
                .execute(
                    SurfaceAction::ReleaseAll,
                    None,
                    (1080, 2400),
                    CancellationToken::new(),
                )
                .await
                .unwrap_or_else(|e| panic!("{label} ReleaseAll failed: {e:?}"));
            assert!(rel.accepted);

            // Outer grant MUST STILL be active!
            let (gid, _, _) = arbiter
                .active_grant_for_owner(operator_owner, std::slice::from_ref(&phone_domain))
                .expect("query outer grant")
                .expect("outer grant must remain active after SkyDive actions + ReleaseAll");
            assert_eq!(gid, outer.grant_id);
            src.shutdown().await;
        }

        // 2. Positive (BYOK DeviceRuntimePhoneBridge In-Process + IPC): tap + keyevent succeed and keep outer grant alive.
        for (label, handle) in [("inproc", inproc_handle.clone()), ("ipc", ipc_handle.clone())] {
            let byok = AndroidPhoneAdapter::from_runtime_bridge(Arc::new(
                DeviceRuntimePhoneBridge::new(handle)
                    .with_lease_owner(Some(operator_owner.to_owned())),
            ));
            let before = total_rx_bytes();
            let tap_res = byok
                .invoke(
                    "phone_tap",
                    json!({"serial": serial, "x": 400, "y": 800}),
                    CancellationToken::new(),
                )
                .await
                .unwrap_or_else(|e| panic!("{label} BYOK tap failed: {e:?}"));
            assert_eq!(tap_res["ok"], json!(true), "{label} BYOK tap: {tap_res}");
            let after = wait_rx_gt(before).await;

            let key_res = byok
                .invoke(
                    "phone_keyevent",
                    json!({"serial": serial, "keycode": "KEYCODE_BACK"}),
                    CancellationToken::new(),
                )
                .await
                .unwrap_or_else(|e| panic!("{label} BYOK keyevent failed: {e:?}"));
            assert_eq!(key_res["ok"], json!(true), "{label} BYOK key: {key_res}");
            let _ = wait_rx_gt(after).await;

            assert!(
                arbiter.has_active_write(&phone_domain),
                "outer grant must stay active after {label} BYOK actions"
            );
        }

        // 3. Negative 1 (Cross-owner mutex): standalone / other-operator writers MUST be rejected with `resource_busy` (0 writes).
        let other_src = AndroidPhoneSource::spawn_with_runtime_and_owner(
            &phone_key,
            Some("OtherOp".to_owned()),
            SurfaceRotation::Deg0,
            ipc_handle.clone(),
            Duration::from_secs(60),
            false,
            Some("operator:other-task-id".to_owned()),
        )
        .expect("spawn other owner source");
        let standalone_src = AndroidPhoneSource::spawn_with_runtime(
            &phone_key,
            Some("Standalone".to_owned()),
            SurfaceRotation::Deg0,
            inproc_handle.clone(),
            Duration::from_secs(60),
            false,
        )
        .expect("spawn standalone source");
        let op_ipc_src = AndroidPhoneSource::spawn_with_runtime_and_owner(
            &phone_key,
            Some("OpAfterRevoke".to_owned()),
            SurfaceRotation::Deg0,
            ipc_handle.clone(),
            Duration::from_secs(60),
            false,
            Some(operator_owner.to_owned()),
        )
        .expect("spawn op ipc source");
        // Let initial passive/observe startup packets (e.g. 1-byte ResetVideo) settle before measuring write delta.
        tokio::time::sleep(Duration::from_millis(80)).await;

        let other_ctrl = other_src.control().expect("other ctrl");
        let bytes_before_conflict = total_rx_bytes();
        let conflict = other_ctrl
            .execute(
                SurfaceAction::Key {
                    key: "Home".to_owned(),
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect_err("other operator owner must be rejected while outer grant is held");
        assert_eq!(conflict.code, "resource_busy");

        let standalone_conflict = standalone_src
            .control()
            .expect("standalone ctrl")
            .execute(
                SurfaceAction::Key {
                    key: "Home".to_owned(),
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect_err("standalone writer must be rejected while outer grant is held");
        assert_eq!(standalone_conflict.code, "resource_busy");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            total_rx_bytes(),
            bytes_before_conflict,
            "rejected cross-owner writes must send 0 bytes to scrcpy receiver"
        );
        other_src.shutdown().await;
        standalone_src.shutdown().await;

        // 4. Negative 2 (HumanTakeover & EmergencyStop immediate revocation): same operator owner MUST be rejected with 0 writes.
        let op_ipc_ctrl = op_ipc_src.control().expect("op ipc ctrl");

        daemon_rt
            .takeover(
                &phone_key,
                ActorOrigin::Human,
                ControlKind::ManualLock,
                "human",
                Some("human_override".to_owned()),
            )
            .await
            .expect("engage human takeover");
        let bytes_before_takeover = total_rx_bytes();
        let takeover_err = op_ipc_ctrl
            .execute(
                SurfaceAction::Key {
                    key: "Back".to_owned(),
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect_err("same operator owner must fail immediately after human takeover");
        assert!(
            matches!(
                takeover_err.code.as_str(),
                "epoch_revoked" | "human_takeover_active"
            ),
            "unexpected error after human takeover: {takeover_err:?}"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            total_rx_bytes(),
            bytes_before_takeover,
            "write rejected by human takeover must send 0 bytes to receiver"
        );

        // Release takeover, re-acquire outer grant, then engage EmergencyStop -> emergency_stop_latched (0 writes).
        daemon_rt
            .release_takeover(&phone_key, ActorOrigin::Human, None)
            .await
            .expect("release takeover");
        let _outer2 = arbiter
            .try_acquire(
                operator_owner,
                &[DomainReservation::write(phone_domain.clone())],
            )
            .expect("reacquire outer grant");
        daemon_rt
            .emergency_stop("phone_operator_lease_estop".to_owned())
            .await;
        let bytes_before_estop = total_rx_bytes();
        let estop_err = op_ipc_ctrl
            .execute(
                SurfaceAction::Key {
                    key: "Back".to_owned(),
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect_err("same operator owner must fail immediately after emergency stop");
        assert_eq!(estop_err.code, "emergency_stop_latched");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            total_rx_bytes(),
            bytes_before_estop,
            "write rejected by emergency stop must send 0 bytes to receiver"
        );

        op_ipc_src.shutdown().await;
        server_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), server_handle).await;
        sess.shutdown().await;
    }

    mod recording {
        use super::*;
        use cua_devices::{
            AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome, CapabilityState, ConnectionState, ControlState,
            DeviceAdapter, FrameTransform, TargetGeometry, TargetOrigin, WriteFence,
        };

        struct RecordingPhoneAdapter {
            steps: Arc<Mutex<Vec<ActionStep>>>,
            obs_seq: AtomicU64,
            png: Vec<u8>,
            fail_release: bool,
            uncertain: bool,
        }

        fn rec_geom() -> TargetGeometry {
            TargetGeometry {
                rev: 1,
                source_px: (1080, 2400),
                logical_px: (1080, 2400),
                origin_px: (0, 0),
                crop: None,
                content_rect: cua_contract::Rect {
                    x: 0,
                    y: 0,
                    width: 1080,
                    height: 2400,
                },
                rotation: 0,
                dpi: 96.0,
                display_id: None,
            }
        }

        impl DeviceAdapter for RecordingPhoneAdapter {
            fn adapter_id(&self) -> &'static str {
                "android-phone"
            }

            fn owns_target(&self, target_key: &str) -> bool {
                target_key == "phone:REC_01"
            }

            fn discover_targets(
                &self,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
                Box::pin(async {
                    Ok(vec![TargetRecord {
                        key: "phone:REC_01".to_owned(),
                        aliases: Vec::new(),
                        kind: DeviceKind::AndroidPhone,
                        label: "RecPhone".to_owned(),
                        origin: TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence: TargetPresence::Online,
                        connection: ConnectionState {
                            phase: ConnectionPhase::Ready,
                            generation: 1,
                            live_ref: Some("rec-live".to_owned()),
                            transport: Some("adb".to_owned()),
                            reason: None,
                        },
                        caps: CapabilityState {
                            supported: vec!["observe".into(), "act".into()],
                            usable: vec!["observe".into(), "act".into()],
                            blocked_by: Default::default(),
                        },
                        last_verified_at_ms: Some(cua_contract::now_unix_ms()),
                        stale_since_ms: None,
                        geometry: Some(rec_geom()),
                        input_domains: vec![cua_contract::PhysicalDomainKey::Phone("REC_01".to_owned())],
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

            fn disconnect(&self, _target_key: &str, _cancel: CancellationToken) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }

            fn observe(
                &self,
                _target_key: &str,
                _options: &ObserveOptions,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
                let seq = self.obs_seq.fetch_add(1, Ordering::AcqRel) + 1;
                let bytes = self.png.clone();
                Box::pin(async move {
                    Ok(AdapterObserveOutput {
                        observation_id: seq,
                        source_seq: 1,
                        captured_at_ms: cua_contract::now_unix_ms(),
                        encoding: FrameEncoding::Png,
                        width: 16,
                        height: 16,
                        geometry: rec_geom(),
                        bytes: Arc::from(bytes.into_boxed_slice()),
                        pointer: None,
                        active_window_title: None,
                        crop_applied: None,
                    })
                })
            }

            fn execute_steps(
                &self,
                _target_key: &str,
                _geometry: &TargetGeometry,
                _observation_id: u64,
                _frame_transform: Option<&FrameTransform>,
                _write_fence: Option<&WriteFence>,
                _coordinate_mode: CoordinateMode,
                steps: &[ActionStep],
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, AdapterStepOutcome> {
                let recorded = Arc::clone(&self.steps);
                let uncertain = self.uncertain;
                let owned = steps.to_vec();
                let count = owned.len();
                Box::pin(async move {
                    recorded.lock().unwrap().extend(owned);
                    if uncertain {
                        return AdapterStepOutcome::UncertainAfterDispatch {
                            completed_steps: 0,
                            first_unknown_step: 0,
                            error_code: "after_write".into(),
                            error_message: "link lost".into(),
                        };
                    }
                    AdapterStepOutcome::Executed { completed_steps: count }
                })
            }

            fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async {
                    if self.fail_release {
                        return Err(DeviceError::AdapterFailure {
                            message: "release ACK lost".into(),
                        });
                    }
                    Ok(())
                })
            }
        }

        #[tokio::test]
        async fn w3b_h3_byok_reports_actual_delivery_and_failed_ephemeral_release() {
            for uncertain in [false, true] {
                let rt = DeviceRuntime::new_in_memory();
                let steps = Arc::new(Mutex::new(Vec::new()));
                rt.register_adapter(Arc::new(RecordingPhoneAdapter {
                    steps: steps.clone(),
                    obs_seq: AtomicU64::new(0),
                    png: Vec::new(),
                    fail_release: true,
                    uncertain,
                }));
                rt.refresh_all(CancellationToken::new()).await;
                let phone = AndroidPhoneAdapter::from_runtime_bridge(Arc::new(DeviceRuntimePhoneBridge::new(
                    PhoneRuntimeHandle::InProcess(rt),
                )));
                let result = phone
                    .invoke(
                        cua_targets::PHONE_TAP_TOOL,
                        json!({"serial":"REC_01", "x":51,"y":73}),
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap();
                assert_eq!(steps.lock().unwrap().len(), 1);
                assert_eq!(result["ok"], false, "{result}");
                assert_eq!(result["acked"], !uncertain);
                assert_eq!(
                    result["delivery_status"],
                    if uncertain {
                        "uncertain_after_dispatch"
                    } else {
                        "accepted"
                    }
                );
                assert_eq!(
                    result["error_code"],
                    if uncertain {
                        "after_write"
                    } else {
                        "cleanup_unconfirmed"
                    }
                );
                let msg = result["error_message"].as_str().unwrap();
                assert!(msg.contains("release ACK lost"), "{msg}");
                assert!(msg.contains(if uncertain {
                    "completed_steps=0"
                } else {
                    "completed_steps=1"
                }));
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn w3b_r4_11_scaled_video_tile_tap_reaches_physical_center() {
            use crate::surfaces::router::{RegisteredSurface, SurfaceRouter, SurfaceRouterConfig};
            use cua_brain::skydive::{MonotonicClock, SurfaceDispatch, SurfaceRouteDecision, TileId};
            let rt = DeviceRuntime::new_in_memory();
            let steps = Arc::new(Mutex::new(Vec::new()));
            rt.register_adapter(Arc::new(RecordingPhoneAdapter {
                steps: steps.clone(),
                obs_seq: AtomicU64::new(0),
                png: Vec::new(),
                fail_release: false,
                uncertain: false,
            }));
            rt.refresh_all(CancellationToken::new()).await;
            let src = Arc::new(
                AndroidPhoneSource::spawn_with_runtime(
                    "phone:REC_01",
                    None,
                    SurfaceRotation::Deg0,
                    PhoneRuntimeHandle::InProcess(rt.clone()),
                    Duration::from_secs(60),
                    false,
                )
                .unwrap(),
            );
            let (tx, rx) = watch::channel(Arc::new(TileState::Starting));
            let mut publisher = FramePublisher::new(src.surface_id(), src.domain(), SurfaceRotation::Deg0, &tx);
            publisher.publish_decoded(
                &rt,
                "REC_01",
                &LatestDecodedFrame {
                    session_epoch: 1,
                    seq: 7,
                    pts_us: 0,
                    received_at: Instant::now(),
                    geometry_rev: 1,
                    video_width: 488,
                    video_height: 1080,
                    rgba: Arc::new(RgbaImage::new(488, 1080)),
                },
            );
            let plan = crate::surfaces::SurfacePlan::from_spec_str("phone:REC_01").unwrap();
            let router = SurfaceRouter::new(
                SurfaceRouterConfig::from_plan(&plan, (488, 1080)),
                vec![RegisteredSurface {
                    tile_id: TileId::new("P1"),
                    label: "Phone".into(),
                    role: HitRole::Direct,
                    rotation: SurfaceRotation::Deg0,
                    custom_rect: None,
                    z: 0,
                    header_px: None,
                    stale_after: None,
                    surface: src.clone(),
                    rx,
                }],
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let scene = router.current_scene();
            let rect = scene.tile("P1").unwrap().content;
            let click = cua_brain::skydive::protocol::parse_command(&json!({
                "type":"click", "x":rect.x + rect.width/2, "y":rect.y + rect.height/2
            }))
            .unwrap();
            assert!(matches!(
                router.route_command("tap", &click, (0, 0), &MonotonicClock::new()),
                SurfaceRouteDecision::ExternalExecuted { .. }
            ));
            assert!(
                matches!(steps.lock().unwrap().as_slice(), [ActionStep::Click { x, y, .. }]
                if (x-540.0).abs() <= 2.0 && (y-1200.0).abs() <= 2.0)
            );
            router.shutdown().await;
        }

        #[tokio::test]
        async fn gate_purge_phone_action_params_unclamped_and_static_screen_stays_live() {
            let mut png = Vec::new();
            let img = RgbaImage::from_pixel(16, 16, image::Rgba([5, 6, 7, 255]));
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .expect("png");
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let rt = DeviceRuntime::new_in_memory();
            rt.register_adapter(Arc::new(RecordingPhoneAdapter {
                steps: Arc::clone(&recorded),
                obs_seq: AtomicU64::new(0),
                png,
                fail_release: false,
                uncertain: false,
            }));
            rt.refresh_all(CancellationToken::new()).await;

            let handle = PhoneRuntimeHandle::InProcess(Arc::clone(&rt));
            let src = AndroidPhoneSource::spawn_with_runtime(
                "phone:REC_01",
                Some("Rec".to_owned()),
                SurfaceRotation::Deg0,
                handle,
                Duration::from_secs(60),
                false,
            )
            .expect("spawn rec phone");
            let ctrl = src.control().expect("writable");

            // 1. Triple-tap count=3 must NOT be clamped to 2.
            ctrl.execute(
                SurfaceAction::Tap {
                    x: 500,
                    y: 600,
                    button: "left".to_owned(),
                    count: 3,
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect("triple tap");

            // 2. Short LongPress duration_ms=120 must NOT be forced up to 350ms.
            ctrl.execute(
                SurfaceAction::LongPress {
                    x: 300,
                    y: 400,
                    duration_ms: 120,
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect("short long_press");

            // 3. Fast Swipe (20ms) and slow Swipe (15000ms) must NOT be clamped to 50..=10000ms.
            ctrl.execute(
                SurfaceAction::Swipe {
                    x1: 100,
                    y1: 200,
                    x2: 100,
                    y2: 800,
                    duration_ms: 20,
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect("fast swipe");
            ctrl.execute(
                SurfaceAction::Swipe {
                    x1: 100,
                    y1: 800,
                    x2: 100,
                    y2: 200,
                    duration_ms: 15_000,
                },
                None,
                (1080, 2400),
                CancellationToken::new(),
            )
            .await
            .expect("slow swipe");

            {
                let got = recorded.lock().unwrap();
                assert_eq!(got.len(), 4);
                assert!(
                    matches!(got[0], ActionStep::Click { count: 3, .. }),
                    "triple tap must preserve count=3, got {:?}",
                    got[0]
                );
                assert!(
                    matches!(got[1], ActionStep::LongPress { duration_ms: 120, .. }),
                    "long_press must preserve 120ms, got {:?}",
                    got[1]
                );
                assert!(
                    matches!(
                        got[2],
                        ActionStep::Drag {
                            duration_ms: Some(20),
                            ..
                        }
                    ),
                    "fast swipe must preserve 20ms, got {:?}",
                    got[2]
                );
                assert!(
                    matches!(
                        got[3],
                        ActionStep::Drag {
                            duration_ms: Some(15_000),
                            ..
                        }
                    ),
                    "slow swipe must preserve 15000ms, got {:?}",
                    got[3]
                );
            }
            src.shutdown().await;

            // 4. Default SurfacePlan assembly disables stale_after (None) so a static phone
            //    frame older than 8s stays Live without being downgraded to Stale.
            assert_eq!(crate::surfaces::router::DEFAULT_STALE_AFTER_MS, 0);
            let plan = crate::surfaces::SurfacePlan::from_spec_str("phone:REC_01").expect("plan");
            let router = crate::surfaces::assemble_surface_router(
                &plan,
                (640, 360),
                crate::surfaces::SurfaceAssemblyContext {
                    local_desktop: None,
                    local_emergency_stop: None,
                    android_enabled: true,
                    phone_adapter: None,
                    wireless_phones: Vec::new(),
                    remote_enabled: false,
                    device_runtime: Some(Arc::clone(&rt)),
                    config_path: None,
                    remote_providers: None,
                    remote_bus_dir_override: None,
                    lease_owner_id: None,
                },
                CancellationToken::new(),
            )
            .await
            .expect("assemble phone router");
            let live_ok = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some((_obs, _num, false, Some(_))) = router.operator_tile_snapshot_with_image("P1") {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .expect("phone live frame");
            assert!(live_ok);
            router.shutdown().await;
        }
    }
}
