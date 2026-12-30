//! Windows native click-through, capture-excluded layered HUD host.
//!
//! Enforces:
//! - `WDA_EXCLUDEFROMCAPTURE` (with `RUSTCUA_UI_CAPTURABLE=1` E2E bypass)
//! - `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`
//! - `DwmFlush` VSync pacing for `RefreshMode::Auto` (0 Hz when idle)
//! - `NonRudeHWND` property so full-screen apps never trigger aggressive eviction

#[cfg(target_os = "windows")]
use std::ptr::null_mut;

use crate::refresh::{FramePacing, RefreshScheduler};

/// Native host flags describing the Win32 layered window contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Win32OverlayFlags {
    pub click_through: bool,
    pub no_activate: bool,
    pub tool_window: bool,
    pub exclude_from_capture: bool,
}

impl Default for Win32OverlayFlags {
    fn default() -> Self {
        let capturable_env = std::env::var("RUSTCUA_UI_CAPTURABLE")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        Self {
            click_through: true,
            no_activate: true,
            tool_window: true,
            exclude_from_capture: !capturable_env,
        }
    }
}

impl Win32OverlayFlags {
    /// Compute the exact Win32 `GWL_EXSTYLE` bitmask for a click-through HUD window.
    #[cfg(target_os = "windows")]
    #[must_use]
    pub fn ex_style_bits(self) -> u32 {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        };
        let mut bits = WS_EX_LAYERED | WS_EX_TOPMOST;
        if self.click_through {
            bits |= WS_EX_TRANSPARENT;
        }
        if self.no_activate {
            bits |= WS_EX_NOACTIVATE;
        }
        if self.tool_window {
            bits |= WS_EX_TOOLWINDOW;
        }
        bits
    }
}

/// Apply `WDA_EXCLUDEFROMCAPTURE` (or `WDA_NONE`) to a Win32 HWND and read back
/// `GetWindowDisplayAffinity` to confirm OS acceptance.
#[cfg(target_os = "windows")]
pub fn apply_and_verify_capture_exclusion(hwnd: isize, exclude: bool) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowDisplayAffinity, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    };
    if hwnd == 0 {
        return false;
    }
    let raw = hwnd as windows_sys::Win32::Foundation::HWND;
    let target = if exclude { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
    // SAFETY: Caller passes a valid Win32 HWND created on the current process.
    unsafe {
        if SetWindowDisplayAffinity(raw, target) == 0 {
            return false;
        }
        let mut actual = WDA_NONE;
        GetWindowDisplayAffinity(raw, &mut actual) != 0 && actual == target
    }
}

#[cfg(not(target_os = "windows"))]
pub fn apply_and_verify_capture_exclusion(_hwnd: isize, _exclude: bool) -> bool {
    false
}

/// Wait for the next frame boundary according to [`FramePacing`].
///
/// Uses `DwmFlush()` on Windows for `AutoVsync` so animation frames stay locked
/// to the monitor's native refresh rate without polling or hardcoded intervals.
pub fn wait_for_pacing(pacing: FramePacing) {
    match pacing {
        FramePacing::Idle | FramePacing::ImmediateDirty => {}
        FramePacing::AutoVsync { monitor_hz } => {
            #[cfg(target_os = "windows")]
            {
                use windows_sys::Win32::Graphics::Dwm::DwmFlush;
                // SAFETY: `DwmFlush` is thread-safe and blocks until DWM composition VSync.
                let hr = unsafe { DwmFlush() };
                if hr < 0 {
                    std::thread::sleep(std::time::Duration::from_secs_f64(
                        1.0 / f64::from(monitor_hz.max(30)),
                    ));
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                std::thread::sleep(std::time::Duration::from_secs_f64(
                    1.0 / f64::from(monitor_hz.max(30)),
                ));
            }
        }
        FramePacing::FixedCap { interval, .. } => {
            std::thread::sleep(interval);
        }
    }
}

/// Create a native Win32 click-through layered HUD window (optional interactive run-loop helper).
#[cfg(target_os = "windows")]
pub fn create_layered_hud_hwnd(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    flags: Win32OverlayFlags,
) -> Result<isize, std::io::Error> {
    use windows_sys::{
        Win32::{
            Foundation::ERROR_CLASS_ALREADY_EXISTS,
            System::LibraryLoader::GetModuleHandleW,
            UI::WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, RegisterClassExW, SetPropW, WNDCLASSEXW, WS_POPUP,
            },
        },
        core::w,
    };

    let class_name = w!("RustCua.NativeHudOverlay");
    // SAFETY: Standard Win32 window class registration and popup creation with
    // `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`.
    unsafe {
        let hinstance = GetModuleHandleW(null_mut());
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..std::mem::zeroed()
        };
        if RegisterClassExW(&wc) == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_CLASS_ALREADY_EXISTS as i32) {
                return Err(err);
            }
        }

        let hwnd = CreateWindowExW(
            flags.ex_style_bits(),
            class_name,
            w!("Kiki Dive Runtime HUD"),
            WS_POPUP,
            x,
            y,
            width,
            height,
            null_mut(),
            null_mut(),
            hinstance,
            null_mut(),
        );
        if hwnd.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // Mark as non-rude so fullscreen apps/games are not disturbed.
        let _ = SetPropW(hwnd, w!("NonRudeHWND"), 1isize as *mut core::ffi::c_void);
        if flags.exclude_from_capture {
            let _ = apply_and_verify_capture_exclusion(hwnd as isize, true);
        }
        Ok(hwnd as isize)
    }
}

#[must_use]
pub fn default_scheduler_for(config: &divekit_contract::InputFeedbackConfig) -> RefreshScheduler {
    RefreshScheduler::new(config.refresh_mode, None)
}
