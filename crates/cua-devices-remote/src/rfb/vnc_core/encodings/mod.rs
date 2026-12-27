//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/encodings/mod.rs`, trimmed to Raw, CopyRect and the
//! persistent-stream zlib encoding (Hextile/RRE/Tight/ZRLE/H.264 removed).
//!
//! Entry point: [`decode_rect`], driven by [`DecoderState`] which owns all
//! per-connection decoder state, most importantly the persistent zlib stream
//! for the whole connection.

pub mod copy_rect;
pub mod raw;
pub mod zlib;

use flate2::{Decompress, FlushDecompress, Status};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::rfb::vnc_core::error::{Result, VncError};
use crate::rfb::vnc_core::pixel::ColourMap;
use crate::rfb::vnc_core::types::{encoding, DecodedRect, PixelFormat, Rect};

/// Reject any rect claiming more pixels than this before allocating anything.
pub(crate) const MAX_RECT_AREA: usize = 64 * 1024 * 1024;
/// Cap on any single length-prefixed payload read from the wire. Tied to
/// [`MAX_RECT_AREA`] (4 bytes/pixel is the widest wire pixel we support) plus
/// slack for framing overhead, so any rect that already passed the area check
/// can still have its payload read.
pub(crate) const MAX_WIRE_LEN: usize = MAX_RECT_AREA * 4 + 64 * 1024;
/// Absolute cap on a single rect's decompressed size.
pub(crate) const MAX_INFLATED_LEN: usize = 256 * 1024 * 1024;

const READ_CHUNK: usize = 64 * 1024;

/// Shorthand for a decode error.
pub(crate) fn derr(encoding: &'static str, message: impl Into<String>) -> VncError {
    VncError::Decode {
        encoding,
        message: message.into(),
    }
}

fn map_eof(e: std::io::Error) -> VncError {
    if e.kind() == std::io::ErrorKind::UnexpectedEof {
        VncError::ConnectionClosed
    } else {
        VncError::Io(e)
    }
}

// ---------------------------------------------------------------------------
// Wire read helpers
// ---------------------------------------------------------------------------

/// Read exactly `len` bytes, in chunks, so a hostile length can never force a
/// huge up-front allocation before any data has actually arrived.
pub(crate) async fn read_exact_vec<R: AsyncRead + Unpin>(
    reader: &mut R,
    len: usize,
    enc: &'static str,
) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    read_exact_into(reader, &mut buf, len, enc).await?;
    Ok(buf)
}

/// As [`read_exact_vec`] but into a caller-owned buffer.
pub(crate) async fn read_exact_into<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    len: usize,
    enc: &'static str,
) -> Result<()> {
    if len > MAX_WIRE_LEN {
        return Err(derr(
            enc,
            format!("payload length {len} exceeds cap {MAX_WIRE_LEN}"),
        ));
    }
    buf.clear();
    buf.reserve(len.min(READ_CHUNK));
    let mut remaining = len;
    while remaining > 0 {
        let take = remaining.min(READ_CHUNK);
        let start = buf.len();
        buf.resize(start + take, 0);
        reader
            .read_exact(&mut buf[start..])
            .await
            .map_err(map_eof)?;
        remaining -= take;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Persistent zlib stream
// ---------------------------------------------------------------------------

/// A persistent zlib decompression stream (state survives across rects; reset
/// only when the protocol says so).
pub(crate) struct ZlibStream {
    d: Decompress,
}

impl ZlibStream {
    pub(crate) fn new() -> Self {
        Self {
            d: Decompress::new(true),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.d.reset(true);
    }

    /// Decompress `input` completely, using `FlushDecompress::Sync` so all
    /// output for this rect is flushed even though the stream stays open.
    pub(crate) fn decompress(
        &mut self,
        input: &[u8],
        size_hint: usize,
        cap: usize,
        enc: &'static str,
    ) -> Result<Vec<u8>> {
        let cap = cap.min(MAX_INFLATED_LEN);
        let mut out: Vec<u8> = Vec::with_capacity(size_hint.min(cap).min(4 * 1024 * 1024));
        let mut consumed = 0usize;
        loop {
            if out.len() == out.capacity() {
                let grow = (out.capacity() / 2).clamp(4096, 1024 * 1024);
                out.reserve(grow);
            }
            let before_in = self.d.total_in();
            let before_out = self.d.total_out();
            let status = self
                .d
                .decompress_vec(&input[consumed..], &mut out, FlushDecompress::Sync)
                .map_err(|e| derr(enc, format!("zlib inflate failed: {e}")))?;
            let in_delta = (self.d.total_in() - before_in) as usize;
            let out_delta = (self.d.total_out() - before_out) as usize;
            consumed += in_delta;
            if out.len() > cap {
                return Err(derr(enc, format!("decompressed data exceeds cap {cap}")));
            }
            match status {
                Status::StreamEnd => break,
                Status::Ok | Status::BufError => {
                    if consumed >= input.len() && out.len() < out.capacity() {
                        break;
                    }
                    if in_delta == 0 && out_delta == 0 && consumed >= input.len() {
                        break;
                    }
                    if in_delta == 0 && out_delta == 0 && matches!(status, Status::BufError) {
                        return Err(derr(enc, "zlib made no progress (corrupt stream?)"));
                    }
                }
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Decoder state
// ---------------------------------------------------------------------------

/// Per-connection decoder state. Create once per connection; `reset()` on
/// reconnect (zlib streams and colour map are connection-scoped).
pub struct DecoderState {
    pf: PixelFormat,
    /// The single persistent stream for the plain zlib (6) encoding.
    zlib_stream: ZlibStream,
    /// Colour map for non-true-colour pixel formats (SetColourMapEntries).
    colour_map: Option<ColourMap>,
}

impl DecoderState {
    pub fn new(pf: PixelFormat) -> Self {
        Self {
            pf,
            zlib_stream: ZlibStream::new(),
            colour_map: None,
        }
    }

    /// Mid-session SetPixelFormat. Deliberately does NOT touch the zlib
    /// stream, which is connection-scoped, not format-scoped.
    pub fn set_pixel_format(&mut self, pf: PixelFormat) {
        self.pf = pf;
    }

    /// Forget the colour map.
    pub fn clear_colour_map(&mut self) {
        self.colour_map = None;
    }

    pub fn pixel_format(&self) -> PixelFormat {
        self.pf
    }

    /// Current colour map, if the server has sent SetColourMapEntries since
    /// the last reset. Used by cursor pseudo-encodings.
    pub fn colour_map(&self) -> Option<&ColourMap> {
        self.colour_map.as_ref()
    }

    /// Full reset for a reconnect: fresh zlib stream, colour map cleared.
    pub fn reset(&mut self) {
        self.zlib_stream.reset();
        self.colour_map = None;
    }

    /// Install colour map entries from a SetColourMapEntries message
    /// (`[r, g, b]` per entry). Channel values are 16-bit on the wire; we
    /// keep the high byte.
    pub fn set_colour_map(&mut self, first_colour: u16, entries: &[[u16; 3]]) {
        let map = self.colour_map.get_or_insert_with(ColourMap::new);
        let rgb: Vec<[u8; 3]> = entries
            .iter()
            .map(|e| [(e[0] >> 8) as u8, (e[1] >> 8) as u8, (e[2] >> 8) as u8])
            .collect();
        map.set_entries(first_colour as usize, &rgb);
    }
}

// ---------------------------------------------------------------------------
// Dispatcher
// ---------------------------------------------------------------------------

/// Decode one rectangle from `reader`, which is positioned at the rect
/// payload (x/y/w/h/encoding already consumed by the caller). Pseudo-encodings
/// must be routed to `proto::pseudo::read_pseudo_rect` before calling this.
pub async fn decode_rect<R: AsyncRead + Unpin + Send>(
    state: &mut DecoderState,
    reader: &mut R,
    rect: Rect,
    encoding: i32,
) -> Result<DecodedRect> {
    if rect.area() > MAX_RECT_AREA {
        return Err(derr(
            "dispatch",
            format!("rect {}x{} exceeds max area", rect.width, rect.height),
        ));
    }
    let pf = state.pf;
    let pf_ok = matches!(pf.bits_per_pixel, 8 | 16 | 24 | 32);

    let payload = match encoding {
        encoding::RAW => {
            check_pf(pf_ok, "raw")?;
            raw::decode(reader, rect, &pf, state.colour_map.as_ref()).await?
        }
        encoding::COPY_RECT => copy_rect::decode(reader).await?,
        encoding::ZLIB => {
            check_pf(pf_ok, "zlib")?;
            zlib::decode(
                reader,
                rect,
                &pf,
                state.colour_map.as_ref(),
                &mut state.zlib_stream,
            )
            .await?
        }
        other => return Err(VncError::UnsupportedEncoding(other)),
    };

    Ok(DecodedRect { rect, payload })
}

fn check_pf(ok: bool, enc: &'static str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(derr(
            enc,
            "unsupported bits-per-pixel in negotiated pixel format",
        ))
    }
}
