//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/encodings/raw.rs`.
//!
//! Raw (0): `width * height * bytes_per_pixel` uncompressed wire pixels.

use tokio::io::AsyncRead;

use super::read_exact_vec;
use crate::rfb::vnc_core::error::Result;
use crate::rfb::vnc_core::pixel::convert::convert_to_rgba_mapped;
use crate::rfb::vnc_core::pixel::ColourMap;
use crate::rfb::vnc_core::types::{PixelFormat, Rect, RectPayload};

pub(crate) async fn decode<R: AsyncRead + Unpin>(
    reader: &mut R,
    rect: Rect,
    pf: &PixelFormat,
    map: Option<&ColourMap>,
) -> Result<RectPayload> {
    let bpp = pf.bytes_per_pixel();
    let len = rect.area() * bpp;
    let data = read_exact_vec(reader, len, "raw").await?;
    Ok(RectPayload::Rgba(convert_to_rgba_mapped(
        &data,
        pf,
        rect.area(),
        map,
    )))
}
