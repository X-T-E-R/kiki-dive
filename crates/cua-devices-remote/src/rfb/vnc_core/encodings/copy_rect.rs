//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/encodings/copy_rect.rs`.
//!
//! CopyRect (1): source position only, the framebuffer does the copy.

use tokio::io::{AsyncRead, AsyncReadExt};

use crate::rfb::vnc_core::error::{Result, VncError};
use crate::rfb::vnc_core::types::RectPayload;

pub(crate) async fn decode<R: AsyncRead + Unpin>(reader: &mut R) -> Result<RectPayload> {
    let src_x = reader.read_u16().await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            VncError::ConnectionClosed
        } else {
            VncError::Io(e)
        }
    })?;
    let src_y = reader.read_u16().await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            VncError::ConnectionClosed
        } else {
            VncError::Io(e)
        }
    })?;
    Ok(RectPayload::CopyRect { src_x, src_y })
}
