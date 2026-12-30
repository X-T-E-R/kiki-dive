//! Native Rust WebRTC peer session, OpenH264/Opus frame encoders, and the
//! isolated `cua-skydive-rtc` worker process transport.
//!
//! The worker binary speaks a length-prefixed binary protocol on stdin and one
//! JSON event per line on stdout:
//! - stdin packet `[0x00, b'F', b'F', b'R']` + 16-byte header + raw RGB24/I420 frame
//! - stdin packet `[0x00, b'F', b'F', b'K']` repeat the last frame
//! - stdin packet `[0x00, b'F', b'F', b'A']` + BE u32 sample count + LE i16 PCM
//! - any other stdin packet is UTF-8 JSON control (`config`, `answer`, `dc_send`,
//!   `dc_flush`, `keyframe`, `stats_request`, `close`).
//!
//! [`NativePeerSession`] exposes the same [`SkydiveRtcTransport`] contract
//! in-process without spawning a child, so both paths share identical
//! [`NativeRtcSession`] codec and SCTP behavior.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile};
use openh264::formats::{RgbSliceU8, YUVBuffer, YUVSlices};
use opus::{Application, Bitrate, Channels, Encoder as OpusRawEncoder};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::{API, APIBuilder};
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::dtls_transport::dtls_transport_state::RTCDtlsTransportState;
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::sctp_transport::sctp_transport_state::RTCSctpTransportState;
use webrtc::track::track_local::TrackLocal;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

use super::official_dll::is_valid_audio_sample_count;
use super::{
    HANDSHAKE_DIAGNOSTICS_REFRESH_TIMEOUT, RtcHandshakeDiagnostics, RtcTrackSelection,
    RtcTransportConfig, SkydiveRtcTransport, TransportError, TransportEvent, TransportFuture,
    TransportStats, VideoPixelFormat, normalize_inbound_event_type, summarize_sdp_candidates,
};

/// 4-byte magic prefix for raw uncompressed video frames (`\x00FFR`).
pub const RAW_FRAME_MAGIC: [u8; 4] = [0x00, b'F', b'F', b'R'];
/// 4-byte magic prefix for repeat-frame markers (`\x00FFK`).
pub const REPEAT_FRAME_MAGIC: [u8; 4] = [0x00, b'F', b'F', b'K'];
/// 4-byte magic prefix for PCM audio packets (`\x00FFA`).
pub const AUDIO_FRAME_MAGIC: [u8; 4] = [0x00, b'F', b'F', b'A'];
/// Length of the raw video frame header.
pub const RAW_FRAME_HEADER_LEN: usize = 16;
/// Maximum length-prefixed packet between parent and worker.
pub const MAX_MEDIA_PACKET_SIZE: usize = 24 * 1024 * 1024;
/// Worker binary name resolved next to the current executable.
pub const WORKER_BINARY_NAME: &str = "cua-skydive-rtc";
/// Subcommand argument used by single-binary installs (`kikidive`).
pub const WORKER_BOOTSTRAP_ARG: &str = "__skydive-rtc-worker";

/// Minimal OS environment variables passed through to the isolated worker.
pub const WORKER_ENV_ALLOWLIST_WINDOWS: &[&str] = &[
    "SYSTEMROOT",
    "WINDIR",
    "SYSTEMDRIVE",
    "COMSPEC",
    "TEMP",
    "TMP",
    "PATH",
];
/// Unix allowlist (`HOME` is kept for runtime loader configuration only).
pub const WORKER_ENV_ALLOWLIST_UNIX: &[&str] = &["PATH", "TMPDIR", "HOME"];

/// Environment allowlist for the credential-free worker process.
#[must_use]
pub fn worker_env_allowlist() -> &'static [&'static str] {
    if cfg!(windows) {
        WORKER_ENV_ALLOWLIST_WINDOWS
    } else {
        WORKER_ENV_ALLOWLIST_UNIX
    }
}

const AUDIO_PACKET_HEADER_LEN: usize = 8;
const OPUS_MAX_PACKET_BYTES: usize = 4_000;

fn lock_or_poison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn webrtc_err(err: impl std::fmt::Display) -> TransportError {
    TransportError::WebRtc(err.to_string())
}

// -------------------------------------------------------------------------
// Wire framing
// -------------------------------------------------------------------------

/// Builds the 16-byte raw video frame header:
/// `[0..4]` magic, `[4]` format tag, `[5..8]` reserved zeros,
/// `[8..12]` width BE u32, `[12..16]` height BE u32.
#[must_use]
pub fn encode_raw_frame_header(
    format: VideoPixelFormat,
    width: u32,
    height: u32,
) -> [u8; RAW_FRAME_HEADER_LEN] {
    let mut header = [0u8; RAW_FRAME_HEADER_LEN];
    header[..4].copy_from_slice(&RAW_FRAME_MAGIC);
    header[4] = format.tag();
    header[8..12].copy_from_slice(&width.to_be_bytes());
    header[12..16].copy_from_slice(&height.to_be_bytes());
    header
}

/// Parses and validates a raw frame packet, returning its pixel payload.
pub fn parse_raw_frame(
    packet: &[u8],
) -> Result<(VideoPixelFormat, u32, u32, &[u8]), TransportError> {
    if packet.len() < RAW_FRAME_HEADER_LEN {
        return Err(TransportError::Media("truncated raw frame header".into()));
    }
    if packet[..4] != RAW_FRAME_MAGIC {
        return Err(TransportError::Media("invalid raw frame magic".into()));
    }
    let format = VideoPixelFormat::from_tag(packet[4]).ok_or_else(|| {
        TransportError::Media(format!("unsupported raw frame format tag {}", packet[4]))
    })?;
    if packet[5..8] != [0, 0, 0] {
        return Err(TransportError::Media(
            "non-zero reserved bytes in raw frame header".into(),
        ));
    }
    let width = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
    let height = u32::from_be_bytes([packet[12], packet[13], packet[14], packet[15]]);
    let expected = format.payload_len(width, height)?;
    let data = &packet[RAW_FRAME_HEADER_LEN..];
    if data.len() != expected {
        return Err(TransportError::Media(format!(
            "raw frame payload size mismatch: got {}, expected {expected}",
            data.len()
        )));
    }
    Ok((format, width, height, data))
}

/// Classified parent-to-worker stdin packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerPacket<'a> {
    /// Raw video frame packet.
    Raw {
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: &'a [u8],
    },
    /// Repeat-last-frame marker.
    Repeat,
    /// UTF-8 JSON control message.
    Json(&'a [u8]),
    /// Audio packet including its magic/header.
    Audio(&'a [u8]),
}

/// Classifies a length-prefixed parent-to-worker stdin payload.
pub fn classify_worker_packet(packet: &[u8]) -> Result<WorkerPacket<'_>, TransportError> {
    if packet.starts_with(&RAW_FRAME_MAGIC) {
        let (format, width, height, data) = parse_raw_frame(packet)?;
        Ok(WorkerPacket::Raw {
            format,
            width,
            height,
            data,
        })
    } else if packet.starts_with(&REPEAT_FRAME_MAGIC) {
        if packet.len() != REPEAT_FRAME_MAGIC.len() {
            return Err(TransportError::Media(
                "unexpected trailing bytes in repeat frame packet".into(),
            ));
        }
        Ok(WorkerPacket::Repeat)
    } else if packet.starts_with(&AUDIO_FRAME_MAGIC) {
        Ok(WorkerPacket::Audio(packet))
    } else {
        Ok(WorkerPacket::Json(packet))
    }
}

/// Encodes a PCM16 packet: magic + BE u32 sample count + LE i16 samples.
pub fn encode_audio_packet(samples: &[i16]) -> Result<Vec<u8>, TransportError> {
    if !is_valid_audio_sample_count(samples.len()) {
        return Err(TransportError::InvalidConfig(format!(
            "audio sample count {} must be a multiple of 960 in 960..=9600",
            samples.len()
        )));
    }
    let count = u32::try_from(samples.len())
        .map_err(|_| TransportError::InvalidConfig("audio sample count overflow".into()))?;
    let mut out = Vec::with_capacity(AUDIO_PACKET_HEADER_LEN + samples.len() * 2);
    out.extend_from_slice(&AUDIO_FRAME_MAGIC);
    out.extend_from_slice(&count.to_be_bytes());
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(out)
}

/// Parses a PCM16 audio packet produced by [`encode_audio_packet`].
pub fn parse_audio_packet(packet: &[u8]) -> Result<Vec<i16>, TransportError> {
    if packet.len() < AUDIO_PACKET_HEADER_LEN || !packet.starts_with(&AUDIO_FRAME_MAGIC) {
        return Err(TransportError::Media("invalid audio packet".into()));
    }
    let count = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]) as usize;
    if !is_valid_audio_sample_count(count) {
        return Err(TransportError::Media(format!(
            "invalid audio sample count {count}"
        )));
    }
    let expected = AUDIO_PACKET_HEADER_LEN + count * 2;
    if packet.len() != expected {
        return Err(TransportError::Media(format!(
            "audio packet size mismatch: got {}, expected {expected}",
            packet.len()
        )));
    }
    let mut samples = Vec::with_capacity(count);
    let (chunks, _) = packet[AUDIO_PACKET_HEADER_LEN..].as_chunks::<2>();
    for chunk in chunks {
        samples.push(i16::from_le_bytes(*chunk));
    }
    Ok(samples)
}

// -------------------------------------------------------------------------
// Worker events
// -------------------------------------------------------------------------

/// Event lines emitted by the worker process (and reused in-process).
#[derive(Clone, Debug, PartialEq)]
pub enum WorkerEvent {
    Offer { sdp: String },
    IceState(String),
    HandshakeState(RtcHandshakeDiagnostics),
    DataChannelOpen,
    DataChannelClosed,
    DataMessage(String),
    Stats(TransportStats),
    VideoDelivered { frames_sent: u64 },
    Log(String),
    Fatal(String),
    /// Read-only diagnostic: names (never values) of environment variables visible
    /// to the isolated worker process.
    EnvProbe { names: Vec<String> },
    /// Real completion receipt for one `answer` / `dc_send` control request.
    ControlAck {
        req_id: u64,
        ok: bool,
        error: Option<String>,
    },
}

impl WorkerEvent {
    /// Serializes this event into the one-line JSON protocol emitted on stdout.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Offer { sdp } => json!({ "kind": "offer", "sdp": sdp }),
            Self::IceState(state) => json!({ "kind": "ice_state", "state": state }),
            Self::HandshakeState(diag) => json!({
                "kind": "handshake_state",
                "diagnostics": diag,
            }),
            Self::DataChannelOpen => json!({ "kind": "dc_open" }),
            Self::DataChannelClosed => json!({ "kind": "dc_closed" }),
            Self::DataMessage(raw) => json!({ "kind": "dc_recv", "raw": raw }),
            Self::Stats(stats) => json!({
                "kind": "stats",
                "bytes_sent": stats.bytes_sent,
                "frames_sent": stats.frames_sent,
                "packets_sent": stats.packets_sent,
                "rtt_ms": stats.rtt_ms,
                "audio_frames_sent": stats.audio_frames_sent,
                "data_messages_sent": stats.data_messages_sent,
                "data_messages_received": stats.data_messages_received,
            }),
            Self::VideoDelivered { frames_sent } => json!({
                "kind": "video_delivered",
                "frames_sent": frames_sent,
            }),
            Self::Log(message) => json!({ "kind": "log", "message": message }),
            Self::Fatal(message) => json!({ "kind": "fatal", "message": message }),
            Self::EnvProbe { names } => json!({ "kind": "env_probe", "names": names }),
            Self::ControlAck { req_id, ok, error } => json!({
                "kind": "control_ack",
                "req_id": req_id,
                "ok": ok,
                "error": error,
            }),
        }
    }

    /// Parses a worker stdout JSON line.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        match value.get("kind")?.as_str()? {
            "offer" => Some(Self::Offer {
                sdp: value.get("sdp")?.as_str()?.to_owned(),
            }),
            "ice_state" => Some(Self::IceState(
                value.get("state")?.as_str()?.to_owned(),
            )),
            "handshake_state" => {
                let diag: RtcHandshakeDiagnostics =
                    serde_json::from_value(value.get("diagnostics")?.clone()).ok()?;
                Some(Self::HandshakeState(diag))
            }
            "dc_open" => Some(Self::DataChannelOpen),
            "dc_closed" => Some(Self::DataChannelClosed),
            "dc_recv" => Some(Self::DataMessage(value.get("raw")?.as_str()?.to_owned())),
            "stats" => Some(Self::Stats(TransportStats {
                bytes_sent: value.get("bytes_sent").and_then(Value::as_u64).unwrap_or(0),
                frames_sent: value.get("frames_sent").and_then(Value::as_u64).unwrap_or(0),
                packets_sent: value.get("packets_sent").and_then(Value::as_u64).unwrap_or(0),
                rtt_ms: value.get("rtt_ms").and_then(Value::as_f64).unwrap_or(0.0),
                audio_frames_sent: value
                    .get("audio_frames_sent")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                data_messages_sent: value
                    .get("data_messages_sent")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                data_messages_received: value
                    .get("data_messages_received")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            })),
            "video_delivered" => Some(Self::VideoDelivered {
                frames_sent: value.get("frames_sent").and_then(Value::as_u64).unwrap_or(0),
            }),
            "log" => Some(Self::Log(
                value.get("message")?.as_str()?.to_owned(),
            )),
            "fatal" => Some(Self::Fatal(
                value.get("message")?.as_str()?.to_owned(),
            )),
            "env_probe" => {
                let names = value
                    .get("names")?
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                Some(Self::EnvProbe { names })
            }
            "control_ack" => Some(Self::ControlAck {
                req_id: value.get("req_id")?.as_u64()?,
                ok: value.get("ok")?.as_bool()?,
                error: value.get("error").and_then(Value::as_str).map(str::to_owned),
            }),
            _ => None,
        }
    }
}

fn worker_event_to_transport(event: WorkerEvent) -> Option<WorkerMessage> {
    match event {
        WorkerEvent::Offer { sdp } => Some(WorkerMessage::Offer(sdp)),
        WorkerEvent::DataMessage(raw) => {
            Some(WorkerMessage::Event(TransportEvent::DataMessage(raw)))
        }
        WorkerEvent::DataChannelOpen => {
            Some(WorkerMessage::Event(TransportEvent::DataChannelOpen))
        }
        WorkerEvent::DataChannelClosed => {
            Some(WorkerMessage::Event(TransportEvent::DataChannelClosed))
        }
        WorkerEvent::IceState(state) => {
            Some(WorkerMessage::Event(TransportEvent::IceState(state)))
        }
        WorkerEvent::HandshakeState(diag) => Some(WorkerMessage::Event(
            TransportEvent::HandshakeDiagnostics(diag),
        )),
        WorkerEvent::Stats(stats) => Some(WorkerMessage::Event(TransportEvent::Stats(stats))),
        WorkerEvent::VideoDelivered { frames_sent } => Some(WorkerMessage::Event(
            TransportEvent::VideoDelivered { frames_sent },
        )),
        WorkerEvent::Log(message) => Some(WorkerMessage::Event(TransportEvent::Log(message))),
        WorkerEvent::Fatal(message) => Some(WorkerMessage::Event(TransportEvent::Closed(message))),
        WorkerEvent::EnvProbe { .. } | WorkerEvent::ControlAck { .. } => None,
    }
}

// -------------------------------------------------------------------------
// Codec configuration & encoders
// -------------------------------------------------------------------------

/// Media encoder parameters for the native Rust RTC stack.
#[derive(Clone, Debug)]
pub struct NativeRtcConfig {
    pub video_bitrate_bps: u32,
    pub video_max_fps: f64,
    pub video_intra_frame_period: u32,
    pub opus_bitrate_bps: i32,
}

impl Default for NativeRtcConfig {
    fn default() -> Self {
        Self {
            video_bitrate_bps: 3_000_000,
            video_max_fps: 15.0,
            video_intra_frame_period: 20,
            opus_bitrate_bps: 32_000,
        }
    }
}

impl NativeRtcConfig {
    /// Derives encoder settings from a transport configuration.
    #[must_use]
    pub fn from_transport_config(config: &RtcTransportConfig) -> Self {
        Self {
            video_bitrate_bps: config.video_bitrate_bps,
            video_max_fps: config.video_max_fps,
            video_intra_frame_period: config.video_intra_frame_period,
            opus_bitrate_bps: config.opus_bitrate_bps,
        }
    }

    /// Tolerantly reads encoder settings from a worker `config` JSON message.
    /// Explicit `0` for `video_bitrate_bps` selects dynamic auto bitrate.
    #[must_use]
    pub fn from_worker_config(value: &Value) -> Self {
        let mut config = Self::default();
        if let Some(v) = value.get("video_bitrate_bps").and_then(Value::as_u64) {
            config.video_bitrate_bps = u32::try_from(v).unwrap_or(u32::MAX);
        }
        if let Some(v) = value.get("video_max_fps").and_then(Value::as_f64) {
            if v.is_finite() && v > 0.0 {
                config.video_max_fps = v;
            }
        }
        if let Some(v) = value.get("video_intra_frame_period").and_then(Value::as_u64) {
            if v > 0 {
                config.video_intra_frame_period = u32::try_from(v.min(1_000)).unwrap_or(1_000);
            }
        }
        if let Some(v) = value.get("opus_bitrate_bps").and_then(Value::as_i64) {
            if (6_000..=510_000).contains(&v) {
                config.opus_bitrate_bps = i32::try_from(v).unwrap_or(32_000);
            }
        }
        config
    }
}

#[derive(Clone)]
struct CachedFrame {
    format: VideoPixelFormat,
    width: u32,
    height: u32,
    data: Vec<u8>,
}

fn split_i420(data: &[u8], width: usize, height: usize) -> (&[u8], &[u8], &[u8]) {
    let y_len = width * height;
    let uv_len = y_len / 4;
    let (y, rest) = data.split_at(y_len);
    let (u, v) = rest.split_at(uv_len);
    (&y[..y_len], &u[..uv_len], &v[..uv_len])
}

/// Checks whether Annex-B H.264 bytes contain an IDR slice (NAL type 5).
#[must_use]
pub fn h264_contains_idr(data: &[u8]) -> bool {
    let mut index = 0usize;
    while index + 3 < data.len() {
        if data[index] == 0 && data[index + 1] == 0 {
            if data[index + 2] == 1 {
                let nal_index = index + 3;
                if nal_index < data.len() && data[nal_index] & 0x1f == 5 {
                    return true;
                }
                index = nal_index;
                continue;
            }
            if data[index + 2] == 0 && index + 4 < data.len() && data[index + 3] == 1 {
                let nal_index = index + 4;
                if data[nal_index] & 0x1f == 5 {
                    return true;
                }
                index = nal_index;
                continue;
            }
        }
        index += 1;
    }
    false
}

/// Computes a dynamic H.264 target bitrate from real frame dimensions and FPS
/// when `video_bitrate_bps == 0` (auto mode), avoiding a static 3 Mbps constant.
#[must_use]
pub fn resolve_auto_video_bitrate_bps(width: u32, height: u32, fps: f64) -> u32 {
    let w = f64::from(width.max(2));
    let h = f64::from(height.max(2));
    let rate = if fps.is_finite() && fps > 0.0 { fps } else { 15.0 };
    // ~0.10 bits per pixel suits desktop screen content across 360p..4K and 1..60 fps.
    let estimated = (w * h * rate * 0.10).round();
    (estimated as u64).clamp(200_000, 20_000_000) as u32
}

/// OpenH264 Baseline encoder with cached RGB->YUV conversion buffer.
pub struct H264FrameEncoder {
    encoder: Encoder,
    configured_bitrate_bps: u32,
    effective_bitrate_bps: u32,
    fps: f64,
    intra_frames: u32,
    encoder_dims: Option<(u32, u32)>,
    last_frame: Option<CachedFrame>,
    yuv_cache: Option<YUVBuffer>,
    yuv_dims: (usize, usize),
    force_keyframe: bool,
}

impl H264FrameEncoder {
    fn build_openh264_encoder(
        target_bps: u32,
        fps: f64,
        intra_frames: u32,
    ) -> Result<Encoder, TransportError> {
        let encoder_config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(target_bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .profile(Profile::Baseline)
            .intra_frame_period(IntraFramePeriod::from_num_frames(intra_frames))
            .skip_frames(true);
        Encoder::with_api_config(OpenH264API::from_source(), encoder_config)
            .map_err(|err| TransportError::Media(format!("openh264 encoder init failed: {err}")))
    }

    /// Creates an OpenH264 Baseline encoder. When `config.video_bitrate_bps == 0`,
    /// the target bitrate adapts dynamically to actual ingested frame dimensions and FPS.
    pub fn new(config: &NativeRtcConfig) -> Result<Self, TransportError> {
        let fps = if config.video_max_fps.is_finite() && config.video_max_fps > 0.0 {
            config.video_max_fps
        } else {
            15.0
        };
        let intra_frames = config.video_intra_frame_period.max(1);
        let initial_bps = if config.video_bitrate_bps == 0 {
            resolve_auto_video_bitrate_bps(1280, 720, fps)
        } else {
            config.video_bitrate_bps.max(100_000)
        };
        let encoder = Self::build_openh264_encoder(initial_bps, fps, intra_frames)?;
        Ok(Self {
            encoder,
            configured_bitrate_bps: config.video_bitrate_bps,
            effective_bitrate_bps: initial_bps,
            fps,
            intra_frames,
            encoder_dims: None,
            last_frame: None,
            yuv_cache: None,
            yuv_dims: (0, 0),
            force_keyframe: true,
        })
    }

    /// Returns the currently active target bitrate configured on the OpenH264 encoder.
    #[must_use]
    pub fn effective_bitrate_bps(&self) -> u32 {
        self.effective_bitrate_bps
    }

    fn validate_frame(
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<(), TransportError> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(TransportError::InvalidConfig(format!(
                "video dimensions must be positive and even, got {width}x{height}"
            )));
        }
        let expected = format.payload_len(width, height)?;
        if data.len() != expected {
            return Err(TransportError::Media(format!(
                "raw frame payload size mismatch: got {}, expected {expected}",
                data.len()
            )));
        }
        Ok(())
    }

    /// Validates and caches a raw frame without encoding it yet.
    pub fn ingest(
        &mut self,
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<(), TransportError> {
        Self::validate_frame(format, width, height, data)?;
        self.last_frame = Some(CachedFrame {
            format,
            width,
            height,
            data: data.to_vec(),
        });
        Ok(())
    }

    /// Validates, caches, and immediately encodes one raw frame.
    pub fn encode_frame(
        &mut self,
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<Vec<u8>, TransportError> {
        self.ingest(format, width, height, data)?;
        self.encode_cached()
    }

    /// Re-encodes the last ingested frame.
    pub fn encode_repeat(&mut self) -> Result<Vec<u8>, TransportError> {
        self.encode_cached()
    }

    /// Forces the next encoded frame to be an IDR keyframe.
    pub fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    /// Returns the dimensions of the last ingested frame, if any.
    #[must_use]
    pub fn last_dimensions(&self) -> Option<(u32, u32)> {
        self.last_frame.as_ref().map(|f| (f.width, f.height))
    }

    fn encode_cached(&mut self) -> Result<Vec<u8>, TransportError> {
        if self.configured_bitrate_bps == 0
            && let Some(ref frame) = self.last_frame
            && self.encoder_dims != Some((frame.width, frame.height))
        {
            let auto_bps = resolve_auto_video_bitrate_bps(frame.width, frame.height, self.fps);
            if auto_bps != self.effective_bitrate_bps || self.encoder_dims.is_none() {
                self.encoder =
                    Self::build_openh264_encoder(auto_bps, self.fps, self.intra_frames)?;
                self.effective_bitrate_bps = auto_bps;
                self.force_keyframe = true;
            }
            self.encoder_dims = Some((frame.width, frame.height));
        }
        let Self {
            encoder,
            last_frame,
            yuv_cache,
            yuv_dims,
            force_keyframe,
            ..
        } = self;
        let frame = last_frame
            .as_ref()
            .ok_or_else(|| TransportError::Media("no video frame has been ingested".into()))?;
        let width = frame.width as usize;
        let height = frame.height as usize;
        if *force_keyframe {
            encoder.force_intra_frame();
            *force_keyframe = false;
        }
        let encoded = match frame.format {
            VideoPixelFormat::Rgb24 => {
                let rgb = RgbSliceU8::new(&frame.data, (width, height));
                if yuv_cache.is_none() || *yuv_dims != (width, height) {
                    *yuv_cache = Some(YUVBuffer::from_rgb8_source(rgb));
                    *yuv_dims = (width, height);
                } else if let Some(buffer) = yuv_cache.as_mut() {
                    buffer.read_rgb8(rgb);
                }
                let buffer = yuv_cache
                    .as_ref()
                    .ok_or_else(|| TransportError::Media("YUV cache missing".into()))?;
                encoder.encode(buffer)
            }
            VideoPixelFormat::I420 => {
                let (y, u, v) = split_i420(&frame.data, width, height);
                let slices = YUVSlices::new((y, u, v), (width, height), (width, width / 2, width / 2));
                encoder.encode(&slices)
            }
        }
        .map_err(|err| TransportError::Media(format!("H.264 encode failed: {err}")))?;
        Ok(encoded.to_vec())
    }
}

/// Opus 48 kHz mono encoder producing 20 ms (960-sample) packets.
pub struct OpusFrameEncoder {
    encoder: OpusRawEncoder,
}

impl OpusFrameEncoder {
    /// Creates an Opus encoder for 48 kHz mono voice at `bitrate_bps`.
    pub fn new(bitrate_bps: i32) -> Result<Self, TransportError> {
        let mut encoder = OpusRawEncoder::new(48_000, Channels::Mono, Application::Voip)
            .map_err(|err| TransportError::Media(format!("opus encoder init failed: {err}")))?;
        let bitrate = bitrate_bps.clamp(6_000, 510_000);
        encoder
            .set_bitrate(Bitrate::Bits(bitrate))
            .map_err(|err| TransportError::Media(format!("opus bitrate failed: {err}")))?;
        Ok(Self { encoder })
    }

    /// Encodes 960..=9600 mono samples (multiple of 960) into Opus packets.
    pub fn encode(&mut self, samples: &[i16]) -> Result<Vec<Vec<u8>>, TransportError> {
        if !is_valid_audio_sample_count(samples.len()) {
            return Err(TransportError::InvalidConfig(format!(
                "audio sample count {} must be a multiple of 960 in 960..=9600",
                samples.len()
            )));
        }
        let mut packets = Vec::with_capacity(samples.len() / 960);
        let (chunks, _) = samples.as_chunks::<960>();
        for chunk in chunks {
            let packet = self
                .encoder
                .encode_vec(chunk, OPUS_MAX_PACKET_BYTES)
                .map_err(|err| TransportError::Media(format!("opus encode failed: {err}")))?;
            packets.push(packet);
        }
        Ok(packets)
    }
}

// -------------------------------------------------------------------------
// Native WebRTC peer session
// -------------------------------------------------------------------------

fn ice_state_label(state: RTCIceConnectionState) -> Option<&'static str> {
    match state {
        RTCIceConnectionState::New => Some("new"),
        RTCIceConnectionState::Checking => Some("checking"),
        RTCIceConnectionState::Connected => Some("connected"),
        RTCIceConnectionState::Completed => Some("completed"),
        RTCIceConnectionState::Disconnected => Some("disconnected"),
        RTCIceConnectionState::Failed => Some("failed"),
        RTCIceConnectionState::Closed => Some("closed"),
        _ => None,
    }
}

fn ice_state_str(state: RTCIceConnectionState) -> &'static str {
    ice_state_label(state).unwrap_or("unspecified")
}

fn pc_state_str(state: RTCPeerConnectionState) -> &'static str {
    match state {
        RTCPeerConnectionState::New => "new",
        RTCPeerConnectionState::Connecting => "connecting",
        RTCPeerConnectionState::Connected => "connected",
        RTCPeerConnectionState::Disconnected => "disconnected",
        RTCPeerConnectionState::Failed => "failed",
        RTCPeerConnectionState::Closed => "closed",
        _ => "unspecified",
    }
}

fn dtls_state_str(state: RTCDtlsTransportState) -> &'static str {
    match state {
        RTCDtlsTransportState::New => "new",
        RTCDtlsTransportState::Connecting => "connecting",
        RTCDtlsTransportState::Connected => "connected",
        RTCDtlsTransportState::Closed => "closed",
        RTCDtlsTransportState::Failed => "failed",
        _ => "unspecified",
    }
}

fn sctp_state_str(state: RTCSctpTransportState) -> &'static str {
    match state {
        RTCSctpTransportState::Connecting => "connecting",
        RTCSctpTransportState::Connected => "connected",
        RTCSctpTransportState::Closed => "closed",
        _ => "new",
    }
}

fn dc_state_str(state: RTCDataChannelState) -> &'static str {
    match state {
        RTCDataChannelState::Connecting => "connecting",
        RTCDataChannelState::Open => "open",
        RTCDataChannelState::Closing => "closing",
        RTCDataChannelState::Closed => "closed",
        _ => "unspecified",
    }
}

fn extract_inbound_event_type(raw: &str) -> Option<String> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let raw_type = value.get("type").and_then(Value::as_str)?;
    normalize_inbound_event_type(raw_type)
}

fn elapsed_ms_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn sample_handshake_snapshot_async(
    pc: &RTCPeerConnection,
    dc: &webrtc::data_channel::RTCDataChannel,
    started_at: Instant,
    shared: &Mutex<RtcHandshakeDiagnostics>,
    stage_override: Option<&str>,
    ice_override: Option<RTCIceConnectionState>,
    pc_override: Option<RTCPeerConnectionState>,
    dc_override: Option<RTCDataChannelState>,
) -> RtcHandshakeDiagnostics {
    let dtls = pc.dtls_transport();
    let sctp = pc.sctp();
    let ice_selected_pair = dtls
        .ice_transport()
        .get_selected_candidate_pair()
        .await
        .is_some();
    let ice_label = ice_state_str(ice_override.unwrap_or_else(|| pc.ice_connection_state()));
    let pc_label = pc_state_str(pc_override.unwrap_or_else(|| pc.connection_state()));
    let dtls_label = dtls_state_str(dtls.state());
    let sctp_label = sctp_state_str(sctp.state());
    let dc_label = dc_state_str(dc_override.unwrap_or_else(|| dc.ready_state()));
    let elapsed_ms = elapsed_ms_since(started_at);

    let mut guard = lock_or_poison(shared);
    guard.ice_connection_state = ice_label.to_owned();
    guard.peer_connection_state = pc_label.to_owned();
    guard.dtls_state = dtls_label.to_owned();
    guard.sctp_state = sctp_label.to_owned();
    guard.data_channel_ready_state = dc_label.to_owned();
    guard.ice_selected_pair = ice_selected_pair;
    guard.elapsed_ms = elapsed_ms;
    if let Some(stage) = stage_override {
        guard.last_stage = stage.to_owned();
    }
    guard.clone()
}

async fn add_track(
    pc: &RTCPeerConnection,
    codec: RTCRtpCodecCapability,
    id: &str,
    stream_id: &str,
    direction: RTCRtpTransceiverDirection,
) -> Result<Arc<TrackLocalStaticSample>, TransportError> {
    let track = Arc::new(TrackLocalStaticSample::new(
        codec,
        id.to_owned(),
        stream_id.to_owned(),
    ));
    let track_arc: Arc<TrackLocalStaticSample> = Arc::clone(&track);
    let track_dyn: Arc<dyn TrackLocal + Send + Sync> = track_arc;
    let transceiver = pc
        .add_transceiver_from_track(
            track_dyn,
            Some(RTCRtpTransceiverInit {
                direction,
                send_encodings: vec![],
            }),
        )
        .await
        .map_err(webrtc_err)?;
    let sender = transceiver.sender().await;
    tokio::spawn(async move { while sender.read_rtcp().await.is_ok() {} });
    Ok(track)
}

fn build_rtc_api() -> Result<(API, RTCRtpCodecCapability, RTCRtpCodecCapability), TransportError> {
    let mut media = MediaEngine::default();
    // RFC 7587 requires SDP rtpmap `opus/48000/2` even when encoding mono PCM
    // (matches freefall/src/bin/freefall-rtc/main.rs:461-467).
    let opus = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_OPUS.into(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
        ..Default::default()
    };
    let h264 = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_H264.into(),
        clock_rate: 90_000,
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
            .into(),
        ..Default::default()
    };
    for (kind, payload_type, capability) in [
        (RTPCodecType::Audio, 111, opus.clone()),
        (RTPCodecType::Video, 102, h264.clone()),
    ] {
        media
            .register_codec(
                RTCRtpCodecParameters {
                    capability,
                    payload_type,
                    ..Default::default()
                },
                kind,
            )
            .map_err(webrtc_err)?;
    }
    let registry = register_default_interceptors(Registry::new(), &mut media).map_err(webrtc_err)?;
    let api = APIBuilder::new()
        .with_media_engine(media)
        .with_setting_engine(SettingEngine::default())
        .with_interceptor_registry(registry)
        .build();
    Ok((api, opus, h264))
}

/// In-process WebRTC session (also embedded by the `cua-skydive-rtc` worker).
pub struct NativeRtcSession {
    pc: Arc<RTCPeerConnection>,
    video_track: Arc<TrackLocalStaticSample>,
    audio_track: Arc<TrackLocalStaticSample>,
    dc: Arc<webrtc::data_channel::RTCDataChannel>,
    encoder: Mutex<H264FrameEncoder>,
    opus: Mutex<OpusFrameEncoder>,
    last_frame_at: Mutex<Option<Instant>>,
    stats: Mutex<TransportStats>,
    started_at: Instant,
    handshake: Arc<Mutex<RtcHandshakeDiagnostics>>,
    events: mpsc::UnboundedSender<WorkerEvent>,
    closed: AtomicBool,
}

impl NativeRtcSession {
    /// Builds the peer connection, media tracks, and negotiated data channel 0.
    pub async fn create(
        config: NativeRtcConfig,
        events: mpsc::UnboundedSender<WorkerEvent>,
    ) -> Result<Self, TransportError> {
        let started_at = Instant::now();
        let handshake = Arc::new(Mutex::new(RtcHandshakeDiagnostics::default()));
        let (api, opus_cap, h264_cap) = build_rtc_api()?;
        let pc = Arc::new(
            api.new_peer_connection(Default::default())
                .await
                .map_err(webrtc_err)?,
        );
        let audio_track = add_track(
            &pc,
            opus_cap,
            "audio",
            "cua-skydive",
            RTCRtpTransceiverDirection::Sendrecv,
        )
        .await?;
        let video_track = add_track(
            &pc,
            h264_cap,
            "screen",
            "cua-skydive",
            RTCRtpTransceiverDirection::Sendonly,
        )
        .await?;
        let dc = pc
            .create_data_channel(
                "",
                Some(RTCDataChannelInit {
                    negotiated: Some(0),
                    ordered: Some(true),
                    ..Default::default()
                }),
            )
            .await
            .map_err(webrtc_err)?;

        let first_inbound_recorded = Arc::new(AtomicBool::new(false));
        let pc_weak_base: Weak<RTCPeerConnection> = Arc::downgrade(&pc);
        let dc_weak_base: Weak<webrtc::data_channel::RTCDataChannel> = Arc::downgrade(&dc);

        {
            let tx = events.clone();
            let pc_weak = Weak::clone(&pc_weak_base);
            let dc_weak = Weak::clone(&dc_weak_base);
            let hs = Arc::clone(&handshake);
            dc.on_open(Box::new(move || {
                let tx = tx.clone();
                let pc_weak = Weak::clone(&pc_weak);
                let dc_weak = Weak::clone(&dc_weak);
                let hs = Arc::clone(&hs);
                Box::pin(async move {
                    if let (Some(pc_ref), Some(dc_ref)) = (pc_weak.upgrade(), dc_weak.upgrade()) {
                        let current_dc = dc_ref.ready_state();
                        let dc_override = if current_dc == RTCDataChannelState::Closed {
                            Some(RTCDataChannelState::Closed)
                        } else {
                            Some(RTCDataChannelState::Open)
                        };
                        let snap = sample_handshake_snapshot_async(
                            &pc_ref,
                            &dc_ref,
                            started_at,
                            &hs,
                            Some("dc_open"),
                            None,
                            None,
                            dc_override,
                        )
                        .await;
                        let _ = tx.send(WorkerEvent::HandshakeState(snap));
                    }
                    let _ = tx.send(WorkerEvent::DataChannelOpen);
                })
            }));
        }
        {
            let tx = events.clone();
            let pc_weak = Weak::clone(&pc_weak_base);
            let dc_weak = Weak::clone(&dc_weak_base);
            let hs = Arc::clone(&handshake);
            dc.on_close(Box::new(move || {
                let tx = tx.clone();
                let pc_weak = Weak::clone(&pc_weak);
                let dc_weak = Weak::clone(&dc_weak);
                let hs = Arc::clone(&hs);
                Box::pin(async move {
                    if let (Some(pc_ref), Some(dc_ref)) = (pc_weak.upgrade(), dc_weak.upgrade()) {
                        let snap = sample_handshake_snapshot_async(
                            &pc_ref,
                            &dc_ref,
                            started_at,
                            &hs,
                            Some("dc_closed"),
                            None,
                            None,
                            Some(RTCDataChannelState::Closed),
                        )
                        .await;
                        let _ = tx.send(WorkerEvent::HandshakeState(snap));
                    }
                    let _ = tx.send(WorkerEvent::DataChannelClosed);
                })
            }));
        }
        {
            let tx = events.clone();
            let hs = Arc::clone(&handshake);
            let first_inbound_recorded = Arc::clone(&first_inbound_recorded);
            dc.on_message(Box::new(move |msg| {
                let tx = tx.clone();
                let hs = Arc::clone(&hs);
                let first_inbound_recorded = Arc::clone(&first_inbound_recorded);
                Box::pin(async move {
                    match std::str::from_utf8(&msg.data) {
                        Ok(raw) => {
                            if !first_inbound_recorded.load(Ordering::Acquire) {
                                if let Some(event_type) = extract_inbound_event_type(raw) {
                                    let mut guard = lock_or_poison(&hs);
                                    if guard.first_inbound_event_type.is_none() {
                                        guard.first_inbound_event_type = Some(event_type);
                                        guard.elapsed_ms = elapsed_ms_since(started_at);
                                    }
                                    first_inbound_recorded.store(true, Ordering::Release);
                                }
                            }
                            let _ = tx.send(WorkerEvent::DataMessage(raw.to_owned()));
                        }
                        Err(_) => {
                            let _ = tx.send(WorkerEvent::Log(
                                "[RTC] Ignored non-UTF8 data channel message".into(),
                            ));
                        }
                    }
                })
            }));
        }
        {
            let tx = events.clone();
            let pc_weak = Weak::clone(&pc_weak_base);
            let dc_weak = Weak::clone(&dc_weak_base);
            let hs = Arc::clone(&handshake);
            dc.on_error(Box::new(move |err| {
                let tx = tx.clone();
                let pc_weak = Weak::clone(&pc_weak);
                let dc_weak = Weak::clone(&dc_weak);
                let hs = Arc::clone(&hs);
                Box::pin(async move {
                    let _ = tx.send(WorkerEvent::Log(format!("[RTC] Channel error: {err}")));
                    if let (Some(pc_ref), Some(dc_ref)) = (pc_weak.upgrade(), dc_weak.upgrade()) {
                        let snap = sample_handshake_snapshot_async(
                            &pc_ref,
                            &dc_ref,
                            started_at,
                            &hs,
                            Some("dc_error"),
                            None,
                            None,
                            None,
                        )
                        .await;
                        let _ = tx.send(WorkerEvent::HandshakeState(snap));
                    }
                })
            }));
        }
        {
            let tx = events.clone();
            let pc_weak = Weak::clone(&pc_weak_base);
            let dc_weak = Weak::clone(&dc_weak_base);
            let hs = Arc::clone(&handshake);
            pc.on_peer_connection_state_change(Box::new(move |state: RTCPeerConnectionState| {
                let tx = tx.clone();
                let pc_weak = Weak::clone(&pc_weak);
                let dc_weak = Weak::clone(&dc_weak);
                let hs = Arc::clone(&hs);
                Box::pin(async move {
                    let _ = tx.send(WorkerEvent::Log(format!("[RTC] {state}")));
                    let stage = match state {
                        RTCPeerConnectionState::Connecting => Some("pc_connecting"),
                        RTCPeerConnectionState::Connected => Some("pc_connected"),
                        RTCPeerConnectionState::Disconnected => Some("pc_disconnected"),
                        RTCPeerConnectionState::Failed => Some("pc_failed"),
                        RTCPeerConnectionState::Closed => Some("pc_closed"),
                        _ => None,
                    };
                    if let (Some(pc_ref), Some(dc_ref)) = (pc_weak.upgrade(), dc_weak.upgrade()) {
                        let snap = sample_handshake_snapshot_async(
                            &pc_ref,
                            &dc_ref,
                            started_at,
                            &hs,
                            stage,
                            None,
                            Some(state),
                            None,
                        )
                        .await;
                        let _ = tx.send(WorkerEvent::HandshakeState(snap));
                    }
                    if state == RTCPeerConnectionState::Failed {
                        let _ = tx.send(WorkerEvent::DataChannelClosed);
                    }
                })
            }));
        }
        {
            let tx = events.clone();
            let pc_weak = pc_weak_base;
            let dc_weak = dc_weak_base;
            let hs = Arc::clone(&handshake);
            pc.on_ice_connection_state_change(Box::new(move |state: RTCIceConnectionState| {
                let tx = tx.clone();
                let pc_weak = Weak::clone(&pc_weak);
                let dc_weak = Weak::clone(&dc_weak);
                let hs = Arc::clone(&hs);
                Box::pin(async move {
                    if let Some(label) = ice_state_label(state) {
                        let _ = tx.send(WorkerEvent::IceState(label.to_owned()));
                    }
                    let stage = match state {
                        RTCIceConnectionState::Checking => Some("ice_checking"),
                        RTCIceConnectionState::Connected | RTCIceConnectionState::Completed => {
                            Some("ice_connected")
                        }
                        RTCIceConnectionState::Disconnected => Some("ice_disconnected"),
                        RTCIceConnectionState::Failed => Some("ice_failed"),
                        RTCIceConnectionState::Closed => Some("ice_closed"),
                        _ => None,
                    };
                    if let (Some(pc_ref), Some(dc_ref)) = (pc_weak.upgrade(), dc_weak.upgrade()) {
                        let snap = sample_handshake_snapshot_async(
                            &pc_ref,
                            &dc_ref,
                            started_at,
                            &hs,
                            stage,
                            Some(state),
                            None,
                            None,
                        )
                        .await;
                        let _ = tx.send(WorkerEvent::HandshakeState(snap));
                    }
                })
            }));
        }

        let encoder = H264FrameEncoder::new(&config)?;
        let opus = OpusFrameEncoder::new(config.opus_bitrate_bps)?;
        Ok(Self {
            pc,
            video_track,
            audio_track,
            dc,
            encoder: Mutex::new(encoder),
            opus: Mutex::new(opus),
            last_frame_at: Mutex::new(None),
            stats: Mutex::new(TransportStats::default()),
            started_at,
            handshake,
            events,
            closed: AtomicBool::new(false),
        })
    }

    /// Creates the local SDP offer after ICE gathering completes.
    pub async fn local_offer(&self) -> Result<String, TransportError> {
        let mut gathering = self.pc.gathering_complete_promise().await;
        let offer = self.pc.create_offer(None).await.map_err(webrtc_err)?;
        self.pc
            .set_local_description(offer)
            .await
            .map_err(webrtc_err)?;
        let _ = tokio::time::timeout(Duration::from_secs(5), gathering.recv()).await;
        let local = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| TransportError::WebRtc("missing local offer".into()))?;
        let offer_counts = summarize_sdp_candidates(&local.sdp);
        {
            let mut guard = lock_or_poison(&self.handshake);
            guard.offer_candidates = Some(offer_counts);
        }
        let snap = sample_handshake_snapshot_async(
            &self.pc,
            &self.dc,
            self.started_at,
            &self.handshake,
            Some("offer_created"),
            None,
            None,
            None,
        )
        .await;
        let _ = self.events.send(WorkerEvent::HandshakeState(snap));
        Ok(local.sdp)
    }

    /// Applies the remote signaling answer.
    pub async fn set_remote_answer(&self, sdp: &str) -> Result<(), TransportError> {
        let answer_counts = summarize_sdp_candidates(sdp);
        let answer = RTCSessionDescription::answer(sdp.to_owned()).map_err(webrtc_err)?;
        self.pc
            .set_remote_description(answer)
            .await
            .map_err(webrtc_err)?;
        {
            let mut guard = lock_or_poison(&self.handshake);
            guard.answer_candidates = Some(answer_counts);
        }
        let snap = sample_handshake_snapshot_async(
            &self.pc,
            &self.dc,
            self.started_at,
            &self.handshake,
            Some("answer_applied"),
            None,
            None,
            None,
        )
        .await;
        let _ = self.events.send(WorkerEvent::HandshakeState(snap));
        Ok(())
    }

    /// Returns the latest redacted handshake diagnostics snapshot, synchronously
    /// refreshing atomic ICE/PC/DTLS/SCTP/DC state readers without blocking.
    #[must_use]
    pub fn handshake_diagnostics(&self) -> RtcHandshakeDiagnostics {
        let dtls = self.pc.dtls_transport();
        let sctp = self.pc.sctp();
        let mut guard = lock_or_poison(&self.handshake);
        guard.ice_connection_state = ice_state_str(self.pc.ice_connection_state()).to_owned();
        guard.peer_connection_state = pc_state_str(self.pc.connection_state()).to_owned();
        guard.dtls_state = dtls_state_str(dtls.state()).to_owned();
        guard.sctp_state = sctp_state_str(sctp.state()).to_owned();
        guard.data_channel_ready_state = dc_state_str(self.dc.ready_state()).to_owned();
        guard.elapsed_ms = elapsed_ms_since(self.started_at);
        guard.clone()
    }

    /// Asynchronously refreshes and returns the latest redacted handshake
    /// diagnostics snapshot, including live `get_selected_candidate_pair()`.
    pub async fn refresh_handshake_diagnostics(&self) -> RtcHandshakeDiagnostics {
        sample_handshake_snapshot_async(
            &self.pc,
            &self.dc,
            self.started_at,
            &self.handshake,
            None,
            None,
            None,
            None,
        )
        .await
    }

    /// Sends one JSON text message on data channel 0.
    pub async fn send_text(&self, text: String) -> Result<(), TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed("session closed".into()));
        }
        let state = self.dc.ready_state();
        if state != RTCDataChannelState::Open {
            return Err(TransportError::DataChannel(format!(
                "data channel is not open (state {state:?})"
            )));
        }
        self.dc.send_text(text).await.map_err(webrtc_err)?;
        lock_or_poison(&self.stats).data_messages_sent += 1;
        Ok(())
    }

    /// Ingests and, if connected, encodes and sends one raw video frame.
    /// Returns `true` when an encoded sample was written to the track.
    pub async fn push_video_raw(
        &self,
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: &[u8],
    ) -> Result<bool, TransportError> {
        {
            let mut encoder = lock_or_poison(&self.encoder);
            encoder.ingest(format, width, height, data)?;
        }
        if self.pc.connection_state() != RTCPeerConnectionState::Connected {
            return Ok(false);
        }
        self.encode_and_send_video().await
    }

    /// Re-encodes and sends the last ingested frame when connected.
    pub async fn push_video_repeat(&self) -> Result<bool, TransportError> {
        if self.pc.connection_state() != RTCPeerConnectionState::Connected {
            return Ok(false);
        }
        self.encode_and_send_video().await
    }

    async fn encode_and_send_video(&self) -> Result<bool, TransportError> {
        let encoded = {
            let mut encoder = lock_or_poison(&self.encoder);
            encoder.encode_cached()?
        };
        if encoded.is_empty() {
            return Ok(false);
        }
        let byte_len = encoded.len() as u64;
        let now = Instant::now();
        let duration = {
            let mut last = lock_or_poison(&self.last_frame_at);
            let duration = last
                .map(|previous| {
                    now.duration_since(previous)
                        .clamp(Duration::from_millis(1), Duration::from_millis(250))
                })
                .unwrap_or(Duration::from_millis(66));
            *last = Some(now);
            duration
        };
        self.video_track
            .write_sample(&Sample {
                data: Bytes::from(encoded),
                duration,
                ..Default::default()
            })
            .await
            .map_err(webrtc_err)?;
        let frames_sent = {
            let mut stats = lock_or_poison(&self.stats);
            stats.frames_sent += 1;
            stats.bytes_sent += byte_len;
            stats.frames_sent
        };
        let _ = self
            .events
            .send(WorkerEvent::VideoDelivered { frames_sent });
        Ok(true)
    }

    /// Encodes PCM16 samples with Opus and writes one sample per 20 ms packet.
    pub async fn push_audio_pcm16(&self, samples: &[i16]) -> Result<(), TransportError> {
        let packets = {
            let mut opus = lock_or_poison(&self.opus);
            opus.encode(samples)?
        };
        if self.pc.connection_state() != RTCPeerConnectionState::Connected {
            return Ok(());
        }
        let mut sent = 0u64;
        for packet in packets {
            if packet.is_empty() {
                continue;
            }
            self.audio_track
                .write_sample(&Sample {
                    data: Bytes::from(packet),
                    duration: Duration::from_millis(20),
                    ..Default::default()
                })
                .await
                .map_err(webrtc_err)?;
            sent += 1;
        }
        lock_or_poison(&self.stats).audio_frames_sent += sent;
        Ok(())
    }

    /// Requests that the next video frame be encoded as an IDR keyframe.
    pub fn request_keyframe(&self) {
        lock_or_poison(&self.encoder).request_keyframe();
    }

    /// Returns a copy of the latest statistics snapshot.
    #[must_use]
    pub fn stats(&self) -> TransportStats {
        *lock_or_poison(&self.stats)
    }

    /// Waits up to `max_wait` for data channel `buffered_amount` to reach zero.
    /// Returns immediately (`0ms` sleep) when already drained or not open.
    pub async fn flush_data_channel(&self, max_wait: Duration) {
        if max_wait.is_zero()
            || self.closed.load(Ordering::SeqCst)
            || self.dc.ready_state() != RTCDataChannelState::Open
            || self.dc.buffered_amount().await == 0
        {
            return;
        }
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            if self.closed.load(Ordering::SeqCst)
                || self.dc.ready_state() != RTCDataChannelState::Open
                || self.dc.buffered_amount().await == 0
            {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep((deadline - now).min(Duration::from_millis(2))).await;
        }
    }

    /// Closes the peer connection once.
    pub async fn close(&self) -> Result<(), TransportError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.pc.close().await.map_err(webrtc_err)?;
        Ok(())
    }
}

/// In-process [`SkydiveRtcTransport`] backed by [`NativeRtcSession`].
pub struct NativePeerSession {
    inner: Arc<NativeRtcSession>,
    events: AsyncMutex<mpsc::UnboundedReceiver<WorkerEvent>>,
}

impl NativePeerSession {
    /// Creates an in-process native peer session from transport configuration.
    pub async fn create(config: RtcTransportConfig) -> Result<Self, TransportError> {
        let native = NativeRtcConfig::from_transport_config(&config);
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = NativeRtcSession::create(native, tx).await?;
        Ok(Self {
            inner: Arc::new(inner),
            events: AsyncMutex::new(rx),
        })
    }
}

impl SkydiveRtcTransport for NativePeerSession {
    fn selection(&self) -> RtcTrackSelection {
        RtcTrackSelection::NativeRust
    }

    fn create_offer(&self) -> TransportFuture<'_, String> {
        Box::pin(async move { self.inner.local_offer().await })
    }

    fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()> {
        Box::pin(async move { self.inner.set_remote_answer(&sdp).await })
    }

    fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
        Box::pin(async move { self.inner.send_text(json).await })
    }

    fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
        Box::pin(async move {
            let mut rx = self.events.lock().await;
            loop {
                match rx.recv().await {
                    Some(WorkerEvent::Offer { .. }) => continue,
                    Some(WorkerEvent::DataMessage(raw)) => {
                        return Ok(Some(TransportEvent::DataMessage(raw)));
                    }
                    Some(WorkerEvent::DataChannelOpen) => {
                        return Ok(Some(TransportEvent::DataChannelOpen));
                    }
                    Some(WorkerEvent::DataChannelClosed) => {
                        return Ok(Some(TransportEvent::DataChannelClosed));
                    }
                    Some(WorkerEvent::IceState(state)) => {
                        return Ok(Some(TransportEvent::IceState(state)));
                    }
                    Some(WorkerEvent::HandshakeState(diag)) => {
                        return Ok(Some(TransportEvent::HandshakeDiagnostics(diag)));
                    }
                    Some(WorkerEvent::Stats(stats)) => {
                        return Ok(Some(TransportEvent::Stats(stats)));
                    }
                    Some(WorkerEvent::VideoDelivered { frames_sent }) => {
                        return Ok(Some(TransportEvent::VideoDelivered { frames_sent }));
                    }
                    Some(WorkerEvent::Log(message)) => {
                        return Ok(Some(TransportEvent::Log(message)));
                    }
                    Some(WorkerEvent::Fatal(message)) => {
                        return Ok(Some(TransportEvent::Closed(message)));
                    }
                    Some(WorkerEvent::EnvProbe { .. }) => continue,
                    Some(WorkerEvent::ControlAck { .. }) => continue,
                    None => return Ok(None),
                }
            }
        })
    }

    fn push_video_rgb_or_i420(
        &self,
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: Vec<u8>,
    ) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            self.inner
                .push_video_raw(format, width, height, &data)
                .await
                .map(|_| ())
        })
    }

    fn push_video_repeat(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move { self.inner.push_video_repeat().await.map(|_| ()) })
    }

    fn push_audio_pcm16(&self, samples: Vec<i16>) -> TransportFuture<'_, ()> {
        Box::pin(async move { self.inner.push_audio_pcm16(&samples).await })
    }

    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        self.inner.request_keyframe();
        Box::pin(async { Ok(()) })
    }

    fn stats(&self) -> TransportFuture<'_, TransportStats> {
        Box::pin(async { Ok(self.inner.stats()) })
    }

    fn handshake_diagnostics(&self) -> Option<RtcHandshakeDiagnostics> {
        Some(self.inner.handshake_diagnostics())
    }

    fn refresh_handshake_diagnostics(
        &self,
    ) -> TransportFuture<'_, Option<RtcHandshakeDiagnostics>> {
        Box::pin(async move { Ok(Some(self.inner.refresh_handshake_diagnostics().await)) })
    }

    fn flush_before_close(&self, max_wait: Duration) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            self.inner
                .flush_data_channel(max_wait.min(Duration::from_millis(250)))
                .await;
            Ok(())
        })
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move { self.inner.close().await })
    }
}

// -------------------------------------------------------------------------
// Worker process transport
// -------------------------------------------------------------------------

enum WorkerMessage {
    Event(TransportEvent),
    Offer(String),
    EnvProbe(Vec<String>),
}

/// Resolves the `cua-skydive-rtc` worker binary path.
pub fn resolve_worker_binary(explicit: Option<&Path>) -> Result<PathBuf, TransportError> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Ok(env_path) = std::env::var("CUA_SKYDIVE_RTC_BIN") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let exe_name = if cfg!(windows) {
        "cua-skydive-rtc.exe"
    } else {
        "cua-skydive-rtc"
    };
    let current = std::env::current_exe()
        .map_err(|err| TransportError::Worker(format!("cannot resolve current exe: {err}")))?;
    let parent = current
        .parent()
        .ok_or_else(|| TransportError::WorkerNotFound("current exe has no parent directory".into()))?;
    let sibling = parent.join(exe_name);
    if sibling.is_file() {
        return Ok(sibling);
    }
    if let Some(grandparent) = parent.parent() {
        let candidate = grandparent.join(exe_name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(TransportError::WorkerNotFound(format!(
        "{} was not found next to the current executable",
        sibling.display()
    )))
}

fn worker_config_payload(config: &NativeRtcConfig) -> Vec<u8> {
    json!({
        "kind": "config",
        "video_bitrate_bps": config.video_bitrate_bps,
        "video_max_fps": config.video_max_fps,
        "video_intra_frame_period": config.video_intra_frame_period,
        "opus_bitrate_bps": config.opus_bitrate_bps,
    })
    .to_string()
    .into_bytes()
}

type ControlAckSender = oneshot::Sender<Result<(), String>>;
type PendingAcks = Mutex<HashMap<u64, ControlAckSender>>;

/// Child-process transport owning the native WebRTC stack in `cua-skydive-rtc`.
pub struct NativeWorkerTransport {
    child: AsyncMutex<Child>,
    stdin: AsyncMutex<Option<ChildStdin>>,
    events: AsyncMutex<mpsc::UnboundedReceiver<WorkerMessage>>,
    pending: Mutex<VecDeque<TransportEvent>>,
    stats_cache: Arc<Mutex<TransportStats>>,
    handshake_cache: Arc<Mutex<Option<RtcHandshakeDiagnostics>>>,
    pending_acks: Arc<PendingAcks>,
    next_req_id: AtomicU64,
    native_config: NativeRtcConfig,
    closed: AtomicBool,
}

fn fail_pending_acks(pending: &PendingAcks, message: &str) {
    let waiters = std::mem::take(&mut *lock_or_poison(pending));
    for (_, waiter) in waiters {
        let _ = waiter.send(Err(message.to_owned()));
    }
}

impl NativeWorkerTransport {
    /// Spawns the worker child process.
    pub async fn spawn(config: &RtcTransportConfig) -> Result<Self, TransportError> {
        let binary = resolve_worker_binary(config.worker_binary.as_deref())?;
        let mut command = Command::new(&binary);
        command
            .args(&config.worker_args)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // Whitelist only the minimal OS variables required by the codecs and
        // runtime; every credential-bearing variable (CPR_*, OPENAI_*, etc.) is
        // stripped via env_clear and never inherited by the worker.
        for name in worker_env_allowlist() {
            if let Ok(value) = std::env::var(name) {
                command.env(name, value);
            }
        }
        #[cfg(windows)]
        {
            command.creation_flags(0x0800_0000);
        }
        let mut child = command.spawn().map_err(|err| {
            TransportError::Worker(format!(
                "failed to spawn worker {}: {err}",
                binary.display()
            ))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| TransportError::Worker("worker stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| TransportError::Worker("worker stdout unavailable".into()))?;
        let (tx, rx) = mpsc::unbounded_channel::<WorkerMessage>();
        let stats_cache = Arc::new(Mutex::new(TransportStats::default()));
        let stats_for_reader = Arc::clone(&stats_cache);
        let handshake_cache: Arc<Mutex<Option<RtcHandshakeDiagnostics>>> =
            Arc::new(Mutex::new(None));
        let handshake_for_reader = Arc::clone(&handshake_cache);
        let pending_acks: Arc<PendingAcks> =
            Arc::new(Mutex::new(HashMap::<u64, ControlAckSender>::new()));
        let pending_for_reader = Arc::clone(&pending_acks);
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let Ok(value) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        let Some(event) = WorkerEvent::from_json(&value) else {
                            continue;
                        };
                        match event {
                            WorkerEvent::ControlAck { req_id, ok, error } => {
                                if let Some(waiter) =
                                    lock_or_poison(&pending_for_reader).remove(&req_id)
                                {
                                    let outcome = if ok {
                                        Ok(())
                                    } else {
                                        Err(error.unwrap_or_else(|| {
                                            "worker control command failed".to_owned()
                                        }))
                                    };
                                    let _ = waiter.send(outcome);
                                }
                            }
                            WorkerEvent::EnvProbe { names } => {
                                if tx.send(WorkerMessage::EnvProbe(names)).is_err() {
                                    break;
                                }
                            }
                            WorkerEvent::HandshakeState(diag) => {
                                *lock_or_poison(&handshake_for_reader) = Some(diag.clone());
                                if tx
                                    .send(WorkerMessage::Event(
                                        TransportEvent::HandshakeDiagnostics(diag),
                                    ))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            WorkerEvent::Fatal(message) => {
                                fail_pending_acks(&pending_for_reader, "worker exited before ack");
                                if tx
                                    .send(WorkerMessage::Event(TransportEvent::Closed(message)))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            other => {
                                if let WorkerEvent::Stats(stats) = &other {
                                    *lock_or_poison(&stats_for_reader) = *stats;
                                }
                                if let Some(message) = worker_event_to_transport(other) {
                                    if tx.send(message).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) => {
                        let _ = tx.send(WorkerMessage::Event(TransportEvent::Closed(
                            "worker process closed stdout".into(),
                        )));
                        break;
                    }
                    Err(err) => {
                        let _ = tx.send(WorkerMessage::Event(TransportEvent::Closed(format!(
                            "worker stdout read failed: {err}"
                        ))));
                        break;
                    }
                }
            }
            fail_pending_acks(&pending_for_reader, "worker exited before ack");
        });
        Ok(Self {
            child: AsyncMutex::new(child),
            stdin: AsyncMutex::new(Some(stdin)),
            events: AsyncMutex::new(rx),
            pending: Mutex::new(VecDeque::new()),
            stats_cache,
            handshake_cache,
            pending_acks,
            next_req_id: AtomicU64::new(1),
            native_config: NativeRtcConfig::from_transport_config(config),
            closed: AtomicBool::new(false),
        })
    }

    async fn write_packet(&self, payload: &[u8]) -> Result<(), TransportError> {
        self.write_packet_parts(&[], payload).await
    }

    async fn write_packet_parts(&self, header: &[u8], payload: &[u8]) -> Result<(), TransportError> {
        let total = header.len().saturating_add(payload.len());
        if total == 0 || total > MAX_MEDIA_PACKET_SIZE {
            return Err(TransportError::InvalidConfig(format!(
                "invalid worker packet length {total}"
            )));
        }
        let len = u32::try_from(total)
            .map_err(|_| TransportError::InvalidConfig("worker packet too large".into()))?;
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(TransportError::Closed("worker stdin is closed".into()));
        };
        stdin
            .write_all(&len.to_be_bytes())
            .await
            .map_err(|err| TransportError::Io(format!("worker stdin write failed: {err}")))?;
        if !header.is_empty() {
            stdin
                .write_all(header)
                .await
                .map_err(|err| TransportError::Io(format!("worker stdin write failed: {err}")))?;
        }
        if !payload.is_empty() {
            stdin
                .write_all(payload)
                .await
                .map_err(|err| TransportError::Io(format!("worker stdin write failed: {err}")))?;
        }
        stdin
            .flush()
            .await
            .map_err(|err| TransportError::Io(format!("worker stdin flush failed: {err}")))?;
        Ok(())
    }

    async fn next_message(&self) -> Option<WorkerMessage> {
        let mut rx = self.events.lock().await;
        rx.recv().await
    }

    /// Sends one `answer` / `dc_send` control request with a fresh `req_id` and
    /// waits for the worker's real [`WorkerEvent::ControlAck`].
    async fn control_with_ack(
        &self,
        kind: &str,
        mut payload: Value,
    ) -> Result<(), TransportError> {
        let req_id = self.next_req_id.fetch_add(1, Ordering::SeqCst);
        let (ack_tx, ack_rx) = oneshot::channel();
        lock_or_poison(&self.pending_acks).insert(req_id, ack_tx);
        if let Some(object) = payload.as_object_mut() {
            object.insert("kind".to_owned(), Value::String(kind.to_owned()));
            object.insert("req_id".to_owned(), json!(req_id));
        }
        if let Err(err) = self.write_packet(payload.to_string().as_bytes()).await {
            lock_or_poison(&self.pending_acks).remove(&req_id);
            return Err(err);
        }
        match ack_rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(TransportError::Worker(message)),
            Err(_) => Err(TransportError::Worker("worker exited before ack".into())),
        }
    }

    async fn next_transport_event(&self) -> Option<TransportEvent> {
        if let Some(event) = lock_or_poison(&self.pending).pop_front() {
            return Some(event);
        }
        let mut rx = self.events.lock().await;
        loop {
            match rx.recv().await {
                Some(WorkerMessage::Event(event)) => return Some(event),
                Some(WorkerMessage::Offer(_) | WorkerMessage::EnvProbe(_)) => continue,
                None => return None,
            }
        }
    }

    /// Read-only diagnostic returning the names (never values) of environment
    /// variables visible inside the isolated worker process. Call after
    /// [`SkydiveRtcTransport::create_offer`] has started the worker session.
    pub async fn probe_environment(&self) -> Result<Vec<String>, TransportError> {
        self.write_packet(br#"{"kind":"env_probe"}"#).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(TransportError::Worker(
                    "timed out waiting for worker env probe".into(),
                ));
            }
            match tokio::time::timeout(remaining, self.next_message()).await {
                Ok(Some(WorkerMessage::EnvProbe(names))) => return Ok(names),
                Ok(Some(WorkerMessage::Event(TransportEvent::Closed(reason)))) => {
                    return Err(TransportError::Closed(reason));
                }
                Ok(Some(WorkerMessage::Event(event))) => {
                    lock_or_poison(&self.pending).push_back(event);
                }
                Ok(Some(WorkerMessage::Offer(_))) => continue,
                Ok(None) => {
                    return Err(TransportError::Worker(
                        "worker exited before env probe response".into(),
                    ));
                }
                Err(_) => {
                    return Err(TransportError::Worker(
                        "timed out waiting for worker env probe".into(),
                    ));
                }
            }
        }
    }
}

impl SkydiveRtcTransport for NativeWorkerTransport {
    fn selection(&self) -> RtcTrackSelection {
        RtcTrackSelection::NativeRust
    }

    fn create_offer(&self) -> TransportFuture<'_, String> {
        Box::pin(async move {
            let payload = worker_config_payload(&self.native_config);
            self.write_packet(&payload).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(TransportError::Worker(
                        "timed out waiting for worker offer".into(),
                    ));
                }
                match tokio::time::timeout(remaining, self.next_message()).await {
                    Ok(Some(WorkerMessage::Offer(sdp))) => {
                        if sdp.is_empty() {
                            return Err(TransportError::Worker("worker returned empty offer".into()));
                        }
                        return Ok(sdp);
                    }
                    Ok(Some(WorkerMessage::Event(TransportEvent::Closed(reason)))) => {
                        return Err(TransportError::Closed(reason));
                    }
                    Ok(Some(WorkerMessage::EnvProbe(_))) => continue,
                    Ok(Some(WorkerMessage::Event(event))) => {
                        lock_or_poison(&self.pending).push_back(event);
                    }
                    Ok(None) => {
                        return Err(TransportError::Worker(
                            "worker exited before sending offer".into(),
                        ));
                    }
                    Err(_) => {
                        return Err(TransportError::Worker(
                            "timed out waiting for worker offer".into(),
                        ));
                    }
                }
            }
        })
    }

    fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            self.control_with_ack("answer", json!({ "sdp": sdp })).await
        })
    }

    fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let event = serde_json::from_str::<Value>(&json).unwrap_or(Value::String(json));
            self.control_with_ack("dc_send", json!({ "event": event })).await
        })
    }

    fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
        Box::pin(async move { Ok(self.next_transport_event().await) })
    }

    fn push_video_rgb_or_i420(
        &self,
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: Vec<u8>,
    ) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let expected = format.payload_len(width, height)?;
            if data.len() != expected {
                return Err(TransportError::Media(format!(
                    "raw frame payload size mismatch: got {}, expected {expected}",
                    data.len()
                )));
            }
            let header = encode_raw_frame_header(format, width, height);
            self.write_packet_parts(&header, &data).await
        })
    }

    fn push_video_repeat(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move { self.write_packet(&REPEAT_FRAME_MAGIC).await })
    }

    fn push_audio_pcm16(&self, samples: Vec<i16>) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let packet = encode_audio_packet(&samples)?;
            self.write_packet(&packet).await
        })
    }

    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move { self.write_packet(br#"{"kind":"keyframe"}"#).await })
    }

    fn stats(&self) -> TransportFuture<'_, TransportStats> {
        Box::pin(async move {
            self.write_packet(br#"{"kind":"stats_request"}"#).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(750);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match tokio::time::timeout(remaining, self.next_message()).await {
                    Ok(Some(WorkerMessage::Event(TransportEvent::Stats(stats)))) => {
                        *lock_or_poison(&self.stats_cache) = stats;
                        return Ok(stats);
                    }
                    Ok(Some(WorkerMessage::Event(event))) => {
                        lock_or_poison(&self.pending).push_back(event);
                    }
                    Ok(Some(WorkerMessage::Offer(_))) => continue,
                    Ok(Some(WorkerMessage::EnvProbe(_))) => continue,
                    _ => break,
                }
            }
            Ok(*lock_or_poison(&self.stats_cache))
        })
    }

    fn handshake_diagnostics(&self) -> Option<RtcHandshakeDiagnostics> {
        lock_or_poison(&self.handshake_cache).clone()
    }

    fn refresh_handshake_diagnostics(
        &self,
    ) -> TransportFuture<'_, Option<RtcHandshakeDiagnostics>> {
        Box::pin(async move {
            if self.closed.load(Ordering::SeqCst) {
                return Ok(self.handshake_diagnostics());
            }
            // Ordered round-trip via existing `req_id` ControlAck: the worker
            // emits `WorkerEvent::HandshakeState` strictly before `ControlAck`
            // on the same stdout pipe, so `handshake_cache` holds the fresh
            // snapshot by the time this ack resolves.
            let _ = tokio::time::timeout(
                HANDSHAKE_DIAGNOSTICS_REFRESH_TIMEOUT,
                self.control_with_ack("diagnostics_request", json!({})),
            )
            .await;
            Ok(self.handshake_diagnostics())
        })
    }

    fn flush_before_close(&self, max_wait: Duration) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let max_wait = max_wait.min(Duration::from_millis(250));
            if max_wait.is_zero() || self.closed.load(Ordering::SeqCst) {
                return Ok(());
            }
            let max_wait_ms = u64::try_from(max_wait.as_millis()).unwrap_or(250).min(250);
            // `send_event` already awaited the worker's `dc_send` ControlAck (which
            // follows `dc.send_text` completion). `dc_flush` is a lightweight
            // ordered round-trip that also drains any prior stdin packets and
            // confirms worker-side SCTP `buffered_amount == 0`. Bounded locally by
            // `max_wait` so an older external worker binary without `dc_flush`
            // support can never stall teardown.
            let _ = tokio::time::timeout(
                max_wait,
                self.control_with_ack("dc_flush", json!({ "max_wait_ms": max_wait_ms })),
            )
            .await;
            Ok(())
        })
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            if self.closed.swap(true, Ordering::SeqCst) {
                return Ok(());
            }
            let _ = self.write_packet(br#"{"kind":"close"}"#).await;
            {
                let mut stdin = self.stdin.lock().await;
                *stdin = None;
            }
            let mut child = self.child.lock().await;
            if tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            Ok(())
        })
    }
}

// -------------------------------------------------------------------------
// Worker process entry point
// -------------------------------------------------------------------------

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>, String> {
    let mut len_buf = [0u8; 4];
    match reader.read(&mut len_buf[..1]).await {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(err) => return Err(format!("worker pipe read failed: {err}")),
    }
    reader
        .read_exact(&mut len_buf[1..])
        .await
        .map_err(|err| format!("worker pipe truncated length: {err}"))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_MEDIA_PACKET_SIZE {
        return Err(format!("invalid worker packet length {len}"));
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|err| format!("worker pipe truncated payload: {err}"))?;
    Ok(Some(payload))
}

/// Runs the credential-free `cua-skydive-rtc` worker on stdin/stdout.
pub fn run_worker_process() -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()
        .map_err(|err| format!("failed to build tokio runtime: {err}"))?;
    runtime.block_on(async {
        run_stdio_worker_main(&[])
            .await
            .map_err(|err| err.to_string())
    })
}

/// Shared async entry point for the standalone `cua-skydive-rtc` binary and
/// single-binary `kikidive __skydive-rtc-worker` bootstrap. Reads framed media
/// and control packets from stdin and emits JSON events on stdout.
pub async fn run_stdio_worker_main(args: &[String]) -> Result<(), TransportError> {
    for arg in args {
        if arg != WORKER_BOOTSTRAP_ARG && arg != "--stdio" {
            return Err(TransportError::Worker(format!(
                "unsupported worker argument {arg:?}"
            )));
        }
    }
    run_worker_async().await.map_err(TransportError::Worker)
}

async fn run_worker_async() -> Result<(), String> {
    let mut reader = tokio::io::BufReader::new(tokio::io::stdin());
    let Some(config_packet) = read_frame(&mut reader).await? else {
        return Err("missing config packet".into());
    };
    let config_value: Value = serde_json::from_slice(&config_packet)
        .map_err(|err| format!("invalid config packet: {err}"))?;
    let config = NativeRtcConfig::from_worker_config(&config_value);
    let (tx, mut rx) = mpsc::unbounded_channel::<WorkerEvent>();
    let mut writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(event) = rx.recv().await {
            let line = format!("{}\n", event.to_json());
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if stdout.flush().await.is_err() {
                break;
            }
        }
    });
    let send_fatal = |message: &str| {
        let _ = tx.send(WorkerEvent::Fatal(message.to_owned()));
    };
    let session = match NativeRtcSession::create(config, tx.clone()).await {
        Ok(session) => session,
        Err(err) => {
            let message = err.to_string();
            send_fatal(&message);
            tokio::time::sleep(Duration::from_millis(80)).await;
            return Err(message);
        }
    };
    let offer = match session.local_offer().await {
        Ok(offer) => offer,
        Err(err) => {
            let message = err.to_string();
            send_fatal(&message);
            tokio::time::sleep(Duration::from_millis(80)).await;
            return Err(message);
        }
    };
    let _ = tx.send(WorkerEvent::Offer { sdp: offer });

    let mut outcome: Result<(), String> = Ok(());
    loop {
        let packet = match read_frame(&mut reader).await {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(err) => {
                outcome = Err(err);
                break;
            }
        };
        match classify_worker_packet(&packet) {
            Ok(WorkerPacket::Json(bytes)) => {
                let Ok(message) = serde_json::from_slice::<Value>(bytes) else {
                    let _ = tx.send(WorkerEvent::Log("invalid control JSON".into()));
                    continue;
                };
                match message.get("kind").and_then(Value::as_str) {
                    Some("answer") => {
                        let Some(req_id) = message.get("req_id").and_then(Value::as_u64) else {
                            let _ = tx.send(WorkerEvent::Log("answer missing req_id".into()));
                            continue;
                        };
                        let Some(sdp) = message.get("sdp").and_then(Value::as_str) else {
                            let _ = tx.send(WorkerEvent::ControlAck {
                                req_id,
                                ok: false,
                                error: Some("answer missing sdp".to_owned()),
                            });
                            continue;
                        };
                        let (ok, error) = match session.set_remote_answer(sdp).await {
                            Ok(()) => (true, None),
                            Err(err) => (false, Some(format!("set_remote_answer failed: {err}"))),
                        };
                        let _ = tx.send(WorkerEvent::ControlAck { req_id, ok, error });
                    }
                    Some("dc_send") => {
                        let Some(req_id) = message.get("req_id").and_then(Value::as_u64) else {
                            let _ = tx.send(WorkerEvent::Log("dc_send missing req_id".into()));
                            continue;
                        };
                        let event = message.get("event").cloned().unwrap_or(Value::Null);
                        let text = if let Some(raw) = event.as_str() {
                            raw.to_owned()
                        } else {
                            event.to_string()
                        };
                        let (ok, error) = match session.send_text(text).await {
                            Ok(()) => (true, None),
                            Err(err) => (false, Some(format!("dc_send failed: {err}"))),
                        };
                        let _ = tx.send(WorkerEvent::ControlAck { req_id, ok, error });
                    }
                    Some("dc_flush") => {
                        let Some(req_id) = message.get("req_id").and_then(Value::as_u64) else {
                            let _ = tx.send(WorkerEvent::Log("dc_flush missing req_id".into()));
                            continue;
                        };
                        let max_wait_ms = message
                            .get("max_wait_ms")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            .min(250);
                        session.flush_data_channel(Duration::from_millis(max_wait_ms)).await;
                        let _ = tx.send(WorkerEvent::ControlAck {
                            req_id,
                            ok: true,
                            error: None,
                        });
                    }
                    Some("keyframe") => session.request_keyframe(),
                    Some("stats_request") => {
                        let stats = session.stats();
                        let _ = tx.send(WorkerEvent::Stats(stats));
                    }
                    Some("diagnostics_request") => {
                        let diag = session.refresh_handshake_diagnostics().await;
                        let _ = tx.send(WorkerEvent::HandshakeState(diag));
                        if let Some(req_id) = message.get("req_id").and_then(Value::as_u64) {
                            let _ = tx.send(WorkerEvent::ControlAck {
                                req_id,
                                ok: true,
                                error: None,
                            });
                        }
                    }
                    Some("env_probe") => {
                        let mut names: Vec<String> = std::env::vars_os()
                            .filter_map(|(key, _)| key.into_string().ok())
                            .collect();
                        names.sort();
                        let _ = tx.send(WorkerEvent::EnvProbe { names });
                    }
                    Some("close") => break,
                    other => {
                        let _ = tx.send(WorkerEvent::Log(format!(
                            "unknown worker message kind: {other:?}"
                        )));
                    }
                }
            }
            Ok(WorkerPacket::Raw {
                format,
                width,
                height,
                data,
            }) => {
                let frame = data.to_vec();
                if let Err(err) = session.push_video_raw(format, width, height, &frame).await {
                    let _ = tx.send(WorkerEvent::Log(format!("video frame rejected: {err}")));
                }
            }
            Ok(WorkerPacket::Repeat) => {
                if let Err(err) = session.push_video_repeat().await {
                    let _ = tx.send(WorkerEvent::Log(format!("repeat frame rejected: {err}")));
                }
            }
            Ok(WorkerPacket::Audio(packet)) => match parse_audio_packet(packet) {
                Ok(samples) => {
                    if let Err(err) = session.push_audio_pcm16(&samples).await {
                        let _ = tx.send(WorkerEvent::Log(format!("audio rejected: {err}")));
                    }
                }
                Err(err) => {
                    let _ = tx.send(WorkerEvent::Log(format!("audio packet rejected: {err}")));
                }
            },
            Err(err) => {
                let _ = tx.send(WorkerEvent::Log(format!("invalid worker packet: {err}")));
            }
        }
    }
    let _ = session.close().await;
    drop(session);
    drop(tx);
    if tokio::time::timeout(Duration::from_secs(2), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
    outcome
}

#[cfg(test)]
mod r2_auto_bitrate_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn r2_auto_video_bitrate_zero_adapts_dynamically_to_frame_dimensions() {
        let cfg = NativeRtcConfig::from_worker_config(&json!({
            "video_bitrate_bps": 0,
            "video_max_fps": 15.0
        }));
        assert_eq!(
            cfg.video_bitrate_bps, 0,
            "from_worker_config must preserve explicit 0 for auto bitrate"
        );

        let mut enc = H264FrameEncoder::new(&cfg).expect("init openh264 encoder");
        let small_rgb = vec![128u8; 320 * 180 * 3];
        let _ = enc
            .encode_frame(VideoPixelFormat::Rgb24, 320, 180, &small_rgb)
            .expect("encode 320x180 frame");
        let small_bps = enc.effective_bitrate_bps();

        let large_rgb = vec![64u8; 1920 * 1080 * 3];
        let _ = enc
            .encode_frame(VideoPixelFormat::Rgb24, 1920, 1080, &large_rgb)
            .expect("encode 1920x1080 frame");
        let large_bps = enc.effective_bitrate_bps();

        assert_ne!(
            small_bps, 3_000_000,
            "auto bitrate for 320x180@15fps must not be hardcoded to 3_000_000"
        );
        assert_ne!(
            large_bps, 3_000_000,
            "auto bitrate for 1920x1080@15fps must not be hardcoded to 3_000_000"
        );
        assert!(
            large_bps > small_bps,
            "auto bitrate must scale up from 320x180 ({small_bps}) to 1920x1080 ({large_bps})"
        );
    }
}
