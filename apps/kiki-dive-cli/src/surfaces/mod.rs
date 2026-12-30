//! Host-side heterogeneous multi-surface assembly layer for SkyDive Mosaic ("拼好机").
//!
//! Dependency direction invariant (`SKYDIVE_UNIVERSAL_SURFACE_MAPPING_63A.md` §2.1):
//! `cua-brain` owns immutable `SceneMap` geometry and narrow ports; this module
//! inside `kikidive` bridges live heterogeneous sources (Local E1 desktop,
//! Android ADB phone, UU/PVE/VNC remote bus, cameras, user custom scripts)
//! into [`router::SurfaceRouter`].

pub mod camera;
pub mod local;
pub mod phone;
pub mod plan;
pub mod remote;
pub mod router;
pub mod script;

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_brain::skydive::{
    ControlDomain, DisplayPolicy, DisplayStrategy, HitRole, SessionFuture, SourceGeometry,
    SurfaceId, SurfaceKind, TileBinding, TileStatus,
};
use divekit_contract::{MonitorInfo, Rect};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub use camera::CameraSource;
pub use local::LocalDesktopSource;
pub use phone::AndroidPhoneSource;
pub use plan::{
    LayoutScriptConfig, ScriptSourceConfig, SurfacePlan, SurfaceTileConfig, execute_layout_script,
};
pub use remote::RemoteTargetSource;
pub use router::{RegisteredSurface, SurfaceRouter, SurfaceRouterConfig};
pub use script::ScriptSource;

/// Local desktop capture and monitor selection context for `display:*` tiles.
pub struct LocalDesktopAssembly {
    pub ipc_endpoint: PathBuf,
    pub display_policy: DisplayPolicy,
    pub monitors: Vec<MonitorInfo>,
    pub active_monitor_id: String,
    pub frame_interval: Duration,
    pub max_patch_budget: Option<u64>,
    pub include_cursor: bool,
    pub input_enabled: bool,
    #[cfg(windows)]
    pub focus_host: Option<Arc<crate::native_capture::Win32WindowFocusHost>>,
}

/// Host permissions and already-mounted target adapters shared into [`assemble_surface_router`].
pub struct SurfaceAssemblyContext {
    pub local_desktop: Option<LocalDesktopAssembly>,
    pub local_emergency_stop: Option<Arc<dyn cua_brain::skydive::EmergencyStopPort>>,
    pub android_enabled: bool,
    pub phone_adapter: Option<Arc<cua_targets::AndroidPhoneAdapter>>,
    pub wireless_phones: Vec<String>,
    pub remote_enabled: bool,
    /// Optional explicit native `divekit-devices` runtime; when `None`, assembly falls back
    /// to `crate::resident_daemon::shared_device_runtime_for_config(config_path)` before probing.
    pub device_runtime: Option<Arc<divekit_devices::DeviceRuntime>>,
    /// Optional explicit configuration file path (`--config <path>`) used to resolve the
    /// matching Android `PhoneRuntimeHandle` when no in-process resident runtime is provided.
    pub config_path: Option<PathBuf>,
    pub remote_providers: Option<Vec<Arc<cua_targets::UuRemoteBusClient>>>,
    pub remote_bus_dir_override: Option<PathBuf>,
    /// Optional outer lease owner ID (e.g. `operator:<task_id>`) held by Operator v2
    /// so Phone/Remote surface controllers borrow the active write grant instead of
    /// re-claiming and self-locking.
    pub lease_owner_id: Option<String>,
}

/// Non-interactive stub source used when an individual tile is disabled by permissions,
/// references an unknown/unplugged monitor, or lacks an active provider/adb binary so the
/// remaining healthy tiles in the mosaic stay usable (`Offline` in-place isolation).
struct OfflineStubSource {
    surface_id: SurfaceId,
    kind: SurfaceKind,
    label: String,
    domain: ControlDomain,
    rx: watch::Receiver<Arc<TileState>>,
}

impl OfflineStubSource {
    fn new(
        source_ref: &str,
        kind: SurfaceKind,
        label: Option<String>,
        reason: impl Into<String>,
    ) -> Self {
        let trimmed = source_ref.trim();
        let surface_id = SurfaceId::new(trimmed);
        let domain = ControlDomain::new(format!("offline:{trimmed}"));
        let resolved_label = label.unwrap_or_else(|| kind.short_label().to_owned());
        let (_tx, rx) = watch::channel(Arc::new(TileState::Offline {
            reason: reason.into(),
            since: Instant::now(),
        }));
        Self {
            surface_id,
            kind,
            label: resolved_label,
            domain,
            rx,
        }
    }
}

impl TileSource for OfflineStubSource {
    fn surface_id(&self) -> &SurfaceId {
        &self.surface_id
    }

    fn kind(&self) -> SurfaceKind {
        self.kind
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

    fn request_refresh(&self, _cause: RefreshCause) {}

    fn supports_refresh(&self) -> bool {
        false
    }

    fn shutdown(&self) -> SessionFuture<'_, ()> {
        Box::pin(async {})
    }
}

impl ControlSurface for OfflineStubSource {
    fn control(&self) -> Option<&dyn SurfaceControl> {
        None
    }
}

/// Builds a live [`SurfaceRouter`] from a validated [`SurfacePlan`] and host primitives.
///
/// Reuses existing `HybridSkydiveFrameSource`, `cua_targets::AndroidPhoneAdapter`,
/// and `cua_targets::UuRemoteBusClient` without duplicating protocol stacks or
/// letting a single unavailable device abort healthy tiles.
pub async fn assemble_surface_router(
    plan: &SurfacePlan,
    canvas: (u32, u32),
    ctx: SurfaceAssemblyContext,
    cancel: CancellationToken,
) -> Result<Arc<SurfaceRouter>, String> {
    plan.validate()?;

    let shared_device_runtime: Option<Arc<divekit_devices::DeviceRuntime>> = ctx
        .device_runtime
        .clone()
        .or_else(|| {
            crate::resident_daemon::shared_device_runtime_for_config(ctx.config_path.as_deref())
        });
    let external_device_ipc: Option<Arc<divekit_devices::DeviceIpcClient>> =
        if shared_device_runtime.is_none() {
            discover_external_device_ipc(ctx.config_path.as_deref())
        } else {
            None
        };
    let mut shared_phone_runtime: Option<phone::PhoneRuntimeHandle> = None;
    let mut phone_discovery_attempted = false;
    let mut shared_remote_providers: Option<Vec<Arc<cua_targets::UuRemoteBusClient>>> =
        ctx.remote_providers.clone();
    let mut slots = Vec::with_capacity(plan.tiles.len());
    let mut has_writable_local_desktop = false;

    for tile in &plan.tiles {
        let rotation = tile.parsed_rotation()?;
        let src_ref = tile.source_ref.trim();
        let redacted_ref = plan::redact_source_ref(src_ref);
        let stale_after = match tile.stale_after_ms {
            Some(0) | None => None,
            Some(ms) => Some(Duration::from_millis(ms)),
        };
        let requested_read_only = matches!(tile.parsed_role(HitRole::Direct), HitRole::ReadOnly);

        let (surface, force_read_only): (Arc<dyn ControlSurface>, bool) =
            if src_ref.eq_ignore_ascii_case("display")
                || plan::strip_prefix_ascii_ci(src_ref, "display:").is_some()
            {
                match ctx.local_desktop.as_ref() {
                    None => (
                        Arc::new(OfflineStubSource::new(
                            &redacted_ref,
                            SurfaceKind::LocalDesktop,
                            tile.label.clone(),
                            "local desktop capture is unavailable",
                        )),
                        true,
                    ),
                    Some(desktop) => {
                        let selector = plan::strip_prefix_ascii_ci(src_ref, "display:")
                            .map(str::trim)
                            .unwrap_or("");
                        let chosen_monitor = resolve_authorized_monitor(
                            &desktop.monitors,
                            &desktop.active_monitor_id,
                            selector,
                        );
                        if let Some(monitor) = chosen_monitor {
                            let mut single_policy = desktop.display_policy.clone();
                            single_policy.strategy = DisplayStrategy::PrimaryOnly;
                            single_policy.active_monitor_id = Some(monitor.id.clone());
                            let local_ro = requested_read_only || !desktop.input_enabled;
                            let hybrid = crate::native_capture::HybridSkydiveFrameSource::with_display_policy(
                                crate::e1_client::E1Client::new(desktop.ipc_endpoint.clone()),
                                single_policy,
                                desktop.monitors.clone(),
                                monitor.id.clone(),
                                monitor.bounds,
                                desktop.frame_interval,
                            )
                            .with_input_enabled(!local_ro)
                            .with_max_patch_budget(desktop.max_patch_budget)
                            .with_include_cursor(desktop.include_cursor);
                            #[cfg(windows)]
                            let hybrid = if let Some(ref focus_host) = desktop.focus_host {
                                hybrid.with_win32_focus(Arc::clone(focus_host))
                            } else {
                                hybrid
                            };
                            let interval =
                                Duration::from_millis(tile.poll_interval_ms.unwrap_or(66).max(1));
                            if !local_ro {
                                has_writable_local_desktop = true;
                            }
                            (
                                Arc::new(LocalDesktopSource::spawn(
                                    src_ref,
                                    tile.label.clone(),
                                    rotation,
                                    Arc::new(hybrid),
                                    canvas,
                                    interval,
                                )),
                                local_ro,
                            )
                        } else {
                            (
                                Arc::new(OfflineStubSource::new(
                                    &redacted_ref,
                                    SurfaceKind::LocalDesktop,
                                    tile.label.clone(),
                                    format!(
                                        "requested monitor for tile {:?} was not found among authorized displays",
                                        tile.id
                                    ),
                                )),
                                true,
                            )
                        }
                    }
                }
            } else if src_ref.eq_ignore_ascii_case("phone")
                || plan::strip_prefix_ascii_ci(src_ref, "phone:").is_some()
            {
                if !ctx.android_enabled {
                    (
                        Arc::new(OfflineStubSource::new(
                            &redacted_ref,
                            SurfaceKind::AndroidPhone,
                            tile.label.clone(),
                            "android_device is disabled in tool permissions",
                        )),
                        true,
                    )
                } else {
                    if !phone_discovery_attempted {
                        phone_discovery_attempted = true;
                        let runtime_res = match shared_device_runtime.as_ref() {
                            Some(rt) => Ok(phone::PhoneRuntimeHandle::InProcess(Arc::clone(rt))),
                            None => {
                                phone::PhoneRuntimeHandle::open_or_attach_for_config(
                                    ctx.config_path.as_deref(),
                                )
                                .await
                            }
                        };
                        match runtime_res {
                            Ok(runtime) => {
                                if ctx.phone_adapter.is_some()
                                    || phone::build_unified_phone_adapter_if_available(
                                        runtime.clone(),
                                        ctx.wireless_phones.clone(),
                                    )
                                    .is_some()
                                {
                                    shared_phone_runtime = Some(runtime);
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    %err,
                                    "phone:* surface could not attach to or own DeviceHost; refusing silent private runtime"
                                );
                            }
                        }
                    }
                    if let Some(ref runtime) = shared_phone_runtime {
                        let interval = Duration::from_millis(
                            tile.poll_interval_ms
                                .unwrap_or(phone::DEFAULT_PHONE_POLL_INTERVAL_MS),
                        );
                        (
                            Arc::new(AndroidPhoneSource::spawn_with_runtime_and_owner(
                                src_ref,
                                tile.label.clone(),
                                rotation,
                                runtime.clone(),
                                interval,
                                requested_read_only,
                                ctx.lease_owner_id.clone(),
                            )?),
                            requested_read_only,
                        )
                    } else {
                        (
                            Arc::new(OfflineStubSource::new(
                                &redacted_ref,
                                SurfaceKind::AndroidPhone,
                                tile.label.clone(),
                                "adb executable was not found for phone:* surface tile",
                            )),
                            true,
                        )
                    }
                }
            } else if src_ref.eq_ignore_ascii_case("remote")
                || plan::strip_prefix_ascii_ci(src_ref, "remote:").is_some()
            {
                if !ctx.remote_enabled {
                    (
                        Arc::new(OfflineStubSource::new(
                            &redacted_ref,
                            SurfaceKind::RemoteDesktop,
                            tile.label.clone(),
                            "remote_desktop is disabled in tool permissions",
                        )),
                        true,
                    )
                } else {
                    let explicit_id = plan::strip_prefix_ascii_ci(src_ref, "remote:")
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                        .map(ToOwned::to_owned);
                    let interval = Duration::from_millis(
                        tile.poll_interval_ms
                            .unwrap_or(remote::DEFAULT_REMOTE_POLL_INTERVAL_MS)
                            .max(1),
                    );
                    let native_selection = if let Some(ref runtime) = shared_device_runtime {
                        select_native_remote_target(runtime, explicit_id.as_deref())
                    } else if let Some(ref ipc_client) = external_device_ipc {
                        select_ipc_remote_target(ipc_client, explicit_id.as_deref()).await
                    } else {
                        NativeRemoteSelection::NotOwned
                    };
                    match native_selection {
                        NativeRemoteSelection::Usable(native_target_key) => {
                            if let Some(ref runtime) = shared_device_runtime {
                                (
                                    Arc::new(
                                        RemoteTargetSource::spawn_from_device_runtime_with_owner(
                                            src_ref,
                                            tile.label.clone(),
                                            rotation,
                                            Arc::clone(runtime),
                                            Some(native_target_key),
                                            interval,
                                            requested_read_only,
                                            ctx.lease_owner_id.clone(),
                                        ),
                                    ),
                                    requested_read_only,
                                )
                            } else if let Some(ref ipc_client) = external_device_ipc {
                                (
                                    Arc::new(RemoteTargetSource::spawn_from_device_ipc_with_owner(
                                        src_ref,
                                        tile.label.clone(),
                                        rotation,
                                        Arc::clone(ipc_client),
                                        Some(native_target_key),
                                        interval,
                                        requested_read_only,
                                        ctx.lease_owner_id.clone(),
                                    )),
                                    requested_read_only,
                                )
                            } else {
                                unreachable!("Usable selection requires native runtime or IPC")
                            }
                        }
                        NativeRemoteSelection::OwnedUnavailable(reason) => (
                            Arc::new(OfflineStubSource::new(
                                &redacted_ref,
                                SurfaceKind::RemoteDesktop,
                                tile.label.clone(),
                                reason,
                            )),
                            true,
                        ),
                        NativeRemoteSelection::NotOwned => {
                            if ctx.remote_providers.is_some()
                                || ctx.remote_bus_dir_override.is_some()
                            {
                                // Explicit legacy `kiki.cua.provider.v1` compatibility override only;
                                // targets owned by DeviceRuntime never fall through here.
                                let providers = match &shared_remote_providers {
                                    Some(list) => list.clone(),
                                    None => {
                                        let list = if let Some(bus_dir) =
                                            ctx.remote_bus_dir_override.as_deref()
                                        {
                                            cua_targets::discover_healthy_providers(
                                                bus_dir,
                                                Duration::from_millis(
                                                    cua_targets::DEFAULT_BUS_HEALTH_TIMEOUT_MS,
                                                ),
                                                cancel.child_token(),
                                            )
                                            .await
                                        } else {
                                            Vec::new()
                                        };
                                        shared_remote_providers = Some(list.clone());
                                        list
                                    }
                                };
                                if let Some(chosen_client) = select_remote_provider(
                                    &providers,
                                    explicit_id.as_deref(),
                                    &cancel,
                                )
                                .await
                                {
                                    (
                                        Arc::new(RemoteTargetSource::spawn(
                                            src_ref,
                                            tile.label.clone(),
                                            rotation,
                                            chosen_client,
                                            explicit_id,
                                            interval,
                                            requested_read_only,
                                        )),
                                        requested_read_only,
                                    )
                                } else {
                                    (
                                        Arc::new(OfflineStubSource::new(
                                            &redacted_ref,
                                            SurfaceKind::RemoteDesktop,
                                            tile.label.clone(),
                                            format!(
                                                "no usable native remote target or explicit legacy provider found for tile {:?}",
                                                tile.id
                                            ),
                                        )),
                                        true,
                                    )
                                }
                            } else {
                                (
                                    Arc::new(OfflineStubSource::new(
                                        &redacted_ref,
                                        SurfaceKind::RemoteDesktop,
                                        tile.label.clone(),
                                        format!(
                                            "no usable native remote target found in DeviceRuntime for tile {:?}",
                                            tile.id
                                        ),
                                    )),
                                    true,
                                )
                            }
                        }
                    }
                }
            } else if plan::strip_prefix_ascii_ci(src_ref, "camera:").is_some() {
                let interval = Duration::from_millis(tile.poll_interval_ms.unwrap_or(200).max(1));
                (
                    Arc::new(
                        CameraSource::spawn(src_ref, tile.label.clone(), rotation, interval)
                            .map_err(|err| format!("tile {:?}: {err}", tile.id))?,
                    ),
                    true,
                )
            } else if plan::strip_prefix_ascii_ci(src_ref, "script:").is_some() {
                let cfg = tile.script.clone().ok_or_else(|| {
                    format!("tile {:?} requires `script` configuration", tile.id)
                })?;
                (
                    Arc::new(ScriptSource::spawn(
                        &tile.id,
                        src_ref,
                        tile.label.clone(),
                        rotation,
                        cfg,
                        tile.poll_interval_ms,
                        requested_read_only,
                    )?),
                    requested_read_only,
                )
            } else {
                return Err(format!(
                    "unsupported surface reference {:?} for tile {:?}",
                    redacted_ref, tile.id
                ));
            };

        let role = if force_read_only
            || (surface.control().is_none() && surface.kind() != SurfaceKind::LocalDesktop)
        {
            HitRole::ReadOnly
        } else {
            tile.parsed_role(surface.default_role())
        };
        let rx = surface.latest();
        let label = tile.label.clone().unwrap_or_else(|| surface.default_label());
        slots.push(RegisteredSurface {
            tile_id: cua_brain::skydive::TileId::new(tile.id.trim()),
            label,
            role,
            rotation,
            custom_rect: tile.custom_rect(),
            z: tile.z.unwrap_or(0),
            header_px: tile.header_px,
            stale_after,
            surface,
            rx,
        });
    }

    let router_cfg = SurfaceRouterConfig::from_plan(plan, canvas);
    let stop_port = if has_writable_local_desktop {
        ctx.local_emergency_stop
    } else {
        None
    };
    let router = SurfaceRouter::new(router_cfg, slots, stop_port, cancel).await?;
    Ok(Arc::new(router))
}

fn resolve_authorized_monitor<'a>(
    monitors: &'a [MonitorInfo],
    active_monitor_id: &str,
    selector: &str,
) -> Option<&'a MonitorInfo> {
    if monitors.is_empty() {
        return None;
    }
    if selector.is_empty()
        || selector.eq_ignore_ascii_case("primary")
        || selector.eq_ignore_ascii_case("auto")
    {
        return monitors
            .iter()
            .find(|m| !active_monitor_id.is_empty() && m.id.eq_ignore_ascii_case(active_monitor_id))
            .or_else(|| monitors.iter().find(|m| m.primary))
            .or_else(|| monitors.first());
    }
    monitors
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(selector))
}

pub(crate) enum NativeRemoteSelection {
    Usable(String),
    OwnedUnavailable(String),
    NotOwned,
}

pub(crate) fn is_usable_native_remote(record: &divekit_devices::TargetRecord) -> bool {
    remote::is_remote_desktop_kind(record.kind)
        && record.presence != divekit_devices::TargetPresence::Offline
        && (record.presence == divekit_devices::TargetPresence::Online
            || matches!(
                record.connection.phase,
                divekit_devices::ConnectionPhase::Ready
                    | divekit_devices::ConnectionPhase::Verifying
                    | divekit_devices::ConnectionPhase::Degraded
            ))
}

pub(crate) fn select_native_remote_target_from_records(
    records: &[divekit_devices::TargetRecord],
    explicit_target: Option<&str>,
) -> NativeRemoteSelection {
    if let Some(target_id) = explicit_target {
        let norm = plan::strip_prefix_ascii_ci(target_id, "remote:").unwrap_or(target_id);
        let owned = records.iter().find(|r| {
            remote::is_remote_desktop_kind(r.kind)
                && (r.key.eq_ignore_ascii_case(target_id)
                    || r.key.eq_ignore_ascii_case(norm)
                    || r.aliases
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(target_id) || a.eq_ignore_ascii_case(norm)))
        });
        return match owned {
            Some(rec) if is_usable_native_remote(rec) => {
                NativeRemoteSelection::Usable(rec.key.clone())
            }
            Some(rec) => NativeRemoteSelection::OwnedUnavailable(format!(
                "native remote target '{}' is currently unavailable (presence={:?}, phase={:?}); refusing legacy v1 fallback",
                rec.key, rec.presence, rec.connection.phase
            )),
            None => NativeRemoteSelection::NotOwned,
        };
    }
    if let Some(rec) = records
        .iter()
        .find(|r| {
            is_usable_native_remote(r) && r.connection.phase == divekit_devices::ConnectionPhase::Ready
        })
        .or_else(|| records.iter().find(|r| is_usable_native_remote(r)))
    {
        NativeRemoteSelection::Usable(rec.key.clone())
    } else {
        NativeRemoteSelection::NotOwned
    }
}

fn select_native_remote_target(
    runtime: &divekit_devices::DeviceRuntime,
    explicit_target: Option<&str>,
) -> NativeRemoteSelection {
    let snapshot = runtime.snapshot(&divekit_devices::CatalogScope::default());
    select_native_remote_target_from_records(&snapshot.records, explicit_target)
}

pub(crate) fn discover_external_device_ipc(
    config_path: Option<&std::path::Path>,
) -> Option<Arc<divekit_devices::DeviceIpcClient>> {
    let cfg_path = match config_path {
        Some(p) => p.to_path_buf(),
        None => {
            let dir = kiki_dive_runtime::config::default_config_dir()?;
            kiki_dive_runtime::config::resolve_readable_config_toml(&dir)
                .map(|(p, _)| p)
                .unwrap_or_else(|| dir.join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME))
        }
    };
    let disc = crate::device_runtime_file::read_device_runtime_descriptor_for_config(&cfg_path)?;
    // D3: Automation surface clients NEVER attach `host_token`.
    Some(Arc::new(divekit_devices::DeviceIpcClient::new(disc.endpoint)))
}

/// Builds a frame-bound `divekit_devices::ActionEnvelope` with shared defaults (`TargetPixels`,
/// transient `lease_id: None`, `observe_after: false`, unique `call_id`). Callers override only
/// genuine per-site differences (e.g. `lease_id`, CLI `coordinate_mode`, `override_human_takeover`).
pub(crate) fn action_envelope_for_frame(
    frame_ref: divekit_devices::FrameRef,
    lease_epoch: u64,
    owner_id: impl Into<String>,
    steps: Vec<divekit_devices::ActionStep>,
) -> divekit_devices::ActionEnvelope {
    let owner_id = owner_id.into();
    let call_id = format!("{owner_id}:{}", uuid::Uuid::new_v4());
    let binding = frame_ref.binding.clone();
    divekit_devices::ActionEnvelope {
        binding,
        lease_epoch,
        lease_id: None,
        owner_id,
        frame_ref: Some(frame_ref),
        call_id,
        coordinate_mode: divekit_devices::CoordinateMode::TargetPixels,
        steps,
        observe_after: false,
        override_human_takeover: None,
    }
}

/// Builds a frameless `divekit_devices::ActionEnvelope` for an explicit target `Binding` with shared
/// defaults (`TargetPixels`, transient `lease_id: None`, `observe_after: false`, unique `call_id`).
pub(crate) fn action_envelope_for_binding(
    binding: divekit_devices::Binding,
    lease_epoch: u64,
    owner_id: impl Into<String>,
    call_prefix: &str,
    steps: Vec<divekit_devices::ActionStep>,
) -> divekit_devices::ActionEnvelope {
    divekit_devices::ActionEnvelope {
        binding,
        lease_epoch,
        lease_id: None,
        owner_id: owner_id.into(),
        frame_ref: None,
        call_id: format!("{call_prefix}-{}", uuid::Uuid::new_v4().simple()),
        coordinate_mode: divekit_devices::CoordinateMode::TargetPixels,
        steps,
        observe_after: false,
        override_human_takeover: None,
    }
}

pub(crate) fn select_native_remote_target_from_snapshot<E: std::fmt::Display>(
    snapshot_result: Result<divekit_devices::SnapshotResponse, E>,
    explicit_target: Option<&str>,
) -> NativeRemoteSelection {
    match snapshot_result {
        Ok(snap) => select_native_remote_target_from_records(&snap.records, explicit_target),
        Err(err) => {
            if let Some(target_id) = explicit_target {
                NativeRemoteSelection::OwnedUnavailable(format!(
                    "DeviceRuntime IPC snapshot failed while resolving '{target_id}': {err}; refusing legacy v1 fallback"
                ))
            } else {
                NativeRemoteSelection::NotOwned
            }
        }
    }
}

async fn select_ipc_remote_target(
    client: &divekit_devices::DeviceIpcClient,
    explicit_target: Option<&str>,
) -> NativeRemoteSelection {
    select_native_remote_target_from_snapshot(
        client.snapshot(divekit_devices::CatalogScope::default()).await,
        explicit_target,
    )
}

async fn select_remote_provider(
    providers: &[Arc<cua_targets::UuRemoteBusClient>],
    explicit_target: Option<&str>,
    cancel: &CancellationToken,
) -> Option<Arc<cua_targets::UuRemoteBusClient>> {
    if providers.is_empty() {
        return None;
    }
    if let Some(target_id) = explicit_target {
        for client in providers {
            if let Ok(targets) = client.list_targets(cancel.child_token()).await
                && targets.iter().any(|t| t.id == target_id && t.online)
            {
                return Some(Arc::clone(client));
            }
        }
        return None;
    }
    Some(Arc::clone(&providers[0]))
}

/// Windows `CREATE_NO_WINDOW` process creation flag (`0x0800_0000`) preventing
/// flashing console windows whenever background adapters spawn helper commands.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = cua_targets::win_process::CREATE_NO_WINDOW;

/// Configures a `tokio::process::Command` so it never flashes a console window on Windows.
pub fn configure_hidden_command(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Structured error returned by [`run_supervised_subprocess`].
#[derive(Clone, Debug)]
pub(crate) struct SubprocessError {
    pub code: &'static str,
    pub message: String,
}

/// Executes a child command with `CREATE_NO_WINDOW`, optional `stdin` payload,
/// Win32 Job Object process-tree ownership (killing the entire descendant tree on
/// timeout/cancel/drop), and a single unified timeout covering BOTH `stdin` write
/// and `stdout`/`stderr` collection.
pub(crate) async fn run_supervised_subprocess(
    command: &str,
    args: &[String],
    stdin_bytes: Option<&[u8]>,
    timeout: Option<Duration>,
    cancel: &CancellationToken,
) -> Result<std::process::Output, SubprocessError> {
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_hidden_command(&mut cmd);

    let mut child = cmd.spawn().map_err(|err| SubprocessError {
        code: "spawn_failed",
        message: format!("failed to spawn {command:?}: {err}"),
    })?;

    #[cfg(windows)]
    let job = cua_targets::win_process::WinJobObject::new().ok().inspect(|j| {
        if let Some(handle) = child.raw_handle() {
            let _ = j.assign_raw_handle(handle as _);
        }
    });

    let mut stdin_pipe = child.stdin.take();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let run_io_and_wait = async {
        let write_fut = async move {
            if let (Some(mut stdin), Some(bytes)) = (stdin_pipe.take(), stdin_bytes) {
                stdin.write_all(bytes).await.map_err(|err| SubprocessError {
                    code: "stdin_failed",
                    message: format!("failed writing stdin to {command:?}: {err}"),
                })?;
                let _ = stdin.shutdown().await;
            }
            Ok::<(), SubprocessError>(())
        };
        let read_stdout = async move {
            let mut buf = Vec::new();
            if let Some(mut out) = stdout_pipe.take() {
                out.read_to_end(&mut buf)
                    .await
                    .map_err(|err| SubprocessError {
                        code: "io_failed",
                        message: format!("failed reading stdout from {command:?}: {err}"),
                    })?;
            }
            Ok::<Vec<u8>, SubprocessError>(buf)
        };
        let read_stderr = async move {
            let mut buf = Vec::new();
            if let Some(mut err_pipe) = stderr_pipe.take() {
                err_pipe
                    .read_to_end(&mut buf)
                    .await
                    .map_err(|err| SubprocessError {
                        code: "io_failed",
                        message: format!("failed reading stderr from {command:?}: {err}"),
                    })?;
            }
            Ok::<Vec<u8>, SubprocessError>(buf)
        };

        let (w_res, out_res, err_res, status_res) = tokio::join!(
            write_fut,
            read_stdout,
            read_stderr,
            child.wait()
        );
        let status = status_res.map_err(|err| SubprocessError {
            code: "io_failed",
            message: format!("failed waiting for {command:?}: {err}"),
        })?;
        // If the child exited quickly before consuming all of stdin (e.g. non-zero exit),
        // prefer returning its exit output/stderr rather than masking it with BrokenPipe.
        if let Err(stdin_err) = w_res
            && status.success()
        {
            return Err(stdin_err);
        }
        let stdout = out_res?;
        let stderr = err_res?;
        Ok(std::process::Output {
            status,
            stdout,
            stderr,
        })
    };

    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            Err(SubprocessError {
                code: "cancelled",
                message: format!("subprocess {command:?} cancelled"),
            })
        }
        res = async {
            match timeout {
                Some(dur) => tokio::time::timeout(dur, run_io_and_wait)
                    .await
                    .map_err(|_| SubprocessError {
                        code: "timeout",
                        message: format!("subprocess {command:?} timed out after {} ms", dur.as_millis()),
                    })?,
                None => run_io_and_wait.await,
            }
        } => res,
    };

    if result.is_err() {
        #[cfg(windows)]
        if let Some(ref j) = job {
            j.terminate(1);
        }
        let _ = child.start_kill();
    }
    result
}

/// Source-specific observation proof carried with each [`TileFrame`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderObservation {
    LocalE1 {
        observation_id: u64,
        source_bounds: Rect,
        roi_bounds: Rect,
    },
    AndroidPhone {
        serial: String,
        seq: u64,
        /// Exact DeviceRuntime geometry binding captured alongside this tile frame so
        /// coordinate actions reject rotated/stale coordinates instead of rebinding (R4-11).
        binding: Option<divekit_devices::Binding>,
        /// Physical touch dimensions `(w, h)` matching this tile frame's coordinate space.
        source_dims: (u32, u32),
    },
    RemoteBus {
        target_id: String,
        screenshot_id: Option<String>,
        seq: u64,
        logical_size: (u32, u32),
        crop_bounds: Option<Rect>,
    },
    Camera {
        seq: u64,
    },
    Script {
        seq: u64,
    },
}

/// One decoded RGBA frame snapshot emitted by an independent async [`TileSource`].
#[derive(Clone, Debug)]
pub struct TileFrame {
    pub binding: TileBinding,
    pub seq: u64,
    pub received_at: Instant,
    /// Wall-clock unix ms when the underlying source actually produced this frame
    /// (preserved across keepalives so stale static frames are never stamped with `now`, R4-10).
    pub captured_at_ms: u64,
    pub image: Arc<RgbaImage>,
    pub geometry: Arc<SourceGeometry>,
    pub proof: ProviderObservation,
}

/// Latest observable state published via `tokio::sync::watch` by each source.
#[derive(Clone, Debug)]
pub enum TileState {
    Starting,
    Live(Arc<TileFrame>),
    Stale {
        last_frame: Option<Arc<TileFrame>>,
        reason: String,
        since: Instant,
    },
    Offline {
        reason: String,
        since: Instant,
    },
    HumanTakeover {
        last_frame: Option<Arc<TileFrame>>,
        reason: String,
    },
    Revoked {
        reason: String,
    },
}

impl TileState {
    #[must_use]
    pub fn status(&self) -> TileStatus {
        match self {
            Self::Starting => TileStatus::Starting,
            Self::Live(_) => TileStatus::Live,
            Self::Stale { .. } => TileStatus::Stale,
            Self::Offline { .. } => TileStatus::Offline,
            Self::HumanTakeover { .. } => TileStatus::HumanTakeover,
            Self::Revoked { .. } => TileStatus::Revoked,
        }
    }

    #[must_use]
    pub fn latest_frame(&self) -> Option<&Arc<TileFrame>> {
        match self {
            Self::Live(f) => Some(f),
            Self::Stale { last_frame, .. } | Self::HumanTakeover { last_frame, .. } => {
                last_frame.as_ref()
            }
            Self::Starting | Self::Offline { .. } | Self::Revoked { .. } => None,
        }
    }
}

/// Reason a source was nudged to capture a fresh frame immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshCause {
    Initial,
    ActionCompleted,
    Inspect,
    StaleRecovery,
    Reconnect,
}

/// Targeted action delivered to a [`SurfaceControl`] after unprojection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SurfaceAction {
    Tap {
        x: i32,
        y: i32,
        button: String,
        count: u32,
    },
    Swipe {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        duration_ms: u32,
    },
    LongPress {
        x: i32,
        y: i32,
        duration_ms: u32,
    },
    Scroll {
        x: i32,
        y: i32,
        delta_x: i32,
        delta_y: i32,
    },
    Key {
        key: String,
    },
    Text {
        text: String,
    },
    ReleaseAll,
}

/// Structured execution receipt returned by an external [`SurfaceControl`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectReceipt {
    pub accepted: bool,
    pub effect: String,
    pub detail: Option<String>,
    pub raw: Option<Value>,
}

impl EffectReceipt {
    #[must_use]
    pub fn applied(detail: impl Into<String>) -> Self {
        Self {
            accepted: true,
            effect: "applied".to_owned(),
            detail: Some(detail.into()),
            raw: None,
        }
    }
}

/// Structured failure returned by an external [`SurfaceControl`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceError {
    pub code: String,
    pub message: String,
    pub delivery: divekit_devices::DeliveryStatus,
}

impl SurfaceError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            delivery: divekit_devices::DeliveryStatus::NotDispatched,
        }
    }

    pub fn with_delivery(mut self, delivery: divekit_devices::DeliveryStatus) -> Self {
        self.delivery = delivery;
        self
    }
}

impl From<cua_targets::TargetError> for SurfaceError {
    fn from(err: cua_targets::TargetError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

impl std::fmt::Display for SurfaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Read-only observation side of any heterogeneous surface source.
pub trait TileSource: Send + Sync {
    fn surface_id(&self) -> &SurfaceId;
    fn kind(&self) -> SurfaceKind;
    fn default_label(&self) -> String;
    fn default_role(&self) -> HitRole;
    fn domain(&self) -> &ControlDomain;
    fn latest(&self) -> watch::Receiver<Arc<TileState>>;
    fn request_refresh(&self, cause: RefreshCause);
    /// False for static disabled/unavailable stubs where `reconnect` cannot trigger
    /// a real refresh (M6).
    fn supports_refresh(&self) -> bool {
        true
    }
    /// Optional high-resolution native PNG capture for evidence screenshots
    /// (e.g. Android `adb exec-out screencap -p` instead of scaled H.264 stream frames).
    fn capture_native_png(
        &self,
        _cancel: CancellationToken,
    ) -> SessionFuture<'_, Option<Vec<u8>>> {
        Box::pin(async { None })
    }
    fn shutdown(&self) -> SessionFuture<'_, ()>;
}

/// Receipt returned by [`SurfaceControl::stop_owned`] during emergency stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopOwnedReceipt {
    pub attempted: bool,
    pub confirmed: bool,
    pub in_flight_unknown: bool,
    pub detail: Option<String>,
}

/// Input control side implemented ONLY by controllable surfaces (never cameras).
pub trait SurfaceControl: Send + Sync {
    fn domain(&self) -> &ControlDomain;
    fn execute(
        &self,
        action: SurfaceAction,
        observation: Option<&ProviderObservation>,
        source_size: (u32, u32),
        cancel: CancellationToken,
    ) -> SessionFuture<'_, Result<EffectReceipt, SurfaceError>>;

    /// True if this control domain may currently hold stateful input (e.g. a
    /// custom action script or remote session after dispatching actions).
    fn has_held_state(&self) -> bool {
        false
    }

    /// Out-of-band emergency stop for this control domain. Stateless discrete
    /// endpoints (such as one-shot ADB input commands) honestly report
    /// `attempted: false, confirmed: true`.
    fn stop_owned(&self) -> SessionFuture<'_, Result<StopOwnedReceipt, String>> {
        Box::pin(async {
            Ok(StopOwnedReceipt {
                attempted: false,
                confirmed: true,
                in_flight_unknown: false,
                detail: None,
            })
        })
    }
}

/// Combined surface object held inside [`SurfaceRouter`].
pub trait ControlSurface: TileSource {
    fn control(&self) -> Option<&dyn SurfaceControl>;
}

/// Detects PNG or JPEG magic bytes and decodes them into an `RgbaImage`.
pub fn decode_image_bytes_to_rgba(bytes: &[u8]) -> Result<RgbaImage, String> {
    if bytes.len() < 8 {
        return Err("image payload too short".to_owned());
    }
    let format = if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        image::ImageFormat::Png
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        image::ImageFormat::Jpeg
    } else {
        image::guess_format(bytes).map_err(|err| format!("unrecognized image format: {err}"))?
    };
    let dynamic = image::load_from_memory_with_format(bytes, format)
        .map_err(|err| format!("failed to decode {format:?} image: {err}"))?;
    Ok(dynamic.to_rgba8())
}

/// Converts RGBA8 bytes to tightly packed I420 (BT.601 limited range) for OpenH264.
/// Delegates directly to `native_capture`'s SIMD `yuv` converter on Windows;
/// on other targets callers fall back cleanly to `VideoPixelFormat::Rgb24`.
pub fn rgba_to_i420(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
        return Err(format!(
            "I420 conversion requires non-zero even dimensions, got {width}x{height}"
        ));
    }
    if rgba.len() != w * h * 4 {
        return Err(format!(
            "RGBA buffer size {} does not match {width}x{height}x4",
            rgba.len()
        ));
    }
    #[cfg(windows)]
    {
        crate::native_capture::rgba_to_i420_bytes_pub(rgba, width, height)
    }
    #[cfg(not(windows))]
    {
        Err("SIMD RGBA->I420 unavailable on non-Windows host; falling back to RGB24".to_owned())
    }
}
