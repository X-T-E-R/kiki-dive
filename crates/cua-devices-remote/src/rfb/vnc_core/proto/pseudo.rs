//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/proto/pseudo.rs`, trimmed to the pseudo-encodings this
//! client advertises (Apple Screen Sharing / Tight / CursorWithAlpha removed).

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::rfb::vnc_core::encodings::DecoderState;
use crate::rfb::vnc_core::error::{Result, VncError};
use crate::rfb::vnc_core::pixel::convert::pixel_to_rgba;
use crate::rfb::vnc_core::pixel::ColourMap;
use crate::rfb::vnc_core::proto::messages::{map_eof, read_exact_vec, Screen};
use crate::rfb::vnc_core::types::{encoding, CursorShape, PixelFormat, Rect};

/// Sanity cap on cursor dimensions (pixels). Real cursors are <= 256x256.
const MAX_CURSOR_AREA: usize = 1 << 20;
const MAX_DESKTOP_NAME_LEN: usize = 64 * 1024;

/// A fully parsed pseudo-encoding rectangle.
#[derive(Debug, Clone)]
pub enum PseudoRect {
    /// Legacy DesktopSize (-223). The caller MUST follow this with a
    /// non-incremental FramebufferUpdateRequest (and never do so for -308).
    DesktopSize {
        width: u16,
        height: u16,
    },
    /// ExtendedDesktopSize (-308). `reason`: 0 = server, 1 = this client,
    /// 2 = another client. `status` is meaningful only when reason == 1
    /// (0 ok, 1 prohibited, 2 out of resources, 3 invalid layout, 4 forwarded).
    ExtendedDesktopSize {
        reason: u16,
        status: u16,
        width: u16,
        height: u16,
        screens: Vec<Screen>,
    },
    DesktopName(String),
    LastRect,
    Cursor(CursorShape),
    /// QEMU LED state bitmask (bit0 CapsLock, bit1 NumLock, bit2 ScrollLock).
    LedState(u8),
    /// Capability acks with no payload.
    FenceCapable,
    ContinuousUpdatesCapable,
    QemuExtKeyCapable,
    ExtendedMouseButtonsCapable,
}

/// Whether `enc` is a pseudo-encoding this module handles.
pub fn is_pseudo(enc: i32) -> bool {
    matches!(
        enc,
        encoding::PSEUDO_DESKTOP_SIZE
            | encoding::PSEUDO_EXTENDED_DESKTOP_SIZE
            | encoding::PSEUDO_DESKTOP_NAME
            | encoding::PSEUDO_LAST_RECT
            | encoding::PSEUDO_CURSOR
            | encoding::PSEUDO_X_CURSOR
            | encoding::PSEUDO_FENCE
            | encoding::PSEUDO_CONTINUOUS_UPDATES
            | encoding::PSEUDO_QEMU_LED_STATE
            | encoding::PSEUDO_QEMU_EXT_KEY_EVENT
            | encoding::PSEUDO_EXTENDED_MOUSE_BUTTONS
    )
}

/// Read and interpret one pseudo-encoding rectangle. `pf` is the pixel format
/// currently negotiated for the connection (Cursor payloads use it), and
/// `decoder` supplies the colour map for palette cursors.
pub async fn read_pseudo_rect<R>(
    reader: &mut R,
    rect: Rect,
    enc: i32,
    pf: &PixelFormat,
    decoder: &mut DecoderState,
) -> Result<PseudoRect>
where
    R: AsyncRead + Unpin + Send,
{
    match enc {
        encoding::PSEUDO_DESKTOP_SIZE => Ok(PseudoRect::DesktopSize {
            width: rect.width,
            height: rect.height,
        }),
        encoding::PSEUDO_EXTENDED_DESKTOP_SIZE => {
            let n = reader.read_u8().await.map_err(map_eof)? as usize;
            let mut pad = [0u8; 3];
            reader.read_exact(&mut pad).await.map_err(map_eof)?;
            let mut screens = Vec::with_capacity(n.min(255));
            for _ in 0..n {
                let id = reader.read_u32().await.map_err(map_eof)?;
                let x = reader.read_u16().await.map_err(map_eof)?;
                let y = reader.read_u16().await.map_err(map_eof)?;
                let width = reader.read_u16().await.map_err(map_eof)?;
                let height = reader.read_u16().await.map_err(map_eof)?;
                let flags = reader.read_u32().await.map_err(map_eof)?;
                screens.push(Screen {
                    id,
                    x,
                    y,
                    width,
                    height,
                    flags,
                    // RFB never says which screen is primary.
                    primary: false,
                });
            }
            Ok(PseudoRect::ExtendedDesktopSize {
                reason: rect.x,
                status: rect.y,
                width: rect.width,
                height: rect.height,
                screens,
            })
        }
        encoding::PSEUDO_DESKTOP_NAME => {
            let len = reader.read_u32().await.map_err(map_eof)? as usize;
            if len > MAX_DESKTOP_NAME_LEN {
                return Err(VncError::Protocol(format!(
                    "desktop name length {len} exceeds limit"
                )));
            }
            let bytes = read_exact_vec(reader, len).await?;
            Ok(PseudoRect::DesktopName(
                String::from_utf8_lossy(&bytes).into_owned(),
            ))
        }
        encoding::PSEUDO_LAST_RECT => Ok(PseudoRect::LastRect),
        encoding::PSEUDO_CURSOR => read_rich_cursor(reader, rect, pf, decoder.colour_map()).await,
        encoding::PSEUDO_X_CURSOR => read_x_cursor(reader, rect).await,
        encoding::PSEUDO_FENCE => Ok(PseudoRect::FenceCapable),
        encoding::PSEUDO_CONTINUOUS_UPDATES => Ok(PseudoRect::ContinuousUpdatesCapable),
        encoding::PSEUDO_QEMU_LED_STATE => {
            let state = reader.read_u8().await.map_err(map_eof)?;
            Ok(PseudoRect::LedState(state))
        }
        encoding::PSEUDO_QEMU_EXT_KEY_EVENT => Ok(PseudoRect::QemuExtKeyCapable),
        encoding::PSEUDO_EXTENDED_MOUSE_BUTTONS => Ok(PseudoRect::ExtendedMouseButtonsCapable),
        other => Err(VncError::UnsupportedEncoding(other)),
    }
}

fn check_cursor_bounds(rect: Rect) -> Result<()> {
    if rect.area() > MAX_CURSOR_AREA {
        return Err(VncError::Protocol(format!(
            "cursor {}x{} exceeds sanity limit",
            rect.width, rect.height
        )));
    }
    Ok(())
}

/// Clamp a hotspot coordinate into the cursor image bounds.
fn clamp_hotspot(hotspot: u16, dim: u16) -> u16 {
    if dim == 0 {
        0
    } else {
        hotspot.min(dim - 1)
    }
}

/// RichCursor (-239): `w*h` pixels in the connection format followed by a
/// 1-bit transparency bitmask, one row-padded bit per pixel.
async fn read_rich_cursor<R>(
    reader: &mut R,
    rect: Rect,
    pf: &PixelFormat,
    map: Option<&ColourMap>,
) -> Result<PseudoRect>
where
    R: AsyncRead + Unpin,
{
    check_cursor_bounds(rect)?;
    let w = rect.width as usize;
    let h = rect.height as usize;
    let bpp = pf.bytes_per_pixel().max(1);
    let pixels = read_exact_vec(reader, w * h * bpp).await?;
    let mask_row = w.div_ceil(8);
    let mask = read_exact_vec(reader, mask_row * h).await?;

    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let [r, g, b, _] = pixel_to_rgba(&pixels[i * bpp..(i + 1) * bpp], pf, map);
            let visible = (mask[y * mask_row + x / 8] >> (7 - (x % 8))) & 1 == 1;
            let o = i * 4;
            rgba[o] = r;
            rgba[o + 1] = g;
            rgba[o + 2] = b;
            rgba[o + 3] = if visible { 255 } else { 0 };
        }
    }
    Ok(PseudoRect::Cursor(CursorShape {
        width: rect.width,
        height: rect.height,
        hotspot_x: clamp_hotspot(rect.x, rect.width),
        hotspot_y: clamp_hotspot(rect.y, rect.height),
        pixels: rgba,
    }))
}

/// XCursor (-240): two RGB colours + 1-bit bitmap + 1-bit mask.
async fn read_x_cursor<R>(reader: &mut R, rect: Rect) -> Result<PseudoRect>
where
    R: AsyncRead + Unpin,
{
    check_cursor_bounds(rect)?;
    let w = rect.width as usize;
    let h = rect.height as usize;
    if w * h == 0 {
        return Ok(PseudoRect::Cursor(CursorShape {
            width: 0,
            height: 0,
            hotspot_x: clamp_hotspot(rect.x, rect.width),
            hotspot_y: clamp_hotspot(rect.y, rect.height),
            pixels: Vec::new(),
        }));
    }
    let mut colours = [0u8; 6];
    reader.read_exact(&mut colours).await.map_err(map_eof)?;
    let fg = [colours[0], colours[1], colours[2]];
    let bg = [colours[3], colours[4], colours[5]];
    let row = w.div_ceil(8);
    let bitmap = read_exact_vec(reader, row * h).await?;
    let mask = read_exact_vec(reader, row * h).await?;

    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let bit = |buf: &[u8]| (buf[y * row + x / 8] >> (7 - (x % 8))) & 1 == 1;
            let colour = if bit(&bitmap) { fg } else { bg };
            let o = (y * w + x) * 4;
            rgba[o..o + 3].copy_from_slice(&colour);
            rgba[o + 3] = if bit(&mask) { 255 } else { 0 };
        }
    }
    Ok(PseudoRect::Cursor(CursorShape {
        width: rect.width,
        height: rect.height,
        hotspot_x: clamp_hotspot(rect.x, rect.width),
        hotspot_y: clamp_hotspot(rect.y, rect.height),
        pixels: rgba,
    }))
}
