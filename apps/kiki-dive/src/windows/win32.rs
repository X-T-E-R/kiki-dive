//! Windows placed through Win32, in the pixels the backend counts in: points
//! would round differently on displays of different scales.

use kiki_desktop_core::capsule::layout::{MonitorWorkArea, PhysicalRect};
use nsh_core::{
    element::desktop::WindowRef,
    prelude::*,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, RECT},
    Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    },
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::{
            GetWindowDisplayAffinity, GetWindowRect, HWND_TOPMOST, IsWindowVisible, MONITORINFOF_PRIMARY, SWP_NOACTIVATE, SWP_NOOWNERZORDER,
            SetWindowDisplayAffinity, SetWindowPos, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
        },
    },
};

fn pixels(rect: RECT) -> PhysicalRect {
    PhysicalRect::new(
        rect.left,
        rect.top,
        rect.right.saturating_sub(rect.left).max(0) as u32,
        rect.bottom.saturating_sub(rect.top).max(0) as u32,
    )
}

fn failed(what: &str) -> String {
    format!("{what}：{}", std::io::Error::last_os_error())
}

/// `rect` in points, on a monitor of `scale`.
pub fn frame(rect: PhysicalRect, scale: f64) -> Bounds<Points> {
    let at = |v: f64| Points((v / scale) as f32);
    Bounds::new(
        point(at(f64::from(rect.x)), at(f64::from(rect.y))),
        size(at(f64::from(rect.w)), at(f64::from(rect.h))),
    )
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, into: LPARAM) -> i32 {
    // SAFETY: `into` is the vector `monitors` passed, alive for the enumeration.
    let found = unsafe { &mut *(into as *mut Vec<(MonitorWorkArea, bool)>) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a handle the enumeration gave, and a structure of the stated size.
    if unsafe { GetMonitorInfoW(monitor, &raw mut info) } == 0 {
        return 1;
    }
    let (mut dpi, mut same) = (96_u32, 96_u32);
    // SAFETY: as above; both out pointers are of live locals.
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dpi, &raw mut same) };
    found.push((
        MonitorWorkArea::new(pixels(info.rcWork), f64::from(dpi) / 96.0),
        info.dwFlags & MONITORINFOF_PRIMARY != 0,
    ));
    1
}

pub fn monitors() -> Result<(Vec<MonitorWorkArea>, MonitorWorkArea), String> {
    let mut found: Vec<(MonitorWorkArea, bool)> = Vec::new();
    // SAFETY: `collect` takes the pointer as the vector it is, during the call.
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(collect),
            (&raw mut found) as LPARAM,
        );
    }
    let primary = found
        .iter()
        .find(|(_, primary)| *primary)
        .or_else(|| found.first())
        .map(|(monitor, _)| *monitor)
        .ok_or("没有找到显示器。")?;
    Ok((found.into_iter().map(|(monitor, _)| monitor).collect(), primary))
}

/// Runs `f` with the platform's window that shows `root`, on its thread.
async fn with_window<T: Send + 'static>(
    root: ElementRef,
    f: impl FnOnce(HWND) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let node = root.node().ok_or("窗口内容尚未就绪。")?;
    run_on_main_thread(move || {
        let bounds = nsh_platform_windows::element_bounds(node).ok_or("窗口尚未创建。")?;
        f(bounds.window.0)
    })
    .await
    .map_err(|err| format!("窗口线程没有响应：{err}"))?
}

pub async fn place(_: &WindowRef, root: ElementRef, rect: PhysicalRect) -> Result<(), String> {
    with_window(root, move |hwnd| {
        // SAFETY: a live window of this thread.
        let placed = unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                rect.x,
                rect.y,
                rect.w as i32,
                rect.h as i32,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            )
        };
        if placed == 0 {
            return Err(failed("移动窗口失败"));
        }
        Ok(())
    })
    .await
}

/// The window itself keeps what it is told.
pub type Dress = ();

/// Keeps the window out of screenshots, the assistant's own above all.
/// [`in_screenshots`] tells whether the system does.
pub async fn dress(root: ElementRef) -> Result<Dress, String> {
    let affinity = if super::capturable() { WDA_NONE } else { WDA_EXCLUDEFROMCAPTURE };
    with_window(root, move |hwnd| {
        // SAFETY: a live window of this process.
        if unsafe { SetWindowDisplayAffinity(hwnd, affinity) } == 0 {
            // Windows before 10 2004 cannot; the window still works.
            tracing::warn!("{}", failed("窗口无法排除在截图之外"));
        }
        Ok(())
    })
    .await
}

pub async fn visible(_: &WindowRef, root: ElementRef) -> Result<bool, String> {
    // SAFETY: a live window of this thread.
    with_window(root, |hwnd| Ok(unsafe { IsWindowVisible(hwnd) } != 0)).await
}

pub async fn rect(_: &WindowRef, root: ElementRef) -> Result<PhysicalRect, String> {
    with_window(root, |hwnd| {
        let mut rect = RECT::default();
        // SAFETY: a live window of this thread and a local out pointer.
        if unsafe { GetWindowRect(hwnd, &raw mut rect) } == 0 {
            return Err(failed("读取窗口位置失败"));
        }
        Ok(pixels(rect))
    })
    .await
}

/// Whether screenshots show the window, as the system has it.
pub async fn in_screenshots(root: ElementRef) -> Result<bool, String> {
    with_window(root, |hwnd| {
        let mut affinity = WDA_NONE;
        // SAFETY: a live window of this process and a local out pointer.
        if unsafe { GetWindowDisplayAffinity(hwnd, &raw mut affinity) } == 0 {
            return Err(failed("读取窗口的截图设置失败"));
        }
        Ok(affinity != WDA_EXCLUDEFROMCAPTURE)
    })
    .await
}
