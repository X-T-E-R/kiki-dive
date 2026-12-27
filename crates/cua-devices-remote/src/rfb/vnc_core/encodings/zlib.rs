//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/encodings/zlib.rs`.
//!
//! zlib (6): a Raw rect compressed through ONE persistent zlib stream for the
//! whole connection (never a fresh decoder per rect).

use tokio::io::{AsyncRead, AsyncReadExt};

use super::{derr, read_exact_vec, ZlibStream};
use crate::rfb::vnc_core::error::{Result, VncError};
use crate::rfb::vnc_core::pixel::convert::convert_to_rgba_mapped;
use crate::rfb::vnc_core::pixel::ColourMap;
use crate::rfb::vnc_core::types::{PixelFormat, Rect, RectPayload};

pub(crate) async fn decode<R: AsyncRead + Unpin>(
    reader: &mut R,
    rect: Rect,
    pf: &PixelFormat,
    map: Option<&ColourMap>,
    stream: &mut ZlibStream,
) -> Result<RectPayload> {
    let compressed_len = reader.read_u32().await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            VncError::ConnectionClosed
        } else {
            VncError::Io(e)
        }
    })? as usize;
    let compressed = read_exact_vec(reader, compressed_len, "zlib").await?;

    let expected = rect.area() * pf.bytes_per_pixel();
    let data = stream.decompress(&compressed, expected, expected + 1024, "zlib")?;
    if data.len() < expected {
        return Err(derr(
            "zlib",
            format!("short inflate: got {} of {expected} bytes", data.len()),
        ));
    }
    Ok(RectPayload::Rgba(convert_to_rgba_mapped(
        &data[..expected],
        pf,
        rect.area(),
        map,
    )))
}
