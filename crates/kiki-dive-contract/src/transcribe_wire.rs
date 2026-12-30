//! Parent/worker wire protocol for `voice-transcribe.exe` (transcribe.cpp 0.6.0).
//!
//! Transplanted from Handy (`donors/Handy/src-tauri/src/engine_supervisor/protocol.rs`,
//! commit `da0efb5`) with plain-data serde mirrors matching `transcribe-cpp-types 0.6.0`
//! verbatim so the parent daemon and the desktop app NEVER link `transcribe-cpp-sys`.
//!
//! Framing: `[u32 json_len LE][UTF-8 JSON][u32 pcm_bytes_len LE][f32 PCM LE]`.
//! Strict 1:1 request/response over stdio (`--transcribe-worker`, optional `--cpu-only`).
//! JSON is intentional because `transcribe-cpp` serializes `NaN` confidences as `null`.

use std::io::{self, Read, Write};
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// CLI flags shared between parent `EngineSupervisor` and `voice-transcribe.exe`.
pub const TRANSCRIBE_WORKER_FLAG: &str = "--transcribe-worker";
pub const TRANSCRIBE_CPU_ONLY_FLAG: &str = "--cpu-only";
pub const TRANSCRIBE_LOG_LEVEL_ENV: &str = "KIKI_TRANSCRIBE_LOG_LEVEL";
/// Prefix on structured worker stderr log lines (matching Handy `worker.rs:24`).
pub const TRANSCRIBE_LOG_LINE_PREFIX: &str = "\u{1}";

/// Protocol version identifier for release pair validation.
pub const TRANSCRIBE_WIRE_PROTOCOL_VERSION: u32 = 1;

/// Refuse frames larger than 1 GiB (one hour of 16 kHz f32 PCM is ~230 MB).
pub const MAX_SECTION_BYTES: usize = 1 << 30;
const PCM_BYTES_PER_MINUTE: usize = 16_000 * 4 * 60;

// ───────────────────────── Plain-data mirrors of transcribe-cpp-types 0.6.0 ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscribeBackend {
    #[default]
    Auto,
    Cpu,
    CpuAccel,
    Metal,
    Vulkan,
    Cuda,
    Rocm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscribeDeviceType {
    Cpu,
    Gpu,
    Igpu,
    Accel,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscribeTask {
    #[default]
    Transcribe,
    Translate,
    Instruct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscribeTimestampKind {
    None,
    #[default]
    Auto,
    Segment,
    Word,
    Token,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscribePnc {
    #[default]
    Default,
    Off,
    On,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscribeItn {
    #[default]
    Default,
    Off,
    On,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscribeDiarize {
    #[default]
    Default,
    Off,
    On,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscribeStyle {
    #[default]
    Default,
    Verbatim,
    Clean,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscribeCommitPolicy {
    #[default]
    Auto,
    OnFinalize,
    StablePrefix,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscribeCapabilities {
    pub native_sample_rate: i32,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub translate_target_languages: Vec<String>,
    #[serde(default)]
    pub max_timestamp_kind: TranscribeTimestampKind,
    #[serde(default)]
    pub supports_language_detect: bool,
    #[serde(default)]
    pub supports_translate: bool,
    #[serde(default)]
    pub supports_streaming: bool,
    #[serde(default)]
    pub supports_spec_decode: bool,
    #[serde(default)]
    pub max_audio_ms: i64,
}

impl Default for TranscribeCapabilities {
    fn default() -> Self {
        Self {
            native_sample_rate: 16_000,
            languages: Vec::new(),
            translate_target_languages: Vec::new(),
            max_timestamp_kind: TranscribeTimestampKind::Auto,
            supports_language_detect: false,
            supports_translate: false,
            supports_streaming: false,
            supports_spec_decode: false,
            max_audio_ms: 0,
        }
    }
}

/// Wire mirror of `transcribe_cpp_types::RunOptions` (`family` extension passed through as JSON Value).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscribeRunOptions {
    pub task: TranscribeTask,
    pub timestamps: TranscribeTimestampKind,
    pub pnc: TranscribePnc,
    pub itn: TranscribeItn,
    pub diarize: TranscribeDiarize,
    pub transcript_style: TranscribeStyle,
    pub language: Option<String>,
    pub target_language: Option<String>,
    pub keep_special_tags: bool,
    pub spec_k_drafts: i32,
    pub family: Option<Value>,
    pub vocabulary: Vec<String>,
    pub prompt: Option<String>,
    pub prefix: Option<String>,
}

impl Default for TranscribeRunOptions {
    fn default() -> Self {
        Self {
            task: TranscribeTask::Transcribe,
            timestamps: TranscribeTimestampKind::Auto,
            pnc: TranscribePnc::Default,
            itn: TranscribeItn::Default,
            diarize: TranscribeDiarize::Default,
            transcript_style: TranscribeStyle::Default,
            language: None,
            target_language: None,
            keep_special_tags: false,
            spec_k_drafts: -1,
            family: None,
            vocabulary: Vec::new(),
            prompt: None,
            prefix: None,
        }
    }
}

/// Wire mirror of `transcribe_cpp_types::StreamOptions`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscribeStreamOptions {
    pub commit_policy: TranscribeCommitPolicy,
    pub stable_prefix_agreement_n: u32,
    pub family: Option<Value>,
}

/// Wire mirror of `transcribe_cpp_types::StreamUpdate`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscribeStreamUpdate {
    pub result_changed: bool,
    pub is_final: bool,
    pub revision: i32,
    pub input_received_ms: i64,
    pub audio_committed_ms: i64,
    pub buffered_ms: i64,
    pub committed_changed: bool,
    pub tentative_changed: bool,
}

/// Wire mirror of `transcribe_cpp_types::StreamText`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscribeStreamText {
    pub full: String,
    pub committed: String,
    pub tentative: String,
}

impl TranscribeStreamText {
    pub fn display(&self) -> String {
        format!("{}{}", self.committed, self.tentative)
    }
}

fn nan_f32() -> f32 {
    f32::NAN
}

fn nan_from_null<'de, D: Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    if d.is_human_readable() {
        Ok(Option::<f32>::deserialize(d)?.unwrap_or(f32::NAN))
    } else {
        f32::deserialize(d)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscribeSegment {
    pub t0_ms: i64,
    pub t1_ms: i64,
    pub first_word: i32,
    pub n_words: i32,
    pub first_token: i32,
    pub n_tokens: i32,
    pub text: String,
    pub speaker_id: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscribeSpeakerSegment {
    pub t0_ms: i64,
    pub t1_ms: i64,
    pub speaker_id: i32,
    #[serde(default = "nan_f32", deserialize_with = "nan_from_null")]
    pub p: f32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscribeWord {
    pub t0_ms: i64,
    pub t1_ms: i64,
    pub seg_index: i32,
    pub first_token: i32,
    pub n_tokens: i32,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscribeToken {
    pub id: i32,
    #[serde(default = "nan_f32", deserialize_with = "nan_from_null")]
    pub p: f32,
    pub t0_ms: i64,
    pub t1_ms: i64,
    pub seg_index: i32,
    pub word_index: i32,
    pub text: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscribeTimings {
    pub load_ms: f32,
    pub mel_ms: f32,
    pub encode_ms: f32,
    pub decode_ms: f32,
}

/// Wire mirror of `transcribe_cpp_types::Transcript`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscribeTranscript {
    pub text: String,
    pub raw_text: String,
    pub language: Option<String>,
    pub timestamp_kind: TranscribeTimestampKind,
    pub segments: Vec<TranscribeSegment>,
    pub speaker_segments: Vec<TranscribeSpeakerSegment>,
    pub words: Vec<TranscribeWord>,
    pub tokens: Vec<TranscribeToken>,
    pub timings: TranscribeTimings,
}

// ───────────────────────── Request / Response Envelopes ─────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceSelector {
    Auto,
    Key(String),
    Index(usize),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
/// The worker binds these payloads to its native engine types, the parent to serde mirrors.
pub enum Request<Backend, RunOptions, StreamOptions> {
    Hello {
        list_devices: bool,
    },
    Load {
        path: PathBuf,
        backend: Backend,
        device: DeviceSelector,
    },
    Run {
        options: RunOptions,
    },
    StreamBegin {
        run: RunOptions,
        stream: StreamOptions,
    },
    Feed,
    Finalize {
        want_language: bool,
    },
    StreamReset,
    /// Release the currently loaded model/session while keeping the worker alive.
    Unload,
    /// Graceful worker shutdown (stdin EOF also exits cleanly).
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response<Loaded, Transcript, Update, Text> {
    Hello {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol_version: Option<u32>,
        devices: Option<Vec<TranscribeDeviceInfo>>,
    },
    Loaded(Loaded),
    Transcript(Transcript),
    Fed {
        update: Update,
        text: Option<Text>,
    },
    Finalized {
        update: Update,
        text: Text,
        language: Option<String>,
    },
    Ok,
    Error(String),
    BackendError(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscribeDeviceInfo {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub device_type: TranscribeDeviceType,
    pub device_id: Option<String>,
    pub device_uuid: Option<String>,
    pub memory_total: u64,
    pub index: Option<usize>,
    pub key: String,
}

impl TranscribeDeviceInfo {
    pub fn label(&self) -> &str {
        if self.description.is_empty() {
            &self.name
        } else {
            &self.description
        }
    }

    pub fn is_gpu(&self) -> bool {
        matches!(
            self.device_type,
            TranscribeDeviceType::Gpu | TranscribeDeviceType::Igpu
        )
    }
}

/// Persistent device identity matching Handy `protocol.rs:140-147`.
pub fn device_key(kind: &str, device_id: Option<&str>, name: &str) -> String {
    let (identity_kind, identity) = match device_id {
        Some(device_id) => ("id", device_id),
        None => ("name", name),
    };
    serde_json::to_string(&(kind, identity_kind, identity))
        .unwrap_or_else(|_| format!("[\"{kind}\",\"{identity_kind}\",\"{identity}\"]"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadedInfo<Capabilities> {
    pub arch: String,
    pub variant: String,
    pub backend: String,
    pub device: String,
    pub device_uuid: Option<String>,
    pub on_gpu: bool,
    pub capabilities: Capabilities,
    pub supports_initial_prompt: bool,
    pub supports_long_form: bool,
    pub supports_vocabulary: bool,
}

pub type WorkerRequest = Request<TranscribeBackend, TranscribeRunOptions, TranscribeStreamOptions>;
pub type TranscribeLoadedInfo = LoadedInfo<TranscribeCapabilities>;
pub type WorkerResponse = Response<TranscribeLoadedInfo, TranscribeTranscript, TranscribeStreamUpdate, TranscribeStreamText>;

// ───────────────────────── Little-Endian Frame Codec ─────────────────────────

pub fn encode_message<T: Serialize>(message: &T, pcm: Option<&[f32]>) -> io::Result<Vec<u8>> {
    let json = serde_json::to_vec(message).map_err(io::Error::other)?;
    check_section_len(json.len())?;
    let pcm = pcm.unwrap_or(&[]);
    let pcm_byte_len = pcm
        .len()
        .checked_mul(4)
        .ok_or_else(|| io::Error::other("PCM length overflow"))?;
    if check_section_len(pcm_byte_len).is_err() {
        return Err(io::Error::other(format!(
            "audio too long for one transcription: {} minutes (limit {} minutes)",
            pcm_byte_len / PCM_BYTES_PER_MINUTE,
            MAX_SECTION_BYTES / PCM_BYTES_PER_MINUTE,
        )));
    }
    let mut frame = Vec::with_capacity(8 + json.len() + pcm_byte_len);
    frame.extend_from_slice(&(json.len() as u32).to_le_bytes());
    frame.extend_from_slice(&json);
    frame.extend_from_slice(&(pcm_byte_len as u32).to_le_bytes());
    for sample in pcm {
        frame.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(frame)
}

pub fn write_message<T: Serialize>(
    w: &mut impl Write,
    message: &T,
    pcm: Option<&[f32]>,
) -> io::Result<()> {
    w.write_all(&encode_message(message, pcm)?)?;
    w.flush()
}

pub fn read_message<T: for<'de> Deserialize<'de>>(
    r: &mut impl Read,
) -> io::Result<Option<(T, Vec<f32>)>> {
    let mut len = [0u8; 4];
    let mut filled = 0;
    while filled < len.len() {
        match r.read(&mut len[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let json = read_section_body(r, len)?;
    let message = serde_json::from_slice(&json).map_err(io::Error::other)?;
    let pcm_bytes = read_section(r)?;
    if pcm_bytes.len() % 4 != 0 {
        return Err(io::Error::other(
            "PCM section is not a whole number of f32s",
        ));
    }
    let pcm = pcm_bytes
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    Ok(Some((message, pcm)))
}

fn read_section(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    read_section_body(r, len)
}

fn read_section_body(r: &mut impl Read, len: [u8; 4]) -> io::Result<Vec<u8>> {
    let len = u32::from_le_bytes(len) as usize;
    check_section_len(len)?;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn check_section_len(len: usize) -> io::Result<()> {
    if len > MAX_SECTION_BYTES {
        return Err(io::Error::other(format!("frame section too large: {len}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_frame_round_trips_with_pcm_and_nan_confidence() {
        let mut buf = Vec::new();
        let pcm = [0.0f32, -1.0, 0.5, f32::MIN_POSITIVE];
        write_message(
            &mut buf,
            &WorkerRequest::Run {
                options: TranscribeRunOptions::default(),
            },
            Some(&pcm),
        )
        .unwrap();
        let (req, got): (WorkerRequest, Vec<f32>) =
            read_message(&mut buf.as_slice()).unwrap().unwrap();
        assert!(matches!(req, WorkerRequest::Run { .. }));
        assert_eq!(got, pcm);

        // Verify null confidence deserializes back to NaN (matching transcribe-cpp-types 0.6.0).
        let raw_resp = r#"{"Transcript":{"text":"你好世界","raw_text":"你好世界","language":"zh","timestamp_kind":"Token","segments":[],"speaker_segments":[{"t0_ms":0,"t1_ms":500,"speaker_id":1,"p":null}],"words":[],"tokens":[{"id":42,"p":null,"t0_ms":0,"t1_ms":100,"seg_index":0,"word_index":0,"text":"你好"}],"timings":{"load_ms":1.0,"mel_ms":2.0,"encode_ms":3.0,"decode_ms":4.0}}}"#;
        let parsed: WorkerResponse = serde_json::from_str(raw_resp).unwrap();
        match parsed {
            WorkerResponse::Transcript(t) => {
                assert_eq!(t.text, "你好世界");
                assert!(t.tokens[0].p.is_nan());
                assert!(t.speaker_segments[0].p.is_nan());
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn section_limit_is_inclusive_and_fits_the_length_prefix() {
        assert!(check_section_len(MAX_SECTION_BYTES).is_ok());
        assert!(check_section_len(MAX_SECTION_BYTES + 1).is_err());
        assert!(MAX_SECTION_BYTES <= u32::MAX as usize);
    }

    #[test]
    fn device_key_matches_handy_format() {
        assert_eq!(
            device_key("vulkan", Some("0000:01:00.0"), "Vulkan0"),
            r#"["vulkan","id","0000:01:00.0"]"#
        );
        assert_eq!(
            device_key("cpu", None, "CPU"),
            r#"["cpu","name","CPU"]"#
        );
    }

    #[test]
    fn truncated_frame_returns_unexpected_eof() {
        let mut buf = Vec::new();
        write_message(&mut buf, &WorkerRequest::Feed, Some(&[0.25f32; 4])).unwrap();
        for cut in [1, 3, 6, buf.len() - 1] {
            let err = read_message::<WorkerRequest>(&mut &buf[..cut]).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        }
        assert!(read_message::<WorkerRequest>(&mut &[][..]).unwrap().is_none());
    }
}
