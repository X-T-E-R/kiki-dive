//! Low-latency Windows native video capture for Form B Skydive streaming.
//!
//! Architecture aligned with `SKYDIVE_LATENCY_AUDIT_63A.md` §4–5,
//! `donors/obs-studio/plugins/win-capture/duplicator-monitor-capture.c`,
//! `donors/obs-studio/libobs-winrt/winrt-capture.cpp`,
//! `freefall/src/backend/win_capture.rs`, and `OpenDive/src/media/capture.rs`:
//! - Authoritative baseline observation (`observation_id`, display `bounds`,
//!   and geometry re-binding) stays exclusively on E1 (`CoreIpcRequest::Observe`).
//! - Passive video streaming bypasses E1 JPEG/MessagePack/Named-Pipe IPC on
//!   Windows Form B and uses a persistent capture pipeline:
//!   1. **DXGI Desktop Duplication** (`windows-capture::DxgiDuplicationApi`) with
//!      persistent D3D11 device + reusable `StagingTexture`, `AcquireNextFrame(0)`
//!      non-blocking poll, `AccessLost` auto-recreate, and cached Win32 cursor sprite.
//!   2. **WGC Fallback** (`windows-capture::GraphicsCaptureApiHandler`) after
//!      DXGI failure with 5 s retry cooldown (natively captures cursor & multi-GPU).
//!   3. **Persistent GDI Fallback** (reusable compatible DC + DIB section + cursor
//!      via `DrawIconEx`, never reallocating DC/DIB per frame).
//! - Resizing uses `fast_image_resize` SIMD (`PixelType::U8x4`) and color conversion
//!   uses `yuv` SIMD (`bgra_to_yuv420`) writing tightly packed I420 directly
//!   into the flat payload buffer consumed by `native_worker.rs`'s `VideoPixelFormat::I420`.
//! - Static unchanged frames return `CapturedVideoFrame::repeat(...)` so the RTC
//!   worker reuses its cached I420 frame with a 1-byte repeat packet.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use cua_brain::skydive::{
    ActionGuardSink, AllowedWindowPolicy, CapturedVideoFrame, DEFAULT_VIDEO_PATCH_BUDGET,
    DisplayController, DisplayListSnapshot, DisplayPolicy, DisplayStrategy, DisplayStripLayout,
    DisplaySwitchReceipt,
    FocusBindReceipt, FocusController, FocusPauseReason, FocusResolution, FocusScope, FocusTracker,
    FrameCaptureTimings, FrameSource, LetterboxLayout, MultiDisplayComposer, SessionFuture,
    VideoPixelFormat, WindowDescriptor, WindowFocusToken, display_containing_point,
    match_app_score, matches_app_identity, resolve_active_display, resolve_authorized_displays,
    sanitize_prompt_label,
};
use divekit_contract::{CaptureRequest, MonitorInfo, PointerState, Rect, ResizeFilter};
use image::RgbaImage;
use yuv::{
    BufferStoreMut, YuvConversionMode, YuvPlanarImage, YuvPlanarImageMut, YuvRange,
    YuvStandardMatrix, bgra_to_yuv420, rgba_to_yuv420, yuv420_to_rgba,
};

use crate::e1_client::{E1Client, E1Observation};

/// Computes even positive output dimensions preserving aspect ratio inside
/// `(max_width, max_height)` so I420 chroma subsampling and OpenH264 remain valid.
#[must_use]
pub fn scaled_even_dimensions(
    source_width: u32,
    source_height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    let max_w = (max_width.max(2) & !1).max(2);
    let max_h = (max_height.max(2) & !1).max(2);
    if source_width == 0 || source_height == 0 {
        return (max_w, max_h);
    }
    let (raw_w, raw_h) = if source_width > max_w || source_height > max_h {
        let scale = (f64::from(max_w) / f64::from(source_width))
            .min(f64::from(max_h) / f64::from(source_height));
        let w = ((f64::from(source_width) * scale).round() as u32).clamp(2, max_w);
        let h = ((f64::from(source_height) * scale).round() as u32).clamp(2, max_h);
        (w, h)
    } else {
        (source_width, source_height)
    };
    let even_w = (raw_w & !1).max(2).min(max_w);
    let even_h = (raw_h & !1).max(2).min(max_h);
    (even_w, even_h)
}

/// Software cursor sprite in straight-alpha RGBA (top-left origin, channel order
/// matching `RgbaImage`). Windows hardware cursors are rasterized into this form
/// on demand; offscreen tests can supply a synthetic sprite directly.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SoftwareCursorSprite {
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    rgba: Vec<u8>,
}

#[cfg(windows)]
impl SoftwareCursorSprite {
    /// Converts a rasterized BGRA cursor sprite (as produced from an `HCURSOR`)
    /// into RGBA channel order for compositing onto `RgbaImage` frames.
    fn from_bgra(sprite: &win_impl::CachedCursorSprite) -> Self {
        let mut rgba = sprite.bgra.clone();
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        Self {
            width: sprite.width,
            height: sprite.height,
            hotspot_x: sprite.hotspot_x,
            hotspot_y: sprite.hotspot_y,
            rgba,
        }
    }
}

/// Composites a 4-channel straight-alpha cursor sprite onto a frame using the same
/// channel order as the frame (RGBA for `RgbaImage`, BGRA for native pipelines).
/// The sprite is scaled from physical `bounds` to the frame resolution so its
/// position and apparent size stay consistent after resizing.
fn composite_cursor_sprite_4ch(
    frame: &mut [u8],
    frame_w: u32,
    frame_h: u32,
    bounds: Rect,
    cursor_x: i32,
    cursor_y: i32,
    sprite_w: u32,
    sprite_h: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    sprite_pixels: &[u8],
) {
    if bounds.width == 0 || bounds.height == 0 || sprite_w == 0 || sprite_h == 0 {
        return;
    }
    let rel_x = f64::from(cursor_x - bounds.x - hotspot_x);
    let rel_y = f64::from(cursor_y - bounds.y - hotspot_y);
    let scale_x = f64::from(frame_w) / f64::from(bounds.width);
    let scale_y = f64::from(frame_h) / f64::from(bounds.height);
    let dst_x0 = (rel_x * scale_x).round() as i32;
    let dst_y0 = (rel_y * scale_y).round() as i32;
    let sprite_dst_w = ((f64::from(sprite_w) * scale_x).round() as i32).max(1);
    let sprite_dst_h = ((f64::from(sprite_h) * scale_y).round() as i32).max(1);
    let stride = frame_w as usize * 4;

    for dy in 0..sprite_dst_h {
        let py = dst_y0 + dy;
        if py < 0 || py >= frame_h as i32 {
            continue;
        }
        let sy = ((dy as u64 * u64::from(sprite_h)) / sprite_dst_h as u64)
            .min(u64::from(sprite_h - 1)) as usize;
        for dx in 0..sprite_dst_w {
            let px = dst_x0 + dx;
            if px < 0 || px >= frame_w as i32 {
                continue;
            }
            let sx = ((dx as u64 * u64::from(sprite_w)) / sprite_dst_w as u64)
                .min(u64::from(sprite_w - 1)) as usize;
            let s_off = (sy * sprite_w as usize + sx) * 4;
            if s_off + 4 > sprite_pixels.len() {
                continue;
            }
            let a = u32::from(sprite_pixels[s_off + 3]);
            if a == 0 {
                continue;
            }
            let d_off = py as usize * stride + px as usize * 4;
            if d_off + 4 > frame.len() {
                continue;
            }
            if a == 255 {
                frame[d_off] = sprite_pixels[s_off];
                frame[d_off + 1] = sprite_pixels[s_off + 1];
                frame[d_off + 2] = sprite_pixels[s_off + 2];
                frame[d_off + 3] = 255;
            } else {
                let inv = 255 - a;
                for c in 0..3 {
                    let blended = (u32::from(sprite_pixels[s_off + c]) * a
                        + u32::from(frame[d_off + c]) * inv
                        + 127)
                        / 255;
                    frame[d_off + c] = blended.min(255) as u8;
                }
                frame[d_off + 3] = 255;
            }
        }
    }
}

/// Resolves where an E1 observation's software cursor should be drawn in physical
/// screen pixels: the normalized `pointer` mapped through `bounds`, with a Windows
/// fallback to the live cursor position when the observation carried none.
fn resolve_e1_cursor_position(
    bounds: Rect,
    pointer: Option<&PointerState>,
) -> Option<(i32, i32)> {
    if let Some(pointer) = pointer {
        if let Ok(point) = pointer.point.to_pixel(bounds) {
            return Some(point);
        }
    }
    #[cfg(windows)]
    {
        if let Some(point) = win_impl::query_cursor_point() {
            if bounds.contains(point.0, point.1) {
                return Some(point);
            }
        }
    }
    None
}

/// Draws one software cursor sprite onto a scaled RGBA frame at physical `(px, py)`.
/// Returns `true` only when the cursor lies inside `bounds` and pixels were drawn.
/// When `sprite` is `None` on Windows, the live visible cursor sprite is used;
/// supplying `sprite` keeps the path pure and offscreen-testable.
fn apply_software_cursor_at_rgba(
    image: &mut RgbaImage,
    bounds: Rect,
    px: i32,
    py: i32,
    sprite: Option<&SoftwareCursorSprite>,
) -> bool {
    if bounds.width == 0 || bounds.height == 0 || !bounds.contains(px, py) {
        return false;
    }
    #[cfg(windows)]
    let live_sprite = if sprite.is_none() {
        win_impl::current_software_cursor_sprite()
    } else {
        None
    };
    #[cfg(windows)]
    let resolved = sprite.or(live_sprite.as_ref());
    #[cfg(not(windows))]
    let resolved = sprite;
    let Some(sprite) = resolved else {
        return false;
    };
    let (frame_w, frame_h) = image.dimensions();
    composite_cursor_sprite_4ch(
        image.as_mut(),
        frame_w,
        frame_h,
        bounds,
        px,
        py,
        sprite.width,
        sprite.height,
        sprite.hotspot_x,
        sprite.hotspot_y,
        &sprite.rgba,
    );
    true
}

/// Applies the E1 software cursor to a scaled RGBA frame once when `include_cursor`
/// is enabled; returns `true` when cursor pixels were composited.
fn apply_e1_software_cursor_rgba(
    image: &mut RgbaImage,
    bounds: Rect,
    pointer: Option<&PointerState>,
    include_cursor: bool,
    sprite: Option<&SoftwareCursorSprite>,
) -> bool {
    if !include_cursor {
        return false;
    }
    let Some((px, py)) = resolve_e1_cursor_position(bounds, pointer) else {
        return false;
    };
    apply_software_cursor_at_rgba(image, bounds, px, py, sprite)
}

/// Builds the `MainWithStrip` thumbnail map with the active display ALWAYS taken from
/// its clean no-cursor base, then composes the final frame via `MultiDisplayComposer`.
///
/// `primary_rgba` already reflects the caller's cursor policy for the main viewport;
/// `other_thumbnails` already reflect the policy for non-active displays (their own
/// captures). `pointer_display_id` is forwarded unchanged so the pointer-owning strip
/// slot keeps its highlight border.
#[allow(clippy::too_many_arguments)]
fn compose_main_with_strip_layers(
    primary_rgba: &RgbaImage,
    active_clean_thumbnail: Option<RgbaImage>,
    mut other_thumbnails: HashMap<String, RgbaImage>,
    active_mon: &MonitorInfo,
    authorized: &[MonitorInfo],
    pointer_display_id: Option<&str>,
    max_width: u32,
    max_height: u32,
    max_patch_budget: Option<u64>,
) -> Option<(RgbaImage, DisplayStripLayout)> {
    if let Some(clean) = active_clean_thumbnail {
        other_thumbnails.insert(active_mon.id.clone(), clean);
    } else {
        other_thumbnails.remove(&active_mon.id);
    }
    MultiDisplayComposer::compose_rgba_within(
        primary_rgba,
        active_mon,
        authorized,
        &other_thumbnails,
        pointer_display_id,
        (max_width, max_height),
        max_patch_budget,
    )
}

/// Thumbnail capture box for each display in the `MainWithStrip` bottom strip.
fn strip_thumbnail_size(max_width: u32, max_height: u32) -> (u32, u32) {
    let thumb_w = (max_width / 4).clamp(64, 384) & !1;
    let thumb_h = (max_height / 4).clamp(48, 240) & !1;
    (thumb_w, thumb_h)
}

/// Clean E1 observation pixels scaled to the requested output box, with the
/// observation's pointer state preserved for software cursor compositing.
struct E1CapturedRgba {
    observation_id: u64,
    bounds: Rect,
    image: RgbaImage,
    pointer: Option<PointerState>,
}

/// Applies the runtime cursor switch to a clean E1 capture, returning the main
/// viewport frame (cursor composited once when enabled) and its clean no-cursor
/// twin for the active display's strip thumbnail.
fn split_e1_primary_and_clean(
    captured: E1CapturedRgba,
    include_cursor: bool,
) -> (u64, Rect, RgbaImage, RgbaImage) {
    let active_clean = captured.image.clone();
    let cursor_point = resolve_e1_cursor_position(captured.bounds, captured.pointer.as_ref());
    let mut primary = captured.image;
    if include_cursor {
        if let Some((px, py)) = cursor_point {
            apply_software_cursor_at_rgba(&mut primary, captured.bounds, px, py, None);
        }
    }
    (
        captured.observation_id,
        captured.bounds,
        primary,
        active_clean,
    )
}

struct DecodedE1Observation {
    image: RgbaImage,
    decode_ms: u64,
    resize_ms: u64,
}

/// Decodes and scales one E1 observation image without any cursor overlay.
fn decode_e1_observation_rgba(
    obs: &E1Observation,
    max_width: u32,
    max_height: u32,
) -> Result<DecodedE1Observation, String> {
    let decode_started = Instant::now();
    let decoded = image::load_from_memory(&obs.image)
        .map_err(|error| format!("Could not decode the E1 observation image: {error}"))?
        .to_rgba8();
    let decode_ms = u64::try_from(decode_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (source_width, source_height) = decoded.dimensions();
    if source_width == 0 || source_height == 0 {
        return Err("E1 returned an empty observation frame.".to_owned());
    }
    let resize_started = Instant::now();
    let (width, height) = scaled_even_dimensions(source_width, source_height, max_width, max_height);
    let image = if width != source_width || height != source_height {
        divekit_frame::resize_rgba(&decoded, width, height, ResizeFilter::FastBilinear)
            .map_err(|error| format!("Could not resize the E1 observation image: {error}"))?
    } else {
        decoded
    };
    let resize_ms = u64::try_from(resize_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(DecodedE1Observation {
        image,
        decode_ms,
        resize_ms,
    })
}

/// Decodes one E1 observation frame, compositing the software cursor exactly once
/// on the scaled frame when `include_cursor` is enabled.
fn decode_e1_observation_with_cursor(
    obs: E1Observation,
    max_width: u32,
    max_height: u32,
    include_cursor: bool,
    cursor_sprite: Option<&SoftwareCursorSprite>,
) -> Result<CapturedVideoFrame, String> {
    let DecodedE1Observation {
        mut image,
        decode_ms,
        resize_ms,
    } = decode_e1_observation_rgba(&obs, max_width, max_height)?;
    apply_e1_software_cursor_rgba(
        &mut image,
        obs.bounds,
        obs.pointer.as_ref(),
        include_cursor,
        cursor_sprite,
    );
    let (width, height) = image.dimensions();
    let mut rgb24 = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for px in image.as_raw().chunks_exact(4) {
        rgb24.extend_from_slice(&px[..3]);
    }
    Ok(
        CapturedVideoFrame::rgb24(obs.observation_id, obs.bounds, width, height, rgb24)
            .with_timings(FrameCaptureTimings {
                backend: "e1_observe".to_owned(),
                capture_ms: decode_ms,
                resize_ms,
                convert_ms: 0,
            }),
    )
}

/// Decodes one E1 authoritative `Observe` image into an even-dimensioned frame.
pub fn decode_e1_observation(
    obs: E1Observation,
    max_width: u32,
    max_height: u32,
) -> Result<CapturedVideoFrame, String> {
    decode_e1_observation_with_cursor(obs, max_width, max_height, true, None)
}

/// Cross-platform SIMD BGRA -> tightly packed I420 (BT.601 Limited, even dimensions).
pub(crate) fn bgra_to_i420_bytes(bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let w = (width & !1).max(2);
    let h = (height & !1).max(2);
    if w != width || h != height {
        return Err(format!(
            "I420 conversion requires even dimensions, got {width}x{height}"
        ));
    }
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| format!("BGRA dimensions overflow {w}x{h}"))?;
    if bgra.len() < expected {
        return Err(format!(
            "BGRA buffer truncated: expected {expected} bytes, got {}",
            bgra.len()
        ));
    }
    let y_len = (w as usize) * (h as usize);
    let uv_len = y_len / 4;
    let mut out = vec![0u8; y_len + uv_len * 2];
    let (y_slice, uv_rest) = out.split_at_mut(y_len);
    let (u_slice, v_slice) = uv_rest.split_at_mut(uv_len);
    let mut planar = YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y_slice),
        y_stride: w,
        u_plane: BufferStoreMut::Borrowed(u_slice),
        u_stride: w / 2,
        v_plane: BufferStoreMut::Borrowed(v_slice),
        v_stride: w / 2,
        width: w,
        height: h,
    };
    bgra_to_yuv420(
        &mut planar,
        &bgra[..expected],
        w * 4,
        YuvRange::Limited,
        YuvStandardMatrix::Bt601,
        YuvConversionMode::Balanced,
    )
    .map_err(|err| format!("yuv bgra_to_yuv420 failed: {err:?}"))?;
    Ok(out)
}

/// Cross-platform SIMD RGBA -> tightly packed I420 (BT.601 Limited, even dimensions).
pub(crate) fn rgba_to_i420_bytes_pub(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    rgba_to_i420_bytes_with_spec(
        rgba,
        width,
        height,
        width.saturating_mul(4),
        YuvRange::Limited,
        YuvStandardMatrix::Bt601,
    )
}

/// Cross-platform SIMD RGBA -> tightly packed I420 supporting explicit row stride,
/// color range (`Limited` / `Full`), and color matrix (`Bt601` / `Bt709`).
pub(crate) fn rgba_to_i420_bytes_with_spec(
    rgba: &[u8],
    width: u32,
    height: u32,
    rgba_stride: u32,
    range: YuvRange,
    matrix: YuvStandardMatrix,
) -> Result<Vec<u8>, String> {
    let w = (width & !1).max(2);
    let h = (height & !1).max(2);
    if w != width || h != height {
        return Err(format!(
            "I420 conversion requires even dimensions, got {width}x{height}"
        ));
    }
    let min_stride = w
        .checked_mul(4)
        .ok_or_else(|| format!("RGBA stride overflow for width {w}"))?;
    if rgba_stride < min_stride {
        return Err(format!(
            "RGBA stride {rgba_stride} smaller than row width {min_stride}"
        ));
    }
    let min_bytes = (rgba_stride as usize)
        .checked_mul((h - 1) as usize)
        .and_then(|v| v.checked_add(min_stride as usize))
        .ok_or_else(|| format!("RGBA buffer size overflow for {w}x{h} stride {rgba_stride}"))?;
    if rgba.len() < min_bytes {
        return Err(format!(
            "RGBA buffer truncated: expected at least {min_bytes} bytes, got {}",
            rgba.len()
        ));
    }
    let y_len = (w as usize) * (h as usize);
    let uv_len = y_len / 4;
    let mut out = vec![0u8; y_len + uv_len * 2];
    let (y_slice, uv_rest) = out.split_at_mut(y_len);
    let (u_slice, v_slice) = uv_rest.split_at_mut(uv_len);
    let mut planar = YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y_slice),
        y_stride: w,
        u_plane: BufferStoreMut::Borrowed(u_slice),
        u_stride: w / 2,
        v_plane: BufferStoreMut::Borrowed(v_slice),
        v_stride: w / 2,
        width: w,
        height: h,
    };
    rgba_to_yuv420(
        &mut planar,
        rgba,
        rgba_stride,
        range,
        matrix,
        YuvConversionMode::Balanced,
    )
    .map_err(|err| format!("yuv rgba_to_yuv420 failed: {err:?}"))?;
    Ok(out)
}

/// Cross-platform SIMD tightly packed I420 -> RGBA (BT.601 Limited, even dimensions).
pub(crate) fn i420_to_rgba_bytes_pub(
    i420: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    i420_to_rgba_bytes_with_spec(
        i420,
        width,
        height,
        YuvRange::Limited,
        YuvStandardMatrix::Bt601,
    )
}

/// Cross-platform SIMD tightly packed I420 -> RGBA with explicit range and matrix.
pub(crate) fn i420_to_rgba_bytes_with_spec(
    i420: &[u8],
    width: u32,
    height: u32,
    range: YuvRange,
    matrix: YuvStandardMatrix,
) -> Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || (w & 1) != 0 || (h & 1) != 0 {
        return Err(format!(
            "I420 decode requires non-zero even dimensions, got {width}x{height}"
        ));
    }
    let y_len = w * h;
    let uv_len = (w / 2) * (h / 2);
    if i420.len() < y_len + uv_len * 2 {
        return Err(format!(
            "I420 buffer truncated: expected {} bytes, got {}",
            y_len + uv_len * 2,
            i420.len()
        ));
    }
    let planar = YuvPlanarImage {
        y_plane: &i420[..y_len],
        y_stride: width,
        u_plane: &i420[y_len..y_len + uv_len],
        u_stride: width / 2,
        v_plane: &i420[y_len + uv_len..y_len + uv_len * 2],
        v_stride: width / 2,
        width,
        height,
    };
    let mut rgba = vec![255u8; y_len * 4];
    yuv420_to_rgba(&planar, &mut rgba, width * 4, range, matrix)
        .map_err(|err| format!("yuv yuv420_to_rgba failed: {err:?}"))?;
    Ok(rgba)
}

#[cfg(windows)]
mod win_impl {
    use super::*;

    use std::ptr;
    use std::sync::atomic::{AtomicU64, Ordering};

    use fast_image_resize::images::{Image, ImageRef};
    use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
    use windows_capture::capture::{
        CaptureControl, Context, GraphicsCaptureApiHandler,
    };
    use windows_capture::d3d11::StagingTexture;
    use windows_capture::dxgi_duplication_api::{
        DxgiDuplicationApi, DxgiDuplicationFormat, Error as DxgiError,
    };
    use windows_capture::frame::Frame as WgcFrame;
    use windows_capture::graphics_capture_api::InternalCaptureControl;
    use windows_capture::monitor::Monitor;
    use windows_capture::settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    };
    use windows_capture::window::Window as WgcWindow;
    use divekit_desktop::desktop::{DesktopBackend, Win32Desktop};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW, HBITMAP, HDC, HMONITOR,
        MONITORINFOEXW, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, EnumWindows, GA_ROOT, GW_OWNER,
        GetAncestor, GetCursorInfo, GetCursorPos, GetForegroundWindow, GetIconInfo, GetPropW,
        GetWindow, GetWindowRect, GetWindowThreadProcessId, HCURSOR, ICONINFO, IsIconic, IsWindow,
        IsWindowVisible, WindowFromPoint,
    };
    use windows_sys::core::w;
    use xxhash_rust::xxh3::xxh3_64;

    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
    const DWMWA_CLOAKED: u32 = 14;

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(
            hwnd: HWND,
            dw_attribute: u32,
            pv_attribute: *mut std::ffi::c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    const DXGI_RETRY_COOLDOWN: Duration = Duration::from_secs(5);
    const DXGI_PROTECTED_COOLDOWN: Duration = Duration::from_secs(60);
    const DXGI_MAX_CONSECUTIVE_ERRORS: u32 = 2;
    const CAPTUREBLT: u32 = 0x4000_0000;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct CursorStamp {
        pub(super) visible: bool,
        pub(super) handle: usize,
        pub(super) x: i32,
        pub(super) y: i32,
    }

    #[derive(Clone, Debug)]
    pub(super) struct CachedCursorSprite {
        pub(super) handle: usize,
        pub(super) width: u32,
        pub(super) height: u32,
        pub(super) hotspot_x: i32,
        pub(super) hotspot_y: i32,
        /// Premultiplied/straight BGRA pixels (with alpha > 0 where drawn).
        pub(super) bgra: Vec<u8>,
    }

    /// Maps the runtime `include_cursor` switch onto WGC's cursor capture mode.
    #[must_use]
    pub(super) fn wgc_cursor_setting(include_cursor: bool) -> CursorCaptureSettings {
        if include_cursor {
            CursorCaptureSettings::WithCursor
        } else {
            CursorCaptureSettings::WithoutCursor
        }
    }

    fn query_cursor_stamp() -> CursorStamp {
        let _dpi = divekit_desktop::desktop::win32::PhysicalPixels::enter().ok();
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            flags: 0,
            hCursor: ptr::null_mut(),
            ptScreenPos: POINT { x: 0, y: 0 },
        };
        // SAFETY: `info.cbSize` is initialized to the exact struct size as required by Win32.
        let ok = unsafe { GetCursorInfo(&mut info) } != 0;
        if !ok || (info.flags & CURSOR_SHOWING) == 0 || info.hCursor.is_null() {
            return CursorStamp {
                visible: false,
                handle: 0,
                x: 0,
                y: 0,
            };
        }
        CursorStamp {
            visible: true,
            handle: info.hCursor as usize,
            x: info.ptScreenPos.x,
            y: info.ptScreenPos.y,
        }
    }

    /// Rasterizes one `HCURSOR` into a small BGRA sprite (cached per handle change).
    fn rasterize_cursor_sprite(handle: usize) -> Option<CachedCursorSprite> {
        let hcursor = handle as HCURSOR;
        if hcursor.is_null() {
            return None;
        }
        let mut icon_info = ICONINFO {
            fIcon: 0,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: ptr::null_mut(),
            hbmColor: ptr::null_mut(),
        };
        // SAFETY: `hcursor` came from `GetCursorInfo` and `icon_info` is valid writable memory.
        let got_info = unsafe { GetIconInfo(hcursor, &mut icon_info) } != 0;
        let (hotspot_x, hotspot_y) = if got_info {
            let hx = icon_info.xHotspot as i32;
            let hy = icon_info.yHotspot as i32;
            // SAFETY: GDI bitmaps returned by `GetIconInfo` must be freed by the caller.
            unsafe {
                if !icon_info.hbmMask.is_null() {
                    let _ = DeleteObject(icon_info.hbmMask);
                }
                if !icon_info.hbmColor.is_null() {
                    let _ = DeleteObject(icon_info.hbmColor);
                }
            }
            (hx, hy)
        } else {
            (0, 0)
        };

        let size: u32 = 48;
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [Default::default(); 1],
        };

        // Render onto both black and white backgrounds so alpha-less monochrome cursors
        // (e.g. I-beam) recover crisp per-pixel opacity without hand-parsing BITMAP masks.
        let render_on_bg = |bg_byte: u8| -> Option<Vec<u8>> {
            // SAFETY: Standard Win32 compatible DC + DIB section creation and teardown.
            unsafe {
                let screen_dc = GetDC(ptr::null_mut());
                let mem_dc = CreateCompatibleDC(screen_dc);
                if mem_dc.is_null() {
                    let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                    return None;
                }
                let mut bits: *mut std::ffi::c_void = ptr::null_mut();
                let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
                if dib.is_null() || bits.is_null() {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                    return None;
                }
                let old = SelectObject(mem_dc, dib);
                let byte_len = (size * size * 4) as usize;
                let slice = std::slice::from_raw_parts_mut(bits.cast::<u8>(), byte_len);
                slice.fill(bg_byte);
                let _ = DrawIconEx(mem_dc, 0, 0, hcursor, 0, 0, 0, ptr::null_mut(), DI_NORMAL);
                let out = slice.to_vec();
                let _ = SelectObject(mem_dc, old);
                let _ = DeleteObject(dib);
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                Some(out)
            }
        };

        let on_black = render_on_bg(0)?;
        let on_white = render_on_bg(255)?;
        let mut bgra = vec![0u8; on_black.len()];
        for idx in (0..bgra.len()).step_by(4) {
            let (bb, bg, br) = (on_black[idx], on_black[idx + 1], on_black[idx + 2]);
            let (wb, wg, wr) = (on_white[idx], on_white[idx + 1], on_white[idx + 2]);
            // For normal alpha blending: on_white - on_black = 255 * (1 - alpha).
            let diff = ((wb as i16 - bb as i16).abs())
                .max((wg as i16 - bg as i16).abs())
                .max((wr as i16 - br as i16).abs());
            let alpha = (255 - diff).clamp(0, 255) as u8;
            if alpha == 0 && bb == 0 && bg == 0 && br == 0 && wb == 255 && wg == 255 && wr == 255 {
                continue;
            }
            // Inverted XOR cursor pixel (e.g. I-beam): on_black == 255, on_white == 0 -> draw solid dark with white outline feel.
            if bb > 200 && wb < 55 {
                bgra[idx] = 20;
                bgra[idx + 1] = 20;
                bgra[idx + 2] = 20;
                bgra[idx + 3] = 255;
            } else {
                bgra[idx] = bb;
                bgra[idx + 1] = bg;
                bgra[idx + 2] = br;
                bgra[idx + 3] = alpha.max(if bb != wb || bg != wg || br != wr { 180 } else { 255 });
            }
        }
        Some(CachedCursorSprite {
            handle,
            width: size,
            height: size,
            hotspot_x,
            hotspot_y,
            bgra,
        })
    }

    /// Returns the current visible hardware cursor rasterized as a straight-alpha
    /// RGBA sprite for software overlay on non-native frames (E1 first/fallback).
    pub(super) fn current_software_cursor_sprite() -> Option<SoftwareCursorSprite> {
        let stamp = query_cursor_stamp();
        if !stamp.visible || stamp.handle == 0 {
            return None;
        }
        rasterize_cursor_sprite(stamp.handle)
            .as_ref()
            .map(SoftwareCursorSprite::from_bgra)
    }

    fn composite_cursor_onto_bgra(
        frame_bgra: &mut [u8],
        frame_w: u32,
        frame_h: u32,
        bounds: Rect,
        cursor: CursorStamp,
        sprite: &CachedCursorSprite,
    ) {
        if !cursor.visible {
            return;
        }
        composite_cursor_sprite_4ch(
            frame_bgra,
            frame_w,
            frame_h,
            bounds,
            cursor.x,
            cursor.y,
            sprite.width,
            sprite.height,
            sprite.hotspot_x,
            sprite.hotspot_y,
            &sprite.bgra,
        );
    }

    /// Pure cursor-composite step shared by `NativePipeline::capture_i420` and unit tests.
    ///
    /// When `include_cursor` is `false` (or the cursor is not visible) the working
    /// buffer is cleared so downstream consumers fall back to the clean frame and no
    /// stale cursor pixels can leak through. Returns `true` when `work_bgra` holds the
    /// composited frame and `false` when the caller must use `clean_bgra` directly.
    pub(super) fn apply_optional_cursor_composite(
        include_cursor: bool,
        cursor: CursorStamp,
        sprite: Option<&CachedCursorSprite>,
        clean_bgra: &[u8],
        frame_w: u32,
        frame_h: u32,
        bounds: Rect,
        work_bgra: &mut Vec<u8>,
    ) -> bool {
        if !(include_cursor && cursor.visible) {
            work_bgra.clear();
            return false;
        }
        work_bgra.resize(clean_bgra.len(), 0);
        work_bgra.copy_from_slice(clean_bgra);
        if let Some(sprite) = sprite {
            composite_cursor_onto_bgra(work_bgra, frame_w, frame_h, bounds, cursor, sprite);
        }
        true
    }

    fn monitor_rect(monitor: Monitor) -> Option<Rect> {
        let _dpi = divekit_desktop::desktop::win32::PhysicalPixels::enter().ok();
        let mut info = MONITORINFOEXW {
            monitorInfo: windows_sys::Win32::Graphics::Gdi::MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
                rcMonitor: RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                rcWork: RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                dwFlags: 0,
            },
            szDevice: [0u16; 32],
        };
        // SAFETY: `info.monitorInfo.cbSize` is exact and `HMONITOR` is valid.
        let ok = unsafe {
            GetMonitorInfoW(
                monitor.as_raw_hmonitor() as HMONITOR,
                (&raw mut info).cast(),
            )
        };
        if ok == 0 {
            return None;
        }
        let r = info.monitorInfo.rcMonitor;
        let w = r.right.checked_sub(r.left).and_then(|v| u32::try_from(v).ok())?;
        let h = r.bottom.checked_sub(r.top).and_then(|v| u32::try_from(v).ok())?;
        if w == 0 || h == 0 {
            return None;
        }
        Some(Rect {
            x: r.left,
            y: r.top,
            width: w,
            height: h,
        })
    }

    /// Selects the exact Windows `Monitor` matching E1's authoritative baseline `bounds`
    /// and `monitor_id` device name.
    ///
    /// B3-F8: When `monitor_id` is explicitly specified, NEVER falls back to
    /// `Monitor::primary()` or a center-point guess if that monitor was unplugged.
    fn resolve_target_monitor(bounds: Rect, monitor_id: Option<&str>) -> Result<Monitor, String> {
        let monitors = Monitor::enumerate()
            .map_err(|err| format!("Monitor enumeration failed: {err}"))?;
        if let Some(target_name) = monitor_id {
            for m in &monitors {
                if let Ok(dev) = m.device_name()
                    && dev.eq_ignore_ascii_case(target_name)
                {
                    return Ok(*m);
                }
            }
            return Err(format!(
                "authorized_display_unplugged: monitor {target_name:?} is no longer attached."
            ));
        }
        for m in &monitors {
            if monitor_rect(*m) == Some(bounds) {
                return Ok(*m);
            }
        }
        Err(format!(
            "display_not_found: no attached monitor matches bounds {bounds:?}."
        ))
    }

    // -----------------------------------------------------------------------
    // Tier 1: Persistent DXGI Desktop Duplication (`windows-capture`)
    // -----------------------------------------------------------------------
    struct DxgiSession {
        dup: DxgiDuplicationApi,
        staging: Option<StagingTexture>,
        staging_dims: (u32, u32),
        has_acquired_once: bool,
    }

    // SAFETY: `DxgiSession` is exclusively accessed while holding `NativePipeline`'s Mutex.
    unsafe impl Send for DxgiSession {}

    impl DxgiSession {
        fn open(monitor: Monitor) -> Result<Self, String> {
            let dup = DxgiDuplicationApi::new_options(monitor, &[DxgiDuplicationFormat::Bgra8])
                .map_err(|err| format!("DXGI duplication init failed: {err}"))?;
            Ok(Self {
                dup,
                staging: None,
                staging_dims: (0, 0),
                has_acquired_once: false,
            })
        }

        fn recreate(&mut self) -> Result<(), String> {
            let prev = std::mem::replace(
                &mut self.staging,
                None,
            );
            drop(prev);
            self.staging_dims = (0, 0);
            // Recreate via `recreate_options` by temporarily moving out of self via Option at caller.
            Ok(())
        }
    }

    enum DxgiPoll {
        /// New desktop frame copied into `out_bgra` (tightly packed `width * height * 4`).
        NewFrame { width: u32, height: u32 },
        /// `DXGI_ERROR_WAIT_TIMEOUT`: desktop pixels unchanged since last acquired frame.
        Unchanged,
    }

    enum DxgiFail {
        /// Desktop Duplication returned `ProtectedContentMaskedOut == true` — must not
        /// feed masked frames into H.264 encoding; fall back immediately to persistent WGC/GDI.
        ProtectedContentMaskedOut,
        /// Transient DXGI error (`AccessLost`, initial timeout, init error).
        Transient(String),
    }

    fn copy_dxgi_buffer(
        buf: &mut windows_capture::dxgi_duplication_api::DxgiDuplicationFrameBuffer<'_>,
        w: u32,
        h: u32,
        out_bgra: &mut Vec<u8>,
    ) {
        let expected = (w as usize) * (h as usize) * 4;
        if buf.has_padding() {
            let _ = buf.as_nopadding_buffer(out_bgra);
            out_bgra.truncate(expected);
        } else {
            let raw = buf.as_raw_buffer();
            out_bgra.resize(expected, 0);
            out_bgra.copy_from_slice(&raw[..expected]);
        }
    }

    fn poll_dxgi(
        slot: &mut Option<DxgiSession>,
        monitor: Monitor,
        out_bgra: &mut Vec<u8>,
    ) -> Result<DxgiPoll, DxgiFail> {
        if slot.is_none() {
            *slot = Some(DxgiSession::open(monitor).map_err(DxgiFail::Transient)?);
        }
        let has_acquired_once = slot.as_ref().is_some_and(|s| s.has_acquired_once);
        // On initial acquire, allow up to 3 quick retries so pointer-only frames
        // (`LastPresentTime == 0 || AccumulatedFrames == 0`) never leak an uninitialized
        // all-black DXGI surface into the encoder (OBS duplicator-monitor-capture.c pattern).
        let max_attempts = if has_acquired_once { 1 } else { 3 };
        let mut last_err: Option<DxgiError> = None;

        for attempt in 0..max_attempts {
            let timeout_ms = if has_acquired_once {
                0
            } else if attempt == 0 {
                40
            } else {
                60
            };
            let session = slot
                .as_mut()
                .ok_or_else(|| DxgiFail::Transient("DXGI session missing".to_owned()))?;
            match session.dup.acquire_next_frame(timeout_ms) {
                Ok(mut frame) => {
                    let info = *frame.frame_info();
                    if info.ProtectedContentMaskedOut.as_bool() {
                        drop(frame);
                        *slot = None;
                        return Err(DxgiFail::ProtectedContentMaskedOut);
                    }
                    if info.LastPresentTime == 0 || info.AccumulatedFrames == 0 {
                        drop(frame);
                        if session.has_acquired_once {
                            // Pointer-only update: desktop pixels are unchanged; software cursor
                            // overlay composites onto cached clean_resized_bgra.
                            return Ok(DxgiPoll::Unchanged);
                        }
                        // No desktop image has been presented into DXGI yet; keep retrying
                        // instead of reading back an all-black uninitialized texture.
                        last_err = Some(DxgiError::Timeout);
                        continue;
                    }
                    let w = frame.width();
                    let h = frame.height();
                    if w == 0 || h == 0 {
                        return Err(DxgiFail::Transient("DXGI returned empty dimensions".to_owned()));
                    }
                    let format = frame.texture_desc().Format;
                    if session.staging.is_none() || session.staging_dims != (w, h) {
                        let st = StagingTexture::new(frame.device(), w, h, format).map_err(
                            |err| DxgiFail::Transient(format!("DXGI staging texture failed: {err}")),
                        )?;
                        session.staging = Some(st);
                        session.staging_dims = (w, h);
                    }
                    let staging = session
                        .staging
                        .as_mut()
                        .ok_or_else(|| DxgiFail::Transient("DXGI staging missing".to_owned()))?;
                    let mut buf = frame
                        .buffer_with(staging)
                        .map_err(|err| DxgiFail::Transient(format!("DXGI buffer_with failed: {err}")))?;
                    copy_dxgi_buffer(&mut buf, w, h, out_bgra);
                    session.has_acquired_once = true;
                    return Ok(DxgiPoll::NewFrame { width: w, height: h });
                }
                Err(DxgiError::Timeout) => {
                    if session.has_acquired_once {
                        return Ok(DxgiPoll::Unchanged);
                    }
                    last_err = Some(DxgiError::Timeout);
                }
                Err(err) => {
                    last_err = Some(err);
                    break;
                }
            }
        }

        match last_err.unwrap_or(DxgiError::Timeout) {
            DxgiError::Timeout => {
                // Never return Unchanged before a valid unmasked desktop frame was ever acquired,
                // otherwise a stalled DXGI handle would tear down a healthy WGC fallback.
                Err(DxgiFail::Transient(
                    "DXGI initial acquire yielded no desktop present frame".to_owned(),
                ))
            }
            DxgiError::AccessLost => {
                // OBS pattern: drop & recreate DXGI duplication on AccessLost.
                if let Some(mut old) = slot.take() {
                    let _ = old.recreate();
                    match old.dup.recreate_options(&[DxgiDuplicationFormat::Bgra8]) {
                        Ok(new_dup) => {
                            *slot = Some(DxgiSession {
                                dup: new_dup,
                                staging: None,
                                staging_dims: (0, 0),
                                has_acquired_once: false,
                            });
                            return Err(DxgiFail::Transient("DXGI AccessLost (recreated)".to_owned()));
                        }
                        Err(err) => {
                            return Err(DxgiFail::Transient(format!(
                                "DXGI AccessLost recreate failed: {err}"
                            )));
                        }
                    }
                }
                Err(DxgiFail::Transient("DXGI AccessLost".to_owned()))
            }
            err => {
                *slot = None;
                Err(DxgiFail::Transient(format!("DXGI acquire failed: {err}")))
            }
        }
    }

    // -----------------------------------------------------------------------
    // Tier 2: Persistent WGC Fallback (`windows-capture` GraphicsCaptureApi)
    // -----------------------------------------------------------------------
    #[derive(Default)]
    struct WgcLatestFrame {
        seq: u64,
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    }

    struct WgcShared {
        latest: Mutex<WgcLatestFrame>,
        seq: AtomicU64,
    }

    struct WgcHandler {
        shared: Arc<WgcShared>,
        scratch: Vec<u8>,
    }

    impl GraphicsCaptureApiHandler for WgcHandler {
        type Flags = Arc<WgcShared>;
        type Error = String;

        fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
            Ok(Self {
                shared: ctx.flags,
                scratch: Vec::new(),
            })
        }

        fn on_frame_arrived(
            &mut self,
            frame: &mut WgcFrame,
            _capture_control: InternalCaptureControl,
        ) -> Result<(), Self::Error> {
            let width = frame.width();
            let height = frame.height();
            if width == 0 || height == 0 {
                return Ok(());
            }
            let mut buffer = frame
                .buffer()
                .map_err(|err| format!("WGC frame buffer failed: {err}"))?;
            let expected = (width as usize) * (height as usize) * 4;
            if buffer.has_padding() {
                let _ = buffer.as_nopadding_buffer(&mut self.scratch);
                self.scratch.truncate(expected);
            } else {
                let raw = buffer.as_raw_buffer();
                self.scratch.resize(expected, 0);
                self.scratch.copy_from_slice(&raw[..expected]);
            }
            let next_seq = self.shared.seq.fetch_add(1, Ordering::AcqRel) + 1;
            if let Ok(mut guard) = self.shared.latest.lock() {
                guard.seq = next_seq;
                guard.width = width;
                guard.height = height;
                std::mem::swap(&mut guard.bgra, &mut self.scratch);
            }
            Ok(())
        }
    }

    struct WgcSession {
        control: Option<CaptureControl<WgcHandler, String>>,
        shared: Arc<WgcShared>,
        last_seq: u64,
    }

    impl WgcSession {
        fn start(monitor: Monitor, min_interval: Duration, include_cursor: bool) -> Result<Self, String> {
            let shared = Arc::new(WgcShared {
                latest: Mutex::new(WgcLatestFrame::default()),
                seq: AtomicU64::new(0),
            });
            let settings = Settings::new(
                monitor,
                wgc_cursor_setting(include_cursor),
                DrawBorderSettings::WithoutBorder,
                SecondaryWindowSettings::Default,
                MinimumUpdateIntervalSettings::Custom(min_interval),
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                Arc::clone(&shared),
            );
            let control = WgcHandler::start_free_threaded(settings)
                .map_err(|err| format!("WGC start failed: {err}"))?;
            Ok(Self {
                control: Some(control),
                shared,
                last_seq: 0,
            })
        }

        fn start_window(hwnd: isize, min_interval: Duration, include_cursor: bool) -> Result<Self, String> {
            let shared = Arc::new(WgcShared {
                latest: Mutex::new(WgcLatestFrame::default()),
                seq: AtomicU64::new(0),
            });
            let window = WgcWindow::from_raw_hwnd(hwnd as *mut std::ffi::c_void);
            let settings = Settings::new(
                window,
                wgc_cursor_setting(include_cursor),
                DrawBorderSettings::WithoutBorder,
                SecondaryWindowSettings::Default,
                MinimumUpdateIntervalSettings::Custom(min_interval),
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                Arc::clone(&shared),
            );
            let control = WgcHandler::start_free_threaded(settings)
                .map_err(|err| format!("WGC window start failed: {err}"))?;
            Ok(Self {
                control: Some(control),
                shared,
                last_seq: 0,
            })
        }

        fn poll(&mut self, out_bgra: &mut Vec<u8>) -> Result<DxgiPoll, String> {
            if self
                .control
                .as_ref()
                .is_some_and(CaptureControl::is_finished)
            {
                return Err("WGC capture thread stopped".to_owned());
            }
            let cur_seq = self.shared.seq.load(Ordering::Acquire);
            if cur_seq == 0 {
                // Wait briefly on first frame arrival.
                let deadline = Instant::now() + Duration::from_millis(200);
                while self.shared.seq.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let guard = self
                .shared
                .latest
                .lock()
                .map_err(|_| "WGC latest frame lock poisoned".to_owned())?;
            if guard.seq == 0 || guard.width == 0 || guard.height == 0 {
                return Err("WGC produced no initial frame".to_owned());
            }
            if guard.seq == self.last_seq {
                return Ok(DxgiPoll::Unchanged);
            }
            self.last_seq = guard.seq;
            out_bgra.resize(guard.bgra.len(), 0);
            out_bgra.copy_from_slice(&guard.bgra);
            Ok(DxgiPoll::NewFrame {
                width: guard.width,
                height: guard.height,
            })
        }
    }

    impl Drop for WgcSession {
        fn drop(&mut self) {
            if let Some(ctrl) = self.control.take() {
                let _ = ctrl.stop();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Tier 3: Persistent GDI Fallback (`OpenDive/src/media/capture.rs:66-218`)
    // -----------------------------------------------------------------------
    struct PersistentGdi {
        mem_dc: HDC,
        dib: HBITMAP,
        old_obj: *mut std::ffi::c_void,
        bits: *mut u8,
        width: u32,
        height: u32,
    }

    // SAFETY: Exclusively accessed under `NativePipeline`'s Mutex.
    unsafe impl Send for PersistentGdi {}

    impl PersistentGdi {
        fn new(width: u32, height: u32) -> Result<Self, String> {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [Default::default(); 1],
            };
            // SAFETY: Standard Win32 persistent memory DC + top-down 32-bit DIB creation.
            unsafe {
                let screen_dc = GetDC(ptr::null_mut());
                if screen_dc.is_null() {
                    return Err("GDI GetDC failed".to_owned());
                }
                let mem_dc = CreateCompatibleDC(screen_dc);
                if mem_dc.is_null() {
                    let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                    return Err("GDI CreateCompatibleDC failed".to_owned());
                }
                let mut bits: *mut std::ffi::c_void = ptr::null_mut();
                let dib =
                    CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
                let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                if dib.is_null() || bits.is_null() {
                    let _ = DeleteDC(mem_dc);
                    return Err("GDI CreateDIBSection failed".to_owned());
                }
                let old_obj = SelectObject(mem_dc, dib);
                Ok(Self {
                    mem_dc,
                    dib,
                    old_obj,
                    bits: bits.cast::<u8>(),
                    width,
                    height,
                })
            }
        }

        fn capture(&mut self, bounds: Rect, out_bgra: &mut Vec<u8>) -> Result<(u32, u32), String> {
            // SAFETY: `mem_dc` holds our valid `width x height` top-down 32-bit DIB.
            unsafe {
                let screen_dc = GetDC(ptr::null_mut());
                if screen_dc.is_null() {
                    return Err("GDI GetDC failed".to_owned());
                }
                let ok = BitBlt(
                    self.mem_dc,
                    0,
                    0,
                    self.width as i32,
                    self.height as i32,
                    screen_dc,
                    bounds.x,
                    bounds.y,
                    SRCCOPY | CAPTUREBLT,
                );
                let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                if ok == 0 {
                    return Err("GDI BitBlt failed".to_owned());
                }
                let len = (self.width as usize) * (self.height as usize) * 4;
                let src = std::slice::from_raw_parts(self.bits, len);
                out_bgra.resize(len, 0);
                out_bgra.copy_from_slice(src);
            }
            Ok((self.width, self.height))
        }
    }

    impl Drop for PersistentGdi {
        fn drop(&mut self) {
            // SAFETY: Releases the GDI handles created in `PersistentGdi::new`.
            unsafe {
                if !self.mem_dc.is_null() {
                    if !self.old_obj.is_null() {
                        let _ = SelectObject(self.mem_dc, self.old_obj);
                    }
                    let _ = DeleteDC(self.mem_dc);
                }
                if !self.dib.is_null() {
                    let _ = DeleteObject(self.dib);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Unified Native Pipeline: Capture -> SIMD Resize -> Cursor -> SIMD I420
    // -----------------------------------------------------------------------
    pub(super) struct NativePipeline {
        bounds: Rect,
        monitor_id: Option<String>,
        monitor: Option<Monitor>,
        min_interval: Duration,
        include_cursor: bool,
        dxgi: Option<DxgiSession>,
        dxgi_failures: u32,
        dxgi_cooldown_until: Option<Instant>,
        wgc: Option<WgcSession>,
        gdi: Option<PersistentGdi>,
        resizer: Resizer,
        src_bgra: Vec<u8>,
        /// Clean resized BGRA without DXGI software cursor (preserved so cursor motion
        /// on a static screen can re-composite without re-capturing or re-resizing 4K!).
        clean_resized_bgra: Vec<u8>,
        work_resized_bgra: Vec<u8>,
        last_dst_dims: (u32, u32),
        i420_buf: Vec<u8>,
        last_hash: Option<u64>,
        last_cursor: Option<CursorStamp>,
        cursor_sprite: Option<CachedCursorSprite>,
    }

    impl NativePipeline {
        pub(super) fn new(bounds: Rect, monitor_id: Option<String>, min_interval: Duration) -> Self {
            Self {
                bounds,
                monitor_id,
                monitor: None,
                min_interval,
                include_cursor: true,
                dxgi: None,
                dxgi_failures: 0,
                dxgi_cooldown_until: None,
                wgc: None,
                gdi: None,
                resizer: Resizer::new(),
                src_bgra: Vec::new(),
                clean_resized_bgra: Vec::new(),
                work_resized_bgra: Vec::new(),
                last_dst_dims: (0, 0),
                i420_buf: Vec::new(),
                last_hash: None,
                last_cursor: None,
                cursor_sprite: None,
            }
        }

        /// Enables or disables cursor capture/compositing for this pipeline.
        /// Resets the WGC session and cached dedup state when the mode changes.
        pub(super) fn set_include_cursor(&mut self, include_cursor: bool) {
            if self.include_cursor != include_cursor {
                self.include_cursor = include_cursor;
                self.wgc = None;
                self.last_hash = None;
                self.last_cursor = None;
                self.work_resized_bgra.clear();
            }
        }

        #[cfg(test)]
        pub(super) fn include_cursor(&self) -> bool {
            self.include_cursor
        }

        pub(super) fn update_bounds(&mut self, bounds: Rect) {
            if self.bounds != bounds {
                self.bounds = bounds;
                self.monitor = None;
                self.dxgi = None;
                self.wgc = None;
                self.gdi = None;
                self.last_hash = None;
                self.clean_resized_bgra.clear();
            }
        }

        pub(super) fn set_target(&mut self, bounds: Rect, monitor_id: Option<String>) {
            if self.bounds != bounds || self.monitor_id != monitor_id {
                self.bounds = bounds;
                self.monitor_id = monitor_id;
                self.monitor = None;
                self.dxgi = None;
                self.wgc = None;
                self.gdi = None;
                self.last_hash = None;
                self.clean_resized_bgra.clear();
            }
        }

        fn resized_bgra_to_rgba(&self, use_composited: bool) -> Result<RgbaImage, String> {
            let (w, h) = self.last_dst_dims;
            if w == 0 || h == 0 || self.clean_resized_bgra.len() < (w as usize) * (h as usize) * 4 {
                return Err("Native pipeline has no resized BGRA buffer".to_owned());
            }
            let src = if use_composited
                && !self.work_resized_bgra.is_empty()
                && self.work_resized_bgra.len() == self.clean_resized_bgra.len()
            {
                &self.work_resized_bgra
            } else {
                &self.clean_resized_bgra
            };
            let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
            for (dst_px, src_px) in rgba.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                dst_px[0] = src_px[2];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[0];
                dst_px[3] = 255;
            }
            RgbaImage::from_raw(w, h, rgba)
                .ok_or_else(|| "Failed to build RgbaImage from native BGRA buffer".to_owned())
        }

        /// Captures one scaled RGBA image of this monitor (used by `MultiDisplayComposer`
        /// for `main_with_strip` primary viewport and authorized thumbnails).
        pub(super) fn capture_rgba_scaled(
            &mut self,
            max_width: u32,
            max_height: u32,
        ) -> Result<RgbaImage, String> {
            let _ = self.capture_i420(max_width, max_height)?;
            self.resized_bgra_to_rgba(true)
        }

        /// Captures the scaled RGBA frame plus a clean no-cursor bottom layer when the
        /// active backend produced one (DXGI/GDI software compositing or
        /// `include_cursor == false`). WGC with `include_cursor == true` bakes the
        /// hardware cursor into its frame, so the clean layer is `None` and callers
        /// must fall back to a `WithoutCursor` / clean pipeline for thumbnails.
        pub(super) fn capture_rgba_scaled_with_clean(
            &mut self,
            max_width: u32,
            max_height: u32,
        ) -> Result<(RgbaImage, Option<RgbaImage>), String> {
            let frame = self.capture_i420(max_width, max_height)?;
            let backend = frame
                .timings
                .as_ref()
                .map(|timings| timings.backend.as_str())
                .unwrap_or_default();
            let primary = self.resized_bgra_to_rgba(true)?;
            let clean = if !self.include_cursor || backend != "wgc" {
                Some(self.resized_bgra_to_rgba(false)?)
            } else {
                None
            };
            Ok((primary, clean))
        }

        /// Re-verifies that `self.monitor_id` and `self.bounds` still match a live
        /// attached OS monitor (`B3-F8`). Never reuses a stale cached handle and
        /// never permits GDI fallback on a disconnected or relocated rectangle.
        fn verify_live_monitor(&mut self) -> Result<Monitor, String> {
            match resolve_target_monitor(self.bounds, self.monitor_id.as_deref()) {
                Ok(resolved) => {
                    let live_rect = monitor_rect(resolved);
                    if live_rect != Some(self.bounds) {
                        self.monitor = None;
                        self.dxgi = None;
                        self.wgc = None;
                        self.gdi = None;
                        self.last_hash = None;
                        self.clean_resized_bgra.clear();
                        return Err(format!(
                            "authorized_display_geometry_changed: expected {:?}, live {:?}.",
                            self.bounds, live_rect
                        ));
                    }
                    if self.monitor != Some(resolved) {
                        self.monitor = Some(resolved);
                        self.dxgi = None;
                        self.wgc = None;
                    }
                    Ok(resolved)
                }
                Err(err) => {
                    self.monitor = None;
                    self.dxgi = None;
                    self.wgc = None;
                    self.gdi = None;
                    self.last_hash = None;
                    self.clean_resized_bgra.clear();
                    Err(err)
                }
            }
        }

        fn refresh_cursor_sprite(&mut self, cursor: CursorStamp) {
            if !cursor.visible || cursor.handle == 0 {
                return;
            }
            let needs_update = self
                .cursor_sprite
                .as_ref()
                .is_none_or(|s| s.handle != cursor.handle);
            if needs_update {
                self.cursor_sprite = rasterize_cursor_sprite(cursor.handle);
            }
        }

        /// Captures one passive frame, resizes with `fast_image_resize` SIMD, and converts
        /// BGRA -> tight I420 with `yuv` SIMD. Returns `CapturedVideoFrame::repeat`
        /// when neither screen pixels nor cursor changed.
        pub(super) fn capture_i420(
            &mut self,
            max_width: u32,
            max_height: u32,
        ) -> Result<CapturedVideoFrame, String> {
            // B3-F8: Fail closed BEFORE DXGI/WGC/GDI if the authorized OS monitor
            // disappeared or changed physical geometry.
            let monitor = self.verify_live_monitor()?;
            let cap_started = Instant::now();
            let cursor = query_cursor_stamp();
            let now = Instant::now();

            let mut backend_name: &'static str;
            let mut needs_cursor_composite = false;
            let mut poll_result: Option<DxgiPoll> = None;

            // Tier 1: DXGI Desktop Duplication (unless in cooldown or persistent WGC is healthy).
            let dxgi_allowed = self
                .dxgi_cooldown_until
                .is_none_or(|until| now >= until);
            if dxgi_allowed {
                match poll_dxgi(&mut self.dxgi, monitor, &mut self.src_bgra) {
                    Ok(poll) => {
                        self.dxgi_failures = 0;
                        self.dxgi_cooldown_until = None;
                        // Only retire the persistent WGC fallback after DXGI delivers a real,
                        // unmasked NewFrame (never on an empty Unchanged poll).
                        if matches!(poll, DxgiPoll::NewFrame { .. }) {
                            self.wgc = None;
                        }
                        backend_name = "dxgi";
                        needs_cursor_composite = true;
                        poll_result = Some(poll);
                    }
                    Err(DxgiFail::ProtectedContentMaskedOut) => {
                        tracing::info!(
                            "DXGI returned ProtectedContentMaskedOut; switching to persistent WGC/GDI capture"
                        );
                        self.dxgi = None;
                        self.dxgi_failures = DXGI_MAX_CONSECUTIVE_ERRORS;
                        self.dxgi_cooldown_until = Some(now + DXGI_PROTECTED_COOLDOWN);
                        backend_name = "wgc";
                    }
                    Err(DxgiFail::Transient(err)) => {
                        self.dxgi_failures = self.dxgi_failures.saturating_add(1);
                        tracing::debug!(
                            failures = self.dxgi_failures,
                            %err,
                            "DXGI capture attempt failed"
                        );
                        if self.dxgi_failures >= DXGI_MAX_CONSECUTIVE_ERRORS
                            || self.wgc.is_some()
                        {
                            self.dxgi = None;
                            self.dxgi_cooldown_until = Some(now + DXGI_RETRY_COOLDOWN);
                        }
                        backend_name = "wgc";
                    }
                }
            } else {
                backend_name = "wgc";
            }

            // Tier 2: WGC fallback (natively captures cursor).
            if poll_result.is_none() {
                if self.wgc.is_none() {
                    match WgcSession::start(monitor, self.min_interval, self.include_cursor) {
                        Ok(session) => self.wgc = Some(session),
                        Err(err) => tracing::debug!(%err, "WGC fallback init failed"),
                    }
                }
                if let Some(wgc) = self.wgc.as_mut() {
                    match wgc.poll(&mut self.src_bgra) {
                        Ok(poll) => {
                            backend_name = "wgc";
                            needs_cursor_composite = false;
                            poll_result = Some(poll);
                        }
                        Err(err) => {
                            tracing::debug!(%err, "WGC poll failed; dropping to GDI");
                            self.wgc = None;
                        }
                    }
                }
            }

            // Tier 3: Persistent GDI fallback (ONLY reachable after `verify_live_monitor`
            // confirmed the target monitor identity and physical bounds on this tick).
            if poll_result.is_none() {
                let w = self.bounds.width.max(2);
                let h = self.bounds.height.max(2);
                if self
                    .gdi
                    .as_ref()
                    .is_none_or(|g| g.width != w || g.height != h)
                {
                    self.gdi = Some(PersistentGdi::new(w, h)?);
                }
                let gdi = self
                    .gdi
                    .as_mut()
                    .ok_or_else(|| "GDI fallback missing".to_owned())?;
                let (gw, gh) = gdi.capture(self.bounds, &mut self.src_bgra)?;
                backend_name = "gdi";
                needs_cursor_composite = true;
                poll_result = Some(DxgiPoll::NewFrame {
                    width: gw,
                    height: gh,
                });
            }

            let capture_ms = u64::try_from(cap_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let (dst_w, dst_h) = scaled_even_dimensions(
                self.bounds.width,
                self.bounds.height,
                max_width,
                max_height,
            );

            let poll = poll_result.ok_or_else(|| "No capture backend produced a frame".to_owned())?;
            let resize_started = Instant::now();
            let mut resized_updated = false;
            let should_composite_cursor = needs_cursor_composite && self.include_cursor;

            match poll {
                DxgiPoll::Unchanged => {
                    let cursor_changed = should_composite_cursor && self.last_cursor != Some(cursor);
                    if self.last_hash.is_some()
                        && self.last_dst_dims == (dst_w, dst_h)
                        && !cursor_changed
                    {
                        return Ok(CapturedVideoFrame::repeat(self.bounds, dst_w, dst_h)
                            .with_timings(FrameCaptureTimings {
                                backend: backend_name.to_owned(),
                                capture_ms,
                                resize_ms: 0,
                                convert_ms: 0,
                            }));
                    }
                    if self.clean_resized_bgra.len() != (dst_w as usize * dst_h as usize * 4) {
                        return Ok(CapturedVideoFrame::repeat(self.bounds, dst_w, dst_h)
                            .with_timings(FrameCaptureTimings {
                                backend: backend_name.to_owned(),
                                capture_ms,
                                resize_ms: 0,
                                convert_ms: 0,
                            }));
                    }
                }
                DxgiPoll::NewFrame { width: src_w, height: src_h } => {
                    let dst_len = (dst_w as usize) * (dst_h as usize) * 4;
                    self.clean_resized_bgra.resize(dst_len, 0);
                    if src_w == dst_w && src_h == dst_h {
                        self.clean_resized_bgra
                            .copy_from_slice(&self.src_bgra[..dst_len]);
                    } else {
                        let src_view = ImageRef::new(src_w, src_h, &self.src_bgra, PixelType::U8x4)
                            .map_err(|err| format!("fast_image_resize src view failed: {err}"))?;
                        let mut dst_view = Image::from_slice_u8(
                            dst_w,
                            dst_h,
                            &mut self.clean_resized_bgra,
                            PixelType::U8x4,
                        )
                        .map_err(|err| format!("fast_image_resize dst view failed: {err}"))?;
                        let opts = ResizeOptions::new()
                            .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
                        self.resizer
                            .resize(&src_view, &mut dst_view, Some(&opts))
                            .map_err(|err| format!("fast_image_resize failed: {err}"))?;
                    }
                    self.last_dst_dims = (dst_w, dst_h);
                    resized_updated = true;
                }
            }
            let resize_ms = u64::try_from(resize_started.elapsed().as_millis()).unwrap_or(u64::MAX);

            // Prepare final BGRA slice (with hardware cursor composited for DXGI/GDI).
            if should_composite_cursor && cursor.visible {
                self.refresh_cursor_sprite(cursor);
            }
            let use_work_bgra = apply_optional_cursor_composite(
                should_composite_cursor,
                cursor,
                self.cursor_sprite.as_ref(),
                &self.clean_resized_bgra,
                dst_w,
                dst_h,
                self.bounds,
                &mut self.work_resized_bgra,
            );
            let bgra_for_yuv: &[u8] = if use_work_bgra {
                &self.work_resized_bgra
            } else {
                &self.clean_resized_bgra
            };
            self.last_cursor = Some(cursor);

            // Fast xxh3 content deduplication: static GDI/WGC/DXGI frames reuse cached I420.
            let hash = xxh3_64(bgra_for_yuv);
            if self.last_hash == Some(hash) && !resized_updated {
                return Ok(CapturedVideoFrame::repeat(self.bounds, dst_w, dst_h).with_timings(
                    FrameCaptureTimings {
                        backend: backend_name.to_owned(),
                        capture_ms,
                        resize_ms,
                        convert_ms: 0,
                    },
                ));
            }
            if self.last_hash == Some(hash) {
                return Ok(CapturedVideoFrame::repeat(self.bounds, dst_w, dst_h).with_timings(
                    FrameCaptureTimings {
                        backend: backend_name.to_owned(),
                        capture_ms,
                        resize_ms,
                        convert_ms: 0,
                    },
                ));
            }
            self.last_hash = Some(hash);

            // Zero-copy SIMD BGRA -> tightly packed I420 via `yuv`.
            let convert_started = Instant::now();
            let y_len = (dst_w as usize) * (dst_h as usize);
            let uv_len = y_len / 4;
            let total_i420 = y_len + uv_len * 2;
            self.i420_buf.resize(total_i420, 0);
            let (y_slice, uv_rest) = self.i420_buf.split_at_mut(y_len);
            let (u_slice, v_slice) = uv_rest.split_at_mut(uv_len);
            let mut planar = YuvPlanarImageMut {
                y_plane: BufferStoreMut::Borrowed(y_slice),
                y_stride: dst_w,
                u_plane: BufferStoreMut::Borrowed(u_slice),
                u_stride: dst_w / 2,
                v_plane: BufferStoreMut::Borrowed(v_slice),
                v_stride: dst_w / 2,
                width: dst_w,
                height: dst_h,
            };
            bgra_to_yuv420(
                &mut planar,
                bgra_for_yuv,
                dst_w * 4,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
                YuvConversionMode::Balanced,
            )
            .map_err(|err| format!("yuv bgra_to_yuv420 failed: {err:?}"))?;
            let convert_ms =
                u64::try_from(convert_started.elapsed().as_millis()).unwrap_or(u64::MAX);

            Ok(
                CapturedVideoFrame::i420(0, self.bounds, dst_w, dst_h, self.i420_buf.clone())
                    .with_timings(FrameCaptureTimings {
                        backend: backend_name.to_owned(),
                        capture_ms,
                        resize_ms,
                        convert_ms,
                    }),
            )
        }
    }

    pub(super) fn query_cursor_point() -> Option<(i32, i32)> {
        let _dpi = divekit_desktop::desktop::win32::PhysicalPixels::enter().ok();
        let mut pt = POINT { x: 0, y: 0 };
        // SAFETY: `pt` is a valid writable `POINT`.
        if unsafe { GetCursorPos(&mut pt) } != 0 {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }

    pub(super) fn bgra_to_i420_bytes(bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
        super::bgra_to_i420_bytes(bgra, width, height)
    }

    // -----------------------------------------------------------------------
    // Win32 live window discovery & activation reusing `src/desktop/win32/focus.rs`
    // via `divekit_desktop::desktop::Win32Desktop` (`B3-S2`), plus single-window WGC pipeline
    // -----------------------------------------------------------------------

    fn shared_win32_desktop() -> Result<&'static Arc<Win32Desktop>, String> {
        static BACKEND: OnceLock<Result<Arc<Win32Desktop>, String>> = OnceLock::new();
        BACKEND
            .get_or_init(|| {
                Win32Desktop::new()
                    .map(Arc::new)
                    .map_err(|err| format!("Win32Desktop unavailable: {err}"))
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn parse_candidate_hwnd(id: &str) -> Option<usize> {
        let trimmed = id.trim();
        let value = if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            usize::from_str_radix(hex, 16).ok()?
        } else {
            trimmed.parse::<usize>().ok()?
        };
        (value != 0).then_some(value)
    }

    fn read_window_bounds(hwnd: HWND) -> Rect {
        let _dpi = divekit_desktop::desktop::win32::PhysicalPixels::enter().ok();
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: DWMWA_EXTENDED_FRAME_BOUNDS expects a `RECT` pointer and size.
        let dwm_hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut rect as *mut RECT).cast::<std::ffi::c_void>(),
                std::mem::size_of::<RECT>() as u32,
            )
        };
        if dwm_hr != 0 {
            // SAFETY: Fallback to GetWindowRect when DWM extended bounds are unavailable.
            let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
        }
        Rect {
            x: rect.left,
            y: rect.top,
            width: u32::try_from((rect.right - rect.left).max(0)).unwrap_or(0),
            height: u32::try_from((rect.bottom - rect.top).max(0)).unwrap_or(0),
        }
    }

    fn is_window_cloaked_brief(hwnd: HWND) -> bool {
        let mut cloaked: u32 = 0;
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast::<std::ffi::c_void>(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        hr == 0 && cloaked != 0
    }

    /// Supplements ONLY untitled owned popups/dialogs belonging to already-discovered
    /// top-level windows (which `src/desktop/win32/focus.rs:82-89` intentionally skips
    /// because it filters `GetWindowTextLengthW > 0`).
    fn collect_untitled_owned_popups(
        existing: &HashSet<usize>,
        pid_to_proc: &HashMap<u32, String>,
        next_z_order: usize,
    ) -> Vec<WindowDescriptor> {
        struct PopupEnum<'a> {
            existing: &'a HashSet<usize>,
            pid_to_proc: &'a HashMap<u32, String>,
            out: Vec<WindowDescriptor>,
            z_order: usize,
        }

        unsafe extern "system" fn collect_popup(hwnd: HWND, lparam: LPARAM) -> i32 {
            let state = unsafe { &mut *(lparam as *mut PopupEnum<'_>) };
            let raw = hwnd as usize;
            if state.existing.contains(&raw) {
                return 1;
            }
            // SAFETY: Read-only Win32 visibility/pill/owner checks.
            unsafe {
                if IsWindowVisible(hwnd) == 0 || is_window_cloaked_brief(hwnd) {
                    return 1;
                }
                if !GetPropW(hwnd, w!("DeskDive.Pill")).is_null() {
                    return 1;
                }
                let owner = GetWindow(hwnd, GW_OWNER);
                if owner.is_null() {
                    return 1;
                }
                let mut pid: u32 = 0;
                GetWindowThreadProcessId(hwnd, &mut pid);
                let Some(process_name) = state.pid_to_proc.get(&pid) else {
                    return 1;
                };
                let bounds = read_window_bounds(hwnd);
                if bounds.width == 0 || bounds.height == 0 {
                    return 1;
                }
                let elevated_uipi = divekit_desktop::desktop::win32::uipi::check_target_integrity(
                    hwnd as isize,
                    "skydive_focus_popup_enum",
                )
                .is_err();
                let z = state.z_order;
                state.z_order = state.z_order.saturating_add(1);
                state.out.push(WindowDescriptor {
                    hwnd: raw,
                    pid,
                    owner_hwnd: Some(owner as usize),
                    process_name: process_name.clone(),
                    title: String::new(),
                    window_class: None,
                    bounds,
                    visible: true,
                    minimized: IsIconic(hwnd) != 0,
                    cloaked: false,
                    elevated_uipi,
                    is_popup_or_dialog: true,
                    z_order: z,
                });
            }
            1
        }

        let mut state = PopupEnum {
            existing,
            pid_to_proc,
            out: Vec::new(),
            z_order: next_z_order,
        };
        let _ = unsafe {
            EnumWindows(
                Some(collect_popup),
                (&mut state as *mut PopupEnum<'_>) as LPARAM,
            )
        };
        state.out
    }

    /// Reuses `divekit_desktop::desktop::Win32Desktop::list_windows` (`src/desktop/win32/focus.rs:73-114`)
    /// for all regular top-level windows (visibility, cloaking, pill exclusion, title,
    /// executable basename, class name) and enriches them with PID, `GW_OWNER`, DWM
    /// physical bounds, `IsIconic`, UIPI check, and untitled owned popups (`B3-S2`).
    pub(super) async fn list_win32_windows_async() -> Result<Vec<WindowDescriptor>, String> {
        let desktop = shared_win32_desktop()?;
        let candidates = DesktopBackend::list_windows(desktop.as_ref())
            .await
            .map_err(|err| format!("Win32 list_windows failed: {err}"))?
            .unwrap_or_default();
        tokio::task::spawn_blocking(move || enrich_focus_candidates(candidates))
            .await
            .map_err(|err| format!("Win32 window enrichment task failed: {err}"))
    }

    /// Blocking convenience wrapper that still delegates to `Win32Desktop::list_windows`.
    pub(super) fn list_win32_windows_sync() -> Vec<WindowDescriptor> {
        let Ok(desktop) = shared_win32_desktop() else {
            return Vec::new();
        };
        let candidates = if let Ok(handle) = tokio::runtime::Handle::try_current() {
            tokio::task::block_in_place(|| {
                handle.block_on(DesktopBackend::list_windows(desktop.as_ref()))
            })
        } else {
            futures::executor::block_on(DesktopBackend::list_windows(desktop.as_ref()))
        };
        match candidates {
            Ok(Some(list)) => enrich_focus_candidates(list),
            _ => Vec::new(),
        }
    }

    fn enrich_focus_candidates(
        candidates: Vec<divekit_desktop::desktop::FocusCandidate>,
    ) -> Vec<WindowDescriptor> {
        let mut out = Vec::with_capacity(candidates.len());
        let mut existing = HashSet::with_capacity(candidates.len());
        let mut pid_to_proc = HashMap::new();
        for (z_order, cand) in candidates.into_iter().enumerate() {
            let Some(raw) = parse_candidate_hwnd(&cand.id) else {
                continue;
            };
            let hwnd = raw as HWND;
            let mut pid: u32 = 0;
            // SAFETY: Read-only Win32 metadata lookup for HWND just returned by `win32/focus.rs`.
            let (visible, minimized, owner_hwnd) = unsafe {
                if IsWindow(hwnd) == 0 {
                    continue;
                }
                GetWindowThreadProcessId(hwnd, &mut pid);
                let owner = GetWindow(hwnd, GW_OWNER);
                (
                    IsWindowVisible(hwnd) != 0,
                    IsIconic(hwnd) != 0,
                    (!owner.is_null()).then_some(owner as usize),
                )
            };
            if pid == 0 {
                continue;
            }
            let bounds = read_window_bounds(hwnd);
            if !minimized && (bounds.width == 0 || bounds.height == 0) {
                continue;
            }
            let elevated_uipi = divekit_desktop::desktop::win32::uipi::check_target_integrity(
                hwnd as isize,
                "skydive_focus_enum",
            )
            .is_err();
            let process_name = cand.app.unwrap_or_default();
            if !process_name.is_empty() {
                pid_to_proc
                    .entry(pid)
                    .or_insert_with(|| process_name.clone());
            }
            let title = sanitize_prompt_label(&cand.title, 120);
            let is_popup_or_dialog = owner_hwnd.is_some()
                || cand
                    .class
                    .as_deref()
                    .is_some_and(|c| c == "#32770" || c.contains("Dialog") || c.contains("Popup"));
            existing.insert(raw);
            out.push(WindowDescriptor {
                hwnd: raw,
                pid,
                owner_hwnd,
                process_name,
                title,
                window_class: cand.class,
                bounds,
                visible,
                minimized,
                cloaked: false,
                elevated_uipi,
                is_popup_or_dialog,
                z_order,
            });
        }

        let popups = collect_untitled_owned_popups(&existing, &pid_to_proc, out.len());
        out.extend(popups);
        out
    }

    /// Reuses `divekit_desktop::desktop::Win32Desktop::focus_window_by_id` (`src/desktop/win32/focus.rs:126-163`),
    /// which restores minimized windows, calls `SetForegroundWindow`, polls `GetForegroundWindow() == hwnd`,
    /// and returns `Ok(true)` ONLY when the target genuinely owns foreground focus (`B3-S2`).
    pub(super) async fn activate_win32_window_async(hwnd: usize) -> Result<bool, String> {
        if hwnd == 0 {
            return Ok(false);
        }
        let desktop = shared_win32_desktop()?;
        let id = format!("{hwnd:#x}");
        DesktopBackend::focus_window_by_id(desktop.as_ref(), &id)
            .await
            .map_err(|err| format!("Win32 focus_window_by_id failed: {err}"))
    }

    /// Verifies that the actual pointer hit target at physical `(x, y)` belongs to
    /// `target_hwnd` (`WindowFromPoint` + `GetAncestor(..., GA_ROOT)`), entering
    /// `divekit_desktop::desktop::win32::PhysicalPixels` (Per-Monitor-V2 DPI context) so
    /// physical pixel hit-testing is exact even inside default/headless DPI-unaware
    /// processes (`B3-F1`).
    pub(super) fn verify_pointer_hits_hwnd(target_hwnd: usize, x: i32, y: i32) -> Result<(), String> {
        if target_hwnd == 0 {
            return Err("focus_target_not_bound: no bound window HWND.".to_owned());
        }
        let _dpi = divekit_desktop::desktop::win32::PhysicalPixels::enter()
            .map_err(|err| format!("focus_dpi_context_unavailable: {err}"))?;
        let expected = target_hwnd as HWND;
        // SAFETY: Read-only Win32 hit-test and state checks.
        unsafe {
            if IsWindow(expected) == 0 || IsIconic(expected) != 0 || IsWindowVisible(expected) == 0
            {
                return Err(
                    "focus_target_unavailable: bound window is closed, minimized, or hidden."
                        .to_owned(),
                );
            }
            let hit = WindowFromPoint(POINT { x, y });
            if hit.is_null() {
                return Err(format!(
                    "focus_target_occluded: no window at physical point ({x}, {y})."
                ));
            }
            let root = GetAncestor(hit, GA_ROOT);
            let actual = if root.is_null() { hit } else { root };
            if actual != expected {
                return Err(format!(
                    "focus_target_occluded: physical point ({x}, {y}) is covered by another window."
                ));
            }
        }
        Ok(())
    }

    /// Verifies that the current foreground keyboard receiver belongs to `target_hwnd`
    /// (`GetForegroundWindow` + `GA_ROOT`), blocking keyboard input when focus shifted (`B3-F1`).
    pub(super) fn verify_keyboard_foreground_hwnd(target_hwnd: usize) -> Result<(), String> {
        if target_hwnd == 0 {
            return Err("focus_target_not_bound: no bound window HWND.".to_owned());
        }
        let expected = target_hwnd as HWND;
        // SAFETY: Read-only Win32 foreground window verification.
        unsafe {
            if IsWindow(expected) == 0 || IsIconic(expected) != 0 || IsWindowVisible(expected) == 0
            {
                return Err(
                    "focus_target_unavailable: bound window is closed, minimized, or hidden."
                        .to_owned(),
                );
            }
            let fg = GetForegroundWindow();
            if fg.is_null() {
                return Err(
                    "focus_target_not_foreground: no foreground window owns keyboard focus."
                        .to_owned(),
                );
            }
            let root = GetAncestor(fg, GA_ROOT);
            let actual = if root.is_null() { fg } else { root };
            if actual != expected {
                return Err(
                    "focus_target_not_foreground: another window currently holds keyboard focus."
                        .to_owned(),
                );
            }
        }
        Ok(())
    }

    struct OneShotWgcExtension {
        min_interval: Duration,
        include_cursor: bool,
    }

    impl divekit_desktop::desktop::win32::capture::WindowCaptureExtensions for OneShotWgcExtension {
        fn capture_dxgi_fullscreen(
            &self,
            _hwnd: isize,
            _window_rect: Rect,
        ) -> Result<
            Option<divekit_desktop::desktop::win32::capture::RawBgraFrame>,
            divekit_desktop::desktop::win32::capture::CaptureError,
        > {
            Ok(None)
        }

        fn capture_wgc(
            &self,
            hwnd: isize,
        ) -> Result<
            divekit_desktop::desktop::win32::capture::RawBgraFrame,
            divekit_desktop::desktop::win32::capture::CaptureError,
        > {
            let mut session = WgcSession::start_window(hwnd, self.min_interval, self.include_cursor)
                .map_err(divekit_desktop::desktop::win32::capture::CaptureError::Backend)?;
            let mut bgra = Vec::new();
            match session
                .poll(&mut bgra)
                .map_err(divekit_desktop::desktop::win32::capture::CaptureError::Backend)?
            {
                DxgiPoll::NewFrame { width, height } => {
                    let bounds = read_window_bounds(hwnd as HWND);
                    Ok(divekit_desktop::desktop::win32::capture::RawBgraFrame {
                        bgra,
                        width,
                        height,
                        geometry: divekit_desktop::desktop::win32::capture::FrameGeometry {
                            left: bounds.x,
                            top: bounds.y,
                            width: bounds.width as i32,
                            height: bounds.height as i32,
                        },
                    })
                }
                DxgiPoll::Unchanged => Err(divekit_desktop::desktop::win32::capture::CaptureError::Backend(
                    "WGC window poll returned unchanged on initial frame".to_owned(),
                )),
            }
        }
    }

    /// Persistent single-window WGC capture pipeline with constant-resolution
    /// letterboxing and strict fail-closed pause (never falls back to full desktop).
    pub(super) struct WgcWindowCapturePipeline {
        min_interval: Duration,
        include_cursor: bool,
        active_hwnd: Option<isize>,
        wgc: Option<WgcSession>,
        src_bgra: Vec<u8>,
        last_src_dims: (u32, u32),
        last_hash: Option<u64>,
    }

    impl WgcWindowCapturePipeline {
        pub(super) fn new(min_interval: Duration) -> Self {
            Self {
                min_interval,
                include_cursor: true,
                active_hwnd: None,
                wgc: None,
                src_bgra: Vec::new(),
                last_src_dims: (0, 0),
                last_hash: None,
            }
        }

        /// Enables or disables cursor capture for the window WGC session.
        pub(super) fn set_include_cursor(&mut self, include_cursor: bool) {
            if self.include_cursor != include_cursor {
                self.include_cursor = include_cursor;
                self.wgc = None;
                self.last_hash = None;
            }
        }

        #[cfg(test)]
        pub(super) fn include_cursor(&self) -> bool {
            self.include_cursor
        }

        pub(super) fn reset(&mut self) {
            self.active_hwnd = None;
            self.wgc = None;
            self.src_bgra.clear();
            self.last_src_dims = (0, 0);
            self.last_hash = None;
        }

        /// Captures ONLY `target.hwnd` into a constant-resolution `(target_width, target_height)`
        /// letterboxed I420 frame. Never falls back to full-desktop capture!
        pub(super) fn capture_window_frame(
            &mut self,
            target: &WindowDescriptor,
            observation_id: u64,
            target_width: u32,
            target_height: u32,
            allow_repeat: bool,
        ) -> Result<CapturedVideoFrame, String> {
            let hwnd = target.hwnd as isize;
            let handle = target.hwnd as HWND;
            // SAFETY: Live Win32 validity & minimized checks before any pixel read.
            unsafe {
                if hwnd == 0 || IsWindow(handle) == 0 {
                    self.reset();
                    return Ok(CapturedVideoFrame::paused(FocusPauseReason::WindowClosed));
                }
                if IsIconic(handle) != 0 {
                    self.reset();
                    return Ok(CapturedVideoFrame::paused(FocusPauseReason::WindowMinimized));
                }
            }
            if divekit_desktop::desktop::win32::uipi::check_target_integrity(
                hwnd,
                "skydive_window_capture",
            )
            .is_err()
            {
                self.reset();
                return Ok(CapturedVideoFrame::paused(FocusPauseReason::PermissionLost));
            }

            let cap_started = Instant::now();
            if self.active_hwnd != Some(hwnd) {
                self.wgc = None;
                self.active_hwnd = Some(hwnd);
                self.last_hash = None;
            }

            let mut backend_name = "wgc_window";
            let mut got_new_pixels = false;
            if self.wgc.is_none() {
                match WgcSession::start_window(hwnd, self.min_interval, self.include_cursor) {
                    Ok(session) => self.wgc = Some(session),
                    Err(err) => tracing::debug!(%err, hwnd, "Window WGC start failed; using Win32 window capture"),
                }
            }
            if let Some(wgc) = self.wgc.as_mut() {
                match wgc.poll(&mut self.src_bgra) {
                    Ok(DxgiPoll::NewFrame { width, height }) => {
                        self.last_src_dims = (width, height);
                        got_new_pixels = true;
                    }
                    Ok(DxgiPoll::Unchanged) if self.last_src_dims.0 > 0 && self.last_src_dims.1 > 0 => {
                        if allow_repeat && self.last_hash.is_some() {
                            let layout = LetterboxLayout::compute(
                                self.last_src_dims.0,
                                self.last_src_dims.1,
                                target_width,
                                target_height,
                            );
                            return Ok(CapturedVideoFrame::repeat(
                                target.bounds,
                                layout.canvas_width,
                                layout.canvas_height,
                            )
                            .with_content_rect(layout.content_rect));
                        }
                        got_new_pixels = true;
                    }
                    Ok(DxgiPoll::Unchanged) | Err(_) => {
                        self.wgc = None;
                    }
                }
            }

            // Secondary strictly single-window fallback via in-repo `divekit_desktop::desktop::win32::capture`.
            // B3-F2: ONLY accept `CaptureSource::Window` (pixels from the target window's own
            // surface). NEVER accept `CaptureSource::Screen` desktop-composite BitBlt pixels
            // which could leak an occluding window!
            if !got_new_pixels {
                backend_name = "win32_window";
                let ext = OneShotWgcExtension {
                    min_interval: self.min_interval,
                    include_cursor: self.include_cursor,
                };
                match divekit_desktop::desktop::win32::capture::capture_window_with_extensions(hwnd, &ext) {
                    Ok(captured) => {
                        if captured.source != divekit_desktop::desktop::win32::capture::CaptureSource::Window {
                            self.reset();
                            return Ok(CapturedVideoFrame::paused(
                                FocusPauseReason::WindowHiddenOrCloaked,
                            ));
                        }
                        let (cw, ch) = captured.image.dimensions();
                        let raw_rgba = captured.image.as_raw();
                        let mut bgra = vec![0u8; raw_rgba.len()];
                        for (dst, src) in bgra.chunks_exact_mut(4).zip(raw_rgba.chunks_exact(4)) {
                            dst[0] = src[2];
                            dst[1] = src[1];
                            dst[2] = src[0];
                            dst[3] = 255;
                        }
                        self.src_bgra = bgra;
                        self.last_src_dims = (cw, ch);
                    }
                    Err(divekit_desktop::desktop::win32::capture::CaptureError::InvalidWindow { .. }) => {
                        self.reset();
                        return Ok(CapturedVideoFrame::paused(FocusPauseReason::WindowClosed));
                    }
                    Err(divekit_desktop::desktop::win32::capture::CaptureError::MinimizedWindow { .. }) => {
                        self.reset();
                        return Ok(CapturedVideoFrame::paused(FocusPauseReason::WindowMinimized));
                    }
                    Err(err) => {
                        self.reset();
                        tracing::debug!(%err, hwnd, "Single-window capture unavailable; pausing with 0 frames");
                        return Ok(CapturedVideoFrame::paused(
                            FocusPauseReason::WindowHiddenOrCloaked,
                        ));
                    }
                }
            }

            let capture_ms = u64::try_from(cap_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let (src_w, src_h) = self.last_src_dims;
            if src_w == 0 || src_h == 0 || self.src_bgra.is_empty() {
                return Ok(CapturedVideoFrame::paused(FocusPauseReason::WindowHiddenOrCloaked));
            }

            let resize_started = Instant::now();
            let (canvas_bgra, layout) = LetterboxLayout::render_bgra(
                &self.src_bgra,
                src_w,
                src_h,
                target_width,
                target_height,
            )?;
            let resize_ms = u64::try_from(resize_started.elapsed().as_millis()).unwrap_or(u64::MAX);

            let hash = xxh3_64(&canvas_bgra);
            if allow_repeat && self.last_hash == Some(hash) {
                return Ok(CapturedVideoFrame::repeat(
                    target.bounds,
                    layout.canvas_width,
                    layout.canvas_height,
                )
                .with_content_rect(layout.content_rect));
            }
            self.last_hash = Some(hash);

            let convert_started = Instant::now();
            let i420 = bgra_to_i420_bytes(&canvas_bgra, layout.canvas_width, layout.canvas_height)?;
            let convert_ms = u64::try_from(convert_started.elapsed().as_millis()).unwrap_or(u64::MAX);

            let mut frame = CapturedVideoFrame::i420(
                u32::try_from(observation_id).unwrap_or(0),
                target.bounds,
                layout.canvas_width,
                layout.canvas_height,
                i420,
            )
            .with_content_rect(layout.content_rect)
            .with_timings(FrameCaptureTimings {
                backend: backend_name.to_owned(),
                capture_ms,
                resize_ms,
                convert_ms,
            });
            frame.observation_id = observation_id;
            Ok(frame)
        }
    }
}

/// Real Windows live window focus controller backing `window_query`, `focus_app`,
/// `bind_target_window`, strict owner-chain popup auto-follow, pre-input occlusion/foreground
/// verification (`B3-F1`), and fail-closed pause on loss.
#[cfg(windows)]
pub struct Win32WindowFocusHost {
    tracker: Mutex<FocusTracker>,
}

#[cfg(windows)]
impl Win32WindowFocusHost {
    #[must_use]
    pub fn new(initial_scope: FocusScope) -> Self {
        Self {
            tracker: Mutex::new(FocusTracker::new(initial_scope)),
        }
    }

    #[must_use]
    pub fn with_allowed_policy(self, policy: AllowedWindowPolicy) -> Self {
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_allowed_policy(policy);
        self
    }

    pub fn set_allowed_policy(&self, policy: AllowedWindowPolicy) {
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_allowed_policy(policy);
    }

    #[must_use]
    pub fn scope(&self) -> FocusScope {
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scope()
            .clone()
    }

    /// Evaluates the current focus scope against live Win32 windows discovered
    /// via `Win32Desktop::list_windows` (`src/desktop/win32/focus.rs`).
    #[must_use]
    pub fn resolve_live_target(&self) -> FocusResolution {
        let live = win_impl::list_win32_windows_sync();
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tracker.evaluate(&live)
    }

    /// Async live evaluation reusing `Win32Desktop::list_windows` without blocking.
    pub async fn resolve_live_target_async(&self) -> FocusResolution {
        let live = win_impl::list_win32_windows_async()
            .await
            .unwrap_or_default();
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tracker.evaluate(&live)
    }

    /// Directly binds a specific live HWND (honoring any configured allowlist)
    /// and returns its opaque UUID [`WindowFocusToken`] carrying an in-process handle.
    pub fn bind_live_hwnd(&self, hwnd: usize) -> Result<WindowFocusToken, String> {
        let live = win_impl::list_win32_windows_sync();
        let desc = live
            .iter()
            .find(|w| w.hwnd == hwnd)
            .ok_or_else(|| "Target window is not visible in live Win32 enumeration.".to_owned())?;
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !tracker.is_window_allowed(desc, &live) {
            return Err("Target window is excluded by allowed window policy.".to_owned());
        }
        Ok(tracker.bind_window(desc))
    }

    /// Binds one live Win32 window matching an identifier produced by the desktop
    /// focus target list (`hwnd:<N>`, `pid:<P>:<title>`, exact title, or process name).
    pub fn bind_live_window_by_identifier(&self, identifier: &str) -> Result<WindowFocusToken, String> {
        let needle = identifier.trim();
        if needle.is_empty() {
            return Err("Target window identifier is empty.".to_owned());
        }
        let live = win_impl::list_win32_windows_sync();
        let matched = live
            .iter()
            .find(|w| {
                format!("hwnd:{}", w.hwnd).eq_ignore_ascii_case(needle)
                    || format!("{}:{}", w.pid, w.process_name).eq_ignore_ascii_case(needle)
                    || w.title.eq_ignore_ascii_case(needle)
            })
            .or_else(|| {
                live.iter().find(|w| {
                    w.process_name.eq_ignore_ascii_case(needle)
                        || (!w.title.is_empty()
                            && w.title
                                .to_ascii_lowercase()
                                .contains(&needle.to_ascii_lowercase()))
                })
            })
            .ok_or_else(|| format!("Target window '{needle}' is not visible in live Win32 enumeration."))?;
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !tracker.is_window_allowed(matched, &live) {
            return Err("Target window is excluded by allowed window policy.".to_owned());
        }
        Ok(tracker.bind_window(matched))
    }

    pub fn set_desktop_scope(&self) {
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_desktop_scope();
    }

    /// Verifies that a pointer action at physical `(desktop_x, desktop_y)` still
    /// hits the currently bound focus window (`B3-F1`). No-op in `Desktop` scope.
    pub fn verify_pointer_target_at(&self, desktop_x: i32, desktop_y: i32) -> Result<(), String> {
        let (is_focused, active_hwnd) = {
            let tracker = self
                .tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                tracker.scope().is_focused(),
                tracker.active_target_handle().map(|(h, _)| h),
            )
        };
        if !is_focused {
            return Ok(());
        }
        let Some(hwnd) = active_hwnd else {
            return Err("focus_target_paused: focused target is currently paused or unbound.".to_owned());
        };
        win_impl::verify_pointer_hits_hwnd(hwnd, desktop_x, desktop_y)
    }

    /// Verifies that keyboard input will still go to the currently bound focus
    /// window (`GetForegroundWindow` + `GA_ROOT`; `B3-F1`). No-op in `Desktop` scope.
    pub fn verify_keyboard_foreground(&self) -> Result<(), String> {
        let (is_focused, active_hwnd) = {
            let tracker = self
                .tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                tracker.scope().is_focused(),
                tracker.active_target_handle().map(|(h, _)| h),
            )
        };
        if !is_focused {
            return Ok(());
        }
        let Some(hwnd) = active_hwnd else {
            return Err("focus_target_paused: focused target is currently paused or unbound.".to_owned());
        };
        win_impl::verify_keyboard_foreground_hwnd(hwnd)
    }

    /// Captures one single-window letterboxed I420 frame for the currently focused
    /// target window without touching E1 (returns `CapturedVideoFrame::paused` if
    /// the window is closed, minimized, occluded screen-fallback, or UIPI-elevated;
    /// never falls back to desktop).
    pub fn capture_current_window_once(
        &self,
        target_width: u32,
        target_height: u32,
    ) -> Result<CapturedVideoFrame, String> {
        match self.resolve_live_target() {
            FocusResolution::Desktop => {
                Err("Focus scope is Desktop; bind a window or app first.".to_owned())
            }
            FocusResolution::Paused { reason, .. } => Ok(CapturedVideoFrame::paused(reason)),
            FocusResolution::Active { target, .. } => {
                let mut pipeline = win_impl::WgcWindowCapturePipeline::new(Duration::from_millis(33));
                pipeline.capture_window_frame(&target, 0, target_width, target_height, false)
            }
        }
    }
}

/// [`ActionGuardSink`] coordinating bound-window pointer/keyboard checks (`B3-F1`,
/// preserving `PhysicalPixels` DPI accuracy) and any inner HUD guard before
/// dispatching desktop input to E1.
///
/// Defaults to lenient occlusion/foreground handling (`strict_occlusion = false`):
/// missing/closed/minimized bound windows are still rejected, while transient
/// occlusion or foreground shifts log a warning and allow normal input through.
/// Use [`Self::strict`] or [`Self::with_strict_occlusion`] to enforce hard
/// occlusion/foreground blocking.
#[cfg(windows)]
pub struct FocusWindowActionGuard {
    host: Arc<Win32WindowFocusHost>,
    inner: Option<Box<dyn ActionGuardSink>>,
    strict_occlusion: bool,
}

#[cfg(windows)]
impl FocusWindowActionGuard {
    #[must_use]
    pub fn new(host: Arc<Win32WindowFocusHost>, inner: Option<Box<dyn ActionGuardSink>>) -> Self {
        Self {
            host,
            inner,
            strict_occlusion: false,
        }
    }

    #[must_use]
    pub fn strict(
        host: Arc<Win32WindowFocusHost>,
        inner: Option<Box<dyn ActionGuardSink>>,
    ) -> Self {
        Self {
            host,
            inner,
            strict_occlusion: true,
        }
    }

    #[must_use]
    pub fn with_strict_occlusion(mut self, strict_occlusion: bool) -> Self {
        self.strict_occlusion = strict_occlusion;
        self
    }
}

#[cfg(windows)]
impl ActionGuardSink for FocusWindowActionGuard {
    fn before_pointer_action(&mut self, desktop_x: i32, desktop_y: i32) -> Result<(), String> {
        self.before_pointer_targets(&[(desktop_x, desktop_y)], &[])
    }

    fn before_pointer_targets(
        &mut self,
        targets: &[(i32, i32)],
        queued: &[(i32, i32)],
    ) -> Result<(), String> {
        for &(desktop_x, desktop_y) in targets {
            if let Err(err) = self.host.verify_pointer_target_at(desktop_x, desktop_y) {
                if self.strict_occlusion || !err.starts_with("focus_target_occluded") {
                    return Err(err);
                }
                tracing::warn!(
                    desktop_x,
                    desktop_y,
                    %err,
                    "Focused target appears occluded; allowing pointer action in non-strict mode"
                );
            }
        }
        if let Some(ref mut inner) = self.inner {
            inner.before_pointer_targets(targets, queued)?;
        }
        Ok(())
    }

    fn before_keyboard_action(&mut self) -> Result<(), String> {
        if let Err(err) = self.host.verify_keyboard_foreground() {
            if self.strict_occlusion || !err.starts_with("focus_target_not_foreground") {
                return Err(err);
            }
            tracing::warn!(
                %err,
                "Focused target is not foreground; allowing keyboard action in non-strict mode"
            );
        }
        if let Some(ref mut inner) = self.inner {
            inner.before_keyboard_action()?;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl FocusController for Win32WindowFocusHost {
    fn query_windows(
        &self,
        app_filter: Option<String>,
        title_filter: Option<String>,
    ) -> SessionFuture<'_, Result<Vec<WindowFocusToken>, String>> {
        Box::pin(async move {
            let live = win_impl::list_win32_windows_async().await?;
            let mut tracker = self
                .tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let app_needle = app_filter.as_deref().map(|s| s.trim().to_ascii_lowercase());
            let title_needle = title_filter.as_deref().map(|s| s.trim().to_ascii_lowercase());
            let mut out = Vec::new();
            for win in &live {
                if !win.visible || win.cloaked {
                    continue;
                }
                if !tracker.is_window_allowed(win, &live) {
                    continue;
                }
                if let Some(ref app) = app_needle
                    && !app.is_empty()
                    && !win.process_name.to_ascii_lowercase().contains(app)
                {
                    continue;
                }
                if let Some(ref title) = title_needle
                    && !title.is_empty()
                    && !win.title.to_ascii_lowercase().contains(title)
                {
                    continue;
                }
                out.push(tracker.registry_mut().token_for(win));
            }
            Ok(out)
        })
    }

    fn focus_app(
        &self,
        app_query: String,
        bind_scope: bool,
    ) -> SessionFuture<'_, Result<FocusBindReceipt, String>> {
        Box::pin(async move {
            let live = win_impl::list_win32_windows_async().await?;
            let query_looks_like_exe = app_query.trim().to_ascii_lowercase().ends_with(".exe");
            let best = {
                let tracker = self
                    .tracker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let allowed_candidates: Vec<&WindowDescriptor> = live
                    .iter()
                    .filter(|w| {
                        !w.cloaked && !w.elevated_uipi && tracker.is_window_allowed(w, &live)
                    })
                    .collect();

                // Prefer exact executable identity match first (`B3-F2`).
                // When the query ends in `.exe` or `bind_scope` is requested, require
                // real process identity match so a browser tab mentioning `notepad.exe`
                // can never hijack `notepad.exe`.
                let exact_proc = allowed_candidates
                    .iter()
                    .copied()
                    .filter(|w| matches_app_identity(&app_query, &w.process_name))
                    .min_by_key(|w| w.z_order)
                    .cloned();
                if let Some(win) = exact_proc {
                    win
                } else if query_looks_like_exe {
                    return Err(format!(
                        "No authorized window matched executable identity {app_query:?}."
                    ));
                } else {
                    allowed_candidates
                        .into_iter()
                        .filter_map(|w| {
                            let score = match_app_score(
                                &app_query,
                                &w.process_name,
                                &w.title,
                                w.window_class.as_deref(),
                            );
                            (score > 0).then_some((score, w))
                        })
                        .max_by(|(sa, wa), (sb, wb)| {
                            sa.cmp(sb).then_with(|| wb.z_order.cmp(&wa.z_order))
                        })
                        .map(|(_, w)| w.clone())
                        .ok_or_else(|| {
                            format!("No accessible authorized window matched app query {app_query:?}.")
                        })?
                }
            };

            let hwnd = best.hwnd;
            let activated = win_impl::activate_win32_window_async(hwnd).await?;

            let mut tracker = self
                .tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let token = if bind_scope {
                tracker.bind_app(best.process_name.clone());
                tracker.registry_mut().token_for(&best)
            } else {
                tracker.registry_mut().token_for(&best)
            };
            Ok(FocusBindReceipt {
                scope: if bind_scope { "app" } else { "desktop" }.to_owned(),
                token,
                activated,
                released_inputs_count: 0,
                observation_id: 0,
            })
        })
    }

    fn bind_target_window(
        &self,
        session_token: String,
    ) -> SessionFuture<'_, Result<FocusBindReceipt, String>> {
        Box::pin(async move {
            let live = win_impl::list_win32_windows_async().await?;
            let target = {
                let tracker = self
                    .tracker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (hwnd, pid) = tracker
                    .registry()
                    .resolve_handle(&session_token)
                    .ok_or_else(|| {
                        format!(
                            "Unknown or expired window session_token {session_token:?}; call window_query first."
                        )
                    })?;
                let found = live
                    .iter()
                    .find(|w| w.hwnd == hwnd && w.pid == pid)
                    .cloned()
                    .ok_or_else(|| "Target window is no longer present.".to_owned())?;
                if !tracker.is_window_allowed(&found, &live) {
                    return Err("Target window is excluded by allowed window policy.".to_owned());
                }
                found
            };
            if target.elevated_uipi {
                return Err("Target window is UIPI-elevated and cannot be bound.".to_owned());
            }
            let hwnd = target.hwnd;
            let activated = win_impl::activate_win32_window_async(hwnd).await?;
            let token = {
                let mut tracker = self
                    .tracker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                tracker.bind_window(&target)
            };
            Ok(FocusBindReceipt {
                scope: "window".to_owned(),
                token,
                activated,
                released_inputs_count: 0,
                observation_id: 0,
            })
        })
    }
}

const DEFAULT_MONITOR_REFRESH_TTL: Duration = Duration::from_millis(500);

struct DisplayRuntimeState {
    policy: DisplayPolicy,
    monitors: Vec<MonitorInfo>,
    monitors_refreshed_at: Option<Instant>,
    monitor_refresh_ttl: Duration,
    active_monitor_id: Option<String>,
    active_bounds: Rect,
    max_patch_budget: Option<u64>,
    include_cursor: bool,
    #[cfg(windows)]
    last_window_key: Option<(usize, Rect)>,
}

/// Hybrid Form B `FrameSource` + `DisplayController`:
/// - Supports `desktop` (`primary_only`, `main_with_strip` within configured max
///   dimensions and patch budget, and `follow_pointer` via atomic transitions)
///   and Windows single-app / single-window WGC focus mode (constant-resolution
///   letterbox, same-source E1 `source_bounds`, owner-chain popup follow, and
///   fail-closed pause with zero full-desktop or screen-composite fallback).
pub struct HybridSkydiveFrameSource {
    e1: E1Client,
    input_enabled: bool,
    display_state: Arc<Mutex<DisplayRuntimeState>>,
    min_frame_interval: Duration,
    #[cfg(windows)]
    native: Arc<Mutex<win_impl::NativePipeline>>,
    #[cfg(windows)]
    strip_pipelines: Arc<Mutex<HashMap<String, win_impl::NativePipeline>>>,
    #[cfg(windows)]
    focus_host: Option<Arc<Win32WindowFocusHost>>,
    #[cfg(windows)]
    window_pipeline: Arc<Mutex<win_impl::WgcWindowCapturePipeline>>,
}

impl HybridSkydiveFrameSource {
    /// Creates a hybrid frame source bound to E1's authoritative display `bounds`.
    #[must_use]
    pub fn new(
        e1: E1Client,
        monitor_id: Option<String>,
        initial_bounds: Rect,
        min_frame_interval: Duration,
    ) -> Self {
        Self {
            e1,
            input_enabled: true,
            display_state: Arc::new(Mutex::new(DisplayRuntimeState {
                policy: DisplayPolicy::default(),
                monitors: Vec::new(),
                monitors_refreshed_at: None,
                monitor_refresh_ttl: DEFAULT_MONITOR_REFRESH_TTL,
                active_monitor_id: monitor_id.clone(),
                active_bounds: initial_bounds,
                max_patch_budget: Some(DEFAULT_VIDEO_PATCH_BUDGET),
                include_cursor: true,
                #[cfg(windows)]
                last_window_key: None,
            })),
            min_frame_interval,
            #[cfg(windows)]
            native: Arc::new(Mutex::new(win_impl::NativePipeline::new(
                initial_bounds,
                monitor_id,
                min_frame_interval,
            ))),
            #[cfg(windows)]
            strip_pipelines: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(windows)]
            focus_host: None,
            #[cfg(windows)]
            window_pipeline: Arc::new(Mutex::new(win_impl::WgcWindowCapturePipeline::new(
                min_frame_interval,
            ))),
        }
    }

    /// Creates a policy-aware multi-display hybrid frame source.
    #[must_use]
    pub fn with_display_policy(
        e1: E1Client,
        policy: DisplayPolicy,
        monitors: Vec<MonitorInfo>,
        active_monitor_id: String,
        initial_bounds: Rect,
        min_frame_interval: Duration,
    ) -> Self {
        let active_id = Some(active_monitor_id);
        Self {
            e1,
            input_enabled: true,
            display_state: Arc::new(Mutex::new(DisplayRuntimeState {
                policy,
                monitors_refreshed_at: (!monitors.is_empty()).then(Instant::now),
                monitor_refresh_ttl: DEFAULT_MONITOR_REFRESH_TTL,
                monitors,
                active_monitor_id: active_id.clone(),
                active_bounds: initial_bounds,
                max_patch_budget: Some(DEFAULT_VIDEO_PATCH_BUDGET),
                include_cursor: true,
                #[cfg(windows)]
                last_window_key: None,
            })),
            min_frame_interval,
            #[cfg(windows)]
            native: Arc::new(Mutex::new(win_impl::NativePipeline::new(
                initial_bounds,
                active_id,
                min_frame_interval,
            ))),
            #[cfg(windows)]
            strip_pipelines: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(windows)]
            focus_host: None,
            #[cfg(windows)]
            window_pipeline: Arc::new(Mutex::new(win_impl::WgcWindowCapturePipeline::new(
                min_frame_interval,
            ))),
        }
    }

    /// Only a writer needs an actionable observation ID for each new baseline.
    pub(crate) fn with_input_enabled(mut self, enabled: bool) -> Self {
        self.input_enabled = enabled;
        self
    }

    /// Configures the video patch budget enforced by `MultiDisplayComposer` (`B3-F9`).
    #[must_use]
    pub fn with_max_patch_budget(self, budget: Option<u64>) -> Self {
        if let Ok(mut guard) = self.display_state.lock() {
            guard.max_patch_budget = budget;
        }
        self
    }

    /// Configures how long passive capture may reuse a verified E1 `ListMonitors` snapshot
    /// on live OS displays (where `verify_live_monitor` already checks OS monitor presence
    /// per tick with zero IPC). `Duration::ZERO` refreshes every tick.
    #[must_use]
    pub fn with_monitor_refresh_ttl(self, ttl: Duration) -> Self {
        if let Ok(mut guard) = self.display_state.lock() {
            guard.monitor_refresh_ttl = ttl;
        }
        self
    }

    /// Enables or disables cursor capture/compositing for native video frames
    /// (default `true`).
    #[must_use]
    pub fn with_include_cursor(self, include_cursor: bool) -> Self {
        self.set_include_cursor(include_cursor);
        self
    }

    /// Updates whether native capture includes the pointer cursor (default `true`).
    pub fn set_include_cursor(&self, include_cursor: bool) {
        {
            let mut guard = self
                .display_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.include_cursor = include_cursor;
        }
        #[cfg(windows)]
        {
            if let Ok(mut pipeline) = self.native.lock() {
                pipeline.set_include_cursor(include_cursor);
            }
            if let Ok(mut pipelines) = self.strip_pipelines.lock() {
                for pipeline in pipelines.values_mut() {
                    pipeline.set_include_cursor(include_cursor);
                }
            }
            if let Ok(mut window_pipeline) = self.window_pipeline.lock() {
                window_pipeline.set_include_cursor(include_cursor);
            }
        }
    }

    /// Returns whether native capture currently includes the cursor.
    #[must_use]
    pub fn include_cursor(&self) -> bool {
        self.display_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .include_cursor
    }

    /// Attaches a real Windows single-app / single-window focus host.
    #[cfg(windows)]
    #[must_use]
    pub fn with_win32_focus(mut self, host: Arc<Win32WindowFocusHost>) -> Self {
        self.focus_host = Some(host);
        self
    }

    /// Updates monitor topology after a live `ListMonitors` / `Observe`.
    /// B3-F8: Never retains stale cached monitors when topology becomes empty;
    /// prunes cached strip pipelines for unplugged or unauthorized displays.
    pub fn update_monitors(&self, monitors: Vec<MonitorInfo>) {
        let authorized_ids: HashSet<String> = {
            let mut guard = self
                .display_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.monitors_refreshed_at = if monitors.is_empty() {
                None
            } else {
                Some(Instant::now())
            };
            guard.monitors = monitors;
            resolve_authorized_displays(&guard.monitors, &guard.policy)
                .into_iter()
                .map(|m| m.id)
                .collect()
        };
        #[cfg(windows)]
        if let Ok(mut pipelines) = self.strip_pipelines.lock() {
            pipelines.retain(|id, _| authorized_ids.contains(id));
        }
        let _ = authorized_ids;
    }

    fn invalidate_monitor_cache(&self) {
        if let Ok(mut guard) = self.display_state.lock() {
            guard.monitors_refreshed_at = None;
        }
    }

    fn can_reuse_cached_monitors(&self) -> bool {
        let guard = self
            .display_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.monitor_refresh_ttl.is_zero() || guard.monitors.is_empty() {
            return false;
        }
        let Some(refreshed_at) = guard.monitors_refreshed_at else {
            return false;
        };
        if refreshed_at.elapsed() >= guard.monitor_refresh_ttl {
            return false;
        }
        // On Windows, real OS displays (`\\.\DISPLAY*`) are verified on every tick via
        // local Win32 `verify_live_monitor()` (zero IPC), so E1 `ListMonitors` can be
        // safely throttled by TTL without delaying hot-unplug detection. Synthetic/fake
        // displays (such as B3-F8 unplug tests) continue querying E1 directly.
        #[cfg(windows)]
        {
            let Some(active_id) = guard.active_monitor_id.as_deref() else {
                return false;
            };
            if !active_id.starts_with(r"\\.\") {
                return false;
            }
            if guard.policy.strategy == DisplayStrategy::MainWithStrip {
                let authorized = resolve_authorized_displays(&guard.monitors, &guard.policy);
                return !authorized.is_empty()
                    && authorized.iter().all(|m| m.id.starts_with(r"\\.\"));
            }
            true
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn snapshot_display_target(
        &self,
    ) -> (DisplayPolicy, Vec<MonitorInfo>, Option<String>, Rect, Option<u64>) {
        let guard = self
            .display_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            guard.policy.clone(),
            guard.monitors.clone(),
            guard.active_monitor_id.clone(),
            guard.active_bounds,
            guard.max_patch_budget,
        )
    }

    /// Checks whether `FollowPointer` wants to transition to a different authorized
    /// display WITHOUT mutating state in place (returned to `session.rs` so the
    /// switch runs atomically with input release + baseline rotation; `B3-F3`).
    fn detect_follow_pointer_switch(
        &self,
        policy: &DisplayPolicy,
        monitors: &[MonitorInfo],
        active_id: Option<&str>,
    ) -> Option<String> {
        if policy.strategy != DisplayStrategy::FollowPointer || monitors.is_empty() {
            return None;
        }
        #[cfg(windows)]
        let pointer_pt = win_impl::query_cursor_point();
        #[cfg(not(windows))]
        let pointer_pt: Option<(i32, i32)> = None;

        let desired = resolve_active_display(monitors, pointer_pt, policy).ok()?;
        if active_id != Some(desired.id.as_str()) {
            Some(desired.id)
        } else {
            None
        }
    }

    /// Chooses the E1 `monitor_id` whose observation bounds contain `window_bounds`
    /// while respecting display authorization (`B3-F1`).
    fn choose_window_observe_monitor(
        &self,
        window_bounds: Rect,
    ) -> Result<Option<String>, FocusPauseReason> {
        let (policy, monitors, active_id, _, _) = self.snapshot_display_target();
        if monitors.is_empty() {
            return Ok(active_id);
        }
        let authorized = resolve_authorized_displays(&monitors, &policy);
        if authorized.is_empty() {
            return Err(FocusPauseReason::DisplayDisconnected);
        }
        // 1. Prefer a single authorized monitor fully containing the window.
        if let Some(mon) = authorized.iter().find(|m| m.bounds.contains_rect(window_bounds)) {
            return Ok(Some(mon.id.clone()));
        }
        // 2. If the window spans multiple monitors and ALL intersecting monitors are
        //    authorized (or no allowlist restriction), request virtual-desktop observation
        //    (`monitor_id: None`) ONLY to mint the full multi-screen `source_bounds` +
        //    `observation_id` (64x64 pixels are immediately discarded!).
        let intersects = |a: Rect, b: Rect| -> bool {
            let a_r = i64::from(a.x) + i64::from(a.width);
            let a_b = i64::from(a.y) + i64::from(a.height);
            let b_r = i64::from(b.x) + i64::from(b.width);
            let b_b = i64::from(b.y) + i64::from(b.height);
            i64::from(a.x) < b_r && a_r > i64::from(b.x) && i64::from(a.y) < b_b && a_b > i64::from(b.y)
        };
        let intersecting_all: Vec<&MonitorInfo> = monitors
            .iter()
            .filter(|m| intersects(m.bounds, window_bounds))
            .collect();
        if intersecting_all.len() > 1 {
            let all_allowed = intersecting_all
                .iter()
                .all(|m| authorized.iter().any(|a| a.id == m.id));
            if all_allowed {
                return Ok(None);
            }
        }
        // 3. Fallback to the authorized monitor containing the window center or first intersecting.
        let cx = window_bounds.x.saturating_add((window_bounds.width / 2) as i32);
        let cy = window_bounds.y.saturating_add((window_bounds.height / 2) as i32);
        if let Some(mon) = display_containing_point(&authorized, cx, cy) {
            return Ok(Some(mon.id.clone()));
        }
        if let Some(mon) = authorized.iter().find(|m| intersects(m.bounds, window_bounds)) {
            return Ok(Some(mon.id.clone()));
        }
        if let Some(ref cur) = active_id
            && authorized.iter().any(|m| &m.id == cur)
        {
            return Ok(Some(cur.clone()));
        }
        Ok(Some(authorized[0].id.clone()))
    }

    fn apply_monitor_switch(&self, target_id: &str) -> Result<MonitorInfo, String> {
        let mut guard = self
            .display_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let authorized = resolve_authorized_displays(&guard.monitors, &guard.policy);
        if authorized.is_empty() {
            return Err("display_not_authorized: no authorized displays available.".to_owned());
        }
        let target = authorized
            .into_iter()
            .find(|m| m.id == target_id)
            .ok_or_else(|| {
                if guard.monitors.iter().any(|m| m.id == target_id) {
                    format!(
                        "display_not_authorized: monitor {target_id:?} is excluded by allowed_monitor_ids."
                    )
                } else {
                    format!("display_not_found: unknown monitor {target_id:?}.")
                }
            })?;
        guard.active_monitor_id = Some(target.id.clone());
        guard.active_bounds = target.bounds;
        #[cfg(windows)]
        if let Ok(mut pipeline) = self.native.lock() {
            pipeline.set_target(target.bounds, Some(target.id.clone()));
        }
        Ok(target)
    }

    async fn refresh_live_monitors_from_e1(&self) -> Result<Vec<MonitorInfo>, String> {
        match self
            .e1
            .inner()
            .request(divekit_contract::CoreIpcRequest::ListMonitors)
            .await
        {
            Ok(divekit_contract::CoreIpcResponse::Monitors(topo)) => {
                self.update_monitors(topo.monitors.clone());
                Ok(topo.monitors)
            }
            Ok(other) => {
                self.update_monitors(Vec::new());
                Err(format!("Unexpected E1 ListMonitors response: {other:?}"))
            }
            Err(err) => {
                self.update_monitors(Vec::new());
                Err(format!("E1 ListMonitors failed: {err}"))
            }
        }
    }

    async fn capture_e1_rgba(
        &self,
        monitor_id: Option<String>,
        max_width: u32,
        max_height: u32,
        authoritative: bool,
    ) -> Result<E1CapturedRgba, String> {
        let req = CaptureRequest {
            monitor_id,
            max_size: Some((max_width, max_height)),
        };
        let obs = self
            .e1
            .observe_video(req, authoritative && self.input_enabled)
            .await
            .map_err(|err| format!("E1 video capture failed: {err}"))?;
        self.update_monitors(obs.monitors.clone());
        let decoded = image::load_from_memory(&obs.image)
            .map_err(|err| format!("Failed decoding E1 observation: {err}"))?
            .to_rgba8();
        let (sw, sh) = decoded.dimensions();
        let (dw, dh) = scaled_even_dimensions(sw, sh, max_width, max_height);
        let image = if (dw, dh) != (sw, sh) {
            divekit_frame::resize_rgba(&decoded, dw, dh, ResizeFilter::FastBilinear)
                .map_err(|err| format!("Failed resizing E1 observation: {err}"))?
        } else {
            decoded
        };
        Ok(E1CapturedRgba {
            observation_id: obs.observation_id,
            bounds: obs.bounds,
            image,
            pointer: obs.pointer,
        })
    }

    /// Captures the active monitor's strip thumbnail through the clean (no-cursor)
    /// `strip_pipelines` slot so it can never duplicate a cursor hotspot already
    /// drawn on the main viewport. Returns `None` when the clean capture fails.
    #[cfg(windows)]
    async fn capture_clean_active_thumbnail(
        &self,
        active_mon: &MonitorInfo,
        max_width: u32,
        max_height: u32,
    ) -> Option<RgbaImage> {
        let (thumb_w, thumb_h) = strip_thumbnail_size(max_width, max_height);
        let mon_clone = active_mon.clone();
        let pipelines = Arc::clone(&self.strip_pipelines);
        let min_interval = self.min_frame_interval;
        tokio::task::spawn_blocking(move || {
            let mut map = pipelines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pipe = map.entry(mon_clone.id.clone()).or_insert_with(|| {
                let mut pipe = win_impl::NativePipeline::new(
                    mon_clone.bounds,
                    Some(mon_clone.id.clone()),
                    min_interval,
                );
                pipe.set_include_cursor(false);
                pipe
            });
            pipe.set_target(mon_clone.bounds, Some(mon_clone.id.clone()));
            pipe.set_include_cursor(false);
            pipe.capture_rgba_scaled(thumb_w, thumb_h)
        })
        .await
        .ok()
        .and_then(Result::ok)
    }

    async fn compose_main_with_strip(
        &self,
        policy: &DisplayPolicy,
        monitors: &[MonitorInfo],
        active_id: &str,
        max_width: u32,
        max_height: u32,
        max_patch_budget: Option<u64>,
        authoritative: bool,
    ) -> Result<CapturedVideoFrame, String> {
        let authorized = resolve_authorized_displays(monitors, policy);
        // B3-F8: NEVER silently jump to `authorized.first()` when `active_id` was unplugged!
        let Some(active_mon) = authorized.iter().find(|m| m.id == active_id).cloned() else {
            return Ok(CapturedVideoFrame::paused(
                FocusPauseReason::DisplayDisconnected,
            ));
        };

        #[cfg(windows)]
        let pointer_display_id = win_impl::query_cursor_point()
            .and_then(|(px, py)| display_containing_point(&authorized, px, py))
            .map(|m| m.id.clone());
        #[cfg(not(windows))]
        let pointer_display_id: Option<String> = None;

        // B3-F9: Compute exact budgeted primary viewport size BEFORE capturing so
        // primary + bottom strip strictly fits `(max_width, max_height)` AND `max_patch_budget`.
        let ((main_target_w, main_target_h), _planned_layout) =
            MultiDisplayComposer::compute_layout_within(
                (max_width, max_height),
                (active_mon.bounds.width.max(2), active_mon.bounds.height.max(2)),
                &authorized,
                &active_mon.id,
                pointer_display_id.as_deref(),
                max_patch_budget,
            );

        let include_cursor = self.include_cursor();
        let (obs_id, primary_bounds, primary_rgba, active_clean_thumbnail) = if authoritative {
            let captured = self
                .capture_e1_rgba(
                    Some(active_mon.id.clone()),
                    main_target_w,
                    main_target_h,
                    true,
                )
                .await?;
            let (obs_id, bounds, primary, clean) =
                split_e1_primary_and_clean(captured, include_cursor);
            (obs_id, bounds, primary, Some(clean))
        } else {
            #[cfg(windows)]
            {
                let native = Arc::clone(&self.native);
                let cap_res = tokio::task::spawn_blocking(move || {
                    let mut guard = native
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.capture_rgba_scaled_with_clean(main_target_w, main_target_h)
                })
                .await
                .map_err(|err| format!("native primary strip capture join failed: {err}"))
                .and_then(|inner| inner);
                match cap_res {
                    Ok((primary, clean_primary)) => {
                        // Active strip thumbnail is ALWAYS a clean no-cursor frame.
                        // DXGI/GDI expose their pre-cursor bottom layer directly; WGC
                        // with cursor baked in falls back to a clean WithoutCursor capture.
                        let active_clean = match clean_primary {
                            Some(clean) => Some(clean),
                            None => match self
                                .capture_clean_active_thumbnail(
                                    &active_mon,
                                    max_width,
                                    max_height,
                                )
                                .await
                            {
                                Some(clean) => Some(clean),
                                None => {
                                    let (thumb_w, thumb_h) =
                                        strip_thumbnail_size(max_width, max_height);
                                    self.capture_e1_rgba(
                                        Some(active_mon.id.clone()),
                                        thumb_w,
                                        thumb_h,
                                        false,
                                    )
                                    .await
                                    .ok()
                                    .map(|captured| captured.image)
                                }
                            },
                        };
                        (0, active_mon.bounds, primary, active_clean)
                    }
                    Err(err)
                        if err.contains("authorized_display_unplugged")
                            && active_mon.id.starts_with(r"\\.\") =>
                    {
                        return Ok(CapturedVideoFrame::paused(
                            FocusPauseReason::DisplayDisconnected,
                        ));
                    }
                    Err(err) if err.contains("authorized_display_geometry_changed") => {
                        return Ok(CapturedVideoFrame::target_transition(None));
                    }
                    Err(_) => match self
                        .capture_e1_rgba(
                            Some(active_mon.id.clone()),
                            main_target_w,
                            main_target_h,
                            false,
                        )
                        .await
                    {
                        Ok(captured) => {
                            let (obs_id, bounds, primary, clean) =
                                split_e1_primary_and_clean(captured, include_cursor);
                            (obs_id, bounds, primary, Some(clean))
                        }
                        Err(_) => {
                            return Ok(CapturedVideoFrame::paused(
                                FocusPauseReason::DisplayDisconnected,
                            ));
                        }
                    },
                }
            }
            #[cfg(not(windows))]
            {
                let captured = self
                    .capture_e1_rgba(
                        Some(active_mon.id.clone()),
                        main_target_w,
                        main_target_h,
                        false,
                    )
                    .await?;
                let (obs_id, bounds, primary, clean) =
                    split_e1_primary_and_clean(captured, include_cursor);
                (obs_id, bounds, primary, Some(clean))
            }
        };

        let (thumb_w, thumb_h) = strip_thumbnail_size(max_width, max_height);
        let mut thumbnails: HashMap<String, RgbaImage> = HashMap::new();

        for mon in &authorized {
            if mon.id == active_mon.id {
                continue;
            }
            #[cfg(windows)]
            let thumb_img = {
                let mon_clone = mon.clone();
                let pipelines = Arc::clone(&self.strip_pipelines);
                let min_interval = self.min_frame_interval;
                let native_thumb = tokio::task::spawn_blocking(move || {
                    let mut map = pipelines
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let pipe = map.entry(mon_clone.id.clone()).or_insert_with(|| {
                        let mut pipe = win_impl::NativePipeline::new(
                            mon_clone.bounds,
                            Some(mon_clone.id.clone()),
                            min_interval,
                        );
                        pipe.set_include_cursor(include_cursor);
                        pipe
                    });
                    pipe.set_target(mon_clone.bounds, Some(mon_clone.id.clone()));
                    pipe.set_include_cursor(include_cursor);
                    pipe.capture_rgba_scaled(thumb_w, thumb_h)
                })
                .await
                .ok()
                .and_then(Result::ok);
                match native_thumb {
                    Some(img) => Some(img),
                    None => match self
                        .capture_e1_rgba(Some(mon.id.clone()), thumb_w, thumb_h, false)
                        .await
                    {
                        Ok(captured) => {
                            let mut img = captured.image;
                            apply_e1_software_cursor_rgba(
                                &mut img,
                                captured.bounds,
                                captured.pointer.as_ref(),
                                include_cursor,
                                None,
                            );
                            Some(img)
                        }
                        Err(_) => None,
                    },
                }
            };
            #[cfg(not(windows))]
            let thumb_img = match self
                .capture_e1_rgba(Some(mon.id.clone()), thumb_w, thumb_h, false)
                .await
            {
                Ok(captured) => {
                    let mut img = captured.image;
                    apply_e1_software_cursor_rgba(
                        &mut img,
                        captured.bounds,
                        captured.pointer.as_ref(),
                        include_cursor,
                        None,
                    );
                    Some(img)
                }
                Err(_) => None,
            };

            if let Some(img) = thumb_img {
                thumbnails.insert(mon.id.clone(), img);
            }
        }

        let (composed_rgba, layout) = compose_main_with_strip_layers(
            &primary_rgba,
            active_clean_thumbnail,
            thumbnails,
            &active_mon,
            &authorized,
            pointer_display_id.as_deref(),
            max_width,
            max_height,
            max_patch_budget,
        )
        .ok_or_else(|| "MultiDisplayComposer failed to compose authorized displays.".to_owned())?;

        let (cw, ch) = composed_rgba.dimensions();
        let content_rect = layout.primary_content_rect();
        if !authoritative {
            let i420 = rgba_to_i420_bytes_pub(composed_rgba.as_raw(), cw, ch)?;
            let mut frame = CapturedVideoFrame::i420(0, primary_bounds, cw, ch, i420)
                .with_source_bounds(primary_bounds)
                .with_content_rect(content_rect)
                .with_strip_layout(layout);
            frame.observation_id = obs_id;
            return Ok(frame);
        }

        let mut rgb24 = Vec::with_capacity((cw as usize) * (ch as usize) * 3);
        for px in composed_rgba.as_raw().chunks_exact(4) {
            rgb24.extend_from_slice(&px[..3]);
        }
        Ok(CapturedVideoFrame::rgb24(obs_id, primary_bounds, cw, ch, rgb24)
            .with_source_bounds(primary_bounds)
            .with_content_rect(content_rect)
            .with_strip_layout(layout))
    }
}

impl DisplayController for HybridSkydiveFrameSource {
    fn list_displays(&self) -> SessionFuture<'_, Result<DisplayListSnapshot, String>> {
        Box::pin(async move {
            let _ = self.refresh_live_monitors_from_e1().await;
            let (policy, monitors, active_id, _, _) = self.snapshot_display_target();
            let authorized = resolve_authorized_displays(&monitors, &policy);
            #[cfg(windows)]
            let pointer_display_id = win_impl::query_cursor_point()
                .and_then(|(px, py)| display_containing_point(&authorized, px, py))
                .map(|m| m.id.clone());
            #[cfg(not(windows))]
            let pointer_display_id: Option<String> = None;

            let valid_active = active_id.filter(|id| authorized.iter().any(|m| &m.id == id));
            Ok(DisplayListSnapshot {
                strategy: policy.strategy,
                active_display_id: valid_active,
                pointer_display_id,
                allowed_monitor_ids: policy.allowed_monitor_ids,
                displays: authorized,
            })
        })
    }

    fn switch_display(
        &self,
        display_id: String,
    ) -> SessionFuture<'_, Result<DisplaySwitchReceipt, String>> {
        Box::pin(async move {
            self.refresh_live_monitors_from_e1().await?;
            let target = self.apply_monitor_switch(&display_id)?;
            Ok(DisplaySwitchReceipt {
                display_id: target.id,
                bounds: target.bounds,
                observation_id: 0,
                frame_width: target.bounds.width,
                frame_height: target.bounds.height,
                released_inputs_count: 0,
            })
        })
    }
}

impl FrameSource for HybridSkydiveFrameSource {
    fn capture_baseline(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
        Box::pin(async move {
            // Single-app / single-window WGC focus mode takes precedence over desktop capture.
            // Never leaks full-desktop frames when the target window is lost or paused!
            #[cfg(windows)]
            if let Some(ref host) = self.focus_host
                && !matches!(host.scope(), FocusScope::Desktop)
            {
                match host.resolve_live_target_async().await {
                    FocusResolution::Desktop => {}
                    FocusResolution::Paused { reason, .. } => {
                        return Ok(CapturedVideoFrame::paused(reason));
                    }
                    FocusResolution::Active { target, .. } => {
                        let obs_monitor = match self.choose_window_observe_monitor(target.bounds) {
                            Ok(mon) => mon,
                            Err(reason) => return Ok(CapturedVideoFrame::paused(reason)),
                        };
                        // Obtain source bounds and (for writers) a fresh observation ID.
                        let obs = self
                            .e1
                            .observe_video(
                                CaptureRequest {
                                    monitor_id: obs_monitor,
                                    max_size: Some((64, 64)),
                                },
                                self.input_enabled,
                            )
                            .await
                            .map_err(|err| format!("E1 Observe failed for focus baseline: {err}"))?;
                        if !obs.monitors.is_empty() {
                            self.update_monitors(obs.monitors.clone());
                        }
                        if let Ok(mut guard) = self.display_state.lock() {
                            guard.last_window_key = Some((target.hwnd, target.bounds));
                        }
                        let pipeline = Arc::clone(&self.window_pipeline);
                        let obs_id = obs.observation_id;
                        let obs_source_bounds = obs.bounds;
                        let frame = tokio::task::spawn_blocking(move || {
                            let mut guard = pipeline
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.capture_window_frame(&target, obs_id, max_width, max_height, false)
                        })
                        .await
                        .map_err(|err| format!("Window baseline capture join failed: {err}"))??;
                        // B3-F1: Attach E1's authoritative `source_bounds` separately from window ROI!
                        return Ok(frame.with_source_bounds(obs_source_bounds));
                    }
                }
            }

            // Refresh live monitor topology on baseline so unplugged monitors pause immediately (`B3-F8`).
            if let Ok(divekit_contract::CoreIpcResponse::Monitors(topo)) = self
                .e1
                .inner()
                .request(divekit_contract::CoreIpcRequest::ListMonitors)
                .await
            {
                self.update_monitors(topo.monitors);
            }

            let (policy, monitors, active_id, _, max_patch_budget) = self.snapshot_display_target();
            let authorized = resolve_authorized_displays(&monitors, &policy);
            // B3-F8: Fail closed into pause if topology disappeared or active authorized
            // display was unplugged — NEVER fall back to `monitor_id = None` or primary!
            if monitors.is_empty() || authorized.is_empty() {
                return Ok(CapturedVideoFrame::paused(
                    FocusPauseReason::DisplayDisconnected,
                ));
            }
            let Some(ref chosen_id) = active_id else {
                return Ok(CapturedVideoFrame::paused(
                    FocusPauseReason::DisplayDisconnected,
                ));
            };
            if !authorized.iter().any(|m| &m.id == chosen_id) {
                return Ok(CapturedVideoFrame::paused(
                    FocusPauseReason::DisplayDisconnected,
                ));
            }

            if policy.strategy == DisplayStrategy::MainWithStrip && authorized.len() > 1 {
                return self
                    .compose_main_with_strip(
                        &policy,
                        &monitors,
                        chosen_id,
                        max_width,
                        max_height,
                        max_patch_budget,
                        true,
                    )
                    .await;
            }

            let capture = CaptureRequest {
                monitor_id: Some(chosen_id.clone()),
                max_size: Some((max_width, max_height)),
            };
            let obs = self
                .e1
                .observe_video(capture, self.input_enabled)
                .await
                .map_err(|err| format!("E1 Observe failed: {err}"))?;
            self.update_monitors(obs.monitors.clone());
            // Re-verify monitor still authorized after E1 Observe returned live topology.
            if !obs.monitors.is_empty()
                && !resolve_authorized_displays(&obs.monitors, &policy)
                    .iter()
                    .any(|m| &m.id == chosen_id)
            {
                return Ok(CapturedVideoFrame::paused(
                    FocusPauseReason::DisplayDisconnected,
                ));
            }
            #[cfg(windows)]
            if let Ok(mut pipeline) = self.native.lock() {
                pipeline.update_bounds(obs.bounds);
            }
            decode_e1_observation_with_cursor(
                obs,
                max_width,
                max_height,
                self.include_cursor(),
                None,
            )
        })
    }

    fn capture_passive(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
        Box::pin(async move {
            #[cfg(windows)]
            if let Some(ref host) = self.focus_host
                && !matches!(host.scope(), FocusScope::Desktop)
            {
                match host.resolve_live_target_async().await {
                    FocusResolution::Desktop => {}
                    FocusResolution::Paused { reason, .. } => {
                        if let Ok(mut guard) = self.display_state.lock() {
                            guard.last_window_key = None;
                        }
                        return Ok(CapturedVideoFrame::paused(reason));
                    }
                    FocusResolution::Active { target, .. } => {
                        // B3-F3: If active window HWND (popup appear/disappear) or physical
                        // bounds (move/resize/DPI) changed, request an atomic baseline rotation
                        // instead of mutating geometry without rotating `observation_id`!
                        let key = (target.hwnd, target.bounds);
                        let changed = self
                            .display_state
                            .lock()
                            .ok()
                            .is_some_and(|g| g.last_window_key != Some(key));
                        if changed {
                            return Ok(CapturedVideoFrame::target_transition(None));
                        }
                        let pipeline = Arc::clone(&self.window_pipeline);
                        return tokio::task::spawn_blocking(move || {
                            let mut guard = pipeline
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.capture_window_frame(&target, 0, max_width, max_height, true)
                        })
                        .await
                        .map_err(|err| format!("Window passive capture join failed: {err}"))?;
                    }
                }
            }

            // B3-F8: Verify authoritative display topology before grabbing pixels.
            // On live Windows OS displays (`\\.\DISPLAY*`), native capture calls
            // `win_impl::verify_live_monitor()` on every tick with zero IPC, so E1
            // `ListMonitors` can be throttled by `monitor_refresh_ttl` (default 500ms)
            // instead of hammering Named Pipe IPC at 15fps. Synthetic/non-OS displays
            // and expired/invalidated snapshots always refresh immediately from E1.
            if !self.can_reuse_cached_monitors()
                && self.refresh_live_monitors_from_e1().await.is_err()
            {
                return Ok(CapturedVideoFrame::paused(
                    FocusPauseReason::DisplayDisconnected,
                ));
            }

            let (policy, monitors, active_id, active_bounds, max_patch_budget) =
                self.snapshot_display_target();
            let authorized = resolve_authorized_displays(&monitors, &policy);
            if monitors.is_empty() || authorized.is_empty() {
                return Ok(CapturedVideoFrame::paused(
                    FocusPauseReason::DisplayDisconnected,
                ));
            }
            let Some(ref chosen_id) = active_id else {
                return Ok(CapturedVideoFrame::paused(
                    FocusPauseReason::DisplayDisconnected,
                ));
            };
            let Some(live_active_mon) = authorized.iter().find(|m| &m.id == chosen_id) else {
                return Ok(CapturedVideoFrame::paused(
                    FocusPauseReason::DisplayDisconnected,
                ));
            };
            // If the authorized monitor changed physical bounds (DPI/resolution/layout move),
            // force an atomic baseline rotation instead of continuing with stale geometry.
            if live_active_mon.bounds != active_bounds {
                return Ok(CapturedVideoFrame::target_transition(None));
            }

            // B3-F3: Under FollowPointer, emit an atomic target transition instead of
            // silently switching the capture pipeline behind the dispatcher's back.
            if let Some(next_monitor) =
                self.detect_follow_pointer_switch(&policy, &monitors, Some(chosen_id.as_str()))
            {
                return Ok(CapturedVideoFrame::target_transition(Some(next_monitor)));
            }

            if policy.strategy == DisplayStrategy::MainWithStrip && authorized.len() > 1 {
                return self
                    .compose_main_with_strip(
                        &policy,
                        &monitors,
                        chosen_id,
                        max_width,
                        max_height,
                        max_patch_budget,
                        false,
                    )
                    .await;
            }

            #[cfg(windows)]
            {
                let native = Arc::clone(&self.native);
                let native_res = tokio::task::spawn_blocking(move || {
                    let mut guard = native
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.capture_i420(max_width, max_height)
                })
                .await
                .map_err(|err| format!("native capture join failed: {err}"))
                .and_then(|inner| inner);
                match native_res {
                    Ok(frame) => {
                        debug_assert!(
                            frame.is_repeat || frame.pixel_format == VideoPixelFormat::I420
                        );
                        return Ok(frame);
                    }
                    Err(err)
                        if err.contains("authorized_display_unplugged")
                            && chosen_id.starts_with(r"\\.\") =>
                    {
                        self.invalidate_monitor_cache();
                        // B3-F8: Real OS monitor disappeared between ListMonitors and capture.
                        return Ok(CapturedVideoFrame::paused(
                            FocusPauseReason::DisplayDisconnected,
                        ));
                    }
                    Err(err) if err.contains("authorized_display_geometry_changed") => {
                        self.invalidate_monitor_cache();
                        return Ok(CapturedVideoFrame::target_transition(None));
                    }
                    Err(err) => {
                        self.invalidate_monitor_cache();
                        tracing::debug!(%err, "Native Windows passive capture unavailable; using verified E1 ObservePassive");
                    }
                }
            }
            let capture = CaptureRequest {
                monitor_id: Some(chosen_id.clone()),
                max_size: Some((max_width, max_height)),
            };
            let obs = match self.e1.observe_passive(capture).await {
                Ok(obs) => obs,
                Err(_) => {
                    return Ok(CapturedVideoFrame::paused(
                        FocusPauseReason::DisplayDisconnected,
                    ));
                }
            };
            self.update_monitors(obs.monitors.clone());
            let still_valid = !obs.monitors.is_empty()
                && resolve_authorized_displays(&obs.monitors, &policy)
                    .iter()
                    .any(|m| &m.id == chosen_id && m.bounds == active_bounds);
            if !still_valid {
                return Ok(CapturedVideoFrame::paused(
                    FocusPauseReason::DisplayDisconnected,
                ));
            }
            decode_e1_observation_with_cursor(
                obs,
                max_width,
                max_height,
                self.include_cursor(),
                None,
            )
        })
    }

    fn switch_display(&self, monitor_id: &str) -> SessionFuture<'_, Result<(), String>> {
        let target = monitor_id.to_owned();
        Box::pin(async move {
            let _ = self.refresh_live_monitors_from_e1().await;
            let _ = self.apply_monitor_switch(&target)?;
            Ok(())
        })
    }
}

/// Captures one native Windows I420 frame directly (used by release performance
/// verification tests without touching E1 or network).
#[cfg(windows)]
pub struct StandaloneNativeCapturer {
    pipeline: win_impl::NativePipeline,
}

#[cfg(windows)]
impl StandaloneNativeCapturer {
    /// Opens a standalone native capturer for the primary monitor.
    pub fn primary(min_frame_interval: Duration) -> Result<Self, String> {
        let monitor = windows_capture::monitor::Monitor::primary()
            .map_err(|err| format!("Primary monitor unavailable: {err}"))?;
        let w = monitor
            .width()
            .map_err(|err| format!("Monitor width failed: {err}"))?;
        let h = monitor
            .height()
            .map_err(|err| format!("Monitor height failed: {err}"))?;
        let dev = monitor.device_name().ok();
        let bounds = Rect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };
        Ok(Self {
            pipeline: win_impl::NativePipeline::new(bounds, dev, min_frame_interval),
        })
    }

    /// Captures one tightly packed I420 (or repeat) frame within `(max_width, max_height)`.
    pub fn capture_i420(
        &mut self,
        max_width: u32,
        max_height: u32,
    ) -> Result<CapturedVideoFrame, String> {
        self.pipeline.capture_i420(max_width, max_height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_even_dimensions_preserves_aspect_and_forces_even() {
        assert_eq!(scaled_even_dimensions(3840, 2160, 1280, 720), (1280, 720));
        assert_eq!(scaled_even_dimensions(1920, 1080, 1280, 720), (1280, 720));
        let (w, h) = scaled_even_dimensions(1366, 767, 1280, 720);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        assert!(w <= 1280 && h <= 720);
    }

    #[cfg(windows)]
    #[test]
    fn wgc_cursor_setting_maps_include_cursor_flag() {
        use windows_capture::settings::CursorCaptureSettings;
        assert_eq!(
            win_impl::wgc_cursor_setting(true),
            CursorCaptureSettings::WithCursor
        );
        assert_eq!(
            win_impl::wgc_cursor_setting(false),
            CursorCaptureSettings::WithoutCursor
        );
    }

    #[cfg(windows)]
    #[test]
    fn apply_optional_cursor_composite_respects_include_cursor() {
        let (w, h) = (64u32, 48u32);
        let bounds = Rect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };
        // Solid BGRA background.
        let mut clean = vec![0u8; (w * h * 4) as usize];
        for px in clean.chunks_exact_mut(4) {
            px.copy_from_slice(&[20, 60, 100, 255]);
        }
        // Real non-empty cursor sprite rasterized at the pointer position.
        let sprite_dims = 8u32;
        let mut sprite_bgra = vec![0u8; (sprite_dims * sprite_dims * 4) as usize];
        for px in sprite_bgra.chunks_exact_mut(4) {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
        let sprite = win_impl::CachedCursorSprite {
            handle: 7,
            width: sprite_dims,
            height: sprite_dims,
            hotspot_x: 0,
            hotspot_y: 0,
            bgra: sprite_bgra,
        };
        let cursor = win_impl::CursorStamp {
            visible: true,
            handle: 7,
            x: 10,
            y: 12,
        };

        // include_cursor = true: cursor pixels are composited into the work buffer.
        let mut work = Vec::new();
        let use_work = win_impl::apply_optional_cursor_composite(
            true,
            cursor,
            Some(&sprite),
            &clean,
            w,
            h,
            bounds,
            &mut work,
        );
        assert!(use_work, "include_cursor=true must produce composited buffer");
        assert_eq!(work.len(), clean.len());
        let changed = clean
            .iter()
            .zip(work.iter())
            .filter(|(a, b)| a != b)
            .count();
        assert!(changed > 0, "cursor must modify target region pixels");
        // Pixel (0,0) lies outside the 8x8 sprite at (10,12) and stays untouched.
        let off_region = 0usize;
        assert_eq!(&work[off_region..off_region + 4], &clean[off_region..off_region + 4]);

        // include_cursor = false: zero compositing, byte-identical to clean buffer.
        let mut work_off = Vec::new();
        let use_work_off = win_impl::apply_optional_cursor_composite(
            false,
            cursor,
            Some(&sprite),
            &clean,
            w,
            h,
            bounds,
            &mut work_off,
        );
        assert!(!use_work_off, "include_cursor=false must use the clean buffer");
        assert!(
            work_off.is_empty(),
            "include_cursor=false must clear stale work buffer"
        );
        let effective: &[u8] = if use_work_off { &work_off } else { &clean };
        assert_eq!(effective, clean.as_slice(), "buffer must be byte-identical to clean");

        // Previously composited work buffer is cleared when switching to include_cursor = false.
        let mut reused = work.clone();
        let use_work_again = win_impl::apply_optional_cursor_composite(
            false,
            cursor,
            Some(&sprite),
            &clean,
            w,
            h,
            bounds,
            &mut reused,
        );
        assert!(!use_work_again);
        assert!(reused.is_empty(), "stale cursor pixels must not survive toggling off");

        // Invisible cursor never composites even when include_cursor = true.
        let hidden = win_impl::CursorStamp {
            visible: false,
            handle: 0,
            x: 0,
            y: 0,
        };
        let mut hidden_work = Vec::new();
        let use_hidden = win_impl::apply_optional_cursor_composite(
            true,
            hidden,
            Some(&sprite),
            &clean,
            w,
            h,
            bounds,
            &mut hidden_work,
        );
        assert!(!use_hidden);
        assert!(hidden_work.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn hybrid_source_include_cursor_state_syncs_native_pipelines() {
        let source = HybridSkydiveFrameSource::new(
            E1Client::new(std::path::PathBuf::from("native-capture-include-cursor-test.sock")),
            None,
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Duration::from_millis(33),
        );
        assert!(source.include_cursor(), "default must be true");
        assert!(source.native.lock().unwrap().include_cursor());
        assert!(source.window_pipeline.lock().unwrap().include_cursor());

        {
            let mut strips = source.strip_pipelines.lock().unwrap();
            strips.insert(
                "strip-test".to_owned(),
                win_impl::NativePipeline::new(
                    Rect {
                        x: 1920,
                        y: 0,
                        width: 1280,
                        height: 720,
                    },
                    Some("strip-test".to_owned()),
                    Duration::from_millis(33),
                ),
            );
        }

        let source = source.with_include_cursor(false);
        assert!(!source.include_cursor());
        assert!(!source.native.lock().unwrap().include_cursor());
        assert!(!source.window_pipeline.lock().unwrap().include_cursor());
        assert!(
            !source
                .strip_pipelines
                .lock()
                .unwrap()
                .get("strip-test")
                .unwrap()
                .include_cursor()
        );

        source.set_include_cursor(true);
        assert!(source.include_cursor());
        assert!(source.native.lock().unwrap().include_cursor());
        assert!(source.window_pipeline.lock().unwrap().include_cursor());
        assert!(
            source
                .strip_pipelines
                .lock()
                .unwrap()
                .get("strip-test")
                .unwrap()
                .include_cursor()
        );
    }

    fn synthetic_sprite(size: u32, rgba_px: [u8; 4]) -> SoftwareCursorSprite {
        let mut rgba = vec![0u8; (size * size * 4) as usize];
        for px in rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&rgba_px);
        }
        SoftwareCursorSprite {
            width: size,
            height: size,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba,
        }
    }

    fn diff_pixels_in_region(
        a: &RgbaImage,
        b: &RgbaImage,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> usize {
        let (cw, ch) = a.dimensions();
        let mut changed = 0usize;
        for py in y..(y + h).min(ch) {
            for px in x..(x + w).min(cw) {
                if a.get_pixel(px, py) != b.get_pixel(px, py) {
                    changed += 1;
                }
            }
        }
        changed
    }

    #[test]
    fn decode_e1_observation_cursor_toggle_is_single_hotspot() {
        use divekit_contract::{NormPoint, PointerState};

        let (w, h) = (160u32, 120u32);
        let bounds = Rect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };
        let grey = [96u8, 96, 96];
        let base = image::RgbImage::from_pixel(w, h, image::Rgb(grey));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(base)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode grey PNG");
        let make_obs = || E1Observation {
            observation_id: 42,
            bounds,
            image: png.clone(),
            monitors: Vec::new(),
            active_window: None,
            pointer: Some(PointerState {
                point: NormPoint { x: 0.5, y: 0.5 },
                left: false,
                right: false,
                scroll: 0,
            }),
        };
        let sprite = synthetic_sprite(12, [255, 255, 255, 255]);

        // include_cursor = false: output pixels are byte-identical to the clean grey base.
        let clean = decode_e1_observation_with_cursor(make_obs(), w, h, false, Some(&sprite))
            .expect("decode clean E1 frame");
        assert_eq!((clean.frame_width, clean.frame_height), (w, h));
        let changed_off = clean
            .data
            .chunks_exact(3)
            .filter(|px| *px != grey.as_slice())
            .count();
        assert_eq!(
            changed_off, 0,
            "include_cursor=false must leave 0 cursor pixels"
        );

        // include_cursor = true: a real hotspot appears near the normalized center.
        let lit = decode_e1_observation_with_cursor(make_obs(), w, h, true, Some(&sprite))
            .expect("decode E1 frame with cursor");
        assert_eq!((lit.frame_width, lit.frame_height), (w, h));
        let rgb_at = |frame: &CapturedVideoFrame, x: u32, y: u32| -> [u8; 3] {
            let idx = ((y * frame.frame_width + x) * 3) as usize;
            [
                frame.data[idx],
                frame.data[idx + 1],
                frame.data[idx + 2],
            ]
        };
        // NormPoint(0.5, 0.5) maps to physical (80, 60); the 12x12 sprite covers
        // x 80..91, y 60..71.
        let mut center_changed = 0usize;
        for y in 58..74 {
            for x in 78..94 {
                if rgb_at(&lit, x, y) != grey {
                    center_changed += 1;
                }
            }
        }
        assert!(
            center_changed > 0,
            "include_cursor=true must composite real cursor pixels near center"
        );
        assert_eq!(rgb_at(&lit, 2, 2), grey, "far corner must stay untouched");
        assert_eq!(rgb_at(&lit, 157, 117), grey, "far corner must stay untouched");
    }

    #[test]
    fn compose_main_with_strip_keeps_single_cursor_hotspot() {
        let active = MonitorInfo {
            id: "display-a".to_owned(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        };
        let secondary = MonitorInfo {
            id: "display-b".to_owned(),
            bounds: Rect {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
            scale_factor: 1.0,
            primary: false,
            work_area: None,
        };
        let authorized = vec![active.clone(), secondary.clone()];
        let (max_w, max_h) = (1280u32, 720u32);
        let (cursor_x, cursor_y) = (960i32, 540i32);
        let pointer_display_id = Some(active.id.as_str());
        let ((main_w, main_h), _) = MultiDisplayComposer::compute_layout_within(
            (max_w, max_h),
            (active.bounds.width, active.bounds.height),
            &authorized,
            &active.id,
            pointer_display_id,
            None,
        );
        let bg = image::Rgba([40, 80, 120, 255]);
        let clean_primary = RgbaImage::from_pixel(main_w, main_h, bg);
        let clean_active_thumb = RgbaImage::from_pixel(main_w, main_h, bg);
        let (thumb_w, thumb_h) = strip_thumbnail_size(max_w, max_h);
        let secondary_thumb = RgbaImage::from_pixel(thumb_w, thumb_h, bg);
        let mut other_thumbs = HashMap::new();
        other_thumbs.insert(secondary.id.clone(), secondary_thumb);
        let sprite = synthetic_sprite(24, [255, 255, 255, 255]);

        // Reference clean composition: include_cursor = false leaves the whole frame clean.
        let (frame_off, layout_off) = compose_main_with_strip_layers(
            &clean_primary,
            Some(clean_active_thumb.clone()),
            other_thumbs.clone(),
            &active,
            &authorized,
            pointer_display_id,
            max_w,
            max_h,
            None,
        )
        .expect("clean MainWithStrip compose");
        let mut direct_thumbs = other_thumbs.clone();
        direct_thumbs.insert(active.id.clone(), clean_active_thumb.clone());
        let (reference_off, _) = MultiDisplayComposer::compose_rgba_within(
            &clean_primary,
            &active,
            &authorized,
            &direct_thumbs,
            pointer_display_id,
            (max_w, max_h),
            None,
        )
        .expect("reference compose");
        assert_eq!(
            frame_off.as_raw(),
            reference_off.as_raw(),
            "include_cursor=false must leave the whole composed frame untouched"
        );

        // include_cursor = true: apply the software cursor once to the primary viewport
        // and compose with the clean active thumbnail (never the cursor-bearing primary).
        let mut primary_on = clean_primary.clone();
        assert!(
            apply_software_cursor_at_rgba(
                &mut primary_on,
                active.bounds,
                cursor_x,
                cursor_y,
                Some(&sprite)
            ),
            "cursor at active display center must composite onto primary"
        );
        let (frame_on, layout_on) = compose_main_with_strip_layers(
            &primary_on,
            Some(clean_active_thumb.clone()),
            other_thumbs.clone(),
            &active,
            &authorized,
            pointer_display_id,
            max_w,
            max_h,
            None,
        )
        .expect("cursor MainWithStrip compose");
        assert_eq!(frame_on.dimensions(), frame_off.dimensions());
        assert_eq!(layout_on.slots.len(), 2);
        assert_eq!(layout_off.slots.len(), 2);

        let (cw, ch) = frame_on.dimensions();
        let primary_h = layout_on.primary_viewport_size.1;
        let main_changed = diff_pixels_in_region(&frame_on, &frame_off, 0, 0, cw, primary_h);
        let strip_changed = diff_pixels_in_region(
            &frame_on,
            &frame_off,
            0,
            primary_h,
            cw,
            ch.saturating_sub(primary_h),
        );
        assert!(main_changed > 0, "main viewport must show the cursor hotspot");
        assert_eq!(strip_changed, 0, "bottom strip must contain 0 cursor hotspots");

        // Explicit per-slot assertion: active and secondary thumbnails stay cursor-free.
        for slot in &layout_on.slots {
            let r = slot.thumbnail_rect;
            let slot_changed =
                diff_pixels_in_region(&frame_on, &frame_off, r.x, r.y, r.width, r.height);
            assert_eq!(
                slot_changed, 0,
                "strip slot {:?} must stay cursor-free",
                slot.display_id
            );
        }

        // All changed pixels lie inside the single scaled cursor sprite rectangle in the
        // main viewport (proves exactly one hotspot, not two).
        let scale_x = f64::from(main_w) / f64::from(active.bounds.width);
        let scale_y = f64::from(main_h) / f64::from(active.bounds.height);
        let dst_x0 = (f64::from(cursor_x) * scale_x).round() as u32;
        let dst_y0 = (f64::from(cursor_y) * scale_y).round() as u32;
        let sprite_w = (f64::from(sprite.width) * scale_x).round().max(1.0) as u32;
        let sprite_h = (f64::from(sprite.height) * scale_y).round().max(1.0) as u32;
        let expected_box_changed = diff_pixels_in_region(
            &frame_on,
            &frame_off,
            dst_x0,
            dst_y0,
            sprite_w.max(2) + 2,
            sprite_h.max(2) + 2,
        );
        assert_eq!(
            main_changed, expected_box_changed,
            "every changed pixel must belong to the single cursor sprite at the scaled cursor position"
        );

        // Falsifiability: copying the cursor-bearing primary into the active slot (the old
        // bug) produces a second hotspot in that thumbnail, which this detector catches.
        let mut buggy_thumbs = other_thumbs.clone();
        buggy_thumbs.insert(active.id.clone(), primary_on.clone());
        let (buggy_frame, buggy_layout) = MultiDisplayComposer::compose_rgba_within(
            &primary_on,
            &active,
            &authorized,
            &buggy_thumbs,
            pointer_display_id,
            (max_w, max_h),
            None,
        )
        .expect("buggy compose");
        let active_slot = buggy_layout
            .slots
            .iter()
            .find(|slot| slot.display_id == active.id)
            .expect("active slot present");
        let r = active_slot.thumbnail_rect;
        let buggy_active_slot_changed =
            diff_pixels_in_region(&buggy_frame, &frame_off, r.x, r.y, r.width, r.height);
        assert!(
            buggy_active_slot_changed > 0,
            "regression detector must flag a cursor copied into the active strip thumbnail"
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "live 3840x2160 Windows capture + SIMD resize + I420 + OpenH264 benchmark"]
    fn bench_live_4k_native_capture_i420_and_openh264() {
        use cua_brain::skydive::transport::RtcTransportConfig;
        use cua_brain::skydive::transport::native_worker::{H264FrameEncoder, NativeRtcConfig};

        let mut capturer =
            StandaloneNativeCapturer::primary(Duration::from_millis(33)).expect("primary monitor");
        let rtc_cfg = RtcTransportConfig {
            video_bitrate_bps: 3_000_000,
            video_max_fps: 30.0,
            video_intra_frame_period: 30,
            ..RtcTransportConfig::default()
        };
        let mut encoder =
            H264FrameEncoder::new(&NativeRtcConfig::from_transport_config(&rtc_cfg))
                .expect("openh264 encoder");

        // Warmup first frame (automatically rejects DXGI ProtectedContentMaskedOut -> WGC -> GDI).
        let first = capturer.capture_i420(1280, 720).expect("first frame");
        assert_eq!(first.pixel_format, VideoPixelFormat::I420);
        let y_len = (first.frame_width * first.frame_height) as usize;
        assert_eq!(first.data.len(), y_len * 3 / 2);
        let y_plane = &first.data[..y_len];
        let y_min = *y_plane.iter().min().unwrap_or(&0);
        let y_max = *y_plane.iter().max().unwrap_or(&0);
        let non_black_y = y_plane.iter().filter(|&&v| v > 16).count();
        println!(
            "FIRST_VALID_FRAME: backend={:?} bounds={}x{} out={}x{} y_range=[{}..{}] non_black_y={}/{} ({:.1}%)",
            first.timings.as_ref().map(|t| t.backend.as_str()),
            first.bounds.width,
            first.bounds.height,
            first.frame_width,
            first.frame_height,
            y_min,
            y_max,
            non_black_y,
            y_len,
            (non_black_y as f64 / y_len as f64) * 100.0,
        );
        assert!(
            y_max > y_min && non_black_y > y_len / 100,
            "captured first frame appears black or masked: y_range=[{y_min}..{y_max}] non_black_y={non_black_y}"
        );
        let first_h264 = encoder
            .encode_frame(first.pixel_format, first.frame_width, first.frame_height, &first.data)
            .expect("first h264");
        assert!(!first_h264.is_empty());

        // Phase A: 10-second steady-state streaming loop at 30 FPS budget (measures real
        // unmasked capture + repeat deduplication + OpenH264 encoding, tracking backend stability).
        let mut capture_us = Vec::new();
        let mut resize_us = Vec::new();
        let mut convert_us = Vec::new();
        let mut encode_us = Vec::new();
        let mut total_us = Vec::new();
        let mut fresh_count = 0usize;
        let mut repeat_count = 0usize;
        let mut h264_bytes = 0usize;
        let mut backend_counts: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let mut backend = String::new();

        let bench_dur = Duration::from_secs(10);
        let started = Instant::now();
        while started.elapsed() < bench_dur {
            let t0 = Instant::now();
            let frame = capturer.capture_i420(1280, 720).expect("capture");
            let t_enc = Instant::now();
            let encoded = if frame.is_repeat {
                repeat_count += 1;
                encoder.encode_repeat().expect("encode_repeat")
            } else {
                fresh_count += 1;
                encoder
                    .encode_frame(
                        frame.pixel_format,
                        frame.frame_width,
                        frame.frame_height,
                        &frame.data,
                    )
                    .expect("encode_frame")
            };
            let enc_elapsed = t_enc.elapsed().as_micros() as u64;
            let tot_elapsed = t0.elapsed().as_micros() as u64;
            h264_bytes += encoded.len();
            if let Some(t) = frame.timings {
                *backend_counts.entry(t.backend.clone()).or_insert(0) += 1;
                backend = t.backend;
                capture_us.push(t.capture_ms * 1000);
                resize_us.push(t.resize_ms * 1000);
                convert_us.push(t.convert_ms * 1000);
            }
            encode_us.push(enc_elapsed);
            total_us.push(tot_elapsed);

            // Pace to 30 FPS max (33.33 ms) so we measure realistic live streaming rate.
            let target = Duration::from_micros(33_333);
            let spent = t0.elapsed();
            if spent < target {
                std::thread::sleep(target - spent);
            }
        }
        let elapsed_s = started.elapsed().as_secs_f64();
        let total_frames = fresh_count + repeat_count;
        let achieved_fps = total_frames as f64 / elapsed_s;
        println!("BACKEND_COUNTS_10S: {:?}", backend_counts);

        // Phase B: Forced-active full pipeline (fresh SIMD resize + SIMD BGRA->I420 +
        // OpenH264 encode on every frame for 100 frames) to measure unthrottled worst-case FPS!
        let mut full_resize_us = Vec::with_capacity(100);
        let mut full_convert_us = Vec::with_capacity(100);
        let mut full_encode_us = Vec::with_capacity(100);
        let mut full_total_us = Vec::with_capacity(100);
        let active_start = Instant::now();
        let mut active_frames = 0usize;
        // Reuse real captured 4K dimensions via fresh pipeline passes.
        let src_w = first.bounds.width.max(1280);
        let src_h = first.bounds.height.max(720);
        let mut synth_4k = vec![128u8; (src_w as usize) * (src_h as usize) * 4];
        let mut dst_bgra = vec![0u8; (1280 * 720 * 4) as usize];
        let mut i420 = vec![0u8; (1280 * 720 * 3 / 2) as usize];
        let mut resizer = fast_image_resize::Resizer::new();
        for i in 0..100u32 {
            // Mutate a stripe so every frame is genuinely distinct for H.264!
            let row = ((i as usize * 17) % (src_h as usize)) * (src_w as usize) * 4;
            for b in &mut synth_4k[row..row + (src_w as usize) * 4] {
                *b = (i as u8).wrapping_mul(37);
            }
            let t0 = Instant::now();
            let tr = Instant::now();
            let src_view = fast_image_resize::images::ImageRef::new(
                src_w,
                src_h,
                &synth_4k,
                fast_image_resize::PixelType::U8x4,
            )
            .expect("src");
            let mut dst_view = fast_image_resize::images::Image::from_slice_u8(
                1280,
                720,
                &mut dst_bgra,
                fast_image_resize::PixelType::U8x4,
            )
            .expect("dst");
            let opts = fast_image_resize::ResizeOptions::new().resize_alg(
                fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Bilinear),
            );
            resizer.resize(&src_view, &mut dst_view, Some(&opts)).expect("resize");
            full_resize_us.push(tr.elapsed().as_micros() as u64);

            let tc = Instant::now();
            let y_len = 1280 * 720;
            let uv_len = y_len / 4;
            let (y_s, uv_rest) = i420.split_at_mut(y_len);
            let (u_s, v_s) = uv_rest.split_at_mut(uv_len);
            let mut planar = yuv::YuvPlanarImageMut {
                y_plane: yuv::BufferStoreMut::Borrowed(y_s),
                y_stride: 1280,
                u_plane: yuv::BufferStoreMut::Borrowed(u_s),
                u_stride: 640,
                v_plane: yuv::BufferStoreMut::Borrowed(v_s),
                v_stride: 640,
                width: 1280,
                height: 720,
            };
            yuv::bgra_to_yuv420(
                &mut planar,
                &dst_bgra,
                1280 * 4,
                yuv::YuvRange::Limited,
                yuv::YuvStandardMatrix::Bt601,
                yuv::YuvConversionMode::Balanced,
            )
            .expect("yuv");
            full_convert_us.push(tc.elapsed().as_micros() as u64);

            let te = Instant::now();
            let _ = encoder
                .encode_frame(VideoPixelFormat::I420, 1280, 720, &i420)
                .expect("encode");
            full_encode_us.push(te.elapsed().as_micros() as u64);
            full_total_us.push(t0.elapsed().as_micros() as u64);
            active_frames += 1;
        }
        let active_fps = active_frames as f64 / active_start.elapsed().as_secs_f64();

        fn pct(src: &[u64], p: f64) -> f64 {
            if src.is_empty() {
                return 0.0;
            }
            let mut v = src.to_vec();
            v.sort_unstable();
            let idx = ((v.len() as f64 * p).ceil() as usize).saturating_sub(1).min(v.len() - 1);
            v[idx] as f64 / 1000.0
        }

        println!("=== LIVE 10s NATIVE CAPTURE + OPENH264 BENCHMARK ===");
        println!(
            "backend={} bounds={}x{} out=1280x720 elapsed={:.2}s total_frames={} fresh={} repeat={} achieved_fps={:.2} h264_bytes={}",
            backend, src_w, src_h, elapsed_s, total_frames, fresh_count, repeat_count, achieved_fps, h264_bytes
        );
        println!(
            "paced_loop_ms: capture p50={:.2}/p95={:.2} resize p50={:.2}/p95={:.2} convert p50={:.2}/p95={:.2} encode p50={:.2}/p95={:.2} total p50={:.2}/p95={:.2}",
            pct(&capture_us, 0.50),
            pct(&capture_us, 0.95),
            pct(&resize_us, 0.50),
            pct(&resize_us, 0.95),
            pct(&convert_us, 0.50),
            pct(&convert_us, 0.95),
            pct(&encode_us, 0.50),
            pct(&encode_us, 0.95),
            pct(&total_us, 0.50),
            pct(&total_us, 0.95),
        );
        println!(
            "active_full_4k_pipeline (100 distinct frames): unthrottled_fps={:.2} resize p50={:.2}/p95={:.2}ms yuv_i420 p50={:.2}/p95={:.2}ms openh264 p50={:.2}/p95={:.2}ms total p50={:.2}/p95={:.2}ms",
            active_fps,
            pct(&full_resize_us, 0.50),
            pct(&full_resize_us, 0.95),
            pct(&full_convert_us, 0.50),
            pct(&full_convert_us, 0.95),
            pct(&full_encode_us, 0.50),
            pct(&full_encode_us, 0.95),
            pct(&full_total_us, 0.50),
            pct(&full_total_us, 0.95),
        );
        assert!(achieved_fps >= 15.0, "expected >= 15 FPS, got {achieved_fps:.2}");
        assert!(active_fps >= 15.0, "expected active >= 15 FPS, got {active_fps:.2}");
    }

    #[test]
    fn monitor_cache_ttl_throttles_real_os_displays_but_never_synthetic_or_invalidated() {
        let cap = HybridSkydiveFrameSource::new(
            E1Client::new(std::path::PathBuf::from(
                r"\\.\pipe\rustcua-nonexistent-cache-test",
            )),
            Some("primary".to_owned()),
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Duration::from_millis(33),
        );
        // Synthetic monitor ID (such as FakeDesktop in B3-F8 unplug tests) must never reuse cache.
        cap.update_monitors(vec![MonitorInfo {
            id: "primary".to_owned(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }]);
        assert!(
            !cap.can_reuse_cached_monitors(),
            "synthetic monitor ids must bypass ListMonitors TTL cache for B3-F8 unplug immediacy"
        );

        #[cfg(windows)]
        {
            let os_cap = HybridSkydiveFrameSource::new(
                E1Client::new(std::path::PathBuf::from(
                    r"\\.\pipe\rustcua-nonexistent-cache-test-os",
                )),
                Some(r"\\.\DISPLAY1".to_owned()),
                Rect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                Duration::from_millis(33),
            );
            os_cap.update_monitors(vec![MonitorInfo {
                id: r"\\.\DISPLAY1".to_owned(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                scale_factor: 1.5,
                primary: true,
                work_area: None,
            }]);
            assert!(
                os_cap.can_reuse_cached_monitors(),
                "real OS monitor should reuse cached topology inside TTL"
            );

            os_cap.invalidate_monitor_cache();
            assert!(
                !os_cap.can_reuse_cached_monitors(),
                "explicit invalidation (e.g. after capture error) must immediately force E1 ListMonitors"
            );

            // Re-populate and verify empty topology clears cache.
            os_cap.update_monitors(vec![MonitorInfo {
                id: r"\\.\DISPLAY1".to_owned(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                scale_factor: 1.5,
                primary: true,
                work_area: None,
            }]);
            assert!(os_cap.can_reuse_cached_monitors());
            os_cap.update_monitors(Vec::new());
            assert!(
                !os_cap.can_reuse_cached_monitors(),
                "empty monitor list must never be cached"
            );

            // TTL=0 disables caching completely.
            let uncached = os_cap.with_monitor_refresh_ttl(Duration::ZERO);
            uncached.update_monitors(vec![MonitorInfo {
                id: r"\\.\DISPLAY1".to_owned(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                scale_factor: 1.5,
                primary: true,
                work_area: None,
            }]);
            assert!(
                !uncached.can_reuse_cached_monitors(),
                "Duration::ZERO TTL must disable ListMonitors caching"
            );
        }
    }

    #[test]
    fn yuv08_roundtrip_even_odd_padded_stride_bt601_bt709_limited_full() {
        // 1. Even dimensions with padded RGBA stride across BT.601/709 and Limited/Full range.
        let (w, h) = (64u32, 48u32);
        let pad_bytes = 24usize;
        let stride = (w as usize) * 4 + pad_bytes;
        let mut padded_rgba = vec![0xA5u8; stride * (h as usize)];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                // Two saturated color quadrants (red & green) so BT.601 vs BT.709 and Limited vs Full diverge clearly.
                let (r, g, b) = if x < (w as usize / 2) {
                    (220u8, 40u8, 30u8)
                } else {
                    (30u8, 210u8, 60u8)
                };
                padded_rgba[off] = r;
                padded_rgba[off + 1] = g;
                padded_rgba[off + 2] = b;
                padded_rgba[off + 3] = 255;
            }
        }

        let specs = [
            (YuvRange::Limited, YuvStandardMatrix::Bt601),
            (YuvRange::Full, YuvStandardMatrix::Bt601),
            (YuvRange::Limited, YuvStandardMatrix::Bt709),
            (YuvRange::Full, YuvStandardMatrix::Bt709),
        ];
        let mut encoded_planes = Vec::new();
        for (range, matrix) in specs {
            let i420 = rgba_to_i420_bytes_with_spec(
                &padded_rgba,
                w,
                h,
                stride as u32,
                range,
                matrix,
            )
            .expect("rgba_to_i420 with padded stride");
            let decoded = i420_to_rgba_bytes_with_spec(&i420, w, h, range, matrix)
                .expect("i420_to_rgba roundtrip");
            // Check interior pixels away from the vertical color seam.
            let left_off = ((h as usize / 2) * (w as usize) + 8) * 4;
            let right_off = ((h as usize / 2) * (w as usize) + (w as usize - 8)) * 4;
            assert!(
                decoded[left_off].abs_diff(220) <= 6
                    && decoded[left_off + 1].abs_diff(40) <= 6
                    && decoded[left_off + 2].abs_diff(30) <= 6
                    && decoded[left_off + 3] == 255,
                "left quadrant mismatch for {range:?}/{matrix:?}: {:?}",
                &decoded[left_off..left_off + 4]
            );
            assert!(
                decoded[right_off].abs_diff(30) <= 6
                    && decoded[right_off + 1].abs_diff(210) <= 6
                    && decoded[right_off + 2].abs_diff(60) <= 6
                    && decoded[right_off + 3] == 255,
                "right quadrant mismatch for {range:?}/{matrix:?}: {:?}",
                &decoded[right_off..right_off + 4]
            );
            encoded_planes.push(i420);
        }
        // BT.601 Limited vs Full and BT.601 vs BT.709 must produce distinct YUV planes.
        assert_ne!(encoded_planes[0], encoded_planes[1], "Limited vs Full must differ");
        assert_ne!(encoded_planes[0], encoded_planes[2], "BT.601 vs BT.709 must differ");

        // 2. Odd dimensions (63x47) with padded Y/U/V planar strides via yuv 0.8 directly.
        let (ow, oh) = (63u32, 47u32);
        let odd_rgba: Vec<u8> = (0..(ow * oh)).flat_map(|_| [40u8, 120u8, 200u8, 255u8]).collect();
        let y_stride = ow + 17;
        let uv_w = ow.div_ceil(2);
        let uv_h = oh.div_ceil(2);
        let uv_stride = uv_w + 9;
        let mut y_plane = vec![0u8; (y_stride as usize) * (oh as usize)];
        let mut u_plane = vec![0u8; (uv_stride as usize) * (uv_h as usize)];
        let mut v_plane = vec![0u8; (uv_stride as usize) * (uv_h as usize)];
        let mut odd_planar_mut = YuvPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(&mut y_plane),
            y_stride,
            u_plane: BufferStoreMut::Borrowed(&mut u_plane),
            u_stride: uv_stride,
            v_plane: BufferStoreMut::Borrowed(&mut v_plane),
            v_stride: uv_stride,
            width: ow,
            height: oh,
        };
        rgba_to_yuv420(
            &mut odd_planar_mut,
            &odd_rgba,
            ow * 4,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
            YuvConversionMode::Balanced,
        )
        .expect("odd-dimension padded-stride rgba_to_yuv420");
        let odd_planar = YuvPlanarImage {
            y_plane: &y_plane,
            y_stride,
            u_plane: &u_plane,
            u_stride: uv_stride,
            v_plane: &v_plane,
            v_stride: uv_stride,
            width: ow,
            height: oh,
        };
        let mut odd_back = vec![0u8; (ow as usize) * (oh as usize) * 4];
        yuv420_to_rgba(
            &odd_planar,
            &mut odd_back,
            ow * 4,
            YuvRange::Limited,
            YuvStandardMatrix::Bt709,
        )
        .expect("odd-dimension padded-stride yuv420_to_rgba");
        // Verify last odd pixel (62, 46) roundtrips accurately.
        let last = (((oh - 1) * ow + (ow - 1)) * 4) as usize;
        assert!(
            odd_back[last].abs_diff(40) <= 6
                && odd_back[last + 1].abs_diff(120) <= 6
                && odd_back[last + 2].abs_diff(200) <= 6
                && odd_back[last + 3] == 255,
            "odd corner pixel mismatch: {:?}",
            &odd_back[last..last + 4]
        );
        // Tight I420 helper rejects odd dimensions cleanly instead of silently miscomputing chroma planes.
        assert!(rgba_to_i420_bytes_pub(&odd_rgba, ow, oh).is_err());
    }

    #[test]
    fn e1_decode_uses_fir_bilinear_and_scales_to_even_dimensions() {
        let mut src = RgbaImage::new(300, 200);
        for (x, y, px) in src.enumerate_pixels_mut() {
            *px = image::Rgba([
                if x < 150 { 240 } else { 20 },
                if y < 100 { 220 } else { 30 },
                100,
                255,
            ]);
        }
        let png = divekit_frame::encode_png_rgba(
            &src,
            divekit_contract::PngCompression::Fast,
            divekit_contract::PngFilter::Sub,
        )
        .expect("encode fast+sub PNG");
        let obs = E1Observation {
            observation_id: 7,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
            image: png,
            monitors: Vec::new(),
            active_window: None,
            pointer: None,
        };
        let decoded = decode_e1_observation_rgba(&obs, 150, 100).expect("FIR E1 decode");
        assert_eq!(decoded.image.dimensions(), (150, 100));
        assert_eq!(decoded.image.get_pixel(10, 10).0, [240, 220, 100, 255]);
        assert_eq!(decoded.image.get_pixel(140, 90).0, [20, 30, 100, 255]);
    }
}
