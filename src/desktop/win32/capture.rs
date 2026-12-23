// Ported from upstream trycua/cua (libs/cua-driver/rust/crates/platform-windows/src/capture.rs:896-1145)
//! Windows window capture ladder (`PrintWindow(PW_RENDERFULLCONTENT)` -> black-frame detection
//! -> WGC -> DXGI -> screen-region `BitBlt`).
//!
//! The ladder follows upstream trycua/cua (`libs/cua-driver/rust/crates/platform-windows/src/capture.rs`):
//! minimized windows fail loudly instead of returning a deceptive all-black bitmap; fullscreen
//! flip-model Direct3D windows prefer DXGI Desktop Duplication; XAML / WinUI3 / UWP targets prefer
//! Windows.Graphics.Capture; and every screen-region or display-output frame reports its real
//! [`CaptureSource`] instead of claiming to be the target window's own pixels.
//!
//! All coordinate and window-size reads run under [`PhysicalPixels`] (Per-Monitor V2 thread
//! context) so `GetWindowRect`, `GetWindowDC`, `PrintWindow`, `BitBlt`, and DWM frame bounds stay
//! in physical pixels, matching `SendInput` and the rest of the Win32 backend.

use std::{io, ptr::null_mut};

use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, RECT},
    Graphics::{
        Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
        Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS,
            DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC, GetDIBits, GetWindowDC, HBITMAP, HDC, HGDIOBJ,
            HMONITOR, ReleaseDC, SRCCOPY, SelectObject,
        },
    },
    UI::WindowsAndMessaging::{
        EnumChildWindows, GA_ROOT, GW_HWNDPREV, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetWindow, GetWindowLongPtrW,
        GetWindowRect, IsIconic, IsWindow, IsWindowVisible, WS_EX_LAYERED, WS_EX_TRANSPARENT,
    },
};

use super::gdi::PhysicalPixels;
use super::{Rect, RgbaImage};

const PW_RENDERFULLCONTENT: u32 = 0x2;

/// Window classes that identify a XAML / WinUI3 / UWP host.
/// Ported from upstream trycua/cua (`libs/cua-driver/rust/crates/platform-windows/src/input/keyboard.rs:64-70`).
const XAML_HOST_CLASSES: &[&str] = &[
    "ApplicationFrameWindow",
    "WinUIDesktopWin32WindowClass",
    "Windows.UI.Core.CoreWindow",
    "Microsoft.UI.Content.DesktopChildSiteBridge",
];

#[link(name = "user32")]
unsafe extern "system" {
    /// `PrintWindow` lives in `Win32::Storage::Xps` in `windows-sys`, which is not part of the
    /// root crate's enabled feature set; bind the same `user32.dll` export directly.
    fn PrintWindow(hwnd: HWND, hdc_blt: HDC, flags: u32) -> i32;
}

type Bounds = (i32, i32, i32, i32);

/// Where the pixels of a captured frame actually came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureSource {
    /// Pixels read from the target window's own surface (PrintWindow or WGC).
    Window,
    /// Pixels read from the display composite; `occluded` reports whether another window covered
    /// the target when the frame was taken.
    Screen { occluded: bool },
}

impl CaptureSource {
    /// True when another window visibly covered the target for a screen-source frame.
    pub fn occluded(self) -> bool {
        matches!(self, Self::Screen { occluded: true })
    }
}

/// Physical-pixel screen rectangle of a captured frame, used to map frame pixels back to screen
/// coordinates. Ported from `capture.rs:57-104`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FrameGeometry {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl FrameGeometry {
    /// Build from GDI `(left, top, right, bottom)` bounds, rejecting empty or overflowing rects.
    pub fn from_bounds((left, top, right, bottom): Bounds) -> Option<Self> {
        let width = right.checked_sub(left)?;
        let height = bottom.checked_sub(top)?;
        (width > 0 && height > 0).then_some(Self {
            left,
            top,
            width,
            height,
        })
    }

    /// Inset the frame to the DWM extended-frame bounds with the 1-px hairline trim used by the
    /// donor so Win11 rounded-corner stroke pixels never leak into the frame. Keeps `self` when
    /// the bounds are missing, degenerate, or not strictly inside the window rect.
    pub fn cropped(self, bounds: Option<Bounds>) -> Self {
        let crop = bounds.and_then(|(left, top, right, bottom)| {
            Self::from_bounds((
                left.checked_add(1)?,
                top.checked_add(1)?,
                right.checked_sub(1)?,
                bottom.checked_sub(1)?,
            ))
        });
        crop.filter(|crop| {
            let x = i64::from(crop.left) - i64::from(self.left);
            let y = i64::from(crop.top) - i64::from(self.top);
            x >= 0
                && y >= 0
                && x + i64::from(crop.width) <= i64::from(self.width)
                && y + i64::from(crop.height) <= i64::from(self.height)
        })
        .unwrap_or(self)
    }

    /// Map a screen coordinate to frame-local pixel coordinates when it lies inside this frame.
    pub fn local_point(self, x: i32, y: i32) -> Option<(f64, f64)> {
        let x = i64::from(x) - i64::from(self.left);
        let y = i64::from(y) - i64::from(self.top);
        (x >= 0 && y >= 0 && x < i64::from(self.width) && y < i64::from(self.height)).then_some((x as f64, y as f64))
    }
}

/// Tightly packed top-down 32-bit BGRA pixels plus the window geometry they cover.
#[derive(Clone, Debug)]
pub struct RawBgraFrame {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub geometry: FrameGeometry,
}

/// Final capture result handed to callers: opaque RGBA pixels, truthful source, frame geometry and
/// the backend that produced the pixels (`"print_window"`, `"wgc"`, `"dxgi"`, `"screen_bitblt"`).
#[derive(Clone, Debug)]
pub struct CapturedWindowFrame {
    pub image: image::RgbaImage,
    pub source: CaptureSource,
    pub geometry: FrameGeometry,
    pub backend: &'static str,
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("window {hwnd:#x} is minimized and has no rendered content")]
    MinimizedWindow { hwnd: isize },
    #[error("window {hwnd:#x} is not a valid window")]
    InvalidWindow { hwnd: isize },
    #[error("window {hwnd:#x} has invalid bounds")]
    InvalidBounds { hwnd: isize },
    #[error("window capture failed: {0}")]
    Backend(String),
}

/// Optional occlusion-immune capture extensions implemented outside the root crate (WGC and DXGI
/// Desktop Duplication live in `cua-a11y`). Methods return `Ok(None)`/`Err` when the extension
/// cannot serve the request so the ladder falls through without masking the real source.
pub trait WindowCaptureExtensions {
    /// Capture the single monitor covered by `window_rect` through DXGI Desktop Duplication.
    /// Returns `Ok(None)` unless the target is shown, opaque, unmoved, and fully covers exactly
    /// one monitor; `RawBgraFrame::geometry` is the cropped window frame inside that output.
    fn capture_dxgi_fullscreen(&self, hwnd: isize, window_rect: Rect) -> Result<Option<RawBgraFrame>, CaptureError>;

    /// Capture the window's own composited surface through Windows.Graphics.Capture (hardware
    /// with WARP software fallback). Must not return an all-black frame.
    fn capture_wgc(&self, hwnd: isize) -> Result<RawBgraFrame, CaptureError>;
}

/// Default extensions for callers that have not attached the `cua-a11y` WGC/DXGI providers.
pub struct NoCaptureExtensions;

impl WindowCaptureExtensions for NoCaptureExtensions {
    fn capture_dxgi_fullscreen(&self, _hwnd: isize, _window_rect: Rect) -> Result<Option<RawBgraFrame>, CaptureError> {
        Ok(None)
    }

    fn capture_wgc(&self, _hwnd: isize) -> Result<RawBgraFrame, CaptureError> {
        Err(CaptureError::Backend("wgc extension not attached".into()))
    }
}

/// Capture one window using the full ladder without external WGC/DXGI providers.
pub fn capture_window(hwnd: isize) -> Result<CapturedWindowFrame, CaptureError> {
    capture_window_with_extensions(hwnd, &NoCaptureExtensions)
}

/// Capture one window through the donor ladder:
/// 1. Validate the window and reject iconic (minimized) windows loudly.
/// 2. Prefer DXGI Desktop Duplication for fullscreen display-scanned-out windows.
/// 3. For XAML / WinUI3 / UWP targets prefer WGC, then screen-region `BitBlt`, then PrintWindow.
/// 4. For regular windows run `PrintWindow(PW_RENDERFULLCONTENT)` (falling back to a same-window
///    DC `BitBlt`), crop to the DWM frame, and when the frame is mostly black descend through
///    WGC, DXGI (only when one monitor is covered), and finally screen-region `BitBlt`.
///
/// `WS_EX_LAYERED` windows skip PrintWindow entirely (the donor reports that PrintWindow on a
/// layered surface can terminate the process) and go straight to WGC then screen-region `BitBlt`.
pub fn capture_window_with_extensions(
    hwnd: isize,
    extensions: &dyn WindowCaptureExtensions,
) -> Result<CapturedWindowFrame, CaptureError> {
    // SAFETY: PhysicalPixels sets Per-Monitor V2 awareness on this thread and restores the
    // previous context when the guard drops at the end of this function.
    let _pixels = PhysicalPixels::enter()
        .map_err(|error| CaptureError::Backend(format!("SetThreadDpiAwarenessContext failed: {error}")))?;
    if hwnd == 0 || !window_exists(hwnd) {
        return Err(CaptureError::InvalidWindow { hwnd });
    }
    let target = hwnd as HWND;
    if window_is_minimized(target) {
        return Err(CaptureError::MinimizedWindow { hwnd });
    }
    let (geometry, dwm_bounds) = window_geometry(target, hwnd)?;
    let window_rect = Rect {
        x: geometry.left,
        y: geometry.top,
        width: u32::try_from(geometry.width).map_err(|_| CaptureError::InvalidBounds { hwnd })?,
        height: u32::try_from(geometry.height).map_err(|_| CaptureError::InvalidBounds { hwnd })?,
    };

    let mut failures = Vec::new();

    if window_is_layered(target) {
        return capture_layered_window(hwnd, target, extensions, &mut failures);
    }

    // A fullscreen flip-model Direct3D window bypasses DWM composition: it is scanned out
    // directly by the display controller, so DWM's copy stays frozen at the last composed frame.
    match extensions.capture_dxgi_fullscreen(hwnd, window_rect) {
        Ok(Some(frame)) => {
            match extension_frame_to_captured(frame, CaptureSource::Screen { occluded: false }, "dxgi", false) {
                Ok(captured) => return Ok(captured),
                Err(error) => {
                    tracing::debug!("capture: DXGI frame unusable for hwnd {hwnd:#x}: {error}");
                    failures.push(format!("DXGI Desktop Duplication: {error}"));
                }
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::debug!("capture: DXGI unavailable for hwnd {hwnd:#x}: {error}");
            failures.push(format!("DXGI Desktop Duplication: {error}"));
        }
    }

    // XAML / WinUI3 / UWP targets render through DirectComposition and have no GDI back buffer
    // for PrintWindow; WGC is the first truthful path, screen-region BitBlt second, PrintWindow
    // only as a last resort.
    if is_xaml_host_hwnd(hwnd) {
        match extensions.capture_wgc(hwnd) {
            Ok(frame) => match extension_frame_to_captured(frame, CaptureSource::Window, "wgc", true) {
                Ok(captured) => return Ok(captured),
                Err(error) => {
                    tracing::warn!(
                        "capture: WGC frame unusable for XAML hwnd {hwnd:#x}: {error}; \
                             falling back to screen-region BitBlt"
                    );
                    failures.push(format!("WGC: {error}"));
                }
            },
            Err(error) => {
                tracing::warn!(
                    "capture: WGC failed for XAML hwnd {hwnd:#x}: {error}; \
                     falling back to screen-region BitBlt"
                );
                failures.push(format!("WGC: {error}"));
            }
        }
        let occluded = target_is_obscured(hwnd);
        match capture_screen_region(target, hwnd) {
            Ok((pixels, width, height, frame_geometry)) => {
                return bgra_frame_to_captured(
                    pixels,
                    width,
                    height,
                    frame_geometry,
                    CaptureSource::Screen { occluded },
                    "screen_bitblt",
                );
            }
            Err(error) => {
                tracing::warn!(
                    "capture: XAML hwnd {hwnd:#x} screen-region BitBlt failed: {error}; \
                     falling back to PrintWindow"
                );
                failures.push(format!("screen-region BitBlt: {error}"));
            }
        }
    }

    match capture_via_print_window(
        hwnd,
        target,
        extensions,
        geometry,
        dwm_bounds,
        window_rect,
        &mut failures,
    ) {
        Ok(captured) => Ok(captured),
        Err(CaptureError::Backend(detail)) => {
            if failures.is_empty() {
                Err(CaptureError::Backend(detail))
            } else {
                Err(CaptureError::Backend(format!(
                    "{detail}; earlier attempts: {}",
                    failures.join("; ")
                )))
            }
        }
        Err(other) => Err(other),
    }
}

fn capture_layered_window(
    hwnd: isize,
    target: HWND,
    extensions: &dyn WindowCaptureExtensions,
    failures: &mut Vec<String>,
) -> Result<CapturedWindowFrame, CaptureError> {
    match extensions.capture_wgc(hwnd) {
        Ok(frame) => match extension_frame_to_captured(frame, CaptureSource::Window, "wgc", true) {
            Ok(captured) => return Ok(captured),
            Err(error) => failures.push(format!("WGC: {error}")),
        },
        Err(error) => failures.push(format!("WGC: {error}")),
    }
    let occluded = target_is_obscured(hwnd);
    match capture_screen_region(target, hwnd) {
        Ok((pixels, width, height, frame_geometry)) => bgra_frame_to_captured(
            pixels,
            width,
            height,
            frame_geometry,
            CaptureSource::Screen { occluded },
            "screen_bitblt",
        ),
        Err(error) => {
            failures.push(format!("screen-region BitBlt: {error}"));
            Err(CaptureError::Backend(format!(
                "layered window {hwnd:#x} capture failed (PrintWindow skipped for WS_EX_LAYERED): {}",
                failures.join("; ")
            )))
        }
    }
}

fn capture_via_print_window(
    hwnd: isize,
    target: HWND,
    extensions: &dyn WindowCaptureExtensions,
    geometry: FrameGeometry,
    dwm_bounds: Option<Bounds>,
    window_rect: Rect,
    failures: &mut Vec<String>,
) -> Result<CapturedWindowFrame, CaptureError> {
    let width = geometry.width;
    let height = geometry.height;

    let window_dc = acquire_window_dc(target)?;
    let surface = GdiSurface::new(window_dc, target, width, height)?;

    // Size to the whole window rect (not the client rect): PrintWindow paints the full window
    // 1:1 from (0, 0), and dialogs may place buttons outside the standard client area.
    if print_window(target, surface.dc) == 0 {
        // Fall back to a BitBlt from the same window DC when PrintWindow refuses.
        // SAFETY: both DCs are live and owned by this thread; sizes come from validated window bounds.
        let blt_ok = unsafe { BitBlt(surface.dc, 0, 0, width, height, surface.source_dc, 0, 0, SRCCOPY) };
        if blt_ok == 0 {
            return Err(CaptureError::Backend(format!(
                "PrintWindow and window-DC BitBlt both failed for hwnd {hwnd:#x}"
            )));
        }
    }
    let pixels = read_gdi_pixels(&surface, width, height)?;
    drop(surface);

    let cropped_geometry = geometry.cropped(dwm_bounds);
    let pixels = crop_bgra_to_geometry(pixels, geometry, cropped_geometry)?;
    let cropped_width = u32::try_from(cropped_geometry.width).map_err(|_| CaptureError::InvalidBounds { hwnd })?;
    let cropped_height = u32::try_from(cropped_geometry.height).map_err(|_| CaptureError::InvalidBounds { hwnd })?;

    if !is_mostly_black_bgra(&pixels) {
        let image = bgra_to_rgba_image(pixels, cropped_width, cropped_height)?;
        return Ok(CapturedWindowFrame {
            image,
            source: CaptureSource::Window,
            geometry: cropped_geometry,
            backend: "print_window",
        });
    }

    // PrintWindow returned the all-black DirectComposition sentinel. Recovery order:
    // 1. WGC (occlusion-immune window surface), 2. DXGI Desktop Duplication (only when the
    // window covers one monitor; the extension returns Ok(None) otherwise), 3. screen-region
    // BitBlt (truthfully marked as Screen with its occlusion state).
    match extensions.capture_wgc(hwnd) {
        Ok(frame) => match extension_frame_to_captured(frame, CaptureSource::Window, "wgc", true) {
            Ok(captured) => return Ok(captured),
            Err(error) => {
                tracing::warn!(
                    "capture: PrintWindow returned black and WGC frame unusable for hwnd {hwnd:#x}: \
                     {error}; trying DXGI then screen-region BitBlt"
                );
                failures.push(format!("WGC: {error}"));
            }
        },
        Err(error) => {
            tracing::warn!(
                "capture: PrintWindow returned black and WGC failed for hwnd {hwnd:#x}: {error}; \
                 trying DXGI then screen-region BitBlt"
            );
            failures.push(format!("WGC: {error}"));
        }
    }
    match extensions.capture_dxgi_fullscreen(hwnd, window_rect) {
        Ok(Some(frame)) => {
            match extension_frame_to_captured(frame, CaptureSource::Screen { occluded: false }, "dxgi", false) {
                Ok(captured) => return Ok(captured),
                Err(error) => failures.push(format!("DXGI Desktop Duplication: {error}")),
            }
        }
        Ok(None) => {}
        Err(error) => failures.push(format!("DXGI Desktop Duplication: {error}")),
    }
    let occluded = target_is_obscured(hwnd);
    match capture_screen_region(target, hwnd) {
        Ok((pixels, width, height, frame_geometry)) => bgra_frame_to_captured(
            pixels,
            width,
            height,
            frame_geometry,
            CaptureSource::Screen { occluded },
            "screen_bitblt",
        ),
        Err(error) => Err(CaptureError::Backend(format!(
            "PrintWindow returned a mostly-black bitmap for hwnd {hwnd:#x} and no usable \
             WGC/DXGI frame was available; screen-region fallback failed: {error}; other attempts: {}",
            failures.join("; ")
        ))),
    }
}

/// True when the sparse sample of `bgra` is at least 99.5% RGB-black. Ported from `capture.rs:169-192`.
///
/// After GetDIBits we have BGRA bytes from PrintWindow. If essentially every pixel is black
/// (regardless of alpha), treat the capture as "PrintWindow didn't render this surface" and let
/// the caller fall back. Sampling every `pixel_count / 1024`th pixel keeps the heuristic cheap on
/// 4K windows; legitimate dark UI that is not near-uniformly black does not trip the fallback.
pub fn is_mostly_black_bgra(bgra: &[u8]) -> bool {
    if bgra.len() < 16 {
        return true;
    }
    let pixel_count = bgra.len() / 4;
    if pixel_count == 0 {
        return true;
    }
    let stride = (pixel_count / 1024).max(1);
    let mut sampled = 0usize;
    let mut black = 0usize;
    for i in (0..pixel_count).step_by(stride) {
        let off = i * 4;
        // BGRA layout: black when B + G + R == 0, regardless of alpha.
        if bgra[off] == 0 && bgra[off + 1] == 0 && bgra[off + 2] == 0 {
            black += 1;
        }
        sampled += 1;
    }
    sampled > 0 && (black * 200) >= (sampled * 199)
}

/// Reports whether another visible top-level window currently overlaps the target's DWM frame.
///
/// Walks the z-order above the target's root (`GetWindow(hwnd, GW_HWNDPREV)`), skipping windows
/// that are invisible, minimized, DWM-cloaked, layered, or click-through, and checks rectangle
/// intersection against the target's visible frame.
///
/// UNTESTED: needs real overlapping top-level windows on an interactive desktop; unit tests cover
/// the pure bounds arithmetic only. Verify manually by covering a target window with Notepad and
/// observing `CaptureSource::Screen { occluded: true }` on the screen-region fallback.
pub fn target_is_obscured(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let Ok(_pixels) = PhysicalPixels::enter() else {
        return false;
    };
    let target = hwnd as HWND;
    let Ok((geometry, dwm_bounds)) = window_geometry(target, hwnd) else {
        return false;
    };
    let frame = geometry.cropped(dwm_bounds);
    let frame_rect = (
        i64::from(frame.left),
        i64::from(frame.top),
        i64::from(frame.left) + i64::from(frame.width),
        i64::from(frame.top) + i64::from(frame.height),
    );
    // SAFETY: IsWindow, GetAncestor, and GetWindow only inspect window handles and return null/0
    // for invalid ones; no pointers are dereferenced.
    let mut above = unsafe {
        if IsWindow(target) == 0 || IsWindowVisible(target) == 0 {
            return false;
        }
        let root = GetAncestor(target, GA_ROOT);
        let root = if root.is_null() { target } else { root };
        GetWindow(root, GW_HWNDPREV)
    };
    while !above.is_null() {
        // SAFETY: `above` came from the top-level z-order chain; GetWindow tolerates invalid handles.
        let next = unsafe { GetWindow(above, GW_HWNDPREV) };
        if window_occludes(above, frame_rect) {
            return true;
        }
        above = next;
    }
    false
}

fn window_occludes(window: HWND, target: (i64, i64, i64, i64)) -> bool {
    // SAFETY: every query below only reads window state for a handle from the z-order chain.
    let (visible, iconic) = unsafe { (IsWindowVisible(window) != 0, IsIconic(window) != 0) };
    if !visible || iconic {
        return false;
    }
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a valid u32 out-pointer and its byte size is supplied.
    let cloaked_hr = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED as u32,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    if cloaked_hr >= 0 && cloaked != 0 {
        return false;
    }
    // SAFETY: GetWindowLongPtrW reads the extended style of a valid window handle.
    let ex_style = unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32;
    if ex_style & (WS_EX_TRANSPARENT | WS_EX_LAYERED) != 0 {
        return false;
    }
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid RECT out-pointer.
    if unsafe { GetWindowRect(window, &mut rect) } == 0 {
        // An unreadable rectangle above the target cannot be proven not to cover it.
        return true;
    }
    let other = (
        i64::from(rect.left),
        i64::from(rect.top),
        i64::from(rect.right),
        i64::from(rect.bottom),
    );
    target.0.max(other.0) < target.2.min(other.2) && target.1.max(other.1) < target.3.min(other.3)
}

/// True when `hwnd` is a XAML / WinUI3 / UWP host: its own class matches a known XAML host class,
/// or a descendant child window (`EnumChildWindows`) carries one — WinUI3 frames keep a plain
/// Win32 top-level frame and host XAML in a child site bridge window.
pub fn is_xaml_host_hwnd(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let target = hwnd as HWND;
    // SAFETY: IsWindow validates the caller-supplied handle without dereferencing it.
    if unsafe { IsWindow(target) } == 0 {
        return false;
    }
    if window_class_name(target).as_deref().is_some_and(is_xaml_host_class) {
        return true;
    }
    has_xaml_descendant_window(target)
}

fn is_xaml_host_class(class: &str) -> bool {
    XAML_HOST_CLASSES.contains(&class)
}

fn window_class_name(hwnd: HWND) -> Option<String> {
    let mut buffer = [0u16; 256];
    // SAFETY: `buffer` is valid for writing 256 UTF-16 code units.
    let len = unsafe { GetClassNameW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    if len <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buffer[..len as usize]))
}

fn has_xaml_descendant_window(parent: HWND) -> bool {
    // SAFETY: `lparam` is a pointer to the stack `found` flag owned by `has_xaml_descendant_window`;
    // EnumChildWindows invokes this callback synchronously before returning.
    unsafe extern "system" fn find_xaml(child: HWND, lparam: LPARAM) -> i32 {
        // SAFETY: lparam was passed as `&raw mut found` from `has_xaml_descendant_window`.
        let found = unsafe { &mut *(lparam as *mut bool) };
        if window_class_name(child).as_deref().is_some_and(is_xaml_host_class) {
            *found = true;
            return 0;
        }
        1
    }
    let mut found = false;
    // SAFETY: EnumChildWindows visits each descendant HWND synchronously; find_xaml only reads
    // class names and writes the stack flag.
    unsafe {
        let _ = EnumChildWindows(parent, Some(find_xaml), (&raw mut found) as LPARAM);
    }
    found
}

fn window_exists(hwnd: isize) -> bool {
    // SAFETY: IsWindow validates a caller-supplied handle without dereferencing it.
    unsafe { IsWindow(hwnd as HWND) != 0 }
}

fn window_is_minimized(hwnd: HWND) -> bool {
    // SAFETY: IsIconic only inspects the window handle.
    unsafe { IsIconic(hwnd) != 0 }
}

fn window_is_layered(hwnd: HWND) -> bool {
    // SAFETY: GetWindowLongPtrW reads the extended style of a live window handle.
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    ex_style & WS_EX_LAYERED != 0
}

fn window_geometry(hwnd: HWND, raw_hwnd: isize) -> Result<(FrameGeometry, Option<Bounds>), CaptureError> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid RECT out-pointer.
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return Err(CaptureError::InvalidBounds { hwnd: raw_hwnd });
    }
    let geometry = FrameGeometry::from_bounds((rect.left, rect.top, rect.right, rect.bottom))
        .ok_or(CaptureError::InvalidBounds { hwnd: raw_hwnd })?;
    let mut dwm = RECT::default();
    // SAFETY: `dwm` is a valid RECT out-pointer and its byte size is supplied.
    let dwm_hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&raw mut dwm).cast(),
            size_of::<RECT>() as u32,
        )
    };
    let dwm_bounds = (dwm_hr >= 0).then_some((dwm.left, dwm.top, dwm.right, dwm.bottom));
    Ok((geometry, dwm_bounds))
}

/// Collect every monitor rectangle in physical pixels. `EnumDisplayMonitors` reports virtual-screen
/// coordinates, which is why the caller must already hold a `PhysicalPixels` guard.
fn monitor_bounds() -> Vec<Bounds> {
    // SAFETY: `lparam` is a pointer to the `Vec<Bounds>` owned by `monitor_bounds`;
    // EnumDisplayMonitors invokes this callback synchronously on this thread.
    unsafe extern "system" fn collect(_monitor: HMONITOR, _hdc: HDC, rect: *mut RECT, data: LPARAM) -> i32 {
        // SAFETY: `rect` is supplied by EnumDisplayMonitors and is null-guarded here.
        if let Some(rect) = unsafe { rect.as_ref() } {
            // SAFETY: data was passed as `&raw mut bounds` from `monitor_bounds`; the callback
            // runs synchronously before `monitor_bounds` returns.
            unsafe { &mut *(data as *mut Vec<Bounds>) }.push((rect.left, rect.top, rect.right, rect.bottom));
        }
        1
    }
    let mut bounds = Vec::new();
    // SAFETY: null monitor DC and clip rect request all monitors; collect writes into `bounds`.
    unsafe {
        let _ = EnumDisplayMonitors(null_mut(), std::ptr::null(), Some(collect), (&raw mut bounds) as LPARAM);
    }
    bounds
}

/// Whether every pixel of `target` lies on some monitor. The virtual screen's bounding box is not
/// enough: staggered monitors leave gaps that BitBlt reads as black. Mirroring drivers can add
/// overlapping pseudo-monitors, so test the union of the rectangles cell by cell.
/// Ported from `capture.rs:387-417`.
fn monitors_cover(target: Bounds, monitors: &[Bounds]) -> bool {
    let (left, top, right, bottom) = target;
    if left >= right || top >= bottom {
        return false;
    }
    let clipped: Vec<Bounds> = monitors
        .iter()
        .map(|&(l, t, r, b)| (l.max(left), t.max(top), r.min(right), b.min(bottom)))
        .filter(|&(l, t, r, b)| l < r && t < b)
        .collect();
    let edges = |pick: fn(&Bounds) -> [i32; 2], low: i32, high: i32| {
        let mut edges: Vec<i32> = clipped.iter().flat_map(pick).collect();
        edges.extend([low, high]);
        edges.sort_unstable();
        edges.dedup();
        edges
    };
    let xs = edges(|r| [r.0, r.2], left, right);
    let ys = edges(|r| [r.1, r.3], top, bottom);
    xs.windows(2).all(|x| {
        ys.windows(2).all(|y| {
            clipped
                .iter()
                .any(|&(l, t, r, b)| l <= x[0] && x[1] <= r && t <= y[0] && y[1] <= b)
        })
    })
}

/// Fallback capture path: BitBlt the desktop DC over the rectangle covered by the window's
/// on-screen DWM frame. Works for UWP / WinUI3 / DirectComposition surfaces when on-screen, and
/// truthfully reports occlusion through [`target_is_obscured`]. Ported from `capture.rs:423-526`.
fn capture_screen_region(target: HWND, hwnd: isize) -> Result<(Vec<u8>, u32, u32, FrameGeometry), CaptureError> {
    let (geometry, dwm_bounds) = window_geometry(target, hwnd)?;
    // Match PrintWindow's DWM crop so clicks derived from the screenshot map to the same frame.
    let geometry = geometry.cropped(dwm_bounds);
    let width = geometry.width;
    let height = geometry.height;

    let right = geometry
        .left
        .checked_add(width)
        .ok_or(CaptureError::InvalidBounds { hwnd })?;
    let bottom = geometry
        .top
        .checked_add(height)
        .ok_or(CaptureError::InvalidBounds { hwnd })?;
    if !monitors_cover((geometry.left, geometry.top, right, bottom), &monitor_bounds()) {
        return Err(CaptureError::Backend(
            "screen-region fallback: window is partly off-screen; bring it fully on-screen first".into(),
        ));
    }

    let screen_dc = acquire_screen_dc()?;
    let surface = GdiSurface::new(screen_dc, null_mut(), width, height)?;
    // SAFETY: both DCs are live and owned by this thread; the source rectangle is the window's
    // DWM frame on the physical desktop.
    let blt_ok = unsafe {
        BitBlt(
            surface.dc,
            0,
            0,
            width,
            height,
            surface.source_dc,
            geometry.left,
            geometry.top,
            SRCCOPY,
        )
    };
    if blt_ok == 0 {
        return Err(CaptureError::Backend(format!(
            "screen-region fallback: BitBlt failed: {}",
            io::Error::last_os_error()
        )));
    }
    let pixels = read_gdi_pixels(&surface, width, height)?;
    let width_u32 = u32::try_from(width).map_err(|_| CaptureError::InvalidBounds { hwnd })?;
    let height_u32 = u32::try_from(height).map_err(|_| CaptureError::InvalidBounds { hwnd })?;
    Ok((pixels, width_u32, height_u32, geometry))
}

fn acquire_window_dc(hwnd: HWND) -> Result<HDC, CaptureError> {
    // SAFETY: GetWindowDC returns a DC owned by this thread, or null on failure.
    let dc = unsafe { GetWindowDC(hwnd) };
    if dc.is_null() {
        return Err(CaptureError::Backend(format!(
            "GetWindowDC failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(dc)
}

fn acquire_screen_dc() -> Result<HDC, CaptureError> {
    // SAFETY: GetDC(null) returns the desktop DC owned by this thread, or null on failure.
    let dc = unsafe { GetDC(null_mut()) };
    if dc.is_null() {
        return Err(CaptureError::Backend(format!(
            "GetDC(NULL) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(dc)
}

fn print_window(hwnd: HWND, dc: HDC) -> i32 {
    // SAFETY: hwnd is a valid window handle and dc is a live memory DC holding a compatible bitmap.
    unsafe { PrintWindow(hwnd, dc, PW_RENDERFULLCONTENT) }
}

/// Owns the source DC, compatible memory DC, and selected bitmap for one GDI capture, releasing
/// every handle on all success and error paths.
struct GdiSurface {
    source_dc: HDC,
    source_hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}

impl GdiSurface {
    fn new(source_dc: HDC, source_hwnd: HWND, width: i32, height: i32) -> Result<Self, CaptureError> {
        // Take ownership of source_dc immediately so every early return below still drops it.
        let mut surface = Self {
            source_dc,
            source_hwnd,
            dc: null_mut(),
            bitmap: null_mut(),
            previous: null_mut(),
        };
        // SAFETY: source_dc is a live DC owned by this thread; created handles are null-checked
        // before use and released in Drop.
        unsafe {
            surface.dc = CreateCompatibleDC(source_dc);
            if surface.dc.is_null() {
                return Err(CaptureError::Backend(format!(
                    "CreateCompatibleDC failed: {}",
                    io::Error::last_os_error()
                )));
            }
            surface.bitmap = CreateCompatibleBitmap(source_dc, width, height);
            if surface.bitmap.is_null() {
                return Err(CaptureError::Backend(format!(
                    "CreateCompatibleBitmap({width}x{height}) failed: {}",
                    io::Error::last_os_error()
                )));
            }
            surface.previous = SelectObject(surface.dc, surface.bitmap);
            if surface.previous.is_null() {
                return Err(CaptureError::Backend(format!(
                    "SelectObject failed: {}",
                    io::Error::last_os_error()
                )));
            }
        }
        Ok(surface)
    }
}

impl Drop for GdiSurface {
    fn drop(&mut self) {
        // SAFETY: every handle was created on this thread in GdiSurface::new and is released once
        // here; null handles (from a failed creation step) are skipped.
        unsafe {
            if !self.previous.is_null() {
                SelectObject(self.dc, self.previous);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            if !self.dc.is_null() {
                DeleteDC(self.dc);
            }
            if !self.source_dc.is_null() {
                ReleaseDC(self.source_hwnd, self.source_dc);
            }
        }
    }
}

/// Copy the selected bitmap out as top-down 32-bit BGRA bytes, deselecting it from the DC first
/// because `GetDIBits` requires the bitmap not to be selected into any DC.
fn read_gdi_pixels(surface: &GdiSurface, width: i32, height: i32) -> Result<Vec<u8>, CaptureError> {
    let width_usize =
        usize::try_from(width).map_err(|_| CaptureError::Backend(format!("invalid capture width {width}")))?;
    let height_usize =
        usize::try_from(height).map_err(|_| CaptureError::Backend(format!("invalid capture height {height}")))?;
    let len = width_usize
        .checked_mul(height_usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&len| len > 0 && len <= u32::MAX as usize)
        .ok_or_else(|| CaptureError::Backend(format!("invalid capture dimensions {width}x{height}")))?;
    let size_image =
        u32::try_from(len).map_err(|_| CaptureError::Backend(format!("capture buffer too large: {len} bytes")))?;
    let scanline_count =
        u32::try_from(height).map_err(|_| CaptureError::Backend(format!("invalid capture height {height}")))?;
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: size_image,
            ..Default::default()
        },
        ..Default::default()
    };
    // Reselect the original bitmap so `surface.bitmap` is not selected into any DC.
    // SAFETY: surface.dc and surface.previous are valid handles from GdiSurface::new.
    unsafe {
        SelectObject(surface.dc, surface.previous);
    }
    let mut pixels = vec![0u8; len];
    // SAFETY: `pixels` is writable for `len` bytes, matching the 32-bit top-down BITMAPINFO layout.
    let scanlines = unsafe {
        GetDIBits(
            surface.dc,
            surface.bitmap,
            0,
            scanline_count,
            pixels.as_mut_ptr().cast(),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if scanlines != height {
        return Err(CaptureError::Backend(format!(
            "GetDIBits copied {scanlines} of {height} scanlines"
        )));
    }
    Ok(pixels)
}

/// Cut `target` out of a tightly packed BGRA buffer covering `source`; returns `source` unchanged
/// when both frames are equal and rejects mismatched buffers or out-of-bounds crops.
fn crop_bgra_to_geometry(
    pixels: Vec<u8>,
    source: FrameGeometry,
    target: FrameGeometry,
) -> Result<Vec<u8>, CaptureError> {
    let invalid = |detail: &str| CaptureError::Backend(format!("frame crop failed: {detail}"));
    let source_width = usize::try_from(source.width).map_err(|_| invalid("invalid source width"))?;
    let source_height = usize::try_from(source.height).map_err(|_| invalid("invalid source height"))?;
    let full_stride = source_width
        .checked_mul(4)
        .ok_or_else(|| invalid("source stride overflow"))?;
    let full_len = full_stride
        .checked_mul(source_height)
        .ok_or_else(|| invalid("source buffer size overflow"))?;
    if pixels.len() != full_len {
        return Err(invalid("pixel buffer does not match source dimensions"));
    }
    if target == source {
        return Ok(pixels);
    }
    let off_x = target
        .left
        .checked_sub(source.left)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| invalid("crop starts left of source"))?;
    let off_y = target
        .top
        .checked_sub(source.top)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| invalid("crop starts above source"))?;
    let crop_width = usize::try_from(target.width).map_err(|_| invalid("invalid crop width"))?;
    let crop_height = usize::try_from(target.height).map_err(|_| invalid("invalid crop height"))?;
    let crop_stride = crop_width
        .checked_mul(4)
        .ok_or_else(|| invalid("crop stride overflow"))?;
    let crop_right = off_x
        .checked_add(crop_width)
        .ok_or_else(|| invalid("crop right edge overflow"))?;
    let crop_bottom = off_y
        .checked_add(crop_height)
        .ok_or_else(|| invalid("crop bottom edge overflow"))?;
    if crop_width == 0 || crop_height == 0 || crop_right > source_width || crop_bottom > source_height {
        return Err(invalid("crop rectangle lies outside source"));
    }
    let crop_len = crop_stride
        .checked_mul(crop_height)
        .ok_or_else(|| invalid("crop buffer size overflow"))?;
    let mut cropped = vec![0u8; crop_len];
    for row in 0..crop_height {
        let src_start = off_y
            .checked_add(row)
            .and_then(|y| y.checked_mul(full_stride))
            .and_then(|start| start.checked_add(off_x.checked_mul(4)?))
            .ok_or_else(|| invalid("source row offset overflow"))?;
        let src_end = src_start
            .checked_add(crop_stride)
            .ok_or_else(|| invalid("source row end overflow"))?;
        let dst_start = row
            .checked_mul(crop_stride)
            .ok_or_else(|| invalid("destination row offset overflow"))?;
        let dst_end = dst_start
            .checked_add(crop_stride)
            .ok_or_else(|| invalid("destination row end overflow"))?;
        let src = pixels
            .get(src_start..src_end)
            .ok_or_else(|| invalid("source row out of bounds"))?;
        let dst = cropped
            .get_mut(dst_start..dst_end)
            .ok_or_else(|| invalid("destination row out of bounds"))?;
        dst.copy_from_slice(src);
    }
    Ok(cropped)
}

/// Convert BGRA pixels to an opaque RGBA image (GDI alpha bytes are undefined, so alpha is set
/// to 255 like `Dib::capture`, and blue/red channels are swapped).
fn bgra_to_rgba_image(mut bgra: Vec<u8>, width: u32, height: u32) -> Result<RgbaImage, CaptureError> {
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|pixels| pixels.checked_mul(4));
    if width == 0 || height == 0 || expected != Some(bgra.len()) {
        return Err(CaptureError::Backend(format!(
            "BGRA buffer of {} bytes does not match {width}x{height}",
            bgra.len()
        )));
    }
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    RgbaImage::from_raw(width, height, bgra)
        .ok_or_else(|| CaptureError::Backend(format!("invalid RGBA frame dimensions {width}x{height}")))
}

fn bgra_frame_to_captured(
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    geometry: FrameGeometry,
    source: CaptureSource,
    backend: &'static str,
) -> Result<CapturedWindowFrame, CaptureError> {
    let image = bgra_to_rgba_image(pixels, width, height)?;
    Ok(CapturedWindowFrame {
        image,
        source,
        geometry,
        backend,
    })
}

/// Validate and convert a frame supplied by a [`WindowCaptureExtensions`] provider. WGC frames
/// (`reject_rgb_black`) must not be entirely RGB-black; DXGI display frames may legitimately show
/// a black display and are only checked for shape consistency.
fn extension_frame_to_captured(
    frame: RawBgraFrame,
    source: CaptureSource,
    backend: &'static str,
    reject_rgb_black: bool,
) -> Result<CapturedWindowFrame, CaptureError> {
    let RawBgraFrame {
        bgra,
        width,
        height,
        geometry,
    } = frame;
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|pixels| pixels.checked_mul(4));
    if width == 0 || height == 0 || expected != Some(bgra.len()) {
        return Err(CaptureError::Backend(format!(
            "{backend} frame returned {} bytes for {width}x{height}",
            bgra.len()
        )));
    }
    if i64::from(geometry.width) != i64::from(width) || i64::from(geometry.height) != i64::from(height) {
        return Err(CaptureError::Backend(format!(
            "{backend} frame geometry {}x{} does not match {width}x{height} pixels",
            geometry.width, geometry.height
        )));
    }
    if reject_rgb_black
        && bgra
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0)
    {
        return Err(CaptureError::Backend(format!(
            "{backend} returned an entirely RGB-black frame"
        )));
    }
    let image = bgra_to_rgba_image(bgra, width, height)?;
    Ok(CapturedWindowFrame {
        image,
        source,
        geometry,
        backend,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dwm_crop_maps_screen_point_to_actual_frame() {
        let frame = FrameGeometry::from_bounds((-100, 20, 300, 320)).unwrap();
        let crop = frame.cropped(Some((-92, 20, 292, 312)));
        assert_eq!(
            crop,
            FrameGeometry {
                left: -91,
                top: 21,
                width: 382,
                height: 290
            }
        );
        assert_eq!(crop.local_point(-90, 22), Some((1.0, 1.0)));
        assert_eq!(crop.local_point(291, 22), None);
        assert_eq!(crop.local_point(-92, 22), None);
        assert_eq!(crop.local_point(-90, 311), None);
        assert_eq!(crop.local_point(-90, 20), None);
    }

    #[test]
    fn failed_or_outside_crop_keeps_window_rect_origin() {
        let frame = FrameGeometry::from_bounds((100, -200, 500, 100)).unwrap();
        for bounds in [
            None,
            Some((0, 0, 100, 100)),
            Some((100, -200, 600, 100)),
            Some((100, -200, 101, -199)),
        ] {
            assert_eq!(frame.cropped(bounds), frame);
        }
        assert_eq!(frame.local_point(100, -200), Some((0.0, 0.0)));
        assert_eq!(frame.local_point(499, 99), Some((399.0, 299.0)));
    }

    #[test]
    fn extreme_bounds_and_points_do_not_overflow() {
        assert_eq!(FrameGeometry::from_bounds((i32::MIN, 0, i32::MAX, 1)), None);
        assert_eq!(FrameGeometry::from_bounds((0, 0, 1, 0)), None);
        let frame = FrameGeometry::from_bounds((0, 0, 100, 100)).unwrap();
        assert_eq!(frame.cropped(Some((i32::MAX, 0, i32::MIN, 100))), frame);
        assert_eq!(frame.cropped(Some((i32::MIN, 0, i32::MAX, 100))), frame);
        assert_eq!(frame.local_point(i32::MIN, i32::MAX), None);
    }

    #[test]
    fn capture_source_and_geometry_serialize_as_agreed_contract() {
        assert_eq!(
            serde_json::to_value(CaptureSource::Window).unwrap(),
            serde_json::json!({ "kind": "window" })
        );
        assert_eq!(
            serde_json::to_value(CaptureSource::Screen { occluded: true }).unwrap(),
            serde_json::json!({ "kind": "screen", "occluded": true })
        );
        for source in [
            CaptureSource::Window,
            CaptureSource::Screen { occluded: false },
            CaptureSource::Screen { occluded: true },
        ] {
            let encoded = serde_json::to_string(&source).unwrap();
            let decoded: CaptureSource = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, source);
        }
        assert!(!CaptureSource::Window.occluded());
        assert!(CaptureSource::Screen { occluded: true }.occluded());
        let geometry = FrameGeometry {
            left: -100,
            top: 20,
            width: 400,
            height: 300,
        };
        let decoded: FrameGeometry = serde_json::from_str(&serde_json::to_string(&geometry).unwrap()).unwrap();
        assert_eq!(decoded, geometry);
    }

    #[test]
    fn screen_region_must_lie_on_real_monitors() {
        // A 1920x1080 primary beside a 1280x1024 secondary that starts 200 px lower leaves a
        // gap above the secondary inside the virtual screen.
        let monitors = [(0, 0, 1920, 1080), (1920, 200, 3200, 1224)];
        assert!(monitors_cover((100, 100, 900, 700), &monitors));
        assert!(monitors_cover((1800, 300, 2200, 900), &monitors));
        assert!(!monitors_cover((1800, 100, 2200, 600), &monitors));
        assert!(!monitors_cover((-10, 100, 500, 600), &monitors));
        assert!(!monitors_cover((100, 100, 900, 700), &[]));
    }

    #[test]
    fn overlapping_monitors_neither_double_count_nor_hide_a_gap() {
        // A mirroring pseudo-monitor duplicates the primary's rectangle.
        let mirrored = [(0, 0, 1920, 1080), (0, 0, 1920, 1080)];
        assert!(monitors_cover((100, 100, 900, 700), &mirrored));
        // The doubled 920 px overlap must not stand in for the 920 px strip right of x = 1920.
        assert!(!monitors_cover((1000, 100, 2840, 600), &mirrored));
        assert!(monitors_cover(
            (500, 100, 1500, 600),
            &[(0, 0, 1200, 1080), (800, 0, 1920, 1080)]
        ));
    }

    #[test]
    fn mostly_black_heuristic_matches_donor_threshold() {
        assert!(is_mostly_black_bgra(&[]));
        assert!(is_mostly_black_bgra(&[0; 15]));
        assert!(is_mostly_black_bgra(&[0; 64 * 64 * 4]));
        // Alpha alone does not make an all-zero RGB frame non-black.
        let mut transparent_black = vec![0u8; 64 * 64 * 4];
        for pixel in transparent_black.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        assert!(is_mostly_black_bgra(&transparent_black));

        // 64x64 = 4096 pixels sampled every 4th pixel = 1024 samples; 5 non-black samples
        // leave 1019/1024 black (>= 99.5%), while 6 non-black samples drop below the threshold.
        let mut five_bright = vec![0u8; 64 * 64 * 4];
        for index in 0..5usize {
            five_bright[index * 16 + 2] = 1;
        }
        assert!(is_mostly_black_bgra(&five_bright));
        let mut six_bright = five_bright;
        six_bright[5 * 16 + 2] = 1;
        assert!(!is_mostly_black_bgra(&six_bright));
    }

    #[test]
    fn dwm_crop_extracts_inset_frame_rows_and_rejects_bad_buffers() {
        let source = FrameGeometry {
            left: -4,
            top: 0,
            width: 4,
            height: 3,
        };
        let target = FrameGeometry {
            left: -3,
            top: 1,
            width: 2,
            height: 1,
        };
        let pixels: Vec<u8> = (0..12u8).flat_map(|i| [i; 4]).collect();
        let cropped = crop_bgra_to_geometry(pixels.clone(), source, target).unwrap();
        assert_eq!(cropped, [[5u8; 4], [6u8; 4]].concat());
        assert_eq!(crop_bgra_to_geometry(pixels.clone(), source, source).unwrap(), pixels);
        assert!(
            crop_bgra_to_geometry(
                pixels,
                source,
                FrameGeometry {
                    left: 0,
                    top: 0,
                    width: 4,
                    height: 3
                }
            )
            .is_err()
        );
        assert!(crop_bgra_to_geometry(vec![0; 8], source, target).is_err());
    }

    #[test]
    fn bgra_frames_convert_to_opaque_rgba() {
        let bgra = vec![0x10, 0x20, 0x30, 0x00, 0x40, 0x50, 0x60, 0x7f];
        let image = bgra_to_rgba_image(bgra, 2, 1).unwrap();
        assert_eq!(image.dimensions(), (2, 1));
        assert_eq!(image.get_pixel(0, 0).0, [0x30, 0x20, 0x10, 0xff]);
        assert_eq!(image.get_pixel(1, 0).0, [0x60, 0x50, 0x40, 0xff]);
        assert!(bgra_to_rgba_image(vec![0; 4], 2, 1).is_err());
    }

    #[test]
    fn extension_frames_reject_black_wgc_and_inconsistent_dimensions() {
        let geometry = FrameGeometry {
            left: 10,
            top: 20,
            width: 2,
            height: 1,
        };
        let black = RawBgraFrame {
            bgra: vec![0; 2 * 4],
            width: 2,
            height: 1,
            geometry,
        };
        assert!(extension_frame_to_captured(black, CaptureSource::Window, "wgc", true).is_err());
        let black_screen = RawBgraFrame {
            bgra: vec![0; 2 * 4],
            width: 2,
            height: 1,
            geometry,
        };
        let captured =
            extension_frame_to_captured(black_screen, CaptureSource::Screen { occluded: false }, "dxgi", false)
                .unwrap();
        assert_eq!(captured.backend, "dxgi");
        assert_eq!(captured.geometry, geometry);
        let mismatch = RawBgraFrame {
            bgra: vec![7; 8],
            width: 2,
            height: 2,
            geometry,
        };
        assert!(extension_frame_to_captured(mismatch, CaptureSource::Window, "wgc", true).is_err());
    }

    #[test]
    fn no_capture_extensions_report_unattached_backends() {
        let extensions = NoCaptureExtensions;
        let rect = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        assert!(extensions.capture_dxgi_fullscreen(1, rect).unwrap().is_none());
        let error = extensions.capture_wgc(1).unwrap_err();
        assert!(matches!(error, CaptureError::Backend(ref detail) if detail == "wgc extension not attached"));
    }

    #[test]
    fn invalid_handles_and_zero_hwnd_are_rejected() {
        assert!(matches!(
            capture_window(0),
            Err(CaptureError::InvalidWindow { hwnd: 0 })
        ));
        assert!(matches!(
            capture_window_with_extensions(0, &NoCaptureExtensions),
            Err(CaptureError::InvalidWindow { hwnd: 0 })
        ));
        assert!(!is_xaml_host_hwnd(0));
        assert!(!target_is_obscured(0));
    }

    #[test]
    fn xaml_host_classes_cover_uwp_winui_and_site_bridge() {
        for class in [
            "ApplicationFrameWindow",
            "Windows.UI.Core.CoreWindow",
            "WinUIDesktopWin32WindowClass",
            "Microsoft.UI.Content.DesktopChildSiteBridge",
        ] {
            assert!(is_xaml_host_class(class), "{class}");
        }
        assert!(!is_xaml_host_class("Notepad"));
        assert!(!is_xaml_host_class("static"));
    }

    #[test]
    fn real_window_capture_reports_truthful_source_and_rejects_minimized() {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SW_MINIMIZE, ShowWindow, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
            WS_VISIBLE,
        };
        use windows_sys::core::w;

        struct TempWindow(HWND);
        impl Drop for TempWindow {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: the window was created by CreateWindowExW in this test and is destroyed once.
                    unsafe { DestroyWindow(self.0) };
                }
            }
        }

        // SAFETY: CreateWindowExW creates a plain STATIC popup owned by this test process.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("RustCUA capture probe"),
                WS_POPUP | WS_VISIBLE,
                120,
                120,
                240,
                160,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            )
        };
        if hwnd.is_null() {
            return; // no interactive window station in this session
        }
        let window = TempWindow(hwnd);
        let frame = capture_window(hwnd as isize).expect("capture real test window");
        assert_eq!(
            frame.image.dimensions(),
            (
                u32::try_from(frame.geometry.width).unwrap(),
                u32::try_from(frame.geometry.height).unwrap()
            )
        );
        match frame.backend {
            "print_window" => assert_eq!(frame.source, CaptureSource::Window),
            "screen_bitblt" => assert!(matches!(frame.source, CaptureSource::Screen { .. })),
            other => panic!("unexpected backend {other}"),
        }
        // SAFETY: window.0 is the live popup created above; SW_MINIMIZE transitions it to iconic state.
        unsafe {
            ShowWindow(window.0, SW_MINIMIZE);
        }
        assert!(matches!(
            capture_window(window.0 as isize),
            Err(CaptureError::MinimizedWindow { .. })
        ));
    }
}
