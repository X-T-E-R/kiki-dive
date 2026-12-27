//! NetEase UU Remote / GameViewer Win32 window topology classification.
//!
//! Ported from `kiki-uu-remote/lib/window-topology.mjs:1-210` and
//! `kiki-uu-remote/lib/win32-worker.ps1:344-409` with one hardened addition:
//! every live window carries a [`WindowInstanceId`] containing `(hwnd, pid,
//! process_start_time_100ns, instance_generation)` so a closed and reused HWND
//! can never produce a false binding match.

use cua_contract::Rect;
use serde::{Deserialize, Serialize};

use crate::error::RemoteDriverError;

/// Stable identity for one live window instance.
///
/// Comparing numeric `hwnd` alone is unsafe on Windows because window handles
/// are recycled by the kernel. Including the owning process ID, process
/// creation timestamp (100 ns FILETIME ticks), and a per-instance generation
/// counter defeats HWND reuse.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowInstanceId {
    pub hwnd: isize,
    pub pid: u32,
    #[serde(default)]
    pub process_start_time_100ns: u64,
    #[serde(default)]
    pub instance_generation: u64,
}

impl WindowInstanceId {
    #[must_use]
    pub const fn new(
        hwnd: isize,
        pid: u32,
        process_start_time_100ns: u64,
        instance_generation: u64,
    ) -> Self {
        Self {
            hwnd,
            pid,
            process_start_time_100ns,
            instance_generation,
        }
    }

    #[must_use]
    pub const fn same_hwnd(&self, other: &Self) -> bool {
        self.hwnd == other.hwnd
    }
}

fn default_true() -> bool {
    true
}

/// One enumerated child window of a top-level UU window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawChildWindow {
    pub hwnd: isize,
    #[serde(default)]
    pub class_name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_bounds: Option<Rect>,
}

impl Default for RawChildWindow {
    fn default() -> Self {
        Self {
            hwnd: 0,
            class_name: String::new(),
            title: String::new(),
            visible: true,
            bounds: None,
            client_bounds: None,
        }
    }
}

/// One raw top-level window returned by Win32 enumeration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawUuWindow {
    #[serde(flatten)]
    pub instance: WindowInstanceId,
    #[serde(default)]
    pub class_name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub visible: bool,
    #[serde(default)]
    pub is_iconic: bool,
    #[serde(default)]
    pub dpi: u32,
    pub outer_bounds: Rect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_bounds: Option<Rect>,
    #[serde(default)]
    pub children: Vec<RawChildWindow>,
    /// Authoritative official device<->window association metadata when present
    /// (e.g. reported by the client). Never synthesized from titles or timing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_device_id: Option<String>,
    /// Authoritative official connection-active flag when the window/client
    /// explicitly reports whether its official device session is still active.
    /// `Some(false)` forces existing bindings to expire rather than being reused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_connected: Option<bool>,
}

impl Default for RawUuWindow {
    fn default() -> Self {
        Self {
            instance: WindowInstanceId::default(),
            class_name: String::new(),
            title: String::new(),
            visible: false,
            is_iconic: false,
            dpi: 96,
            outer_bounds: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            client_bounds: None,
            children: Vec::new(),
            official_device_id: None,
            official_connected: None,
        }
    }
}

/// One display monitor with physical bounds and optional work area.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorRect {
    pub bounds: Rect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_area: Option<Rect>,
    #[serde(default)]
    pub primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
}

impl Default for MonitorRect {
    fn default() -> Self {
        Self {
            bounds: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            work_area: None,
            primary: false,
            device_name: None,
        }
    }
}

impl MonitorRect {
    #[must_use]
    pub const fn new(bounds: Rect, work_area: Option<Rect>, primary: bool) -> Self {
        Self {
            bounds,
            work_area,
            primary,
            device_name: None,
        }
    }

    #[must_use]
    pub fn work_area_or_bounds(&self) -> Rect {
        self.work_area.unwrap_or(self.bounds)
    }
}

/// Classified lifecycle state of a UU remote session window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UuWindowState {
    Active,
    Minimized,
    Offscreen,
}

impl UuWindowState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Minimized => "minimized",
            Self::Offscreen => "offscreen",
        }
    }
}

/// Reason a visible top-level window was classified as ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IgnoredWindowReason {
    ToolbarPopup,
    NonQtWindow,
}

impl IgnoredWindowReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolbarPopup => "toolbar_popup",
            Self::NonQtWindow => "non_qt_window",
        }
    }
}

/// A top-level window ignored as a popup toolbar or non-Qt window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IgnoredWindow {
    pub hwnd: isize,
    pub instance: WindowInstanceId,
    pub class_name: String,
    pub title: String,
    pub reason: IgnoredWindowReason,
}

/// UU Remote launcher window (excluded from controllable remote sessions).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifiedLauncher {
    pub hwnd: isize,
    pub instance: WindowInstanceId,
    pub title: String,
    pub class_name: String,
    pub pid: u32,
    pub is_iconic: bool,
    pub offscreen: bool,
    pub outer_bounds: Rect,
}

/// A controllable UU Remote session window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassifiedUuWindow {
    pub id: String,
    pub hwnd: isize,
    pub stage_hwnd: isize,
    pub has_inner_stage: bool,
    pub instance: WindowInstanceId,
    pub pid: u32,
    pub process_start_time_100ns: u64,
    pub label: String,
    pub class_name: String,
    pub state: UuWindowState,
    pub dpi: u32,
    pub scale_factor: f64,
    pub outer_bounds: Rect,
    pub canvas_bounds: Rect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_device_id: Option<String>,
    /// Authoritative official connection-active flag from the window/client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_connected: Option<bool>,
}

/// Classified snapshot of all enumerated UU / GameViewer windows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuTopologySnapshot {
    pub sessions: Vec<ClassifiedUuWindow>,
    pub launchers: Vec<ClassifiedLauncher>,
    pub ignored: Vec<IgnoredWindow>,
}

impl UuTopologySnapshot {
    #[must_use]
    pub fn session_instances(&self) -> Vec<WindowInstanceId> {
        self.sessions.iter().map(|s| s.instance).collect()
    }

    #[must_use]
    pub fn find_session_by_instance(
        &self,
        instance: &WindowInstanceId,
    ) -> Option<&ClassifiedUuWindow> {
        self.sessions.iter().find(|s| s.instance == *instance)
    }

    #[must_use]
    pub fn find_session_by_hwnd(&self, hwnd: isize) -> Option<&ClassifiedUuWindow> {
        self.sessions.iter().find(|s| s.hwnd == hwnd)
    }
}

const LAUNCHER_TITLES: &[&str] = &[
    "uu远程",
    "网易uu远程",
    "gameviewer",
    "uu remote",
    "netease uu remote",
];

/// Default NetEase UU Remote / GameViewer UI executable base names (matching
/// `kiki-uu-remote/lib/win32-worker.ps1:728,747`).
pub const DEFAULT_UU_UI_PROCESS_NAMES: &[&str] = &["GameViewer", "GameViewerLauncher"];

/// Returns `true` when `process_image_or_name` (a full executable path or bare
/// process name) matches an allowed UU Remote UI executable and is NOT a
/// background `*Service*` / `*Server*` process.
///
/// Mirrors `kiki-uu-remote/lib/win32-worker.ps1:728-751` so other Qt5 desktop
/// apps (e.g. WeChat, DingTalk, PixPin) using `Qt5*QWindowIcon` are excluded
/// from UU session enumeration.
#[must_use]
pub fn is_uu_ui_process_name(process_image_or_name: &str, extra_names: &[&str]) -> bool {
    let trimmed = process_image_or_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let file_name = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let stem = if file_name.len() > 4 && file_name[file_name.len() - 4..].eq_ignore_ascii_case(".exe")
    {
        &file_name[..file_name.len() - 4]
    } else {
        file_name
    };
    let lower = stem.to_ascii_lowercase();
    if lower.contains("service") || lower.contains("server") {
        return false;
    }
    DEFAULT_UU_UI_PROCESS_NAMES
        .iter()
        .chain(extra_names.iter())
        .any(|allowed| {
            let allowed = allowed.trim();
            let allowed_stem = if allowed.len() > 4
                && allowed[allowed.len() - 4..].eq_ignore_ascii_case(".exe")
            {
                &allowed[..allowed.len() - 4]
            } else {
                allowed
            };
            !allowed_stem.is_empty() && allowed_stem.eq_ignore_ascii_case(stem)
        })
}

fn matches_qt_class(class_name: &str, suffix: &str) -> bool {
    let bytes = class_name.as_bytes();
    if bytes.len() < 2 + 1 + suffix.len() {
        return false;
    }
    if !bytes.first().is_some_and(|b| b.eq_ignore_ascii_case(&b'Q'))
        || !bytes.get(1).is_some_and(|b| b.eq_ignore_ascii_case(&b't'))
    {
        return false;
    }
    let mut idx = 2;
    let digit_start = idx;
    while let Some(b) = bytes.get(idx) {
        if !b.is_ascii_digit() {
            break;
        }
        idx += 1;
    }
    if idx == digit_start {
        return false;
    }
    class_name
        .get(idx..)
        .is_some_and(|rest| rest.eq_ignore_ascii_case(suffix))
}

/// Matches `^Qt\d+QWindowIcon$` (case-insensitive), the GameViewer main window class.
#[must_use]
pub fn is_qt_main_window_class(class_name: &str) -> bool {
    matches_qt_class(class_name, "QWindowIcon")
}

/// Matches `^Qt\d+QWindowToolSaveBits$` (case-insensitive), popup toolbars.
#[must_use]
pub fn is_qt_popup_toolbar_class(class_name: &str) -> bool {
    matches_qt_class(class_name, "QWindowToolSaveBits")
}

/// Matches `^(?:Chrome_WidgetWin_\d+|Chrome_RenderWidgetHostHWND)$` (case-insensitive).
#[must_use]
pub fn is_chrome_embed_class(class_name: &str) -> bool {
    if class_name.eq_ignore_ascii_case("Chrome_RenderWidgetHostHWND") {
        return true;
    }
    const PREFIX: &str = "Chrome_WidgetWin_";
    class_name
        .get(..PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
        && class_name.get(PREFIX.len()..).is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
        })
}

fn rect_intersection_area(a: Rect, b: Rect) -> u64 {
    let left = i64::from(a.x).max(i64::from(b.x));
    let top = i64::from(a.y).max(i64::from(b.y));
    let right =
        (i64::from(a.x) + i64::from(a.width)).min(i64::from(b.x) + i64::from(b.width));
    let bottom =
        (i64::from(a.y) + i64::from(a.height)).min(i64::from(b.y) + i64::from(b.height));
    if right <= left || bottom <= top {
        return 0;
    }
    u64::try_from((right - left).saturating_mul(bottom - top)).unwrap_or(u64::MAX)
}

/// Returns true when a window has less than 8% visible overlap with every
/// monitor AND less than a 96 px header strip overlapping any monitor.
#[must_use]
pub fn is_window_offscreen(outer: Rect, monitors: &[MonitorRect]) -> bool {
    if outer.width == 0 || outer.height == 0 || monitors.is_empty() {
        return false;
    }
    let win_area = u64::from(outer.width)
        .saturating_mul(u64::from(outer.height))
        .max(1);

    let header_height = outer.height.min(96);
    let header_strip = Rect {
        x: outer.x,
        y: outer.y,
        width: outer.width,
        height: header_height,
    };

    let mut max_overlap_area: u64 = 0;
    let mut max_header_overlap_width: u64 = 0;
    for mon in monitors {
        let bounds = mon.bounds;
        if bounds.width == 0 || bounds.height == 0 {
            continue;
        }
        max_overlap_area = max_overlap_area.max(rect_intersection_area(outer, bounds));

        let h_left = i64::from(header_strip.x).max(i64::from(bounds.x));
        let h_right = (i64::from(header_strip.x) + i64::from(header_strip.width))
            .min(i64::from(bounds.x) + i64::from(bounds.width));
        let h_top = i64::from(header_strip.y).max(i64::from(bounds.y));
        let h_bottom = (i64::from(header_strip.y) + i64::from(header_strip.height))
            .min(i64::from(bounds.y) + i64::from(bounds.height));
        if h_right > h_left && h_bottom > h_top {
            if let Ok(width) = u64::try_from(h_right - h_left) {
                max_header_overlap_width = max_header_overlap_width.max(width);
            }
        }
    }

    if max_overlap_area == 0 {
        return true;
    }
    let overlap_ratio = max_overlap_area as f64 / win_area as f64;
    overlap_ratio < 0.08 && max_header_overlap_width < 96
}

/// Computes a cascade placement inside the primary monitor work area so an
/// offscreen or minimized UU window can be rescued without going topmost or
/// activating it.
#[must_use]
pub fn compute_rescue_bounds(outer: Rect, primary_work_area: Rect, index: usize) -> Rect {
    let work_area = if primary_work_area.width == 0 || primary_work_area.height == 0 {
        Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }
    } else {
        primary_work_area
    };
    let work_w = i64::from(work_area.width);
    let work_h = i64::from(work_area.height);

    let base_width = if outer.width > 120 {
        i64::from(outer.width)
    } else {
        1280
    };
    let base_height = if outer.height > 120 {
        i64::from(outer.height)
    } else {
        800
    };

    let width = 320_i64
        .max(base_width.min(work_w - 32))
        .min(work_w.max(1));
    let height = 240_i64
        .max(base_height.min(work_h - 32))
        .min(work_h.max(1));

    let cascade = i64::try_from(index % 6).unwrap_or(0) * 28;
    let x_off = ((work_w - width) / 2 + cascade).max(16).clamp(
        0,
        (work_w - width).max(0),
    );
    let y_off = ((work_h - height) / 2 + cascade).max(16).clamp(
        0,
        (work_h - height).max(0),
    );

    let x = i64::from(work_area.x) + x_off;
    let y = i64::from(work_area.y) + y_off;

    Rect {
        x: i32::try_from(x).unwrap_or(work_area.x),
        y: i32::try_from(y).unwrap_or(work_area.y),
        width: u32::try_from(width).unwrap_or(work_area.width),
        height: u32::try_from(height).unwrap_or(work_area.height),
    }
}

fn child_preferred_bounds(child: &RawChildWindow) -> Option<Rect> {
    child.client_bounds.or(child.bounds)
}

/// Selects the visible inner Qt stage child, preferring a `gameviewer`-titled
/// stage when present and otherwise the largest qualifying >= 64x64 client area.
#[must_use]
pub fn select_inner_stage_child(children: &[RawChildWindow]) -> Option<&RawChildWindow> {
    let mut candidates: Vec<&RawChildWindow> = Vec::new();
    for child in children {
        if !child.visible {
            continue;
        }
        if !is_qt_main_window_class(&child.class_name) {
            continue;
        }
        let Some(bounds) = child_preferred_bounds(child) else {
            continue;
        };
        if bounds.width >= 64 && bounds.height >= 64 {
            candidates.push(child);
        }
    }
    if candidates.is_empty() {
        return None;
    }
    let gameviewer_titled: Vec<&RawChildWindow> = candidates
        .iter()
        .copied()
        .filter(|child| child.title.trim().to_lowercase() == "gameviewer")
        .collect();
    let pool = if gameviewer_titled.is_empty() {
        candidates
    } else {
        gameviewer_titled
    };
    let mut best = *pool.first()?;
    let mut best_area = child_preferred_bounds(best)
        .map(|b| u64::from(b.width) * u64::from(b.height))
        .unwrap_or(0);
    for &item in pool.iter().skip(1) {
        let area = child_preferred_bounds(item)
            .map(|b| u64::from(b.width) * u64::from(b.height))
            .unwrap_or(0);
        if area > best_area {
            best = item;
            best_area = area;
        }
    }
    Some(best)
}

/// Classifies enumerated top-level GameViewer windows into launcher, active /
/// minimized / offscreen remote desktop sessions, and ignored floating toolbars.
#[must_use]
pub fn classify_uu_windows(raw: &[RawUuWindow], monitors: &[MonitorRect]) -> UuTopologySnapshot {
    let mut sessions = Vec::new();
    let mut launchers = Vec::new();
    let mut ignored = Vec::new();

    for win in raw {
        if win.instance.hwnd == 0 {
            continue;
        }
        let hwnd = win.instance.hwnd;
        let class_name = win.class_name.as_str();
        let title = win.title.trim();
        let outer = win.outer_bounds;
        let is_iconic =
            win.is_iconic || (outer.x <= -30000 && outer.y <= -30000);
        let visible = win.visible;

        if !visible && !is_iconic {
            continue;
        }

        if is_qt_popup_toolbar_class(class_name) {
            ignored.push(IgnoredWindow {
                hwnd,
                instance: win.instance,
                class_name: class_name.to_owned(),
                title: title.to_owned(),
                reason: IgnoredWindowReason::ToolbarPopup,
            });
            continue;
        }

        if !is_qt_main_window_class(class_name) {
            ignored.push(IgnoredWindow {
                hwnd,
                instance: win.instance,
                class_name: class_name.to_owned(),
                title: title.to_owned(),
                reason: IgnoredWindowReason::NonQtWindow,
            });
            continue;
        }

        let has_embedded_chromium = win
            .children
            .iter()
            .any(|child| is_chrome_embed_class(&child.class_name));
        let normalized_title = title.to_lowercase();
        let is_launcher_by_title = LAUNCHER_TITLES.iter().any(|t| *t == normalized_title);

        if has_embedded_chromium || is_launcher_by_title || title.is_empty() {
            let offscreen = !is_iconic && is_window_offscreen(outer, monitors);
            launchers.push(ClassifiedLauncher {
                hwnd,
                instance: win.instance,
                title: if title.is_empty() {
                    "UU Remote".to_owned()
                } else {
                    title.to_owned()
                },
                class_name: class_name.to_owned(),
                pid: win.instance.pid,
                is_iconic,
                offscreen,
                outer_bounds: outer,
            });
            continue;
        }

        let stage_child = select_inner_stage_child(&win.children);
        let fallback_client = win
            .client_bounds
            .filter(|c| c.width > 0 && c.height > 0)
            .unwrap_or(outer);
        let raw_stage_bounds = stage_child
            .and_then(child_preferred_bounds)
            .unwrap_or(fallback_client);

        let canvas_bounds = Rect {
            x: raw_stage_bounds.x,
            y: raw_stage_bounds.y,
            width: raw_stage_bounds.width,
            height: raw_stage_bounds.height,
        };

        let state = if is_iconic {
            UuWindowState::Minimized
        } else if is_window_offscreen(outer, monitors) {
            UuWindowState::Offscreen
        } else {
            UuWindowState::Active
        };

        let dpi = if win.dpi > 0 { win.dpi } else { 96 };
        let scale_factor = ((f64::from(dpi) / 96.0) * 100.0).round() / 100.0;

        sessions.push(ClassifiedUuWindow {
            id: format!("uu:{hwnd}"),
            hwnd,
            stage_hwnd: stage_child.map_or(hwnd, |child| child.hwnd),
            has_inner_stage: stage_child.is_some(),
            instance: win.instance,
            pid: win.instance.pid,
            process_start_time_100ns: win.instance.process_start_time_100ns,
            label: title.to_owned(),
            class_name: class_name.to_owned(),
            state,
            dpi,
            scale_factor,
            outer_bounds: outer,
            canvas_bounds,
            official_device_id: win.official_device_id.clone(),
            official_connected: win.official_connected,
        });
    }

    UuTopologySnapshot {
        sessions,
        launchers,
        ignored,
    }
}

// ---------------------------------------------------------------------------
// Windows live enumeration
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win32_impl {
    use std::collections::{HashMap, HashSet};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HWND, LPARAM, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        ClientToScreen, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GetClassNameW, GetClientRect, GetWindowRect,
        GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    };

    use super::{
        MonitorRect, RawChildWindow, RawUuWindow, WindowInstanceId, is_qt_main_window_class,
        is_uu_ui_process_name,
    };
    use crate::error::RemoteDriverError;
    use cua_contract::Rect;

    const MONITORINFOF_PRIMARY: u32 = 1;

    #[derive(Clone, Copy)]
    struct TrackedInstance {
        pid: u32,
        process_start_time_100ns: u64,
        instance_generation: u64,
    }

    static INSTANCE_TRACKER: OnceLock<Mutex<HashMap<isize, TrackedInstance>>> = OnceLock::new();
    static NEXT_INSTANCE_GENERATION: AtomicU64 = AtomicU64::new(1);

    fn tracker_lock() -> &'static Mutex<HashMap<isize, TrackedInstance>> {
        INSTANCE_TRACKER.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn next_generation() -> u64 {
        NEXT_INSTANCE_GENERATION.fetch_add(1, Ordering::Relaxed)
    }

    fn read_window_class(hwnd: HWND) -> String {
        let mut buf = [0u16; 256];
        // SAFETY: `buf` is a valid writable UTF-16 buffer; `GetClassNameW` writes at most
        // `buf.len()` code units and returns the count actually written.
        let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if len <= 0 {
            return String::new();
        }
        let len = (len as usize).min(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn read_window_title(hwnd: HWND) -> String {
        let mut buf = [0u16; 512];
        // SAFETY: `buf` is a valid writable UTF-16 buffer; `GetWindowTextW` writes at most
        // `buf.len()` code units and returns the count actually written.
        let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if len <= 0 {
            return String::new();
        }
        let len = (len as usize).min(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn rect_from_win32(rect: RECT) -> Rect {
        Rect {
            x: rect.left,
            y: rect.top,
            width: rect.right.saturating_sub(rect.left).max(0) as u32,
            height: rect.bottom.saturating_sub(rect.top).max(0) as u32,
        }
    }

    fn window_outer_bounds(hwnd: HWND) -> Option<Rect> {
        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid out pointer for `GetWindowRect`.
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return None;
        }
        Some(rect_from_win32(rect))
    }

    fn window_client_screen_bounds(hwnd: HWND) -> Option<Rect> {
        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid out pointer for `GetClientRect`.
        if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
            return None;
        }
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: `point` is a valid in/out POINT initialized to the client origin.
        if unsafe { ClientToScreen(hwnd, &mut point) } == 0 {
            return None;
        }
        Some(Rect {
            x: point.x,
            y: point.y,
            width: rect.right.saturating_sub(rect.left).max(0) as u32,
            height: rect.bottom.saturating_sub(rect.top).max(0) as u32,
        })
    }

    fn safe_dpi(hwnd: HWND) -> u32 {
        // SAFETY: `GetDpiForWindow` only reads DPI metadata for a window handle and
        // returns 0 for invalid handles.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        if dpi > 0 { dpi } else { 96 }
    }

    struct ProcessMeta {
        start_time_100ns: u64,
        image_path: Option<String>,
    }

    fn query_process_meta(pid: u32) -> ProcessMeta {
        if pid == 0 {
            return ProcessMeta {
                start_time_100ns: 0,
                image_path: None,
            };
        }
        // SAFETY: `OpenProcess` requests only limited query access for `pid` and does not
        // dereference user memory.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return ProcessMeta {
                start_time_100ns: 0,
                image_path: None,
            };
        }
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: All four FILETIME out pointers are valid stack values for the duration
        // of `GetProcessTimes`; `handle` came from a successful `OpenProcess`.
        let time_ok = unsafe {
            GetProcessTimes(
                handle,
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        let start_time_100ns = if time_ok != 0 {
            (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime)
        } else {
            0
        };

        let mut img_buf = [0u16; 1024];
        let mut img_len = img_buf.len() as u32;
        // SAFETY: `img_buf` is a valid writable UTF-16 buffer of length `img_len`;
        // `QueryFullProcessImageNameW` writes at most `img_len` code units and updates `img_len`.
        let name_ok = unsafe {
            QueryFullProcessImageNameW(handle, 0, img_buf.as_mut_ptr(), &mut img_len)
        };
        let image_path = if name_ok != 0 && img_len > 0 {
            let len = (img_len as usize).min(img_buf.len());
            Some(String::from_utf16_lossy(&img_buf[..len]))
        } else {
            None
        };

        // SAFETY: `handle` was returned by `OpenProcess` and is closed exactly once here.
        unsafe {
            CloseHandle(handle);
        }
        ProcessMeta {
            start_time_100ns,
            image_path,
        }
    }

    fn process_start_time_100ns(pid: u32) -> u64 {
        query_process_meta(pid).start_time_100ns
    }

    struct EnumContext<'a> {
        windows: Vec<RawUuWindow>,
        extra_process_names: &'a [&'a str],
        pid_cache: HashMap<u32, (u64, bool)>,
    }

    unsafe extern "system" fn enum_child_window_proc(
        hwnd: HWND,
        lparam: LPARAM,
    ) -> windows_sys::core::BOOL {
        if lparam == 0 {
            return 1;
        }
        // SAFETY: `lparam` is the live `*mut Vec<RawChildWindow>` passed by
        // `enumerate_children` for the duration of this synchronous `EnumChildWindows` call.
        let children = unsafe { &mut *(lparam as *mut Vec<RawChildWindow>) };
        let child_hwnd = hwnd as isize;
        // SAFETY: `IsWindowVisible` only inspects window state for a handle value.
        let visible = unsafe { IsWindowVisible(hwnd) } != 0;
        children.push(RawChildWindow {
            hwnd: child_hwnd,
            class_name: read_window_class(hwnd),
            title: read_window_title(hwnd),
            visible,
            bounds: window_outer_bounds(hwnd),
            client_bounds: window_client_screen_bounds(hwnd),
        });
        1
    }

    fn enumerate_children(parent: HWND) -> Vec<RawChildWindow> {
        let mut children: Vec<RawChildWindow> = Vec::new();
        let ptr = (&mut children as *mut Vec<RawChildWindow>) as LPARAM;
        // SAFETY: `EnumChildWindows` invokes `enum_child_window_proc` synchronously with
        // `ptr` pointing at `children`, which lives until the call returns.
        unsafe {
            EnumChildWindows(parent, Some(enum_child_window_proc), ptr);
        }
        children
    }

    unsafe extern "system" fn enum_top_window_proc(
        hwnd: HWND,
        lparam: LPARAM,
    ) -> windows_sys::core::BOOL {
        if lparam == 0 || hwnd.is_null() {
            return 1;
        }
        // SAFETY: `IsWindowVisible` / `IsIconic` only inspect window state for a handle value.
        let (visible, iconic) = unsafe { (IsWindowVisible(hwnd) != 0, IsIconic(hwnd) != 0) };
        if !visible && !iconic {
            return 1;
        }
        let mut pid = 0u32;
        // SAFETY: `pid` is a valid out pointer; an invalid hwnd writes 0.
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid == 0 {
            return 1;
        }
        // SAFETY: `lparam` is the live `*mut EnumContext` passed by
        // `enumerate_live_uu_windows_for_processes_sys` for this synchronous `EnumWindows` call.
        let ctx = unsafe { &mut *(lparam as *mut EnumContext<'_>) };
        let extra_names = ctx.extra_process_names;
        let (start_time, is_uu_proc) = *ctx.pid_cache.entry(pid).or_insert_with(|| {
            let meta = query_process_meta(pid);
            let allowed = meta
                .image_path
                .as_deref()
                .is_some_and(|img| is_uu_ui_process_name(img, extra_names));
            (meta.start_time_100ns, allowed)
        });
        if !is_uu_proc {
            return 1;
        }

        let Some(outer_bounds) = window_outer_bounds(hwnd) else {
            return 1;
        };
        let class_name = read_window_class(hwnd);
        let title = read_window_title(hwnd);
        let dpi = safe_dpi(hwnd);
        let client_bounds = window_client_screen_bounds(hwnd);
        let children = if is_qt_main_window_class(&class_name) {
            enumerate_children(hwnd)
        } else {
            Vec::new()
        };
        ctx.windows.push(RawUuWindow {
            instance: WindowInstanceId {
                hwnd: hwnd as isize,
                pid,
                process_start_time_100ns: start_time,
                instance_generation: 0,
            },
            class_name,
            title,
            visible,
            is_iconic: iconic,
            dpi,
            outer_bounds,
            client_bounds,
            children,
            official_device_id: None,
            official_connected: None,
        });
        1
    }

    fn assign_instance_generations(raw: &mut [RawUuWindow]) {
        let mut tracker = tracker_lock().lock().unwrap_or_else(|p| p.into_inner());
        let current_hwnds: HashSet<isize> = raw.iter().map(|w| w.instance.hwnd).collect();
        for win in raw.iter_mut() {
            let hwnd = win.instance.hwnd;
            let pid = win.instance.pid;
            let start = win.instance.process_start_time_100ns;
            let generation = match tracker.get(&hwnd) {
                Some(entry) if entry.pid == pid && entry.process_start_time_100ns == start => {
                    entry.instance_generation
                }
                _ => {
                    let generation = next_generation();
                    tracker.insert(
                        hwnd,
                        TrackedInstance {
                            pid,
                            process_start_time_100ns: start,
                            instance_generation: generation,
                        },
                    );
                    generation
                }
            };
            win.instance.instance_generation = generation;
        }
        tracker.retain(|hwnd, _| current_hwnds.contains(hwnd));
    }

    /// Enumerates visibly live (or iconic) top-level Win32 windows belonging to
    /// NetEase UU Remote / GameViewer UI processes (plus any `extra_process_names`)
    /// with full [`WindowInstanceId`] metadata and child windows.
    pub fn enumerate_live_uu_windows_for_processes_sys(
        extra_process_names: &[&str],
    ) -> Result<Vec<RawUuWindow>, RemoteDriverError> {
        let mut ctx = EnumContext {
            windows: Vec::new(),
            extra_process_names,
            pid_cache: HashMap::new(),
        };
        let ptr = (&mut ctx as *mut EnumContext<'_>) as LPARAM;
        // SAFETY: `EnumWindows` invokes `enum_top_window_proc` synchronously with `ptr`
        // pointing at `ctx`, which remains alive for the call duration.
        let ok = unsafe { EnumWindows(Some(enum_top_window_proc), ptr) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(RemoteDriverError::ExecutionFailed(format!(
                "EnumWindows failed: {err}"
            )));
        }
        assign_instance_generations(&mut ctx.windows);
        Ok(ctx.windows)
    }

    pub fn enumerate_live_uu_windows_sys() -> Result<Vec<RawUuWindow>, RemoteDriverError> {
        enumerate_live_uu_windows_for_processes_sys(&[])
    }

    /// Queries the live [`WindowInstanceId`] for a single window handle, issuing a
    /// fresh generation if the numeric HWND was reused by a different process or
    /// process creation time.
    pub fn live_window_instance_sys(hwnd: isize) -> Option<WindowInstanceId> {
        if hwnd == 0 {
            return None;
        }
        let native = hwnd as HWND;
        // SAFETY: `IsWindow` validates a handle value without dereferencing it.
        if unsafe { IsWindow(native) } == 0 {
            return None;
        }
        let mut pid = 0u32;
        // SAFETY: `pid` is a valid out pointer; invalid hwnd writes 0.
        unsafe {
            GetWindowThreadProcessId(native, &mut pid);
        }
        if pid == 0 {
            return None;
        }
        let start = process_start_time_100ns(pid);
        let mut tracker = tracker_lock().lock().unwrap_or_else(|p| p.into_inner());
        let generation = match tracker.get(&hwnd) {
            Some(entry) if entry.pid == pid && entry.process_start_time_100ns == start => {
                entry.instance_generation
            }
            _ => {
                let generation = next_generation();
                tracker.insert(
                    hwnd,
                    TrackedInstance {
                        pid,
                        process_start_time_100ns: start,
                        instance_generation: generation,
                    },
                );
                generation
            }
        };
        Some(WindowInstanceId {
            hwnd,
            pid,
            process_start_time_100ns: start,
            instance_generation: generation,
        })
    }

    unsafe extern "system" fn enum_monitor_proc(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> windows_sys::core::BOOL {
        if lparam == 0 {
            return 1;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT::default(),
            rcWork: RECT::default(),
            dwFlags: 0,
        };
        // SAFETY: `info` is a valid initialized MONITORINFO with cbSize set, and
        // `GetMonitorInfoW` writes into it only for the synchronous callback duration.
        if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return 1;
        }
        // SAFETY: `lparam` is the live `*mut Vec<MonitorRect>` passed by
        // `enumerate_live_monitors_sys` for the duration of the synchronous call.
        let monitors = unsafe { &mut *(lparam as *mut Vec<MonitorRect>) };
        monitors.push(MonitorRect {
            bounds: rect_from_win32(info.rcMonitor),
            work_area: Some(rect_from_win32(info.rcWork)),
            primary: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
            device_name: None,
        });
        1
    }

    /// Enumerates live displays with physical bounds and work areas.
    pub fn enumerate_live_monitors_sys() -> Result<Vec<MonitorRect>, RemoteDriverError> {
        let mut monitors: Vec<MonitorRect> = Vec::new();
        let ptr = (&mut monitors as *mut Vec<MonitorRect>) as LPARAM;
        // SAFETY: `EnumDisplayMonitors` invokes `enum_monitor_proc` synchronously with
        // `ptr` pointing at `monitors`, which lives until the call returns.
        let ok = unsafe {
            EnumDisplayMonitors(null_mut(), null(), Some(enum_monitor_proc), ptr)
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(RemoteDriverError::ExecutionFailed(format!(
                "EnumDisplayMonitors failed: {err}"
            )));
        }
        Ok(monitors)
    }
}

/// Enumerates live Win32 top-level UU Remote / GameViewer UI windows with full
/// [`WindowInstanceId`] metadata.
#[cfg(windows)]
pub fn enumerate_live_uu_windows() -> Result<Vec<RawUuWindow>, RemoteDriverError> {
    win32_impl::enumerate_live_uu_windows_sys()
}

/// Enumerates live Win32 top-level UU Remote UI windows, additionally allowing
/// caller-supplied `extra_process_names` alongside [`DEFAULT_UU_UI_PROCESS_NAMES`].
#[cfg(windows)]
pub fn enumerate_live_uu_windows_for_processes(
    extra_process_names: &[&str],
) -> Result<Vec<RawUuWindow>, RemoteDriverError> {
    win32_impl::enumerate_live_uu_windows_for_processes_sys(extra_process_names)
}

/// Enumerates live Win32 monitors with physical bounds and work areas.
#[cfg(windows)]
pub fn enumerate_live_monitors() -> Result<Vec<MonitorRect>, RemoteDriverError> {
    win32_impl::enumerate_live_monitors_sys()
}

/// Returns the live [`WindowInstanceId`] for `hwnd`, or `None` if the window no
/// longer exists. On non-Windows platforms this returns `None`.
#[cfg(windows)]
pub fn live_window_instance(hwnd: isize) -> Option<WindowInstanceId> {
    win32_impl::live_window_instance_sys(hwnd)
}

/// Non-Windows stub: Win32 enumeration is unavailable.
#[cfg(not(windows))]
pub fn enumerate_live_uu_windows() -> Result<Vec<RawUuWindow>, RemoteDriverError> {
    Err(RemoteDriverError::Unsupported(
        "Win32 UU window enumeration is only supported on Windows".to_owned(),
    ))
}

/// Non-Windows stub: Win32 enumeration is unavailable.
#[cfg(not(windows))]
pub fn enumerate_live_uu_windows_for_processes(
    _extra_process_names: &[&str],
) -> Result<Vec<RawUuWindow>, RemoteDriverError> {
    Err(RemoteDriverError::Unsupported(
        "Win32 UU window enumeration is only supported on Windows".to_owned(),
    ))
}

/// Non-Windows stub: Win32 monitor enumeration is unavailable.
#[cfg(not(windows))]
pub fn enumerate_live_monitors() -> Result<Vec<MonitorRect>, RemoteDriverError> {
    Err(RemoteDriverError::Unsupported(
        "Win32 monitor enumeration is only supported on Windows".to_owned(),
    ))
}

/// Non-Windows stub: no live Win32 window instances exist.
#[cfg(not(windows))]
pub fn live_window_instance(_hwnd: isize) -> Option<WindowInstanceId> {
    None
}
