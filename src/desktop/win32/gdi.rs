//! Win32 resources used by both screen capture and layered windows.

use std::cell::RefCell;
use std::io;
use std::ptr::null_mut;
use std::sync::Mutex;

use windows_sys::Win32::{
    Foundation::POINT,
    Graphics::Gdi::*,
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

use super::{Rect, RgbaImage};

/// One captured cursor sprite in straight (non-premultiplied) RGBA.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorSprite {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    /// Row-major RGBA bytes (`width * height * 4`).
    pub rgba: Vec<u8>,
}

/// Synchronous cursor stamp captured alongside a clean screen frame: physical
/// position, visibility, shape category, and (when visible) the native sprite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorSnapshot {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub kind: String,
    pub sprite: Option<CursorSprite>,
}

impl Default for CursorSnapshot {
    fn default() -> Self {
        Self::hidden()
    }
}

impl CursorSnapshot {
    /// Hidden cursor with no sprite (used when the OS reports no visible cursor
    /// or when a backend provides no cursor source).
    pub fn hidden() -> Self {
        Self {
            visible: false,
            x: 0,
            y: 0,
            kind: "hidden".into(),
            sprite: None,
        }
    }
}

#[derive(Clone)]
struct CachedCursorSprite {
    handle: usize,
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    rgba: Vec<u8>,
}

impl CachedCursorSprite {
    fn to_sprite(&self) -> CursorSprite {
        CursorSprite {
            width: self.width,
            height: self.height,
            hotspot_x: self.hotspot_x,
            hotspot_y: self.hotspot_y,
            rgba: self.rgba.clone(),
        }
    }
}

static CURSOR_SPRITE_CACHE: Mutex<Vec<CachedCursorSprite>> = Mutex::new(Vec::new());
const CURSOR_SPRITE_CACHE_LIMIT: usize = 4;

fn classify_cursor(hcursor: HCURSOR) -> String {
    let candidates: [(windows_sys::core::PCWSTR, &str); 14] = [
        (IDC_ARROW, "arrow"),
        (IDC_IBEAM, "ibeam"),
        (IDC_HAND, "hand"),
        (IDC_CROSS, "cross"),
        (IDC_WAIT, "wait"),
        (IDC_SIZEALL, "size_all"),
        (IDC_SIZENWSE, "size_nwse"),
        (IDC_SIZENESW, "size_nesw"),
        (IDC_SIZENS, "size_ns"),
        (IDC_SIZEWE, "size_we"),
        (IDC_NO, "no"),
        (IDC_HELP, "help"),
        (IDC_UPARROW, "up_arrow"),
        (IDC_APPSTARTING, "app_starting"),
    ];
    for (resource, name) in candidates {
        // SAFETY: LoadCursorW only reads a system cursor resource for a null instance.
        let loaded = unsafe { LoadCursorW(std::ptr::null_mut(), resource) };
        if !loaded.is_null() && loaded == hcursor {
            return name.into();
        }
    }
    "custom".into()
}

fn bitmap_extent(hbm: HBITMAP) -> Option<(u32, u32)> {
    if hbm.is_null() {
        return None;
    }
    let mut bitmap = BITMAP::default();
    // SAFETY: `hbm` is a live bitmap handle from GetIconInfo and `bitmap` is a
    // valid out-structure of the requested size.
    let copied = unsafe {
        GetObjectW(
            hbm,
            size_of::<BITMAP>() as i32,
            (&raw mut bitmap).cast(),
        )
    };
    if copied == 0 || bitmap.bmWidth <= 0 || bitmap.bmHeight <= 0 {
        return None;
    }
    Some((bitmap.bmWidth as u32, bitmap.bmHeight as u32))
}

/// Resolves the native cursor icon dimensions from its `ICONINFO` bitmaps,
/// falling back to the system cursor metrics when no bitmap extent is readable.
fn cursor_native_dimensions(icon_info: &ICONINFO) -> (u32, u32) {
    if let Some((width, height)) = bitmap_extent(icon_info.hbmColor) {
        return (width, height);
    }
    if let Some((width, height)) = bitmap_extent(icon_info.hbmMask) {
        // A monochrome cursor stores AND and XOR masks stacked vertically.
        let actual_height = if icon_info.hbmColor.is_null() && height >= 2 && height % 2 == 0 {
            height / 2
        } else {
            height
        };
        return (width, actual_height.max(1));
    }
    // SAFETY: GetSystemMetrics only reads integer system metrics.
    let (sys_w, sys_h) = unsafe { (GetSystemMetrics(SM_CXCURSOR), GetSystemMetrics(SM_CYCURSOR)) };
    (
        u32::try_from(sys_w).ok().filter(|w| *w > 0).unwrap_or(32),
        u32::try_from(sys_h).ok().filter(|h| *h > 0).unwrap_or(32),
    )
}

fn render_cursor_on_bg(hcursor: HCURSOR, bg_byte: u8, width: u32, height: u32) -> Option<Vec<u8>> {
    let byte_len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: every GDI handle is checked before use and released before return.
    unsafe {
        let screen_dc = GetDC(null_mut());
        if screen_dc.is_null() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_null() {
            ReleaseDC(null_mut(), screen_dc);
            return None;
        }
        let mut bits: *mut std::ffi::c_void = null_mut();
        let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if dib.is_null() || bits.is_null() {
            DeleteDC(mem_dc);
            ReleaseDC(null_mut(), screen_dc);
            return None;
        }
        let old = SelectObject(mem_dc, dib);
        let slice = std::slice::from_raw_parts_mut(bits.cast::<u8>(), byte_len);
        slice.fill(bg_byte);
        let _ = DrawIconEx(mem_dc, 0, 0, hcursor, 0, 0, 0, null_mut(), DI_NORMAL);
        let out = slice.to_vec();
        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(null_mut(), screen_dc);
        Some(out)
    }
}

fn rasterize_cursor_sprite(hcursor: HCURSOR, _handle: usize) -> Option<CursorSprite> {
    if hcursor.is_null() {
        return None;
    }
    let mut icon_info = ICONINFO {
        fIcon: 0,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: null_mut(),
        hbmColor: null_mut(),
    };
    let mut hotspot = (0, 0);
    let got_info = unsafe { GetIconInfo(hcursor, &mut icon_info) } != 0;
    let (width, height) = if got_info {
        hotspot = (icon_info.xHotspot as i32, icon_info.yHotspot as i32);
        cursor_native_dimensions(&icon_info)
    } else {
        cursor_native_dimensions(&icon_info)
    };
    if got_info {
        // SAFETY: GDI bitmaps produced by GetIconInfo are owned by the caller.
        unsafe {
            if !icon_info.hbmMask.is_null() {
                let _ = DeleteObject(icon_info.hbmMask);
            }
            if !icon_info.hbmColor.is_null() {
                let _ = DeleteObject(icon_info.hbmColor);
            }
        }
    }
    let (hotspot_x, hotspot_y) = hotspot;
    let on_black = render_cursor_on_bg(hcursor, 0, width, height)?;
    let on_white = render_cursor_on_bg(hcursor, 255, width, height)?;
    let byte_len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    let mut rgba = vec![0u8; byte_len];
    for idx in (0..rgba.len()).step_by(4) {
        let (bb, bg, br) = (on_black[idx], on_black[idx + 1], on_black[idx + 2]);
        let (wb, wg, wr) = (on_white[idx], on_white[idx + 1], on_white[idx + 2]);
        if bb == 0 && bg == 0 && br == 0 && wb == 255 && wg == 255 && wr == 255 {
            continue;
        }
        // Inverted XOR cursor pixels (for example an I-beam) render white on
        // black and black on white; keep them as a solid dark mark.
        if bb > 200 && wb < 55 {
            rgba[idx] = 20;
            rgba[idx + 1] = 20;
            rgba[idx + 2] = 20;
            rgba[idx + 3] = 255;
            continue;
        }
        let diff = ((wb as i16 - bb as i16).abs())
            .max((wg as i16 - bg as i16).abs())
            .max((wr as i16 - br as i16).abs()) as u32;
        let alpha = 255u32.saturating_sub(diff);
        if alpha == 0 {
            continue;
        }
        let unpremultiply = |channel: u8| -> u8 {
            (((u32::from(channel) * 255 + alpha / 2) / alpha).min(255)) as u8
        };
        rgba[idx] = unpremultiply(br);
        rgba[idx + 1] = unpremultiply(bg);
        rgba[idx + 2] = unpremultiply(bb);
        rgba[idx + 3] = alpha as u8;
    }
    Some(CursorSprite {
        width,
        height,
        hotspot_x,
        hotspot_y,
        rgba,
    })
}

fn cached_cursor_sprite(hcursor: HCURSOR, handle: usize) -> Option<CursorSprite> {
    if let Some(cached) = CURSOR_SPRITE_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|sprite| sprite.handle == handle)
    {
        return Some(cached.to_sprite());
    }
    let sprite = rasterize_cursor_sprite(hcursor, handle)?;
    let cached = CachedCursorSprite {
        handle,
        width: sprite.width,
        height: sprite.height,
        hotspot_x: sprite.hotspot_x,
        hotspot_y: sprite.hotspot_y,
        rgba: sprite.rgba.clone(),
    };
    let mut cache = CURSOR_SPRITE_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = cache.iter_mut().find(|entry| entry.handle == handle) {
        *existing = cached;
    } else {
        if cache.len() >= CURSOR_SPRITE_CACHE_LIMIT {
            cache.remove(0);
        }
        cache.push(cached);
    }
    Some(sprite)
}

/// Captures the current OS cursor position, visibility, shape category, and a
/// cached straight-RGBA sprite for the visible cursor handle.
pub fn capture_cursor_snapshot() -> CursorSnapshot {
    let _pixels = match PhysicalPixels::enter() {
        Ok(pixels) => pixels,
        Err(_) => return CursorSnapshot::hidden(),
    };
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        flags: 0,
        hCursor: null_mut(),
        ptScreenPos: POINT { x: 0, y: 0 },
    };
    // SAFETY: cbSize is initialized and info is valid writable memory.
    let ok = unsafe { GetCursorInfo(&mut info) };
    if ok == 0 || (info.flags & CURSOR_SHOWING) == 0 || info.hCursor.is_null() {
        return CursorSnapshot {
            visible: false,
            x: info.ptScreenPos.x,
            y: info.ptScreenPos.y,
            kind: "hidden".into(),
            sprite: None,
        };
    }
    let handle = info.hCursor as usize;
    let kind = classify_cursor(info.hCursor);
    let sprite = cached_cursor_sprite(info.hCursor, handle);
    CursorSnapshot {
        visible: true,
        x: info.ptScreenPos.x,
        y: info.ptScreenPos.y,
        kind,
        sprite,
    }
}

#[cfg(feature = "byok")]
fn composite_native_sprite(
    image: &mut RgbaImage,
    sprite: &CursorSprite,
    rel_x: f64,
    rel_y: f64,
    scale_x: f64,
    scale_y: f64,
) {
    if sprite.width == 0
        || sprite.height == 0
        || sprite.rgba.len() < (sprite.width * sprite.height * 4) as usize
    {
        return;
    }
    let dst_w = (f64::from(sprite.width) * scale_x).round().max(1.0) as i64;
    let dst_h = (f64::from(sprite.height) * scale_y).round().max(1.0) as i64;
    let dst_x0 = rel_x.round() as i64
        - (f64::from(sprite.hotspot_x) * scale_x).round() as i64;
    let dst_y0 = rel_y.round() as i64
        - (f64::from(sprite.hotspot_y) * scale_y).round() as i64;
    let image_w = i64::from(image.width());
    let image_h = i64::from(image.height());
    // Clip iteration to the delivered image so extreme zoom scales never
    // allocate or iterate over off-screen marker pixels.
    let dy_start = (-dst_y0).max(0);
    let dy_end = dst_h.min(image_h.saturating_sub(dst_y0).max(0));
    let dx_start = (-dst_x0).max(0);
    let dx_end = dst_w.min(image_w.saturating_sub(dst_x0).max(0));
    if dy_start >= dy_end || dx_start >= dx_end {
        return;
    }
    for dy in dy_start..dy_end {
        let py = dst_y0 + dy;
        let sy = ((dy as u64 * u64::from(sprite.height)) / dst_h as u64)
            .min(u64::from(sprite.height - 1)) as usize;
        for dx in dx_start..dx_end {
            let px = dst_x0 + dx;
            let sx = ((dx as u64 * u64::from(sprite.width)) / dst_w as u64)
                .min(u64::from(sprite.width - 1)) as usize;
            let s_off = (sy * sprite.width as usize + sx) * 4;
            let sa = u32::from(sprite.rgba[s_off + 3]);
            if sa == 0 {
                continue;
            }
            let dest = image.get_pixel_mut(px as u32, py as u32);
            if sa == 255 {
                dest.0 = [
                    sprite.rgba[s_off],
                    sprite.rgba[s_off + 1],
                    sprite.rgba[s_off + 2],
                    255,
                ];
            } else {
                let inv = 255 - sa;
                for channel in 0..3 {
                    let src = u32::from(sprite.rgba[s_off + channel]);
                    let dst = u32::from(dest.0[channel]);
                    dest.0[channel] = ((src * sa + dst * inv + 127) / 255) as u8;
                }
                dest.0[3] = 255;
            }
        }
    }
}

#[cfg(feature = "byok")]
const HIGH_CONTRAST_ARROW: [&str; 16] = [
    "#...............",
    "##..............",
    "###.............",
    "####............",
    "#####...........",
    "######..........",
    "#######.........",
    "########........",
    "#########.......",
    "##########......",
    "###########.....",
    "########........",
    "####............",
    "###.............",
    "##..............",
    "#...............",
];

#[cfg(feature = "byok")]
struct HighContrastMarker<'a> {
    sprite: Option<&'a CursorSprite>,
    dst_w: i64,
    dst_h: i64,
    x0: i64,
    y0: i64,
}

#[cfg(feature = "byok")]
impl HighContrastMarker<'_> {
    fn is_core(&self, dx: i64, dy: i64) -> bool {
        if dx < 0 || dy < 0 || dx >= self.dst_w || dy >= self.dst_h {
            return false;
        }
        if let Some(sprite) = self.sprite {
            let sx = ((dx as u64 * u64::from(sprite.width)) / self.dst_w as u64)
                .min(u64::from(sprite.width - 1)) as usize;
            let sy = ((dy as u64 * u64::from(sprite.height)) / self.dst_h as u64)
                .min(u64::from(sprite.height - 1)) as usize;
            return sprite.rgba[(sy * sprite.width as usize + sx) * 4 + 3] > 16;
        }
        let src_w = HIGH_CONTRAST_ARROW[0].len() as u64;
        let src_h = HIGH_CONTRAST_ARROW.len() as u64;
        let sx = ((dx as u64 * src_w) / self.dst_w as u64).min(src_w - 1) as usize;
        let sy = ((dy as u64 * src_h) / self.dst_h as u64).min(src_h - 1) as usize;
        HIGH_CONTRAST_ARROW[sy].as_bytes()[sx] == b'#'
    }
}

#[cfg(feature = "byok")]
fn composite_high_contrast_marker(
    image: &mut RgbaImage,
    sprite: Option<&CursorSprite>,
    rel_x: f64,
    rel_y: f64,
    scale_x: f64,
    scale_y: f64,
) {
    let usable_sprite = sprite.filter(|s| {
        s.width > 0
            && s.height > 0
            && s.rgba.len() >= (s.width * s.height * 4) as usize
            && s.rgba.chunks_exact(4).any(|pixel| pixel[3] > 16)
    });
    let marker = if let Some(sprite) = usable_sprite {
        HighContrastMarker {
            sprite: Some(sprite),
            dst_w: (f64::from(sprite.width) * scale_x).round().max(1.0) as i64,
            dst_h: (f64::from(sprite.height) * scale_y).round().max(1.0) as i64,
            x0: rel_x.round() as i64
                - (f64::from(sprite.hotspot_x) * scale_x).round() as i64,
            y0: rel_y.round() as i64
                - (f64::from(sprite.hotspot_y) * scale_y).round() as i64,
        }
    } else {
        let src_w = HIGH_CONTRAST_ARROW[0].len() as u32;
        let src_h = HIGH_CONTRAST_ARROW.len() as u32;
        HighContrastMarker {
            sprite: None,
            dst_w: (f64::from(src_w) * scale_x).round().max(1.0) as i64,
            dst_h: (f64::from(src_h) * scale_y).round().max(1.0) as i64,
            x0: rel_x.round() as i64,
            y0: rel_y.round() as i64,
        }
    };
    let image_w = i64::from(image.width());
    let image_h = i64::from(image.height());
    let px_start = marker.x0.saturating_sub(1).max(0);
    let px_end = marker
        .x0
        .saturating_add(marker.dst_w)
        .saturating_add(1)
        .min(image_w);
    let py_start = marker.y0.saturating_sub(1).max(0);
    let py_end = marker
        .y0
        .saturating_add(marker.dst_h)
        .saturating_add(1)
        .min(image_h);
    if px_start >= px_end || py_start >= py_end {
        return;
    }
    for py in py_start..py_end {
        let py_off = py - marker.y0;
        for px in px_start..px_end {
            let px_off = px - marker.x0;
            if marker.is_core(px_off, py_off) {
                image.get_pixel_mut(px as u32, py as u32).0 = [255, 255, 255, 255];
            } else {
                let mut touches_core = false;
                'neighbors: for oy in -1..=1 {
                    for ox in -1..=1 {
                        if (ox != 0 || oy != 0)
                            && marker.is_core(px_off + ox, py_off + oy)
                        {
                            touches_core = true;
                            break 'neighbors;
                        }
                    }
                }
                if touches_core {
                    image.get_pixel_mut(px as u32, py as u32).0 = [0, 0, 0, 255];
                }
            }
        }
    }
}

/// Composites the cursor onto an already-rendered, mutable view raster copy.
///
/// Coordinates are mapped from physical desktop pixels into `roi`'s delivered
/// raster (which may be scaled); the sprite is offset by its scaled hotspot and
/// clipped at image boundaries without clamping the hotspot. `Off`, hidden
/// cursors, empty images, and out-of-ROI cursors leave the raster untouched.
#[cfg(feature = "byok")]
pub fn composite_cursor_rgba(
    image: &mut RgbaImage,
    roi: Rect,
    cursor: &CursorSnapshot,
    mode: cua_contract::CursorCompositionMode,
) {
    use cua_contract::CursorCompositionMode;
    if matches!(mode, CursorCompositionMode::Off)
        || !cursor.visible
        || image.width() == 0
        || image.height() == 0
        || roi.width == 0
        || roi.height == 0
    {
        return;
    }
    let scale_x = f64::from(image.width()) / f64::from(roi.width);
    let scale_y = f64::from(image.height()) / f64::from(roi.height);
    let rel_x = f64::from(cursor.x - roi.x) * scale_x;
    let rel_y = f64::from(cursor.y - roi.y) * scale_y;
    match mode {
        CursorCompositionMode::Off => {}
        CursorCompositionMode::Native => {
            if let Some(sprite) = &cursor.sprite {
                composite_native_sprite(image, sprite, rel_x, rel_y, scale_x, scale_y);
            }
        }
        CursorCompositionMode::HighContrast => {
            composite_high_contrast_marker(
                image,
                cursor.sprite.as_ref(),
                rel_x,
                rel_y,
                scale_x,
                scale_y,
            );
        }
    }
}

// Tokio workers can be reused for unrelated code. Never change the process
// DPI policy or leave a different awareness context on the calling thread.
pub struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

impl PhysicalPixels {
    pub fn enter() -> io::Result<Self> {
        // SAFETY: SetThreadDpiAwarenessContext accepts any DPI_AWARENESS_CONTEXT and returns the
        // previous context (null on failure), which is stored and restored when this guard drops.
        let previous = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(previous))
    }

    pub(crate) fn cursor(&self) -> io::Result<POINT> {
        let mut point = POINT::default();
        // SAFETY: `point` is a valid out-pointer for the duration of the call.
        if unsafe { GetPhysicalCursorPos(&mut point) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(point)
    }

    pub(crate) fn workspace(&self) -> io::Result<Rect> {
        // SAFETY: GetSystemMetrics only reads integer desktop metrics and takes no pointers.
        unsafe {
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if width <= 0 || height <= 0 {
                return Err(io::Error::other(
                    "GetSystemMetrics(SM_CXVIRTUALSCREEN/SM_CYVIRTUALSCREEN)",
                ));
            }
            Ok(Rect {
                x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                width: width as u32,
                height: height as u32,
            })
        }
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        // SAFETY: self.0 is the previous thread DPI context returned by enter() on this thread,
        // so restoring it balances the matching SetThreadDpiAwarenessContext call.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

fn dib_len(width: u32, height: u32) -> io::Result<usize> {
    width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&len| len > 0 && len <= i32::MAX as u32)
        .map(|len| len as usize)
        .ok_or_else(|| io::Error::other("Invalid DIB size"))
}

// A 32-bit top-down DIB has one tightly packed row per scanline. The screen
// and memory contexts and selected bitmap are all local to the owning thread.
pub(crate) struct Dib {
    screen: HDC,
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    len: usize,
    pub(crate) size: (u32, u32),
}

impl Dib {
    pub(crate) fn new(width: u32, height: u32) -> io::Result<Self> {
        let len = dib_len(width, height)?;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: every created DC/bitmap/previous-object handle is null-checked before use and
        // released in Drop; the BITMAPINFO layout matches the requested 32-bit top-down DIB.
        unsafe {
            let mut dib = Self {
                screen: GetDC(null_mut()),
                dc: null_mut(),
                bitmap: null_mut(),
                previous: null_mut(),
                bits: null_mut(),
                len,
                size: (width, height),
            };
            if dib.screen.is_null() {
                return Err(io::Error::last_os_error());
            }
            dib.dc = CreateCompatibleDC(dib.screen);
            if dib.dc.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut bits = null_mut();
            dib.bitmap = CreateDIBSection(dib.screen, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if dib.bitmap.is_null() || bits.is_null() {
                return Err(io::Error::last_os_error());
            }
            dib.bits = bits.cast();
            dib.previous = SelectObject(dib.dc, dib.bitmap);
            if dib.previous.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(dib)
        }
    }

    /// BitBlt `width x height` from `source` at `(x, y)` into this DIB and
    /// complete the copy before returning, so CPU reads see current pixels.
    fn blit_from(&self, source: HDC, x: i32, y: i32, width: u32, height: u32) -> io::Result<()> {
        // SAFETY: self.dc and source are live DCs on the owning thread, the DIB was created for
        // width x height, and GdiFlush guarantees the blit finished before CPU access to bits.
        unsafe {
            if BitBlt(
                self.dc,
                0,
                0,
                width as i32,
                height as i32,
                source,
                x,
                y,
                SRCCOPY | CAPTUREBLT,
            ) == 0
                || GdiFlush() == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Copy the flushed BGRA pixels into an owned opaque RGBA raster in one pass.
    fn read_rgba(&self, width: u32, height: u32) -> io::Result<RgbaImage> {
        if (width, height) != self.size {
            return Err(io::Error::other("DIB dimensions do not match the capture bounds"));
        }
        // SAFETY: self.bits points to this Dib's DIBSection buffer of self.len bytes, the blit
        // that filled it has completed, and &self prevents concurrent uploads.
        let source = unsafe { std::slice::from_raw_parts(self.bits, self.len) };
        let mut data = Vec::<u8>::with_capacity(self.len);
        bgra_to_opaque_rgba_into(source, &mut data);
        RgbaImage::from_raw(width, height, data).ok_or_else(|| io::Error::other("Invalid DIB dimensions"))
    }

    /// Copy tiny-skia's premultiplied RGBA into GDI's premultiplied BGRA.
    #[cfg(all(feature = "byok", feature = "i18n"))]
    pub(crate) fn upload_rects(&mut self, rgba: &[u8], damage: &[Rect]) -> io::Result<Option<(HDC, Rect)>> {
        use super::win32_plan::{copy_bgra, dirty_union};
        if rgba.len() != self.len {
            return Err(io::Error::other("DIB dimensions do not match the surface"));
        }
        // SAFETY: self.bits points to this Dib's DIBSection buffer of self.len bytes; &mut self
        // guarantees exclusive access for the duration of the upload.
        let dst = unsafe { std::slice::from_raw_parts_mut(self.bits, self.len) };
        let (width, height) = self.size;
        Ok(dirty_union(width, height, damage, |r| copy_bgra(dst, rgba, width, r)).map(|r| (self.dc, r)))
    }

    pub(super) fn capture(bounds: Rect) -> io::Result<RgbaImage> {
        let _pixels = PhysicalPixels::enter()?;
        capture_with_cache(bounds, |dib| {
            dib.blit_from(dib.screen, bounds.x, bounds.y, bounds.width, bounds.height)?;
            dib.read_rgba(bounds.width, bounds.height)
        })
    }
}

/// Convert packed BGRA/BGRX pixels into opaque RGBA (`alpha = 255`) into `out`,
/// reusing `out`'s existing capacity without zero-initializing the spare buffer.
pub(crate) fn bgra_to_opaque_rgba_into(bgra: &[u8], out: &mut Vec<u8>) {
    let pixel_bytes = bgra.len() - (bgra.len() % 4);
    out.clear();
    out.reserve(pixel_bytes);
    let pixels = bgra[..pixel_bytes].as_chunks::<4>().0;
    {
        let spare = &mut out.spare_capacity_mut()[..pixel_bytes];
        for (dst, pixel) in spare.as_chunks_mut::<4>().0.iter_mut().zip(pixels) {
            dst[0].write(pixel[2]);
            dst[1].write(pixel[1]);
            dst[2].write(pixel[0]);
            dst[3].write(u8::MAX);
        }
    }
    // SAFETY: `spare` covers all `pixel_bytes` (a multiple of four) and the loop above
    // initialized every byte of each pixel before exposing the vector length.
    unsafe { out.set_len(pixel_bytes) };
}

// GDI handles are thread-local. Blocking workers can rotate across a primary 4K
// monitor, secondary portrait monitor, full virtual desktop, and passive ROI
// captures, so keep a 4-slot MRU cache on the owning thread and release handles
// when that thread exits.
const CAPTURE_DIB_SLOTS: usize = 4;

thread_local! {
    static CAPTURE_DIBS: RefCell<[Option<Dib>; CAPTURE_DIB_SLOTS]> =
        const { RefCell::new([None, None, None, None]) };
}

fn take_capture_dib(width: u32, height: u32) -> io::Result<(Dib, bool)> {
    dib_len(width, height)?;
    let cached = CAPTURE_DIBS.with(|slots| {
        let mut slots = slots.borrow_mut();
        let idx = slots
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|d| d.size == (width, height)))?;
        let dib = slots[idx].take();
        slots[idx..].rotate_left(1);
        dib
    });
    if let Some(dib) = cached {
        return Ok((dib, true));
    }
    Ok((Dib::new(width, height)?, false))
}

fn store_capture_dib(dib: Dib) {
    CAPTURE_DIBS.with(|slots| {
        let mut slots = slots.borrow_mut();
        if let Some(dup) = slots
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|d| d.size == dib.size))
        {
            slots[dup] = None;
            slots[dup..].rotate_left(1);
        }
        slots.rotate_right(1);
        slots[0] = Some(dib);
    });
}

fn capture_with_cache(bounds: Rect, mut capture: impl FnMut(&Dib) -> io::Result<RgbaImage>) -> io::Result<RgbaImage> {
    let (dib, reused) = take_capture_dib(bounds.width, bounds.height)?;
    match capture(&dib) {
        Ok(image) => {
            store_capture_dib(dib);
            Ok(image)
        }
        Err(_) if reused => {
            // A cached screen DC can go stale after display topology or device
            // changes. Drop it and retry once with fresh handles so later
            // captures recover; never return the previous frame's pixels.
            drop(dib);
            let fresh = Dib::new(bounds.width, bounds.height)?;
            let image = capture(&fresh)?;
            store_capture_dib(fresh);
            Ok(image)
        }
        Err(error) => Err(error),
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        // SAFETY: every non-null handle was created on this thread in Dib::new and is released
        // exactly once here; null handles from a partially failed construction are skipped.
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
            if !self.screen.is_null() {
                ReleaseDC(null_mut(), self.screen);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::mpsc;

    use super::*;

    fn bounds(width: u32, height: u32) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    fn clear_capture_dib() {
        CAPTURE_DIBS.with(|slots| {
            let mut slots = slots.borrow_mut();
            for slot in slots.iter_mut() {
                slot.take();
            }
        });
    }

    fn write_bgra(dib: &mut Dib, pattern: &[[u8; 4]]) {
        assert_eq!(pattern.len() * 4, dib.len);
        // SAFETY: dib.bits points to dib.len bytes owned by this live DIBSection.
        let pixels = unsafe { std::slice::from_raw_parts_mut(dib.bits, dib.len) };
        for (dst, src) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(pattern) {
            *dst = *src;
        }
    }

    fn bitmap_is_live(bitmap: HBITMAP) -> bool {
        let mut info = BITMAP::default();
        // SAFETY: the pointer and byte count match the BITMAP out-structure; GDI fills it only
        // when `bitmap` names a live bitmap handle.
        unsafe {
            windows_sys::Win32::Graphics::Gdi::GetObjectW(
                bitmap,
                std::mem::size_of::<BITMAP>() as i32,
                (&raw mut info).cast(),
            ) != 0
        }
    }

    #[test]
    fn capture_dib_cache_reuses_same_thread_handles_and_rebuilds_on_resize() {
        clear_capture_dib();
        assert!(take_capture_dib(0, 4).is_err());
        assert!(take_capture_dib(u32::MAX, u32::MAX).is_err());

        let (first, reused) = take_capture_dib(4, 4).unwrap();
        assert!(!reused);
        assert_eq!(first.size, (4, 4));
        assert_eq!(first.len, 4 * 4 * 4);
        assert!(bitmap_is_live(first.bitmap));
        let first_bitmap = first.bitmap;
        store_capture_dib(first);

        let (second, reused) = take_capture_dib(4, 4).unwrap();
        assert!(reused);
        assert_eq!(second.bitmap, first_bitmap);
        store_capture_dib(second);

        let (third, reused) = take_capture_dib(8, 8).unwrap();
        assert!(!reused);
        assert_eq!(third.size, (8, 8));
        assert_eq!(third.len, 8 * 8 * 4);
        assert!(bitmap_is_live(third.bitmap));
        let third_bitmap = third.bitmap;
        store_capture_dib(third);

        // 4-slot MRU cache keeps up to 4 distinct capture sizes live simultaneously
        // (e.g. primary 4K, secondary portrait, full virtual desktop, passive ROI).
        assert!(
            bitmap_is_live(first_bitmap),
            "4-slot cache must keep prior size live when second size is stored"
        );
        let (third_size, reused) = take_capture_dib(12, 12).unwrap();
        assert!(!reused);
        let third_size_bitmap = third_size.bitmap;
        store_capture_dib(third_size);

        let (fourth_size, reused) = take_capture_dib(16, 16).unwrap();
        assert!(!reused);
        let fourth_size_bitmap = fourth_size.bitmap;
        store_capture_dib(fourth_size);

        // All 4 distinct sizes must hit cache without reallocating.
        for (dims, expected_bitmap) in [
            ((4, 4), first_bitmap),
            ((8, 8), third_bitmap),
            ((12, 12), third_size_bitmap),
            ((16, 16), fourth_size_bitmap),
        ] {
            let (hit, reused) = take_capture_dib(dims.0, dims.1).unwrap();
            assert!(reused, "4-slot MRU must hit cached size {dims:?}");
            assert_eq!(hit.bitmap, expected_bitmap);
            store_capture_dib(hit);
        }

        // Storing a 5th distinct size evicts the LRU slot ((4, 4)) and frees its GDI handle.
        let (fifth, reused) = take_capture_dib(20, 20).unwrap();
        assert!(!reused);
        let fifth_bitmap = fifth.bitmap;
        store_capture_dib(fifth);
        assert!(
            !bitmap_is_live(first_bitmap),
            "evicting the LRU slot on a 5th size must release its prior GDI handles"
        );
        assert!(bitmap_is_live(third_bitmap));
        assert!(bitmap_is_live(third_size_bitmap));
        assert!(bitmap_is_live(fourth_size_bitmap));
        assert!(bitmap_is_live(fifth_bitmap));

        clear_capture_dib();
        assert!(
            !bitmap_is_live(third_bitmap)
                && !bitmap_is_live(third_size_bitmap)
                && !bitmap_is_live(fourth_size_bitmap)
                && !bitmap_is_live(fifth_bitmap),
            "clearing the cache must release all retained handles"
        );
    }

    #[test]
    fn bgra_to_opaque_rgba_into_converts_and_reuses_capacity() {
        let bgra = [10u8, 20, 30, 0, 40, 50, 60, 128];
        let mut out = Vec::with_capacity(64);
        let cap_before = out.capacity();
        bgra_to_opaque_rgba_into(&bgra, &mut out);
        assert_eq!(out, vec![30, 20, 10, 255, 60, 50, 40, 255]);
        assert_eq!(out.capacity(), cap_before);
    }

    #[test]
    fn capture_dib_cache_is_thread_local_and_released_when_worker_exits() {
        clear_capture_dib();
        let (parent, reused) = take_capture_dib(4, 4).unwrap();
        assert!(!reused);
        let parent_bitmap = parent.bitmap;
        store_capture_dib(parent);

        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let (dib, reused) = take_capture_dib(4, 4).unwrap();
            assert!(!reused);
            let bitmap = dib.bitmap.expose_provenance();
            store_capture_dib(dib);
            ready_tx.send(bitmap).unwrap();
            release_rx.recv().unwrap();
        });
        let worker_bitmap = std::ptr::with_exposed_provenance_mut::<std::ffi::c_void>(ready_rx.recv().unwrap());
        {
            let (same_thread, reused) = take_capture_dib(4, 4).unwrap();
            assert!(reused);
            assert_eq!(same_thread.bitmap, parent_bitmap);
            store_capture_dib(same_thread);
        }
        assert_ne!(
            worker_bitmap, parent_bitmap,
            "each thread must own distinct GDI handles"
        );
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(
            !bitmap_is_live(worker_bitmap),
            "worker thread exit must release its cached DIB"
        );
        clear_capture_dib();
        assert!(!bitmap_is_live(parent_bitmap));
    }

    #[test]
    fn reused_capture_dib_blits_current_pixels_instead_of_returning_stale_frame() {
        clear_capture_dib();
        let target = bounds(4, 4);
        let mut source = Dib::new(4, 4).unwrap();
        let pattern_a: Vec<[u8; 4]> = (0..16).map(|i| [i as u8, 0x10, 0x20 + i as u8, 0x7f]).collect();
        write_bgra(&mut source, &pattern_a);
        let seen = RefCell::new(Vec::new());
        let first = capture_with_cache(target, |dib| {
            seen.borrow_mut().push(dib.bitmap);
            dib.blit_from(source.dc, 0, 0, target.width, target.height)?;
            dib.read_rgba(target.width, target.height)
        })
        .unwrap();
        let expected_a: Vec<[u8; 4]> = pattern_a
            .iter()
            .map(|&[blue, green, red, _]| [red, green, blue, 0xff])
            .collect();
        assert_eq!(first.as_raw().as_chunks::<4>().0, expected_a.as_slice());

        let pattern_b: Vec<[u8; 4]> = (0..16).map(|i| [0xa0 + i as u8, 0x00, 0xf0 - i as u8, 0x00]).collect();
        write_bgra(&mut source, &pattern_b);
        let second = capture_with_cache(target, |dib| {
            seen.borrow_mut().push(dib.bitmap);
            dib.blit_from(source.dc, 0, 0, target.width, target.height)?;
            dib.read_rgba(target.width, target.height)
        })
        .unwrap();
        let expected_b: Vec<[u8; 4]> = pattern_b
            .iter()
            .map(|&[blue, green, red, _]| [red, green, blue, 0xff])
            .collect();
        assert_eq!(second.as_raw().as_chunks::<4>().0, expected_b.as_slice());
        assert_ne!(
            first.as_raw(),
            second.as_raw(),
            "reused DIB must still BitBlt fresh pixels"
        );
        let handles = seen.borrow();
        assert_eq!(handles.len(), 2);
        assert_eq!(handles[0], handles[1], "same-thread captures must reuse the cached DIB");
        drop(handles);
        clear_capture_dib();
    }

    #[test]
    fn stale_cached_dib_failure_rebuilds_once_and_failed_capture_is_not_cached() {
        clear_capture_dib();
        let target = bounds(2, 2);
        let _ = capture_with_cache(target, |_| Ok(RgbaImage::from_raw(2, 2, vec![1; 16]).unwrap())).unwrap();
        let stale_bitmap = CAPTURE_DIBS
            .with(|slots| slots.borrow()[0].as_ref().map(|dib| dib.bitmap))
            .unwrap();
        let attempts = Cell::new(0);
        let handles = RefCell::new(Vec::new());
        let image = capture_with_cache(target, |dib| {
            attempts.set(attempts.get() + 1);
            handles.borrow_mut().push(dib.bitmap);
            if dib.bitmap == stale_bitmap {
                Err(io::Error::other("stale screen DC"))
            } else {
                Ok(RgbaImage::from_raw(2, 2, vec![2; 16]).unwrap())
            }
        })
        .unwrap();
        assert_eq!(attempts.get(), 2);
        assert_eq!(image.as_raw(), &vec![2u8; 16]);
        let recovered_bitmap = {
            let handles = handles.borrow();
            assert_eq!(handles.len(), 2);
            assert_eq!(handles[0], stale_bitmap);
            assert_ne!(handles[1], stale_bitmap);
            handles[1]
        };
        assert!(!bitmap_is_live(stale_bitmap), "stale cached handles must be released");
        assert!(bitmap_is_live(recovered_bitmap));
        let (reused_dib, reused) = take_capture_dib(2, 2).unwrap();
        assert!(reused);
        assert_eq!(reused_dib.bitmap, recovered_bitmap);
        store_capture_dib(reused_dib);

        // A failure on newly created handles is reported once and never cached.
        clear_capture_dib();
        let fresh_attempts = Cell::new(0);
        let error = capture_with_cache(target, |_dib| {
            fresh_attempts.set(fresh_attempts.get() + 1);
            Err(io::Error::other("capture device unavailable"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "capture device unavailable");
        assert_eq!(fresh_attempts.get(), 1);
        assert!(CAPTURE_DIBS.with(|slots| slots.borrow().iter().all(Option::is_none)));

        // When both a stale cached handle and its replacement fail, the error
        // propagates and no stale handles stay cached for later captures.
        let _ = capture_with_cache(target, |_| Ok(RgbaImage::from_raw(2, 2, vec![4; 16]).unwrap())).unwrap();
        let double_attempts = Cell::new(0);
        let error = capture_with_cache(target, |_| {
            double_attempts.set(double_attempts.get() + 1);
            Err(io::Error::other("screen capture denied"))
        })
        .unwrap_err();
        assert_eq!(double_attempts.get(), 2);
        assert_eq!(error.to_string(), "screen capture denied");
        assert!(CAPTURE_DIBS.with(|slots| slots.borrow().iter().all(Option::is_none)));

        // A later capture still creates fresh handles and succeeds.
        let recovered = capture_with_cache(target, |_| Ok(RgbaImage::from_raw(2, 2, vec![3; 16]).unwrap())).unwrap();
        assert_eq!(recovered.as_raw(), &vec![3u8; 16]);
        clear_capture_dib();
    }
}
