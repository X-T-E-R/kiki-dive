//! Zero-gate custom script ASR/TTS execution adapter.
//!
//! No executable allowlist, directory sandbox, shell-metacharacter filtering, mandatory shell
//! ban, or mandatory timeout ceiling: the user's program, args, environment, cwd, and timeout
//! run exactly as configured. `timeout_ms == 0` installs no timeout future at all; only the
//! cancellation token stops execution. Cancellation, positive timeout expiry, and output-stream
//! drop all terminate the full child process tree (including grandchildren).

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use kiki_dive_contract::voice_hub::{
    PcmSampleFormat, ScriptAudioFormat, ScriptAudioVia, ScriptInputMode, ScriptLaunch,
    ScriptOutputSpec, ScriptSpec,
};
use futures::{Stream, StreamExt, stream::BoxStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::models::speech::{CapturePolicy, FailureStreak};
use crate::models::speech::openai::{SpeechSegment, continuous_segments, speech_segments};
use crate::models::tts::{TTS_SAMPLE_RATE_HZ, TtsSynthesisRequest};
use crate::models::{Ctx, Input, ModelError, Output, Pcm, SpeechEvent};

use super::audio_norm::{
    StreamingPcmNormalizer, decode_whole_audio_to_24k, encode_pcm16_wav, looks_like_wav,
};
use super::definitions::redact_voice_text;
use super::process_tree::SupervisedChild;

const ASR_SAMPLE_RATE_HZ: u32 = 16_000;
const STDERR_TAIL_LIMIT: usize = 8 * 1024;
const TTS_STREAM_CHANNEL_CAPACITY: usize = 4;

// ───────────────────────── Shared staged execution primitives ─────────────────────────

/// Stage-tagged execution failure shared by custom script/HTTP and the silent self-test.
#[derive(Clone, Debug)]
pub(crate) struct StageFailure {
    pub(crate) stage: &'static str,
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) retryable: bool,
}

impl StageFailure {
    pub(crate) fn new(
        stage: &'static str,
        code: &'static str,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            stage,
            code,
            message: message.into(),
            retryable,
        }
    }

    pub(crate) fn config(message: impl Into<String>) -> Self {
        Self::new("config", "config_invalid", message, false)
    }

    pub(crate) fn parse(message: impl Into<String>) -> Self {
        Self::new("parse", "parse_failed", message, false)
    }

    pub(crate) fn decode(message: impl Into<String>) -> Self {
        Self::new("decode", "decode_failed", message, false)
    }

    pub(crate) fn cancelled(what: &str) -> Self {
        Self::new("cancelled", "cancelled", format!("{what} cancelled"), false)
    }

    pub(crate) fn timeout(what: &str, timeout_ms: u64) -> Self {
        Self::new(
            "timeout",
            "timeout",
            format!("{what} timed out after {timeout_ms} ms"),
            true,
        )
    }

    /// Whether a live microphone should outlast this failure. A provider that is set up wrong
    /// fails every utterance the same way, so that one is reported by ending the stream.
    fn spares_the_stream(&self) -> bool {
        !matches!(self.code, "cancelled" | "config_invalid" | "spawn_failed")
            && !crate::models::speech::setup_rejected(&self.message)
    }

    pub(crate) fn to_model_error(&self) -> ModelError {
        match self.code {
            "cancelled" => ModelError::Cancelled,
            "config_invalid" => ModelError::Config(self.message.clone()),
            "parse_failed" | "decode_failed" => ModelError::Protocol(self.message.clone()),
            _ => ModelError::Transport(self.message.clone()),
        }
    }
}

/// One normalized 24 kHz mono PCM chunk plus the source audio sample rate it came from.
#[derive(Clone, Debug)]
pub(crate) struct PcmChunk {
    pub(crate) pcm: Pcm,
    pub(crate) source_sample_rate_hz: u32,
}

pub(crate) type PcmChunkStream = BoxStream<'static, Result<PcmChunk, StageFailure>>;

/// Cancels a child token when the owning output stream is dropped (including mid-run).
pub(crate) struct CancelOnDrop(pub(crate) CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Receiver-backed stream whose drop deterministically cancels the producing supervisor,
/// which calls `SupervisedChild::terminate_tree()` and cleans temporary files.
pub(crate) struct GuardedStream<T> {
    pub(crate) rx: mpsc::Receiver<T>,
    pub(crate) _guard: CancelOnDrop,
}

impl<T> Stream for GuardedStream<T> {
    type Item = T;

    fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<T>> {
        self.get_mut().rx.poll_recv(cx)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopReason {
    Cancelled,
    Timeout,
}

/// Cancellation + optional positive timeout signal. `timeout_ms == 0` stores no deadline and
/// never constructs a timer future.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Stop {
    deadline: Option<tokio::time::Instant>,
}

impl Stop {
    pub(crate) fn new(timeout_ms: u64) -> Self {
        Self {
            deadline: if timeout_ms == 0 {
                None
            } else {
                Some(tokio::time::Instant::now() + Duration::from_millis(timeout_ms))
            },
        }
    }

    pub(crate) async fn wait(&self, cancel: &CancellationToken) -> StopReason {
        match self.deadline {
            None => {
                cancel.cancelled().await;
                StopReason::Cancelled
            }
            Some(deadline) => tokio::select! {
                biased;
                _ = cancel.cancelled() => StopReason::Cancelled,
                _ = tokio::time::sleep_until(deadline) => StopReason::Timeout,
            },
        }
    }
}

pub(crate) fn stop_failure(reason: StopReason, what: &str, timeout_ms: u64) -> StageFailure {
    match reason {
        StopReason::Cancelled => StageFailure::cancelled(what),
        StopReason::Timeout => StageFailure::timeout(what, timeout_ms),
    }
}

pub(crate) fn map_decode_error(err: ModelError) -> StageFailure {
    StageFailure::new("decode", "decode_failed", err.to_string(), false)
}

pub(crate) async fn send_chunk(
    tx: &mpsc::Sender<Result<PcmChunk, StageFailure>>,
    chunk: PcmChunk,
    stop: &Stop,
    cancel: &CancellationToken,
    timeout_ms: u64,
    what: &str,
) -> Result<(), StageFailure> {
    if chunk.pcm.is_empty() {
        return Ok(());
    }
    tokio::select! {
        biased;
        reason = stop.wait(cancel) => Err(stop_failure(reason, what, timeout_ms)),
        res = tx.send(Ok(chunk)) => match res {
            Ok(()) => Ok(()),
            Err(_) => Err(StageFailure::cancelled(what)),
        },
    }
}

// ───────────────────────── Placeholders ─────────────────────────

/// Single-pass placeholder replacement inside one argv value / template string.
///
/// Known placeholders are replaced once; `{unknown}` and unmatched braces are preserved
/// verbatim; `{{...}}` escapes `{`/`}` so `{{text}}` renders literally as `{text}`.
pub(crate) fn substitute_placeholders(
    input: &str,
    values: &BTreeMap<&'static str, String>,
) -> String {
    if !input.contains(['{', '}']) {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                    out.push('{');
                    i += 2;
                    continue;
                }
                if let Some(end_rel) = input[i + 1..].find('}') {
                    let end = i + 1 + end_rel;
                    let key = &input[i + 1..end];
                    if !key.contains(['{', '}']) {
                        if let Some(value) = values.get(key) {
                            out.push_str(value);
                        } else {
                            out.push_str(&input[i..=end]);
                        }
                        i = end + 1;
                        continue;
                    }
                }
                out.push('{');
                i += 1;
            }
            b'}' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'}' {
                    out.push('}');
                    i += 2;
                } else {
                    out.push('}');
                    i += 1;
                }
            }
            _ => {
                if let Some(ch) = input[i..].chars().next() {
                    out.push(ch);
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
    }
    out
}

// ───────────────────────── Streaming WAV / raw PCM decoder ─────────────────────────

struct WavFormatInfo {
    sample_rate_hz: u32,
    channels: u16,
    sample_format: PcmSampleFormat,
}

#[derive(Clone, Copy)]
enum WavPhase {
    Riff,
    ChunkHeader,
    Fmt { remaining: usize, pad: usize },
    Skip { remaining: usize },
    Data,
}

/// Incremental RIFF/WAVE header parser; once the `data` chunk starts, every subsequent
/// byte is forwarded as raw PCM sample bytes (ignoring placeholder/unknown data lengths).
struct WavStreamParser {
    buf: Vec<u8>,
    phase: WavPhase,
    fmt_buf: Vec<u8>,
    fmt: Option<WavFormatInfo>,
}

impl WavStreamParser {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            phase: WavPhase::Riff,
            fmt_buf: Vec::new(),
            fmt: None,
        }
    }

    fn fmt(&self) -> Option<WavFormatInfo> {
        self.fmt.as_ref().map(|f| WavFormatInfo {
            sample_rate_hz: f.sample_rate_hz,
            channels: f.channels,
            sample_format: f.sample_format,
        })
    }

    fn data_started(&self) -> bool {
        matches!(self.phase, WavPhase::Data)
    }

    fn push(&mut self, bytes: &[u8]) -> Result<Vec<u8>, StageFailure> {
        if matches!(self.phase, WavPhase::Data) {
            return Ok(bytes.to_vec());
        }
        self.buf.extend_from_slice(bytes);
        let mut consumed = 0usize;
        let mut pcm = Vec::new();
        loop {
            match self.phase {
                WavPhase::Riff => {
                    if self.buf.len() - consumed < 12 {
                        break;
                    }
                    {
                        let riff = &self.buf[consumed..consumed + 12];
                        if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
                            return Err(StageFailure::decode(
                                "audio stream does not start with a RIFF/WAVE header",
                            ));
                        }
                    }
                    consumed += 12;
                    self.phase = WavPhase::ChunkHeader;
                }
                WavPhase::ChunkHeader => {
                    if self.buf.len() - consumed < 8 {
                        break;
                    }
                    let id = self.buf[consumed..consumed + 4].to_vec();
                    let size = u32::from_le_bytes([
                        self.buf[consumed + 4],
                        self.buf[consumed + 5],
                        self.buf[consumed + 6],
                        self.buf[consumed + 7],
                    ]) as usize;
                    consumed += 8;
                    if id == b"fmt " {
                        if size < 16 {
                            return Err(StageFailure::decode("WAV fmt chunk is too short"));
                        }
                        self.fmt_buf.clear();
                        self.phase = WavPhase::Fmt {
                            remaining: size,
                            pad: size & 1,
                        };
                    } else if id == b"data" {
                        if self.fmt.is_none() {
                            return Err(StageFailure::decode(
                                "WAV data chunk appeared before the fmt chunk",
                            ));
                        }
                        self.phase = WavPhase::Data;
                    } else {
                        let remaining = size.saturating_add(size & 1);
                        self.phase = if remaining == 0 {
                            WavPhase::ChunkHeader
                        } else {
                            WavPhase::Skip { remaining }
                        };
                    }
                }
                WavPhase::Fmt { remaining, pad } => {
                    let avail = self.buf.len() - consumed;
                    if avail == 0 {
                        break;
                    }
                    let take = avail.min(remaining);
                    self.fmt_buf
                        .extend_from_slice(&self.buf[consumed..consumed + take]);
                    consumed += take;
                    let next_remaining = remaining - take;
                    if next_remaining == 0 {
                        self.fmt = Some(parse_wav_format(&self.fmt_buf)?);
                        self.phase = if pad > 0 {
                            WavPhase::Skip { remaining: pad }
                        } else {
                            WavPhase::ChunkHeader
                        };
                    } else {
                        self.phase = WavPhase::Fmt {
                            remaining: next_remaining,
                            pad,
                        };
                    }
                }
                WavPhase::Skip { remaining } => {
                    if remaining == 0 {
                        self.phase = WavPhase::ChunkHeader;
                        continue;
                    }
                    let avail = self.buf.len() - consumed;
                    if avail == 0 {
                        break;
                    }
                    let take = avail.min(remaining);
                    consumed += take;
                    let next_remaining = remaining - take;
                    self.phase = if next_remaining == 0 {
                        WavPhase::ChunkHeader
                    } else {
                        WavPhase::Skip {
                            remaining: next_remaining,
                        }
                    };
                }
                WavPhase::Data => {
                    if consumed < self.buf.len() {
                        pcm.extend_from_slice(&self.buf[consumed..]);
                        consumed = self.buf.len();
                    }
                    break;
                }
            }
        }
        if consumed > 0 {
            self.buf.drain(..consumed);
        }
        Ok(pcm)
    }
}

fn parse_wav_format(buf: &[u8]) -> Result<WavFormatInfo, StageFailure> {
    if buf.len() < 16 {
        return Err(StageFailure::decode("WAV fmt chunk is too short"));
    }
    let format_tag = u16::from_le_bytes([buf[0], buf[1]]);
    let channels = u16::from_le_bytes([buf[2], buf[3]]);
    let sample_rate_hz = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let bits = u16::from_le_bytes([buf[14], buf[15]]);
    if channels == 0 || sample_rate_hz == 0 {
        return Err(StageFailure::decode(
            "WAV header declares zero sample rate or channels",
        ));
    }
    let sample_format = match (format_tag, bits) {
        (1, 16) | (0xFFFE, 16) => PcmSampleFormat::S16le,
        (3, 32) | (0xFFFE, 32) => PcmSampleFormat::F32le,
        _ => {
            return Err(StageFailure::decode(format!(
                "unsupported WAV format (tag={format_tag}, bits={bits})"
            )));
        }
    };
    Ok(WavFormatInfo {
        sample_rate_hz,
        channels,
        sample_format,
    })
}

fn build_pcm_normalizer(
    sample_rate_hz: Option<u32>,
    channels: Option<u16>,
    sample_format: Option<PcmSampleFormat>,
) -> Result<StreamingPcmNormalizer, StageFailure> {
    let hz = sample_rate_hz.ok_or_else(|| {
        StageFailure::decode(
            "raw PCM audio requires explicit sampleRateHz (unknown format will not guess 24 kHz)",
        )
    })?;
    let ch = channels.unwrap_or(1);
    let sf = sample_format.unwrap_or(PcmSampleFormat::S16le);
    StreamingPcmNormalizer::new(hz, ch, sf).map_err(map_decode_error)
}

enum DecoderPhase {
    Detect { buf: Vec<u8> },
    Wav {
        parser: WavStreamParser,
        normalizer: Option<StreamingPcmNormalizer>,
    },
    Pcm(StreamingPcmNormalizer),
}

/// Streaming audio decoder shared by custom script stdout and custom HTTP bodies/SSE events.
/// Handles declared raw PCM (with explicit rate/channels/sample format), streaming RIFF/WAVE
/// headers, and `Auto` header probing, normalizing everything to 24 kHz mono `i16` PCM.
pub(crate) struct StreamingAudioDecoder {
    sample_rate_hz: Option<u32>,
    channels: Option<u16>,
    sample_format: Option<PcmSampleFormat>,
    phase: DecoderPhase,
    total_output_samples: u64,
}

impl StreamingAudioDecoder {
    pub(crate) fn new(
        format: ScriptAudioFormat,
        sample_rate_hz: Option<u32>,
        channels: Option<u16>,
        sample_format: Option<PcmSampleFormat>,
    ) -> Result<Self, StageFailure> {
        let phase = match format {
            ScriptAudioFormat::Wav => DecoderPhase::Wav {
                parser: WavStreamParser::new(),
                normalizer: None,
            },
            ScriptAudioFormat::Pcm => {
                DecoderPhase::Pcm(build_pcm_normalizer(sample_rate_hz, channels, sample_format)?)
            }
            ScriptAudioFormat::Auto => DecoderPhase::Detect { buf: Vec::new() },
        };
        Ok(Self {
            sample_rate_hz,
            channels,
            sample_format,
            phase,
            total_output_samples: 0,
        })
    }

    pub(crate) fn source_hz(&self) -> Option<u32> {
        match &self.phase {
            DecoderPhase::Detect { .. } => None,
            DecoderPhase::Wav { normalizer, .. } => normalizer.as_ref().map(|n| n.source_hz()),
            DecoderPhase::Pcm(n) => Some(n.source_hz()),
        }
    }

    pub(crate) fn declared_source_hz(&self) -> u32 {
        self.source_hz()
            .or(self.sample_rate_hz)
            .unwrap_or(TTS_SAMPLE_RATE_HZ)
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Pcm, StageFailure> {
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        if matches!(self.phase, DecoderPhase::Detect { .. }) {
            let buffered = if let DecoderPhase::Detect { buf } = &mut self.phase {
                buf.extend_from_slice(bytes);
                if buf.len() < 12 {
                    return Ok(Vec::new());
                }
                std::mem::take(buf)
            } else {
                unreachable!("checked Detect above")
            };
            if looks_like_wav(&buffered[..12]) {
                let mut parser = WavStreamParser::new();
                let pcm_bytes = parser.push(&buffered)?;
                self.phase = DecoderPhase::Wav {
                    parser,
                    normalizer: None,
                };
                return self.feed_wav_bytes(pcm_bytes);
            }
            let mut normalizer =
                build_pcm_normalizer(self.sample_rate_hz, self.channels, self.sample_format)?;
            let out = normalizer.push_bytes(&buffered);
            self.total_output_samples += out.len() as u64;
            self.phase = DecoderPhase::Pcm(normalizer);
            return Ok(out);
        }
        let out = match &mut self.phase {
            DecoderPhase::Wav { parser, normalizer } => {
                let pcm_bytes = parser.push(bytes)?;
                if pcm_bytes.is_empty() {
                    Vec::new()
                } else {
                    if normalizer.is_none() {
                        let fmt = parser
                            .fmt()
                            .ok_or_else(|| StageFailure::decode("WAV header missing fmt chunk"))?;
                        *normalizer = Some(
                            StreamingPcmNormalizer::new(
                                fmt.sample_rate_hz,
                                fmt.channels,
                                fmt.sample_format,
                            )
                            .map_err(map_decode_error)?,
                        );
                    }
                    normalizer
                        .as_mut()
                        .map(|n| n.push_bytes(&pcm_bytes))
                        .unwrap_or_default()
                }
            }
            DecoderPhase::Pcm(normalizer) => normalizer.push_bytes(bytes),
            DecoderPhase::Detect { .. } => Vec::new(),
        };
        self.total_output_samples += out.len() as u64;
        Ok(out)
    }

    pub(crate) fn finish(&mut self) -> Result<Pcm, StageFailure> {
        let mut trailing = Vec::new();
        let detect_buffered = if let DecoderPhase::Detect { buf } = &mut self.phase {
            Some(std::mem::take(buf))
        } else {
            None
        };
        if let Some(buffered) = detect_buffered {
            if !buffered.is_empty() {
                if buffered.len() >= 12 && looks_like_wav(&buffered[..12]) {
                    let mut parser = WavStreamParser::new();
                    let pcm_bytes = parser.push(&buffered)?;
                    self.phase = DecoderPhase::Wav {
                        parser,
                        normalizer: None,
                    };
                    trailing = self.feed_wav_bytes(pcm_bytes)?;
                } else {
                    let mut normalizer = build_pcm_normalizer(
                        self.sample_rate_hz,
                        self.channels,
                        self.sample_format,
                    )?;
                    trailing = normalizer.push_bytes(&buffered);
                    normalizer.finish().map_err(map_decode_error)?;
                    self.total_output_samples += trailing.len() as u64;
                    self.phase = DecoderPhase::Pcm(normalizer);
                }
            }
        } else {
            match &mut self.phase {
                DecoderPhase::Pcm(normalizer) => {
                    normalizer.finish().map_err(map_decode_error)?;
                }
                DecoderPhase::Wav { parser, normalizer } => {
                    if !parser.data_started() {
                        return Err(StageFailure::decode(
                            "WAV stream ended before the data chunk",
                        ));
                    }
                    if let Some(normalizer) = normalizer.as_ref() {
                        normalizer.finish().map_err(map_decode_error)?;
                    }
                }
                DecoderPhase::Detect { .. } => {}
            }
        }
        if self.total_output_samples == 0 {
            return Err(StageFailure::new(
                "decode",
                "empty_audio",
                "audio stream contained zero PCM samples",
                false,
            ));
        }
        Ok(trailing)
    }

    fn feed_wav_bytes(&mut self, pcm_bytes: Vec<u8>) -> Result<Pcm, StageFailure> {
        if pcm_bytes.is_empty() {
            return Ok(Vec::new());
        }
        let out = match &mut self.phase {
            DecoderPhase::Wav { parser, normalizer } => {
                if normalizer.is_none() {
                    let fmt = parser
                        .fmt()
                        .ok_or_else(|| StageFailure::decode("WAV header missing fmt chunk"))?;
                    *normalizer = Some(
                        StreamingPcmNormalizer::new(
                            fmt.sample_rate_hz,
                            fmt.channels,
                            fmt.sample_format,
                        )
                        .map_err(map_decode_error)?,
                    );
                }
                normalizer
                    .as_mut()
                    .map(|n| n.push_bytes(&pcm_bytes))
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        self.total_output_samples += out.len() as u64;
        Ok(out)
    }
}

/// Decode a complete audio payload (`wav`, `pcm`, or `auto` sniff) into one 24 kHz mono chunk.
pub(crate) fn decode_whole_chunk(
    bytes: &[u8],
    format: ScriptAudioFormat,
    sample_rate_hz: Option<u32>,
    channels: Option<u16>,
    sample_format: Option<PcmSampleFormat>,
) -> Result<PcmChunk, StageFailure> {
    if bytes.is_empty() {
        return Err(StageFailure::new(
            "decode",
            "empty_audio",
            "audio payload was empty",
            false,
        ));
    }
    let (pcm, source_hz) =
        decode_whole_audio_to_24k(bytes, format, sample_rate_hz, channels, sample_format)
            .map_err(map_decode_error)?;
    if pcm.is_empty() {
        return Err(StageFailure::new(
            "decode",
            "empty_audio",
            "audio payload decoded zero samples",
            false,
        ));
    }
    Ok(PcmChunk {
        pcm,
        source_sample_rate_hz: source_hz,
    })
}

pub(crate) fn json_pointer_string(
    value: &serde_json::Value,
    pointer: &str,
) -> Result<String, StageFailure> {
    let target = if pointer.is_empty() {
        Some(value)
    } else {
        value.pointer(pointer)
    };
    let target = target.ok_or_else(|| {
        StageFailure::parse(format!("JSON pointer '{pointer}' was not found in response"))
    })?;
    target.as_str().map(str::to_owned).ok_or_else(|| {
        StageFailure::parse(format!(
            "JSON pointer '{pointer}' did not resolve to a string"
        ))
    })
}

pub(crate) fn pcm16_to_le_bytes(pcm: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pcm.len() * 2);
    for sample in pcm {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

fn trim_trailing_newlines(text: &str) -> &str {
    text.trim_end_matches(['\r', '\n'])
}

// ───────────────────────── Script bindings, env & command construction ─────────────────────────

#[derive(Clone, Default)]
struct ScriptBindings {
    text: String,
    audio_path: Option<String>,
    output_path: Option<String>,
    model: String,
    voice: String,
    sample_rate: u32,
    channels: u16,
}

impl ScriptBindings {
    fn placeholders(&self) -> BTreeMap<&'static str, String> {
        BTreeMap::from([
            (
                "audio_path",
                self.audio_path.clone().unwrap_or_default(),
            ),
            ("text", self.text.clone()),
            (
                "output_path",
                self.output_path.clone().unwrap_or_default(),
            ),
            ("model", self.model.clone()),
            ("voice", self.voice.clone()),
            ("sample_rate", self.sample_rate.to_string()),
            ("channels", self.channels.to_string()),
        ])
    }

    fn kiki_env(&self) -> BTreeMap<&'static str, String> {
        let mut env = BTreeMap::from([
            ("KIKI_TEXT", self.text.clone()),
            ("KIKI_MODEL", self.model.clone()),
            ("KIKI_VOICE", self.voice.clone()),
            ("KIKI_SAMPLE_RATE", self.sample_rate.to_string()),
            ("KIKI_CHANNELS", self.channels.to_string()),
        ]);
        if let Some(path) = &self.audio_path {
            env.insert("KIKI_AUDIO_PATH", path.clone());
        }
        if let Some(path) = &self.output_path {
            env.insert("KIKI_OUTPUT_PATH", path.clone());
        }
        env
    }
}

fn script_secrets(spec: &ScriptSpec, extra: &[String]) -> Vec<String> {
    fn push_secret(secrets: &mut Vec<String>, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.len() >= 3
            && !(trimmed.starts_with('{') && trimmed.ends_with('}'))
            && !secrets.iter().any(|existing| existing == trimmed)
        {
            secrets.push(trimmed.to_owned());
        }
    }
    let mut secrets: Vec<String> = Vec::new();
    for value in spec.env.values() {
        push_secret(&mut secrets, value);
    }
    let args: &[String] = match &spec.launch {
        ScriptLaunch::Argv { args, .. } | ScriptLaunch::Shell { args, .. } => args,
    };
    for arg in args {
        if let Some((_, rhs)) = arg.split_once('=') {
            push_secret(&mut secrets, rhs);
        } else if !arg.starts_with('-') {
            push_secret(&mut secrets, arg);
        }
    }
    for secret in extra {
        if !secret.is_empty() && !secrets.iter().any(|existing| existing == secret) {
            secrets.push(secret.clone());
        }
    }
    secrets
}

fn resolve_cwd(config_dir: &Path, cwd: Option<&str>) -> PathBuf {
    match cwd {
        Some(raw) if !raw.is_empty() => {
            let path = Path::new(raw);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                config_dir.join(path)
            }
        }
        _ => config_dir.to_path_buf(),
    }
}

fn resolve_program(program: &str, cwd: &Path) -> PathBuf {
    let path = Path::new(program);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let explicit_relative =
        program.starts_with('.') || program.contains('/') || program.contains('\\');
    if explicit_relative {
        cwd.join(path)
    } else {
        PathBuf::from(program)
    }
}

#[cfg(windows)]
fn is_cmd_program(program: &Path) -> bool {
    program
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cmd"))
}

#[cfg(windows)]
fn is_batch_program(program: &Path) -> bool {
    program
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
        })
}

#[cfg(windows)]
fn batch_command(
    program: &Path,
    args: &[String],
    shell_command: Option<&str>,
) -> Command {
    let quote_cmd = |value: &str| value.replace('"', "\"\"");
    let mut inner = format!("\"{}\"", quote_cmd(&program.to_string_lossy()));
    for arg in args {
        inner.push_str(" \"");
        inner.push_str(&quote_cmd(arg));
        inner.push('"');
    }
    if let Some(command) = shell_command {
        inner.push_str(" \"");
        inner.push_str(&quote_cmd(command));
        inner.push('"');
    }
    let cmd_exe = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
    let mut cmd = Command::new(cmd_exe);
    cmd.args(["/D", "/S", "/C"]);
    cmd.raw_arg(format!("\"{inner}\""));
    cmd
}

fn build_program_command(
    program: &Path,
    args: &[String],
    shell_command: Option<&str>,
) -> Result<Command, StageFailure> {
    #[cfg(windows)]
    {
        if let Some(command) = shell_command {
            if is_cmd_program(program) {
                let mut cmd = Command::new(program);
                cmd.args(args);
                cmd.raw_arg(format!("\"{command}\""));
                return Ok(cmd);
            }
        }
        if is_batch_program(program) {
            return Ok(batch_command(program, args, shell_command));
        }
    }
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(command) = shell_command {
        cmd.arg(command);
    }
    Ok(cmd)
}

fn build_script_command(
    spec: &ScriptSpec,
    config_dir: &Path,
    bindings: &ScriptBindings,
    stdin_piped: bool,
) -> Result<Command, StageFailure> {
    let cwd = resolve_cwd(config_dir, spec.cwd.as_deref());
    let placeholders = bindings.placeholders();
    let mut cmd = match &spec.launch {
        ScriptLaunch::Argv { program, args } => {
            let program_sub = substitute_placeholders(program, &placeholders);
            let resolved = resolve_program(&program_sub, &cwd);
            let substituted_args: Vec<String> = args
                .iter()
                .map(|arg| substitute_placeholders(arg, &placeholders))
                .collect();
            build_program_command(&resolved, &substituted_args, None)?
        }
        ScriptLaunch::Shell {
            program,
            args,
            command,
        } => {
            // Shell interpreter program + args + command are passed verbatim; model text and
            // audio paths travel through KIKI_* environment variables / stdin instead of being
            // spliced into shell source.
            let resolved = resolve_program(program, &cwd);
            build_program_command(&resolved, args, Some(command))?
        }
    };
    cmd.current_dir(&cwd);
    if !spec.inherit_env {
        cmd.env_clear();
    }
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
    for (key, value) in bindings.kiki_env() {
        cmd.env(key, value);
    }
    if stdin_piped {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    Ok(cmd)
}

// ───────────────────────── Process supervision ─────────────────────────

struct CollectedProcess {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr_tail: Vec<u8>,
}

async fn drain_stderr(mut stderr: Option<tokio::process::ChildStderr>) -> Vec<u8> {
    let mut tail = Vec::new();
    let Some(pipe) = stderr.as_mut() else {
        return tail;
    };
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > STDERR_TAIL_LIMIT {
                    let excess = tail.len() - STDERR_TAIL_LIMIT;
                    tail.drain(..excess);
                }
            }
        }
    }
    tail
}

async fn wait_exit_status(
    child: &mut SupervisedChild,
    stop: &Stop,
    cancel: &CancellationToken,
) -> Result<std::io::Result<ExitStatus>, StopReason> {
    tokio::select! {
        biased;
        reason = stop.wait(cancel) => Err(reason),
        status = child.child.wait() => Ok(status),
    }
}

fn stderr_summary_suffix(stderr_tail: &[u8]) -> String {
    if stderr_tail.is_empty() {
        String::new()
    } else {
        format!(" (stderr [REDACTED], {} bytes)", stderr_tail.len())
    }
}

fn exit_failure(
    status: ExitStatus,
    stderr_tail: &[u8],
    _secrets: &[String],
) -> Option<StageFailure> {
    if status.success() {
        return None;
    }
    // Never echo raw child stderr into error receipts or runtime warning logs:
    // scripts may print arbitrary argv values (e.g. `--key <secret>`) or tokens on failure.
    let suffix = stderr_summary_suffix(stderr_tail);
    let message = match status.code() {
        Some(code) => format!("custom script exited with code {code}{suffix}"),
        None => format!("custom script terminated without an exit code{suffix}"),
    };
    Some(StageFailure::new("exit", "exit_nonzero", message, false))
}

async fn spawn_and_collect(
    cmd: Command,
    stdin_bytes: Option<Vec<u8>>,
    stop: Stop,
    cancel: &CancellationToken,
    timeout_ms: u64,
    secrets: &[String],
    what: &'static str,
) -> Result<CollectedProcess, StageFailure> {
    let mut child = SupervisedChild::spawn(cmd).map_err(|err| {
        StageFailure::new(
            "spawn",
            "spawn_failed",
            format!(
                "failed to spawn {what}: {}",
                redact_voice_text(&err.to_string(), secrets)
            ),
            false,
        )
    })?;
    let stdout = child.child.stdout.take();
    let stderr = child.child.stderr.take();
    let child_stdin = child.child.stdin.take();
    let mut stdin_task = stdin_bytes.map(|bytes| {
        tokio::spawn(async move {
            if let Some(mut pipe) = child_stdin {
                let _ = pipe.write_all(&bytes).await;
                let _ = pipe.shutdown().await;
            }
        })
    });
    let mut stderr_task = tokio::spawn(drain_stderr(stderr));
    let mut stdout_task = tokio::spawn(async move {
        let mut stdout = stdout;
        let mut out = Vec::new();
        if let Some(pipe) = stdout.as_mut() {
            pipe.read_to_end(&mut out).await?;
        }
        Ok::<_, std::io::Error>(out)
    });

    let exit_result = wait_exit_status(&mut child, &stop, cancel).await;
    let outcome: Result<CollectedProcess, StageFailure> = match exit_result {
        Err(reason) => Err(stop_failure(reason, what, timeout_ms)),
        Ok(Err(err)) => Err(StageFailure::new(
            "exit",
            "wait_failed",
            redact_voice_text(&format!("failed waiting for {what}: {err}"), secrets),
            false,
        )),
        Ok(Ok(status)) => {
            let stdout_res = tokio::select! {
                biased;
                reason = stop.wait(cancel) => Err(stop_failure(reason, what, timeout_ms)),
                res = &mut stdout_task => match res.map_err(std::io::Error::from).flatten() {
                    Ok(bytes) => Ok(bytes),
                    Err(err) => Err(StageFailure::new(
                        "exit",
                        "read_failed",
                        redact_voice_text(
                            &format!("failed collecting {what} stdout: {err}"),
                            secrets,
                        ),
                        false,
                    )),
                },
            };
            let stderr_res = tokio::select! {
                biased;
                reason = stop.wait(cancel) => Err(stop_failure(reason, what, timeout_ms)),
                res = &mut stderr_task => match res {
                    Ok(bytes) => Ok(bytes),
                    Err(err) => Err(StageFailure::new(
                        "exit",
                        "wait_failed",
                        redact_voice_text(
                            &format!("failed collecting {what} stderr: {err}"),
                            secrets,
                        ),
                        false,
                    )),
                },
            };
            match (stdout_res, stderr_res) {
                (Ok(stdout), Ok(stderr_tail)) => Ok(CollectedProcess {
                    status,
                    stdout,
                    stderr_tail,
                }),
                (Err(err), _) | (_, Err(err)) => Err(err),
            }
        }
    };
    if outcome.is_err() {
        child.terminate_tree().await;
    }
    if let Some(task) = stdin_task.take() {
        task.abort();
    }
    stdout_task.abort();
    stderr_task.abort();
    outcome
}

// ───────────────────────── ASR execution ─────────────────────────

fn decode_asr_output(
    bytes: &[u8],
    output: &ScriptOutputSpec,
    secrets: &[String],
) -> Result<String, StageFailure> {
    match output {
        ScriptOutputSpec::Text => {
            let text = std::str::from_utf8(bytes).map_err(|err| {
                StageFailure::parse(redact_voice_text(
                    &format!("ASR script stdout was not valid UTF-8: {err}"),
                    secrets,
                ))
            })?;
            Ok(trim_trailing_newlines(text).to_owned())
        }
        ScriptOutputSpec::Json { pointer } => {
            let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|err| {
                StageFailure::parse(redact_voice_text(
                    &format!("ASR script stdout was not valid JSON: {err}"),
                    secrets,
                ))
            })?;
            json_pointer_string(&value, pointer).map_err(|failure| StageFailure {
                message: redact_voice_text(&failure.message, secrets),
                ..failure
            })
        }
        ScriptOutputSpec::Audio { .. } => Err(StageFailure::config(
            "custom script ASR requires a text or json output spec",
        )),
    }
}

pub(crate) async fn run_script_asr_once_staged(
    spec: &ScriptSpec,
    config_dir: &Path,
    pcm_16k: &[i16],
    cancel: &CancellationToken,
) -> Result<String, StageFailure> {
    match spec.output {
        ScriptOutputSpec::Text | ScriptOutputSpec::Json { .. } => {}
        ScriptOutputSpec::Audio { .. } => {
            return Err(StageFailure::config(
                "custom script ASR requires a text or json output spec",
            ));
        }
    }
    let secrets = script_secrets(spec, &[]);
    let timeout_ms = spec.timeout_ms;
    let tempdir = tempfile::tempdir().map_err(|err| {
        StageFailure::new(
            "spawn",
            "tempdir_failed",
            redact_voice_text(&format!("failed to create temporary directory: {err}"), &secrets),
            false,
        )
    })?;
    let mut bindings = ScriptBindings {
        sample_rate: ASR_SAMPLE_RATE_HZ,
        channels: 1,
        ..Default::default()
    };
    let stdin_bytes: Option<Vec<u8>> = match spec.input {
        ScriptInputMode::AudioPath => {
            let wav = encode_pcm16_wav(pcm_16k, ASR_SAMPLE_RATE_HZ).map_err(|err| {
                StageFailure::new(
                    "decode",
                    "encode_failed",
                    redact_voice_text(&err.to_string(), &secrets),
                    false,
                )
            })?;
            let path = tempdir.path().join("audio.wav");
            std::fs::write(&path, &wav).map_err(|err| {
                StageFailure::new(
                    "spawn",
                    "io_failed",
                    redact_voice_text(&format!("failed to write temporary audio file: {err}"), &secrets),
                    false,
                )
            })?;
            bindings.audio_path = Some(path.to_string_lossy().into_owned());
            None
        }
        ScriptInputMode::StdinWav => {
            let wav = encode_pcm16_wav(pcm_16k, ASR_SAMPLE_RATE_HZ).map_err(|err| {
                StageFailure::new(
                    "decode",
                    "encode_failed",
                    redact_voice_text(&err.to_string(), &secrets),
                    false,
                )
            })?;
            Some(wav)
        }
        ScriptInputMode::StdinPcm => Some(pcm16_to_le_bytes(pcm_16k)),
        ScriptInputMode::StdinText | ScriptInputMode::TextArg => {
            return Err(StageFailure::config(
                "custom script ASR input must be audioPath, stdinWav, or stdinPcm",
            ));
        }
    };
    let stdin_piped = stdin_bytes.is_some();
    let cmd = build_script_command(spec, config_dir, &bindings, stdin_piped)?;
    let stop = Stop::new(timeout_ms);
    let collected = spawn_and_collect(
        cmd,
        stdin_bytes,
        stop,
        cancel,
        timeout_ms,
        &secrets,
        "custom script ASR",
    )
    .await?;
    if let Some(failure) = exit_failure(collected.status, &collected.stderr_tail, &secrets) {
        return Err(failure);
    }
    decode_asr_output(&collected.stdout, &spec.output, &secrets)
}

/// Run one custom script ASR invocation over 16 kHz mono PCM and return the decoded transcript.
pub async fn run_script_asr_once(
    spec: &ScriptSpec,
    config_dir: &Path,
    pcm_16k: &[i16],
    cancel: &CancellationToken,
) -> Result<String, ModelError> {
    run_script_asr_once_staged(spec, config_dir, pcm_16k, cancel)
        .await
        .map_err(|failure| failure.to_model_error())
}

fn append_asr_chunk(text: &mut String, chunk: &str) {
    if !text.is_empty()
        && !chunk.is_empty()
        && !text.ends_with(char::is_whitespace)
        && !chunk.starts_with(char::is_whitespace)
    {
        text.push(' ');
    }
    text.push_str(chunk);
}

/// Shared live-mic utterance driver for custom script/HTTP ASR.
///
/// Reuses `speech::openai`'s segmentation gate and `speech::capture_segmented` policy so a continuously
/// open microphone stream commits exactly one recognition call per spoken utterance, never calls
/// the provider during silence or previews, and still flushes a single burst at EOF when no
/// capture policy is installed.
pub(in crate::models) fn spawn_segmented_asr<F, Fut>(
    mut ctx: Ctx,
    pcm: Input<Pcm>,
    policy: Option<CapturePolicy>,
    what: &'static str,
    cancel: CancellationToken,
    mut recognize: F,
) -> Output<SpeechEvent>
where
    F: FnMut(Vec<i16>, CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<String, StageFailure>> + Send + 'static,
{
    let guard = CancelOnDrop(cancel.clone());
    ctx.cancellation_token = cancel.clone();
    // Custom timeoutMs=0 ignores the caller deadline; cancellation alone owns the stream.
    ctx.deadline = tokio::time::Instant::now() + Duration::from_secs(u32::MAX.into());
    let controlled = policy.is_some();
    let eof_silence = policy.as_ref().map(|cfg| cfg.silence.max(1));
    let (tx, rx) = mpsc::channel::<Result<SpeechEvent, ModelError>>(4);
    tokio::spawn(async move {
        // In controlled live-mic mode the primitive only commits on a real pause. Closing the
        // source stream is a pause too, so append one silence window to flush the last utterance.
        let pcm = match eof_silence {
            Some(samples) => pcm
                .chain(futures::stream::once(async move { vec![0i16; samples] }))
                .boxed(),
            None => pcm,
        };
        let mut segments = speech_segments(ctx, pcm, policy, false);
        if controlled {
            segments = continuous_segments(segments);
        }
        let mut prefix = String::new();
        let mut dropped = false;
        let mut failures = FailureStreak::default();
        let result: Result<(), StageFailure> = async {
            loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(StageFailure::cancelled(what)),
                    next = segments.next() => next,
                };
                let Some(segment) = next else { break };
                let segment = segment.map_err(|err| match err {
                    ModelError::Cancelled => StageFailure::cancelled(what),
                    other => StageFailure::decode(redact_voice_text(&other.to_string(), &[])),
                })?;
                let event = match segment {
                    // Lets the speaker interrupt playback; a recording has nothing to interrupt.
                    SpeechSegment::Start if controlled => SpeechEvent::SpeechStarted,
                    SpeechSegment::Start | SpeechSegment::Early(_) | SpeechSegment::Retract => {
                        continue;
                    }
                    SpeechSegment::Lost => {
                        prefix.clear();
                        dropped = false;
                        SpeechEvent::SpeechEnded
                    }
                    SpeechSegment::Upload { samples, finish } => {
                        if !samples.is_empty() && !dropped {
                            match recognize(samples, cancel.clone()).await {
                                Ok(text) => {
                                    failures.reset();
                                    append_asr_chunk(&mut prefix, &text);
                                }
                                Err(failure)
                                    if controlled
                                        && failure.spares_the_stream()
                                        && failures.tolerates() =>
                                {
                                    // A missing segment invalidates the whole command.
                                    tracing::warn!(
                                        "{what} failed, dropping this utterance: {}",
                                        failure.message
                                    );
                                    prefix.clear();
                                    dropped = true;
                                }
                                Err(failure) => return Err(failure),
                            }
                        }
                        if !finish {
                            continue;
                        }
                        dropped = false;
                        let text = std::mem::take(&mut prefix);
                        if text.is_empty() {
                            SpeechEvent::SpeechEnded
                        } else {
                            SpeechEvent::Final(text)
                        }
                    }
                };
                if tx.send(Ok(event)).await.is_err() {
                    return Ok(());
                }
            }
            Ok(())
        }
        .await;
        if let Err(failure) = result {
            let _ = tx.send(Err(failure.to_model_error())).await;
        }
    });
    Box::pin(GuardedStream { rx, _guard: guard })
}

pub fn open_script_asr(
    spec: ScriptSpec,
    config_dir: PathBuf,
    ctx: Ctx,
    pcm: Input<Pcm>,
) -> Output<SpeechEvent> {
    // A script is a process the user runs on this machine, so it may hear audio before the wake
    // word like any other local recognizer.
    crate::models::speech::capture_segmented(ctx, pcm, true, move |ctx, pcm, policy| {
        let cancel = ctx.cancellation_token.child_token();
        let recognize = move |samples: Vec<i16>, call_cancel: CancellationToken| {
            let spec = spec.clone();
            let config_dir = config_dir.clone();
            async move {
                run_script_asr_once_staged(&spec, &config_dir, &samples, &call_cancel).await
            }
        };
        spawn_segmented_asr(ctx, pcm, policy, "custom script ASR", cancel, recognize)
    })
}

// ───────────────────────── TTS execution ─────────────────────────

async fn drive_script_tts(
    spec: ScriptSpec,
    config_dir: PathBuf,
    text: String,
    model: String,
    voice: String,
    cancel: CancellationToken,
    tx: &mpsc::Sender<Result<PcmChunk, StageFailure>>,
) -> Result<(), StageFailure> {
    let secrets = script_secrets(&spec, &[text.clone()]);
    let (via, format, streaming, sample_rate_hz, channels, sample_format) = match &spec.output {
        ScriptOutputSpec::Audio {
            via,
            format,
            streaming,
            sample_rate_hz,
            channels,
            sample_format,
        } => (
            *via,
            *format,
            *streaming,
            *sample_rate_hz,
            *channels,
            *sample_format,
        ),
        _ => {
            return Err(StageFailure::config(
                "custom script TTS requires an audio output spec",
            ));
        }
    };
    if !matches!(
        spec.input,
        ScriptInputMode::StdinText | ScriptInputMode::TextArg
    ) {
        return Err(StageFailure::config(
            "custom script TTS input must be stdinText or textArg",
        ));
    }
    let timeout_ms = spec.timeout_ms;
    let what = "custom script TTS";
    let tempdir = tempfile::tempdir().map_err(|err| {
        StageFailure::new(
            "spawn",
            "tempdir_failed",
            redact_voice_text(&format!("failed to create temporary directory: {err}"), &secrets),
            false,
        )
    })?;
    let file_name = match format {
        ScriptAudioFormat::Wav => "output.wav",
        ScriptAudioFormat::Pcm => "output.pcm",
        ScriptAudioFormat::Auto => "output.audio",
    };
    let output_path = tempdir.path().join(file_name);
    let bindings = ScriptBindings {
        text: text.clone(),
        output_path: Some(output_path.to_string_lossy().into_owned()),
        model,
        voice,
        sample_rate: sample_rate_hz.unwrap_or(TTS_SAMPLE_RATE_HZ),
        channels: channels.unwrap_or(1),
        audio_path: None,
    };
    let stdin_bytes = if spec.input == ScriptInputMode::StdinText {
        Some(text.as_bytes().to_vec())
    } else {
        None
    };
    let stdin_piped = stdin_bytes.is_some();
    let cmd = build_script_command(&spec, &config_dir, &bindings, stdin_piped)?;
    let stop = Stop::new(timeout_ms);
    if streaming && via == ScriptAudioVia::Stdout {
        let result = stream_script_tts_stdout(
            cmd,
            stdin_bytes,
            format,
            sample_rate_hz,
            channels,
            sample_format,
            stop,
            cancel.clone(),
            timeout_ms,
            &secrets,
            tx,
        )
        .await;
        drop(tempdir);
        return result;
    }
    let collected = spawn_and_collect(
        cmd,
        stdin_bytes,
        stop,
        &cancel,
        timeout_ms,
        &secrets,
        what,
    )
    .await?;
    if let Some(failure) = exit_failure(collected.status, &collected.stderr_tail, &secrets) {
        return Err(failure);
    }
    let bytes: Vec<u8> = match via {
        ScriptAudioVia::Stdout => collected.stdout,
        ScriptAudioVia::OutputPath => match tokio::fs::read(&output_path).await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(StageFailure::new(
                    "exit",
                    "output_missing",
                    "custom script did not create the output file",
                    false,
                ));
            }
            Err(err) => {
                return Err(StageFailure::new(
                    "exit",
                    "output_read_failed",
                    redact_voice_text(&format!("failed to read custom script output file: {err}"), &secrets),
                    false,
                ));
            }
        },
    };
    let chunk = decode_whole_chunk(
        &bytes,
        format,
        sample_rate_hz,
        channels,
        sample_format,
    )?;
    send_chunk(tx, chunk, &stop, &cancel, timeout_ms, what).await?;
    drop(tempdir);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stream_script_tts_stdout(
    cmd: Command,
    stdin_bytes: Option<Vec<u8>>,
    format: ScriptAudioFormat,
    sample_rate_hz: Option<u32>,
    channels: Option<u16>,
    sample_format: Option<PcmSampleFormat>,
    stop: Stop,
    cancel: CancellationToken,
    timeout_ms: u64,
    secrets: &[String],
    tx: &mpsc::Sender<Result<PcmChunk, StageFailure>>,
) -> Result<(), StageFailure> {
    let what = "custom script TTS";
    let mut child = SupervisedChild::spawn(cmd).map_err(|err| {
        StageFailure::new(
            "spawn",
            "spawn_failed",
            format!(
                "failed to spawn {what}: {}",
                redact_voice_text(&err.to_string(), secrets)
            ),
            false,
        )
    })?;
    let stdout = child.child.stdout.take();
    let stderr = child.child.stderr.take();
    let child_stdin = child.child.stdin.take();
    let mut stdin_task = stdin_bytes.map(|bytes| {
        tokio::spawn(async move {
            if let Some(mut pipe) = child_stdin {
                let _ = pipe.write_all(&bytes).await;
                let _ = pipe.shutdown().await;
            }
        })
    });
    let mut stderr_task = tokio::spawn(drain_stderr(stderr));
    let mut stdout = stdout;
    let outcome: Result<(), StageFailure> = async {
        let mut decoder =
            StreamingAudioDecoder::new(format, sample_rate_hz, channels, sample_format)?;
        let mut buf = [0u8; 8192];
        loop {
            let read_res: std::io::Result<usize> = match stdout.as_mut() {
                Some(pipe) => tokio::select! {
                    biased;
                    reason = stop.wait(&cancel) => return Err(stop_failure(reason, what, timeout_ms)),
                    res = pipe.read(&mut buf) => res,
                },
                None => Ok(0),
            };
            let n = read_res.map_err(|err| {
                StageFailure::new(
                    "exit",
                    "read_failed",
                    redact_voice_text(&format!("failed reading {what} stdout: {err}"), secrets),
                    false,
                )
            })?;
            if n == 0 {
                break;
            }
            let pcm = decoder.push(&buf[..n])?;
            if !pcm.is_empty() {
                let source_hz = decoder.declared_source_hz();
                send_chunk(
                    tx,
                    PcmChunk {
                        pcm,
                        source_sample_rate_hz: source_hz,
                    },
                    &stop,
                    &cancel,
                    timeout_ms,
                    what,
                )
                .await?;
            }
        }
        let status = match wait_exit_status(&mut child, &stop, &cancel).await {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                return Err(StageFailure::new(
                    "exit",
                    "wait_failed",
                    redact_voice_text(&format!("failed waiting for {what}: {err}"), secrets),
                    false,
                ));
            }
            Err(reason) => return Err(stop_failure(reason, what, timeout_ms)),
        };
        let stderr_tail = tokio::select! {
            biased;
            reason = stop.wait(&cancel) => return Err(stop_failure(reason, what, timeout_ms)),
            res = &mut stderr_task => res.unwrap_or_default(),
        };
        if let Some(failure) = exit_failure(status, &stderr_tail, secrets) {
            return Err(failure);
        }
        let trailing = decoder.finish()?;
        if !trailing.is_empty() {
            let source_hz = decoder.declared_source_hz();
            send_chunk(
                tx,
                PcmChunk {
                    pcm: trailing,
                    source_sample_rate_hz: source_hz,
                },
                &stop,
                &cancel,
                timeout_ms,
                what,
            )
            .await?;
        }
        Ok(())
    }
    .await;
    if outcome.is_err() {
        child.terminate_tree().await;
    }
    if let Some(task) = stdin_task.take() {
        task.abort();
    }
    stderr_task.abort();
    outcome
}

pub(crate) fn open_script_tts_stream_staged(
    spec: ScriptSpec,
    config_dir: PathBuf,
    text: String,
    model: String,
    voice: String,
    cancel: CancellationToken,
) -> PcmChunkStream {
    let (tx, rx) = mpsc::channel::<Result<PcmChunk, StageFailure>>(TTS_STREAM_CHANNEL_CAPACITY);
    let stream_cancel = cancel.child_token();
    let guard = CancelOnDrop(stream_cancel.clone());
    tokio::spawn(async move {
        let result = drive_script_tts(
            spec,
            config_dir,
            text,
            model,
            voice,
            stream_cancel,
            &tx,
        )
        .await;
        if let Err(failure) = result {
            let _ = tx.send(Err(failure)).await;
        }
    });
    Box::pin(GuardedStream { rx, _guard: guard })
}

/// Run one custom script TTS invocation and stream normalized 24 kHz mono PCM chunks.
pub fn open_script_tts_stream(
    spec: ScriptSpec,
    config_dir: PathBuf,
    text: String,
    cancel: CancellationToken,
) -> Output<Pcm> {
    let stream = open_script_tts_stream_staged(
        spec,
        config_dir,
        text,
        String::new(),
        String::new(),
        cancel,
    );
    Box::pin(
        stream.map(|item| {
            item.map(|chunk| chunk.pcm)
                .map_err(|failure| failure.to_model_error())
        }),
    )
}

pub fn open_script_tts(
    spec: ScriptSpec,
    config_dir: PathBuf,
    ctx: Ctx,
    safe_text: String,
    profile: TtsSynthesisRequest,
) -> Output<Pcm> {
    // Only the cancellation token applies; `ctx.deadline` never truncates custom execution.
    let cancel = ctx.cancellation_token.clone();
    let stream = open_script_tts_stream_staged(
        spec,
        config_dir,
        safe_text,
        profile.model,
        profile.voice,
        cancel,
    );
    Box::pin(
        stream.map(|item| {
            item.map(|chunk| chunk.pcm)
                .map_err(|failure| failure.to_model_error())
        }),
    )
}

