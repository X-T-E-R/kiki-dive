//! transcribe-cpp ASR adapter (Qwen3-ASR 0.6B/1.7B + streaming families, owned by W3).
//!
//! Ported from Handy's transcription manager (`donors/Handy/src-tauri/src/managers/transcription.rs`,
//! `transcription/live.rs`, author: cjpais, v0.10.3 / snapshot `da0efb5`, MIT license) and adapted
//! to the resident [`TranscribeSupervisor`]:
//! - `open_transcribe_asr` synchronously captures the per-owner `CapturePolicy` through
//!   `crate::models::speech::capture_segmented(ctx, pcm, true, ...)`, then drives recognition on a
//!   background future.
//! - Models that advertise `capabilities.supports_streaming == true` run the genuine
//!   `StreamBegin -> Feed* -> Finalize` session (with batch fallback when a stream is lost or
//!   returns empty text).
//! - Whole-utterance models (Qwen3-ASR 0.6B/1.7B) segment on speech pauses (controlled mic) or
//!   submit the complete PTT/file utterance via `Run`, producing exactly one non-empty `Final`
//!   per spoken utterance or `SpeechEnded` for blank/no-speech segments.
//! - [`refine_utterance`] runs an optional second pass on the `Refiner` slot with a configurable
//!   wait timeout: on timeout the second pass is cancelled and the first-pass text is kept.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use kiki_dive_contract::transcribe_wire::{
    DeviceSelector, TranscribeBackend, TranscribeCommitPolicy, TranscribeDiarize, TranscribeItn,
    TranscribeLoadedInfo, TranscribePnc, TranscribeRunOptions, TranscribeStreamOptions, TranscribeStyle, TranscribeTask,
    TranscribeTimestampKind,
};
use kiki_dive_contract::voice_hub::{
    InstalledPackageReceipt, PackageRef, VoiceBinding, VoiceError, VoiceScope, VoiceSlot,
};
use futures::{StreamExt, stream};
use serde_json::Value;
use tokio::task::spawn_blocking;

use crate::models::brain::transport::{Events, output};
use crate::models::speech::{CapturePolicy, FailureStreak, TurnCheck, capture_segmented};
use crate::models::{Ctx, Input, ModelError, Output, Pcm, SpeechEvent};

use super::receipts::{PackageLeaseLock, load_receipt, resolve_layout_file, resolve_layout_files};
use super::runtime::{SlotLeaseGuard, VoiceRuntime};
use super::transcribe_supervisor::{
    CancelMark, EngineError, LoadSpec, StreamHandle, TranscribeSupervisor,
};

const RATE: usize = 16_000;
/// 20 ms analysis block (matches `speech/openai.rs`).
const BLOCK: usize = RATE / 50;
/// 80 ms pre-roll so speech onsets are never clipped.
const PRE_ROLL: usize = 4 * BLOCK;
const MIN_FLOOR: f32 = 160.0;
const MAX_FLOOR: f32 = 512.0;
const DEFAULT_SILENCE: usize = RATE * 2 / 5;
const DEFAULT_MAX_UTTERANCE_MS: u64 = 30_000;
const LONG_FORM_MAX_UTTERANCE_MS: u64 = 600_000;

// ───────────────────────── Option & receipt preparation ─────────────────────────

#[derive(Clone)]
struct AdapterConfig {
    spec: LoadSpec,
    run: TranscribeRunOptions,
    stream: TranscribeStreamOptions,
    force_batch: bool,
    /// Explicit `maxUtteranceMs`/`maxSegmentMs` override; `None` defers to model capability.
    max_utterance_override: Option<u64>,
    want_language: bool,
}

struct PolicyConfig {
    minimum: usize,
    silence: usize,
    check: Option<TurnCheck>,
}

fn is_gguf(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"))
}

fn resolve_model_path(receipt: &InstalledPackageReceipt) -> Result<PathBuf, ModelError> {
    for role in ["model", "weights", "gguf", "main", "asr", "file"] {
        if let Some(path) = resolve_layout_file(receipt, role) {
            if path.is_file() {
                return Ok(path);
            }
            return Err(ModelError::Config(format!(
                "transcribe_cpp model file missing at {}",
                path.display()
            )));
        }
    }
    let mut layout_paths = Vec::new();
    for role in receipt.layout.keys() {
        layout_paths.extend(resolve_layout_files(receipt, role));
    }
    if let Some(path) = layout_paths.iter().find(|path| is_gguf(path)) {
        if path.is_file() {
            return Ok(path.clone());
        }
        return Err(ModelError::Config(format!(
            "transcribe_cpp model file missing at {}",
            path.display()
        )));
    }
    let root = Path::new(&receipt.root_path);
    if let Ok(entries) = std::fs::read_dir(root) {
        let ggufs: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && is_gguf(path))
            .collect();
        if ggufs.len() == 1 {
            return Ok(ggufs[0].clone());
        }
        if ggufs.len() > 1 {
            return Err(ModelError::Config(
                "transcribe_cpp package contains multiple .gguf files without a layout role; map the model file explicitly"
                    .into(),
            ));
        }
    }
    Err(ModelError::Config(
        "transcribe_cpp package receipt is missing a model file layout entry".into(),
    ))
}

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

fn parse_bool_value(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|v| v != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn parse_backend(value: Option<&Value>) -> Result<TranscribeBackend, ModelError> {
    let Some(value) = value else {
        return Ok(TranscribeBackend::Auto);
    };
    if value.is_null() {
        return Ok(TranscribeBackend::Auto);
    }
    let Some(text) = value.as_str() else {
        return Err(ModelError::Config(
            "options.backend must be a string".into(),
        ));
    };
    let normalized: String = text
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match normalized.as_str() {
        "" | "auto" => Ok(TranscribeBackend::Auto),
        "cpu" => Ok(TranscribeBackend::Cpu),
        "cpuaccel" | "cpuaccelerated" => Ok(TranscribeBackend::CpuAccel),
        "metal" => Ok(TranscribeBackend::Metal),
        "vulkan" => Ok(TranscribeBackend::Vulkan),
        "cuda" => Ok(TranscribeBackend::Cuda),
        "rocm" => Ok(TranscribeBackend::Rocm),
        other => Err(ModelError::Config(format!(
            "unsupported transcribe backend '{other}'"
        ))),
    }
}

fn parse_device(options: &BTreeMap<String, Value>) -> Result<DeviceSelector, ModelError> {
    for key in ["deviceIndex", "device_index"] {
        if let Some(index) = options.get(key).and_then(Value::as_u64) {
            return Ok(DeviceSelector::Index(index as usize));
        }
    }
    for key in ["deviceKey", "device_key"] {
        if let Some(key) = options
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(DeviceSelector::Key(key.to_owned()));
        }
    }
    let Some(value) = options.get("device") else {
        return Ok(DeviceSelector::Auto);
    };
    match value {
        Value::Null => Ok(DeviceSelector::Auto),
        Value::Number(number) => number
            .as_u64()
            .map(|index| DeviceSelector::Index(index as usize))
            .ok_or_else(|| {
                ModelError::Config("options.device index must be a non-negative integer".into())
            }),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
                Ok(DeviceSelector::Auto)
            } else if let Ok(index) = trimmed.parse::<usize>() {
                Ok(DeviceSelector::Index(index))
            } else {
                Ok(DeviceSelector::Key(trimmed.to_owned()))
            }
        }
        Value::Object(map) => {
            let kind = map
                .get("kind")
                .or_else(|| map.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("auto");
            match kind.to_ascii_lowercase().as_str() {
                "auto" => Ok(DeviceSelector::Auto),
                "index" => {
                    let index = map
                        .get("value")
                        .or_else(|| map.get("index"))
                        .and_then(Value::as_u64)
                        .ok_or_else(|| {
                            ModelError::Config(
                                "device selector kind=index requires a numeric value".into(),
                            )
                        })?;
                    Ok(DeviceSelector::Index(index as usize))
                }
                "key" => {
                    let key = map
                        .get("value")
                        .or_else(|| map.get("key"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            ModelError::Config(
                                "device selector kind=key requires a string value".into(),
                            )
                        })?;
                    Ok(DeviceSelector::Key(key.to_owned()))
                }
                other => Err(ModelError::Config(format!(
                    "unsupported device selector kind '{other}'"
                ))),
            }
        }
        _ => Err(ModelError::Config(
            "options.device must be auto, an index, a key, or a selector object".into(),
        )),
    }
}

fn parse_language_option(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    if text.is_empty()
        || matches!(
            text.to_ascii_lowercase().as_str(),
            "auto" | "auto_detect" | "auto-detect" | "none" | "default"
        )
    {
        None
    } else {
        Some(text.to_owned())
    }
}

fn parse_on_off_default(value: &Value, field: &str) -> Result<Option<bool>, ModelError> {
    match value {
        Value::Bool(b) => Ok(Some(*b)),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" | "1" => Ok(Some(true)),
            "off" | "false" | "no" | "0" => Ok(Some(false)),
            "default" | "auto" | "" => Ok(None),
            other => Err(ModelError::Config(format!(
                "unsupported {field} value '{other}' (expected default, off, or on)"
            ))),
        },
        Value::Null => Ok(None),
        _ => Err(ModelError::Config(format!(
            "{field} must be a boolean or a string"
        ))),
    }
}

fn apply_run_options(
    run: &mut TranscribeRunOptions,
    options: &BTreeMap<String, Value>,
) -> Result<(), ModelError> {
    if let Some(value) = options.get("language") {
        if value.is_null() {
            run.language = None;
        } else if let Some(text) = value.as_str() {
            run.language = parse_language_option(&Value::String(text.to_owned()));
        } else {
            return Err(ModelError::Config(
                "options.language must be a string".into(),
            ));
        }
    }
    for key in ["targetLanguage", "target_language"] {
        if let Some(value) = options.get(key) {
            run.target_language = value
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }
    if let Some(value) = options.get("task") {
        if value.is_null() {
            run.task = TranscribeTask::Transcribe;
        } else if let Some(text) = value.as_str() {
            run.task = match text.trim().to_ascii_lowercase().as_str() {
                "" | "transcribe" => TranscribeTask::Transcribe,
                "translate" => TranscribeTask::Translate,
                "instruct" | "instruction" => TranscribeTask::Instruct,
                other => {
                    return Err(ModelError::Config(format!(
                        "unsupported transcribe task '{other}'"
                    )));
                }
            };
        } else {
            return Err(ModelError::Config("options.task must be a string".into()));
        }
    }
    for key in ["timestamps", "timestampKind", "timestamp_kind"] {
        if let Some(value) = options.get(key) {
            if value.is_null() {
                run.timestamps = TranscribeTimestampKind::Auto;
            } else if let Some(text) = value.as_str() {
                run.timestamps = match text.trim().to_ascii_lowercase().as_str() {
                    "" | "auto" => TranscribeTimestampKind::Auto,
                    "none" => TranscribeTimestampKind::None,
                    "segment" => TranscribeTimestampKind::Segment,
                    "word" => TranscribeTimestampKind::Word,
                    "token" => TranscribeTimestampKind::Token,
                    other => {
                        return Err(ModelError::Config(format!(
                            "unsupported timestamps value '{other}'"
                        )));
                    }
                };
            } else {
                return Err(ModelError::Config(
                    "options.timestamps must be a string".into(),
                ));
            }
        }
    }
    if let Some(value) = options.get("pnc") {
        run.pnc = match parse_on_off_default(value, "pnc")? {
            Some(true) => TranscribePnc::On,
            Some(false) => TranscribePnc::Off,
            None => TranscribePnc::Default,
        };
    }
    if let Some(value) = options.get("itn") {
        run.itn = match parse_on_off_default(value, "itn")? {
            Some(true) => TranscribeItn::On,
            Some(false) => TranscribeItn::Off,
            None => TranscribeItn::Default,
        };
    }
    if let Some(value) = options.get("diarize") {
        run.diarize = match parse_on_off_default(value, "diarize")? {
            Some(true) => TranscribeDiarize::On,
            Some(false) => TranscribeDiarize::Off,
            None => TranscribeDiarize::Default,
        };
    }
    for key in ["transcriptStyle", "transcript_style"] {
        if let Some(value) = options.get(key) {
            if value.is_null() {
                run.transcript_style = TranscribeStyle::Default;
            } else if let Some(text) = value.as_str() {
                run.transcript_style = match text.trim().to_ascii_lowercase().as_str() {
                    "" | "default" => TranscribeStyle::Default,
                    "verbatim" => TranscribeStyle::Verbatim,
                    "clean" => TranscribeStyle::Clean,
                    other => {
                        return Err(ModelError::Config(format!(
                            "unsupported transcript style '{other}'"
                        )));
                    }
                };
            } else {
                return Err(ModelError::Config(
                    "options.transcriptStyle must be a string".into(),
                ));
            }
        }
    }
    for key in ["keepSpecialTags", "keep_special_tags"] {
        if let Some(value) = options.get(key)
            && let Some(flag) = parse_bool_value(value)
        {
            run.keep_special_tags = flag;
        }
    }
    for key in ["specKDrafts", "spec_k_drafts"] {
        if let Some(value) = options.get(key) {
            if let Some(n) = value.as_i64() {
                run.spec_k_drafts = n.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            } else if let Some(text) = value.as_str()
                && let Ok(n) = text.trim().parse::<i32>()
            {
                run.spec_k_drafts = n;
            }
        }
    }
    if let Some(value) = options.get("family")
        && !value.is_null()
    {
        run.family = Some(value.clone());
    }
    if let Some(value) = options.get("vocabulary") {
        match value {
            Value::Array(items) => {
                run.vocabulary = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            Value::String(text) => {
                run.vocabulary = text
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            _ => {}
        }
    }
    if let Some(text) = options
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        run.prompt = Some(text.to_owned());
    }
    if let Some(text) = options
        .get("prefix")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        run.prefix = Some(text.to_owned());
    }
    Ok(())
}

fn parse_run_options(options: &BTreeMap<String, Value>) -> Result<TranscribeRunOptions, ModelError> {
    let mut run = TranscribeRunOptions::default();
    if let Some(Value::Object(nested)) = options.get("run") {
        let nested_map: BTreeMap<String, Value> = nested
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        apply_run_options(&mut run, &nested_map)?;
    }
    apply_run_options(&mut run, options)?;
    Ok(run)
}

fn parse_stream_options(
    options: &BTreeMap<String, Value>,
) -> Result<TranscribeStreamOptions, ModelError> {
    let mut stream = TranscribeStreamOptions::default();
    let source = match options.get("stream") {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        _ => options.clone(),
    };
    for key in ["commitPolicy", "commit_policy"] {
        if let Some(value) = source.get(key) {
            if value.is_null() {
                stream.commit_policy = TranscribeCommitPolicy::Auto;
            } else if let Some(text) = value.as_str() {
                let normalized: String = text
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                stream.commit_policy = match normalized.as_str() {
                    "" | "auto" => TranscribeCommitPolicy::Auto,
                    "onfinalize" => TranscribeCommitPolicy::OnFinalize,
                    "stableprefix" => TranscribeCommitPolicy::StablePrefix,
                    other => {
                        return Err(ModelError::Config(format!(
                            "unsupported commit policy '{other}'"
                        )));
                    }
                };
            } else {
                return Err(ModelError::Config(
                    "options.commitPolicy must be a string".into(),
                ));
            }
        }
    }
    for key in ["stablePrefixAgreementN", "stable_prefix_agreement_n"] {
        if let Some(value) = source.get(key).and_then(Value::as_u64) {
            stream.stable_prefix_agreement_n = value.min(u64::from(u32::MAX)) as u32;
        }
    }
    if let Some(value) = source.get("family")
        && !value.is_null()
    {
        stream.family = Some(value.clone());
    }
    Ok(stream)
}

fn parse_max_utterance_ms(
    options: &BTreeMap<String, Value>,
    receipt: &InstalledPackageReceipt,
) -> Option<u64> {
    let lookup = |keys: &[&str]| -> Option<u64> {
        for key in keys {
            if let Some(value) = options.get(*key) {
                if let Some(n) = value.as_u64() {
                    return Some(n);
                }
                if let Some(text) = value.as_str()
                    && let Ok(n) = text.trim().parse::<u64>()
                {
                    return Some(n);
                }
            }
        }
        None
    };
    if let Some(ms) = lookup(&[
        "maxUtteranceMs",
        "max_utterance_ms",
        "maxSegmentMs",
        "max_segment_ms",
    ]) {
        return Some(ms);
    }
    if let Some(secs) = lookup(&[
        "maxUtteranceSecs",
        "max_utterance_secs",
        "maxSegmentSecs",
        "max_segment_secs",
    ]) {
        return Some(secs.saturating_mul(1000));
    }
    let _ = receipt;
    None
}

fn prepare_adapter(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<AdapterConfig, ModelError> {
    let path = resolve_model_path(receipt)?;
    let effective = merged_options(receipt, options);
    let backend = parse_backend(effective.get("backend"))?;
    let device = parse_device(&effective)?;
    let run = parse_run_options(&effective)?;
    let stream = parse_stream_options(&effective)?;
    let mut force_batch = false;
    for key in ["streaming", "useStreaming", "use_streaming"] {
        if let Some(value) = effective.get(key)
            && let Some(flag) = parse_bool_value(value)
        {
            force_batch = !flag;
        }
    }
    let explicit_max = parse_max_utterance_ms(&effective, receipt);
    let want_language = effective
        .get("wantLanguage")
        .or_else(|| effective.get("want_language"))
        .and_then(parse_bool_value)
        .unwrap_or_else(|| run.language.is_none());
    Ok(AdapterConfig {
        spec: LoadSpec {
            path,
            backend,
            device,
        },
        run,
        stream,
        force_batch,
        max_utterance_override: explicit_max,
        want_language,
    })
}

// ───────────────────────── Speech output / public entry ─────────────────────────

pub(crate) type TranscribeBackendReport = Arc<Mutex<(Option<String>, Option<String>)>>;

fn collect_package_refs(receipt: &InstalledPackageReceipt) -> Vec<PackageRef> {
    let mut refs = vec![receipt.package.clone()];
    refs.extend(receipt.dependencies.iter().cloned());
    if let Some(rt) = &receipt.runtime_ref {
        refs.push(rt.clone());
    }
    refs
}

/// Real trial-load for `transcribe_cpp` packages when assistant power is On (`B0-3`):
/// starts an isolated short-lived supervisor, verifies `ensure_loaded` succeeds against the
/// real worker, then deterministically shuts down the trial worker so the currently active
/// binding and supervisor are never disrupted.
pub(crate) fn trial_load_package(
    config_dir: &Path,
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
    leases: Vec<PackageLeaseLock>,
    cancel: &CancellationToken,
) -> Result<(), VoiceError> {
    if cancel.is_cancelled() {
        return Err(VoiceError::new(
            "cancelled",
            "select",
            "transcribe_cpp trial load was cancelled",
            true,
        ));
    }
    let config = prepare_adapter(receipt, options).map_err(|err| {
        VoiceError::new(
            "corrupt_package",
            "select",
            format!("transcribe_cpp package '{}' invalid config: {err}", receipt.package.id),
            false,
        )
    })?;
    let sup = Arc::new(TranscribeSupervisor::new(config_dir.to_path_buf()));
    let done = CancellationToken::new();
    let cancel_watcher = tokio::runtime::Handle::try_current().ok().map(|handle| {
        let sup_cancel = Arc::clone(&sup);
        let req_cancel = cancel.clone();
        let done_tok = done.clone();
        handle.spawn(async move {
            tokio::select! {
                biased;
                () = done_tok.cancelled() => {}
                () = req_cancel.cancelled() => {
                    let _ = spawn_blocking(move || sup_cancel.cancel()).await;
                }
            }
        })
    });
    let outcome = sup.ensure_loaded_with_leases(config.spec, leases);
    done.cancel();
    if let Some(watcher) = cancel_watcher {
        watcher.abort();
    }
    sup.shutdown();
    if cancel.is_cancelled() {
        return Err(VoiceError::new(
            "cancelled",
            "select",
            "transcribe_cpp trial load was cancelled",
            true,
        ));
    }
    match outcome {
        Ok(_) => Ok(()),
        Err(EngineError::Cancelled) => Err(VoiceError::new(
            "cancelled",
            "select",
            "transcribe_cpp trial load was cancelled",
            true,
        )),
        Err(EngineError::Failed(reason)) => Err(VoiceError::new(
            "load_failed",
            "select",
            format!(
                "transcribe_cpp package '{}' failed trial load: {reason}",
                receipt.package.id
            ),
            false,
        )),
    }
}

/// Build the transcribe-cpp ASR adapter stream. Synchronously takes the per-owner capture
/// policy (matching the `Speech` contract) before delegating work to a background future.
pub fn open_transcribe_asr(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    pcm: Input<Pcm>,
) -> Output<SpeechEvent> {
    open_transcribe_asr_with_report(runtime, scope, receipt, options, ctx, pcm, false, None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn open_transcribe_asr_with_report(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    pcm: Input<Pcm>,
    ephemeral: bool,
    report: Option<TranscribeBackendReport>,
) -> Output<SpeechEvent> {
    capture_segmented(ctx, pcm, true, move |ctx, pcm, policy| {
        open_inner(runtime, scope, receipt, options, ctx, pcm, policy, ephemeral, report)
    })
}

#[allow(clippy::too_many_arguments)]
fn open_inner(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    pcm: Input<Pcm>,
    policy: Option<CapturePolicy>,
    ephemeral: bool,
    report: Option<TranscribeBackendReport>,
) -> Output<SpeechEvent> {
    let policy_cfg = policy.map(|p| PolicyConfig {
        minimum: p.minimum,
        silence: p.silence,
        check: p.check,
    });
    let config = match prepare_adapter(&receipt, &options) {
        Ok(config) => config,
        Err(err) => {
            return Box::pin(stream::once(async move { Err(err) }));
        }
    };
    let lease_refs = collect_package_refs(&receipt);
    let driver_ctx = ctx.clone();
    output(ctx, move |events| async move {
        run_adapter(
            runtime,
            scope,
            receipt.package,
            ephemeral,
            lease_refs,
            config,
            policy_cfg,
            driver_ctx,
            pcm,
            events,
            report,
        )
        .await
    })
}

struct EphemeralSupervisorGuard(Option<Arc<TranscribeSupervisor>>);

impl Drop for EphemeralSupervisorGuard {
    fn drop(&mut self) {
        if let Some(sup) = self.0.take() {
            sup.shutdown();
        }
    }
}

/// Run `work`, whose supervisor calls all belong to `mark`, until `ctx` ends.
async fn run_blocking<T, F>(
    ctx: &Ctx,
    supervisor: &Arc<TranscribeSupervisor>,
    mark: CancelMark,
    work: F,
) -> Result<T, ModelError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let handle = spawn_blocking(work);
    tokio::pin!(handle);
    tokio::select! {
        biased;
        _ = ctx.cancellation_token.cancelled() => {
            let sup = Arc::clone(supervisor);
            let _ = spawn_blocking(move || sup.cancel_since(mark)).await;
            Err(ModelError::Cancelled)
        }
        _ = tokio::time::sleep_until(ctx.deadline) => {
            let sup = Arc::clone(supervisor);
            let _ = spawn_blocking(move || sup.cancel_since(mark)).await;
            Err(ModelError::DeadlineExceeded)
        }
        result = &mut handle => {
            result.map_err(|err| ModelError::Unavailable(format!("transcribe worker task failed: {err}")))
        }
    }
}

async fn load_model(
    ctx: &Ctx,
    supervisor: &Arc<TranscribeSupervisor>,
    mark: CancelMark,
    spec: LoadSpec,
    leases: Vec<PackageLeaseLock>,
) -> Result<TranscribeLoadedInfo, ModelError> {
    let sup = Arc::clone(supervisor);
    match run_blocking(ctx, supervisor, mark, move || {
        sup.ensure_loaded_since(mark, spec, leases)
    })
    .await?
    {
        Ok(info) => Ok(info),
        Err(EngineError::Cancelled) => Err(ModelError::Cancelled),
        Err(EngineError::Failed(message)) => Err(ModelError::Unavailable(message)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_adapter(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    package: PackageRef,
    ephemeral: bool,
    lease_refs: Vec<PackageRef>,
    config: AdapterConfig,
    policy: Option<PolicyConfig>,
    ctx: Ctx,
    mut pcm: Input<Pcm>,
    events: Events<SpeechEvent>,
    report: Option<TranscribeBackendReport>,
) -> Result<(), ModelError> {
    // Acquire shared package leases BEFORE spawning/loading the worker so deletion cannot race
    // model loading or resident execution (`B1-2`).
    let sup_leases = runtime
        .acquire_package_leases(&lease_refs)
        .map_err(|err| ModelError::Unavailable(err.message))?;
    let stream_leases = runtime
        .acquire_package_leases(&lease_refs)
        .map_err(|err| ModelError::Unavailable(err.message))?;

    let (lease, _ephemeral_leases, supervisor) = if ephemeral {
        // Off-mode self-test: hold stream_leases for the whole call until run_adapter returns,
        // never claim persistent slot residency (`B2-1`).
        let supervisor = Arc::new(TranscribeSupervisor::new(runtime.config_dir().to_path_buf()));
        (None, Some(stream_leases), supervisor)
    } else {
        let (guard, supervisor) =
            runtime.begin_tc_lease(scope, VoiceSlot::Asr, &package, stream_leases);
        (Some(guard), None, supervisor)
    };
    let _ephemeral_guard = EphemeralSupervisorGuard(ephemeral.then(|| Arc::clone(&supervisor)));

    let mark = supervisor.cancel_mark();
    let info = load_model(&ctx, &supervisor, mark, config.spec.clone(), sup_leases).await?;

    if let Some(rep) = &report {
        let mut slot = rep.lock().unwrap_or_else(|e| e.into_inner());
        *slot = (Some(info.backend.clone()), Some(info.device.clone()));
    }

    if let Some(lease) = &lease {
        lease.mark_resident(true, Some(&info.backend), Some(&info.device));
    }

    let supports_streaming = info.capabilities.supports_streaming && !config.force_batch;
    let want_language = config.want_language && info.capabilities.supports_language_detect;
    let max_utterance_ms = config.max_utterance_override.unwrap_or_else(|| {
        if info.capabilities.max_audio_ms > 0 {
            info.capabilities.max_audio_ms as u64
        } else if info.supports_long_form {
            LONG_FORM_MAX_UTTERANCE_MS
        } else {
            DEFAULT_MAX_UTTERANCE_MS
        }
    });
    let max_samples = if max_utterance_ms == 0 {
        usize::MAX
    } else {
        (max_utterance_ms as usize)
            .saturating_mul(RATE / 1000)
            .max(BLOCK)
    };

    let controlled = policy.is_some();
    let (minimum, silence, check) = match policy {
        Some(p) => (p.minimum, p.silence, p.check),
        None => (0, DEFAULT_SILENCE, None),
    };
    let mut gate = Gate::new(controlled, minimum, silence, max_samples, check);
    let mut controller = UtteranceController {
        supervisor,
        run_options: config.run,
        stream_options: config.stream,
        supports_streaming,
        want_language,
        stream: None,
        preview_rx: None,
        last_preview: String::new(),
        window_pcm: Vec::new(),
        window_results: Vec::new(),
        mark,
        controlled,
        failed: None,
    };
    let mut failures = FailureStreak::default();

    let mut pending: Vec<i16> = Vec::new();
    loop {
        match pcm.next().await {
            Some(chunk) => {
                if controlled && chunk.is_empty() {
                    pending.clear();
                    gate.lose_audio();
                    continue;
                }
                pending.extend_from_slice(&chunk);
                while pending.len() >= BLOCK {
                    let block: Vec<i16> = pending.drain(..BLOCK).collect();
                    let outcome = gate.feed(&block, false);
                    let ended = matches!(
                        outcome.boundary,
                        GateBoundary::UtteranceEnd | GateBoundary::UtteranceLost
                    );
                    controller
                        .handle_gate(outcome, &ctx, &events)
                        .await?;
                    if !ended {
                        continue;
                    }
                    if let Some(message) = controller.failed.take() {
                        if !failures.tolerates() {
                            return Err(ModelError::Unavailable(message));
                        }
                        // One bad utterance is not worth the microphone, an engine that cannot
                        // come back is.
                        let leases = runtime
                            .acquire_package_leases(&lease_refs)
                            .map_err(|err| ModelError::Unavailable(err.message))?;
                        let spec = config.spec.clone();
                        load_model(&ctx, &controller.supervisor, mark, spec, leases).await?;
                    } else {
                        failures.reset();
                    }
                }
                controller.drain_previews(&events).await?;
            }
            None => {
                if !pending.is_empty() {
                    let block = std::mem::take(&mut pending);
                    let outcome = gate.feed(&block, true);
                    controller.handle_gate(outcome, &ctx, &events).await?;
                } else {
                    let outcome = gate.finish();
                    controller.handle_gate(outcome, &ctx, &events).await?;
                }
                controller.drain_previews(&events).await?;
                break;
            }
        }
    }
    Ok(())
}

// ───────────────────────── Voice gate & utterance controller ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateBoundary {
    None,
    WindowEnd,
    UtteranceEnd,
    /// Pause after a gap in the audio: nothing said around the gap may commit.
    UtteranceLost,
}

#[derive(Default)]
struct GateOutcome {
    started: bool,
    audio: Vec<i16>,
    boundary: GateBoundary,
}

impl Default for GateBoundary {
    fn default() -> Self {
        Self::None
    }
}

fn block_level(block: &[i16]) -> (f32, usize) {
    let Some(last) = block.iter().rposition(|&s| s != 0) else {
        return (0.0, block.len());
    };
    let first = block.iter().take_while(|&&s| s == 0).count();
    let signal = &block[first..=last];
    let energy: i64 = signal.iter().map(|&s| i64::from(s) * i64::from(s)).sum();
    let rms = (energy as f32 / signal.len() as f32).sqrt();
    (rms, block.len() - last - 1)
}

struct Gate {
    controlled: bool,
    floor: f32,
    pre_roll: std::collections::VecDeque<i16>,
    pending_samples: usize,
    in_speech: bool,
    quiet: usize,
    voiced: usize,
    samples: Vec<i16>,
    window_len: usize,
    started_emitted: bool,
    minimum: usize,
    silence: usize,
    max_samples: usize,
    check: Option<TurnCheck>,
    lost: bool,
}

impl Gate {
    fn new(
        controlled: bool,
        minimum: usize,
        silence: usize,
        max_samples: usize,
        check: Option<TurnCheck>,
    ) -> Self {
        Self {
            controlled,
            floor: MIN_FLOOR,
            pre_roll: std::collections::VecDeque::with_capacity(PRE_ROLL),
            pending_samples: 0,
            in_speech: false,
            quiet: 0,
            voiced: 0,
            samples: Vec::new(),
            window_len: 0,
            started_emitted: false,
            minimum,
            silence: silence.max(1),
            max_samples: max_samples.max(BLOCK),
            check,
            lost: false,
        }
    }

    /// Audio is missing here. Speech on either side may be half a command, so listen on
    /// without committing anything until the speaker pauses.
    fn lose_audio(&mut self) {
        let started = self.started_emitted;
        self.reset_utterance(None);
        self.started_emitted = started;
        self.in_speech = true;
        self.lost = true;
    }

    fn reset_utterance(&mut self, tail: Option<Vec<i16>>) {
        self.in_speech = false;
        self.quiet = 0;
        self.voiced = 0;
        self.pending_samples = 0;
        self.samples.clear();
        self.window_len = 0;
        self.started_emitted = false;
        self.lost = false;
        self.pre_roll.clear();
        if let Some(tail) = tail {
            self.pre_roll.extend(tail);
        }
    }

    fn starts(&mut self, block: &[i16], level: f32) -> bool {
        let loud = level >= 3.0 * self.floor;
        if (loud && self.pending_samples != 0)
            || (level == 0.0
                && self.pending_samples != 0
                && self.pending_samples == self.pre_roll.len())
        {
            self.pending_samples = 0;
            return true;
        }
        self.pending_samples = if loud { block.len() } else { 0 };
        if !loud || level <= MAX_FLOOR {
            let alpha = if level > self.floor { 0.40 } else { 0.05 };
            self.floor = (self.floor + alpha * (level - self.floor)).clamp(MIN_FLOOR, MAX_FLOOR);
        }
        if level == 0.0 {
            self.pre_roll.clear();
        } else {
            let excess = (self.pre_roll.len() + block.len()).saturating_sub(PRE_ROLL);
            self.pre_roll.drain(..excess);
            self.pre_roll.extend(block);
        }
        false
    }

    fn feed(&mut self, block: &[i16], eof: bool) -> GateOutcome {
        if self.controlled {
            self.feed_controlled(block, eof)
        } else {
            self.feed_passthrough(block, eof)
        }
    }

    fn feed_controlled(&mut self, block: &[i16], eof: bool) -> GateOutcome {
        let mut out = GateOutcome::default();
        if block.is_empty() && eof {
            return self.finish();
        }
        let (level, padding) = block_level(block);
        if self.lost {
            self.quiet = if level < 2.0 * self.floor {
                self.quiet + block.len()
            } else {
                padding
            };
            if eof || self.quiet >= self.silence {
                return self.finish();
            }
            return out;
        }
        let mut just_started = false;
        if !self.in_speech {
            let pending = self.pending_samples;
            if !self.starts(block, level) {
                self.quiet = padding;
                if eof {
                    self.reset_utterance(None);
                }
                return out;
            }
            self.voiced = pending;
            self.in_speech = true;
            just_started = true;
        }
        if just_started {
            self.window_len += self.pre_roll.len() + block.len();
            self.samples.extend(self.pre_roll.drain(..));
        } else {
            self.window_len += block.len();
        }
        self.samples.extend_from_slice(block);
        if level < 2.0 * self.floor {
            self.quiet += block.len();
        } else {
            self.voiced += block.len().saturating_sub(padding);
            self.quiet = padding;
        }
        if !self.started_emitted && self.voiced >= self.minimum {
            self.started_emitted = true;
            out.started = true;
            out.audio = self.samples.clone();
        } else if self.started_emitted && !block.is_empty() {
            out.audio = block.to_vec();
        }
        let pause = self.quiet >= self.silence && self.check.is_none_or(|test| test(&self.samples));
        let full = self.window_len >= self.max_samples;
        if pause {
            let keep = self.quiet.min(RATE / 10).min(self.samples.len());
            let tail = self.samples[self.samples.len() - keep..].to_vec();
            if self.started_emitted && self.voiced >= self.minimum {
                out.boundary = GateBoundary::UtteranceEnd;
            }
            self.reset_utterance(Some(tail));
        } else if full {
            if self.started_emitted {
                out.boundary = GateBoundary::WindowEnd;
                self.samples.clear();
                self.window_len = 0;
                self.quiet = 0;
            } else {
                self.reset_utterance(None);
            }
        } else if eof {
            if self.started_emitted && self.voiced >= self.minimum {
                out.boundary = GateBoundary::UtteranceEnd;
            }
            self.reset_utterance(None);
        }
        out
    }

    fn feed_passthrough(&mut self, block: &[i16], eof: bool) -> GateOutcome {
        let mut out = GateOutcome::default();
        if !block.is_empty() {
            self.window_len += block.len();
            self.samples.extend_from_slice(block);
        }
        if !self.started_emitted && self.samples.iter().any(|&s| s != 0) {
            self.started_emitted = true;
            out.started = true;
            out.audio = std::mem::take(&mut self.samples);
        } else if self.started_emitted && !block.is_empty() {
            out.audio = block.to_vec();
        }
        if eof {
            if !self.started_emitted && self.samples.iter().any(|&s| s != 0) {
                self.started_emitted = true;
                out.started = true;
                out.audio = std::mem::take(&mut self.samples);
            }
            out.boundary = GateBoundary::UtteranceEnd;
            self.samples.clear();
            self.window_len = 0;
            self.started_emitted = false;
            return out;
        }
        if self.window_len >= self.max_samples {
            out.boundary = GateBoundary::WindowEnd;
            self.samples.clear();
            self.window_len = 0;
        }
        out
    }

    fn finish(&mut self) -> GateOutcome {
        let mut out = GateOutcome::default();
        if self.controlled {
            if self.lost {
                if self.started_emitted {
                    out.boundary = GateBoundary::UtteranceLost;
                }
            } else if self.in_speech && self.started_emitted && self.voiced >= self.minimum {
                out.boundary = GateBoundary::UtteranceEnd;
            }
            self.reset_utterance(None);
            return out;
        }
        if !self.started_emitted && self.samples.iter().any(|&s| s != 0) {
            self.started_emitted = true;
            out.started = true;
            out.audio = std::mem::take(&mut self.samples);
        }
        out.boundary = GateBoundary::UtteranceEnd;
        self.samples.clear();
        self.window_len = 0;
        self.started_emitted = false;
        out
    }
}

struct UtteranceController {
    supervisor: Arc<TranscribeSupervisor>,
    run_options: TranscribeRunOptions,
    stream_options: TranscribeStreamOptions,
    supports_streaming: bool,
    want_language: bool,
    stream: Option<StreamHandle>,
    preview_rx: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
    last_preview: String,
    window_pcm: Vec<i16>,
    window_results: Vec<String>,
    mark: CancelMark,
    controlled: bool,
    /// Why part of this live utterance could not be recognized; none of it may commit then.
    failed: Option<String>,
}

impl UtteranceController {
    async fn handle_gate(
        &mut self,
        outcome: GateOutcome,
        ctx: &Ctx,
        events: &Events<SpeechEvent>,
    ) -> Result<(), ModelError> {
        if outcome.started {
            events.emit(SpeechEvent::SpeechStarted).await?;
            self.begin_utterance(ctx).await?;
        }
        if !outcome.audio.is_empty() {
            self.push_audio(&outcome.audio, events).await?;
        }
        match outcome.boundary {
            GateBoundary::None => Ok(()),
            GateBoundary::WindowEnd => self.flush_window(ctx, events, true).await,
            GateBoundary::UtteranceEnd => self.finish_utterance(ctx, events).await,
            GateBoundary::UtteranceLost => {
                self.clear_utterance();
                events.emit(SpeechEvent::SpeechEnded).await
            }
        }
    }

    async fn begin_utterance(&mut self, ctx: &Ctx) -> Result<(), ModelError> {
        self.clear_utterance();
        if self.supports_streaming {
            self.start_stream(ctx).await?;
        }
        Ok(())
    }

    fn clear_utterance(&mut self) {
        self.window_pcm.clear();
        self.window_results.clear();
        self.last_preview.clear();
        self.stream = None;
        self.preview_rx = None;
    }

    async fn start_stream(&mut self, ctx: &Ctx) -> Result<(), ModelError> {
        let (preview_tx, preview_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let run = self.run_options.clone();
        let stream_options = self.stream_options.clone();
        let sup = Arc::clone(&self.supervisor);
        let mark = self.mark;
        let result = run_blocking(ctx, &self.supervisor, mark, move || {
            sup.stream_begin_since(mark, run, stream_options, move |progress| {
                if let Some(text) = progress.text {
                    let display = text.display();
                    if !display.trim().is_empty() {
                        let _ = preview_tx.send(display);
                    }
                }
            })
        })
        .await?;
        match result {
            Ok(handle) => {
                self.stream = Some(handle);
                self.preview_rx = Some(preview_rx);
                self.last_preview.clear();
                Ok(())
            }
            Err(EngineError::Cancelled) => Err(ModelError::Cancelled),
            Err(EngineError::Failed(message)) => {
                tracing::warn!(
                    "transcribe-cpp stream begin failed, falling back to batch for this utterance: {message}"
                );
                self.stream = None;
                self.preview_rx = None;
                Ok(())
            }
        }
    }

    async fn push_audio(
        &mut self,
        audio: &[i16],
        events: &Events<SpeechEvent>,
    ) -> Result<(), ModelError> {
        if audio.is_empty() || self.failed.is_some() {
            return Ok(());
        }
        self.window_pcm.extend_from_slice(audio);
        if let Some(stream) = self.stream.as_ref() {
            let samples: Vec<f32> = audio.iter().map(|&s| f32::from(s) / 32_768.0).collect();
            stream.feed(samples);
        }
        self.drain_previews(events).await
    }

    async fn drain_previews(&mut self, events: &Events<SpeechEvent>) -> Result<(), ModelError> {
        let Some(rx) = self.preview_rx.as_mut() else {
            return Ok(());
        };
        while let Ok(text) = rx.try_recv() {
            if text.trim().is_empty() || text == self.last_preview {
                continue;
            }
            self.last_preview = text.clone();
            events.emit(SpeechEvent::Partial(text)).await?;
        }
        Ok(())
    }

    async fn flush_window(
        &mut self,
        ctx: &Ctx,
        events: &Events<SpeechEvent>,
        continue_utterance: bool,
    ) -> Result<(), ModelError> {
        if let Some(handle) = self.stream.take() {
            self.preview_rx = None;
            let want_language = self.want_language;
            let sup = Arc::clone(&self.supervisor);
            let result = run_blocking(ctx, &self.supervisor, self.mark, move || {
                sup.stream_finalize(handle, want_language)
            })
            .await?;
            match result {
                Ok(Some(finalized)) => {
                    let text = finalized.text.full.trim();
                    if !text.is_empty() {
                        self.window_results.push(text.to_owned());
                    } else {
                        self.fallback_batch_window(ctx).await?;
                    }
                }
                Ok(None) => {
                    tracing::warn!(
                        "transcribe-cpp stream finalize returned no result; falling back to batch"
                    );
                    self.fallback_batch_window(ctx).await?;
                }
                Err(EngineError::Cancelled) => return Err(ModelError::Cancelled),
                Err(EngineError::Failed(message)) => {
                    tracing::warn!(
                        "transcribe-cpp stream finalize failed ({message}); falling back to batch"
                    );
                    self.fallback_batch_window(ctx).await?;
                }
            }
            self.window_pcm.clear();
            self.last_preview.clear();
        } else {
            self.fallback_batch_window(ctx).await?;
        }
        if continue_utterance {
            if self.supports_streaming && !self.window_results.is_empty() {
                let joined = join_transcripts(&self.window_results);
                if !joined.is_empty() && joined != self.last_preview {
                    self.last_preview = joined.clone();
                    events.emit(SpeechEvent::Partial(joined)).await?;
                }
            }
            if self.supports_streaming && self.stream.is_none() && self.failed.is_none() {
                self.start_stream(ctx).await?;
            }
        }
        Ok(())
    }

    async fn fallback_batch_window(&mut self, ctx: &Ctx) -> Result<(), ModelError> {
        let pcm = std::mem::take(&mut self.window_pcm);
        if pcm.is_empty() || pcm.iter().all(|&s| s == 0) {
            return Ok(());
        }
        let samples: Vec<f32> = pcm.iter().map(|&s| f32::from(s) / 32_768.0).collect();
        let run = self.run_options.clone();
        let sup = Arc::clone(&self.supervisor);
        let mark = self.mark;
        let result = run_blocking(ctx, &self.supervisor, mark, move || {
            sup.transcribe_since(mark, samples, run)
        })
        .await?;
        match result {
            Ok(transcript) => {
                let text = transcript.text.trim();
                if !text.is_empty() {
                    self.window_results.push(text.to_owned());
                }
                Ok(())
            }
            Err(EngineError::Cancelled) => Err(ModelError::Cancelled),
            Err(EngineError::Failed(message)) if self.controlled => {
                tracing::warn!("Transcription failed, dropping this utterance: {message}");
                self.window_results.clear();
                self.failed = Some(message);
                Ok(())
            }
            Err(EngineError::Failed(message)) => Err(ModelError::Unavailable(message)),
        }
    }

    async fn finish_utterance(
        &mut self,
        ctx: &Ctx,
        events: &Events<SpeechEvent>,
    ) -> Result<(), ModelError> {
        let result = self.flush_window(ctx, events, false).await;
        // Always clear per-utterance state even when flushing failed so a later utterance never
        // replays stale text or a stale stream.
        let joined = join_transcripts(&self.window_results);
        self.clear_utterance();
        result?;
        if !joined.is_empty() {
            events.emit(SpeechEvent::Final(joined)).await?;
        } else {
            events.emit(SpeechEvent::SpeechEnded).await?;
        }
        Ok(())
    }
}

fn is_unspaced(c: char) -> bool {
    matches!(c as u32,
        0x0E00..=0x0E7F // Thai
        | 0x0E80..=0x0EFF // Lao
        | 0x1000..=0x109F // Myanmar
        | 0x1780..=0x17FF // Khmer
        | 0x3000..=0x303F // CJK symbols and punctuation
        | 0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0x3100..=0x312F // Bopomofo
        | 0x3400..=0x4DBF // CJK Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0xFF00..=0xFFEF // Fullwidth forms
    )
}

/// Join chunk texts with a space unless either side is an unspaced script (ported from Handy
/// `audio_toolkit/chunking.rs:351-366`).
fn join_transcripts(texts: &[String]) -> String {
    let mut joined = String::new();
    let mut last: Option<char> = None;
    for text in texts {
        let text = text.trim();
        let Some(first) = text.chars().next() else {
            continue;
        };
        if last.is_some_and(|last| !is_unspaced(last) && !is_unspaced(first)) {
            joined.push(' ');
        }
        joined.push_str(text);
        last = text.chars().last();
    }
    joined
}

// ───────────────────────── Optional second-pass refinement ─────────────────────────

/// Run a second-pass transcription on the `Refiner` slot over the same 16 kHz mono utterance
/// audio. Returns `first_pass` unchanged when no transcribe-cpp refiner is bound, when the
/// refiner fails, or when `wait_timeout` elapses first. On timeout the in-flight second pass is
/// cancelled through [`TranscribeSupervisor::cancel`] so late text is discarded.
///
/// The whole second pass holds shared `PackageLeaseLock` read leases on the refiner package
/// (plus its dependencies/runtime) and a slot lease guard so package deletion or manual unload
/// cannot race the worker. Residency (`resident = true`) is claimed only after the worker has
/// really loaded the model, using the backend/device its `Loaded` response reported.
pub async fn refine_utterance(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    pcm: Vec<i16>,
    first_pass: &str,
    wait_timeout: Duration,
) -> String {
    refine_utterance_with_mode(
        runtime,
        scope,
        pcm,
        first_pass,
        wait_timeout,
        false,
        None,
    )
    .await
}

/// Give up on a second pass. Its late text is discarded, and a worker killed over it no longer
/// holds the model.
async fn stop_second_pass(
    supervisor: &Arc<TranscribeSupervisor>,
    mark: CancelMark,
    lease: Option<&SlotLeaseGuard>,
) {
    let sup = Arc::clone(supervisor);
    let stopped = tokio::time::timeout(
        Duration::from_secs(2),
        spawn_blocking(move || sup.cancel_since(mark)),
    )
    .await;
    if !matches!(stopped, Ok(Ok(false)))
        && let Some(lease) = lease
    {
        lease.mark_resident(false, None, None);
    }
}

/// Ephemeral-aware second-pass refinement used by Sherpa ASR sessions. When `ephemeral == true`
/// (e.g. Off-mode or non-active package self-test), runs on an isolated temporary
/// `TranscribeSupervisor` whose worker process and shared package leases are deterministically
/// torn down before returning, and never claims residency on the `Refiner` slot (`B2-1`).
pub(crate) async fn refine_utterance_with_mode(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    pcm: Vec<i16>,
    first_pass: &str,
    wait_timeout: Duration,
    ephemeral: bool,
    cancel: Option<CancellationToken>,
) -> String {
    let fallback = first_pass.to_owned();
    if wait_timeout.is_zero() || pcm.is_empty() {
        return fallback;
    }
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return fallback;
    }
    let scope = runtime.resolve_slot_scope(scope, VoiceSlot::Refiner);
    if !ephemeral && runtime.resume_for_use(scope, VoiceSlot::Refiner).is_err() {
        return fallback;
    }
    let binding = runtime.effective_binding(scope, VoiceSlot::Refiner);
    let VoiceBinding::Package {
        package,
        runtime: binding_runtime,
        options,
    } = binding
    else {
        return fallback;
    };
    let Ok(receipt) = load_receipt(runtime.config_dir(), &package) else {
        return fallback;
    };
    if receipt.engine != "transcribe_cpp" {
        return fallback;
    }
    // Hold shared cross-process package leases (package + dependencies + runtime) for the whole
    // second pass so deletion cannot remove files while the worker reads the model.
    let mut lease_refs = vec![package.clone()];
    lease_refs.extend(receipt.dependencies.iter().cloned());
    if let Some(rt) = binding_runtime.as_ref().or(receipt.runtime_ref.as_ref()) {
        lease_refs.push(rt.clone());
    }
    let package_leases = match runtime.acquire_package_leases(&lease_refs) {
        Ok(leases) => leases,
        Err(err) => {
            tracing::warn!("refine_utterance package lease unavailable: {}", err.message);
            return fallback;
        }
    };
    let config = match prepare_adapter(&receipt, &options) {
        Ok(config) => config,
        Err(err) => {
            tracing::warn!("refine_utterance config error: {err}");
            return fallback;
        }
    };
    let sup_leases = match runtime.acquire_package_leases(&lease_refs) {
        Ok(leases) => leases,
        Err(err) => {
            tracing::warn!("refine_utterance supervisor lease unavailable: {}", err.message);
            return fallback;
        }
    };
    let (lease, supervisor) = if ephemeral {
        let supervisor = Arc::new(TranscribeSupervisor::new(runtime.config_dir().to_path_buf()));
        let guard = runtime.begin_lease_guard(scope, VoiceSlot::Refiner, package_leases);
        (guard, supervisor)
    } else {
        runtime.begin_tc_lease(scope, VoiceSlot::Refiner, &package, package_leases)
    };
    let _ephemeral_guard = EphemeralSupervisorGuard(ephemeral.then(|| Arc::clone(&supervisor)));
    let deadline = tokio::time::Instant::now() + wait_timeout;
    let mark = supervisor.cancel_mark();
    let stop = || stop_second_pass(&supervisor, mark, (!ephemeral).then_some(&lease));
    let spec = config.spec.clone();
    let sup = Arc::clone(&supervisor);
    let load_task = spawn_blocking(move || sup.ensure_loaded_since(mark, spec, sup_leases));
    let loaded = match cancel.as_ref() {
        Some(tok) => {
            tokio::select! {
                biased;
                () = tok.cancelled() => {
                    stop().await;
                    return fallback;
                }
                res = tokio::time::timeout_at(deadline, load_task) => res,
            }
        }
        None => tokio::time::timeout_at(deadline, load_task).await,
    };
    let info = match loaded {
        Ok(Ok(Ok(info))) => info,
        Ok(Ok(Err(err))) => {
            if !matches!(err, EngineError::Cancelled) {
                tracing::warn!("Second-pass model failed to load, keeping the first pass: {err}");
            }
            return fallback;
        }
        Ok(Err(_)) => return fallback,
        Err(_) => {
            stop().await;
            return fallback;
        }
    };
    if !ephemeral {
        // The worker really loaded the model: claim residency with its reported backend/device.
        lease.mark_resident(true, Some(&info.backend), Some(&info.device));
    }
    let samples: Vec<f32> = pcm.iter().map(|&s| f32::from(s) / 32_768.0).collect();
    let run = config.run;
    let sup = Arc::clone(&supervisor);
    let task = spawn_blocking(move || sup.transcribe_since(mark, samples, run));
    let outcome = match cancel.as_ref() {
        Some(tok) => {
            tokio::select! {
                biased;
                () = tok.cancelled() => {
                    stop().await;
                    return fallback;
                }
                res = tokio::time::timeout_at(deadline, task) => res,
            }
        }
        None => tokio::time::timeout_at(deadline, task).await,
    };
    match outcome {
        Ok(Ok(Ok(transcript))) => {
            let text = transcript.text.trim();
            if text.is_empty() {
                fallback
            } else {
                text.to_owned()
            }
        }
        Ok(Ok(Err(err))) => {
            if !matches!(err, EngineError::Cancelled) {
                tracing::warn!("Second pass failed, keeping the first pass: {err}");
            }
            if !ephemeral && supervisor.worker_pid().is_none() {
                // The worker was lost (cancelled/crashed/hung): it no longer holds a model.
                lease.mark_resident(false, None, None);
            }
            fallback
        }
        Ok(Err(_)) => {
            stop().await;
            fallback
        }
        Err(_) => {
            stop().await;
            fallback
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_transcripts_spaces_latin_and_keeps_cjk_tight() {
        let texts = vec!["hello".to_owned(), "world".to_owned()];
        assert_eq!(join_transcripts(&texts), "hello world");
        let zh = vec!["打开".to_owned(), "浏览器".to_owned()];
        assert_eq!(join_transcripts(&zh), "打开浏览器");
        let mixed = vec!["打开 GitHub".to_owned(), "Actions".to_owned()];
        assert_eq!(join_transcripts(&mixed), "打开 GitHub Actions");
    }

    #[test]
    fn parse_backend_and_device_accept_common_forms() {
        assert_eq!(parse_backend(None).unwrap(), TranscribeBackend::Auto);
        assert_eq!(
            parse_backend(Some(&Value::String("CPU".into()))).unwrap(),
            TranscribeBackend::Cpu
        );
        assert_eq!(
            parse_backend(Some(&Value::String("vulkan".into()))).unwrap(),
            TranscribeBackend::Vulkan
        );
        let mut opts = BTreeMap::new();
        opts.insert("device".into(), Value::String("Vulkan0".into()));
        assert_eq!(
            parse_device(&opts).unwrap(),
            DeviceSelector::Key("Vulkan0".into())
        );
        opts.insert("deviceIndex".into(), Value::from(2));
        assert_eq!(
            parse_device(&opts).unwrap(),
            DeviceSelector::Index(2)
        );
    }

    #[test]
    fn gate_marks_speech_start_and_quiet_pause_in_controlled_mode() {
        let mut gate = Gate::new(true, 320, 640, 16_000, None);
        let mut started = false;
        let mut completed = false;
        // Two loud 20 ms blocks confirm onset.
        for _ in 0..2 {
            let out = gate.feed(&vec![4_000i16; BLOCK], false);
            started |= out.started;
            completed |= out.boundary == GateBoundary::UtteranceEnd;
        }
        assert!(started);
        assert!(!completed);
        // Digital silence beyond the pause threshold completes the utterance.
        for _ in 0..4 {
            let out = gate.feed(&vec![0i16; BLOCK], false);
            completed |= out.boundary == GateBoundary::UtteranceEnd;
        }
        assert!(completed);
    }

    #[test]
    fn gate_drops_the_utterance_around_lost_audio_and_keeps_the_next() {
        let mut gate = Gate::new(true, 320, 640, 16_000, None);
        let speak = |gate: &mut Gate, loud: bool, blocks: usize| {
            let block = vec![if loud { 4_000i16 } else { 0 }; BLOCK];
            let mut audio = 0;
            let mut boundaries = Vec::new();
            for _ in 0..blocks {
                let out = gate.feed(&block, false);
                audio += out.audio.len();
                if out.boundary != GateBoundary::None {
                    boundaries.push(out.boundary);
                }
            }
            (audio, boundaries)
        };
        speak(&mut gate, true, 4);
        gate.lose_audio();
        assert_eq!(speak(&mut gate, true, 10), (0, vec![]));
        assert_eq!(speak(&mut gate, false, 4).1, [GateBoundary::UtteranceLost]);

        assert!(speak(&mut gate, true, 4).0 > 0);
        assert_eq!(speak(&mut gate, false, 4).1, [GateBoundary::UtteranceEnd]);

        // Nothing was being said, so there is nothing to report as ended.
        gate.lose_audio();
        assert_eq!(speak(&mut gate, false, 4).1, []);
    }
}
