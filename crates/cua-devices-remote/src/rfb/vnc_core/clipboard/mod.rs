//! Ported from DeskVNC (https://github.com/psmux/DeskVNC)
//! `crates/vnc-core/src/clipboard/mod.rs`, adapted with:
//! - a caller-configured inbound text ceiling (`decode_provide_text_bounded`,
//!   `handle_server_cut_text_bounded`) that caps inflation itself, not just the
//!   declared size, so a compressed bomb cannot hold memory;
//! - `encode_caps_with_limit` announcing our actual inbound ceiling;
//! - `encode_provide_text_finished` for peers/tests that expect a completed
//!   zlib stream, alongside DeskVNC's sync-flushed `encode_provide_text`.
//!
//! Framing convention: every `encode_*` function here returns the message
//! BODY, everything after the ClientCutText (6) / ServerCutText (3) message
//! type byte, i.e. `3 pad bytes + i32 length + payload`. Correspondingly,
//! [`handle_server_cut_text`] expects the payload after the type byte.
//!
//! The length field is a SIGNED i32: positive = legacy Latin-1 text,
//! negative = an extended-clipboard message of `abs(length)` bytes.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use flate2::write::ZlibEncoder;
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

// ---------------------------------------------------------------------------
// Flag constants (extended clipboard)
// ---------------------------------------------------------------------------

/// Format bit: plain text (UTF-8, CRLF line endings, NUL-terminated).
pub const FORMAT_TEXT: u32 = 1 << 0;
/// Format bit: RTF.
pub const FORMAT_RTF: u32 = 1 << 1;
/// Format bit: HTML (Microsoft clipboard fragment format).
pub const FORMAT_HTML: u32 = 1 << 2;
/// Format bit: DIB (BMPv5 without file header).
pub const FORMAT_DIB: u32 = 1 << 3;
/// Format bit: files (reserved/undefined).
pub const FORMAT_FILES: u32 = 1 << 4;
/// All defined format bits.
pub const FORMAT_MASK: u32 = 0x1f;

/// Action bit: capabilities announcement.
pub const ACTION_CAPS: u32 = 1 << 24;
/// Action bit: request data in the flagged formats.
pub const ACTION_REQUEST: u32 = 1 << 25;
/// Action bit: ask the peer to re-send its latest notify.
pub const ACTION_PEEK: u32 = 1 << 26;
/// Action bit: announce that data is available in the flagged formats.
pub const ACTION_NOTIFY: u32 = 1 << 27;
/// Action bit: deliver data (zlib-compressed payload).
pub const ACTION_PROVIDE: u32 = 1 << 28;

/// Inbound text hard cap (10 MiB, TigerVNC-compatible). Oversized payloads
/// are ignored rather than allocated.
pub const MAX_INBOUND_TEXT: usize = 10 * 1024 * 1024;

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// Per-session clipboard negotiation state.
#[derive(Debug, Default)]
pub struct ClipboardState {
    extended: bool,
    /// The flags word of the peer's caps message, 0 until one arrives.
    peer_caps: u32,
    last_send_lossy: AtomicBool,
}

impl ClipboardState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark whether the peer negotiated the Extended Clipboard
    /// pseudo-encoding (set when its caps message arrives).
    pub fn set_extended_supported(&mut self, yes: bool) {
        self.extended = yes;
    }

    pub fn extended_supported(&self) -> bool {
        self.extended
    }

    /// Record the flags word of the peer's caps message.
    pub fn set_peer_caps(&mut self, flags: u32) {
        self.peer_caps = flags;
    }

    /// The peer announced it handles a `notify`.
    pub fn peer_takes_notify(&self) -> bool {
        self.peer_caps & ACTION_NOTIFY != 0
    }

    /// The peer announced it accepts unsolicited `provide` payloads.
    pub fn peer_takes_provide(&self) -> bool {
        self.peer_caps & ACTION_PROVIDE != 0
    }

    /// The peer announced the plain-text format.
    pub fn peer_offers_text(&self) -> bool {
        self.peer_caps & FORMAT_TEXT != 0
    }

    /// An Extended Clipboard peer that should also get a legacy Latin-1 copy
    /// of outgoing text (libvncserver 0.9.14/0.9.15 do not take a provide).
    pub fn wants_legacy_copy(&self) -> bool {
        self.extended
            && (self.peer_caps & ACTION_NOTIFY == 0
                || self.peer_caps & ACTION_PROVIDE == 0
                || self.peer_caps & FORMAT_TEXT == 0)
    }

    /// True when the most recent legacy send had to alter characters.
    pub fn last_send_was_lossy(&self) -> bool {
        self.last_send_lossy.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------
// Line-ending helpers
// ---------------------------------------------------------------------------

/// Normalise to CRLF line endings for the wire (extended clipboard spec).
/// Existing CRLF pairs are preserved, lone LFs become CRLF.
pub fn lf_to_crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let mut prev_cr = false;
    for c in s.chars() {
        if c == '\n' && !prev_cr {
            out.push('\r');
        }
        prev_cr = c == '\r';
        out.push(c);
    }
    out
}

/// Normalise CRLF pairs to LF on receive.
pub fn crlf_to_lf(s: &str) -> String {
    s.replace("\r\n", "\n")
}

// ---------------------------------------------------------------------------
// Inbound: ServerCutText
// ---------------------------------------------------------------------------

/// Parse a ServerCutText payload (everything after the message type byte:
/// `3 pad + i32 length + body`). Handles both legacy Latin-1 and Extended
/// Clipboard messages. Returns `Some(text)` when plain text became available
/// (line endings normalised to LF). Malformed or oversized input returns
/// `None`; nothing panics and nothing oversized is allocated.
pub fn handle_server_cut_text(state: &mut ClipboardState, data: &[u8]) -> Option<String> {
    handle_server_cut_text_bounded(state, data, MAX_INBOUND_TEXT)
}

/// As [`handle_server_cut_text`] but with a caller-configured inbound text
/// ceiling. Both legacy lengths and extended `provide` payloads (declared size
/// AND actual inflated bytes) are bounded by `max_text_bytes`.
pub fn handle_server_cut_text_bounded(
    state: &mut ClipboardState,
    data: &[u8],
    max_text_bytes: usize,
) -> Option<String> {
    if data.len() < 7 {
        return None;
    }
    let len = i32::from_be_bytes([data[3], data[4], data[5], data[6]]);
    let body = &data[7..];

    if len >= 0 {
        // Legacy: Latin-1 text with LF line endings.
        let n = len as usize;
        let limit = max_text_bytes.min(MAX_INBOUND_TEXT);
        if n > limit || n > body.len() {
            return None;
        }
        let mut bytes = &body[..n];
        // Some servers include a trailing NUL; strip it.
        while bytes.last() == Some(&0) {
            bytes = &bytes[..bytes.len() - 1];
        }
        let text: String = bytes.iter().map(|&b| b as char).collect();
        return Some(crlf_to_lf(&text));
    }

    // Extended message of abs(length) bytes.
    let n = len.unsigned_abs() as usize;
    if n < 4 || n > body.len() {
        return None;
    }
    let ext = &body[..n];
    let flags = u32::from_be_bytes([ext[0], ext[1], ext[2], ext[3]]);
    let rest = &ext[4..];

    if flags & ACTION_CAPS != 0 {
        // The server speaks Extended Clipboard; remember it.
        state.set_extended_supported(true);
        state.set_peer_caps(flags);
        return None;
    }
    if flags & ACTION_PROVIDE != 0 {
        state.set_extended_supported(true);
        return decode_provide_text_bounded(flags, rest, max_text_bytes);
    }
    // notify / request / peek carry no text for us to surface here; the
    // session layer inspects those messages itself.
    None
}

/// Decode the zlib-compressed `provide` payload and extract the text format,
/// if present. Per the spec, each advertised format appears in ascending bit
/// order as `u32 size + data`; text is bit 0, so it is always first.
///
/// Bounded: inflation stops with `None` as soon as output would exceed
/// `4 + max_text_bytes`, and the declared text size must also fit within
/// `max_text_bytes`. Handles both finished and sync-flushed streams.
pub fn decode_provide_text_bounded(
    flags: u32,
    compressed: &[u8],
    max_text_bytes: usize,
) -> Option<String> {
    if flags & FORMAT_TEXT == 0 {
        return None;
    }
    let limit = max_text_bytes.min(MAX_INBOUND_TEXT);
    let cap = 4usize.checked_add(limit)?;
    let inflated = inflate_capped(compressed, cap)?;
    if inflated.len() < 4 {
        return None;
    }
    let size = u32::from_be_bytes([inflated[0], inflated[1], inflated[2], inflated[3]]) as usize;
    if size > limit {
        return None;
    }
    let end = 4usize.checked_add(size)?;
    if inflated.len() < end {
        return None;
    }
    let mut buf = inflated[4..end].to_vec();
    // UTF-8, CRLF line endings, NUL-terminated.
    while buf.last() == Some(&0) {
        buf.pop();
    }
    let text = String::from_utf8_lossy(&buf);
    Some(crlf_to_lf(&text))
}

/// Bounded zlib inflation loop: returns `None` on corrupt input or if output
/// exceeds `cap`. Accepts both finished streams (`Status::StreamEnd`) and
/// sync-flushed streams without a trailer (stops on exhausted input with no
/// further progress).
fn inflate_capped(compressed: &[u8], cap: usize) -> Option<Vec<u8>> {
    if compressed.is_empty() {
        return None;
    }
    let mut d = Decompress::new(true);
    let mut out: Vec<u8> = Vec::new();
    let mut consumed = 0usize;
    loop {
        if out.len() == out.capacity() {
            let grow = (out.capacity() / 2).clamp(1024, 1024 * 1024);
            out.reserve(grow);
        }
        let before_in = d.total_in();
        let before_out = d.total_out();
        let status = d
            .decompress_vec(&compressed[consumed..], &mut out, FlushDecompress::Sync)
            .ok()?;
        let in_delta = (d.total_in() - before_in) as usize;
        let out_delta = (d.total_out() - before_out) as usize;
        consumed += in_delta;
        if out.len() > cap {
            return None;
        }
        match status {
            Status::StreamEnd => break,
            Status::Ok | Status::BufError => {
                if consumed >= compressed.len() && out.len() < out.capacity() {
                    break;
                }
                if in_delta == 0 && out_delta == 0 {
                    if consumed >= compressed.len() {
                        break;
                    }
                    if matches!(status, Status::BufError) {
                        return None;
                    }
                }
            }
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Outbound framing helpers
// ---------------------------------------------------------------------------

/// `3 pad + positive i32 length + payload` (legacy framing).
fn frame_legacy(payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(7 + payload.len());
    v.extend_from_slice(&[0, 0, 0]);
    v.extend_from_slice(&(payload.len() as i32).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

/// `3 pad + negative i32 length + u32 flags + payload` (extended framing).
pub fn frame_extended(flags: u32, payload: &[u8]) -> Vec<u8> {
    let total = 4 + payload.len();
    let mut v = Vec::with_capacity(7 + total);
    v.extend_from_slice(&[0, 0, 0]);
    v.extend_from_slice(&(-(total as i64) as i32).to_be_bytes());
    v.extend_from_slice(&flags.to_be_bytes());
    v.extend_from_slice(payload);
    v
}

// ---------------------------------------------------------------------------
// Outbound: ClientCutText
// ---------------------------------------------------------------------------

/// Build a ClientCutText message BODY for outgoing text: an extended
/// `provide` when the peer negotiated Extended Clipboard, otherwise legacy
/// Latin-1 (with transliteration).
pub fn encode_client_cut_text(state: &ClipboardState, text: &str) -> Vec<u8> {
    if state.extended_supported() {
        state.last_send_lossy.store(false, Ordering::Relaxed);
        return encode_provide_text(text);
    }
    encode_legacy_text(state, text)
}

/// Build a legacy ClientCutText message BODY: Latin-1 with LF line endings,
/// transliterated where it has to be.
pub fn encode_legacy_text(state: &ClipboardState, text: &str) -> Vec<u8> {
    let normalized = crlf_to_lf(text);
    let (latin1, lossy) = to_latin1(&normalized);
    state.last_send_lossy.store(lossy, Ordering::Relaxed);
    frame_legacy(&latin1)
}

/// Build a legacy ClientCutText message BODY without requiring a state
/// object (used by the adapter's Latin-1 fallback path).
pub fn encode_legacy_text_body(text: &str) -> Vec<u8> {
    let normalized = crlf_to_lf(text);
    let (latin1, _lossy) = to_latin1(&normalized);
    frame_legacy(&latin1)
}

/// Build an extended-clipboard `notify` announcing which formats are
/// available locally (no payload; data flows only when the peer requests it).
pub fn encode_notify(_state: &ClipboardState, formats: u32) -> Vec<u8> {
    frame_extended(ACTION_NOTIFY | (formats & FORMAT_MASK), &[])
}

/// Build an extended-clipboard `request` for the given formats.
pub fn encode_request(formats: u32) -> Vec<u8> {
    frame_extended(ACTION_REQUEST | (formats & FORMAT_MASK), &[])
}

/// Build an extended-clipboard `provide` carrying text. The payload is a
/// zlib stream of `u32 size + data` per format in flag order; text data is
/// UTF-8 with CRLF line endings and a trailing NUL.
///
/// The stream is sync flushed and never finished, the way TigerVNC's own
/// client writes it (libvncserver treats `Z_STREAM_END` as an error).
pub fn encode_provide_text(text: &str) -> Vec<u8> {
    let raw = provide_raw(text);
    frame_extended(ACTION_PROVIDE | FORMAT_TEXT, &zlib_sync_flushed(&raw))
}

/// As [`encode_provide_text`] but with a completed zlib stream (trailer
/// included), for peers/tests that call `ZlibDecoder::read_to_end`.
pub fn encode_provide_text_finished(text: &str) -> Vec<u8> {
    let raw = provide_raw(text);
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    if enc.write_all(&raw).is_err() {
        return frame_extended(ACTION_PROVIDE | FORMAT_TEXT, &[]);
    }
    match enc.finish() {
        Ok(compressed) => frame_extended(ACTION_PROVIDE | FORMAT_TEXT, &compressed),
        Err(_) => frame_extended(ACTION_PROVIDE | FORMAT_TEXT, &[]),
    }
}

fn provide_raw(text: &str) -> Vec<u8> {
    let mut data = lf_to_crlf(&crlf_to_lf(text)).into_bytes();
    data.push(0);
    let mut raw = Vec::with_capacity(4 + data.len());
    raw.extend_from_slice(&(data.len() as u32).to_be_bytes());
    raw.extend_from_slice(&data);
    raw
}

/// One zlib stream holding `raw`, ended with a sync flush and no trailer.
fn zlib_sync_flushed(raw: &[u8]) -> Vec<u8> {
    let mut z = Compress::new(Compression::default(), true);
    let mut out = Vec::with_capacity(raw.len() + 64);
    loop {
        let consumed = z.total_in() as usize;
        // Compressing into a Vec cannot fail; the room left over is how a
        // finished flush is told apart from one that ran out of space.
        let _ = z.compress_vec(&raw[consumed..], &mut out, FlushCompress::Sync);
        if z.total_in() as usize == raw.len() && out.len() < out.capacity() {
            return out;
        }
        out.reserve(out.capacity().max(64));
    }
}

/// Our capabilities announcement (DeskVNC shape): text + rtf + html accepted,
/// all advertised sizes zero.
pub fn encode_caps() -> Vec<u8> {
    let flags = ACTION_CAPS
        | ACTION_REQUEST
        | ACTION_PEEK
        | ACTION_NOTIFY
        | ACTION_PROVIDE
        | FORMAT_TEXT
        | FORMAT_RTF
        | FORMAT_HTML;
    let sizes = [0u8; 12];
    frame_extended(flags, &sizes)
}

/// Capabilities announcement for our actual wire contract: TEXT only, all
/// actions supported, and the advertised max-unsolicited-size set to our
/// configured inbound ceiling.
pub fn encode_caps_with_limit(max_bytes: u32) -> Vec<u8> {
    let flags = ACTION_CAPS
        | ACTION_REQUEST
        | ACTION_PEEK
        | ACTION_NOTIFY
        | ACTION_PROVIDE
        | FORMAT_TEXT;
    frame_extended(flags, &max_bytes.to_be_bytes())
}

// ---------------------------------------------------------------------------
// Latin-1 transliteration (legacy path)
// ---------------------------------------------------------------------------

/// Convert to Latin-1, transliterating common typographic characters to
/// ASCII and replacing anything unrepresentable with `?`. Returns the bytes
/// and whether any character was altered.
fn to_latin1(s: &str) -> (Vec<u8>, bool) {
    let mut out = Vec::with_capacity(s.len());
    let mut lossy = false;
    for c in s.chars() {
        let cp = c as u32;
        if cp <= 0xff {
            out.push(cp as u8);
            continue;
        }
        lossy = true;
        match c {
            '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{2032}' => out.push(b'\''),
            '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{2033}' => out.push(b'"'),
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => {
                out.push(b'-')
            }
            '\u{2026}' => out.extend_from_slice(b"..."),
            '\u{2022}' => out.push(b'*'),
            '\u{2039}' => out.push(b'<'),
            '\u{203a}' => out.push(b'>'),
            _ => out.push(b'?'),
        }
    }
    (out, lossy)
}
