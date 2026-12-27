//! Thin [`DeviceAdapter`] mounting `cua-devices-remote::uu` (NetEase UU Remote / GameViewer
//! + `uuyc-cli` + Win32 window capture/input) onto [`crate::DeviceRuntime`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use cua_contract::{ExecutionMode, Rect, canonical_domains_for_target, strip_prefix_ascii_ci};
use cua_devices_remote::error::RemoteDriverError;
use cua_devices_remote::uu::{
    BlackBarOptions, CoordinateMode as UuCoordinateMode, FrameGeometry, InputMode,
    LiveUuTopologyProvider, StageCoordinateMapper, SystemUuWindowOps, SystemUuycCliExecutor,
    UuBindingEngine, UuConnectOutcome, UuInputStep, UuTopologyProvider, UuWindowOps,
    UuWindowState, WindowInstanceId, capture_uu_window, desktop_key_name_to_supported_win32_vk,
    discover_uuyc_cli, execute_input_batch, list_devices, rescue_window_with_ops,
};
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    AdapterConnectContext, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome,
    DeviceAdapter, WriteFence,
};
use crate::adapters::{build_target_geometry_full, encode_rgba_for_observe};
use crate::model::{
    ActionStep, CapabilityState, ConnectionPhase, ConnectionState, ControlState, CoordinateMode,
    DeviceError, DeviceKind, FrameTransform, LocalWindowEntry, ObserveOptions, TargetGeometry,
    TargetOrigin, TargetPresence, TargetRecord, now_unix_ms,
};
use crate::stream::MediaKind;

/// Configurable runtime timeouts and rescue geometry for [`UuRemoteDeviceAdapter`].
#[derive(Clone, Debug)]
pub struct UuAdapterConfig {
    /// Timeout for `uuyc-cli` subcommands (`list`, `connect`, `disconnect`).
    pub cli_timeout: Duration,
    /// Target work-area bounds used by `window_action("rescue" | "restore")`.
    pub rescue_target_bounds: Rect,
}

impl Default for UuAdapterConfig {
    fn default() -> Self {
        Self {
            cli_timeout: Duration::from_secs(12),
            rescue_target_bounds: Rect {
                x: 80,
                y: 80,
                width: 1280,
                height: 800,
            },
        }
    }
}

fn encode_execution_mode(mode: ExecutionMode) -> u8 {
    match mode {
        ExecutionMode::Standard => 0,
        ExecutionMode::StepConfirm => 1,
        ExecutionMode::Guide => 2,
        ExecutionMode::DryRun => 3,
    }
}

fn decode_execution_mode(raw: u8) -> ExecutionMode {
    match raw {
        1 => ExecutionMode::StepConfirm,
        2 => ExecutionMode::Guide,
        3 => ExecutionMode::DryRun,
        _ => ExecutionMode::Standard,
    }
}

struct DynTopology(Arc<dyn UuTopologyProvider>);

impl UuTopologyProvider for DynTopology {
    fn snapshot(&self) -> Result<cua_devices_remote::uu::UuTopologySnapshot, RemoteDriverError> {
        self.0.snapshot()
    }
}

/// Thin UU Remote device adapter delegating all CLI discovery, binding proof,
/// non-activating window capture, black-bar trimming, coordinate mapping, and
/// input preflight to `cua-devices-remote::uu`.
pub struct UuRemoteDeviceAdapter {
    binding_engine: Arc<UuBindingEngine>,
    window_ops: Arc<dyn UuWindowOps>,
    topology: Arc<dyn UuTopologyProvider>,
    execution_mode: AtomicU8,
    config: UuAdapterConfig,
    explicit_cli_path: Option<PathBuf>,
    explicit_exe_path: Option<PathBuf>,
    black_bar_opts: BlackBarOptions,
    obs_seq: AtomicU64,
}

impl Default for UuRemoteDeviceAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl UuRemoteDeviceAdapter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            binding_engine: Arc::new(UuBindingEngine::new()),
            window_ops: Arc::new(SystemUuWindowOps::default()),
            topology: Arc::new(LiveUuTopologyProvider),
            execution_mode: AtomicU8::new(encode_execution_mode(ExecutionMode::Standard)),
            config: UuAdapterConfig::default(),
            explicit_cli_path: None,
            explicit_exe_path: None,
            black_bar_opts: BlackBarOptions::default(),
            obs_seq: AtomicU64::new(0),
        }
    }

    /// Construct a UU Remote adapter sharing the host daemon's `DesktopBackend` and
    /// `ExecutionMode` (S05 + F07: zero duplicate desktop backend, respects DryRun/Guide/StepConfirm).
    #[cfg(feature = "desktop")]
    #[must_use]
    pub fn with_desktop_backend(
        desktop: Arc<dyn deskdive::desktop::DesktopBackend>,
        mode: ExecutionMode,
    ) -> Self {
        Self {
            window_ops: Arc::new(SystemUuWindowOps::with_desktop_backend(desktop)),
            execution_mode: AtomicU8::new(encode_execution_mode(mode)),
            ..Self::new()
        }
    }

    /// Construct a UU Remote adapter with injectable [`UuWindowOps`] and [`UuTopologyProvider`]
    /// (used in deterministic tests to verify coordinate math, execution mode, and key chords
    /// without touching the live host desktop).
    #[must_use]
    pub fn with_ops_and_topology(
        window_ops: Arc<dyn UuWindowOps>,
        topology: Arc<dyn UuTopologyProvider>,
        mode: ExecutionMode,
    ) -> Self {
        Self {
            window_ops,
            topology,
            execution_mode: AtomicU8::new(encode_execution_mode(mode)),
            ..Self::new()
        }
    }

    #[must_use]
    pub fn with_config(mut self, config: UuAdapterConfig) -> Self {
        self.config = config;
        self
    }

    #[must_use]
    pub fn with_paths(
        mut self,
        cli_path: Option<PathBuf>,
        exe_path: Option<PathBuf>,
    ) -> Self {
        self.explicit_cli_path = cli_path;
        self.explicit_exe_path = exe_path;
        self
    }

    #[must_use]
    pub fn binding_engine(&self) -> Arc<UuBindingEngine> {
        Arc::clone(&self.binding_engine)
    }

    #[must_use]
    pub fn execution_mode(&self) -> ExecutionMode {
        decode_execution_mode(self.execution_mode.load(Ordering::Acquire))
    }

    fn execution_mode_block_reason(&self) -> &'static str {
        match self.execution_mode() {
            ExecutionMode::DryRun => "dry_run_mode",
            ExecutionMode::Guide => "guide_mode",
            ExecutionMode::StepConfirm => "step_confirm_requires_approval",
            ExecutionMode::Standard => "execution_mode_readonly",
        }
    }

    fn apply_write_policy(
        &self,
        usable: &mut Vec<String>,
        blocked: &mut BTreeMap<String, String>,
    ) {
        if !self.is_write_allowed() && usable.iter().any(|c| c == "act") {
            usable.retain(|c| c != "act");
            blocked.insert(
                "act".to_owned(),
                self.execution_mode_block_reason().to_owned(),
            );
        }
    }

    fn resolve_cli_path(&self) -> Option<PathBuf> {
        discover_uuyc_cli(
            self.explicit_cli_path.as_deref(),
            self.explicit_exe_path.as_deref(),
        )
        .path
    }

    fn resolve_exe_path(&self) -> Option<PathBuf> {
        if let Some(ref exe) = self.explicit_exe_path
            && exe.is_file()
        {
            return Some(exe.clone());
        }
        let cli = self.resolve_cli_path()?;
        // Official installer places `uuyc-cli.exe` in `<install_root>/bin/` while
        // the desktop client executable lives in `<install_root>/` (or alongside CLI).
        let mut search_dirs = Vec::new();
        if let Some(parent) = cli.parent() {
            search_dirs.push(parent);
            if let Some(grandparent) = parent.parent() {
                search_dirs.push(grandparent);
            }
        }
        for dir in search_dirs {
            for candidate in ["GameViewer.exe", "UU.exe", "NetEaseGameViewer.exe"] {
                let path = dir.join(candidate);
                if path.is_file() {
                    return Some(path);
                }
            }
        }
        None
    }

    fn extract_device_id(target_key: &str) -> Option<String> {
        if let Some(id) = strip_prefix_ascii_ci(target_key, "uu-device:")
            .or_else(|| strip_prefix_ascii_ci(target_key, "uu:device:"))
            .or_else(|| strip_prefix_ascii_ci(target_key, "uuyc:"))
        {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        None
    }

    fn extract_hwnd(target_key: &str) -> Option<isize> {
        let rest = strip_prefix_ascii_ci(target_key, "uu:")?;
        if rest.contains(':') {
            return None;
        }
        rest.trim().parse::<isize>().ok().filter(|&h| h != 0)
    }

    fn resolve_bound_window(&self, target_key: &str) -> Option<(WindowInstanceId, isize)> {
        if let Some(device_id) = Self::extract_device_id(target_key)
            && let Some(bound) = self.binding_engine.binding(&device_id)
        {
            return Some((bound.instance, bound.stage_hwnd));
        }
        if let Some(hwnd) = Self::extract_hwnd(target_key) {
            if let Some(bound) = self
                .binding_engine
                .active_bindings()
                .into_iter()
                .find(|b| b.instance.hwnd == hwnd || b.stage_hwnd == hwnd)
            {
                return Some((bound.instance, bound.stage_hwnd));
            }
            if let Ok(topo) = self.topology.snapshot()
                && let Some(sess) = topo.sessions.into_iter().find(|s| s.instance.hwnd == hwnd)
            {
                return Some((sess.instance, sess.stage_hwnd));
            }
        }
        None
    }

    fn map_remote_error(err: RemoteDriverError) -> DeviceError {
        match err {
            RemoteDriverError::Cancelled { operation } => DeviceError::Cancelled {
                reason: operation,
            },
            RemoteDriverError::Unsupported(msg) => DeviceError::UnsupportedCapability {
                capability: msg,
            },
            RemoteDriverError::InvalidArguments(msg) => DeviceError::InvalidRequest { message: msg },
            other => DeviceError::AdapterFailure {
                message: other.to_string(),
            },
        }
    }

    /// Convert a caller coordinate (with optional ROI/scale [`FrameTransform`]) into
    /// content-relative target pixels `(cx, cy)` suitable for donor
    /// [`StageCoordinateMapper`] (`UuCoordinateMode::TargetPixels`).
    ///
    /// S05: Eliminates double `content_rect` offset. Full-frame `ImagePixels` coordinates
    /// map to frame-space pixels (undoing ROI/downscale if any) and subtract `content_rect`
    /// once so `StageCoordinateMapper::to_screen` produces `origin + frame_px` exactly.
    fn map_point_to_uu_content_px(
        x: f64,
        y: f64,
        mode: CoordinateMode,
        geometry: &TargetGeometry,
        frame_transform: Option<&FrameTransform>,
    ) -> (i32, i32) {
        let content = if geometry.content_rect.width > 0 && geometry.content_rect.height > 0 {
            geometry.content_rect
        } else {
            Rect {
                x: 0,
                y: 0,
                width: geometry.source_px.0.max(1),
                height: geometry.source_px.1.max(1),
            }
        };
        let (src_w, src_h) = (
            f64::from(geometry.source_px.0.max(1)),
            f64::from(geometry.source_px.1.max(1)),
        );

        match mode {
            // Content-relative pixels: pass directly through to StageCoordinateMapper.
            CoordinateMode::TargetPixels => (x.round() as i32, y.round() as i32),
            CoordinateMode::Normalized1000 => {
                let nx = x.clamp(0.0, 1000.0) / 1000.0;
                let ny = y.clamp(0.0, 1000.0) / 1000.0;
                if let Some(crop) = frame_transform.and_then(|ft| ft.crop_bounds) {
                    let fx = f64::from(crop.x) + nx * f64::from(crop.width.saturating_sub(1));
                    let fy = f64::from(crop.y) + ny * f64::from(crop.height.saturating_sub(1));
                    (
                        (fx - f64::from(content.x)).round() as i32,
                        (fy - f64::from(content.y)).round() as i32,
                    )
                } else {
                    (
                        (nx * f64::from(content.width.saturating_sub(1))).round() as i32,
                        (ny * f64::from(content.height.saturating_sub(1))).round() as i32,
                    )
                }
            }
            CoordinateMode::Normalized01 => {
                let nx = x.clamp(0.0, 1.0);
                let ny = y.clamp(0.0, 1.0);
                if let Some(crop) = frame_transform.and_then(|ft| ft.crop_bounds) {
                    let fx = f64::from(crop.x) + nx * f64::from(crop.width.saturating_sub(1));
                    let fy = f64::from(crop.y) + ny * f64::from(crop.height.saturating_sub(1));
                    (
                        (fx - f64::from(content.x)).round() as i32,
                        (fy - f64::from(content.y)).round() as i32,
                    )
                } else {
                    (
                        (nx * f64::from(content.width.saturating_sub(1))).round() as i32,
                        (ny * f64::from(content.height.saturating_sub(1))).round() as i32,
                    )
                }
            }
            CoordinateMode::ImagePixels => {
                let (fx, fy) = if let Some(ft) = frame_transform {
                    let (base_x, base_y, span_w, span_h) = if let Some(crop) = ft.crop_bounds {
                        (
                            f64::from(crop.x),
                            f64::from(crop.y),
                            f64::from(crop.width.max(1)),
                            f64::from(crop.height.max(1)),
                        )
                    } else {
                        (0.0, 0.0, src_w, src_h)
                    };
                    let scale_x = span_w / f64::from(ft.delivered_px.0.max(1));
                    let scale_y = span_h / f64::from(ft.delivered_px.1.max(1));
                    (base_x + x * scale_x, base_y + y * scale_y)
                } else {
                    (x, y)
                };
                (
                    (fx - f64::from(content.x)).round() as i32,
                    (fy - f64::from(content.y)).round() as i32,
                )
            }
        }
    }

    /// Single-source Win32 VK validation backed directly by
    /// `cua_devices_remote::uu::desktop_key_name_to_supported_win32_vk` (F08).
    fn key_name_to_vk(key: &str) -> Result<u16, String> {
        desktop_key_name_to_supported_win32_vk(key).map_err(|err| err.to_string())
    }
}

impl DeviceAdapter for UuRemoteDeviceAdapter {
    fn adapter_id(&self) -> &'static str {
        "uu-remote"
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &["remote.uu.v1"]
    }

    fn owns_target(&self, target_key: &str) -> bool {
        strip_prefix_ascii_ci(target_key, "uu:").is_some()
            || strip_prefix_ascii_ci(target_key, "uu-device:").is_some()
            || strip_prefix_ascii_ci(target_key, "uuyc:").is_some()
    }

    fn supported_codecs(&self) -> &'static [MediaKind] {
        &[MediaKind::Jpeg, MediaKind::Png, MediaKind::RgbaRaw]
    }

    fn has_active_session(&self, target_key: &str) -> bool {
        self.resolve_bound_window(target_key).is_some()
    }

    fn set_execution_mode(&self, mode: ExecutionMode) {
        self.execution_mode
            .store(encode_execution_mode(mode), Ordering::Release);
    }

    fn is_write_allowed(&self) -> bool {
        matches!(self.execution_mode(), ExecutionMode::Standard)
    }

    fn discover_targets(
        &self,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
        Box::pin(async move {
            let mut records = Vec::new();
            let topo = self.topology.snapshot().ok();
            if let Some(ref snapshot) = topo {
                let _ = self.binding_engine.verify_or_expire_bindings(snapshot);
            }
            let active_bindings = self.binding_engine.active_bindings();

            if let Some(cli_path) = self.resolve_cli_path()
                && let Ok(devices) = list_devices(&cli_path, self.config.cli_timeout, cancel).await
            {
                for dev in devices {
                    let key = format!("uu-device:{}", dev.device_id);
                    let bound = active_bindings
                        .iter()
                        .find(|b| b.device_id == dev.device_id);
                    let (presence, phase, live_ref, mut usable, mut blocked_by) =
                        if let Some(b) = bound {
                            (
                                TargetPresence::Online,
                                ConnectionPhase::Ready,
                                Some(format!("hwnd:{}", b.instance.hwnd)),
                                vec![
                                    "observe".to_owned(),
                                    "act".to_owned(),
                                    "stream".to_owned(),
                                    "windows".to_owned(),
                                ],
                                BTreeMap::new(),
                            )
                        } else {
                            let mut blocked = BTreeMap::new();
                            let reason = if dev.online {
                                "paired_offline_not_bound"
                            } else {
                                "remote_device_offline"
                            };
                            blocked.insert("act".to_owned(), reason.to_owned());
                            blocked.insert("observe".to_owned(), reason.to_owned());
                            (
                                if dev.online {
                                    TargetPresence::Configured
                                } else {
                                    TargetPresence::Offline
                                },
                                ConnectionPhase::Detached,
                                None,
                                vec!["connect".to_owned(), "open_client".to_owned()],
                                blocked,
                            )
                        };
                    self.apply_write_policy(&mut usable, &mut blocked_by);
                    records.push(TargetRecord {
                        key: key.clone(),
                        aliases: vec![dev.device_id.clone()],
                        kind: DeviceKind::UuRemote,
                        label: if dev.name.trim().is_empty() {
                            key.clone()
                        } else {
                            dev.name
                        },
                        origin: TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence,
                        connection: ConnectionState {
                            phase,
                            generation: u64::from(phase == ConnectionPhase::Ready),
                            live_ref,
                            transport: Some("uu-win32".to_owned()),
                            reason: None,
                        },
                        caps: CapabilityState {
                            supported: vec![
                                "connect".to_owned(),
                                "open_client".to_owned(),
                                "bind".to_owned(),
                                "observe".to_owned(),
                                "act".to_owned(),
                                "stream".to_owned(),
                                "windows".to_owned(),
                            ],
                            usable,
                            blocked_by,
                        },
                        last_verified_at_ms: Some(now_unix_ms()),
                        stale_since_ms: None,
                        geometry: None,
                        input_domains: canonical_domains_for_target(&key),
                        control: ControlState::default(),
                        revision: 0,
                    });
                }
            }

            // Surface already-open live GameViewer session windows not covered by a bound device_id.
            if let Some(snapshot) = topo {
                for sess in snapshot.sessions {
                    let already_bound = active_bindings
                        .iter()
                        .any(|b| b.instance == sess.instance);
                    if already_bound {
                        continue;
                    }
                    let key = format!("uu:{}", sess.instance.hwnd);
                    let bounds = sess.canvas_bounds;
                    let dpi = if sess.dpi > 0 { sess.dpi as f32 } else { 96.0 };
                    let geom = (bounds.width > 0 && bounds.height > 0).then(|| {
                        build_target_geometry_full(
                            bounds.width,
                            bounds.height,
                            (bounds.width, bounds.height),
                            (bounds.x, bounds.y),
                            None,
                            0,
                            dpi,
                            None,
                            1,
                        )
                    });
                    let mut usable = vec![
                        "observe".to_owned(),
                        "act".to_owned(),
                        "stream".to_owned(),
                        "windows".to_owned(),
                    ];
                    let mut blocked_by = BTreeMap::new();
                    self.apply_write_policy(&mut usable, &mut blocked_by);
                    records.push(TargetRecord {
                        key: key.clone(),
                        aliases: Vec::new(),
                        kind: DeviceKind::UuRemote,
                        label: if sess.label.trim().is_empty() {
                            key.clone()
                        } else {
                            sess.label
                        },
                        origin: TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence: TargetPresence::Online,
                        connection: ConnectionState {
                            phase: ConnectionPhase::Ready,
                            generation: 1,
                            live_ref: Some(format!("hwnd:{}", sess.instance.hwnd)),
                            transport: Some("uu-win32".to_owned()),
                            reason: None,
                        },
                        caps: CapabilityState {
                            supported: vec![
                                "observe".to_owned(),
                                "act".to_owned(),
                                "stream".to_owned(),
                                "windows".to_owned(),
                            ],
                            usable,
                            blocked_by,
                        },
                        last_verified_at_ms: Some(now_unix_ms()),
                        stale_since_ms: None,
                        geometry: geom,
                        input_domains: canonical_domains_for_target(&key),
                        control: ControlState::default(),
                        revision: 0,
                    });
                }
            }

            Ok(records)
        })
    }

    fn connect(
        &self,
        target_key: &str,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
        self.connect_with_context(target_key, AdapterConnectContext::default(), cancel)
    }

    fn connect_with_context(
        &self,
        target_key: &str,
        _ctx: AdapterConnectContext,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
        let key = target_key.to_owned();
        Box::pin(async move {
            let mut usable_caps = vec![
                "observe".to_owned(),
                "act".to_owned(),
                "stream".to_owned(),
                "windows".to_owned(),
            ];
            let mut blocked_by = BTreeMap::new();
            self.apply_write_policy(&mut usable_caps, &mut blocked_by);

            if let Some(hwnd) = Self::extract_hwnd(&key) {
                let topo = self
                    .topology
                    .snapshot()
                    .map_err(Self::map_remote_error)?;
                let sess = topo
                    .sessions
                    .into_iter()
                    .find(|s| s.instance.hwnd == hwnd)
                    .ok_or_else(|| DeviceError::TargetNotFound {
                        target: key.clone(),
                    })?;
                let bounds = sess.canvas_bounds;
                let dpi = if sess.dpi > 0 { sess.dpi as f32 } else { 96.0 };
                let geom = (bounds.width > 0 && bounds.height > 0).then(|| {
                    build_target_geometry_full(
                        bounds.width,
                        bounds.height,
                        (bounds.width, bounds.height),
                        (bounds.x, bounds.y),
                        None,
                        0,
                        dpi,
                        None,
                        1,
                    )
                });
                return Ok(AdapterConnectOutput {
                    live_ref: Some(format!("hwnd:{}", sess.instance.hwnd)),
                    transport: "uu-win32".to_owned(),
                    geometry: geom,
                    supported_caps: vec![
                        "observe".to_owned(),
                        "act".to_owned(),
                        "stream".to_owned(),
                        "windows".to_owned(),
                    ],
                    usable_caps,
                    blocked_by,
                });
            }

            let device_id =
                Self::extract_device_id(&key).ok_or_else(|| DeviceError::InvalidRequest {
                    message: format!("invalid UU target key '{key}'"),
                })?;
            let cli_path = self.resolve_cli_path().ok_or_else(|| {
                DeviceError::AdapterFailure {
                    message: "uuyc-cli executable not found on this host".to_owned(),
                }
            })?;
            let topo_adapter = DynTopology(Arc::clone(&self.topology));
            let outcome = self
                .binding_engine
                .connect_and_bind(
                    &SystemUuycCliExecutor,
                    &cli_path,
                    &device_id,
                    &topo_adapter,
                    self.config.cli_timeout,
                    cancel,
                )
                .await
                .map_err(Self::map_remote_error)?;

            match outcome {
                UuConnectOutcome::Bound { session, .. } => Ok(AdapterConnectOutput {
                    live_ref: Some(format!("hwnd:{}", session.instance.hwnd)),
                    transport: "uu-win32".to_owned(),
                    geometry: None,
                    supported_caps: vec![
                        "observe".to_owned(),
                        "act".to_owned(),
                        "stream".to_owned(),
                        "windows".to_owned(),
                    ],
                    usable_caps,
                    blocked_by,
                }),
                UuConnectOutcome::Candidate { reason, .. } => Err(DeviceError::AdapterFailure {
                    message: format!(
                        "UU session requires explicit bind confirmation (call lifecycle op=bind with session_id=<hwnd>): {reason}"
                    ),
                }),
                UuConnectOutcome::PendingWindow { reason, .. } => {
                    Err(DeviceError::AdapterFailure {
                        message: format!("UU session window not yet ready: {reason}"),
                    })
                }
            }
        })
    }

    fn bind_session(
        &self,
        target_key: &str,
        ctx: AdapterConnectContext,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
        let key = target_key.to_owned();
        Box::pin(async move {
            let device_id =
                Self::extract_device_id(&key).ok_or_else(|| DeviceError::InvalidRequest {
                    message: format!("bind requires uu-device:<id> target, got '{key}'"),
                })?;
            let hwnd_str = ctx.session_id.as_deref().ok_or_else(|| {
                DeviceError::InvalidRequest {
                    message: "UU bind requires session_id=<hwnd>".to_owned(),
                }
            })?;
            let hwnd = hwnd_str
                .trim()
                .trim_start_matches("hwnd:")
                .parse::<isize>()
                .map_err(|_| DeviceError::InvalidRequest {
                    message: format!("invalid UU window hwnd '{hwnd_str}'"),
                })?;
            let topo = self
                .topology
                .snapshot()
                .map_err(Self::map_remote_error)?;
            let sess = topo
                .sessions
                .iter()
                .find(|s| s.instance.hwnd == hwnd)
                .ok_or_else(|| DeviceError::TargetNotFound {
                    target: format!("uu:{hwnd}"),
                })?;
            let bound = self
                .binding_engine
                .confirm_bind(&device_id, sess.instance, &topo)
                .map_err(Self::map_remote_error)?;
            let mut usable_caps = vec![
                "observe".to_owned(),
                "act".to_owned(),
                "stream".to_owned(),
                "windows".to_owned(),
            ];
            let mut blocked_by = BTreeMap::new();
            self.apply_write_policy(&mut usable_caps, &mut blocked_by);
            Ok(AdapterConnectOutput {
                live_ref: Some(format!("hwnd:{}", bound.instance.hwnd)),
                transport: "uu-win32".to_owned(),
                geometry: None,
                supported_caps: vec![
                    "observe".to_owned(),
                    "act".to_owned(),
                    "stream".to_owned(),
                    "windows".to_owned(),
                ],
                usable_caps,
                blocked_by,
            })
        })
    }

    fn open_client(
        &self,
        _target_key: &str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Option<String>, DeviceError>> {
        Box::pin(async move {
            let exe = self.resolve_exe_path().ok_or_else(|| {
                DeviceError::AdapterFailure {
                    message: "NetEase UU Remote (GameViewer) executable not found on this host"
                        .to_owned(),
                }
            })?;
            let mut cmd = std::process::Command::new(&exe);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| DeviceError::AdapterFailure {
                    message: format!("failed to launch GameViewer ({}): {e}", exe.display()),
                })?;
            Ok(Some(exe.display().to_string()))
        })
    }

    fn disconnect(
        &self,
        target_key: &str,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DeviceError>> {
        let key = target_key.to_owned();
        Box::pin(async move {
            let _ = self.window_ops.release_held_inputs();
            let Some(device_id) = Self::extract_device_id(&key) else {
                return Ok(());
            };
            let Some(cli_path) = self.resolve_cli_path() else {
                return Ok(());
            };
            let topo_adapter = DynTopology(Arc::clone(&self.topology));
            let _ = self
                .binding_engine
                .disconnect_device_safe(
                    &SystemUuycCliExecutor,
                    &cli_path,
                    &device_id,
                    Some(&topo_adapter),
                    self.config.cli_timeout,
                    cancel,
                )
                .await
                .map_err(Self::map_remote_error)?;
            Ok(())
        })
    }

    fn observe(
        &self,
        target_key: &str,
        options: &ObserveOptions,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
        let key = target_key.to_owned();
        let opts = options.clone();
        Box::pin(async move {
            let (instance, _stage_hwnd) =
                self.resolve_bound_window(&key)
                    .ok_or_else(|| DeviceError::TargetNotFound {
                        target: key.clone(),
                    })?;
            let captured = capture_uu_window(instance.hwnd, None, &self.black_bar_opts)
                .map_err(Self::map_remote_error)?;
            let encoded =
                encode_rgba_for_observe(captured.rgba, captured.width, captured.height, &opts)?;
            let content_rect = Some(captured.content.rect);
            let origin_px = captured.geometry.map_or((0, 0), |g| (g.left, g.top));
            let dpi = self
                .topology
                .snapshot()
                .ok()
                .and_then(|t| {
                    t.sessions
                        .into_iter()
                        .find(|s| s.instance.hwnd == instance.hwnd)
                        .map(|s| s.dpi)
                })
                .filter(|&d| d > 0)
                .map_or(96.0, |d| d as f32);
            let geometry = build_target_geometry_full(
                captured.width,
                captured.height,
                (captured.width, captured.height),
                origin_px,
                content_rect,
                0,
                dpi,
                None,
                1,
            );
            let seq = if opts.passive {
                self.obs_seq.load(Ordering::Relaxed)
            } else {
                self.obs_seq.fetch_add(1, Ordering::Relaxed) + 1
            };
            Ok(AdapterObserveOutput {
                observation_id: seq,
                source_seq: seq,
                captured_at_ms: now_unix_ms(),
                encoding: encoded.encoding,
                width: encoded.width,
                height: encoded.height,
                geometry,
                bytes: encoded.bytes,
                pointer: None,
                active_window_title: None,
                crop_applied: encoded.crop_applied,
            })
        })
    }

    fn execute_steps(
        &self,
        target_key: &str,
        geometry: &TargetGeometry,
        _observation_id: u64,
        frame_transform: Option<&FrameTransform>,
        write_fence: Option<&WriteFence>,
        coordinate_mode: CoordinateMode,
        steps: &[ActionStep],
        cancel: CancellationToken,
    ) -> BoxFuture<'_, AdapterStepOutcome> {
        let key = target_key.to_owned();
        let geom = geometry.clone();
        let transform = frame_transform.cloned();
        let fence = write_fence.cloned();
        let steps_vec = steps.to_vec();

        Box::pin(async move {
            // F07: Enforce local ExecutionMode (DryRun/Guide/StepConfirm) before any dispatch.
            if !self.is_write_allowed() {
                return AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: self.execution_mode_block_reason().to_owned(),
                    error_message: format!(
                        "UU Remote writes blocked while local execution_mode is {:?}",
                        self.execution_mode()
                    ),
                };
            }

            let Some((instance, stage_hwnd)) = self.resolve_bound_window(&key) else {
                return AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: "target_not_found".to_owned(),
                    error_message: format!("UU target '{key}' has no live bound window"),
                };
            };

            let frame_geom = FrameGeometry {
                left: geom.origin_px.0,
                top: geom.origin_px.1,
                width: geom.source_px.0 as i32,
                height: geom.source_px.1 as i32,
            };
            let content_rect = if geom.content_rect.width > 0 && geom.content_rect.height > 0 {
                geom.content_rect
            } else {
                Rect {
                    x: 0,
                    y: 0,
                    width: geom.source_px.0.max(1),
                    height: geom.source_px.1.max(1),
                }
            };
            let mapper = StageCoordinateMapper::new(
                frame_geom,
                content_rect,
                UuCoordinateMode::TargetPixels,
            );

            let mut completed = 0usize;
            for step in &steps_vec {
                if !self.is_write_allowed() {
                    let _ = self.window_ops.release_held_inputs();
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: self.execution_mode_block_reason().to_owned(),
                        error_message: format!(
                            "UU Remote writes blocked while local execution_mode is {:?}",
                            self.execution_mode()
                        ),
                    };
                }
                if cancel.is_cancelled() {
                    let _ = self.window_ops.release_held_inputs();
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: "cancelled".to_owned(),
                        error_message: "UU action batch cancelled".to_owned(),
                    };
                }
                if let Some(ref f) = fence
                    && let Err(err) = f.verify_live()
                {
                    let _ = self.window_ops.release_held_inputs();
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: "lease_revoked".to_owned(),
                        error_message: err.to_string(),
                    };
                }

                let mut lowered: Vec<UuInputStep> = Vec::new();
                match step {
                    ActionStep::Wait { duration_ms } => {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                let _ = self.window_ops.release_held_inputs();
                                return AdapterStepOutcome::FailedBeforeDispatch {
                                    completed_steps: completed,
                                    error_code: "cancelled".to_owned(),
                                    error_message: "cancelled during wait".to_owned(),
                                };
                            }
                            _ = tokio::time::sleep(Duration::from_millis(*duration_ms)) => {}
                        }
                        if !self.is_write_allowed() {
                            let _ = self.window_ops.release_held_inputs();
                            return AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: self.execution_mode_block_reason().to_owned(),
                                error_message: format!(
                                    "UU Remote writes blocked while local execution_mode is {:?}",
                                    self.execution_mode()
                                ),
                            };
                        }
                        completed += 1;
                        continue;
                    }
                    ActionStep::ReleaseAll => {
                        let _ = self.window_ops.release_held_inputs();
                        completed += 1;
                        continue;
                    }
                    ActionStep::Move { x, y } => {
                        let (cx, cy) = Self::map_point_to_uu_content_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        lowered.push(UuInputStep::Move { x: cx, y: cy });
                    }
                    ActionStep::Click {
                        x,
                        y,
                        button,
                        count,
                        modifiers,
                    } => {
                        let (cx, cy) = Self::map_point_to_uu_content_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        // F08: Reject any unsupported modifier BEFORE dispatching any input.
                        let mut mod_vks = Vec::with_capacity(modifiers.len());
                        for m in modifiers {
                            match Self::key_name_to_vk(m) {
                                Ok(vk) => mod_vks.push(vk),
                                Err(msg) => {
                                    return AdapterStepOutcome::FailedBeforeDispatch {
                                        completed_steps: completed,
                                        error_code: "unsupported_key".to_owned(),
                                        error_message: msg,
                                    };
                                }
                            }
                        }
                        for &vk in &mod_vks {
                            lowered.push(UuInputStep::KeyDown { vk });
                        }
                        for _ in 0..(*count).max(1) {
                            lowered.push(UuInputStep::Click {
                                x: cx,
                                y: cy,
                                button: *button,
                            });
                        }
                        for vk in mod_vks.into_iter().rev() {
                            lowered.push(UuInputStep::KeyUp { vk });
                        }
                    }
                    ActionStep::MouseDown { x, y, button } => {
                        if let (Some(x), Some(y)) = (x, y) {
                            let (cx, cy) = Self::map_point_to_uu_content_px(
                                *x,
                                *y,
                                coordinate_mode,
                                &geom,
                                transform.as_ref(),
                            );
                            lowered.push(UuInputStep::Move { x: cx, y: cy });
                        }
                        lowered.push(UuInputStep::MouseDown { button: *button });
                    }
                    ActionStep::MouseUp { x, y, button } => {
                        if let (Some(x), Some(y)) = (x, y) {
                            let (cx, cy) = Self::map_point_to_uu_content_px(
                                *x,
                                *y,
                                coordinate_mode,
                                &geom,
                                transform.as_ref(),
                            );
                            lowered.push(UuInputStep::Move { x: cx, y: cy });
                        }
                        lowered.push(UuInputStep::MouseUp { button: *button });
                    }
                    ActionStep::Drag {
                        start_x,
                        start_y,
                        end_x,
                        end_y,
                        button,
                        ..
                    } => {
                        let (sx, sy) = Self::map_point_to_uu_content_px(
                            *start_x,
                            *start_y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        let (ex, ey) = Self::map_point_to_uu_content_px(
                            *end_x,
                            *end_y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        lowered.push(UuInputStep::Move { x: sx, y: sy });
                        lowered.push(UuInputStep::MouseDown { button: *button });
                        lowered.push(UuInputStep::Move { x: ex, y: ey });
                        lowered.push(UuInputStep::MouseUp { button: *button });
                    }
                    ActionStep::Key { keys } => {
                        if keys.is_empty() {
                            return AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: "invalid_key".to_owned(),
                                error_message: "UU key step requires at least one key".to_owned(),
                            };
                        }
                        // F08: Validate EVERY key before dispatch; never filter away unknown keys
                        // and emit a partial chord (e.g. Ctrl+F5 -> bare Ctrl).
                        let mut vks = Vec::with_capacity(keys.len());
                        for k in keys {
                            match Self::key_name_to_vk(k) {
                                Ok(vk) => vks.push(vk),
                                Err(msg) => {
                                    return AdapterStepOutcome::FailedBeforeDispatch {
                                        completed_steps: completed,
                                        error_code: "unsupported_key".to_owned(),
                                        error_message: msg,
                                    };
                                }
                            }
                        }
                        if vks.len() == 1 {
                            lowered.push(UuInputStep::KeyTap { vk: vks[0] });
                        } else {
                            for &vk in &vks[..vks.len() - 1] {
                                lowered.push(UuInputStep::KeyDown { vk });
                            }
                            lowered.push(UuInputStep::KeyTap {
                                vk: vks[vks.len() - 1],
                            });
                            for &vk in vks[..vks.len() - 1].iter().rev() {
                                lowered.push(UuInputStep::KeyUp { vk });
                            }
                        }
                    }
                    other => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "unsupported_step".to_owned(),
                            error_message: format!("UU adapter does not support step {other:?}"),
                        };
                    }
                }

                if let Err(err) = execute_input_batch(
                    self.window_ops.as_ref(),
                    &instance,
                    stage_hwnd,
                    InputMode::Foreground,
                    Some(&mapper),
                    &lowered,
                    Some(&cancel),
                ) {
                    let _ = self.window_ops.release_held_inputs();
                    return match err {
                        RemoteDriverError::NotDispatched { reason }
                        | RemoteDriverError::Unsupported(reason)
                        | RemoteDriverError::InvalidArguments(reason) => {
                            AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: "uu_preflight_failed".to_owned(),
                                error_message: reason,
                            }
                        }
                        other => AdapterStepOutcome::UncertainAfterDispatch {
                            completed_steps: completed,
                            first_unknown_step: completed,
                            error_code: if matches!(other, RemoteDriverError::Cancelled { .. }) {
                                "control_revoked".to_owned()
                            } else {
                                "uu_dispatch_failed".to_owned()
                            },
                            error_message: other.to_string(),
                        },
                    };
                }
                completed += 1;
            }

            AdapterStepOutcome::Executed {
                completed_steps: completed,
            }
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
        Box::pin(async move {
            self.window_ops
                .release_held_inputs()
                .map(|_| ())
                .map_err(Self::map_remote_error)
        })
    }

    fn list_windows(
        &self,
        query: Option<&str>,
    ) -> BoxFuture<'_, Result<Vec<LocalWindowEntry>, DeviceError>> {
        let q = query.map(|s| s.trim().to_ascii_lowercase());
        Box::pin(async move {
            let topo = self
                .topology
                .snapshot()
                .map_err(Self::map_remote_error)?;
            let out = topo
                .sessions
                .into_iter()
                .filter(|s| {
                    q.as_ref()
                        .is_none_or(|needle| s.label.to_ascii_lowercase().contains(needle))
                })
                .map(|s| {
                    let elevated_uipi = self.window_ops.check_uipi(s.instance.hwnd).is_err();
                    let process_name = if s.class_name.trim().is_empty() {
                        None
                    } else {
                        Some(s.class_name)
                    };
                    LocalWindowEntry {
                        hwnd: s.instance.hwnd.to_string(),
                        title: s.label,
                        process_name,
                        bounds: s.outer_bounds,
                        dpi: (s.dpi > 0).then_some(s.dpi as f32),
                        elevated_uipi,
                        visible: s.state != UuWindowState::Minimized,
                    }
                })
                .collect();
            Ok(out)
        })
    }

    fn window_action(
        &self,
        action: &str,
        window_id: &str,
    ) -> BoxFuture<'_, Result<bool, DeviceError>> {
        let action_lc = action.trim().to_ascii_lowercase();
        let wid = window_id.trim().to_owned();
        Box::pin(async move {
            if action_lc != "rescue" && action_lc != "restore" {
                return Ok(false);
            }
            let hwnd = wid
                .trim_start_matches("hwnd:")
                .parse::<isize>()
                .map_err(|_| DeviceError::InvalidRequest {
                    message: format!("invalid UU window_id '{wid}'"),
                })?;
            rescue_window_with_ops(
                self.window_ops.as_ref(),
                hwnd,
                self.config.rescue_target_bounds,
            )
            .map_err(Self::map_remote_error)?;
            Ok(true)
        })
    }
}
