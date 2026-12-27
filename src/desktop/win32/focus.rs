//! Win32 visible-window enumeration and exact-HWND activation.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT},
    Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    UI::HiDpi::GetDpiForWindow,
    UI::WindowsAndMessaging::{
        EnumWindows, GetForegroundWindow, GetPropW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed, SW_RESTORE,
        SetForegroundWindow, ShowWindowAsync,
    },
};

use super::{DesktopError, PILL_PROPERTY, window_class};
use crate::desktop::focus::{FocusCandidate, executable_basename};
#[cfg(feature = "byok")]
use super::{enumerate_monitors, launch_app};
#[cfg(feature = "byok")]
use crate::desktop::focus::{FocusMatch, monitor_fractional_bounds, pick_focus_window};
#[cfg(feature = "byok")]
use cua_contract::{
    DesktopDirectOutcome, DirectActionError, DirectEvidenceItem, DirectWindowInfo, SettleOutcome,
    WindowStateAction,
};
#[cfg(feature = "byok")]
use tokio_util::sync::CancellationToken;

#[cfg(feature = "byok")]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PostMessageW, SW_MAXIMIZE, SW_MINIMIZE, SWP_NOACTIVATE, SWP_NOZORDER,
    SetWindowPos, WM_CLOSE,
};

const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const FOREGROUND_SETTLE_TIMEOUT: Duration = Duration::from_millis(150);
const FOREGROUND_SETTLE_POLL: Duration = Duration::from_millis(10);

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    hr == 0 && cloaked != 0
}

pub(super) fn window_process_name(hwnd: HWND) -> Option<String> {
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut buffer = vec![0u16; 1024];
    let mut len = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 || len == 0 {
        return None;
    }
    let full_path = String::from_utf16_lossy(&buffer[..len as usize]);
    executable_basename(&full_path)
}

/// Pure classification inputs for one Win32 top-level window so enumeration
/// filtering is unit-testable without real GUI windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowFilterInput {
    pub visible: bool,
    pub minimized: bool,
    pub cloaked: bool,
    pub is_own_pill: bool,
    pub has_title: bool,
    pub has_process_identity: bool,
    pub has_class_identity: bool,
    pub width: u32,
    pub height: u32,
}

impl WindowFilterInput {
    /// Single shared inclusion predicate for all window enumeration paths:
    /// - Excludes this app's own `DeskDive.Pill` overlay window.
    /// - Excludes DWM-cloaked (suspended UWP / background) windows.
    /// - Includes normal visible top-level windows and minimized windows.
    /// - Keeps untitled windows when they have real process/class identity and
    ///   non-empty bounds; excludes zero-area invisible helper windows.
    pub fn include(&self) -> bool {
        if self.is_own_pill || self.cloaked {
            return false;
        }
        if !self.visible && !self.minimized {
            return false;
        }
        if !self.has_title {
            let has_identity = self.has_process_identity || self.has_class_identity;
            let has_bounds = self.width > 0 && self.height > 0;
            return has_identity && has_bounds;
        }
        true
    }
}

/// Maps `IsIconic`/`IsZoomed` flags to the wire window state label.
pub fn window_state_label(minimized: bool, maximized: bool) -> &'static str {
    if minimized {
        "minimized"
    } else if maximized {
        "maximized"
    } else {
        "normal"
    }
}

/// Unconditional Win32 top-level window snapshot with real OS bounds, UIPI
/// elevation status, state, and per-window DPI scale.
#[derive(Clone, Debug, PartialEq)]
pub struct Win32WindowSnapshot {
    pub hwnd: isize,
    pub id: String,
    pub title: String,
    pub process: Option<String>,
    pub class: Option<String>,
    pub bounds: crate::desktop::Rect,
    pub state: &'static str,
    pub visible: bool,
    pub minimized: bool,
    pub elevated: bool,
    pub dpi_scale: f32,
}

struct CollectedWindow {
    hwnd: HWND,
    title: String,
    process: Option<String>,
    class: Option<String>,
    bounds: crate::desktop::Rect,
    state: &'static str,
    visible: bool,
    minimized: bool,
}

fn window_title(hwnd: HWND) -> Option<String> {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return None;
    }
    let mut title_buf = vec![0u16; len as usize + 1];
    let written = unsafe { GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32) };
    (written > 0).then(|| String::from_utf16_lossy(&title_buf[..written as usize]))
}

fn collect_window(hwnd: HWND) -> Option<CollectedWindow> {
    let visible = unsafe { IsWindowVisible(hwnd) != 0 };
    let minimized = unsafe { IsIconic(hwnd) != 0 };
    let maximized = unsafe { IsZoomed(hwnd) != 0 };
    let cloaked = is_window_cloaked(hwnd);
    let is_own_pill = !unsafe { GetPropW(hwnd, PILL_PROPERTY) }.is_null();
    let title = window_title(hwnd);
    let process = window_process_name(hwnd);
    let class = window_class(hwnd);
    let mut raw = RECT::default();
    let has_rect = unsafe { GetWindowRect(hwnd, &mut raw) } != 0;
    let bounds = if has_rect {
        raw_rect(raw)
    } else {
        crate::desktop::Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }
    };
    let filter = WindowFilterInput {
        visible,
        minimized,
        cloaked,
        is_own_pill,
        has_title: title.as_deref().is_some_and(|t| !t.is_empty()),
        has_process_identity: process.as_deref().is_some_and(|p| !p.trim().is_empty()),
        has_class_identity: class.as_deref().is_some_and(|c| !c.trim().is_empty()),
        width: bounds.width,
        height: bounds.height,
    };
    if !filter.include() {
        return None;
    }
    Some(CollectedWindow {
        hwnd,
        title: title.unwrap_or_default(),
        process,
        class,
        bounds,
        state: window_state_label(minimized, maximized),
        visible,
        minimized,
    })
}

/// Single shared Win32 top-level enumeration used by both `list_windows`
/// (`FocusCandidate`) and Form B detailed window operations.
fn collect_visible_windows_sync() -> Result<Vec<CollectedWindow>, DesktopError> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> i32 {
        if let Some(window) = collect_window(hwnd) {
            unsafe { &mut *(data as *mut Vec<CollectedWindow>) }.push(window);
        }
        1
    }

    let mut out = Vec::new();
    let ok = unsafe { EnumWindows(Some(collect), (&raw mut out) as LPARAM) };
    if ok == 0 {
        return Err(DesktopError::Backend(format!(
            "EnumWindows failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(out)
}

fn raw_rect(raw: RECT) -> crate::desktop::Rect {
    crate::desktop::Rect {
        x: raw.left,
        y: raw.top,
        width: raw.right.abs_diff(raw.left),
        height: raw.bottom.abs_diff(raw.top),
    }
}

fn enumerate_visible_windows() -> Result<Vec<FocusCandidate>, DesktopError> {
    Ok(collect_visible_windows_sync()?
        .into_iter()
        .map(|window| FocusCandidate {
            id: format!("{:p}", window.hwnd),
            title: window.title,
            app: window.process,
            class: window.class,
        })
        .collect())
}

fn parse_hwnd_id(id: &str) -> Option<usize> {
    let trimmed = id.trim();
    let value = if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        usize::from_str_radix(hex, 16).ok()?
    } else {
        trimmed.parse::<usize>().ok()?
    };
    (value != 0).then_some(value)
}

fn activate_hwnd(raw: usize, id: &str, cancelled: &AtomicBool) -> Result<bool, DesktopError> {
    let hwnd = raw as HWND;
    if cancelled.load(Ordering::Acquire) {
        return Err(DesktopError::Cancelled);
    }
    unsafe {
        if IsWindow(hwnd) == 0 {
            return Err(DesktopError::Backend(format!(
                "focus_window failed: window {id} is no longer open"
            )));
        }
        if IsIconic(hwnd) != 0 {
            ShowWindowAsync(hwnd, SW_RESTORE);
        }
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(DesktopError::Cancelled);
    }
    // A background process may only take the foreground under the rules
    // documented for SetForegroundWindow; a long-lived MCP or daemon process
    // usually keeps that right for its first activation only. A refusal is
    // therefore not fatal: report `Ok(false)` so the caller can fall back to
    // its native activation path, and let exact-ID verification decide.
    unsafe {
        SetForegroundWindow(hwnd);
    }
    // SetForegroundWindow can settle asynchronously (and occasionally reports
    // a refusal for a window that still comes to the front), so wait briefly
    // for the foreground handle to reflect the target before deciding.
    let deadline = Instant::now() + FOREGROUND_SETTLE_TIMEOUT;
    while unsafe { GetForegroundWindow() } != hwnd && Instant::now() < deadline {
        if cancelled.load(Ordering::Acquire) {
            return Err(DesktopError::Cancelled);
        }
        std::thread::sleep(FOREGROUND_SETTLE_POLL);
    }
    Ok(unsafe { GetForegroundWindow() } == hwnd)
}

pub(super) async fn list_windows() -> Result<Option<Vec<FocusCandidate>>, DesktopError> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancelled.clone());
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        if !tx.is_closed() && !cancelled.load(Ordering::Acquire) {
            let _ = tx.send(enumerate_visible_windows());
        }
    });
    let windows = rx.await.map_err(|error| DesktopError::Backend(error.to_string()))??;
    Ok(Some(windows))
}

/// Parse a canonical Win32 window ID (`0x...`, decimal, or `local:window:<id>`).
#[must_use]
pub fn parse_window_hwnd(id: &str) -> Option<isize> {
    let trimmed = id.trim();
    let raw = trimmed
        .strip_prefix("local:window:")
        .or_else(|| trimmed.strip_prefix("LOCAL:WINDOW:"))
        .unwrap_or(trimmed);
    parse_hwnd_id(raw).map(|v| v as isize)
}

/// Enumerate real visible Win32 top-level windows with Per-Monitor V2 physical
/// bounds, real UIPI elevation check, and per-window DPI scale.
pub async fn list_window_snapshots() -> Result<Vec<Win32WindowSnapshot>, DesktopError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let res = (|| -> Result<Vec<Win32WindowSnapshot>, DesktopError> {
            let _pixels = super::gdi::PhysicalPixels::enter()
                .map_err(|error| DesktopError::Backend(error.to_string()))?;
            let collected = collect_visible_windows_sync()?;
            let mut out = Vec::with_capacity(collected.len());
            for w in collected {
                let hwnd = w.hwnd as isize;
                let dpi_raw = unsafe { GetDpiForWindow(w.hwnd) };
                let dpi_scale = if dpi_raw > 0 {
                    dpi_raw as f32 / 96.0
                } else {
                    1.0
                };
                let elevated = super::uipi::check_target_integrity(hwnd, "inspect").is_err();
                out.push(Win32WindowSnapshot {
                    hwnd,
                    id: format!("{:p}", w.hwnd),
                    title: w.title,
                    process: w.process,
                    class: w.class,
                    bounds: w.bounds,
                    state: w.state,
                    visible: w.visible,
                    minimized: w.minimized,
                    elevated,
                    dpi_scale,
                });
            }
            Ok(out)
        })();
        let _ = tx.send(res);
    });
    rx.await
        .map_err(|error| DesktopError::Backend(error.to_string()))?
}

/// Restore a Win32 window by ID (`SW_RESTORE`) and bring it to foreground.
pub async fn restore_window_by_id(id: &str) -> Result<bool, DesktopError> {
    let hwnd_val = parse_window_hwnd(id)
        .ok_or_else(|| DesktopError::InvalidInput(format!("Invalid Windows window ID: {id}")))?;
    let id_owned = id.to_owned();
    let cancelled = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancelled.clone());
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let hwnd = hwnd_val as HWND;
        if unsafe { IsWindow(hwnd) } == 0 {
            let _ = tx.send(Ok(false));
            return;
        }
        unsafe {
            ShowWindowAsync(hwnd, SW_RESTORE);
        }
        let _ = tx.send(activate_hwnd(hwnd_val as usize, &id_owned, &cancelled));
    });
    rx.await
        .map_err(|error| DesktopError::Backend(error.to_string()))?
}

pub(super) async fn focus_window_by_id(id: &str) -> Result<bool, DesktopError> {
    let raw =
        parse_hwnd_id(id).ok_or_else(|| DesktopError::InvalidInput(format!("Invalid Windows window ID: {id}")))?;
    let id_owned = id.to_owned();
    let cancelled = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancelled.clone());
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        if !tx.is_closed() && !cancelled.load(Ordering::Acquire) {
            let _ = tx.send(activate_hwnd(raw, &id_owned, &cancelled));
        }
    });
    rx.await.map_err(|error| DesktopError::Backend(error.to_string()))?
}

#[cfg(feature = "byok")]
#[derive(Clone, Debug)]
pub(crate) struct DirectWindowRecord {
    pub hwnd: isize,
    pub info: DirectWindowInfo,
    pub class: Option<String>,
    pub process: Option<String>,
}

#[cfg(feature = "byok")]
fn monitor_for_bounds(monitors: &[cua_contract::MonitorInfo], bounds: crate::desktop::Rect) -> String {
    let center_x = i64::from(bounds.x) + i64::from(bounds.width) / 2;
    let center_y = i64::from(bounds.y) + i64::from(bounds.height) / 2;
    if let Some(monitor) = monitors.iter().find(|monitor| {
        let b = monitor.bounds;
        center_x >= i64::from(b.x)
            && center_x < i64::from(b.x) + i64::from(b.width)
            && center_y >= i64::from(b.y)
            && center_y < i64::from(b.y) + i64::from(b.height)
    }) {
        return monitor.id.clone();
    }
    let mut best: Option<(i64, &str)> = None;
    for monitor in monitors {
        let b = monitor.bounds;
        let left = i64::from(bounds.x).max(i64::from(b.x));
        let right =
            (i64::from(bounds.x) + i64::from(bounds.width)).min(i64::from(b.x) + i64::from(b.width));
        let top = i64::from(bounds.y).max(i64::from(b.y));
        let bottom =
            (i64::from(bounds.y) + i64::from(bounds.height)).min(i64::from(b.y) + i64::from(b.height));
        let area = (right - left).max(0).saturating_mul((bottom - top).max(0));
        if area > 0 && best.is_none_or(|(best_area, _)| area > best_area) {
            best = Some((area, monitor.id.as_str()));
        }
    }
    best.map(|(_, id)| id.to_owned())
        .or_else(|| monitors.iter().find(|m| m.primary).map(|m| m.id.clone()))
        .or_else(|| monitors.first().map(|m| m.id.clone()))
        .unwrap_or_default()
}

#[cfg(feature = "byok")]
fn window_info_for_hwnd(hwnd: HWND, monitors: &[cua_contract::MonitorInfo]) -> Option<DirectWindowInfo> {
    if unsafe { IsWindow(hwnd) } == 0 {
        return None;
    }
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    let title = if len > 0 {
        let mut buf = vec![0u16; len as usize + 1];
        let written = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if written > 0 {
            String::from_utf16_lossy(&buf[..written as usize])
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let mut raw = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut raw) } == 0 {
        return None;
    }
    let bounds = raw_rect(raw);
    let state = window_state_label(unsafe { IsIconic(hwnd) != 0 }, unsafe { IsZoomed(hwnd) != 0 });
    let process = window_process_name(hwnd);
    let class = window_class(hwnd);
    let app = process
        .clone()
        .or_else(|| class.clone())
        .unwrap_or_default();
    let id = format!("{hwnd:p}");
    Some(DirectWindowInfo {
        id,
        app,
        title,
        state: state.into(),
        monitor_id: monitor_for_bounds(monitors, bounds),
        bounds,
    })
}

#[cfg(feature = "byok")]
fn enumerate_detailed_windows_sync()
-> Result<(Vec<DirectWindowRecord>, Option<String>), DesktopError> {
    let _pixels = super::gdi::PhysicalPixels::enter()
        .map_err(|error| DesktopError::Backend(error.to_string()))?;
    let monitors = enumerate_monitors()?;
    let records: Vec<DirectWindowRecord> = collect_visible_windows_sync()?
        .into_iter()
        .map(|window| {
            let app = window
                .process
                .clone()
                .or_else(|| window.class.clone())
                .unwrap_or_default();
            DirectWindowRecord {
                hwnd: window.hwnd as isize,
                info: DirectWindowInfo {
                    id: format!("{:p}", window.hwnd),
                    app,
                    title: window.title,
                    state: window.state.into(),
                    monitor_id: monitor_for_bounds(&monitors, window.bounds),
                    bounds: window.bounds,
                },
                class: window.class,
                process: window.process,
            }
        })
        .collect();
    let fg = unsafe { GetForegroundWindow() };
    let foreground = (!fg.is_null()).then(|| format!("{fg:p}"));
    Ok((records, foreground))
}

#[cfg(feature = "byok")]
pub(crate) async fn list_detailed_windows()
-> Result<(Vec<DirectWindowRecord>, Option<String>), DesktopError> {
    tokio::task::spawn_blocking(enumerate_detailed_windows_sync)
        .await
        .map_err(|error| DesktopError::Backend(error.to_string()))?
}

#[cfg(feature = "byok")]
fn focus_candidates(records: &[DirectWindowRecord]) -> Vec<FocusCandidate> {
    records
        .iter()
        .map(|record| FocusCandidate {
            id: record.info.id.clone(),
            title: record.info.title.clone(),
            app: record
                .process
                .clone()
                .or_else(|| (!record.info.app.is_empty()).then(|| record.info.app.clone())),
            class: record.class.clone(),
        })
        .collect()
}

#[cfg(feature = "byok")]
fn direct_base(route: &str, state: &str, executed: u32, effect: &str) -> DesktopDirectOutcome {
    DesktopDirectOutcome {
        ok: false,
        route: route.into(),
        state: state.into(),
        executed,
        effect: effect.into(),
        settle: SettleOutcome::NotApplicable,
        ..Default::default()
    }
}

#[cfg(feature = "byok")]
fn direct_error(
    route: &str,
    code: &str,
    hint: impl Into<String>,
    field: Option<&str>,
    candidates: Vec<String>,
) -> DesktopDirectOutcome {
    let mut outcome = direct_base(route, "not_executed", 0, "refused");
    outcome.error = Some(DirectActionError {
        code: code.into(),
        hint: hint.into(),
        field: field.map(str::to_owned),
        failed_index: None,
        candidates,
    });
    outcome
}

#[cfg(feature = "byok")]
fn interrupted_outcome(route: &str, executed: u32) -> DesktopDirectOutcome {
    let mut outcome = direct_base(route, "interrupted", executed, "unverifiable");
    outcome.error = Some(DirectActionError {
        code: "cancelled".into(),
        hint: "已停止。".into(),
        field: None,
        failed_index: None,
        candidates: Vec::new(),
    });
    outcome.hint = Some("已停止。".into());
    outcome
}

#[cfg(feature = "byok")]
fn evidence(kind: &str, detail: impl Into<String>) -> DirectEvidenceItem {
    DirectEvidenceItem {
        kind: kind.into(),
        detail: detail.into(),
    }
}

#[cfg(feature = "byok")]
async fn resolve_unique_window(
    window: &str,
) -> Result<DirectWindowRecord, DesktopDirectOutcome> {
    let (records, _) = match list_detailed_windows().await {
        Ok(value) => value,
        Err(error) => {
            return Err(direct_error(
                "window",
                "backend_error",
                format!("Window enumeration failed: {error}"),
                None,
                Vec::new(),
            ));
        }
    };
    let candidates = focus_candidates(&records);
    match pick_focus_window(&candidates, window) {
        FocusMatch::Unique(candidate) => {
            let id = candidate.id.clone();
            Ok(records
                .into_iter()
                .find(|record| record.info.id == id)
                .expect("resolved candidate exists in records"))
        }
        FocusMatch::Ambiguous(matches) => {
            let ids: Vec<String> = matches.iter().map(|c| c.id.clone()).collect();
            let ids_text = ids.join(", ");
            Err(direct_error(
                "window",
                "ambiguous_window",
                format!(
                    "Multiple windows match \"{}\": {ids_text}. Pass a more exact window title or ID.",
                    window.trim()
                ),
                Some("window"),
                ids,
            ))
        }
        FocusMatch::None => Err(direct_error(
            "window",
            "window_not_found",
            format!("No open window matches \"{}\"", window.trim()),
            Some("window"),
            Vec::new(),
        )),
    }
}

#[cfg(feature = "byok")]
async fn focus_record(
    record: &DirectWindowRecord,
    cancel: &CancellationToken,
) -> Result<bool, DesktopError> {
    if cancel.is_cancelled() {
        return Err(DesktopError::Cancelled);
    }
    let hwnd = record.hwnd as HWND;
    if unsafe { GetForegroundWindow() } == hwnd {
        return Ok(true);
    }
    let raw = record.hwnd as usize;
    let id = record.info.id.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let mut task = tokio::task::spawn_blocking(move || activate_hwnd(raw, &id, &flag));
    tokio::select! {
        joined = &mut task => {
            joined
                .map_err(|error| DesktopError::Backend(error.to_string()))?
        }
        _ = cancel.cancelled() => {
            cancelled.store(true, Ordering::Release);
            Err(DesktopError::Cancelled)
        }
    }
}

#[cfg(feature = "byok")]
async fn refresh_window_info(id: &str, fallback: DirectWindowInfo) -> DirectWindowInfo {
    list_detailed_windows()
        .await
        .ok()
        .and_then(|(records, _)| {
            records
                .into_iter()
                .find(|record| record.info.id == id)
                .map(|record| record.info)
        })
        .unwrap_or(fallback)
}

#[cfg(feature = "byok")]
pub(crate) async fn direct_list_windows(query: Option<&str>) -> DesktopDirectOutcome {
    match list_detailed_windows().await {
        Ok((records, foreground)) => {
            let needle = query
                .map(|q| q.trim().to_lowercase())
                .filter(|q| !q.is_empty());
            let windows: Vec<DirectWindowInfo> = records
                .into_iter()
                .filter(|record| {
                    let Some(needle) = &needle else {
                        return true;
                    };
                    let haystack = format!(
                        "{} {} {}",
                        record.info.title, record.info.app, record.info.id
                    )
                    .to_lowercase();
                    haystack.contains(needle)
                })
                .map(|record| record.info)
                .collect();
            DesktopDirectOutcome {
                ok: true,
                route: "window".into(),
                state: "executed".into(),
                executed: 0,
                effect: "unverifiable".into(),
                settle: SettleOutcome::NotApplicable,
                windows,
                foreground,
                ..Default::default()
            }
        }
        Err(error) => direct_error(
            "window",
            "backend_error",
            format!("Window enumeration failed: {error}"),
            None,
            Vec::new(),
        ),
    }
}

#[cfg(feature = "byok")]
pub(crate) async fn direct_focus_window(
    window: &str,
    cancel: CancellationToken,
) -> DesktopDirectOutcome {
    if cancel.is_cancelled() {
        return interrupted_outcome("window", 0);
    }
    let record = match resolve_unique_window(window).await {
        Ok(record) => record,
        Err(outcome) => return outcome,
    };
    let (_, foreground) = list_detailed_windows()
        .await
        .unwrap_or_else(|_| (Vec::new(), None));
    let previous_id = foreground;
    if previous_id.as_deref() == Some(record.info.id.as_str()) {
        let mut outcome = direct_base("window", "executed", 0, "confirmed");
        outcome.ok = true;
        outcome.window = Some(record.info);
        outcome.previous_id = previous_id;
        outcome.evidence.push(evidence("window_focus", "target already foreground"));
        return outcome;
    }
    match focus_record(&record, &cancel).await {
        Ok(true) => {
            let record_id = record.info.id.clone();
            let info = refresh_window_info(&record_id, record.info).await;
            let mut outcome = direct_base("window", "executed", 1, "confirmed");
            outcome.ok = true;
            outcome.window = Some(info);
            outcome.previous_id = previous_id;
            outcome.evidence.push(evidence(
                "window_focus",
                "foreground window identity confirmed after activation",
            ));
            outcome
        }
        Ok(false) => {
            let record_id = record.info.id.clone();
            let info = refresh_window_info(&record_id, record.info).await;
            let mut outcome = direct_base("window", "executed", 1, "unverifiable");
            outcome.window = Some(info);
            outcome.previous_id = previous_id;
            outcome.error = Some(DirectActionError {
                code: "focus_not_confirmed".into(),
                hint: "Window activation was requested but the foreground window did not match the target."
                    .into(),
                field: None,
                failed_index: None,
                candidates: Vec::new(),
            });
            outcome
        }
        Err(DesktopError::Cancelled) => {
            let mut outcome = interrupted_outcome("window", 1);
            outcome.previous_id = previous_id;
            outcome
        }
        Err(error) => direct_error(
            "window",
            "backend_error",
            format!("focus_window failed: {error}"),
            None,
            Vec::new(),
        ),
    }
}

#[cfg(feature = "byok")]
enum StateApply {
    Closed,
    StillOpen(DirectWindowInfo),
    Reached(DirectWindowInfo),
    Unconfirmed(DirectWindowInfo),
}

#[cfg(feature = "byok")]
pub(crate) async fn direct_set_window_state(
    window: &str,
    state: WindowStateAction,
    cancel: CancellationToken,
) -> DesktopDirectOutcome {
    if cancel.is_cancelled() {
        return interrupted_outcome("window", 0);
    }
    let record = match resolve_unique_window(window).await {
        Ok(record) => record,
        Err(outcome) => return outcome,
    };
    let (_, foreground) = list_detailed_windows()
        .await
        .unwrap_or_else(|_| (Vec::new(), None));
    let previous_id = foreground;
    let hwnd_raw = record.hwnd;
    let cancel_task = cancel.clone();
    let joined = tokio::task::spawn_blocking(move || -> Result<StateApply, DesktopError> {
        let hwnd = hwnd_raw as HWND;
        if unsafe { IsWindow(hwnd) } == 0 {
            return Err(DesktopError::Backend(format!(
                "window {} is no longer open",
                record.info.id
            )));
        }
        match state {
            WindowStateAction::Close => {
                let posted = unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                if posted == 0 {
                    return Err(DesktopError::Backend(format!(
                        "PostMessageW(WM_CLOSE) failed: {}",
                        std::io::Error::last_os_error()
                    )));
                }
                let deadline = Instant::now() + Duration::from_millis(250);
                loop {
                    if cancel_task.is_cancelled() {
                        return Err(DesktopError::Cancelled);
                    }
                    if unsafe { IsWindow(hwnd) } == 0 {
                        return Ok(StateApply::Closed);
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let monitors = enumerate_monitors().unwrap_or_default();
                let info = window_info_for_hwnd(hwnd, &monitors).ok_or_else(|| {
                    DesktopError::Backend("window disappeared while reading final state".into())
                })?;
                Ok(StateApply::StillOpen(info))
            }
            action => {
                let cmd = match action {
                    WindowStateAction::Minimize => SW_MINIMIZE,
                    WindowStateAction::Maximize => SW_MAXIMIZE,
                    WindowStateAction::Restore => SW_RESTORE,
                    WindowStateAction::Close => unreachable!(),
                };
                unsafe {
                    ShowWindowAsync(hwnd, cmd);
                }
                let deadline = Instant::now() + Duration::from_millis(250);
                loop {
                    if cancel_task.is_cancelled() {
                        return Err(DesktopError::Cancelled);
                    }
                    if unsafe { IsWindow(hwnd) } == 0 {
                        return Err(DesktopError::Backend(
                            "window closed while applying state".into(),
                        ));
                    }
                    let reached = match action {
                        WindowStateAction::Minimize => (unsafe { IsIconic(hwnd) }) != 0,
                        WindowStateAction::Maximize => (unsafe { IsZoomed(hwnd) }) != 0,
                        WindowStateAction::Restore => {
                            unsafe { IsIconic(hwnd) == 0 && IsZoomed(hwnd) == 0 }
                        }
                        WindowStateAction::Close => false,
                    };
                    if reached {
                        let monitors = enumerate_monitors().unwrap_or_default();
                        let info = window_info_for_hwnd(hwnd, &monitors).ok_or_else(|| {
                            DesktopError::Backend("window disappeared while reading state".into())
                        })?;
                        return Ok(StateApply::Reached(info));
                    }
                    if Instant::now() >= deadline {
                        let monitors = enumerate_monitors().unwrap_or_default();
                        let info = window_info_for_hwnd(hwnd, &monitors).ok_or_else(|| {
                            DesktopError::Backend("window disappeared while reading state".into())
                        })?;
                        return Ok(StateApply::Unconfirmed(info));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    })
    .await;
    let applied = match joined {
        Ok(Ok(applied)) => applied,
        Ok(Err(DesktopError::Cancelled)) => {
            let mut outcome = interrupted_outcome("window", 1);
            outcome.previous_id = previous_id;
            return outcome;
        }
        Ok(Err(error)) => {
            return direct_error(
                "window",
                "backend_error",
                format!("set_window_state failed: {error}"),
                None,
                Vec::new(),
            );
        }
        Err(error) => {
            return direct_error(
                "window",
                "backend_error",
                format!("set_window_state task failed: {error}"),
                None,
                Vec::new(),
            );
        }
    };
    match applied {
        StateApply::Closed => {
            let mut outcome = direct_base("window", "executed", 1, "confirmed");
            outcome.ok = true;
            outcome.previous_id = previous_id;
            outcome.window = None;
            outcome.evidence.push(evidence(
                "window_state",
                "WM_CLOSE sent and window disappeared",
            ));
            outcome
        }
        StateApply::StillOpen(info) => {
            let mut outcome = direct_base("window", "executed", 1, "unverifiable");
            outcome.window = Some(info);
            outcome.previous_id = previous_id;
            outcome.evidence.push(evidence(
                "window_state",
                "WM_CLOSE was posted but the window remained open after 250 ms",
            ));
            outcome.error = Some(DirectActionError {
                code: "close_not_confirmed".into(),
                hint: "WM_CLOSE was posted but the window remained open after 250 ms; inspect before retrying."
                    .into(),
                field: None,
                failed_index: None,
                candidates: Vec::new(),
            });
            outcome
        }
        StateApply::Reached(info) => {
            let mut outcome = direct_base("window", "executed", 1, "confirmed");
            outcome.ok = true;
            outcome.window = Some(info);
            outcome.previous_id = previous_id;
            outcome.evidence.push(evidence(
                "window_state",
                format!("window state observed: {}", outcome.window.as_ref().map_or("unknown", |w| w.state.as_str())),
            ));
            outcome
        }
        StateApply::Unconfirmed(info) => {
            let mut outcome = direct_base("window", "executed", 1, "suspected_noop");
            outcome.window = Some(info);
            outcome.previous_id = previous_id;
            outcome.error = Some(DirectActionError {
                code: "state_not_confirmed".into(),
                hint: format!("Requested window state {state:?} was not observed within 250 ms."),
                field: None,
                failed_index: None,
                candidates: Vec::new(),
            });
            outcome
        }
    }
}

#[cfg(feature = "byok")]
pub(crate) async fn direct_set_window_bounds(
    window: &str,
    monitor_id: Option<&str>,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    cancel: CancellationToken,
) -> DesktopDirectOutcome {
    if cancel.is_cancelled() {
        return interrupted_outcome("window", 0);
    }
    let record = match resolve_unique_window(window).await {
        Ok(record) => record,
        Err(outcome) => return outcome,
    };
    let monitors = match tokio::task::spawn_blocking(enumerate_monitors).await {
        Ok(Ok(monitors)) => monitors,
        Ok(Err(error)) => {
            return direct_error(
                "window",
                "backend_error",
                format!("Monitor enumeration failed: {error}"),
                None,
                Vec::new(),
            );
        }
        Err(error) => {
            return direct_error(
                "window",
                "backend_error",
                format!("Monitor enumeration task failed: {error}"),
                None,
                Vec::new(),
            );
        }
    };
    let monitor = match monitor_id {
        Some(id) => match monitors.iter().find(|monitor| monitor.id == id) {
            Some(monitor) => monitor.clone(),
            None => {
                let candidates = monitors.iter().map(|m| m.id.clone()).collect();
                return direct_error(
                    "window",
                    "unknown_monitor",
                    format!("No monitor with id \"{id}\" exists"),
                    Some("monitor_id"),
                    candidates,
                );
            }
        },
        None => match monitors
            .iter()
            .find(|monitor| monitor.id == record.info.monitor_id)
            .or_else(|| monitors.iter().find(|monitor| monitor.primary))
            .or_else(|| monitors.first())
            .cloned()
        {
            Some(monitor) => monitor,
            None => {
                return direct_error(
                    "window",
                    "desktop_unavailable",
                    "No display monitor is available to map window bounds",
                    Some("bounds"),
                    Vec::new(),
                );
            }
        },
    };
    let target = match monitor_fractional_bounds(&monitor, x, y, width, height) {
        Ok(rect) => rect,
        Err(error) => {
            return direct_error("window", "invalid_bounds", error, Some("bounds"), Vec::new());
        }
    };
    let (_, foreground) = list_detailed_windows()
        .await
        .unwrap_or_else(|_| (Vec::new(), None));
    let previous_id = foreground;
    let hwnd_raw = record.hwnd;
    let monitor_id_out = monitor.id.clone();
    let cancel_task = cancel.clone();
    let joined = tokio::task::spawn_blocking(move || -> Result<DirectWindowInfo, DesktopError> {
        let hwnd = hwnd_raw as HWND;
        if unsafe { IsWindow(hwnd) } == 0 {
            return Err(DesktopError::Backend("window is no longer open".into()));
        }
        if unsafe { IsIconic(hwnd) != 0 || IsZoomed(hwnd) != 0 } {
            unsafe {
                ShowWindowAsync(hwnd, SW_RESTORE);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let ok = unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                target.x,
                target.y,
                target.width as i32,
                target.height as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
        if ok == 0 {
            return Err(DesktopError::Backend(format!(
                "SetWindowPos failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut actual = RECT::default();
        loop {
            if cancel_task.is_cancelled() {
                return Err(DesktopError::Cancelled);
            }
            if unsafe { GetWindowRect(hwnd, &mut actual) } == 0 {
                return Err(DesktopError::Backend("GetWindowRect failed after SetWindowPos".into()));
            }
            if raw_rect(actual) == target || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let bounds = raw_rect(actual);
        let state = window_state_label(
            unsafe { IsIconic(hwnd) } != 0,
            unsafe { IsZoomed(hwnd) } != 0,
        );
        let title = window_title(hwnd).unwrap_or_default();
        let app = window_process_name(hwnd)
            .or_else(|| window_class(hwnd))
            .unwrap_or_default();
        Ok(DirectWindowInfo {
            id: format!("{hwnd:p}"),
            app,
            title,
            state: state.into(),
            monitor_id: monitor_id_out,
            bounds,
        })
    })
    .await;
    match joined {
        Ok(Ok(info)) => {
            let matched = info.bounds == target;
            if matched {
                let mut outcome = direct_base("window", "executed", 1, "confirmed");
                outcome.ok = true;
                outcome.window = Some(info);
                outcome.previous_id = previous_id;
                outcome.evidence.push(evidence(
                    "window_bounds",
                    format!(
                        "bounds observed at ({},{}) {}x{}",
                        target.x, target.y, target.width, target.height
                    ),
                ));
                outcome
            } else {
                let mut outcome = direct_base("window", "executed", 1, "partial");
                outcome.window = Some(info);
                outcome.previous_id = previous_id;
                outcome.error = Some(DirectActionError {
                    code: "bounds_not_confirmed".into(),
                    hint: "Window was positioned but the observed bounds differ from the requested rectangle."
                        .into(),
                    field: Some("bounds".into()),
                    failed_index: None,
                    candidates: Vec::new(),
                });
                outcome
            }
        }
        Ok(Err(DesktopError::Cancelled)) => {
            let mut outcome = interrupted_outcome("window", 1);
            outcome.previous_id = previous_id;
            outcome
        }
        Ok(Err(error)) => direct_error(
            "window",
            "backend_error",
            format!("set_window_bounds failed: {error}"),
            None,
            Vec::new(),
        ),
        Err(error) => direct_error(
            "window",
            "backend_error",
            format!("set_window_bounds task failed: {error}"),
            None,
            Vec::new(),
        ),
    }
}

#[cfg(feature = "byok")]
pub(crate) async fn direct_launch_app(
    app: &str,
    wait_budget_ms: Option<u64>,
    poll_interval_ms: Option<u64>,
    cancel: CancellationToken,
) -> DesktopDirectOutcome {
    if cancel.is_cancelled() {
        return interrupted_outcome("shell", 0);
    }
    let (records, foreground) = match list_detailed_windows().await {
        Ok(value) => value,
        Err(error) => {
            return direct_error(
                "window",
                "backend_error",
                format!("Window enumeration failed: {error}"),
                None,
                Vec::new(),
            );
        }
    };
    let candidates = focus_candidates(&records);
    match pick_focus_window(&candidates, app) {
        FocusMatch::Unique(candidate) => {
            let id = candidate.id.clone();
            let Some(record) = records.into_iter().find(|r| r.info.id == id) else {
                return direct_error(
                    "window",
                    "backend_error",
                    "Resolved window disappeared during lookup",
                    None,
                    Vec::new(),
                );
            };
            let previous_id = foreground;
            if previous_id.as_deref() == Some(record.info.id.as_str()) {
                let mut outcome = direct_base("window", "executed", 0, "confirmed");
                outcome.ok = true;
                outcome.window = Some(record.info);
                outcome.previous_id = previous_id;
                outcome.evidence.push(evidence("existing_window", "target already foreground"));
                return outcome;
            }
            match focus_record(&record, &cancel).await {
                Ok(true) => {
                    let record_id = record.info.id.clone();
                    let info = refresh_window_info(&record_id, record.info).await;
                    let mut outcome = direct_base("window", "executed", 1, "confirmed");
                    outcome.ok = true;
                    outcome.window = Some(info);
                    outcome.previous_id = previous_id;
                    outcome.evidence.push(evidence(
                        "existing_window",
                        "existing window activated and foreground confirmed",
                    ));
                    outcome
                }
                Ok(false) => {
                    let record_id = record.info.id.clone();
                    let info = refresh_window_info(&record_id, record.info).await;
                    let mut outcome = direct_base("window", "executed", 1, "unverifiable");
                    outcome.window = Some(info);
                    outcome.previous_id = previous_id;
                    outcome.error = Some(DirectActionError {
                        code: "focus_not_confirmed".into(),
                        hint: "Existing window was found but foreground activation was not confirmed."
                            .into(),
                        field: None,
                        failed_index: None,
                        candidates: Vec::new(),
                    });
                    outcome
                }
                Err(DesktopError::Cancelled) => interrupted_outcome("window", 1),
                Err(error) => direct_error(
                    "window",
                    "backend_error",
                    format!("focus_window failed: {error}"),
                    None,
                    Vec::new(),
                ),
            }
        }
        FocusMatch::Ambiguous(matches) => {
            let ids: Vec<String> = matches.iter().map(|c| c.id.clone()).collect();
            direct_error(
                "window",
                "ambiguous_window",
                format!(
                    "Multiple windows match \"{}\": {}. Use focus_window with one of the candidate IDs.",
                    app.trim(),
                    ids.join(", ")
                ),
                Some("app"),
                ids,
            )
        }
        FocusMatch::None => {
            if let Err(error) = launch_app(app).await {
                return direct_error(
                    "shell",
                    "launch_failed",
                    format!("Could not launch application: {error}"),
                    Some("app"),
                    Vec::new(),
                );
            }
            let budget = Duration::from_millis(wait_budget_ms.unwrap_or(8000).min(120_000));
            let interval = Duration::from_millis(poll_interval_ms.unwrap_or(100).clamp(10, 1000));
            let started = Instant::now();
            loop {
                if cancel.is_cancelled() {
                    return interrupted_outcome("shell", 1);
                }
                if let Ok((records, _)) = list_detailed_windows().await {
                    let candidates = focus_candidates(&records);
                    if let FocusMatch::Unique(candidate) = pick_focus_window(&candidates, app) {
                        let id = candidate.id.clone();
                        if let Some(record) = records.into_iter().find(|r| r.info.id == id) {
                            match focus_record(&record, &cancel).await {
                                Ok(confirmed) => {
                                    let record_id = record.info.id.clone();
                                    let info = refresh_window_info(&record_id, record.info).await;
                                    let mut outcome = direct_base(
                                        "window",
                                        "executed",
                                        1,
                                        if confirmed { "confirmed" } else { "unverifiable" },
                                    );
                                    outcome.ok = true;
                                    outcome.window = Some(info);
                                    outcome.evidence.push(evidence("shell_accepted", app));
                                    outcome.evidence.push(evidence(
                                        "window_found",
                                        if confirmed {
                                            "launched window activated and foreground confirmed"
                                                .to_string()
                                        } else {
                                            "launched window found; foreground not confirmed"
                                                .to_string()
                                        },
                                    ));
                                    return outcome;
                                }
                                Err(DesktopError::Cancelled) => {
                                    return interrupted_outcome("shell", 1);
                                }
                                Err(_) => {}
                            }
                        }
                    }
                }
                let elapsed = started.elapsed();
                if elapsed >= budget {
                    break;
                }
                let wait = interval.min(budget.saturating_sub(elapsed));
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = cancel.cancelled() => return interrupted_outcome("shell", 1),
                }
            }
            let mut outcome = direct_base("shell", "pending", 1, "unverifiable");
            outcome.ok = true;
            outcome.settle = SettleOutcome::Animating;
            outcome.window = None;
            outcome.evidence.push(evidence("shell_accepted", app));
            outcome.hint = Some("正在启动，查窗口或刷新，不要再次启动。".into());
            outcome
        }
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> HANDLE;
    fn QueryFullProcessImageNameW(process: HANDLE, flags: u32, exe_name: *mut u16, size: *mut u32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hwnd_id_accepts_pointer_hex_and_rejects_zero_or_garbage() {
        assert_eq!(parse_hwnd_id("0x1a2b"), Some(0x1a2b));
        assert_eq!(parse_hwnd_id("0x0000000000010204"), Some(0x10204));
        assert_eq!(parse_hwnd_id("42"), Some(42));
        assert_eq!(parse_hwnd_id("0x0"), None);
        assert_eq!(parse_hwnd_id("not-a-handle"), None);
    }

    #[ignore = "live desktop gui e2e"]
    #[test]
    fn windows_enumeration_produces_process_and_class_names_for_own_window() {
        use std::ptr::{null, null_mut};
        use windows_sys::{
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, SetPropW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
            },
            core::w,
        };

        struct TempWindow(HWND);
        impl Drop for TempWindow {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        DestroyWindow(self.0);
                    }
                }
            }
        }

        let create_window = |title: &str| -> TempWindow {
            let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    wide.as_ptr(),
                    WS_POPUP | WS_VISIBLE,
                    -32_000,
                    -32_000,
                    1,
                    1,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            assert!(
                !hwnd.is_null(),
                "CreateWindowExW failed: {}",
                std::io::Error::last_os_error()
            );
            TempWindow(hwnd)
        };

        let pid = std::process::id();
        let own_title = format!("DeskDiveFocusEnumTest-{pid}");
        let pill_title = format!("DeskDiveFocusPillTest-{pid}");
        let own = create_window(&own_title);
        let pill = create_window(&pill_title);
        unsafe {
            assert_ne!(
                SetPropW(pill.0, PILL_PROPERTY, 1usize as HANDLE),
                0,
                "SetPropW failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let candidates = enumerate_visible_windows().expect("EnumWindows should succeed");
        let own_id = format!("{:p}", own.0);
        let found = candidates
            .iter()
            .find(|c| c.id == own_id)
            .unwrap_or_else(|| panic!("expected own test window {own_id} ({own_title}) in {candidates:?}"));
        let expected_exe = std::env::current_exe()
            .ok()
            .and_then(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .expect("current test executable should have a filename");
        assert_eq!(found.title, own_title);
        assert!(
            found
                .app
                .as_deref()
                .is_some_and(|app| app.eq_ignore_ascii_case(&expected_exe)),
            "expected executable basename {expected_exe:?}, got {:?}",
            found.app
        );
        assert_eq!(found.class.as_deref(), Some("Static"));

        let pill_id = format!("{:p}", pill.0);
        assert!(
            !candidates.iter().any(|c| c.id == pill_id),
            "PILL_PROPERTY window {pill_id} must be excluded from enumeration"
        );
    }
}
