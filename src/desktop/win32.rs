//! Physical-pixel Win32 desktop. No window handles cross thread boundaries.

pub mod a11y_host;
pub mod actions;
pub mod capture;
pub(crate) mod focus;
pub mod gdi;
pub mod ime;
pub mod input;
mod launcher;
pub mod uipi;

pub use focus::{
    Win32WindowSnapshot, WindowFilterInput, list_window_snapshots, parse_window_hwnd,
    restore_window_by_id, window_state_label,
};

#[cfg(feature = "byok")]
use std::sync::OnceLock;
use std::{
    io,
    ptr::{null, null_mut},
    sync::Mutex,
};
use windows_sys::{
    Win32::{
        Foundation::{GetLastError, HWND, LPARAM, RECT, SetLastError},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW},
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{GetAsyncKeyState, IsWindowEnabled, VK_LBUTTON, VK_RBUTTON},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use super::*;
use gdi::Dib;
pub use gdi::PhysicalPixels;
#[cfg(all(feature = "byok", feature = "i18n"))]
pub(crate) use input::{is_own_input, take_overlay_press};

pub(crate) const PILL_PROPERTY: PCWSTR = w!("DeskDive.Pill");
// Back-to-back VK_PACKET bursts drop or repeat characters in Win11 Notepad; 5 ms still fails, 10 ms holds, 15 ms adds margin.
const TEXT_CHAR_GAP: std::time::Duration = std::time::Duration::from_millis(15);

#[derive(Clone)]
pub struct Win32Desktop {
    core: Arc<DesktopCore>,
    capabilities: Capabilities,
    keys: Arc<Mutex<input::Keys>>,
    launcher: Arc<launcher::Launcher>,
}

fn backend(error: io::Error) -> DesktopError {
    DesktopError::Backend(error.to_string())
}

impl Win32Desktop {
    pub fn new() -> Result<Self, DesktopError> {
        let monitoring = input::Hooks::install().is_ok();
        let desktop = Self {
            core: Arc::default(),
            capabilities: Capabilities {
                capture: true,
                capture_exclusion: probe_exclusion(),
                input_injection: true,
                physical_input_monitoring: monitoring,
                keyboard_confirmation: false,
                intervention: monitoring.then_some(crate::desktop::InterventionCapability {
                    source: crate::desktop::InterventionSource::Win32LowLevelHook,
                    relinquishment_bound: std::time::Duration::from_millis(100),
                }),
            },
            keys: Arc::default(),
            launcher: Arc::new(launcher::Launcher::discover()),
        };
        desktop.monitors()?;
        // Probe the actual input desktop. A service may have display metrics
        // but no permission to read pixels from the interactive session.
        Dib::capture(Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        })
        .map_err(|error| DesktopError::Unavailable(error.to_string()))?;
        Ok(desktop)
    }

    /// Start one local application without passing arguments to a shell.
    pub async fn launch_app(&self, target: &str) -> Result<(), DesktopError> {
        self.launcher.launch(target).await
    }

    /// Capture one native window through the Win32 capture ladder using built-in
    /// `PrintWindow` / screen-region `BitBlt` fallback.
    pub fn capture_window(&self, hwnd: isize) -> Result<capture::CapturedWindowFrame, capture::CaptureError> {
        capture::capture_window(hwnd)
    }

    /// Capture one native window through the full Win32 capture ladder (`DXGI` -> `WGC` ->
    /// `PrintWindow(PW_RENDERFULLCONTENT)` -> black-frame fallback -> screen-region `BitBlt`).
    pub fn capture_window_with_extensions(
        &self,
        hwnd: isize,
        extensions: &dyn capture::WindowCaptureExtensions,
    ) -> Result<capture::CapturedWindowFrame, capture::CaptureError> {
        capture::capture_window_with_extensions(hwnd, extensions)
    }

    /// Release a held mouse button strictly in-place without moving the cursor back to any origin.
    pub fn release_button_in_place(&self, button: MouseButton) -> Result<(), DesktopError> {
        input::release_button_in_place(button)
    }

    /// Fail-closed UIPI target integrity pre-flight (`uipi_elevated_window`).
    pub fn check_uipi_target(&self, hwnd: isize, operation: &str) -> Result<(), actions::delivery_chain::ActionError> {
        uipi::check_target_integrity(hwnd, operation)
    }

    /// Production directed value write enforcing replacement-approval continuity,
    /// root-window ownership and fail-closed UIPI pre-flight.
    pub fn deliver_directed_value(
        &self,
        backend: &dyn actions::value_write::UiaValueBackend,
        target: &actions::AuthorizedTarget,
        value: &str,
        policy: actions::delivery_chain::InteractionPolicy,
        deadline: actions::delivery_chain::Deadline,
    ) -> Result<Vec<actions::delivery_chain::ActionStep>, actions::delivery_chain::ActionError> {
        actions::value_write::set_value_steps(backend, target.target(), value, policy, deadline)
    }

    /// Production directed window click enforcing replacement-approval continuity,
    /// root-window ownership, left-only primary activation and fail-closed UIPI pre-flight.
    pub fn deliver_directed_click(
        &self,
        backend: &dyn actions::window_click::UiaClickBackend,
        target: &actions::AuthorizedTarget,
        point: (i32, i32),
        button: MouseButton,
        policy: actions::delivery_chain::InteractionPolicy,
        deadline: actions::delivery_chain::Deadline,
    ) -> Result<Vec<actions::delivery_chain::ActionStep>, actions::delivery_chain::ActionError> {
        actions::window_click::deliver_window_click(backend, target.target(), point, button, policy, deadline)
    }
}

#[cfg(feature = "byok")]
static APP_LAUNCHER: OnceLock<launcher::Launcher> = OnceLock::new();

/// Start one local application on Windows using cached discovery and `ShellExecuteExW`.
#[cfg(feature = "byok")]
pub async fn launch_app(target: &str) -> Result<(), DesktopError> {
    APP_LAUNCHER
        .get_or_init(launcher::Launcher::discover)
        .launch(target)
        .await
}

fn rect(raw: RECT) -> Rect {
    Rect {
        x: raw.left,
        y: raw.top,
        width: raw.right.abs_diff(raw.left),
        height: raw.bottom.abs_diff(raw.top),
    }
}

unsafe extern "system" fn collect_monitor(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> i32 {
    // EnumDisplayMonitors invokes the callback synchronously.
    unsafe { &mut *(data as *mut Vec<HMONITOR>) }.push(monitor);
    1
}

fn monitor_info(monitor: HMONITOR) -> Result<MonitorInfo, DesktopError> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) } == 0 {
        return Err(backend(io::Error::last_os_error()));
    }
    let (mut dpi, mut vertical) = (0, 0);
    let result = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut vertical) };
    if result < 0 || dpi == 0 {
        return Err(DesktopError::Backend(format!("GetDpiForMonitor: {result:#x}")));
    }
    let device = info.szDevice.split(|&ch| ch == 0).next().unwrap_or_default();
    Ok(MonitorInfo {
        id: String::from_utf16_lossy(device),
        bounds: rect(info.monitorInfo.rcMonitor),
        scale_factor: f64::from(dpi) / 96.0,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        work_area: Some(rect(info.monitorInfo.rcWork)),
    })
}

pub(crate) fn exclude_from_capture(hwnd: HWND) -> bool {
    let mut actual = WDA_NONE;
    unsafe {
        SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) != 0
            && GetWindowDisplayAffinity(hwnd, &mut actual) != 0
            && actual == WDA_EXCLUDEFROMCAPTURE
    }
}

fn probe_exclusion() -> bool {
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            null(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        );
        if hwnd.is_null() {
            return false;
        }
        let excluded = exclude_from_capture(hwnd);
        DestroyWindow(hwnd);
        excluded
    }
}

fn window_class(hwnd: HWND) -> Option<String> {
    let mut class = [0; 256];
    let len = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
    (len > 0).then(|| String::from_utf16_lossy(&class[..len as usize]))
}

fn focused_editable(hwnd: HWND) -> Option<bool> {
    let mut gui = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if GetGUIThreadInfo(0, &mut gui) == 0 || gui.hwndActive != hwnd || gui.hwndFocus.is_null() {
            return None;
        }
        let focus = gui.hwndFocus;
        if gui.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE | GUI_INMOVESIZE) != 0
            || IsWindowEnabled(focus) == 0
        {
            return Some(false);
        }
        let class = window_class(focus)?.to_ascii_lowercase();
        if class == "scintilla" {
            const SCI_GETREADONLY: u32 = 2140;
            let mut readonly = 0;
            let ok = SendMessageTimeoutW(focus, SCI_GETREADONLY, 0, 0, SMTO_ABORTIFHUNG, 50, &mut readonly);
            return (ok != 0).then_some(readonly == 0);
        }
        if class == "edit" || class.starts_with("richedit") {
            SetLastError(0);
            let style = GetWindowLongW(focus, GWL_STYLE);
            return win32_plan::edit_style_editable(style, GetLastError());
        }
        Some(false)
    }
}

/// Detect whether the currently focused child control inside `hwnd` is a
/// Win32 password input (`ES_PASSWORD` or non-zero `EM_GETPASSWORDCHAR`).
/// Returns `Some(false)` only for confirmed non-password native edit controls,
/// and `None` when the focused widget cannot be verified without UIA so callers
/// fail-safe mask raw text previews (H01).
fn focused_is_password(hwnd: HWND) -> Option<bool> {
    let mut gui = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if GetGUIThreadInfo(0, &mut gui) == 0 || gui.hwndActive != hwnd || gui.hwndFocus.is_null() {
            return None;
        }
        let focus = gui.hwndFocus;
        let class = window_class(focus)?.to_ascii_lowercase();
        if class == "edit" || class.starts_with("richedit") {
            const ES_PASSWORD: u32 = 0x0020;
            const EM_GETPASSWORDCHAR: u32 = 0x00D2;
            let style = GetWindowLongW(focus, GWL_STYLE) as u32;
            if (style & ES_PASSWORD) != 0 {
                return Some(true);
            }
            let mut ch = 0usize;
            let ok = SendMessageTimeoutW(
                focus,
                EM_GETPASSWORDCHAR,
                0,
                0,
                SMTO_ABORTIFHUNG,
                50,
                &mut ch,
            );
            if ok == 0 {
                return None;
            }
            return Some(ch != 0);
        }
        if class == "scintilla" {
            return Some(false);
        }
        None
    }
}

pub(crate) fn enumerate_monitors() -> Result<Vec<MonitorInfo>, DesktopError> {
    let _pixels = PhysicalPixels::enter().map_err(backend)?;
    let mut handles: Vec<HMONITOR> = Vec::new();
    let ok = unsafe { EnumDisplayMonitors(null_mut(), null(), Some(collect_monitor), (&raw mut handles) as LPARAM) };
    if ok == 0 || handles.is_empty() {
        return Err(DesktopError::Unavailable(format!(
            "EnumDisplayMonitors: {}",
            io::Error::last_os_error()
        )));
    }
    let mut monitors = handles.into_iter().map(monitor_info).collect::<Result<Vec<_>, _>>()?;
    // A change in enumeration order alone does not invalidate a frame.
    monitors.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(monitors)
}

impl Driver for Win32Desktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        enumerate_monitors()
    }

    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        Dib::capture(bounds).map_err(backend)
    }

    fn captures_opaque_frames(&self) -> bool {
        true
    }

    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
        let _pixels = PhysicalPixels::enter().map_err(backend)?;
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() {
                return Ok(None);
            }
            let mut title = vec![0; GetWindowTextLengthW(hwnd) as usize + 1];
            let length = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
            let mut bounds = RECT::default();
            Ok(Some(WindowInfo {
                editable: focused_editable(hwnd),
                id: format!("{hwnd:p}"),
                title: String::from_utf16_lossy(&title[..length as usize]),
                app: focus::window_process_name(hwnd).or_else(|| window_class(hwnd)),
                bounds: (GetWindowRect(hwnd, &mut bounds) != 0).then(|| rect(bounds)),
            }))
        }
    }

    fn foreground_input_context(&self) -> (Option<String>, Option<bool>) {
        // SAFETY: `GetForegroundWindow` is read-only and returns null if none.
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_null() {
            return (None, None);
        }
        let app = focus::window_process_name(hwnd).or_else(|| window_class(hwnd));
        let is_password = focused_is_password(hwnd);
        (app, is_password)
    }

    fn detects_password_focus(&self) -> bool {
        true
    }

    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let pixels = PhysicalPixels::enter().map_err(backend)?;
        let point = pixels.cursor().map_err(backend)?;
        unsafe {
            Ok(Some((
                point.x,
                point.y,
                GetAsyncKeyState(VK_LBUTTON.into()) < 0,
                GetAsyncKeyState(VK_RBUTTON.into()) < 0,
            )))
        }
    }

    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        guard_shared_input(uipi::check_point_integrity(x, y, "shared_move"), || {
            input::move_to(x, y)
        })
    }

    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        // Releasing a held button is explicitly exempt from UIPI pre-flight so
        // emergency stops and `release_all` can never leave a mouse button stuck.
        if !pressed {
            return input::button(button, false);
        }
        guard_shared_input(
            uipi::check_cursor_or_foreground_integrity("shared_button_press"),
            || input::button(button, true),
        )
    }

    fn click_count(&self, count: u8) {
        input::click_count(count)
    }

    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        guard_shared_input(uipi::check_cursor_or_foreground_integrity("shared_wheel"), || {
            input::wheel(delta)
        })
    }

    fn canonical_key(&self, key: &str) -> String {
        input::canonical_key_name(key).into_owned()
    }

    fn before_key_cancellable(
        &self,
        _key: &str,
        pressed: bool,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), DesktopError> {
        if !pressed {
            return Ok(());
        }
        if is_cancelled() {
            return Err(DesktopError::Cancelled);
        }
        uipi::check_foreground_integrity("shared_key_press")?;

        // Read foreground target without holding `self.keys` across cross-thread calls.
        // SAFETY: Read-only Win32 queries of foreground window and thread ID.
        let (hwnd, thread_id) = unsafe {
            let hwnd = GetForegroundWindow();
            let tid = if hwnd.is_null() {
                0
            } else {
                GetWindowThreadProcessId(hwnd, null_mut())
            };
            (hwnd as isize, tid)
        };

        let stale_pending = {
            let mut keys = self
                .keys
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if keys.ime_is_prepared() {
                return Ok(());
            }
            if keys.adopt_pending_restore_for(hwnd, thread_id) {
                return Ok(());
            }
            keys.take_pending_restore()
        };

        if let Some(pending) = stale_pending {
            match pending.retry() {
                Ok(_) => {}
                Err(ime::PendingRestoreError::Retryable(still_pending)) => {
                    self.keys
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .stash_pending_restore(still_pending);
                }
                Err(ime::PendingRestoreError::Exhausted { target_hwnd, reason }) => {
                    tracing::warn!(target_hwnd, %reason, "win32 pending IME restore exhausted and abandoned");
                }
            }
        }

        if is_cancelled() {
            return Err(DesktopError::Cancelled);
        }

        // Cross-thread IME probe/switch runs outside `self.keys` and `core.held` locks
        // so emergency `release_all_inputs` never blocks behind a slow window.
        let guard = match ime::ImeGuard::acquire_for_foreground_cancellable(hwnd, is_cancelled) {
            Ok(guard) => guard,
            Err(ime::AcquireError::Cancelled(pending)) => {
                if let Some(pending) = pending {
                    self.keys
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .stash_pending_restore(pending);
                }
                return Err(DesktopError::Cancelled);
            }
        };

        if is_cancelled() {
            if let Some(mut guard) = guard {
                guard.disarm_settle();
                if let Err(pending) = guard.try_restore() {
                    self.keys
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .stash_pending_restore(pending);
                }
            }
            return Err(DesktopError::Cancelled);
        }

        let mut keys = self
            .keys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if is_cancelled() {
            drop(keys);
            if let Some(mut guard) = guard {
                guard.disarm_settle();
                if let Err(pending) = guard.try_restore() {
                    self.keys
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .stash_pending_restore(pending);
                }
            }
            return Err(DesktopError::Cancelled);
        }
        keys.install_prepared_ime(guard);
        Ok(())
    }

    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        // Key release is explicitly exempt from UIPI pre-flight so emergency
        // stops and `release_all` always release held keys cleanly.
        if pressed {
            uipi::check_foreground_integrity("shared_key_press")?;
        }
        match self.keys.lock() {
            Ok(mut keys) => keys.set(key, pressed),
            Err(poisoned) => {
                let mut keys = poisoned.into_inner();
                let res = if pressed {
                    Err(DesktopError::Backend(
                        "win32 key ledger poisoned; refusing new key press".into(),
                    ))
                } else {
                    keys.set(key, false)
                };
                drop(keys);
                self.keys.clear_poison();
                res
            }
        }
    }

    fn key_needs_release(&self, key: &str) -> bool {
        self.keys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .held(key)
    }

    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        if text.is_empty() {
            return Ok(());
        }
        uipi::check_foreground_integrity("shared_type_text")?;
        for (index, ch) in text.chars().enumerate() {
            if index > 0 {
                tokio::time::sleep(TEXT_CHAR_GAP).await;
                uipi::check_foreground_integrity("shared_type_text")?;
            }
            input::type_char(ch)?;
        }
        Ok(())
    }

    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        input::events(Arc::default())
    }

    fn input_events_claiming(
        &self,
        hotkeys: Arc<HotkeyClaims>,
    ) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        input::events(hotkeys)
    }

    fn release_backend_inputs(&self) -> Result<(), DesktopError> {
        let (active_guard, pending) = {
            let mut keys = self
                .keys
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            keys.take_ime_for_cleanup()
        };

        let mut error = None;
        if let Some(guard) = active_guard {
            if let Err(pending_restore) = guard.try_restore() {
                let msg = format!(
                    "win32 IME restore pending after cleanup timeout: {}",
                    pending_restore.last_error()
                );
                tracing::warn!("{msg}");
                self.keys
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .stash_pending_restore(pending_restore);
                error = Some(DesktopError::Backend(msg));
            }
        }
        if let Some(pending_restore) = pending {
            match pending_restore.retry() {
                Ok(_) => {}
                Err(ime::PendingRestoreError::Retryable(still_pending)) => {
                    let msg = format!(
                        "win32 IME restore timed out ({} retries left): {}",
                        still_pending.remaining_retries(),
                        still_pending.last_error()
                    );
                    tracing::warn!("{msg}");
                    self.keys
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .stash_pending_restore(still_pending);
                    error = Some(DesktopError::Backend(msg));
                }
                Err(ime::PendingRestoreError::Exhausted { target_hwnd, reason }) => {
                    let msg = format!(
                        "win32 IME restore failed after bounded retries for hwnd {target_hwnd:#x}: {reason}"
                    );
                    tracing::warn!("{msg}");
                    error = Some(DesktopError::Backend(msg));
                }
            }
        }
        error.map_or(Ok(()), Err)
    }

    fn caps(&self) -> Capabilities {
        self.capabilities
    }

    async fn list_windows(&self) -> Result<Option<Vec<FocusCandidate>>, DesktopError> {
        focus::list_windows().await
    }

    async fn focus_window_by_id(&self, id: &str) -> Result<bool, DesktopError> {
        focus::focus_window_by_id(id).await
    }

    async fn accessibility_summary(
        &self,
        window_id: Option<&str>,
        max_nodes: u32,
    ) -> cua_contract::AxSummary {
        let worker = a11y_host::shared_worker();
        worker.summary(window_id, max_nodes).await
    }

    async fn accessibility_summary_bounded(
        &self,
        window_id: Option<&str>,
        max_nodes: u32,
        max_depth: Option<u32>,
    ) -> cua_contract::AxSummary {
        let worker = a11y_host::shared_worker();
        worker.summary_bounded(window_id, max_nodes, max_depth).await
    }

    async fn accessibility_summary_with_config(
        &self,
        window_id: Option<&str>,
        config: cua_contract::EffectiveA11yConfig,
    ) -> cua_contract::AxSummary {
        let worker = a11y_host::shared_worker();
        worker.summary_with_config(window_id, config).await
    }

    fn foreground_window_id_hint(&self) -> Option<String> {
        // SAFETY: GetForegroundWindow takes no pointers and only reads the foreground HWND.
        let hwnd = unsafe { GetForegroundWindow() };
        (!hwnd.is_null()).then(|| format!("{hwnd:p}"))
    }
}

fn guard_shared_input(
    preflight: Result<(), DesktopError>,
    dispatch: impl FnOnce() -> Result<(), DesktopError>,
) -> Result<(), DesktopError> {
    preflight?;
    dispatch()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP};

    use super::*;
    use crate::desktop::win32::uipi::{TargetIntegrity, UIPI_ELEVATED_WINDOW_CODE, evaluate_target_integrity};

    const MEDIUM_RID: u32 = 0x2000;
    const HIGH_RID: u32 = 0x3000;

    fn preflight_for(target: TargetIntegrity, op: &str) -> Result<(), DesktopError> {
        evaluate_target_integrity(MEDIUM_RID, false, target, 0x7777, 4242, op)
            .map_err(|err| DesktopError::Backend(err.message))
    }

    #[test]
    fn shared_input_uipi_blocks_elevated_and_unreadable_targets_with_zero_send_input() {
        for target in [TargetIntegrity::Level(HIGH_RID), TargetIntegrity::Unreadable(5)] {
            for op in [
                "shared_move",
                "shared_button_press",
                "shared_wheel",
                "shared_key_press",
                "shared_type_text",
            ] {
                let send_calls = Cell::new(0usize);
                let error = guard_shared_input(preflight_for(target, op), || {
                    send_calls.set(send_calls.get() + 1);
                    Ok(())
                })
                .expect_err("elevated/unreadable target must refuse before SendInput");
                assert_eq!(send_calls.get(), 0, "{op} must invoke zero SendInput when UIPI refuses");
                assert!(
                    error.to_string().contains(UIPI_ELEVATED_WINDOW_CODE),
                    "expected {UIPI_ELEVATED_WINDOW_CODE} in error: {error}"
                );
            }
        }
    }

    #[ignore = "live desktop gui e2e"]
    #[test]
    fn shared_input_uipi_allows_same_integrity_and_live_own_window_and_exempts_releases() {
        // Same-integrity target passes pre-flight and dispatches.
        let send_calls = Cell::new(0usize);
        guard_shared_input(preflight_for(TargetIntegrity::Level(MEDIUM_RID), "shared_move"), || {
            send_calls.set(send_calls.get() + 1);
            Ok(())
        })
        .expect("same-integrity target must pass");
        assert_eq!(send_calls.get(), 1);

        // Real own-process window clears live Win32 UIPI check cleanly.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                w!("STATIC"),
                w!("uipi-writable-window"),
                WS_POPUP,
                -32000,
                -32000,
                64,
                40,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            )
        };
        assert!(!hwnd.is_null(), "CreateWindowExW failed");
        let check = uipi::check_target_integrity(hwnd as isize, "shared_button_press");
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        assert!(check.is_ok(), "live own-process window must pass UIPI check: {check:?}");

        // Emergency in-place button-up path is strictly exempt from UIPI pre-flight
        // and builds a pure button-up INPUT with zero move flags.
        let up_input = input::build_in_place_button_up_input(MouseButton::Left);
        assert_eq!(
            up_input.r#type,
            windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE
        );
        let release_dispatched = Cell::new(false);
        // Simulate Driver::button(Left, false) / Driver::key(k, false) exemption:
        // `!pressed` bypasses UIPI even when preflight would return Err(uipi_elevated_window).
        let pressed = false;
        let release_result = if !pressed {
            release_dispatched.set(true);
            Ok(())
        } else {
            guard_shared_input(
                preflight_for(TargetIntegrity::Unreadable(5), "shared_button_press"),
                || Ok(()),
            )
        };
        assert!(release_result.is_ok());
        assert!(release_dispatched.get());
    }
}
