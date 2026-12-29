//! Thin [`DeviceAdapter`] mounting `cua-devices-remote::uu` (NetEase UU Remote / GameViewer
//! + `uuyc-cli` + Win32 window capture/input) onto [`crate::DeviceRuntime`].

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

use cua_contract::{ExecutionMode, Rect, canonical_domains_for_target, strip_prefix_ascii_ci};
use cua_devices_remote::error::RemoteDriverError;
use cua_devices_remote::uu::win32_bridge::{ScopedUuInputs, UuInputOwners};
use cua_devices_remote::uu::{
    BlackBarOptions, CoordinateMode as UuCoordinateMode, FrameGeometry, InputMode,
    LiveUuTopologyProvider, MonitorRect, StageCoordinateMapper, SystemUuWindowOps,
    SystemUuycCliExecutor, UuBindingEngine, UuConnectOutcome, UuInputStep, UuTopologyProvider,
    UuWindowOps, UuWindowState, WindowInstanceId, capture_uu_window, compute_rescue_bounds,
    desktop_key_name_to_supported_win32_vk, discover_uuyc_cli, execute_input_steps_preserving_held,
    list_devices, rescue_window_with_ops, verify_batch_step_focus,
};
use futures::future::BoxFuture;
use parking_lot::Mutex as SyncMutex;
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

/// Configurable runtime timeouts and optional user rescue geometry override for [`UuRemoteDeviceAdapter`].
#[derive(Clone, Debug)]
pub struct UuAdapterConfig {
    /// Timeout for `uuyc-cli` subcommands (`list`, `connect`, `disconnect`).
    pub cli_timeout: Duration,
    /// Optional explicit user rescue geometry preference. When `None` (default),
    /// `window_action("rescue" | "restore")` computes bounds dynamically inside the
    /// live monitor's visible work area via `compute_rescue_bounds`.
    pub rescue_target_bounds: Option<Rect>,
}

impl Default for UuAdapterConfig {
    fn default() -> Self {
        Self {
            cli_timeout: Duration::from_secs(12),
            rescue_target_bounds: None,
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

    fn monitors(&self) -> Result<Vec<MonitorRect>, RemoteDriverError> {
        self.0.monitors()
    }
}

/// Thin UU Remote device adapter delegating all CLI discovery, binding proof,
/// non-activating window capture, black-bar trimming, coordinate mapping, and
/// input preflight to `cua-devices-remote::uu`.
pub struct UuRemoteDeviceAdapter {
    binding_engine: Arc<UuBindingEngine>,
    input_owners: UuInputOwners,
    window_ops: Arc<dyn UuWindowOps>,
    topology: Arc<dyn UuTopologyProvider>,
    execution_mode: AtomicU8,
    config: UuAdapterConfig,
    explicit_cli_path: Option<PathBuf>,
    explicit_exe_path: Option<PathBuf>,
    black_bar_opts: BlackBarOptions,
    obs_seq: AtomicU64,
    last_rescue_bounds: Arc<SyncMutex<HashMap<isize, Rect>>>,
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
            input_owners: UuInputOwners::default(),
            window_ops: Arc::new(SystemUuWindowOps::default()),
            topology: Arc::new(LiveUuTopologyProvider),
            execution_mode: AtomicU8::new(encode_execution_mode(ExecutionMode::Standard)),
            config: UuAdapterConfig::default(),
            explicit_cli_path: None,
            explicit_exe_path: None,
            black_bar_opts: BlackBarOptions::default(),
            obs_seq: AtomicU64::new(0),
            last_rescue_bounds: Arc::new(SyncMutex::new(HashMap::new())),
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

    fn inputs<'a>(&'a self, target: Option<&'a str>, owner: Option<&'a str>) -> ScopedUuInputs<'a> {
        ScopedUuInputs { ops: self.window_ops.as_ref(), owners: &self.input_owners, target, owner }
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

    fn verify_live_window_instance(
        &self,
        target_key: &str,
        expected: &WindowInstanceId,
        expected_stage_hwnd: isize,
    ) -> Result<(), DeviceError> {
        match self.window_ops.window_instance(expected.hwnd) {
            Some(actual) if actual == *expected => {}
            Some(actual) => {
                return Err(DeviceError::TargetUnavailable {
                    target: target_key.to_owned(),
                    reason: format!(
                        "window instance mismatch for hwnd {:#x}: expected pid={} start={} gen={}, live pid={} start={} gen={} (HWND reuse detected)",
                        expected.hwnd,
                        expected.pid,
                        expected.process_start_time_100ns,
                        expected.instance_generation,
                        actual.pid,
                        actual.process_start_time_100ns,
                        actual.instance_generation
                    ),
                });
            }
            None => {
                return Err(DeviceError::TargetUnavailable {
                    target: target_key.to_owned(),
                    reason: format!(
                        "bound window instance {:#x} no longer exists",
                        expected.hwnd
                    ),
                });
            }
        }
        if expected_stage_hwnd != 0
            && expected_stage_hwnd != expected.hwnd
            && !self.window_ops.is_window(expected_stage_hwnd)
        {
            return Err(DeviceError::TargetUnavailable {
                target: target_key.to_owned(),
                reason: format!("stage child window {expected_stage_hwnd:#x} is no longer valid"),
            });
        }
        Ok(())
    }

    fn select_monitor_work_area(monitors: &[MonitorRect], reference: Option<Rect>) -> Option<Rect> {
        if monitors.is_empty() {
            return None;
        }
        if let Some(win) = reference {
            let cx = i64::from(win.x) + i64::from(win.width) / 2;
            let cy = i64::from(win.y) + i64::from(win.height) / 2;
            if let Some(m) = monitors.iter().find(|m| {
                let area = m.work_area_or_bounds();
                cx >= i64::from(area.x)
                    && cx < i64::from(area.x) + i64::from(area.width)
                    && cy >= i64::from(area.y)
                    && cy < i64::from(area.y) + i64::from(area.height)
            }) {
                return Some(m.work_area_or_bounds());
            }
        }
        monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| monitors.first())
            .map(MonitorRect::work_area_or_bounds)
    }

    fn clamp_rect_to_work_area(pref: Rect, work_area: Rect) -> Rect {
        if work_area.width == 0 || work_area.height == 0 {
            return pref;
        }
        let width = pref.width.clamp(1, work_area.width);
        let height = pref.height.clamp(1, work_area.height);
        let max_x = i64::from(work_area.x) + i64::from(work_area.width) - i64::from(width);
        let max_y = i64::from(work_area.y) + i64::from(work_area.height) - i64::from(height);
        let x = i64::from(pref.x).clamp(i64::from(work_area.x), max_x.max(i64::from(work_area.x)));
        let y = i64::from(pref.y).clamp(i64::from(work_area.y), max_y.max(i64::from(work_area.y)));
        Rect {
            x: i32::try_from(x).unwrap_or(work_area.x),
            y: i32::try_from(y).unwrap_or(work_area.y),
            width,
            height,
        }
    }

    /// Returns the actual OS readback bounds recorded after the last rescue of `hwnd`.
    #[must_use]
    pub fn last_rescue_bounds(&self, hwnd: isize) -> Option<Rect> {
        self.last_rescue_bounds.lock().get(&hwnd).copied()
    }

    /// Rescues a UU window into the live monitor's visible work area (never using a
    /// hardcoded `(80, 80, 1280, 800)` rectangle), verifies bound window identity against
    /// HWND reuse, and returns the actual post-move readback [`Rect`].
    pub fn rescue_window_with_readback(&self, window_id: &str) -> Result<Rect, DeviceError> {
        let wid = window_id.trim();
        let hwnd = wid
            .trim_start_matches("hwnd:")
            .parse::<isize>()
            .map_err(|_| DeviceError::InvalidRequest {
                message: format!("invalid UU window_id '{wid}'"),
            })?;
        if hwnd == 0 {
            return Err(DeviceError::InvalidRequest {
                message: "UU rescue requires a non-zero hwnd".to_owned(),
            });
        }
        // R3-08: Verify bound window instance so a reused HWND never rescues the wrong window.
        if let Some(bound) = self
            .binding_engine
            .active_bindings()
            .into_iter()
            .find(|b| b.instance.hwnd == hwnd || b.stage_hwnd == hwnd)
        {
            self.verify_live_window_instance(&format!("uu:{hwnd}"), &bound.instance, bound.stage_hwnd)?;
        } else if self.window_ops.window_instance(hwnd).is_none() {
            return Err(DeviceError::TargetUnavailable {
                target: format!("uu:{hwnd}"),
                reason: format!("UU window {hwnd:#x} no longer exists"),
            });
        }

        let topo = self.topology.snapshot().ok();
        let matched_session = topo.as_ref().and_then(|t| {
            t.sessions
                .iter()
                .enumerate()
                .find(|(_, s)| s.instance.hwnd == hwnd)
                .map(|(idx, s)| (idx, s.outer_bounds))
        });
        let current_outer = matched_session
            .map(|(_, b)| b)
            .or_else(|| self.window_ops.window_bounds(hwnd).ok())
            .unwrap_or(Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            });
        let cascade_index = matched_session.map_or(0, |(idx, _)| idx);

        let monitors = self
            .topology
            .monitors()
            .map_err(Self::map_remote_error)?;
        let work_area = Self::select_monitor_work_area(&monitors, Some(current_outer))
            .ok_or_else(|| DeviceError::AdapterFailure {
                message: "no visible monitor work area available to compute UU rescue bounds"
                    .to_owned(),
            })?;
        if work_area.width == 0 || work_area.height == 0 {
            return Err(DeviceError::AdapterFailure {
                message: format!("monitor work area is empty: {work_area:?}"),
            });
        }

        let target_bounds = match self.config.rescue_target_bounds {
            Some(pref) => Self::clamp_rect_to_work_area(pref, work_area),
            None => compute_rescue_bounds(current_outer, work_area, cascade_index),
        };

        let readback = rescue_window_with_ops(self.window_ops.as_ref(), hwnd, target_bounds)
            .map_err(Self::map_remote_error)?;
        if readback.width == 0 || readback.height == 0 {
            return Err(DeviceError::AdapterFailure {
                message: format!(
                    "UU window rescue readback returned empty bounds for hwnd {hwnd:#x}: {readback:?}"
                ),
            });
        }
        let rb_right = i64::from(readback.x) + i64::from(readback.width);
        let rb_bottom = i64::from(readback.y) + i64::from(readback.height);
        let wa_right = i64::from(work_area.x) + i64::from(work_area.width);
        let wa_bottom = i64::from(work_area.y) + i64::from(work_area.height);
        let intersects_work_area = rb_right > i64::from(work_area.x)
            && i64::from(readback.x) < wa_right
            && rb_bottom > i64::from(work_area.y)
            && i64::from(readback.y) < wa_bottom;
        if !intersects_work_area {
            return Err(DeviceError::AdapterFailure {
                message: format!(
                    "UU window rescue readback bounds {readback:?} lie outside monitor work area {work_area:?}"
                ),
            });
        }
        self.last_rescue_bounds.lock().insert(hwnd, readback);
        Ok(readback)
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
            self.inputs(Some(&key), None).release_held_inputs().map_err(Self::map_remote_error)?;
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
            let (instance, stage_hwnd) =
                self.resolve_bound_window(&key)
                    .ok_or_else(|| DeviceError::TargetNotFound {
                        target: key.clone(),
                    })?;
            // R3-05/R3-08: Verify bound WindowInstanceId BEFORE capture to defeat HWND reuse.
            self.verify_live_window_instance(&key, &instance, stage_hwnd)?;

            let topo_session = self.topology.snapshot().ok().and_then(|t| {
                t.sessions
                    .into_iter()
                    .find(|s| s.instance == instance)
            });
            let stage_rect = topo_session
                .as_ref()
                .filter(|s| s.has_inner_stage)
                .map(|s| s.canvas_bounds)
                .filter(|r| r.width > 0 && r.height > 0);
            let dpi = topo_session
                .as_ref()
                .map(|s| s.dpi)
                .filter(|&d| d > 0)
                .map_or(96.0, |d| d as f32);

            let captured = capture_uu_window(instance.hwnd, stage_rect, &self.black_bar_opts)
                .map_err(Self::map_remote_error)?;
            // Re-verify WindowInstanceId AFTER capture so a mid-capture window replacement cannot
            // be delivered under the old target binding.
            self.verify_live_window_instance(&key, &instance, stage_hwnd)?;

            let encoded =
                encode_rgba_for_observe(captured.rgba, captured.width, captured.height, &opts)?;
            let content_rect = Some(captured.content.rect);
            let origin_px = captured.geometry.map_or((0, 0), |g| (g.left, g.top));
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

            let inputs = self.inputs(Some(&key), fence.as_ref().map(|f| f.owner_id.as_str()));
            let mut completed = 0usize;
            for step in &steps_vec {
                if !self.is_write_allowed() {
                    let _ = inputs.release_held_inputs();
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
                    let _ = inputs.release_held_inputs();
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: "cancelled".to_owned(),
                        error_message: "UU action batch cancelled".to_owned(),
                    };
                }
                if let Some(ref f) = fence
                    && let Err(err) = f.verify_live()
                {
                    let _ = inputs.release_held_inputs();
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: "lease_revoked".to_owned(),
                        error_message: err.to_string(),
                    };
                }

                let mut lowered: Vec<UuInputStep> = Vec::new();
                let mut timed_drag: Option<((i32, i32), (i32, i32), cua_contract::MouseButton, u64)> =
                    None;
                match step {
                    ActionStep::Wait { duration_ms } => {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                let _ = inputs.release_held_inputs();
                                return AdapterStepOutcome::FailedBeforeDispatch {
                                    completed_steps: completed,
                                    error_code: "cancelled".to_owned(),
                                    error_message: "cancelled during wait".to_owned(),
                                };
                            }
                            _ = tokio::time::sleep(Duration::from_millis(*duration_ms)) => {}
                        }
                        if !self.is_write_allowed() {
                            let _ = inputs.release_held_inputs();
                            return AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: self.execution_mode_block_reason().to_owned(),
                                error_message: format!(
                                    "UU Remote writes blocked while local execution_mode is {:?}",
                                    self.execution_mode()
                                ),
                            };
                        }
                        if !inputs.held_inputs().is_empty()
                            && let Err(err) =
                                verify_batch_step_focus(&inputs, &instance, stage_hwnd)
                        {
                            let _ = inputs.release_held_inputs();
                            return AdapterStepOutcome::UncertainAfterDispatch {
                                completed_steps: completed,
                                first_unknown_step: completed,
                                error_code: "uu_focus_lost".to_owned(),
                                error_message: err.to_string(),
                            };
                        }
                        completed += 1;
                        continue;
                    }
                    ActionStep::ReleaseAll => {
                        if let Err(err) = inputs.release_held_inputs() {
                            return AdapterStepOutcome::UncertainAfterDispatch {
                                completed_steps: completed,
                                first_unknown_step: completed,
                                error_code: "release_unconfirmed".into(),
                                error_message: err.to_string(),
                            };
                        }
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
                        duration_ms,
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
                        if let Some(dur) = duration_ms.filter(|&d| d > 0) {
                            timed_drag = Some(((sx, sy), (ex, ey), *button, dur));
                        } else {
                            lowered.push(UuInputStep::Move { x: sx, y: sy });
                            lowered.push(UuInputStep::MouseDown { button: *button });
                            lowered.push(UuInputStep::Move { x: ex, y: ey });
                            lowered.push(UuInputStep::MouseUp { button: *button });
                        }
                    }
                    ActionStep::KeyDown { key } | ActionStep::KeyUp { key } => {
                        let vk = match Self::key_name_to_vk(key) {
                            Ok(vk) => vk,
                            Err(msg) => {
                                return AdapterStepOutcome::FailedBeforeDispatch {
                                    completed_steps: completed,
                                    error_code: if key.trim().is_empty() { "invalid_input" } else { "unsupported_key" }.into(),
                                    error_message: msg,
                                };
                            }
                        };
                        lowered.push(if matches!(step, ActionStep::KeyDown { .. }) {
                            UuInputStep::KeyDown { vk }
                        } else {
                            UuInputStep::KeyUp { vk }
                        });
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

                let map_uu_dispatch_err = |err: RemoteDriverError, completed: usize| -> AdapterStepOutcome {
                    let _ = inputs.release_held_inputs();
                    match err {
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
                    }
                };

                if let Some(((sx, sy), (ex, ey), button, dur_ms)) = timed_drag {
                    // R3-05: Execute composite Drag across explicit `duration_ms` with continuous
                    // held button and per-segment focus/fence/cancel verification.
                    let start_steps = [
                        UuInputStep::Move { x: sx, y: sy },
                        UuInputStep::MouseDown { button },
                    ];
                    if let Err(err) = execute_input_steps_preserving_held(
                        &inputs,
                        &instance,
                        stage_hwnd,
                        InputMode::Foreground,
                        Some(&mapper),
                        &start_steps,
                        Some(&cancel),
                    ) {
                        return map_uu_dispatch_err(err, completed);
                    }
                    let segments = ((dur_ms / 16).clamp(2, 64)) as usize;
                    let step_delay = Duration::from_millis((dur_ms / segments as u64).max(1));
                    for seg in 1..=segments {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                let _ = inputs.release_held_inputs();
                                return AdapterStepOutcome::UncertainAfterDispatch {
                                    completed_steps: completed,
                                    first_unknown_step: completed,
                                    error_code: "control_revoked".to_owned(),
                                    error_message: "UU drag cancelled mid-gesture".to_owned(),
                                };
                            }
                            _ = tokio::time::sleep(step_delay) => {}
                        }
                        if !self.is_write_allowed() {
                            let _ = inputs.release_held_inputs();
                            return AdapterStepOutcome::UncertainAfterDispatch {
                                completed_steps: completed,
                                first_unknown_step: completed,
                                error_code: self.execution_mode_block_reason().to_owned(),
                                error_message: format!(
                                    "UU Remote writes blocked mid-drag while execution_mode is {:?}",
                                    self.execution_mode()
                                ),
                            };
                        }
                        if let Some(ref f) = fence
                            && let Err(err) = f.verify_live()
                        {
                            let _ = inputs.release_held_inputs();
                            return AdapterStepOutcome::UncertainAfterDispatch {
                                completed_steps: completed,
                                first_unknown_step: completed,
                                error_code: "lease_revoked".to_owned(),
                                error_message: err.to_string(),
                            };
                        }
                        let t = seg as f64 / segments as f64;
                        let ix = (f64::from(sx) + f64::from(ex - sx) * t).round() as i32;
                        let iy = (f64::from(sy) + f64::from(ey - sy) * t).round() as i32;
                        let move_step = [UuInputStep::Move { x: ix, y: iy }];
                        if let Err(err) = execute_input_steps_preserving_held(
                            &inputs,
                            &instance,
                            stage_hwnd,
                            InputMode::Foreground,
                            Some(&mapper),
                            &move_step,
                            Some(&cancel),
                        ) {
                            return map_uu_dispatch_err(err, completed);
                        }
                    }
                    let end_step = [UuInputStep::MouseUp { button }];
                    if let Err(err) = execute_input_steps_preserving_held(
                        &inputs,
                        &instance,
                        stage_hwnd,
                        InputMode::Foreground,
                        Some(&mapper),
                        &end_step,
                        Some(&cancel),
                    ) {
                        return map_uu_dispatch_err(err, completed);
                    }
                    completed += 1;
                    continue;
                }

                // R3-05: Preserve held buttons/keys across steps within the authorized gesture
                // (do NOT call `release_held_inputs()` after every individual semantic step).
                if let Err(err) = execute_input_steps_preserving_held(
                    &inputs,
                    &instance,
                    stage_hwnd,
                    InputMode::Foreground,
                    Some(&mapper),
                    &lowered,
                    Some(&cancel),
                ) {
                    return map_uu_dispatch_err(err, completed);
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
            self.inputs(None, None).release_held_inputs().map(|_| ()).map_err(Self::map_remote_error)
        })
    }

    fn release_inputs_for_owner(&self, owner_id: &str) -> BoxFuture<'_, Result<(), DeviceError>> {
        let owner = owner_id.to_owned();
        Box::pin(async move {
            self.inputs(None, Some(&owner)).release_held_inputs().map(|_| ()).map_err(Self::map_remote_error)
        })
    }

    fn release_inputs_for_target(&self, target_key: &str, owner_id: Option<&str>) -> BoxFuture<'_, Result<(), DeviceError>> {
        let target = target_key.to_owned();
        let owner = owner_id.map(str::to_owned);
        Box::pin(async move {
            self.inputs(Some(&target), owner.as_deref()).release_held_inputs().map(|_| ()).map_err(Self::map_remote_error)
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
            let _readback = self.rescue_window_with_readback(&wid)?;
            Ok(true)
        })
    }
}

#[cfg(test)]
mod r3_uu_closure_tests {
    use super::*;
    use cua_contract::MouseButton;
    use cua_devices_remote::uu::{
        HeldInput, HeldInputTracker, RawUuWindow, RescueWindowSpec, UuInputEvent,
        UuTopologySnapshot, classify_uu_windows,
    };
    use std::sync::atomic::{AtomicIsize, AtomicUsize};

    struct MockUuWindowOps {
        live_instance: SyncMutex<Option<WindowInstanceId>>,
        stage_hwnd: isize,
        foreground: AtomicIsize,
        bounds: SyncMutex<Rect>,
        held: SyncMutex<HeldInputTracker>,
        driver: Option<SystemUuWindowOps>,
        events: SyncMutex<Vec<(UuInputEvent, Vec<HeldInput>)>>,
        rescue_specs: SyncMutex<Vec<RescueWindowSpec>>,
        release_calls: AtomicUsize,
    }

    impl MockUuWindowOps {
        fn new(inst: WindowInstanceId, bounds: Rect) -> Self {
            Self {
                live_instance: SyncMutex::new(Some(inst)),
                stage_hwnd: inst.hwnd,
                foreground: AtomicIsize::new(inst.hwnd),
                bounds: SyncMutex::new(bounds),
                held: SyncMutex::new(HeldInputTracker::new()),
                driver: None,
                events: SyncMutex::new(Vec::new()),
                rescue_specs: SyncMutex::new(Vec::new()),
                release_calls: AtomicUsize::new(0),
            }
        }
    }

    impl UuWindowOps for MockUuWindowOps {
        fn window_instance(&self, hwnd: isize) -> Option<WindowInstanceId> {
            self.live_instance
                .lock()
                .filter(|inst| inst.hwnd == hwnd)
        }
        fn foreground_hwnd(&self) -> isize {
            self.foreground.load(Ordering::SeqCst)
        }
        fn is_window(&self, hwnd: isize) -> bool {
            hwnd == self.stage_hwnd
                || self
                    .live_instance
                    .lock()
                    .is_some_and(|inst| inst.hwnd == hwnd)
        }
        fn check_uipi(&self, _hwnd: isize) -> Result<(), RemoteDriverError> {
            Ok(())
        }
        fn apply_rescue_move(&self, spec: &RescueWindowSpec) -> Result<(), RemoteDriverError> {
            self.rescue_specs.lock().push(spec.clone());
            *self.bounds.lock() = spec.target_bounds;
            Ok(())
        }
        fn window_bounds(&self, _hwnd: isize) -> Result<Rect, RemoteDriverError> {
            Ok(*self.bounds.lock())
        }
        fn send_input(&self, event: UuInputEvent) -> Result<(), RemoteDriverError> {
            if let Some(driver) = &self.driver {
                return driver.send_input(event);
            }
            let snap = {
                let mut h = self.held.lock();
                h.apply_event(&event);
                h.held().to_vec()
            };
            self.events.lock().push((event, snap));
            Ok(())
        }
        fn held_inputs(&self) -> Vec<HeldInput> {
            if let Some(driver) = &self.driver {
                return driver.held_inputs();
            }
            self.held.lock().held().to_vec()
        }
        fn release_held_inputs(&self) -> Result<Vec<HeldInput>, RemoteDriverError> {
            if let Some(driver) = &self.driver {
                return driver.release_held_inputs();
            }
            self.release_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.held.lock().drain_release_order())
        }
    }

    struct MockUuTopology {
        snapshot: SyncMutex<UuTopologySnapshot>,
        monitors: SyncMutex<Vec<MonitorRect>>,
    }

    impl UuTopologyProvider for MockUuTopology {
        fn snapshot(&self) -> Result<UuTopologySnapshot, RemoteDriverError> {
            Ok(self.snapshot.lock().clone())
        }
        fn monitors(&self) -> Result<Vec<MonitorRect>, RemoteDriverError> {
            Ok(self.monitors.lock().clone())
        }
    }

    fn make_session_snapshot(inst: WindowInstanceId, outer: Rect) -> UuTopologySnapshot {
        classify_uu_windows(
            &[RawUuWindow {
                instance: inst,
                class_name: "Qt5152QWindowIcon".to_owned(),
                title: "Workstation - UU远程".to_owned(),
                visible: true,
                is_iconic: false,
                dpi: 144,
                outer_bounds: outer,
                client_bounds: Some(outer),
                children: Vec::new(),
                official_device_id: Some("dev-1".to_owned()),
                official_connected: Some(true),
            }],
            &[],
        )
    }

    #[cfg(feature = "desktop")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn micro_a_uu_preview_releases_only_its_desktop_inputs() {
        use crate::adapters::{begin_preview, end_preview};
        use deskdive::desktop::{FakeDesktop, Primitive};
        let target = "uu:7001";
        let inst = WindowInstanceId::new(7001, 100, 99999, 1);
        let bounds = Rect { x: 0, y: 0, width: 1000, height: 800 };
        let receiver = Arc::new(FakeDesktop::new());
        let ops = Arc::new(MockUuWindowOps {
            driver: Some(SystemUuWindowOps::with_desktop_backend(receiver.clone())),
            ..MockUuWindowOps::new(inst, bounds)
        });
        let topo = Arc::new(MockUuTopology {
            snapshot: SyncMutex::new(make_session_snapshot(inst, bounds)),
            monitors: SyncMutex::new(vec![]),
        });
        let adapter = Arc::new(UuRemoteDeviceAdapter::with_ops_and_topology(ops.clone(), topo, ExecutionMode::Standard));
        let rt = crate::DeviceRuntime::new_in_memory();
        rt.register_adapter(adapter.clone());
        let geom = build_target_geometry_full(1000, 800, (1000, 800), (0, 0), Some(bounds), 0, 144., None, 1);
        let a = begin_preview(&rt, target, "a").await;
        let b = begin_preview(&rt, target, "b").await;
        for (owner, key) in [(&a, "Control"), (&b, "w")] {
            let r = adapter.execute_steps(target, &geom, 1, None, Some(owner), CoordinateMode::TargetPixels,
                &[ActionStep::KeyDown { key: key.into() }], CancellationToken::new()).await;
            assert_eq!(r, AdapterStepOutcome::Executed { completed_steps: 1 });
        }
        assert_eq!(ops.held_inputs(), [HeldInput::VirtualKey { vk: 0x11 }, HeldInput::VirtualKey { vk: 0x57 }]);
        end_preview(&rt, target, "a", true).await;
        assert_eq!(ops.held_inputs(), [HeldInput::VirtualKey { vk: 0x57 }]);
        assert_eq!(receiver.recorded().len(), 3);
        end_preview(&rt, target, "b", false).await;
        assert!(ops.held_inputs().is_empty());
        assert!(matches!(receiver.recorded().as_slice(), [Primitive::KeyDown { key: c }, Primitive::KeyDown { key: w },
            Primitive::KeyUp { key: up_c }, Primitive::KeyUp { key: up_w }] if c == up_c && w == up_w && w.eq_ignore_ascii_case("w")));

        let a = begin_preview(&rt, target, "a").await;
        let b = begin_preview(&rt, target, "b").await;
        for (owner, button) in [(&a, MouseButton::Left), (&b, MouseButton::Right)] {
            let r = adapter.execute_steps(
                target, &geom, 2, None, Some(owner), CoordinateMode::TargetPixels,
                &[ActionStep::MouseDown { x: None, y: None, button }], CancellationToken::new(),
            ).await;
            assert_eq!(r, AdapterStepOutcome::Executed { completed_steps: 1 });
        }
        let release = adapter.execute_steps(
            target, &geom, 3, None, Some(&a), CoordinateMode::TargetPixels,
            &[ActionStep::ReleaseAll], CancellationToken::new(),
        ).await;
        assert_eq!(release, AdapterStepOutcome::Executed { completed_steps: 1 });
        assert_eq!(receiver.held_buttons(), [MouseButton::Right]);
        adapter.release_all_inputs().await.unwrap();
        assert!(receiver.held_buttons().is_empty());
        assert!(ops.held_inputs().is_empty());
    }

    #[tokio::test]
    async fn r3_05_batch_mouse_down_wait_move_up_preserves_hold_and_drag_respects_duration() {
        let inst = WindowInstanceId::new(7001, 100, 99999, 1);
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1000,
            height: 800,
        };
        let ops = Arc::new(MockUuWindowOps::new(inst, bounds));
        let topo = Arc::new(MockUuTopology {
            snapshot: SyncMutex::new(make_session_snapshot(inst, bounds)),
            monitors: SyncMutex::new(vec![MonitorRect {
                device_name: Some("DISPLAY1".to_owned()),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                work_area: Some(Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1040,
                }),
                primary: true,
            }]),
        });
        let adapter = UuRemoteDeviceAdapter::with_ops_and_topology(
            Arc::clone(&ops) as Arc<dyn UuWindowOps>,
            Arc::clone(&topo) as Arc<dyn UuTopologyProvider>,
            ExecutionMode::Standard,
        );
        let geom = build_target_geometry_full(
            1000,
            800,
            (1000, 800),
            (0, 0),
            Some(bounds),
            0,
            144.0,
            None,
            1,
        );

        // 1. Multi-step MouseDown -> Wait -> Move -> MouseUp must keep button held during Move.
        let outcome = adapter
            .execute_steps(
                "uu:7001",
                &geom,
                1,
                None,
                None,
                CoordinateMode::TargetPixels,
                &[
                    ActionStep::KeyDown { key: "Control".into() },
                    ActionStep::MouseDown {
                        x: Some(100.0),
                        y: Some(120.0),
                        button: MouseButton::Left,
                    },
                    ActionStep::Wait { duration_ms: 15 },
                    ActionStep::Move { x: 400.0, y: 420.0 },
                    ActionStep::MouseUp {
                        x: Some(400.0),
                        y: Some(420.0),
                        button: MouseButton::Left,
                    },
                    ActionStep::KeyUp { key: "Control".into() },
                ],
                CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(outcome, AdapterStepOutcome::Executed { completed_steps: 6 }),
            "unexpected outcome: {outcome:?}"
        );
        let events = ops.events.lock().clone();
        assert!(ops.held_inputs().is_empty());
        let moved_while_held = events.iter().any(|(ev, held)| {
            matches!(ev, UuInputEvent::MouseMove { x: 400, y: 420 })
                && held.contains(&HeldInput::VirtualKey { vk: 0x11 })
                && held.contains(&HeldInput::MouseButton {
                    button: MouseButton::Left,
                })
        });
        assert!(
            moved_while_held,
            "MouseMove after Wait must keep Left button held: {events:?}"
        );
        let up_count = events
            .iter()
            .filter(|(ev, _)| matches!(ev, UuInputEvent::MouseUp { button: MouseButton::Left }))
            .count();
        assert_eq!(up_count, 1, "must emit exactly one MouseUp");

        // 2. Drag with explicit duration_ms=60 interpolates multiple steps while holding Left.
        ops.events.lock().clear();
        let started = std::time::Instant::now();
        let drag_out = adapter
            .execute_steps(
                "uu:7001",
                &geom,
                2,
                None,
                None,
                CoordinateMode::TargetPixels,
                &[ActionStep::Drag {
                    start_x: 100.0,
                    start_y: 100.0,
                    end_x: 500.0,
                    end_y: 500.0,
                    button: MouseButton::Left,
                    duration_ms: Some(60),
                }],
                CancellationToken::new(),
            )
            .await;
        let elapsed_ms = started.elapsed().as_millis();
        assert!(
            matches!(drag_out, AdapterStepOutcome::Executed { completed_steps: 1 }),
            "drag outcome: {drag_out:?}"
        );
        assert!(
            elapsed_ms >= 35,
            "drag with duration_ms=60 must honor duration (elapsed={elapsed_ms}ms)"
        );
        let drag_events = ops.events.lock().clone();
        let held_moves = drag_events
            .iter()
            .filter(|(ev, held)| {
                matches!(ev, UuInputEvent::MouseMove { .. })
                    && held.contains(&HeldInput::MouseButton {
                        button: MouseButton::Left,
                    })
            })
            .count();
        assert!(
            held_moves >= 3,
            "drag must interpolate >=3 MouseMove segments while holding button, got {held_moves}"
        );
    }

    #[tokio::test]
    async fn r3_08_observe_and_rescue_reject_hwnd_reuse_and_compute_dynamic_monitor_bounds() {
        let inst = WindowInstanceId::new(8001, 200, 55555, 1);
        let offscreen_bounds = Rect {
            x: 3000,
            y: 2000,
            width: 1400,
            height: 900,
        };
        let ops = Arc::new(MockUuWindowOps::new(inst, offscreen_bounds));
        let narrow_monitor = MonitorRect {
            device_name: Some("DISPLAY1".to_owned()),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1024,
                height: 768,
            },
            work_area: Some(Rect {
                x: 0,
                y: 0,
                width: 1024,
                height: 720,
            }),
            primary: true,
        };
        let negative_secondary = MonitorRect {
            device_name: Some("DISPLAY2".to_owned()),
            bounds: Rect {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
            work_area: Some(Rect {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1040,
            }),
            primary: false,
        };
        let topo = Arc::new(MockUuTopology {
            snapshot: SyncMutex::new(make_session_snapshot(inst, offscreen_bounds)),
            monitors: SyncMutex::new(vec![narrow_monitor, negative_secondary]),
        });
        let adapter = UuRemoteDeviceAdapter::with_ops_and_topology(
            Arc::clone(&ops) as Arc<dyn UuWindowOps>,
            Arc::clone(&topo) as Arc<dyn UuTopologyProvider>,
            ExecutionMode::Standard,
        );

        // Bind device -> inst explicitly through production bind_session.
        adapter
            .bind_session(
                "uu-device:dev-1",
                AdapterConnectContext {
                    session_id: Some("hwnd:8001".to_owned()),
                    ..AdapterConnectContext::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("bind session");

        // 1. Rescue on narrow 1024x720 primary monitor must fit inside work area (not hardcoded 1280x800).
        assert!(UuAdapterConfig::default().rescue_target_bounds.is_none());
        let readback = adapter
            .rescue_window_with_readback("hwnd:8001")
            .expect("narrow monitor rescue");
        assert!(
            readback.width <= 1024 && readback.height <= 720,
            "narrow rescue exceeded work area: {readback:?}"
        );
        assert_eq!(adapter.last_rescue_bounds(8001), Some(readback));

        // 2. Rescue window on negative-origin secondary monitor preserves its monitor work area.
        let neg_window = Rect {
            x: -1800,
            y: 100,
            width: 1200,
            height: 800,
        };
        *topo.snapshot.lock() = make_session_snapshot(inst, neg_window);
        *ops.bounds.lock() = neg_window;
        let neg_readback = adapter
            .rescue_window_with_readback("hwnd:8001")
            .expect("negative secondary rescue");
        assert!(
            neg_readback.x >= -1920 && neg_readback.x < 0,
            "expected rescue inside negative secondary monitor, got {neg_readback:?}"
        );
        assert_eq!(adapter.last_rescue_bounds(8001), Some(neg_readback));

        // 3. HWND reuse (same hwnd 8001, different pid/generation) must fail BOTH observe and rescue.
        *ops.live_instance.lock() = Some(WindowInstanceId::new(8001, 999, 88888, 2));
        let obs_err = adapter
            .observe(
                "uu-device:dev-1",
                &ObserveOptions::default(),
                CancellationToken::new(),
            )
            .await
            .expect_err("observe must reject HWND reuse");
        assert!(
            obs_err.to_string().contains("HWND reuse"),
            "observe error: {obs_err}"
        );

        let rescue_err = adapter
            .rescue_window_with_readback("hwnd:8001")
            .expect_err("rescue must reject HWND reuse");
        assert!(
            rescue_err.to_string().contains("HWND reuse"),
            "rescue error: {rescue_err}"
        );
    }
}
