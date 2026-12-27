//! Skydive WebRTC transport abstractions and implementations.
//!
//! Three interchangeable implementations satisfy [`SkydiveRtcTransport`]:
//! - [`native_worker::NativePeerSession`]: in-process `webrtc` peer connection
//!   with OpenH264 Baseline video and Opus audio tracks.
//! - [`native_worker::NativeWorkerTransport`]: spawns the isolated
//!   `cua-skydive-rtc` child process that owns the peer connection and media
//!   codecs over framed stdin/stdout pipes.
//! - [`official_dll::OfficialDllTransport`]: loads the Windows-only
//!   `SkydiveRTC.dll` via `libloading`.

use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod native_worker;
pub mod official_dll;

/// Boxed future returned by transport trait methods.
pub type TransportFuture<'a, T> =
    Pin<Box<dyn std::future::Future<Output = Result<T, TransportError>> + Send + 'a>>;

/// Selected media/RTC implementation track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtcTrackSelection {
    /// Native Rust `webrtc` stack with OpenH264 + Opus (`NativePeerSession` or
    /// `NativeWorkerTransport` when `use_worker_process` is set).
    NativeRust,
    /// Official Windows `SkydiveRTC.dll`.
    OfficialDll,
}

/// Errors surfaced by the RTC transport layer.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum TransportError {
    #[error("unsupported platform: {0}")]
    UnsupportedPlatform(String),
    #[error("SkydiveRTC.dll not found: {0}")]
    DllNotFound(String),
    #[error("SkydiveRTC.dll error: {0}")]
    Dll(String),
    #[error("Skydive RTC worker error: {0}")]
    Worker(String),
    #[error("Skydive RTC worker binary not found: {0}")]
    WorkerNotFound(String),
    #[error("WebRTC error: {0}")]
    WebRtc(String),
    #[error("data channel error: {0}")]
    DataChannel(String),
    #[error("transport is not connected")]
    NotConnected,
    #[error("transport closed: {0}")]
    Closed(String),
    #[error("invalid transport configuration: {0}")]
    InvalidConfig(String),
    #[error("transport I/O error: {0}")]
    Io(String),
    #[error("media error: {0}")]
    Media(String),
}

/// Pixel format of a raw video frame pushed into the transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoPixelFormat {
    /// Packed 8-bit RGB, 3 bytes per pixel.
    Rgb24,
    /// Planar YUV 4:2:0 with even width and height.
    I420,
}

impl VideoPixelFormat {
    /// One-byte wire tag used by the worker IPC protocol.
    #[must_use]
    pub fn tag(self) -> u8 {
        match self {
            Self::Rgb24 => 1,
            Self::I420 => 2,
        }
    }

    /// Parses a wire tag produced by [`Self::tag`].
    #[must_use]
    pub fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Self::Rgb24),
            2 => Some(Self::I420),
            _ => None,
        }
    }

    /// Expected byte length of a payload for `width` x `height` pixels.
    pub fn payload_len(self, width: u32, height: u32) -> Result<usize, TransportError> {
        if width == 0 || height == 0 {
            return Err(TransportError::InvalidConfig(format!(
                "video dimensions must be positive, got {width}x{height}"
            )));
        }
        let pixels = i64::from(width) * i64::from(height);
        let bytes = match self {
            Self::Rgb24 => pixels * 3,
            Self::I420 => {
                if width % 2 != 0 || height % 2 != 0 {
                    return Err(TransportError::InvalidConfig(format!(
                        "I420 requires even dimensions, got {width}x{height}"
                    )));
                }
                pixels * 3 / 2
            }
        };
        let bytes = usize::try_from(bytes)
            .map_err(|_| TransportError::InvalidConfig("video frame too large".into()))?;
        let limit = native_worker::MAX_MEDIA_PACKET_SIZE
            .saturating_sub(native_worker::RAW_FRAME_HEADER_LEN);
        if bytes > limit {
            return Err(TransportError::InvalidConfig(format!(
                "video frame {width}x{height} ({bytes} bytes) exceeds packet limit {limit}"
            )));
        }
        Ok(bytes)
    }
}

/// Transport statistics reported by the native worker or the official DLL.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TransportStats {
    #[serde(default)]
    pub bytes_sent: u64,
    #[serde(default)]
    pub frames_sent: u64,
    #[serde(default)]
    pub packets_sent: u64,
    #[serde(default)]
    pub rtt_ms: f64,
    #[serde(default)]
    pub audio_frames_sent: u64,
    #[serde(default)]
    pub data_messages_sent: u64,
    #[serde(default)]
    pub data_messages_received: u64,
}

/// Events surfaced by a transport to the Skydive session loop.
#[derive(Clone, Debug, PartialEq)]
pub enum TransportEvent {
    /// A text message received on the negotiated data channel.
    DataMessage(String),
    /// The data channel transitioned to open.
    DataChannelOpen,
    /// The data channel closed.
    DataChannelClosed,
    /// ICE connection state transition label.
    IceState(String),
    /// Periodic statistics snapshot.
    Stats(TransportStats),
    /// Confirmed video track delivery after a sample was encoded and written to
    /// the WebRTC video track (`write_sample` succeeded while connected).
    VideoDelivered { frames_sent: u64 },
    /// Diagnostic log line.
    Log(String),
    /// Fatal transport closure with a reason.
    Closed(String),
}

/// Transport contract shared by all Skydive RTC implementations.
pub trait SkydiveRtcTransport: Send + Sync {
    /// Which implementation track is active.
    fn selection(&self) -> RtcTrackSelection;
    /// Creates the local SDP offer.
    fn create_offer(&self) -> TransportFuture<'_, String>;
    /// Applies the remote SDP answer.
    fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()>;
    /// Sends a JSON text event over data channel 0 (dcid 0).
    fn send_event(&self, json: String) -> TransportFuture<'_, ()>;
    /// Receives the next transport event, or `None` once closed.
    fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>>;
    /// Pushes one raw video frame in RGB24 or I420 format.
    fn push_video_rgb_or_i420(
        &self,
        format: VideoPixelFormat,
        width: u32,
        height: u32,
        data: Vec<u8>,
    ) -> TransportFuture<'_, ()>;
    /// Re-encodes and sends the last ingested raw video frame without re-uploading pixels.
    fn push_video_repeat(&self) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    /// Pushes one Modem/audio packet of 16-bit mono PCM at 48 kHz.
    fn push_audio_pcm16(&self, samples: Vec<i16>) -> TransportFuture<'_, ()>;
    /// Requests that the next encoded video frame be an IDR keyframe.
    fn request_keyframe(&self) -> TransportFuture<'_, ()>;
    /// Returns the latest statistics snapshot.
    fn stats(&self) -> TransportFuture<'_, TransportStats>;
    /// Waits (up to `max_wait`) for already-sent data channel messages to drain
    /// from local transport buffers before session teardown. Returns immediately
    /// when the data channel is already drained or closed; never fails teardown.
    ///
    /// Default is a no-op for transports whose `send_event` is already
    /// synchronous with buffer handoff (or that expose no buffer-depth query).
    fn flush_before_close(&self, max_wait: Duration) -> TransportFuture<'_, ()> {
        let _ = max_wait;
        Box::pin(async { Ok(()) })
    }
    /// Closes the transport and releases resources.
    fn close(&self) -> TransportFuture<'_, ()>;
}

/// Configuration for opening an RTC transport.
#[derive(Clone, Debug)]
pub struct RtcTransportConfig {
    pub selection: RtcTrackSelection,
    /// NativeRust only: run the peer connection inside the credential-free
    /// worker child process instead of in-process. Defaults to `true`.
    pub use_worker_process: bool,
    /// Explicit worker binary path; `None` resolves `CUA_SKYDIVE_RTC_BIN` or a
    /// sibling of the current executable. Single-binary installs set this to
    /// `current_exe()` and pass [`native_worker::WORKER_BOOTSTRAP_ARG`] in
    /// `worker_args`.
    pub worker_binary: Option<PathBuf>,
    /// Extra arguments appended to the worker command line (for example
    /// `__skydive-rtc-worker` for the `rust-cua` single binary).
    pub worker_args: Vec<String>,
    pub video_bitrate_bps: u32,
    pub video_max_fps: f64,
    pub video_intra_frame_period: u32,
    pub opus_bitrate_bps: i32,
}

impl Default for RtcTransportConfig {
    fn default() -> Self {
        Self {
            selection: RtcTrackSelection::NativeRust,
            use_worker_process: true,
            worker_binary: None,
            worker_args: Vec::new(),
            video_bitrate_bps: 3_000_000,
            video_max_fps: 15.0,
            video_intra_frame_period: 20,
            opus_bitrate_bps: 32_000,
        }
    }
}

/// Opens the requested transport implementation.
pub async fn open_transport(
    config: &RtcTransportConfig,
) -> Result<Box<dyn SkydiveRtcTransport>, TransportError> {
    match config.selection {
        RtcTrackSelection::NativeRust => {
            if config.use_worker_process || config.worker_binary.is_some() {
                let transport = native_worker::NativeWorkerTransport::spawn(config).await?;
                Ok(Box::new(transport))
            } else {
                let session = native_worker::NativePeerSession::create(config.clone()).await?;
                Ok(Box::new(session))
            }
        }
        RtcTrackSelection::OfficialDll => {
            let transport = official_dll::OfficialDllTransport::open(config)?;
            Ok(Box::new(transport))
        }
    }
}
