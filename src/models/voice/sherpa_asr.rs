//! Sherpa-ONNX 2.0.4 streaming & offline ASR adapter (Wave 3-A2).
//!
//! Design anchors: `DESIGN_LOCAL_VOICE_HUB_63A.md` §1.4, §5.1–§5.2.
//!
//! Core invariants owned here:
//! - `open_sherpa_asr` takes the controlled capture policy synchronously through
//!   `speech::capture_segmented(..., true, ...)` so a truly local recognizer can stand in as the
//!   `local_only` wake-word input. Native recognizers, the optional Sherpa offline refiner
//!   and Silero VAD live on one persistent owning worker thread per slot that is cached in
//!   `VoiceRuntime::cached_workers` (fingerprint = package canonical key + engine options +
//!   VAD tuning + refiner), so consecutive opens reuse the loaded model instead of rebuilding
//!   it. A session is attached to the cached worker; overlapping sessions fall back to a
//!   temporary owner. A crashed worker is evicted and rebuilt on the next open.
//!   `PackageLeaseLock` read leases are held for the cached worker and the active session;
//!   `resident = true` is published only after the native objects were created successfully.
//! - Optional second pass: a Sherpa offline refiner runs on the owning thread (synchronous);
//!   a `transcribe_cpp` refiner routes each finished utterance through
//!   `transcribe_asr::refine_utterance` with a bounded wait (`waitTimeoutMs`, default 2500 ms).
//!   The first pass is previewed as `Partial`; exactly one `Final` is emitted per utterance
//!   (refined text on success, first pass on timeout/failure). When a new utterance begins
//!   before the second pass returns, the old utterance commits its first pass and the late
//!   result is discarded instead of overwriting or double-emitting `Final`.
//! - Silero VAD receives 512-sample (32 ms) windows at 16 kHz. A `detected()` rising edge
//!   emits `SpeechStarted` immediately (barge-in never waits for a segment final). Short
//!   utterances keep `CapturePolicy.minimum` (`control.min_speech_ms`, default 100 ms).
//!   `SpeechEvent::EmergencyStop` is never constructed here.
//! - X-ASR online transducers stream partial hypotheses as full replacements. A partial
//!   that arrives before the VAD rising edge is buffered so `SpeechStarted` is always
//!   emitted before the first `Partial` (the dialogue owner clears its preview on
//!   `SpeechStarted`). Continuous mode lets the online endpoint cut utterances by default;
//!   selecting `endpointMode=silero` disables the online endpoint rule and lets the VAD
//!   segment boundary finalize instead. EOF feeds ~0.3 s of zero tail padding,
//!   `input_finished()`, and drains `is_ready`/`decode`.
//! - A non-empty utterance emits exactly one `Final` and never a trailing `SpeechEnded`
//!   (a trailing `SpeechEnded` would cancel the owner's in-flight addressability check).
//!   Empty speech emits `SpeechEnded` only.
//! - Offline recipes (SenseVoice / Paraformer / Moonshine / Whisper / Parakeet / Canary)
//!   decode Silero VAD segments or a whole PTT buffer on EOF.
//! - Hotwords are only injected for an explicit `modified_beam_search` decoding method
//!   together with a matching modeling unit (`bpe.model` / `modeling_unit`); `greedy_search`
//!   never receives fake hotword switches.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use kiki_dive_contract::voice_hub::{
    InputCapability, InstalledPackageReceipt, LayoutEntry, PackageRef, VoiceBinding, VoiceScope,
    VoiceSlot,
};
use futures::{FutureExt, StreamExt, stream};
use serde_json::Value;
use sherpa_onnx::{
    OfflineCanaryModelConfig, OfflineMoonshineModelConfig, OfflineParaformerModelConfig,
    OfflineRecognizer, OfflineRecognizerConfig, OfflineSenseVoiceModelConfig,
    OfflineTransducerModelConfig, OfflineWhisperModelConfig, OnlineParaformerModelConfig,
    OnlineRecognizer, OnlineRecognizerConfig, OnlineStream, OnlineTransducerModelConfig,
    SileroVadModelConfig, VadModelConfig, VoiceActivityDetector,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::models::speech::{CapturePolicy, capture_segmented};
use crate::models::{Ctx, Input, ModelError, Output, Pcm, SpeechEvent, SpeechRevision, UtteranceId};

use super::receipts::{load_receipt, resolve_layout_file};
use super::runtime::{SlotLeaseGuard, VoiceRuntime};

/// Capture and model sample rate (mono 16 kHz).
pub const CAPTURE_SAMPLE_RATE: i32 = 16_000;
/// Silero VAD window at 16 kHz: 512 samples = 32 ms.
pub const SILERO_WINDOW_SAMPLES: usize = 512;
/// Tail zero padding appended before `input_finished()` (streaming_zipformer.rs:96–112).
pub const TAIL_PADDING_SECONDS: f32 = 0.3;
/// Internal Silero VAD circular buffer length in seconds.
const VAD_BUFFER_SECONDS: f32 = 30.0;

fn tail_padding_samples() -> usize {
    (CAPTURE_SAMPLE_RATE as f32 * TAIL_PADDING_SECONDS).round() as usize
}

// ───────────────────────────── Model families ─────────────────────────────

/// Supported sherpa-onnx ASR recipes built from an installed package receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsrModelFamily {
    /// Streaming Zipformer transducer (X-ASR 480 ms, punctuation built in).
    OnlineTransducer,
    /// Streaming Paraformer (bilingual zh-en).
    OnlineParaformer,
    /// Offline SenseVoice (`auto` language, ITN).
    SenseVoice,
    /// Offline Paraformer.
    Paraformer,
    /// Offline Moonshine v1 (preprocessor/encoder/uncached_decoder/cached_decoder) or v2
    /// (encoder + merged_decoder).
    Moonshine,
    /// Offline Whisper.
    Whisper,
    /// Offline NeMo Parakeet TDT transducer (`model_type = nemo_transducer`).
    ParakeetTransducer,
    /// Offline NeMo Canary.
    Canary,
}

impl AsrModelFamily {
    pub fn is_online(self) -> bool {
        matches!(self, Self::OnlineTransducer | Self::OnlineParaformer)
    }
}

/// Endpoint ownership for online streaming recognition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointMode {
    /// Online recognizer endpoint rules cut utterances (continuous default).
    Online,
    /// Silero VAD segment end cuts utterances; online auto-endpoint is disabled.
    Silero,
}

/// Silero VAD tuning derived from the controlled capture policy and binding options.
#[derive(Clone, Debug)]
pub struct VadTuning {
    pub threshold: f32,
    pub min_speech_duration: f32,
    pub min_silence_duration: f32,
    pub max_speech_duration: f32,
    pub window_size: i32,
    pub sample_rate: i32,
    pub num_threads: i32,
    pub provider: Option<String>,
    pub debug: bool,
}

impl Default for VadTuning {
    fn default() -> Self {
        Self {
            threshold: 0.5,
            min_speech_duration: 0.1,
            min_silence_duration: 0.6,
            max_speech_duration: 20.0,
            window_size: SILERO_WINDOW_SAMPLES as i32,
            sample_rate: CAPTURE_SAMPLE_RATE,
            num_threads: 1,
            provider: Some("cpu".to_owned()),
            debug: false,
        }
    }
}

impl VadTuning {
    /// Build VAD tuning from the controlled capture policy sample counts.
    ///
    /// `min_speech_samples` / `silence_samples` come from `CapturePolicy.minimum` and
    /// `CapturePolicy.silence` (`control.min_speech_ms` / `control.min_silence_ms` scaled
    /// to 16 kHz samples). When absent (direct open / self-test), options or defaults
    /// (100 ms / 600 ms) apply.
    pub fn for_capture(
        min_speech_samples: usize,
        silence_samples: usize,
        options: &BTreeMap<String, Value>,
    ) -> Result<Self, ModelError> {
        let mut tuning = Self::default();
        if let Some(v) = opt_f64(options, &["vadThreshold", "vad_threshold", "threshold"])? {
            tuning.threshold = v as f32;
        }
        tuning.min_speech_duration = if min_speech_samples > 0 {
            min_speech_samples as f32 / CAPTURE_SAMPLE_RATE as f32
        } else {
            opt_u64(options, &["minSpeechMs", "min_speech_ms"])?.unwrap_or(100) as f32 / 1000.0
        };
        tuning.min_silence_duration = if silence_samples > 0 {
            silence_samples as f32 / CAPTURE_SAMPLE_RATE as f32
        } else {
            opt_u64(options, &["minSilenceMs", "min_silence_ms"])?.unwrap_or(600) as f32 / 1000.0
        };
        if let Some(v) = opt_f64(options, &["maxSpeechDuration", "max_speech_duration"])? {
            tuning.max_speech_duration = v as f32;
        }
        if let Some(v) = opt_u64(options, &["numThreads", "num_threads"])? {
            tuning.num_threads = v as i32;
        }
        if let Some(v) = opt_bool(options, &["debug"])? {
            tuning.debug = v;
        }
        if let Some(v) = opt_string(options, &["provider"])? {
            if !v.trim().is_empty() {
                tuning.provider = Some(v);
            }
        }
        tuning.validate()?;
        Ok(tuning)
    }

    pub fn validate(&self) -> Result<(), ModelError> {
        if !self.threshold.is_finite() || self.threshold <= 0.0 || self.threshold >= 1.0 {
            return Err(ModelError::Config(
                "sherpa VAD threshold must be a finite number in (0, 1)".into(),
            ));
        }
        if !self.min_speech_duration.is_finite() || self.min_speech_duration <= 0.0 {
            return Err(ModelError::Config(
                "sherpa VAD min_speech_duration must be > 0".into(),
            ));
        }
        if !self.min_silence_duration.is_finite() || self.min_silence_duration <= 0.0 {
            return Err(ModelError::Config(
                "sherpa VAD min_silence_duration must be > 0".into(),
            ));
        }
        if !self.max_speech_duration.is_finite()
            || self.max_speech_duration < self.min_speech_duration
        {
            return Err(ModelError::Config(
                "sherpa VAD max_speech_duration must be >= min_speech_duration".into(),
            ));
        }
        if self.window_size != SILERO_WINDOW_SAMPLES as i32 {
            return Err(ModelError::Config(format!(
                "sherpa Silero VAD at 16 kHz requires window_size = {SILERO_WINDOW_SAMPLES}"
            )));
        }
        if self.sample_rate != CAPTURE_SAMPLE_RATE {
            return Err(ModelError::Config(format!(
                "sherpa VAD requires sample_rate = {CAPTURE_SAMPLE_RATE}"
            )));
        }
        if self.num_threads <= 0 {
            return Err(ModelError::Config(
                "sherpa VAD numThreads must be > 0".into(),
            ));
        }
        Ok(())
    }
}

// ─────────────────────────── Utterance state machine ───────────────────────────

#[derive(Debug)]
struct ActiveUtterance {
    id: UtteranceId,
    revision: SpeechRevision,
    started: bool,
    pending_partial: Option<String>,
    last_emitted_partial: String,
}

/// Pure event state machine for one ASR stream.
///
/// It tracks the internal `UtteranceId` / `SpeechRevision` for each utterance and enforces
/// the dialogue owner's ordering contract:
/// - partial previews that arrive before the VAD onset (`SpeechStarted`) are buffered and
///   released immediately after `SpeechStarted`, never before it;
/// - a committed non-empty utterance emits exactly one `Final` and never a trailing
///   `SpeechEnded`;
/// - empty speech emits `SpeechEnded` only;
/// - `SpeechEvent::EmergencyStop` is never produced.
#[derive(Debug)]
pub struct UtteranceTracker {
    next_utterance: u64,
    active: Option<ActiveUtterance>,
    any_final: bool,
    /// True while a `SpeechEnded` clearance is still pending (silent stream start or an
    /// utterance that has not yet been committed or cleared).
    awaiting_clearance: bool,
}

impl Default for UtteranceTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl UtteranceTracker {
    pub fn new() -> Self {
        Self {
            next_utterance: 0,
            active: None,
            any_final: false,
            awaiting_clearance: true,
        }
    }

    pub fn current_utterance(&self) -> Option<UtteranceId> {
        self.active.as_ref().map(|a| a.id)
    }

    pub fn current_revision(&self) -> SpeechRevision {
        self.active
            .as_ref()
            .map_or(SpeechRevision(0), |a| a.revision)
    }

    pub fn is_started(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.started)
    }

    pub fn any_final(&self) -> bool {
        self.any_final
    }

    fn ensure_active(&mut self) -> &mut ActiveUtterance {
        if self.active.is_none() {
            self.next_utterance = self.next_utterance.saturating_add(1);
            let id = UtteranceId(self.next_utterance);
            self.active = Some(ActiveUtterance {
                id,
                revision: SpeechRevision(0),
                started: false,
                pending_partial: None,
                last_emitted_partial: String::new(),
            });
        }
        // `self.active` was ensured to be `Some` above.
        self.active.as_mut().expect("active utterance inserted")
    }

    /// VAD `detected()` rising edge (or an equivalent explicit onset).
    ///
    /// Emits `SpeechStarted` once per utterance and immediately releases a preview that
    /// arrived before the onset.
    pub fn on_speech_onset(&mut self) -> Vec<SpeechEvent> {
        let mut events = Vec::new();
        {
            let active = self.ensure_active();
            if active.started {
                return events;
            }
            active.started = true;
        }
        self.awaiting_clearance = true;
        events.push(SpeechEvent::SpeechStarted);
        if let Some(active) = self.active.as_mut() {
            if let Some(preview) = active.pending_partial.take() {
                if !preview.is_empty() {
                    active.last_emitted_partial = preview.clone();
                    active.revision = SpeechRevision(active.revision.0.saturating_add(1));
                    events.push(SpeechEvent::Partial(preview));
                }
            }
        }
        events
    }

    /// Streaming partial hypothesis (full replacement, already trimmed by the caller).
    ///
    /// Before `SpeechStarted` the latest preview is buffered (not emitted); after onset it
    /// is emitted immediately when it differs from the previous preview.
    pub fn on_partial(&mut self, text: &str) -> Vec<SpeechEvent> {
        let text = text.trim();
        if text.is_empty() {
            return Vec::new();
        }
        let active = self.ensure_active();
        if !active.started {
            active.pending_partial = Some(text.to_owned());
            return Vec::new();
        }
        if active.last_emitted_partial == text {
            return Vec::new();
        }
        active.last_emitted_partial = text.to_owned();
        active.revision = SpeechRevision(active.revision.0.saturating_add(1));
        vec![SpeechEvent::Partial(text.to_owned())]
    }

    /// Utterance boundary (online endpoint, Silero segment end, or a decoded segment).
    ///
    /// Non-empty text commits exactly one `Final` (never followed by `SpeechEnded`);
    /// empty text clears an open utterance with `SpeechEnded` only.
    pub fn on_final(&mut self, text: &str) -> Vec<SpeechEvent> {
        let text = text.trim();
        if text.is_empty() {
            let had_activity = self.active.as_ref().is_some_and(|a| {
                a.started || a.pending_partial.is_some() || !a.last_emitted_partial.is_empty()
            });
            self.active = None;
            if had_activity {
                self.awaiting_clearance = false;
                return vec![SpeechEvent::SpeechEnded];
            }
            return Vec::new();
        }
        let active = self.ensure_active();
        active.revision = SpeechRevision(active.revision.0.saturating_add(1));
        active.last_emitted_partial = text.to_owned();
        active.pending_partial = None;
        self.active = None;
        self.any_final = true;
        self.awaiting_clearance = false;
        vec![SpeechEvent::Final(text.to_owned())]
    }

    /// End of input after tail padding and drain.
    ///
    /// A non-empty final commits once; empty speech emits `SpeechEnded` only when an
    /// utterance is open or the stream never committed a `Final` (pure silence). A valid
    /// `Final` is never followed by `SpeechEnded`.
    pub fn on_eof(&mut self, final_text: &str) -> Vec<SpeechEvent> {
        let text = final_text.trim();
        if !text.is_empty() {
            return self.on_final(text);
        }
        let had_activity = self.active.as_ref().is_some_and(|a| {
            a.started || a.pending_partial.is_some() || !a.last_emitted_partial.is_empty()
        });
        self.active = None;
        if had_activity || (self.awaiting_clearance && !self.any_final) {
            self.awaiting_clearance = false;
            return vec![SpeechEvent::SpeechEnded];
        }
        Vec::new()
    }
}

// ───────────────────────────── Option helpers ─────────────────────────────

fn opt_value<'a>(
    options: &'a BTreeMap<String, Value>,
    keys: &[&'a str],
) -> Option<(&'a str, &'a Value)> {
    for key in keys {
        if let Some(value) = options.get(*key) {
            return Some((*key, value));
        }
    }
    None
}

pub(super) fn opt_string(
    options: &BTreeMap<String, Value>,
    keys: &[&str],
) -> Result<Option<String>, ModelError> {
    let Some((key, value)) = opt_value(options, keys) else {
        return Ok(None);
    };
    match value {
        Value::String(s) => Ok(Some(s.clone())),
        Value::Null => Ok(None),
        _ => Err(ModelError::Config(format!(
            "sherpa option '{key}' must be a string"
        ))),
    }
}

pub(super) fn opt_bool(options: &BTreeMap<String, Value>, keys: &[&str]) -> Result<Option<bool>, ModelError> {
    let Some((key, value)) = opt_value(options, keys) else {
        return Ok(None);
    };
    match value {
        Value::Bool(b) => Ok(Some(*b)),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(Some(true)),
            "false" | "0" | "no" | "off" | "" => Ok(Some(false)),
            _ => Err(ModelError::Config(format!(
                "sherpa option '{key}' must be a boolean"
            ))),
        },
        Value::Number(n) => n
            .as_i64()
            .map(|v| Some(v != 0))
            .ok_or_else(|| ModelError::Config(format!("sherpa option '{key}' must be a boolean"))),
        _ => Err(ModelError::Config(format!(
            "sherpa option '{key}' must be a boolean"
        ))),
    }
}

pub(super) fn opt_f64(options: &BTreeMap<String, Value>, keys: &[&str]) -> Result<Option<f64>, ModelError> {
    let Some((key, value)) = opt_value(options, keys) else {
        return Ok(None);
    };
    match value {
        Value::Number(n) => n
            .as_f64()
            .map(Some)
            .ok_or_else(|| ModelError::Config(format!("sherpa option '{key}' must be a number"))),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map(Some)
            .map_err(|_| ModelError::Config(format!("sherpa option '{key}' must be a number"))),
        Value::Null => Ok(None),
        _ => Err(ModelError::Config(format!(
            "sherpa option '{key}' must be a number"
        ))),
    }
}

pub(super) fn opt_u64(options: &BTreeMap<String, Value>, keys: &[&str]) -> Result<Option<u64>, ModelError> {
    let Some((key, value)) = opt_value(options, keys) else {
        return Ok(None);
    };
    match value {
        Value::Number(n) => n.as_u64().map(Some).ok_or_else(|| {
            ModelError::Config(format!("sherpa option '{key}' must be a non-negative integer"))
        }),
        Value::String(s) => s.trim().parse::<u64>().map(Some).map_err(|_| {
            ModelError::Config(format!("sherpa option '{key}' must be a non-negative integer"))
        }),
        Value::Null => Ok(None),
        _ => Err(ModelError::Config(format!(
            "sherpa option '{key}' must be a non-negative integer"
        ))),
    }
}

fn positive_option_f32(
    options: &BTreeMap<String, Value>,
    keys: &[&str],
    default: f32,
    label: &str,
) -> Result<f32, ModelError> {
    match opt_f64(options, keys)? {
        Some(v) if v.is_finite() && v > 0.0 => Ok(v as f32),
        Some(_) => Err(ModelError::Config(format!(
            "sherpa option '{label}' must be a finite number > 0 (seconds)"
        ))),
        None => Ok(default),
    }
}

pub(super) fn normalize_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

// ─────────────────────────── Layout resolution ───────────────────────────

fn required_layout_path(
    receipt: &InstalledPackageReceipt,
    role: &str,
    context: &str,
) -> Result<PathBuf, ModelError> {
    if !receipt.layout.contains_key(role) {
        return Err(ModelError::Config(format!(
            "{context}: package '{}' layout is missing required role '{role}'",
            receipt.package.id
        )));
    }
    resolve_layout_file(receipt, role).ok_or_else(|| {
        ModelError::Config(format!(
            "{context}: package '{}' layout role '{role}' cannot be resolved inside the package root",
            receipt.package.id
        ))
    })
}

fn optional_layout_path(receipt: &InstalledPackageReceipt, role: &str) -> Option<PathBuf> {
    if !receipt.layout.contains_key(role) {
        return None;
    }
    resolve_layout_file(receipt, role)
}

pub(super) fn resolve_package_relative(
    receipt: &InstalledPackageReceipt,
    raw: &str,
) -> Result<PathBuf, ModelError> {
    let path = Path::new(raw);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return Err(ModelError::Config(format!(
            "sherpa option path '{raw}' escapes the package root"
        )));
    }
    Ok(Path::new(&receipt.root_path).join(path))
}

fn layout_contains_silero_hint(receipt: &InstalledPackageReceipt) -> bool {
    receipt.layout.values().any(|entry| match entry {
        LayoutEntry::Single(s) => s.to_ascii_lowercase().contains("silero_vad"),
        LayoutEntry::Multiple(list) => list
            .iter()
            .any(|s| s.to_ascii_lowercase().contains("silero_vad")),
    })
}

fn silero_path_from_receipt(receipt: &InstalledPackageReceipt) -> Option<PathBuf> {
    for role in ["silero_vad", "silero", "vad", "silero_vad_model"] {
        if let Some(path) = resolve_layout_file(receipt, role) {
            return Some(path);
        }
    }
    let identity = format!("{} {}", receipt.package.id, receipt.name).to_ascii_lowercase();
    let is_vad_package = identity.contains("silero") || identity.contains("vad");
    if layout_contains_silero_hint(receipt) {
        for role in receipt.layout.keys() {
            if let Some(path) = resolve_layout_file(receipt, role) {
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().contains("silero_vad"))
                {
                    return Some(path);
                }
            }
        }
    }
    if is_vad_package {
        for role in ["model", "model_path", "onnx"] {
            if let Some(path) = resolve_layout_file(receipt, role) {
                return Some(path);
            }
        }
        let default = Path::new(&receipt.root_path).join("silero_vad.onnx");
        if default.is_file() {
            return Some(default);
        }
    }
    None
}

/// Resolve `silero_vad.onnx` from the package itself or one of its declared dependencies
/// (`sherpa:silero-vad`). Missing receipts or files surface as `ModelError::Unavailable`.
pub fn resolve_silero_vad_path(
    receipt: &InstalledPackageReceipt,
    config_dir: &Path,
) -> Result<PathBuf, ModelError> {
    if let Some(path) = silero_path_from_receipt(receipt) {
        if path.is_file() {
            return Ok(path);
        }
        return Err(ModelError::Unavailable(format!(
            "sherpa Silero VAD model file is missing at {}",
            path.display()
        )));
    }
    let mut dependency_errors = Vec::new();
    for dependency in &receipt.dependencies {
        match load_receipt(config_dir, dependency) {
            Ok(dep_receipt) => {
                if let Some(path) = silero_path_from_receipt(&dep_receipt) {
                    if path.is_file() {
                        return Ok(path);
                    }
                    return Err(ModelError::Unavailable(format!(
                        "sherpa Silero VAD model file is missing at {}",
                        path.display()
                    )));
                }
            }
            Err(error) => dependency_errors.push(format!("{}: {}", dependency.canonical_key(), error.message)),
        }
    }
    let detail = if dependency_errors.is_empty() {
        String::new()
    } else {
        format!(" (dependency receipt errors: {})", dependency_errors.join("; "))
    };
    Err(ModelError::Unavailable(format!(
        "sherpa ASR package '{}' requires a Silero VAD model (silero_vad.onnx); no dependency provides one{detail}",
        receipt.package.canonical_key()
    )))
}

// ───────────────────────────── Family inference ─────────────────────────────

fn parse_family_name(raw: &str) -> Result<AsrModelFamily, ModelError> {
    let token = normalize_token(raw);
    let family = if token.contains("sensevoice") {
        AsrModelFamily::SenseVoice
    } else if token.contains("moonshine") {
        AsrModelFamily::Moonshine
    } else if token.contains("whisper") {
        AsrModelFamily::Whisper
    } else if token.contains("canary") {
        AsrModelFamily::Canary
    } else if token.contains("parakeet") || token.contains("nemotransducer") {
        AsrModelFamily::ParakeetTransducer
    } else if token.contains("paraformer") {
        if token.contains("streaming") || token.contains("online") {
            AsrModelFamily::OnlineParaformer
        } else {
            AsrModelFamily::Paraformer
        }
    } else if token.contains("xasr")
        || token.contains("zipformer")
        || token.contains("onlinetransducer")
        || token.contains("streamingtransducer")
    {
        AsrModelFamily::OnlineTransducer
    } else if token == "transducer" {
        AsrModelFamily::ParakeetTransducer
    } else {
        return Err(ModelError::Config(format!(
            "unsupported sherpa ASR family '{raw}' (expected one of: x-asr, streaming_paraformer, sense_voice, paraformer, moonshine, whisper, parakeet, canary)"
        )));
    };
    Ok(family)
}

/// Infer the sherpa ASR recipe family from explicit options, receipt identity/features, and
/// layout roles. Explicit `options.family` (or `modelFamily` / `recipe` / `modelType`)
/// always wins.
pub fn infer_asr_family(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<AsrModelFamily, ModelError> {
    if let Some(explicit) = opt_string(
        options,
        &["family", "modelFamily", "recipe", "modelType", "model_type"],
    )? {
        if !explicit.trim().is_empty() {
            return parse_family_name(explicit.trim());
        }
    }

    let mut haystack = format!(
        "{} {} {}",
        receipt.package.id, receipt.name, receipt.package.package_key
    )
    .to_ascii_lowercase();
    if let Some(capabilities) = &receipt.probed_capabilities {
        haystack.push(' ');
        haystack.push_str(&capabilities.features.join(" ").to_ascii_lowercase());
    }
    let has = |role: &str| receipt.layout.contains_key(role);
    let online_input = receipt
        .probed_capabilities
        .as_ref()
        .is_some_and(|capabilities| capabilities.input == InputCapability::Online);

    if haystack.contains("sense-voice")
        || haystack.contains("sense_voice")
        || haystack.contains("sensevoice")
    {
        return Ok(AsrModelFamily::SenseVoice);
    }
    if haystack.contains("moonshine") {
        return Ok(AsrModelFamily::Moonshine);
    }
    if haystack.contains("whisper") {
        return Ok(AsrModelFamily::Whisper);
    }
    if haystack.contains("canary") {
        return Ok(AsrModelFamily::Canary);
    }
    if haystack.contains("parakeet")
        || haystack.contains("nemo_transducer")
        || haystack.contains("nemo-transducer")
        || haystack.contains("parakeet-tdt")
    {
        return Ok(AsrModelFamily::ParakeetTransducer);
    }
    if haystack.contains("paraformer") {
        let streaming = haystack.contains("streaming")
            || haystack.contains("online")
            || has("joiner")
            || (has("encoder") && has("decoder") && !has("model"));
        return Ok(if streaming {
            AsrModelFamily::OnlineParaformer
        } else {
            AsrModelFamily::Paraformer
        });
    }
    if haystack.contains("x-asr")
        || haystack.contains("x_asr")
        || haystack.contains("xasr")
        || haystack.contains("zipformer")
        || haystack.contains("480ms")
    {
        return Ok(if has("encoder") && has("decoder") && !has("joiner") {
            AsrModelFamily::OnlineParaformer
        } else {
            AsrModelFamily::OnlineTransducer
        });
    }

    // Layout shape heuristics.
    if has("preprocessor")
        || has("merged_decoder")
        || has("uncached_decoder")
        || has("cached_decoder")
    {
        return Ok(AsrModelFamily::Moonshine);
    }
    if has("joiner") && has("encoder") && has("decoder") {
        return Ok(if online_input {
            AsrModelFamily::OnlineTransducer
        } else {
            AsrModelFamily::ParakeetTransducer
        });
    }
    if has("encoder") && has("decoder") && has("tokens") && !has("model") {
        if online_input || haystack.contains("streaming") || haystack.contains("online") {
            return Ok(AsrModelFamily::OnlineParaformer);
        }
        return Err(ModelError::Config(format!(
            "cannot infer sherpa ASR family for package '{}': layout has encoder/decoder without a distinctive role; set option 'family' (whisper|canary|streaming_paraformer|…)",
            receipt.package.id
        )));
    }
    if has("model") && has("tokens") {
        // Single-graph offline export: SenseVoice is the default; Paraformer is caught by
        // identity hints above or explicit `family`.
        return Ok(AsrModelFamily::SenseVoice);
    }
    Err(ModelError::Config(format!(
        "cannot infer sherpa ASR family for package '{}': unsupported layout roles [{}]",
        receipt.package.id,
        receipt.layout.keys().cloned().collect::<Vec<_>>().join(", ")
    )))
}

/// Parse the endpoint ownership option (`online` default, or `silero`).
pub fn parse_endpoint_mode(options: &BTreeMap<String, Value>) -> Result<EndpointMode, ModelError> {
    if let Some(mode) = opt_string(options, &["endpointMode", "endpoint_mode", "endpoint"])? {
        let token = normalize_token(&mode);
        match token.as_str() {
            "" | "online" | "onlineendpoint" | "model" | "transducer" | "auto" => {
                return Ok(EndpointMode::Online);
            }
            "silero" | "vad" | "sileroendpoint" | "vadendpoint" | "silvad" => {
                return Ok(EndpointMode::Silero);
            }
            _ => {
                return Err(ModelError::Config(format!(
                    "unsupported sherpa endpoint mode '{mode}' (expected 'online' or 'silero')"
                )));
            }
        }
    }
    if let Some(vad_endpoint) = opt_bool(options, &["vadEndpoint", "vad_endpoint"])? {
        return Ok(if vad_endpoint {
            EndpointMode::Silero
        } else {
            EndpointMode::Online
        });
    }
    Ok(EndpointMode::Online)
}

// ───────────────────────────── Config builders ─────────────────────────────

/// Build the `OnlineRecognizerConfig` for an installed streaming package (X-ASR
/// Zipformer transducer or streaming Paraformer).
pub fn build_online_recognizer_config(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<OnlineRecognizerConfig, ModelError> {
    let family = infer_asr_family(receipt, options)?;
    let context = format!("sherpa online ASR '{}'", receipt.package.id);
    if !family.is_online() {
        return Err(ModelError::Config(format!(
            "{context}: family {family:?} is an offline recipe and cannot build an OnlineRecognizerConfig"
        )));
    }
    let tokens = required_layout_path(receipt, "tokens", &context)?;
    let mut config = OnlineRecognizerConfig::default();
    config.feat_config.sample_rate = CAPTURE_SAMPLE_RATE;
    match family {
        AsrModelFamily::OnlineTransducer => {
            let encoder = required_layout_path(receipt, "encoder", &context)?;
            // X-ASR ships `decoder.onnx` (not `decoder.int8.onnx`); resolve strictly from
            // the receipt layout role so the real file is always used.
            let decoder = required_layout_path(receipt, "decoder", &context)?;
            let joiner = required_layout_path(receipt, "joiner", &context)?;
            config.model_config.transducer = OnlineTransducerModelConfig {
                encoder: Some(path_string(&encoder)),
                decoder: Some(path_string(&decoder)),
                joiner: Some(path_string(&joiner)),
            };
        }
        AsrModelFamily::OnlineParaformer => {
            let encoder = required_layout_path(receipt, "encoder", &context)?;
            let decoder = required_layout_path(receipt, "decoder", &context)?;
            config.model_config.paraformer = OnlineParaformerModelConfig {
                encoder: Some(path_string(&encoder)),
                decoder: Some(path_string(&decoder)),
            };
        }
        other => {
            return Err(ModelError::Config(format!(
                "{context}: family {other:?} is not an online recipe"
            )));
        }
    }
    config.model_config.tokens = Some(path_string(&tokens));
    config.model_config.provider = Some(
        opt_string(options, &["provider"])?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "cpu".to_owned()),
    );
    let num_threads = opt_u64(options, &["numThreads", "num_threads"])?.unwrap_or(2) as i32;
    if num_threads <= 0 {
        return Err(ModelError::Config(format!(
            "{context}: option 'numThreads' must be > 0"
        )));
    }
    config.model_config.num_threads = num_threads;
    config.model_config.debug = opt_bool(options, &["debug"])?.unwrap_or(false);

    let decoding_method = opt_string(options, &["decodingMethod", "decoding_method"])?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "greedy_search".to_owned());
    if decoding_method != "greedy_search" && decoding_method != "modified_beam_search" {
        return Err(ModelError::Config(format!(
            "{context}: unsupported decoding_method '{decoding_method}' (expected greedy_search or modified_beam_search)"
        )));
    }
    config.decoding_method = Some(decoding_method.clone());
    let max_active_paths = opt_u64(options, &["maxActivePaths", "max_active_paths"])?.unwrap_or(4) as i32;
    if max_active_paths <= 0 {
        return Err(ModelError::Config(format!(
            "{context}: option 'maxActivePaths' must be > 0"
        )));
    }
    config.max_active_paths = max_active_paths;

    let endpoint_mode = parse_endpoint_mode(options)?;
    config.enable_endpoint = endpoint_mode == EndpointMode::Online;
    config.rule1_min_trailing_silence = positive_option_f32(
        options,
        &["rule1MinTrailingSilence"],
        2.4,
        "rule1MinTrailingSilence",
    )?;
    config.rule2_min_trailing_silence = positive_option_f32(
        options,
        &["rule2MinTrailingSilence"],
        1.2,
        "rule2MinTrailingSilence",
    )?;
    config.rule3_min_utterance_length = positive_option_f32(
        options,
        &["rule3MinUtteranceLength"],
        20.0,
        "rule3MinUtteranceLength",
    )?;

    if let Some(hotwords) = resolve_hotwords(receipt, options, &decoding_method, &context)? {
        config.model_config.modeling_unit = hotwords.modeling_unit;
        if let Some(bpe) = &hotwords.bpe_vocab {
            config.model_config.bpe_vocab = Some(path_string(bpe));
        }
        if let Some(file) = &hotwords.file {
            config.hotwords_file = Some(path_string(file));
        }
        config.hotwords_buf = hotwords.inline_buf;
        config.hotwords_score = hotwords.score;
    }
    Ok(config)
}

/// Build the `OfflineRecognizerConfig` for an installed offline package (SenseVoice,
/// Paraformer, Moonshine, Whisper, Parakeet transducer, Canary).
pub fn build_offline_recognizer_config(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<OfflineRecognizerConfig, ModelError> {
    let family = infer_asr_family(receipt, options)?;
    let context = format!("sherpa offline ASR '{}'", receipt.package.id);
    if family.is_online() {
        return Err(ModelError::Config(format!(
            "{context}: family {family:?} is an online recipe and cannot build an OfflineRecognizerConfig"
        )));
    }
    let tokens = required_layout_path(receipt, "tokens", &context)?;
    let mut config = OfflineRecognizerConfig::default();
    config.feat_config.sample_rate = CAPTURE_SAMPLE_RATE;
    match family {
        AsrModelFamily::SenseVoice => {
            let model = required_layout_path(receipt, "model", &context)?;
            let language = opt_string(options, &["language", "senseVoiceLanguage"])?
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "auto".to_owned());
            let use_itn = opt_bool(options, &["useItn", "use_itn"])?.unwrap_or(true);
            config.model_config.sense_voice = OfflineSenseVoiceModelConfig {
                model: Some(path_string(&model)),
                language: Some(language),
                use_itn,
            };
        }
        AsrModelFamily::Paraformer => {
            let model = required_layout_path(receipt, "model", &context)?;
            config.model_config.paraformer = OfflineParaformerModelConfig {
                model: Some(path_string(&model)),
            };
        }
        AsrModelFamily::Moonshine => {
            let mut moonshine = OfflineMoonshineModelConfig::default();
            let encoder = required_layout_path(receipt, "encoder", &context)?;
            moonshine.encoder = Some(path_string(&encoder));
            if let Some(merged) = optional_layout_path(receipt, "merged_decoder") {
                moonshine.merged_decoder = Some(path_string(&merged));
            } else {
                let preprocessor = required_layout_path(receipt, "preprocessor", &context)?;
                let uncached = required_layout_path(receipt, "uncached_decoder", &context)?;
                let cached = required_layout_path(receipt, "cached_decoder", &context)?;
                moonshine.preprocessor = Some(path_string(&preprocessor));
                moonshine.uncached_decoder = Some(path_string(&uncached));
                moonshine.cached_decoder = Some(path_string(&cached));
            }
            config.model_config.moonshine = moonshine;
        }
        AsrModelFamily::Whisper => {
            let encoder = required_layout_path(receipt, "encoder", &context)?;
            let decoder = required_layout_path(receipt, "decoder", &context)?;
            config.model_config.whisper = OfflineWhisperModelConfig {
                encoder: Some(path_string(&encoder)),
                decoder: Some(path_string(&decoder)),
                language: Some(opt_string(options, &["language"])?.unwrap_or_default()),
                task: Some(
                    opt_string(options, &["task"])?
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "transcribe".to_owned()),
                ),
                tail_paddings: opt_u64(options, &["tailPaddings", "tail_paddings"])?.unwrap_or(0) as i32,
                enable_token_timestamps: opt_bool(options, &["enableTokenTimestamps"])?
                    .unwrap_or(false),
                enable_segment_timestamps: opt_bool(options, &["enableSegmentTimestamps"])?
                    .unwrap_or(false),
            };
        }
        AsrModelFamily::ParakeetTransducer => {
            let encoder = required_layout_path(receipt, "encoder", &context)?;
            let decoder = required_layout_path(receipt, "decoder", &context)?;
            let joiner = required_layout_path(receipt, "joiner", &context)?;
            config.model_config.transducer = OfflineTransducerModelConfig {
                encoder: Some(path_string(&encoder)),
                decoder: Some(path_string(&decoder)),
                joiner: Some(path_string(&joiner)),
            };
            config.model_config.model_type = Some(
                opt_string(options, &["modelType", "model_type"])?
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "nemo_transducer".to_owned()),
            );
        }
        AsrModelFamily::Canary => {
            let encoder = required_layout_path(receipt, "encoder", &context)?;
            let decoder = required_layout_path(receipt, "decoder", &context)?;
            config.model_config.canary = OfflineCanaryModelConfig {
                encoder: Some(path_string(&encoder)),
                decoder: Some(path_string(&decoder)),
                src_lang: Some(
                    opt_string(options, &["srcLang", "src_lang"])?
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "en".to_owned()),
                ),
                tgt_lang: Some(
                    opt_string(options, &["tgtLang", "tgt_lang"])?
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "en".to_owned()),
                ),
                use_pnc: opt_bool(options, &["usePnc", "use_pnc"])?.unwrap_or(true),
            };
        }
        other => {
            return Err(ModelError::Config(format!(
                "{context}: family {other:?} is not an offline recipe"
            )));
        }
    }
    config.model_config.tokens = Some(path_string(&tokens));
    config.model_config.provider = Some(
        opt_string(options, &["provider"])?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "cpu".to_owned()),
    );
    let num_threads = opt_u64(options, &["numThreads", "num_threads"])?.unwrap_or(2) as i32;
    if num_threads <= 0 {
        return Err(ModelError::Config(format!(
            "{context}: option 'numThreads' must be > 0"
        )));
    }
    config.model_config.num_threads = num_threads;
    config.model_config.debug = opt_bool(options, &["debug"])?.unwrap_or(false);

    let decoding_method = opt_string(options, &["decodingMethod", "decoding_method"])?
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "greedy_search".to_owned());
    if decoding_method != "greedy_search" && decoding_method != "modified_beam_search" {
        return Err(ModelError::Config(format!(
            "{context}: unsupported decoding_method '{decoding_method}'"
        )));
    }
    if decoding_method == "modified_beam_search" && family != AsrModelFamily::ParakeetTransducer {
        return Err(ModelError::Config(format!(
            "{context}: modified_beam_search is only supported for transducer models"
        )));
    }
    config.decoding_method = Some(decoding_method.clone());
    let max_active_paths = opt_u64(options, &["maxActivePaths", "max_active_paths"])?.unwrap_or(4) as i32;
    if max_active_paths <= 0 {
        return Err(ModelError::Config(format!(
            "{context}: option 'maxActivePaths' must be > 0"
        )));
    }
    config.max_active_paths = max_active_paths;

    if let Some(hotwords) = resolve_hotwords(receipt, options, &decoding_method, &context)? {
        if hotwords.file.is_none() {
            return Err(ModelError::Config(format!(
                "{context}: offline hotwords require option 'hotwordsFile' pointing to a hotwords file"
            )));
        }
        config.model_config.modeling_unit = hotwords.modeling_unit;
        if let Some(bpe) = &hotwords.bpe_vocab {
            config.model_config.bpe_vocab = Some(path_string(bpe));
        }
        if let Some(file) = &hotwords.file {
            config.hotwords_file = Some(path_string(file));
        }
        config.hotwords_score = hotwords.score;
    }
    Ok(config)
}

struct ResolvedHotwords {
    modeling_unit: Option<String>,
    bpe_vocab: Option<PathBuf>,
    file: Option<PathBuf>,
    inline_buf: Option<Vec<u8>>,
    score: f32,
}

fn looks_like_path(raw: &str) -> bool {
    raw.ends_with(".txt")
        || raw.ends_with(".fst")
        || raw.contains('/')
        || raw.contains('\\')
}

fn resolve_hotwords(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
    decoding_method: &str,
    context: &str,
) -> Result<Option<ResolvedHotwords>, ModelError> {
    let file_option = opt_string(options, &["hotwordsFile", "hotwords_file"])?
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let mut file: Option<PathBuf> = match file_option {
        Some(raw) => Some(resolve_package_relative(receipt, &raw)?),
        None => None,
    };
    let mut inline: Option<String> = None;
    match options.get("hotwords") {
        None | Some(Value::Null) => {}
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if looks_like_path(trimmed) {
                    if file.is_none() {
                        file = Some(resolve_package_relative(receipt, trimmed)?);
                    }
                } else {
                    inline = Some(trimmed.to_owned());
                }
            }
        }
        Some(Value::Array(items)) => {
            let mut words = Vec::new();
            for item in items {
                let Some(word) = item.as_str() else {
                    return Err(ModelError::Config(format!(
                        "{context}: option 'hotwords' array entries must be strings"
                    )));
                };
                let word = word.trim();
                if !word.is_empty() {
                    words.push(word.to_owned());
                }
            }
            if !words.is_empty() {
                inline = Some(words.join("\n"));
            }
        }
        Some(_) => {
            return Err(ModelError::Config(format!(
                "{context}: option 'hotwords' must be a string or an array of strings"
            )));
        }
    }
    if file.is_none() && inline.is_none() {
        return Ok(None);
    }
    if decoding_method != "modified_beam_search" {
        return Err(ModelError::Config(format!(
            "{context}: hotwords require decoding_method=modified_beam_search; greedy_search has no hotword support"
        )));
    }
    let explicit_unit = opt_string(options, &["modelingUnit", "modeling_unit"])?
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let bpe_path = match opt_string(options, &["bpeVocab", "bpe_vocab"])? {
        Some(raw) if !raw.trim().is_empty() => Some(resolve_package_relative(receipt, raw.trim())?),
        _ => optional_layout_path(receipt, "bpe").or_else(|| optional_layout_path(receipt, "bpe_vocab")),
    };
    let modeling_unit = match explicit_unit {
        Some(unit) => unit,
        None if bpe_path.is_some() => "bpe".to_owned(),
        None => {
            return Err(ModelError::Config(format!(
                "{context}: modified_beam_search hotwords require layout role 'bpe' (bpe.model) or option 'modelingUnit'"
            )));
        }
    };
    if modeling_unit.to_ascii_lowercase().contains("bpe") && bpe_path.is_none() {
        return Err(ModelError::Config(format!(
            "{context}: modeling_unit '{modeling_unit}' requires layout role 'bpe' (bpe.model) or option 'bpeVocab'"
        )));
    }
    let score = opt_f64(options, &["hotwordsScore", "hotwords_score"])?.unwrap_or(1.5) as f32;
    if !score.is_finite() || score < 0.0 {
        return Err(ModelError::Config(format!(
            "{context}: option 'hotwordsScore' must be a finite non-negative number"
        )));
    }
    Ok(Some(ResolvedHotwords {
        modeling_unit: Some(modeling_unit),
        bpe_vocab: bpe_path,
        file,
        inline_buf: inline.map(String::into_bytes),
        score,
    }))
}

/// Build the Silero VAD config with 512-sample windows at 16 kHz.
pub fn build_vad_config(model_path: &Path, tuning: &VadTuning) -> VadModelConfig {
    VadModelConfig {
        silero_vad: SileroVadModelConfig {
            model: Some(path_string(model_path)),
            threshold: tuning.threshold,
            min_silence_duration: tuning.min_silence_duration,
            min_speech_duration: tuning.min_speech_duration,
            window_size: tuning.window_size,
            max_speech_duration: tuning.max_speech_duration,
        },
        sample_rate: tuning.sample_rate,
        num_threads: tuning.num_threads,
        provider: tuning.provider.clone(),
        debug: tuning.debug,
        ..Default::default()
    }
}

// ───────────────────────────── File validation ─────────────────────────────

fn ensure_file(path: &str, label: &str) -> Result<(), ModelError> {
    if path.trim().is_empty() {
        return Err(ModelError::Config(format!(
            "sherpa ASR config has an empty {label} path"
        )));
    }
    if !Path::new(path).is_file() {
        return Err(ModelError::Unavailable(format!(
            "sherpa ASR model file missing ({label}): {path}"
        )));
    }
    Ok(())
}

fn ensure_opt_file(path: &Option<String>, label: &str) -> Result<(), ModelError> {
    if let Some(path) = path {
        ensure_file(path, label)?;
    }
    Ok(())
}

fn validate_online_config_files(config: &OnlineRecognizerConfig) -> Result<(), ModelError> {
    let model = &config.model_config;
    ensure_opt_file(&model.transducer.encoder, "transducer.encoder")?;
    ensure_opt_file(&model.transducer.decoder, "transducer.decoder")?;
    ensure_opt_file(&model.transducer.joiner, "transducer.joiner")?;
    ensure_opt_file(&model.paraformer.encoder, "paraformer.encoder")?;
    ensure_opt_file(&model.paraformer.decoder, "paraformer.decoder")?;
    ensure_opt_file(&model.tokens, "tokens")?;
    ensure_opt_file(&model.bpe_vocab, "bpe_vocab")?;
    ensure_opt_file(&config.hotwords_file, "hotwords_file")?;
    Ok(())
}

fn validate_offline_config_files(config: &OfflineRecognizerConfig) -> Result<(), ModelError> {
    let model = &config.model_config;
    ensure_opt_file(&model.transducer.encoder, "transducer.encoder")?;
    ensure_opt_file(&model.transducer.decoder, "transducer.decoder")?;
    ensure_opt_file(&model.transducer.joiner, "transducer.joiner")?;
    ensure_opt_file(&model.paraformer.model, "paraformer.model")?;
    ensure_opt_file(&model.sense_voice.model, "sense_voice.model")?;
    ensure_opt_file(&model.moonshine.preprocessor, "moonshine.preprocessor")?;
    ensure_opt_file(&model.moonshine.encoder, "moonshine.encoder")?;
    ensure_opt_file(&model.moonshine.uncached_decoder, "moonshine.uncached_decoder")?;
    ensure_opt_file(&model.moonshine.cached_decoder, "moonshine.cached_decoder")?;
    ensure_opt_file(&model.moonshine.merged_decoder, "moonshine.merged_decoder")?;
    ensure_opt_file(&model.whisper.encoder, "whisper.encoder")?;
    ensure_opt_file(&model.whisper.decoder, "whisper.decoder")?;
    ensure_opt_file(&model.canary.encoder, "canary.encoder")?;
    ensure_opt_file(&model.canary.decoder, "canary.decoder")?;
    ensure_opt_file(&model.tokens, "tokens")?;
    ensure_opt_file(&model.bpe_vocab, "bpe_vocab")?;
    ensure_opt_file(&config.hotwords_file, "hotwords_file")?;
    Ok(())
}

// ───────────────────────────── Session preparation ─────────────────────────────

/// Optional second pass resolved from the `Refiner` binding.
#[derive(Clone)]
enum RefinePlan {
    None,
    /// A Sherpa offline recognizer owned by the persistent ASR worker (runs on its thread).
    Sherpa,
    /// `transcribe_cpp` refiner run asynchronously through [`super::transcribe_asr::refine_utterance`].
    TranscribeCpp(Arc<TranscribeRefineSpec>),
}

struct TranscribeRefineSpec {
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    wait_timeout: Duration,
    ephemeral: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefinePlanKind {
    None,
    Sherpa,
    TranscribeCpp,
}

enum RefinerKind {
    None,
    Sherpa,
    TranscribeCpp { wait_timeout: Duration },
}

struct ResolvedRefiner {
    kind: RefinerKind,
    sherpa_config: Option<Arc<OfflineRecognizerConfig>>,
    fingerprint: String,
    lease_refs: Vec<PackageRef>,
}

struct PreparedAsr {
    package_id: String,
    endpoint_mode: EndpointMode,
    online_config: Option<OnlineRecognizerConfig>,
    offline_config: Option<Arc<OfflineRecognizerConfig>>,
    refiner_config: Option<Arc<OfflineRecognizerConfig>>,
    refine: RefinePlan,
    vad_config: VadModelConfig,
    fingerprint: String,
    /// Primary package, its dependencies/runtime, and the refiner package/dependencies.
    package_refs: Vec<PackageRef>,
}

impl PreparedAsr {
    fn session_params(&self) -> AsrSessionParams {
        AsrSessionParams {
            package_id: self.package_id.clone(),
            endpoint_mode: self.endpoint_mode,
            refine: self.refine.clone(),
        }
    }

    fn engine_init(&self) -> AsrEngineInit {
        AsrEngineInit {
            package_id: self.package_id.clone(),
            online_config: self.online_config.clone(),
            offline_config: self.offline_config.clone(),
            refiner_config: self.refiner_config.clone(),
            vad_config: self.vad_config.clone(),
        }
    }
}

/// Engine-relevant ASR binding keys. Any change to these or to the capture-policy VAD tuning
/// produces a different fingerprint so a stale cached worker is never reused.
const ASR_FINGERPRINT_OPTION_KEYS: &[&str] = &[
    "family",
    "modelFamily",
    "recipe",
    "modelType",
    "model_type",
    "provider",
    "numThreads",
    "num_threads",
    "debug",
    "decodingMethod",
    "decoding_method",
    "maxActivePaths",
    "max_active_paths",
    "endpointMode",
    "endpoint_mode",
    "endpoint",
    "vadEndpoint",
    "vad_endpoint",
    "rule1MinTrailingSilence",
    "rule2MinTrailingSilence",
    "rule3MinUtteranceLength",
    "hotwordsFile",
    "hotwords_file",
    "hotwords",
    "modelingUnit",
    "modeling_unit",
    "bpeVocab",
    "bpe_vocab",
    "hotwordsScore",
    "hotwords_score",
    "language",
    "senseVoiceLanguage",
    "useItn",
    "use_itn",
    "task",
    "tailPaddings",
    "tail_paddings",
    "enableTokenTimestamps",
    "enableSegmentTimestamps",
    "srcLang",
    "src_lang",
    "tgtLang",
    "tgt_lang",
    "usePnc",
    "use_pnc",
    "vadThreshold",
    "vad_threshold",
    "threshold",
    "minSpeechMs",
    "min_speech_ms",
    "minSilenceMs",
    "min_silence_ms",
    "maxSpeechDuration",
    "max_speech_duration",
];

pub(super) fn canonical_options(options: &BTreeMap<String, Value>, keys: &[&str]) -> String {
    let filtered: BTreeMap<&str, &Value> = options
        .iter()
        .filter(|(key, _)| keys.iter().any(|allowed| allowed.eq_ignore_ascii_case(key)))
        .map(|(key, value)| (key.as_str(), value))
        .collect();
    serde_json::to_string(&filtered).unwrap_or_default()
}

fn vad_tuning_key(tuning: &VadTuning) -> String {
    format!(
        "t={};ms={};si={};mx={};w={};sr={};nt={};p={};d={}",
        tuning.threshold,
        tuning.min_speech_duration,
        tuning.min_silence_duration,
        tuning.max_speech_duration,
        tuning.window_size,
        tuning.sample_rate,
        tuning.num_threads,
        tuning.provider.as_deref().unwrap_or(""),
        tuning.debug
    )
}

fn prepare_asr(
    runtime: &Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: &InstalledPackageReceipt,
    refiner: &VoiceBinding,
    options: &BTreeMap<String, Value>,
    policy: Option<&CapturePolicy>,
    ephemeral: bool,
) -> Result<PreparedAsr, ModelError> {
    let family = infer_asr_family(receipt, options)?;
    let endpoint_mode = parse_endpoint_mode(options)?;
    let (online_config, offline_config) = if family.is_online() {
        let config = build_online_recognizer_config(receipt, options)?;
        validate_online_config_files(&config)?;
        (Some(config), None)
    } else {
        let config = build_offline_recognizer_config(receipt, options)?;
        validate_offline_config_files(&config)?;
        (None, Some(Arc::new(config)))
    };

    let silero_path = resolve_silero_vad_path(receipt, runtime.config_dir())?;
    let (min_speech_samples, silence_samples) = policy.map_or((0usize, 0usize), |p| {
        (p.minimum, p.silence)
    });
    let tuning = VadTuning::for_capture(min_speech_samples, silence_samples, options)?;
    let vad_config = build_vad_config(&silero_path, &tuning);

    let resolved_refiner = resolve_refiner(runtime.config_dir(), refiner)?;
    if let Some(config) = resolved_refiner.sherpa_config.as_deref() {
        validate_offline_config_files(config)?;
    }
    let refine = match resolved_refiner.kind {
        RefinerKind::None => RefinePlan::None,
        RefinerKind::Sherpa => RefinePlan::Sherpa,
        RefinerKind::TranscribeCpp { wait_timeout } => {
            RefinePlan::TranscribeCpp(Arc::new(TranscribeRefineSpec {
                runtime: Arc::clone(runtime),
                scope,
                wait_timeout,
                ephemeral,
            }))
        }
    };

    let mut package_refs = vec![receipt.package.clone()];
    package_refs.extend(receipt.dependencies.iter().cloned());
    if let Some(rt) = &receipt.runtime_ref {
        package_refs.push(rt.clone());
    }
    package_refs.extend(resolved_refiner.lease_refs.iter().cloned());

    let fingerprint = format!(
        "sherpa-asr|{}|{}|{}|{}|{}",
        receipt.package.canonical_key(),
        receipt.root_path,
        canonical_options(options, ASR_FINGERPRINT_OPTION_KEYS),
        vad_tuning_key(&tuning),
        resolved_refiner.fingerprint
    );

    Ok(PreparedAsr {
        package_id: receipt.package.id.clone(),
        endpoint_mode,
        online_config,
        offline_config,
        refiner_config: resolved_refiner.sherpa_config,
        refine,
        vad_config,
        fingerprint,
        package_refs,
    })
}

const DEFAULT_REFINE_WAIT_TIMEOUT_MS: u64 = 2500;

/// Resolve the optional `Refiner` binding: a Sherpa offline package runs on the owning worker
/// thread; a `transcribe_cpp` package (e.g. Qwen3-ASR) is routed to `refine_utterance` with a
/// bounded wait (`waitTimeoutMs`, default 2500 ms).
fn resolve_refiner(config_dir: &Path, refiner: &VoiceBinding) -> Result<ResolvedRefiner, ModelError> {
    let VoiceBinding::Package {
        package,
        options: refiner_options,
        ..
    } = refiner
    else {
        return Ok(ResolvedRefiner {
            kind: RefinerKind::None,
            sherpa_config: None,
            fingerprint: "none".to_owned(),
            lease_refs: Vec::new(),
        });
    };
    let receipt = load_receipt(config_dir, package).map_err(|error| {
        ModelError::Unavailable(format!(
            "sherpa refiner package '{}' receipt unavailable: {}",
            package.canonical_key(),
            error.message
        ))
    })?;
    let mut lease_refs = vec![receipt.package.clone()];
    lease_refs.extend(receipt.dependencies.iter().cloned());
    if let Some(rt) = &receipt.runtime_ref {
        lease_refs.push(rt.clone());
    }
    match receipt.engine.as_str() {
        "sherpa" => {
            let family = infer_asr_family(&receipt, refiner_options)?;
            if family.is_online() {
                return Err(ModelError::Config(format!(
                    "sherpa refiner package '{}' must be an offline ASR recipe",
                    package.id
                )));
            }
            let config = build_offline_recognizer_config(&receipt, refiner_options)?;
            let fingerprint = format!(
                "sherpa:{}:{}:{}",
                package.canonical_key(),
                receipt.root_path,
                canonical_options(refiner_options, ASR_FINGERPRINT_OPTION_KEYS)
            );
            Ok(ResolvedRefiner {
                kind: RefinerKind::Sherpa,
                sherpa_config: Some(Arc::new(config)),
                fingerprint,
                lease_refs,
            })
        }
        "transcribe_cpp" => {
            let wait_ms = opt_u64(refiner_options, &["waitTimeoutMs", "wait_timeout_ms"])?
                .unwrap_or(DEFAULT_REFINE_WAIT_TIMEOUT_MS);
            Ok(ResolvedRefiner {
                kind: RefinerKind::TranscribeCpp {
                    wait_timeout: Duration::from_millis(wait_ms),
                },
                sherpa_config: None,
                fingerprint: format!("transcribe_cpp:{}", package.canonical_key()),
                lease_refs,
            })
        }
        _ => Ok(ResolvedRefiner {
            kind: RefinerKind::None,
            sherpa_config: None,
            fingerprint: format!("unsupported:{}", package.canonical_key()),
            lease_refs,
        }),
    }
}

// ─────────────────────────── Native engine seam ───────────────────────────

/// Owning-thread contract over the native sherpa-onnx ASR objects: Silero VAD, the first-pass
/// streaming/offline recognizer and an optional Sherpa offline refiner recognizer.
///
/// Production code constructs [`SherpaAsrBackend`] on the persistent worker's dedicated thread.
/// The contract-test probe (`engine_probe`) may install a deterministic stand-in so the real
/// persistent worker cache, reload counter, lease and shutdown lifecycle are exercised without
/// shipping multi-hundred-megabyte ONNX weights.
#[doc(hidden)]
pub trait AsrBackend: Send {
    /// `true` for streaming recipes (X-ASR / streaming Paraformer).
    fn is_online(&self) -> bool;
    /// `true` when a Sherpa offline refiner recognizer is owned.
    fn has_refiner(&self) -> bool {
        false
    }

    fn vad_accept(&mut self, samples: &[f32]);
    fn vad_detected(&mut self) -> bool;
    fn vad_is_empty(&mut self) -> bool;
    fn vad_pop(&mut self);
    fn vad_front_samples(&mut self) -> Option<Vec<f32>>;
    fn vad_reset(&mut self);
    fn vad_flush(&mut self);

    fn online_accept(&mut self, _samples: &[f32]) {}
    /// Decode every ready frame: returns each frame's hypothesis text and whether the online
    /// endpoint fired (checked only when `stop_at_endpoint`, mirroring `EndpointMode::Online`).
    fn online_decode_ready(&mut self, _stop_at_endpoint: bool) -> (Vec<String>, bool) {
        (Vec::new(), false)
    }
    fn online_result_text(&mut self) -> String {
        String::new()
    }
    fn online_input_finished(&mut self) {}
    fn online_reset(&mut self) {}

    fn offline_decode(&mut self, _samples: &[f32]) -> String {
        String::new()
    }
    fn refiner_decode(&mut self, _samples: &[f32]) -> String {
        String::new()
    }
}

struct SherpaOnlineEngine {
    recognizer: OnlineRecognizer,
    stream: OnlineStream,
}

struct SherpaAsrBackend {
    vad: VoiceActivityDetector,
    online: Option<SherpaOnlineEngine>,
    offline: Option<OfflineRecognizer>,
    refiner: Option<OfflineRecognizer>,
}

fn decode_with_offline(recognizer: &OfflineRecognizer, samples: &[f32]) -> String {
    if samples.is_empty() {
        return String::new();
    }
    let stream = recognizer.create_stream();
    stream.accept_waveform(CAPTURE_SAMPLE_RATE, samples);
    recognizer.decode(&stream);
    stream
        .get_result()
        .map(|result| result.text.trim().to_owned())
        .unwrap_or_default()
}

impl SherpaAsrBackend {
    fn create(
        package_id: &str,
        online_config: Option<&OnlineRecognizerConfig>,
        offline_config: Option<&OfflineRecognizerConfig>,
        refiner_config: Option<&OfflineRecognizerConfig>,
        vad_config: &VadModelConfig,
    ) -> Result<Self, ModelError> {
        let Some(vad) = VoiceActivityDetector::create(vad_config, VAD_BUFFER_SECONDS) else {
            return Err(ModelError::Unavailable(format!(
                "failed to create Silero VAD for sherpa ASR package '{package_id}'"
            )));
        };
        let (online, offline) = if let Some(config) = online_config {
            let Some(recognizer) = OnlineRecognizer::create(config) else {
                return Err(ModelError::Unavailable(format!(
                    "failed to create sherpa online recognizer for package '{package_id}'"
                )));
            };
            let stream = recognizer.create_stream();
            (Some(SherpaOnlineEngine { recognizer, stream }), None)
        } else if let Some(config) = offline_config {
            let Some(recognizer) = OfflineRecognizer::create(config) else {
                return Err(ModelError::Unavailable(format!(
                    "failed to create sherpa offline recognizer for package '{package_id}'"
                )));
            };
            (None, Some(recognizer))
        } else {
            return Err(ModelError::Config(format!(
                "sherpa ASR package '{package_id}' resolved to neither an online nor an offline recipe"
            )));
        };
        let refiner = match refiner_config {
            Some(config) => match OfflineRecognizer::create(config) {
                Some(recognizer) => Some(recognizer),
                None => {
                    return Err(ModelError::Unavailable(format!(
                        "failed to create sherpa refiner recognizer for package '{package_id}'"
                    )));
                }
            },
            None => None,
        };
        Ok(Self {
            vad,
            online,
            offline,
            refiner,
        })
    }
}

impl AsrBackend for SherpaAsrBackend {
    fn is_online(&self) -> bool {
        self.online.is_some()
    }

    fn has_refiner(&self) -> bool {
        self.refiner.is_some()
    }

    fn vad_accept(&mut self, samples: &[f32]) {
        self.vad.accept_waveform(samples);
    }

    fn vad_detected(&mut self) -> bool {
        self.vad.detected()
    }

    fn vad_is_empty(&mut self) -> bool {
        self.vad.is_empty()
    }

    fn vad_pop(&mut self) {
        self.vad.pop();
    }

    fn vad_front_samples(&mut self) -> Option<Vec<f32>> {
        self.vad.front().map(|segment| segment.samples().to_vec())
    }

    fn vad_reset(&mut self) {
        self.vad.reset();
    }

    fn vad_flush(&mut self) {
        self.vad.flush();
    }

    fn online_accept(&mut self, samples: &[f32]) {
        if let Some(engine) = self.online.as_ref() {
            engine.stream.accept_waveform(CAPTURE_SAMPLE_RATE, samples);
        }
    }

    fn online_decode_ready(&mut self, stop_at_endpoint: bool) -> (Vec<String>, bool) {
        let Some(engine) = self.online.as_ref() else {
            return (Vec::new(), false);
        };
        let mut texts = Vec::new();
        let mut endpoint = false;
        while engine.recognizer.is_ready(&engine.stream) {
            engine.recognizer.decode(&engine.stream);
            if let Some(result) = engine.recognizer.get_result(&engine.stream) {
                texts.push(result.text.trim().to_owned());
            }
            if stop_at_endpoint && engine.recognizer.is_endpoint(&engine.stream) {
                endpoint = true;
                break;
            }
        }
        (texts, endpoint)
    }

    fn online_result_text(&mut self) -> String {
        let Some(engine) = self.online.as_ref() else {
            return String::new();
        };
        engine
            .recognizer
            .get_result(&engine.stream)
            .map(|result| result.text.trim().to_owned())
            .unwrap_or_default()
    }

    fn online_input_finished(&mut self) {
        if let Some(engine) = self.online.as_ref() {
            engine.stream.input_finished();
        }
    }

    fn online_reset(&mut self) {
        if let Some(engine) = self.online.as_ref() {
            engine.recognizer.reset(&engine.stream);
        }
    }

    fn offline_decode(&mut self, samples: &[f32]) -> String {
        let Some(recognizer) = self.offline.as_ref() else {
            return String::new();
        };
        decode_with_offline(recognizer, samples)
    }

    fn refiner_decode(&mut self, samples: &[f32]) -> String {
        let Some(recognizer) = self.refiner.as_ref() else {
            return String::new();
        };
        decode_with_offline(recognizer, samples)
    }
}

struct AsrEngineInit {
    package_id: String,
    online_config: Option<OnlineRecognizerConfig>,
    offline_config: Option<Arc<OfflineRecognizerConfig>>,
    refiner_config: Option<Arc<OfflineRecognizerConfig>>,
    vad_config: VadModelConfig,
}

fn create_asr_backend(init: &AsrEngineInit) -> Result<Box<dyn AsrBackend>, ModelError> {
    engine_probe::record_engine_load();
    let online = init.online_config.is_some();
    let sherpa_refiner = init.refiner_config.is_some();
    engine_probe::create_with_factory(&init.package_id, online, sherpa_refiner, || {
        SherpaAsrBackend::create(
            &init.package_id,
            init.online_config.as_ref(),
            init.offline_config.as_deref(),
            init.refiner_config.as_deref(),
            &init.vad_config,
        )
        .map(|backend| Box::new(backend) as Box<dyn AsrBackend>)
    })
}

/// Observable lifecycle probe and deterministic engine seam for the persistent Sherpa ASR
/// worker. Production leaves the factory unset; every worker creation still runs the real
/// sherpa-onnx constructors on its owning thread and increments the counters below.
#[doc(hidden)]
pub mod engine_probe {
    use super::{AsrBackend, ModelError};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    pub type AsrBackendFactory =
        Box<dyn Fn(&str, bool, bool) -> Result<Box<dyn AsrBackend>, ModelError> + Send + Sync>;

    static ENGINE_LOADS: AtomicU64 = AtomicU64::new(0);
    static ACTIVE_WORKER_THREADS: AtomicU64 = AtomicU64::new(0);
    static WORKER_SESSIONS: AtomicU64 = AtomicU64::new(0);
    static FACTORY: OnceLock<Mutex<Option<AsrBackendFactory>>> = OnceLock::new();

    /// Native engine initialisations attempted (one per ASR worker creation).
    pub fn engine_loads() -> u64 {
        ENGINE_LOADS.load(Ordering::SeqCst)
    }

    /// Live dedicated ASR worker threads (incremented on start, decremented on exit).
    pub fn active_worker_threads() -> u64 {
        ACTIVE_WORKER_THREADS.load(Ordering::SeqCst)
    }

    /// Capture sessions served by persistent ASR workers.
    pub fn worker_sessions() -> u64 {
        WORKER_SESSIONS.load(Ordering::SeqCst)
    }

    /// Reset the load/session counters (never the live thread gauge).
    pub fn reset_counters() {
        ENGINE_LOADS.store(0, Ordering::SeqCst);
        WORKER_SESSIONS.store(0, Ordering::SeqCst);
    }

    /// Install (or clear) a stand-in backend factory for contract tests.
    pub fn install_backend_factory(factory: Option<AsrBackendFactory>) {
        let slot = FACTORY.get_or_init(|| Mutex::new(None));
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = factory;
    }

    pub(super) fn create_with_factory(
        package_id: &str,
        online: bool,
        sherpa_refiner: bool,
        fallback: impl FnOnce() -> Result<Box<dyn AsrBackend>, ModelError>,
    ) -> Result<Box<dyn AsrBackend>, ModelError> {
        let slot = FACTORY.get_or_init(|| Mutex::new(None));
        let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(factory) = guard.as_ref() {
            return factory(package_id, online, sherpa_refiner);
        }
        drop(guard);
        fallback()
    }

    pub(super) fn record_engine_load() {
        ENGINE_LOADS.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_session() {
        WORKER_SESSIONS.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_thread_started() {
        ACTIVE_WORKER_THREADS.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_thread_exited() {
        ACTIVE_WORKER_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
}

// ───────────────────────────── Persistent ASR worker ─────────────────────────────

const SESSION_AUDIO_QUEUE_CAPACITY: usize = 8;

/// Longest recording decoded whole when the VAD never found speech in it. Without a limit an open
/// microphone in a quiet room would be kept in memory for hours.
const PTT_FALLBACK_SAMPLES: usize = 60 * CAPTURE_SAMPLE_RATE as usize;

enum SessionEvent {
    Audio(Pcm),
    /// Microphone audio was lost between the chunks around this event.
    InputGap,
    InputClosed,
    RefineDone { id: u64, text: String },
}

struct SessionQueueState {
    events: VecDeque<SessionEvent>,
    queued_audio: usize,
    aborted: bool,
}

/// Bounded, blocking session event queue shared by the async audio pump, async second-pass
/// tasks and the owning worker thread. Audio pushes apply backpressure asynchronously through
/// `tokio::sync::Notify`; control events are always accepted.
struct SessionQueue {
    state: Mutex<SessionQueueState>,
    ready: Condvar,
    space: tokio::sync::Notify,
}

impl SessionQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SessionQueueState {
                events: VecDeque::new(),
                queued_audio: 0,
                aborted: false,
            }),
            ready: Condvar::new(),
            space: tokio::sync::Notify::new(),
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SessionQueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn push_control(&self, event: SessionEvent) {
        {
            let mut state = self.lock_state();
            if state.aborted {
                return;
            }
            state.events.push_back(event);
        }
        self.ready.notify_all();
    }

    async fn push_audio(&self, pcm: Pcm) -> bool {
        loop {
            let notified = self.space.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.lock_state();
                if state.aborted {
                    return false;
                }
                if state.queued_audio < SESSION_AUDIO_QUEUE_CAPACITY {
                    state.queued_audio += 1;
                    state.events.push_back(SessionEvent::Audio(pcm));
                    drop(state);
                    self.ready.notify_all();
                    return true;
                }
            }
            notified.await;
        }
    }

    /// Abort the queue (cancel or pump drop): queued and future pushes are discarded and the
    /// worker wakes immediately.
    fn abort(&self) {
        {
            let mut state = self.lock_state();
            state.aborted = true;
        }
        self.ready.notify_all();
        self.space.notify_waiters();
    }

    fn pop(&self) -> Option<SessionEvent> {
        let mut state = self.lock_state();
        loop {
            if let Some(event) = state.events.pop_front() {
                if matches!(event, SessionEvent::Audio(_)) {
                    state.queued_audio = state.queued_audio.saturating_sub(1);
                    self.space.notify_one();
                }
                return Some(event);
            }
            if state.aborted {
                return None;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

struct PendingRefine {
    id: u64,
    first_pass: String,
}

struct RefineCoordinator {
    plan: RefinePlan,
    queue: Arc<SessionQueue>,
    rt: tokio::runtime::Handle,
    next_id: u64,
    pending: Option<PendingRefine>,
    second_pass_cancel: Option<CancellationToken>,
}

impl RefineCoordinator {
    fn new(
        plan: RefinePlan,
        queue: Arc<SessionQueue>,
        rt: tokio::runtime::Handle,
    ) -> Self {
        Self {
            plan,
            queue,
            rt,
            next_id: 1,
            pending: None,
            second_pass_cancel: None,
        }
    }

    fn plan_kind(&self) -> RefinePlanKind {
        match &self.plan {
            RefinePlan::None => RefinePlanKind::None,
            RefinePlan::Sherpa => RefinePlanKind::Sherpa,
            RefinePlan::TranscribeCpp(_) => RefinePlanKind::TranscribeCpp,
        }
    }

    fn needs_audio(&self) -> bool {
        !matches!(self.plan, RefinePlan::None)
    }

    fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn cancel_in_flight_second_pass(&self) {
        if let Some(cancel) = &self.second_pass_cancel {
            cancel.cancel();
        }
    }

    /// Preview `first_pass` and start the bounded second pass. Any previous pending utterance
    /// commits its first pass first; the late result for it is discarded by id.
    fn begin_utterance(
        &mut self,
        tracker: &mut UtteranceTracker,
        event_tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
        first_pass: String,
        pcm: Vec<i16>,
    ) -> bool {
        if !self.flush_pending(tracker, event_tx) {
            return false;
        }
        let events = tracker.on_partial(&first_pass);
        if !emit_events(event_tx, events) {
            return false;
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.pending = Some(PendingRefine {
            id,
            first_pass: first_pass.clone(),
        });
        let RefinePlan::TranscribeCpp(spec) = self.plan.clone() else {
            return true;
        };
        let queue = Arc::clone(&self.queue);
        let fallback = first_pass.clone();
        let wait_timeout = spec.wait_timeout;
        let runtime = Arc::clone(&spec.runtime);
        let scope = spec.scope;
        let ephemeral = spec.ephemeral;
        let task_cancel = CancellationToken::new();
        self.second_pass_cancel = Some(task_cancel.clone());
        self.rt.spawn(async move {
            let refined = FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
                super::transcribe_asr::refine_utterance_with_mode(
                    runtime,
                    scope,
                    pcm,
                    &first_pass,
                    wait_timeout,
                    ephemeral,
                    Some(task_cancel),
                ),
            ))
            .await
            .unwrap_or(fallback);
            queue.push_control(SessionEvent::RefineDone { id, text: refined });
        });
        true
    }

    fn complete(
        &mut self,
        id: u64,
        text: String,
        tracker: &mut UtteranceTracker,
        event_tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    ) -> bool {
        let Some(pending) = self.pending.as_ref() else {
            return true;
        };
        if pending.id != id {
            // Late result for a superseded utterance: discard without touching events.
            return true;
        }
        let text = if text.trim().is_empty() {
            pending.first_pass.clone()
        } else {
            text
        };
        self.pending = None;
        let events = tracker.on_final(&text);
        emit_events(event_tx, events)
    }

    /// Commit the pending utterance with its first-pass text. Its in-flight second pass is
    /// cancelled and any late result discarded by id.
    fn flush_pending(
        &mut self,
        tracker: &mut UtteranceTracker,
        event_tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    ) -> bool {
        let Some(pending) = self.pending.take() else {
            return true;
        };
        self.cancel_in_flight_second_pass();
        let events = tracker.on_final(&pending.first_pass);
        emit_events(event_tx, events)
    }

    /// Wait for the bounded second pass of the pending utterance while the input is closed.
    fn await_pending(
        &mut self,
        tracker: &mut UtteranceTracker,
        event_tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
        cancel: &CancellationToken,
    ) -> bool {
        while self.pending.is_some() {
            if cancel.is_cancelled() {
                return false;
            }
            match self.queue.pop() {
                Some(SessionEvent::RefineDone { id, text }) => {
                    if !self.complete(id, text, tracker, event_tx) {
                        return false;
                    }
                }
                Some(
                    SessionEvent::Audio(_) | SessionEvent::InputGap | SessionEvent::InputClosed,
                ) => {}
                None => {
                    if cancel.is_cancelled() {
                        return false;
                    }
                    return self.flush_pending(tracker, event_tx);
                }
            }
        }
        true
    }
}

impl Drop for RefineCoordinator {
    fn drop(&mut self) {
        if self.pending.take().is_some() {
            self.cancel_in_flight_second_pass();
        }
    }
}

#[derive(Clone)]
struct AsrSessionParams {
    package_id: String,
    endpoint_mode: EndpointMode,
    refine: RefinePlan,
}

enum AsrJob {
    Session(Box<AsrSessionJob>),
    Shutdown,
}

struct AsrSessionJob {
    params: AsrSessionParams,
    queue: Arc<SessionQueue>,
    event_tx: mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    cancel: CancellationToken,
    rt: tokio::runtime::Handle,
    guard: Option<SlotLeaseGuard>,
    done: Option<oneshot::Sender<()>>,
}

struct SherpaAsrWorker {
    jobs: std::sync::mpsc::Sender<AsrJob>,
    join: Mutex<Option<JoinHandle<()>>>,
    alive: Arc<AtomicBool>,
    busy: AtomicBool,
    active_cancel: Mutex<Option<CancellationToken>>,
}

impl SherpaAsrWorker {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn try_begin_session(&self, cancel: &CancellationToken) -> bool {
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        *self
            .active_cancel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cancel.clone());
        true
    }

    fn end_session(&self) {
        *self
            .active_cancel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.busy.store(false, Ordering::SeqCst);
    }

    fn submit(&self, job: AsrJob) -> Result<(), AsrJob> {
        self.jobs
            .send(job)
            .map_err(|std::sync::mpsc::SendError(job)| job)
    }

    /// Stop the owning thread: cancel any active session, close the job channel and join so
    /// every native object is dropped on its owning thread before returning. Idempotent.
    fn shutdown(&self) {
        if let Some(cancel) = self
            .active_cancel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            cancel.cancel();
        }
        let join = self
            .join
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = join {
            let _ = self.jobs.send(AsrJob::Shutdown);
            let _ = handle.join();
        }
    }
}

struct WorkerThreadExitGuard {
    alive: Arc<AtomicBool>,
}

impl Drop for WorkerThreadExitGuard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        engine_probe::record_thread_exited();
    }
}

fn spawn_asr_worker(
    init: AsrEngineInit,
) -> Result<(Arc<SherpaAsrWorker>, oneshot::Receiver<Result<(), ModelError>>), ModelError> {
    let (jobs_tx, jobs_rx) = std::sync::mpsc::channel::<AsrJob>();
    let (init_tx, init_rx) = oneshot::channel::<Result<(), ModelError>>();
    let alive = Arc::new(AtomicBool::new(false));
    let alive_thread = Arc::clone(&alive);
    let handle = std::thread::Builder::new()
        .name("sherpa-asr".into())
        .spawn(move || {
            alive_thread.store(true, Ordering::SeqCst);
            engine_probe::record_thread_started();
            let _exit = WorkerThreadExitGuard {
                alive: Arc::clone(&alive_thread),
            };
            let mut backend = match create_asr_backend(&init) {
                Ok(backend) => {
                    if init_tx.send(Ok(())).is_err() {
                        return;
                    }
                    backend
                }
                Err(error) => {
                    let _ = init_tx.send(Err(error));
                    return;
                }
            };
            while let Ok(job) = jobs_rx.recv() {
                match job {
                    AsrJob::Shutdown => break,
                    AsrJob::Session(job) => {
                        if !run_worker_session(&mut *backend, *job, &alive_thread) {
                            break;
                        }
                    }
                }
            }
            // `backend` drops here, on its owning thread.
        })
        .map_err(|error| {
            ModelError::Unavailable(format!("failed to spawn sherpa ASR worker thread: {error}"))
        })?;
    Ok((
        Arc::new(SherpaAsrWorker {
            jobs: jobs_tx,
            join: Mutex::new(Some(handle)),
            alive,
            busy: AtomicBool::new(false),
            active_cancel: Mutex::new(None),
        }),
        init_rx,
    ))
}

fn run_worker_session(backend: &mut dyn AsrBackend, job: AsrSessionJob, alive: &AtomicBool) -> bool {
    engine_probe::record_session();
    let AsrSessionJob {
        params,
        queue,
        event_tx,
        cancel,
        rt,
        guard,
        done,
    } = job;
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = guard;
        if backend.is_online() {
            run_online_session(backend, &params, &queue, &event_tx, &cancel, &rt);
        } else {
            run_offline_session(backend, &params, &queue, &event_tx, &cancel, &rt);
        }
    }))
    .is_err();
    if crashed {
        // Flag the worker dead before notifying the driver so a crashed session is never
        // mistaken for a reusable cached worker once `done` is observed.
        alive.store(false, Ordering::SeqCst);
        cancel.cancel();
        queue.abort();
        let _ = event_tx.send(Err(ModelError::Unavailable(format!(
            "sherpa ASR worker for package '{}' panicked",
            params.package_id
        ))));
        if let Some(done) = done {
            let _ = done.send(());
        }
        drop(event_tx);
        return false;
    }
    if let Some(done) = done {
        let _ = done.send(());
    }
    drop(event_tx);
    true
}

struct AsrWorkerPermit {
    worker: Arc<SherpaAsrWorker>,
    ephemeral: bool,
    _package_leases: Vec<super::receipts::PackageLeaseLock>,
}

impl AsrWorkerPermit {
    fn worker(&self) -> &Arc<SherpaAsrWorker> {
        &self.worker
    }
}

impl Drop for AsrWorkerPermit {
    fn drop(&mut self) {
        self.worker.end_session();
        if self.ephemeral {
            self.worker.shutdown();
        }
        // `_package_leases` drop AFTER `worker.shutdown()` has joined the worker thread
        // and destroyed the native recognizer handle.
    }
}

static ASR_WORKER_CREATE_LOCKS: std::sync::OnceLock<
    Mutex<BTreeMap<VoiceSlot, Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::OnceLock::new();

pub(super) fn slot_worker_create_lock(slot: VoiceSlot) -> Arc<tokio::sync::Mutex<()>> {
    let map = ASR_WORKER_CREATE_LOCKS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(slot)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

async fn spawn_ephemeral_asr_worker(
    runtime: &Arc<VoiceRuntime>,
    prepared: &PreparedAsr,
    cancel: &CancellationToken,
) -> Result<Option<AsrWorkerPermit>, ModelError> {
    let worker_leases = runtime
        .acquire_package_leases(&prepared.package_refs)
        .map_err(|err| ModelError::Unavailable(err.message))?;
    let (worker, mut init_rx) = spawn_asr_worker(prepared.engine_init())?;
    let init_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            worker.shutdown();
            drop(worker_leases);
            return Ok(None);
        }
        result = &mut init_rx => result,
    };
    match init_result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            worker.shutdown();
            drop(worker_leases);
            return Err(error);
        }
        Err(_) => {
            worker.shutdown();
            drop(worker_leases);
            return Err(ModelError::Unavailable(
                "sherpa ASR worker stopped during initialization".into(),
            ));
        }
    }
    if !worker.try_begin_session(cancel) {
        worker.shutdown();
        drop(worker_leases);
        return Err(ModelError::Unavailable(
            "sherpa ASR worker could not start a session".into(),
        ));
    }
    Ok(Some(AsrWorkerPermit {
        worker,
        ephemeral: true,
        _package_leases: worker_leases,
    }))
}

/// Real trial-load for Sherpa ASR packages when assistant power is On (`B0-3`):
/// constructs the native Sherpa recognizer (or test hook) and immediately drops it
/// without populating `cached_workers` or disrupting the active binding.
pub(crate) fn trial_load_package(
    config_dir: &Path,
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<(), kiki_dive_contract::voice_hub::VoiceError> {
    let family = infer_asr_family(receipt, options).map_err(|err| {
        kiki_dive_contract::voice_hub::VoiceError::new("corrupt_package", "select", err.to_string(), false)
    })?;
    let (online_config, offline_config) = if family.is_online() {
        let config = build_online_recognizer_config(receipt, options).map_err(|err| {
            kiki_dive_contract::voice_hub::VoiceError::new("corrupt_package", "select", err.to_string(), false)
        })?;
        validate_online_config_files(&config).map_err(|err| {
            kiki_dive_contract::voice_hub::VoiceError::new("missing_files", "select", err.to_string(), false)
        })?;
        (Some(config), None)
    } else {
        let config = build_offline_recognizer_config(receipt, options).map_err(|err| {
            kiki_dive_contract::voice_hub::VoiceError::new("corrupt_package", "select", err.to_string(), false)
        })?;
        validate_offline_config_files(&config).map_err(|err| {
            kiki_dive_contract::voice_hub::VoiceError::new("missing_files", "select", err.to_string(), false)
        })?;
        (None, Some(Arc::new(config)))
    };
    let silero_path = resolve_silero_vad_path(receipt, config_dir).map_err(|err| {
        kiki_dive_contract::voice_hub::VoiceError::new("missing_files", "select", err.to_string(), false)
    })?;
    let tuning = VadTuning::for_capture(0, 0, options).map_err(|err| {
        kiki_dive_contract::voice_hub::VoiceError::new("corrupt_package", "select", err.to_string(), false)
    })?;
    let vad_config = build_vad_config(&silero_path, &tuning);
    let init = AsrEngineInit {
        package_id: receipt.package.id.clone(),
        online_config,
        offline_config,
        refiner_config: None,
        vad_config,
    };
    let backend = create_asr_backend(&init).map_err(|err| {
        kiki_dive_contract::voice_hub::VoiceError::new(
            "load_failed",
            "select",
            format!("sherpa ASR package '{}' failed trial load: {err}", receipt.package.id),
            false,
        )
    })?;
    drop(backend);
    Ok(())
}

async fn acquire_asr_permit(
    runtime: &Arc<VoiceRuntime>,
    scope: VoiceScope,
    prepared: &PreparedAsr,
    ephemeral: bool,
    cancel: &CancellationToken,
) -> Result<Option<AsrWorkerPermit>, ModelError> {
    if ephemeral {
        // Ephemeral self-test (`B2-1`): run on a strictly ephemeral worker thread that shuts down
        // and releases all package locks as soon as the self-test finishes, never populating
        // persistent `cached_workers` or claiming slot residency.
        return spawn_ephemeral_asr_worker(runtime, prepared, cancel).await;
    }
    if let Some(worker) =
        runtime.get_cached_worker::<SherpaAsrWorker>(scope, VoiceSlot::Asr, &prepared.fingerprint)
    {
        if worker.is_alive() {
            if worker.try_begin_session(cancel) {
                return Ok(Some(AsrWorkerPermit {
                    worker,
                    ephemeral: false,
                    _package_leases: Vec::new(),
                }));
            }
            // Overlapping session on a busy owner: serve it on a temporary uncached owner so
            // concurrent streams never corrupt the cached recognizer state.
            return spawn_ephemeral_asr_worker(runtime, prepared, cancel).await;
        }
        runtime.clear_cached_worker(scope, VoiceSlot::Asr);
        runtime.mark_slot_resident(scope, VoiceSlot::Asr, false, None, None);
    }

    let create_lock = slot_worker_create_lock(VoiceSlot::Asr);
    let create_guard = create_lock.lock().await;
    if let Some(worker) =
        runtime.get_cached_worker::<SherpaAsrWorker>(scope, VoiceSlot::Asr, &prepared.fingerprint)
    {
        if worker.is_alive() {
            if worker.try_begin_session(cancel) {
                return Ok(Some(AsrWorkerPermit {
                    worker,
                    ephemeral: false,
                    _package_leases: Vec::new(),
                }));
            }
            drop(create_guard);
            return spawn_ephemeral_asr_worker(runtime, prepared, cancel).await;
        }
        runtime.clear_cached_worker(scope, VoiceSlot::Asr);
        runtime.mark_slot_resident(scope, VoiceSlot::Asr, false, None, None);
    }
    let worker_leases = runtime
        .acquire_package_leases(&prepared.package_refs)
        .map_err(|err| ModelError::Unavailable(err.message))?;
    let (worker, mut init_rx) = spawn_asr_worker(prepared.engine_init())?;
    let init_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            worker.shutdown();
            drop(worker_leases);
            return Ok(None);
        }
        result = &mut init_rx => result,
    };
    match init_result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            worker.shutdown();
            drop(worker_leases);
            return Err(error);
        }
        Err(_) => {
            worker.shutdown();
            drop(worker_leases);
            return Err(ModelError::Unavailable(
                "sherpa ASR worker stopped during initialization".into(),
            ));
        }
    }
    if !worker.try_begin_session(cancel) {
        worker.shutdown();
        drop(worker_leases);
        return Err(ModelError::Unavailable(
            "sherpa ASR worker could not start a session".into(),
        ));
    }
    let shutdown_worker = Arc::clone(&worker);
    runtime.put_cached_worker(
        scope,
        VoiceSlot::Asr,
        prepared.fingerprint.clone(),
        Arc::clone(&worker),
        worker_leases,
        Box::new(move || shutdown_worker.shutdown()),
    );
    runtime.mark_slot_resident(scope, VoiceSlot::Asr, true, Some("sherpa"), Some("CPU"));
    drop(create_guard);
    Ok(Some(AsrWorkerPermit {
        worker,
        ephemeral: false,
        _package_leases: Vec::new(),
    }))
}

async fn run_audio_pump(
    mut pcm: Input<Pcm>,
    live: bool,
    queue: Arc<SessionQueue>,
    cancel: CancellationToken,
) {
    struct AbortOnDrop {
        queue: Arc<SessionQueue>,
        armed: bool,
    }
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            if self.armed {
                self.queue.abort();
            }
        }
    }
    let mut abort_guard = AbortOnDrop {
        queue: Arc::clone(&queue),
        armed: true,
    };
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                queue.abort();
                abort_guard.armed = false;
                return;
            }
            next = pcm.next() => match next {
                Some(chunk) => {
                    if chunk.is_empty() {
                        if live {
                            queue.push_control(SessionEvent::InputGap);
                        }
                        continue;
                    }
                    if !queue.push_audio(chunk).await {
                        abort_guard.armed = false;
                        return;
                    }
                }
                None => {
                    queue.push_control(SessionEvent::InputClosed);
                    abort_guard.armed = false;
                    return;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_asr_session(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    prepared: PreparedAsr,
    queue: Arc<SessionQueue>,
    event_tx: mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    cancel: CancellationToken,
    rt: tokio::runtime::Handle,
    guard: SlotLeaseGuard,
    ephemeral: bool,
) {
    let params = prepared.session_params();
    let fingerprint = prepared.fingerprint.clone();
    let mut guard = Some(guard);
    for attempt in 0..2u8 {
        if cancel.is_cancelled() {
            return;
        }
        let permit = match acquire_asr_permit(&runtime, scope, &prepared, ephemeral, &cancel).await {
            Ok(Some(permit)) => permit,
            Ok(None) => return,
            Err(error) => {
                let _ = event_tx.send(Err(error));
                return;
            }
        };
        if cancel.is_cancelled() {
            drop(permit);
            return;
        }
        let (done_tx, done_rx) = oneshot::channel();
        let job = AsrJob::Session(Box::new(AsrSessionJob {
            params: params.clone(),
            queue: Arc::clone(&queue),
            event_tx: event_tx.clone(),
            cancel: cancel.clone(),
            rt: rt.clone(),
            guard: guard.take(),
            done: Some(done_tx),
        }));
        match permit.worker().submit(job) {
            Ok(()) => {
                let worker = Arc::clone(permit.worker());
                let _ = done_rx.await;
                if !worker.is_alive() {
                    if let Some(cached) = runtime
                        .get_cached_worker::<SherpaAsrWorker>(scope, VoiceSlot::Asr, &fingerprint)
                        && Arc::ptr_eq(&cached, &worker)
                    {
                        runtime.clear_cached_worker(scope, VoiceSlot::Asr);
                        runtime.mark_slot_resident(scope, VoiceSlot::Asr, false, None, None);
                    }
                }
                drop(permit);
                return;
            }
            Err(returned_job) => {
                if let AsrJob::Session(mut session) = returned_job {
                    guard = session.guard.take();
                }
                let worker = Arc::clone(permit.worker());
                drop(permit);
                if let Some(cached) = runtime
                    .get_cached_worker::<SherpaAsrWorker>(scope, VoiceSlot::Asr, &fingerprint)
                    && Arc::ptr_eq(&cached, &worker)
                {
                    runtime.clear_cached_worker(scope, VoiceSlot::Asr);
                    runtime.mark_slot_resident(scope, VoiceSlot::Asr, false, None, None);
                }
                if attempt == 1 {
                    let _ = event_tx.send(Err(ModelError::Unavailable(
                        "sherpa ASR worker exited before the session started".into(),
                    )));
                    return;
                }
            }
        }
    }
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn emit_events(
    tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    events: Vec<SpeechEvent>,
) -> bool {
    events.into_iter().all(|event| tx.send(Ok(event)).is_ok())
}

pub(super) fn event_stream<T: Send + 'static>(
    rx: mpsc::UnboundedReceiver<Result<T, ModelError>>,
    ctx_cancel: CancellationToken,
    deadline: tokio::time::Instant,
    cancel: CancellationToken,
) -> Output<T> {
    let guard = CancelOnDrop(cancel);
    stream::unfold(Some((rx, ctx_cancel, deadline, guard)), |state| async move {
        let (mut rx, ctx_cancel, deadline, guard) = state?;
        let item = tokio::select! {
            biased;
            _ = ctx_cancel.cancelled() => {
                drop(guard);
                return Some((Err(ModelError::Cancelled), None));
            }
            _ = tokio::time::sleep_until(deadline) => {
                drop(guard);
                return Some((Err(ModelError::DeadlineExceeded), None));
            }
            next = rx.recv() => next,
        };
        match item {
            Some(event) => Some((event, Some((rx, ctx_cancel, deadline, guard)))),
            None => {
                drop(guard);
                None
            }
        }
    })
    .boxed()
}

/// Open a Sherpa-ONNX ASR session for the selected installed package.
///
/// The capture policy is taken synchronously here (`loopback_stt = true` because
/// sherpa-onnx is genuinely on-device), then all model work moves to a dedicated blocking
/// thread. Cancellation or dropping the returned stream stops the worker immediately and
/// returns the `VoiceSlot::Asr` lease.
pub fn open_sherpa_asr(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    refiner: VoiceBinding,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    pcm: Input<Pcm>,
) -> Output<SpeechEvent> {
    open_sherpa_asr_with_mode(runtime, scope, receipt, refiner, options, ctx, pcm, false)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn open_sherpa_asr_with_mode(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    refiner: VoiceBinding,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    pcm: Input<Pcm>,
    ephemeral: bool,
) -> Output<SpeechEvent> {
    capture_segmented(ctx, pcm, true, move |ctx, pcm, policy| {
        open_captured(runtime, scope, receipt, refiner, options, ctx, pcm, policy, ephemeral)
    })
}

#[allow(clippy::too_many_arguments)]
fn open_captured(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    refiner: VoiceBinding,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    pcm: Input<Pcm>,
    policy: Option<CapturePolicy>,
    ephemeral: bool,
) -> Output<SpeechEvent> {
    if ctx.cancellation_token.is_cancelled() {
        return stream::once(async { Err(ModelError::Cancelled) }).boxed();
    }
    let prepared = match prepare_asr(
        &runtime,
        scope,
        &receipt,
        &refiner,
        &options,
        policy.as_ref(),
        ephemeral,
    ) {
        Ok(prepared) => prepared,
        Err(error) => return stream::once(async move { Err(error) }).boxed(),
    };
    let package_leases = match runtime.acquire_package_leases(&prepared.package_refs) {
        Ok(leases) => leases,
        Err(error) => {
            let message = error.message;
            return stream::once(async move { Err(ModelError::Unavailable(message)) }).boxed();
        }
    };
    let guard = runtime.begin_lease_guard(scope, VoiceSlot::Asr, package_leases);
    let cancel = ctx.cancellation_token.child_token();
    let ctx_cancel = ctx.cancellation_token.clone();
    let deadline = ctx.deadline;

    let queue = SessionQueue::new();
    let (event_tx, event_rx) = mpsc::unbounded_channel::<Result<SpeechEvent, ModelError>>();

    let pump_queue = Arc::clone(&queue);
    let pump_cancel = cancel.clone();
    let live = policy.is_some();
    tokio::spawn(async move {
        run_audio_pump(pcm, live, pump_queue, pump_cancel).await;
    });

    let rt = tokio::runtime::Handle::current();
    let driver_cancel = cancel.clone();
    tokio::spawn(async move {
        drive_asr_session(
            runtime,
            scope,
            prepared,
            queue,
            event_tx,
            driver_cancel,
            rt,
            guard,
            ephemeral,
        )
        .await;
    });

    event_stream(event_rx, ctx_cancel, deadline, cancel)
}

// ───────────────────────────── ASR session workers ─────────────────────────────

enum UtteranceAudio {
    F32(Vec<f32>),
    I16(Vec<i16>),
}

impl UtteranceAudio {
    fn into_f32(self) -> Vec<f32> {
        match self {
            Self::F32(samples) => samples,
            Self::I16(samples) => samples
                .into_iter()
                .map(|sample| f32::from(sample) / 32768.0)
                .collect(),
        }
    }

    fn into_i16(self) -> Vec<i16> {
        match self {
            Self::I16(samples) => samples,
            Self::F32(samples) => samples
                .into_iter()
                .map(|sample| {
                    let clamped = if sample.is_finite() {
                        sample.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    (clamped * 32767.0).round() as i16
                })
                .collect(),
        }
    }
}

fn refine_with_sherpa(
    backend: &mut dyn AsrBackend,
    audio: UtteranceAudio,
    first_pass: String,
) -> String {
    if !backend.has_refiner() {
        return first_pass;
    }
    let samples = audio.into_f32();
    if samples.is_empty() {
        return first_pass;
    }
    let refined = backend.refiner_decode(&samples);
    if refined.is_empty() { first_pass } else { refined }
}

/// Resolve one finished first-pass utterance: emit exactly one `Final`, or hand the utterance
/// (with its preview `Partial`) to the bounded `transcribe_cpp` second pass.
fn finalize_utterance(
    backend: &mut dyn AsrBackend,
    tracker: &mut UtteranceTracker,
    refine: &mut RefineCoordinator,
    event_tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    first_pass: String,
    audio: UtteranceAudio,
) -> bool {
    let first_pass = first_pass.trim().to_owned();
    if refine.plan_kind() == RefinePlanKind::TranscribeCpp && !first_pass.is_empty() {
        let pcm = audio.into_i16();
        return refine.begin_utterance(tracker, event_tx, first_pass, pcm);
    }
    let final_text = match refine.plan_kind() {
        RefinePlanKind::Sherpa => refine_with_sherpa(backend, audio, first_pass),
        _ => first_pass,
    };
    let events = tracker.on_final(&final_text);
    emit_events(event_tx, events)
}

/// The utterance around a gap in the audio. Either half may be only part of a command, so it is
/// dropped at its next boundary.
#[derive(Default)]
struct TornUtterance {
    active: bool,
    quiet: usize,
}

impl TornUtterance {
    /// Forget the utterance the gap cut short; returns `false` when the receiver is gone.
    fn begin(
        &mut self,
        backend: &mut dyn AsrBackend,
        refine: &mut RefineCoordinator,
        tracker: &mut UtteranceTracker,
        event_tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    ) -> bool {
        // An utterance still in its second pass was complete before the gap.
        if !refine.flush_pending(tracker, event_tx) {
            return false;
        }
        self.active = true;
        self.quiet = 0;
        backend.vad_reset();
        while !backend.vad_is_empty() {
            backend.vad_pop();
        }
        emit_events(event_tx, tracker.on_final(""))
    }

    /// After a second without speech, the next onset starts a whole utterance again.
    fn observe(&mut self, detected: bool, samples: usize) {
        self.quiet = if detected { 0 } else { self.quiet + samples };
        if self.quiet >= CAPTURE_SAMPLE_RATE as usize {
            self.active = false;
        }
    }

    fn take(&mut self) -> bool {
        std::mem::take(&mut self.active)
    }
}

/// EOF handling: commit the remaining utterance (or wait for the pending bounded second pass
/// within its `wait_timeout`) so `Final` is emitted at most once and never dropped.
#[allow(clippy::too_many_arguments)]
fn finish_session_eof(
    backend: &mut dyn AsrBackend,
    tracker: &mut UtteranceTracker,
    refine: &mut RefineCoordinator,
    event_tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    final_text: String,
    audio: UtteranceAudio,
    cancel: &CancellationToken,
) -> bool {
    let final_text = final_text.trim().to_owned();
    match refine.plan_kind() {
        RefinePlanKind::None => {
            let events = tracker.on_eof(&final_text);
            emit_events(event_tx, events)
        }
        RefinePlanKind::Sherpa => {
            let refined = refine_with_sherpa(backend, audio, final_text);
            let events = tracker.on_eof(&refined);
            emit_events(event_tx, events)
        }
        RefinePlanKind::TranscribeCpp => {
            if !final_text.is_empty() {
                let pcm = audio.into_i16();
                if !refine.begin_utterance(tracker, event_tx, final_text, pcm) {
                    return false;
                }
                return refine.await_pending(tracker, event_tx, cancel);
            }
            if refine.has_pending() {
                return refine.await_pending(tracker, event_tx, cancel);
            }
            let events = tracker.on_eof("");
            emit_events(event_tx, events)
        }
    }
}

fn run_online_session(
    backend: &mut dyn AsrBackend,
    params: &AsrSessionParams,
    queue: &Arc<SessionQueue>,
    event_tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    cancel: &CancellationToken,
    rt: &tokio::runtime::Handle,
) {
    backend.vad_reset();
    while !backend.vad_is_empty() {
        backend.vad_pop();
    }
    backend.online_reset();
    let mut tracker = UtteranceTracker::new();
    let mut refine = RefineCoordinator::new(params.refine.clone(), Arc::clone(queue), rt.clone());
    let mut prev_detected = false;
    let mut latest_text = String::new();
    let mut utterance_pcm: Vec<i16> = Vec::new();
    let collect_audio = refine.needs_audio();
    let mut torn = TornUtterance::default();
    let tail_padding = vec![0.0f32; tail_padding_samples()];

    loop {
        if cancel.is_cancelled() {
            return;
        }
        let Some(event) = queue.pop() else {
            if cancel.is_cancelled() {
                return;
            }
            break;
        };
        if cancel.is_cancelled() {
            return;
        }
        let chunk = match event {
            SessionEvent::Audio(chunk) => chunk,
            SessionEvent::RefineDone { id, text } => {
                if !refine.complete(id, text, &mut tracker, event_tx) {
                    return;
                }
                continue;
            }
            SessionEvent::InputGap => {
                if !torn.begin(backend, &mut refine, &mut tracker, event_tx) {
                    return;
                }
                backend.online_reset();
                prev_detected = false;
                latest_text.clear();
                utterance_pcm.clear();
                continue;
            }
            SessionEvent::InputClosed => break,
        };
        let samples: Vec<f32> = chunk.iter().map(|&s| f32::from(s) / 32768.0).collect();
        if collect_audio {
            utterance_pcm.extend_from_slice(&chunk);
        }

        // 1) Silero VAD first: 512-sample (32 ms) windows for immediate onset detection.
        let mut silero_boundary = false;
        for window in samples.chunks(SILERO_WINDOW_SAMPLES) {
            backend.vad_accept(window);
            let detected = backend.vad_detected();
            if detected && !prev_detected {
                if !refine.flush_pending(&mut tracker, event_tx) {
                    return;
                }
                let events = tracker.on_speech_onset();
                if !emit_events(event_tx, events) {
                    return;
                }
            }
            prev_detected = detected;
            torn.observe(detected, window.len());
        }
        while !backend.vad_is_empty() {
            backend.vad_pop();
            silero_boundary = true;
        }

        // Silence before an onset is not part of the utterance the second pass will read.
        const LEAD_IN: usize = CAPTURE_SAMPLE_RATE as usize;
        if !prev_detected
            && !tracker.is_started()
            && latest_text.is_empty()
            && utterance_pcm.len() > 2 * LEAD_IN
        {
            utterance_pcm.drain(..utterance_pcm.len() - LEAD_IN);
        }

        // 2) Stream the same audio into the online recognizer.
        backend.online_accept(&samples);
        let stop_at_endpoint = params.endpoint_mode == EndpointMode::Online;
        let (texts, online_boundary) = backend.online_decode_ready(stop_at_endpoint);
        for text in texts {
            if !text.is_empty() {
                latest_text = text.clone();
            }
            let events = tracker.on_partial(&text);
            if !emit_events(event_tx, events) {
                return;
            }
        }

        let boundary =
            online_boundary || (params.endpoint_mode == EndpointMode::Silero && silero_boundary);
        if boundary {
            if params.endpoint_mode == EndpointMode::Silero {
                // Flush the online model's lookahead before taking the sentence final.
                backend.online_accept(&tail_padding);
                let _ = backend.online_decode_ready(false);
            }
            let mut first_pass = backend.online_result_text();
            if first_pass.is_empty() {
                first_pass = latest_text.clone();
            }
            let audio = UtteranceAudio::I16(std::mem::take(&mut utterance_pcm));
            let delivered = if torn.take() {
                emit_events(event_tx, tracker.on_final(""))
            } else {
                finalize_utterance(backend, &mut tracker, &mut refine, event_tx, first_pass, audio)
            };
            if !delivered {
                return;
            }
            backend.online_reset();
            backend.vad_reset();
            prev_detected = false;
            latest_text.clear();
        }
    }

    if cancel.is_cancelled() {
        return;
    }
    // Input EOF (PTT release / end of stream): pad ~0.3 s of zeros, finish input, drain.
    backend.online_accept(&tail_padding);
    backend.online_input_finished();
    let (texts, _) = backend.online_decode_ready(false);
    let mut final_text = String::new();
    for text in texts {
        if !text.is_empty() {
            final_text = text;
        }
    }
    let result = backend.online_result_text();
    if !result.is_empty() {
        final_text = result;
    }
    if final_text.is_empty() {
        final_text = latest_text;
    }
    if torn.take() {
        final_text.clear();
    }
    backend.vad_flush();
    while !backend.vad_is_empty() {
        backend.vad_pop();
    }
    let audio = UtteranceAudio::I16(std::mem::take(&mut utterance_pcm));
    let _ = finish_session_eof(
        backend,
        &mut tracker,
        &mut refine,
        event_tx,
        final_text,
        audio,
        cancel,
    );
    backend.vad_reset();
    while !backend.vad_is_empty() {
        backend.vad_pop();
    }
}

// ───────────────────────────── Offline (segment / PTT) worker ─────────────────────────────

fn drain_offline_segments(
    backend: &mut dyn AsrBackend,
    event_tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    tracker: &mut UtteranceTracker,
    refine: &mut RefineCoordinator,
    torn: &mut TornUtterance,
    cancel: &CancellationToken,
) -> Option<bool> {
    let mut decoded_any = false;
    while !backend.vad_is_empty() {
        if cancel.is_cancelled() {
            return None;
        }
        let Some(samples) = backend.vad_front_samples() else {
            break;
        };
        backend.vad_pop();
        decoded_any = true;
        if torn.take() {
            if !emit_events(event_tx, tracker.on_final("")) {
                return None;
            }
            continue;
        }
        let text = backend.offline_decode(&samples);
        if !finalize_utterance(
            backend,
            tracker,
            refine,
            event_tx,
            text,
            UtteranceAudio::F32(samples),
        ) {
            return None;
        }
    }
    Some(decoded_any)
}

fn run_offline_session(
    backend: &mut dyn AsrBackend,
    params: &AsrSessionParams,
    queue: &Arc<SessionQueue>,
    event_tx: &mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>,
    cancel: &CancellationToken,
    rt: &tokio::runtime::Handle,
) {
    backend.vad_reset();
    while !backend.vad_is_empty() {
        backend.vad_pop();
    }
    let mut tracker = UtteranceTracker::new();
    let mut refine = RefineCoordinator::new(params.refine.clone(), Arc::clone(queue), rt.clone());
    let mut prev_detected = false;
    let mut pending_audio: Vec<f32> = Vec::new();
    let mut decoded_any_segment = false;
    let mut speech_seen = false;
    let mut torn = TornUtterance::default();

    loop {
        if cancel.is_cancelled() {
            return;
        }
        let Some(event) = queue.pop() else {
            if cancel.is_cancelled() {
                return;
            }
            break;
        };
        if cancel.is_cancelled() {
            return;
        }
        let chunk = match event {
            SessionEvent::Audio(chunk) => chunk,
            SessionEvent::RefineDone { id, text } => {
                if !refine.complete(id, text, &mut tracker, event_tx) {
                    return;
                }
                continue;
            }
            SessionEvent::InputGap => {
                if !torn.begin(backend, &mut refine, &mut tracker, event_tx) {
                    return;
                }
                prev_detected = false;
                decoded_any_segment = true;
                pending_audio = Vec::new();
                continue;
            }
            SessionEvent::InputClosed => break,
        };
        let samples: Vec<f32> = chunk.iter().map(|&s| f32::from(s) / 32768.0).collect();
        // Only a stream in which the VAD never hears speech is decoded from this buffer.
        if !decoded_any_segment && !speech_seen {
            pending_audio.extend_from_slice(&samples);
            if pending_audio.len() > 2 * PTT_FALLBACK_SAMPLES {
                pending_audio.drain(..pending_audio.len() - PTT_FALLBACK_SAMPLES);
            }
        }

        for window in samples.chunks(SILERO_WINDOW_SAMPLES) {
            backend.vad_accept(window);
            let detected = backend.vad_detected();
            if detected && !prev_detected {
                speech_seen = true;
                if !refine.flush_pending(&mut tracker, event_tx) {
                    return;
                }
                let events = tracker.on_speech_onset();
                if !emit_events(event_tx, events) {
                    return;
                }
            }
            prev_detected = detected;
            torn.observe(detected, window.len());
        }
        let Some(decoded) = drain_offline_segments(
            backend,
            event_tx,
            &mut tracker,
            &mut refine,
            &mut torn,
            cancel,
        ) else {
            return;
        };
        if decoded {
            decoded_any_segment = true;
            // VAD segments carry their own pre-roll; drop the PTT fallback buffer so the
            // same speech is never decoded twice.
            pending_audio = Vec::new();
        }
    }

    if cancel.is_cancelled() {
        return;
    }
    // EOF: flush open VAD speech into a final segment and decode everything queued.
    backend.vad_flush();
    let Some(decoded_at_flush) = drain_offline_segments(
        backend,
        event_tx,
        &mut tracker,
        &mut refine,
        &mut torn,
        cancel,
    ) else {
        return;
    };
    if decoded_at_flush {
        decoded_any_segment = true;
    }
    if cancel.is_cancelled() {
        return;
    }
    if !decoded_any_segment && !speech_seen && !pending_audio.is_empty() {
        // PTT / direct EOF path: the VAD never segmented this utterance, decode the whole
        // buffered audio once as a single utterance.
        let text = backend.offline_decode(&pending_audio);
        let audio = UtteranceAudio::F32(std::mem::take(&mut pending_audio));
        let _ = finish_session_eof(
            backend,
            &mut tracker,
            &mut refine,
            event_tx,
            text,
            audio,
            cancel,
        );
    } else {
        let _ = finish_session_eof(
            backend,
            &mut tracker,
            &mut refine,
            event_tx,
            String::new(),
            UtteranceAudio::F32(Vec::new()),
            cancel,
        );
    }
    backend.vad_reset();
    while !backend.vad_is_empty() {
        backend.vad_pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_padding_is_about_300ms_at_16k() {
        assert_eq!(tail_padding_samples(), 4800);
    }

    #[test]
    fn tracker_orders_preview_after_onset_and_never_emits_emergency_stop() {
        let mut tracker = UtteranceTracker::new();
        assert!(tracker.on_partial("停").is_empty());
        assert_eq!(
            tracker.on_speech_onset(),
            vec![SpeechEvent::SpeechStarted, SpeechEvent::Partial("停".into())]
        );
        assert_eq!(
            tracker.on_partial("停止。"),
            vec![SpeechEvent::Partial("停止。".into())]
        );
        assert_eq!(
            tracker.on_eof("停止。"),
            vec![SpeechEvent::Final("停止。".into())]
        );
        assert!(tracker.on_eof("").is_empty());
        assert!(!tracker.any_final() || tracker.on_eof("").is_empty());
    }

    /// Loud samples are speech. The offline decoder answers with the length of the segment and
    /// the online one with the length of the audio since its last reset.
    #[derive(Default)]
    struct EnergyBackend {
        online: bool,
        detected: bool,
        segment: Vec<f32>,
        finished: Option<Vec<f32>>,
        heard: usize,
    }

    impl AsrBackend for EnergyBackend {
        fn is_online(&self) -> bool {
            self.online
        }
        fn vad_accept(&mut self, samples: &[f32]) {
            self.detected = samples.iter().any(|sample| sample.abs() > 0.1);
            if self.detected {
                self.segment.extend_from_slice(samples);
            } else if !self.segment.is_empty() {
                self.finished = Some(std::mem::take(&mut self.segment));
            }
        }
        fn vad_detected(&mut self) -> bool {
            self.detected
        }
        fn vad_is_empty(&mut self) -> bool {
            self.finished.is_none()
        }
        fn vad_pop(&mut self) {
            self.finished = None;
        }
        fn vad_front_samples(&mut self) -> Option<Vec<f32>> {
            self.finished.clone()
        }
        fn vad_reset(&mut self) {
            self.detected = false;
            self.segment.clear();
        }
        fn vad_flush(&mut self) {
            if !self.segment.is_empty() {
                self.finished = Some(std::mem::take(&mut self.segment));
            }
        }
        fn online_accept(&mut self, samples: &[f32]) {
            self.heard += samples.iter().filter(|sample| sample.abs() > 0.1).count();
        }
        fn online_result_text(&mut self) -> String {
            if self.heard == 0 {
                String::new()
            } else {
                self.heard.to_string()
            }
        }
        fn online_reset(&mut self) {
            self.heard = 0;
        }
        fn offline_decode(&mut self, samples: &[f32]) -> String {
            samples.len().to_string()
        }
    }

    fn run_with_gap(online: bool, events: Vec<SessionEvent>) -> Vec<SpeechEvent> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let queue = SessionQueue::new();
        for event in events {
            queue.push_control(event);
        }
        queue.push_control(SessionEvent::InputClosed);
        let params = AsrSessionParams {
            package_id: "test".to_owned(),
            endpoint_mode: EndpointMode::Silero,
            refine: RefinePlan::None,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = EnergyBackend {
            online,
            ..EnergyBackend::default()
        };
        let run = if online {
            run_online_session
        } else {
            run_offline_session
        };
        run(
            &mut backend,
            &params,
            &queue,
            &tx,
            &CancellationToken::new(),
            rt.handle(),
        );
        drop(tx);
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|event| event.unwrap())
            .collect()
    }

    #[test]
    fn audio_around_a_gap_is_never_committed_and_the_next_utterance_is() {
        const WINDOW: usize = SILERO_WINDOW_SAMPLES;
        let speech = |windows: usize| SessionEvent::Audio(vec![20_000; windows * WINDOW]);
        let pause = || SessionEvent::Audio(vec![0; 4 * WINDOW]);
        for online in [false, true] {
            let events = run_with_gap(
                online,
                vec![
                    speech(2),
                    pause(),
                    speech(3),
                    SessionEvent::InputGap,
                    speech(4),
                    pause(),
                    speech(5),
                    pause(),
                ],
            );
            let started = SpeechEvent::SpeechStarted;
            let whole = |windows: usize| SpeechEvent::Final((windows * WINDOW).to_string());
            assert_eq!(
                events,
                [
                    started.clone(),
                    whole(2),
                    started.clone(),
                    SpeechEvent::SpeechEnded,
                    started.clone(),
                    SpeechEvent::SpeechEnded,
                    started,
                    whole(5),
                ],
                "online={online}"
            );
        }
    }

    #[test]
    fn a_gap_in_silence_costs_no_later_utterance() {
        let quiet = CAPTURE_SAMPLE_RATE as usize + SILERO_WINDOW_SAMPLES;
        for online in [false, true] {
            let events = run_with_gap(
                online,
                vec![
                    SessionEvent::InputGap,
                    SessionEvent::Audio(vec![0; quiet]),
                    SessionEvent::Audio(vec![20_000; SILERO_WINDOW_SAMPLES]),
                    SessionEvent::Audio(vec![0; SILERO_WINDOW_SAMPLES]),
                ],
            );
            assert_eq!(
                events,
                [
                    SpeechEvent::SpeechStarted,
                    SpeechEvent::Final(SILERO_WINDOW_SAMPLES.to_string()),
                ],
                "online={online}"
            );
        }
    }
}
