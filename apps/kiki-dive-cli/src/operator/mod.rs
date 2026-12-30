//! Form B Kiki Dive Operator execution layer (BYOK + SkyDive) wired into `DaemonServer`.

pub mod delivery;
pub mod evidence;
pub mod resolver;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cua_brain::skydive::{
    OperatorSessionGuard, SkydiveRtcTransport, SurfaceLayoutKind, UserTextFollowUp,
};
use cua_brain::tool_catalog::DeliveryPort;
use divekit_contract::{ImageFormat, MonitorInfo, ObservationMeta, strip_prefix_ascii_ci};
use kiki_dive_runtime::config::{AppConfig, SkydiveAccessMethod};
use kiki_dive_runtime::daemon::{
    ArtifactKind, BindingReport, ConfirmedBinding, ContextFidelity, DiscoverRequest,
    DiscoverResponse, EvidenceMode, OperatorArtifact, OperatorBlocker, OperatorContextMode,
    OperatorEngine, OperatorMode, OperatorPreparedRun, OperatorReceipt, OperatorResourceKey,
    OperatorRunContext, OperatorRunner, OperatorStartError, OperatorStatus, OperatorSteerCommand,
    OperatorSteerError, OperatorSteerSink, OperatorSurfaces, OperatorTaskContract,
    OperatorTraceEventInput, ResourceReservation, SteerDelivery, SurfaceLayoutPreference,
    TargetBinding, normalize_resource_reservations,
};
use uuid::Uuid;
use kiki_dive_runtime::telemetry::JsonlLedger;
use futures::future::BoxFuture;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

use crate::brain_run::{
    BrainConfig, ChatFollowUpRequest, ChatModelSwitchRequest, ChatSessionHooks, ChatToolOutcome,
    ChatTurnEvent, InputSource, OperatorByokRunContext, execute_operator_byok,
};
use crate::e1_client::E1Client;
use crate::operator::delivery::{OperatorDeliveryPort, OperatorDeliveryState};
use crate::operator::evidence::{
    HostObservationSample, SettlementInput, WaitForOutcome, evaluate_wait_for,
    settle_operator_receipt, settle_operator_receipt_with_wait_for_and_tile_freshness,
};
use crate::skydive_cli::{
    SkydiveConnectCliOverrides, build_production_runtime_with_gate, run_connect_with_runtime,
    skydive_credential_with_env,
};
use crate::surfaces::{SurfacePlan, SurfaceRouter, SurfaceTileConfig};
use crate::tool_wiring::{MountTargetScope, OperatorActionDeliveryTracker};

pub type SkydiveTransportFactory =
    Arc<dyn Fn() -> Box<dyn SkydiveRtcTransport> + Send + Sync>;

/// Production Form B [`OperatorRunner`] supporting both BYOK (Zenpi + DesktopE1Runtime)
/// and SkyDive (realtime WebRTC + multi-surface Mosaic) under one host evidence settler.
#[derive(Clone, Default)]
pub struct FormBOperatorRunner {
    skydive_transport_factory: Option<SkydiveTransportFactory>,
    remote_bus_dir_override: Option<std::path::PathBuf>,
    device_runtime: Option<Arc<divekit_devices::DeviceRuntime>>,
}

impl FormBOperatorRunner {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inject a deterministic offline SkyDive transport factory (used by offline integration tests).
    #[must_use]
    pub fn with_skydive_transport_factory(mut self, factory: SkydiveTransportFactory) -> Self {
        self.skydive_transport_factory = Some(factory);
        self
    }

    /// Inject an isolated `kiki.cua.provider.v1` bus directory (used by offline integration tests).
    #[must_use]
    pub fn with_remote_bus_dir_override(mut self, dir: std::path::PathBuf) -> Self {
        self.remote_bus_dir_override = Some(dir);
        self
    }

    /// Attach the resident [`divekit_devices::DeviceRuntime`] so `operator discover` exposes
    /// live Android phones (`phone:<serial>`) and remote desktop targets directly.
    #[must_use]
    pub fn with_device_runtime(mut self, runtime: Arc<divekit_devices::DeviceRuntime>) -> Self {
        // A resident can lose ownership between runner construction and IPC mount.
        // Only pin separately injected runtimes; resolve the resident slot at use time.
        self.device_runtime = crate::resident_daemon::shared_device_runtime()
            .is_none_or(|shared| !Arc::ptr_eq(&shared, &runtime))
            .then_some(runtime);
        self
    }
}

#[derive(Clone, Debug)]
struct ResolvedTargetPlan {
    /// True when local desktop capture/observation is involved.
    includes_local_desktop: bool,
    /// Human/protocol target label for single-target BYOK runs.
    single_target_label: String,
    /// Explicit local display selector (`local:primary`, `local:monitor-N`) if specified.
    local_monitor_selector: Option<String>,
    /// Concrete resolved Android ADB serial when targeting a single phone.
    phone_serial: Option<String>,
    /// Canonical `kiki.cua.provider.v1` remote target ID (with `remote:` wrapper stripped).
    remote_target_id: Option<String>,
    /// Projected in-memory `SurfacePlan` for SkyDive runs (single remote/phone or multi-surface).
    surface_plan: Option<SurfacePlan>,
    /// Resolved target bindings reported in `OperatorReceipt.targets`.
    targets: Vec<TargetBinding>,
}

fn project_surface_plan(
    surfaces: &OperatorSurfaces,
    resolved_resources: &[ResourceReservation],
    contract_mode: OperatorMode,
) -> Result<(SurfacePlan, Vec<TargetBinding>), OperatorStartError> {
    let layout = match surfaces.layout {
        SurfaceLayoutPreference::Auto => SurfaceLayoutKind::Auto,
        SurfaceLayoutPreference::Single => SurfaceLayoutKind::Single,
        SurfaceLayoutPreference::Split => SurfaceLayoutKind::Split,
        SurfaceLayoutPreference::Grid => SurfaceLayoutKind::Grid,
        SurfaceLayoutPreference::Strip => SurfaceLayoutKind::Strip,
    };
    // R4-08: `resolve_contract_targets` pins each `phone:auto` tile directly onto
    // `surfaces.tiles[*].tile_ref` BEFORE this runs, so explicit `phone:A` and dynamic
    // `phone:auto` tiles never collide via sorted `BTreeMap` resource lookup. Only fall back
    // to `resolved_resources` when there is a single unambiguous resolved phone resource and
    // no explicit non-auto phone tile already claims it.
    let explicit_phone_serials: std::collections::HashSet<String> = surfaces
        .tiles
        .iter()
        .filter_map(|t| {
            let trimmed = t.tile_ref.trim();
            strip_prefix_ascii_ci(trimmed, "phone:")
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                .map(str::to_owned)
        })
        .collect();
    let fallback_auto_phone = {
        let mut candidates: Vec<&str> = resolved_resources
            .iter()
            .filter_map(|r| match &r.key {
                OperatorResourceKey::Phone(s)
                    if !s.eq_ignore_ascii_case("auto")
                        && !explicit_phone_serials.contains(s.as_str()) =>
                {
                    Some(s.as_str())
                }
                _ => None,
            })
            .collect();
        if candidates.len() == 1 {
            candidates.pop().map(str::to_owned)
        } else {
            None
        }
    };
    let mut tiles = Vec::with_capacity(surfaces.tiles.len());
    let mut bindings = Vec::with_capacity(surfaces.tiles.len());
    for tile in &surfaces.tiles {
        let trimmed_ref = tile.tile_ref.trim();
        let lower_ref = trimmed_ref.to_ascii_lowercase();
        let resolved_ref = if (lower_ref == "phone" || lower_ref == "phone:auto")
            && let Some(ref serial) = fallback_auto_phone
        {
            format!("phone:{serial}")
        } else {
            tile.tile_ref.clone()
        };
        let mode_str = if contract_mode == OperatorMode::Observe || lower_ref.starts_with("camera:")
        {
            "observe".to_owned()
        } else {
            tile.mode.as_plan_str().to_owned()
        };
        bindings.push(TargetBinding {
            tile: Some(tile.id.clone()),
            target: resolved_ref.clone(),
        });
        tiles.push(SurfaceTileConfig {
            id: tile.id.clone(),
            source_ref: resolved_ref,
            label: None,
            mode: Some(mode_str),
            rotation: None,
            rect: None,
            rect_px: None,
            z: None,
            header_px: None,
            script: None,
            poll_interval_ms: None,
            stale_after_ms: None,
        });
    }
    let plan = SurfacePlan {
        layout,
        main: surfaces.main.clone(),
        split_ratio: None,
        header_px: None,
        border_px: None,
        layout_script: None,
        tiles,
    };
    plan.validate()
        .map_err(|err| OperatorStartError::new("invalid_surface_plan", err))?;
    Ok((plan, bindings))
}

fn resolve_target_plan(
    contract: &OperatorTaskContract,
    resolved_resources: &[ResourceReservation],
    chosen_engine: OperatorEngine,
) -> Result<ResolvedTargetPlan, OperatorStartError> {
    if let Some(ref surfaces) = contract.surfaces {
        let (plan, targets) =
            project_surface_plan(surfaces, resolved_resources, contract.mode)?;
        let includes_local = plan.includes_local_desktop();
        return Ok(ResolvedTargetPlan {
            includes_local_desktop: includes_local,
            single_target_label: targets
                .first()
                .map(|t| t.target.clone())
                .unwrap_or_else(|| "local:desktop".to_owned()),
            local_monitor_selector: None,
            phone_serial: None,
            remote_target_id: None,
            surface_plan: Some(plan),
            targets,
        });
    }

    if contract.is_pure_tools() {
        return Ok(ResolvedTargetPlan {
            includes_local_desktop: false,
            single_target_label: "tools".to_owned(),
            local_monitor_selector: None,
            phone_serial: None,
            remote_target_id: None,
            surface_plan: None,
            targets: Vec::new(),
        });
    }

    let raw_target = contract
        .effective_target_or_default()
        .unwrap_or("local:desktop");
    let lower = raw_target.to_ascii_lowercase();

    if lower == "local:desktop" {
        return Ok(ResolvedTargetPlan {
            includes_local_desktop: true,
            single_target_label: "local:desktop".to_owned(),
            local_monitor_selector: None,
            phone_serial: None,
            remote_target_id: None,
            surface_plan: None,
            targets: vec![TargetBinding {
                tile: None,
                target: "local:desktop".to_owned(),
            }],
        });
    }

    if lower == "local:primary" || lower.starts_with("local:monitor-") {
        return Ok(ResolvedTargetPlan {
            includes_local_desktop: true,
            single_target_label: raw_target.to_owned(),
            local_monitor_selector: Some(raw_target.to_owned()),
            phone_serial: None,
            remote_target_id: None,
            surface_plan: None,
            targets: vec![TargetBinding {
                tile: None,
                target: raw_target.to_owned(),
            }],
        });
    }

    if let Some(raw_serial) = strip_prefix_ascii_ci(raw_target, "phone:") {
        let resolved_serial = resolved_resources
            .iter()
            .find_map(|r| match &r.key {
                OperatorResourceKey::Phone(s) if !s.eq_ignore_ascii_case("auto") => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_else(|| raw_serial.trim().to_owned());
        let resolved_label = format!("phone:{resolved_serial}");
        let surface_plan = if chosen_engine == OperatorEngine::Skydive {
            let mode_str = if contract.mode == OperatorMode::Observe {
                "observe"
            } else {
                "direct"
            };
            let plan = SurfacePlan {
                layout: SurfaceLayoutKind::Single,
                main: Some("P1".to_owned()),
                split_ratio: None,
                header_px: None,
                border_px: None,
                layout_script: None,
                tiles: vec![SurfaceTileConfig {
                    id: "P1".to_owned(),
                    source_ref: resolved_label.clone(),
                    label: None,
                    mode: Some(mode_str.to_owned()),
                    rotation: None,
                    rect: None,
                    rect_px: None,
                    z: None,
                    header_px: None,
                    script: None,
                    poll_interval_ms: None,
                    stale_after_ms: None,
                }],
            };
            plan.validate()
                .map_err(|err| OperatorStartError::new("invalid_surface_plan", err))?;
            Some(plan)
        } else {
            None
        };
        return Ok(ResolvedTargetPlan {
            includes_local_desktop: false,
            single_target_label: resolved_label.clone(),
            local_monitor_selector: None,
            phone_serial: Some(resolved_serial),
            remote_target_id: None,
            surface_plan,
            targets: vec![TargetBinding {
                tile: (chosen_engine == OperatorEngine::Skydive).then(|| "P1".to_owned()),
                target: resolved_label,
            }],
        });
    }

    if lower.starts_with("uu:")
        || lower.starts_with("uu-device:")
        || lower.starts_with("uuyc:")
        || lower.starts_with("pve:")
        || lower.starts_with("v42:")
        || lower.starts_with("vnc:")
        || lower.starts_with("remote:")
    {
        let canonical_remote_id = divekit_contract::canonicalize_target_key(raw_target);
        let source_ref = format!("remote:{canonical_remote_id}");
        let includes_local_desktop = canonical_remote_id.starts_with("uu:")
            || canonical_remote_id.starts_with("uu-device:");
        let surface_plan = if chosen_engine == OperatorEngine::Skydive {
            let mode_str = if contract.mode == OperatorMode::Observe {
                "observe"
            } else {
                "direct"
            };
            let plan = SurfacePlan {
                layout: SurfaceLayoutKind::Single,
                main: Some("R1".to_owned()),
                split_ratio: None,
                header_px: None,
                border_px: None,
                layout_script: None,
                tiles: vec![SurfaceTileConfig {
                    id: "R1".to_owned(),
                    source_ref,
                    label: None,
                    mode: Some(mode_str.to_owned()),
                    rotation: None,
                    rect: None,
                    rect_px: None,
                    z: None,
                    header_px: None,
                    script: None,
                    poll_interval_ms: None,
                    stale_after_ms: None,
                }],
            };
            plan.validate()
                .map_err(|err| OperatorStartError::new("invalid_surface_plan", err))?;
            Some(plan)
        } else {
            None
        };
        return Ok(ResolvedTargetPlan {
            includes_local_desktop,
            single_target_label: raw_target.to_owned(),
            local_monitor_selector: None,
            phone_serial: None,
            remote_target_id: Some(canonical_remote_id),
            surface_plan,
            targets: vec![TargetBinding {
                tile: (chosen_engine == OperatorEngine::Skydive).then(|| "R1".to_owned()),
                target: raw_target.to_owned(),
            }],
        });
    }

    Err(OperatorStartError::new(
        "unsupported_target",
        format!("unsupported operator target '{raw_target}'"),
    ))
}

fn build_mount_target_scope(
    contract: &OperatorTaskContract,
    target_plan: &ResolvedTargetPlan,
    engine: OperatorEngine,
    delivery_tracker: Arc<OperatorActionDeliveryTracker>,
    remote_bus_dir_override: Option<std::path::PathBuf>,
    lease_owner_id: Option<String>,
) -> MountTargetScope {
    let mut allow_ego = false;
    let mut mcp_servers = BTreeSet::new();
    if let Some(tools) = &contract.tools {
        for raw in tools {
            if OperatorResourceKey::for_browser_tool(raw).is_some() {
                allow_ego = true;
            } else if let Some(server_id) = raw.trim().strip_prefix("mcp:").or_else(|| raw.trim().strip_prefix("MCP:")) {
                let sid = server_id.trim();
                if !sid.is_empty() {
                    mcp_servers.insert(sid.to_owned());
                }
            }
        }
    }

    let allow_android = engine == OperatorEngine::Byok && target_plan.phone_serial.is_some();
    let pinned_android_serials = if allow_android {
        let mut set = BTreeSet::new();
        if let Some(ref serial) = target_plan.phone_serial {
            set.insert(serial.clone());
        }
        Some(set)
    } else {
        None
    };

    let allow_remote = engine == OperatorEngine::Byok && target_plan.remote_target_id.is_some();
    let pinned_remote_target = allow_remote
        .then(|| target_plan.remote_target_id.clone())
        .flatten();

    MountTargetScope {
        forbid_standalone_ego: contract.forbid_standalone_ego,
        allow_ego,
        allow_android,
        pinned_android_serials,
        allow_remote,
        pinned_remote_target,
        expose_remote_takeover: false,
        allow_mcp: !mcp_servers.is_empty(),
        selected_mcp_servers: (!mcp_servers.is_empty()).then_some(mcp_servers),
        allowed_tool_names: None,
        observe_only: contract.mode == OperatorMode::Observe,
        // R4-07: Lightweight follow-up (`ReadOnly`) strips mutating MCP tools
        // (`read_only_hint == false`) while keeping read-only navigation/queries.
        mcp_read_only: contract.mode != OperatorMode::Execute,
        target_label: Some(target_plan.single_target_label.clone()),
        action_delivery_tracker: Some(delivery_tracker),
        remote_bus_dir_override,
        lease_owner_id,
    }
}

pub(crate) fn skydive_available(app: &AppConfig, has_transport_override: bool) -> bool {
    let key_env = match app.skydive.access_method {
        SkydiveAccessMethod::LocalOauth => {
            crate::skydive_cli::SKYDIVE_OAUTH_TOKEN_ENV.to_owned()
        }
        SkydiveAccessMethod::Relay => app
            .ui
            .skydive_gateway
            .key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(cua_brain::catalog::CPR_SKYDIVE_KEY_ENV)
            .to_owned(),
    };
    if skydive_credential_with_env(Some(&key_env)).is_ok() {
        return true;
    }
    has_transport_override && !app.ui.skydive_gateway.base_url.trim().is_empty()
}

fn is_local_display_target(target: &str) -> bool {
    let trimmed = target.trim();
    trimmed.eq_ignore_ascii_case("display")
        || strip_prefix_ascii_ci(trimmed, "display:").is_some()
        || trimmed.eq_ignore_ascii_case("local:desktop")
        || trimmed.eq_ignore_ascii_case("local:primary")
        || strip_prefix_ascii_ci(trimmed, "local:monitor-").is_some()
}

/// Resolve `local:primary`, `local:monitor-N`, `display:primary`, `display:monitor-N`, or an
/// explicit native monitor ID against the live E1 monitor list using the exact `sorted_monitors`
/// order shared with `dive_targets` (OP-RUST-3 / design §2).
pub(crate) fn resolve_local_monitor_id(selector: &str, monitors: &[MonitorInfo]) -> Option<String> {
    if monitors.is_empty() {
        return None;
    }
    let ordered = crate::cua_cli::sorted_monitors(monitors.to_vec());
    let trimmed = selector.trim();
    if trimmed.eq_ignore_ascii_case("local:primary")
        || trimmed.eq_ignore_ascii_case("display:primary")
    {
        return ordered.first().map(|m| m.id.clone());
    }
    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "local:monitor-")
        .or_else(|| strip_prefix_ascii_ci(trimmed, "local:monitor:"))
        .or_else(|| strip_prefix_ascii_ci(trimmed, "display:monitor-"))
        .or_else(|| strip_prefix_ascii_ci(trimmed, "display:monitor:"))
    {
        let idx = rest.parse::<usize>().ok()?;
        return ordered.get(idx).map(|m| m.id.clone());
    }
    let candidate = strip_prefix_ascii_ci(trimmed, "display:").unwrap_or(trimmed);
    ordered
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(candidate))
        .map(|m| m.id.clone())
}

/// Persist one local E1 observation screenshot for `evidence_mode: "screenshot"` using the real
/// encoded [`ImageFormat`] extension (`.png` / `.jpg`). Only skips when a password field is
/// actively focused, and always returns an explicit warning when skipped or unwritable.
pub(crate) fn save_local_observation_screenshot(
    meta: &ObservationMeta,
    image_bytes: &[u8],
    run_dir: &Path,
    task_uuid: Uuid,
    target: &str,
) -> (Option<String>, Option<OperatorArtifact>, Option<String>) {
    let has_focused_password_node = meta.accessibility.as_ref().is_some_and(|ax| {
        ax.nodes.iter().any(|n| {
            n.is_password
                && n.states
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case("focused"))
        })
    });
    if has_focused_password_node {
        return (
            None,
            None,
            Some("Final screenshot evidence skipped because a password field is focused.".into()),
        );
    }
    if image_bytes.is_empty() {
        return (
            None,
            None,
            Some(
                "Final screenshot evidence unavailable because host capture returned empty image bytes."
                    .into(),
            ),
        );
    }
    let ext = match meta.format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpg",
    };
    let art_dir = run_dir.join("operator-artifacts");
    if std::fs::create_dir_all(&art_dir).is_ok() {
        let art_id = format!("obs-{}", meta.observation_id);
        let art_path = art_dir.join(format!("{}-{art_id}.{ext}", task_uuid.simple()));
        if std::fs::write(&art_path, image_bytes).is_ok() && std::fs::metadata(&art_path).is_ok() {
            return (
                Some(art_id.clone()),
                Some(OperatorArtifact {
                    id: art_id,
                    kind: ArtifactKind::Screenshot,
                    path: art_path.to_string_lossy().into_owned(),
                    target: target.to_owned(),
                }),
                None,
            );
        }
    }
    (
        None,
        None,
        Some("Final screenshot evidence could not be written to operator-artifacts directory.".into()),
    )
}

fn phone_evidence_timeout_ms(value: Option<&str>) -> u64 {
    value.and_then(|s| s.trim().parse().ok()).unwrap_or(12_000)
}

async fn await_phone_evidence(
    capture: impl Future<Output = Option<Vec<u8>>>,
    cancel: &tokio_util::sync::CancellationToken,
    timeout_ms: u64,
) -> Result<Vec<u8>, String> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("native_capture_cancelled".to_owned()),
        png = capture => png.filter(|bytes| !bytes.is_empty())
            .ok_or_else(|| "native_capture_unavailable".to_owned()),
        _ = tokio::time::sleep(Duration::from_millis(timeout_ms)), if timeout_ms != 0 => {
            cancel.cancel();
            Err(format!("native_capture_timeout_{timeout_ms}ms"))
        }
    }
}

fn is_phone_target(target: &str) -> bool {
    strip_prefix_ascii_ci(target.trim(), "phone:")
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

fn save_png_tile_screenshot(
    png_bytes: &[u8],
    run_dir: &Path,
    task_uuid: Uuid,
    tile_id: &str,
    target: &str,
) -> (Option<String>, Option<OperatorArtifact>, Option<String>) {
    if png_bytes.is_empty() {
        return (
            None,
            None,
            Some(format!(
                "Final screenshot evidence for tile '{tile_id}' returned empty PNG bytes."
            )),
        );
    }
    let art_dir = run_dir.join("operator-artifacts");
    if std::fs::create_dir_all(&art_dir).is_ok() {
        let safe_tile: String = tile_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        // R4-13: Append a per-artifact UUID so non-ASCII/same-length tile IDs (e.g. "甲机" vs "乙机")
        // never collide on sanitized filenames or `(task_id, artifact_id)` DB keys.
        let unique = Uuid::new_v4().simple();
        let art_id = format!("tile-{safe_tile}-{unique}");
        let art_path = art_dir.join(format!("{}-{art_id}.png", task_uuid.simple()));
        if std::fs::write(&art_path, png_bytes).is_ok()
            && std::fs::metadata(&art_path).is_ok_and(|m| m.len() > 0)
        {
            return (
                Some(art_id.clone()),
                Some(OperatorArtifact {
                    id: art_id,
                    kind: ArtifactKind::Screenshot,
                    path: art_path.to_string_lossy().into_owned(),
                    target: target.to_owned(),
                }),
                None,
            );
        }
    }
    (
        None,
        None,
        Some(format!(
            "Final screenshot evidence for tile '{tile_id}' could not be written to operator-artifacts directory."
        )),
    )
}

fn save_rgba_tile_screenshot(
    rgba: &image::RgbaImage,
    run_dir: &Path,
    task_uuid: Uuid,
    tile_id: &str,
    target: &str,
) -> (Option<String>, Option<OperatorArtifact>, Option<String>) {
    match divekit_frame::encode_png_rgba(
        rgba,
        divekit_contract::PngCompression::Fast,
        divekit_contract::PngFilter::Sub,
    ) {
        Ok(png_bytes) => save_png_tile_screenshot(&png_bytes, run_dir, task_uuid, tile_id, target),
        Err(_) => (
            None,
            None,
            Some(format!(
                "Final screenshot evidence for tile '{tile_id}' could not be encoded as PNG."
            )),
        ),
    }
}

/// Persist a SkyDive tile screenshot for `evidence_mode: "screenshot"`.
/// For `phone:*` targets, prefers a native full-resolution PNG capture from the backing
/// phone surface (`KIKIDIVE_PHONE_EVIDENCE_SCREENSHOT_TIMEOUT_MS`, default 12s, 0 unlimited) so small text and prices
/// remain legible instead of the downscaled H.264 stream frame, and seamlessly falls back
/// to `fallback_rgba` if native capture is unavailable, times out, or fails.
async fn save_skydive_tile_screenshot(
    router: &SurfaceRouter,
    tile_id: &str,
    target: &str,
    fallback_rgba: Option<&image::RgbaImage>,
    fallback_captured_at_ms: Option<u64>,
    run_dir: &Path,
    task_uuid: Uuid,
    task_cancel: &tokio_util::sync::CancellationToken,
) -> (Option<String>, Option<OperatorArtifact>, Option<String>) {
    let mut degrade_reason: Option<String> = None;
    if is_phone_target(target) {
        let shot_cancel = task_cancel.child_token();
        let configured = std::env::var("KIKIDIVE_PHONE_EVIDENCE_SCREENSHOT_TIMEOUT_MS").ok();
        match await_phone_evidence(
            router.capture_tile_native_png(tile_id, shot_cancel.clone()),
            &shot_cancel,
            phone_evidence_timeout_ms(configured.as_deref()),
        )
        .await
        {
            Ok(png_bytes) => {
                let (aid, art, warn) =
                    save_png_tile_screenshot(&png_bytes, run_dir, task_uuid, tile_id, target);
                if aid.is_some() {
                    return (aid, art, warn);
                }
                degrade_reason = Some(warn.unwrap_or_else(|| "native_png_save_failed".to_owned()));
            }
            Err(reason) => degrade_reason = Some(reason),
        }
    }
    if let Some(rgba) = fallback_rgba {
        let (w, h) = rgba.dimensions();
        let (aid, art, save_warn) =
            save_rgba_tile_screenshot(rgba, run_dir, task_uuid, tile_id, target);
        // R4-16: Always disclose HD-to-stream fallback with source, dimensions, timestamp,
        // degradation reason, and whether the fallback artifact was registered.
        let combined_warn = match (degrade_reason, save_warn) {
            (Some(reason), Some(sw)) => Some(format!(
                "tile '{tile_id}' ({target}) native HD screenshot degraded ({reason}); tile_stream_fallback {w}x{h} at_ms={} also failed: {sw}",
                fallback_captured_at_ms.unwrap_or(0)
            )),
            (Some(reason), None) => Some(format!(
                "tile '{tile_id}' ({target}) native HD screenshot degraded ({reason}); saved source=tile_stream_fallback size={w}x{h} captured_at_ms={} local_file_saved={}",
                fallback_captured_at_ms.unwrap_or(0),
                aid.is_some()
            )),
            (None, sw) => sw,
        };
        (aid, art, combined_warn)
    } else {
        let warn = degrade_reason.map(|reason| {
            format!(
                "tile '{tile_id}' ({target}) screenshot unavailable ({reason}); no fallback frame"
            )
        });
        (None, None, warn)
    }
}

/// Query the live E1 monitor topology via zero-pixel `CoreIpcRequest::ListMonitors`.
///
/// Falls back to `observe_passive(CaptureRequest::default())` ONLY when an older
/// daemon does not support `ListMonitors`. Never captures desktop pixels on a
/// current daemon just to resolve `local:primary` or `local:monitor-N`.
pub(crate) async fn fetch_live_local_monitors(
    e1: &E1Client,
) -> Result<Vec<MonitorInfo>, crate::e1_client::E1ClientError> {
    match e1
        .inner()
        .request(divekit_contract::CoreIpcRequest::ListMonitors)
        .await
    {
        Ok(divekit_contract::CoreIpcResponse::Monitors(topo)) => Ok(topo.monitors),
        Ok(divekit_contract::CoreIpcResponse::Error {
            code: divekit_contract::IpcErrorCode::InvalidRequest,
            ..
        }) => Ok(e1
            .observe_passive(divekit_contract::CaptureRequest::default())
            .await?
            .monitors),
        Ok(divekit_contract::CoreIpcResponse::Error { code, message }) => {
            Err(crate::e1_client::E1ClientError::Ipc { code, message })
        }
        Ok(other) => {
            tracing::debug!(
                ?other,
                "unexpected ListMonitors reply; falling back to observe_passive"
            );
            Ok(e1
                .observe_passive(divekit_contract::CaptureRequest::default())
                .await?
                .monitors)
        }
        Err(err) => {
            tracing::debug!(
                %err,
                "ListMonitors IPC request failed; falling back to observe_passive"
            );
            Ok(e1
                .observe_passive(divekit_contract::CaptureRequest::default())
                .await?
                .monitors)
        }
    }
}

async fn observe_local_display_tile(
    ipc_endpoint: &Path,
    target_str: &str,
    tile_id: Option<String>,
    observe_only: bool,
    save_screenshot: Option<(&Path, Uuid)>,
) -> Option<(HostObservationSample, Option<OperatorArtifact>, Option<String>)> {
    let e1 = E1Client::new(ipc_endpoint.to_path_buf());
    let lower = target_str.trim().to_ascii_lowercase();
    let needs_monitor_pin = lower != "local:desktop"
        && lower != "display:desktop"
        && lower != "display:all"
        && lower != "display";
    let pinned_monitor_id = if needs_monitor_pin {
        match fetch_live_local_monitors(&e1).await {
            Ok(monitors) => resolve_local_monitor_id(target_str, &monitors),
            Err(_) => None,
        }
    } else {
        None
    };
    let req = divekit_contract::ObserveViewRequest {
        include_accessibility: true,
        capture: divekit_contract::CaptureRequest {
            monitor_id: pinned_monitor_id.clone(),
            ..divekit_contract::CaptureRequest::default()
        },
        ..divekit_contract::ObserveViewRequest::default()
    };
    let (meta, image_bytes) = if observe_only {
        e1.observe_view_passive(req).await.ok()?
    } else {
        e1.observe_view(req).await.ok()?
    };
    let (artifact_id, artifact, warning) = match save_screenshot {
        Some((run_dir, task_uuid)) => {
            save_local_observation_screenshot(&meta, &image_bytes, run_dir, task_uuid, target_str)
        }
        None => (None, None, None),
    };
    let windows = e1.list_visible_window_titles().await;
    let sample = HostObservationSample::from_observation_meta(
        &meta,
        target_str.to_owned(),
        tile_id,
        pinned_monitor_id.as_deref(),
        None,
        artifact_id,
        windows,
    );
    Some((sample, artifact, warning))
}

fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct ByokOperatorSteerSink {
    delivery_state: Arc<OperatorDeliveryState>,
    tx: mpsc::UnboundedSender<ChatFollowUpRequest>,
}

impl OperatorSteerSink for ByokOperatorSteerSink {
    fn steer(
        &self,
        cmd: OperatorSteerCommand,
    ) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>> {
        Box::pin(async move {
            if self.delivery_state.has_accepted_final() {
                return Err(OperatorSteerError::new(
                    "task_finished",
                    "BYOK operator task has already finalized",
                ));
            }
            let (reply_tx, reply_rx) = oneshot::channel();
            let steer_msg = format!(
                "[Operator steer · rev {} · submission {}]\n{}",
                cmd.rev, cmd.submission_id, cmd.text
            );
            let req = ChatFollowUpRequest::steer(steer_msg, InputSource::Text, reply_tx);
            if self.tx.send(req).is_err() {
                return Err(OperatorSteerError::new(
                    "task_finished",
                    "BYOK operator task is no longer accepting steers",
                ));
            }
            match tokio::time::timeout(Duration::from_secs(5), reply_rx).await {
                Ok(Ok(Ok(_))) => {
                    if !self
                        .delivery_state
                        .commit_accepted_steer(cmd.rev, cmd.text)
                    {
                        return Err(OperatorSteerError::new(
                            "task_finished",
                            "BYOK operator task finalized before steer could be committed",
                        ));
                    }
                    Ok(SteerDelivery::Queued)
                }
                Ok(Ok(Err(detail))) => {
                    if self.delivery_state.has_accepted_final() {
                        Err(OperatorSteerError::new(
                            "task_finished",
                            "BYOK operator task has already finalized",
                        ))
                    } else {
                        Err(OperatorSteerError::new("steer_rejected", detail))
                    }
                }
                Ok(Err(_)) => Err(OperatorSteerError::new(
                    "task_finished",
                    "BYOK operator task closed before acknowledging steer",
                )),
                Err(_) => Err(OperatorSteerError::new(
                    "steer_timeout",
                    "Timed out waiting for BYOK mailbox to accept steer",
                )),
            }
        })
    }
}

struct SkydiveOperatorSteerSink {
    delivery_state: Arc<OperatorDeliveryState>,
    tx: mpsc::UnboundedSender<UserTextFollowUp>,
}

impl OperatorSteerSink for SkydiveOperatorSteerSink {
    fn steer(
        &self,
        cmd: OperatorSteerCommand,
    ) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>> {
        Box::pin(async move {
            if self.delivery_state.has_accepted_final() {
                return Err(OperatorSteerError::new(
                    "task_finished",
                    "SkyDive operator session has already finalized",
                ));
            }
            let (reply_tx, reply_rx) = oneshot::channel();
            let follow_up = UserTextFollowUp {
                text: format!(
                    "[Operator steer · rev {} · submission {}]\n{}",
                    cmd.rev, cmd.submission_id, cmd.text
                ),
                submission_id: cmd.submission_id.to_string(),
                reply: reply_tx,
            };
            if self.tx.send(follow_up).is_err() {
                return Err(OperatorSteerError::new(
                    "task_finished",
                    "SkyDive operator session is no longer accepting steers",
                ));
            }
            match tokio::time::timeout(Duration::from_secs(5), reply_rx).await {
                Ok(Ok(Ok(()))) => {
                    if !self
                        .delivery_state
                        .commit_accepted_steer(cmd.rev, cmd.text)
                    {
                        return Err(OperatorSteerError::new(
                            "task_finished",
                            "SkyDive operator session finalized before steer could be committed",
                        ));
                    }
                    Ok(SteerDelivery::Forwarded)
                }
                Ok(Ok(Err(detail))) => {
                    if self.delivery_state.has_accepted_final() {
                        Err(OperatorSteerError::new(
                            "task_finished",
                            "SkyDive operator session has already finalized",
                        ))
                    } else {
                        Err(OperatorSteerError::new("steer_rejected", detail))
                    }
                }
                Ok(Err(_)) => Err(OperatorSteerError::new(
                    "task_finished",
                    "SkyDive operator session closed before forwarding steer",
                )),
                Err(_) => Err(OperatorSteerError::new(
                    "steer_timeout",
                    "Timed out waiting for SkyDive transport to forward steer",
                )),
            }
        })
    }
}

impl OperatorRunner for FormBOperatorRunner {
    fn resolve_contract_targets(
        &self,
        contract: &OperatorTaskContract,
        _config: &AppConfig,
    ) -> BoxFuture<'static, Result<kiki_dive_runtime::daemon::ResolvedContractTargets, OperatorStartError>>
    {
        let mut pinned_contract = contract.clone();
        let device_runtime = self
            .device_runtime
            .clone()
            .or_else(crate::resident_daemon::shared_device_runtime);
        Box::pin(async move {
            use crate::surfaces::phone::{PhoneRuntimeHandle, find_phone_record, select_auto_phone_serial};
            use divekit_devices_android::adb::is_wireless_tcp_address;
            let refs = pinned_contract.target.iter_mut().flatten().chain(
                pinned_contract
                    .surfaces
                    .iter_mut()
                    .flat_map(|s| s.tiles.iter_mut().map(|t| &mut t.tile_ref)),
            );
            let mut targets: Vec<_> = refs
                .filter(|s| {
                    s.eq_ignore_ascii_case("phone")
                        || matches!(
                            kiki_dive_runtime::daemon::canonical_resource_key_for_ref(s),
                            OperatorResourceKey::Phone(_) | OperatorResourceKey::Remote(_)
                        )
                })
                .collect();
            let is_auto =
                |s: &str| s.trim().eq_ignore_ascii_case("phone") || s.trim().eq_ignore_ascii_case("phone:auto");
            let refresh = targets.iter().any(|s| {
                is_auto(s) || strip_prefix_ascii_ci(s, "phone:").is_some_and(is_wireless_tcp_address)
            });
            let mut domains = HashMap::new();
            if !targets.is_empty() {
                let handle = device_runtime
                    .map(PhoneRuntimeHandle::InProcess)
                    .or_else(|| crate::surfaces::discover_external_device_ipc(None).map(PhoneRuntimeHandle::Ipc));
                let mut records = match handle {
                    Some(handle) => handle
                        .catalog_records(refresh, tokio_util::sync::CancellationToken::new())
                        .await
                        .map_err(|err| {
                            OperatorStartError::new(
                                "target_unavailable",
                                resolver::sanitize_discover_text(&err.to_string()),
                            )
                        })?,
                    None => Vec::new(),
                };
                // An unverified discovery keeps its reusable TCP address as the catalog key.
                // A verified phone has the hardware serial as key and TCP only as an endpoint.
                records.retain(|r| {
                    r.kind != divekit_devices::DeviceKind::AndroidPhone
                        || !is_wireless_tcp_address(strip_prefix_ascii_ci(&r.key, "phone:").unwrap_or(&r.key))
                });
                let auto = select_auto_phone_serial(&records);
                for target in &mut targets {
                    if is_auto(target) {
                        let serial = auto.as_ref().ok_or_else(|| {
                            OperatorStartError::new(
                                "target_unavailable",
                                "no online Android device found to resolve phone:auto",
                            )
                        })?;
                        **target = format!("phone:{serial}");
                    }
                    let record = match kiki_dive_runtime::daemon::canonical_resource_key_for_ref(target) {
                        OperatorResourceKey::Phone(serial) => {
                            let rec = find_phone_record(&records, &serial);
                            if rec.is_none() && is_wireless_tcp_address(&serial) {
                                return Err(OperatorStartError::new(
                                    "target_unavailable",
                                    "wireless endpoint has no bound Android hardware",
                                ));
                            }
                            rec
                        }
                        OperatorResourceKey::Remote(id) => records
                            .iter()
                            .filter(|r| crate::surfaces::remote::is_remote_desktop_kind(r.kind))
                            .filter(|r| {
                                r.key.eq_ignore_ascii_case(&id)
                                    || r.aliases
                                        .iter()
                                        .any(|a| a.eq_ignore_ascii_case(&id) || a.eq_ignore_ascii_case(target))
                            })
                            .min_by_key(|r| !r.key.eq_ignore_ascii_case(&id)),
                        _ => None,
                    };
                    if let Some(rec) = record {
                        **target = if rec.kind == divekit_devices::DeviceKind::AndroidPhone {
                            rec.key.clone()
                        } else {
                            format!("remote:{}", rec.key)
                        };
                        if !rec.input_domains.is_empty() {
                            domains.insert(
                                kiki_dive_runtime::daemon::canonical_resource_key_for_ref(target),
                                rec.input_domains.clone(),
                            );
                        }
                    }
                }
            }
            let mut resources = Vec::new();
            for reservation in pinned_contract.static_resource_reservations() {
                if let Some(keys) = domains.get(&reservation.key) {
                    resources.extend(keys.iter().map(|key| ResourceReservation {
                        key: OperatorResourceKey::from_physical_domain_key(key),
                        access: reservation.access,
                    }));
                } else {
                    resources.push(reservation);
                }
            }
            let resources = normalize_resource_reservations(resources);
            Ok(kiki_dive_runtime::daemon::ResolvedContractTargets {
                contract: pinned_contract,
                resources,
            })
        })
    }

    fn resolve_resources(
        &self,
        contract: &OperatorTaskContract,
        config: &AppConfig,
    ) -> BoxFuture<'static, Result<Vec<ResourceReservation>, OperatorStartError>> {
        let fut = self.resolve_contract_targets(contract, config);
        Box::pin(async move { Ok(fut.await?.resources) })
    }

    fn discover(
        &self,
        config: AppConfig,
        config_path: PathBuf,
        ipc_endpoint: PathBuf,
        req: DiscoverRequest,
    ) -> BoxFuture<'static, Result<DiscoverResponse, OperatorStartError>> {
        let has_factory = self.skydive_transport_factory.is_some();
        let device_runtime = self
            .device_runtime
            .clone()
            .or_else(crate::resident_daemon::shared_device_runtime);
        let remote_bus_dir = self.remote_bus_dir_override.clone();
        Box::pin(async move {
            resolver::discover_with_runtime(
                config,
                config_path,
                ipc_endpoint,
                req,
                has_factory,
                device_runtime,
                remote_bus_dir,
            )
            .await
        })
    }

    fn prepare(&self, ctx: OperatorRunContext) -> Result<OperatorPreparedRun, OperatorStartError> {
        let resolved_binding = resolver::resolve_operator_binding(
            &ctx.config,
            &ctx.config_path,
            &ctx.contract,
            self.skydive_transport_factory.is_some(),
        )?;
        let chosen_engine = resolved_binding.engine;
        let target_plan =
            resolve_target_plan(&ctx.contract, &ctx.resolved_resources, chosen_engine)?;

        let (skill_set, skill_bodies) = if chosen_engine == OperatorEngine::Byok {
            resolver::load_selected_skills(&ctx.config, &ctx.config_path, &ctx.contract.skills)?
        } else {
            (None, Vec::new())
        };

        let task_rev = Arc::new(AtomicU64::new(0));
        let ack_rev = Arc::new(AtomicU64::new(0));
        let delivery_state = Arc::new(OperatorDeliveryState::new(
            ctx.contract.clone(),
            Arc::clone(&task_rev),
            Arc::clone(&ack_rev),
            Arc::clone(&ctx.progress),
        ));
        let delivery_port = Arc::new(OperatorDeliveryPort::new(Arc::clone(&delivery_state)));
        let delivery_tracker = Arc::new(OperatorActionDeliveryTracker::new());
        // R4-06 / D-03: Register the single authoritative delivery snapshot provider on
        // `ctx.delivery_snapshot` so cleanup-grace timeout reads real delivered actions directly
        // from `OperatorActionDeliveryTracker` for BOTH BYOK and SkyDive.
        let tracker_for_snap = Arc::clone(&delivery_tracker);
        ctx.delivery_snapshot.set(Arc::new(move || {
            kiki_dive_runtime::daemon::OperatorDeliverySnapshot::from_records(tracker_for_snap.records())
        }));
        let lease_owner_id = format!("operator:{}", ctx.task_id.0);
        let mount_scope = build_mount_target_scope(
            &ctx.contract,
            &target_plan,
            chosen_engine,
            Arc::clone(&delivery_tracker),
            self.remote_bus_dir_override.clone(),
            Some(lease_owner_id),
        );
        let binding_report = resolved_binding.binding_report;

        match chosen_engine {
            OperatorEngine::Byok => {
                let selection = resolved_binding.byok_config.expect("checked BYOK config");
                let (followup_tx, followup_rx) = mpsc::unbounded_channel();
                let steer_sink: Arc<dyn OperatorSteerSink> = Arc::new(ByokOperatorSteerSink {
                    delivery_state: Arc::clone(&delivery_state),
                    tx: followup_tx,
                });
                let run = prepare_byok_future(
                    ctx,
                    selection,
                    target_plan,
                    mount_scope,
                    skill_set,
                    skill_bodies,
                    binding_report.clone(),
                    delivery_tracker,
                    delivery_state,
                    delivery_port,
                    followup_rx,
                );
                Ok(OperatorPreparedRun {
                    engine: OperatorEngine::Byok,
                    binding: Some(binding_report),
                    steer_sink,
                    run,
                    effective_timeout_ms: None,
                })
            }
            OperatorEngine::Skydive => {
                let (user_text_tx, user_text_rx) = mpsc::unbounded_channel();
                let steer_sink: Arc<dyn OperatorSteerSink> = Arc::new(SkydiveOperatorSteerSink {
                    delivery_state: Arc::clone(&delivery_state),
                    tx: user_text_tx,
                });
                let guard_state = Arc::clone(&delivery_state);
                let operator_guard = OperatorSessionGuard {
                    task_rev: Arc::clone(&task_rev),
                    ack_rev: Arc::clone(&ack_rev),
                    observe_only: ctx.contract.mode == OperatorMode::Observe,
                    is_terminal_accepted: Arc::new(move || guard_state.has_accepted_final()),
                };
                let transport_factory = self.skydive_transport_factory.clone();
                let run = prepare_skydive_future(
                    ctx,
                    target_plan,
                    mount_scope,
                    binding_report.clone(),
                    delivery_tracker,
                    delivery_state,
                    delivery_port,
                    operator_guard,
                    user_text_rx,
                    resolved_binding.skydive_model,
                    resolved_binding.skydive_reasoning_effort,
                    transport_factory,
                );
                Ok(OperatorPreparedRun {
                    engine: OperatorEngine::Skydive,
                    binding: Some(binding_report),
                    steer_sink,
                    run,
                    effective_timeout_ms: None,
                })
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_byok_future(
    ctx: OperatorRunContext,
    selection: BrainConfig,
    target_plan: ResolvedTargetPlan,
    mount_scope: MountTargetScope,
    skill_set: Option<cua_brain::turn_engine::LoadedSkillSet>,
    skill_bodies: Vec<(String, String)>,
    binding_report: BindingReport,
    delivery_tracker: Arc<OperatorActionDeliveryTracker>,
    delivery_state: Arc<OperatorDeliveryState>,
    delivery_port: Arc<OperatorDeliveryPort>,
    followup_rx: mpsc::UnboundedReceiver<ChatFollowUpRequest>,
) -> BoxFuture<'static, OperatorReceipt> {
    Box::pin(async move {
        let task_uuid = ctx.task_id.0;
        let started_ms = wall_clock_ms();
        let execution_mode = ctx.config.control.execution_mode;

        // Resolve explicit local monitor selector (`local:primary`, `local:monitor-N`)
        // against the live daemon E1 monitor list via zero-pixel `ListMonitors` before
        // starting the model loop.
        let mut pinned_monitor_id = None;
        if let Some(ref selector) = target_plan.local_monitor_selector {
            let e1 = E1Client::new(ctx.ipc_endpoint.clone());
            match fetch_live_local_monitors(&e1).await {
                Ok(monitors) => match resolve_local_monitor_id(selector, &monitors) {
                    Some(native_id) => pinned_monitor_id = Some(native_id),
                    None => {
                        return settle_operator_receipt(SettlementInput {
                            schema_version: ctx.contract.schema_version,
                            task_id: task_uuid,
                            session_id: None,
                            engine: OperatorEngine::Byok,
                            mode: ctx.contract.mode,
                            execution_mode,
                            criteria: ctx.contract.acceptance_criteria.clone(),
                            targets: target_plan.targets.clone(),
                            rev: delivery_state.current_rev(),
                            has_pending_steer: delivery_state.has_pending_steer(),
                            has_unknown_delivery: false,
                            binding: Some(binding_report),
                            action_deliveries: Vec::new(),
                            accepted_report: None,
                            checkpoints: HashMap::new(),
                            final_samples: Vec::new(),
                            min_fresh_observation_id: None,
                            actions_planned: 0,
                            actions_executed: 0,
                            cost_micro_usd: None,
                            elapsed_ms: wall_clock_ms().saturating_sub(started_ms),
                            artifacts: Vec::new(),
                            warnings: Vec::new(),
                            cleanup_confirmed: true,
                            cancel_reason: None,
                            host_blocker: Some((
                                OperatorStatus::Blocked,
                                OperatorBlocker {
                                    code: "target_unavailable".into(),
                                    detail: format!(
                                        "requested local display '{selector}' was not found on this host"
                                    ),
                                    next_step: "Inspect available displays and submit a valid target."
                                        .into(),
                                    screenshot_path: None,
                                },
                            )),
                        });
                    }
                },
                Err(err) => {
                    return settle_operator_receipt(SettlementInput {
                        schema_version: ctx.contract.schema_version,
                        task_id: task_uuid,
                        session_id: None,
                        engine: OperatorEngine::Byok,
                        mode: ctx.contract.mode,
                        execution_mode,
                        criteria: ctx.contract.acceptance_criteria.clone(),
                        targets: target_plan.targets.clone(),
                        rev: delivery_state.current_rev(),
                        has_pending_steer: delivery_state.has_pending_steer(),
                        has_unknown_delivery: false,
                        binding: Some(binding_report),
                        action_deliveries: Vec::new(),
                        accepted_report: None,
                        checkpoints: HashMap::new(),
                        final_samples: Vec::new(),
                        min_fresh_observation_id: None,
                        actions_planned: 0,
                        actions_executed: 0,
                        cost_micro_usd: None,
                        elapsed_ms: wall_clock_ms().saturating_sub(started_ms),
                        artifacts: Vec::new(),
                        warnings: Vec::new(),
                        cleanup_confirmed: true,
                        cancel_reason: None,
                        host_blocker: Some((
                            OperatorStatus::Blocked,
                            OperatorBlocker {
                                code: "target_unavailable".into(),
                                detail: format!(
                                    "could not query host displays for '{selector}': {err}"
                                ),
                                next_step: "Ensure the local desktop service is available and retry."
                                    .into(),
                                screenshot_path: None,
                            },
                        )),
                    });
                }
            }
        }

        let run_dir = ctx
            .config_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let ledger_dir = run_dir.join("telemetry");
        let ledger = match JsonlLedger::new(ledger_dir) {
            Ok(l) => l,
            Err(err) => {
                return settle_operator_receipt(SettlementInput {
                    schema_version: ctx.contract.schema_version,
                    task_id: task_uuid,
                    session_id: None,
                    engine: OperatorEngine::Byok,
                    mode: ctx.contract.mode,
                    execution_mode,
                    criteria: ctx.contract.acceptance_criteria.clone(),
                    targets: target_plan.targets.clone(),
                    rev: 0,
                    has_pending_steer: false,
                    has_unknown_delivery: false,
                    binding: Some(binding_report),
                    action_deliveries: Vec::new(),
                    accepted_report: None,
                    checkpoints: HashMap::new(),
                    final_samples: Vec::new(),
                    min_fresh_observation_id: None,
                    actions_planned: 0,
                    actions_executed: 0,
                    cost_micro_usd: None,
                    elapsed_ms: wall_clock_ms().saturating_sub(started_ms),
                    artifacts: Vec::new(),
                    warnings: Vec::new(),
                    cleanup_confirmed: true,
                    cancel_reason: None,
                    host_blocker: Some((
                        OperatorStatus::Failed,
                        OperatorBlocker {
                            code: "engine_error".into(),
                            detail: format!("failed to open telemetry ledger: {err}"),
                            next_step: "Check writable KIKIDIVE_HOME permissions and retry.".into(),
                            screenshot_path: None,
                        },
                    )),
                });
            }
        };

        // R4-19: Honor `context_mode: summary` on BYOK follow-ups instead of always
        // replaying the full raw journal whenever `resume_journal` is present.
        let want_summary = ctx.contract.context_mode == Some(OperatorContextMode::Summary)
            || ctx
                .resume_journal
                .as_ref()
                .and_then(|rj| rj.context_mode)
                == Some(OperatorContextMode::Summary);

        let mut binding_report = binding_report;
        let effective_handoff_summary = if want_summary {
            let summary = ctx.handoff_summary.clone().or_else(|| {
                ctx.resume_summary.as_ref().map(|prev| {
                    format!(
                        "Continuation summary (context_mode=summary): previous_task={} status={:?} summary={}",
                        prev.task_id, prev.status, prev.summary
                    )
                })
            });
            binding_report.context_fidelity = if summary.is_some() {
                ContextFidelity::Summary
            } else {
                ContextFidelity::None
            };
            summary
        } else if ctx.resume_journal.is_some() {
            binding_report.context_fidelity = ContextFidelity::Full;
            ctx.handoff_summary.clone()
        } else if ctx.handoff_summary.is_some() {
            binding_report.context_fidelity = ContextFidelity::Summary;
            ctx.handoff_summary.clone()
        } else {
            binding_report.context_fidelity = ContextFidelity::None;
            None
        };

        let (resume_session_path, resume_session_id, atomic_model_switch) = if want_summary {
            (None, None, None)
        } else if let Some(ref rj) = ctx.resume_journal {
            let target_model = binding_report.resolved.model.clone();
            let target_effort = binding_report.resolved.reasoning_effort.clone();
            let wants_switch = (!rj.previous_model.is_empty()
                && !target_model.is_empty()
                && rj.previous_model != target_model)
                || rj.previous_reasoning_effort != target_effort;
            let sw = wants_switch.then(|| ChatModelSwitchRequest {
                previous_model: rj.previous_model.clone(),
                previous_reasoning_effort: rj.previous_reasoning_effort.clone(),
                target_model,
                target_reasoning_effort: target_effort,
            });
            (Some(rj.path.clone()), Some(rj.journal_session_id.clone()), sw)
        } else {
            (None, None, None)
        };

        let on_journal_bound_hook = ctx.on_journal_bound.clone().map(|cb| {
            Box::new(move |binding: crate::brain_run::ChatJournalBinding| {
                (cb)(binding.journal_path, binding.journal_session_id);
            }) as Box<dyn FnMut(crate::brain_run::ChatJournalBinding) + Send>
        });

        let progress_cb = Arc::clone(&ctx.progress);
        let trace_sink = ctx.trace_sink.clone();
        let rev_state = Arc::clone(&delivery_state);
        let target_label_for_trace = target_plan.single_target_label.clone();
        let has_resume_session = resume_session_path.is_some();
        let hooks = ChatSessionHooks {
            session_id: ctx.session_id,
            resume_session_path,
            resume_session_id,
            clear_pending_input_queue_on_resume: has_resume_session,
            atomic_model_switch,
            on_journal_bound: on_journal_bound_hook,
            followup_rx: Some(followup_rx),
            cancellation: Some(ctx.cancel.clone()),
            on_turn_event: Some(Arc::new(move |ev: ChatTurnEvent| match ev {
                ChatTurnEvent::ToolStarted { id, name, .. } => {
                    if let Some(ref sink) = trace_sink {
                        (sink)(OperatorTraceEventInput {
                            task_id: task_uuid,
                            rev: rev_state.current_rev(),
                            kind: "tool_call".into(),
                            summary: format!("tool_call:{name}"),
                            tool: Some(name),
                            call_id: Some(id),
                            target: Some(target_label_for_trace.clone()),
                            tile: None,
                            observation_id: None,
                            delivery: None,
                            elapsed_ms: None,
                            artifact_ids: Vec::new(),
                        });
                    }
                }
                ChatTurnEvent::ToolFinished {
                    id, name, outcome, ..
                } => {
                    if outcome == ChatToolOutcome::Failed {
                        (progress_cb)(format!("tool:{name}:failed"));
                    }
                    if let Some(ref sink) = trace_sink {
                        let status_word = match outcome {
                            ChatToolOutcome::Succeeded => "ok",
                            ChatToolOutcome::Failed => "failed",
                            ChatToolOutcome::Cancelled => "cancelled",
                        };
                        (sink)(OperatorTraceEventInput {
                            task_id: task_uuid,
                            rev: rev_state.current_rev(),
                            kind: "tool_result".into(),
                            summary: format!("tool_result:{name}:{status_word}"),
                            tool: Some(name),
                            call_id: Some(id),
                            target: Some(target_label_for_trace.clone()),
                            tile: None,
                            observation_id: None,
                            delivery: None,
                            elapsed_ms: None,
                            artifact_ids: Vec::new(),
                        });
                    }
                }
                ChatTurnEvent::Text { .. } => {}
            })),
            ..ChatSessionHooks::default()
        };

        let operator_ctx = OperatorByokRunContext {
            task_id: task_uuid,
            lease_owner_id: Some(format!("operator:{task_uuid}")),
            session_id: ctx.session_id,
            contract: ctx.contract,
            delivery_state,
            delivery_port,
            target_label: target_plan.single_target_label,
            target_bindings: target_plan.targets,
            includes_local_desktop: target_plan.includes_local_desktop,
            pinned_monitor_id,
            phone_serial: target_plan.phone_serial,
            remote_target_id: target_plan.remote_target_id,
            mount_scope,
            skill_set,
            skill_bodies,
            binding: Some(binding_report),
            delivery_tracker,
            execution_mode,
            cancel_reason: ctx.cancel_reason,
            resume_summary: ctx.resume_summary,
            handoff_summary: effective_handoff_summary,
        };

        let exec = execute_operator_byok(
            &selection,
            &ctx.ipc_endpoint,
            &ledger,
            &run_dir,
            hooks,
            operator_ctx,
        )
        .await;
        exec.receipt
    })
}

pub(crate) fn tile_sample(
    router: &SurfaceRouter,
    tile_id: &str,
    target: &str,
) -> Option<(HostObservationSample, Option<Arc<image::RgbaImage>>)> {
    let (id, source_seq, at_ms, is_placeholder, image) = router.operator_tile_snapshot_with_meta(tile_id)?;
    Some((
        HostObservationSample {
            observation_id: evidence::ObservationId { id, source_seq },
            at_ms: at_ms.unwrap_or_else(wall_clock_ms),
            target: target.to_owned(),
            tile: Some(tile_id.to_owned()),
            derived_from_source: false,
            is_placeholder,
            active_window: None,
            accessibility: None,
            bound_monitor_id: None,
            observed_monitor_id: None,
            active_window_on_bound_monitor: None,
            ax_text_cap_chars: None,
            artifact_id: None,
            windows: None,
            ax_complete: false,
            observed_text: None,
        },
        image,
    ))
}

fn bind_operator_session(
    runtime: &mut crate::skydive_cli::SkydiveRuntimeOptions,
    ctx: &OperatorRunContext,
    binding: BindingReport,
) {
    use cua_brain::skydive::cpr_http::SignalingEvent;
    runtime.operator_timeout_ms = Some(*ctx.timeout_ms.get().expect("supervisor initialized run timeout"));
    let wire = kiki_dive_runtime::daemon::WireBinding {
        protocol: Some("skydive_realtime".to_owned()),
        model: Some(runtime.connect.model.clone()),
        reasoning_effort: Some(runtime.reasoning_effort.clone()),
    };
    let snapshot = ctx.binding_snapshot.clone();
    runtime.signaling_observer = Some(Arc::new(move |event| {
        snapshot.send_modify(|current| {
            let report = current.get_or_insert_with(|| binding.clone());
            report.wire = wire.clone();
            if let SignalingEvent::SessionConfirmed(session_id) = event {
                report.confirmed = Some(ConfirmedBinding {
                    session_id: Some(session_id),
                    ..Default::default()
                });
            }
        });
    }));
}

#[allow(clippy::too_many_arguments)]
fn prepare_skydive_future(
    ctx: OperatorRunContext,
    target_plan: ResolvedTargetPlan,
    mount_scope: MountTargetScope,
    binding_report: BindingReport,
    delivery_tracker: Arc<OperatorActionDeliveryTracker>,
    delivery_state: Arc<OperatorDeliveryState>,
    delivery_port: Arc<OperatorDeliveryPort>,
    operator_guard: OperatorSessionGuard,
    user_text_rx: mpsc::UnboundedReceiver<UserTextFollowUp>,
    resolved_model: Option<String>,
    resolved_effort: Option<String>,
    transport_factory: Option<SkydiveTransportFactory>,
) -> BoxFuture<'static, OperatorReceipt> {
    Box::pin(async move {
        let task_uuid = ctx.task_id.0;
        let started_ms = wall_clock_ms();
        let execution_mode = ctx.config.control.execution_mode;
        let observe_only = ctx.contract.mode == OperatorMode::Observe;

        // Resolve explicit local monitor selector (`local:primary`, `local:monitor-N`)
        // via zero-pixel `ListMonitors` and bind it into SkyDive's `display_policy`.
        let mut pinned_monitor_id = None;
        if let Some(ref selector) = target_plan.local_monitor_selector {
            let e1 = E1Client::new(ctx.ipc_endpoint.clone());
            match fetch_live_local_monitors(&e1).await {
                Ok(monitors) => match resolve_local_monitor_id(selector, &monitors) {
                    Some(native_id) => pinned_monitor_id = Some(native_id),
                    None => {
                        return settle_operator_receipt(SettlementInput {
                            schema_version: ctx.contract.schema_version,
                            task_id: task_uuid,
                            session_id: None,
                            engine: OperatorEngine::Skydive,
                            mode: ctx.contract.mode,
                            execution_mode,
                            criteria: ctx.contract.acceptance_criteria.clone(),
                            targets: target_plan.targets.clone(),
                            rev: delivery_state.current_rev(),
                            has_pending_steer: delivery_state.has_pending_steer(),
                            has_unknown_delivery: false,
                            binding: Some(binding_report),
                            action_deliveries: Vec::new(),
                            accepted_report: None,
                            checkpoints: HashMap::new(),
                            final_samples: Vec::new(),
                            min_fresh_observation_id: None,
                            actions_planned: 0,
                            actions_executed: 0,
                            cost_micro_usd: None,
                            elapsed_ms: wall_clock_ms().saturating_sub(started_ms),
                            artifacts: Vec::new(),
                            warnings: Vec::new(),
                            cleanup_confirmed: true,
                            cancel_reason: None,
                            host_blocker: Some((
                                OperatorStatus::Blocked,
                                OperatorBlocker {
                                    code: "target_unavailable".into(),
                                    detail: format!(
                                        "requested local display '{selector}' was not found on this host"
                                    ),
                                    next_step: "Inspect available displays and submit a valid target."
                                        .into(),
                                    screenshot_path: None,
                                },
                            )),
                        });
                    }
                },
                Err(err) => {
                    return settle_operator_receipt(SettlementInput {
                        schema_version: ctx.contract.schema_version,
                        task_id: task_uuid,
                        session_id: None,
                        engine: OperatorEngine::Skydive,
                        mode: ctx.contract.mode,
                        execution_mode,
                        criteria: ctx.contract.acceptance_criteria.clone(),
                        targets: target_plan.targets.clone(),
                        rev: delivery_state.current_rev(),
                        has_pending_steer: delivery_state.has_pending_steer(),
                        has_unknown_delivery: false,
                        binding: Some(binding_report),
                        action_deliveries: Vec::new(),
                        accepted_report: None,
                        checkpoints: HashMap::new(),
                        final_samples: Vec::new(),
                        min_fresh_observation_id: None,
                        actions_planned: 0,
                        actions_executed: 0,
                        cost_micro_usd: None,
                        elapsed_ms: wall_clock_ms().saturating_sub(started_ms),
                        artifacts: Vec::new(),
                        warnings: Vec::new(),
                        cleanup_confirmed: true,
                        cancel_reason: None,
                        host_blocker: Some((
                            OperatorStatus::Blocked,
                            OperatorBlocker {
                                code: "target_unavailable".into(),
                                detail: format!(
                                    "could not query host displays for '{selector}': {err}"
                                ),
                                next_step: "Ensure the local desktop service is available and retry."
                                    .into(),
                                screenshot_path: None,
                            },
                        )),
                    });
                }
            }
        }

        let mut binding_report = binding_report;
        if ctx.handoff_summary.is_some() {
            binding_report.context_fidelity = ContextFidelity::Summary;
        }

        let mut initial_payload = serde_json::Map::new();
        initial_payload.insert(
            "contract".to_owned(),
            serde_json::to_value(&ctx.contract).unwrap_or_else(|_| json!({})),
        );
        initial_payload.insert("rev".to_owned(), json!(0));
        if let Some(ref prev) = ctx.resume_summary {
            initial_payload.insert(
                "previous_result".to_owned(),
                serde_json::to_value(prev).unwrap_or_else(|_| json!(null)),
            );
        }
        if let Some(ref continuation) = ctx.handoff_summary {
            initial_payload.insert("continuation_summary".to_owned(), json!(continuation));
        }
        let prompt_json = serde_json::Value::Object(initial_payload).to_string();

        let overrides = SkydiveConnectCliOverrides {
            config_path: Some(ctx.config_path.clone()),
            model: resolved_model,
            prompt: Some(prompt_json),
            headless: true,
            surface_plan_override: target_plan.surface_plan.clone(),
            skip_audio_uplink: true,
            reasoning_effort: resolved_effort,
            monitor_id: pinned_monitor_id,
            mount_scope: Some(mount_scope),
            in_memory_state_store: true,
            operator_mode: true,
            lease_owner_id: Some(format!("operator:{task_uuid}")),
            ..SkydiveConnectCliOverrides::default()
        };

        let mut runtime = match build_production_runtime_with_gate(
            &ctx.config,
            ctx.ipc_endpoint.clone(),
            overrides,
            None,
        )
        .await
        {
            Ok(rt) => rt,
            Err(err) => {
                return settle_operator_receipt(SettlementInput {
                    schema_version: ctx.contract.schema_version,
                    task_id: task_uuid,
                    session_id: None,
                    engine: OperatorEngine::Skydive,
                    mode: ctx.contract.mode,
                    execution_mode,
                    criteria: ctx.contract.acceptance_criteria.clone(),
                    targets: target_plan.targets.clone(),
                    rev: delivery_state.current_rev(),
                    has_pending_steer: delivery_state.has_pending_steer(),
                    has_unknown_delivery: delivery_tracker.has_unknown_delivery(),
                    binding: Some(binding_report),
                    action_deliveries: delivery_tracker.records(),
                    accepted_report: None,
                    checkpoints: HashMap::new(),
                    final_samples: Vec::new(),
                    min_fresh_observation_id: None,
                    actions_planned: 0,
                    actions_executed: 0,
                    cost_micro_usd: None,
                    elapsed_ms: wall_clock_ms().saturating_sub(started_ms),
                    artifacts: Vec::new(),
                    warnings: Vec::new(),
                    cleanup_confirmed: true,
                    cancel_reason: *ctx
                        .cancel_reason
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()),
                    host_blocker: Some((
                        OperatorStatus::Failed,
                        OperatorBlocker {
                            code: "engine_error".into(),
                            detail: err.to_string(),
                            next_step: "Check SkyDive runtime configuration and retry.".into(),
                            screenshot_path: None,
                        },
                    )),
                });
            }
        };

        runtime.observe_local_desktop = observe_only && target_plan.includes_local_desktop;
        if observe_only || !target_plan.includes_local_desktop {
            runtime.desktop_input_enabled = false;
            runtime.enable_builtin_display_tools = false;
            runtime.enable_builtin_focus_tools = false;
        }
        runtime.tool_delivery_port = Some(Arc::clone(&delivery_port) as Arc<dyn DeliveryPort>);
        runtime.tool_task_id = task_uuid.to_string();
        runtime.user_text_rx = Some(Arc::new(tokio::sync::Mutex::new(Some(user_text_rx))));
        runtime.cancel_token = Some(ctx.cancel.clone());
        runtime.operator_guard = Some(operator_guard);
        bind_operator_session(&mut runtime, &ctx, binding_report.clone());
        runtime.require_send_user_message = true;
        if let Some(factory) = transport_factory {
            runtime.transport_override = Some(factory());
        }

        let live_router: Arc<Mutex<Option<Arc<SurfaceRouter>>>> = Arc::new(Mutex::new(None));
        let router_slot = Arc::clone(&live_router);
        runtime.on_surface_router_ready = Some(Arc::new(move |router: Arc<SurfaceRouter>| {
            *router_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(router);
        }));

        let run_dir = ctx
            .config_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let save_screenshots = ctx.contract.evidence_mode == EvidenceMode::Screenshot;
        let hook_artifacts: Arc<Mutex<Vec<OperatorArtifact>>> = Arc::new(Mutex::new(Vec::new()));
        let hook_warnings: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        // Wire checkpoint and final observation hooks for SkyDive (OP-RUST-3 + EvidenceMode::Screenshot):
        // - For local `display:*` tiles (single or mosaic): capture full E1 `ObservationMeta`
        //   pinned to that tile's monitor and tagged with `tile: Some(tile_id)`.
        // - For single-target non-local runs (e.g. `phone:*` -> `P1`, `remote:*` -> `R1`) where
        //   a criterion omits `tile`, resolve `tile_opt == None` to that sole target tile.
        // - For non-local mosaic tiles: read the real source frame proof from `SurfaceRouter`.
        let ipc_for_obs = ctx.ipc_endpoint.clone();
        let targets_for_obs = target_plan.targets.clone();
        let includes_local_for_obs = target_plan.includes_local_desktop;
        let router_for_obs = Arc::clone(&live_router);
        let run_dir_for_obs = run_dir.clone();
        let artifacts_for_obs = Arc::clone(&hook_artifacts);
        let warnings_for_obs = Arc::clone(&hook_warnings);
        let cancel_for_obs = ctx.cancel.clone();
        let make_skydive_hook = move |is_final: bool| -> crate::operator::delivery::HostObserveHook {
            let ipc = ipc_for_obs.clone();
            let targets = targets_for_obs.clone();
            let includes_local = includes_local_for_obs;
            let router_ref = Arc::clone(&router_for_obs);
            let run_dir_obs = run_dir_for_obs.clone();
            let artifacts_obs = Arc::clone(&artifacts_for_obs);
            let warnings_obs = Arc::clone(&warnings_for_obs);
            let cancel_obs = cancel_for_obs.clone();
            Arc::new(move |tile_opt: Option<String>| {
                let ipc = ipc.clone();
                let targets = targets.clone();
                let router_ref = Arc::clone(&router_ref);
                let run_dir_obs = run_dir_obs.clone();
                let artifacts_obs = Arc::clone(&artifacts_obs);
                let warnings_obs = Arc::clone(&warnings_obs);
                let cancel_obs = cancel_obs.clone();
                Box::pin(async move {
                    let effective_tile = tile_opt.or_else(|| {
                        if targets.len() == 1 {
                            targets[0].tile.clone()
                        } else if is_final && includes_local {
                            targets
                                .iter()
                                .find(|t| is_local_display_target(&t.target))
                                .and_then(|t| t.tile.clone())
                        } else {
                            None
                        }
                    });
                    if let Some(tile_id) = effective_tile {
                        let target_str = targets
                            .iter()
                            .find(|t| t.tile.as_deref() == Some(tile_id.as_str()))
                            .map(|t| t.target.clone())
                            .unwrap_or_else(|| tile_id.clone());
                        if is_local_display_target(&target_str) && includes_local {
                            let screenshot_cfg =
                                (is_final && save_screenshots).then_some((run_dir_obs.as_path(), task_uuid));
                            if let Some((sample, art, warn)) = observe_local_display_tile(
                                &ipc,
                                &target_str,
                                Some(tile_id.clone()),
                                observe_only,
                                screenshot_cfg,
                            )
                            .await
                            {
                                if let Some(a) = art {
                                    artifacts_obs
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .push(a);
                                }
                                if let Some(w) = warn {
                                    warnings_obs
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .push(w);
                                }
                                return Some(sample);
                            }
                        }
                        let router_opt =
                            router_ref.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        if let Some(router) = router_opt
                            && let Some((mut sample, rgba_opt)) = tile_sample(&router, &tile_id, &target_str)
                        {
                            if is_final && save_screenshots && !sample.is_placeholder {
                                let (aid, art, warn) = save_skydive_tile_screenshot(
                                    &router,
                                    &tile_id,
                                    &target_str,
                                    rgba_opt.as_deref(),
                                    Some(sample.at_ms),
                                    &run_dir_obs,
                                    task_uuid,
                                    &cancel_obs,
                                )
                                .await;
                                sample.artifact_id = aid;
                                if let Some(a) = art {
                                    artifacts_obs
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .push(a);
                                }
                                if let Some(w) = warn {
                                    warnings_obs
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .push(w);
                                }
                            }
                            return Some(sample);
                        }
                        return None;
                    }
                    // No tile id (single-target local desktop SkyDive run without surfaces).
                    if includes_local {
                        let target_str = targets
                            .first()
                            .map(|t| t.target.clone())
                            .unwrap_or_else(|| "local:desktop".to_owned());
                        let screenshot_cfg =
                            (is_final && save_screenshots).then_some((run_dir_obs.as_path(), task_uuid));
                        if let Some((sample, art, warn)) = observe_local_display_tile(
                            &ipc,
                            &target_str,
                            None,
                            observe_only,
                            screenshot_cfg,
                        )
                        .await
                        {
                            if let Some(a) = art {
                                artifacts_obs
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(a);
                            }
                            if let Some(w) = warn {
                                warnings_obs
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(w);
                            }
                            return Some(sample);
                        }
                    }
                    None
                })
            })
        };
        delivery_state.set_checkpoint_observer(make_skydive_hook(false));
        delivery_state.set_final_observer(make_skydive_hook(true));

        let connect_res = run_connect_with_runtime(runtime).await;
        let binding_report = ctx.binding_snapshot.borrow().clone().unwrap_or(binding_report);
        let current_rev = delivery_state.current_rev();

        // Collect final observation samples across all bound targets if none were attached yet.
        let mut final_samples = Vec::new();
        let mut final_artifacts = hook_artifacts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut final_warnings = hook_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let accepted_report = delivery_state.accepted_final();
        if let Some(ref accepted) = accepted_report
            && let Some(ref sample) = accepted.final_sample
        {
            final_samples.push(sample.clone());
        }
        let router_opt = live_router
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for binding in &target_plan.targets {
            let already = final_samples
                .iter()
                .any(|s| s.tile.as_deref() == binding.tile.as_deref() && s.target == binding.target);
            if already {
                continue;
            }
            if is_local_display_target(&binding.target) && target_plan.includes_local_desktop {
                let screenshot_cfg = save_screenshots.then_some((run_dir.as_path(), task_uuid));
                if let Some((sample, art, warn)) = observe_local_display_tile(
                    &ctx.ipc_endpoint,
                    &binding.target,
                    binding.tile.clone(),
                    observe_only,
                    screenshot_cfg,
                )
                .await
                {
                    if let Some(a) = art {
                        final_artifacts.push(a);
                    }
                    if let Some(w) = warn {
                        final_warnings.push(w);
                    }
                    final_samples.push(sample);
                    continue;
                }
            }
            if let Some(ref tile_id) = binding.tile
                && let Some(ref router) = router_opt
                && let Some((mut sample, rgba_opt)) = tile_sample(router, tile_id, &binding.target)
            {
                if save_screenshots && !sample.is_placeholder {
                    let (aid, art, warn) = save_skydive_tile_screenshot(
                        router,
                        tile_id,
                        &binding.target,
                        rgba_opt.as_deref(),
                        Some(sample.at_ms),
                        &run_dir,
                        task_uuid,
                        &ctx.cancel,
                    )
                    .await;
                    sample.artifact_id = aid;
                    if let Some(a) = art {
                        final_artifacts.push(a);
                    }
                    if let Some(w) = warn {
                        final_warnings.push(w);
                    }
                }
                final_samples.push(sample);
            }
        }

        // Run host-side `evaluate_wait_for` convergence loops for any criteria declaring `wait_for`
        // before settling the final SkyDive receipt (OP2-RUST-1 / blueprint §五, §六).
        let mut wait_for_outcomes: std::collections::HashMap<String, WaitForOutcome> =
            std::collections::HashMap::new();
        if !ctx.cancel.is_cancelled() {
            for criterion in &ctx.contract.acceptance_criteria {
                let Some(ref wf) = criterion.wait_for else {
                    continue;
                };
                let bound_target = criterion
                    .tile
                    .as_deref()
                    .and_then(|tid| {
                        target_plan
                            .targets
                            .iter()
                            .find(|t| t.tile.as_deref() == Some(tid))
                    })
                    .or_else(|| target_plan.targets.first())
                    .cloned();
                let outcome = evaluate_wait_for(wf, &ctx.cancel, || {
                    let bound = bound_target.clone();
                    let ipc_ep = ctx.ipc_endpoint.clone();
                    let includes_local = target_plan.includes_local_desktop;
                    let router_ref = router_opt.clone();
                    async move {
                        let b = bound?;
                        if is_local_display_target(&b.target) && includes_local {
                            return observe_local_display_tile(
                                &ipc_ep,
                                &b.target,
                                b.tile.clone(),
                                observe_only,
                                None,
                            )
                            .await
                            .map(|(sample, _, _)| sample);
                        }
                        if let Some(ref tile_id) = b.tile
                            && let Some(ref router) = router_ref
                        {
                            return tile_sample(router, tile_id, &b.target).map(|(sample, _)| sample);
                        }
                        None
                    }
                })
                .await;
                wait_for_outcomes.insert(criterion.id.clone(), outcome);
            }
        }

        let action_deliveries = delivery_tracker.records();
        let tracker_unknown = delivery_tracker.has_unknown_delivery();
        let tile_watermarks = router_opt
            .as_ref()
            .map(|r| r.tile_action_freshness_watermarks())
            .unwrap_or_default();
        let elapsed_ms = wall_clock_ms().saturating_sub(started_ms);
        let cancel_reason = *ctx.cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
        match connect_res {
            Ok(summary) => {
                let actions_executed = delivery_tracker.executed_count();
                let actions_planned = delivery_tracker.planned_count();
                let cleanup_confirmed = summary.stop_cleanup_confirmed.unwrap_or(true);
                let mut warnings = summary.notices;
                warnings.extend(final_warnings);
                settle_operator_receipt_with_wait_for_and_tile_freshness(
                    SettlementInput {
                        schema_version: ctx.contract.schema_version,
                        task_id: task_uuid,
                        session_id: ctx
                            .session_id
                            .map(|s| s.to_string())
                            .or(Some(summary.session_id)),
                        engine: OperatorEngine::Skydive,
                        mode: ctx.contract.mode,
                        execution_mode,
                        criteria: ctx.contract.acceptance_criteria,
                        targets: target_plan.targets,
                        rev: current_rev,
                        has_pending_steer: delivery_state.has_pending_steer(),
                        has_unknown_delivery: tracker_unknown,
                        binding: Some(binding_report),
                        action_deliveries,
                        accepted_report,
                        checkpoints: delivery_state.checkpoints_for_rev(current_rev),
                        final_samples,
                        min_fresh_observation_id: None,
                        actions_planned,
                        actions_executed,
                        cost_micro_usd: None,
                        elapsed_ms,
                        artifacts: final_artifacts,
                        warnings,
                        cleanup_confirmed,
                        cancel_reason,
                        host_blocker: None,
                    },
                    &wait_for_outcomes,
                    &tile_watermarks,
                )
            }
            Err(err) => {
                let err_code = err
                    .downcast_ref::<crate::error::CodedError>()
                    .map(|c| c.code)
                    .unwrap_or("transport_error");
                let is_cleanup_err = err_code == "e1_stop_unconfirmed"
                    || err_code == "e1_lease_release_failed";
                let cleanup_confirmed = !is_cleanup_err;
                let blocker_code = match err_code {
                    "skydive_tool_unavailable" => "engine_error",
                    "e1_stop_unconfirmed" | "e1_lease_release_failed" => "cleanup_unconfirmed",
                    _ => "transport_error",
                };
                settle_operator_receipt_with_wait_for_and_tile_freshness(
                    SettlementInput {
                        schema_version: ctx.contract.schema_version,
                        task_id: task_uuid,
                        session_id: ctx.session_id.map(|s| s.to_string()),
                        engine: OperatorEngine::Skydive,
                        mode: ctx.contract.mode,
                        execution_mode,
                        criteria: ctx.contract.acceptance_criteria,
                        targets: target_plan.targets,
                        rev: current_rev,
                        has_pending_steer: delivery_state.has_pending_steer(),
                        has_unknown_delivery: tracker_unknown,
                        binding: Some(binding_report),
                        action_deliveries,
                        accepted_report: accepted_report.clone(),
                        checkpoints: delivery_state.checkpoints_for_rev(current_rev),
                        final_samples,
                        min_fresh_observation_id: None,
                        actions_planned: delivery_tracker.planned_count(),
                        actions_executed: delivery_tracker.executed_count(),
                        cost_micro_usd: None,
                        elapsed_ms,
                        artifacts: final_artifacts,
                        warnings: final_warnings,
                        cleanup_confirmed,
                        cancel_reason,
                        host_blocker: if cancel_reason.is_some() || (is_cleanup_err && accepted_report.is_some()) {
                            None
                        } else {
                            Some((
                                OperatorStatus::Failed,
                                OperatorBlocker {
                                    code: blocker_code.into(),
                                    detail: err.to_string(),
                                    next_step: "Inspect SkyDive session status and retry.".into(),
                                    screenshot_path: None,
                                },
                            ))
                        },
                    },
                    &wait_for_outcomes,
                    &tile_watermarks,
                )
            }
        }
    })
}

#[cfg(test)]
mod signaling_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use divekit_contract::{
        AxNodeSummary, AxStatus, AxSummary, ExecutionEpoch, Rect, ViewGeometry,
    };

    #[tokio::test]
    async fn browser_group_matches_byok_permission_mount_and_ego_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deskdive.toml");
        let mut cfg = AppConfig::from_toml_str(r#"
            version = 1
            local_only = true
            [providers.local]
            kind = "openai-compat"
            model = "gpt-4o"
            endpoint = "http://127.0.0.1:9999/v1"
            [routing]
            brain = "local"
        "#).unwrap();
        for tool in ["browser", " Browser ", "ego", "ego_browser", "ego:alpha"] {
            let contract: OperatorTaskContract = serde_json::from_value(json!({
                "schema_version": 2, "engine": "byok", "target": null,
                "mode": "execute", "allowed_side_effects": ["navigate"], "tools": [tool],
                "goal": "Open the browser", "acceptance_criteria": [{"id":"page", "description":"page loaded"}]
            })).unwrap();
            contract.validate().unwrap();
            cfg.tools.permissions.entry("chat".into()).or_default().insert("ego_browser".into(), false);
            let err = resolver::resolve_operator_binding(&cfg, &path, &contract, false).err().expect("disabled browser");
            let byok = cua_brain::turn_engine::turn_engine_available();
            assert_eq!(err.code, if byok { "capability_disabled" } else { "engine_unavailable" });
            cfg.tools.permissions.get_mut("chat").unwrap().insert("ego_browser".into(), true);
            let binding = resolver::resolve_operator_binding(&cfg, &path, &contract, false);
            if byok {
                assert_eq!(binding.unwrap().engine, OperatorEngine::Byok);
            } else {
                let err = binding.err().unwrap();
                assert_eq!(err.code, "engine_unavailable");
                assert!(err.message.contains("EngineUnavailable"));
            }
            let resources = contract.static_resource_reservations();
            let expected = if tool == "ego:alpha" {
                OperatorResourceKey::EgoSpace("alpha".into())
            } else {
                OperatorResourceKey::EgoShared
            };
            assert_eq!(resources, vec![ResourceReservation {
                key: expected, access: kiki_dive_runtime::daemon::ResourceAccess::Write,
            }]);
            let plan = resolve_target_plan(&contract, &resources, OperatorEngine::Byok).unwrap();
            let mut scope = build_mount_target_scope(
                &contract, &plan, OperatorEngine::Byok, Arc::new(OperatorActionDeliveryTracker::new()), None, None,
            );
            assert!(scope.allow_ego && !scope.allow_android && !scope.allow_remote);
            let mut catalog = cua_brain::tool_catalog::DiveToolCatalog::new();
            let mounted = crate::tool_wiring::mount_configured_targets_scoped(
                &mut catalog,
                &cfg.targets,
                &cfg.tools,
                "chat",
                &cua_brain::key_ref::EnvAndFileKeyStore::new(dir.path().join("env")),
                &dir.path().join("test.ipc"),
                Some(&scope),
            )
            .await
            .unwrap();
            let installed = cua_targets::EgoTargetAdapter::discover().is_some();
            assert_eq!(mounted.ego, installed);
            assert_eq!(catalog.names().iter().any(|name| name == "ego_run"), installed);
            scope.forbid_standalone_ego = true;
            let mut managed_catalog = cua_brain::tool_catalog::DiveToolCatalog::new();
            let failure = crate::tool_wiring::mount_configured_targets_scoped(
                &mut managed_catalog, &cfg.targets, &cfg.tools, "chat",
                &cua_brain::key_ref::EnvAndFileKeyStore::new(dir.path().join("env")),
                &dir.path().join("test.ipc"), Some(&scope),
            ).await.err().unwrap();
            assert!(failure.to_string().contains("browser_owned_by_kiki_host"));
            assert!(managed_catalog.names().is_empty());
        }
    }

    #[test]
    fn resolve_local_monitor_id_follows_cua_cli_sorted_monitors_order() {
        // Out-of-order raw OS enumeration: index 0 is left secondary, index 1 is primary.
        let monitors = vec![
            MonitorInfo {
                id: "\\\\.\\DISPLAY2".into(),
                bounds: Rect {
                    x: -1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                work_area: None,
                scale_factor: 1.0,
                primary: false,
            },
            MonitorInfo {
                id: "\\\\.\\DISPLAY1".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 2560,
                    height: 1440,
                },
                work_area: None,
                scale_factor: 1.25,
                primary: true,
            },
        ];

        assert_eq!(
            resolve_local_monitor_id("local:primary", &monitors).as_deref(),
            Some("\\\\.\\DISPLAY1")
        );
        assert_eq!(
            resolve_local_monitor_id("local:monitor-0", &monitors).as_deref(),
            Some("\\\\.\\DISPLAY1"),
            "monitor-0 must resolve to primary monitor after sorted_monitors"
        );
        assert_eq!(
            resolve_local_monitor_id("local:monitor-1", &monitors).as_deref(),
            Some("\\\\.\\DISPLAY2"),
            "monitor-1 must resolve to left secondary monitor after sorted_monitors"
        );
        assert_eq!(
            resolve_local_monitor_id("DISPLAY:MONITOR-1", &monitors).as_deref(),
            Some("\\\\.\\DISPLAY2")
        );
    }

    #[test]
    fn save_local_observation_screenshot_honors_format_and_warns_only_on_focused_password() {
        let dir = tempfile::tempdir().expect("tempdir");
        let task_uuid = Uuid::new_v4();
        let make_meta = |format: ImageFormat, states: Vec<String>| ObservationMeta {
            observation_id: 42,
            session_id: "sess-1".into(),
            generation_id: 1,
            execution_epoch: ExecutionEpoch(1),
            scene_revision: 1,
            monitor_id: None,
            topology_hash: 0,
            geometry: ViewGeometry {
                source_bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                roi: Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                image_width: 100,
                image_height: 100,
                content_rect: None,
            },
            format,
            monitors: Vec::new(),
            active_window: None,
            pointer: None,
            source_digest: None,
            same_frame_zoom_available: false,
            derived_from_source: false,
            accessibility: Some(AxSummary {
                status: AxStatus::Ok,
                window_id: Some("w1".into()),
                window_title: Some("Login".into()),
                sampled_at_ms: 1,
                detail: None,
                nodes: vec![AxNodeSummary {
                    node_ref: "n1".into(),
                    role: "TextField".into(),
                    label: Some("Password".into()),
                    value: None,
                    states,
                    bounds: None,
                    is_password: true,
                }],
            }),
            sampled_pixel_hash: None,
        };

        // 1. Unfocused password node on page + PNG format -> writes real `.png` file, no warning.
        let png_meta = make_meta(ImageFormat::Png, vec!["password".into()]);
        let (aid, art, warn) = save_local_observation_screenshot(
            &png_meta,
            b"\x89PNG\r\n\x1a\nfake",
            dir.path(),
            task_uuid,
            "local:desktop",
        );
        assert!(aid.is_some());
        let art = art.expect("unfocused password node must not suppress screenshot");
        assert!(
            art.path.ends_with(".png"),
            "PNG format must write .png extension, got {}",
            art.path
        );
        assert!(std::fs::metadata(&art.path).is_ok());
        assert!(warn.is_none());

        // 2. Focused password node -> skips writing screenshot AND emits explicit warning!
        let focused_meta = make_meta(
            ImageFormat::Jpeg,
            vec!["focused".into(), "password".into()],
        );
        let (aid2, art2, warn2) = save_local_observation_screenshot(
            &focused_meta,
            b"\xff\xd8\xff\xe0fake",
            dir.path(),
            task_uuid,
            "local:desktop",
        );
        assert!(aid2.is_none());
        assert!(art2.is_none());
        let warn2 = warn2.expect("focused password skip must emit explicit warning");
        assert!(warn2.contains("password"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn skydive_operator_remote_tile_mounts_live_provider_and_fails_fast_when_disabled_or_offline() {
        use base64::Engine as _;
        use std::sync::Mutex as StdMutex;

        let observed_targets = Arc::new(StdMutex::new(Vec::<String>::new()));
        let obs_clone = Arc::clone(&observed_targets);
        let tiny_png = {
            let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 180, 90, 255]));
            let mut cursor = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut cursor, image::ImageFormat::Png)
                .expect("encode png");
            base64::engine::general_purpose::STANDARD.encode(cursor.into_inner())
        };
        let png_clone = tiny_png.clone();
        let app = axum::Router::new()
            .route(
                "/v1/health",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "ok": true,
                        "protocol": "kiki.cua.provider.v1",
                        "providerId": "test-pve-bus"
                    }))
                }),
            )
            .route(
                "/v1/targets",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "ok": true,
                        "targets": [
                            {"id": "pve:homelab:101", "label": "Homelab 101", "kind": "pve", "online": true},
                            {"id": "pve:homelab:999", "label": "Homelab 999", "kind": "pve", "online": false}
                        ]
                    }))
                }),
            )
            .route(
                "/v1/observe",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let obs = Arc::clone(&obs_clone);
                    let b64 = png_clone.clone();
                    async move {
                        if let Some(tid) = body.get("targetId").and_then(serde_json::Value::as_str) {
                            obs.lock().unwrap().push(tid.to_owned());
                        }
                        axum::Json(json!({
                            "ok": true,
                            "screenshotId": "shot-pve-101",
                            "imageBase64": b64,
                            "mimeType": "image/png",
                            "logicalSize": {"width": 16, "height": 16},
                            "takeoverActive": false
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let bus_dir = tempfile::tempdir().expect("bus dir");
        let now_ms = cua_targets::now_unix_ms();
        let lease_json = json!({
            "protocol": "kiki.cua.provider.v1",
            "providerId": "test-pve-bus",
            "displayName": "Test PVE Bus",
            "endpoint": format!("http://{addr}"),
            "authToken": "test-bus-token-0123456789abcdef0123456789",
            "pid": std::process::id(),
            "startedAtMs": now_ms,
            "updatedAtMs": now_ms,
            "ttlMs": 60_000,
            "capabilities": ["observe", "act"]
        });
        std::fs::write(
            bus_dir.path().join("test-pve-bus.json"),
            serde_json::to_vec(&lease_json).unwrap(),
        )
        .expect("write lease");

        struct EnvGuard(&'static str);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                unsafe {
                    std::env::remove_var(self.0);
                }
            }
        }
        const TEST_KEY_ENV: &str = "KIKI_S2_REMOTE_TILE_TEST_KEY";
        unsafe {
            std::env::set_var(TEST_KEY_ENV, "test-skydive-key-no-network");
        }
        let _env_guard = EnvGuard(TEST_KEY_ENV);

        let build_case = |target_ref: &str, remote_enabled: bool| {
            let mut cfg = AppConfig::default();
            cfg.skydive.access_method = kiki_dive_runtime::config::SkydiveAccessMethod::Relay;
            cfg.ui.skydive_gateway.base_url = "https://gateway.test.invalid".to_owned();
            cfg.ui.skydive_gateway.key_env = Some(TEST_KEY_ENV.to_owned());
            cfg.tools
                .permissions
                .entry("skydive".to_owned())
                .or_default()
                .insert("remote_desktop".to_owned(), remote_enabled);
            let contract: OperatorTaskContract = serde_json::from_value(json!({
                "schema_version": 2,
                "goal": format!("Inspect {target_ref}"),
                "acceptance_criteria": [
                    { "id": "c1", "description": "Observe the remote target" }
                ],
                "target": target_ref,
                "mode": "observe"
            }))
            .expect("parse OperatorTaskContract");
            let resources = vec![ResourceReservation {
                key: kiki_dive_runtime::daemon::canonical_resource_key_for_ref(target_ref),
                access: kiki_dive_runtime::daemon::ResourceAccess::PassiveRead,
            }];
            let target_plan =
                resolve_target_plan(&contract, &resources, OperatorEngine::Skydive)
                    .expect("resolve target plan");
            let tracker = Arc::new(OperatorActionDeliveryTracker::new());
            let scope = build_mount_target_scope(
                &contract,
                &target_plan,
                OperatorEngine::Skydive,
                tracker,
                Some(bus_dir.path().to_path_buf()),
                None,
            );
            (cfg, target_plan, scope)
        };

        // 1. Positive S2 case: SkyDive Operator with `allow_remote == false` + online `pve:homelab:101`
        //    MUST NOT pass `Some([])`, MUST discover the real provider, and MUST observe `pve:homelab:101`.
        let (cfg_ok, plan_ok, scope_ok) = build_case("pve:homelab:101", true);
        assert!(
            !scope_ok.allow_remote,
            "SkyDive Operator keeps free-roaming remote tools unmounted while sourcing the authorized tile"
        );
        let overrides_ok = SkydiveConnectCliOverrides {
            headless: true,
            surface_plan_override: plan_ok.surface_plan.clone(),
            skip_audio_uplink: true,
            mount_scope: Some(scope_ok),
            in_memory_state_store: true,
            operator_mode: true,
            ..SkydiveConnectCliOverrides::default()
        };
        let runtime_ok = build_production_runtime_with_gate(
            &cfg_ok,
            bus_dir.path().join("dummy.ipc"),
            overrides_ok,
            None,
        )
        .await
        .expect("build runtime ok");
        assert!(
            runtime_ok.mounted_remote_providers.is_none(),
            "S2 regression: unprobed SkyDive Operator MUST keep mounted_remote_providers=None instead of Some([])"
        );
        assert!(
            runtime_ok
                .mount_target_scope
                .as_ref()
                .is_some_and(|s| s.action_delivery_tracker.is_some() && s.observe_only),
            "SkyDive production runtime must retain mount_target_scope for TrackedSurfaceToolController"
        );
        let router_ok = crate::surfaces::assemble_surface_router(
            runtime_ok.surface_plan.as_ref().expect("surface plan"),
            (640, 360),
            crate::surfaces::SurfaceAssemblyContext {
                local_desktop: None,
                local_emergency_stop: None,
                android_enabled: runtime_ok.android_device_enabled,
                phone_adapter: runtime_ok.mounted_phone_adapter.clone(),
                wireless_phones: runtime_ok.wireless_phones.clone(),
                remote_enabled: runtime_ok.remote_desktop_enabled,
                device_runtime: None,
                config_path: runtime_ok.config_path.clone(),
                remote_providers: runtime_ok.mounted_remote_providers.clone(),
                remote_bus_dir_override: runtime_ok.remote_bus_dir_override.clone(),
                lease_owner_id: runtime_ok.lease_owner_id.clone(),
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("assemble live remote router");
        assert!(
            router_ok.sole_required_remote_offline().is_none(),
            "online remote target must assemble live RemoteTargetSource, not OfflineStubSource"
        );
        for _ in 0..40 {
            if observed_targets
                .lock()
                .unwrap()
                .iter()
                .any(|t| t == "pve:homelab:101")
                && router_ok
                    .operator_tile_snapshot("R1")
                    .is_some_and(|(_, _, stale)| !stale)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            observed_targets
                .lock()
                .unwrap()
                .iter()
                .any(|t| t == "pve:homelab:101"),
            "provider must have received /v1/observe for pve:homelab:101"
        );
        let (obs_id, _, is_stale) = router_ok
            .operator_tile_snapshot("R1")
            .expect("R1 tile snapshot");
        assert!(
            !is_stale && obs_id.contains("shot-pve-101"),
            "expected live frame proof containing shot-pve-101, got ({obs_id}, stale={is_stale})"
        );
        router_ok.shutdown().await;

        // 2. Negative case: remote_desktop permission disabled -> fails fast before paid signaling.
        let (cfg_dis, plan_dis, scope_dis) = build_case("pve:homelab:101", false);
        let runtime_dis = build_production_runtime_with_gate(
            &cfg_dis,
            bus_dir.path().join("dummy.ipc"),
            SkydiveConnectCliOverrides {
                headless: true,
                surface_plan_override: plan_dis.surface_plan.clone(),
                skip_audio_uplink: true,
                mount_scope: Some(scope_dis),
                in_memory_state_store: true,
                operator_mode: true,
                ..SkydiveConnectCliOverrides::default()
            },
            None,
        )
        .await
        .expect("build runtime disabled");
        let router_dis = crate::surfaces::assemble_surface_router(
            runtime_dis.surface_plan.as_ref().expect("surface plan"),
            (640, 360),
            crate::surfaces::SurfaceAssemblyContext {
                local_desktop: None,
                local_emergency_stop: None,
                android_enabled: runtime_dis.android_device_enabled,
                phone_adapter: runtime_dis.mounted_phone_adapter.clone(),
                wireless_phones: runtime_dis.wireless_phones.clone(),
                remote_enabled: runtime_dis.remote_desktop_enabled,
                device_runtime: None,
                config_path: runtime_dis.config_path.clone(),
                remote_providers: runtime_dis.mounted_remote_providers.clone(),
                remote_bus_dir_override: runtime_dis.remote_bus_dir_override.clone(),
                lease_owner_id: runtime_dis.lease_owner_id.clone(),
            },
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("assemble disabled router");
        let (tile_dis, reason_dis) = router_dis
            .sole_required_remote_offline()
            .expect("disabled remote_desktop must trigger pre-signaling offline fail-fast");
        assert_eq!(tile_dis, "R1");
        assert!(reason_dis.contains("disabled"), "got: {reason_dis}");
        router_dis.shutdown().await;

        // 3. Negative case: offline/nonexistent remote target -> fails fast before paid signaling.
        for bad_target in ["pve:homelab:999", "vnc:missing.invalid:49001"] {
            let (cfg_off, plan_off, scope_off) = build_case(bad_target, true);
            let runtime_off = build_production_runtime_with_gate(
                &cfg_off,
                bus_dir.path().join("dummy.ipc"),
                SkydiveConnectCliOverrides {
                    headless: true,
                    surface_plan_override: plan_off.surface_plan.clone(),
                    skip_audio_uplink: true,
                    mount_scope: Some(scope_off),
                    in_memory_state_store: true,
                    operator_mode: true,
                    ..SkydiveConnectCliOverrides::default()
                },
                None,
            )
            .await
            .expect("build runtime offline");
            let router_off = crate::surfaces::assemble_surface_router(
                runtime_off.surface_plan.as_ref().expect("surface plan"),
                (640, 360),
                crate::surfaces::SurfaceAssemblyContext {
                    local_desktop: None,
                    local_emergency_stop: None,
                    android_enabled: runtime_off.android_device_enabled,
                    phone_adapter: runtime_off.mounted_phone_adapter.clone(),
                    wireless_phones: runtime_off.wireless_phones.clone(),
                    remote_enabled: runtime_off.remote_desktop_enabled,
                    device_runtime: None,
                    config_path: runtime_off.config_path.clone(),
                    remote_providers: runtime_off.mounted_remote_providers.clone(),
                    remote_bus_dir_override: runtime_off.remote_bus_dir_override.clone(),
                    lease_owner_id: runtime_off.lease_owner_id.clone(),
                },
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect("assemble offline router");
            let (tile_off, _) = router_off
                .sole_required_remote_offline()
                .unwrap_or_else(|| panic!("{bad_target} must fail fast before signaling"));
            assert_eq!(tile_off, "R1");
            router_off.shutdown().await;
        }

        srv.abort();
    }

    #[tokio::test]
    async fn skydive_tracked_surface_controller_records_delivery_and_settles_execute_receipt() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use cua_brain::skydive::{
            SessionFuture, SkydiveToolCallRequest, SkydiveToolExecOutcome,
            SkydiveToolExecutor as _, SurfaceInputRequest, SurfaceManageRequest,
            SurfaceToolController, SurfaceToolExecutor,
        };
        use kiki_dive_runtime::daemon::{
            AcceptanceCriterion, ActionDeliveryStatus, ActionRetrySafety, CriterionWhen,
        };
        use crate::operator::delivery::{
            AcceptedOperatorReport, ModelFinding, ModelReportPayload, ModelReportStatus,
        };
        use crate::skydive_cli::TrackedSurfaceToolController;

        enum MockInputBehavior {
            OkApplied,
            ErrCode(&'static str, &'static str),
            PendingForever,
        }

        struct MockSurfaceCtrl {
            behavior: Mutex<MockInputBehavior>,
            input_calls: AtomicUsize,
            manage_calls: AtomicUsize,
        }

        impl MockSurfaceCtrl {
            fn new(behavior: MockInputBehavior) -> Self {
                Self {
                    behavior: Mutex::new(behavior),
                    input_calls: AtomicUsize::new(0),
                    manage_calls: AtomicUsize::new(0),
                }
            }

            fn set_behavior(&self, behavior: MockInputBehavior) {
                *self.behavior.lock().unwrap() = behavior;
            }
        }

        impl SurfaceToolController for MockSurfaceCtrl {
            fn manage(
                &self,
                _req: SurfaceManageRequest,
            ) -> SessionFuture<'_, Result<serde_json::Value, (String, String)>> {
                self.manage_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Ok(json!({
                        "rev": 1,
                        "tiles": [{ "tile": "P1", "token": "tok-1" }]
                    }))
                })
            }

            fn input(
                &self,
                req: SurfaceInputRequest,
            ) -> SessionFuture<'_, Result<serde_json::Value, (String, String)>> {
                self.input_calls.fetch_add(1, Ordering::SeqCst);
                let action = match &*self.behavior.lock().unwrap() {
                    MockInputBehavior::OkApplied => Ok(json!({
                        "tile": req.tile,
                        "rev": 2,
                        "accepted": true,
                        "effect": "applied",
                        "detail": format!("phone_{}", req.op),
                    })),
                    MockInputBehavior::ErrCode(code, msg) => {
                        Err(((*code).to_owned(), (*msg).to_owned()))
                    }
                    MockInputBehavior::PendingForever => {
                        return Box::pin(std::future::pending());
                    }
                };
                Box::pin(async move { action })
            }
        }

        let make_execute_receipt = |tracker: &OperatorActionDeliveryTracker, desktop_ok: u64| {
            let sample = HostObservationSample {
                observation_id: "phone:demo_phone_01:9".into(),
                at_ms: 1000,
                target: "phone:demo_phone_01".into(),
                tile: Some("P1".into()),
                derived_from_source: false,
                is_placeholder: false,
                active_window: None,
                accessibility: None,
                bound_monitor_id: None,
                observed_monitor_id: None,
                active_window_on_bound_monitor: None,
                ax_text_cap_chars: None,
                artifact_id: None,
                windows: None,
                ax_complete: false,
                observed_text: None,
            };
            let report = AcceptedOperatorReport {
                report: ModelReportPayload {
                    rev: 0,
                    status: ModelReportStatus::Completed,
                    summary: "Finished phone flow".into(),
                    findings: vec![ModelFinding {
                        criterion_id: "c1".into(),
                        observed: "Item price observed".into(),
                    }],
                    blocker: None,
                    side_finds: Vec::new(),
                },
                final_sample: Some(sample.clone()),
                accepted_at_ms: 1001,
            };
            settle_operator_receipt(SettlementInput {
                schema_version: 2,
                task_id: Uuid::new_v4(),
                session_id: Some("sess-demo".into()),
                engine: OperatorEngine::Skydive,
                mode: OperatorMode::Execute,
                execution_mode: kiki_dive_runtime::control::ExecutionMode::Standard,
                criteria: vec![AcceptanceCriterion {
                    id: "c1".into(),
                    description: "Complete search flow".into(),
                    tile: Some("P1".into()),
                    when: CriterionWhen::Final,
                    check: None,
                    wait_for: None,
                }],
                targets: vec![TargetBinding {
                    tile: Some("P1".into()),
                    target: "phone:demo_phone_01".into(),
                }],
                rev: 0,
                has_pending_steer: false,
                has_unknown_delivery: tracker.has_unknown_delivery(),
                binding: None,
                action_deliveries: tracker.records(),
                accepted_report: Some(report),
                checkpoints: HashMap::new(),
                final_samples: vec![sample],
                min_fresh_observation_id: None,
                actions_planned: desktop_ok.saturating_add(tracker.planned_count()),
                actions_executed: desktop_ok.saturating_add(tracker.executed_count()),
                cost_micro_usd: None,
                elapsed_ms: 42,
                artifacts: Vec::new(),
                warnings: Vec::new(),
                cleanup_confirmed: true,
                cancel_reason: None,
                host_blocker: None,
            })
        };

        // 1. Only `surface_manage(list)` must NOT increment actions_executed -> Execute honestly blocks.
        let inner = Arc::new(MockSurfaceCtrl::new(MockInputBehavior::OkApplied));
        let tracker = Arc::new(OperatorActionDeliveryTracker::new());
        let tracked = Arc::new(TrackedSurfaceToolController::new(
            Arc::clone(&inner) as Arc<dyn SurfaceToolController>,
            Some(Arc::clone(&tracker)),
            false,
            Some("phone:demo_phone_01".into()),
        ));
        let exec = SurfaceToolExecutor::new(tracked, true);

        let manage_out = exec
            .execute_tool(SkydiveToolCallRequest {
                call_id: "c-list".into(),
                name: "surface_manage".into(),
                arguments: json!({ "op": "list" }),
                input_video_capture_ntp_ms: None,
            })
            .await;
        assert!(matches!(manage_out, SkydiveToolExecOutcome::Succeeded { .. }));
        assert_eq!(inner.manage_calls.load(Ordering::SeqCst), 1);
        assert_eq!(tracker.executed_count(), 0);
        assert_eq!(tracker.planned_count(), 0);
        assert!(!tracker.has_unknown_delivery());

        let completed_zero = make_execute_receipt(&tracker, 0);
        assert_eq!(
            completed_zero.status,
            OperatorStatus::Completed,
            "Execute with 0 executed actions settles Completed when target state already matches"
        );
        assert!(completed_zero.blocker.is_none());

        // 2. Real `surface_input` calls increment executed_count and settle Execute as Completed.
        for (cid, args) in [
            (
                "c-tap",
                json!({ "tile": "P1", "token": "tok-1", "op": "tap", "x": 500, "y": 400 }),
            ),
            (
                "c-text",
                json!({ "tile": "P1", "token": "tok-1", "op": "text", "value": "hello" }),
            ),
        ] {
            let out = exec
                .execute_tool(SkydiveToolCallRequest {
                    call_id: cid.into(),
                    name: "surface_input".into(),
                    arguments: args,
                    input_video_capture_ntp_ms: None,
                })
                .await;
            assert!(
                matches!(out, SkydiveToolExecOutcome::Succeeded { .. }),
                "surface_input {cid} must succeed: {out:?}"
            );
        }
        assert_eq!(inner.input_calls.load(Ordering::SeqCst), 2);
        assert_eq!(tracker.executed_count(), 2);
        assert_eq!(tracker.planned_count(), 2);
        assert!(!tracker.has_unknown_delivery());

        let completed = make_execute_receipt(&tracker, 0);
        assert_eq!(completed.status, OperatorStatus::Completed);
        assert!(completed.blocker.is_none());
        assert_eq!(completed.actions_executed, 2);
        assert_eq!(completed.actions_planned, 2);

        // Mixed-screen summation: desktop commands + phone surface_input add cleanly.
        let mixed = make_execute_receipt(&tracker, 3);
        assert_eq!(mixed.status, OperatorStatus::Completed);
        assert_eq!(mixed.actions_executed, 5);
        assert_eq!(mixed.actions_planned, 5);

        // 3. Symmetric negative: observe_only rejects writes, does not call inner, executed=0.
        let inner_ro = Arc::new(MockSurfaceCtrl::new(MockInputBehavior::OkApplied));
        let tracker_ro = Arc::new(OperatorActionDeliveryTracker::new());
        let tracked_ro = TrackedSurfaceToolController::new(
            Arc::clone(&inner_ro) as Arc<dyn SurfaceToolController>,
            Some(Arc::clone(&tracker_ro)),
            true,
            Some("phone:demo_phone_01".into()),
        );
        let ro_err = tracked_ro
            .input(SurfaceInputRequest {
                tile: "P1".into(),
                token: "tok-1".into(),
                op: "tap".into(),
                x: Some(500.0),
                y: Some(500.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect_err("observe_only must reject surface_input");
        assert_eq!(ro_err.0, "observe_only");
        assert_eq!(inner_ro.input_calls.load(Ordering::SeqCst), 0);
        assert_eq!(tracker_ro.executed_count(), 0);
        assert_eq!(tracker_ro.planned_count(), 1);
        assert!(!tracker_ro.has_unknown_delivery());
        assert_eq!(tracker_ro.records()[0].delivery, ActionDeliveryStatus::NotDelivered);
        assert_eq!(tracker_ro.records()[0].retry, ActionRetrySafety::Unsafe);

        // 4. Symmetric negative: clear pre-dispatch failures (`refresh_required`, remote
        //    `unsupported_action`, `script_serialize_failed`, `script_spawn_failed`) ->
        //    NotDelivered/Safe, NEVER DeliveryUncertain, and do not poison later Completed receipt.
        let tracker_fail = Arc::new(OperatorActionDeliveryTracker::new());
        for (code, msg) in [
            ("refresh_required", "stale token"),
            ("unsupported_action", "remote desktop provider bus does not support long_press"),
            ("script_serialize_failed", "failed to serialize action payload"),
            ("script_spawn_failed", "failed to spawn action_cmd"),
        ] {
            inner.set_behavior(MockInputBehavior::ErrCode(code, msg));
            let tracked_fail = TrackedSurfaceToolController::new(
                Arc::clone(&inner) as Arc<dyn SurfaceToolController>,
                Some(Arc::clone(&tracker_fail)),
                false,
                Some("phone:demo_phone_01".into()),
            );
            let fail_err = tracked_fail
                .input(SurfaceInputRequest {
                    tile: "P1".into(),
                    token: "tok-1".into(),
                    op: "long_press".into(),
                    x: Some(100.0),
                    y: Some(100.0),
                    x2: None,
                    y2: None,
                    value: None,
                    scale: None,
                    duration_ms: Some(650),
                })
                .await
                .expect_err("pre-dispatch rejection should return Err");
            assert_eq!(fail_err.0, code);
        }
        assert_eq!(tracker_fail.executed_count(), 0);
        assert_eq!(tracker_fail.planned_count(), 4);
        assert!(
            !tracker_fail.has_unknown_delivery(),
            "pre-dispatch rejections must never set has_unknown_delivery"
        );
        for rec in tracker_fail.records() {
            assert_eq!(rec.delivery, ActionDeliveryStatus::NotDelivered);
            assert_eq!(rec.retry, ActionRetrySafety::Safe);
        }
        // Subsequent valid input on the same tracker still settles Execute as Completed (not delivery_uncertain).
        inner.set_behavior(MockInputBehavior::OkApplied);
        let tracked_after_reject = TrackedSurfaceToolController::new(
            Arc::clone(&inner) as Arc<dyn SurfaceToolController>,
            Some(Arc::clone(&tracker_fail)),
            false,
            Some("phone:demo_phone_01".into()),
        );
        tracked_after_reject
            .input(SurfaceInputRequest {
                tile: "P1".into(),
                token: "tok-1".into(),
                op: "tap".into(),
                x: Some(500.0),
                y: Some(500.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("follow-up tap succeeds");
        let receipt_after_reject = make_execute_receipt(&tracker_fail, 0);
        assert_eq!(receipt_after_reject.status, OperatorStatus::Completed);
        assert!(receipt_after_reject.blocker.is_none());
        assert_eq!(
            receipt_after_reject.actions_executed, 1
        );

        // 4a. Pre-dispatch `unicode_input_requires_scrcpy` (both via `surface_input` and
        //     `record_target_call(TargetError::UnsupportedUnicodeText)`) MUST classify as
        //     NotDelivered / Safe and NEVER poison settlement with `delivery_uncertain`.
        let tracker_unicode = Arc::new(OperatorActionDeliveryTracker::new());
        let tracked_unicode = TrackedSurfaceToolController::new(
            Arc::clone(&inner) as Arc<dyn SurfaceToolController>,
            Some(Arc::clone(&tracker_unicode)),
            false,
            Some("phone:demo_phone_01".into()),
        );
        inner.set_behavior(MockInputBehavior::ErrCode(
            "unicode_input_requires_scrcpy",
            "adb shell input text only supports printable ASCII",
        ));
        let unicode_err = tracked_unicode
            .input(SurfaceInputRequest {
                tile: "P1".into(),
                token: "tok-1".into(),
                op: "text".into(),
                x: None,
                y: None,
                x2: None,
                y2: None,
                value: Some("150 手动风量调节阀".into()),
                scale: None,
                duration_ms: None,
            })
            .await
            .expect_err("unicode_input_requires_scrcpy should propagate error");
        assert_eq!(unicode_err.0, "unicode_input_requires_scrcpy");
        tracker_unicode.record_target_call(
            "phone_text",
            "phone:demo_phone_01",
            false,
            &Err(cua_targets::TargetError::UnsupportedUnicodeText(
                "adb shell input text requires scrcpy".into(),
            )),
        );
        assert!(
            !tracker_unicode.has_unknown_delivery(),
            "pre-dispatch unicode_input_requires_scrcpy must NOT set has_unknown_delivery"
        );
        for rec in tracker_unicode.records() {
            assert_eq!(rec.delivery, ActionDeliveryStatus::NotDelivered);
            assert_eq!(rec.retry, ActionRetrySafety::Safe);
        }
        // Subsequent successful action settles cleanly as Completed (never Blocked/delivery_uncertain).
        inner.set_behavior(MockInputBehavior::OkApplied);
        let _ = tracked_unicode
            .input(SurfaceInputRequest {
                tile: "P1".into(),
                token: "tok-1".into(),
                op: "text".into(),
                x: None,
                y: None,
                x2: None,
                y2: None,
                value: Some("hello 150".into()),
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("follow-up ASCII text succeeds");
        let receipt_after_unicode = make_execute_receipt(&tracker_unicode, 0);
        assert_eq!(receipt_after_unicode.status, OperatorStatus::Completed);
        assert!(receipt_after_unicode.blocker.is_none());
        assert_eq!(receipt_after_unicode.actions_executed, 1);

        // 4a-bis. Unconfirmed post-dispatch codes (`clipboard_ack_unconfirmed`, `release_unconfirmed`)
        //         MUST classify as DeliveryUncertain / Unsafe (never NotDelivered / Safe!).
        for unconfirmed_code in ["clipboard_ack_unconfirmed", "release_unconfirmed"] {
            let tracker_unc = Arc::new(OperatorActionDeliveryTracker::new());
            let tracked_unc = TrackedSurfaceToolController::new(
                Arc::clone(&inner) as Arc<dyn SurfaceToolController>,
                Some(Arc::clone(&tracker_unc)),
                false,
                Some("phone:demo_phone_01".into()),
            );
            inner.set_behavior(MockInputBehavior::ErrCode(
                unconfirmed_code,
                "post-dispatch delivery unconfirmed",
            ));
            let err = tracked_unc
                .input(SurfaceInputRequest {
                    tile: "P1".into(),
                    token: "tok-1".into(),
                    op: "text".into(),
                    x: None,
                    y: None,
                    x2: None,
                    y2: None,
                    value: Some("未确认".into()),
                    scale: None,
                    duration_ms: None,
                })
                .await
                .expect_err("unconfirmed error should propagate");
            assert_eq!(err.0, unconfirmed_code);
            assert!(
                tracker_unc.has_unknown_delivery(),
                "{unconfirmed_code} MUST set has_unknown_delivery"
            );
            assert_eq!(
                tracker_unc.records()[0].delivery,
                ActionDeliveryStatus::DeliveryUncertain
            );
            assert_eq!(tracker_unc.records()[0].retry, ActionRetrySafety::Unsafe);
        }
        inner.set_behavior(MockInputBehavior::OkApplied);

        // 4b. F2 mixed-screen target attribution: per-tile target ID from router map overrides
        //     `scope.target_label` (which is `targets.first()`, e.g. `local:desktop`).
        let tracker_mixed = Arc::new(OperatorActionDeliveryTracker::new());
        let mut tile_map = HashMap::new();
        tile_map.insert("D1".to_owned(), "display:primary".to_owned());
        tile_map.insert("P1".to_owned(), "phone:demo_phone_01".to_owned());
        tile_map.insert("R1".to_owned(), "pve:lab:101".to_owned());
        let tracked_mixed = TrackedSurfaceToolController::new(
            Arc::clone(&inner) as Arc<dyn SurfaceToolController>,
            Some(Arc::clone(&tracker_mixed)),
            false,
            Some("local:desktop".into()),
        )
        .with_tile_targets(tile_map);
        for tile in ["P1", "R1", "Z9"] {
            let _ = tracked_mixed
                .input(SurfaceInputRequest {
                    tile: tile.into(),
                    token: "tok-1".into(),
                    op: "tap".into(),
                    x: Some(500.0),
                    y: Some(500.0),
                    x2: None,
                    y2: None,
                    value: None,
                    scale: None,
                    duration_ms: None,
                })
                .await
                .expect("mixed tap");
        }
        let mixed_targets: Vec<String> = tracker_mixed
            .records()
            .into_iter()
            .map(|r| r.target)
            .collect();
        assert_eq!(
            mixed_targets,
            vec!["phone:demo_phone_01", "pve:lab:101", "tile:Z9"],
            "mixed-screen deliveries must record each tile's true target instead of targets.first()"
        );

        // 5. Timeout is classified NotDelivered; genuine uncertain delivery (`clipboard_ack_unconfirmed`)
        //    sets `has_unknown_delivery` and adds a warning without poisoning `Completed` to `Blocked`.
        inner.set_behavior(MockInputBehavior::ErrCode("timeout", "adb input timed out"));
        let timeout_out = exec
            .execute_tool(SkydiveToolCallRequest {
                call_id: "c-timeout".into(),
                name: "surface_input".into(),
                arguments: json!({ "tile": "P1", "token": "tok-1", "op": "tap", "x": 200, "y": 300 }),
                input_video_capture_ntp_ms: None,
            })
            .await;
        assert!(matches!(timeout_out, SkydiveToolExecOutcome::Failed { .. }));
        assert!(
            !tracker.has_unknown_delivery(),
            "timeout is deterministic NotDelivered and must not poison has_unknown_delivery"
        );
        assert_eq!(tracker.executed_count(), 2);
        assert_eq!(tracker.planned_count(), 3);

        inner.set_behavior(MockInputBehavior::ErrCode(
            "clipboard_ack_unconfirmed",
            "clipboard paste unconfirmed",
        ));
        let unacked_out = exec
            .execute_tool(SkydiveToolCallRequest {
                call_id: "c-unacked".into(),
                name: "surface_input".into(),
                arguments: json!({ "tile": "P1", "token": "tok-1", "op": "text", "value": "hi" }),
                input_video_capture_ntp_ms: None,
            })
            .await;
        assert!(matches!(unacked_out, SkydiveToolExecOutcome::Failed { .. }));
        assert!(tracker.has_unknown_delivery());
        let uncertain_receipt = make_execute_receipt(&tracker, 0);
        assert_eq!(
            uncertain_receipt.status,
            OperatorStatus::Completed,
            "historical uncertain delivery must warn rather than force Completed -> Blocked"
        );
        assert!(uncertain_receipt.completed);
        assert!(uncertain_receipt.blocker.is_none());
        assert!(uncertain_receipt.has_unknown_delivery);
        assert!(
            uncertain_receipt
                .warnings
                .iter()
                .any(|w| w.contains("delivery_uncertain")),
            "expected delivery_uncertain warning: {:?}",
            uncertain_receipt.warnings
        );

        // 6. Mid-flight dropped future -> RAII guard records DeliveryUncertain.
        let tracker_drop = Arc::new(OperatorActionDeliveryTracker::new());
        inner.set_behavior(MockInputBehavior::PendingForever);
        let tracked_drop = TrackedSurfaceToolController::new(
            Arc::clone(&inner) as Arc<dyn SurfaceToolController>,
            Some(Arc::clone(&tracker_drop)),
            false,
            Some("phone:demo_phone_01".into()),
        );
        let drop_res = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            tracked_drop.input(SurfaceInputRequest {
                tile: "P1".into(),
                token: "tok-1".into(),
                op: "swipe".into(),
                x: Some(500.0),
                y: Some(800.0),
                x2: Some(500.0),
                y2: Some(200.0),
                value: None,
                scale: None,
                duration_ms: Some(300),
            }),
        )
        .await;
        assert!(drop_res.is_err(), "future must be cancelled mid-flight");
        assert!(tracker_drop.has_unknown_delivery());
        assert_eq!(tracker_drop.executed_count(), 0);
        assert_eq!(tracker_drop.planned_count(), 1);
        assert_eq!(
            tracker_drop.records()[0].delivery,
            ActionDeliveryStatus::DeliveryUncertain
        );
    }

    #[tokio::test(start_paused = true)]
    async fn phone_evidence_timeout_default_custom_unlimited_and_cancel() {
        let task = tokio_util::sync::CancellationToken::new();
        for (setting, expected_ms) in [(None, 12_000), (Some("41"), 41), (Some("invalid"), 12_000)] {
            let shot = task.child_token();
            let started = tokio::time::Instant::now();
            let error = await_phone_evidence(
                std::future::pending(), &shot, phone_evidence_timeout_ms(setting),
            ).await.unwrap_err();
            assert_eq!(error, format!("native_capture_timeout_{expected_ms}ms"));
            assert_eq!(started.elapsed(), Duration::from_millis(expected_ms));
            assert!(shot.is_cancelled() && !task.is_cancelled());
        }
        let unlimited = phone_evidence_timeout_ms(Some("0"));
        let delayed = async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Some(vec![1, 2, 3])
        };
        assert_eq!(await_phone_evidence(delayed, &task.child_token(), unlimited).await.unwrap(), [1, 2, 3]);
        let shot = task.child_token();
        let (result, _) = tokio::join!(
            await_phone_evidence(std::future::pending(), &shot, unlimited),
            async { tokio::task::yield_now().await; task.cancel(); },
        );
        assert_eq!(result.unwrap_err(), "native_capture_cancelled");
    }

    #[tokio::test]
    async fn skydive_phone_evidence_screenshot_prefers_native_high_res_png_and_falls_back_to_tile_frame() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use cua_brain::skydive::{
            HitRole, SurfaceLayoutKind, SurfaceRotation, TileId,
        };
        use divekit_devices_android::adb::{AdbCommandOutput, AdbExecutor, AndroidAdbClient};
        use divekit_devices_android::error::AndroidError;
        use crate::surfaces::phone::AndroidPhoneSource;
        use crate::surfaces::{
            ControlSurface, RegisteredSurface, SurfaceRouterConfig, TileSource as _,
        };

        struct MockPhoneAdb {
            fail_screencap: AtomicBool,
            screencap_calls: AtomicUsize,
            tile_png: Vec<u8>,
            native_png: Vec<u8>,
        }

        impl AdbExecutor for MockPhoneAdb {
            fn run_adb<'a>(
                &'a self,
                args: &'a [String],
                _stdin_payload: Option<&'a [u8]>,
                _timeout: std::time::Duration,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> futures::future::BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
                let fail = self.fail_screencap.load(Ordering::SeqCst);
                let tile_png = self.tile_png.clone();
                let native_png = self.native_png.clone();
                let args_vec = args.to_vec();
                Box::pin(async move {
                    if args_vec.iter().any(|a| a == "devices") {
                        return Ok(AdbCommandOutput {
                            status_code: Some(0),
                            stdout: b"List of devices attached\ndemo_phone_01\tdevice product:demo model:DemoPhone\n".to_vec(),
                            stderr: String::new(),
                            stdout_exceeded_limit: false,
                        });
                    }
                    if args_vec.iter().any(|a| a == "wm") {
                        return Ok(AdbCommandOutput {
                            status_code: Some(0),
                            stdout: b"Physical size: 1080x2400\n".to_vec(),
                            stderr: String::new(),
                            stdout_exceeded_limit: false,
                        });
                    }
                    if args_vec.iter().any(|a| a == "screencap") {
                        if fail {
                            return Ok(AdbCommandOutput {
                                status_code: Some(1),
                                stdout: Vec::new(),
                                stderr: "screencap unavailable".to_owned(),
                                stdout_exceeded_limit: false,
                            });
                        }
                        let call_idx = self.screencap_calls.fetch_add(1, Ordering::SeqCst);
                        return Ok(AdbCommandOutput {
                            status_code: Some(0),
                            stdout: if call_idx == 0 { tile_png } else { native_png },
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

        // Build crisp 1080x2400 native PNG and downscaled 324x720 tile RGBA frame.
        let native_rgba = image::RgbaImage::from_pixel(1080, 2400, image::Rgba([20, 40, 80, 255]));
        let native_png = divekit_frame::encode_png_rgba(
            &native_rgba,
            divekit_contract::PngCompression::Fast,
            divekit_contract::PngFilter::Sub,
        )
        .expect("encode 1080x2400 native PNG");
        let stream_rgba = image::RgbaImage::from_pixel(324, 720, image::Rgba([120, 60, 30, 255]));
        let tile_png = divekit_frame::encode_png_rgba(
            &stream_rgba,
            divekit_contract::PngCompression::Fast,
            divekit_contract::PngFilter::Sub,
        )
        .expect("encode 324x720 tile PNG");

        let mock_adb = Arc::new(MockPhoneAdb {
            fail_screencap: AtomicBool::new(false),
            screencap_calls: AtomicUsize::new(0),
            tile_png,
            native_png,
        });
        let device_adapter = Arc::new(divekit_devices::AndroidDeviceAdapter::with_adb_client(
            AndroidAdbClient::with_executor(Arc::clone(&mock_adb) as Arc<dyn AdbExecutor>),
        ));
        let phone_source = Arc::new(
            AndroidPhoneSource::spawn_with_device_adapter(
                "phone:demo_phone_01",
                Some("DemoPhone".to_owned()),
                SurfaceRotation::Deg0,
                device_adapter,
                std::time::Duration::from_secs(60),
                false,
            )
            .expect("spawn AndroidPhoneSource"),
        );
        let rx = phone_source.latest();
        let surface: Arc<dyn ControlSurface> = phone_source;
        let slot = RegisteredSurface {
            tile_id: TileId::new("P1"),
            label: "DemoPhone".to_owned(),
            role: HitRole::Direct,
            rotation: SurfaceRotation::Deg0,
            stale_after: Some(std::time::Duration::from_secs(10)),
            custom_rect: None,
            z: 0,
            header_px: None,
            surface,
            rx,
        };
        let router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (1280, 720),
                layout: SurfaceLayoutKind::Single,
                main_tile: Some(TileId::new("P1")),
                split_ratio: None,
                border_px: 0,
                header_px: 0,
                layout_script: None,
            },
            vec![slot],
            None,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("create SurfaceRouter");
        assert_eq!(
            router.tile_target_map().get("P1").map(String::as_str),
            Some("phone:demo_phone_01")
        );

        // Wait for the real AndroidPhoneSource stream task to publish its 324x720 Live frame.
        let mut fallback_rgba = None;
        for _ in 0..40 {
            if let Some((_, _, false, Some(rgba))) = router.operator_tile_snapshot_with_image("P1")
            {
                fallback_rgba = Some(rgba);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let fallback_rgba = fallback_rgba.expect("AndroidPhoneSource must publish live 324x720 frame");
        assert_eq!(fallback_rgba.dimensions(), (324, 720));

        let dir = tempfile::tempdir().expect("tempdir");
        let cancel = tokio_util::sync::CancellationToken::new();

        // 1. Native screenshot succeeds -> writes full 1080x2400 PNG, NOT 324x720 stream frame.
        let task_hi = Uuid::new_v4();
        let (aid_hi, art_hi, warn_hi) = save_skydive_tile_screenshot(
            &router,
            "P1",
            "phone:demo_phone_01",
            Some(fallback_rgba.as_ref()),
            Some(1_700_000_000_000),
            dir.path(),
            task_hi,
            &cancel,
        )
        .await;
        assert!(
            aid_hi.as_deref().is_some_and(|id| id.starts_with("tile-P1-")),
            "expected unique tile-P1-<uuid> artifact id, got {aid_hi:?}"
        );
        assert!(warn_hi.is_none());
        let hi_path = art_hi.expect("high-res artifact").path;
        let hi_bytes = std::fs::read(&hi_path).expect("read saved high-res PNG");
        let hi_decoded = image::load_from_memory(&hi_bytes).expect("decode high-res PNG");
        assert_eq!(
            (hi_decoded.width(), hi_decoded.height()),
            (1080, 2400),
            "phone final evidence screenshot must preserve native 1080x2400 resolution"
        );

        // 2. Native screenshot fails -> falls back to 324x720 tile frame with R4-16 disclosure warning.
        mock_adb.fail_screencap.store(true, Ordering::SeqCst);
        let task_fb = Uuid::new_v4();
        let (aid_fb, art_fb, warn_fb) = save_skydive_tile_screenshot(
            &router,
            "P1",
            "phone:demo_phone_01",
            Some(fallback_rgba.as_ref()),
            Some(1_700_000_000_123),
            dir.path(),
            task_fb,
            &cancel,
        )
        .await;
        assert!(
            aid_fb.as_deref().is_some_and(|id| id.starts_with("tile-P1-")),
            "expected unique tile-P1-<uuid> artifact id, got {aid_fb:?}"
        );
        assert!(
            warn_fb.as_deref().is_some_and(|w| {
                w.contains("tile_stream_fallback") && w.contains("324x720") && w.contains("1700000000123")
            }),
            "R4-16 fallback must disclose degradation source, dims, and timestamp, got {warn_fb:?}"
        );
        let fb_path = art_fb.expect("fallback artifact").path;
        let fb_bytes = std::fs::read(&fb_path).expect("read saved fallback PNG");
        let fb_decoded = image::load_from_memory(&fb_bytes).expect("decode fallback PNG");
        assert_eq!(
            (fb_decoded.width(), fb_decoded.height()),
            (324, 720),
            "when native capture fails, must seamlessly fall back to tile frame"
        );

        router.shutdown().await;
    }

    #[tokio::test]
    async fn r4_13_same_length_cjk_tile_ids_produce_distinct_artifacts_and_pngs() {
        use cua_brain::skydive::{HitRole, SurfaceLayoutKind, SurfaceRotation, TileId};
        use crate::surfaces::plan::ScriptSourceConfig;
        use crate::surfaces::router::{RegisteredSurface, SurfaceRouter, SurfaceRouterConfig};
        use crate::surfaces::script::ScriptSource;
        use crate::surfaces::TileSource as _;

        let dir = tempfile::tempdir().expect("tempdir");
        let missing_bin = dir.path().join("nonexistent_tile_probe_bin");
        let dummy_src = Arc::new(
            ScriptSource::spawn(
                "甲机",
                "script:cjk_test",
                Some("甲机".to_owned()),
                SurfaceRotation::Deg0,
                ScriptSourceConfig {
                    capture_cmd: missing_bin.to_string_lossy().to_string(),
                    capture_args: Vec::new(),
                    action_cmd: None,
                    action_args: Vec::new(),
                    interval_ms: Some(60_000),
                    timeout_ms: Some(1_000),
                },
                Some(60_000),
                true,
            )
            .expect("spawn dummy tile"),
        );
        let rx = dummy_src.latest();
        let router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (1280, 720),
                layout: SurfaceLayoutKind::Single,
                main_tile: Some(TileId::new("甲机")),
                split_ratio: None,
                border_px: 2,
                header_px: 24,
                layout_script: None,
            },
            vec![RegisteredSurface {
                tile_id: TileId::new("甲机"),
                label: "甲机".to_owned(),
                role: HitRole::ReadOnly,
                rotation: SurfaceRotation::Deg0,
                stale_after: Some(std::time::Duration::from_secs(10)),
                custom_rect: None,
                z: 0,
                header_px: None,
                surface: Arc::clone(&dummy_src) as Arc<dyn crate::surfaces::ControlSurface>,
                rx,
            }],
            None,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("router with dummy tile");

        let task_id = Uuid::new_v4();
        let cancel = tokio_util::sync::CancellationToken::new();

        let red = image::RgbaImage::from_pixel(16, 16, image::Rgba([220, 20, 20, 255]));
        let blue = image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 40, 220, 255]));

        let (aid_a, art_a, _warn_a) = save_skydive_tile_screenshot(
            &router,
            "甲机",
            "remote:host-a",
            Some(&red),
            Some(1_700_000_001_000),
            dir.path(),
            task_id,
            &cancel,
        )
        .await;
        let (aid_b, art_b, _warn_b) = save_skydive_tile_screenshot(
            &router,
            "乙机",
            "remote:host-b",
            Some(&blue),
            Some(1_700_000_002_000),
            dir.path(),
            task_id,
            &cancel,
        )
        .await;

        let aid_a = aid_a.expect("artifact id for 甲机");
        let aid_b = aid_b.expect("artifact id for 乙机");
        assert_ne!(
            aid_a, aid_b,
            "same-length CJK tile IDs must never collide on artifact_id"
        );

        let path_a = art_a.expect("artifact a").path;
        let path_b = art_b.expect("artifact b").path;
        assert_ne!(
            path_a, path_b,
            "same-length CJK tile IDs must write distinct PNG paths"
        );

        let img_a = image::open(&path_a).expect("decode a").to_rgba8();
        let img_b = image::open(&path_b).expect("decode b").to_rgba8();
        assert_eq!(img_a.get_pixel(0, 0).0, [220, 20, 20, 255]);
        assert_eq!(img_b.get_pixel(0, 0).0, [20, 40, 220, 255]);

        router.shutdown().await;
    }

    #[test]
    fn w3b_r4_05_operator_session_uses_supervisor_remaining_milliseconds() {
        use crate::skydive_cli::{SkydiveConnectOptions, SkydiveRuntimeOptions};
        let mut runtime = SkydiveRuntimeOptions::from(SkydiveConnectOptions {
            endpoint: "http://localhost".into(),
            media_mode: None,
            model: "sky".into(),
            prompt: None,
            ipc_endpoint: PathBuf::new(),
            headless: true,
            state_db: None,
            primary_dot_lookup: false,
            record_trace: None,
            timeout_secs: Some(1),
            video: Default::default(),
        });
        assert_eq!(runtime.session_timeout(), Some(Duration::from_secs(1)));
        for (remaining, expected) in [(30_000, Some(30_000)), (26_999, Some(26_999)), (0, None)] {
            runtime.operator_timeout_ms = Some(remaining);
            assert_eq!(runtime.session_timeout(), expected.map(Duration::from_millis));
        }
    }

    #[tokio::test]
    async fn r4_08_resolve_contract_targets_pins_auto_without_clobbering_explicit_phone() {
        use divekit_devices::{
            ActionStep, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome, CapabilityState, ConnectionPhase,
            ConnectionState, ControlState, CoordinateMode, DeviceAdapter, DeviceError, DeviceKind, DeviceRuntime,
            FrameTransform, ObserveOptions, TargetGeometry, TargetOrigin, TargetPresence, TargetRecord, WriteFence,
            canonical_domains_for_target, now_unix_ms,
        };
        use kiki_dive_runtime::daemon::{
            EvidenceMode, OperatorEnginePreference, OperatorMode, OperatorSurfaceTile, OperatorSurfaces,
            OperatorTaskContract, SurfaceLayoutPreference, SurfaceTileMode,
        };
        use std::collections::BTreeMap;
        use std::future::Future;
        use std::pin::Pin;
        use tokio_util::sync::CancellationToken;

        type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

        struct TwoPhonesAdapter(Option<Arc<AtomicU64>>);
        impl DeviceAdapter for TwoPhonesAdapter {
            fn adapter_id(&self) -> &'static str {
                "android-phone"
            }

            fn owns_target(&self, target_key: &str) -> bool {
                target_key.starts_with("phone:") || target_key.starts_with("uu-device:")
            }

            fn discover_targets(
                &self,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
                Box::pin(async {
                    let mk = |serial: &str, ready: bool| TargetRecord {
                        key: format!("phone:{serial}"),
                        aliases: vec![serial.to_owned()],
                        kind: DeviceKind::AndroidPhone,
                        label: format!("Phone {serial}"),
                        origin: TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence: TargetPresence::Online,
                        connection: ConnectionState {
                            phase: if ready {
                                ConnectionPhase::Ready
                            } else {
                                ConnectionPhase::Detached
                            },
                            generation: 1,
                            live_ref: Some(serial.to_owned()),
                            transport: Some("usb".to_owned()),
                            reason: None,
                        },
                        caps: CapabilityState {
                            supported: vec!["observe".to_owned(), "act".to_owned()],
                            usable: vec!["observe".to_owned(), "act".to_owned()],
                            blocked_by: BTreeMap::new(),
                        },
                        last_verified_at_ms: Some(now_unix_ms()),
                        stale_since_ms: None,
                        geometry: None,
                        input_domains: canonical_domains_for_target(&format!("phone:{serial}")),
                        control: ControlState::default(),
                        revision: 1,
                    };
                    let address = "10.0.0.2:5555";
                    let generation = self.0.as_ref().map(|id| id.load(std::sync::atomic::Ordering::Acquire));
                    let mut tcp = mk(if generation == Some(5) { "DEMO_PHONE_02" } else { address }, true);
                    tcp.connection.live_ref = Some(address.into());
                    tcp.connection.transport = Some("tcp".into());
                    if let Some(generation) = generation {
                        tcp.connection.generation = generation;
                        return Ok(vec![tcp]);
                    }
                    // Alphabetically A < Z, but A is Disconnected while Z is Ready -> auto MUST pick Z!
                    let mut wireless = mk("Z_READY", true);
                    wireless.connection.live_ref = Some("192.168.1.50:5555".into());
                    wireless.connection.transport = Some("tcp".into());
                    let mut uu = mk("X", true);
                    uu.kind = DeviceKind::UuRemote;
                    uu.key = "uu-device:X".into();
                    uu.input_domains = canonical_domains_for_target(&uu.key);
                    Ok(vec![tcp, mk("A_FIRST", false), wireless, uu])
                })
            }

            fn connect(
                &self,
                target_key: &str,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
                let key = target_key.to_owned();
                Box::pin(async move {
                    Err(DeviceError::UnsupportedCapability {
                        capability: format!("connect:{key}"),
                    })
                })
            }

            fn disconnect(&self, _target_key: &str, _cancel: CancellationToken) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }

            fn observe(
                &self,
                target_key: &str,
                _options: &ObserveOptions,
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
                let key = target_key.to_owned();
                Box::pin(async move {
                    Err(DeviceError::UnsupportedCapability {
                        capability: format!("observe:{key}"),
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
                _steps: &[ActionStep],
                _cancel: CancellationToken,
            ) -> BoxFuture<'_, AdapterStepOutcome> {
                Box::pin(async {
                    AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: 0,
                        error_code: "unsupported".to_owned(),
                        error_message: "mock".to_owned(),
                    }
                })
            }

            fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }
        }

        let rt = DeviceRuntime::new_in_memory();
        rt.register_adapter(Arc::new(TwoPhonesAdapter(None)));
        rt.refresh_adapter("android-phone", CancellationToken::new())
            .await
            .expect("refresh mock adapter");

        let runner = FormBOperatorRunner::new().with_device_runtime(Arc::clone(&rt));
        let contract = OperatorTaskContract {
            schema_version: kiki_dive_runtime::daemon::OPERATOR_SCHEMA_VERSION,
            goal: "check both phones".into(),
            mode: OperatorMode::Execute,
            acceptance_criteria: Vec::new(),
            allowed_side_effects: Vec::new(),
            forbidden_actions: Vec::new(),
            target: None,
            surfaces: Some(OperatorSurfaces {
                layout: SurfaceLayoutPreference::Split,
                main: Some("P1".into()),
                tiles: vec![
                    OperatorSurfaceTile {
                        id: "P1".into(),
                        tile_ref: "phone:A_FIRST".into(),
                        mode: SurfaceTileMode::Direct,
                    },
                    OperatorSurfaceTile {
                        id: "P2".into(),
                        tile_ref: "phone:auto".into(),
                        mode: SurfaceTileMode::Direct,
                    },
                ],
            }),
            engine: OperatorEnginePreference::Auto,
            provider: None,
            model: None,
            reasoning_effort: None,
            context_mode: None,
            tools: None,
            skills: Vec::new(),
            budget: None,
            forbid_standalone_ego: false,
            caller_context: None,
            resume_from: None,
            evidence_mode: EvidenceMode::default(),
        };

        let resolved = runner
            .resolve_contract_targets(&contract, &AppConfig::default())
            .await
            .expect("resolve contract targets");
        let tiles = &resolved.contract.surfaces.as_ref().expect("surfaces").tiles;
        assert_eq!(tiles[0].tile_ref, "phone:A_FIRST");
        assert_eq!(
            tiles[1].tile_ref, "phone:Z_READY",
            "phone:auto must pin to Z_READY rather than colliding with alphabetically first phone:A_FIRST"
        );
        let plan = resolve_target_plan(&resolved.contract, &resolved.resources, OperatorEngine::Skydive)
            .expect("resolve target plan");
        assert_eq!(plan.targets[0].target, "phone:A_FIRST");
        assert_eq!(plan.targets[1].target, "phone:Z_READY");
        let mut single = contract.clone();
        single.surfaces = None;
        single.target = Some(Some("phone:192.168.1.50:5555".into()));
        let wireless = runner
            .resolve_contract_targets(&single, &AppConfig::default())
            .await
            .unwrap();
        assert_eq!(wireless.contract.target_str(), Some("phone:Z_READY"));
        assert_eq!(wireless.resources[0].key, OperatorResourceKey::Phone("Z_READY".into()));

        let device = DeviceRuntime::new_in_memory();
        let transport_id = Arc::new(AtomicU64::new(4));
        device.register_adapter(Arc::new(TwoPhonesAdapter(Some(transport_id.clone()))));
        let tcp_runner = FormBOperatorRunner::new().with_device_runtime(device);
        for generation in [4, 5] {
            transport_id.store(generation, std::sync::atomic::Ordering::Release);
            for target in ["phone:auto", "phone:10.0.0.2:5555"] {
                single.target = Some(Some(target.into()));
                let result = tcp_runner.resolve_contract_targets(&single, &AppConfig::default()).await;
                if generation == 4 {
                    assert_eq!(result.unwrap_err().code, "target_unavailable");
                } else {
                    let resolved = result.unwrap();
                    assert_eq!(resolved.contract.target_str(), Some("phone:DEMO_PHONE_02"));
                    assert_eq!(resolved.resources.len(), 1);
                    assert_eq!(resolved.resources[0].key, OperatorResourceKey::Phone("DEMO_PHONE_02".into()));
                }
            }
        }

        // RFB 3.8 handshake and one raw 8x6 frame (wave3a_assembly_contract.rs:320).
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"RFB 003.008\n").await.unwrap();
            let mut version = [0; 12];
            socket.read_exact(&mut version).await.unwrap();
            assert_eq!(&version, b"RFB 003.008\n");
            socket.write_all(&[1, 1]).await.unwrap();
            assert_eq!(socket.read_u8().await.unwrap(), 1);
            socket.write_u32(0).await.unwrap();
            socket.read_u8().await.unwrap();
            let mut init = vec![0, 8, 0, 6, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0];
            init.extend_from_slice(b"\0\0\0\x04work");
            socket.write_all(&init).await.unwrap();
            loop {
                match socket.read_u8().await.unwrap() {
                    0 => {
                        socket.read_exact(&mut [0; 19]).await.unwrap();
                    }
                    2 => {
                        socket.read_u8().await.unwrap();
                        let n = usize::from(socket.read_u16().await.unwrap());
                        socket.read_exact(&mut vec![0; 4 * n]).await.unwrap();
                    }
                    3 => {
                        socket.read_exact(&mut [0; 9]).await.unwrap();
                        let mut frame = vec![0, 0, 0, 1, 0, 0, 0, 0, 0, 8, 0, 6, 0, 0, 0, 0];
                        frame.extend_from_slice(&[16, 144, 192, 255].repeat(48));
                        socket.write_all(&frame).await.unwrap();
                        return socket;
                    }
                    other => panic!("unexpected RFB client message {other}"),
                }
            }
        });
        rt.register_adapter(Arc::new(divekit_devices::RfbPveDeviceAdapter::new(rt.store())));
        let connected = rt
            .lifecycle(
                divekit_devices::LifecycleRequest {
                    target: "vnc:work-alias".into(),
                    op: divekit_devices::LifecycleOp::Connect,
                    owner: "operator-test".into(),
                    call_id: "connect".into(),
                    scope: "default".into(),
                    address: Some(address.to_string()),
                    ssh_host: None,
                    credential_ref: None,
                    session_id: None,
                    wait_ms: Some(5000),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let _socket = tokio::time::timeout(Duration::from_secs(5), peer)
            .await
            .unwrap()
            .unwrap();
        let record = connected.record.unwrap();
        assert!(record.aliases.is_empty());
        assert_eq!(
            record.input_domains,
            vec![divekit_contract::PhysicalDomainKey::Remote(format!("vnc:{address}"))]
        );
        let mut remotes = contract;
        let tiles = &mut remotes.surfaces.as_mut().unwrap().tiles;
        tiles[0].tile_ref = "remote:X".into();
        tiles[1].tile_ref = "remote:vnc:work-alias".into();
        let resolved = runner
            .resolve_contract_targets(&remotes, &AppConfig::default())
            .await
            .unwrap();
        let plan = resolve_target_plan(&resolved.contract, &resolved.resources, OperatorEngine::Skydive).unwrap();
        assert_eq!(plan.targets[0].target, "remote:uu-device:X");
        assert_eq!(plan.targets[1].target, "remote:vnc:work-alias");
        assert_eq!(
            resolved.resources.into_iter().map(|r| r.key).collect::<Vec<_>>(),
            vec![
                OperatorResourceKey::Remote("uu-device:X".into()),
                OperatorResourceKey::Local,
                OperatorResourceKey::Remote(format!("vnc:{address}")),
            ]
        );
    }
}
