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
use cua_contract::{ImageFormat, MonitorInfo, ObservationMeta};
use deskdive::config::{AppConfig, SkydiveAccessMethod};
use deskdive::daemon::{
    ArtifactKind, BindingReport, ConfirmedBinding, ContextFidelity, DiscoverRequest,
    DiscoverResponse, EvidenceMode, OperatorArtifact, OperatorBlocker, OperatorEngine,
    OperatorMode, OperatorPreparedRun, OperatorReceipt, OperatorResourceKey, OperatorRunContext,
    OperatorRunner, OperatorStartError, OperatorStatus, OperatorSteerCommand, OperatorSteerError,
    OperatorSteerSink, OperatorSurfaces, OperatorTaskContract, OperatorTraceEventInput,
    ResourceReservation, SteerDelivery, SurfaceLayoutPreference, TargetBinding,
    normalize_resource_reservations,
};
use uuid::Uuid;
use deskdive::telemetry::JsonlLedger;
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
    settle_operator_receipt, settle_operator_receipt_with_wait_for,
};
use crate::redact::redact_text;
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
    contract_mode: OperatorMode,
) -> Result<(SurfacePlan, Vec<TargetBinding>), OperatorStartError> {
    let layout = match surfaces.layout {
        SurfaceLayoutPreference::Auto => SurfaceLayoutKind::Auto,
        SurfaceLayoutPreference::Single => SurfaceLayoutKind::Single,
        SurfaceLayoutPreference::Split => SurfaceLayoutKind::Split,
        SurfaceLayoutPreference::Grid => SurfaceLayoutKind::Grid,
        SurfaceLayoutPreference::Strip => SurfaceLayoutKind::Strip,
    };
    let mut tiles = Vec::with_capacity(surfaces.tiles.len());
    let mut bindings = Vec::with_capacity(surfaces.tiles.len());
    for tile in &surfaces.tiles {
        let lower_ref = tile.tile_ref.trim().to_ascii_lowercase();
        let mode_str = if contract_mode == OperatorMode::Observe || lower_ref.starts_with("camera:")
        {
            "observe".to_owned()
        } else {
            tile.mode.as_plan_str().to_owned()
        };
        bindings.push(TargetBinding {
            tile: Some(tile.id.clone()),
            target: tile.tile_ref.clone(),
        });
        tiles.push(SurfaceTileConfig {
            id: tile.id.clone(),
            source_ref: tile.tile_ref.clone(),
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
        let (plan, targets) = project_surface_plan(surfaces, contract.mode)?;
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
        let canonical_remote_id = cua_contract::canonicalize_target_key(raw_target);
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
) -> MountTargetScope {
    let mut allow_ego = false;
    let mut mcp_servers = BTreeSet::new();
    if let Some(tools) = &contract.tools {
        for raw in tools {
            let lower = raw.trim().to_ascii_lowercase();
            if lower == "ego" || lower == "ego_browser" || lower.starts_with("ego:") {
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
        target_label: Some(target_plan.single_target_label.clone()),
        action_delivery_tracker: Some(delivery_tracker),
        remote_bus_dir_override,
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

fn strip_prefix_ascii_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let bytes = input.as_bytes();
    let pbytes = prefix.as_bytes();
    if bytes.len() >= pbytes.len() && bytes[..pbytes.len()].eq_ignore_ascii_case(pbytes) {
        Some(&input[pbytes.len()..])
    } else {
        None
    }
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

fn save_rgba_tile_screenshot(
    rgba: &image::RgbaImage,
    run_dir: &Path,
    task_uuid: Uuid,
    tile_id: &str,
    target: &str,
) -> (Option<String>, Option<OperatorArtifact>, Option<String>) {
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
        let art_id = format!("tile-{safe_tile}");
        let art_path = art_dir.join(format!("{}-{art_id}.png", task_uuid.simple()));
        if let Ok(png_bytes) = deskdive::frame::encode_png_rgba(
            rgba,
            cua_contract::PngCompression::Fast,
            cua_contract::PngFilter::Sub,
        ) && std::fs::write(&art_path, &png_bytes).is_ok()
            && std::fs::metadata(&art_path).is_ok()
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
        .request(cua_contract::CoreIpcRequest::ListMonitors)
        .await
    {
        Ok(cua_contract::CoreIpcResponse::Monitors(topo)) => Ok(topo.monitors),
        Ok(cua_contract::CoreIpcResponse::Error {
            code: cua_contract::IpcErrorCode::InvalidRequest,
            ..
        }) => Ok(e1
            .observe_passive(cua_contract::CaptureRequest::default())
            .await?
            .monitors),
        Ok(cua_contract::CoreIpcResponse::Error { code, message }) => {
            Err(crate::e1_client::E1ClientError::Ipc { code, message })
        }
        Ok(other) => {
            tracing::debug!(
                ?other,
                "unexpected ListMonitors reply; falling back to observe_passive"
            );
            Ok(e1
                .observe_passive(cua_contract::CaptureRequest::default())
                .await?
                .monitors)
        }
        Err(err) => {
            tracing::debug!(
                %err,
                "ListMonitors IPC request failed; falling back to observe_passive"
            );
            Ok(e1
                .observe_passive(cua_contract::CaptureRequest::default())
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
    let req = cua_contract::ObserveViewRequest {
        include_accessibility: true,
        capture: cua_contract::CaptureRequest {
            monitor_id: pinned_monitor_id.clone(),
            ..cua_contract::CaptureRequest::default()
        },
        ..cua_contract::ObserveViewRequest::default()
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
                        Err(OperatorSteerError::new("steer_rejected", redact_text(&detail)))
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
                        Err(OperatorSteerError::new("steer_rejected", redact_text(&detail)))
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
    fn resolve_resources(
        &self,
        contract: &OperatorTaskContract,
        config: &AppConfig,
    ) -> BoxFuture<'static, Result<Vec<ResourceReservation>, OperatorStartError>> {
        let mut reservations = contract.static_resource_reservations();
        let has_phone_auto = reservations
            .iter()
            .any(|r| matches!(&r.key, OperatorResourceKey::Phone(s) if s.eq_ignore_ascii_case("auto")));
        if !has_phone_auto {
            return Box::pin(async move { Ok(reservations) });
        }
        let wireless = crate::capability_report::saved_wireless_phones(&config.targets);
        Box::pin(async move {
            let Some(adapter) = cua_targets::AndroidPhoneAdapter::discover() else {
                return Err(OperatorStartError::new(
                    "target_unavailable",
                    "adb is unavailable; cannot resolve phone:auto target",
                ));
            };
            let adapter = adapter.with_wireless_addresses(wireless);
            let devices = adapter
                .discover_devices(tokio_util::sync::CancellationToken::new())
                .await
                .map_err(|err| {
                    OperatorStartError::new(
                        "target_unavailable",
                        resolver::sanitize_discover_text(&format!(
                            "failed to enumerate connected phones for phone:auto: {err}"
                        )),
                    )
                })?;
            let Some(online) = devices.into_iter().find(|d| d.raw_state == "device") else {
                return Err(OperatorStartError::new(
                    "target_unavailable",
                    "no online Android device found to resolve phone:auto",
                ));
            };
            for r in &mut reservations {
                if matches!(&r.key, OperatorResourceKey::Phone(s) if s.eq_ignore_ascii_case("auto"))
                {
                    r.key = OperatorResourceKey::Phone(online.serial.clone());
                }
            }
            Ok(normalize_resource_reservations(reservations))
        })
    }

    fn discover(
        &self,
        config: AppConfig,
        config_path: PathBuf,
        ipc_endpoint: PathBuf,
        req: DiscoverRequest,
    ) -> BoxFuture<'static, Result<DiscoverResponse, OperatorStartError>> {
        let has_factory = self.skydive_transport_factory.is_some();
        Box::pin(async move {
            resolver::discover(config, config_path, ipc_endpoint, req, has_factory).await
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

        let contract_timeout = ctx.contract.budget.as_ref().and_then(|b| b.timeout_ms);
        let engine_timeout = match chosen_engine {
            OperatorEngine::Byok => None,
            OperatorEngine::Skydive => (ctx.config.skydive.timeout_secs > 0)
                .then_some(ctx.config.skydive.timeout_secs.saturating_mul(1_000)),
        };
        let effective_timeout_ms = ctx
            .config
            .control
            .effective_operator_timeout_ms(contract_timeout, engine_timeout);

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
        let mount_scope = build_mount_target_scope(
            &ctx.contract,
            &target_plan,
            chosen_engine,
            Arc::clone(&delivery_tracker),
            self.remote_bus_dir_override.clone(),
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
                    effective_timeout_ms: Some(effective_timeout_ms),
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
                    effective_timeout_ms: Some(effective_timeout_ms),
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
    skill_set: Option<cua_brain::zenpi_bridge::zenpi::skills::SkillSet>,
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
                                detail: redact_text(&format!(
                                    "could not query host displays for '{selector}': {err}"
                                )),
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
                            detail: redact_text(&format!("failed to open telemetry ledger: {err}")),
                            next_step: "Check writable KIKIDIVE_HOME permissions and retry.".into(),
                            screenshot_path: None,
                        },
                    )),
                });
            }
        };

        let mut binding_report = binding_report;
        if ctx.resume_journal.is_some() {
            binding_report.context_fidelity = ContextFidelity::Full;
        } else if ctx.handoff_summary.is_some() {
            binding_report.context_fidelity = ContextFidelity::Summary;
        }

        let (resume_session_path, resume_session_id, atomic_model_switch) =
            if let Some(ref rj) = ctx.resume_journal {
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
        let hooks = ChatSessionHooks {
            session_id: ctx.session_id,
            resume_session_path,
            resume_session_id,
            clear_pending_input_queue_on_resume: ctx.resume_journal.is_some(),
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
            handoff_summary: ctx.handoff_summary,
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
                                detail: redact_text(&format!(
                                    "could not query host displays for '{selector}': {err}"
                                )),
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
                            detail: redact_text(&err.to_string()),
                            next_step: "Check SkyDive runtime configuration and retry.".into(),
                            screenshot_path: None,
                        },
                    )),
                });
            }
        };

        // Honor contract mode & local desktop decoupling strictly.
        if ctx.contract.mode == OperatorMode::Observe {
            runtime.desktop_input_enabled = false;
            runtime.enable_builtin_display_tools = false;
            runtime.enable_builtin_focus_tools = false;
        }
        if !target_plan.includes_local_desktop {
            runtime.desktop_input_enabled = false;
            runtime.enable_builtin_display_tools = false;
            runtime.enable_builtin_focus_tools = false;
        }
        runtime.tool_delivery_port = Some(Arc::clone(&delivery_port) as Arc<dyn DeliveryPort>);
        runtime.tool_task_id = task_uuid.to_string();
        runtime.user_text_rx = Some(Arc::new(tokio::sync::Mutex::new(Some(user_text_rx))));
        runtime.cancel_token = Some(ctx.cancel.clone());
        runtime.operator_guard = Some(operator_guard);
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
        let make_skydive_hook = move |is_final: bool| -> crate::operator::delivery::HostObserveHook {
            let ipc = ipc_for_obs.clone();
            let targets = targets_for_obs.clone();
            let includes_local = includes_local_for_obs;
            let router_ref = Arc::clone(&router_for_obs);
            let run_dir_obs = run_dir_for_obs.clone();
            let artifacts_obs = Arc::clone(&artifacts_for_obs);
            let warnings_obs = Arc::clone(&warnings_for_obs);
            Arc::new(move |tile_opt: Option<String>| {
                let ipc = ipc.clone();
                let targets = targets.clone();
                let router_ref = Arc::clone(&router_ref);
                let run_dir_obs = run_dir_obs.clone();
                let artifacts_obs = Arc::clone(&artifacts_obs);
                let warnings_obs = Arc::clone(&warnings_obs);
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
                            && let Some((obs_id, _numeric_id, is_placeholder, rgba_opt)) =
                                router.operator_tile_snapshot_with_image(&tile_id)
                        {
                            let mut artifact_id = None;
                            if is_final
                                && save_screenshots
                                && !is_placeholder
                                && let Some(ref rgba) = rgba_opt
                            {
                                let (aid, art, warn) = save_rgba_tile_screenshot(
                                    rgba,
                                    &run_dir_obs,
                                    task_uuid,
                                    &tile_id,
                                    &target_str,
                                );
                                artifact_id = aid;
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
                            return Some(HostObservationSample {
                                observation_id: obs_id,
                                at_ms: wall_clock_ms(),
                                target: target_str,
                                tile: Some(tile_id),
                                derived_from_source: false,
                                is_placeholder,
                                active_window: None,
                                accessibility: None,
                                bound_monitor_id: None,
                                observed_monitor_id: None,
                                active_window_on_bound_monitor: None,
                                ax_text_cap_chars: None,
                                artifact_id,
                                windows: None,
                                ax_complete: false,
                                observed_text: None,
                            });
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
        let elapsed_ms = wall_clock_ms().saturating_sub(started_ms);
        let cancel_reason = *ctx
            .cancel_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
                && let Some((obs_id, _numeric_id, is_placeholder, rgba_opt)) =
                    router.operator_tile_snapshot_with_image(tile_id)
            {
                let mut artifact_id = None;
                if save_screenshots
                    && !is_placeholder
                    && let Some(ref rgba) = rgba_opt
                {
                    let (aid, art, warn) = save_rgba_tile_screenshot(
                        rgba,
                        &run_dir,
                        task_uuid,
                        tile_id,
                        &binding.target,
                    );
                    artifact_id = aid;
                    if let Some(a) = art {
                        final_artifacts.push(a);
                    }
                    if let Some(w) = warn {
                        final_warnings.push(w);
                    }
                }
                final_samples.push(HostObservationSample {
                    observation_id: obs_id,
                    at_ms: wall_clock_ms(),
                    target: binding.target.clone(),
                    tile: Some(tile_id.clone()),
                    derived_from_source: false,
                    is_placeholder,
                    active_window: None,
                    accessibility: None,
                    bound_monitor_id: None,
                    observed_monitor_id: None,
                    active_window_on_bound_monitor: None,
                    ax_text_cap_chars: None,
                    artifact_id,
                    windows: None,
                    ax_complete: false,
                    observed_text: None,
                });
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
                            && let Some((obs_id, _numeric_id, is_placeholder, _rgba_opt)) =
                                router.operator_tile_snapshot_with_image(tile_id)
                        {
                            return Some(HostObservationSample {
                                observation_id: obs_id,
                                at_ms: wall_clock_ms(),
                                target: b.target.clone(),
                                tile: Some(tile_id.clone()),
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
                            });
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
        match connect_res {
            Ok(summary) => {
                let actions_executed =
                    (summary.commands_succeeded as u64).max(delivery_tracker.executed_count());
                let actions_planned = ((summary.commands_succeeded
                    + summary.commands_failed
                    + summary.commands_skipped) as u64)
                    .max(delivery_tracker.planned_count());
                let cleanup_confirmed = summary.stop_cleanup_confirmed.unwrap_or(true);
                let mut warnings = summary.notices;
                warnings.extend(final_warnings);
                let mut final_binding = binding_report;
                final_binding.confirmed = Some(ConfirmedBinding {
                    model: Some(final_binding.resolved.model.clone()),
                    reasoning_effort: Some(summary.reasoning_effort.clone()),
                    session_id: Some(summary.session_id.clone()),
                });
                settle_operator_receipt_with_wait_for(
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
                        binding: Some(final_binding),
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
                )
            }
            Err(err) => {
                let err_code = err
                    .downcast_ref::<crate::error::CodedError>()
                    .map(|c| c.code)
                    .unwrap_or("transport_error");
                let cleanup_confirmed = err_code != "e1_stop_unconfirmed"
                    && err_code != "e1_lease_release_failed";
                let blocker_code = match err_code {
                    "skydive_tool_unavailable" => "engine_error",
                    "e1_stop_unconfirmed" | "e1_lease_release_failed" => "cleanup_unconfirmed",
                    _ => "transport_error",
                };
                settle_operator_receipt(SettlementInput {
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
                    accepted_report,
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
                    host_blocker: if cancel_reason.is_some() {
                        None
                    } else {
                        Some((
                            OperatorStatus::Failed,
                            OperatorBlocker {
                                code: blocker_code.into(),
                                detail: redact_text(&err.to_string()),
                                next_step: "Inspect SkyDive session status and retry.".into(),
                                screenshot_path: None,
                            },
                        ))
                    },
                })
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_contract::{
        AxNodeSummary, AxStatus, AxSummary, ExecutionEpoch, Rect, ViewGeometry,
    };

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
}
