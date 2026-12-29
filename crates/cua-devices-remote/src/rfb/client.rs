//! Thin RFB client adapter over the ported `vnc_core` protocol modules.
//!
//! Protocol mechanics (version negotiation, VNC auth, ServerInit validation,
//! message framing, pixel conversion, Raw/CopyRect/persistent-Zlib decoding,
//! pseudo-rect parsing, input encoders, Extended Clipboard framing/bounded
//! inflate) live in `crate::rfb::vnc_core`. This file only owns Dive's
//! framebuffer snapshot, capability/readiness state, clipboard policy,
//! batch-action execution and delivery classification.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use flate2::write::ZlibEncoder;
use flate2::{Compression, Decompress, FlushDecompress, Status};
use serde::{Deserialize, Serialize};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf,
};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::error::{RemoteDriverError, UnicodeCapabilityDetail, redact_diagnostic_text};
use crate::rfb::scancode::{RfbKey, ascii_char_to_rfb_key, normalize_rfb_key_chord};
pub use crate::rfb::scancode::is_ascii_only_text;
pub use crate::rfb::vnc_core::pixel::format::PixelFormat;
use crate::rfb::vnc_core::clipboard::{
    self, encode_caps_with_limit, encode_legacy_text, encode_notify, encode_provide_text_finished,
    frame_extended,
};
use crate::rfb::vnc_core::encodings::{DecoderState, decode_rect};
use crate::rfb::vnc_core::input::{
    encode_extended_pointer_event, encode_key_event, encode_pointer_event, encode_qemu_key_event,
};
use crate::rfb::vnc_core::proto::handshake::{
    MAX_FRAMEBUFFER_PIXELS, check_framebuffer_size_limit, read_server_init_with_limit,
    write_client_init,
};
use crate::rfb::vnc_core::proto::messages::{
    self as core_msg, CutTextPayload, client_fence, client_msg, fence_flags,
    framebuffer_update_request, read_framebuffer_update_header, read_rect_header,
    read_server_cut_text, read_server_fence, read_set_colour_map_entries, server_msg,
    set_encodings, set_pixel_format,
};
use crate::rfb::vnc_core::proto::pseudo::{PseudoRect, is_pseudo, read_pseudo_rect};
use crate::rfb::vnc_core::proto::version::{ProtocolVersion, negotiate};
use crate::rfb::vnc_core::security::security_type;
use crate::rfb::vnc_core::security::vnc_auth::{
    des_key_from_password, respond_to_challenge, vnc_auth_exchange,
};
use crate::rfb::vnc_core::types::{DecodedRect, Rect, RectPayload, encoding as core_enc};
use crate::rfb::vnc_core::VncError;
use crate::types::{DeliveryOutcome, SecretString};

pub const RFB_VERSION_3_3: &[u8; 12] = &ProtocolVersion::V3_3.banner();
pub const RFB_VERSION_3_7: &[u8; 12] = &ProtocolVersion::V3_7.banner();
pub const RFB_VERSION_3_8: &[u8; 12] = &ProtocolVersion::V3_8.banner();

pub const SECURITY_NONE: u8 = security_type::NONE;
pub const SECURITY_VNC_AUTH: u8 = security_type::VNC_AUTH;

pub const CLIENT_MSG_SET_PIXEL_FORMAT: u8 = client_msg::SET_PIXEL_FORMAT;
pub const CLIENT_MSG_SET_ENCODINGS: u8 = client_msg::SET_ENCODINGS;
pub const CLIENT_MSG_FRAMEBUFFER_UPDATE_REQUEST: u8 = client_msg::FRAMEBUFFER_UPDATE_REQUEST;
pub const CLIENT_MSG_KEY_EVENT: u8 = client_msg::KEY_EVENT;
pub const CLIENT_MSG_POINTER_EVENT: u8 = client_msg::POINTER_EVENT;
pub const CLIENT_MSG_CUT_TEXT: u8 = client_msg::CLIENT_CUT_TEXT;
pub const CLIENT_MSG_ENABLE_CONTINUOUS_UPDATES: u8 = client_msg::ENABLE_CONTINUOUS_UPDATES;
pub const CLIENT_MSG_FENCE: u8 = client_msg::CLIENT_FENCE;

pub const SERVER_MSG_FRAMEBUFFER_UPDATE: u8 = server_msg::FRAMEBUFFER_UPDATE;
pub const SERVER_MSG_SET_COLOR_MAP_ENTRIES: u8 = server_msg::SET_COLOUR_MAP_ENTRIES;
pub const SERVER_MSG_BELL: u8 = server_msg::BELL;
pub const SERVER_MSG_CUT_TEXT: u8 = server_msg::SERVER_CUT_TEXT;
pub const SERVER_MSG_END_OF_CONTINUOUS_UPDATES: u8 = server_msg::END_OF_CONTINUOUS_UPDATES;
pub const SERVER_MSG_FENCE: u8 = server_msg::SERVER_FENCE;
pub const SERVER_MSG_QEMU: u8 = server_msg::QEMU;

pub const ENCODING_RAW: i32 = core_enc::RAW;
pub const ENCODING_COPY_RECT: i32 = core_enc::COPY_RECT;
pub const ENCODING_ZLIB: i32 = core_enc::ZLIB;
pub const ENCODING_DESKTOP_SIZE: i32 = core_enc::PSEUDO_DESKTOP_SIZE;
pub const ENCODING_LAST_RECT: i32 = core_enc::PSEUDO_LAST_RECT;
pub const ENCODING_QEMU_EXTENDED_KEY_EVENT: i32 = core_enc::PSEUDO_QEMU_EXT_KEY_EVENT;
pub const ENCODING_DESKTOP_NAME: i32 = core_enc::PSEUDO_DESKTOP_NAME;
pub const ENCODING_EXTENDED_DESKTOP_SIZE: i32 = core_enc::PSEUDO_EXTENDED_DESKTOP_SIZE;
pub const ENCODING_FENCE: i32 = core_enc::PSEUDO_FENCE;
pub const ENCODING_CONTINUOUS_UPDATES: i32 = core_enc::PSEUDO_CONTINUOUS_UPDATES;
pub const ENCODING_EXTENDED_MOUSE_BUTTONS: i32 = core_enc::PSEUDO_EXTENDED_MOUSE_BUTTONS;
pub const ENCODING_EXTENDED_CLIPBOARD: i32 = core_enc::PSEUDO_EXTENDED_CLIPBOARD;

pub const CLIENT_ENCODINGS: [i32; 12] = [
    ENCODING_ZLIB,
    ENCODING_COPY_RECT,
    ENCODING_RAW,
    ENCODING_DESKTOP_SIZE,
    ENCODING_EXTENDED_DESKTOP_SIZE,
    ENCODING_LAST_RECT,
    ENCODING_DESKTOP_NAME,
    ENCODING_FENCE,
    ENCODING_CONTINUOUS_UPDATES,
    ENCODING_EXTENDED_CLIPBOARD,
    ENCODING_QEMU_EXTENDED_KEY_EVENT,
    ENCODING_EXTENDED_MOUSE_BUTTONS,
];

/// Default framebuffer pixel ceiling (configurable per client/session).
pub const MAX_FRAMEBUFFER_PIXELS_DEFAULT: u64 = MAX_FRAMEBUFFER_PIXELS;
pub const MAX_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;

pub const CLIPBOARD_TEXT: u32 = clipboard::FORMAT_TEXT;
pub const CLIPBOARD_CAPS: u32 = clipboard::ACTION_CAPS;
pub const CLIPBOARD_REQUEST: u32 = clipboard::ACTION_REQUEST;
pub const CLIPBOARD_PEEK: u32 = clipboard::ACTION_PEEK;
pub const CLIPBOARD_NOTIFY: u32 = clipboard::ACTION_NOTIFY;
pub const CLIPBOARD_PROVIDE: u32 = clipboard::ACTION_PROVIDE;

pub const FENCE_BLOCK_BEFORE: u32 = fence_flags::BLOCK_BEFORE;
pub const FENCE_BLOCK_AFTER: u32 = fence_flags::BLOCK_AFTER;
pub const FENCE_SYNC_NEXT: u32 = fence_flags::SYNC_NEXT;
pub const FENCE_REQUEST: u32 = fence_flags::REQUEST;

pub const BUTTON_LEFT: u8 = crate::rfb::vnc_core::input::buttons::LEFT as u8;
pub const BUTTON_MIDDLE: u8 = crate::rfb::vnc_core::input::buttons::MIDDLE as u8;
pub const BUTTON_RIGHT: u8 = crate::rfb::vnc_core::input::buttons::RIGHT as u8;
pub const WHEEL_UP: u8 = crate::rfb::vnc_core::input::buttons::WHEEL_UP as u8;
pub const WHEEL_DOWN: u8 = crate::rfb::vnc_core::input::buttons::WHEEL_DOWN as u8;
pub const WHEEL_LEFT: u8 = crate::rfb::vnc_core::input::buttons::WHEEL_LEFT as u8;
pub const WHEEL_RIGHT: u8 = crate::rfb::vnc_core::input::buttons::WHEEL_RIGHT as u8;

pub const DIRTY_FRAME_MAGIC: u8 = 0x02;
pub const RECT_RAW_RGBA: u8 = 0;
pub const RECT_DEFLATE_RGBA: u8 = 1;
pub const RECT_COPYRECT: u8 = 2;

/// Lightweight metadata for the current RFB framebuffer without copying pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramebufferMeta {
    pub width: u16,
    pub height: u16,
    pub geometry_rev: u64,
    pub frame_seq: u64,
}

/// Axis-aligned dirty region in framebuffer pixel coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRegion {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Live RGBA8888 remote framebuffer snapshot (owned copy for legacy callers).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Framebuffer {
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
    pub geometry_rev: u64,
    pub frame_seq: u64,
}

impl Framebuffer {
    /// Returns the RGBA pixel at `(x, y)` if in bounds.
    #[must_use]
    pub fn pixel_rgba(&self, x: u16, y: u16) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let offset = (usize::from(y) * usize::from(self.width) + usize::from(x)) * 4;
        let slice = self.rgba.get(offset..offset + 4)?;
        Some([slice[0], slice[1], slice[2], slice[3]])
    }
}

/// Borrowed read-only view of the live framebuffer and latest delta metadata,
/// held only for the duration of a [`RfbClient::wait_for_frame_after_with`] callback.
///
/// Enables unscaled incremental consumers to extract only small dirty sub-rectangles
/// directly under the state lock without allocating or cloning a full RGBA frame on
/// every update.
#[derive(Clone, Copy, Debug)]
pub struct FramebufferDeltaView<'a> {
    pub width: u16,
    pub height: u16,
    /// Live RGBA8888 framebuffer pixels (`width * height * 4` bytes).
    pub rgba: &'a [u8],
    pub geometry_rev: u64,
    pub frame_seq: u64,
    /// The `frame_seq` immediately preceding this update (`0` on initial frame or resize).
    pub prev_frame_seq: u64,
    /// True once server pixel rectangles have covered the current framebuffer geometry.
    pub pixel_ready: bool,
    /// True when downstream incremental subscribers must emit a `FULL_FRAME`.
    pub requires_full_frame: bool,
    /// True when the RFB update included an overlapping `CopyRect`.
    pub has_overlapping_copy_rect: bool,
    /// Merged dirty regions modified by the update that produced `frame_seq`.
    pub dirty_rects: &'a [DirtyRegion],
}

/// Zero-copy shared RGBA8888 framebuffer snapshot plus dirty-rect delta metadata
/// from the RFB `FramebufferUpdate` that produced `frame_seq`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedFramebuffer {
    pub width: u16,
    pub height: u16,
    /// Shared immutable RGBA8888 pixels (`width * height * 4` bytes).
    /// Cloned in O(1) across subscribers and specs while the framebuffer is unchanged.
    pub rgba: Arc<[u8]>,
    pub geometry_rev: u64,
    pub frame_seq: u64,
    /// The `frame_seq` immediately preceding this update (`0` on initial frame or resize).
    pub prev_frame_seq: u64,
    /// True when downstream incremental subscribers must emit a `FULL_FRAME`
    /// (initial frame, geometry resize, overlapping CopyRect, or dirty-area overflow).
    pub requires_full_frame: bool,
    /// True when the RFB update included a `CopyRect` whose source and destination overlapped.
    pub has_overlapping_copy_rect: bool,
    /// Merged dirty regions modified by the update that produced `frame_seq`.
    pub dirty_rects: Arc<[DirtyRegion]>,
}

impl SharedFramebuffer {
    /// Returns the RGBA pixel at `(x, y)` if in bounds.
    #[must_use]
    pub fn pixel_rgba(&self, x: u16, y: u16) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let offset = (usize::from(y) * usize::from(self.width) + usize::from(x)) * 4;
        let slice = self.rgba.get(offset..offset + 4)?;
        Some([slice[0], slice[1], slice[2], slice[3]])
    }
}

/// Negotiated server capability flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RfbSupports {
    pub continuous_updates: bool,
    pub fence: bool,
    pub extended_desktop_size: bool,
    pub extended_clipboard: bool,
    pub unicode_clipboard: bool,
    pub qemu_extended_key_event: bool,
    pub qemu_audio: bool,
    pub extended_mouse_buttons: bool,
}

/// One screen entry from `ExtendedDesktopSize`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RfbScreen {
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub flags: u32,
}

/// Configurable wire pacing for input events (milliseconds). Every limit can
/// be disabled with `0` (see each field's note).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RfbTiming {
    pub pointer_settle_ms: u64,
    pub click_down_ms: u64,
    pub double_click_gap_ms: u64,
    pub drag_start_settle_ms: u64,
    pub drag_press_settle_ms: u64,
    pub scroll_step_ms: u64,
    pub key_down_ms: u64,
    pub key_gap_ms: u64,
    pub hold_key_min_ms: u64,
    /// `0` = no upper bound.
    pub hold_key_max_ms: u64,
    pub text_shift_settle_ms: u64,
    pub text_key_down_ms: u64,
    pub text_char_gap_ms: u64,
    pub text_enter_gap_ms: u64,
    pub enter_down_ms: u64,
    pub paste_gap_ms: u64,
    pub paste_key_down_ms: u64,
    pub paste_enter_gap_ms: u64,
    /// Drag duration lower clamp; `0` = no lower bound.
    pub drag_min_ms: u64,
    /// Drag duration upper clamp; `0` = no upper bound.
    pub drag_max_ms: u64,
    /// Milliseconds per drag segment; `0` = single segment.
    pub drag_step_ms: u64,
    pub drag_min_segments: usize,
    /// `0` = no upper segment bound.
    pub drag_max_segments: usize,
    /// Minimum sleep per drag segment; `0` = no floor.
    pub drag_step_floor_ms: u64,
    /// Click repeat cap; `0` = no truncation.
    pub click_count_max: u8,
    /// Wait action upper clamp; `0` = no truncation.
    pub wait_max_ms: u64,
    /// Scroll deltas at or below this magnitude are sent as direct ticks.
    pub scroll_direct_max: i64,
    /// Scroll delta divisor above `scroll_direct_max`; `0` = direct ticks.
    pub scroll_divisor: u64,
    /// Scroll ticks per axis cap; `0` = no truncation.
    pub scroll_max_ticks: i32,
}

impl Default for RfbTiming {
    fn default() -> Self {
        Self {
            pointer_settle_ms: 10,
            click_down_ms: 24,
            double_click_gap_ms: 48,
            drag_start_settle_ms: 16,
            drag_press_settle_ms: 20,
            scroll_step_ms: 15,
            key_down_ms: 14,
            key_gap_ms: 10,
            hold_key_min_ms: 20,
            hold_key_max_ms: 10_000,
            text_shift_settle_ms: 6,
            text_key_down_ms: 12,
            text_char_gap_ms: 10,
            text_enter_gap_ms: 18,
            enter_down_ms: 16,
            paste_gap_ms: 40,
            paste_key_down_ms: 20,
            paste_enter_gap_ms: 25,
            drag_min_ms: 60,
            drag_max_ms: 5_000,
            drag_step_ms: 25,
            drag_min_segments: 5,
            drag_max_segments: 20,
            drag_step_floor_ms: 8,
            click_count_max: 3,
            wait_max_ms: 30_000,
            scroll_direct_max: 20,
            scroll_divisor: 120,
            scroll_max_ticks: 20,
        }
    }
}

impl RfbTiming {
    /// Zero pacing for deterministic fast tests (also disables clamps).
    #[must_use]
    pub const fn instant() -> Self {
        Self {
            pointer_settle_ms: 0,
            click_down_ms: 0,
            double_click_gap_ms: 0,
            drag_start_settle_ms: 0,
            drag_press_settle_ms: 0,
            scroll_step_ms: 0,
            key_down_ms: 0,
            key_gap_ms: 0,
            hold_key_min_ms: 0,
            hold_key_max_ms: 10_000,
            text_shift_settle_ms: 0,
            text_key_down_ms: 0,
            text_char_gap_ms: 0,
            text_enter_gap_ms: 0,
            enter_down_ms: 0,
            paste_gap_ms: 0,
            paste_key_down_ms: 0,
            paste_enter_gap_ms: 0,
            drag_min_ms: 0,
            drag_max_ms: 0,
            drag_step_ms: 0,
            drag_min_segments: 0,
            drag_max_segments: 0,
            drag_step_floor_ms: 0,
            click_count_max: 0,
            wait_max_ms: 0,
            scroll_direct_max: 20,
            scroll_divisor: 120,
            scroll_max_ticks: 20,
        }
    }
}

/// Client connection configuration.
#[derive(Clone)]
pub struct RfbClientOptions {
    pub target_id: String,
    pub shared: bool,
    pub password: Option<SecretString>,
    pub max_clipboard_bytes: usize,
    pub max_framebuffer_pixels: u64,
    pub timing: RfbTiming,
    pub request_canonical_pixel_format: bool,
    /// Invoked once when the established session ends (passive EOF, error,
    /// explicit close or drop). Used by the session manager to scrub the
    /// route password immediately.
    pub on_disconnect: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for RfbClientOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RfbClientOptions")
            .field("target_id", &self.target_id)
            .field("shared", &self.shared)
            .field("password", &self.password)
            .field("max_clipboard_bytes", &self.max_clipboard_bytes)
            .field("max_framebuffer_pixels", &self.max_framebuffer_pixels)
            .field("timing", &self.timing)
            .field(
                "request_canonical_pixel_format",
                &self.request_canonical_pixel_format,
            )
            .field(
                "on_disconnect",
                &self.on_disconnect.as_ref().map(|_| "[CALLBACK]"),
            )
            .finish()
    }
}

impl Default for RfbClientOptions {
    fn default() -> Self {
        Self {
            target_id: "rfb".to_owned(),
            shared: true,
            password: None,
            max_clipboard_bytes: MAX_CLIPBOARD_BYTES,
            max_framebuffer_pixels: MAX_FRAMEBUFFER_PIXELS_DEFAULT,
            timing: RfbTiming::default(),
            request_canonical_pixel_format: true,
            on_disconnect: None,
        }
    }
}

/// Derives the RFC 6143 §7.2.2 VNC DES key (ported helper).
#[must_use]
pub fn vnc_des_key(password: &str) -> Zeroizing<[u8; 8]> {
    des_key_from_password(password)
}

/// Encrypts the 16-byte VNC challenge using the ported VncAuth responder.
pub fn vnc_auth_response(
    challenge: &[u8; 16],
    password: &str,
) -> Result<Zeroizing<[u8; 16]>, RemoteDriverError> {
    respond_to_challenge(password, challenge)
        .map_err(|err| RemoteDriverError::Protocol(format!("VNC authentication: {err}")))
}

// ---------------------------------------------------------------------------
// Dirty-rect frame helpers (Dive wire packet format)
// ---------------------------------------------------------------------------

/// Dirty-rect video frame rectangle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyRect {
    pub encoding: u8,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub src_x: u16,
    pub src_y: u16,
    pub rgba: Vec<u8>,
}

impl DirtyRect {
    #[must_use]
    pub fn rgba(x: u16, y: u16, width: u16, height: u16, rgba: Vec<u8>) -> Self {
        Self {
            encoding: RECT_RAW_RGBA,
            x,
            y,
            width,
            height,
            src_x: 0,
            src_y: 0,
            rgba,
        }
    }

    #[must_use]
    pub fn copy_rect(x: u16, y: u16, width: u16, height: u16, src_x: u16, src_y: u16) -> Self {
        Self {
            encoding: RECT_COPYRECT,
            x,
            y,
            width,
            height,
            src_x,
            src_y,
            rgba: Vec::new(),
        }
    }
}

/// Header/options for [`pack_dirty_rect_frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRectFrameOptions {
    pub frame_seq: u32,
    pub fb_width: u16,
    pub fb_height: u16,
    pub key_frame: bool,
    pub takeover_active: bool,
    pub stream_epoch: u8,
}

impl Default for DirtyRectFrameOptions {
    fn default() -> Self {
        Self {
            frame_seq: 1,
            fb_width: 1,
            fb_height: 1,
            key_frame: false,
            takeover_active: false,
            stream_epoch: 0,
        }
    }
}

/// Unpacked dirty-rect frame packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyRectPacket {
    pub key_frame: bool,
    pub takeover_active: bool,
    pub stream_epoch: u8,
    pub frame_seq: u32,
    pub fb_width: u16,
    pub fb_height: u16,
    pub rects: Vec<DirtyRect>,
}

fn deflate_zlib(data: &[u8]) -> Result<Vec<u8>, RemoteDriverError> {
    use std::io::Write as _;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(data).map_err(|err| {
        RemoteDriverError::Protocol(format!("failed to compress zlib payload: {err}"))
    })?;
    encoder.finish().map_err(|err| {
        RemoteDriverError::Protocol(format!("failed to finish zlib payload: {err}"))
    })
}

/// Bounded one-shot zlib inflate. `Ok(None)` when output would exceed `max_out`.
fn inflate_bounded(input: &[u8], max_out: usize) -> Result<Option<Vec<u8>>, RemoteDriverError> {
    let mut decomp = Decompress::new(true);
    let mut out: Vec<u8> = Vec::new();
    let mut in_pos = 0usize;
    let mut guard = 0usize;
    loop {
        guard += 1;
        if guard > 100_000 {
            return Err(RemoteDriverError::Protocol(
                "corrupt zlib stream (iteration limit)".to_owned(),
            ));
        }
        let remaining = max_out.saturating_add(1).saturating_sub(out.len());
        if remaining == 0 {
            return Ok(None);
        }
        out.reserve(remaining.min(32 * 1024));
        let before_in = decomp.total_in();
        let before_out = decomp.total_out();
        let flush = if in_pos >= input.len() {
            FlushDecompress::Finish
        } else {
            FlushDecompress::None
        };
        let result = decomp.decompress_vec(&input[in_pos..], &mut out, flush);
        let consumed_in = (decomp.total_in() - before_in) as usize;
        let produced_out = (decomp.total_out() - before_out) as usize;
        in_pos = in_pos.saturating_add(consumed_in);
        if out.len() > max_out {
            return Ok(None);
        }
        match result {
            Ok(Status::StreamEnd) => return Ok(Some(out)),
            Ok(Status::Ok) | Ok(Status::BufError) => {
                if in_pos >= input.len() && produced_out == 0 && consumed_in == 0 {
                    return Err(RemoteDriverError::Protocol(
                        "truncated zlib payload".to_owned(),
                    ));
                }
                if consumed_in == 0 && produced_out == 0 && in_pos < input.len() {
                    return Err(RemoteDriverError::Protocol(
                        "corrupt zlib stream (no progress)".to_owned(),
                    ));
                }
            }
            Err(err) => {
                return Err(RemoteDriverError::Protocol(format!(
                    "zlib inflate failed: {err}"
                )));
            }
        }
    }
}

/// Borrowed variant of [`DirtyRect`] avoiding intermediate full-frame copies when packing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRectRef<'a> {
    pub encoding: u8,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub src_x: u16,
    pub src_y: u16,
    pub rgba: &'a [u8],
}

impl<'a> DirtyRectRef<'a> {
    #[must_use]
    pub const fn rgba(x: u16, y: u16, width: u16, height: u16, rgba: &'a [u8]) -> Self {
        Self {
            encoding: RECT_RAW_RGBA,
            x,
            y,
            width,
            height,
            src_x: 0,
            src_y: 0,
            rgba,
        }
    }

    #[must_use]
    pub const fn copy_rect(
        x: u16,
        y: u16,
        width: u16,
        height: u16,
        src_x: u16,
        src_y: u16,
    ) -> Self {
        Self {
            encoding: RECT_COPYRECT,
            x,
            y,
            width,
            height,
            src_x,
            src_y,
            rgba: &[],
        }
    }
}

/// Returns `true` when a `CopyRect` source and destination overlap in framebuffer coordinates.
#[must_use]
pub fn copy_rect_overlaps(
    dst_x: u16,
    dst_y: u16,
    width: u16,
    height: u16,
    src_x: u16,
    src_y: u16,
) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let dx0 = u32::from(dst_x);
    let dy0 = u32::from(dst_y);
    let dx1 = dx0 + u32::from(width);
    let dy1 = dy0 + u32::from(height);
    let sx0 = u32::from(src_x);
    let sy0 = u32::from(src_y);
    let sx1 = sx0 + u32::from(width);
    let sy1 = sy0 + u32::from(height);
    dx0 < sx1 && sx0 < dx1 && dy0 < sy1 && sy0 < dy1
}

/// Maximum number of raw dirty rects tracked before coalescing to a full frame.
const MAX_RAW_DIRTY_RECTS: usize = 256;
/// Maximum number of merged dirty rects emitted incrementally before falling back to full frame.
const MAX_MERGED_DIRTY_RECTS: usize = 64;

/// Clamps and coalesces overlapping or edge-adjacent dirty regions within `fb_w x fb_h`.
///
/// Returns `(merged_regions, fallback_to_full_frame)`. When `fallback_to_full_frame` is `true`,
/// callers should send a single `FULL_FRAME` instead of incremental rects.
#[must_use]
pub fn merge_dirty_regions(
    rects: &[DirtyRegion],
    fb_w: u16,
    fb_h: u16,
) -> (Vec<DirtyRegion>, bool) {
    if fb_w == 0 || fb_h == 0 || rects.is_empty() {
        return (Vec::new(), false);
    }
    if rects.len() > MAX_RAW_DIRTY_RECTS {
        return (Vec::new(), true);
    }

    let fb_w32 = u32::from(fb_w);
    let fb_h32 = u32::from(fb_h);
    let mut merged: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(rects.len());
    for r in rects {
        if r.width == 0 || r.height == 0 {
            continue;
        }
        let x0 = u32::from(r.x).min(fb_w32);
        let y0 = u32::from(r.y).min(fb_h32);
        let x1 = u32::from(r.x).saturating_add(u32::from(r.width)).min(fb_w32);
        let y1 = u32::from(r.y).saturating_add(u32::from(r.height)).min(fb_h32);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        merged.push((x0, y0, x1, y1));
    }
    if merged.is_empty() {
        return (Vec::new(), false);
    }

    let can_merge = |a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)| -> bool {
        let overlaps = a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3;
        let horiz_touch = a.1 == b.1 && a.3 == b.3 && (a.2 == b.0 || b.2 == a.0);
        let vert_touch = a.0 == b.0 && a.2 == b.2 && (a.3 == b.1 || b.3 == a.1);
        overlaps || horiz_touch || vert_touch
    };

    let mut changed = true;
    while changed {
        changed = false;
        let mut i = 0;
        while i < merged.len() {
            let mut j = i + 1;
            while j < merged.len() {
                if can_merge(merged[i], merged[j]) {
                    let a = merged[i];
                    let b = merged.swap_remove(j);
                    merged[i] = (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3));
                    changed = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
    }

    merged.sort_unstable_by_key(|&(x0, y0, x1, y1)| (y0, x0, y1, x1));

    let total_fb_area = u64::from(fb_w) * u64::from(fb_h);
    let mut dirty_area = 0u64;
    let out: Vec<DirtyRegion> = merged
        .into_iter()
        .map(|(x0, y0, x1, y1)| {
            let w = (x1 - x0) as u16;
            let h = (y1 - y0) as u16;
            dirty_area = dirty_area.saturating_add(u64::from(w) * u64::from(h));
            DirtyRegion {
                x: x0 as u16,
                y: y0 as u16,
                width: w,
                height: h,
            }
        })
        .collect();

    let covers_whole = out.len() == 1
        && out[0].x == 0
        && out[0].y == 0
        && out[0].width == fb_w
        && out[0].height == fb_h;
    let too_many_or_too_large =
        out.len() > MAX_MERGED_DIRTY_RECTS || dirty_area.saturating_mul(100) >= total_fb_area.saturating_mul(65);
    (out, covers_whole || too_many_or_too_large)
}

/// Extracts a tightly-packed RGBA8888 sub-rectangle from a row-major framebuffer slice.
#[must_use]
pub fn extract_rgba_subrect(
    fb_rgba: &[u8],
    fb_width: u16,
    region: DirtyRegion,
) -> Option<Vec<u8>> {
    if region.width == 0 || region.height == 0 || fb_width == 0 {
        return None;
    }
    let fb_w = usize::from(fb_width);
    let rx = usize::from(region.x);
    let ry = usize::from(region.y);
    let rw = usize::from(region.width);
    let rh = usize::from(region.height);
    if rx.checked_add(rw)? > fb_w {
        return None;
    }
    let row_bytes = rw.checked_mul(4)?;
    let fb_stride = fb_w.checked_mul(4)?;
    let last_end = (ry.checked_add(rh)?.checked_sub(1)?)
        .checked_mul(fb_stride)?
        .checked_add(rx.checked_mul(4)?)?
        .checked_add(row_bytes)?;
    if last_end > fb_rgba.len() {
        return None;
    }
    let mut out = Vec::with_capacity(row_bytes.checked_mul(rh)?);
    for row in 0..rh {
        let start = (ry + row) * fb_stride + rx * 4;
        out.extend_from_slice(&fb_rgba[start..start + row_bytes]);
    }
    Some(out)
}

/// Applies an unpacked [`DirtyRectPacket`] onto a caller-owned RGBA8888 canvas.
///
/// Mirrors the wire receiver semantics (full-frame resize on `key_frame` or matching
/// geometry, overlap-safe CopyRect, and exact RGBA blit) for receiver verification.
pub fn apply_dirty_rect_packet(
    canvas: &mut Vec<u8>,
    canvas_w: &mut u16,
    canvas_h: &mut u16,
    pkt: &DirtyRectPacket,
) -> Result<(), RemoteDriverError> {
    let fw = usize::from(pkt.fb_width);
    let fh = usize::from(pkt.fb_height);
    let expected_len = fw
        .checked_mul(fh)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| RemoteDriverError::Protocol("dirty-rect canvas dimensions overflow".to_owned()))?;
    if *canvas_w != pkt.fb_width || *canvas_h != pkt.fb_height || canvas.len() != expected_len {
        if !pkt.key_frame {
            return Err(RemoteDriverError::Protocol(format!(
                "dirty-rect delta dimension mismatch: canvas {}x{} vs packet {}x{}",
                *canvas_w, *canvas_h, pkt.fb_width, pkt.fb_height
            )));
        }
        *canvas_w = pkt.fb_width;
        *canvas_h = pkt.fb_height;
        canvas.clear();
        canvas.resize(expected_len, 0);
    }
    for rect in &pkt.rects {
        let rx = usize::from(rect.x);
        let ry = usize::from(rect.y);
        let rw = usize::from(rect.width);
        let rh = usize::from(rect.height);
        if rx.saturating_add(rw) > fw || ry.saturating_add(rh) > fh {
            return Err(RemoteDriverError::Protocol(format!(
                "dirty rect {}x{} at {},{} out of {}x{} bounds",
                rect.width, rect.height, rect.x, rect.y, pkt.fb_width, pkt.fb_height
            )));
        }
        if rw == 0 || rh == 0 {
            continue;
        }
        if rect.encoding == RECT_COPYRECT {
            let sx = usize::from(rect.src_x);
            let sy = usize::from(rect.src_y);
            if sx.saturating_add(rw) > fw || sy.saturating_add(rh) > fh {
                return Err(RemoteDriverError::Protocol(format!(
                    "CopyRect source {},{} ({}x{}) out of {}x{} bounds",
                    rect.src_x, rect.src_y, rect.width, rect.height, pkt.fb_width, pkt.fb_height
                )));
            }
            let row_bytes = rw * 4;
            let mut copy_row = |row: usize| {
                let src = ((sy + row) * fw + sx) * 4;
                let dst = ((ry + row) * fw + rx) * 4;
                canvas.copy_within(src..src + row_bytes, dst);
            };
            if ry > sy {
                for row in (0..rh).rev() {
                    copy_row(row);
                }
            } else {
                for row in 0..rh {
                    copy_row(row);
                }
            }
        } else {
            let row_bytes = rw * 4;
            let needed = row_bytes * rh;
            if rect.rgba.len() < needed {
                return Err(RemoteDriverError::Protocol(format!(
                    "dirty rect RGBA payload too short: {} < {}",
                    rect.rgba.len(),
                    needed
                )));
            }
            for row in 0..rh {
                let src = row * row_bytes;
                let dst = ((ry + row) * fw + rx) * 4;
                canvas[dst..dst + row_bytes].copy_from_slice(&rect.rgba[src..src + row_bytes]);
            }
        }
    }
    Ok(())
}

/// Packs a dirty-rect frame wire packet (magic `0x02`, Raw/Deflate/CopyRect) from borrowed
/// slices without cloning raw RGBA buffers.
pub fn pack_dirty_rect_frame_borrowed(
    options: &DirtyRectFrameOptions,
    rects: &[DirtyRectRef<'_>],
) -> Result<Vec<u8>, RemoteDriverError> {
    let mut parts: Vec<u8> = Vec::new();
    let flags = u8::from(options.key_frame)
        | (u8::from(options.takeover_active) << 1)
        | ((options.stream_epoch & 0x3f) << 2);
    parts.push(DIRTY_FRAME_MAGIC);
    parts.push(flags);
    parts.extend_from_slice(&options.frame_seq.to_be_bytes());
    parts.extend_from_slice(&options.fb_width.max(1).to_be_bytes());
    parts.extend_from_slice(&options.fb_height.max(1).to_be_bytes());
    let rect_count = rects.len().min(u16::MAX as usize) as u16;
    parts.extend_from_slice(&rect_count.to_be_bytes());

    for rect in rects.iter().take(usize::from(rect_count)) {
        if rect.encoding == RECT_COPYRECT {
            parts.push(RECT_COPYRECT);
            parts.extend_from_slice(&rect.x.to_be_bytes());
            parts.extend_from_slice(&rect.y.to_be_bytes());
            parts.extend_from_slice(&rect.width.to_be_bytes());
            parts.extend_from_slice(&rect.height.to_be_bytes());
            parts.extend_from_slice(&rect.src_x.to_be_bytes());
            parts.extend_from_slice(&rect.src_y.to_be_bytes());
            continue;
        }
        let compressed: Option<Vec<u8>> = if rect.rgba.len() <= 512 {
            None
        } else {
            let deflated = deflate_zlib(rect.rgba)?;
            if deflated.len() < rect.rgba.len() {
                Some(deflated)
            } else {
                None
            }
        };
        let (enc, final_slice): (u8, &[u8]) = match compressed.as_deref() {
            Some(buf) => (RECT_DEFLATE_RGBA, buf),
            None => (RECT_RAW_RGBA, rect.rgba),
        };
        let len_u32 = u32::try_from(final_slice.len()).map_err(|_| {
            RemoteDriverError::InvalidArguments("dirty rect payload exceeds u32".to_owned())
        })?;
        parts.push(enc);
        parts.extend_from_slice(&rect.x.to_be_bytes());
        parts.extend_from_slice(&rect.y.to_be_bytes());
        parts.extend_from_slice(&rect.width.to_be_bytes());
        parts.extend_from_slice(&rect.height.to_be_bytes());
        parts.extend_from_slice(&len_u32.to_be_bytes());
        parts.extend_from_slice(final_slice);
    }
    Ok(parts)
}

/// Packs a dirty-rect frame wire packet (magic `0x02`, Raw/Deflate/CopyRect).
pub fn pack_dirty_rect_frame(
    options: &DirtyRectFrameOptions,
    rects: &[DirtyRect],
) -> Result<Vec<u8>, RemoteDriverError> {
    let borrowed: Vec<DirtyRectRef<'_>> = rects
        .iter()
        .map(|r| DirtyRectRef {
            encoding: r.encoding,
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
            src_x: r.src_x,
            src_y: r.src_y,
            rgba: &r.rgba,
        })
        .collect();
    pack_dirty_rect_frame_borrowed(options, &borrowed)
}

/// Unpacks a dirty-rect frame wire packet.
pub fn unpack_dirty_rect_frame(buf: &[u8]) -> Result<DirtyRectPacket, RemoteDriverError> {
    if buf.len() < 12 || buf[0] != DIRTY_FRAME_MAGIC {
        return Err(RemoteDriverError::Protocol(
            "invalid dirty-rect frame header".to_owned(),
        ));
    }
    let flags = buf[1];
    let frame_seq = u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]);
    let fb_width = u16::from_be_bytes([buf[6], buf[7]]);
    let fb_height = u16::from_be_bytes([buf[8], buf[9]]);
    let rect_count = usize::from(u16::from_be_bytes([buf[10], buf[11]]));
    let max_inflate = usize::from(fb_width)
        .saturating_mul(usize::from(fb_height))
        .saturating_mul(4);
    let mut rects = Vec::with_capacity(rect_count.min(1024));
    let mut offset = 12usize;
    for _ in 0..rect_count {
        if offset + 13 > buf.len() {
            return Err(RemoteDriverError::Protocol(
                "truncated dirty-rect frame rect header".to_owned(),
            ));
        }
        let enc = buf[offset];
        let x = u16::from_be_bytes([buf[offset + 1], buf[offset + 2]]);
        let y = u16::from_be_bytes([buf[offset + 3], buf[offset + 4]]);
        let width = u16::from_be_bytes([buf[offset + 5], buf[offset + 6]]);
        let height = u16::from_be_bytes([buf[offset + 7], buf[offset + 8]]);
        if enc == RECT_COPYRECT {
            let src_x = u16::from_be_bytes([buf[offset + 9], buf[offset + 10]]);
            let src_y = u16::from_be_bytes([buf[offset + 11], buf[offset + 12]]);
            rects.push(DirtyRect::copy_rect(x, y, width, height, src_x, src_y));
            offset += 13;
        } else {
            let data_len = u32::from_be_bytes([
                buf[offset + 9],
                buf[offset + 10],
                buf[offset + 11],
                buf[offset + 12],
            ]) as usize;
            offset += 13;
            if offset + data_len > buf.len() {
                return Err(RemoteDriverError::Protocol(
                    "truncated dirty-rect frame payload".to_owned(),
                ));
            }
            let slice = &buf[offset..offset + data_len];
            offset += data_len;
            let rgba = match enc {
                RECT_RAW_RGBA => slice.to_vec(),
                RECT_DEFLATE_RGBA => {
                    inflate_bounded(slice, max_inflate.max(1))?.ok_or_else(|| {
                        RemoteDriverError::Protocol(
                            "dirty-rect deflate payload exceeds framebuffer bound".to_owned(),
                        )
                    })?
                }
                other => {
                    return Err(RemoteDriverError::Protocol(format!(
                        "unsupported dirty-rect encoding {other}"
                    )));
                }
            };
            rects.push(DirtyRect {
                encoding: enc,
                x,
                y,
                width,
                height,
                src_x: 0,
                src_y: 0,
                rgba,
            });
        }
    }
    Ok(DirtyRectPacket {
        key_frame: flags & 1 != 0,
        takeover_active: flags & 2 != 0,
        stream_epoch: (flags >> 2) & 0x3f,
        frame_seq,
        fb_width,
        fb_height,
        rects,
    })
}

fn default_button() -> u8 {
    BUTTON_LEFT
}
fn default_click_count() -> u8 {
    1
}
fn default_drag_ms() -> u64 {
    260
}
fn default_hold_ms() -> u64 {
    300
}

/// High-level RFB action for ordered batch execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RfbAction {
    Move {
        x: i64,
        y: i64,
    },
    Pointer {
        button_mask: u8,
        x: i64,
        y: i64,
    },
    Click {
        x: i64,
        y: i64,
        #[serde(default = "default_button")]
        button: u8,
        #[serde(default = "default_click_count")]
        count: u8,
    },
    MouseDown {
        #[serde(default)]
        x: Option<i64>,
        #[serde(default)]
        y: Option<i64>,
        #[serde(default = "default_button")]
        button: u8,
    },
    MouseUp {
        #[serde(default)]
        x: Option<i64>,
        #[serde(default)]
        y: Option<i64>,
        #[serde(default = "default_button")]
        button: u8,
    },
    Drag {
        start_x: i64,
        start_y: i64,
        end_x: i64,
        end_y: i64,
        #[serde(default = "default_button")]
        button: u8,
        #[serde(default = "default_drag_ms")]
        duration_ms: u64,
    },
    Scroll {
        #[serde(default)]
        x: Option<i64>,
        #[serde(default)]
        y: Option<i64>,
        #[serde(default)]
        delta_x: i32,
        #[serde(default)]
        delta_y: i32,
    },
    Key {
        keys: String,
    },
    HoldKey {
        keys: String,
        #[serde(default = "default_hold_ms")]
        duration_ms: u64,
    },
    Text {
        text: String,
        #[serde(default)]
        submit: bool,
    },
    ClipboardSet {
        text: String,
    },
    RawKey {
        down: bool,
        keysym: u32,
        #[serde(default)]
        xt_scancode: u32,
    },
    Wait {
        duration_ms: u64,
    },
}

/// Ordered batch of RFB actions with non-idempotent delivery guarantees.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RfbActionBatch {
    pub actions: Vec<RfbAction>,
}

impl RfbActionBatch {
    #[must_use]
    pub fn new(actions: Vec<RfbAction>) -> Self {
        Self { actions }
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.actions.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }
    pub fn push(&mut self, action: RfbAction) {
        self.actions.push(action);
    }
}

impl From<Vec<RfbAction>> for RfbActionBatch {
    fn from(actions: Vec<RfbAction>) -> Self {
        Self { actions }
    }
}

/// Per-step outcome detail inside [`RfbBatchResult`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RfbStepResult {
    pub index: usize,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Structured batch execution result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RfbBatchResult {
    pub outcome: DeliveryOutcome,
    pub completed_steps: usize,
    pub step_results: Vec<RfbStepResult>,
    pub bytes_sent: bool,
}

#[derive(Clone, Debug)]
struct HeldKey {
    keysym: u32,
    xt_scancode: u32,
}

enum PreparedAction {
    Move { x: i64, y: i64 },
    Pointer { button_mask: u8, x: i64, y: i64 },
    Click { x: i64, y: i64, button: u8, count: u8 },
    MouseDown { pos: Option<(i64, i64)>, button: u8 },
    MouseUp { pos: Option<(i64, i64)>, button: u8 },
    Drag { start_x: i64, start_y: i64, end_x: i64, end_y: i64, button: u8, duration_ms: u64 },
    Scroll { pos: Option<(i64, i64)>, delta_x: i32, delta_y: i32 },
    Key { chord: Vec<RfbKey> },
    HoldKey { chord: Vec<RfbKey>, duration_ms: u64 },
    TextKeystrokes { chars: Vec<crate::rfb::scancode::AsciiRfbKey>, submit: bool },
    TextClipboard { text: String, paste_chord: Vec<RfbKey>, submit: bool },
    ClipboardSet { text: String },
    RawKey { down: bool, keysym: u32, xt_scancode: u32 },
    Wait { duration_ms: u64 },
}

impl PreparedAction {
    fn kind(&self) -> &'static str {
        match self {
            Self::Move { .. } => "move",
            Self::Pointer { .. } => "pointer",
            Self::Click { .. } => "click",
            Self::MouseDown { .. } => "mouse_down",
            Self::MouseUp { .. } => "mouse_up",
            Self::Drag { .. } => "drag",
            Self::Scroll { .. } => "scroll",
            Self::Key { .. } => "key",
            Self::HoldKey { .. } => "hold_key",
            Self::TextKeystrokes { .. } | Self::TextClipboard { .. } => "text",
            Self::ClipboardSet { .. } => "clipboard_set",
            Self::RawKey { .. } => "raw_key",
            Self::Wait { .. } => "wait",
        }
    }
}

struct ClientState {
    fb: crate::rfb::vnc_core::pixel::Framebuffer,
    /// Lazily materialized immutable RGBA snapshot reused across zero-copy readers
    /// while `fb` is unchanged (`None` whenever `fb` is mutated or resized).
    cached_rgba: Option<Arc<[u8]>>,
    geometry_rev: u64,
    frame_seq: u64,
    last_update_prev_seq: u64,
    last_update_requires_full_frame: bool,
    last_update_has_overlapping_copy: bool,
    last_update_dirty_rects: Arc<[DirtyRegion]>,
    pixel_format: PixelFormat,
    server_pixel_format: PixelFormat,
    desktop_name: String,
    supports: RfbSupports,
    screens: Vec<RfbScreen>,
    initial_complete: bool,
    /// Per-pixel coverage bitmap of real server rect updates for the current
    /// geometry (reset on every resize and non-incremental request).
    initial_pixels: Vec<bool>,
    initial_covered_area: usize,
    initial_saw_pixel_rect: bool,
    pixel_ready: bool,
    update_serial: u64,
    bell_count: u64,
    continuous_updates_active: bool,
    last_clipboard_text: Option<String>,
    clipboard_generation: u64,
    outbound_clipboard_text: Option<String>,
    /// Single clipboard negotiation state source (ported from DeskVNC).
    clipboard: clipboard::ClipboardState,
    /// Server-announced max unsolicited text size from its CAPS message
    /// (Dive's configurable inbound limit, not a second flags store).
    server_clipboard_text_limit: usize,
    server_owns_clipboard: bool,
    clipboard_echo: bool,
    held_button_mask: u8,
    last_pointer_x: u16,
    last_pointer_y: u16,
    held_keys: BTreeMap<(u32, u32), HeldKey>,
    close_reason: Option<String>,
}

impl ClientState {
    fn new(
        width: u16,
        height: u16,
        pixel_format: PixelFormat,
        server_pixel_format: PixelFormat,
        desktop_name: String,
    ) -> Self {
        let len = usize::from(width) * usize::from(height);
        Self {
            fb: crate::rfb::vnc_core::pixel::Framebuffer::new(width, height),
            cached_rgba: None,
            geometry_rev: 1,
            frame_seq: 0,
            last_update_prev_seq: 0,
            last_update_requires_full_frame: true,
            last_update_has_overlapping_copy: false,
            last_update_dirty_rects: Arc::from(Vec::new()),
            pixel_format,
            server_pixel_format,
            desktop_name,
            supports: RfbSupports::default(),
            screens: Vec::new(),
            initial_complete: false,
            initial_pixels: vec![false; len],
            initial_covered_area: 0,
            initial_saw_pixel_rect: false,
            pixel_ready: false,
            update_serial: 0,
            bell_count: 0,
            continuous_updates_active: false,
            last_clipboard_text: None,
            clipboard_generation: 0,
            outbound_clipboard_text: None,
            clipboard: clipboard::ClipboardState::new(),
            server_clipboard_text_limit: 0,
            server_owns_clipboard: true,
            clipboard_echo: false,
            held_button_mask: 0,
            last_pointer_x: 0,
            last_pointer_y: 0,
            held_keys: BTreeMap::new(),
            close_reason: None,
        }
    }

    fn meta(&self) -> FramebufferMeta {
        FramebufferMeta {
            width: self.fb.width(),
            height: self.fb.height(),
            geometry_rev: self.geometry_rev,
            frame_seq: self.frame_seq,
        }
    }

    fn shared_rgba(&mut self) -> Arc<[u8]> {
        if let Some(cached) = self.cached_rgba.as_ref() {
            return Arc::clone(cached);
        }
        let arc: Arc<[u8]> = Arc::from(self.fb.as_rgba());
        self.cached_rgba = Some(Arc::clone(&arc));
        arc
    }

    fn shared_snapshot(&mut self) -> SharedFramebuffer {
        let rgba = self.shared_rgba();
        SharedFramebuffer {
            width: self.fb.width(),
            height: self.fb.height(),
            rgba,
            geometry_rev: self.geometry_rev,
            frame_seq: self.frame_seq,
            prev_frame_seq: self.last_update_prev_seq,
            requires_full_frame: self.last_update_requires_full_frame,
            has_overlapping_copy_rect: self.last_update_has_overlapping_copy,
            dirty_rects: Arc::clone(&self.last_update_dirty_rects),
        }
    }

    fn snapshot(&self) -> Framebuffer {
        let rgba = match self.cached_rgba.as_deref() {
            Some(cached) => cached.to_vec(),
            None => self.fb.as_rgba().to_vec(),
        };
        Framebuffer {
            width: self.fb.width(),
            height: self.fb.height(),
            rgba,
            geometry_rev: self.geometry_rev,
            frame_seq: self.frame_seq,
        }
    }

    fn begin_initial_request(&mut self) {
        if self.initial_complete {
            return;
        }
        let len = usize::from(self.fb.width()) * usize::from(self.fb.height());
        if self.initial_pixels.len() != len {
            self.initial_pixels = vec![false; len];
        } else {
            self.initial_pixels.fill(false);
        }
        self.initial_covered_area = 0;
        self.initial_saw_pixel_rect = false;
    }

    fn finish_coverage_check(&mut self, total: usize) {
        if !self.initial_complete && total > 0 && self.initial_covered_area >= total {
            self.initial_complete = true;
            self.pixel_ready = true;
        }
    }

    /// Marks the pixels of a decoded Raw/Zlib rectangle as covered.
    fn mark_covered_rect(&mut self, x: u16, y: u16, w: u16, h: u16) {
        if w == 0 || h == 0 {
            return;
        }
        self.initial_saw_pixel_rect = true;
        if self.initial_complete {
            return;
        }
        let fb_w = usize::from(self.fb.width());
        let fb_h = usize::from(self.fb.height());
        let total = fb_w.saturating_mul(fb_h);
        if self.initial_pixels.len() != total {
            self.initial_pixels = vec![false; total];
            self.initial_covered_area = 0;
        }
        let x0 = usize::from(x);
        let y0 = usize::from(y);
        let x1 = (x0 + usize::from(w)).min(fb_w);
        let y1 = (y0 + usize::from(h)).min(fb_h);
        for row in y0..y1 {
            let base = row * fb_w;
            for col in x0..x1 {
                let idx = base + col;
                if let Some(slot) = self.initial_pixels.get_mut(idx) {
                    if !*slot {
                        *slot = true;
                        self.initial_covered_area = self.initial_covered_area.saturating_add(1);
                    }
                }
            }
        }
        self.finish_coverage_check(total);
    }

    /// Marks a CopyRect destination as covered only where the source pixel was
    /// already covered before this copy (a copy from uncovered memory is not
    /// real server pixel data).
    fn mark_covered_copy(&mut self, x: u16, y: u16, w: u16, h: u16, src_x: u16, src_y: u16) {
        if w == 0 || h == 0 {
            return;
        }
        self.initial_saw_pixel_rect = true;
        if self.initial_complete {
            return;
        }
        let fb_w = usize::from(self.fb.width());
        let fb_h = usize::from(self.fb.height());
        let total = fb_w.saturating_mul(fb_h);
        if self.initial_pixels.len() != total {
            self.initial_pixels = vec![false; total];
            self.initial_covered_area = 0;
        }
        let dx0 = usize::from(x);
        let dy0 = usize::from(y);
        let sx0 = usize::from(src_x);
        let sy0 = usize::from(src_y);
        let dx1 = (dx0 + usize::from(w)).min(fb_w);
        let dy1 = (dy0 + usize::from(h)).min(fb_h);
        let mut newly_covered: Vec<usize> = Vec::new();
        for dy in dy0..dy1 {
            for dx in dx0..dx1 {
                let sx = sx0 + (dx - dx0);
                let sy = sy0 + (dy - dy0);
                if sx >= fb_w || sy >= fb_h {
                    continue;
                }
                let src_idx = sy * fb_w + sx;
                let dst_idx = dy * fb_w + dx;
                let src_cov = self.initial_pixels.get(src_idx).copied().unwrap_or(false);
                let dst_cov = self.initial_pixels.get(dst_idx).copied().unwrap_or(false);
                if src_cov && !dst_cov {
                    newly_covered.push(dst_idx);
                }
            }
        }
        for idx in newly_covered {
            if let Some(slot) = self.initial_pixels.get_mut(idx) {
                if !*slot {
                    *slot = true;
                    self.initial_covered_area = self.initial_covered_area.saturating_add(1);
                }
            }
        }
        self.finish_coverage_check(total);
    }

    fn resize_framebuffer(
        &mut self,
        width: u16,
        height: u16,
        max_pixels: u64,
    ) -> Result<bool, RemoteDriverError> {
        if width == 0 || height == 0 {
            return Err(RemoteDriverError::Protocol(format!(
                "RFB framebuffer geometry {width}x{height} is empty"
            )));
        }
        check_framebuffer_size_limit(width, height, max_pixels).map_err(|err| {
            RemoteDriverError::Protocol(err.to_string())
        })?;
        if width == self.fb.width() && height == self.fb.height() {
            return Ok(false);
        }
        self.fb.resize(width, height);
        self.cached_rgba = None;
        self.geometry_rev = self.geometry_rev.saturating_add(1);
        self.last_update_requires_full_frame = true;
        self.last_update_has_overlapping_copy = false;
        self.last_update_dirty_rects = Arc::from(Vec::new());
        self.pixel_ready = false;
        self.initial_complete = false;
        let len = usize::from(width) * usize::from(height);
        self.initial_pixels = vec![false; len];
        self.initial_covered_area = 0;
        self.initial_saw_pixel_rect = false;
        Ok(true)
    }
}

struct ClientShared {
    target_id: String,
    max_clipboard_bytes: usize,
    max_framebuffer_pixels: u64,
    timing: RfbTiming,
    /// Full in-memory password copy kept ONLY for scrub-in-place diagnostics
    /// while the connection is live. Cleared (zeroized) immediately when the
    /// reader task ends, `close()` runs, or the disconnect hook fires.
    password_redaction: StdMutex<Option<Zeroizing<String>>>,
    on_disconnect: Option<Arc<dyn Fn() + Send + Sync>>,
    hook_fired: AtomicBool,
    state: Mutex<ClientState>,
    disconnected: AtomicBool,
    notify: Notify,
}

impl ClientShared {
    fn clear_password_copy(&self) {
        let taken = lock_password_copy(&self.password_redaction).take();
        drop(taken);
    }
}

fn lock_password_copy(
    mutex: &StdMutex<Option<Zeroizing<String>>>,
) -> std::sync::MutexGuard<'_, Option<Zeroizing<String>>> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn fire_on_disconnect(shared: &Arc<ClientShared>) {
    shared.clear_password_copy();
    if !shared.hook_fired.swap(true, Ordering::SeqCst) {
        if let Some(cb) = &shared.on_disconnect {
            cb();
        }
    }
}

fn redact_with(password: Option<&str>, text: String) -> String {
    redact_diagnostic_text(&text, password)
}

/// Redacts `text` against the live password copy (if still cached).
fn redact_shared(shared: &ClientShared, text: &str) -> String {
    let guard = lock_password_copy(&shared.password_redaction);
    let password = guard.as_ref().map(|s| s.as_str());
    redact_with(password, text.to_owned())
}

fn map_core_err_shared(err: VncError, shared: &ClientShared) -> RemoteDriverError {
    let guard = lock_password_copy(&shared.password_redaction);
    let password = guard.as_ref().map(|s| s.as_str());
    map_core_err(err, &shared.target_id, password)
}

fn map_core_err(err: VncError, target_id: &str, password: Option<&str>) -> RemoteDriverError {
    let mapped = match err {
        VncError::ConnectionClosed => RemoteDriverError::Transport(format!(
            "RFB connection closed by peer on {target_id}"
        )),
        VncError::Io(io) => {
            RemoteDriverError::Transport(format!("RFB I/O error on {target_id}: {io}"))
        }
        VncError::Timeout => RemoteDriverError::Transport(format!(
            "RFB operation timed out on {target_id}"
        )),
        VncError::UnsupportedVersion(msg) => RemoteDriverError::Protocol(format!(
            "unsupported RFB version on {target_id}: {msg}"
        )),
        VncError::NoSupportedSecurityType(offered) => {
            RemoteDriverError::AuthRequired {
                target_id: target_id.to_owned(),
                message: format!(
                    "server offers security types {offered:?}; supported types are None(1) and VncAuth(2)"
                ),
            }
        }
        VncError::CredentialsRequired(msg) => RemoteDriverError::AuthRequired {
            target_id: target_id.to_owned(),
            message: msg,
        },
        VncError::AuthFailed(msg) => RemoteDriverError::AuthFailed {
            target_id: target_id.to_owned(),
            message: msg,
        },
        other => RemoteDriverError::Protocol(format!("RFB protocol error on {target_id}: {other}")),
    };
    match mapped {
        RemoteDriverError::AuthRequired { target_id, message } => RemoteDriverError::AuthRequired {
            target_id,
            message: redact_with(password, message),
        },
        RemoteDriverError::AuthFailed { target_id, message } => RemoteDriverError::AuthFailed {
            target_id,
            message: redact_with(password, message),
        },
        RemoteDriverError::Protocol(msg) => {
            RemoteDriverError::Protocol(redact_with(password, msg))
        }
        RemoteDriverError::Transport(msg) => {
            RemoteDriverError::Transport(redact_with(password, msg))
        }
        other => other,
    }
}

async fn write_client_bytes<S>(
    writer: &Mutex<WriteHalf<S>>,
    bytes: &[u8],
) -> Result<(), RemoteDriverError>
where
    S: AsyncWrite + Unpin,
{
    let mut guard = writer.lock().await;
    guard
        .write_all(bytes)
        .await
        .map_err(|err| RemoteDriverError::Transport(format!("RFB write failed: {err}")))?;
    guard
        .flush()
        .await
        .map_err(|err| RemoteDriverError::Transport(format!("RFB flush failed: {err}")))?;
    Ok(())
}

async fn read_reason_string<R>(reader: &mut R, limit: usize) -> Result<String, RemoteDriverError>
where
    R: AsyncRead + Unpin,
{
    let mut len_bytes = [0u8; 4];
    reader.read_exact(&mut len_bytes).await.map_err(|err| {
        RemoteDriverError::Transport(format!("RFB read failed (reason-length): {err}"))
    })?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > limit {
        return Err(RemoteDriverError::Protocol(format!(
            "RFB reason string length {len} exceeds limit {limit}"
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.map_err(|err| {
        RemoteDriverError::Transport(format!("RFB read failed (reason-string): {err}"))
    })?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn read_exact_array<R, const N: usize>(reader: &mut R) -> Result<[u8; N], RemoteDriverError>
where
    R: AsyncRead + Unpin,
{
    let mut buf = [0u8; N];
    reader.read_exact(&mut buf).await.map_err(|err| {
        RemoteDriverError::Transport(format!("RFB read failed: {err}"))
    })?;
    Ok(buf)
}

async fn skip_bytes<R>(reader: &mut R, mut remaining: usize) -> Result<(), RemoteDriverError>
where
    R: AsyncRead + Unpin,
{
    let mut scratch = [0u8; 4096];
    while remaining > 0 {
        let take = remaining.min(scratch.len());
        reader.read_exact(&mut scratch[..take]).await.map_err(|err| {
            RemoteDriverError::Transport(format!("RFB read failed (skip): {err}"))
        })?;
        remaining -= take;
    }
    Ok(())
}

fn extended_cut_text_message(body: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(1 + body.len());
    msg.push(CLIENT_MSG_CUT_TEXT);
    msg.extend_from_slice(body);
    msg
}

/// Re-frames a ServerCutText body (`3 pad + i32 length + payload`) for the
/// ported clipboard layer, which parses the whole message body.
fn frame_cut_text_body(negative: bool, payload: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(7 + payload.len());
    framed.extend_from_slice(&[0, 0, 0]);
    let length = if negative {
        -(payload.len() as i64) as i32
    } else {
        payload.len() as i32
    };
    framed.extend_from_slice(&length.to_be_bytes());
    framed.extend_from_slice(payload);
    framed
}

/// Handles an Extended Clipboard payload (`flags:u32 + rest`). All negotiation
/// state (extended flag, peer caps, peer notify/provide/text/policy verdicts)
/// lives in the ported `ClipboardState` via `handle_server_cut_text_bounded`;
/// this adapter only applies Dive's echo/generation bookkeeping and queues
/// client replies. Returns full client CutText messages to write.
fn process_extended_clipboard_payload(
    payload: &[u8],
    state: &mut ClientState,
    max_bytes: usize,
) -> Result<Vec<Vec<u8>>, RemoteDriverError> {
    if payload.len() < 4 {
        return Err(RemoteDriverError::Protocol(
            "a short Extended Clipboard message".to_owned(),
        ));
    }
    let flags = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let formats = flags & clipboard::FORMAT_MASK;
    let mut replies: Vec<Vec<u8>> = Vec::new();

    // Ported layer records CAPS/PROVIDE negotiation in `state.clipboard` and
    // decodes any bounded `provide` text (single source of truth).
    let framed = frame_cut_text_body(true, payload);
    let text = clipboard::handle_server_cut_text_bounded(
        &mut state.clipboard,
        &framed,
        max_bytes,
    );
    state.supports.extended_clipboard = state.clipboard.extended_supported();
    state.supports.unicode_clipboard =
        state.clipboard.peer_takes_notify() && state.clipboard.peer_offers_text();

    if flags & CLIPBOARD_CAPS != 0 {
        state.server_clipboard_text_limit = if formats & CLIPBOARD_TEXT != 0 && payload.len() >= 8 {
            // Plain text is bit 0, so its size word always comes first.
            u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize
        } else {
            0
        };
        let body = encode_caps_with_limit(max_bytes.min(u32::MAX as usize) as u32);
        replies.push(extended_cut_text_message(&body));
    } else if flags & CLIPBOARD_REQUEST != 0 {
        if formats & CLIPBOARD_TEXT != 0 {
            if let Some(text) = state.outbound_clipboard_text.clone() {
                let body = encode_provide_text_finished(&text);
                replies.push(extended_cut_text_message(&body));
            }
        }
    } else if flags & CLIPBOARD_PEEK != 0 {
        let mut reply_flags = CLIPBOARD_NOTIFY;
        if state.outbound_clipboard_text.is_some() {
            reply_flags |= CLIPBOARD_TEXT;
        }
        let body = frame_extended(reply_flags, &[]);
        replies.push(extended_cut_text_message(&body));
    } else if flags & CLIPBOARD_NOTIFY != 0 {
        if formats & CLIPBOARD_TEXT != 0 {
            state.server_owns_clipboard = true;
            state.clipboard_echo = false;
            state.outbound_clipboard_text = None;
            replies.push(core_msg::extended_clipboard_request(CLIPBOARD_TEXT));
        } else {
            let echo = state.clipboard_echo;
            state.clipboard_echo = false;
            state.server_owns_clipboard = false;
            if !echo {
                state.outbound_clipboard_text = None;
                state.last_clipboard_text = Some(String::new());
                state.clipboard_generation = state.clipboard_generation.saturating_add(1);
            }
        }
    } else if flags & CLIPBOARD_PROVIDE != 0 {
        if formats & CLIPBOARD_TEXT == 0 {
            state.server_owns_clipboard = false;
            state.clipboard_echo = false;
            state.outbound_clipboard_text = None;
            state.last_clipboard_text = Some(String::new());
            state.clipboard_generation = state.clipboard_generation.saturating_add(1);
        } else {
            state.server_owns_clipboard = true;
            state.clipboard_echo = false;
            state.outbound_clipboard_text = None;
            if let Some(text) = text {
                state.last_clipboard_text = Some(text);
                state.clipboard_generation = state.clipboard_generation.saturating_add(1);
            }
        }
    }
    Ok(replies)
}

fn clamp_coord(value: i64, dimension: u16) -> u16 {
    if dimension <= 1 {
        0
    } else {
        value.clamp(0, i64::from(dimension) - 1) as u16
    }
}

fn pointer_message(button_mask: u8, x: u16, y: u16, extended_buttons: bool) -> Vec<u8> {
    if extended_buttons && button_mask > 0x7f {
        let mask = u16::from(button_mask & 0x7f) | (u16::from(button_mask >> 7) << 8);
        encode_extended_pointer_event(x, y, mask)
    } else {
        encode_pointer_event(x, y, u16::from(button_mask)).to_vec()
    }
}

fn key_message(down: bool, keysym: u32, xt_scancode: u32, qemu_extended: bool) -> Vec<u8> {
    if qemu_extended && xt_scancode != 0 {
        encode_qemu_key_event(keysym, xt_scancode, down).to_vec()
    } else {
        encode_key_event(keysym, down).to_vec()
    }
}

fn client_cut_text_latin1_message(state: &clipboard::ClipboardState, text: &str) -> Vec<u8> {
    let body = encode_legacy_text(state, text);
    extended_cut_text_message(&body)
}

/// Reader task body. `decoder` (persistent zlib stream, colour map) is owned
/// exclusively by this task — never stored under the shared state lock — so a
/// stalled rect body can never block state reads, readiness checks or timeouts.
async fn reader_loop<S>(
    reader: &mut BufReader<ReadHalf<S>>,
    shared: &Arc<ClientShared>,
    writer: &Arc<Mutex<WriteHalf<S>>>,
    decoder: &mut DecoderState,
) -> Result<(), RemoteDriverError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    loop {
        let msg_type = match reader.read_u8().await {
            Ok(v) => v,
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => {
                let msg = format!("RFB read failed on {}: {err}", shared.target_id);
                return Err(RemoteDriverError::Transport(redact_shared(shared, &msg)));
            }
        };
        match msg_type {
            SERVER_MSG_FRAMEBUFFER_UPDATE => {
                let count = read_framebuffer_update_header(reader)
                    .await
                    .map_err(|err| map_core_err_shared(err, shared))?;
                let mut has_pixel_change = false;
                let mut update_resized = false;
                let mut update_had_overlapping_copy = false;
                let mut update_dirty_overflow = false;
                let mut update_dirty: Vec<DirtyRegion> = Vec::new();
                let mut decoded_bytes: usize = 0usize;
                let max_decoded = {
                    let st = shared.state.lock().await;
                    let area = usize::from(st.fb.width()) * usize::from(st.fb.height());
                    area.saturating_mul(4).max(64 * 1024 * 1024)
                };
                for _ in 0..count {
                    let (rect, enc) = read_rect_header(reader)
                        .await
                        .map_err(|err| map_core_err_shared(err, shared))?;
                    if enc == ENCODING_LAST_RECT {
                        break;
                    }
                    if is_pseudo(enc) {
                        let pf = shared.state.lock().await.pixel_format;
                        let pseudo = read_pseudo_rect(reader, rect, enc, &pf, decoder)
                            .await
                            .map_err(|err| map_core_err_shared(err, shared))?;
                        let mut st = shared.state.lock().await;
                        match pseudo {
                            PseudoRect::DesktopSize { width, height } => {
                                if st.resize_framebuffer(
                                    width,
                                    height,
                                    shared.max_framebuffer_pixels,
                                )? {
                                    has_pixel_change = true;
                                    update_resized = true;
                                }
                            }
                            PseudoRect::ExtendedDesktopSize {
                                reason,
                                status,
                                width,
                                height,
                                screens,
                            } => {
                                st.supports.extended_desktop_size = true;
                                st.screens = screens
                                    .iter()
                                    .map(|s| RfbScreen {
                                        id: s.id,
                                        x: s.x,
                                        y: s.y,
                                        width: s.width,
                                        height: s.height,
                                        flags: s.flags,
                                    })
                                    .collect();
                                if !(reason == 1 && status != 0) {
                                    if st.resize_framebuffer(
                                        width,
                                        height,
                                        shared.max_framebuffer_pixels,
                                    )? {
                                        has_pixel_change = true;
                                        update_resized = true;
                                    }
                                }
                            }
                            PseudoRect::DesktopName(name) => {
                                st.desktop_name = name;
                            }
                            PseudoRect::LastRect => {}
                            PseudoRect::Cursor(_) | PseudoRect::LedState(_) => {}
                            PseudoRect::FenceCapable => st.supports.fence = true,
                            PseudoRect::ContinuousUpdatesCapable => {
                                st.supports.continuous_updates = true;
                                st.continuous_updates_active = false;
                            }
                            PseudoRect::QemuExtKeyCapable => {
                                st.supports.qemu_extended_key_event = true;
                            }
                            PseudoRect::ExtendedMouseButtonsCapable => {
                                st.supports.extended_mouse_buttons = true;
                            }
                        }
                        continue;
                    }
                    match enc {
                        ENCODING_RAW | ENCODING_ZLIB | ENCODING_COPY_RECT => {
                            // Snapshot geometry under a short lock, then release
                            // it BEFORE awaiting the rect body.
                            let (fb_w, fb_h) = {
                                let st = shared.state.lock().await;
                                (st.fb.width(), st.fb.height())
                            };
                            if u32::from(rect.x) + u32::from(rect.width) > u32::from(fb_w)
                                || u32::from(rect.y) + u32::from(rect.height)
                                    > u32::from(fb_h)
                            {
                                let msg = format!(
                                    "a {}x{} rect at {},{} is outside the {fb_w}x{fb_h} framebuffer",
                                    rect.width, rect.height, rect.x, rect.y
                                );
                                return Err(RemoteDriverError::Protocol(redact_shared(shared, &msg)));
                            }
                            let decoded: DecodedRect = decode_rect(decoder, reader, rect, enc)
                                .await
                                .map_err(|err| map_core_err_shared(err, shared))?;
                            if let &RectPayload::CopyRect { src_x, src_y } = &decoded.payload {
                                if u32::from(src_x) + u32::from(rect.width) > u32::from(fb_w)
                                    || u32::from(src_y) + u32::from(rect.height)
                                        > u32::from(fb_h)
                                {
                                    let msg = format!(
                                        "a {}x{} CopyRect source at {src_x},{src_y} is outside the {fb_w}x{fb_h} framebuffer",
                                        rect.width, rect.height
                                    );
                                    return Err(RemoteDriverError::Protocol(
                                        redact_shared(shared, &msg),
                                    ));
                                }
                                if copy_rect_overlaps(
                                    rect.x,
                                    rect.y,
                                    rect.width,
                                    rect.height,
                                    src_x,
                                    src_y,
                                ) {
                                    update_had_overlapping_copy = true;
                                }
                            }
                            if let RectPayload::Rgba(px) = &decoded.payload {
                                decoded_bytes = decoded_bytes.saturating_add(px.len());
                                if decoded_bytes > max_decoded {
                                    return Err(RemoteDriverError::Protocol(redact_shared(
                                        shared,
                                        "FramebufferUpdate decoded payload exceeds bound",
                                    )));
                                }
                            }
                            let mut st = shared.state.lock().await;
                            if st.fb.width() != fb_w || st.fb.height() != fb_h {
                                return Err(RemoteDriverError::Protocol(redact_shared(
                                    shared,
                                    "framebuffer geometry changed mid-rect",
                                )));
                            }
                            st.fb.apply(&decoded);
                            st.cached_rgba = None;
                            match &decoded.payload {
                                RectPayload::Rgba(_) => {
                                    st.mark_covered_rect(
                                        rect.x,
                                        rect.y,
                                        rect.width,
                                        rect.height,
                                    );
                                }
                                RectPayload::CopyRect { src_x, src_y } => {
                                    st.mark_covered_copy(
                                        rect.x,
                                        rect.y,
                                        rect.width,
                                        rect.height,
                                        *src_x,
                                        *src_y,
                                    );
                                }
                            }
                            if rect.width > 0 && rect.height > 0 {
                                has_pixel_change = true;
                                if update_dirty.len() < MAX_RAW_DIRTY_RECTS {
                                    update_dirty.push(DirtyRegion {
                                        x: rect.x,
                                        y: rect.y,
                                        width: rect.width,
                                        height: rect.height,
                                    });
                                } else {
                                    update_dirty_overflow = true;
                                }
                            }
                        }
                        other => {
                            let msg = format!(
                                "the server sent a rect in encoding {other}, which this client didn't ask for and can't decode"
                            );
                            return Err(RemoteDriverError::Protocol(redact_shared(shared, &msg)));
                        }
                    }
                }
                {
                    let mut st = shared.state.lock().await;
                    if has_pixel_change {
                        let prev_seq = st.frame_seq;
                        st.frame_seq = st.frame_seq.saturating_add(1);
                        st.last_update_prev_seq = prev_seq;
                        st.last_update_has_overlapping_copy = update_had_overlapping_copy;
                        let force_full = update_resized
                            || update_had_overlapping_copy
                            || update_dirty_overflow
                            || prev_seq == 0;
                        if force_full {
                            st.last_update_requires_full_frame = true;
                            st.last_update_dirty_rects = Arc::from(Vec::new());
                        } else {
                            let (merged, area_full) =
                                merge_dirty_regions(&update_dirty, st.fb.width(), st.fb.height());
                            st.last_update_requires_full_frame = area_full || merged.is_empty();
                            st.last_update_dirty_rects = Arc::from(merged);
                        }
                    }
                    st.update_serial = st.update_serial.saturating_add(1);
                }
                shared.notify.notify_waiters();
            }
            SERVER_MSG_SET_COLOR_MAP_ENTRIES => {
                let (first, entries) = read_set_colour_map_entries(reader)
                    .await
                    .map_err(|err| map_core_err_shared(err, shared))?;
                decoder.set_colour_map(first, &entries);
            }
            SERVER_MSG_BELL => {
                let mut st = shared.state.lock().await;
                st.bell_count = st.bell_count.saturating_add(1);
                drop(st);
                shared.notify.notify_waiters();
            }
            SERVER_MSG_CUT_TEXT => {
                let payload = read_server_cut_text(reader)
                    .await
                    .map_err(|err| map_core_err_shared(err, shared))?;
                let mut replies: Vec<Vec<u8>> = Vec::new();
                {
                    let mut st = shared.state.lock().await;
                    match payload {
                        CutTextPayload::Legacy(data) => {
                            let framed = frame_cut_text_body(false, &data);
                            if let Some(text) = clipboard::handle_server_cut_text_bounded(
                                &mut st.clipboard,
                                &framed,
                                shared.max_clipboard_bytes,
                            ) {
                                st.last_clipboard_text = Some(text);
                                st.clipboard_generation =
                                    st.clipboard_generation.saturating_add(1);
                                st.server_owns_clipboard = true;
                                st.clipboard_echo = false;
                            }
                        }
                        CutTextPayload::Extended(data) => {
                            replies = process_extended_clipboard_payload(
                                &data,
                                &mut st,
                                shared.max_clipboard_bytes,
                            )?;
                        }
                    }
                }
                for reply in &replies {
                    write_client_bytes(writer, reply).await?;
                }
                shared.notify.notify_waiters();
            }
            SERVER_MSG_END_OF_CONTINUOUS_UPDATES => {
                let mut st = shared.state.lock().await;
                st.supports.continuous_updates = true;
                st.continuous_updates_active = false;
                drop(st);
                shared.notify.notify_waiters();
            }
            SERVER_MSG_FENCE => {
                let (flags, payload) = read_server_fence(reader)
                    .await
                    .map_err(|err| map_core_err_shared(err, shared))?;
                {
                    let mut st = shared.state.lock().await;
                    st.supports.fence = true;
                }
                if flags & FENCE_REQUEST != 0 {
                    let answer = flags & fence_flags::KNOWN_RESPONSE_MASK;
                    let msg = client_fence(answer, &payload);
                    write_client_bytes(writer, &msg).await?;
                }
                shared.notify.notify_waiters();
            }
            SERVER_MSG_QEMU => {
                let subtype = read_exact_array::<_, 1>(reader).await?[0];
                if subtype != 1 {
                    let msg = format!("the server sent QEMU message subtype {subtype}");
                    return Err(RemoteDriverError::Protocol(redact_shared(shared, &msg)));
                }
                let op_bytes = read_exact_array::<_, 2>(reader).await?;
                let op = u16::from_be_bytes(op_bytes);
                match op {
                    0 | 1 => {}
                    2 => {
                        let len_bytes = read_exact_array::<_, 4>(reader).await?;
                        let length = u32::from_be_bytes(len_bytes) as usize;
                        if length > 16 * 1024 * 1024 {
                            let msg = format!("a {length}-byte audio message");
                            return Err(RemoteDriverError::Protocol(redact_shared(shared, &msg)));
                        }
                        skip_bytes(reader, length).await?;
                    }
                    other => {
                        let msg = format!("unknown QEMU audio operation {other}");
                        return Err(RemoteDriverError::Protocol(redact_shared(shared, &msg)));
                    }
                }
            }
            other => {
                let msg = format!(
                    "the server sent message type {other}, which this client doesn't know (it never asked for it)"
                );
                return Err(RemoteDriverError::Protocol(redact_shared(shared, &msg)));
            }
        }
    }
}

/// Async RFB client over any `AsyncRead + AsyncWrite + Unpin + Send` stream.
pub struct RfbClient<S> {
    shared: Arc<ClientShared>,
    writer: Arc<Mutex<WriteHalf<S>>>,
    reader_task: StdMutex<Option<JoinHandle<()>>>,
}

impl<S> RfbClient<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    /// Performs the RFB handshake via `vnc_core`, sends SetPixelFormat +
    /// SetEncodings, and starts the background reader task.
    pub async fn connect(stream: S, options: RfbClientOptions) -> Result<Self, RemoteDriverError> {
        let mut stream = stream;
        let target_id = options.target_id.clone();
        let password_redaction: Option<Zeroizing<String>> = options
            .password
            .as_ref()
            .map(|s| Zeroizing::new(s.expose().to_owned()));
        let pp = password_redaction.as_deref().map(|s| s.as_str());
        let pw = options.password.as_ref().map(|s| s.expose());

        // Version handshake (vnc_core::proto::version).
        let negotiated = negotiate(&mut stream)
            .await
            .map_err(|err| match err {
                VncError::ConnectionClosed => RemoteDriverError::Transport(redact_with(
                    pp,
                    format!("RFB banner read failed for {target_id}: connection closed"),
                )),
                VncError::Io(io) => RemoteDriverError::Transport(redact_with(
                    pp,
                    format!("RFB banner read failed for {target_id}: {io}"),
                )),
                VncError::UnsupportedVersion(msg) => RemoteDriverError::Protocol(redact_with(
                    pp,
                    format!("server sent {msg} instead of an RFB version; is this a VNC server port? ({target_id})"),
                )),
                other => map_core_err(other, &target_id, pp),
            })?;
        let version = negotiated.version;

        // Security negotiation.
        let chosen_security: u8;
        if version == ProtocolVersion::V3_3 {
            let type_bytes = read_exact_array::<_, 4>(&mut stream)
                .await
                .map_err(|err| RemoteDriverError::Transport(redact_with(pp, format!("{err} ({target_id})"))))?;
            let security_type_num = u32::from_be_bytes(type_bytes);
            if security_type_num == 0 {
                let reason = read_reason_string(&mut stream, 65536)
                    .await
                    .unwrap_or_default();
                let suffix = if reason.is_empty() {
                    String::new()
                } else {
                    format!(": {reason}")
                };
                return Err(RemoteDriverError::AuthFailed {
                    target_id,
                    message: redact_with(pp, format!("server refused connection{suffix}")),
                });
            }
            if security_type_num != u32::from(SECURITY_NONE)
                && security_type_num != u32::from(SECURITY_VNC_AUTH)
            {
                return Err(RemoteDriverError::AuthRequired {
                    target_id: target_id.clone(),
                    message: format!(
                        "server requires security type {security_type_num}, which this client does not support"
                    ),
                });
            }
            chosen_security = security_type_num as u8;
        } else {
            let count_arr = read_exact_array::<_, 1>(&mut stream)
                .await
                .map_err(|err| RemoteDriverError::Transport(redact_with(pp, format!("{err} ({target_id})"))))?;
            let count = usize::from(count_arr[0]);
            if count == 0 {
                let reason = read_reason_string(&mut stream, 65536)
                    .await
                    .unwrap_or_default();
                let suffix = if reason.is_empty() {
                    String::new()
                } else {
                    format!(": {reason}")
                };
                return Err(RemoteDriverError::AuthFailed {
                    target_id,
                    message: redact_with(pp, format!("server refused connection{suffix}")),
                });
            }
            let mut offered = vec![0u8; count];
            stream.read_exact(&mut offered).await.map_err(|err| {
                RemoteDriverError::Transport(redact_with(
                    pp,
                    format!("RFB security offers read failed for {target_id}: {err}"),
                ))
            })?;
            let has_none = offered.contains(&SECURITY_NONE);
            let has_vnc = offered.contains(&SECURITY_VNC_AUTH);
            if pw.is_some() {
                if has_vnc {
                    chosen_security = SECURITY_VNC_AUTH;
                } else if has_none {
                    chosen_security = SECURITY_NONE;
                } else {
                    return Err(RemoteDriverError::AuthRequired {
                        target_id: target_id.clone(),
                        message: format!(
                            "server offers security types {offered:?}, none of which this client supports"
                        ),
                    });
                }
            } else if has_none {
                chosen_security = SECURITY_NONE;
            } else if has_vnc {
                return Err(RemoteDriverError::AuthRequired {
                    target_id: target_id.clone(),
                    message: format!(
                        "VNC authentication required for {target_id} (in-memory password not supplied)"
                    ),
                });
            } else {
                return Err(RemoteDriverError::AuthRequired {
                    target_id: target_id.clone(),
                    message: format!(
                        "server offers security types {offered:?}; supported types are None(1) and VncAuth(2)"
                    ),
                });
            }
            stream.write_all(&[chosen_security]).await.map_err(|err| {
                RemoteDriverError::Transport(redact_with(
                    pp,
                    format!("RFB security selection failed for {target_id}: {err}"),
                ))
            })?;
            stream.flush().await.map_err(|err| {
                RemoteDriverError::Transport(redact_with(
                    pp,
                    format!("RFB security selection flush failed for {target_id}: {err}"),
                ))
            })?;
        }

        match chosen_security {
            SECURITY_NONE => {
                if version == ProtocolVersion::V3_8 {
                    let result_bytes = read_exact_array::<_, 4>(&mut stream).await.map_err(|err| {
                        RemoteDriverError::Transport(redact_with(pp, format!("{err} ({target_id})")))
                    })?;
                    let status = u32::from_be_bytes(result_bytes);
                    if status != 0 {
                        let reason = read_reason_string(&mut stream, 65536)
                            .await
                            .unwrap_or_default();
                        let suffix = if reason.is_empty() {
                            String::new()
                        } else {
                            format!(": {reason}")
                        };
                        return Err(RemoteDriverError::AuthFailed {
                            target_id,
                            message: redact_with(pp, format!("authentication failed{suffix}")),
                        });
                    }
                }
            }
            SECURITY_VNC_AUTH => {
                let Some(password) = pw else {
                    return Err(RemoteDriverError::AuthRequired {
                        target_id: target_id.clone(),
                        message: format!("VNC authentication required for {target_id}"),
                    });
                };
                vnc_auth_exchange(&mut stream, password)
                    .await
                    .map_err(|err| map_core_err(err, &target_id, pp))?;
                let result_bytes = match read_exact_array::<_, 4>(&mut stream).await {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        return Err(RemoteDriverError::AuthFailed {
                            target_id,
                            message: redact_with(
                                pp,
                                "authentication failed (VNC authentication); connection closed; check the credentials"
                                    .to_owned(),
                            ),
                        });
                    }
                };
                let status = u32::from_be_bytes(result_bytes);
                if status != 0 {
                    let mut reason = String::new();
                    if version == ProtocolVersion::V3_8 {
                        if let Ok(r) = read_reason_string(&mut stream, 65536).await {
                            reason = r;
                        }
                    }
                    let too_many = if status == 2 {
                        " (too many attempts)"
                    } else {
                        ""
                    };
                    let raw = if reason.is_empty() {
                        format!("authentication failed{too_many} (VNC authentication); check the credentials")
                    } else {
                        format!("authentication failed{too_many}: {reason} (VNC authentication); check the credentials")
                    };
                    return Err(RemoteDriverError::AuthFailed {
                        target_id,
                        message: redact_with(pp, raw),
                    });
                }
            }
            other => {
                return Err(RemoteDriverError::Protocol(redact_with(
                    pp,
                    format!("unexpected security type {other} ({target_id})"),
                )));
            }
        }

        // ClientInit + ServerInit (vnc_core::proto::handshake).
        write_client_init(&mut stream, options.shared)
            .await
            .map_err(|err| map_core_err(err, &target_id, pp))?;
        let init = read_server_init_with_limit(&mut stream, options.max_framebuffer_pixels)
            .await
            .map_err(|err| {
                map_core_err(err, &target_id, pp)
            })?;
        let width = init.width;
        let height = init.height;
        let server_pixel_format = init.pixel_format;
        let desktop_name = init.name;

        let pixel_format = if options.request_canonical_pixel_format {
            let pf = PixelFormat::RGBA8888;
            let msg = set_pixel_format(&pf);
            stream.write_all(&msg).await.map_err(|err| {
                RemoteDriverError::Transport(redact_with(
                    pp,
                    format!("RFB SetPixelFormat failed for {target_id}: {err}"),
                ))
            })?;
            pf
        } else {
            server_pixel_format
        };
        let enc_msg = set_encodings(&CLIENT_ENCODINGS);
        stream.write_all(&enc_msg).await.map_err(|err| {
            RemoteDriverError::Transport(redact_with(
                pp,
                format!("RFB SetEncodings failed for {target_id}: {err}"),
            ))
        })?;
        stream.flush().await.map_err(|err| {
            RemoteDriverError::Transport(redact_with(
                pp,
                format!("RFB setup flush failed for {target_id}: {err}"),
            ))
        })?;

        if options.max_framebuffer_pixels == 0 {
            return Err(RemoteDriverError::InvalidArguments(
                "max_framebuffer_pixels must be > 0".to_owned(),
            ));
        }
        let state = ClientState::new(
            width,
            height,
            pixel_format,
            server_pixel_format,
            desktop_name,
        );
        let shared = Arc::new(ClientShared {
            target_id,
            max_clipboard_bytes: options.max_clipboard_bytes,
            max_framebuffer_pixels: options.max_framebuffer_pixels,
            timing: options.timing,
            password_redaction: StdMutex::new(password_redaction),
            on_disconnect: options.on_disconnect.clone(),
            hook_fired: AtomicBool::new(false),
            state: Mutex::new(state),
            disconnected: AtomicBool::new(false),
            notify: Notify::new(),
        });
        let (read_half, write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        let writer = Arc::new(Mutex::new(write_half));
        let mut decoder = DecoderState::new(pixel_format);

        let shared_for_task = Arc::clone(&shared);
        let writer_for_task = Arc::clone(&writer);
        let reader_task = tokio::spawn(async move {
            let outcome =
                reader_loop(&mut reader, &shared_for_task, &writer_for_task, &mut decoder).await;
            let close_reason = match outcome {
                Ok(()) => "RFB connection closed by remote peer".to_owned(),
                Err(err) => redact_shared(&shared_for_task, &format!("{err}")),
            };
            shared_for_task
                .disconnected
                .store(true, Ordering::SeqCst);
            {
                let mut st = shared_for_task.state.lock().await;
                st.pixel_ready = false;
                if st.close_reason.is_none() {
                    st.close_reason = Some(close_reason);
                }
            }
            // R1: the full password copy ends with this connection generation
            // (zeroized by `Zeroizing::drop`) before any waiter/hook is told.
            shared_for_task.clear_password_copy();
            fire_on_disconnect(&shared_for_task);
            shared_for_task.notify.notify_waiters();
        });

        Ok(Self {
            shared,
            writer,
            reader_task: StdMutex::new(Some(reader_task)),
        })
    }

    #[must_use]
    pub fn target_id(&self) -> &str {
        &self.shared.target_id
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        !self.shared.disconnected.load(Ordering::SeqCst)
    }

    /// True only after a real pixel rect has arrived for the current geometry
    /// (a resize clears readiness until new-size pixels land).
    pub async fn is_ready(&self) -> bool {
        self.ready_geometry_rev().await.is_some()
    }

    /// Atomically returns the current framebuffer `geometry_rev` if the session
    /// is connected and ready (`pixel_ready && frame_seq > 0`), or `None`
    /// otherwise. Used by session-level batches (including QGA mixed batches)
    /// to preserve the batch-entry geometry across sub-batches.
    pub async fn ready_geometry_rev(&self) -> Option<u64> {
        if !self.is_connected() {
            return None;
        }
        let st = self.shared.state.lock().await;
        if st.pixel_ready && st.frame_seq > 0 {
            Some(st.geometry_rev)
        } else {
            None
        }
    }

    async fn close_reason(&self) -> Option<String> {
        self.shared.state.lock().await.close_reason.clone()
    }

    /// Returns true while this client still caches the full in-memory password
    /// copy used to scrub live diagnostics. It is cleared (zeroized) as soon
    /// as the reader task exits, `close()` runs or the disconnect hook fires.
    #[must_use]
    pub fn has_cached_password_copy(&self) -> bool {
        lock_password_copy(&self.shared.password_redaction).is_some()
    }

    /// Fires the disconnect hook (idempotent), scrubs the cached password
    /// copy, aborts the reader task, shuts down the writer, and marks
    /// disconnected.
    pub async fn close(&self) {
        self.shared.disconnected.store(true, Ordering::SeqCst);
        fire_on_disconnect(&self.shared);
        let task = {
            let mut guard = match self.reader_task.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.take()
        };
        if let Some(task) = task {
            task.abort();
        }
        let writer = Arc::clone(&self.writer);
        let _ = tokio::time::timeout(Duration::from_millis(50), async move {
            let mut guard = writer.lock().await;
            let _ = guard.shutdown().await;
        })
        .await;
    }

    /// Returns the current monotonic frame sequence without copying framebuffer pixels.
    pub async fn frame_seq(&self) -> u64 {
        self.shared.state.lock().await.frame_seq
    }

    /// Returns lightweight framebuffer dimensions and sequence counters without copying pixels.
    pub async fn framebuffer_meta(&self) -> FramebufferMeta {
        self.shared.state.lock().await.meta()
    }

    /// Borrows the live framebuffer RGBA bytes directly under the state lock without copying.
    pub async fn with_framebuffer<R>(&self, f: impl FnOnce(&[u8], FramebufferMeta) -> R) -> R {
        let st = self.shared.state.lock().await;
        f(st.fb.as_rgba(), st.meta())
    }

    /// Returns a zero-copy shared framebuffer snapshot (`Arc<[u8]>`) plus dirty-rect
    /// metadata from the most recent RFB update. Repeated reads while unchanged reuse the
    /// same `Arc<[u8]>` in O(1) without cloning the full pixel buffer.
    pub async fn shared_framebuffer(&self) -> SharedFramebuffer {
        self.shared.state.lock().await.shared_snapshot()
    }

    pub async fn framebuffer(&self) -> Framebuffer {
        self.shared.state.lock().await.snapshot()
    }

    pub async fn supports(&self) -> RfbSupports {
        self.shared.state.lock().await.supports
    }

    pub async fn desktop_name(&self) -> String {
        self.shared.state.lock().await.desktop_name.clone()
    }

    pub async fn pixel_format(&self) -> PixelFormat {
        self.shared.state.lock().await.pixel_format
    }

    pub async fn server_pixel_format(&self) -> PixelFormat {
        self.shared.state.lock().await.server_pixel_format
    }

    pub async fn last_clipboard_text(&self) -> Option<String> {
        self.shared.state.lock().await.last_clipboard_text.clone()
    }

    pub async fn clipboard_generation(&self) -> u64 {
        self.shared.state.lock().await.clipboard_generation
    }

    /// Sends a FramebufferUpdateRequest for the full framebuffer.
    pub async fn request_update(&self, incremental: bool) -> Result<(), RemoteDriverError> {
        if !self.is_connected() {
            return Err(RemoteDriverError::NotDispatched {
                reason: format!("RFB connection closed on {}", self.shared.target_id),
            });
        }
        let (width, height) = {
            let mut st = self.shared.state.lock().await;
            if !incremental {
                st.begin_initial_request();
            }
            (st.fb.width(), st.fb.height())
        };
        let msg = framebuffer_update_request(incremental, Rect::new(0, 0, width, height));
        write_client_bytes(&self.writer, &msg).await
    }

    /// Requests a non-incremental update and waits until real server pixel
    /// rects have covered every pixel of the current framebuffer geometry.
    ///
    /// Completion is coverage-based only: pseudo-rect-only updates are
    /// re-requested, and a partial frame (e.g. a single 1x1 rect on a 4x4
    /// screen) never becomes Ready no matter how long the peer stays quiet.
    pub async fn wait_for_initial_frame(
        &self,
        timeout: Duration,
    ) -> Result<Framebuffer, RemoteDriverError> {
        {
            let st = self.shared.state.lock().await;
            if st.initial_complete {
                return Ok(st.snapshot());
            }
        }
        let deadline = tokio::time::Instant::now() + timeout;
        self.request_update(false).await?;
        let mut last_requested_serial = 0u64;
        let mut non_pixel_retries = 0usize;

        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let (initial_complete, saw_pixel, update_serial) = {
                let st = self.shared.state.lock().await;
                (
                    st.initial_complete,
                    st.initial_saw_pixel_rect,
                    st.update_serial,
                )
            };

            if initial_complete {
                let fb = self.shared.state.lock().await.snapshot();
                self.shared.notify.notify_waiters();
                return Ok(fb);
            }
            if !self.is_connected() {
                let reason = self
                    .close_reason()
                    .await
                    .unwrap_or_else(|| "RFB connection closed".to_owned());
                let msg = format!(
                    "RFB initial frame failed for {}: {reason}",
                    self.shared.target_id
                );
                return Err(RemoteDriverError::Transport(redact_shared(
                    &self.shared,
                    &msg,
                )));
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(RemoteDriverError::Timeout {
                    operation: format!("rfb_initial_frame:{}", self.shared.target_id),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            if update_serial != last_requested_serial && !saw_pixel && non_pixel_retries < 6 {
                last_requested_serial = update_serial;
                non_pixel_retries += 1;
                let _ = self.request_update(false).await;
                continue;
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    /// Waits until a newer framebuffer update (`frame_seq > last_seq`) arrives or
    /// `timeout` elapses, invoking `f` with a borrowed [`FramebufferDeltaView`]
    /// directly under the state lock so callers can extract only small dirty-rect
    /// pixels without allocating or cloning the full framebuffer.
    pub async fn wait_for_frame_after_with<F, R>(
        &self,
        last_seq: u64,
        timeout: Duration,
        f: F,
    ) -> Option<R>
    where
        F: FnOnce(FramebufferDeltaView<'_>) -> R,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut f = Some(f);
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let st = self.shared.state.lock().await;
                if st.frame_seq > last_seq && st.fb.width() > 0 && st.fb.height() > 0 {
                    let view = FramebufferDeltaView {
                        width: st.fb.width(),
                        height: st.fb.height(),
                        rgba: st.fb.as_rgba(),
                        geometry_rev: st.geometry_rev,
                        frame_seq: st.frame_seq,
                        prev_frame_seq: st.last_update_prev_seq,
                        pixel_ready: st.pixel_ready,
                        requires_full_frame: st.last_update_requires_full_frame,
                        has_overlapping_copy_rect: st.last_update_has_overlapping_copy,
                        dirty_rects: &st.last_update_dirty_rects,
                    };
                    let cb = f.take()?;
                    return Some(cb(view));
                }
            }
            if !self.is_connected() {
                return None;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    /// Waits until a newer framebuffer update (`frame_seq > last_seq`) arrives or `timeout` elapses,
    /// returning a zero-copy [`SharedFramebuffer`] with dirty-rect delta metadata.
    pub async fn wait_for_shared_frame_after(
        &self,
        last_seq: u64,
        timeout: Duration,
    ) -> Option<SharedFramebuffer> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut st = self.shared.state.lock().await;
                if st.frame_seq > last_seq && st.fb.width() > 0 && st.fb.height() > 0 {
                    return Some(st.shared_snapshot());
                }
            }
            if !self.is_connected() {
                return None;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    /// Waits until a newer framebuffer update (`frame_seq > last_seq`) arrives or `timeout` elapses.
    ///
    /// Returns `None` if disconnected or if no newer frame arrived within `timeout`.
    pub async fn wait_for_frame_after(
        &self,
        last_seq: u64,
        timeout: Duration,
    ) -> Option<Framebuffer> {
        let shared = self.wait_for_shared_frame_after(last_seq, timeout).await?;
        Some(Framebuffer {
            width: shared.width,
            height: shared.height,
            rgba: shared.rgba.to_vec(),
            geometry_rev: shared.geometry_rev,
            frame_seq: shared.frame_seq,
        })
    }

    /// Waits until `clipboard_generation` advances past `since_generation`.
    pub async fn wait_for_clipboard_change(
        &self,
        since_generation: u64,
        timeout: Duration,
    ) -> Result<Option<String>, RemoteDriverError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let st = self.shared.state.lock().await;
                if st.clipboard_generation > since_generation {
                    return Ok(st.last_clipboard_text.clone());
                }
            }
            if !self.is_connected() {
                return Err(RemoteDriverError::Transport(format!(
                    "RFB connection closed while waiting for clipboard on {}",
                    self.shared.target_id
                )));
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(RemoteDriverError::Timeout {
                    operation: format!("rfb_clipboard:{}", self.shared.target_id),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    /// Sends a PointerEvent at `(x, y)` with `button_mask`, clamped to the
    /// current framebuffer bounds.
    pub async fn send_pointer_event(
        &self,
        button_mask: u8,
        x: u16,
        y: u16,
    ) -> Result<(), RemoteDriverError> {
        if !self.is_connected() {
            return Err(RemoteDriverError::NotDispatched {
                reason: format!("RFB connection closed on {}", self.shared.target_id),
            });
        }
        let (fb_w, fb_h, extended) = {
            let st = self.shared.state.lock().await;
            (
                st.fb.width(),
                st.fb.height(),
                st.supports.extended_mouse_buttons,
            )
        };
        let cx = x.min(fb_w.saturating_sub(1));
        let cy = y.min(fb_h.saturating_sub(1));
        {
            let mut st = self.shared.state.lock().await;
            st.held_button_mask = button_mask;
            st.last_pointer_x = cx;
            st.last_pointer_y = cy;
        }
        let msg = pointer_message(button_mask, cx, cy, extended);
        write_client_bytes(&self.writer, &msg).await
    }

    async fn send_pointer_raw(
        &self,
        button_mask: u8,
        x: i64,
        y: i64,
    ) -> Result<(), RemoteDriverError> {
        let (fb_w, fb_h, extended) = {
            let st = self.shared.state.lock().await;
            (
                st.fb.width(),
                st.fb.height(),
                st.supports.extended_mouse_buttons,
            )
        };
        let cx = clamp_coord(x, fb_w);
        let cy = clamp_coord(y, fb_h);
        {
            let mut st = self.shared.state.lock().await;
            st.held_button_mask = button_mask;
            st.last_pointer_x = cx;
            st.last_pointer_y = cy;
        }
        let msg = pointer_message(button_mask, cx, cy, extended);
        write_client_bytes(&self.writer, &msg).await
    }

    /// Sends a key event. Uses `QemuExtendedKeyEvent` when negotiated and
    /// `xt_scancode != 0`; otherwise falls back to standard `KeyEvent`.
    pub async fn send_key_event(
        &self,
        down: bool,
        keysym: u32,
        xt_scancode: u32,
    ) -> Result<(), RemoteDriverError> {
        if !self.is_connected() {
            return Err(RemoteDriverError::NotDispatched {
                reason: format!("RFB connection closed on {}", self.shared.target_id),
            });
        }
        self.send_key_event_inner(down, keysym, xt_scancode).await
    }

    async fn send_key_event_inner(
        &self,
        down: bool,
        keysym: u32,
        xt_scancode: u32,
    ) -> Result<(), RemoteDriverError> {
        let msg = {
            let mut st = self.shared.state.lock().await;
            let qemu = st.supports.qemu_extended_key_event;
            let key = (keysym, xt_scancode);
            if down {
                st.held_keys.insert(
                    key,
                    HeldKey {
                        keysym,
                        xt_scancode,
                    },
                );
            }
            key_message(down, keysym, xt_scancode, qemu)
        };
        write_client_bytes(&self.writer, &msg).await?;
        if !down {
            let mut st = self.shared.state.lock().await;
            st.held_keys.remove(&(keysym, xt_scancode));
        }
        Ok(())
    }

    /// Releases all currently held pointer buttons and keys (UP events).
    pub async fn release_all_inputs(&self) -> Result<(), RemoteDriverError> {
        if !self.is_connected() {
            return Ok(());
        }
        let (held_mask, last_x, last_y, extended, held_keys) = {
            let st = self.shared.state.lock().await;
            (
                st.held_button_mask,
                st.last_pointer_x,
                st.last_pointer_y,
                st.supports.extended_mouse_buttons,
                st.held_keys
                    .values()
                    .map(|k| (k.keysym, k.xt_scancode))
                    .collect::<Vec<_>>(),
            )
        };
        if held_mask != 0 {
            let msg = pointer_message(0, last_x, last_y, extended);
            write_client_bytes(&self.writer, &msg).await?;
            let mut st = self.shared.state.lock().await;
            st.held_button_mask = 0;
        }
        for (keysym, scancode) in held_keys {
            self.send_key_event_inner(false, keysym, scancode).await?;
        }
        Ok(())
    }

    /// Updates the client-side clipboard and sends the outbound Extended
    /// Clipboard message. Negotiation state comes exclusively from
    /// `vnc_core::clipboard::ClipboardState`: legacy libvncserver peers that
    /// lack notify/provide/text get a legacy Latin-1 copy first
    /// (`wants_legacy_copy`), peers that accept unsolicited provide within
    /// their announced limit get a direct `PROVIDE | TEXT`, otherwise a
    /// `NOTIFY | TEXT` prompt is sent when the peer takes notify. Falls back to
    /// Latin-1 cut text for ASCII-only text when ExtendedClipboard was not
    /// negotiated.
    pub async fn send_extended_clipboard_text(&self, text: &str) -> Result<(), RemoteDriverError> {
        let max_bytes = self.shared.max_clipboard_bytes;
        if text.len() > max_bytes {
            return Err(RemoteDriverError::InvalidArguments(format!(
                "Clipboard payload ({} bytes) exceeds {} byte ExtendedClipboard cap.",
                text.len(),
                max_bytes
            )));
        }
        let (extended, unicode_clipboard) = {
            let st = self.shared.state.lock().await;
            (
                st.clipboard.extended_supported(),
                st.clipboard.peer_takes_notify() && st.clipboard.peer_offers_text(),
            )
        };
        if !extended && !is_ascii_only_text(text) {
            return Err(RemoteDriverError::UnicodeInputUnsupported {
                target_id: self.shared.target_id.clone(),
                reason: "RFB server lacks ExtendedClipboard for non-ASCII text".to_owned(),
                capabilities: UnicodeCapabilityDetail {
                    rfb_extended_clipboard_negotiated: false,
                    unicode_clipboard,
                    ..UnicodeCapabilityDetail::default()
                },
            });
        }
        {
            let mut st = self.shared.state.lock().await;
            let was_server_owned = st.server_owns_clipboard;
            if was_server_owned {
                st.clipboard_echo = true;
            }
            st.server_owns_clipboard = false;
            if extended {
                st.outbound_clipboard_text = Some(text.to_owned());
            }
            st.last_clipboard_text = Some(text.to_owned());
            st.clipboard_generation = st.clipboard_generation.saturating_add(1);
        }
        if !extended {
            let msg = {
                let st = self.shared.state.lock().await;
                client_cut_text_latin1_message(&st.clipboard, text)
            };
            write_client_bytes(&self.writer, &msg).await?;
            self.shared.notify.notify_waiters();
            return Ok(());
        }

        let (wants_legacy, peer_takes_notify, peer_takes_provide, peer_offers_text, text_limit) = {
            let st = self.shared.state.lock().await;
            (
                st.clipboard.wants_legacy_copy(),
                st.clipboard.peer_takes_notify(),
                st.clipboard.peer_takes_provide(),
                st.clipboard.peer_offers_text(),
                st.server_clipboard_text_limit,
            )
        };
        let mut messages: Vec<Vec<u8>> = Vec::new();
        if wants_legacy {
            let st = self.shared.state.lock().await;
            let body = encode_legacy_text(&st.clipboard, text);
            messages.push(extended_cut_text_message(&body));
        }
        let direct_provide = peer_takes_provide
            && peer_offers_text
            && text_limit > 0
            && text.len().saturating_add(1) <= text_limit;
        if direct_provide {
            messages.push(extended_cut_text_message(&encode_provide_text_finished(
                text,
            )));
        } else if peer_takes_notify {
            let body = {
                let st = self.shared.state.lock().await;
                encode_notify(&st.clipboard, clipboard::FORMAT_TEXT)
            };
            messages.push(extended_cut_text_message(&body));
        } else {
            messages.push(extended_cut_text_message(&encode_provide_text_finished(
                text,
            )));
        }
        for msg in &messages {
            write_client_bytes(&self.writer, msg).await?;
        }
        self.shared.notify.notify_waiters();
        Ok(())
    }

    /// Sends a plain Latin-1 `ClientCutText` message (non-Latin-1 chars become `?`).
    pub async fn send_latin1_clipboard_text(&self, text: &str) -> Result<(), RemoteDriverError> {
        let msg = {
            let mut st = self.shared.state.lock().await;
            st.last_clipboard_text = Some(text.to_owned());
            st.clipboard_generation = st.clipboard_generation.saturating_add(1);
            client_cut_text_latin1_message(&st.clipboard, text)
        };
        write_client_bytes(&self.writer, &msg).await?;
        self.shared.notify.notify_waiters();
        Ok(())
    }

    /// Pre-step gate for an action batch: the connection must be live, and the
    /// framebuffer geometry / readiness observed at batch start must still hold
    /// (a mid-batch DesktopSize / ExtendedDesktopSize resize immediately stops
    /// every remaining action). If nothing was sent yet the error is
    /// `NotDispatched`; once any step or byte went out it is `UnknownDelivery`
    /// with `replay_suppressed: true` so partial progress is never reported as
    /// unsent and never replayed.
    async fn check_batch_window(
        &self,
        start_geometry_rev: u64,
        start_ready: bool,
        completed_steps: usize,
        bytes_sent: bool,
        abort_rx: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> Result<(), RemoteDriverError> {
        if abort_rx.is_some_and(|rx| *rx.borrow()) {
            let reason = format!(
                "control_revoked: RFB action aborted on {}",
                self.shared.target_id
            );
            if bytes_sent || completed_steps > 0 {
                return Err(RemoteDriverError::UnknownDelivery {
                    reason,
                    completed_steps,
                    replay_suppressed: true,
                });
            }
            return Err(RemoteDriverError::NotDispatched { reason });
        }
        if !self.is_connected() {
            let reason = self
                .close_reason()
                .await
                .unwrap_or_else(|| "RFB connection closed".to_owned());
            let reason = redact_shared(&self.shared, &reason);
            if bytes_sent || completed_steps > 0 {
                return Err(RemoteDriverError::UnknownDelivery {
                    reason: format!(
                        "RFB connection dropped mid-flight on {}; non-idempotent input was NOT replayed: {reason}",
                        self.shared.target_id
                    ),
                    completed_steps,
                    replay_suppressed: true,
                });
            }
            return Err(RemoteDriverError::NotDispatched {
                reason: format!(
                    "RFB connection closed before sending on {}: {reason}",
                    self.shared.target_id
                ),
            });
        }
        let (geometry_rev, ready) = {
            let st = self.shared.state.lock().await;
            (st.geometry_rev, st.pixel_ready && st.frame_seq > 0)
        };
        let geometry_changed = geometry_rev != start_geometry_rev;
        let readiness_lost = start_ready && !ready;
        if geometry_changed || readiness_lost {
            let reason = format!(
                "RFB framebuffer geometry became invalid mid-batch on {} (geometry_rev {start_geometry_rev} -> {geometry_rev}, ready={ready}); remaining actions were stopped without replay",
                self.shared.target_id
            );
            if bytes_sent || completed_steps > 0 {
                return Err(RemoteDriverError::UnknownDelivery {
                    reason,
                    completed_steps,
                    replay_suppressed: true,
                });
            }
            return Err(RemoteDriverError::NotDispatched { reason });
        }
        Ok(())
    }

    fn prepare_action(
        &self,
        action: &RfbAction,
        supports: RfbSupports,
    ) -> Result<PreparedAction, RemoteDriverError> {
        let timing = self.shared.timing;
        let validate_button = |button: u8| -> Result<u8, RemoteDriverError> {
            if matches!(button, BUTTON_LEFT | BUTTON_MIDDLE | BUTTON_RIGHT) {
                Ok(button)
            } else {
                Err(RemoteDriverError::InvalidArguments(format!(
                    "Unsupported RFB mouse button mask {button}; expected 1 (left), 2 (middle), or 4 (right)."
                )))
            }
        };
        match action {
            RfbAction::Move { x, y } => Ok(PreparedAction::Move { x: *x, y: *y }),
            RfbAction::Pointer { button_mask, x, y } => Ok(PreparedAction::Pointer {
                button_mask: *button_mask,
                x: *x,
                y: *y,
            }),
            RfbAction::Click { x, y, button, count } => {
                let count = if *count == 0 {
                    1
                } else if timing.click_count_max == 0 {
                    *count
                } else {
                    (*count).min(timing.click_count_max)
                };
                Ok(PreparedAction::Click {
                    x: *x,
                    y: *y,
                    button: validate_button(*button)?,
                    count,
                })
            }
            RfbAction::MouseDown { x, y, button } => {
                let pos = match (x, y) {
                    (Some(px), Some(py)) => Some((*px, *py)),
                    (None, None) => None,
                    _ => {
                        return Err(RemoteDriverError::InvalidArguments(
                            "MouseDown requires both x and y when positioning the pointer.".to_owned(),
                        ));
                    }
                };
                Ok(PreparedAction::MouseDown {
                    pos,
                    button: validate_button(*button)?,
                })
            }
            RfbAction::MouseUp { x, y, button } => {
                let pos = match (x, y) {
                    (Some(px), Some(py)) => Some((*px, *py)),
                    (None, None) => None,
                    _ => {
                        return Err(RemoteDriverError::InvalidArguments(
                            "MouseUp requires both x and y when positioning the pointer.".to_owned(),
                        ));
                    }
                };
                Ok(PreparedAction::MouseUp {
                    pos,
                    button: validate_button(*button)?,
                })
            }
            RfbAction::Drag {
                start_x,
                start_y,
                end_x,
                end_y,
                button,
                duration_ms,
            } => {
                let mut d = *duration_ms;
                if timing.drag_min_ms > 0 {
                    d = d.max(timing.drag_min_ms);
                }
                if timing.drag_max_ms > 0 {
                    d = d.min(timing.drag_max_ms);
                }
                Ok(PreparedAction::Drag {
                    start_x: *start_x,
                    start_y: *start_y,
                    end_x: *end_x,
                    end_y: *end_y,
                    button: validate_button(*button)?,
                    duration_ms: d,
                })
            }
            RfbAction::Scroll { x, y, delta_x, delta_y } => {
                let pos = match (x, y) {
                    (Some(px), Some(py)) => Some((*px, *py)),
                    (None, None) => None,
                    _ => {
                        return Err(RemoteDriverError::InvalidArguments(
                            "Scroll requires both x and y when positioning the pointer.".to_owned(),
                        ));
                    }
                };
                Ok(PreparedAction::Scroll {
                    pos,
                    delta_x: *delta_x,
                    delta_y: *delta_y,
                })
            }
            RfbAction::Key { keys } => Ok(PreparedAction::Key {
                chord: normalize_rfb_key_chord(keys)?,
            }),
            RfbAction::HoldKey { keys, duration_ms } => {
                let lo = timing.hold_key_min_ms;
                let hi = if timing.hold_key_max_ms == 0 {
                    u64::MAX
                } else {
                    timing.hold_key_max_ms.max(lo)
                };
                Ok(PreparedAction::HoldKey {
                    chord: normalize_rfb_key_chord(keys)?,
                    duration_ms: (*duration_ms).max(lo).min(hi),
                })
            }
            RfbAction::Text { text, submit } => {
                if is_ascii_only_text(text) {
                    let chars_vec: Vec<char> = text.chars().collect();
                    let mut compiled = Vec::with_capacity(chars_vec.len());
                    for (idx, &ch) in chars_vec.iter().enumerate() {
                        if ch == '\r' && chars_vec.get(idx + 1) == Some(&'\n') {
                            continue;
                        }
                        compiled.push(ascii_char_to_rfb_key(ch)?);
                    }
                    Ok(PreparedAction::TextKeystrokes {
                        chars: compiled,
                        submit: *submit,
                    })
                } else {
                    if !supports.unicode_clipboard || !supports.extended_clipboard {
                        return Err(RemoteDriverError::UnicodeInputUnsupported {
                            target_id: self.shared.target_id.clone(),
                            reason: "cannot type non-ASCII text without ExtendedClipboard".to_owned(),
                            capabilities: UnicodeCapabilityDetail {
                                rfb_extended_clipboard_negotiated: supports.extended_clipboard,
                                unicode_clipboard: supports.unicode_clipboard,
                                ..UnicodeCapabilityDetail::default()
                            },
                        });
                    }
                    if text.len() > self.shared.max_clipboard_bytes {
                        return Err(RemoteDriverError::InvalidArguments(format!(
                            "Clipboard payload ({} bytes) exceeds {} byte ExtendedClipboard cap.",
                            text.len(),
                            self.shared.max_clipboard_bytes
                        )));
                    }
                    Ok(PreparedAction::TextClipboard {
                        text: text.clone(),
                        paste_chord: normalize_rfb_key_chord("Ctrl+v")?,
                        submit: *submit,
                    })
                }
            }
            RfbAction::ClipboardSet { text } => {
                if text.len() > self.shared.max_clipboard_bytes {
                    return Err(RemoteDriverError::InvalidArguments(format!(
                        "Clipboard payload ({} bytes) exceeds {} byte ExtendedClipboard cap.",
                        text.len(),
                        self.shared.max_clipboard_bytes
                    )));
                }
                if !is_ascii_only_text(text)
                    && (!supports.extended_clipboard || !supports.unicode_clipboard)
                {
                    return Err(RemoteDriverError::UnicodeInputUnsupported {
                        target_id: self.shared.target_id.clone(),
                        reason: "cannot set non-ASCII clipboard without ExtendedClipboard".to_owned(),
                        capabilities: UnicodeCapabilityDetail {
                            rfb_extended_clipboard_negotiated: supports.extended_clipboard,
                            unicode_clipboard: supports.unicode_clipboard,
                            ..UnicodeCapabilityDetail::default()
                        },
                    });
                }
                Ok(PreparedAction::ClipboardSet { text: text.clone() })
            }
            RfbAction::RawKey { down, keysym, xt_scancode } => Ok(PreparedAction::RawKey {
                down: *down,
                keysym: *keysym,
                xt_scancode: *xt_scancode,
            }),
            RfbAction::Wait { duration_ms } => {
                let d = if timing.wait_max_ms == 0 {
                    *duration_ms
                } else {
                    (*duration_ms).min(timing.wait_max_ms)
                };
                Ok(PreparedAction::Wait { duration_ms: d })
            }
        }
    }

    /// Validates the client-independent syntax of one action (key chords,
    /// button masks, coordinate pairing, text payload bounds) without checking
    /// negotiated server capabilities. Used by the PVE QGA route to preflight a
    /// mixed batch before the first side effect is sent.
    pub fn validate_action_syntax(
        action: &RfbAction,
        max_clipboard_bytes: usize,
    ) -> Result<(), RemoteDriverError> {
        let validate_button = |button: u8| -> Result<(), RemoteDriverError> {
            if matches!(button, BUTTON_LEFT | BUTTON_MIDDLE | BUTTON_RIGHT) {
                Ok(())
            } else {
                Err(RemoteDriverError::InvalidArguments(format!(
                    "Unsupported RFB mouse button mask {button}; expected 1 (left), 2 (middle), or 4 (right)."
                )))
            }
        };
        match action {
            RfbAction::Click { button, .. } => validate_button(*button),
            RfbAction::MouseDown { x, y, button } | RfbAction::MouseUp { x, y, button } => {
                validate_button(*button)?;
                if x.is_some() != y.is_some() {
                    return Err(RemoteDriverError::InvalidArguments(
                        "MouseDown/MouseUp requires both x and y when positioning the pointer."
                            .to_owned(),
                    ));
                }
                Ok(())
            }
            RfbAction::Drag { button, .. } => validate_button(*button),
            RfbAction::Scroll { x, y, .. } => {
                if x.is_some() != y.is_some() {
                    return Err(RemoteDriverError::InvalidArguments(
                        "Scroll requires both x and y when positioning the pointer.".to_owned(),
                    ));
                }
                Ok(())
            }
            RfbAction::Key { keys } | RfbAction::HoldKey { keys, .. } => {
                let _ = normalize_rfb_key_chord(keys)?;
                Ok(())
            }
            RfbAction::Text { text, .. } | RfbAction::ClipboardSet { text } => {
                if text.len() > max_clipboard_bytes {
                    return Err(RemoteDriverError::InvalidArguments(format!(
                        "Clipboard payload ({} bytes) exceeds {} byte ExtendedClipboard cap.",
                        text.len(),
                        max_clipboard_bytes
                    )));
                }
                if is_ascii_only_text(text) {
                    for ch in text.chars() {
                        let _ = ascii_char_to_rfb_key(ch)?;
                    }
                }
                Ok(())
            }
            RfbAction::Move { .. }
            | RfbAction::Pointer { .. }
            | RfbAction::RawKey { .. }
            | RfbAction::Wait { .. } => Ok(()),
        }
    }

    /// Executes an ordered [`RfbActionBatch`] with non-idempotent delivery
    /// classification: NotDispatched before the first wire byte, UnknownDelivery
    /// with `replay_suppressed: true` after. Before every action step (and
    /// simple sub-write) the batch verifies the connection, readiness and
    /// framebuffer generation observed at batch start; a mid-batch resize stops
    /// all remaining actions immediately.
    pub async fn execute_actions(
        &self,
        batch: &RfbActionBatch,
    ) -> Result<RfbBatchResult, RemoteDriverError> {
        self.execute_actions_inner(batch, None, None).await
    }

    /// Executes a batch (or sub-batch of a QGA-split batch) anchored to an
    /// already-captured ready `geometry_rev`. Every step verifies that the
    /// session is still connected, still ready, and still on
    /// `expected_geometry_rev` before sending any wire bytes.
    pub(crate) async fn execute_actions_in_geometry_rev(
        &self,
        batch: &RfbActionBatch,
        expected_geometry_rev: u64,
    ) -> Result<RfbBatchResult, RemoteDriverError> {
        self.execute_actions_inner(batch, Some(expected_geometry_rev), None)
            .await
    }

    /// Executes a batch anchored to `expected_geometry_rev`, checking `abort_rx`
    /// before every wire segment and interrupting sleeps immediately when set to
    /// `true`, releasing held inputs in-place before returning.
    pub async fn execute_actions_in_geometry_rev_with_abort(
        &self,
        batch: &RfbActionBatch,
        expected_geometry_rev: u64,
        abort_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Result<RfbBatchResult, RemoteDriverError> {
        self.execute_actions_inner(batch, Some(expected_geometry_rev), Some(abort_rx))
            .await
    }

    async fn execute_actions_inner(
        &self,
        batch: &RfbActionBatch,
        pinned_ready_geometry_rev: Option<u64>,
        mut abort_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<RfbBatchResult, RemoteDriverError> {
        let (supports, start_geometry_rev, start_ready) = {
            let st = self.shared.state.lock().await;
            match pinned_ready_geometry_rev {
                Some(rev) => (st.supports, rev, true),
                None => (
                    st.supports,
                    st.geometry_rev,
                    st.pixel_ready && st.frame_seq > 0,
                ),
            }
        };
        let mut prepared = Vec::with_capacity(batch.actions.len());
        for action in &batch.actions {
            prepared.push(self.prepare_action(action, supports)?);
        }
        if prepared.is_empty() {
            return Ok(RfbBatchResult {
                outcome: DeliveryOutcome::Accepted,
                completed_steps: 0,
                step_results: Vec::new(),
                bytes_sent: false,
            });
        }
        self.check_batch_window(start_geometry_rev, start_ready, 0, false, abort_rx.as_ref())
            .await?;

        let timing = self.shared.timing;
        let mut bytes_sent = false;
        let mut completed_steps = 0usize;
        let mut step_results = Vec::with_capacity(prepared.len());

        for (idx, action) in prepared.into_iter().enumerate() {
            let kind = action.kind();
            let execution: Result<Option<String>, RemoteDriverError> = async {
                match action {
                    PreparedAction::Move { x, y } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        self.send_pointer_raw(0, x, y).await?;
                        Ok(Some(format!("move({x},{y})")))
                    }
                    PreparedAction::Pointer { button_mask, x, y } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        self.send_pointer_raw(button_mask, x, y).await?;
                        Ok(Some(format!("pointer(mask={button_mask},x={x},y={y})")))
                    }
                    PreparedAction::Click { x, y, button, count } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        let (fb_w, fb_h, extended, mut mask) = {
                            let st = self.shared.state.lock().await;
                            (
                                st.fb.width(),
                                st.fb.height(),
                                st.supports.extended_mouse_buttons,
                                st.held_button_mask,
                            )
                        };
                        let cx = clamp_coord(x, fb_w);
                        let cy = clamp_coord(y, fb_h);
                        self.send_pointer_raw(mask, i64::from(cx), i64::from(cy)).await?;
                        Self::sleep_ms_abortable(timing.pointer_settle_ms, abort_rx.as_mut()).await;
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        for c in 0..count {
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            mask = {
                                let mut st = self.shared.state.lock().await;
                                st.held_button_mask |= button;
                                st.last_pointer_x = cx;
                                st.last_pointer_y = cy;
                                st.held_button_mask
                            };
                            let down_msg = pointer_message(mask, cx, cy, extended);
                            write_client_bytes(&self.writer, &down_msg).await?;
                            Self::sleep_ms_abortable(timing.click_down_ms, abort_rx.as_mut()).await;
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            mask = {
                                let mut st = self.shared.state.lock().await;
                                st.held_button_mask &= !button;
                                st.held_button_mask
                            };
                            let up_msg = pointer_message(mask, cx, cy, extended);
                            write_client_bytes(&self.writer, &up_msg).await?;
                            if c + 1 < count {
                                Self::sleep_ms_abortable(timing.double_click_gap_ms, abort_rx.as_mut()).await;
                            }
                        }
                        Ok(Some(format!("click(button={button},count={count})")))
                    }
                    PreparedAction::MouseDown { pos, button } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        let (fb_w, fb_h, extended, mut mask, mut px, mut py) = {
                            let st = self.shared.state.lock().await;
                            (
                                st.fb.width(),
                                st.fb.height(),
                                st.supports.extended_mouse_buttons,
                                st.held_button_mask,
                                st.last_pointer_x,
                                st.last_pointer_y,
                            )
                        };
                        if let Some((x, y)) = pos {
                            px = clamp_coord(x, fb_w);
                            py = clamp_coord(y, fb_h);
                            let move_msg = pointer_message(mask, px, py, extended);
                            write_client_bytes(&self.writer, &move_msg).await?;
                            Self::sleep_ms_abortable(timing.pointer_settle_ms, abort_rx.as_mut()).await;
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        }
                        mask = {
                            let mut st = self.shared.state.lock().await;
                            st.held_button_mask |= button;
                            st.last_pointer_x = px;
                            st.last_pointer_y = py;
                            st.held_button_mask
                        };
                        let msg = pointer_message(mask, px, py, extended);
                        write_client_bytes(&self.writer, &msg).await?;
                        Ok(Some(format!("mouse_down(button={button})")))
                    }
                    PreparedAction::MouseUp { pos, button } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        let (fb_w, fb_h, extended, mut px, mut py) = {
                            let st = self.shared.state.lock().await;
                            (
                                st.fb.width(),
                                st.fb.height(),
                                st.supports.extended_mouse_buttons,
                                st.last_pointer_x,
                                st.last_pointer_y,
                            )
                        };
                        if let Some((x, y)) = pos {
                            px = clamp_coord(x, fb_w);
                            py = clamp_coord(y, fb_h);
                        }
                        let new_mask = {
                            let mut st = self.shared.state.lock().await;
                            st.held_button_mask &= !button;
                            st.last_pointer_x = px;
                            st.last_pointer_y = py;
                            st.held_button_mask
                        };
                        let msg = pointer_message(new_mask, px, py, extended);
                        write_client_bytes(&self.writer, &msg).await?;
                        Ok(Some(format!("mouse_up(button={button})")))
                    }
                    PreparedAction::Drag {
                        start_x,
                        start_y,
                        end_x,
                        end_y,
                        button,
                        duration_ms,
                    } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        let (fb_w, fb_h, extended, base_mask) = {
                            let st = self.shared.state.lock().await;
                            (
                                st.fb.width(),
                                st.fb.height(),
                                st.supports.extended_mouse_buttons,
                                st.held_button_mask,
                            )
                        };
                        let sx = clamp_coord(start_x, fb_w);
                        let sy = clamp_coord(start_y, fb_h);
                        let ex = clamp_coord(end_x, fb_w);
                        let ey = clamp_coord(end_y, fb_h);
                        let move_msg = pointer_message(base_mask, sx, sy, extended);
                        write_client_bytes(&self.writer, &move_msg).await?;
                        Self::sleep_ms_abortable(timing.drag_start_settle_ms, abort_rx.as_mut()).await;
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        let held_mask = base_mask | button;
                        {
                            let mut st = self.shared.state.lock().await;
                            st.held_button_mask = held_mask;
                            st.last_pointer_x = sx;
                            st.last_pointer_y = sy;
                        }
                        let down_msg = pointer_message(held_mask, sx, sy, extended);
                        write_client_bytes(&self.writer, &down_msg).await?;
                        Self::sleep_ms_abortable(timing.drag_press_settle_ms, abort_rx.as_mut()).await;
                        let raw_segments = match timing.drag_step_ms {
                            0 => 1usize,
                            step => ((duration_ms / step).max(1)) as usize,
                        };
                        let segments = if timing.drag_max_segments == 0 {
                            raw_segments.max(timing.drag_min_segments)
                        } else {
                            let lo = timing.drag_min_segments.min(timing.drag_max_segments);
                            let hi = timing.drag_max_segments.max(lo);
                            raw_segments.clamp(lo, hi)
                        };
                        let step_sleep = if timing.drag_step_floor_ms > 0 {
                            (duration_ms / segments as u64).max(timing.drag_step_floor_ms)
                        } else {
                            duration_ms / segments as u64
                        };
                        for s in 1..=segments {
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            let t = (s as f64) / (segments as f64);
                            let ix =
                                (f64::from(sx) + (f64::from(ex) - f64::from(sx)) * t).round() as i64;
                            let iy =
                                (f64::from(sy) + (f64::from(ey) - f64::from(sy)) * t).round() as i64;
                            let ix_c = clamp_coord(ix, fb_w);
                            let iy_c = clamp_coord(iy, fb_h);
                            {
                                let mut st = self.shared.state.lock().await;
                                st.held_button_mask = held_mask;
                                st.last_pointer_x = ix_c;
                                st.last_pointer_y = iy_c;
                            }
                            let step_msg = pointer_message(held_mask, ix_c, iy_c, extended);
                            write_client_bytes(&self.writer, &step_msg).await?;
                            Self::sleep_ms_abortable(step_sleep, abort_rx.as_mut()).await;
                        }
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        let end_mask = held_mask & !button;
                        {
                            let mut st = self.shared.state.lock().await;
                            st.held_button_mask = end_mask;
                            st.last_pointer_x = ex;
                            st.last_pointer_y = ey;
                        }
                        let end_msg = pointer_message(end_mask, ex, ey, extended);
                        write_client_bytes(&self.writer, &end_msg).await?;
                        Ok(Some(format!("drag(button={button},duration_ms={duration_ms})")))
                    }
                    PreparedAction::Scroll { pos, delta_x, delta_y } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        let (fb_w, fb_h, extended, mut mask, mut px, mut py) = {
                            let st = self.shared.state.lock().await;
                            (
                                st.fb.width(),
                                st.fb.height(),
                                st.supports.extended_mouse_buttons,
                                st.held_button_mask,
                                st.last_pointer_x,
                                st.last_pointer_y,
                            )
                        };
                        if let Some((x, y)) = pos {
                            px = clamp_coord(x, fb_w);
                            py = clamp_coord(y, fb_h);
                            let move_msg = pointer_message(mask, px, py, extended);
                            write_client_bytes(&self.writer, &move_msg).await?;
                            Self::sleep_ms_abortable(timing.pointer_settle_ms, abort_rx.as_mut()).await;
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        }
                        let to_ticks = |delta: i32| -> i32 {
                            if delta == 0 {
                                return 0;
                            }
                            let mag = i64::from(delta).abs();
                            let t = if timing.scroll_divisor == 0
                                || mag <= timing.scroll_direct_max.max(0)
                            {
                                mag
                            } else {
                                (((mag as f64) / (timing.scroll_divisor as f64)).round() as i64)
                                    .max(1)
                            };
                            if timing.scroll_max_ticks > 0 {
                                t.clamp(1, i64::from(timing.scroll_max_ticks)) as i32
                            } else {
                                t.max(1) as i32
                            }
                        };
                        let y_ticks = to_ticks(delta_y);
                        let y_bit = if delta_y > 0 { WHEEL_DOWN } else { WHEEL_UP };
                        for i in 0..y_ticks {
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            mask = {
                                let mut st = self.shared.state.lock().await;
                                st.held_button_mask |= y_bit;
                                st.held_button_mask
                            };
                            write_client_bytes(
                                &self.writer,
                                &pointer_message(mask, px, py, extended),
                            )
                            .await?;
                            mask = {
                                let mut st = self.shared.state.lock().await;
                                st.held_button_mask &= !y_bit;
                                st.held_button_mask
                            };
                            write_client_bytes(
                                &self.writer,
                                &pointer_message(mask, px, py, extended),
                            )
                            .await?;
                            if i + 1 < y_ticks {
                                Self::sleep_ms_abortable(timing.scroll_step_ms, abort_rx.as_mut()).await;
                            }
                        }
                        let x_ticks = to_ticks(delta_x);
                        let x_bit = if delta_x > 0 { WHEEL_RIGHT } else { WHEEL_LEFT };
                        for i in 0..x_ticks {
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            mask = {
                                let mut st = self.shared.state.lock().await;
                                st.held_button_mask |= x_bit;
                                st.held_button_mask
                            };
                            write_client_bytes(
                                &self.writer,
                                &pointer_message(mask, px, py, extended),
                            )
                            .await?;
                            mask = {
                                let mut st = self.shared.state.lock().await;
                                st.held_button_mask &= !x_bit;
                                st.held_button_mask
                            };
                            write_client_bytes(
                                &self.writer,
                                &pointer_message(mask, px, py, extended),
                            )
                            .await?;
                            if i + 1 < x_ticks {
                                Self::sleep_ms_abortable(timing.scroll_step_ms, abort_rx.as_mut()).await;
                            }
                        }
                        Ok(Some(format!("scroll(dy={delta_y},dx={delta_x})")))
                    }
                    PreparedAction::Key { chord } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        for key in &chord {
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            self.send_key_event_inner(true, key.keysym, key.xt_scancode)
                                .await?;
                            Self::sleep_ms_abortable(timing.key_down_ms, abort_rx.as_mut()).await;
                        }
                        for (i, key) in chord.iter().enumerate().rev() {
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            self.send_key_event_inner(false, key.keysym, key.xt_scancode)
                                .await?;
                            if i > 0 {
                                Self::sleep_ms_abortable(timing.key_gap_ms, abort_rx.as_mut()).await;
                            }
                        }
                        let names: Vec<&str> = chord.iter().map(|k| k.name).collect();
                        Ok(Some(names.join("+")))
                    }
                    PreparedAction::HoldKey { chord, duration_ms } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        for key in &chord {
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            self.send_key_event_inner(true, key.keysym, key.xt_scancode)
                                .await?;
                        }
                        Self::sleep_ms_abortable(duration_ms, abort_rx.as_mut()).await;
                        for key in chord.iter().rev() {
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            self.send_key_event_inner(false, key.keysym, key.xt_scancode)
                                .await?;
                        }
                        Ok(Some(format!("hold_key(duration_ms={duration_ms})")))
                    }
                    PreparedAction::TextKeystrokes { chars, submit } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        let shift = *crate::rfb::scancode::SHIFT_LEFT_KEY;
                        for (i, key) in chars.iter().enumerate() {
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            if key.shift {
                                self.send_key_event_inner(true, shift.keysym, shift.xt_scancode)
                                    .await?;
                                Self::sleep_ms_abortable(timing.text_shift_settle_ms, abort_rx.as_mut()).await;
                            }
                            self.send_key_event_inner(true, key.keysym, key.xt_scancode)
                                .await?;
                            Self::sleep_ms_abortable(timing.text_key_down_ms, abort_rx.as_mut()).await;
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            self.send_key_event_inner(false, key.keysym, key.xt_scancode)
                                .await?;
                            if key.shift {
                                Self::sleep_ms_abortable(timing.text_shift_settle_ms, abort_rx.as_mut()).await;
                                self.send_key_event_inner(false, shift.keysym, shift.xt_scancode)
                                    .await?;
                            }
                            if i + 1 < chars.len() {
                                Self::sleep_ms_abortable(timing.text_char_gap_ms, abort_rx.as_mut()).await;
                            }
                        }
                        if submit {
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            if !chars.is_empty() {
                                Self::sleep_ms_abortable(timing.text_enter_gap_ms, abort_rx.as_mut()).await;
                            }
                            let ret = ascii_char_to_rfb_key('\n')?;
                            self.send_key_event_inner(true, ret.keysym, ret.xt_scancode)
                                .await?;
                            Self::sleep_ms_abortable(timing.enter_down_ms, abort_rx.as_mut()).await;
                            self.send_key_event_inner(false, ret.keysym, ret.xt_scancode)
                                .await?;
                        }
                        Ok(Some(format!(
                            "text_keystrokes(chars={},submit={submit})",
                            chars.len()
                        )))
                    }
                    PreparedAction::TextClipboard { text, paste_chord, submit } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        self.send_extended_clipboard_text(&text).await?;
                        Self::sleep_ms_abortable(timing.paste_gap_ms, abort_rx.as_mut()).await;
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        for key in &paste_chord {
                            self.send_key_event_inner(true, key.keysym, key.xt_scancode)
                                .await?;
                        }
                        Self::sleep_ms_abortable(timing.paste_key_down_ms, abort_rx.as_mut()).await;
                        for key in paste_chord.iter().rev() {
                            self.send_key_event_inner(false, key.keysym, key.xt_scancode)
                                .await?;
                        }
                        if submit {
                            Self::sleep_ms_abortable(timing.paste_enter_gap_ms, abort_rx.as_mut()).await;
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            let ret = ascii_char_to_rfb_key('\n')?;
                            self.send_key_event_inner(true, ret.keysym, ret.xt_scancode)
                                .await?;
                            Self::sleep_ms_abortable(timing.enter_down_ms, abort_rx.as_mut()).await;
                            self.send_key_event_inner(false, ret.keysym, ret.xt_scancode)
                                .await?;
                        }
                        Ok(Some(format!(
                            "text_clipboard(bytes={},submit={submit})",
                            text.len()
                        )))
                    }
                    PreparedAction::ClipboardSet { text } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        self.send_extended_clipboard_text(&text).await?;
                        Ok(Some(format!("clipboard_set(bytes={})", text.len())))
                    }
                    PreparedAction::RawKey { down, keysym, xt_scancode } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        bytes_sent = true;
                        self.send_key_event_inner(down, keysym, xt_scancode).await?;
                        Ok(Some(format!(
                            "raw_key(down={down},keysym=0x{keysym:04x},scancode=0x{xt_scancode:02x})"
                        )))
                    }
                    PreparedAction::Wait { duration_ms } => {
                        self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                        // Wait is interrupted as soon as the framebuffer
                        // geometry becomes invalid (DesktopSize resize) or aborted,
                        // so a subsequent action can never reach the new geometry.
                        let deadline =
                            tokio::time::Instant::now() + Duration::from_millis(duration_ms);
                        loop {
                            let notified = self.shared.notify.notified();
                            tokio::pin!(notified);
                            notified.as_mut().enable();
                            self.check_batch_window(start_geometry_rev, start_ready, completed_steps, bytes_sent, abort_rx.as_ref()).await?;
                            let now = tokio::time::Instant::now();
                            if now >= deadline {
                                break;
                            }
                            let rem = deadline - now;
                            if let Some(rx) = abort_rx.as_mut() {
                                tokio::select! {
                                    biased;
                                    _ = rx.wait_for(|v| *v) => {},
                                    _ = tokio::time::timeout(rem, notified) => {},
                                }
                            } else {
                                let _ = tokio::time::timeout(rem, notified).await;
                            }
                        }
                        Ok(Some(format!("wait({duration_ms}ms)")))
                    }
                }
            }
            .await;

            match execution {
                Ok(detail) => {
                    completed_steps += 1;
                    step_results.push(RfbStepResult {
                        index: idx,
                        kind: kind.to_owned(),
                        detail,
                    });
                }
                Err(err) => {
                    if bytes_sent {
                        // Release any still-held button/key on the best-effort
                        // basis, but never replay the failed (or remaining) action.
                        let _ = self.release_all_inputs().await;
                        return match err {
                            RemoteDriverError::UnknownDelivery {
                                completed_steps: reported,
                                reason,
                                replay_suppressed,
                            } => Err(RemoteDriverError::UnknownDelivery {
                                reason: format!(
                                    "RFB transport/geometry failed mid-flight on {}; non-idempotent input was NOT replayed: {reason}",
                                    self.shared.target_id
                                ),
                                completed_steps: reported.max(completed_steps),
                                replay_suppressed,
                            }),
                            other => Err(RemoteDriverError::UnknownDelivery {
                                reason: format!(
                                    "RFB transport failed mid-flight on {}; non-idempotent input was NOT replayed: {other}",
                                    self.shared.target_id
                                ),
                                completed_steps,
                                replay_suppressed: true,
                            }),
                        };
                    }
                    return Err(match err {
                        RemoteDriverError::NotDispatched { .. }
                        | RemoteDriverError::InvalidArguments(_)
                        | RemoteDriverError::UnicodeInputUnsupported { .. } => err,
                        RemoteDriverError::UnknownDelivery {
                            reason,
                            completed_steps: reported,
                            replay_suppressed,
                        } => RemoteDriverError::UnknownDelivery {
                            reason,
                            completed_steps: reported.max(completed_steps),
                            replay_suppressed,
                        },
                        other => RemoteDriverError::NotDispatched {
                            reason: format!(
                                "RFB action failed before wire write on {}: {other}",
                                self.shared.target_id
                            ),
                        },
                    });
                }
            }
        }

        Ok(RfbBatchResult {
            outcome: DeliveryOutcome::Accepted,
            completed_steps,
            step_results,
            bytes_sent,
        })
    }

    async fn sleep_ms_abortable(
        ms: u64,
        abort_rx: Option<&mut tokio::sync::watch::Receiver<bool>>,
    ) {
        if ms == 0 {
            return;
        }
        if let Some(rx) = abort_rx {
            if *rx.borrow() {
                return;
            }
            tokio::select! {
                biased;
                _ = rx.wait_for(|v| *v) => {},
                _ = tokio::time::sleep(Duration::from_millis(ms)) => {},
            }
        } else {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    }
}

impl<S> Drop for RfbClient<S> {
    fn drop(&mut self) {
        self.shared.disconnected.store(true, Ordering::SeqCst);
        fire_on_disconnect(&self.shared);
        let task = match self.reader_task.get_mut() {
            Ok(guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(task) = task {
            task.abort();
        }
    }
}

#[cfg(test)]
mod incremental_rect_tests {
    use super::*;

    fn make_rfb_rect_raw(x: u16, y: u16, w: u16, h: u16, rgba: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + rgba.len());
        out.extend_from_slice(&x.to_be_bytes());
        out.extend_from_slice(&y.to_be_bytes());
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&ENCODING_RAW.to_be_bytes());
        // Client requests little-endian RGBX (r_shift=0, g_shift=8, b_shift=16)
        out.extend_from_slice(rgba);
        out
    }

    fn make_rfb_copy_rect(dst_x: u16, dst_y: u16, w: u16, h: u16, src_x: u16, src_y: u16) -> Vec<u8> {
        let mut out = Vec::with_capacity(16);
        out.extend_from_slice(&dst_x.to_be_bytes());
        out.extend_from_slice(&dst_y.to_be_bytes());
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&ENCODING_COPY_RECT.to_be_bytes());
        out.extend_from_slice(&src_x.to_be_bytes());
        out.extend_from_slice(&src_y.to_be_bytes());
        out
    }

    fn make_fbu(rects: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(SERVER_MSG_FRAMEBUFFER_UPDATE);
        out.push(0); // padding
        out.extend_from_slice(&(rects.len() as u16).to_be_bytes());
        for r in rects {
            out.extend_from_slice(r);
        }
        out
    }

    fn fill_rgba(w: u16, h: u16, color: [u8; 4]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
        for _ in 0..(usize::from(w) * usize::from(h)) {
            buf.extend_from_slice(&color);
        }
        buf
    }

    async fn rfb_server_handshake(server: &mut tokio::io::DuplexStream, w: u16, h: u16) {
        server.write_all(b"RFB 003.008\n").await.unwrap();
        let mut ver = [0u8; 12];
        server.read_exact(&mut ver).await.unwrap();
        server.write_all(&[1, SECURITY_NONE]).await.unwrap();
        let mut sec = [0u8; 1];
        server.read_exact(&mut sec).await.unwrap();
        server.write_all(&0u32.to_be_bytes()).await.unwrap();
        let mut shared = [0u8; 1];
        server.read_exact(&mut shared).await.unwrap();
        // ServerInit: w, h, 16-byte PixelFormat (RGBA LE), name_len=4, "test"
        let mut init = Vec::new();
        init.extend_from_slice(&w.to_be_bytes());
        init.extend_from_slice(&h.to_be_bytes());
        init.extend_from_slice(&[
            32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0,
        ]);
        init.extend_from_slice(&4u32.to_be_bytes());
        init.extend_from_slice(b"test");
        server.write_all(&init).await.unwrap();
        // Drain SetPixelFormat (20B) + SetEncodings (4 + 4*N)
        let mut spf = [0u8; 20];
        server.read_exact(&mut spf).await.unwrap();
        let mut se_hdr = [0u8; 4];
        server.read_exact(&mut se_hdr).await.unwrap();
        let enc_count = usize::from(u16::from_be_bytes([se_hdr[2], se_hdr[3]]));
        let mut encs = vec![0u8; enc_count * 4];
        server.read_exact(&mut encs).await.unwrap();
    }

    #[test]
    fn copy_rect_overlap_and_dirty_merge_invariants() {
        // Overlapping vertical scroll (src_y=4 -> dst_y=0, h=12) MUST flag overlap.
        assert!(copy_rect_overlaps(0, 0, 32, 12, 0, 4));
        // Disjoint side-by-side copy MUST NOT flag overlap.
        assert!(!copy_rect_overlaps(16, 0, 16, 16, 0, 0));

        // Adjacent + overlapping rects coalesce cleanly without full-frame fallback when small.
        let rects = [
            DirtyRegion { x: 4, y: 4, width: 4, height: 4 },
            DirtyRegion { x: 8, y: 4, width: 4, height: 4 }, // touches right edge
            DirtyRegion { x: 6, y: 6, width: 4, height: 4 }, // overlaps merged
        ];
        let (merged, full) = merge_dirty_regions(&rects, 64, 64);
        assert!(!full, "small dirty region should remain incremental");
        assert_eq!(merged, vec![DirtyRegion { x: 4, y: 4, width: 8, height: 6 }]);

        // Dirty region covering >=65% of framebuffer coalesces to full-frame fallback.
        let large = [DirtyRegion { x: 0, y: 0, width: 64, height: 50 }];
        let (_merged, full) = merge_dirty_regions(&large, 64, 64);
        assert!(full, "dirty area >= 65% must trigger full-frame fallback");
    }

    #[tokio::test]
    async fn shared_framebuffer_reuses_arc_and_flags_dirty_vs_overlapping_copy_rect() {
        let (client_stream, mut server) = tokio::io::duplex(256 * 1024);
        let w = 32u16;
        let h = 24u16;
        let server_task = tokio::spawn(async move {
            rfb_server_handshake(&mut server, w, h).await;
            // Consume initial FBU request (10 bytes).
            let mut req = [0u8; 10];
            server.read_exact(&mut req).await.unwrap();

            // Frame 1: Full screen gradient so CopyRect scroll produces distinct rows.
            let mut full = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
            for y in 0..h {
                for x in 0..w {
                    full.extend_from_slice(&[x as u8, y as u8, 40, 255]);
                }
            }
            let fbu1 = make_fbu(&[make_rfb_rect_raw(0, 0, w, h, &full)]);
            server.write_all(&fbu1).await.unwrap();

            // Wait for incremental request 2.
            server.read_exact(&mut req).await.unwrap();
            // Frame 2: Two small adjacent dirty rects (4x4 at 2,2 and 4x4 at 6,2).
            let r1 = fill_rgba(4, 4, [200, 10, 20, 255]);
            let r2 = fill_rgba(4, 4, [20, 210, 30, 255]);
            let fbu2 = make_fbu(&[
                make_rfb_rect_raw(2, 2, 4, 4, &r1),
                make_rfb_rect_raw(6, 2, 4, 4, &r2),
            ]);
            server.write_all(&fbu2).await.unwrap();

            // Wait for incremental request 3.
            server.read_exact(&mut req).await.unwrap();
            // Frame 3: Overlapping vertical scroll CopyRect (src_y=4 -> dst_y=0, h=20) + new bottom strip.
            let strip = fill_rgba(w, 4, [99, 155, 222, 255]);
            let fbu3 = make_fbu(&[
                make_rfb_copy_rect(0, 0, w, 20, 0, 4),
                make_rfb_rect_raw(0, 20, w, 4, &strip),
            ]);
            server.write_all(&fbu3).await.unwrap();

            // Keep socket open briefly until client closes.
            let mut sink = [0u8; 64];
            let _ = server.read(&mut sink).await;
        });

        let client = RfbClient::connect(
            client_stream,
            RfbClientOptions {
                target_id: "vnc:test:5900".to_owned(),
                ..RfbClientOptions::default()
            },
        )
        .await
        .expect("connect rfb client");
        client
            .wait_for_initial_frame(Duration::from_secs(2))
            .await
            .expect("initial frame");

        // Zero-copy proof: repeated shared_framebuffer() on unchanged frame_seq returns same Arc ptr.
        let s1a = client.shared_framebuffer().await;
        let s1b = client.shared_framebuffer().await;
        assert_eq!(s1a.frame_seq, 1);
        assert!(s1a.requires_full_frame, "initial frame must require full frame");
        assert!(
            Arc::ptr_eq(&s1a.rgba, &s1b.rgba),
            "unchanged framebuffer must reuse the same Arc<[u8]> without cloning pixels"
        );

        // Request incremental frame 2 -> merged dirty rect without full-frame fallback.
        client.request_update(true).await.unwrap();
        let s2 = client
            .wait_for_shared_frame_after(1, Duration::from_secs(2))
            .await
            .expect("frame 2");
        assert_eq!(s2.frame_seq, 2);
        assert_eq!(s2.prev_frame_seq, 1);
        assert!(!s2.requires_full_frame, "small dirty rect update must be incremental-eligible");
        assert!(!s2.has_overlapping_copy_rect);
        assert!(!Arc::ptr_eq(&s1a.rgba, &s2.rgba), "mutated framebuffer must allocate fresh Arc");
        assert_eq!(s2.dirty_rects.as_ref(), &[DirtyRegion { x: 2, y: 2, width: 8, height: 4 }]);
        assert_eq!(s2.pixel_rgba(3, 3), Some([200, 10, 20, 255]));
        assert_eq!(s2.pixel_rgba(7, 3), Some([20, 210, 30, 255]));

        // Request incremental frame 3 -> overlapping scroll CopyRect MUST trigger full-frame fallback.
        client.request_update(true).await.unwrap();
        let s3 = client
            .wait_for_shared_frame_after(2, Duration::from_secs(2))
            .await
            .expect("frame 3");
        assert_eq!(s3.frame_seq, 3);
        assert_eq!(s3.prev_frame_seq, 2);
        assert!(s3.has_overlapping_copy_rect, "overlapping CopyRect must be flagged");
        assert!(s3.requires_full_frame, "overlapping CopyRect must force full-frame fallback");
        // Verify scrolled row 0 now has original row 4 pixels, and bottom strip has [99,155,222,255].
        assert_eq!(s3.pixel_rgba(0, 0), Some([0, 4, 40, 255]));
        assert_eq!(s3.pixel_rgba(5, 22), Some([99, 155, 222, 255]));

        client.close().await;
        let _ = server_task.await;
    }
}
