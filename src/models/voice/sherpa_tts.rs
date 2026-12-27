//! Sherpa-ONNX 2.0.4 offline TTS adapter (MeloTTS / Kokoro v1.1-zh / Piper, Wave 3-A2).
//!
//! Design anchors: `DESIGN_LOCAL_VOICE_HUB_63A.md` §1.5, §5.2.
//!
//! Core invariants owned here:
//! - Recipe mapping is pure layout/option driven: MeloTTS (VITS + single lexicon file),
//!   Kokoro v1.1-zh (kokoro model + voices + comma-separated lexicon list), Piper (VITS
//!   model + tokens + espeak-ng-data). Rule FSTs are joined into the comma-separated form
//!   the sherpa-onnx C API expects.
//! - Sherpa-onnx 2.0.4 validates `OfflineTtsVitsModelConfig::lexicon` as one existing file
//!   path (`MeloTtsLexicon` opens a single file), while `OfflineTtsKokoroModelConfig::lexicon`
//!   is a comma-separated list of lexicon files. MeloTTS therefore resolves exactly one
//!   lexicon and rejects ambiguous multi-lexicon layouts unless option `lexicon` chooses one.
//! - Piper text is phonemized through the bundled `piper_phonemize_sys` espeak-ng library
//!   (initialized from the package's `espeak-ng-data` directory) and passed to sherpa as
//!   `GenerationConfig::phoneme_codepoints`, because sherpa-onnx 2.x ignores `data_dir`
//!   for VITS models and has no built-in Piper espeak frontend.
//! - Synthesis runs on a dedicated owning worker thread that holds the `OfflineTts` native
//!   object and is cached in `VoiceRuntime::cached_workers` keyed by package canonical key +
//!   engine options, so consecutive opens reuse the loaded model. `PackageLeaseLock` read
//!   leases are held for the cached worker and the active job, `resident = true` is published
//!   only after the native engine was created successfully, and `set_residency(Unload)`,
//!   idle sweep or power-off join the owning thread and release those leases. Audio is
//!   normalized to the canonical 24 kHz mono s16le stream through a single persistent
//!   `StreamingPcmNormalizer` shared across callbacks and sentences.
//! - The progress callback receives incremental per-batch samples; when it never fires the
//!   final `generated.samples()` buffer is emitted once as a fallback (never both).
//! - `profile.max_audio_ms == 0` disables the duration limit; otherwise output is capped
//!   at `max_audio_ms * TTS_SAMPLES_PER_MS` samples of 24 kHz PCM.
//! - Cancellation returns `false` from the callback and surfaces `ModelError::Cancelled`
//!   on the returned stream; dropping the stream cancels the in-flight synthesis job while
//!   the cached worker stays reusable until it is unloaded.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use cua_contract::voice_hub::{
    InstalledPackageReceipt, LayoutEntry, PackageRef, PcmSampleFormat, VoiceScope, VoiceSlot,
};
use futures::{StreamExt, stream};
use serde_json::Value;
use sherpa_onnx::{
    GenerationConfig, OfflineTts, OfflineTtsConfig, OfflineTtsKokoroModelConfig,
    OfflineTtsModelConfig, OfflineTtsVitsModelConfig,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::models::tts::{TTS_SAMPLES_PER_MS, TtsSynthesisRequest};
use crate::models::{Ctx, ModelError, Output, Pcm};

use super::receipts::resolve_layout_file;
use super::runtime::{SlotLeaseGuard, VoiceRuntime};
use super::sherpa_asr::{
    canonical_options, event_stream, normalize_token, opt_bool, opt_f64, opt_string, opt_u64,
    path_string, resolve_package_relative, slot_worker_create_lock,
};

const MODEL_ROLES: &[&str] = &["model", "onnx", "weights"];
const TOKENS_ROLES: &[&str] = &["tokens", "tokenizer"];
const VOICES_ROLES: &[&str] = &["voices", "voices_bin", "voice_bank", "voice"];
const ESPEAK_ROLES: &[&str] = &[
    "espeak_ng_data",
    "espeak-ng-data",
    "espeak_ng",
    "espeak",
    "espeak_data",
];

/// Supported sherpa-onnx TTS recipe families.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtsRecipeKind {
    /// MeloTTS / VITS multilingual (model + tokens + lexicon(s) + rule FSTs).
    MeloVits,
    /// Kokoro v1.1-zh (kokoro model + voices + tokens + lexicon(s) + rule FSTs).
    Kokoro,
    /// Piper VITS (model + tokens + espeak-ng-data for phonemization).
    Piper,
}

/// Fully resolved offline TTS recipe plus the file list and Piper phonemizer inputs.
#[derive(Clone, Debug)]
pub struct TtsRecipe {
    pub kind: TtsRecipeKind,
    pub config: OfflineTtsConfig,
    pub espeak_ng_data_dir: Option<PathBuf>,
    pub lang_hint: Option<String>,
    pub rule_fsts: Vec<PathBuf>,
    /// `(label, path)` for every model file that must exist on disk before engine creation.
    pub required_files: Vec<(String, PathBuf)>,
}

// ───────────────────────────── Layout helpers ─────────────────────────────

fn resolve_relative_in_root(
    receipt: &InstalledPackageReceipt,
    raw: &str,
) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return None;
    }
    Some(Path::new(&receipt.root_path).join(path))
}

fn entry_paths(
    receipt: &InstalledPackageReceipt,
    entry: &LayoutEntry,
    split_commas: bool,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut push_raw = |raw: &str| {
        if split_commas {
            for part in raw.split(',') {
                if let Some(path) = resolve_relative_in_root(receipt, part) {
                    paths.push(path);
                }
            }
        } else if let Some(path) = resolve_relative_in_root(receipt, raw) {
            paths.push(path);
        }
    };
    match entry {
        LayoutEntry::Single(raw) => push_raw(raw),
        LayoutEntry::Multiple(list) => {
            for raw in list {
                push_raw(raw);
            }
        }
    }
    paths
}

fn pick_layout_path(
    receipt: &InstalledPackageReceipt,
    roles: &[&str],
) -> Option<(String, PathBuf)> {
    for role in roles {
        if receipt.layout.contains_key(*role) {
            if let Some(path) = resolve_layout_file(receipt, role) {
                return Some(((*role).to_owned(), path));
            }
        }
    }
    None
}

fn require_layout_path(
    receipt: &InstalledPackageReceipt,
    roles: &[&str],
    label: &str,
    context: &str,
) -> Result<PathBuf, ModelError> {
    pick_layout_path(receipt, roles)
        .map(|(_, path)| path)
        .ok_or_else(|| {
            ModelError::Config(format!(
                "{context}: package '{}' layout is missing required {label} role (one of: {})",
                receipt.package.id,
                roles.join(", ")
            ))
        })
}

fn collect_lexicons(receipt: &InstalledPackageReceipt) -> Vec<PathBuf> {
    let mut lexicons = Vec::new();
    for (key, entry) in &receipt.layout {
        let lower = key.to_ascii_lowercase();
        let is_lexicon = lower == "lexicon"
            || lower == "lexicons"
            || lower.starts_with("lexicon_")
            || lower.starts_with("lexicon-");
        if !is_lexicon {
            continue;
        }
        for path in entry_paths(receipt, entry, true) {
            if !lexicons.contains(&path) {
                lexicons.push(path);
            }
        }
    }
    lexicons
}

/// Explicit `lexicon` / `lexiconPath` binding option (comma-separated relative paths).
fn option_lexicons(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<Option<Vec<PathBuf>>, ModelError> {
    let Some(raw) = opt_string(options, &["lexicon", "lexiconPath", "lexicon_path"])? else {
        return Ok(None);
    };
    let mut paths = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        paths.push(resolve_package_relative(receipt, part)?);
    }
    Ok(if paths.is_empty() { None } else { Some(paths) })
}

fn known_fst_rank(key: &str) -> Option<u8> {
    match key.to_ascii_lowercase().as_str() {
        "phone" => Some(0),
        "date" => Some(1),
        "number" => Some(2),
        "new_heteronym" | "new-heteronym" | "newheteronym" => Some(3),
        _ => None,
    }
}

/// Collect rule FSTs: explicit `rule_fsts` / `rule-fsts` roles first (in their declared
/// order, comma-split), then `rule_fsts_*` roles, and finally any `.fst` layout files in
/// canonical sherpa order (phone, date, number, new_heteronym, then other files by name).
fn collect_rule_fsts(receipt: &InstalledPackageReceipt) -> Vec<PathBuf> {
    let mut result: Vec<PathBuf> = Vec::new();
    let push = |path: PathBuf, result: &mut Vec<PathBuf>| {
        if !result.contains(&path) {
            result.push(path);
        }
    };
    for role in ["rule_fsts", "rule-fsts", "rulefsts"] {
        if let Some(entry) = receipt.layout.get(role) {
            for path in entry_paths(receipt, entry, true) {
                push(path, &mut result);
            }
        }
    }
    for (key, entry) in &receipt.layout {
        let lower = key.to_ascii_lowercase();
        if lower.starts_with("rule_fsts_")
            || lower.starts_with("rule-fsts-")
            || lower.starts_with("rulefsts_")
        {
            for path in entry_paths(receipt, entry, true) {
                push(path, &mut result);
            }
        }
    }
    if result.is_empty() {
        let mut candidates: Vec<(u8, String, PathBuf)> = Vec::new();
        for (key, entry) in &receipt.layout {
            let rank = known_fst_rank(key);
            let entry_paths = entry_paths(receipt, entry, false);
            for path in entry_paths {
                let is_fst = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("fst"));
                if let Some(rank) = rank {
                    candidates.push((rank, String::new(), path));
                } else if is_fst {
                    let name = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    candidates.push((4, name, path));
                }
            }
        }
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, _, path) in candidates {
            push(path, &mut result);
        }
    }
    result
}

fn parse_positive_finite(value: f64, label: &str, context: &str) -> Result<f32, ModelError> {
    if value.is_finite() && value > 0.0 && value <= f32::MAX as f64 {
        Ok(value as f32)
    } else {
        Err(ModelError::Config(format!(
            "{context}: option '{label}' must be a finite number > 0"
        )))
    }
}

// ───────────────────────────── Recipe inference ─────────────────────────────

fn parse_recipe_kind(raw: &str) -> Result<TtsRecipeKind, ModelError> {
    let token = normalize_token(raw);
    let kind = if token.contains("kokoro") {
        TtsRecipeKind::Kokoro
    } else if token.contains("piper") {
        TtsRecipeKind::Piper
    } else if token.contains("melo") || token.contains("vits") {
        TtsRecipeKind::MeloVits
    } else {
        return Err(ModelError::Config(format!(
            "unsupported sherpa TTS recipe '{raw}' (expected melo/vits, kokoro, or piper)"
        )));
    };
    Ok(kind)
}

fn infer_recipe_kind(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<TtsRecipeKind, ModelError> {
    if let Some(explicit) = opt_string(
        options,
        &["recipe", "family", "ttsRecipe", "modelType", "model_type"],
    )? {
        if !explicit.trim().is_empty() {
            return parse_recipe_kind(explicit.trim());
        }
    }
    let identity = format!("{} {}", receipt.package.id, receipt.name).to_ascii_lowercase();
    let features = receipt
        .probed_capabilities
        .as_ref()
        .map(|caps| caps.features.join(" ").to_ascii_lowercase())
        .unwrap_or_default();
    for haystack in [&identity, &features] {
        if haystack.contains("kokoro") {
            return Ok(TtsRecipeKind::Kokoro);
        }
        if haystack.contains("piper") {
            return Ok(TtsRecipeKind::Piper);
        }
        if haystack.contains("melo") {
            return Ok(TtsRecipeKind::MeloVits);
        }
    }
    let has_any = |roles: &[&str]| roles.iter().any(|role| receipt.layout.contains_key(*role));
    if has_any(VOICES_ROLES) {
        return Ok(TtsRecipeKind::Kokoro);
    }
    if has_any(ESPEAK_ROLES)
        || receipt
            .layout
            .keys()
            .any(|key| key.to_ascii_lowercase().contains("espeak"))
    {
        return Ok(TtsRecipeKind::Piper);
    }
    // model+tokens with only lexicon files is the MeloVITS shape. Piper without an
    // espeak-ng-data hint stays ambiguous, so ask for an explicit recipe instead of guessing.
    let has_model = has_any(MODEL_ROLES);
    let has_tokens = has_any(TOKENS_ROLES);
    if has_model && has_tokens && !collect_lexicons(receipt).is_empty() {
        return Ok(TtsRecipeKind::MeloVits);
    }
    Err(ModelError::Config(format!(
        "cannot infer sherpa TTS recipe for package '{}': set option 'recipe' (melo/vits, kokoro, or piper); layout roles [{}]",
        receipt.package.id,
        receipt.layout.keys().cloned().collect::<Vec<_>>().join(", ")
    )))
}

fn resolve_piper_espeak_dir(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
    context: &str,
) -> Result<PathBuf, ModelError> {
    let check_dir = |path: PathBuf| -> Result<PathBuf, ModelError> {
        if path.is_dir() {
            Ok(path)
        } else {
            Err(ModelError::Unavailable(format!(
                "{context}: espeak-ng-data directory not found at {}",
                path.display()
            )))
        }
    };
    if let Some(raw) = opt_string(
        options,
        &["espeakNgData", "espeak_ng_data", "espeakNgDataDir", "espeak_data_dir"],
    )? {
        if !raw.trim().is_empty() {
            let path = resolve_package_relative(receipt, raw.trim())?;
            return check_dir(path);
        }
    }
    if let Some((_, path)) = pick_layout_path(receipt, ESPEAK_ROLES) {
        return check_dir(path);
    }
    for (key, entry) in &receipt.layout {
        if !key.to_ascii_lowercase().contains("espeak") {
            continue;
        }
        let paths = entry_paths(receipt, entry, false);
        if let Some(path) = paths.into_iter().next() {
            return check_dir(path);
        }
    }
    for name in ["espeak-ng-data", "espeak-ng", "espeak_ng_data", "espeak"] {
        let candidate = Path::new(&receipt.root_path).join(name);
        if candidate.is_dir() {
            return Ok(candidate);
        }
    }
    Err(ModelError::Unavailable(format!(
        "{context}: piper TTS requires an espeak-ng-data directory (layout role espeak_ng_data or <root>/espeak-ng-data)"
    )))
}

/// Resolve a full TTS recipe (config, required on-disk files, Piper phonemizer directory and
/// language hint) from an installed package receipt.
pub fn resolve_tts_recipe(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<TtsRecipe, ModelError> {
    let kind = infer_recipe_kind(receipt, options)?;
    let context = format!("sherpa TTS '{}'", receipt.package.id);
    let model = require_layout_path(receipt, MODEL_ROLES, "model", &context)?;
    let tokens = require_layout_path(receipt, TOKENS_ROLES, "tokens", &context)?;
    let mut required_files = vec![
        ("model".to_owned(), model.clone()),
        ("tokens".to_owned(), tokens.clone()),
    ];

    let rule_fsts = collect_rule_fsts(receipt);
    let rule_fsts_value = if rule_fsts.is_empty() {
        None
    } else {
        Some(
            rule_fsts
                .iter()
                .map(|path| path_string(path))
                .collect::<Vec<_>>()
                .join(","),
        )
    };
    for (index, path) in rule_fsts.iter().enumerate() {
        required_files.push((format!("rule_fsts[{index}]"), path.clone()));
    }

    let num_threads = opt_u64(options, &["numThreads", "num_threads"])?.unwrap_or(2) as i32;
    if num_threads <= 0 {
        return Err(ModelError::Config(format!(
            "{context}: option 'numThreads' must be > 0"
        )));
    }
    let provider = opt_string(options, &["provider"])?
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "cpu".to_owned());
    let debug = opt_bool(options, &["debug"])?.unwrap_or(false);

    let mut espeak_ng_data_dir = None;
    let mut lang_hint = opt_string(options, &["lang", "language"])?
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());

    let config = match kind {
        TtsRecipeKind::MeloVits => {
            // VITS validates `lexicon` as one existing file path, so MeloTTS resolves
            // exactly one lexicon (layout role or explicit `lexicon` option).
            let lexicons = match option_lexicons(receipt, options)? {
                Some(list) => list,
                None => collect_lexicons(receipt),
            };
            let lexicon_path = match lexicons.len() {
                0 => {
                    return Err(ModelError::Config(format!(
                        "{context}: MeloTTS recipe requires a lexicon (layout role 'lexicon' or option 'lexicon')"
                    )));
                }
                1 => lexicons[0].clone(),
                count => {
                    return Err(ModelError::Config(format!(
                        "{context}: VITS/MeloTTS accepts a single lexicon file path but package '{}' provides {count} lexicons ({}); set option 'lexicon' to choose one",
                        receipt.package.id,
                        lexicons
                            .iter()
                            .map(|path| path_string(path))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            };
            required_files.push(("lexicon".to_owned(), lexicon_path.clone()));
            let lexicon = path_string(&lexicon_path);
            let noise_scale = parse_positive_finite(
                opt_f64(options, &["noiseScale", "noise_scale"])?.unwrap_or(0.667),
                "noiseScale",
                &context,
            )?;
            let noise_scale_w = parse_positive_finite(
                opt_f64(options, &["noiseScaleW", "noise_scale_w"])?.unwrap_or(0.8),
                "noiseScaleW",
                &context,
            )?;
            let length_scale = parse_positive_finite(
                opt_f64(options, &["lengthScale", "length_scale"])?.unwrap_or(1.0),
                "lengthScale",
                &context,
            )?;
            OfflineTtsConfig {
                model: OfflineTtsModelConfig {
                    vits: OfflineTtsVitsModelConfig {
                        model: Some(path_string(&model)),
                        lexicon: Some(lexicon),
                        tokens: Some(path_string(&tokens)),
                        data_dir: None,
                        noise_scale,
                        noise_scale_w,
                        length_scale,
                        dict_dir: None,
                    },
                    num_threads,
                    debug,
                    provider: Some(provider),
                    ..Default::default()
                },
                rule_fsts: rule_fsts_value,
                ..Default::default()
            }
        }
        TtsRecipeKind::Kokoro => {
            let voices = require_layout_path(receipt, VOICES_ROLES, "voices", &context)?;
            required_files.push(("voices".to_owned(), voices.clone()));
            let lexicons = match option_lexicons(receipt, options)? {
                Some(list) => list,
                None => collect_lexicons(receipt),
            };
            if lexicons.is_empty() {
                return Err(ModelError::Config(format!(
                    "{context}: Kokoro recipe requires a lexicon (layout role 'lexicon' or option 'lexicon')"
                )));
            }
            for (index, path) in lexicons.iter().enumerate() {
                required_files.push((format!("lexicon[{index}]"), path.clone()));
            }
            let lexicon = lexicons
                .iter()
                .map(|path| path_string(path))
                .collect::<Vec<_>>()
                .join(",");
            let length_scale = parse_positive_finite(
                opt_f64(options, &["lengthScale", "length_scale"])?.unwrap_or(1.0),
                "lengthScale",
                &context,
            )?;
            OfflineTtsConfig {
                model: OfflineTtsModelConfig {
                    kokoro: OfflineTtsKokoroModelConfig {
                        model: Some(path_string(&model)),
                        voices: Some(path_string(&voices)),
                        tokens: Some(path_string(&tokens)),
                        data_dir: None,
                        length_scale,
                        dict_dir: None,
                        lexicon: Some(lexicon),
                        lang: lang_hint.clone(),
                    },
                    num_threads,
                    debug,
                    provider: Some(provider),
                    ..Default::default()
                },
                rule_fsts: rule_fsts_value,
                ..Default::default()
            }
        }
        TtsRecipeKind::Piper => {
            let espeak_dir = resolve_piper_espeak_dir(receipt, options, &context)?;
            let length_scale = parse_positive_finite(
                opt_f64(options, &["lengthScale", "length_scale"])?.unwrap_or(1.0),
                "lengthScale",
                &context,
            )?;
            espeak_ng_data_dir = Some(espeak_dir);
            OfflineTtsConfig {
                model: OfflineTtsModelConfig {
                    vits: OfflineTtsVitsModelConfig {
                        model: Some(path_string(&model)),
                        lexicon: None,
                        tokens: Some(path_string(&tokens)),
                        data_dir: None,
                        length_scale,
                        ..Default::default()
                    },
                    num_threads,
                    debug,
                    provider: Some(provider),
                    ..Default::default()
                },
                rule_fsts: rule_fsts_value,
                ..Default::default()
            }
        }
    };
    if kind != TtsRecipeKind::Piper {
        lang_hint = lang_hint.filter(|value| !value.is_empty());
    }
    Ok(TtsRecipe {
        kind,
        config,
        espeak_ng_data_dir,
        lang_hint,
        rule_fsts,
        required_files,
    })
}

/// Build the `OfflineTtsConfig` for an installed MeloTTS / Kokoro / Piper package.
pub fn build_offline_tts_config(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<OfflineTtsConfig, ModelError> {
    Ok(resolve_tts_recipe(receipt, options)?.config)
}

/// Maximum number of 24 kHz output samples permitted by the synthesis profile.
///
/// `max_audio_ms == 0` means unlimited (returns `None`); otherwise the limit is
/// `max_audio_ms * 24` samples.
pub fn output_sample_limit(profile: &TtsSynthesisRequest) -> Option<usize> {
    if profile.max_audio_ms == 0 {
        None
    } else {
        Some(
            usize::try_from(profile.max_audio_ms)
                .unwrap_or(usize::MAX)
                .saturating_mul(TTS_SAMPLES_PER_MS),
        )
    }
}

/// Split text into short TTS-friendly sentences at `。！？!?；;…` and newlines, keeping the
/// terminator and any immediately following closing quotes/brackets with its sentence.
/// A `.` only terminates when followed by whitespace or end of text, so decimals such as
/// `3.14` stay intact. Commas never split. Returns trimmed, non-empty sentences.
pub fn split_short_sentences(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let is_terminator = |c: char| matches!(c, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '\n' | '…');
    let is_closer = |c: char| {
        matches!(
            c,
            '”' | '’' | '」' | '』' | '）' | ')' | ']' | '】' | '》' | '〉' | '〕' | '〗' | '"' | '\''
        )
    };
    let dot_terminates = |index: usize| -> bool {
        chars
            .get(index + 1)
            .map_or(true, |next| next.is_whitespace())
    };
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let c = chars[index];
        let boundary = is_terminator(c) || (c == '.' && dot_terminates(index));
        if !boundary {
            index += 1;
            continue;
        }
        index += 1;
        // Absorb runs such as "？！", "……", "!!!" or "..".
        while index < chars.len() {
            let next = chars[index];
            if is_terminator(next) || (next == '.' && dot_terminates(index)) {
                index += 1;
            } else {
                break;
            }
        }
        // Keep closing quotes/brackets attached to the sentence they close.
        while index < chars.len() && is_closer(chars[index]) {
            index += 1;
        }
        let piece: String = chars[start..index].iter().collect();
        let trimmed = piece.trim();
        if !trimmed.is_empty() {
            sentences.push(trimmed.to_owned());
        }
        start = index;
    }
    if start < chars.len() {
        let piece: String = chars[start..].iter().collect();
        let trimmed = piece.trim();
        if !trimmed.is_empty() {
            sentences.push(trimmed.to_owned());
        }
    }
    sentences
}

// ───────────────────────────── Piper phonemizer ─────────────────────────────

static PIPER_INIT_LOCK: Mutex<()> = Mutex::new(());
static PIPER_INITIALIZED: AtomicBool = AtomicBool::new(false);
static PIPER_SAMPLE_RATE: AtomicI32 = AtomicI32::new(0);

/// Map common language tags to the espeak-ng voice names accepted by the bundled piper
/// phonemizer. Probed against the shipped `piper_phonemize_core.dll` + `espeak-ng-data`:
/// `en-us`, `en-US`, `cmn`, `yue`, `ja`, `de`, `ru` succeed while `zh`, `zh_CN`, `zh-CN`,
/// `en_US` return NULL. Chinese tags therefore map to `cmn` (Mandarin) / `yue` (Cantonese)
/// and underscore region tags normalize to the hyphen form espeak-ng expects.
pub fn normalize_piper_lang(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase().replace('_', "-");
    match lower.as_str() {
        "zh" | "zh-cn" | "zh-hans" | "zh-hans-cn" | "cmn" | "cmn-hans" => "cmn".to_owned(),
        "zh-tw" | "zh-hk" | "zh-mo" | "zh-hant" | "yue" | "yue-hk" => "yue".to_owned(),
        _ => {
            if lower == trimmed.to_ascii_lowercase() {
                trimmed.to_owned()
            } else {
                lower
            }
        }
    }
}

/// Thin safe wrapper over the `piper_phonemize_sys` espeak-ng phonemizer bundled with
/// sherpa-onnx's piper-phonemize native library.
pub struct PiperPhonemizer {
    lang: String,
}

impl PiperPhonemizer {
    pub fn new(lang: impl Into<String>) -> Self {
        Self {
            lang: normalize_piper_lang(&lang.into()),
        }
    }

    pub fn lang(&self) -> &str {
        &self.lang
    }

    /// Initialize espeak-ng from an extracted `espeak-ng-data` directory. Idempotent per
    /// process; returns the espeak sample rate reported by the native library.
    pub fn initialize(data_dir: &Path) -> Result<i32, ModelError> {
        if !data_dir.is_dir() {
            return Err(ModelError::Unavailable(format!(
                "piper espeak-ng-data directory not found at {}",
                data_dir.display()
            )));
        }
        let dir_string = data_dir.to_string_lossy().into_owned();
        let c_dir = CString::new(dir_string.clone()).map_err(|_| {
            ModelError::Config(format!(
                "espeak-ng-data path contains an interior NUL byte: {dir_string}"
            ))
        })?;
        let _guard = PIPER_INIT_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if PIPER_INITIALIZED.load(Ordering::SeqCst) {
            return Ok(PIPER_SAMPLE_RATE.load(Ordering::SeqCst));
        }
        // SAFETY: `c_dir` is a live NUL-terminated C string for the duration of the call.
        let rate = unsafe { piper_phonemize_sys::PiperPhonemizeInitialize(c_dir.as_ptr()) };
        if rate < 0 {
            return Err(ModelError::Unavailable(format!(
                "piper espeak-ng initialization failed for data directory {dir_string}"
            )));
        }
        PIPER_SAMPLE_RATE.store(rate, Ordering::SeqCst);
        PIPER_INITIALIZED.store(true, Ordering::SeqCst);
        Ok(rate)
    }

    pub fn is_initialized() -> bool {
        PIPER_INITIALIZED.load(Ordering::SeqCst)
    }

    /// Phonemize `text` with the configured espeak language/voice (for example `en-us` or
    /// `zh`). Returns Unicode code points per sentence as expected by
    /// `GenerationConfig::phoneme_codepoints`.
    pub fn phonemize(&self, text: &str) -> Result<Vec<Vec<i32>>, ModelError> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Vec::new());
        }
        if !Self::is_initialized() {
            return Err(ModelError::Unavailable(
                "piper phonemizer is not initialized (espeak-ng-data missing)".into(),
            ));
        }
        let lang = self.lang.trim();
        if lang.is_empty() {
            return Err(ModelError::Config(
                "piper phonemizer requires a non-empty espeak language/voice (for example en-us or zh)"
                    .into(),
            ));
        }
        let c_text = CString::new(text).map_err(|_| {
            ModelError::Config("piper phonemize text contains an interior NUL byte".into())
        })?;
        let c_lang = CString::new(lang).map_err(|_| {
            ModelError::Config("piper phonemizer language contains an interior NUL byte".into())
        })?;
        // SAFETY: both pointers are live NUL-terminated C strings for the call; the returned
        // handle is owned by `PhonemizeResultGuard` and destroyed exactly once.
        let raw = unsafe { piper_phonemize_sys::PiperPhonemizeText(c_text.as_ptr(), c_lang.as_ptr()) };
        if raw.is_null() {
            return Err(ModelError::Protocol(format!(
                "piper phonemize returned null for language '{lang}' (espeak voice unavailable; for Mandarin use lang 'cmn')"
            )));
        }
        let guard = PhonemizeResultGuard(raw);
        // SAFETY: `guard.0` is a live non-null result handle.
        let sentence_count =
            unsafe { piper_phonemize_sys::PiperPhonemizeResultGetNumSentences(guard.0) };
        if sentence_count <= 0 {
            return Err(ModelError::Protocol(format!(
                "piper phonemize produced no sentences for language '{lang}'"
            )));
        }
        let mut sentences = Vec::with_capacity(sentence_count as usize);
        for sentence_id in 0..sentence_count {
            // SAFETY: `sentence_id` is within [0, sentence_count) of the live handle.
            let count = unsafe {
                piper_phonemize_sys::PiperPhonemizeResultGetNumPhonemes(guard.0, sentence_id)
            };
            if count <= 0 {
                continue;
            }
            // SAFETY: for a valid sentence with count > 0 the handle exposes `count` code points.
            let ptr = unsafe {
                piper_phonemize_sys::PiperPhonemizeResultGetPhonemes(guard.0, sentence_id)
            };
            if ptr.is_null() {
                continue;
            }
            // SAFETY: non-null pointer to `count` i32 code points owned by the result handle.
            let slice = unsafe { std::slice::from_raw_parts(ptr, count as usize) };
            sentences.push(slice.to_vec());
        }
        if sentences.is_empty() {
            return Err(ModelError::Protocol(format!(
                "piper phonemize produced no phonemes for language '{lang}'"
            )));
        }
        Ok(sentences)
    }
}

struct PhonemizeResultGuard(*const piper_phonemize_sys::PiperPhonemizeResult);

impl Drop for PhonemizeResultGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the handle came from `PiperPhonemizeText` and is destroyed once here.
            unsafe {
                piper_phonemize_sys::PiperPhonemizeDestroyResult(self.0 as *mut _);
            }
        }
    }
}

// ───────────────────────────── Streaming synthesis worker ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TtsStop {
    Cancelled,
    LimitReached,
    ReceiverClosed,
}

struct TtsEmitState {
    normalizer: super::audio_norm::StreamingPcmNormalizer,
    remaining: Option<usize>,
    emitted: usize,
    callback_calls: u64,
    stopped: Option<TtsStop>,
}

fn lock_state(state: &Arc<Mutex<TtsEmitState>>) -> MutexGuard<'_, TtsEmitState> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Normalize one incremental sample batch to 24 kHz PCM, apply the duration limit, and send
/// it downstream. Returns `true` when generation should continue.
fn emit_samples(
    guard: &mut TtsEmitState,
    samples: &[f32],
    tx: &mpsc::UnboundedSender<Result<Pcm, ModelError>>,
) -> bool {
    if guard.stopped.is_some() {
        return false;
    }
    let mut pcm = guard.normalizer.push_mono_f32(samples);
    let mut hit_limit = false;
    if let Some(remaining) = guard.remaining.as_mut() {
        if pcm.len() > *remaining {
            pcm.truncate(*remaining);
        }
        *remaining -= pcm.len();
        if *remaining == 0 {
            hit_limit = true;
        }
    }
    if !pcm.is_empty() {
        guard.emitted = guard.emitted.saturating_add(pcm.len());
        if tx.send(Ok(pcm)).is_err() {
            guard.stopped = Some(TtsStop::ReceiverClosed);
            return false;
        }
    }
    if hit_limit {
        guard.stopped = Some(TtsStop::LimitReached);
        return false;
    }
    true
}

fn error_stream<T: Send + 'static>(error: ModelError) -> Output<T> {
    stream::once(async move { Err(error) }).boxed()
}

fn initial_sid(
    options: &BTreeMap<String, Value>,
    profile: &TtsSynthesisRequest,
) -> Result<Option<i32>, ModelError> {
    match options.get("sid") {
        None | Some(Value::Null) => {}
        Some(Value::Number(number)) => {
            let value = number
                .as_i64()
                .filter(|value| *value >= 0 && *value <= i64::from(i32::MAX))
                .ok_or_else(|| {
                    ModelError::Config(
                        "sherpa TTS option 'sid' must be a non-negative integer".into(),
                    )
                })?;
            return Ok(Some(value as i32));
        }
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let value = trimmed.parse::<i32>().map_err(|_| {
                ModelError::Config(format!(
                    "sherpa TTS option 'sid' must be a non-negative integer, got '{raw}'"
                ))
            })?;
            if value < 0 {
                return Err(ModelError::Config(
                    "sherpa TTS option 'sid' must be a non-negative integer".into(),
                ));
            }
            return Ok(Some(value));
        }
        Some(_) => {
            return Err(ModelError::Config(
                "sherpa TTS option 'sid' must be a non-negative integer".into(),
            ));
        }
    }
    let option_voice = match options.get("voice") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => {
            return Err(ModelError::Config(
                "sherpa TTS option 'voice' must be a string".into(),
            ));
        }
    };
    let voice = if profile.voice.trim().is_empty() {
        option_voice.as_deref().unwrap_or("")
    } else {
        profile.voice.trim()
    };
    if voice.is_empty() {
        return Ok(None);
    }
    if let Ok(parsed) = voice.parse::<i32>() {
        if parsed >= 0 {
            return Ok(Some(parsed));
        }
    }
    Ok(None)
}

fn resolve_sid(
    preferred: Option<i32>,
    profile_voice: &str,
    probed_voices: Option<&[String]>,
    num_speakers: i32,
) -> Result<i32, ModelError> {
    let mut sid = match preferred {
        Some(value) => value,
        None => {
            let voice = profile_voice.trim();
            if voice.is_empty() {
                0
            } else if let Ok(parsed) = voice.parse::<i32>() {
                if parsed < 0 {
                    return Err(ModelError::Config(format!(
                        "sherpa TTS speaker id {parsed} must be >= 0"
                    )));
                }
                parsed
            } else if let Some(index) =
                probed_voices.and_then(|voices| voices.iter().position(|name| name == voice))
            {
                index as i32
            } else {
                0
            }
        }
    };
    if sid < 0 {
        return Err(ModelError::Config(format!(
            "sherpa TTS speaker id {sid} must be >= 0"
        )));
    }
    if num_speakers > 0 && sid >= num_speakers {
        sid = num_speakers - 1;
    }
    Ok(sid)
}

// ───────────────────────────── Native engine seam ─────────────────────────────

/// Owning-thread contract over the native sherpa-onnx `OfflineTts` handle.
///
/// Production code constructs [`SherpaTtsBackend`] on the persistent worker's dedicated
/// thread. The contract-test probe (`engine_probe`) may install a deterministic stand-in so
/// the persistent worker cache, reload counter, lease and shutdown lifecycle are exercised
/// without shipping multi-hundred-megabyte ONNX weights.
#[doc(hidden)]
pub trait TtsBackend: Send {
    fn sample_rate(&mut self) -> i32;
    fn num_speakers(&mut self) -> i32;
    fn lang(&mut self) -> String;
    /// Generate one sentence. The callback receives incremental f32 batches and returns
    /// `false` to stop; `Some(samples)` mirrors `generate_with_config` (used as fallback when
    /// the engine never invokes the callback), `None` means generation failed.
    fn generate(
        &mut self,
        text: &str,
        generation: &GenerationConfig,
        callback: Box<dyn FnMut(&[f32], f32) -> bool>,
    ) -> Option<Vec<f32>>;
}

struct SherpaTtsBackend {
    tts: OfflineTts,
}

impl TtsBackend for SherpaTtsBackend {
    fn sample_rate(&mut self) -> i32 {
        self.tts.sample_rate()
    }

    fn num_speakers(&mut self) -> i32 {
        self.tts.num_speakers()
    }

    fn lang(&mut self) -> String {
        self.tts.lang()
    }

    fn generate(
        &mut self,
        text: &str,
        generation: &GenerationConfig,
        callback: Box<dyn FnMut(&[f32], f32) -> bool>,
    ) -> Option<Vec<f32>> {
        self.tts
            .generate_with_config(text, generation, Some(callback))
            .map(|audio| audio.samples().to_vec())
    }
}

fn create_tts_backend(
    package_id: &str,
    recipe: &TtsRecipe,
) -> Result<Box<dyn TtsBackend>, ModelError> {
    engine_probe::record_engine_load();
    engine_probe::create_with_factory(package_id, recipe, || {
        let Some(tts) = OfflineTts::create(&recipe.config) else {
            return Err(ModelError::Unavailable(format!(
                "failed to create sherpa TTS engine for package '{package_id}'"
            )));
        };
        let sample_rate = tts.sample_rate();
        if sample_rate <= 0 {
            return Err(ModelError::Unavailable(format!(
                "sherpa TTS package '{package_id}' reported invalid sample rate {sample_rate}"
            )));
        }
        Ok(Box::new(SherpaTtsBackend { tts }) as Box<dyn TtsBackend>)
    })
}

/// Observable lifecycle probe and deterministic engine seam for the persistent Sherpa TTS
/// worker. Production leaves the factory unset; every worker creation still runs the real
/// sherpa-onnx constructor on its owning thread and increments the counters below.
#[doc(hidden)]
pub mod engine_probe {
    use super::{ModelError, TtsBackend, TtsRecipe};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    pub type TtsBackendFactory =
        Box<dyn Fn(&str, &TtsRecipe) -> Result<Box<dyn TtsBackend>, ModelError> + Send + Sync>;

    static ENGINE_LOADS: AtomicU64 = AtomicU64::new(0);
    static ACTIVE_WORKER_THREADS: AtomicU64 = AtomicU64::new(0);
    static WORKER_JOBS: AtomicU64 = AtomicU64::new(0);
    static FACTORY: OnceLock<Mutex<Option<TtsBackendFactory>>> = OnceLock::new();

    /// Native engine initialisations attempted (one per TTS worker creation).
    pub fn engine_loads() -> u64 {
        ENGINE_LOADS.load(Ordering::SeqCst)
    }

    /// Live dedicated TTS worker threads (incremented on start, decremented on exit).
    pub fn active_worker_threads() -> u64 {
        ACTIVE_WORKER_THREADS.load(Ordering::SeqCst)
    }

    /// Synthesis jobs served by persistent TTS workers.
    pub fn worker_jobs() -> u64 {
        WORKER_JOBS.load(Ordering::SeqCst)
    }

    /// Reset the load/job counters (never the live thread gauge).
    pub fn reset_counters() {
        ENGINE_LOADS.store(0, Ordering::SeqCst);
        WORKER_JOBS.store(0, Ordering::SeqCst);
    }

    /// Install (or clear) a stand-in backend factory for contract tests.
    pub fn install_backend_factory(factory: Option<TtsBackendFactory>) {
        let slot = FACTORY.get_or_init(|| Mutex::new(None));
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = factory;
    }

    pub(super) fn create_with_factory(
        package_id: &str,
        recipe: &TtsRecipe,
        fallback: impl FnOnce() -> Result<Box<dyn TtsBackend>, ModelError>,
    ) -> Result<Box<dyn TtsBackend>, ModelError> {
        let slot = FACTORY.get_or_init(|| Mutex::new(None));
        let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(factory) = guard.as_ref() {
            return factory(package_id, recipe);
        }
        drop(guard);
        fallback()
    }

    pub(super) fn record_engine_load() {
        ENGINE_LOADS.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_job() {
        WORKER_JOBS.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_thread_started() {
        ACTIVE_WORKER_THREADS.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_thread_exited() {
        ACTIVE_WORKER_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
}

// ───────────────────────────── Persistent TTS worker ─────────────────────────────

/// Engine-relevant TTS binding keys (`speed`, `sid`, `voice` and `silenceScale` affect a
/// single synthesis request and never require reloading the cached model).
const TTS_FINGERPRINT_OPTION_KEYS: &[&str] = &[
    "numThreads",
    "num_threads",
    "provider",
    "debug",
    "recipe",
    "family",
    "ttsRecipe",
    "modelType",
    "model_type",
    "lexicon",
    "lexiconPath",
    "lexicon_path",
    "espeakNgData",
    "espeak_ng_data",
    "espeakNgDataDir",
    "espeak_data_dir",
    "noiseScale",
    "noise_scale",
    "noiseScaleW",
    "noise_scale_w",
    "lengthScale",
    "length_scale",
    "lang",
    "language",
];

fn tts_fingerprint(receipt: &InstalledPackageReceipt, options: &BTreeMap<String, Value>) -> String {
    format!(
        "sherpa-tts|{}|{}|{}",
        receipt.package.canonical_key(),
        receipt.root_path,
        canonical_options(options, TTS_FINGERPRINT_OPTION_KEYS)
    )
}

fn tts_package_refs(receipt: &InstalledPackageReceipt) -> Vec<PackageRef> {
    let mut refs = vec![receipt.package.clone()];
    refs.extend(receipt.dependencies.iter().cloned());
    if let Some(rt) = &receipt.runtime_ref {
        refs.push(rt.clone());
    }
    refs
}

#[derive(Clone)]
struct TtsJobParams {
    package_id: String,
    sentences: Vec<String>,
    options: BTreeMap<String, Value>,
    speed: f32,
    silence_scale: f32,
    preferred_sid: Option<i32>,
    profile_voice: String,
    probed_voices: Option<Vec<String>>,
    limit: Option<usize>,
}

struct TtsJob {
    params: TtsJobParams,
    tx: mpsc::UnboundedSender<Result<Pcm, ModelError>>,
    cancel: CancellationToken,
    guard: Option<SlotLeaseGuard>,
    done: Option<oneshot::Sender<()>>,
}

struct SherpaTtsWorker {
    jobs: Mutex<Option<std::sync::mpsc::Sender<TtsJob>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    alive: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
}

impl SherpaTtsWorker {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn submit(&self, job: TtsJob) -> Result<(), TtsJob> {
        let guard = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(sender) = guard.as_ref() else {
            return Err(job);
        };
        sender
            .send(job)
            .map_err(|std::sync::mpsc::SendError(job)| job)
    }

    /// Stop the owning thread: cancel the active synthesis job, close the job channel and
    /// join so the native `OfflineTts` handle is dropped on its owning thread. Idempotent.
    fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        if let Some(cancel) = self
            .active_cancel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            cancel.cancel();
        }
        let sender = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        drop(sender);
        let join = self
            .join
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = join {
            let _ = handle.join();
        }
    }
}

struct TtsThreadExitGuard {
    alive: Arc<AtomicBool>,
}

impl Drop for TtsThreadExitGuard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        engine_probe::record_thread_exited();
    }
}

fn spawn_tts_worker(
    package_id: String,
    recipe: TtsRecipe,
) -> Result<(Arc<SherpaTtsWorker>, oneshot::Receiver<Result<(), ModelError>>), ModelError> {
    let (jobs_tx, jobs_rx) = std::sync::mpsc::channel::<TtsJob>();
    let (init_tx, init_rx) = oneshot::channel::<Result<(), ModelError>>();
    let alive = Arc::new(AtomicBool::new(false));
    let shutting_down = Arc::new(AtomicBool::new(false));
    let active_cancel = Arc::new(Mutex::new(None::<CancellationToken>));
    let alive_thread = Arc::clone(&alive);
    let shutting_down_thread = Arc::clone(&shutting_down);
    let active_cancel_thread = Arc::clone(&active_cancel);
    let handle = std::thread::Builder::new()
        .name("sherpa-tts".into())
        .spawn(move || {
            alive_thread.store(true, Ordering::SeqCst);
            engine_probe::record_thread_started();
            let _exit = TtsThreadExitGuard {
                alive: Arc::clone(&alive_thread),
            };
            let mut backend = match create_tts_backend(&package_id, &recipe) {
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
                if shutting_down_thread.load(Ordering::SeqCst) {
                    drop(job);
                    break;
                }
                *active_cancel_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(job.cancel.clone());
                let TtsJob {
                    params,
                    tx,
                    cancel,
                    guard,
                    done,
                } = job;
                let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _guard = guard;
                    engine_probe::record_job();
                    run_tts_job(&mut *backend, &recipe, &params, &tx, &cancel);
                }))
                .is_err();
                *active_cancel_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                if crashed {
                    let _ = tx.send(Err(ModelError::Unavailable(format!(
                        "sherpa TTS worker for package '{}' panicked",
                        params.package_id
                    ))));
                    drop(tx);
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                    break;
                }
                drop(tx);
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
            // `backend` drops here, on its owning thread.
        })
        .map_err(|error| {
            ModelError::Unavailable(format!("failed to spawn sherpa TTS worker thread: {error}"))
        })?;
    Ok((
        Arc::new(SherpaTtsWorker {
            jobs: Mutex::new(Some(jobs_tx)),
            join: Mutex::new(Some(handle)),
            alive,
            shutting_down,
            active_cancel,
        }),
        init_rx,
    ))
}

fn run_tts_job(
    backend: &mut dyn TtsBackend,
    recipe: &TtsRecipe,
    params: &TtsJobParams,
    tx: &mpsc::UnboundedSender<Result<Pcm, ModelError>>,
    cancel: &CancellationToken,
) {
    let package_id = params.package_id.as_str();
    if cancel.is_cancelled() {
        return;
    }
    let sample_rate = backend.sample_rate();
    if sample_rate <= 0 {
        let _ = tx.send(Err(ModelError::Unavailable(format!(
            "sherpa TTS package '{package_id}' reported invalid sample rate {sample_rate}"
        ))));
        return;
    }
    let num_speakers = backend.num_speakers();
    let sid = match resolve_sid(
        params.preferred_sid,
        &params.profile_voice,
        params.probed_voices.as_deref(),
        num_speakers,
    ) {
        Ok(sid) => sid,
        Err(error) => {
            let _ = tx.send(Err(error));
            return;
        }
    };

    let phonemizer = if recipe.kind == TtsRecipeKind::Piper {
        let Some(data_dir) = recipe.espeak_ng_data_dir.clone() else {
            let _ = tx.send(Err(ModelError::Unavailable(format!(
                "sherpa Piper TTS package '{package_id}' has no espeak-ng-data directory"
            ))));
            return;
        };
        if !PiperPhonemizer::is_initialized()
            && let Err(error) = PiperPhonemizer::initialize(&data_dir)
        {
            let _ = tx.send(Err(error));
            return;
        }
        let option_lang = match opt_string(&params.options, &["lang", "language"]) {
            Ok(value) => value
                .map(|lang| lang.trim().to_owned())
                .filter(|lang| !lang.is_empty()),
            Err(error) => {
                let _ = tx.send(Err(error));
                return;
            }
        };
        let model_lang = {
            let reported = backend.lang();
            let trimmed = reported.trim().to_owned();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        };
        let lang = option_lang
            .or_else(|| recipe.lang_hint.clone())
            .or(model_lang);
        let Some(lang) = lang else {
            let _ = tx.send(Err(ModelError::Config(format!(
                "sherpa Piper TTS package '{package_id}' needs an espeak language/voice: set option 'lang' (for example en-us or zh)"
            ))));
            return;
        };
        Some(PiperPhonemizer::new(lang))
    } else {
        None
    };

    let normalizer = match super::audio_norm::StreamingPcmNormalizer::new(
        sample_rate as u32,
        1,
        PcmSampleFormat::F32le,
    ) {
        Ok(normalizer) => normalizer,
        Err(error) => {
            let _ = tx.send(Err(error));
            return;
        }
    };
    let state = Arc::new(Mutex::new(TtsEmitState {
        normalizer,
        remaining: params.limit,
        emitted: 0,
        callback_calls: 0,
        stopped: None,
    }));

    for sentence in &params.sentences {
        if cancel.is_cancelled() {
            return;
        }
        let callbacks_before = lock_state(&state).callback_calls;
        let mut generation = GenerationConfig {
            sid,
            speed: params.speed,
            silence_scale: params.silence_scale,
            ..Default::default()
        };
        let call_text: String;
        if let Some(phonemizer) = phonemizer.as_ref() {
            let codepoints = match phonemizer.phonemize(sentence) {
                Ok(codepoints) => codepoints,
                Err(error) => {
                    let _ = tx.send(Err(error));
                    return;
                }
            };
            generation.phoneme_codepoints = Some(codepoints);
            call_text = String::new();
        } else {
            call_text = sentence.clone();
        }

        let callback_state = Arc::clone(&state);
        let callback_cancel = cancel.clone();
        let callback_tx = tx.clone();
        let callback = move |samples: &[f32], _progress: f32| -> bool {
            let mut guard = lock_state(&callback_state);
            if callback_cancel.is_cancelled() {
                if guard.stopped.is_none() {
                    guard.stopped = Some(TtsStop::Cancelled);
                }
                return false;
            }
            if samples.is_empty() {
                return guard.stopped.is_none();
            }
            guard.callback_calls = guard.callback_calls.saturating_add(1);
            let chunk = samples.to_vec();
            emit_samples(&mut guard, &chunk, &callback_tx)
        };

        let generated = backend.generate(&call_text, &generation, Box::new(callback));

        let callbacks_after = lock_state(&state).callback_calls;
        if callbacks_after == callbacks_before
            && let Some(samples) = generated.as_ref()
            && !samples.is_empty()
        {
            // Fallback for engines that never invoke the progress callback: emit the final
            // buffer once through the same normalizer, never in addition to callback chunks.
            let mut guard = lock_state(&state);
            emit_samples(&mut guard, samples, tx);
        }

        let stopped = lock_state(&state).stopped;
        match stopped {
            Some(TtsStop::LimitReached) => break,
            Some(TtsStop::Cancelled) | Some(TtsStop::ReceiverClosed) => return,
            None => {}
        }
        if cancel.is_cancelled() {
            return;
        }
        if generated.is_none() {
            let _ = tx.send(Err(ModelError::Unavailable(format!(
                "sherpa TTS generation failed for package '{package_id}'"
            ))));
            return;
        }
    }

    let emitted = lock_state(&state).emitted;
    if emitted == 0 {
        let _ = tx.send(Err(ModelError::Unavailable(format!(
            "sherpa TTS produced no audio for package '{package_id}'"
        ))));
    }
}

/// Real trial-load for Sherpa TTS packages when assistant power is On (`B0-3`):
/// constructs the native Sherpa TTS backend and immediately drops it without touching
/// `cached_workers` or disrupting any currently active binding.
pub(crate) fn trial_load_package(
    receipt: &InstalledPackageReceipt,
    options: &BTreeMap<String, Value>,
) -> Result<(), cua_contract::voice_hub::VoiceError> {
    let recipe = resolve_tts_recipe(receipt, options).map_err(|err| {
        cua_contract::voice_hub::VoiceError::new("corrupt_package", "select", err.to_string(), false)
    })?;
    for (label, path) in &recipe.required_files {
        if !path.is_file() {
            return Err(cua_contract::voice_hub::VoiceError::new(
                "missing_files",
                "select",
                format!("sherpa TTS model file missing ({label}): {}", path.display()),
                false,
            ));
        }
    }
    let backend = create_tts_backend(&receipt.package.id, &recipe).map_err(|err| {
        cua_contract::voice_hub::VoiceError::new(
            "load_failed",
            "select",
            format!("sherpa TTS package '{}' failed trial load: {err}", receipt.package.id),
            false,
        )
    })?;
    drop(backend);
    Ok(())
}

struct TtsWorkerPermit {
    worker: Arc<SherpaTtsWorker>,
    ephemeral: bool,
    _package_leases: Vec<super::receipts::PackageLeaseLock>,
}

impl Drop for TtsWorkerPermit {
    fn drop(&mut self) {
        if self.ephemeral {
            self.worker.shutdown();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn ensure_tts_worker(
    runtime: &Arc<VoiceRuntime>,
    scope: VoiceScope,
    fingerprint: &str,
    recipe: &TtsRecipe,
    package_refs: &[PackageRef],
    package_id: &str,
    ephemeral: bool,
    cancel: &CancellationToken,
) -> Result<Option<TtsWorkerPermit>, ModelError> {
    if ephemeral {
        // Ephemeral self-test (`B2-1`): run on a strictly ephemeral worker thread that shuts down
        // and drops its package read locks deterministically before the stream closes, never
        // populating persistent `cached_workers` or claiming slot residency.
        let worker_leases = runtime
            .acquire_package_leases(package_refs)
            .map_err(|err| ModelError::Unavailable(err.message))?;
        let (worker, mut init_rx) = spawn_tts_worker(package_id.to_owned(), recipe.clone())?;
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
                    "sherpa TTS worker stopped during initialization".into(),
                ));
            }
        }
        return Ok(Some(TtsWorkerPermit {
            worker,
            ephemeral: true,
            _package_leases: worker_leases,
        }));
    }
    if let Some(worker) =
        runtime.get_cached_worker::<SherpaTtsWorker>(scope, VoiceSlot::Tts, fingerprint)
    {
        if worker.is_alive() {
            return Ok(Some(TtsWorkerPermit {
                worker,
                ephemeral: false,
                _package_leases: Vec::new(),
            }));
        }
        runtime.clear_cached_worker(scope, VoiceSlot::Tts);
        runtime.mark_slot_resident(scope, VoiceSlot::Tts, false, None, None);
    }
    let create_lock = slot_worker_create_lock(VoiceSlot::Tts);
    let _create_guard = create_lock.lock().await;
    if let Some(worker) =
        runtime.get_cached_worker::<SherpaTtsWorker>(scope, VoiceSlot::Tts, fingerprint)
    {
        if worker.is_alive() {
            return Ok(Some(TtsWorkerPermit {
                worker,
                ephemeral: false,
                _package_leases: Vec::new(),
            }));
        }
        runtime.clear_cached_worker(scope, VoiceSlot::Tts);
        runtime.mark_slot_resident(scope, VoiceSlot::Tts, false, None, None);
    }
    let worker_leases = runtime
        .acquire_package_leases(package_refs)
        .map_err(|err| ModelError::Unavailable(err.message))?;
    let (worker, mut init_rx) = spawn_tts_worker(package_id.to_owned(), recipe.clone())?;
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
                "sherpa TTS worker stopped during initialization".into(),
            ));
        }
    }
    let shutdown_worker = Arc::clone(&worker);
    runtime.put_cached_worker(
        scope,
        VoiceSlot::Tts,
        fingerprint.to_owned(),
        Arc::clone(&worker),
        worker_leases,
        Box::new(move || shutdown_worker.shutdown()),
    );
    runtime.mark_slot_resident(scope, VoiceSlot::Tts, true, Some("sherpa"), Some("CPU"));
    drop(_create_guard);
    Ok(Some(TtsWorkerPermit {
        worker,
        ephemeral: false,
        _package_leases: Vec::new(),
    }))
}

#[allow(clippy::too_many_arguments)]
async fn drive_tts_synthesis(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    package_refs: Vec<PackageRef>,
    fingerprint: String,
    recipe: TtsRecipe,
    params: TtsJobParams,
    tx: mpsc::UnboundedSender<Result<Pcm, ModelError>>,
    cancel: CancellationToken,
    guard: SlotLeaseGuard,
    ephemeral: bool,
) {
    let mut guard = Some(guard);
    for attempt in 0..2u8 {
        if cancel.is_cancelled() {
            return;
        }
        let permit = match ensure_tts_worker(
            &runtime,
            scope,
            &fingerprint,
            &recipe,
            &package_refs,
            &params.package_id,
            ephemeral,
            &cancel,
        )
        .await
        {
            Ok(Some(permit)) => permit,
            Ok(None) => return,
            Err(error) => {
                let _ = tx.send(Err(error));
                return;
            }
        };
        let Some(session_guard) = guard.take() else {
            return;
        };
        let (done_tx, done_rx) = oneshot::channel();
        let job = TtsJob {
            params: params.clone(),
            tx: tx.clone(),
            cancel: cancel.clone(),
            guard: Some(session_guard),
            done: Some(done_tx),
        };
        match permit.worker.submit(job) {
            Ok(()) => {
                if permit.ephemeral {
                    // Wait for synthesis to finish, then join the ephemeral worker thread and
                    // drop its package leases BEFORE `tx` drops (closing the output stream).
                    let _ = done_rx.await;
                    drop(permit);
                }
                return;
            }
            Err(returned) => {
                guard = returned.guard;
                let worker = Arc::clone(&permit.worker);
                drop(permit);
                if let Some(cached) =
                    runtime.get_cached_worker::<SherpaTtsWorker>(scope, VoiceSlot::Tts, &fingerprint)
                    && Arc::ptr_eq(&cached, &worker)
                {
                    runtime.clear_cached_worker(scope, VoiceSlot::Tts);
                    runtime.mark_slot_resident(scope, VoiceSlot::Tts, false, None, None);
                }
                if attempt == 1 {
                    let _ = tx.send(Err(ModelError::Unavailable(
                        "sherpa TTS worker exited before synthesis started".into(),
                    )));
                    return;
                }
            }
        }
    }
}

/// Open a Sherpa-ONNX TTS synthesis session for the selected installed package.
pub fn open_sherpa_tts(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    safe_text: String,
    profile: TtsSynthesisRequest,
) -> Output<Pcm> {
    open_sherpa_tts_with_mode(runtime, scope, receipt, options, ctx, safe_text, profile, false)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn open_sherpa_tts_with_mode(
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
    receipt: InstalledPackageReceipt,
    options: BTreeMap<String, Value>,
    ctx: Ctx,
    safe_text: String,
    profile: TtsSynthesisRequest,
    ephemeral: bool,
) -> Output<Pcm> {
    if ctx.cancellation_token.is_cancelled() {
        return error_stream(ModelError::Cancelled);
    }
    let recipe = match resolve_tts_recipe(&receipt, &options) {
        Ok(recipe) => recipe,
        Err(error) => return error_stream(error),
    };
    for (label, path) in &recipe.required_files {
        if !path.is_file() {
            return error_stream(ModelError::Unavailable(format!(
                "sherpa TTS model file missing ({label}): {}",
                path.display()
            )));
        }
    }
    let sentences = split_short_sentences(&safe_text);
    if sentences.is_empty() {
        return error_stream(ModelError::Config(
            "sherpa TTS received empty text after sentence splitting".into(),
        ));
    }
    let context = format!("sherpa TTS '{}'", receipt.package.id);
    let speed = match opt_f64(&options, &["speed"]) {
        Ok(Some(value)) if value.is_finite() && value > 0.0 && value <= f32::MAX as f64 => {
            value as f32
        }
        Ok(Some(_)) => {
            return error_stream(ModelError::Config(format!(
                "{context}: option 'speed' must be a finite number > 0"
            )));
        }
        Ok(None) => 1.0,
        Err(error) => return error_stream(error),
    };
    let silence_scale = match opt_f64(&options, &["silenceScale", "silence_scale"]) {
        Ok(Some(value)) if value.is_finite() && value >= 0.0 && value <= f32::MAX as f64 => {
            value as f32
        }
        Ok(Some(_)) => {
            return error_stream(ModelError::Config(format!(
                "{context}: option 'silenceScale' must be a finite number >= 0"
            )));
        }
        Ok(None) => 0.2,
        Err(error) => return error_stream(error),
    };
    let preferred_sid = match initial_sid(&options, &profile) {
        Ok(sid) => sid,
        Err(error) => return error_stream(error),
    };
    let limit = output_sample_limit(&profile);
    let probed_voices = receipt
        .probed_capabilities
        .as_ref()
        .and_then(|caps| caps.voices.clone());
    let package_id = receipt.package.id.clone();
    let profile_voice = if profile.voice.trim().is_empty() {
        match opt_string(&options, &["voice"]) {
            Ok(value) => value.unwrap_or_default(),
            Err(error) => return error_stream(error),
        }
    } else {
        profile.voice.clone()
    };

    let package_refs = tts_package_refs(&receipt);
    let session_leases = match runtime.acquire_package_leases(&package_refs) {
        Ok(leases) => leases,
        Err(error) => return error_stream(ModelError::Unavailable(error.message)),
    };
    let guard = runtime.begin_lease_guard(scope, VoiceSlot::Tts, session_leases);
    let cancel = ctx.cancellation_token.child_token();
    let ctx_cancel = ctx.cancellation_token.clone();
    let deadline = ctx.deadline;
    let (tx, rx) = mpsc::unbounded_channel::<Result<Pcm, ModelError>>();
    let fingerprint = tts_fingerprint(&receipt, &options);
    let params = TtsJobParams {
        package_id,
        sentences,
        options,
        speed,
        silence_scale,
        preferred_sid,
        profile_voice,
        probed_voices,
        limit,
    };
    let driver_cancel = cancel.clone();
    tokio::spawn(async move {
        drive_tts_synthesis(
            runtime,
            scope,
            package_refs,
            fingerprint,
            recipe,
            params,
            tx,
            driver_cancel,
            guard,
            ephemeral,
        )
        .await;
    });
    event_stream(rx, ctx_cancel, deadline, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_sample_limit_zero_means_unlimited() {
        let mut profile = TtsSynthesisRequest::default();
        profile.max_audio_ms = 0;
        assert_eq!(output_sample_limit(&profile), None);
        profile.max_audio_ms = 30_000;
        assert_eq!(output_sample_limit(&profile), Some(720_000));
    }

    #[test]
    fn split_short_sentences_keeps_decimal_points_intact() {
        assert_eq!(
            split_short_sentences("圆周率约等于 3.14。真的吗？"),
            vec!["圆周率约等于 3.14。".to_owned(), "真的吗？".to_owned()]
        );
        assert!(split_short_sentences("   \n\t ").is_empty());
    }
}
