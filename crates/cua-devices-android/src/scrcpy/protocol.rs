//! Exact scrcpy v4.0 wire protocol framing: video header + packet parser,
//! client->device control message encoders, and device->client control message parser.
//!
//! Strictly aligned byte-for-byte with `kiki-phone/lib/scrcpy-stream.mjs` and
//! `apps/rust-cua/src/surfaces/phone_stream.rs`.

use serde::{Deserialize, Serialize};

use crate::error::AndroidError;
use crate::scrcpy::assets::{REMOTE_SCRCPY_SERVER_V4_PATH, SCRCPY_SERVER_V4_VERSION};

/// Maximum single video packet size accepted by the wire parser (16 MiB).
pub const MAX_VIDEO_PACKET_BYTES: usize = 16 * 1024 * 1024;
/// Maximum device->client clipboard payload accepted (2 MiB).
pub const MAX_DEVICE_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;
/// Maximum client->device `SET_CLIPBOARD` payload bytes (matching scrcpy v4 `ControlMessageReader`).
pub const MAX_SET_CLIPBOARD_BYTES: usize = 262_130;
/// Maximum UTF-8 bytes per `INJECT_TEXT` packet (matching scrcpy v4 limit).
pub const MAX_INJECT_TEXT_CHUNK_BYTES: usize = 290;

/// Bit 63: scrcpy v4 session metadata packet (width/height, 0 payload bytes).
pub const PACKET_FLAG_SESSION: u64 = 1u64 << 63;
/// Bit 62: scrcpy v4 config packet (SPS/PPS).
pub const PACKET_FLAG_CONFIG: u64 = 1u64 << 62;
/// Bit 61: scrcpy v4 IDR keyframe packet.
pub const PACKET_FLAG_KEY_FRAME: u64 = 1u64 << 61;
/// Lower 61 bits: presentation timestamp in microseconds.
pub const V4_PTS_MASK: u64 = (1u64 << 61) - 1;

/// scrcpy v2/v3 config bit (bit 63).
pub const V2V3_FLAG_CONFIG: u64 = 1u64 << 63;
/// scrcpy v2/v3 keyframe bit (bit 62).
pub const V2V3_FLAG_KEY_FRAME: u64 = 1u64 << 62;
/// Lower 62 bits for v2/v3 PTS.
pub const V2V3_PTS_MASK: u64 = (1u64 << 62) - 1;

/// Default scrcpy v4 pointer ID for slot 0 (primary finger).
pub const POINTER_ID_GENERIC_FINGER: i64 = -2;
/// Default scrcpy v4 pointer ID for slot 1 (virtual secondary finger).
pub const POINTER_ID_VIRTUAL_FINGER: i64 = -4;

/// 3-tier codec option fallback ladder proven across Xiaomi/HyperOS & MediaCodec devices
/// (`kiki-phone/lib/scrcpy-stream.mjs:1009-1013`).
pub const CODEC_OPTION_TIERS: &[&str] = &[
    "i-frame-interval=2,repeat-previous-frame-after=100000,low-latency=1,priority=0",
    "i-frame-interval=1,repeat-previous-frame-after=100000",
    "i-frame-interval=1",
];

/// Wire protocol version spoken by `scrcpy-server`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrcpyProtocolVersion {
    /// scrcpy 4.x: dummy(1) + optional device_name(64) + codec_id(4), then 12B headers with `PACKET_FLAG_SESSION`.
    V4,
    /// scrcpy 2.x/3.x read-only video compatibility (cannot send v4 control frames).
    V2V3,
}

/// Launch parameters for `com.genymobile.scrcpy.Server` that keep server CLI flags
/// and wire parser expectations guaranteed in sync.
///
/// Audio is always disabled (`audio=false`) and frame/stream metadata are always enabled
/// (`send_frame_meta=true`, `send_stream_meta=true`) to match the dual-socket H.264 parser.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrcpyLaunchConfig {
    pub protocol: ScrcpyProtocolVersion,
    pub server_version: String,
    pub remote_jar_path: String,
    /// Long-edge limit (`0` = native resolution). Default `1080`.
    pub max_size: u32,
    /// Frame-rate ceiling (`0` = uncapped). Default `60`.
    pub max_fps: u32,
    /// Target video bitrate in bits/sec (`0` = upstream default). Default `8_000_000`.
    pub video_bit_rate: u32,
    /// Enable bidirectional control socket (ready on demand without pre-sending input).
    pub control: bool,
    /// Whether scrcpy server should wake/turn screen on at startup (default `false` for read-only preview!).
    pub power_on: bool,
    /// Whether scrcpy server should auto-read/sync device clipboard (default `false` for read-only preview!).
    pub clipboard_autosync: bool,
    /// Whether scrcpy sends the 64-byte UTF-8 device name header on the video socket.
    pub send_device_meta: bool,
    /// Whether scrcpy sends the 1-byte dummy byte on the first connected socket.
    pub send_dummy_byte: bool,
    /// Explicit `video_codec_options` override; when `None`, tries [`CODEC_OPTION_TIERS`].
    pub codec_options: Option<String>,
}

impl Default for ScrcpyLaunchConfig {
    fn default() -> Self {
        Self::read_only_preview()
    }
}

impl ScrcpyLaunchConfig {
    /// Default configuration for live 60 fps / 1080 / 8 Mbps preview with control socket
    /// ready on demand, `power_on = false`, and `clipboard_autosync = false` so read-only
    /// observation never wakes the phone or reads clipboard contents.
    #[must_use]
    pub fn read_only_preview() -> Self {
        Self {
            protocol: ScrcpyProtocolVersion::V4,
            server_version: SCRCPY_SERVER_V4_VERSION.to_owned(),
            remote_jar_path: REMOTE_SCRCPY_SERVER_V4_PATH.to_owned(),
            max_size: 1080,
            max_fps: 60,
            video_bit_rate: 8_000_000,
            control: true,
            power_on: false,
            clipboard_autosync: false,
            send_device_meta: true,
            send_dummy_byte: true,
            codec_options: None,
        }
    }

    /// Video-only preview configuration (`control = false, power_on = false, clipboard_autosync = false`)
    /// for cold read-only observation without opening a control socket.
    #[must_use]
    pub fn video_only_preview() -> Self {
        Self {
            control: false,
            ..Self::read_only_preview()
        }
    }

    /// Configuration for active interactive control (`control = true, power_on = false, clipboard_autosync = false`).
    #[must_use]
    pub fn active_control() -> Self {
        Self {
            control: true,
            power_on: false,
            clipboard_autosync: false,
            ..Self::read_only_preview()
        }
    }

    /// Builds the exact `adb -s <serial> shell ...` argv vector for launching `scrcpy-server`.
    #[must_use]
    pub fn build_adb_shell_args(
        &self,
        serial: &str,
        scid: &str,
        codec_options_tier: Option<&str>,
    ) -> Vec<String> {
        let mut args = vec![
            "-s".to_owned(),
            serial.to_owned(),
            "shell".to_owned(),
            format!("CLASSPATH={}", self.remote_jar_path),
            "app_process".to_owned(),
            "/".to_owned(),
            "com.genymobile.scrcpy.Server".to_owned(),
            self.server_version.clone(),
            format!("scid={scid}"),
            "log_level=info".to_owned(),
            "tunnel_forward=true".to_owned(),
            "cleanup=false".to_owned(),
            format!("clipboard_autosync={}", self.clipboard_autosync),
            format!("power_on={}", self.power_on),
            "video=true".to_owned(),
            "audio=false".to_owned(),
            format!(
                "control={}",
                self.control && self.protocol == ScrcpyProtocolVersion::V4
            ),
            "video_codec=h264".to_owned(),
            format!("send_device_meta={}", self.send_device_meta),
            "send_frame_meta=true".to_owned(),
            format!("send_dummy_byte={}", self.send_dummy_byte),
        ];
        if self.protocol == ScrcpyProtocolVersion::V4 {
            args.push("send_stream_meta=true".to_owned());
        }
        if self.max_size > 0 {
            args.push(format!("max_size={}", self.max_size));
        }
        if self.max_fps > 0 {
            args.push(format!("max_fps={}", self.max_fps));
        }
        if self.video_bit_rate > 0 {
            args.push(format!("video_bit_rate={}", self.video_bit_rate));
        }
        if let Some(opts) = self.codec_options.as_deref().or(codec_options_tier)
            && !opts.is_empty()
        {
            args.push(format!("video_codec_options={opts}"));
        }
        args
    }
}

/// Client->device control message type IDs (`kiki-phone/lib/scrcpy-stream.mjs:28-42`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlMsgType {
    InjectKeycode = 0,
    InjectText = 1,
    InjectTouchEvent = 2,
    InjectScrollEvent = 3,
    BackOrScreenOn = 4,
    ExpandNotificationPanel = 5,
    ExpandSettingsPanel = 6,
    CollapsePanels = 7,
    GetClipboard = 8,
    SetClipboard = 9,
    SetDisplayPower = 10,
    RotateDevice = 11,
    UhidCreate = 12,
    UhidInput = 13,
    UhidDestroy = 14,
    ResetVideo = 17,
}

/// Device->client control message type IDs (`kiki-phone/lib/scrcpy-stream.mjs:44-48`).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceMsgType {
    Clipboard = 0,
    AckClipboard = 1,
    UhidOutput = 2,
}

/// Android `MotionEvent` touch action codes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchAction {
    Down = 0,
    Up = 1,
    Move = 2,
    Cancel = 3,
}

/// Android `KeyEvent` action codes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyAction {
    Down = 0,
    Up = 1,
}

/// Common Android `KeyEvent.KEYCODE_*` constants.
pub mod keycode {
    pub const HOME: i32 = 3;
    pub const BACK: i32 = 4;
    pub const DPAD_UP: i32 = 19;
    pub const DPAD_DOWN: i32 = 20;
    pub const DPAD_LEFT: i32 = 21;
    pub const DPAD_RIGHT: i32 = 22;
    pub const VOLUME_UP: i32 = 24;
    pub const VOLUME_DOWN: i32 = 25;
    pub const POWER: i32 = 26;
    pub const TAB: i32 = 61;
    pub const SPACE: i32 = 62;
    pub const ENTER: i32 = 66;
    pub const DEL: i32 = 67;
    pub const MENU: i32 = 82;
    pub const PAGE_UP: i32 = 92;
    pub const PAGE_DOWN: i32 = 93;
    pub const ESCAPE: i32 = 111;
    pub const FORWARD_DEL: i32 = 112;
    pub const MOVE_HOME: i32 = 122;
    pub const MOVE_END: i32 = 123;
    pub const APP_SWITCH: i32 = 187;
    pub const SLEEP: i32 = 223;
    pub const WAKEUP: i32 = 224;
}

/// Maps logical pointer slot (`0`, `1`, `2+`) to scrcpy v4 `int64` pointer ID.
#[must_use]
pub const fn pointer_id_for_slot(pointer_slot: u8) -> i64 {
    match pointer_slot {
        0 => POINTER_ID_GENERIC_FINGER,
        1 => POINTER_ID_VIRTUAL_FINGER,
        other => other as i64,
    }
}

/// Encodes normalized touch pressure `p` in `[0.0, 1.0]` to scrcpy's unsigned 16-bit
/// fixed-point format (`min(65535, floor(clamp(p, 0, 1) * 65536))`).
///
/// Matches scrcpy v4.0 `util.Binary.floatToU16FixedPoint`: `0.5 -> 0x8000`, `1.0 -> 0xFFFF`,
/// `0.0` or non-finite -> `0`.
#[must_use]
pub fn pressure_to_q16(pressure: f32) -> u16 {
    if !pressure.is_finite() || pressure <= 0.0 {
        return 0;
    }
    if pressure >= 1.0 {
        return u16::MAX;
    }
    let scaled = (f64::from(pressure) * 65_536.0).floor();
    if scaled >= 65_535.0 {
        u16::MAX
    } else if scaled <= 0.0 {
        0
    } else {
        scaled as u16
    }
}

/// Encodes scrcpy `INJECT_TOUCH_EVENT` (32 bytes, big-endian) with explicit Q16 pressure.
///
/// Release actions (`Up` / `Cancel`) ALWAYS encode `pressure = 0` and `buttons = 0`.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn encode_inject_touch_event_with_pressure(
    action: TouchAction,
    pointer_slot: u8,
    x: i32,
    y: i32,
    screen_width: u32,
    screen_height: u32,
    pressure_q16: u16,
    buttons: i32,
) -> [u8; 32] {
    let sw = screen_width.clamp(1, u16::MAX as u32) as u16;
    let sh = screen_height.clamp(1, u16::MAX as u32) as u16;
    let px = x.clamp(0, (sw as i32).saturating_sub(1));
    let py = y.clamp(0, (sh as i32).saturating_sub(1));
    let is_release = matches!(action, TouchAction::Up | TouchAction::Cancel);
    let pointer_id = pointer_id_for_slot(pointer_slot);
    let pressure: u16 = if is_release { 0 } else { pressure_q16 };
    let action_button: i32 = if matches!(action, TouchAction::Down | TouchAction::Up) {
        1
    } else {
        0
    };
    let effective_buttons: i32 = if is_release {
        0
    } else if buttons == 0 {
        1
    } else {
        buttons
    };

    let mut buf = [0u8; 32];
    buf[0] = ControlMsgType::InjectTouchEvent as u8;
    buf[1] = action as u8;
    buf[2..10].copy_from_slice(&pointer_id.to_be_bytes());
    buf[10..14].copy_from_slice(&px.to_be_bytes());
    buf[14..18].copy_from_slice(&py.to_be_bytes());
    buf[18..20].copy_from_slice(&sw.to_be_bytes());
    buf[20..22].copy_from_slice(&sh.to_be_bytes());
    buf[22..24].copy_from_slice(&pressure.to_be_bytes());
    buf[24..28].copy_from_slice(&action_button.to_be_bytes());
    buf[28..32].copy_from_slice(&effective_buttons.to_be_bytes());
    buf
}

/// Encodes scrcpy `INJECT_TOUCH_EVENT` (32 bytes, big-endian) with protocol baseline pressure
/// (`0xFFFF` on contact, `0` on release).
#[must_use]
pub fn encode_inject_touch_event(
    action: TouchAction,
    pointer_slot: u8,
    x: i32,
    y: i32,
    screen_width: u32,
    screen_height: u32,
    buttons: i32,
) -> [u8; 32] {
    encode_inject_touch_event_with_pressure(
        action,
        pointer_slot,
        x,
        y,
        screen_width,
        screen_height,
        u16::MAX,
        buttons,
    )
}

/// Encodes scrcpy `INJECT_SCROLL_EVENT` (21 bytes, big-endian).
#[must_use]
pub fn encode_inject_scroll_event(
    x: i32,
    y: i32,
    screen_width: u32,
    screen_height: u32,
    h_scroll: f64,
    v_scroll: f64,
    buttons: i32,
) -> [u8; 21] {
    let sw = screen_width.clamp(1, u16::MAX as u32) as u16;
    let sh = screen_height.clamp(1, u16::MAX as u32) as u16;
    let px = x.clamp(0, (sw as i32).saturating_sub(1));
    let py = y.clamp(0, (sh as i32).saturating_sub(1));
    let to_fixed16 = |v: f64| -> i16 {
        ((v / 16.0).clamp(-1.0, 1.0) * 32767.0)
            .round()
            .clamp(i16::MIN as f64, i16::MAX as f64) as i16
    };

    let mut buf = [0u8; 21];
    buf[0] = ControlMsgType::InjectScrollEvent as u8;
    buf[1..5].copy_from_slice(&px.to_be_bytes());
    buf[5..9].copy_from_slice(&py.to_be_bytes());
    buf[9..11].copy_from_slice(&sw.to_be_bytes());
    buf[11..13].copy_from_slice(&sh.to_be_bytes());
    buf[13..15].copy_from_slice(&to_fixed16(h_scroll).to_be_bytes());
    buf[15..17].copy_from_slice(&to_fixed16(v_scroll).to_be_bytes());
    buf[17..21].copy_from_slice(&buttons.to_be_bytes());
    buf
}

/// Encodes scrcpy `INJECT_KEYCODE` (14 bytes, big-endian).
#[must_use]
pub fn encode_inject_keycode(
    action: KeyAction,
    keycode: i32,
    repeat: i32,
    meta_state: i32,
) -> [u8; 14] {
    let mut buf = [0u8; 14];
    buf[0] = ControlMsgType::InjectKeycode as u8;
    buf[1] = action as u8;
    buf[2..6].copy_from_slice(&keycode.to_be_bytes());
    buf[6..10].copy_from_slice(&repeat.to_be_bytes());
    buf[10..14].copy_from_slice(&meta_state.to_be_bytes());
    buf
}

/// Encodes scrcpy `BACK_OR_SCREEN_ON` (2 bytes).
#[must_use]
pub fn encode_back_or_screen_on(action: KeyAction) -> [u8; 2] {
    [ControlMsgType::BackOrScreenOn as u8, action as u8]
}

/// Encodes scrcpy `SET_DISPLAY_POWER` (2 bytes).
#[must_use]
pub fn encode_set_display_power(on: bool) -> [u8; 2] {
    [ControlMsgType::SetDisplayPower as u8, u8::from(on)]
}

/// Encodes scrcpy `GET_CLIPBOARD` (2 bytes: `[8, copy_key]`).
/// `copy_key = 0` reads current clipboard without simulating Ctrl+C (`COPY_KEY_NONE`).
#[must_use]
pub fn encode_get_clipboard(copy_key: u8) -> [u8; 2] {
    [ControlMsgType::GetClipboard as u8, copy_key]
}

/// Encodes a 1-byte parameterless control message (`ROTATE_DEVICE`, `RESET_VIDEO`, etc.).
#[must_use]
pub fn encode_empty_control(msg_type: ControlMsgType) -> [u8; 1] {
    [msg_type as u8]
}

/// Encodes UTF-8 text into one or more `INJECT_TEXT` packets (each <= 290 UTF-8 bytes
/// split strictly on UTF-8 character boundaries).
#[must_use]
pub fn encode_inject_text_packets(text: &str) -> Vec<Vec<u8>> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut packets = Vec::new();
    let mut chunk = String::new();
    for ch in text.chars() {
        let ch_len = ch.len_utf8();
        if chunk.len() + ch_len > MAX_INJECT_TEXT_CHUNK_BYTES && !chunk.is_empty() {
            packets.push(pack_inject_text(&chunk));
            chunk.clear();
        }
        chunk.push(ch);
    }
    if !chunk.is_empty() {
        packets.push(pack_inject_text(&chunk));
    }
    packets
}

fn pack_inject_text(chunk: &str) -> Vec<u8> {
    let bytes = chunk.as_bytes();
    let mut pkt = Vec::with_capacity(5 + bytes.len());
    pkt.push(ControlMsgType::InjectText as u8);
    pkt.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    pkt.extend_from_slice(bytes);
    pkt
}

/// Encodes scrcpy `SET_CLIPBOARD` with sequence number and `paste` flag (14 + N bytes).
///
/// Rejects payloads exceeding [`MAX_SET_CLIPBOARD_BYTES`] with [`AndroidError::InvalidArguments`]
/// rather than silently truncating user text and reporting `ok = true`.
pub fn encode_set_clipboard(
    sequence: u64,
    paste: bool,
    text: &str,
) -> Result<Vec<u8>, AndroidError> {
    let raw = text.as_bytes();
    if raw.len() > MAX_SET_CLIPBOARD_BYTES {
        return Err(AndroidError::InvalidArguments(format!(
            "clipboard payload {} bytes exceeds scrcpy MAX_SET_CLIPBOARD_BYTES ({MAX_SET_CLIPBOARD_BYTES})",
            raw.len()
        )));
    }
    let mut pkt = Vec::with_capacity(14 + raw.len());
    pkt.push(ControlMsgType::SetClipboard as u8);
    pkt.extend_from_slice(&sequence.to_be_bytes());
    pkt.push(u8::from(paste));
    pkt.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    pkt.extend_from_slice(raw);
    Ok(pkt)
}

/// Extracts `avc1.PPCCLL` codec profile string from an Annex-B H.264 SPS NALU.
#[must_use]
pub fn extract_avc_codec_profile(buf: &[u8]) -> String {
    let len = buf.len();
    let mut i = 0usize;
    while i + 6 < len {
        let nal_offset = if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            Some(i + 3)
        } else if i + 7 < len
            && buf[i] == 0
            && buf[i + 1] == 0
            && buf[i + 2] == 0
            && buf[i + 3] == 1
        {
            Some(i + 4)
        } else {
            None
        };
        if let Some(off) = nal_offset {
            if off + 3 < len && (buf[off] & 0x1f) == 7 {
                return format!(
                    "avc1.{:02x}{:02x}{:02x}",
                    buf[off + 1],
                    buf[off + 2],
                    buf[off + 3]
                );
            }
            i = off;
        } else {
            i += 1;
        }
    }
    "avc1.42e01f".to_owned()
}

/// Returns `true` if `buf` already starts with (or contains near the start) an H.264 SPS NALU (type 7).
#[must_use]
pub fn has_sps_nalu(buf: &[u8]) -> bool {
    let limit = buf.len().min(128);
    let mut i = 0usize;
    while i + 4 < limit {
        if buf[i] == 0 && buf[i + 1] == 0 {
            if buf[i + 2] == 1 && (buf[i + 3] & 0x1f) == 7 {
                return true;
            }
            if buf[i + 2] == 0
                && buf[i + 3] == 1
                && i + 4 < limit
                && (buf[i + 4] & 0x1f) == 7
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Event emitted by [`ScrcpyVideoStreamParser`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScrcpyVideoEvent {
    Header {
        device_name: String,
        codec_id: String,
        initial_size: Option<(u32, u32)>,
    },
    SessionMeta {
        width: u32,
        height: u32,
        is_client_resize: bool,
    },
    Config {
        codec_profile: String,
        data: Vec<u8>,
    },
    Frame {
        is_keyframe: bool,
        pts_us: u64,
        width: u32,
        height: u32,
        codec_profile: String,
        /// H.264 Annex-B access unit; keyframes automatically include cached SPS/PPS if missing.
        data: Vec<u8>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoParserStage {
    Dummy,
    DeviceMeta,
    StreamMeta,
    Packets,
    Failed,
}

/// Incremental wire parser for `scrcpy-server` v4 (and v2/v3 compatibility) video streams.
///
/// Header expectations are bound directly to [`ScrcpyLaunchConfig`] so server options
/// (`send_dummy_byte`, `send_device_meta`, `send_stream_meta`) and parser state never drift.
#[derive(Debug)]
pub struct ScrcpyVideoStreamParser {
    protocol: ScrcpyProtocolVersion,
    expect_device_meta: bool,
    expect_stream_meta: bool,
    stage: VideoParserStage,
    buf: Vec<u8>,
    read_pos: usize,
    device_name: String,
    codec_id: String,
    codec_profile: String,
    width: u32,
    height: u32,
    latest_config: Option<Vec<u8>>,
}

impl ScrcpyVideoStreamParser {
    #[must_use]
    pub fn from_config(config: &ScrcpyLaunchConfig) -> Self {
        let initial_stage = if config.send_dummy_byte {
            VideoParserStage::Dummy
        } else if config.send_device_meta {
            VideoParserStage::DeviceMeta
        } else {
            VideoParserStage::StreamMeta
        };
        Self {
            protocol: config.protocol,
            expect_device_meta: config.send_device_meta,
            expect_stream_meta: true,
            stage: initial_stage,
            buf: Vec::with_capacity(64 * 1024),
            read_pos: 0,
            device_name: String::new(),
            codec_id: "h264".to_owned(),
            codec_profile: "avc1.42e01f".to_owned(),
            width: 0,
            height: 0,
            latest_config: None,
        }
    }

    #[must_use]
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    #[must_use]
    pub fn codec_profile(&self) -> &str {
        &self.codec_profile
    }

    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[must_use]
    pub fn latest_config(&self) -> Option<&[u8]> {
        self.latest_config.as_deref()
    }

    fn available(&self) -> usize {
        self.buf.len().saturating_sub(self.read_pos)
    }

    fn slice(&self) -> &[u8] {
        &self.buf[self.read_pos..]
    }

    fn consume(&mut self, n: usize) {
        self.read_pos += n;
        if self.read_pos == self.buf.len() {
            self.buf.clear();
            self.read_pos = 0;
        } else if self.read_pos >= 64 * 1024 {
            self.buf.drain(..self.read_pos);
            self.read_pos = 0;
        }
    }

    /// Feeds raw TCP bytes and yields all complete parsed [`ScrcpyVideoEvent`]s.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<ScrcpyVideoEvent>, AndroidError> {
        if chunk.is_empty() {
            return Ok(Vec::new());
        }
        if self.stage == VideoParserStage::Failed {
            return Err(AndroidError::Protocol(
                "scrcpy video parser already entered failed state".to_owned(),
            ));
        }
        self.buf.extend_from_slice(chunk);
        let mut events = Vec::new();

        if self.stage == VideoParserStage::Dummy {
            if self.available() < 1 {
                return Ok(events);
            }
            self.consume(1);
            self.stage = if self.expect_device_meta {
                VideoParserStage::DeviceMeta
            } else if self.expect_stream_meta {
                VideoParserStage::StreamMeta
            } else {
                VideoParserStage::Packets
            };
        }

        if self.stage == VideoParserStage::DeviceMeta {
            if self.available() < 64 {
                return Ok(events);
            }
            let raw_name = &self.slice()[..64];
            let nul = raw_name.iter().position(|&b| b == 0).unwrap_or(64);
            self.device_name = String::from_utf8_lossy(&raw_name[..nul]).into_owned();
            self.consume(64);
            self.stage = if self.expect_stream_meta {
                VideoParserStage::StreamMeta
            } else {
                events.push(ScrcpyVideoEvent::Header {
                    device_name: self.device_name.clone(),
                    codec_id: self.codec_id.clone(),
                    initial_size: None,
                });
                VideoParserStage::Packets
            };
        }

        if self.stage == VideoParserStage::StreamMeta {
            let needed = match self.protocol {
                ScrcpyProtocolVersion::V4 => 4,
                ScrcpyProtocolVersion::V2V3 => 12,
            };
            if self.available() < needed {
                return Ok(events);
            }
            let hdr = self.slice();
            let codec_code = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            if codec_code == 0 || codec_code == 1 {
                self.consume(needed);
                self.stage = VideoParserStage::Failed;
                return Err(AndroidError::Protocol(format!(
                    "scrcpy device video stream disabled or encoder failed (code={codec_code})"
                )));
            }
            let codec_str = String::from_utf8_lossy(&hdr[0..4])
                .trim_end_matches('\0')
                .to_owned();

            let initial_size = if self.protocol == ScrcpyProtocolVersion::V2V3 {
                let w = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                let h = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
                (w > 0 && h > 0).then_some((w, h))
            } else {
                None
            };
            self.codec_id = codec_str;
            if let Some((w, h)) = initial_size {
                self.width = w;
                self.height = h;
            }
            self.consume(needed);
            self.stage = VideoParserStage::Packets;
            events.push(ScrcpyVideoEvent::Header {
                device_name: self.device_name.clone(),
                codec_id: self.codec_id.clone(),
                initial_size,
            });
        }

        if self.stage != VideoParserStage::Packets {
            return Ok(events);
        }

        while self.available() >= 12 {
            let hdr = self.slice();
            let pts_flags = u64::from_be_bytes([
                hdr[0], hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7],
            ]);
            let third_word = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);

            if self.protocol == ScrcpyProtocolVersion::V4
                && (pts_flags & PACKET_FLAG_SESSION) != 0
            {
                let flags_hi = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                let width = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                let height = third_word;
                self.consume(12);
                self.width = width;
                self.height = height;
                events.push(ScrcpyVideoEvent::SessionMeta {
                    width,
                    height,
                    is_client_resize: (flags_hi & 1) != 0,
                });
                continue;
            }

            let packet_size = third_word as usize;
            if packet_size > MAX_VIDEO_PACKET_BYTES {
                self.stage = VideoParserStage::Failed;
                return Err(AndroidError::Protocol(format!(
                    "scrcpy frame exceeded {MAX_VIDEO_PACKET_BYTES} B limit ({packet_size})"
                )));
            }
            if self.available() < 12 + packet_size {
                break;
            }
            let payload = self.slice()[12..12 + packet_size].to_vec();
            self.consume(12 + packet_size);

            let (is_config, is_keyframe, pts_us) = match self.protocol {
                ScrcpyProtocolVersion::V4 => (
                    (pts_flags & PACKET_FLAG_CONFIG) != 0,
                    (pts_flags & PACKET_FLAG_KEY_FRAME) != 0,
                    pts_flags & V4_PTS_MASK,
                ),
                ScrcpyProtocolVersion::V2V3 => (
                    (pts_flags & V2V3_FLAG_CONFIG) != 0,
                    (pts_flags & V2V3_FLAG_KEY_FRAME) != 0,
                    pts_flags & V2V3_PTS_MASK,
                ),
            };

            if is_config {
                self.codec_profile = extract_avc_codec_profile(&payload);
                self.latest_config = Some(payload.clone());
                events.push(ScrcpyVideoEvent::Config {
                    codec_profile: self.codec_profile.clone(),
                    data: payload,
                });
                continue;
            }

            let data = if is_keyframe
                && let Some(cfg) = self.latest_config.as_deref()
                && !has_sps_nalu(&payload)
            {
                let mut combined = Vec::with_capacity(cfg.len() + payload.len());
                combined.extend_from_slice(cfg);
                combined.extend_from_slice(&payload);
                combined
            } else {
                payload
            };

            events.push(ScrcpyVideoEvent::Frame {
                is_keyframe,
                pts_us,
                width: self.width,
                height: self.height,
                codec_profile: self.codec_profile.clone(),
                data,
            });
        }

        Ok(events)
    }
}

/// Device->client control message parsed from the scrcpy v4 control socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScrcpyDeviceMessage {
    Clipboard(String),
    AckClipboard(u64),
    UhidOutput { id: u16, data: Vec<u8> },
}

/// Incremental parser for scrcpy v4 device->client control socket messages
/// (`kiki-phone/lib/scrcpy-stream.mjs:360-426`).
#[derive(Debug)]
pub struct ScrcpyDeviceMessageParser {
    expect_dummy_byte: bool,
    failed: bool,
    buf: Vec<u8>,
    read_pos: usize,
}

impl ScrcpyDeviceMessageParser {
    #[must_use]
    pub fn new(expect_dummy_byte: bool) -> Self {
        Self {
            expect_dummy_byte,
            failed: false,
            buf: Vec::with_capacity(4096),
            read_pos: 0,
        }
    }

    fn available(&self) -> usize {
        self.buf.len().saturating_sub(self.read_pos)
    }

    fn slice(&self) -> &[u8] {
        &self.buf[self.read_pos..]
    }

    fn consume(&mut self, n: usize) {
        self.read_pos += n;
        if self.read_pos == self.buf.len() {
            self.buf.clear();
            self.read_pos = 0;
        } else if self.read_pos >= 16 * 1024 {
            self.buf.drain(..self.read_pos);
            self.read_pos = 0;
        }
    }

    /// Feeds raw control-socket bytes and returns all complete parsed [`ScrcpyDeviceMessage`]s.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<ScrcpyDeviceMessage>, AndroidError> {
        if chunk.is_empty() {
            return Ok(Vec::new());
        }
        if self.failed {
            return Err(AndroidError::Protocol(
                "scrcpy device message parser already failed".to_owned(),
            ));
        }
        self.buf.extend_from_slice(chunk);
        let mut events = Vec::new();

        if self.expect_dummy_byte {
            if self.available() < 1 {
                return Ok(events);
            }
            self.consume(1);
            self.expect_dummy_byte = false;
        }

        while self.available() >= 1 {
            let msg_type = self.slice()[0];
            if msg_type == DeviceMsgType::Clipboard as u8 {
                if self.available() < 5 {
                    break;
                }
                let hdr = self.slice();
                let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                if len > MAX_DEVICE_CLIPBOARD_BYTES {
                    self.failed = true;
                    return Err(AndroidError::Protocol(format!(
                        "scrcpy clipboard message exceeded limit ({len})"
                    )));
                }
                if self.available() < 5 + len {
                    break;
                }
                let text = String::from_utf8_lossy(&self.slice()[5..5 + len]).into_owned();
                self.consume(5 + len);
                events.push(ScrcpyDeviceMessage::Clipboard(text));
                continue;
            }

            if msg_type == DeviceMsgType::AckClipboard as u8 {
                if self.available() < 9 {
                    break;
                }
                let hdr = self.slice();
                let seq = u64::from_be_bytes([
                    hdr[1], hdr[2], hdr[3], hdr[4], hdr[5], hdr[6], hdr[7], hdr[8],
                ]);
                self.consume(9);
                events.push(ScrcpyDeviceMessage::AckClipboard(seq));
                continue;
            }

            if msg_type == DeviceMsgType::UhidOutput as u8 {
                if self.available() < 5 {
                    break;
                }
                let hdr = self.slice();
                let id = u16::from_be_bytes([hdr[1], hdr[2]]);
                let size = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
                if self.available() < 5 + size {
                    break;
                }
                let data = self.slice()[5..5 + size].to_vec();
                self.consume(5 + size);
                events.push(ScrcpyDeviceMessage::UhidOutput { id, data });
                continue;
            }

            self.failed = true;
            return Err(AndroidError::Protocol(format!(
                "unknown scrcpy device message type: {msg_type}"
            )));
        }

        Ok(events)
    }
}
