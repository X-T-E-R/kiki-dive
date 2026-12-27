//! Annex B H.264 `v42 desktop stream` launch, NAL/access-unit parsing, and V4
//! binary desktop frame packing/unpacking.
//!
//! H.264 Annex B is the primary path and NEVER requires `ffmpeg` (the legacy
//! JPEG transcoding implementation is deliberately not part of this transport).
//! Geometry, display id, codec, and window metadata are only reported once
//! actually received via `config` / `window` events (never hardcoded guesses).
//! [`V42DesktopStream::disconnect`] closes only the local stream child process
//! and never touches remote seats or desktops.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use cua_contract::InputDomain;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

use crate::error::{RemoteDriverError, redact_diagnostic_text};
use crate::types::{InputDomainRequirement, RemoteTargetKey};
use crate::v42::cli::{V42CliInfo, V42GlobalOptions, apply_no_window, build_program_and_args};

/// Binary desktop stream frame magic byte 0 (`'V'`).
pub const V42_STREAM_MAGIC_0: u8 = 0x56;
/// Binary desktop stream frame magic byte 1 (`'4'`).
pub const V42_STREAM_MAGIC_1: u8 = 0x34;
/// Packet kind for Annex B H.264 video.
pub const V42_PACKET_H264: u8 = 0x01;
/// Packet kind for JPEG frames (packed/unpacked for compatibility, never required for H.264).
pub const V42_PACKET_JPEG: u8 = 0x02;

/// Normalized 4-byte Annex B start code.
pub const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// V4 binary desktop stream frame (`desktop-stream.mjs:20-68`).
///
/// Layout: `[0x56, 0x34, kind, flags(bit0=key), u16BE width, u16BE height,
/// u32BE seq, u8 computerLen, u8 codecLen, ...computerUtf8, ...codecUtf8, ...payload]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct V42BinaryFrame {
    pub kind: u8,
    pub key: bool,
    pub width: u16,
    pub height: u16,
    pub seq: u32,
    pub computer: String,
    pub codec: String,
    pub payload: Vec<u8>,
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &[u8] {
    let bytes = text.as_bytes();
    if bytes.len() <= max_bytes {
        return bytes;
    }
    let mut end = max_bytes;
    while end > 0 {
        match bytes.get(end) {
            Some(byte) if (byte & 0xC0) == 0x80 => end -= 1,
            _ => break,
        }
    }
    bytes.get(..end).unwrap_or(&[])
}

/// Packs a [`V42BinaryFrame`] into the on-wire V4 binary frame layout.
#[must_use]
pub fn pack_v42_binary_frame(frame: &V42BinaryFrame) -> Vec<u8> {
    let computer_bytes = truncate_utf8_bytes(&frame.computer, 255);
    let codec_bytes = truncate_utf8_bytes(&frame.codec, 255);
    let header_len = 14 + computer_bytes.len() + codec_bytes.len();
    let mut out = Vec::with_capacity(header_len + frame.payload.len());
    out.push(V42_STREAM_MAGIC_0);
    out.push(V42_STREAM_MAGIC_1);
    out.push(frame.kind);
    out.push(if frame.key { 0x01 } else { 0x00 });
    out.extend_from_slice(&frame.width.to_be_bytes());
    out.extend_from_slice(&frame.height.to_be_bytes());
    out.extend_from_slice(&frame.seq.to_be_bytes());
    out.push(u8::try_from(computer_bytes.len()).unwrap_or(u8::MAX));
    out.push(u8::try_from(codec_bytes.len()).unwrap_or(u8::MAX));
    out.extend_from_slice(computer_bytes);
    out.extend_from_slice(codec_bytes);
    out.extend_from_slice(&frame.payload);
    out
}

/// Unpacks a V4 binary frame; returns `None` for short, truncated, or bad-magic buffers.
#[must_use]
pub fn unpack_v42_binary_frame(buffer: &[u8]) -> Option<V42BinaryFrame> {
    if buffer.len() < 14
        || buffer.first() != Some(&V42_STREAM_MAGIC_0)
        || buffer.get(1) != Some(&V42_STREAM_MAGIC_1)
    {
        return None;
    }
    let kind = *buffer.get(2)?;
    let flags = *buffer.get(3)?;
    let key = (flags & 0x01) != 0;
    let width = u16::from_be_bytes([*buffer.get(4)?, *buffer.get(5)?]);
    let height = u16::from_be_bytes([*buffer.get(6)?, *buffer.get(7)?]);
    let seq = u32::from_be_bytes([
        *buffer.get(8)?,
        *buffer.get(9)?,
        *buffer.get(10)?,
        *buffer.get(11)?,
    ]);
    let computer_len = usize::from(*buffer.get(12)?);
    let codec_len = usize::from(*buffer.get(13)?);
    let header_end = 14usize.checked_add(computer_len)?.checked_add(codec_len)?;
    if buffer.len() < header_end {
        return None;
    }
    let computer_start = 14usize;
    let computer_end = computer_start.checked_add(computer_len)?;
    let computer = String::from_utf8_lossy(buffer.get(computer_start..computer_end)?).into_owned();
    let codec = String::from_utf8_lossy(buffer.get(computer_end..header_end)?).into_owned();
    let payload = buffer.get(header_end..)?.to_vec();
    Some(V42BinaryFrame {
        kind,
        key,
        width,
        height,
        seq,
        computer,
        codec,
        payload,
    })
}

/// Returns the H.264 NAL unit type (`nal[0] & 0x1f`) for a non-empty NAL payload.
#[must_use]
pub fn nal_unit_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|byte| byte & 0x1f)
}

/// True when the NAL unit is an SPS (type 7).
#[must_use]
pub fn is_sps_nal(nal: &[u8]) -> bool {
    nal_unit_type(nal) == Some(7)
}

/// True when the NAL unit is a PPS (type 8).
#[must_use]
pub fn is_pps_nal(nal: &[u8]) -> bool {
    nal_unit_type(nal) == Some(8)
}

/// True when the NAL unit is an IDR slice (type 5).
#[must_use]
pub fn is_idr_nal(nal: &[u8]) -> bool {
    nal_unit_type(nal) == Some(5)
}

/// Extracts complete Annex B NAL payloads from a rolling byte buffer.
///
/// Mirrors `splitAnnexBNalUnits` (`desktop-stream.mjs:118-152`): both 3-byte
/// `00 00 01` and 4-byte `00 00 00 01` start codes are recognized. When
/// `flush` is false the bytes starting at the last start code are returned as
/// `rest` for the next call.
#[must_use]
pub fn split_annex_b_nal_units(buffer: &[u8], flush: bool) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let len = buffer.len();
    let mut i = 0usize;
    while i + 3 <= len {
        if buffer.get(i) == Some(&0)
            && buffer.get(i + 1) == Some(&0)
        {
            if buffer.get(i + 2) == Some(&1) {
                starts.push((i, 3));
                i += 3;
                continue;
            }
            if i + 4 <= len
                && buffer.get(i + 2) == Some(&0)
                && buffer.get(i + 3) == Some(&1)
            {
                starts.push((i, 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    if starts.is_empty() {
        return (
            Vec::new(),
            if flush { Vec::new() } else { buffer.to_vec() },
        );
    }
    let mut nals = Vec::new();
    let limit = if flush {
        starts.len()
    } else {
        starts.len().saturating_sub(1)
    };
    for idx in 0..limit {
        let Some(&(offset, sc_len)) = starts.get(idx) else {
            break;
        };
        let end = starts
            .get(idx + 1)
            .map(|&(next_offset, _)| next_offset)
            .unwrap_or(len);
        let payload_start = offset + sc_len;
        if payload_start < end
            && let Some(payload) = buffer.get(payload_start..end)
        {
            nals.push(payload.to_vec());
        }
    }
    let rest = if flush {
        Vec::new()
    } else {
        starts
            .last()
            .and_then(|&(last_offset, _)| buffer.get(last_offset..))
            .map(<[u8]>::to_vec)
            .unwrap_or_default()
    };
    (nals, rest)
}

/// Derives the RFC 6381 AVC codec string from an SPS NAL payload (`avc1.PPCCLL`).
///
/// Returns `None` until a real SPS with profile/constraints/level bytes is seen
/// (never invents `avc1.42E01F` as a default before SPS).
#[must_use]
pub fn derive_avc_codec_from_sps(sps_payload: &[u8]) -> Option<String> {
    let (&profile, &constraints, &level) = (
        sps_payload.get(1)?,
        sps_payload.get(2)?,
        sps_payload.get(3)?,
    );
    Some(format!("avc1.{profile:02X}{constraints:02X}{level:02X}"))
}

/// One complete H.264 Access Unit reassembled from Annex B NAL units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V42AccessUnit {
    /// Annex B bytes with normalized 4-byte start codes.
    pub annex_b: Vec<u8>,
    /// True when the access unit contains an IDR slice (type 5).
    pub keyframe: bool,
    /// RFC 6381 codec string derived from the most recent SPS, or `None` if unknown.
    pub codec: Option<String>,
    pub has_sps: bool,
    pub has_pps: bool,
    pub has_idr: bool,
}

/// Rolling Annex B parser that splits NAL units and reassembles complete
/// single-frame Access Units, preserving multi-slice IDR/P frames and caching
/// SPS/PPS for keyframes that lack in-band parameter sets.
///
/// Byte-for-byte port of `createAnnexBAccessUnitAssembler`
/// (`desktop-stream.mjs:167-243`).
#[derive(Clone, Debug, Default)]
pub struct AnnexBParser {
    rolling: Vec<u8>,
    pending_prefix: Vec<u8>,
    pending_prefix_has_sps: bool,
    pending_prefix_has_pps: bool,
    current: Vec<u8>,
    current_is_key: bool,
    current_has_sps: bool,
    current_has_pps: bool,
    current_has_idr: bool,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    avc_codec: Option<String>,
}

impl AnnexBParser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn avc_codec(&self) -> Option<&str> {
        self.avc_codec.as_deref()
    }

    #[must_use]
    pub fn has_cached_sps(&self) -> bool {
        self.sps.is_some()
    }

    #[must_use]
    pub fn has_cached_pps(&self) -> bool {
        self.pps.is_some()
    }

    fn emit_current(&mut self, out: &mut Vec<V42AccessUnit>) {
        if self.current.is_empty() {
            return;
        }
        let annex_b = std::mem::take(&mut self.current);
        let keyframe = self.current_is_key;
        let has_sps = self.current_has_sps;
        let has_pps = self.current_has_pps;
        let has_idr = self.current_has_idr;
        self.current_is_key = false;
        self.current_has_sps = false;
        self.current_has_pps = false;
        self.current_has_idr = false;
        out.push(V42AccessUnit {
            annex_b,
            keyframe,
            codec: self.avc_codec.clone(),
            has_sps,
            has_pps,
            has_idr,
        });
    }

    fn process_nals(&mut self, nals: &[Vec<u8>], out: &mut Vec<V42AccessUnit>) {
        for nal in nals {
            let Some(&first) = nal.first() else {
                continue;
            };
            let nal_type = first & 0x1f;
            if matches!(nal_type, 6 | 7 | 8 | 9) {
                if !self.current.is_empty() {
                    self.emit_current(out);
                }
                if nal_type == 7 {
                    self.sps = Some(nal.clone());
                    self.avc_codec = derive_avc_codec_from_sps(nal);
                    self.pending_prefix_has_sps = true;
                } else if nal_type == 8 {
                    self.pps = Some(nal.clone());
                    self.pending_prefix_has_pps = true;
                }
                self.pending_prefix.extend_from_slice(&ANNEX_B_START_CODE);
                self.pending_prefix.extend_from_slice(nal);
            } else if nal_type == 5 || nal_type == 1 {
                let is_first_slice = nal.len() < 2 || (nal.get(1).copied().unwrap_or(0) & 0x80) != 0;
                if !self.current.is_empty() && is_first_slice {
                    self.emit_current(out);
                }
                if self.current.is_empty() {
                    self.current_is_key = nal_type == 5;
                    if self.current_is_key && !self.pending_prefix_has_sps {
                        if let (Some(sps), Some(pps)) = (self.sps.clone(), self.pps.clone()) {
                            self.current.extend_from_slice(&ANNEX_B_START_CODE);
                            self.current.extend_from_slice(&sps);
                            self.current_has_sps = true;
                            self.current.extend_from_slice(&ANNEX_B_START_CODE);
                            self.current.extend_from_slice(&pps);
                            self.current_has_pps = true;
                        }
                    }
                    if !self.pending_prefix.is_empty() {
                        self.current.extend_from_slice(&self.pending_prefix);
                        if self.pending_prefix_has_sps {
                            self.current_has_sps = true;
                        }
                        if self.pending_prefix_has_pps {
                            self.current_has_pps = true;
                        }
                        self.pending_prefix.clear();
                        self.pending_prefix_has_sps = false;
                        self.pending_prefix_has_pps = false;
                    }
                } else if nal_type == 5 {
                    self.current_is_key = true;
                }
                if nal_type == 5 {
                    self.current_has_idr = true;
                }
                self.current.extend_from_slice(&ANNEX_B_START_CODE);
                self.current.extend_from_slice(nal);
            }
        }
    }

    /// Feeds a chunk of Annex B bytes and returns any completed Access Units.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<V42AccessUnit> {
        let mut out = Vec::new();
        if chunk.is_empty() {
            return out;
        }
        if self.rolling.is_empty() {
            self.rolling = chunk.to_vec();
        } else {
            self.rolling.extend_from_slice(chunk);
        }
        let (nals, rest) = split_annex_b_nal_units(&self.rolling, false);
        self.rolling = rest;
        self.process_nals(&nals, &mut out);
        out
    }

    /// Flushes any buffered trailing NAL bytes and emits the pending Access Unit.
    pub fn flush_boundary(&mut self) -> Vec<V42AccessUnit> {
        let mut out = Vec::new();
        if !self.rolling.is_empty() {
            let (nals, rest) = split_annex_b_nal_units(&self.rolling, true);
            self.rolling = rest;
            self.process_nals(&nals, &mut out);
        }
        self.emit_current(&mut out);
        out
    }
}

/// Configuration for launching `v42 desktop stream`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V42StreamConfig {
    /// Single unified V42 context (namespace + CLI global options).
    pub context: V42GlobalOptions,
    pub computer_id: String,
    pub quality: String,
    pub display_id: Option<u32>,
    /// Optional `--window <u32>`; conflicts with `display_id` per official CLI.
    pub window: Option<u32>,
}

impl V42StreamConfig {
    #[must_use]
    pub fn new(computer_id: impl Into<String>) -> Self {
        Self {
            context: V42GlobalOptions::default(),
            computer_id: computer_id.into(),
            quality: "balanced".to_owned(),
            display_id: None,
            window: None,
        }
    }

    #[must_use]
    pub fn target_key(&self) -> RemoteTargetKey {
        self.context.canonical_target_key(&self.computer_id)
    }

    #[must_use]
    pub fn target_id(&self) -> String {
        self.target_key().canonical_id()
    }

    #[must_use]
    pub fn input_domain(&self) -> InputDomain {
        self.context.input_domain(&self.computer_id)
    }

    #[must_use]
    pub fn input_domain_requirement(&self) -> InputDomainRequirement {
        self.context.input_domain_requirement(&self.computer_id)
    }

    /// Validates stream options before spawn.
    pub fn validate(&self) -> Result<(), RemoteDriverError> {
        if self.computer_id.trim().is_empty() {
            return Err(RemoteDriverError::InvalidArguments(
                "v42 desktop stream requires a non-empty computer_id".to_owned(),
            ));
        }
        if self.window.is_some() && self.display_id.is_some() {
            return Err(RemoteDriverError::InvalidArguments(
                "v42 desktop stream --window conflicts with --display".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Builds the canonical H.264 Annex B stream argv:
/// `v42 [context global args...] desktop stream -o - --codec h264 --quality <q>
/// [--display <d> | --window <w>] <computer_id>`.
///
/// No `ffmpeg` binary or transcode stage is ever referenced for H.264.
#[must_use]
pub fn build_stream_args(config: &V42StreamConfig) -> Vec<String> {
    let mut argv = config.context.to_cli_args();
    argv.push("desktop".to_owned());
    argv.push("stream".to_owned());
    argv.push("-o".to_owned());
    argv.push("-".to_owned());
    argv.push("--codec".to_owned());
    argv.push("h264".to_owned());
    argv.push("--quality".to_owned());
    let quality = config.quality.trim();
    argv.push(if quality.is_empty() {
        "balanced".to_owned()
    } else {
        quality.to_owned()
    });
    if let Some(window) = config.window {
        argv.push("--window".to_owned());
        argv.push(window.to_string());
    } else if let Some(display_id) = config.display_id {
        argv.push("--display".to_owned());
        argv.push(display_id.to_string());
    }
    argv.push(config.computer_id.trim().to_owned());
    argv
}

/// Window capture area in points (`DesktopRect` in official `desktop_session.rs:173-178,912-925`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct V42StreamCaptureRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Window metadata received from a `{"event":"window","window":...}` stderr event.
///
/// Mirrors all 9 fields of official `window_json` (`desktop_session.rs:912-925`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V42StreamWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<V42StreamCaptureRect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// Live stream status reported by `config` / `window` / error JSON lines on stderr.
///
/// Every geometry/codec field is `Option` and stays `None` until actually
/// delivered by the CLI (no hardcoded 1920x1080 / display 0 / avc1.42E01F).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V42StreamStatus {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub display_id: Option<u32>,
    pub codec: Option<String>,
    pub window: Option<V42StreamWindow>,
    /// True only when a valid `config` geometry arrived and was not invalidated.
    pub geometry_valid: bool,
    /// True when a requested window closed/changed and previous geometry was invalidated.
    pub geometry_invalidated: bool,
    pub companion_unavailable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_reason: Option<String>,
}

/// Applies one stderr JSON event line to `status`.
///
/// Exposed so both the live child stderr drain task and contract tests exercise
/// the exact same parser. `requested_window` is the `--window <id>` requested at
/// spawn time; if a `window` event reports a different or missing window, the
/// previous geometry is invalidated rather than assumed still valid.
pub fn apply_stream_stderr_event(
    line: &str,
    status: &mut V42StreamStatus,
    requested_window: Option<u32>,
) {
    let Ok(parsed) = serde_json::from_str::<Value>(line.trim()) else {
        return;
    };
    let event = parsed
        .get("data")
        .filter(|value| !value.is_null())
        .unwrap_or(&parsed);
    if let Some(event_name) = event.get("event").and_then(Value::as_str) {
        match event_name {
            "config" => {
                if let Some(codec) = event
                    .get("codec")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    status.codec = Some(codec.to_owned());
                }
                if let Some(width) = event.get("width").and_then(Value::as_u64) {
                    if let Ok(width) = u32::try_from(width)
                        && width > 0
                    {
                        status.width = Some(width);
                    }
                }
                if let Some(height) = event.get("height").and_then(Value::as_u64) {
                    if let Ok(height) = u32::try_from(height)
                        && height > 0
                    {
                        status.height = Some(height);
                    }
                }
                if let Some(display_id) = event.get("display_id").and_then(Value::as_u64) {
                    if let Ok(display_id) = u32::try_from(display_id) {
                        status.display_id = Some(display_id);
                    }
                }
                if !status.geometry_invalidated {
                    status.geometry_valid =
                        status.width.is_some() && status.height.is_some();
                }
                return;
            }
            "window" => {
                let parsed_window = event.get("window").and_then(parse_window_json);
                if let Some(req) = requested_window {
                    let matches_requested = parsed_window
                        .as_ref()
                        .and_then(|window| window.id)
                        == Some(req);
                    if !matches_requested {
                        // Never record the whole display in place of a window that went away.
                        status.window = parsed_window;
                        status.width = None;
                        status.height = None;
                        status.codec = None;
                        status.display_id = None;
                        status.geometry_valid = false;
                        status.geometry_invalidated = true;
                        status.closed_reason = Some("window_closed".to_owned());
                        return;
                    }
                }
                status.window = parsed_window;
                return;
            }
            _ => {}
        }
    }
    if let Some(error) = parsed.get("error").filter(|value| !value.is_null()) {
        let code = error
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("v42_stream_error");
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("v42 desktop stream failed");
        let safe = redact_diagnostic_text(
            &format!("{code}: {message}"),
            std::iter::empty::<&str>(),
        );
        if code.eq_ignore_ascii_case("companion_unavailable") {
            status.companion_unavailable = true;
        }
        status.closed_reason = Some(safe);
    }
}

fn parse_window_capture_json(value: &Value) -> Option<V42StreamCaptureRect> {
    let obj = value.as_object()?;
    let i32_field = |key: &str| -> Option<i32> {
        let n = obj.get(key).and_then(Value::as_i64)?;
        i32::try_from(n).ok()
    };
    let u32_field = |key: &str| -> Option<u32> {
        let n = obj.get(key).and_then(Value::as_u64)?;
        u32::try_from(n).ok()
    };
    Some(V42StreamCaptureRect {
        x: i32_field("x")?,
        y: i32_field("y")?,
        width: u32_field("width")?,
        height: u32_field("height")?,
    })
}

fn parse_window_json(value: &Value) -> Option<V42StreamWindow> {
    let obj = value.as_object()?;
    let u32_field = |key: &str| -> Option<u32> {
        obj.get(key)
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
    };
    let string_field = |key: &str| -> Option<String> {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    Some(V42StreamWindow {
        id: u32_field("id").or_else(|| u32_field("window_id")),
        title: string_field("title"),
        app_name: string_field("app_name").or_else(|| string_field("appName")),
        bundle_id: string_field("bundle_id").or_else(|| string_field("bundleId")),
        display_id: u32_field("display_id").or_else(|| u32_field("displayId")),
        capture: obj
            .get("capture")
            .filter(|value| value.is_object())
            .and_then(parse_window_capture_json),
        scale_percent: u32_field("scale_percent").or_else(|| u32_field("scalePercent")),
        width: u32_field("width").filter(|v| *v > 0),
        height: u32_field("height").filter(|v| *v > 0),
    })
}

/// Running `v42 desktop stream` H.264 Annex B child process.
pub struct V42DesktopStream {
    computer_id: String,
    target_id: String,
    argv: Vec<String>,
    parser: AnnexBParser,
    status: Arc<Mutex<V42StreamStatus>>,
    stderr_tail: Arc<Mutex<String>>,
    stdout: Option<tokio::process::ChildStdout>,
    child: Option<tokio::process::Child>,
    closed: bool,
}

impl V42DesktopStream {
    /// Spawns `v42 desktop stream -o - --codec h264 ...` without any `ffmpeg` dependency.
    pub async fn spawn(
        info: &V42CliInfo,
        config: &V42StreamConfig,
    ) -> Result<Self, RemoteDriverError> {
        if !info.has_desktop_stream {
            return Err(RemoteDriverError::CliUpgradeRequired {
                message: format!(
                    "The installed v42 CLI ({}) does not support \"v42 desktop stream\". Upgrade Vibe42 Companion or configure a newer v42 binary.",
                    info.path
                ),
                bin_path: Some(info.path.clone()),
            });
        }
        config.validate()?;
        let computer_id = config.computer_id.trim().to_owned();
        let argv = build_stream_args(config);
        let target_id = config.target_id();
        let requested_window = config.window;
        let (program, full_args) =
            build_program_and_args(Path::new(&info.path), info.binary_kind, &argv);
        let mut cmd = tokio::process::Command::new(&program);
        cmd.args(&full_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_no_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                RemoteDriverError::NotFound(format!(
                    "failed to spawn v42 CLI ({}): {err}",
                    info.path
                ))
            } else {
                RemoteDriverError::ExecutionFailed(format!(
                    "failed to spawn v42 CLI ({}): {err}",
                    info.path
                ))
            }
        })?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let status = Arc::new(Mutex::new(V42StreamStatus::default()));
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = stderr {
            tokio::spawn(drain_stream_stderr(
                stderr,
                Arc::clone(&status),
                Arc::clone(&stderr_tail),
                requested_window,
            ));
        }
        Ok(Self {
            computer_id,
            target_id,
            argv,
            parser: AnnexBParser::new(),
            status,
            stderr_tail,
            stdout,
            child: Some(child),
            closed: false,
        })
    }

    #[must_use]
    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    #[must_use]
    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    #[must_use]
    pub fn computer_id(&self) -> &str {
        &self.computer_id
    }

    pub fn parser_mut(&mut self) -> &mut AnnexBParser {
        &mut self.parser
    }

    pub async fn status(&self) -> V42StreamStatus {
        self.status.lock().await.clone()
    }

    /// Redacted stderr tail.
    pub async fn stderr_tail(&self) -> String {
        let raw = self.stderr_tail.lock().await.clone();
        redact_diagnostic_text(&raw, std::iter::empty::<&str>())
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Reads the next stdout chunk and returns any completed H.264 Access Units.
    ///
    /// EOF flushes the parser boundary and closes the local stream handle.
    pub async fn next_access_units(&mut self) -> Result<Vec<V42AccessUnit>, RemoteDriverError> {
        let Some(stdout) = self.stdout.as_mut() else {
            return Ok(self.parser.flush_boundary());
        };
        let mut buf = [0u8; 64 * 1024];
        match stdout.read(&mut buf).await {
            Ok(0) => {
                self.stdout = None;
                self.closed = true;
                Ok(self.parser.flush_boundary())
            }
            Ok(n) => Ok(self.parser.push(buf.get(..n).unwrap_or(&[]))),
            Err(err) => {
                self.closed = true;
                Err(RemoteDriverError::Transport(
                    redact_diagnostic_text(
                        &format!("v42 desktop stream read failed on {}: {err}", self.computer_id),
                        std::iter::empty::<&str>(),
                    ),
                ))
            }
        }
    }

    /// Explicitly flushes the parser boundary (e.g. after an idle window).
    pub fn flush_boundary(&mut self) -> Vec<V42AccessUnit> {
        self.parser.flush_boundary()
    }

    /// Closes ONLY the local stream child process and stdout handle.
    ///
    /// Never invokes any remote seat, agent, forward, or desktop close command.
    pub async fn disconnect(&mut self) {
        self.closed = true;
        self.stdout = None;
        if let Some(mut child) = self.child.take() {
            if tokio::time::timeout(Duration::from_millis(800), child.wait())
                .await
                .is_err()
            {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_millis(800), child.wait()).await;
            }
        }
    }
}

async fn drain_stream_stderr(
    mut stderr: tokio::process::ChildStderr,
    status: Arc<Mutex<V42StreamStatus>>,
    tail: Arc<Mutex<String>>,
    requested_window: Option<u32>,
) {
    let mut buf = [0u8; 2048];
    let mut pending = String::new();
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let chunk = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[])).into_owned();
                pending.push_str(&chunk);
                while let Some(pos) = pending.find('\n') {
                    let line = pending.get(..pos).unwrap_or("").trim().to_owned();
                    pending = pending.get(pos + 1..).unwrap_or("").to_owned();
                    if line.is_empty() {
                        continue;
                    }
                    let safe_line = redact_diagnostic_text(&line, std::iter::empty::<&str>());
                    {
                        let mut tail_guard = tail.lock().await;
                        tail_guard.push_str(&safe_line);
                        tail_guard.push('\n');
                        trim_tail(&mut tail_guard, 4096);
                    }
                    let mut guard = status.lock().await;
                    apply_stream_stderr_event(&line, &mut guard, requested_window);
                }
            }
            Err(_) => break,
        }
    }
    let remainder = pending.trim().to_owned();
    if !remainder.is_empty() {
        let safe_line = redact_diagnostic_text(&remainder, std::iter::empty::<&str>());
        {
            let mut tail_guard = tail.lock().await;
            tail_guard.push_str(&safe_line);
            tail_guard.push('\n');
            trim_tail(&mut tail_guard, 4096);
        }
        let mut guard = status.lock().await;
        apply_stream_stderr_event(&remainder, &mut guard, requested_window);
    }
}

fn trim_tail(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut cut = text.len() - max_bytes;
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut += 1;
    }
    let tail = text.get(cut..).unwrap_or("").to_owned();
    *text = tail;
}
