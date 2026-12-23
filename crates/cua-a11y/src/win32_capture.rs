// Ported from upstream trycua/cua (libs/cua-driver/rust/crates/platform-windows/src/{wgc.rs,dxgi_duplication.rs})
//! Windows Graphics Capture (WGC) and DXGI Desktop Duplication capture extensions aligned with
//! `windows = "0.101"`.
//!
//! Ported from upstream trycua/cua (`libs/cua-driver/rust/crates/platform-windows/src/wgc.rs`),
//! `.../dxgi_duplication.rs`, and the window-geometry / WGC validation helpers in
//! `.../capture.rs:57-299,738-765`:
//!
//! - WGC reads the target window's own composited DWM surface, including covered windows. The
//!   hardware device is tried first; an unusable (all-black, mismatched, or failed) hardware frame
//!   retries with a WARP software device, and a second failure is surfaced as an error — an
//!   all-black frame is never silently returned.
//! - DXGI Desktop Duplication captures the real scanned-out display image for a window that fully
//!   covers exactly one monitor (fullscreen flip-model Direct3D games). Only identity-rotation,
//!   presented, un-protected B8G8R8A8 frames are accepted; every other case returns an error so
//!   the caller keeps its PrintWindow / WGC / BitBlt ladder.

use std::time::{Duration, Instant};

use windows::{
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::{HMODULE, HWND, RECT},
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
                D3D_FEATURE_LEVEL_11_0,
            },
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
                ID3D11DeviceContext, ID3D11Texture2D,
            },
            Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY},
                CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIDevice, IDXGIFactory1,
                IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
            },
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
        UI::WindowsAndMessaging::{GetWindowRect, IsIconic},
    },
    core::Interface,
};

/// Timeout passed to each `AcquireNextFrame` call. A static desktop can make the call time out;
/// retry until the total budget below is spent.
const ACQUIRE_STEP_TIMEOUT_MS: u32 = 250;

/// Total budget for delivering one duplicated frame. The first presented frame after
/// `DuplicateOutput` normally arrives immediately, so this is generous.
const ACQUIRE_TOTAL_TIMEOUT_MS: u64 = 1_000;

/// Readiness budget for a single-shot WGC frame from the free-threaded frame pool.
const WGC_FRAME_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, thiserror::Error)]
pub enum Win32CaptureError {
    #[error("WGC cannot capture minimized window {hwnd:#x}: it has no rendered content; restore the window first")]
    MinimizedWindow { hwnd: isize },
    #[error("WGC returned invalid BGRA dimensions or buffer length")]
    InvalidFrameDimensions,
    #[error("WGC returned an entirely RGB-black frame")]
    BlackFrame,
    #[error("WGC frame dimensions do not match current window bounds")]
    GeometryMismatch,
    #[error("capture extension failed: {0}")]
    Backend(String),
}

fn backend(context: &str, error: impl std::fmt::Display) -> Win32CaptureError {
    Win32CaptureError::Backend(format!("{context}: {error}"))
}

/// Physical-pixel screen rectangle of a captured window frame.
/// Ported from `capture.rs:57-104`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FrameGeometry {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl FrameGeometry {
    /// Build from GDI `(left, top, right, bottom)` bounds, rejecting empty or overflowing rects.
    pub fn from_bounds((left, top, right, bottom): (i32, i32, i32, i32)) -> Option<Self> {
        let width = right.checked_sub(left)?;
        let height = bottom.checked_sub(top)?;
        (width > 0 && height > 0).then_some(Self {
            left,
            top,
            width,
            height,
        })
    }

    /// Inset the frame to the DWM extended-frame bounds with the donor's 1-px hairline trim.
    /// Keeps `self` when the bounds are missing, degenerate, or not strictly inside the window.
    pub fn cropped(self, bounds: Option<(i32, i32, i32, i32)>) -> Self {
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

// ---------------------------------------------------------------------------
// WGC backend (ported from wgc.rs)
// ---------------------------------------------------------------------------

/// Capture a window via Windows.Graphics.Capture on the hardware D3D11 device.
/// Returns tightly packed top-down BGRA pixels plus `(width, height)`.
pub fn screenshot_window_via_wgc(hwnd: isize) -> Result<(Vec<u8>, u32, u32), Win32CaptureError> {
    wgc_capture_impl(HWND(hwnd as *mut _), D3D_DRIVER_TYPE_HARDWARE)
}

/// Capture a window via WGC on a WARP software D3D11 device. WARP isolates capture/readback from
/// a broken virtual or hardware D3D driver while still reading the target's own DWM surface.
pub fn screenshot_window_via_wgc_software(hwnd: isize) -> Result<(Vec<u8>, u32, u32), Win32CaptureError> {
    wgc_capture_impl(HWND(hwnd as *mut _), D3D_DRIVER_TYPE_WARP)
}

struct WindowCapture {
    // Held to keep the D3D device alive for the context, frame pool and session.
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

// Resolve the exact HWND before creating a D3D device. An unsupported surface cannot be made
// capturable by switching from hardware to WARP.
fn capture_item(hwnd: HWND) -> Result<GraphicsCaptureItem, Win32CaptureError> {
    // SAFETY: IsIconic only inspects the window handle; invalid handles return false.
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return Err(Win32CaptureError::MinimizedWindow { hwnd: hwnd.0 as isize });
    }
    let interop_factory: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|error| backend("IGraphicsCaptureItemInterop activation factory", error))?;
    // SAFETY: interop_factory is a live COM interop object and CreateForWindow validates the HWND.
    let item = unsafe { interop_factory.CreateForWindow::<GraphicsCaptureItem>(hwnd) }.map_err(|error| {
        backend(
            "IGraphicsCaptureItemInterop::CreateForWindow failed (requires Win10 1903+ and an existing target window)",
            error,
        )
    })?;
    Ok(item)
}

fn create_capture(
    item: &GraphicsCaptureItem,
    driver_type: D3D_DRIVER_TYPE,
) -> Result<WindowCapture, Win32CaptureError> {
    let item_size = item
        .Size()
        .map_err(|error| backend("GraphicsCaptureItem::Size", error))?;
    if item_size.Width <= 0 || item_size.Height <= 0 {
        return Err(Win32CaptureError::Backend(format!(
            "WGC item size is {}x{} — target may be hidden/cloaked. Try restoring the window or use UIA.",
            item_size.Width, item_size.Height
        )));
    }

    // 1. D3D11 device — feature level 11.0 + BGRA support (required by WGC).
    let mut d3d_device: Option<ID3D11Device> = None;
    let mut d3d_context: Option<ID3D11DeviceContext> = None;
    // SAFETY: D3D11CreateDevice with a null adapter selects the default adapter for the requested
    // driver type; the feature-level slice and out-parameters are valid stack slots.
    unsafe {
        D3D11CreateDevice(
            None,
            driver_type,
            HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut d3d_device),
            None,
            Some(&mut d3d_context),
        )
    }
    .map_err(|error| {
        Win32CaptureError::Backend(format!(
            "D3D11CreateDevice failed ({driver_type:?}, feature-level 11.0 + BGRA): {error}"
        ))
    })?;
    let d3d_device =
        d3d_device.ok_or_else(|| Win32CaptureError::Backend("D3D11CreateDevice returned a None device".into()))?;
    let d3d_context =
        d3d_context.ok_or_else(|| Win32CaptureError::Backend("D3D11CreateDevice returned a None context".into()))?;

    // 2. DXGI device interface for the D3D11 device, then the WinRT IDirect3DDevice wrapper that
    //    the graphics capture frame pool needs.
    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .map_err(|error| backend("ID3D11Device -> IDXGIDevice cast", error))?;
    // SAFETY: dxgi_device is a live IDXGIDevice; the call returns a new IInspectable wrapper.
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
        .map_err(|error| backend("CreateDirect3D11DeviceFromDXGIDevice failed", error))?;
    let direct3d_device: IDirect3DDevice = inspectable
        .cast()
        .map_err(|error| backend("CreateDirect3D11DeviceFromDXGIDevice -> IDirect3DDevice cast", error))?;

    // 3. Frame pool + capture session.
    //    `CreateFreeThreaded` (not `Create`): `Create` requires the calling thread to run a
    //    CoreDispatcher/event loop, which a daemon's blocking capture thread does not have.
    //    Two buffers follow WGC guidance to avoid GPU stalls while a frame is read back.
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &direct3d_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        item_size,
    )
    .map_err(|error| backend("Direct3D11CaptureFramePool::CreateFreeThreaded", error))?;
    let session = pool
        .CreateCaptureSession(item)
        .map_err(|error| backend("Direct3D11CaptureFramePool::CreateCaptureSession", error))?;

    // 4. Hide the WGC capture indicator (yellow border) when supported; best-effort on older Win10.
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(false);

    Ok(WindowCapture {
        device: d3d_device,
        context: d3d_context,
        session,
        pool,
    })
}

fn wgc_capture_impl(hwnd: HWND, driver_type: D3D_DRIVER_TYPE) -> Result<(Vec<u8>, u32, u32), Win32CaptureError> {
    let item = capture_item(hwnd)?;
    let capture = create_capture(&item, driver_type)?;

    // 5. Start capture, then poll TryGetNextFrame until a frame is available or the budget runs
    //    out. Polling suits single-shot capture: WGC drops frames in the pool as DWM composes them
    //    and TryGetNextFrame returns an error while none is available.
    capture
        .session
        .StartCapture()
        .map_err(|error| backend("GraphicsCaptureSession::StartCapture", error))?;

    let deadline = Instant::now() + WGC_FRAME_TIMEOUT;
    let mut frame_opt = None;
    while Instant::now() < deadline {
        match capture.pool.TryGetNextFrame() {
            Ok(frame) => {
                frame_opt = Some(frame);
                break;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    let frame = frame_opt.ok_or_else(|| {
        Win32CaptureError::Backend(
            "WGC TryGetNextFrame returned no frame within 1500 ms — DWM may not be compositing \
             this window (cloaked / not actually rendered). Fall through to screen-region BitBlt."
                .into(),
        )
    })?;

    // 6. Pull the underlying ID3D11Texture2D out of the WinRT frame surface via the
    //    IDirect3DDxgiInterfaceAccess shim.
    let surface = frame.Surface().map_err(|error| backend("frame.Surface", error))?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .map_err(|error| backend("IDirect3DSurface -> IDirect3DDxgiInterfaceAccess cast", error))?;
    // SAFETY: access is a live shim for the frame surface; GetInterface queries ID3D11Texture2D.
    let frame_texture: ID3D11Texture2D = unsafe { access.GetInterface::<ID3D11Texture2D>() }
        .map_err(|error| backend("IDirect3DDxgiInterfaceAccess::GetInterface(ID3D11Texture2D)", error))?;

    // 7. Create a CPU-readable staging texture and copy the frame into it.
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: frame_texture is a live ID3D11Texture2D and desc is a valid out-pointer.
    unsafe { frame_texture.GetDesc(&mut desc) };
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: capture.device is live; desc describes a valid staging texture and staging is a valid out-slot.
    unsafe { capture.device.CreateTexture2D(&desc, None, Some(&mut staging)) }
        .map_err(|error| backend("CreateTexture2D(staging)", error))?;
    let staging =
        staging.ok_or_else(|| Win32CaptureError::Backend("CreateTexture2D returned a None texture".into()))?;
    // SAFETY: both textures belong to the device that owns `capture.context`; CopyResource copies the
    // whole frame texture into the CPU-readable staging texture.
    unsafe { capture.context.CopyResource(&staging, &frame_texture) };

    // 8. Map the staging texture and copy the BGRA rows out tightly packed (RowPitch may be padded).
    let bgra = read_mapped_texture(&capture.context, &staging, &desc)?;
    Ok((bgra, desc.Width, desc.Height))
}

// ---------------------------------------------------------------------------
// WGC validation and normalization (ported from capture.rs:57-299)
// ---------------------------------------------------------------------------

/// A successful WGC API call does not guarantee usable target pixels. Confirm the frame is
/// well-formed and not entirely RGB-black (a sparse bright mark in an otherwise black window is
/// still a valid frame, so this is exact rather than sampled).
fn validate_wgc_frame(pixels: &[u8], width: u32, height: u32) -> Result<(), Win32CaptureError> {
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|count| count.checked_mul(4));
    if width == 0 || height == 0 || expected != Some(pixels.len()) {
        return Err(Win32CaptureError::InvalidFrameDimensions);
    }
    if pixels
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0)
    {
        return Err(Win32CaptureError::BlackFrame);
    }
    Ok(())
}

type Bounds = (i32, i32, i32, i32);
type WindowGeometry = (FrameGeometry, Option<Bounds>);

fn window_geometry(hwnd: HWND) -> Result<WindowGeometry, Win32CaptureError> {
    let mut rect = RECT::default();
    // SAFETY: GetWindowRect writes into the valid local RECT for a live HWND and reports failure.
    unsafe { GetWindowRect(hwnd, &mut rect) }.map_err(|error| backend("GetWindowRect", error))?;
    let geometry = FrameGeometry::from_bounds((rect.left, rect.top, rect.right, rect.bottom))
        .ok_or_else(|| Win32CaptureError::Backend("window has invalid bounds".into()))?;
    let mut dwm = RECT::default();
    // SAFETY: DwmGetWindowAttribute writes sizeof(RECT) bytes into the valid local `dwm`.
    let bounds = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut dwm).cast(),
            size_of::<RECT>() as u32,
        )
    }
    .ok()
    .map(|()| (dwm.left, dwm.top, dwm.right, dwm.bottom));
    Ok((geometry, bounds))
}

/// Normalize either documented whole-window or DWM-frame WGC dimensions to the same inset frame
/// used by GDI capture and bitmap-to-screen mapping. Rejects a resize race or unknown surface
/// rather than inventing a pixel origin.
fn normalize_wgc_frame(
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    window: FrameGeometry,
    dwm: Option<(i32, i32, i32, i32)>,
) -> Result<(Vec<u8>, u32, u32, FrameGeometry), Win32CaptureError> {
    validate_wgc_frame(&pixels, width, height)?;
    let matches = |frame: FrameGeometry| {
        i64::from(frame.width) == i64::from(width) && i64::from(frame.height) == i64::from(height)
    };
    let source = if matches(window) {
        window
    } else {
        dwm.and_then(FrameGeometry::from_bounds)
            .filter(|frame| window.cropped(dwm) != window && matches(*frame))
            .ok_or(Win32CaptureError::GeometryMismatch)?
    };
    let frame = source.cropped(dwm);
    if frame == source {
        return Ok((pixels, width, height, frame));
    }
    let x = frame
        .left
        .checked_sub(source.left)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or(Win32CaptureError::GeometryMismatch)?;
    let y = frame
        .top
        .checked_sub(source.top)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or(Win32CaptureError::GeometryMismatch)?;
    let frame_width = usize::try_from(frame.width).map_err(|_| Win32CaptureError::GeometryMismatch)?;
    let frame_height = usize::try_from(frame.height).map_err(|_| Win32CaptureError::GeometryMismatch)?;
    let stride = usize::try_from(width)
        .map_err(|_| Win32CaptureError::GeometryMismatch)?
        .checked_mul(4)
        .ok_or(Win32CaptureError::GeometryMismatch)?;
    let crop_stride = frame_width.checked_mul(4).ok_or(Win32CaptureError::GeometryMismatch)?;
    let len = crop_stride
        .checked_mul(frame_height)
        .ok_or(Win32CaptureError::GeometryMismatch)?;
    let mut cropped = vec![0u8; len];
    for row in 0..frame_height {
        let start = y
            .checked_add(row)
            .and_then(|y| y.checked_mul(stride))
            .and_then(|start| start.checked_add(x.checked_mul(4)?))
            .ok_or(Win32CaptureError::GeometryMismatch)?;
        let end = start
            .checked_add(crop_stride)
            .ok_or(Win32CaptureError::GeometryMismatch)?;
        let src = pixels.get(start..end).ok_or(Win32CaptureError::GeometryMismatch)?;
        let dst_start = row
            .checked_mul(crop_stride)
            .ok_or(Win32CaptureError::GeometryMismatch)?;
        let dst_end = dst_start
            .checked_add(crop_stride)
            .ok_or(Win32CaptureError::GeometryMismatch)?;
        let dst = cropped
            .get_mut(dst_start..dst_end)
            .ok_or(Win32CaptureError::GeometryMismatch)?;
        dst.copy_from_slice(src);
    }
    let frame_width_u32 = u32::try_from(frame.width).map_err(|_| Win32CaptureError::GeometryMismatch)?;
    let frame_height_u32 = u32::try_from(frame.height).map_err(|_| Win32CaptureError::GeometryMismatch)?;
    validate_wgc_frame(&cropped, frame_width_u32, frame_height_u32)?;
    Ok((cropped, frame_width_u32, frame_height_u32, frame))
}

/// Capture via WGC with hardware -> WARP software fallback and donor frame validation. An
/// all-black, malformed, or geometry-mismatched hardware frame triggers the WARP retry; if both
/// fail the combined error is returned instead of a silent black image.
pub fn screenshot_window_via_wgc_checked(hwnd: isize) -> Result<(Vec<u8>, u32, u32, FrameGeometry), Win32CaptureError> {
    let validate = |frame: (Vec<u8>, u32, u32)| {
        let (geometry, dwm) = window_geometry(HWND(hwnd as *mut _))?;
        normalize_wgc_frame(frame.0, frame.1, frame.2, geometry, dwm)
    };
    let hardware = screenshot_window_via_wgc(hwnd).and_then(validate);
    match hardware {
        Ok(frame) => Ok(frame),
        Err(error) => {
            tracing::warn!(
                "win32_capture: hardware WGC unusable for hwnd {hwnd:#x}: {error}; retrying with software WARP"
            );
            screenshot_window_via_wgc_software(hwnd)
                .and_then(validate)
                .map_err(|software| {
                    Win32CaptureError::Backend(format!("hardware WGC failed: {error}; software WGC failed: {software}"))
                })
        }
    }
}

/// Cut `frame` (screen coordinates) out of a tightly packed BGRA image of `source`.
/// Returns `None` when the image is not `source`-sized or `frame` is not inside it.
/// Ported from `capture.rs:738-765`.
pub fn crop_bgra(
    pixels: &[u8],
    width: u32,
    height: u32,
    source: FrameGeometry,
    frame: FrameGeometry,
) -> Option<Vec<u8>> {
    if i64::from(source.width) != i64::from(width) || i64::from(source.height) != i64::from(height) {
        return None;
    }
    let expected = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|count| count.checked_mul(4))?;
    if pixels.len() != expected {
        return None;
    }
    let x = usize::try_from(frame.left.checked_sub(source.left)?).ok()?;
    let y = usize::try_from(frame.top.checked_sub(source.top)?).ok()?;
    let frame_width = usize::try_from(frame.width).ok()?;
    let frame_height = usize::try_from(frame.height).ok()?;
    let width_usize = usize::try_from(width).ok()?;
    let height_usize = usize::try_from(height).ok()?;
    let right = x.checked_add(frame_width)?;
    let bottom = y.checked_add(frame_height)?;
    if right > width_usize || bottom > height_usize {
        return None;
    }
    let stride = width_usize.checked_mul(4)?;
    let row_bytes = frame_width.checked_mul(4)?;
    let capacity = row_bytes.checked_mul(frame_height)?;
    let mut cropped = Vec::with_capacity(capacity);
    for row in y..bottom {
        let start = row.checked_mul(stride)?.checked_add(x.checked_mul(4)?)?;
        let end = start.checked_add(row_bytes)?;
        cropped.extend_from_slice(pixels.get(start..end)?);
    }
    Some(cropped)
}

// ---------------------------------------------------------------------------
// DXGI Desktop Duplication backend (ported from dxgi_duplication.rs)
// ---------------------------------------------------------------------------

/// One monitor-sized desktop frame captured through Desktop Duplication.
#[derive(Clone, Debug)]
pub struct CapturedOutput {
    /// Tightly packed, top-down 32-bit BGRA pixels (`width * 4` bytes/row).
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Screen rectangle (physical pixels) the frame was captured from.
    pub desktop_rect: RECT,
}

/// Captures the current display image of the single monitor that the window rectangle fully
/// covers, returning the pixels plus that monitor's screen rectangle.
///
/// Returns an error — and the caller falls back to its normal capture ladder — when the rectangle
/// does not fully cover exactly one monitor, when the monitor is rotated, or when duplication is
/// unavailable (already duplicated, protected content, remote session, ...).
pub fn capture_output_covered_by(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Result<CapturedOutput, Win32CaptureError> {
    let window_rect = RECT {
        left,
        top,
        right,
        bottom,
    };
    if !rect_has_area(window_rect) {
        return Err(Win32CaptureError::Backend(
            "DXGI duplication: window rectangle is empty".into(),
        ));
    }

    // SAFETY: CreateDXGIFactory1 takes no pointers and returns a new COM factory on success.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }
        .map_err(|error| backend("DXGI duplication: CreateDXGIFactory1 failed", error))?;

    let mut attached = Vec::new();
    let mut adapter_index = 0u32;
    loop {
        // SAFETY: factory is a live IDXGIFactory1; EnumAdapters1 returns an error past the last adapter.
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(_) => break,
        };
        adapter_index += 1;
        let mut output_index = 0u32;
        loop {
            // SAFETY: adapter is a live IDXGIAdapter1; EnumOutputs returns an error past the last output.
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(_) => break,
            };
            output_index += 1;
            // SAFETY: output is a live IDXGIOutput and GetDesc fills the returned value.
            let output_desc = unsafe { output.GetDesc() }
                .map_err(|error| backend("DXGI duplication: IDXGIOutput::GetDesc failed", error))?;
            if output_desc.AttachedToDesktop.as_bool() {
                attached.push((adapter.clone(), output, output_desc));
            }
        }
    }
    let monitors: Vec<RECT> = attached.iter().map(|(_, _, desc)| desc.DesktopCoordinates).collect();
    let Some(index) = single_covered_monitor(window_rect, &monitors) else {
        return Err(Win32CaptureError::Backend(
            "DXGI duplication: the window rectangle does not cover exactly one monitor".into(),
        ));
    };
    let (adapter, output, output_desc) = attached.swap_remove(index);

    // Desktop Duplication requires the D3D11 device and the output to belong to the same adapter,
    // so create the device on this one.
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: `adapter` is a live IDXGIAdapter1; the feature-level slice and out-parameters are
    // valid stack slots and the wrapper reports failures through Result.
    unsafe {
        D3D11CreateDevice(
            Some(&*adapter),
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(|error| backend("DXGI duplication: D3D11CreateDevice failed", error))?;
    let device = device
        .ok_or_else(|| Win32CaptureError::Backend("DXGI duplication: D3D11CreateDevice returned no device".into()))?;
    let context = context
        .ok_or_else(|| Win32CaptureError::Backend("DXGI duplication: D3D11CreateDevice returned no context".into()))?;

    let output1: IDXGIOutput1 = output
        .cast()
        .map_err(|error| backend("DXGI duplication: output does not support IDXGIOutput1", error))?;
    // SAFETY: device and output1 both exist and belong to the same adapter, as DuplicateOutput requires.
    let duplication = unsafe { output1.DuplicateOutput(&device) }.map_err(|error| {
        backend(
            "DXGI duplication: DuplicateOutput failed (output already duplicated, protected content, or a remote session)",
            error,
        )
    })?;
    // SAFETY: duplication is a live IDXGIOutputDuplication and GetDesc returns its descriptor by value.
    if unsafe { duplication.GetDesc() }.Rotation.0 != DXGI_MODE_ROTATION_IDENTITY.0 {
        return Err(Win32CaptureError::Backend(
            "DXGI duplication: rotated outputs are not supported".into(),
        ));
    }

    let (_frame, texture, texture_desc) = acquire_frame(&duplication)?;
    if texture_desc.Format.0 != DXGI_FORMAT_B8G8R8A8_UNORM.0 {
        return Err(Win32CaptureError::Backend(format!(
            "DXGI duplication: unexpected desktop pixel format {:?}",
            texture_desc.Format
        )));
    }

    let staging = create_staging_texture(&device, &texture_desc)?;
    // SAFETY: staging and texture are live ID3D11Texture2D resources on `device`; CopyResource on
    // the immediate context copies the duplicated frame into the CPU-readable staging texture.
    unsafe { context.CopyResource(&staging, &texture) };
    let bgra = read_mapped_texture(&context, &staging, &texture_desc)?;

    Ok(CapturedOutput {
        bgra,
        width: texture_desc.Width,
        height: texture_desc.Height,
        desktop_rect: output_desc.DesktopCoordinates,
    })
}

/// Holds one `AcquireNextFrame` lease so every early return releases the frame back to the output
/// instead of leaking the duplication.
struct AcquiredFrame<'a> {
    duplication: &'a IDXGIOutputDuplication,
}

impl Drop for AcquiredFrame<'_> {
    fn drop(&mut self) {
        // SAFETY: AcquireNextFrame returned Ok for this duplication, and ReleaseFrame runs exactly
        // once when this guard drops on every early-return path.
        let _ = unsafe { self.duplication.ReleaseFrame() };
    }
}

/// Acquires one desktop frame and returns the texture plus its description.
///
/// Retries `AcquireNextFrame` on `DXGI_ERROR_WAIT_TIMEOUT` (no new frame yet) until the total
/// budget runs out. Any other error — access lost, protected content, mode change — is surfaced
/// so the caller can fall back.
fn acquire_frame(
    duplication: &IDXGIOutputDuplication,
) -> Result<(AcquiredFrame<'_>, ID3D11Texture2D, D3D11_TEXTURE2D_DESC), Win32CaptureError> {
    let deadline = Instant::now() + Duration::from_millis(ACQUIRE_TOTAL_TIMEOUT_MS);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Win32CaptureError::Backend(format!(
                "DXGI duplication: no presented desktop frame within {ACQUIRE_TOTAL_TIMEOUT_MS} ms"
            )));
        }
        let step = u32::try_from(remaining.as_millis())
            .unwrap_or(ACQUIRE_STEP_TIMEOUT_MS)
            .clamp(1, ACQUIRE_STEP_TIMEOUT_MS);
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: duplication is live and the out-pointers are valid stack slots for this call.
        match unsafe { duplication.AcquireNextFrame(step, &mut frame_info, &mut resource) } {
            Ok(()) => {
                let frame = AcquiredFrame { duplication };
                // A freshly created duplication delivers an initial placeholder frame: no present
                // time and an all-zero image. Skip it and wait for the first real present.
                if frame_info.LastPresentTime == 0 {
                    drop(frame);
                    continue;
                }
                if frame_info.ProtectedContentMaskedOut.as_bool() {
                    return Err(Win32CaptureError::Backend(
                        "DXGI duplication: protected content is masked out of the frame".into(),
                    ));
                }
                let resource = resource.ok_or_else(|| {
                    Win32CaptureError::Backend("DXGI duplication: AcquireNextFrame returned no desktop resource".into())
                })?;
                let texture: ID3D11Texture2D = resource
                    .cast()
                    .map_err(|error| backend("DXGI duplication: desktop resource is not a 2D texture", error))?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: texture is a live ID3D11Texture2D and desc is a valid out-pointer.
                unsafe { texture.GetDesc(&mut desc) };
                if desc.Width == 0 || desc.Height == 0 {
                    return Err(Win32CaptureError::Backend(
                        "DXGI duplication: acquired an empty desktop texture".into(),
                    ));
                }
                return Ok((frame, texture, desc));
            }
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
            Err(error) => {
                return Err(Win32CaptureError::Backend(format!(
                    "DXGI duplication: AcquireNextFrame failed: {error}"
                )));
            }
        }
    }
}

/// Creates a CPU-readable staging texture matching the captured frame.
fn create_staging_texture(
    device: &ID3D11Device,
    texture_desc: &D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, Win32CaptureError> {
    let mut staging_desc = *texture_desc;
    staging_desc.MipLevels = 1;
    staging_desc.ArraySize = 1;
    staging_desc.Usage = D3D11_USAGE_STAGING;
    staging_desc.BindFlags = 0;
    staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    staging_desc.MiscFlags = 0;

    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: device is live; staging_desc is a valid texture descriptor and staging is a valid out-slot.
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
        .map_err(|error| backend("DXGI duplication: CreateTexture2D(staging) failed", error))?;
    staging.ok_or_else(|| Win32CaptureError::Backend("DXGI duplication: CreateTexture2D returned no texture".into()))
}

/// Keeps a mapped staging texture unmapped on every return path.
struct MappedTexture<'a> {
    context: &'a ID3D11DeviceContext,
    staging: &'a ID3D11Texture2D,
}

impl Drop for MappedTexture<'_> {
    fn drop(&mut self) {
        // SAFETY: the staging texture was mapped successfully by the owning read_mapped_texture call
        // and this guard is dropped exactly once before the texture can be released.
        unsafe { self.context.Unmap(self.staging, 0) };
    }
}

/// Maps a staging texture and copies the BGRA rows into a tightly packed buffer (the mapped row
/// pitch may be padded and can exceed `width * 4`).
fn read_mapped_texture(
    context: &ID3D11DeviceContext,
    staging: &ID3D11Texture2D,
    texture_desc: &D3D11_TEXTURE2D_DESC,
) -> Result<Vec<u8>, Win32CaptureError> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging is a CPU-readable staging texture created on the device that owns `context`.
    unsafe { context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|error| backend("DXGI duplication: ID3D11DeviceContext::Map(staging) failed", error))?;
    let _mapped = MappedTexture { context, staging };
    copy_mapped_rows(&mapped, texture_desc.Width, texture_desc.Height)
}

fn copy_mapped_rows(mapped: &D3D11_MAPPED_SUBRESOURCE, width: u32, height: u32) -> Result<Vec<u8>, Win32CaptureError> {
    let valid = || Win32CaptureError::Backend("capture: invalid mapped texture dimensions".into());
    let width_usize = usize::try_from(width).map_err(|_| valid())?;
    let height_usize = usize::try_from(height).map_err(|_| valid())?;
    let row_bytes = width_usize.checked_mul(4).ok_or_else(valid)?;
    let len = row_bytes.checked_mul(height_usize).ok_or_else(valid)?;
    let stride = usize::try_from(mapped.RowPitch).map_err(|_| valid())?;
    if width == 0 || height == 0 || len == 0 || stride < row_bytes || mapped.pData.is_null() {
        return Err(valid());
    }
    let mut bgra = vec![0u8; len];
    let src_base = mapped.pData.cast::<u8>();
    for row in 0..height_usize {
        let src_offset = row.checked_mul(stride).ok_or_else(valid)?;
        let dst_offset = row.checked_mul(row_bytes).ok_or_else(valid)?;
        // SAFETY: Map returned a CPU-readable buffer with at least `height` rows of `RowPitch` bytes;
        // offsets are bounded by the checked stride/row arithmetic, and the destination Vec has `len`
        // bytes with `dst_offset + row_bytes <= len`.
        unsafe {
            std::ptr::copy_nonoverlapping(src_base.add(src_offset), bgra.as_mut_ptr().add(dst_offset), row_bytes);
        }
    }
    Ok(bgra)
}

/// True when `rect` has a positive width and height.
fn rect_has_area(rect: RECT) -> bool {
    rect.right > rect.left && rect.bottom > rect.top
}

/// Index of the one monitor `window` fully covers, or `None` when it covers none, covers several,
/// or also reaches onto another monitor: the frame would then miss part of the window.
/// Ported from `dxgi_duplication.rs:288-295`.
pub fn single_covered_monitor(window: RECT, monitors: &[RECT]) -> Option<usize> {
    let mut touched = monitors
        .iter()
        .enumerate()
        .filter(|(_, monitor)| rects_intersect(window, **monitor));
    let (index, monitor) = touched.next()?;
    (touched.next().is_none() && rect_covers(window, *monitor)).then_some(index)
}

/// True when `a` and `b` share a region of positive area.
fn rects_intersect(a: RECT, b: RECT) -> bool {
    a.left.max(b.left) < a.right.min(b.right) && a.top.max(b.top) < a.bottom.min(b.bottom)
}

/// True when `outer` fully contains `inner` (and `inner` has area).
/// Ported from `dxgi_duplication.rs:303-309`.
pub fn rect_covers(outer: RECT, inner: RECT) -> bool {
    rect_has_area(inner)
        && outer.left <= inner.left
        && outer.top <= inner.top
        && outer.right >= inner.right
        && outer.bottom >= inner.bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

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
    fn black_frames_do_not_depend_on_alpha() {
        assert_eq!(
            validate_wgc_frame(&[0, 0, 0, 0, 0, 0, 0, 255], 2, 1)
                .unwrap_err()
                .to_string(),
            "WGC returned an entirely RGB-black frame"
        );
    }

    #[test]
    fn sparse_nonblack_content_is_preserved() {
        let mut pixels = vec![0; 4096 * 4];
        pixels[4 * 2049 + 2] = 1;
        assert!(validate_wgc_frame(&pixels, 64, 64).is_ok());
    }

    #[test]
    fn malformed_frames_are_rejected() {
        for (pixels, width, height) in [
            (&[][..], 0, 0),
            (&[1, 2, 3][..], 1, 1),
            (&[1, 2, 3, 4][..], 2, 1),
            (&[][..], u32::MAX, u32::MAX),
        ] {
            assert_eq!(
                validate_wgc_frame(pixels, width, height).unwrap_err().to_string(),
                "WGC returned invalid BGRA dimensions or buffer length"
            );
        }
    }

    #[test]
    fn whole_window_and_dwm_frames_share_the_input_origin() {
        let window = FrameGeometry::from_bounds((100, 200, 108, 206)).unwrap();
        let dwm = Some((102, 200, 106, 205));
        for (width, height, first_pixel) in [(8, 6, 12), (4, 5, 6)] {
            let pixels = (0..width * height)
                .flat_map(|index| [index as u8 + 1, 0, 0, 255])
                .collect();
            let (pixels, width, height, geometry) = normalize_wgc_frame(pixels, width, height, window, dwm).unwrap();
            assert_eq!((width, height), (2, 3));
            assert_eq!((geometry.left, geometry.top), (103, 201));
            assert_eq!(&pixels[..4], &[first_pixel, 0, 0, 255]);
            assert_eq!(geometry.local_point(103, 201), Some((0.0, 0.0)));
        }
    }

    #[test]
    fn unknown_wgc_dimensions_do_not_invent_an_origin() {
        let window = FrameGeometry::from_bounds((100, 200, 108, 206)).unwrap();
        let error = normalize_wgc_frame(vec![255; 3 * 2 * 4], 3, 2, window, None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "WGC frame dimensions do not match current window bounds"
        );
    }

    #[test]
    fn colored_border_does_not_hide_black_capture_content() {
        let window = FrameGeometry::from_bounds((0, 0, 5, 5)).unwrap();
        let mut pixels = vec![0; 5 * 5 * 4];
        pixels[0] = 1;
        let error = normalize_wgc_frame(pixels, 5, 5, window, Some((0, 0, 5, 5))).unwrap_err();
        assert_eq!(error.to_string(), "WGC returned an entirely RGB-black frame");
    }

    #[test]
    fn crop_keeps_the_dwm_frame_of_a_monitor_on_the_left() {
        // A 4x3 monitor at x = -4 whose pixel bytes are its index; the frame is the 1 px inset
        // DWM crop that bitmap-to-screen maps from.
        let monitor = FrameGeometry::from_bounds((-4, 0, 0, 3)).unwrap();
        let pixels: Vec<u8> = (0..12u8).flat_map(|i| [i; 4]).collect();
        let frame = FrameGeometry::from_bounds((-3, 1, -1, 2)).unwrap();
        let cropped = crop_bgra(&pixels, 4, 3, monitor, frame).unwrap();
        assert_eq!(cropped, [[5u8; 4], [6u8; 4]].concat());
    }

    #[test]
    fn crop_rejects_a_frame_outside_the_monitor_or_a_mismatched_image() {
        let monitor = FrameGeometry::from_bounds((0, 0, 4, 3)).unwrap();
        let pixels = vec![0u8; 4 * 3 * 4];
        assert_eq!(
            crop_bgra(
                &pixels,
                4,
                3,
                monitor,
                FrameGeometry::from_bounds((-1, 0, 4, 3)).unwrap()
            ),
            None
        );
        assert_eq!(
            crop_bgra(
                &pixels,
                4,
                3,
                monitor,
                FrameGeometry::from_bounds((0, 0, 5, 3)).unwrap()
            ),
            None
        );
        assert_eq!(
            crop_bgra(
                &pixels,
                5,
                3,
                monitor,
                FrameGeometry::from_bounds((0, 0, 4, 3)).unwrap()
            ),
            None
        );
    }

    #[test]
    fn identical_rect_is_covered() {
        let monitor = rect(0, 0, 2048, 1152);
        assert!(rect_covers(monitor, monitor));
    }

    #[test]
    fn monitor_rect_is_covered_by_slightly_larger_window() {
        // Exclusive fullscreen windows may overhang the monitor by a pixel.
        let window = rect(-1, -1, 2049, 1153);
        assert!(rect_covers(window, rect(0, 0, 2048, 1152)));
    }

    #[test]
    fn partial_overlap_is_not_covered() {
        // A window that only covers part of a monitor must not take the duplication path — its
        // pixels would not map 1:1 to the window.
        let window = rect(0, 0, 1920, 1080);
        assert!(!rect_covers(window, rect(0, 0, 2048, 1152)));
    }

    #[test]
    fn window_spanning_two_monitors_covers_no_single_monitor() {
        let monitors = [rect(0, 0, 1920, 1080), rect(1920, 0, 3840, 1080)];
        assert_eq!(single_covered_monitor(rect(0, 0, 3840, 1080), &monitors), None);
        assert_eq!(single_covered_monitor(rect(1920, 0, 3840, 1080), &monitors), Some(1));
        assert_eq!(single_covered_monitor(rect(0, 0, 1280, 720), &monitors), None);
    }

    #[test]
    fn window_reaching_onto_a_second_monitor_is_rejected() {
        let monitors = [rect(0, 0, 1920, 1080), rect(1920, 0, 3840, 1080)];
        assert_eq!(single_covered_monitor(rect(0, 0, 2000, 1080), &monitors), None);
        // Touching the neighbour's edge is not overlap.
        assert_eq!(single_covered_monitor(rect(0, 0, 1920, 1080), &monitors), Some(0));
    }

    #[test]
    fn empty_rects_are_rejected() {
        assert!(!rect_has_area(rect(0, 0, 0, 100)));
        assert!(!rect_covers(rect(0, 0, 100, 100), rect(10, 10, 10, 20)));
    }

    #[test]
    fn empty_rect_is_rejected_before_dxgi_initialization() {
        let error = capture_output_covered_by(10, 10, 10, 20).unwrap_err();
        assert!(matches!(error, Win32CaptureError::Backend(ref detail) if detail.contains("empty")));
    }
}
