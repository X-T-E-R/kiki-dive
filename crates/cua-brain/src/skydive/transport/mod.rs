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

use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr};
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

/// Redacted aggregate counts of SDP ICE candidates by type, transport protocol,
/// and address family. Never retains IP addresses, ports, foundations, or raw SDP.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SdpCandidateCounts {
    pub total: u32,
    pub host: u32,
    pub srflx: u32,
    pub prflx: u32,
    pub relay: u32,
    pub other_type: u32,
    pub udp: u32,
    pub tcp: u32,
    pub other_proto: u32,
    pub ipv4: u32,
    pub ipv6: u32,
    pub mdns_or_other_addr: u32,
    pub host_udp_v4: u32,
    pub host_udp_v6: u32,
    pub host_tcp_v4: u32,
    pub host_tcp_v6: u32,
    pub srflx_udp_v4: u32,
    pub srflx_udp_v6: u32,
    pub relay_udp_v4: u32,
    pub relay_udp_v6: u32,
    pub relay_tcp_v4: u32,
    pub relay_tcp_v6: u32,
}

impl SdpCandidateCounts {
    /// Formats a compact, strictly redacted candidate count summary (e.g.
    /// `host=6,srflx=0,relay=0`).
    #[must_use]
    pub fn compact_summary(&self) -> String {
        let mut out = format!(
            "host={},srflx={},relay={}",
            self.host, self.srflx, self.relay
        );
        if self.prflx > 0 {
            out.push_str(&format!(",prflx={}", self.prflx));
        }
        if self.other_type > 0 {
            out.push_str(&format!(",other={}", self.other_type));
        }
        out
    }
}

/// Parses an SDP blob and returns deduplicated, redacted ICE candidate counts
/// grouped by candidate type, transport protocol, and address family.
///
/// Addresses and ports are used only transiently in memory to deduplicate
/// bundled m-line repeats and are discarded before returning.
#[must_use]
pub fn summarize_sdp_candidates(sdp: &str) -> SdpCandidateCounts {
    let mut counts = SdpCandidateCounts::default();
    let mut seen: HashSet<(String, String, String, String)> = HashSet::new();

    for raw_line in sdp.lines() {
        let line = raw_line.trim();
        let Some(rest) = line.strip_prefix("a=candidate:") else {
            continue;
        };
        let tokens: Vec<&str> = rest.split_ascii_whitespace().collect();
        // RFC 5245/8839: <foundation> <component> <transport> <priority> <addr> <port> typ <type>
        if tokens.len() < 8 {
            continue;
        }
        let proto = tokens[2].to_ascii_lowercase();
        let addr = tokens[4];
        let port = tokens[5];
        let mut cand_type: Option<String> = None;
        for pair in tokens[6..].windows(2) {
            if pair[0].eq_ignore_ascii_case("typ") {
                cand_type = Some(pair[1].to_ascii_lowercase());
                break;
            }
        }
        let Some(cand_type) = cand_type else {
            continue;
        };
        if !seen.insert((
            proto.clone(),
            addr.to_ascii_lowercase(),
            port.to_owned(),
            cand_type.clone(),
        )) {
            continue;
        }

        counts.total += 1;
        match cand_type.as_str() {
            "host" => counts.host += 1,
            "srflx" => counts.srflx += 1,
            "prflx" => counts.prflx += 1,
            "relay" => counts.relay += 1,
            _ => counts.other_type += 1,
        }
        match proto.as_str() {
            "udp" => counts.udp += 1,
            "tcp" => counts.tcp += 1,
            _ => counts.other_proto += 1,
        }
        let addr_family = if addr.parse::<Ipv4Addr>().is_ok() {
            counts.ipv4 += 1;
            4u8
        } else if addr.parse::<Ipv6Addr>().is_ok() {
            counts.ipv6 += 1;
            6u8
        } else {
            counts.mdns_or_other_addr += 1;
            0u8
        };
        match (cand_type.as_str(), proto.as_str(), addr_family) {
            ("host", "udp", 4) => counts.host_udp_v4 += 1,
            ("host", "udp", 6) => counts.host_udp_v6 += 1,
            ("host", "tcp", 4) => counts.host_tcp_v4 += 1,
            ("host", "tcp", 6) => counts.host_tcp_v6 += 1,
            ("srflx", "udp", 4) => counts.srflx_udp_v4 += 1,
            ("srflx", "udp", 6) => counts.srflx_udp_v6 += 1,
            ("relay", "udp", 4) => counts.relay_udp_v4 += 1,
            ("relay", "udp", 6) => counts.relay_udp_v6 += 1,
            ("relay", "tcp", 4) => counts.relay_tcp_v4 += 1,
            ("relay", "tcp", 6) => counts.relay_tcp_v6 += 1,
            _ => {}
        }
    }

    counts
}

/// Single bounded timeout applied when asking an isolated RTC worker process to
/// refresh live handshake diagnostics (including async selected-pair lookup).
pub const HANDSHAKE_DIAGNOSTICS_REFRESH_TIMEOUT: Duration = Duration::from_millis(250);

/// Returns a trimmed, non-empty inbound Skydive event `type` verbatim so local
/// diagnostics always show the exact event received over DC0.
#[must_use]
pub fn normalize_inbound_event_type(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Monotonic ordering rank for handshake stages so queued pre-answer snapshots
/// (e.g. `offer_created`) never overwrite post-answer progression.
#[must_use]
pub fn handshake_stage_rank(stage: &str) -> u8 {
    match stage.trim() {
        "init" | "unknown" => 0,
        "offer_created" => 1,
        "answer_applied" => 2,
        "ice_checking" | "pc_connecting" => 3,
        "ice_connected" | "pc_connected" | "ice_disconnected" | "pc_disconnected" => 4,
        "dc_open" | "dc_error" => 5,
        "waiting_session_created" => 6,
        "session_created"
        | "server_error"
        | "session_closed"
        | "ice_failed"
        | "ice_closed"
        | "pc_failed"
        | "pc_closed"
        | "dc_closed"
        | "transport_closed" => 7,
        _ => 0,
    }
}

/// WebRTC handshake diagnostics snapshot surfaced across the worker, transport,
/// client, and session trace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RtcHandshakeDiagnostics {
    pub ice_connection_state: String,
    pub peer_connection_state: String,
    pub dtls_state: String,
    pub sctp_state: String,
    pub data_channel_ready_state: String,
    pub ice_selected_pair: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offer_candidates: Option<SdpCandidateCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_candidates: Option<SdpCandidateCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_inbound_event_type: Option<String>,
    pub last_stage: String,
    pub elapsed_ms: u64,
}

impl Default for RtcHandshakeDiagnostics {
    fn default() -> Self {
        Self {
            ice_connection_state: "new".to_owned(),
            peer_connection_state: "new".to_owned(),
            dtls_state: "new".to_owned(),
            sctp_state: "new".to_owned(),
            data_channel_ready_state: "connecting".to_owned(),
            ice_selected_pair: false,
            offer_candidates: None,
            answer_candidates: None,
            first_inbound_event_type: None,
            last_stage: "init".to_owned(),
            elapsed_ms: 0,
        }
    }
}

impl RtcHandshakeDiagnostics {
    /// Merges a newer snapshot from the transport/worker into `self`, preserving
    /// previously gathered candidate summaries and first inbound event type if
    /// omitted in the incoming snapshot.
    ///
    /// Returns `false` when `incoming` is a stale earlier-stage snapshot (such
    /// as a queued `offer_created` event arriving after `answer_applied`) so
    /// callers do not replay out-of-order stage regressions into traces.
    pub fn merge_from(&mut self, incoming: &Self) -> bool {
        let current_rank = handshake_stage_rank(&self.last_stage);
        let incoming_rank = handshake_stage_rank(&incoming.last_stage);

        if incoming.offer_candidates.is_some() && self.offer_candidates.is_none() {
            self.offer_candidates = incoming.offer_candidates.clone();
        }
        if incoming.answer_candidates.is_some() && self.answer_candidates.is_none() {
            self.answer_candidates = incoming.answer_candidates.clone();
        }
        if incoming.terminal_failure_reason().is_none() {
            let stale_pre_stage = incoming_rank < current_rank && incoming_rank <= 2;
            let stale_pre_dc_open = incoming_rank < current_rank
                && self.data_channel_ready_state == "open"
                && incoming.data_channel_ready_state == "connecting";
            let stale_pre_ice_connected = incoming_rank < current_rank
                && matches!(self.ice_connection_state.as_str(), "connected" | "completed")
                && matches!(incoming.ice_connection_state.as_str(), "new" | "checking");
            if stale_pre_stage || stale_pre_dc_open || stale_pre_ice_connected {
                return false;
            }
        }

        self.ice_connection_state = incoming.ice_connection_state.clone();
        self.peer_connection_state = incoming.peer_connection_state.clone();
        self.dtls_state = incoming.dtls_state.clone();
        self.sctp_state = incoming.sctp_state.clone();
        self.data_channel_ready_state = incoming.data_channel_ready_state.clone();
        self.ice_selected_pair = incoming.ice_selected_pair;
        if incoming.offer_candidates.is_some() {
            self.offer_candidates = incoming.offer_candidates.clone();
        }
        if incoming.answer_candidates.is_some() {
            self.answer_candidates = incoming.answer_candidates.clone();
        }
        if self.first_inbound_event_type.is_none() {
            self.first_inbound_event_type = incoming
                .first_inbound_event_type
                .as_deref()
                .and_then(normalize_inbound_event_type);
        }
        if incoming_rank >= current_rank
            && incoming.last_stage != "init"
            && incoming.last_stage != "unknown"
        {
            self.last_stage = incoming.last_stage.clone();
        }
        self.elapsed_ms = self.elapsed_ms.max(incoming.elapsed_ms);
        true
    }

    /// Returns a concise next-step diagnostic hint derived from the observed
    /// handshake layer states. Returns `None` once `session_created` succeeded.
    #[must_use]
    pub fn next_step_hint_for_stage(&self, stage_override: Option<&str>) -> Option<&'static str> {
        let stage = stage_override.unwrap_or(&self.last_stage).trim();
        if stage == "session_created" {
            return None;
        }
        if stage == "server_error" || self.first_inbound_event_type.as_deref() == Some("error") {
            return Some("check_gateway_upstream_error");
        }
        if stage == "session_closed"
            || self.first_inbound_event_type.as_deref() == Some("session.closed")
        {
            return Some("check_gateway_session_close_reason");
        }
        if self.data_channel_ready_state == "open" {
            return Some("check_gateway_forwarding_and_upstream_session_created");
        }
        if self.dtls_state == "failed" {
            return Some("check_dtls_handshake_and_fingerprint");
        }
        let ice_connected = matches!(
            self.ice_connection_state.as_str(),
            "connected" | "completed"
        );
        if self.terminal_failure_reason().is_some() {
            let reached_post_ice = self.ice_selected_pair
                || ice_connected
                || matches!(self.dtls_state.as_str(), "connected" | "closed")
                || self.sctp_state == "closed"
                || self.data_channel_ready_state == "closed"
                || stage == "dc_closed";
            return Some(if reached_post_ice {
                "check_remote_peer_close_or_sctp_dc0"
            } else {
                "check_ice_candidates_udp_return_path_and_relay"
            });
        }
        if !self.ice_selected_pair && !ice_connected {
            return Some("check_ice_candidates_udp_return_path_and_relay");
        }
        if self.dtls_state != "connected" {
            return Some("check_dtls_handshake_after_ice");
        }
        Some("check_sctp_and_dc0_open")
    }

    /// Returns a machine-readable terminal failure cause if any layer entered
    /// an unrecoverable failed or closed state during handshake establishment.
    #[must_use]
    pub fn terminal_failure_reason(&self) -> Option<&'static str> {
        if self.ice_connection_state == "failed" {
            return Some("ice_failed");
        }
        if self.dtls_state == "failed" {
            return Some("dtls_failed");
        }
        if self.peer_connection_state == "failed" {
            return Some("pc_failed");
        }
        if self.ice_connection_state == "closed" {
            return Some("ice_closed");
        }
        if self.dtls_state == "closed" {
            return Some("dtls_closed");
        }
        if self.sctp_state == "closed" {
            return Some("sctp_closed");
        }
        if self.peer_connection_state == "closed" {
            return Some("pc_closed");
        }
        if self.data_channel_ready_state == "closed" {
            return Some("dc_closed");
        }
        None
    }

    /// Key used to deduplicate identical handshake state transitions while
    /// ignoring monotonic `elapsed_ms` ticks.
    #[must_use]
    pub fn transition_key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            self.last_stage,
            self.ice_connection_state,
            self.peer_connection_state,
            self.dtls_state,
            self.sctp_state,
            self.data_channel_ready_state,
            self.ice_selected_pair,
            self.offer_candidates
                .as_ref()
                .map(SdpCandidateCounts::compact_summary)
                .unwrap_or_default(),
            self.answer_candidates
                .as_ref()
                .map(SdpCandidateCounts::compact_summary)
                .unwrap_or_default(),
            self.first_inbound_event_type.as_deref().unwrap_or_default(),
        )
    }

    /// Formats a compact one-line summary suitable for error messages and
    /// operator logs (omits jittering `elapsed_ms`).
    #[must_use]
    pub fn summary_line(&self, stage_override: Option<&str>, budget_ms: Option<u64>) -> String {
        let stage = stage_override.unwrap_or(&self.last_stage).trim();
        let mut out = format!("stage={stage}");
        if let Some(budget_ms) = budget_ms {
            out.push_str(&format!(" budget_ms={budget_ms}"));
        }
        out.push_str(&format!(
            " ice={} pc={} dtls={} sctp={} dc={} selected_pair={}",
            self.ice_connection_state,
            self.peer_connection_state,
            self.dtls_state,
            self.sctp_state,
            self.data_channel_ready_state,
            self.ice_selected_pair,
        ));
        if let Some(offer) = &self.offer_candidates {
            out.push_str(&format!(" offer_candidates({})", offer.compact_summary()));
        }
        if let Some(answer) = &self.answer_candidates {
            out.push_str(&format!(" answer_candidates({})", answer.compact_summary()));
        }
        if let Some(first_inbound) = self
            .first_inbound_event_type
            .as_deref()
            .and_then(normalize_inbound_event_type)
        {
            out.push_str(&format!(" first_inbound={first_inbound}"));
        }
        if let Some(next_step) = self.next_step_hint_for_stage(stage_override) {
            out.push_str(&format!(" next_step={next_step}"));
        }
        out
    }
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
    /// Redacted WebRTC handshake state snapshot (ICE/PC/DTLS/SCTP/DC).
    HandshakeDiagnostics(RtcHandshakeDiagnostics),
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
    /// Returns the latest redacted WebRTC handshake diagnostics snapshot, if
    /// supported by this transport. Defaults to `None` so existing mock
    /// transports require no changes.
    fn handshake_diagnostics(&self) -> Option<RtcHandshakeDiagnostics> {
        None
    }
    /// Refreshes and returns the latest redacted WebRTC handshake diagnostics
    /// snapshot (including live async queries such as selected ICE candidate
    /// pair when supported). Defaults to returning [`Self::handshake_diagnostics`].
    fn refresh_handshake_diagnostics(
        &self,
    ) -> TransportFuture<'_, Option<RtcHandshakeDiagnostics>> {
        let snapshot = self.handshake_diagnostics();
        Box::pin(async move { Ok(snapshot) })
    }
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
    /// `__skydive-rtc-worker` for the `kikidive` single binary).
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
