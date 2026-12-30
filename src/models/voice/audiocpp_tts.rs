//! audio.cpp v0.9.9 SSE & WAV TTS adapter (owned by W3).
//!
//! Talks to the managed loopback `audiocpp_server` (`POST /v1/audio/speech`):
//! - **Streaming (`mode: "streaming"`)**: `response_format: "pcm"`, `stream_format: "sse"`,
//!   `Accept: text/event-stream`. Each `speech.audio.delta` event carries independently
//!   base64-encoded PCM bytes, normalized incrementally through
//!   [`StreamingPcmNormalizer`] into 24 kHz mono `i16` PCM and emitted as soon as each frame
//!   decodes (never batched until EOF). Frames are parsed by the shared
//!   [`SseRecordReader`] so multi-byte UTF-8 and JSON lines split across TCP packets stay
//!   intact. Corrupt base64, an `error` event, `speech.audio.done` ordering violations,
//!   EOF without `[DONE]`, missing `speech.audio.done`, empty audio, and unpaired trailing
//!   bytes all surface as [`ModelError::Protocol`].
//! - **Offline (`mode: "offline"`)**: `response_format: "wav"`, no `stream_format`; the
//!   returned WAV (any sample rate/channels PCM16 or float32) is decoded through
//!   [`decode_wav_any_to_24k`] into 24 kHz mono `i16` PCM.
//! - **Backend selection**: explicit `options.backend` wins; otherwise the backend is derived
//!   from the selected audio.cpp runtime package (`vulkan*` → `vulkan`, `cuda*` → `cuda`,
//!   `cpu*` → `cpu`). The `actual_backend`/`device` written back to [`VoiceRuntime`] come only
//!   from what the running server actually reports in `/health` or `/v1/models` (never from the
//!   requested launch config).
//! - **Family adaptation**:
//!   - `qwen3_tts` Base (voice clone): `voice_ref` (small local WAVs inlined as base64,
//!     files over the 5 MiB inline limit sent as absolute paths) plus `reference_text`,
//!     omitted when `options.x_vector_only_mode == true` (and that option forwarded).
//!   - `qwen3_tts` CustomVoice: speaker through `voice` (from `options.voice`/`speaker`/
//!     `voice_id` or the TTS profile voice) and optional `instruct`.
//!   - `qwen3_tts` VoiceDesign: `instruct` (accepts `options.instruct`/`instructions`/
//!     `instruction`; never sends both `instruct` and `instructions`).
//!   - `voxcpm2` streaming: forces `options.retry_badcase = false` (required by audio.cpp
//!     for streaming) and defaults its source PCM to 48 kHz.
//!   - Unknown streaming families require an explicit `options.sampleRateHz`; the adapter
//!     never guesses 24 kHz.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use kiki_dive_contract::voice_hub::{
    InstalledPackageReceipt, PackageRef, PcmSampleFormat, VoiceScope, VoiceSlot,
};
use futures::StreamExt;
use serde_json::{Map, Value, json};

use crate::models::brain::transport::{Events, SseFrame, SseRecordReader, output};
use crate::models::tts::{TTS_SAMPLES_PER_MS, TtsSynthesisRequest};
use crate::models::{Ctx, ModelError, Output, Pcm};

use super::audio_norm::{StreamingPcmNormalizer, decode_wav_any_to_24k};
use super::audiocpp_server::{
    AudioCppLaunchSpec, AudioCppServerEndpoint, AudioCppServerManager, infer_runtime_backend,
};
use super::receipts::resolve_layout_file;
use super::runtime::VoiceRuntime;

/// audio.cpp limits inline `voice_ref` base64 payloads to 5 MiB.
const VOICE_REF_INLINE_LIMIT_BYTES: u64 = 5 * 1024 * 1024;
const MAX_ERROR_SNIPPET_CHARS: usize = 300;

// ───────────────────────── Request planning ─────────────────────────

/// Detected audio.cpp TTS model family variant (only `qwen3_tts` splits into these).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudiocppVariant {
    Generic,
    Qwen3Base,
    Qwen3CustomVoice,
    Qwen3VoiceDesign,
}

/// Source PCM format expected from the audio.cpp streaming endpoint (or declared for offline
/// decoding bookkeeping).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudiocppSourceFormat {
    pub source_hz: u32,
    pub channels: u16,
    pub sample_format: PcmSampleFormat,
}

/// A fully built `/v1/audio/speech` request plus the format needed to normalize its audio.
#[derive(Debug, Clone)]
pub struct AudiocppRequestPlan {
    pub body: Value,
    pub streaming_sse: bool,
    pub source_hz: u32,
    pub channels: u16,
    pub sample_format: PcmSampleFormat,
}

fn opt_value<'a>(options: &'a BTreeMap<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(value) = options.get(*key)
            && !value.is_null()
        {
            return Some(value);
        }
    }
    None
}

fn opt_text(
    options: &BTreeMap<String, Value>,
    keys: &[&str],
    label: &str,
) -> Result<Option<String>, ModelError> {
    for key in keys {
        match options.get(*key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(text)) => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Ok(Some(trimmed.to_owned()));
                }
            }
            Some(_) => {
                return Err(ModelError::Config(format!(
                    "audio.cpp option '{label}' must be a string"
                )));
            }
        }
    }
    Ok(None)
}

fn value_as_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|n| n != 0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn value_as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn value_as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn opt_bool_strict(
    options: &BTreeMap<String, Value>,
    keys: &[&str],
    label: &str,
) -> Result<Option<bool>, ModelError> {
    for key in keys {
        match options.get(*key) {
            None | Some(Value::Null) => continue,
            Some(value) => match value_as_bool(value) {
                Some(flag) => return Ok(Some(flag)),
                None => {
                    return Err(ModelError::Config(format!(
                        "audio.cpp option '{label}' must be a boolean"
                    )));
                }
            },
        }
    }
    Ok(None)
}

fn normalize_token(raw: &str) -> String {
    raw.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

fn normalize_family(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "" | "qwen3tts" | "qwen3-tts" | "qwen3_tts" => "qwen3_tts".into(),
        "voxcpm2" | "voxcpm_2" | "voxcpm-2" => "voxcpm2".into(),
        "voxcpm" | "voxcpm1" | "voxcpm-1" => "voxcpm".into(),
        "kokorotts" | "kokoro-tts" => "kokoro_tts".into(),
        "pockettts" | "pocket-tts" => "pocket_tts".into(),
        other => other.replace('-', "_"),
    }
}

fn normalize_mode(mode: &str) -> Result<&'static str, ModelError> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "" | "streaming" | "stream" | "sse" => Ok("streaming"),
        "offline" | "wav" => Ok("offline"),
        other => Err(ModelError::Config(format!(
            "audio.cpp model mode must be 'streaming' or 'offline', got '{other}'"
        ))),
    }
}

/// Detect the model family from explicit options, probed capabilities, or package naming.
pub fn detect_audiocpp_family(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<String, ModelError> {
    for key in ["family", "modelFamily", "model_family", "ttsFamily", "tts_family"] {
        if let Some(text) = options
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Ok(normalize_family(text));
        }
    }
    if let Some(caps) = &receipt.probed_capabilities {
        if let Some(opts) = &caps.options
            && let Some(text) = opts
                .get("family")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        {
            return Ok(normalize_family(text));
        }
        for feature in &caps.features {
            let token = normalize_token(feature);
            if token.contains("qwen3tts") {
                return Ok("qwen3_tts".into());
            }
            if token.contains("voxcpm2") {
                return Ok("voxcpm2".into());
            }
            if token.contains("voxcpm") {
                return Ok("voxcpm".into());
            }
            if token.contains("kokoro") {
                return Ok("kokoro_tts".into());
            }
            if token.contains("pocket") {
                return Ok("pocket_tts".into());
            }
        }
    }
    let mut hint = format!(
        "{} {} {} {}",
        receipt.package.id,
        receipt.package.package_key,
        receipt.name,
        receipt.root_path
    );
    for entry in receipt.layout.values() {
        match entry {
            kiki_dive_contract::voice_hub::LayoutEntry::Single(rel) => {
                hint.push(' ');
                hint.push_str(rel);
            }
            kiki_dive_contract::voice_hub::LayoutEntry::Multiple(list) => {
                for rel in list {
                    hint.push(' ');
                    hint.push_str(rel);
                }
            }
        }
    }
    let lower = hint.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect();
    if compact.contains("qwen3tts") {
        return Ok("qwen3_tts".into());
    }
    if compact.contains("voxcpm2") {
        return Ok("voxcpm2".into());
    }
    if compact.contains("voxcpm") {
        return Ok("voxcpm".into());
    }
    if compact.contains("kokoro") {
        return Ok("kokoro_tts".into());
    }
    if compact.contains("pocket") {
        return Ok("pocket_tts".into());
    }
    Err(ModelError::Config(format!(
        "cannot determine audio.cpp model family for package '{}'; set options.family",
        receipt.package.id
    )))
}

fn default_mode_for_family(family: &str) -> &'static str {
    match normalize_family(family).as_str() {
        "qwen3_tts" | "voxcpm2" | "voxcpm" => "streaming",
        _ => "offline",
    }
}

/// Resolve the server model `mode` (`streaming` or `offline`).
pub fn resolve_audiocpp_mode(
    family: &str,
    options: &BTreeMap<String, Value>,
    receipt: &InstalledPackageReceipt,
) -> Result<String, ModelError> {
    if let Some(mode) = opt_text(options, &["mode", "ttsMode", "tts_mode"], "mode")? {
        return Ok(normalize_mode(&mode)?.to_owned());
    }
    if let Some(caps) = &receipt.probed_capabilities {
        if let Some(opts) = &caps.options
            && let Some(mode) = opts
                .get("mode")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        {
            return Ok(normalize_mode(mode)?.to_owned());
        }
        for feature in &caps.features {
            let token = normalize_token(feature);
            if token.contains("stream") || token == "sse" {
                return Ok("streaming".into());
            }
        }
    }
    Ok(default_mode_for_family(family).to_owned())
}

fn receipt_hint(receipt: &InstalledPackageReceipt) -> String {
    let mut hint = format!(
        "{} {} {} {}",
        receipt.package.id,
        receipt.package.package_key,
        receipt.name,
        receipt.root_path
    );
    for entry in receipt.layout.values() {
        match entry {
            kiki_dive_contract::voice_hub::LayoutEntry::Single(rel) => {
                hint.push(' ');
                hint.push_str(rel);
            }
            kiki_dive_contract::voice_hub::LayoutEntry::Multiple(list) => {
                for rel in list {
                    hint.push(' ');
                    hint.push_str(rel);
                }
            }
        }
    }
    hint.to_ascii_lowercase()
}

fn has_voice_ref_input(options: &BTreeMap<String, Value>) -> bool {
    if opt_value(options, &["voice_ref", "voiceRef"]).is_some() {
        return true;
    }
    [
        "voice_ref_path",
        "voiceRefPath",
        "reference_audio_path",
        "referenceAudioPath",
        "reference_wav_path",
        "referenceWavPath",
        "reference_wav",
        "referenceWav",
        "reference_audio",
        "referenceAudio",
    ]
    .iter()
    .any(|key| {
        options
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    })
}

/// Detect the `qwen3_tts` variant (Base clone / CustomVoice / VoiceDesign) or `Generic`.
pub fn detect_audiocpp_variant(
    family: &str,
    options: &BTreeMap<String, Value>,
    hint: &str,
) -> Result<AudiocppVariant, ModelError> {
    if normalize_family(family) != "qwen3_tts" {
        return Ok(AudiocppVariant::Generic);
    }
    if let Some(raw) = opt_text(
        options,
        &["variant", "qwen3Variant", "qwen3_variant", "ttsVariant", "tts_variant"],
        "variant",
    )? {
        return match normalize_token(&raw).as_str() {
            "base" | "clone" | "voiceclone" => Ok(AudiocppVariant::Qwen3Base),
            "customvoice" | "custom" => Ok(AudiocppVariant::Qwen3CustomVoice),
            "voicedesign" | "design" => Ok(AudiocppVariant::Qwen3VoiceDesign),
            other => Err(ModelError::Config(format!(
                "unknown qwen3_tts variant '{other}' (expected base, customvoice, or voicedesign)"
            ))),
        };
    }
    let lower = hint.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect();
    if compact.contains("voicedesign") || lower.contains("voice_design") || lower.contains("voice-design") {
        return Ok(AudiocppVariant::Qwen3VoiceDesign);
    }
    if compact.contains("customvoice") || lower.contains("custom_voice") || lower.contains("custom-voice") {
        return Ok(AudiocppVariant::Qwen3CustomVoice);
    }
    if compact.contains("base") || compact.contains("clone") {
        return Ok(AudiocppVariant::Qwen3Base);
    }
    if has_voice_ref_input(options) {
        return Ok(AudiocppVariant::Qwen3Base);
    }
    if opt_value(options, &["instruct", "instruction", "instructions"]).is_some() {
        return Ok(AudiocppVariant::Qwen3VoiceDesign);
    }
    if opt_value(options, &["voice", "speaker", "voice_id", "voiceId"]).is_some() {
        return Ok(AudiocppVariant::Qwen3CustomVoice);
    }
    Ok(AudiocppVariant::Qwen3Base)
}

/// Resolve the local model path (GGUF file or model directory) from a package receipt.
pub fn resolve_audiocpp_model_path(
    receipt: &InstalledPackageReceipt,
) -> Result<PathBuf, ModelError> {
    for role in ["model", "weights", "gguf", "main", "file", "files"] {
        if let Some(path) = resolve_layout_file(receipt, role) {
            if path.exists() {
                return Ok(path);
            }
            return Err(ModelError::Config(format!(
                "audio.cpp model path missing at {}",
                path.display()
            )));
        }
    }
    let root = Path::new(&receipt.root_path);
    match find_top_level_gguf(root) {
        TopLevelGguf::One(path) => return Ok(path),
        TopLevelGguf::Many => {
            return Err(ModelError::Config(
                "audio.cpp package contains multiple .gguf files without a layout role; map the model file explicitly"
                    .into(),
            ));
        }
        TopLevelGguf::None => {}
    }
    if let Some(path) = scan_dir_for_gguf(root, 2) {
        return Ok(path);
    }
    if root.join("config.json").is_file() || root.join("model.safetensors").is_file() {
        return Ok(root.to_path_buf());
    }
    Err(ModelError::Config(
        "audio.cpp package receipt does not map a model file or model directory".into(),
    ))
}

enum TopLevelGguf {
    One(PathBuf),
    Many,
    None,
}

fn find_top_level_gguf(dir: &Path) -> TopLevelGguf {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return TopLevelGguf::None;
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
        {
            found.push(path);
        }
    }
    match found.len() {
        0 => TopLevelGguf::None,
        1 => TopLevelGguf::One(found.remove(0)),
        _ => TopLevelGguf::Many,
    }
}

fn scan_dir_for_gguf(dir: &Path, depth: u8) -> Option<PathBuf> {
    if depth == 0 || !dir.is_dir() {
        return None;
    }
    let ok = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    let mut ggufs = Vec::new();
    for entry in ok.flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
        {
            ggufs.push(path);
        } else if path.is_dir() {
            subdirs.push(path);
        }
    }
    if ggufs.len() == 1 {
        return ggufs.into_iter().next();
    }
    if ggufs.len() > 1 {
        return None;
    }
    for subdir in subdirs {
        if let Some(found) = scan_dir_for_gguf(&subdir, depth - 1) {
            return Some(found);
        }
    }
    None
}

fn find_numeric_key(value: &Value, keys: &[&str], depth: u32) -> Option<u32> {
    if depth > 8 {
        return None;
    }
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                if keys.iter().any(|wanted| key.eq_ignore_ascii_case(wanted))
                    && let Some(number) = value_as_u64(entry)
                    && number > 0
                    && number <= 384_000
                {
                    return Some(number as u32);
                }
            }
            for entry in map.values() {
                if let Some(found) = find_numeric_key(entry, keys, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for item in items {
                if let Some(found) = find_numeric_key(item, keys, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Resolve the streaming PCM source format. Never guesses 24 kHz for unknown families: when
/// the rate is not declared by options, probed model entry, or known family defaults, a
/// streaming request fails with [`ModelError::Config`].
pub fn resolve_audiocpp_source_format(
    family: &str,
    mode: &str,
    options: &BTreeMap<String, Value>,
    model_entry: Option<&Value>,
) -> Result<AudiocppSourceFormat, ModelError> {
    let family = normalize_family(family);
    let streaming = normalize_mode(mode)? == "streaming";

    let mut source_hz: Option<u32> = None;
    for key in [
        "sampleRateHz",
        "sample_rate_hz",
        "sourceSampleRateHz",
        "source_sample_rate_hz",
        "outputSampleRateHz",
        "output_sample_rate_hz",
        "outputSampleRate",
        "output_sample_rate",
    ] {
        if let Some(value) = options.get(key) {
            if value.is_null() {
                continue;
            }
            let parsed = value_as_u64(value).ok_or_else(|| {
                ModelError::Config(format!(
                    "audio.cpp option '{key}' must be a positive integer sample rate"
                ))
            })?;
            if parsed == 0 || parsed > 384_000 {
                return Err(ModelError::Config(format!(
                    "audio.cpp option '{key}' must be between 1 and 384000 Hz, got {parsed}"
                )));
            }
            source_hz = Some(parsed as u32);
            break;
        }
    }
    if source_hz.is_none() {
        source_hz = model_entry.and_then(|entry| {
            find_numeric_key(
                entry,
                &[
                    "output_sample_rate",
                    "outputSampleRate",
                    "audio_sample_rate",
                    "audioSampleRate",
                    "sample_rate",
                    "sampleRate",
                ],
                0,
            )
        });
    }
    if source_hz.is_none() {
        source_hz = match family.as_str() {
            "qwen3_tts" => Some(24_000),
            "voxcpm2" => Some(48_000),
            _ => None,
        };
    }
    let resolved_hz = match source_hz {
        Some(hz) => hz,
        None if streaming => {
            return Err(ModelError::Config(format!(
                "audio.cpp streaming sample rate is unknown for family '{family}'; set options.sampleRateHz (for example 24000 or 48000)"
            )));
        }
        None => 0,
    };

    let mut channels: u16 = 1;
    for key in ["channels", "outputChannels", "output_channels"] {
        if let Some(value) = options.get(key) {
            if value.is_null() {
                continue;
            }
            let parsed = value_as_u64(value).ok_or_else(|| {
                ModelError::Config(format!(
                    "audio.cpp option '{key}' must be a positive integer channel count"
                ))
            })?;
            if parsed == 0 || parsed > 16 {
                return Err(ModelError::Config(format!(
                    "audio.cpp option '{key}' must be between 1 and 16, got {parsed}"
                )));
            }
            channels = parsed as u16;
            break;
        }
    }

    let mut sample_format = PcmSampleFormat::S16le;
    for key in ["sampleFormat", "sample_format", "pcmFormat", "pcm_format"] {
        if let Some(value) = options.get(key) {
            if value.is_null() {
                continue;
            }
            let Some(text) = value.as_str() else {
                return Err(ModelError::Config(format!(
                    "audio.cpp option '{key}' must be a string"
                )));
            };
            sample_format = match normalize_token(text).as_str() {
                "s16le" | "pcms16le" | "pcm16le" | "pcm16" | "s16" | "i16" | "int16" => {
                    PcmSampleFormat::S16le
                }
                "f32le" | "float32le" | "float32" | "f32" => PcmSampleFormat::F32le,
                other => {
                    return Err(ModelError::Config(format!(
                        "unsupported audio.cpp sample format '{other}' (expected s16le or f32le)"
                    )));
                }
            };
            break;
        }
    }

    Ok(AudiocppSourceFormat {
        source_hz: resolved_hz,
        channels,
        sample_format,
    })
}

fn estimate_base64_len(data: &str) -> u64 {
    let payload = data.rsplit(',').next().unwrap_or(data);
    let trimmed = payload.trim_end_matches('=');
    (trimmed.len() as u64).saturating_mul(3) / 4
}

fn resolve_voice_ref_path(path: &Path) -> Result<Value, ModelError> {
    let metadata = std::fs::metadata(path).map_err(|err| {
        ModelError::Config(format!(
            "audio.cpp reference audio file unavailable at {}: {err}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(ModelError::Config(format!(
            "audio.cpp reference audio path is not a file: {}",
            path.display()
        )));
    }
    if metadata.len() == 0 {
        return Err(ModelError::Config(format!(
            "audio.cpp reference audio file is empty: {}",
            path.display()
        )));
    }
    if metadata.len() > VOICE_REF_INLINE_LIMIT_BYTES {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        return Ok(Value::String(absolute.to_string_lossy().into_owned()));
    }
    let bytes = std::fs::read(path).map_err(|err| {
        ModelError::Config(format!(
            "failed to read audio.cpp reference audio {}: {err}",
            path.display()
        ))
    })?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(json!({ "type": "base64", "data": encoded }))
}

fn build_voice_ref(options: &BTreeMap<String, Value>) -> Result<Option<Value>, ModelError> {
    if let Some(value) = opt_value(options, &["voice_ref", "voiceRef"]) {
        return match value {
            Value::String(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Ok(None);
                }
                if trimmed.starts_with("data:") {
                    return Ok(Some(json!({ "type": "base64", "data": trimmed })));
                }
                resolve_voice_ref_path(Path::new(trimmed)).map(Some)
            }
            Value::Object(map) => {
                let kind = map
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("path")
                    .trim()
                    .to_ascii_lowercase();
                match kind.as_str() {
                    "path" => {
                        let path = map
                            .get("path")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .ok_or_else(|| {
                                ModelError::Config(
                                    "audio.cpp voice_ref object with type 'path' requires a non-empty 'path'"
                                        .into(),
                                )
                            })?;
                        resolve_voice_ref_path(Path::new(path)).map(Some)
                    }
                    "base64" => {
                        let data = map
                            .get("data")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .ok_or_else(|| {
                                ModelError::Config(
                                    "audio.cpp voice_ref object with type 'base64' requires non-empty 'data'"
                                        .into(),
                                )
                            })?;
                        if estimate_base64_len(data) > VOICE_REF_INLINE_LIMIT_BYTES {
                            return Err(ModelError::Config(
                                "audio.cpp voice_ref base64 payload exceeds the 5 MiB inline limit; pass a local file path instead"
                                    .into(),
                            ));
                        }
                        Ok(Some(json!({ "type": "base64", "data": data })))
                    }
                    other => Err(ModelError::Config(format!(
                        "unsupported audio.cpp voice_ref type '{other}'"
                    ))),
                }
            }
            _ => Err(ModelError::Config(
                "audio.cpp voice_ref must be a path string or a typed object".into(),
            )),
        };
    }
    for key in [
        "voice_ref_path",
        "voiceRefPath",
        "reference_audio_path",
        "referenceAudioPath",
        "reference_wav_path",
        "referenceWavPath",
        "reference_wav",
        "referenceWav",
        "reference_audio",
        "referenceAudio",
    ] {
        if let Some(path) = options
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return resolve_voice_ref_path(Path::new(path)).map(Some);
        }
    }
    Ok(None)
}

fn profile_speaker(profile_voice: Option<&str>) -> Option<String> {
    let voice = profile_voice?.trim();
    if voice.is_empty()
        || voice.eq_ignore_ascii_case("alloy")
        || voice.eq_ignore_ascii_case("default")
    {
        return None;
    }
    Some(voice.to_owned())
}

fn speed_shortcut(options: &BTreeMap<String, Value>) -> Result<Option<(&'static str, f64)>, ModelError> {
    for (keys, canonical) in [
        (&["speed"][..], "speed"),
        (&["speaking_rate", "speakingRate"][..], "speaking_rate"),
    ] {
        for key in keys {
            if let Some(value) = options.get(*key) {
                if value.is_null() {
                    continue;
                }
                let Some(parsed) = value_as_f64(value) else {
                    return Err(ModelError::Config(format!(
                        "audio.cpp option '{key}' must be a positive number"
                    )));
                };
                if !parsed.is_finite() || parsed <= 0.0 {
                    return Err(ModelError::Config(format!(
                        "audio.cpp option '{key}' must be a positive number"
                    )));
                }
                return Ok(Some((canonical, parsed)));
            }
        }
    }
    Ok(None)
}

/// Build the full `/v1/audio/speech` request for one model/family/mode.
#[allow(clippy::too_many_arguments)]
pub fn plan_audiocpp_request(
    family: &str,
    model_id: &str,
    mode: &str,
    variant: AudiocppVariant,
    text: &str,
    options: &BTreeMap<String, Value>,
    profile_voice: Option<&str>,
    model_entry: Option<&Value>,
) -> Result<AudiocppRequestPlan, ModelError> {
    if text.trim().is_empty() {
        return Err(ModelError::Config(
            "audio.cpp TTS received empty text".into(),
        ));
    }
    let family = normalize_family(family);
    let mode = normalize_mode(mode)?;
    let streaming_sse = mode == "streaming";
    let source = resolve_audiocpp_source_format(&family, mode, options, model_entry)?;

    let x_vector_only = opt_bool_strict(
        options,
        &["x_vector_only_mode", "xvectoronly_mode", "xVectorOnlyMode"],
        "x_vector_only_mode",
    )?
    .unwrap_or(false);
    let default_preset_configured = opt_value(
        options,
        &["default_voice_preset", "defaultVoicePreset"],
    )
    .is_some();
    let mut request_options = Map::new();
    if let Some(Value::Object(nested)) = opt_value(options, &["requestOptions", "request_options", "options"]) {
        for (key, value) in nested {
            request_options.insert(key.clone(), value.clone());
        }
    }

    let mut body = Map::new();
    body.insert("model".into(), Value::String(model_id.to_owned()));
    body.insert("input".into(), Value::String(text.to_owned()));

    let instruct_explicit = opt_text(options, &["instruct"], "instruct")?;
    let instruction_explicit = opt_text(options, &["instructions", "instruction"], "instructions")?;
    if instruct_explicit.is_some() && instruction_explicit.is_some() {
        return Err(ModelError::Config(
            "audio.cpp speech request cannot set both options.instruct and options.instructions"
                .into(),
        ));
    }
    let instruction_text = instruct_explicit.clone().or(instruction_explicit.clone());

    match variant {
        AudiocppVariant::Qwen3Base => {
            let voice_ref = build_voice_ref(options)?;
            if voice_ref.is_none() && !default_preset_configured {
                return Err(ModelError::Config(
                    "qwen3_tts Base voice cloning requires a reference audio file: set options.voice_ref or options.reference_audio_path"
                        .into(),
                ));
            }
            if let Some(voice_ref) = voice_ref {
                body.insert("voice_ref".into(), voice_ref);
            }
            let reference_text =
                opt_text(options, &["reference_text", "referenceText"], "reference_text")?;
            if !x_vector_only {
                if reference_text.is_none() && !default_preset_configured {
                    return Err(ModelError::Config(
                        "qwen3_tts Base requires options.reference_text unless options.x_vector_only_mode=true"
                            .into(),
                    ));
                }
                if let Some(reference_text) = reference_text {
                    body.insert("reference_text".into(), Value::String(reference_text));
                }
            }
            if let Some(instruct) = instruction_text {
                body.insert("instruct".into(), Value::String(instruct));
            }
        }
        AudiocppVariant::Qwen3CustomVoice => {
            let speaker = opt_text(
                options,
                &["voice", "speaker", "voice_id", "voiceId"],
                "voice",
            )?
            .or_else(|| profile_speaker(profile_voice));
            if speaker.is_none() && !default_preset_configured {
                return Err(ModelError::Config(
                    "qwen3_tts CustomVoice requires a speaker voice: set options.voice or configure default_voice_preset"
                        .into(),
                ));
            }
            if let Some(speaker) = speaker {
                body.insert("voice".into(), Value::String(speaker));
            }
            if let Some(instruct) = instruction_text {
                body.insert("instruct".into(), Value::String(instruct));
            }
        }
        AudiocppVariant::Qwen3VoiceDesign => {
            if let Some(instruct) = instruction_text {
                body.insert("instruct".into(), Value::String(instruct));
            }
        }
        AudiocppVariant::Generic => {
            let speaker = opt_text(options, &["voice", "speaker"], "voice")?
                .or_else(|| profile_speaker(profile_voice));
            if let Some(speaker) = speaker {
                body.insert("voice".into(), Value::String(speaker));
            }
            if let Some(voice_ref) = build_voice_ref(options)? {
                body.insert("voice_ref".into(), voice_ref);
            }
            if !x_vector_only
                && let Some(reference_text) =
                    opt_text(options, &["reference_text", "referenceText"], "reference_text")?
            {
                body.insert("reference_text".into(), Value::String(reference_text));
            }
            if let Some(instruct) = instruct_explicit {
                body.insert("instruct".into(), Value::String(instruct));
            } else if let Some(instructions) = instruction_explicit {
                body.insert("instructions".into(), Value::String(instructions));
            }
        }
    }
    if x_vector_only {
        request_options.insert("x_vector_only_mode".into(), Value::Bool(true));
    }

    // Family-required request options.
    if streaming_sse && family.starts_with("voxcpm") {
        if let Some(existing) = request_options.get("retry_badcase")
            && value_as_bool(existing) == Some(true)
        {
            return Err(ModelError::Config(format!(
                "audio.cpp {family} streaming requires options.retry_badcase=false"
            )));
        }
        request_options.insert("retry_badcase".into(), Value::Bool(false));
    }
    if !request_options.is_empty() {
        body.insert("options".into(), Value::Object(request_options));
    }

    // Common top-level shortcuts (passed through when present).
    if let Some(language) = opt_text(options, &["language", "lang_code", "langCode"], "language")? {
        body.insert("language".into(), Value::String(language));
    }
    if let Some((key, value)) = speed_shortcut(options)? {
        body.insert(key.into(), json!(value));
    }
    if let Some(seed) = opt_value(options, &["seed"]) {
        match seed {
            Value::Number(_) | Value::String(_) => {
                body.insert("seed".into(), seed.clone());
            }
            _ => {
                return Err(ModelError::Config(
                    "audio.cpp option 'seed' must be a number or decimal string".into(),
                ));
            }
        }
    }
    for (keys, canonical) in [
        (&["temperature"][..], "temperature"),
        (&["top_k", "topK"][..], "top_k"),
        (&["top_p", "topP"][..], "top_p"),
        (&["max_tokens", "maxTokens"][..], "max_tokens"),
        (&["max_steps", "maxSteps"][..], "max_steps"),
        (&["repetition_penalty", "repetitionPenalty"][..], "repetition_penalty"),
        (&["guidance_scale", "guidanceScale"][..], "guidance_scale"),
        (&["num_inference_steps", "numInferenceSteps"][..], "num_inference_steps"),
    ] {
        if let Some(value) = opt_value(options, keys) {
            body.insert(canonical.into(), value.clone());
        }
    }

    if streaming_sse {
        body.insert("response_format".into(), Value::String("pcm".into()));
        body.insert("stream_format".into(), Value::String("sse".into()));
    } else {
        body.insert("response_format".into(), Value::String("wav".into()));
    }

    Ok(AudiocppRequestPlan {
        body: Value::Object(body),
        streaming_sse,
        source_hz: source.source_hz,
        channels: source.channels,
        sample_format: source.sample_format,
    })
}

// ───────────────────────── HTTP + SSE/WAV transport ─────────────────────────

struct HttpLimits {
    max_response_bytes: usize,
    max_samples: Option<usize>,
    max_audio_ms: u64,
}

/// Stream synthesized speech from `POST {base_url}/v1/audio/speech` as 24 kHz mono `i16` PCM.
///
/// When `streaming_sse` is true the request carries `Accept: text/event-stream` and frames
/// are consumed incrementally via [`SseRecordReader`]; each non-empty normalized chunk is
/// yielded before later frames arrive. Otherwise the response is decoded as a WAV payload.
pub fn synthesize_audiocpp_http_stream(
    base_url: String,
    req_body: Value,
    streaming_sse: bool,
    source_hz: u32,
    channels: u16,
    sample_format: PcmSampleFormat,
    ctx: Ctx,
) -> Output<Pcm> {
    synthesize_with_limits(
        base_url,
        req_body,
        streaming_sse,
        source_hz,
        channels,
        sample_format,
        ctx,
        HttpLimits {
            max_response_bytes: 0,
            max_samples: None,
            max_audio_ms: 0,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn synthesize_with_limits(
    base_url: String,
    req_body: Value,
    streaming_sse: bool,
    source_hz: u32,
    channels: u16,
    sample_format: PcmSampleFormat,
    ctx: Ctx,
    limits: HttpLimits,
) -> Output<Pcm> {
    let run_ctx = ctx.clone();
    output(ctx, move |events| async move {
        run_http_synthesis(
            base_url,
            req_body,
            streaming_sse,
            source_hz,
            channels,
            sample_format,
            limits,
            run_ctx,
            events,
        )
        .await
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_http_synthesis(
    base_url: String,
    req_body: Value,
    streaming_sse: bool,
    source_hz: u32,
    channels: u16,
    sample_format: PcmSampleFormat,
    limits: HttpLimits,
    ctx: Ctx,
    events: Events<Pcm>,
) -> Result<(), ModelError> {
    if ctx.cancellation_token.is_cancelled() {
        return Err(ModelError::Cancelled);
    }
    let url = format!("{}/v1/audio/speech", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|err| ModelError::Transport(format!("failed to build audio.cpp HTTP client: {err}")))?;
    let mut request = client
        .post(&url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&req_body).map_err(|err| {
            ModelError::Config(format!("failed to serialize audio.cpp speech request: {err}"))
        })?);
    if streaming_sse {
        request = request.header(reqwest::header::ACCEPT, "text/event-stream");
    }
    let response = tokio::select! {
        biased;
        _ = ctx.cancellation_token.cancelled() => return Err(ModelError::Cancelled),
        _ = tokio::time::sleep_until(ctx.deadline) => return Err(ModelError::DeadlineExceeded),
        result = request.send() => result.map_err(|err| ModelError::Transport(format!("audio.cpp speech request failed: {err}")))?,
    };
    let status = response.status();
    if !status.is_success() {
        let body = tokio::time::timeout(Duration::from_secs(5), response.text())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        return Err(ModelError::Transport(format!(
            "audio.cpp speech endpoint returned HTTP {}: {}",
            status.as_u16(),
            error_detail_from_body(&body)
        )));
    }
    if streaming_sse {
        run_sse_stream(response, source_hz, channels, sample_format, &limits, &ctx, &events).await
    } else {
        run_offline_wav(response, &limits, &ctx, &events).await
    }
}

fn decode_base64_pcm(encoded: &str) -> Result<Vec<u8>, ModelError> {
    let trimmed = encoded.trim();
    if trimmed.is_empty() {
        return Err(ModelError::Protocol(
            "audio.cpp SSE speech.audio.delta carried empty base64 audio".into(),
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
        .map_err(|err| {
            ModelError::Protocol(format!(
                "audio.cpp SSE speech.audio.delta carried invalid base64: {err}"
            ))
        })?;
    if bytes.is_empty() {
        return Err(ModelError::Protocol(
            "audio.cpp SSE speech.audio.delta decoded to zero bytes".into(),
        ));
    }
    Ok(bytes)
}

fn validate_delta_format(
    value: &Value,
    source_hz: u32,
    channels: u16,
    sample_format: PcmSampleFormat,
) -> Result<(), ModelError> {
    if let Some(rate) = value.get("sample_rate").or_else(|| value.get("sampleRate"))
        && let Some(rate) = value_as_u64(rate)
        && rate != u64::from(source_hz)
    {
        return Err(ModelError::Protocol(format!(
            "audio.cpp SSE delta sample_rate {rate} does not match configured source rate {source_hz}"
        )));
    }
    if let Some(found_channels) = value.get("channels").and_then(value_as_u64)
        && found_channels != u64::from(channels)
    {
        return Err(ModelError::Protocol(format!(
            "audio.cpp SSE delta channels {found_channels} does not match configured {channels}"
        )));
    }
    if let Some(found_format) = value
        .get("sample_format")
        .or_else(|| value.get("sampleFormat"))
        .and_then(Value::as_str)
    {
        let declared = match sample_format {
            PcmSampleFormat::S16le => "s16le",
            PcmSampleFormat::F32le => "f32le",
        };
        if normalize_token(found_format) != normalize_token(declared) {
            return Err(ModelError::Protocol(format!(
                "audio.cpp SSE delta sample_format '{found_format}' does not match configured '{declared}'"
            )));
        }
    }
    Ok(())
}

async fn run_sse_stream(
    response: reqwest::Response,
    source_hz: u32,
    channels: u16,
    sample_format: PcmSampleFormat,
    limits: &HttpLimits,
    ctx: &Ctx,
    events: &Events<Pcm>,
) -> Result<(), ModelError> {
    let mut reader = SseRecordReader::from_response(response, "[DONE]");
    let mut normalizer = StreamingPcmNormalizer::new(source_hz, channels, sample_format)?;
    let mut saw_audio_done = false;
    let mut emitted_any = false;
    let mut total_output_samples: usize = 0;
    let mut total_decoded_bytes: usize = 0;

    loop {
        let next = tokio::select! {
            biased;
            _ = ctx.cancellation_token.cancelled() => return Err(ModelError::Cancelled),
            _ = tokio::time::sleep_until(ctx.deadline) => return Err(ModelError::DeadlineExceeded),
            frame = reader.next_frame() => frame?,
        };
        let Some(frame) = next else {
            return Err(ModelError::Protocol(
                "audio.cpp SSE stream ended before [DONE]".into(),
            ));
        };
        match frame {
            SseFrame::Done => break,
            SseFrame::Data { event, data } => {
                if event
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case("error"))
                {
                    return Err(ModelError::Protocol(format!(
                        "audio.cpp SSE error: {}",
                        error_detail_from_body(&data)
                    )));
                }
                let value: Value = serde_json::from_str(data.trim()).map_err(|err| {
                    ModelError::Protocol(format!("audio.cpp SSE frame is not valid JSON: {err}"))
                })?;
                let kind = value.get("type").and_then(Value::as_str).ok_or_else(|| {
                    ModelError::Protocol(
                        "audio.cpp SSE frame is missing a string 'type' field".into(),
                    )
                })?;
                match kind {
                    "speech.audio.delta" => {
                        if saw_audio_done {
                            return Err(ModelError::Protocol(
                                "audio.cpp SSE emitted speech.audio.delta after speech.audio.done"
                                    .into(),
                            ));
                        }
                        validate_delta_format(&value, source_hz, channels, sample_format)?;
                        let encoded = value.get("audio").and_then(Value::as_str).ok_or_else(|| {
                            ModelError::Protocol(
                                "audio.cpp SSE speech.audio.delta is missing string 'audio'".into(),
                            )
                        })?;
                        let bytes = decode_base64_pcm(encoded)?;
                        total_decoded_bytes = total_decoded_bytes.saturating_add(bytes.len());
                        if limits.max_response_bytes > 0
                            && total_decoded_bytes > limits.max_response_bytes
                        {
                            return Err(ModelError::Protocol(format!(
                                "TTS response exceeded max_response_bytes ({})",
                                limits.max_response_bytes
                            )));
                        }
                        let pcm = normalizer.push_bytes(&bytes);
                        if !pcm.is_empty() {
                            total_output_samples = total_output_samples.saturating_add(pcm.len());
                            if let Some(max_samples) = limits.max_samples
                                && total_output_samples > max_samples
                            {
                                return Err(ModelError::Protocol(format!(
                                    "TTS audio exceeded max_audio_ms ({} ms)",
                                    limits.max_audio_ms
                                )));
                            }
                            emitted_any = true;
                            events.emit(pcm).await?;
                        }
                    }
                    "speech.audio.done" => {
                        if saw_audio_done {
                            return Err(ModelError::Protocol(
                                "audio.cpp SSE emitted duplicate speech.audio.done".into(),
                            ));
                        }
                        saw_audio_done = true;
                    }
                    "speech.text.delta" | "speech.text.done" => {}
                    "error" => {
                        return Err(ModelError::Protocol(format!(
                            "audio.cpp SSE error: {}",
                            error_detail_from_value(&value)
                        )));
                    }
                    other => {
                        return Err(ModelError::Protocol(format!(
                            "unexpected audio.cpp SSE event type '{other}'"
                        )));
                    }
                }
            }
        }
    }

    if !saw_audio_done {
        return Err(ModelError::Protocol(
            "audio.cpp SSE stream reached [DONE] without speech.audio.done".into(),
        ));
    }
    normalizer.finish()?;
    if !emitted_any || normalizer.total_output_samples() == 0 {
        return Err(ModelError::Protocol(
            "audio.cpp SSE stream produced no audio".into(),
        ));
    }
    Ok(())
}

async fn run_offline_wav(
    mut response: reqwest::Response,
    limits: &HttpLimits,
    ctx: &Ctx,
    events: &Events<Pcm>,
) -> Result<(), ModelError> {
    let mut body: Vec<u8> = Vec::new();
    loop {
        let next = tokio::select! {
            biased;
            _ = ctx.cancellation_token.cancelled() => return Err(ModelError::Cancelled),
            _ = tokio::time::sleep_until(ctx.deadline) => return Err(ModelError::DeadlineExceeded),
            chunk = response.chunk() => chunk,
        };
        let Some(chunk) = next.map_err(|err| {
            ModelError::Transport(format!("audio.cpp WAV response stream failed: {err}"))
        })? else {
            break;
        };
        if limits.max_response_bytes > 0
            && body.len().saturating_add(chunk.len()) > limits.max_response_bytes
        {
            return Err(ModelError::Protocol(format!(
                "TTS WAV response exceeded max_response_bytes ({})",
                limits.max_response_bytes
            )));
        }
        body.extend_from_slice(&chunk);
    }
    if body.is_empty() {
        return Err(ModelError::Protocol(
            "audio.cpp returned an empty WAV body".into(),
        ));
    }
    let (pcm, source_hz) = decode_wav_any_to_24k(&body)?;
    if pcm.is_empty() {
        return Err(ModelError::Protocol(
            "audio.cpp WAV decoded to zero audio samples".into(),
        ));
    }
    if let Some(max_samples) = limits.max_samples
        && pcm.len() > max_samples
    {
        return Err(ModelError::Protocol(format!(
            "TTS WAV audio exceeded max_audio_ms ({} ms)",
            limits.max_audio_ms
        )));
    }
    tracing::debug!(
        "audio.cpp WAV decoded from {source_hz} Hz to {} samples at 24 kHz",
        pcm.len()
    );
    events.emit(pcm).await?;
    Ok(())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn error_detail_from_value(value: &Value) -> String {
    if let Some(error) = value.get("error") {
        if let Some(text) = error.as_str() {
            return text.to_owned();
        }
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            return message.to_owned();
        }
        return truncate_chars(&error.to_string(), MAX_ERROR_SNIPPET_CHARS);
    }
    for key in ["message", "detail"] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            return text.to_owned();
        }
    }
    truncate_chars(&value.to_string(), MAX_ERROR_SNIPPET_CHARS)
}

fn error_detail_from_body(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        return error_detail_from_value(&value);
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "empty error body".into();
    }
    truncate_chars(trimmed, MAX_ERROR_SNIPPET_CHARS)
}

// ───────────────────────── Public adapter entry ─────────────────────────

fn merged_options(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut merged = BTreeMap::new();
    if let Some(caps) = &receipt.probed_capabilities
        && let Some(defaults) = &caps.options
    {
        for (key, value) in defaults {
            merged.insert(key.clone(), value.clone());
        }
    }
    for (key, value) in options {
        merged.insert(key.clone(), value.clone());
    }
    merged
}

fn parse_launch_spec(
    config_dir: &Path,
    receipt: &InstalledPackageReceipt,
    runtime_pkg: Option<PackageRef>,
    options: &BTreeMap<String, Value>,
    family: &str,
    mode: &str,
    model_path: PathBuf,
) -> Result<AudioCppLaunchSpec, ModelError> {
    let mut spec = AudioCppLaunchSpec::default();
    let runtime_package = runtime_pkg.or_else(|| receipt.runtime_ref.clone());
    spec.runtime_package = runtime_package.clone();
    spec.model_id = opt_text(options, &["modelId", "model_id", "serverModelId"], "modelId")?
        .unwrap_or_default();
    spec.family = family.to_owned();
    spec.mode = mode.to_owned();
    spec.model_path = model_path;
    spec.backend = match opt_text(options, &["backend"], "backend")? {
        Some(explicit) => explicit,
        None => runtime_package
            .as_ref()
            .and_then(|pkg| infer_runtime_backend(config_dir, pkg))
            .unwrap_or_else(|| "cpu".to_owned()),
    };
    if let Some(device) = options.get("device").filter(|value| !value.is_null()) {
        let parsed = match device {
            Value::String(text) => text.trim().parse::<i64>().ok(),
            _ => {
                if let Some(number) = device.as_i64() {
                    Some(number)
                } else {
                    value_as_u64(device).and_then(|n| i64::try_from(n).ok())
                }
            }
        };
        let Some(parsed) = parsed else {
            return Err(ModelError::Config(
                "audio.cpp option 'device' must be a non-negative integer".into(),
            ));
        };
        if parsed < 0 {
            return Err(ModelError::Config(
                "audio.cpp option 'device' must be >= 0".into(),
            ));
        }
        spec.device = parsed;
    }
    if let Some(value) = opt_value(options, &["deviceIndex", "device_index"]) {
        let parsed = value_as_u64(value).ok_or_else(|| {
            ModelError::Config("audio.cpp option 'deviceIndex' must be a non-negative integer".into())
        })?;
        spec.device = i64::try_from(parsed).map_err(|_| {
            ModelError::Config("audio.cpp option 'deviceIndex' is too large".into())
        })?;
    }
    if let Some(value) = opt_value(options, &["threads"]) {
        let parsed = value_as_u64(value)
            .ok_or_else(|| ModelError::Config("audio.cpp option 'threads' must be a positive integer".into()))?;
        if parsed == 0 || parsed > u64::from(u32::MAX) {
            return Err(ModelError::Config(
                "audio.cpp option 'threads' must be > 0".into(),
            ));
        }
        spec.threads = Some(parsed as u32);
    }
    if let Some(value) = opt_value(options, &["maxLoadedModels", "max_loaded_models"]) {
        let parsed = value_as_u64(value).ok_or_else(|| {
            ModelError::Config(
                "audio.cpp option 'maxLoadedModels' must be a non-negative integer".into(),
            )
        })?;
        spec.max_loaded_models = u32::try_from(parsed).map_err(|_| {
            ModelError::Config("audio.cpp option 'maxLoadedModels' is too large".into())
        })?;
    }
    if let Some(flag) = opt_bool_strict(
        options,
        &["lazyLoad", "lazy_load"],
        "lazyLoad",
    )? {
        spec.lazy_load = flag;
    }
    if let Some(value) = opt_value(options, &["voicePresets", "voice_presets"]) {
        spec.voice_presets = Some(value.clone());
    }
    if let Some(value) = opt_value(options, &["defaultVoicePreset", "default_voice_preset"]) {
        spec.default_voice_preset = Some(value.clone());
    }
    if let Some(value) = opt_value(options, &["loadOptions", "load_options"]) {
        spec.load_options = Some(value.clone());
    }
    if let Some(value) = opt_value(options, &["sessionOptions", "session_options"]) {
        spec.session_options = Some(value.clone());
    }
    if let Some(value) = opt_value(
        options,
        &["defaultRequestOptions", "default_request_options"],
    ) {
        spec.default_request_options = Some(value.clone());
    }
    if let Some(value) = opt_value(options, &["startupTimeoutMs", "startup_timeout_ms"]) {
        let parsed = value_as_u64(value).ok_or_else(|| {
            ModelError::Config(
                "audio.cpp option 'startupTimeoutMs' must be a non-negative integer".into(),
            )
        })?;
        // `0` explicitly disables the overall startup wall-clock deadline.
        spec.startup_timeout_ms = Some(parsed);
    }
    Ok(spec)
}

pub(crate) type AudioCppBackendReport = Arc<std::sync::Mutex<(Option<String>, Option<String>)>>;

/// Real trial-load for `audio_cpp` packages when assistant power is On (`B0-3`):
/// starts an isolated short-lived `AudioCppServerManager` with `lazy_load = false` so the real
/// server loads and verifies the model file before switching the active slot, then immediately
/// shuts down the trial server without disrupting any currently running server.
pub(crate) fn trial_load_package(
    config_dir: &Path,
    receipt: &InstalledPackageReceipt,
    runtime_pkg: Option<PackageRef>,
    options: &BTreeMap<String, Value>,
    model_leases: Vec<super::receipts::PackageLeaseLock>,
    runtime_leases: Vec<super::receipts::PackageLeaseLock>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), kiki_dive_contract::voice_hub::VoiceError> {
    if cancel.is_cancelled() {
        return Err(kiki_dive_contract::voice_hub::VoiceError::new(
            "cancelled",
            "select",
            "audio.cpp trial load was cancelled",
            true,
        ));
    }
    let effective = merged_options(receipt, options);
    let family = detect_audiocpp_family(receipt, &effective).map_err(|err| {
        kiki_dive_contract::voice_hub::VoiceError::new("corrupt_package", "select", err.to_string(), false)
    })?;
    let mode = resolve_audiocpp_mode(&family, &effective, receipt).map_err(|err| {
        kiki_dive_contract::voice_hub::VoiceError::new("corrupt_package", "select", err.to_string(), false)
    })?;
    let model_path = resolve_audiocpp_model_path(receipt).map_err(|err| {
        kiki_dive_contract::voice_hub::VoiceError::new("missing_files", "select", err.to_string(), false)
    })?;
    let mut spec = parse_launch_spec(
        config_dir,
        receipt,
        runtime_pkg,
        &effective,
        &family,
        &mode,
        model_path,
    )
    .map_err(|err| {
        kiki_dive_contract::voice_hub::VoiceError::new("corrupt_package", "select", err.to_string(), false)
    })?;
    spec.lazy_load = false;
    let config_dir = config_dir.to_path_buf();
    let pkg_id = receipt.package.id.clone();
    let cancel_tok = cancel.clone();
    let join = std::thread::Builder::new()
        .name("audiocpp-trial-load".into())
        .spawn(move || -> Result<(), (bool, String)> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| (false, err.to_string()))?;
            let manager = AudioCppServerManager::new(config_dir);
            let res = rt.block_on(async {
                tokio::select! {
                    biased;
                    () = cancel_tok.cancelled() => {
                        Err((true, "audio.cpp trial load was cancelled".to_owned()))
                    }
                    r = manager.ensure_server_with_leases(spec, model_leases, runtime_leases) => {
                        r.map(|_| ()).map_err(|err| (false, err.to_string()))
                    }
                }
            });
            manager.shutdown_blocking();
            if cancel_tok.is_cancelled() {
                return Err((true, "audio.cpp trial load was cancelled".to_owned()));
            }
            res
        })
        .map_err(|err| {
            kiki_dive_contract::voice_hub::VoiceError::new("load_failed", "select", err.to_string(), false)
        })?;
    match join.join() {
        Ok(Ok(())) => Ok(()),
        Ok(Err((true, reason))) => Err(kiki_dive_contract::voice_hub::VoiceError::new(
            "cancelled",
            "select",
            reason,
            true,
        )),
        Ok(Err((false, reason))) => Err(kiki_dive_contract::voice_hub::VoiceError::new(
            "load_failed",
            "select",
            format!("audio.cpp package '{pkg_id}' failed trial load: {reason}"),
            false,
        )),
        Err(_) => Err(kiki_dive_contract::voice_hub::VoiceError::new(
            "load_failed",
            "select",
            format!("audio.cpp trial load thread panicked for '{pkg_id}'"),
            false,
        )),
    }
}

/// Open an audio.cpp v0.9.9 TTS synthesis session for the selected installed package.
///
/// The managed loopback server is started or reused on demand; audio chunks stream out as
/// they are normalized to 24 kHz mono `i16` PCM and are capped by `profile.max_audio_ms`
/// and `profile.max_response_bytes` (`0` disables each cap).
pub fn open_audiocpp_tts(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    runtime_pkg: Option<PackageRef>,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    safe_text: String,
    profile: TtsSynthesisRequest,
) -> Output<Pcm> {
    open_audiocpp_tts_with_report(
        runtime,
        scope,
        receipt,
        runtime_pkg,
        options,
        ctx,
        safe_text,
        profile,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn open_audiocpp_tts_with_report(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    runtime_pkg: Option<PackageRef>,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    safe_text: String,
    profile: TtsSynthesisRequest,
    ephemeral: bool,
    report: Option<AudioCppBackendReport>,
) -> Output<Pcm> {
    let driver_ctx = ctx.clone();
    output(ctx, move |events| async move {
        run_audiocpp_tts(
            runtime,
            scope,
            receipt,
            runtime_pkg,
            options,
            driver_ctx,
            safe_text,
            profile,
            events,
            ephemeral,
            report,
        )
        .await
    })
}

struct EphemeralAudioCppGuard(Option<Arc<AudioCppServerManager>>);

impl Drop for EphemeralAudioCppGuard {
    fn drop(&mut self) {
        if let Some(manager) = self.0.take() {
            manager.shutdown_blocking();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_audiocpp_tts(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    runtime_pkg: Option<PackageRef>,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    safe_text: String,
    profile: TtsSynthesisRequest,
    events: Events<Pcm>,
    ephemeral: bool,
    report: Option<AudioCppBackendReport>,
) -> Result<(), ModelError> {
    if ctx.cancellation_token.is_cancelled() {
        return Err(ModelError::Cancelled);
    }
    if safe_text.trim().is_empty() {
        return Err(ModelError::Config(
            "audio.cpp TTS received empty text".into(),
        ));
    }
    let effective = merged_options(&receipt, &options);
    let family = detect_audiocpp_family(&receipt, &effective)?;
    let mode = resolve_audiocpp_mode(&family, &effective, &receipt)?;
    let model_path = resolve_audiocpp_model_path(&receipt)?;
    let variant = detect_audiocpp_variant(&family, &effective, &receipt_hint(&receipt))?;
    let effective_runtime_pkg = runtime_pkg.clone().or_else(|| receipt.runtime_ref.clone());
    let spec = parse_launch_spec(
        runtime.config_dir(),
        &receipt,
        runtime_pkg,
        &effective,
        &family,
        &mode,
        model_path,
    )?;

    // Acquire shared package read locks (model + dependencies + runtime) BEFORE starting the
    // server process so concurrent deletion cannot remove files while the server is launching
    // or resident (`B1-2`).
    let mut model_refs = vec![receipt.package.clone()];
    model_refs.extend(receipt.dependencies.iter().cloned());
    let runtime_refs: Vec<PackageRef> = effective_runtime_pkg.into_iter().collect();
    let mut all_refs = model_refs.clone();
    all_refs.extend(runtime_refs.iter().cloned());

    let model_leases = runtime
        .acquire_package_leases(&model_refs)
        .map_err(|err| ModelError::Unavailable(err.message))?;
    let runtime_leases = runtime
        .acquire_package_leases(&runtime_refs)
        .map_err(|err| ModelError::Unavailable(err.message))?;
    let stream_leases = runtime
        .acquire_package_leases(&all_refs)
        .map_err(|err| ModelError::Unavailable(err.message))?;

    let (lease, _ephemeral_leases, manager) = if ephemeral {
        // Off-mode self-test: hold stream_leases until run_audiocpp_tts exits without marking
        // persistent slot residency; `_ephemeral_guard` shuts down the server and drops all locks.
        let manager = Arc::new(AudioCppServerManager::new(runtime.config_dir().to_path_buf()));
        (None, Some(stream_leases), manager)
    } else {
        let (guard, manager) =
            runtime.begin_ac_lease(scope, VoiceSlot::Tts, &receipt.package, stream_leases);
        (Some(guard), None, manager)
    };
    let _ephemeral_guard = EphemeralAudioCppGuard(ephemeral.then(|| Arc::clone(&manager)));

    let endpoint: AudioCppServerEndpoint = manager
        .ensure_server_with_leases(spec, model_leases, runtime_leases)
        .await?;
    if let Some(lease) = &lease {
        lease.mark_resident(
            true,
            endpoint.actual_backend.as_deref(),
            endpoint.actual_device.as_deref(),
        );
    }

    if let Some(rep) = &report {
        let mut slot = rep.lock().unwrap_or_else(|e| e.into_inner());
        *slot = (
            endpoint.actual_backend.clone(),
            endpoint.actual_device.clone(),
        );
    }

    let plan = plan_audiocpp_request(
        &family,
        &endpoint.model_id,
        &mode,
        variant,
        &safe_text,
        &effective,
        Some(profile.voice.as_str()),
        endpoint.model_entry.as_ref(),
    )?;

    let max_samples = if profile.max_audio_ms == 0 {
        None
    } else {
        Some(
            usize::try_from(profile.max_audio_ms)
                .unwrap_or(usize::MAX)
                .saturating_mul(TTS_SAMPLES_PER_MS),
        )
    };
    let limits = HttpLimits {
        max_response_bytes: profile.max_response_bytes,
        max_samples,
        max_audio_ms: profile.max_audio_ms,
    };

    tracing::debug!(
        "audio.cpp TTS request: family={family} variant={variant:?} mode={mode} server_pid={} model={} streaming={} source_hz={} channels={} format={:?}",
        endpoint.pid,
        endpoint.model_id,
        plan.streaming_sse,
        plan.source_hz,
        plan.channels,
        plan.sample_format
    );

    let chunks = synthesize_with_limits(
        endpoint.base_url.clone(),
        plan.body.clone(),
        plan.streaming_sse,
        plan.source_hz,
        plan.channels,
        plan.sample_format,
        ctx.clone(),
        limits,
    );
    futures::pin_mut!(chunks);
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk?;
        if !chunk.is_empty() {
            events.emit(chunk).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_options() -> BTreeMap<String, Value> {
        BTreeMap::new()
    }

    #[test]
    fn qwen3_base_xvector_omits_reference_text_and_forwards_option() {
        let mut options = base_options();
        options.insert("family".into(), Value::String("qwen3_tts".into()));
        options.insert("x_vector_only_mode".into(), Value::Bool(true));
        options.insert("reference_text".into(), Value::String("should not be sent".into()));
        options.insert(
            "reference_audio_path".into(),
            Value::String(
                std::env::temp_dir()
                    .join("does-not-exist-kiki.wav")
                    .to_string_lossy()
                    .into_owned(),
            ),
        );
        // Use a synthetic typed base64 ref so no filesystem is needed.
        options.insert(
            "voice_ref".into(),
            json!({"type": "base64", "data": "UklGRg=="}),
        );
        let plan = plan_audiocpp_request(
            "qwen3_tts",
            "m1",
            "streaming",
            AudiocppVariant::Qwen3Base,
            "你好",
            &options,
            None,
            None,
        )
        .unwrap();
        assert_eq!(plan.source_hz, 24_000);
        assert!(plan.streaming_sse);
        assert_eq!(plan.body["model"], "m1");
        assert_eq!(plan.body["response_format"], "pcm");
        assert_eq!(plan.body["stream_format"], "sse");
        assert!(plan.body.get("reference_text").is_none());
        assert_eq!(plan.body["options"]["x_vector_only_mode"], true);
        assert_eq!(plan.body["voice_ref"]["type"], "base64");
    }

    #[test]
    fn qwen3_customvoice_uses_speaker_and_instruct() {
        let mut options = base_options();
        options.insert("instruct".into(), Value::String("Very happy.".into()));
        let plan = plan_audiocpp_request(
            "qwen3_tts",
            "m2",
            "offline",
            AudiocppVariant::Qwen3CustomVoice,
            "Hello",
            &options,
            Some("Vivian"),
            None,
        )
        .unwrap();
        assert!(!plan.streaming_sse);
        assert_eq!(plan.body["voice"], "Vivian");
        assert_eq!(plan.body["instruct"], "Very happy.");
        assert_eq!(plan.body["response_format"], "wav");
        assert!(plan.body.get("stream_format").is_none());
    }

    #[test]
    fn qwen3_voicedesign_maps_instructions_to_instruct() {
        let mut options = base_options();
        options.insert("instructions".into(), Value::String("A warm narrator".into()));
        let plan = plan_audiocpp_request(
            "qwen3_tts",
            "m3",
            "streaming",
            AudiocppVariant::Qwen3VoiceDesign,
            "Hi",
            &options,
            None,
            None,
        )
        .unwrap();
        assert_eq!(plan.body["instruct"], "A warm narrator");
        assert!(plan.body.get("instructions").is_none());
    }

    #[test]
    fn voxcpm2_streaming_forces_retry_badcase_false_and_defaults_48k() {
        let mut options = base_options();
        options.insert("speed".into(), json!(1.1));
        options.insert("temperature".into(), json!(0.7));
        let plan = plan_audiocpp_request(
            "voxcpm2",
            "m4",
            "streaming",
            AudiocppVariant::Generic,
            "hello",
            &options,
            None,
            None,
        )
        .unwrap();
        assert_eq!(plan.source_hz, 48_000);
        assert_eq!(plan.body["options"]["retry_badcase"], false);
        assert_eq!(plan.body["speed"], 1.1);
        assert_eq!(plan.body["temperature"], 0.7);
    }

    #[test]
    fn unknown_streaming_family_never_guesses_24k() {
        let options = base_options();
        let err = plan_audiocpp_request(
            "mystery_tts",
            "m5",
            "streaming",
            AudiocppVariant::Generic,
            "hello",
            &options,
            None,
            None,
        )
        .unwrap_err();
        match err {
            ModelError::Config(message) => assert!(message.contains("sampleRateHz")),
            other => panic!("unexpected error: {other:?}"),
        }
        // Explicit rate works.
        let mut options = base_options();
        options.insert("sampleRateHz".into(), json!(32_000));
        let plan = plan_audiocpp_request(
            "mystery_tts",
            "m5",
            "streaming",
            AudiocppVariant::Generic,
            "hello",
            &options,
            None,
            None,
        )
        .unwrap();
        assert_eq!(plan.source_hz, 32_000);
    }

    #[test]
    fn base_voice_ref_inlines_small_files_and_uses_path_over_limit() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.wav");
        std::fs::write(&small, b"RIFF1234WAVEfmt ").unwrap();
        let mut options = base_options();
        options.insert(
            "voice_ref_path".into(),
            Value::String(small.to_string_lossy().into_owned()),
        );
        options.insert("reference_text".into(), Value::String("hi".into()));
        let plan = plan_audiocpp_request(
            "qwen3_tts",
            "m",
            "streaming",
            AudiocppVariant::Qwen3Base,
            "hello",
            &options,
            None,
            None,
        )
        .unwrap();
        assert_eq!(plan.body["voice_ref"]["type"], "base64");
        assert_eq!(
            plan.body["voice_ref"]["data"],
            base64::engine::general_purpose::STANDARD.encode(b"RIFF1234WAVEfmt ")
        );

        let big = dir.path().join("big.wav");
        let data = vec![0u8; (VOICE_REF_INLINE_LIMIT_BYTES + 1) as usize];
        std::fs::write(&big, data).unwrap();
        options.insert(
            "voice_ref_path".into(),
            Value::String(big.to_string_lossy().into_owned()),
        );
        let plan = plan_audiocpp_request(
            "qwen3_tts",
            "m",
            "streaming",
            AudiocppVariant::Qwen3Base,
            "hello",
            &options,
            None,
            None,
        )
        .unwrap();
        let voice_ref = plan.body["voice_ref"].as_str().unwrap();
        assert!(voice_ref.ends_with("big.wav"));
        assert!(std::path::Path::new(voice_ref).is_absolute());
        assert!(plan.body["voice_ref"].is_string());
    }
}
