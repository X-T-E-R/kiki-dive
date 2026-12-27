//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/proto/handshake.rs` (trimmed of Tight security
//! capabilities, Apple session flags and H.264 capability bootstrap).
//!
//! ClientInit / ServerInit exchange (RFC 6143 §7.3).

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::rfb::vnc_core::error::{Result, VncError};
use crate::rfb::vnc_core::proto::messages::{map_eof, parse_pixel_format, read_exact_vec};
use crate::rfb::vnc_core::types::PixelFormat;

/// Sanity cap on the server-supplied desktop name length.
const MAX_NAME_LEN: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct ServerInit {
    pub width: u16,
    pub height: u16,
    pub pixel_format: PixelFormat,
    pub name: String,
    /// The name field as it came on the wire.
    pub name_bytes: Vec<u8>,
}

/// Send the one-byte ClientInit (shared flag).
pub async fn write_client_init<W>(writer: &mut W, shared: bool) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(&[shared as u8]).await?;
    writer.flush().await?;
    Ok(())
}

/// Read and validate ServerInit using the default framebuffer size limit
/// ([`MAX_FRAMEBUFFER_PIXELS`]).
pub async fn read_server_init<R>(reader: &mut R) -> Result<ServerInit>
where
    R: AsyncRead + Unpin,
{
    read_server_init_with_limit(reader, MAX_FRAMEBUFFER_PIXELS).await
}

/// Read and validate ServerInit against a caller-configured pixel ceiling.
pub async fn read_server_init_with_limit<R>(
    reader: &mut R,
    max_pixels: u64,
) -> Result<ServerInit>
where
    R: AsyncRead + Unpin,
{
    let width = reader.read_u16().await.map_err(map_eof)?;
    let height = reader.read_u16().await.map_err(map_eof)?;
    let mut pf_bytes = [0u8; 16];
    reader.read_exact(&mut pf_bytes).await.map_err(map_eof)?;
    let pixel_format = parse_pixel_format(&pf_bytes)?;
    let name_len = reader.read_u32().await.map_err(map_eof)? as usize;
    if name_len > MAX_NAME_LEN {
        return Err(VncError::Protocol(format!(
            "desktop name length {name_len} exceeds limit"
        )));
    }
    let name_bytes = read_exact_vec(reader, name_len).await?;
    let name = String::from_utf8_lossy(&name_bytes).into_owned();
    if width == 0 || height == 0 {
        return Err(VncError::Protocol(format!(
            "server reported empty framebuffer {width}x{height}"
        )));
    }
    check_framebuffer_size_limit(width, height, max_pixels)?;
    Ok(ServerInit {
        width,
        height,
        pixel_format,
        name,
        name_bytes,
    })
}

/// Default pixel ceiling: 64 million pixels = 256 MiB of RGBA. Three 8K
/// screens side by side still fit; garbage sizes from a reboot or mode change
/// in flight do not.
pub const MAX_FRAMEBUFFER_PIXELS: u64 = 64 * 1024 * 1024;

/// Refuse a framebuffer too big to allocate safely under the default limit.
pub fn check_framebuffer_size(width: u16, height: u16) -> Result<()> {
    check_framebuffer_size_limit(width, height, MAX_FRAMEBUFFER_PIXELS)
}

/// Refuse a framebuffer exceeding the configured pixel limit.
pub fn check_framebuffer_size_limit(width: u16, height: u16, max_pixels: u64) -> Result<()> {
    let limit = max_pixels.max(1);
    if u64::from(width) * u64::from(height) > limit {
        return Err(VncError::Protocol(format!(
            "server reported a framebuffer of {width}x{height}, too large to display"
        )));
    }
    Ok(())
}
