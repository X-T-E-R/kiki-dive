//! Wave 3-A2 contract tests for the Sherpa-ONNX ASR/TTS adapters.
//!
//! These tests are intentionally silent and never touch physical audio devices or real
//! model weights: they lock the pure config mapping, the utterance state machine, the
//! missing-file / cancellation failure contracts, and the public helper surface.
#![cfg(feature = "voice-hub")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, InputCapability, InstalledPackageReceipt, LayoutEntry, ModelCapabilities,
    OutputCapability, PackageOwnership, PackageRef, SetVoiceResidencyRequest, VerificationLevel,
    VoiceBinding, VoiceHostKind, VoiceResidencyAction, VoiceScope, VoiceSlot, VoiceSlotState,
};
use kiki_dive_contract::{TtsBackendKind, TtsResponseFormat};
use kiki_dive_runtime::config::{MemoryConfig, VoiceConfig};
use kiki_dive_runtime::control::ExecutionMode;
use kiki_dive_runtime::models::tts::TtsSynthesisRequest;
use kiki_dive_runtime::models::voice::receipts::{PackageLeaseLock, write_receipt_atomic};
use kiki_dive_runtime::models::voice::runtime::VoiceRuntime;
use kiki_dive_runtime::models::voice::sherpa_asr::{
    AsrBackend, AsrModelFamily, CAPTURE_SAMPLE_RATE, EndpointMode, SILERO_WINDOW_SAMPLES,
    UtteranceTracker, VadTuning, build_offline_recognizer_config, build_online_recognizer_config,
    build_vad_config, engine_probe as asr_probe, infer_asr_family, open_sherpa_asr,
    parse_endpoint_mode, resolve_silero_vad_path,
};
use kiki_dive_runtime::models::voice::sherpa_tts::{
    TtsBackend, TtsRecipeKind, build_offline_tts_config, engine_probe as tts_probe,
    load_ascii_lexicon_words, open_sherpa_tts, output_sample_limit, resolve_tts_recipe,
    rewrite_oov_english_words, split_short_sentences,
};
use kiki_dive_runtime::models::{Ctx, ModelError, Output, Pcm, SpeechEvent, SpeechRevision, UtteranceId};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

// ───────────────────────────── Test fixtures ─────────────────────────────

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "deskdive-sherpa-contract-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(&path, bytes).expect("write placeholder file");
        path
    }

    fn mkdir(&self, relative: &str) -> PathBuf {
        let path = self.path.join(relative);
        std::fs::create_dir_all(&path).expect("create placeholder dir");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn layout(entries: &[(&str, &str)]) -> BTreeMap<String, LayoutEntry> {
    entries
        .iter()
        .map(|(role, path)| ((*role).to_owned(), LayoutEntry::Single((*path).to_owned())))
        .collect()
}

fn layout_multi(entries: &[(&str, &[&str])]) -> BTreeMap<String, LayoutEntry> {
    entries
        .iter()
        .map(|(role, paths)| {
            (
                (*role).to_owned(),
                LayoutEntry::Multiple(paths.iter().map(|path| (*path).to_owned()).collect()),
            )
        })
        .collect()
}

fn opts(entries: &[(&str, Value)]) -> BTreeMap<String, Value> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn make_receipt(
    root: &Path,
    id: &str,
    name: &str,
    kind: CatalogEntryKind,
    layout: BTreeMap<String, LayoutEntry>,
    probed: Option<ModelCapabilities>,
) -> InstalledPackageReceipt {
    let package_key = id.replace(':', "-");
    InstalledPackageReceipt {
        package: PackageRef {
            id: id.to_owned(),
            revision: "r1".to_owned(),
            package_key,
            target: "windows-x64".to_owned(),
        },
        engine: "sherpa".to_owned(),
        kind,
        name: name.to_owned(),
        ownership: PackageOwnership::Managed,
        verification_level: VerificationLevel::UpstreamDigest,
        installed_at_ms: 0,
        root_path: root.to_string_lossy().into_owned(),
        total_bytes: 0,
        expanded_bytes: 0,
        files: Vec::new(),
        layout,
        dependencies: Vec::new(),
        runtime_ref: None,
        missing_runtime: false,
        source_summary: None,
        needs_relocate: false,
        pending_cleanup: false,
        probed_capabilities: probed,
    }
}

fn test_ctx() -> Ctx {
    Ctx {
        budget: None,
        memory: MemoryConfig::default(),
        execution_mode: ExecutionMode::default(),
        command_origin: None,
        session_id: "sherpa-contract".to_owned(),
        generation_id: 1,
        deadline: tokio::time::Instant::now() + Duration::from_secs(30),
        cancellation_token: CancellationToken::new(),
    }
}

fn test_runtime(dir: &TempDir) -> Arc<VoiceRuntime> {
    VoiceRuntime::new(
        dir.path().to_path_buf(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    )
}

fn xasr_layout() -> BTreeMap<String, LayoutEntry> {
    layout(&[
        ("encoder", "encoder.int8.onnx"),
        ("decoder", "decoder.onnx"),
        ("joiner", "joiner.int8.onnx"),
        ("tokens", "tokens.txt"),
        ("bpe", "bpe.model"),
    ])
}

fn xasr_receipt(root: &Path) -> InstalledPackageReceipt {
    make_receipt(
        root,
        "sherpa:x-asr-streaming-zh-en",
        "X-ASR Streaming 480ms",
        CatalogEntryKind::Asr,
        xasr_layout(),
        Some(ModelCapabilities {
            input: InputCapability::Online,
            output: OutputCapability::default(),
            voices: None,
            features: vec!["streaming".to_owned(), "punctuation".to_owned()],
            requires: vec![],
            options: None,
        }),
    )
}

fn base_tts_profile() -> TtsSynthesisRequest {
    TtsSynthesisRequest {
        backend: TtsBackendKind::VoiceHub,
        endpoint: None,
        model: "sherpa".to_owned(),
        voice: String::new(),
        format: TtsResponseFormat::Pcm,
        verified_pcm_24k_stream: true,
        max_audio_ms: 30_000,
        max_response_bytes: 2_097_152,
        local_only: true,
    }
}

// ───────────────────────────── Online X-ASR mapping ─────────────────────────────

#[test]
fn online_x_asr_maps_exact_layout_and_greedy_defaults() {
    let tmp = TempDir::new("online-defaults");
    let receipt = xasr_receipt(tmp.path());
    assert_eq!(
        infer_asr_family(&receipt, &BTreeMap::new()).unwrap(),
        AsrModelFamily::OnlineTransducer
    );

    let config = build_online_recognizer_config(&receipt, &BTreeMap::new()).unwrap();
    let transducer = &config.model_config.transducer;
    let encoder = transducer.encoder.as_deref().unwrap();
    let decoder = transducer.decoder.as_deref().unwrap();
    let joiner = transducer.joiner.as_deref().unwrap();

    assert!(encoder.ends_with("encoder.int8.onnx"), "encoder: {encoder}");
    assert!(decoder.ends_with("decoder.onnx"), "decoder: {decoder}");
    assert!(
        !decoder.contains("int8"),
        "X-ASR decoder must be decoder.onnx, not the missing int8 variant: {decoder}"
    );
    assert!(joiner.ends_with("joiner.int8.onnx"), "joiner: {joiner}");
    assert!(config
        .model_config
        .tokens
        .as_deref()
        .unwrap()
        .ends_with("tokens.txt"));
    // greedy_search never receives fake hotword switches or bpe vocab wiring.
    assert!(config.model_config.bpe_vocab.is_none());
    assert!(config.model_config.modeling_unit.is_none());

    assert_eq!(config.feat_config.sample_rate, 16_000);
    assert_eq!(config.model_config.provider.as_deref(), Some("cpu"));
    assert_eq!(config.model_config.num_threads, 2);
    assert!(!config.model_config.debug);

    assert_eq!(config.decoding_method.as_deref(), Some("greedy_search"));
    assert_eq!(config.max_active_paths, 4);
    assert!(
        config.enable_endpoint,
        "continuous mode lets the online endpoint cut utterances by default"
    );
    assert!((config.rule1_min_trailing_silence - 2.4).abs() < 1e-6);
    assert!((config.rule2_min_trailing_silence - 1.2).abs() < 1e-6);
    assert!((config.rule3_min_utterance_length - 20.0).abs() < 1e-6);
    assert!(config.rule1_min_trailing_silence > 0.0);
    assert!(config.rule2_min_trailing_silence > 0.0);
    assert!(config.rule3_min_utterance_length > 0.0);

    assert!(config.hotwords_file.is_none());
    assert!(config.hotwords_buf.is_none());
    assert_eq!(config.hotwords_score, 0.0);
    assert!(config.model_config.modeling_unit.is_none());
}

#[test]
fn online_x_asr_endpoint_mode_and_hotwords_contract() {
    let tmp = TempDir::new("online-options");
    let receipt = xasr_receipt(tmp.path());

    // endpointMode=silero disables the online endpoint rule.
    let silero = build_online_recognizer_config(&receipt, &opts(&[("endpointMode", json!("silero"))])).unwrap();
    assert!(!silero.enable_endpoint);
    assert_eq!(
        parse_endpoint_mode(&opts(&[("endpointMode", json!("silero"))])).unwrap(),
        EndpointMode::Silero
    );
    assert_eq!(parse_endpoint_mode(&BTreeMap::new()).unwrap(), EndpointMode::Online);
    assert_eq!(
        parse_endpoint_mode(&opts(&[("vadEndpoint", json!(true))])).unwrap(),
        EndpointMode::Silero
    );
    assert!(matches!(
        parse_endpoint_mode(&opts(&[("endpointMode", json!("bogus"))])),
        Err(ModelError::Config(message)) if message.contains("endpoint")
    ));

    // modified_beam_search + hotwordsFile -> hotwords_file, score 1.5, bpe modeling unit.
    let beam_file = opts(&[
        ("decodingMethod", json!("modified_beam_search")),
        ("hotwordsFile", json!("hotwords.txt")),
    ]);
    let cfg = build_online_recognizer_config(&receipt, &beam_file).unwrap();
    assert_eq!(cfg.decoding_method.as_deref(), Some("modified_beam_search"));
    let hotwords_file = cfg.hotwords_file.as_deref().unwrap();
    assert!(hotwords_file.ends_with("hotwords.txt"), "{hotwords_file}");
    assert!(cfg.hotwords_buf.is_none());
    assert_eq!(cfg.hotwords_score, 1.5);
    assert_eq!(cfg.model_config.modeling_unit.as_deref(), Some("bpe"));
    assert!(cfg
        .model_config
        .bpe_vocab
        .as_deref()
        .unwrap()
        .ends_with("bpe.model"));
    assert_eq!(cfg.max_active_paths, 4);

    // Inline hotwords array -> hotwords_buf with newline-separated words.
    let beam_inline = opts(&[
        ("decodingMethod", json!("modified_beam_search")),
        ("hotwords", json!(["小助手", "停止"])),
        ("hotwordsScore", json!(2.0)),
    ]);
    let cfg = build_online_recognizer_config(&receipt, &beam_inline).unwrap();
    assert!(cfg.hotwords_file.is_none());
    assert_eq!(cfg.hotwords_buf.as_deref(), Some("小助手\n停止".as_bytes()));
    assert_eq!(cfg.hotwords_score, 2.0);
    assert_eq!(cfg.model_config.modeling_unit.as_deref(), Some("bpe"));

    // greedy_search + hotwords request -> Config error.
    let greedy_hotwords = opts(&[("hotwordsFile", json!("hotwords.txt"))]);
    let error = build_online_recognizer_config(&receipt, &greedy_hotwords).unwrap_err();
    assert!(
        matches!(&error, ModelError::Config(message) if message.contains("modified_beam_search")),
        "unexpected error: {error:?}"
    );

    // greedy_search + only hotwordsScore -> Ok with no hotword fields injected.
    let greedy_score = opts(&[("hotwordsScore", json!(1.5))]);
    let cfg = build_online_recognizer_config(&receipt, &greedy_score).unwrap();
    assert_eq!(cfg.decoding_method.as_deref(), Some("greedy_search"));
    assert!(cfg.hotwords_file.is_none());
    assert!(cfg.hotwords_buf.is_none());
    assert_eq!(cfg.hotwords_score, 0.0);
    assert!(cfg.model_config.modeling_unit.is_none());

    // modified_beam_search + hotwords without any bpe/modeling unit -> Config error.
    let mut no_bpe = receipt.clone();
    no_bpe.layout.remove("bpe");
    let error = build_online_recognizer_config(&no_bpe, &beam_file).unwrap_err();
    assert!(
        matches!(&error, ModelError::Config(message) if message.contains("bpe") || message.contains("modelingUnit")),
        "unexpected error: {error:?}"
    );

    // Missing required role -> Config error naming the role.
    let mut missing_decoder = receipt.clone();
    missing_decoder.layout.remove("decoder");
    let error = build_online_recognizer_config(&missing_decoder, &BTreeMap::new()).unwrap_err();
    assert!(
        matches!(&error, ModelError::Config(message) if message.contains("decoder")),
        "unexpected error: {error:?}"
    );

    // Wrong option types -> Config error naming the option.
    let error = build_online_recognizer_config(&receipt, &opts(&[("numThreads", json!("many"))]))
        .unwrap_err();
    assert!(
        matches!(&error, ModelError::Config(message) if message.contains("numThreads")),
        "unexpected error: {error:?}"
    );

    // Explicit family override that does not match the builder direction.
    let error = build_online_recognizer_config(&receipt, &opts(&[("family", json!("whisper"))]))
        .unwrap_err();
    assert!(matches!(error, ModelError::Config(_)), "unexpected error: {error:?}");
}

// ───────────────────────────── Offline mapping ─────────────────────────────

#[test]
fn offline_sense_voice_and_paraformer_configs() {
    let tmp = TempDir::new("offline-sv");
    let root = tmp.mkdir("sensevoice");
    let receipt = make_receipt(
        &root,
        "sherpa:sense-voice-small",
        "SenseVoice Small",
        CatalogEntryKind::Asr,
        layout(&[("model", "model.int8.onnx"), ("tokens", "tokens.txt")]),
        None,
    );
    assert_eq!(
        infer_asr_family(&receipt, &BTreeMap::new()).unwrap(),
        AsrModelFamily::SenseVoice
    );

    let config = build_offline_recognizer_config(&receipt, &BTreeMap::new()).unwrap();
    let sense_voice = &config.model_config.sense_voice;
    assert!(sense_voice
        .model
        .as_deref()
        .unwrap()
        .ends_with("model.int8.onnx"));
    assert_eq!(sense_voice.language.as_deref(), Some("auto"));
    assert!(sense_voice.use_itn);
    assert!(config
        .model_config
        .tokens
        .as_deref()
        .unwrap()
        .ends_with("tokens.txt"));
    assert!(config.model_config.paraformer.model.is_none());
    assert!(config.model_config.transducer.encoder.is_none());
    assert!(config.model_config.whisper.encoder.is_none());
    assert!(config.model_config.canary.encoder.is_none());
    assert!(config.model_config.moonshine.encoder.is_none());

    let overridden =
        build_offline_recognizer_config(&receipt, &opts(&[("language", json!("zh")), ("useItn", json!(false))]))
            .unwrap();
    assert_eq!(
        overridden.model_config.sense_voice.language.as_deref(),
        Some("zh")
    );
    assert!(!overridden.model_config.sense_voice.use_itn);

    // Paraformer (single-graph offline export).
    let para_root = tmp.mkdir("paraformer");
    let paraformer = make_receipt(
        &para_root,
        "sherpa:paraformer-zh",
        "Paraformer Zh",
        CatalogEntryKind::Asr,
        layout(&[("model", "model.int8.onnx"), ("tokens", "tokens.txt")]),
        None,
    );
    assert_eq!(
        infer_asr_family(&paraformer, &BTreeMap::new()).unwrap(),
        AsrModelFamily::Paraformer
    );
    let config = build_offline_recognizer_config(&paraformer, &BTreeMap::new()).unwrap();
    assert!(config
        .model_config
        .paraformer
        .model
        .as_deref()
        .unwrap()
        .ends_with("model.int8.onnx"));
    assert!(config.model_config.sense_voice.model.is_none());

    // A layout with encoder/decoder/tokens but no distinctive name is ambiguous -> Config error.
    let ambiguous = make_receipt(
        &para_root,
        "sherpa:mystery-model",
        "Mystery Model",
        CatalogEntryKind::Asr,
        layout(&[
            ("encoder", "encoder.onnx"),
            ("decoder", "decoder.onnx"),
            ("tokens", "tokens.txt"),
        ]),
        None,
    );
    let error = infer_asr_family(&ambiguous, &BTreeMap::new()).unwrap_err();
    assert!(
        matches!(&error, ModelError::Config(message) if message.contains("family")),
        "unexpected error: {error:?}"
    );
    // Explicit family resolves the ambiguity.
    let resolved = infer_asr_family(&ambiguous, &opts(&[("family", json!("whisper"))])).unwrap();
    assert_eq!(resolved, AsrModelFamily::Whisper);
}

#[test]
fn offline_moonshine_v1_and_v2_layouts() {
    let tmp = TempDir::new("offline-moonshine");
    let v2_root = tmp.mkdir("v2");
    let v2 = make_receipt(
        &v2_root,
        "sherpa:moonshine-base-en",
        "Moonshine Base En",
        CatalogEntryKind::Asr,
        layout(&[
            ("encoder", "encoder.onnx"),
            ("merged_decoder", "decoder.onnx"),
            ("tokens", "tokens.txt"),
        ]),
        None,
    );
    assert_eq!(
        infer_asr_family(&v2, &BTreeMap::new()).unwrap(),
        AsrModelFamily::Moonshine
    );
    let config = build_offline_recognizer_config(&v2, &BTreeMap::new()).unwrap();
    let moonshine = &config.model_config.moonshine;
    assert!(moonshine.encoder.as_deref().unwrap().ends_with("encoder.onnx"));
    assert!(moonshine
        .merged_decoder
        .as_deref()
        .unwrap()
        .ends_with("decoder.onnx"));
    assert!(moonshine.preprocessor.is_none());
    assert!(moonshine.uncached_decoder.is_none());
    assert!(moonshine.cached_decoder.is_none());

    let v1_root = tmp.mkdir("v1");
    let v1 = make_receipt(
        &v1_root,
        "sherpa:moonshine-tiny-en",
        "Moonshine Tiny En",
        CatalogEntryKind::Asr,
        layout(&[
            ("preprocessor", "preprocess.onnx"),
            ("encoder", "encode.int8.onnx"),
            ("uncached_decoder", "uncached_decode.int8.onnx"),
            ("cached_decoder", "cached_decode.int8.onnx"),
            ("tokens", "tokens.txt"),
        ]),
        None,
    );
    let config = build_offline_recognizer_config(&v1, &BTreeMap::new()).unwrap();
    let moonshine = &config.model_config.moonshine;
    assert!(moonshine
        .preprocessor
        .as_deref()
        .unwrap()
        .ends_with("preprocess.onnx"));
    assert!(moonshine
        .encoder
        .as_deref()
        .unwrap()
        .ends_with("encode.int8.onnx"));
    assert!(moonshine
        .uncached_decoder
        .as_deref()
        .unwrap()
        .ends_with("uncached_decode.int8.onnx"));
    assert!(moonshine
        .cached_decoder
        .as_deref()
        .unwrap()
        .ends_with("cached_decode.int8.onnx"));
    assert!(moonshine.merged_decoder.is_none());
}

#[test]
fn offline_whisper_parakeet_and_canary_configs() {
    let tmp = TempDir::new("offline-more");

    // Whisper
    let whisper_root = tmp.mkdir("whisper");
    let whisper = make_receipt(
        &whisper_root,
        "sherpa:whisper-small",
        "Whisper Small",
        CatalogEntryKind::Asr,
        layout(&[
            ("encoder", "tiny.en-encoder.int8.onnx"),
            ("decoder", "tiny.en-decoder.int8.onnx"),
            ("tokens", "tiny.en-tokens.txt"),
        ]),
        None,
    );
    assert_eq!(
        infer_asr_family(&whisper, &BTreeMap::new()).unwrap(),
        AsrModelFamily::Whisper
    );
    let config = build_offline_recognizer_config(&whisper, &BTreeMap::new()).unwrap();
    let w = &config.model_config.whisper;
    assert!(w.encoder.as_deref().unwrap().ends_with("tiny.en-encoder.int8.onnx"));
    assert!(w.decoder.as_deref().unwrap().ends_with("tiny.en-decoder.int8.onnx"));
    assert_eq!(w.language.as_deref(), Some(""));
    assert_eq!(w.task.as_deref(), Some("transcribe"));
    assert_eq!(w.tail_paddings, 0);
    assert!(!w.enable_token_timestamps);
    assert!(!w.enable_segment_timestamps);

    // Parakeet transducer
    let parakeet_root = tmp.mkdir("parakeet");
    let parakeet = make_receipt(
        &parakeet_root,
        "sherpa:parakeet-tdt-0.6b-v2",
        "Parakeet TDT 0.6B",
        CatalogEntryKind::Asr,
        layout(&[
            ("encoder", "encoder.int8.onnx"),
            ("decoder", "decoder.int8.onnx"),
            ("joiner", "joiner.int8.onnx"),
            ("tokens", "tokens.txt"),
        ]),
        Some(ModelCapabilities {
            input: InputCapability::Segment,
            output: OutputCapability::default(),
            voices: None,
            features: vec![],
            requires: vec![],
            options: None,
        }),
    );
    assert_eq!(
        infer_asr_family(&parakeet, &BTreeMap::new()).unwrap(),
        AsrModelFamily::ParakeetTransducer
    );
    let config = build_offline_recognizer_config(&parakeet, &BTreeMap::new()).unwrap();
    assert!(config
        .model_config
        .transducer
        .encoder
        .as_deref()
        .unwrap()
        .ends_with("encoder.int8.onnx"));
    assert!(config
        .model_config
        .transducer
        .decoder
        .as_deref()
        .unwrap()
        .ends_with("decoder.int8.onnx"));
    assert!(config
        .model_config
        .transducer
        .joiner
        .as_deref()
        .unwrap()
        .ends_with("joiner.int8.onnx"));
    assert_eq!(
        config.model_config.model_type.as_deref(),
        Some("nemo_transducer")
    );

    // Canary
    let canary_root = tmp.mkdir("canary");
    let canary = make_receipt(
        &canary_root,
        "sherpa:canary-180m-flash",
        "Canary 180M Flash",
        CatalogEntryKind::Asr,
        layout(&[
            ("encoder", "encoder.int8.onnx"),
            ("decoder", "decoder.int8.onnx"),
            ("tokens", "tokens.txt"),
        ]),
        None,
    );
    assert_eq!(
        infer_asr_family(&canary, &BTreeMap::new()).unwrap(),
        AsrModelFamily::Canary
    );
    let config = build_offline_recognizer_config(&canary, &BTreeMap::new()).unwrap();
    let c = &config.model_config.canary;
    assert!(c.encoder.as_deref().unwrap().ends_with("encoder.int8.onnx"));
    assert!(c.decoder.as_deref().unwrap().ends_with("decoder.int8.onnx"));
    assert_eq!(c.src_lang.as_deref(), Some("en"));
    assert_eq!(c.tgt_lang.as_deref(), Some("en"));
    assert!(c.use_pnc);

    // Offline modified_beam_search is rejected for non-transducer families.
    let error = build_offline_recognizer_config(
        &canary,
        &opts(&[("decodingMethod", json!("modified_beam_search"))]),
    )
    .unwrap_err();
    assert!(
        matches!(&error, ModelError::Config(message) if message.contains("modified_beam_search")),
        "unexpected error: {error:?}"
    );
}

// ───────────────────────────── VAD config ─────────────────────────────

#[test]
fn vad_config_tracks_capture_policy_and_window_contract() {
    let default = VadTuning::default();
    assert!((default.threshold - 0.5).abs() < 1e-6);
    assert!((default.min_speech_duration - 0.1).abs() < 1e-6);
    assert!((default.min_silence_duration - 0.6).abs() < 1e-6);
    assert!((default.max_speech_duration - 20.0).abs() < 1e-6);
    assert_eq!(default.window_size, 512);
    assert_eq!(default.sample_rate, 16_000);
    assert_eq!(default.num_threads, 1);
    assert_eq!(default.provider.as_deref(), Some("cpu"));
    assert!(!default.debug);

    // CapturePolicy: minimum = 100 ms -> 1600 samples, silence = 600 ms -> 9600 samples.
    let tuning = VadTuning::for_capture(1600, 9600, &BTreeMap::new()).unwrap();
    assert!((tuning.min_speech_duration - 0.1).abs() < 1e-4);
    assert!((tuning.min_silence_duration - 0.6).abs() < 1e-4);
    assert_eq!(tuning.window_size, SILERO_WINDOW_SAMPLES as i32);
    assert_eq!(tuning.window_size, 512);
    assert_eq!(tuning.sample_rate, CAPTURE_SAMPLE_RATE);

    // Direct open without a capture policy falls back to options or 100/600 ms defaults.
    let fallback = VadTuning::for_capture(0, 0, &BTreeMap::new()).unwrap();
    assert!((fallback.min_speech_duration - 0.1).abs() < 1e-4);
    assert!((fallback.min_silence_duration - 0.6).abs() < 1e-4);
    let overridden = VadTuning::for_capture(
        0,
        0,
        &opts(&[("minSpeechMs", json!(250)), ("minSilenceMs", json!(800)), ("vadThreshold", json!(0.42))]),
    )
    .unwrap();
    assert!((overridden.min_speech_duration - 0.25).abs() < 1e-4);
    assert!((overridden.min_silence_duration - 0.8).abs() < 1e-4);
    assert!((overridden.threshold - 0.42).abs() < 1e-4);

    // Policy sample counts win over options when present.
    let policy_wins = VadTuning::for_capture(
        1600,
        9600,
        &opts(&[("minSpeechMs", json!(999)), ("minSilenceMs", json!(999))]),
    )
    .unwrap();
    assert!((policy_wins.min_speech_duration - 0.1).abs() < 1e-4);
    assert!((policy_wins.min_silence_duration - 0.6).abs() < 1e-4);

    // Invalid threshold is rejected as Config.
    let error = VadTuning::for_capture(1600, 9600, &opts(&[("vadThreshold", json!(1.5))])).unwrap_err();
    assert!(matches!(error, ModelError::Config(_)), "unexpected error: {error:?}");

    let vad_config = build_vad_config(Path::new("C:/models/silero_vad.onnx"), &tuning);
    assert_eq!(
        vad_config.silero_vad.model.as_deref(),
        Some("C:/models/silero_vad.onnx")
    );
    let model_path = vad_config.silero_vad.model.as_deref().unwrap();
    assert!(model_path.ends_with("silero_vad.onnx"), "{model_path}");
    assert!((vad_config.silero_vad.threshold - 0.5).abs() < 1e-6);
    assert!((vad_config.silero_vad.min_speech_duration - 0.1).abs() < 1e-4);
    assert!((vad_config.silero_vad.min_silence_duration - 0.6).abs() < 1e-4);
    assert_eq!(vad_config.silero_vad.window_size, 512);
    assert_eq!(vad_config.sample_rate, 16_000);
    assert_eq!(vad_config.num_threads, 1);
    assert_eq!(vad_config.provider.as_deref(), Some("cpu"));
    assert!(!vad_config.debug);
}

// ───────────────────────────── Utterance state machine ─────────────────────────────

fn collect_no_emergency_stop(events: &[SpeechEvent]) {
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SpeechEvent::EmergencyStop)),
        "ASR adapter must never emit EmergencyStop: {events:?}"
    );
}

#[test]
fn utterance_tracker_orders_preview_after_onset_and_dedups() {
    let mut tracker = UtteranceTracker::new();
    assert_eq!(tracker.current_utterance(), None);
    assert_eq!(tracker.current_revision(), SpeechRevision(0));
    assert!(!tracker.is_started());
    assert!(!tracker.any_final());

    // Partials before the VAD onset are buffered, never emitted ahead of SpeechStarted.
    assert!(tracker.on_partial("你").is_empty());
    assert!(tracker.on_partial("你好").is_empty());
    assert_eq!(tracker.current_utterance(), Some(UtteranceId(1)));
    assert!(!tracker.is_started());
    assert_eq!(tracker.current_revision(), SpeechRevision(0));

    let onset = tracker.on_speech_onset();
    assert_eq!(
        onset,
        vec![SpeechEvent::SpeechStarted, SpeechEvent::Partial("你好".to_owned())]
    );
    collect_no_emergency_stop(&onset);
    assert!(tracker.is_started());
    assert_eq!(tracker.current_revision(), SpeechRevision(1));

    // A repeated onset does not duplicate SpeechStarted, and identical partials are deduped.
    assert!(tracker.on_speech_onset().is_empty());
    assert!(tracker.on_partial("你好").is_empty());
    assert_eq!(tracker.current_revision(), SpeechRevision(1));

    // Partial revisions increase monotonically with each new preview.
    assert_eq!(
        tracker.on_partial("你好，世界"),
        vec![SpeechEvent::Partial("你好，世界".to_owned())]
    );
    assert_eq!(tracker.current_revision(), SpeechRevision(2));

    // Exactly one Final; the utterance is closed and release is noted.
    let commit = tracker.on_final("你好，世界。");
    assert_eq!(commit, vec![SpeechEvent::Final("你好，世界。".to_owned())]);
    collect_no_emergency_stop(&commit);
    assert!(tracker.any_final());
    assert_eq!(tracker.current_utterance(), None);
    assert_eq!(tracker.current_revision(), SpeechRevision(0));
    assert!(!tracker.is_started());

    // EOF after a committed Final never emits a trailing SpeechEnded.
    assert!(tracker.on_eof("").is_empty());
    assert!(tracker.on_eof("").is_empty());
}

#[test]
fn utterance_tracker_empty_speech_and_multi_utterance_sequence() {
    // Pure silence: SpeechEnded once at EOF, then nothing.
    let mut silent = UtteranceTracker::new();
    assert_eq!(silent.on_eof(""), vec![SpeechEvent::SpeechEnded]);
    assert!(silent.on_eof("").is_empty());
    assert!(!silent.any_final());

    // Onset followed by an empty boundary: SpeechEnded only, no Final.
    let mut empty_utterance = UtteranceTracker::new();
    assert_eq!(empty_utterance.on_speech_onset(), vec![SpeechEvent::SpeechStarted]);
    assert_eq!(empty_utterance.on_final(""), vec![SpeechEvent::SpeechEnded]);
    assert!(empty_utterance.on_eof("").is_empty());
    assert!(!empty_utterance.any_final());

    // Barge-in speech ("停") never produces EmergencyStop; two utterances get distinct ids
    // and each new utterance resets its partial revision counter.
    let mut tracker = UtteranceTracker::new();
    let mut all = Vec::new();
    all.extend(tracker.on_speech_onset());
    all.extend(tracker.on_partial("打开"));
    all.extend(tracker.on_partial("打开设置"));
    assert_eq!(tracker.current_utterance(), Some(UtteranceId(1)));
    assert_eq!(tracker.current_revision(), SpeechRevision(2));
    all.extend(tracker.on_final("打开设置。"));
    all.extend(tracker.on_eof(""));
    assert_eq!(tracker.current_utterance(), None);

    all.extend(tracker.on_speech_onset());
    all.extend(tracker.on_partial("停"));
    assert_eq!(tracker.current_utterance(), Some(UtteranceId(2)));
    assert_eq!(tracker.current_revision(), SpeechRevision(1));
    all.extend(tracker.on_partial("停止。"));
    assert_eq!(tracker.current_revision(), SpeechRevision(2));
    all.extend(tracker.on_eof("停止。"));
    all.extend(tracker.on_eof(""));
    collect_no_emergency_stop(&all);

    let finals: Vec<&str> = all
        .iter()
        .filter_map(|event| match event {
            SpeechEvent::Final(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(finals, vec!["打开设置。", "停止。"]);
    // After the first Final, no SpeechEnded may appear (it would cancel the in-flight check).
    let first_final_index = all
        .iter()
        .position(|event| matches!(event, SpeechEvent::Final(_)))
        .unwrap();
    assert!(
        !all[first_final_index + 1..]
            .iter()
            .any(|event| matches!(event, SpeechEvent::SpeechEnded)),
        "SpeechEnded must never follow a valid Final: {all:?}"
    );
}

// ───────────────────────────── Silero VAD resolution ─────────────────────────────

#[test]
fn silero_vad_resolution_self_contained_and_dependency() {
    let tmp = TempDir::new("silero");
    let config_dir = tmp.path().join("config");

    // Self-contained package with a dedicated silero_vad role.
    let self_root = tmp.mkdir("self");
    tmp.write("self/silero_vad.onnx", b"vad");
    let self_receipt = make_receipt(
        &self_root,
        "sherpa:sense-voice-small",
        "SenseVoice Small",
        CatalogEntryKind::Asr,
        layout(&[
            ("model", "model.int8.onnx"),
            ("tokens", "tokens.txt"),
            ("silero_vad", "silero_vad.onnx"),
        ]),
        None,
    );
    let resolved = resolve_silero_vad_path(&self_receipt, &config_dir).unwrap();
    assert_eq!(resolved, self_root.join("silero_vad.onnx"));

    // Self-contained package whose silero_vad file is missing -> Unavailable.
    let broken_root = tmp.mkdir("broken");
    let broken_receipt = make_receipt(
        &broken_root,
        "sherpa:sense-voice-small",
        "SenseVoice Small",
        CatalogEntryKind::Asr,
        layout(&[
            ("model", "model.int8.onnx"),
            ("tokens", "tokens.txt"),
            ("silero_vad", "silero_vad.onnx"),
        ]),
        None,
    );
    let error = resolve_silero_vad_path(&broken_receipt, &config_dir).unwrap_err();
    assert!(
        matches!(&error, ModelError::Unavailable(message) if message.contains("silero_vad.onnx")),
        "unexpected error: {error:?}"
    );

    // Dependency receipt (sherpa:silero-vad) provides the VAD model.
    let vad_root = tmp.mkdir("dep-vad");
    let vad_file = tmp.write("dep-vad/silero_vad.onnx", b"vad");
    let vad_receipt = make_receipt(
        &vad_root,
        "sherpa:silero-vad",
        "Silero VAD",
        CatalogEntryKind::Asset,
        layout(&[("model", "silero_vad.onnx")]),
        None,
    );
    write_receipt_atomic(&config_dir, &vad_receipt).unwrap();
    let mut parent = xasr_receipt(tmp.path());
    parent.dependencies.push(vad_receipt.package.clone());
    let resolved = resolve_silero_vad_path(&parent, &config_dir).unwrap();
    assert_eq!(resolved, vad_file);

    // Parent with no silero source at all -> Unavailable mentioning silero_vad.onnx.
    let orphan = xasr_receipt(tmp.path());
    let error = resolve_silero_vad_path(&orphan, &config_dir).unwrap_err();
    assert!(
        matches!(&error, ModelError::Unavailable(message) if message.contains("silero_vad.onnx")),
        "unexpected error: {error:?}"
    );

    // Dependency declared but its receipt is not installed -> Unavailable with detail.
    let mut missing_dep = xasr_receipt(tmp.path());
    let mut absent = vad_receipt.package.clone();
    absent.revision = "not-installed".to_owned();
    missing_dep.dependencies.push(absent);
    let error = resolve_silero_vad_path(&missing_dep, &config_dir).unwrap_err();
    assert!(
        matches!(&error, ModelError::Unavailable(message) if message.contains("sherpa:silero-vad")),
        "unexpected error: {error:?}"
    );
}

// ───────────────────────────── ASR failure contracts ─────────────────────────────

#[tokio::test]
async fn open_sherpa_asr_reports_missing_files_and_cancellation() {
    let tmp = TempDir::new("asr-open");
    let runtime = test_runtime(&tmp);

    // Missing model files -> Unavailable naming the file; no native engine is created.
    let hw_root = tmp.mkdir("hw");
    let receipt = xasr_receipt(&hw_root);
    let mut out = open_sherpa_asr(
        Arc::clone(&runtime),
        VoiceScope::All,
        receipt,
        VoiceBinding::Disabled,
        BTreeMap::new(),
        test_ctx(),
        stream::empty().boxed(),
    );
    let first = out.next().await;
    match first {
        Some(Err(ModelError::Unavailable(message))) => {
            assert!(message.contains("encoder.int8.onnx"), "{message}");
        }
        other => panic!("expected Unavailable for missing encoder, got {other:?}"),
    }

    // Pre-cancelled context -> Cancelled before any preparation.
    let ctx = test_ctx();
    ctx.cancellation_token.cancel();
    let mut out = open_sherpa_asr(
        Arc::clone(&runtime),
        VoiceScope::All,
        xasr_receipt(&hw_root),
        VoiceBinding::Disabled,
        BTreeMap::new(),
        ctx,
        stream::empty().boxed(),
    );
    match out.next().await {
        Some(Err(ModelError::Cancelled)) => {}
        other => panic!("expected Cancelled, got {other:?}"),
    }

    // Model files present but no Silero VAD dependency -> Unavailable mentioning silero_vad.onnx.
    let files_root = tmp.mkdir("files");
    tmp.write("files/encoder.int8.onnx", b"stub");
    tmp.write("files/decoder.onnx", b"stub");
    tmp.write("files/joiner.int8.onnx", b"stub");
    tmp.write("files/tokens.txt", b"stub");
    tmp.write("files/bpe.model", b"stub");
    let receipt = xasr_receipt(&files_root);
    let mut out = open_sherpa_asr(
        Arc::clone(&runtime),
        VoiceScope::All,
        receipt,
        VoiceBinding::Disabled,
        BTreeMap::new(),
        test_ctx(),
        stream::empty().boxed(),
    );
    match out.next().await {
        Some(Err(ModelError::Unavailable(message))) => {
            assert!(message.contains("silero_vad.onnx"), "{message}");
        }
        other => panic!("expected Unavailable for missing silero VAD, got {other:?}"),
    }
}

// ───────────────────────────── TTS recipe mapping ─────────────────────────────

fn fst_basenames(config: &sherpa_onnx::OfflineTtsConfig) -> Vec<String> {
    config
        .rule_fsts
        .as_deref()
        .map(|joined| {
            joined
                .split(',')
                .map(|path| {
                    Path::new(path)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(path)
                        .to_owned()
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn tts_recipe_builders_map_melo_kokoro_piper() {
    let tmp = TempDir::new("tts-recipes");

    // ── MeloTTS: model + tokens + single lexicon + rule_fsts (comma-separated). ──
    let melo_root = tmp.mkdir("melo");
    let melo = make_receipt(
        &melo_root,
        "sherpa:melo-tts-zh",
        "MeloTTS Zh",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "vits-icefall-zh.onnx"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon.txt"),
            ("rule_fsts", "phone.fst,date.fst,number.fst,new_heteronym.fst"),
        ]),
        None,
    );
    let recipe = resolve_tts_recipe(&melo, &BTreeMap::new()).unwrap();
    assert_eq!(recipe.kind, TtsRecipeKind::MeloVits);
    let config = build_offline_tts_config(&melo, &BTreeMap::new()).unwrap();
    let vits = &config.model.vits;
    assert!(vits.model.as_deref().unwrap().ends_with("vits-icefall-zh.onnx"));
    assert!(vits.tokens.as_deref().unwrap().ends_with("tokens.txt"));
    let lexicon = vits.lexicon.as_deref().unwrap();
    assert!(
        !lexicon.contains(','),
        "VITS validates one lexicon file path, never a comma list: {lexicon}"
    );
    assert!(lexicon.ends_with("lexicon.txt"), "{lexicon}");
    assert_eq!(vits.noise_scale, 0.667);
    assert_eq!(vits.noise_scale_w, 0.8);
    assert_eq!(vits.length_scale, 1.0);
    assert!(vits.data_dir.is_none());
    assert!(vits.dict_dir.is_none());
    assert!(config.model.kokoro.model.is_none());
    assert_eq!(config.model.num_threads, 2);
    assert_eq!(config.model.provider.as_deref(), Some("cpu"));
    assert!(!config.model.debug);
    assert_eq!(
        fst_basenames(&config),
        vec!["phone.fst", "date.fst", "number.fst", "new_heteronym.fst"]
    );
    let labels: Vec<&str> = recipe.required_files.iter().map(|(label, _)| label.as_str()).collect();
    assert!(labels.contains(&"model"));
    assert!(labels.contains(&"tokens"));
    assert!(labels.contains(&"lexicon"));
    assert!(labels.contains(&"rule_fsts[0]"));
    assert!(labels.contains(&"rule_fsts[3]"));

    // Multiple lexicon roles are ambiguous for VITS: rejected unless option `lexicon` picks one.
    let multi_lex_root = tmp.mkdir("melo-multi-lex");
    let multi_lex = make_receipt(
        &multi_lex_root,
        "sherpa:melo-tts-zh",
        "MeloTTS Zh",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "model.onnx"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon_zh.txt"),
            ("lexicon_en", "lexicon_en.txt"),
        ]),
        None,
    );
    let error = build_offline_tts_config(&multi_lex, &BTreeMap::new()).unwrap_err();
    assert!(
        matches!(&error, ModelError::Config(message) if message.contains("single lexicon") && message.contains("lexicon")),
        "unexpected error: {error:?}"
    );
    let chosen = build_offline_tts_config(&multi_lex, &opts(&[("lexicon", json!("lexicon_en.txt"))])).unwrap();
    let lexicon = chosen.model.vits.lexicon.as_deref().unwrap();
    assert!(!lexicon.contains(','), "{lexicon}");
    assert!(lexicon.ends_with("lexicon_en.txt"), "{lexicon}");

    // Rule FST fallback from individual role names, normalized to canonical order.
    let role_root = tmp.mkdir("melo-roles");
    let role_receipt = make_receipt(
        &role_root,
        "sherpa:melo-tts-zh",
        "MeloTTS Zh",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "model.onnx"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon.txt"),
            ("new_heteronym", "new_heteronym.fst"),
            ("number", "number.fst"),
            ("date", "date.fst"),
            ("phone", "phone.fst"),
            ("extra", "custom.fst"),
        ]),
        None,
    );
    let config = build_offline_tts_config(&role_receipt, &BTreeMap::new()).unwrap();
    assert_eq!(
        fst_basenames(&config),
        vec![
            "phone.fst",
            "date.fst",
            "number.fst",
            "new_heteronym.fst",
            "custom.fst"
        ]
    );

    // ── Kokoro v1.1-zh: kokoro model + voices + tokens + multiple lexicons. ──
    let kokoro_root = tmp.mkdir("kokoro");
    let kokoro = make_receipt(
        &kokoro_root,
        "sherpa:kokoro-v1.1-zh",
        "Kokoro v1.1 Zh",
        CatalogEntryKind::Tts,
        layout_multi(&[
            ("model", &["kokoro.onnx"]),
            ("voices", &["voices.bin"]),
            ("tokens", &["tokens.txt"]),
            ("lexicon", &["lexicon_zh.txt"]),
            ("lexicon_en", &["lexicon_en.txt"]),
            ("rule_fsts", &["phone.fst", "date.fst"]),
            ("rule_fars", &["fars.txt"]),
        ]),
        None,
    );
    let recipe = resolve_tts_recipe(&kokoro, &opts(&[("lang", json!("zh"))])).unwrap();
    assert_eq!(recipe.kind, TtsRecipeKind::Kokoro);
    assert_eq!(recipe.lang_hint.as_deref(), Some("zh"));
    let config = recipe.config.clone();
    let k = &config.model.kokoro;
    assert!(k.model.as_deref().unwrap().ends_with("kokoro.onnx"));
    assert!(k.voices.as_deref().unwrap().ends_with("voices.bin"));
    assert!(k.tokens.as_deref().unwrap().ends_with("tokens.txt"));
    assert_eq!(k.length_scale, 1.0);
    assert!(k.data_dir.is_none());
    assert!(k.dict_dir.is_none());
    assert_eq!(k.lang.as_deref(), Some("zh"));
    let lexicon = k.lexicon.as_deref().unwrap();
    let parts: Vec<&str> = lexicon.split(',').collect();
    assert_eq!(parts.len(), 2, "{lexicon}");
    assert!(parts[0].ends_with("lexicon_zh.txt"), "{lexicon}");
    assert!(parts[1].ends_with("lexicon_en.txt"), "{lexicon}");
    assert!(config.model.vits.model.is_none());
    assert_eq!(fst_basenames(&config), vec!["phone.fst", "date.fst"]);
    let labels: Vec<&str> = recipe.required_files.iter().map(|(label, _)| label.as_str()).collect();
    assert!(labels.contains(&"voices"));
    assert!(labels.contains(&"lexicon[0]"));
    assert!(labels.contains(&"lexicon[1]"));

    // Without an explicit lang option Kokoro keeps `lang = None` (engine default).
    let config = build_offline_tts_config(&kokoro, &BTreeMap::new()).unwrap();
    assert!(config.model.kokoro.lang.is_none());

    // Layout-shape inference: voices role implies Kokoro even with a neutral name.
    let neutral = make_receipt(
        &kokoro_root,
        "sherpa:zh-tts-v2",
        "Multilingual TTS",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "model.onnx"),
            ("voices", "voices.bin"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon.txt"),
        ]),
        None,
    );
    assert_eq!(
        resolve_tts_recipe(&neutral, &BTreeMap::new()).unwrap().kind,
        TtsRecipeKind::Kokoro
    );

    // ── Piper: zero-GPL lexicon-backed VITS (model + tokens + single lexicon + rule FSTs). ──
    let piper_root = tmp.mkdir("piper-chaowen");
    let piper = make_receipt(
        &piper_root,
        "sherpa:piper-zh_CN-chaowen-medium",
        "Piper Zh Chaowen",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "zh_CN-chaowen-medium.onnx"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon.txt"),
            ("phone", "phone.fst"),
            ("date", "date.fst"),
            ("number", "number.fst"),
        ]),
        None,
    );
    let recipe = resolve_tts_recipe(&piper, &opts(&[("lang", json!("zh"))])).unwrap();
    assert_eq!(recipe.kind, TtsRecipeKind::Piper);
    assert_eq!(recipe.lang_hint.as_deref(), Some("zh"));
    let config = recipe.config;
    let vits = &config.model.vits;
    assert!(vits.model.as_deref().unwrap().ends_with("zh_CN-chaowen-medium.onnx"));
    assert!(vits.tokens.as_deref().unwrap().ends_with("tokens.txt"));
    let piper_lex = vits.lexicon.as_deref().unwrap();
    assert!(!piper_lex.contains(','), "Piper VITS takes one lexicon path: {piper_lex}");
    assert!(piper_lex.ends_with("lexicon.txt"), "{piper_lex}");
    assert!(vits.data_dir.is_none());
    assert!(vits.dict_dir.is_none());
    assert_eq!(vits.noise_scale, 0.667);
    assert_eq!(vits.noise_scale_w, 0.8);
    assert_eq!(vits.length_scale, 1.0);
    assert!(config.model.kokoro.model.is_none());
    assert_eq!(fst_basenames(&config), vec!["phone.fst", "date.fst", "number.fst"]);
    let labels: Vec<&str> = recipe.required_files.iter().map(|(label, _)| label.as_str()).collect();
    assert!(labels.contains(&"model"));
    assert!(labels.contains(&"tokens"));
    assert!(labels.contains(&"lexicon"));
    assert!(labels.contains(&"rule_fsts[0]"));

    // Lexicon-backed English Piper accepts a single lexicon selected via option when multiple exist.
    let piper_en_root = tmp.mkdir("piper-en-lex");
    let piper_en = make_receipt(
        &piper_en_root,
        "sherpa:piper-en-lessac",
        "Piper En Lessac",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "en_US-lessac-medium.onnx"),
            ("tokens", "tokens.txt"),
            ("lexicon_en_us", "lexicon-en-us.txt"),
            ("lexicon_en_gb", "lexicon-en-gb.txt"),
            ("rule_fsts", "english_tn.fst"),
        ]),
        None,
    );
    let multi_err = resolve_tts_recipe(&piper_en, &BTreeMap::new()).unwrap_err();
    assert!(
        matches!(&multi_err, ModelError::Config(msg) if msg.contains("single lexicon")),
        "unexpected error: {multi_err:?}"
    );
    let recipe = resolve_tts_recipe(
        &piper_en,
        &opts(&[("lexicon", json!("lexicon-en-us.txt"))]),
    )
    .unwrap();
    assert_eq!(recipe.kind, TtsRecipeKind::Piper);
    assert!(
        recipe
            .config
            .model
            .vits
            .lexicon
            .as_deref()
            .unwrap()
            .ends_with("lexicon-en-us.txt")
    );
    assert_eq!(fst_basenames(&recipe.config), vec!["english_tn.fst"]);

    // Explicit recipe option overrides identity inference while still binding the lexicon.
    let explicit = resolve_tts_recipe(
        &make_receipt(
            &piper_en_root,
            "sherpa:neutral-voice",
            "Neutral Voice",
            CatalogEntryKind::Tts,
            layout(&[("model", "m.onnx"), ("tokens", "tokens.txt"), ("lexicon", "lex.txt")]),
            None,
        ),
        &opts(&[("recipe", json!("piper"))]),
    )
    .unwrap();
    assert_eq!(explicit.kind, TtsRecipeKind::Piper);
    assert!(
        explicit
            .config
            .model
            .vits
            .lexicon
            .as_deref()
            .unwrap()
            .ends_with("lex.txt")
    );
}

#[tokio::test]
async fn open_sherpa_tts_rejects_missing_files_bad_recipes_and_legacy_espeak_piper() {
    let tmp = TempDir::new("tts-open");
    let runtime = test_runtime(&tmp);
    let profile = base_tts_profile();

    // Missing model files -> Unavailable naming the file.
    let missing_root = tmp.mkdir("missing");
    let melo_missing = make_receipt(
        &missing_root,
        "sherpa:melo-tts-zh",
        "MeloTTS Zh",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "vits-zh.onnx"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon.txt"),
        ]),
        None,
    );
    let mut out = open_sherpa_tts(
        Arc::clone(&runtime),
        VoiceScope::All,
        melo_missing,
        BTreeMap::new(),
        test_ctx(),
        "你好。".to_owned(),
        profile.clone(),
    );
    match out.next().await {
        Some(Err(ModelError::Unavailable(message))) => {
            assert!(message.contains("vits-zh.onnx"), "{message}");
        }
        other => panic!("expected Unavailable for missing model, got {other:?}"),
    }

    // Legacy espeak-only Piper without lexicon -> Unavailable with clear migration guidance.
    let piper_root = tmp.mkdir("piper-legacy");
    tmp.mkdir("piper-legacy/espeak-ng-data");
    let piper_no_lexicon = make_receipt(
        &piper_root,
        "sherpa:piper-zh_CN-huayan-medium",
        "Piper Zh Huayan",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "zh_CN-huayan-medium.onnx"),
            ("tokens", "tokens.txt"),
            ("espeak", "espeak-ng-data"),
        ]),
        None,
    );
    let error = resolve_tts_recipe(&piper_no_lexicon, &BTreeMap::new()).unwrap_err();
    assert!(
        matches!(&error, ModelError::Unavailable(message) if message.contains("lexicon") && message.contains("Kokoro")),
        "unexpected error: {error:?}"
    );
    // Piper without lexicon or espeak-ng-data also surfaces as Unavailable mentioning lexicon.
    let piper_bare = make_receipt(
        &missing_root,
        "sherpa:piper-en-lessac",
        "Piper En Lessac",
        CatalogEntryKind::Tts,
        layout(&[("model", "en.onnx"), ("tokens", "tokens.txt")]),
        None,
    );
    let error = resolve_tts_recipe(&piper_bare, &BTreeMap::new()).unwrap_err();
    assert!(
        matches!(&error, ModelError::Unavailable(message) if message.contains("lexicon")),
        "unexpected error: {error:?}"
    );

    // Unknown recipe shape -> Config error mentioning recipe.
    let unknown = make_receipt(
        &missing_root,
        "sherpa:unknown-voice",
        "Unknown Voice",
        CatalogEntryKind::Tts,
        layout(&[("weights", "w.bin")]),
        None,
    );
    let error = resolve_tts_recipe(&unknown, &BTreeMap::new()).unwrap_err();
    assert!(
        matches!(&error, ModelError::Config(message) if message.contains("recipe")),
        "unexpected error: {error:?}"
    );

    // Empty text after sentence splitting -> Config error.
    let files_root = tmp.mkdir("files");
    tmp.write("files/vits-zh.onnx", b"stub");
    tmp.write("files/tokens.txt", b"stub");
    tmp.write("files/lexicon.txt", b"stub");
    let melo_files = make_receipt(
        &files_root,
        "sherpa:melo-tts-zh",
        "MeloTTS Zh",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "vits-zh.onnx"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon.txt"),
        ]),
        None,
    );
    let mut out = open_sherpa_tts(
        Arc::clone(&runtime),
        VoiceScope::All,
        melo_files,
        BTreeMap::new(),
        test_ctx(),
        "   \n\t ".to_owned(),
        profile.clone(),
    );
    match out.next().await {
        Some(Err(ModelError::Config(message))) => {
            assert!(message.contains("empty text"), "{message}");
        }
        other => panic!("expected Config for empty text, got {other:?}"),
    }

    // Pre-cancelled context -> Cancelled before any preparation.
    let ctx = test_ctx();
    ctx.cancellation_token.cancel();
    let mut out = open_sherpa_tts(
        Arc::clone(&runtime),
        VoiceScope::All,
        make_receipt(
            &missing_root,
            "sherpa:melo-tts-zh",
            "MeloTTS Zh",
            CatalogEntryKind::Tts,
            layout(&[
                ("model", "vits-zh.onnx"),
                ("tokens", "tokens.txt"),
                ("lexicon", "lexicon.txt"),
            ]),
            None,
        ),
        BTreeMap::new(),
        ctx,
        "你好。".to_owned(),
        profile.clone(),
    );
    match out.next().await {
        Some(Err(ModelError::Cancelled)) => {}
        other => panic!("expected Cancelled, got {other:?}"),
    }
}

#[test]
fn split_short_sentences_and_output_limit_contract() {
    // Chinese terminator set, quotes stay with their sentence.
    assert_eq!(
        split_short_sentences("你好。今天天气很好！要出门吗？"),
        vec!["你好。", "今天天气很好！", "要出门吗？"]
    );
    assert_eq!(
        split_short_sentences("他说：“你好。”然后走了。"),
        vec!["他说：“你好。”", "然后走了。"]
    );
    // English: decimal points never split; sentence-final periods do.
    assert_eq!(
        split_short_sentences("Hello world. This is 3.14 degrees! Really?"),
        vec!["Hello world.", "This is 3.14 degrees!", "Really?"]
    );
    // Ellipsis, semicolons, newlines, stacked terminators and closing brackets.
    assert_eq!(
        split_short_sentences("嗯……好吧；继续…\n真的吗？！」"),
        vec!["嗯……", "好吧；", "继续…", "真的吗？！」"]
    );
    assert_eq!(split_short_sentences("（你好。）后面"), vec!["（你好。）", "后面"]);
    assert_eq!(split_short_sentences("你好\n世界"), vec!["你好", "世界"]);
    // Commas never split.
    assert_eq!(split_short_sentences("一，二，三。"), vec!["一，二，三。"]);
    // No terminator -> single trimmed sentence; blank -> empty.
    assert_eq!(split_short_sentences("  你好世界  "), vec!["你好世界"]);
    assert!(split_short_sentences("").is_empty());
    assert!(split_short_sentences("   \n\t ").is_empty());

    // Output limit: 24 kHz mono -> 24 samples per ms; 0 disables the cap.
    let mut profile = base_tts_profile();
    profile.max_audio_ms = 0;
    assert_eq!(output_sample_limit(&profile), None);
    profile.max_audio_ms = 1;
    assert_eq!(output_sample_limit(&profile), Some(24));
    profile.max_audio_ms = 30_000;
    assert_eq!(output_sample_limit(&profile), Some(720_000));
}

// ───────────────────────────── W1-TTS zero-GPL lexicon regressions ─────────────────────────────

#[tokio::test]
async fn split_lexicon_piper_melo_kokoro_recipes_and_text_synthesis() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let tmp = TempDir::new("split-lexicon-pos");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();

    // 1. Lexicon-backed Chinese Piper (`zh_CN-chaowen-medium`) maps to VITS lexicon + FSTs.
    let chaowen_root = tmp.mkdir("chaowen");
    tmp.write("chaowen/zh_CN-chaowen-medium.onnx", b"stub-onnx");
    tmp.write("chaowen/tokens.txt", b"a 1\n");
    tmp.write("chaowen/lexicon.txt", b"ni3 n i3\n");
    tmp.write("chaowen/phone.fst", b"fst");
    tmp.write("chaowen/date.fst", b"fst");
    tmp.write("chaowen/number.fst", b"fst");
    let chaowen = make_receipt(
        &chaowen_root,
        "sherpa:piper-zh_CN-chaowen-medium",
        "Piper 中文 chaowen-medium",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "zh_CN-chaowen-medium.onnx"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon.txt"),
            ("phone", "phone.fst"),
            ("date", "date.fst"),
            ("number", "number.fst"),
        ]),
        None,
    );
    let recipe = resolve_tts_recipe(&chaowen, &BTreeMap::new()).expect("lexicon piper recipe");
    assert_eq!(recipe.kind, TtsRecipeKind::Piper);
    assert!(
        recipe
            .config
            .model
            .vits
            .lexicon
            .as_deref()
            .unwrap()
            .ends_with("lexicon.txt")
    );
    assert_eq!(fst_basenames(&recipe.config), vec!["phone.fst", "date.fst", "number.fst"]);

    // 2. Lexicon-backed English Piper with `phoneme_type: "espeak", voice: "en-us"` metadata
    //    remains allowed when paired with an explicit English lexicon file.
    let en_root = tmp.mkdir("piper-en");
    tmp.write("piper-en/en_US-lessac-medium.onnx", b"stub-onnx");
    tmp.write(
        "piper-en/en_US-lessac-medium.onnx.json",
        br#"{"phoneme_type":"espeak","espeak":{"voice":"en-us"}}"#,
    );
    tmp.write("piper-en/tokens.txt", b"a 1\n");
    tmp.write("piper-en/lexicon-en-us.txt", b"hello h @ l oU\n");
    tmp.write("piper-en/english_tn.fst", b"fst");
    let piper_en = make_receipt(
        &en_root,
        "sherpa:piper-en_US-lessac-medium",
        "Piper English Lessac",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "en_US-lessac-medium.onnx"),
            ("config", "en_US-lessac-medium.onnx.json"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon-en-us.txt"),
            ("rule_fsts", "english_tn.fst"),
        ]),
        None,
    );
    let en_recipe = resolve_tts_recipe(&piper_en, &BTreeMap::new()).expect("en lexicon piper");
    assert_eq!(en_recipe.kind, TtsRecipeKind::Piper);
    assert!(
        en_recipe
            .config
            .model
            .vits
            .lexicon
            .as_deref()
            .unwrap()
            .ends_with("lexicon-en-us.txt")
    );
    assert_eq!(fst_basenames(&en_recipe.config), vec!["english_tn.fst"]);

    // 3. Kokoro v1.1-zh FP32 (even with a pre-existing historical `espeak` layout entry whose
    //    directory was never needed) and MeloTTS still build cleanly with zero regression.
    let kokoro_root = tmp.mkdir("kokoro-fp32");
    tmp.write("kokoro-fp32/model.onnx", b"stub-onnx");
    tmp.write("kokoro-fp32/voices.bin", b"stub-voices");
    tmp.write("kokoro-fp32/tokens.txt", b"a 1\n");
    tmp.write("kokoro-fp32/lexicon-zh.txt", b"ni3 n i3\n");
    tmp.write("kokoro-fp32/lexicon-us-en.txt", b"hello h @ l oU\n");
    tmp.write("kokoro-fp32/phone-zh.fst", b"fst");
    let kokoro = make_receipt(
        &kokoro_root,
        "sherpa:kokoro-multi-lang-v1_1",
        "Kokoro 多语种 v1.1",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "model.onnx"),
            ("voices", "voices.bin"),
            ("tokens", "tokens.txt"),
            ("lexicon_zh", "lexicon-zh.txt"),
            ("lexicon_en_us", "lexicon-us-en.txt"),
            ("phone_zh", "phone-zh.fst"),
            ("espeak", "espeak-ng-data"),
        ]),
        None,
    );
    let kokoro_recipe = resolve_tts_recipe(&kokoro, &BTreeMap::new()).expect("kokoro fp32 recipe");
    assert_eq!(kokoro_recipe.kind, TtsRecipeKind::Kokoro);
    assert!(
        kokoro_recipe
            .config
            .model
            .kokoro
            .model
            .as_deref()
            .unwrap()
            .ends_with("model.onnx")
    );
    assert!(
        kokoro_recipe
            .config
            .model
            .kokoro
            .lexicon
            .as_deref()
            .unwrap()
            .contains(',')
    );

    let melo_root = write_melo_files(&tmp, "melo");
    let melo = melo_tts_receipt(&melo_root);
    let melo_recipe = resolve_tts_recipe(&melo, &BTreeMap::new()).expect("melo recipe");
    assert_eq!(melo_recipe.kind, TtsRecipeKind::MeloVits);

    // 4. Parameter-seam check: lexicon-backed Piper passes raw sentence text (never espeak
    //    `phoneme_codepoints`) directly to `TtsBackend::generate`, and Kokoro English OOV
    //    preprocessing rewrites OOV technical terms (`RustCUA`, `Kiki`) into in-lexicon tokens
    //    while keeping ordinary English and Chinese sentences untouched.
    let seen_calls = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let seen_cb = Arc::clone(&seen_calls);
    struct RecordingArgBackend {
        seen: Arc<Mutex<Vec<(String, bool)>>>,
    }
    impl TtsBackend for RecordingArgBackend {
        fn sample_rate(&mut self) -> i32 {
            22_050
        }
        fn num_speakers(&mut self) -> i32 {
            1
        }
        fn lang(&mut self) -> String {
            "zh".to_owned()
        }
        fn generate(
            &mut self,
            text: &str,
            generation: &sherpa_onnx::GenerationConfig,
            mut callback: Box<dyn FnMut(&[f32], f32) -> bool>,
        ) -> Option<Vec<f32>> {
            self.seen
                .lock()
                .unwrap()
                .push((text.to_owned(), generation.phoneme_codepoints.is_some()));
            let samples = vec![0.1f32; 64];
            let _ = callback(&samples, 1.0);
            Some(samples)
        }
    }
    tts_probe::install_backend_factory(Some(Box::new(move |_pkg_id, _r| {
        Ok(Box::new(RecordingArgBackend {
            seen: Arc::clone(&seen_cb),
        }))
    })));
    let runtime = VoiceRuntime::new_with_power(
        config_dir,
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
        true,
    );
    let items = collect_within(
        open_sherpa_tts(
            Arc::clone(&runtime),
            VoiceScope::All,
            chaowen,
            BTreeMap::new(),
            test_ctx(),
            "你好世界。".to_owned(),
            base_tts_profile(),
        ),
        10,
    )
    .await;
    assert_all_ok(&items);
    assert_eq!(
        seen_calls.lock().unwrap().as_slice(),
        &[("你好世界。".to_owned(), false)]
    );

    // OOV fallback test: load a realistic English lexicon subset and verify both direct helper
    // and live worker text delivery for ordinary sentences vs technical terms (`RustCUA`, `Kiki`).
    let en_lex_path = tmp.write(
        "kokoro-fp32/lexicon-us-en.txt",
        concat!(
            "please p l i z\n",
            "open o p e n\n",
            "and a n d\n",
            "dive d a i v\n",
            "on o n\n",
            "windows w i n d o z\n",
            "rust r a s t\n",
            "key k i\n",
            "eh A\n",
            "the d a\n",
            "quick k w i k\n",
            "brown b r a u n\n",
            "fox f a k s\n",
            "jumps j a m p s\n",
            "over o v e r\n",
            "lazy l e i z i\n",
            "dog d o g\n",
            "a e i\nb b i\nc s i\nd d i\ne i\nf e f\ng j i\nh e i t sh\ni a i\nj j e i\n",
            "k k e i\nl e l\nm e m\nn e n\no o\np p i\nq k j u\nr a r\ns e s\nt t i\n",
            "u j u\nv v i\nw d a b l j u\nx e k s\ny w a i\nz z i\n",
        )
        .as_bytes(),
    );
    let vocab = load_ascii_lexicon_words(&[en_lex_path]);
    assert_eq!(
        rewrite_oov_english_words("The quick brown fox jumps over the lazy dog.", &vocab),
        "The quick brown fox jumps over the lazy dog."
    );
    assert_eq!(
        rewrite_oov_english_words("你好世界，今天天气很好。", &vocab),
        "你好世界，今天天气很好。"
    );
    let rewritten = rewrite_oov_english_words("Please open RustCUA and Kiki Dive on Windows.", &vocab);
    assert_eq!(rewritten, "Please open Rust C U eh and key key Dive on Windows.");
    for tok in rewritten.split(|c: char| !c.is_ascii_alphabetic()).filter(|s| !s.is_empty()) {
        assert!(
            vocab.contains(&tok.to_ascii_lowercase()),
            "rewritten token '{tok}' must exist in active lexicon"
        );
    }

    seen_calls.lock().unwrap().clear();
    let kokoro_items = collect_within(
        open_sherpa_tts(
            Arc::clone(&runtime),
            VoiceScope::All,
            kokoro.clone(),
            BTreeMap::new(),
            test_ctx(),
            "Please open RustCUA and Kiki Dive on Windows.".to_owned(),
            base_tts_profile(),
        ),
        10,
    )
    .await;
    assert_all_ok(&kokoro_items);
    assert_eq!(
        seen_calls.lock().unwrap().as_slice(),
        &[("Please open Rust C U eh and key key Dive on Windows.".to_owned(), false)]
    );

    // Explicit `oovFallback: false` keeps raw passthrough when requested by the user.
    seen_calls.lock().unwrap().clear();
    let raw_items = collect_within(
        open_sherpa_tts(
            Arc::clone(&runtime),
            VoiceScope::All,
            kokoro,
            opts(&[("oovFallback", json!(false))]),
            test_ctx(),
            "Please open RustCUA and Kiki Dive on Windows.".to_owned(),
            base_tts_profile(),
        ),
        10,
    )
    .await;
    assert_all_ok(&raw_items);
    assert_eq!(
        seen_calls.lock().unwrap().as_slice(),
        &[("Please open RustCUA and Kiki Dive on Windows.".to_owned(), false)]
    );
    runtime.set_power_state(false, 2);
}

#[tokio::test]
async fn split_lexicon_legacy_espeak_piper_rejected_cleanly_without_breaking_settings_or_asr() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let tmp = TempDir::new("split-lexicon-neg");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();

    // Legacy 2023 Chinese espeak-only Piper (`huayan`) installed on disk.
    let huayan_root = tmp.mkdir("huayan");
    let onnx_file = tmp.write("huayan/zh_CN-huayan-medium.onnx", b"legacy-huayan-weights");
    tmp.write(
        "huayan/zh_CN-huayan-medium.onnx.json",
        br#"{"phoneme_type":"espeak","espeak":{"voice":"cmn"}}"#,
    );
    tmp.write("huayan/tokens.txt", b"a 1\n");
    let espeak_marker = tmp.write("huayan/espeak-ng-data/phontab", b"legacy-espeak");
    let huayan = make_receipt(
        &huayan_root,
        "sherpa:piper-zh_CN-huayan-medium",
        "Piper 中文 huayan-medium",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "zh_CN-huayan-medium.onnx"),
            ("config", "zh_CN-huayan-medium.onnx.json"),
            ("tokens", "tokens.txt"),
            ("espeak", "espeak-ng-data"),
        ]),
        None,
    );
    write_receipt_atomic(&config_dir, &huayan).expect("write legacy huayan receipt");

    // 1. Cold-On and Off->On transitions on a pre-existing legacy `huayan` binding MUST NOT mark
    //    it Active: `desired` and disk files stay preserved while `active == Disabled` and
    //    `phase == Error` with `unsupported_package`.
    let huayan_binding = VoiceBinding::Package {
        package: huayan.package.clone(),
        runtime: None,
        options: BTreeMap::new(),
    };
    let mut legacy_cfg = VoiceConfig::default();
    legacy_cfg.set_desired_binding(VoiceScope::All, VoiceSlot::Tts, huayan_binding.clone());
    let runtime_cold_on = VoiceRuntime::new_with_power(
        config_dir.clone(),
        &legacy_cfg,
        VoiceHostKind::Embedded,
        true,
    );
    let cold_tts = slot_snapshot(&runtime_cold_on, VoiceScope::All, VoiceSlot::Tts);
    assert_eq!(cold_tts.desired, huayan_binding);
    assert_eq!(cold_tts.active, VoiceBinding::Disabled, "cold-On must never mark huayan Active");
    assert_eq!(cold_tts.phase, kiki_dive_contract::voice_hub::VoiceSlotPhase::Error);
    assert_eq!(
        cold_tts.error.as_ref().map(|e| e.code.as_str()),
        Some("unsupported_package")
    );
    runtime_cold_on.set_power_state(false, 2);
    runtime_cold_on.set_power_state(true, 3);
    let reopened_tts = slot_snapshot(&runtime_cold_on, VoiceScope::All, VoiceSlot::Tts);
    assert_eq!(reopened_tts.active, VoiceBinding::Disabled, "Off->On must never mark huayan Active");
    assert_eq!(reopened_tts.phase, kiki_dive_contract::voice_hub::VoiceSlotPhase::Error);
    assert_eq!(
        reopened_tts.error.as_ref().map(|e| e.code.as_str()),
        Some("unsupported_package")
    );
    runtime_cold_on.set_power_state(false, 4);

    let runtime_off = VoiceRuntime::new_with_power(
        config_dir.clone(),
        &legacy_cfg,
        VoiceHostKind::Embedded,
        false,
    );
    assert_eq!(
        slot_snapshot(&runtime_off, VoiceScope::All, VoiceSlot::Tts).desired,
        huayan_binding,
        "pre-existing legacy Piper binding in config must be preserved on restart"
    );

    let mut stream = open_sherpa_tts(
        Arc::clone(&runtime_off),
        VoiceScope::All,
        huayan.clone(),
        BTreeMap::new(),
        test_ctx(),
        "你好。".to_owned(),
        base_tts_profile(),
    );
    match stream.next().await {
        Some(Err(ModelError::Unavailable(msg))) => {
            assert!(
                msg.contains("lexicon") && msg.contains("Kokoro") && msg.contains("MeloTTS"),
                "expected clear migration guidance, got: {msg}"
            );
        }
        other => panic!("expected Unavailable for legacy espeak-only Piper, got {other:?}"),
    }
    assert!(onnx_file.is_file(), "user model weights must remain on disk");
    assert!(espeak_marker.is_file(), "user espeak-ng-data must remain on disk");

    // 2. Force-feeding a pinyin lexicon to legacy Chinese espeak `huayan` must be rejected across
    //    default inference AND explicit recipe aliases (`piper`, `vits`, `melo`) — no bypass!
    tmp.write("huayan/fake-pinyin-lexicon.txt", b"ni3 n i3\n");
    for recipe_opt in [None, Some("piper"), Some("vits"), Some("melo")] {
        let mut o = opts(&[("lexicon", json!("fake-pinyin-lexicon.txt"))]);
        if let Some(r) = recipe_opt {
            o.insert("recipe".to_owned(), json!(r));
        }
        let forced_err = resolve_tts_recipe(&huayan, &o).expect_err(&format!(
            "legacy Chinese espeak Piper must reject forced pinyin lexicon (recipe={recipe_opt:?})"
        ));
        assert!(
            matches!(&forced_err, ModelError::Unavailable(msg) if msg.contains("cmn") && msg.contains("lexicon")),
            "unexpected error for recipe={recipe_opt:?}: {forced_err:?}"
        );
    }

    // 3. Actively selecting legacy espeak-only Piper is rejected even when power is Off.
    let select_off = runtime_off
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: config_dir.to_string_lossy().into_owned(),
            session_epoch: 1,
            selection_revision: 1,
            operation_id: "op-select-legacy-off".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: huayan_binding.clone(),
            mic_route: None,
        })
        .expect("selection returns Reverted");
    assert_eq!(select_off.status, kiki_dive_contract::voice_hub::SelectVoiceStatus::Reverted);
    assert_eq!(
        select_off.error.as_ref().map(|e| e.code.as_str()),
        Some("unsupported_package")
    );

    // 4. While TTS is STILL bound to legacy `huayan`, Sherpa ASR on the same runtime remains
    //    unaffected, and switching TTS to valid Kokoro FP32 (even with missing historical espeak
    //    dir) succeeds cleanly.
    let asr_root = tmp.mkdir("asr");
    tmp.write("asr/model.int8.onnx", b"stub-asr");
    tmp.write("asr/tokens.txt", b"a 1\n");
    tmp.write("asr/silero_vad.onnx", b"stub-vad");
    let asr_receipt = make_receipt(
        &asr_root,
        "sherpa:sense-voice-small",
        "SenseVoice Small",
        CatalogEntryKind::Asr,
        layout(&[
            ("model", "model.int8.onnx"),
            ("tokens", "tokens.txt"),
            ("silero_vad", "silero_vad.onnx"),
        ]),
        None,
    );
    asr_probe::install_backend_factory(Some(Box::new(|_pkg, _online, _refiner| {
        Ok(Box::new(FakeOfflineBackend::new(false)) as Box<dyn AsrBackend>)
    })));
    let events = collect_within(
        open_sherpa_asr(
            Arc::clone(&runtime_off),
            VoiceScope::All,
            asr_receipt,
            VoiceBinding::Disabled,
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(vec![speech_chunk(), silence_chunk()])),
        ),
        10,
    )
    .await;
    assert_all_ok(&events);
    assert_eq!(finals_of(&events), vec!["first pass".to_owned()]);

    let kokoro_root = tmp.mkdir("kokoro-valid");
    tmp.write("kokoro-valid/model.onnx", b"stub-kokoro");
    tmp.write("kokoro-valid/voices.bin", b"stub-voices");
    tmp.write("kokoro-valid/tokens.txt", b"a 1\n");
    tmp.write("kokoro-valid/lexicon-zh.txt", b"ni3 n i3\n");
    let kokoro_receipt = make_receipt(
        &kokoro_root,
        "sherpa:kokoro-multi-lang-v1_1",
        "Kokoro 多语种 v1.1",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "model.onnx"),
            ("voices", "voices.bin"),
            ("tokens", "tokens.txt"),
            ("lexicon_zh", "lexicon-zh.txt"),
            ("espeak", "espeak-ng-data"),
        ]),
        None,
    );
    write_receipt_atomic(&config_dir, &kokoro_receipt).expect("write kokoro receipt");
    let select_kokoro = runtime_off
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: config_dir.to_string_lossy().into_owned(),
            session_epoch: 1,
            selection_revision: 2,
            operation_id: "op-select-kokoro".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::Package {
                package: kokoro_receipt.package.clone(),
                runtime: None,
                options: BTreeMap::new(),
            },
            mic_route: None,
        })
        .expect("select kokoro succeeds");
    assert_eq!(
        select_kokoro.status,
        kiki_dive_contract::voice_hub::SelectVoiceStatus::SavedForNextUse
    );
    runtime_off.set_power_state(false, 2);
}

// ═══════════════ Persistent Sherpa workers, residency & second-pass contract ═══════════════

static SEAM_LOCK: Mutex<()> = Mutex::new(());

fn seam_guard() -> std::sync::MutexGuard<'static, ()> {
    SEAM_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Clears the global engine seams and transcribe-worker env when a test ends (even on panic).
struct SeamReset;

impl Drop for SeamReset {
    fn drop(&mut self) {
        asr_probe::install_backend_factory(None);
        tts_probe::install_backend_factory(None);
        unsafe {
            std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE");
        }
    }
}

const SPEECH_SAMPLES: usize = 1600;
const SILENCE_SAMPLES: usize = 512;

fn speech_chunk() -> Pcm {
    vec![1000i16; SPEECH_SAMPLES]
}

fn silence_chunk() -> Pcm {
    vec![0i16; SILENCE_SAMPLES]
}

async fn collect_within<T: Send + 'static>(
    stream: Output<T>,
    secs: u64,
) -> Vec<Result<T, ModelError>> {
    tokio::time::timeout(Duration::from_secs(secs), async move {
        let mut stream = stream;
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.push(item);
        }
        out
    })
    .await
    .unwrap_or_else(|_| panic!("stream must finish within {secs}s"))
}

fn assert_all_ok<T: std::fmt::Debug>(items: &[Result<T, ModelError>]) {
    for item in items {
        assert!(item.is_ok(), "unexpected error item: {item:?}");
    }
}

fn finals_of(items: &[Result<SpeechEvent, ModelError>]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            Ok(SpeechEvent::Final(text)) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn partials_of(items: &[Result<SpeechEvent, ModelError>]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            Ok(SpeechEvent::Partial(text)) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn started_count(items: &[Result<SpeechEvent, ModelError>]) -> usize {
    items
        .iter()
        .filter(|item| matches!(item, Ok(SpeechEvent::SpeechStarted)))
        .count()
}

fn speech_kinds(items: &[Result<SpeechEvent, ModelError>]) -> Vec<&'static str> {
    items
        .iter()
        .map(|item| match item {
            Ok(SpeechEvent::Audio(_)) => "audio",
            Ok(SpeechEvent::EmergencyStop) => "emergency_stop",
            Ok(SpeechEvent::Partial(_)) => "partial",
            Ok(SpeechEvent::Final(_)) => "final",
            Ok(SpeechEvent::SpeechStarted) => "started",
            Ok(SpeechEvent::SpeechEnded) => "ended",
            Err(_) => "error",
        })
        .collect()
}

fn slot_snapshot(runtime: &VoiceRuntime, scope: VoiceScope, slot: VoiceSlot) -> VoiceSlotState {
    runtime
        .snapshot()
        .bindings
        .into_iter()
        .find(|binding| binding.scope == scope && binding.slot == slot)
        .expect("slot state must exist for every scope/slot pair")
}

fn exclusive_lock_free(config_dir: &Path, package: &PackageRef) -> bool {
    PackageLeaseLock::try_acquire_exclusive(config_dir, package)
        .expect("probe exclusive package lock")
        .is_some()
}

fn write_xasr_files(tmp: &TempDir, dir: &str) -> PathBuf {
    let root = tmp.mkdir(dir);
    for name in [
        "encoder.int8.onnx",
        "decoder.onnx",
        "joiner.int8.onnx",
        "tokens.txt",
        "bpe.model",
        "silero_vad.onnx",
    ] {
        tmp.write(&format!("{dir}/{name}"), b"stub");
    }
    root
}

fn asr_ready_receipt(root: &Path) -> InstalledPackageReceipt {
    make_receipt(
        root,
        "sherpa:x-asr-streaming-zh-en",
        "X-ASR Streaming 480ms",
        CatalogEntryKind::Asr,
        layout(&[
            ("encoder", "encoder.int8.onnx"),
            ("decoder", "decoder.onnx"),
            ("joiner", "joiner.int8.onnx"),
            ("tokens", "tokens.txt"),
            ("bpe", "bpe.model"),
            ("silero_vad", "silero_vad.onnx"),
        ]),
        Some(ModelCapabilities {
            input: InputCapability::Online,
            output: OutputCapability::default(),
            voices: None,
            features: vec!["streaming".to_owned(), "punctuation".to_owned()],
            requires: vec![],
            options: None,
        }),
    )
}

fn write_melo_files(tmp: &TempDir, dir: &str) -> PathBuf {
    let root = tmp.mkdir(dir);
    tmp.write(&format!("{dir}/vits-zh.onnx"), b"stub");
    tmp.write(&format!("{dir}/tokens.txt"), b"stub");
    tmp.write(&format!("{dir}/lexicon.txt"), b"stub");
    root
}

fn melo_tts_receipt(root: &Path) -> InstalledPackageReceipt {
    make_receipt(
        root,
        "sherpa:melo-tts-zh",
        "MeloTTS Zh",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "vits-zh.onnx"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon.txt"),
        ]),
        None,
    )
}

// ───────────────────────────── Deterministic engine stand-ins ─────────────────────────────

/// Energy-based VAD + streaming online first pass speaking the canned first pass text
/// `"first pass"`. `stream_partials` mirrors a model that emits hypotheses while the user is
/// still speaking; when disabled the first pass text only shows up at the endpoint boundary.
struct FakeAsrBackend {
    stream_partials: bool,
    crash: Arc<AtomicBool>,
    detected: bool,
    audible: bool,
    speech_seen: bool,
    current_text: String,
}

impl FakeAsrBackend {
    const TEXT: &'static str = "first pass";

    fn new(stream_partials: bool, crash: Arc<AtomicBool>) -> Self {
        Self {
            stream_partials,
            crash,
            detected: false,
            audible: false,
            speech_seen: false,
            current_text: String::new(),
        }
    }
}

impl AsrBackend for FakeAsrBackend {
    fn is_online(&self) -> bool {
        true
    }

    fn vad_accept(&mut self, samples: &[f32]) {
        if self.crash.load(Ordering::SeqCst) {
            panic!("injected ASR backend crash");
        }
        self.audible = samples.iter().any(|sample| sample.abs() > 0.001);
        self.detected = self.audible;
    }

    fn vad_detected(&mut self) -> bool {
        self.detected
    }

    fn vad_is_empty(&mut self) -> bool {
        true
    }

    fn vad_pop(&mut self) {}

    fn vad_front_samples(&mut self) -> Option<Vec<f32>> {
        None
    }

    fn vad_reset(&mut self) {
        self.detected = false;
    }

    fn vad_flush(&mut self) {}

    fn online_accept(&mut self, samples: &[f32]) {
        self.audible = samples.iter().any(|sample| sample.abs() > 0.001);
        if self.audible {
            self.speech_seen = true;
        }
    }

    fn online_decode_ready(&mut self, stop_at_endpoint: bool) -> (Vec<String>, bool) {
        if self.audible && self.speech_seen {
            if self.current_text.is_empty() {
                self.current_text = Self::TEXT.to_owned();
                if self.stream_partials {
                    return (vec![Self::TEXT.to_owned()], false);
                }
            }
            return (Vec::new(), false);
        }
        if stop_at_endpoint && self.speech_seen && !self.current_text.is_empty() {
            return (Vec::new(), true);
        }
        (Vec::new(), false)
    }

    fn online_result_text(&mut self) -> String {
        self.current_text.clone()
    }

    fn online_reset(&mut self) {
        self.current_text.clear();
        self.speech_seen = false;
        self.audible = false;
        self.detected = false;
    }
}

/// Offline (segment) stand-in: the first silence after speech finishes one VAD segment and the
/// synchronous Sherpa refiner recognizer translates the first pass into `"refined pass"`.
struct FakeOfflineBackend {
    has_refiner: bool,
    audible: bool,
    detected: bool,
    pending_samples: Vec<f32>,
    pending_segment: Option<Vec<f32>>,
}

impl FakeOfflineBackend {
    fn new(has_refiner: bool) -> Self {
        Self {
            has_refiner,
            audible: false,
            detected: false,
            pending_samples: Vec::new(),
            pending_segment: None,
        }
    }
}

impl AsrBackend for FakeOfflineBackend {
    fn is_online(&self) -> bool {
        false
    }

    fn has_refiner(&self) -> bool {
        self.has_refiner
    }

    fn vad_accept(&mut self, samples: &[f32]) {
        let audible = samples.iter().any(|sample| sample.abs() > 0.001);
        if audible {
            self.audible = true;
            self.detected = true;
            self.pending_samples.extend_from_slice(samples);
        } else if self.audible {
            self.audible = false;
            self.detected = false;
            self.pending_segment = Some(std::mem::take(&mut self.pending_samples));
        } else {
            self.detected = false;
        }
    }

    fn vad_detected(&mut self) -> bool {
        self.detected
    }

    fn vad_is_empty(&mut self) -> bool {
        self.pending_segment.is_none()
    }

    fn vad_pop(&mut self) {
        self.pending_segment = None;
    }

    fn vad_front_samples(&mut self) -> Option<Vec<f32>> {
        self.pending_segment.clone()
    }

    fn vad_reset(&mut self) {
        self.audible = false;
        self.detected = false;
        self.pending_samples.clear();
        self.pending_segment = None;
    }

    fn vad_flush(&mut self) {}

    fn offline_decode(&mut self, samples: &[f32]) -> String {
        if samples.is_empty() {
            String::new()
        } else {
            "first pass".to_owned()
        }
    }

    fn refiner_decode(&mut self, samples: &[f32]) -> String {
        if self.has_refiner && !samples.is_empty() {
            "refined pass".to_owned()
        } else {
            String::new()
        }
    }
}

struct FakeTtsBackend {
    calls: Arc<AtomicU64>,
}

impl TtsBackend for FakeTtsBackend {
    fn sample_rate(&mut self) -> i32 {
        24_000
    }

    fn num_speakers(&mut self) -> i32 {
        1
    }

    fn lang(&mut self) -> String {
        String::new()
    }

    fn generate(
        &mut self,
        _text: &str,
        _generation: &sherpa_onnx::GenerationConfig,
        mut callback: Box<dyn FnMut(&[f32], f32) -> bool>,
    ) -> Option<Vec<f32>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let first = vec![0.25f32; 2_400];
        if !callback(&first, 0.4) {
            return Some(Vec::new());
        }
        let second = vec![-0.125f32; 2_400];
        let _ = callback(&second, 1.0);
        Some(Vec::new())
    }
}

fn install_fake_asr(stream_partials: bool, crash: Arc<AtomicBool>) {
    asr_probe::install_backend_factory(Some(Box::new(
        move |_package_id, online, sherpa_refiner| {
            if online {
                Ok(Box::new(FakeAsrBackend::new(
                    stream_partials,
                    Arc::clone(&crash),
                )) as Box<dyn AsrBackend>)
            } else {
                Ok(Box::new(FakeOfflineBackend::new(sherpa_refiner)) as Box<dyn AsrBackend>)
            }
        },
    )));
}

fn install_fake_tts(calls: Arc<AtomicU64>) {
    tts_probe::install_backend_factory(Some(Box::new(move |_package_id, _recipe| {
        Ok(Box::new(FakeTtsBackend {
            calls: Arc::clone(&calls),
        }) as Box<dyn TtsBackend>)
    })));
}

// ───────────────────────────── Mock transcribe-cpp worker ─────────────────────────────

static MOCK_TC_EXE: OnceLock<PathBuf> = OnceLock::new();

fn mock_tc_worker_exe() -> PathBuf {
    MOCK_TC_EXE
        .get_or_init(|| {
            let root = std::env::temp_dir().join("deskdive-voice-sherpa-mocks");
            std::fs::create_dir_all(&root).expect("create mock worker dir");
            let src = root.join("mock_tc_worker.rs");
            let exe = root.join(format!("mock_tc_worker{}", std::env::consts::EXE_SUFFIX));
            std::fs::write(&src, MOCK_TC_WORKER_SRC).expect("write mock worker source");
            let mut cmd = std::process::Command::new("rustc");
            cmd.arg("--edition=2021")
                .arg("-O")
                .arg("-o")
                .arg(&exe)
                .arg(&src);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            let status = cmd
                .status()
                .expect("rustc must be available on PATH");
            assert!(status.success(), "failed to compile mock transcribe worker");
            exe
        })
        .clone()
}

const MOCK_TC_WORKER_SRC: &str = r##"
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cpu_only = args.iter().any(|a| a == "--cpu-only");
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let cfg_text = fs::read_to_string(exe_dir.join("mock.cfg")).unwrap_or_default();
    let mut cfg = HashMap::new();
    for line in cfg_text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            cfg.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    let log_path = exe_dir.join("log.txt");
    let pid = std::process::id();
    let log = |event: &str, extra: &str| {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
            let _ = writeln!(f, "pid={pid} cpu_only={} event={event} {extra}", if cpu_only { 1 } else { 0 });
        }
    };
    log("start", "");
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    let gpu_backend = cfg.get("gpu_backend").cloned().unwrap_or_default();
    let fail_load = cfg.get("fail_load").map(|v| v == "1").unwrap_or(false);
    let supports_streaming = cfg.get("supports_streaming").map(|v| v == "1").unwrap_or(false);
    let hang = cfg.get("hang").map(|v| v == "1").unwrap_or(false);
    let delay_ms = cfg.get("delay_ms").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let load_delay_ms = cfg.get("load_delay_ms").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let echo_bytes = cfg.get("echo_bytes").map(|v| v == "1").unwrap_or(false);
    let text_override = cfg.get("text").cloned();
    let mut loaded_backend = String::from("cpu");
    while let Some((json, pcm)) = read_frame(&mut reader) {
        let text = String::from_utf8_lossy(&json).to_string();
        if text.contains("\"Hello\"") {
            if text.contains("\"list_devices\":true") {
                write_json(&mut writer, "{\"Hello\":{\"protocol_version\":1,\"devices\":[{\"name\":\"CPU\",\"description\":\"Mock CPU\",\"kind\":\"cpu\",\"device_type\":\"Cpu\",\"device_id\":null,\"device_uuid\":null,\"memory_total\":1024,\"index\":0,\"key\":\"[\\\"cpu\\\",\\\"name\\\",\\\"CPU\\\"]\"}]}}");
            } else {
                write_json(&mut writer, "{\"Hello\":{\"protocol_version\":1}}");
            }
        } else if text.contains("\"Load\"") {
            let want_gpu = !cpu_only && !gpu_backend.is_empty() && !text.contains("\"backend\":\"Cpu\"");
            log("load_begin", &format!("backend={} on_gpu={}", if want_gpu { gpu_backend.as_str() } else { "cpu" }, if want_gpu { 1 } else { 0 }));
            if load_delay_ms > 0 {
                thread::sleep(Duration::from_millis(load_delay_ms));
            }
            log("load", &format!("backend={} on_gpu={}", if want_gpu { gpu_backend.as_str() } else { "cpu" }, if want_gpu { 1 } else { 0 }));
            if fail_load {
                write_json(&mut writer, "{\"Error\":\"mock load failure\"}");
                continue;
            }
            loaded_backend = if want_gpu { gpu_backend.clone() } else { "cpu".to_string() };
            let device = if want_gpu { "GPU0" } else { "CPU" };
            let response = format!("{{\"Loaded\":{{\"arch\":\"qwen3-asr\",\"variant\":\"mock\",\"backend\":\"{}\",\"device\":\"{}\",\"device_uuid\":null,\"on_gpu\":{},\"capabilities\":{{\"native_sample_rate\":16000,\"languages\":[\"en\"],\"translate_target_languages\":[],\"max_timestamp_kind\":\"Auto\",\"supports_language_detect\":true,\"supports_translate\":false,\"supports_streaming\":{},\"supports_spec_decode\":false,\"max_audio_ms\":30000}},\"supports_initial_prompt\":true,\"supports_long_form\":true,\"supports_vocabulary\":true}}}}", loaded_backend, device, want_gpu, supports_streaming);
            write_json(&mut writer, &response);
        } else if text.contains("\"Run\"") {
            log("run", &format!("backend={} pcm_bytes={}", loaded_backend, pcm.len()));
            if hang {
                thread::sleep(Duration::from_secs(60));
                continue;
            }
            if delay_ms > 0 {
                thread::sleep(Duration::from_millis(delay_ms));
            }
            let reply_text = if echo_bytes {
                format!("refined-{}", pcm.len())
            } else {
                text_override.clone().unwrap_or_else(|| "hello world".to_string())
            };
            let response = format!("{{\"Transcript\":{{\"text\":\"{}\",\"raw_text\":\"{}\",\"language\":\"en\",\"timestamp_kind\":\"Auto\",\"segments\":[],\"speaker_segments\":[{{\"t0_ms\":0,\"t1_ms\":100,\"speaker_id\":0,\"p\":null}}],\"words\":[],\"tokens\":[{{\"id\":1,\"p\":null,\"t0_ms\":0,\"t1_ms\":50,\"seg_index\":0,\"word_index\":0,\"text\":\"{}\"}}],\"timings\":{{\"load_ms\":0.0,\"mel_ms\":0.0,\"encode_ms\":0.0,\"decode_ms\":0.0}}}}}}", reply_text, reply_text, reply_text);
            write_json(&mut writer, &response);
        } else if text.contains("\"StreamBegin\"") {
            log("stream_begin", "");
            write_json(&mut writer, "\"Ok\"");
        } else if text.contains("\"Feed\"") {
            log("feed", "");
            write_json(&mut writer, "{\"Fed\":{\"update\":{\"result_changed\":true,\"is_final\":false,\"revision\":1,\"input_received_ms\":40,\"audio_committed_ms\":20,\"buffered_ms\":0,\"committed_changed\":true,\"tentative_changed\":false},\"text\":{\"full\":\"hello\",\"committed\":\"hello\",\"tentative\":\"\"}}}");
        } else if text.contains("\"Finalize\"") {
            log("finalize", "");
            let reply_text = text_override.clone().unwrap_or_else(|| "hello world".to_string());
            let response = format!("{{\"Finalized\":{{\"update\":{{\"result_changed\":true,\"is_final\":true,\"revision\":2,\"input_received_ms\":80,\"audio_committed_ms\":80,\"buffered_ms\":0,\"committed_changed\":true,\"tentative_changed\":false}},\"text\":{{\"full\":\"{}\",\"committed\":\"{}\",\"tentative\":\"\"}},\"language\":\"en\"}}}}", reply_text, reply_text);
            write_json(&mut writer, &response);
        } else if text.contains("\"StreamReset\"") {
            log("stream_reset", "");
            write_json(&mut writer, "\"Ok\"");
        } else if text.contains("\"Unload\"") {
            log("unload", "");
            write_json(&mut writer, "\"Ok\"");
        } else if text.contains("\"Shutdown\"") {
            log("shutdown", "");
            write_json(&mut writer, "\"Ok\"");
            let _ = writer.flush();
            break;
        } else {
            write_json(&mut writer, "{\"Error\":\"unexpected request\"}");
        }
    }
}

fn read_frame(reader: &mut impl Read) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut len = [0u8; 4];
    let mut filled = 0;
    while filled < 4 {
        match reader.read(&mut len[filled..]) {
            Ok(0) => return None,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    let json_len = u32::from_le_bytes(len) as usize;
    let mut json = vec![0u8; json_len];
    if reader.read_exact(&mut json).is_err() {
        return None;
    }
    let mut plen = [0u8; 4];
    if reader.read_exact(&mut plen).is_err() {
        return None;
    }
    let pcm_len = u32::from_le_bytes(plen) as usize;
    let mut pcm = vec![0u8; pcm_len];
    if pcm_len > 0 && reader.read_exact(&mut pcm).is_err() {
        return None;
    }
    Some((json, pcm))
}

fn write_json(writer: &mut impl Write, json: &str) {
    let bytes = json.as_bytes();
    let len = (bytes.len() as u32).to_le_bytes();
    let _ = writer.write_all(&len);
    let _ = writer.write_all(bytes);
    let _ = writer.write_all(&0u32.to_le_bytes());
    let _ = writer.flush();
}
"##;

/// X-ASR primary package with a `transcribe_cpp` refiner bound in the runtime and passed to
/// `open_sherpa_asr`; owns a per-test copy of the mock worker + `mock.cfg`.
struct TcXasrFixture {
    tmp: TempDir,
    runtime: Arc<VoiceRuntime>,
    config_dir: PathBuf,
    xasr: InstalledPackageReceipt,
    tc_package: PackageRef,
    refiner_binding: VoiceBinding,
}

impl Drop for TcXasrFixture {
    fn drop(&mut self) {
        self.runtime.set_power_state(false, 99);
        unsafe {
            std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE");
        }
    }
}

fn tc_xasr_fixture(label: &str, mock_cfg: &str, wait_timeout_ms: Option<u64>) -> TcXasrFixture {
    let tmp = TempDir::new(label);
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("create config dir");
    let tc_root = tmp.mkdir("tc-refiner");
    let exe = tc_root.join(format!(
        "voice-transcribe{}",
        std::env::consts::EXE_SUFFIX
    ));
    std::fs::copy(mock_tc_worker_exe(), &exe).expect("copy mock transcribe worker");
    std::fs::write(tc_root.join("mock.cfg"), mock_cfg).expect("write mock cfg");
    std::fs::write(tc_root.join("model.gguf"), b"GGUFmock").expect("write mock gguf");
    let mut tc_receipt = make_receipt(
        &tc_root,
        "transcribe-cpp:qwen3-asr-refiner",
        "Qwen3 ASR Refiner",
        CatalogEntryKind::Asr,
        layout(&[("model", "model.gguf")]),
        None,
    );
    tc_receipt.engine = "transcribe_cpp".to_owned();
    write_receipt_atomic(&config_dir, &tc_receipt).expect("write refiner receipt");
    let xasr_root = write_xasr_files(&tmp, "xasr");
    let xasr = asr_ready_receipt(&xasr_root);
    let mut cfg = VoiceConfig::default();
    cfg.desired_bindings.insert(
        VoiceConfig::slot_key(VoiceScope::All, VoiceSlot::Refiner),
        VoiceBinding::Package {
            package: tc_receipt.package.clone(),
            runtime: None,
            options: BTreeMap::new(),
        },
    );
    let runtime = VoiceRuntime::new(config_dir.clone(), &cfg, VoiceHostKind::Embedded);
    let mut refiner_options = BTreeMap::new();
    if let Some(ms) = wait_timeout_ms {
        refiner_options.insert("waitTimeoutMs".to_owned(), json!(ms));
    }
    let refiner_binding = VoiceBinding::Package {
        package: tc_receipt.package.clone(),
        runtime: None,
        options: refiner_options,
    };
    unsafe {
        std::env::set_var("KIKI_VOICE_TRANSCRIBE_EXE", &exe);
    }
    TcXasrFixture {
        tmp,
        runtime,
        config_dir,
        xasr,
        tc_package: tc_receipt.package,
        refiner_binding,
    }
}

// ───────────────────────────── ASR load failure & residency ─────────────────────────────

#[tokio::test]
async fn sherpa_asr_load_failure_keeps_slot_non_resident() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    asr_probe::install_backend_factory(None);
    let tmp = TempDir::new("asr-load-failure");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let runtime = VoiceRuntime::new(
        config_dir.clone(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let baseline_threads = asr_probe::active_worker_threads();
    asr_probe::reset_counters();

    // Missing model files: preparation fails before any worker or engine exists.
    let missing_root = tmp.mkdir("missing-xasr");
    let missing = xasr_receipt(&missing_root);
    let events = collect_within(
        open_sherpa_asr(
            Arc::clone(&runtime),
            VoiceScope::All,
            missing.clone(),
            VoiceBinding::Disabled,
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::empty()),
        ),
        10,
    )
    .await;
    assert_eq!(events.len(), 1, "events: {events:?}");
    match &events[0] {
        Err(ModelError::Unavailable(message)) => {
            assert!(message.contains("encoder.int8.onnx"), "{message}");
        }
        other => panic!("expected Unavailable for missing model files, got {other:?}"),
    }
    assert_eq!(
        asr_probe::engine_loads(),
        0,
        "missing files must not attempt an engine load"
    );
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads);
    assert!(!slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert!(exclusive_lock_free(&config_dir, &missing.package));

    // Files are present but the native engine cannot be created (the failure a corrupt/bad
    // ONNX model produces inside `SherpaAsrBackend::create`): the error surfaces, nothing is
    // cached, leases are released and residency stays false.
    let root = write_xasr_files(&tmp, "bad-xasr");
    let receipt = asr_ready_receipt(&root);
    asr_probe::install_backend_factory(Some(Box::new(|_id, _online, _refiner| {
        Err(ModelError::Unavailable(
            "failed to create sherpa online recognizer for package 'sherpa:x-asr-streaming-zh-en'"
                .into(),
        ))
    })));
    let events = collect_within(
        open_sherpa_asr(
            Arc::clone(&runtime),
            VoiceScope::All,
            receipt.clone(),
            VoiceBinding::Disabled,
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(vec![speech_chunk(), silence_chunk()])),
        ),
        10,
    )
    .await;
    assert_eq!(
        events.len(),
        1,
        "failed load must yield exactly one error item: {events:?}"
    );
    match &events[0] {
        Err(ModelError::Unavailable(message)) => {
            assert!(
                message.contains("failed to create sherpa online recognizer"),
                "{message}"
            );
        }
        other => panic!("expected Unavailable from failed engine creation, got {other:?}"),
    }
    assert_eq!(asr_probe::engine_loads(), 1, "one engine creation was attempted");
    assert_eq!(
        asr_probe::active_worker_threads(),
        baseline_threads,
        "failed worker thread must exit"
    );
    assert_eq!(
        asr_probe::worker_sessions(),
        0,
        "no session may run on a failed worker"
    );
    assert!(
        !slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident,
        "failed load must never mark the ASR slot resident"
    );
    assert!(
        exclusive_lock_free(&config_dir, &receipt.package),
        "failed load must release package leases"
    );
    assert!(
        !runtime.snapshot().bindings.iter().any(|binding| binding.resident),
        "no slot may be resident after a failed load"
    );

    // The failed handle was not cached: a working engine afterwards loads fresh and succeeds.
    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, crash);
    let events = collect_within(
        open_sherpa_asr(
            Arc::clone(&runtime),
            VoiceScope::All,
            receipt.clone(),
            VoiceBinding::Disabled,
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(vec![speech_chunk(), silence_chunk()])),
        ),
        10,
    )
    .await;
    assert_all_ok(&events);
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned()],
        "events: {events:?}"
    );
    assert_eq!(
        asr_probe::engine_loads(),
        2,
        "failed handle must not be cached; a fresh worker loads"
    );
    assert_eq!(asr_probe::worker_sessions(), 1);
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert!(!exclusive_lock_free(&config_dir, &receipt.package));

    runtime.set_power_state(false, 2);
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads);
    assert!(exclusive_lock_free(&config_dir, &receipt.package));
}

// ───────────────────────────── ASR persistent worker cache ─────────────────────────────

#[tokio::test]
async fn sherpa_asr_persistent_worker_cache_reuses_and_unloads() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let tmp = TempDir::new("asr-cache");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let root = write_xasr_files(&tmp, "xasr");
    let receipt = asr_ready_receipt(&root);
    let runtime = VoiceRuntime::new(
        config_dir.clone(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let baseline_threads = asr_probe::active_worker_threads();
    asr_probe::reset_counters();
    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, Arc::clone(&crash));

    let open = |rt: Arc<VoiceRuntime>| {
        open_sherpa_asr(
            rt,
            VoiceScope::All,
            receipt.clone(),
            VoiceBinding::Disabled,
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(vec![speech_chunk(), silence_chunk()])),
        )
    };

    // First open loads the engine once and caches the owning worker on its dedicated thread.
    let events = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&events);
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned()],
        "events: {events:?}"
    );
    assert_eq!(asr_probe::engine_loads(), 1);
    assert_eq!(asr_probe::worker_sessions(), 1);
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads + 1);
    let state = slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr);
    assert!(state.resident, "worker creation must mark the ASR slot resident");
    assert_eq!(state.actual_backend.as_deref(), Some("sherpa"));
    assert_eq!(state.device.as_deref(), Some("CPU"));
    assert!(
        !exclusive_lock_free(&config_dir, &receipt.package),
        "cached worker must keep its shared package lease"
    );

    // Second open hits the cache: same worker thread, no engine reload.
    let events = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&events);
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned()],
        "events: {events:?}"
    );
    assert_eq!(
        asr_probe::engine_loads(),
        1,
        "cached worker must not reload the engine"
    );
    assert_eq!(
        asr_probe::worker_sessions(),
        2,
        "second session must be served by the cached worker"
    );
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);

    // Unload stops the thread, clears the cache, clears residency and frees the package lock.
    let unload = runtime
        .set_residency(SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Asr,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        })
        .expect("unload result");
    assert!(unload.confirmed, "unload must be confirmed: {unload:?}");
    assert!(!unload.slot_state.resident);
    assert!(!slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert_eq!(
        asr_probe::active_worker_threads(),
        baseline_threads,
        "unload must stop the cached worker thread"
    );
    assert!(
        exclusive_lock_free(&config_dir, &receipt.package),
        "unload must release the shared package lease"
    );

    // Cache was cleared: reopening rebuilds the engine on a fresh owner thread.
    let events = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&events);
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned()],
        "events: {events:?}"
    );
    assert_eq!(
        asr_probe::engine_loads(),
        2,
        "unloaded cache must rebuild the engine"
    );
    assert_eq!(asr_probe::worker_sessions(), 3);
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert!(!exclusive_lock_free(&config_dir, &receipt.package));

    // Powering off tears down the cached worker as well.
    runtime.set_power_state(false, 2);
    assert_eq!(
        asr_probe::active_worker_threads(),
        baseline_threads,
        "power off must stop the cached worker thread"
    );
    assert!(!slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert!(
        exclusive_lock_free(&config_dir, &receipt.package),
        "power off must release the shared package lease"
    );
}

#[tokio::test]
async fn sherpa_asr_crashed_worker_is_evicted_and_rebuilt() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let tmp = TempDir::new("asr-crash");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let root = write_xasr_files(&tmp, "xasr");
    let receipt = asr_ready_receipt(&root);
    let runtime = VoiceRuntime::new(
        config_dir.clone(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let baseline_threads = asr_probe::active_worker_threads();
    asr_probe::reset_counters();
    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, Arc::clone(&crash));

    let open = |rt: Arc<VoiceRuntime>| {
        open_sherpa_asr(
            rt,
            VoiceScope::All,
            receipt.clone(),
            VoiceBinding::Disabled,
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(vec![speech_chunk(), silence_chunk()])),
        )
    };

    let events = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&events);
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned()],
        "events: {events:?}"
    );
    assert_eq!(asr_probe::engine_loads(), 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert!(!exclusive_lock_free(&config_dir, &receipt.package));

    // A panic inside the cached worker's engine call must surface one honest error, evict the
    // dead worker from the cache, clear residency and release its package lease.
    crash.store(true, Ordering::SeqCst);
    let events = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_eq!(
        events.len(),
        1,
        "crashed session must surface exactly one error item: {events:?}"
    );
    match &events[0] {
        Err(ModelError::Unavailable(message)) => {
            assert!(message.contains("panicked"), "{message}");
        }
        other => panic!("expected Unavailable panic error, got {other:?}"),
    }
    assert_eq!(
        asr_probe::engine_loads(),
        1,
        "crash must not trigger an implicit reload"
    );
    assert!(
        !slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident,
        "crashed worker must be marked non-resident"
    );
    assert_eq!(
        asr_probe::active_worker_threads(),
        baseline_threads,
        "crashed worker thread must have exited"
    );
    assert!(
        exclusive_lock_free(&config_dir, &receipt.package),
        "crashed worker leases must be released"
    );

    // The dead handle was not retained: the next open builds a fresh worker and engine.
    crash.store(false, Ordering::SeqCst);
    let events = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&events);
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned()],
        "events: {events:?}"
    );
    assert_eq!(
        asr_probe::engine_loads(),
        2,
        "crashed worker must be rebuilt on the next open"
    );
    assert_eq!(
        asr_probe::worker_sessions(),
        3,
        "sessions: first open, crashed session, rebuilt open"
    );
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert!(!exclusive_lock_free(&config_dir, &receipt.package));

    runtime.set_power_state(false, 2);
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads);
    assert!(exclusive_lock_free(&config_dir, &receipt.package));
}

#[tokio::test]
async fn sherpa_asr_idle_sweep_stops_worker_and_clears_cache() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let tmp = TempDir::new("asr-sweep");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let root = write_xasr_files(&tmp, "xasr");
    let receipt = asr_ready_receipt(&root);
    let mut cfg = VoiceConfig::default();
    cfg.default_idle_unload_secs = 1;
    let runtime = VoiceRuntime::new(config_dir.clone(), &cfg, VoiceHostKind::Embedded);
    runtime.set_power_state(true, 1);
    let baseline_threads = asr_probe::active_worker_threads();
    asr_probe::reset_counters();
    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, crash);

    let open = |rt: Arc<VoiceRuntime>| {
        open_sherpa_asr(
            rt,
            VoiceScope::All,
            receipt.clone(),
            VoiceBinding::Disabled,
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(vec![speech_chunk(), silence_chunk()])),
        )
    };

    let events = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&events);
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned()],
        "events: {events:?}"
    );
    assert_eq!(asr_probe::engine_loads(), 1);
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert!(!exclusive_lock_free(&config_dir, &receipt.package));

    // Idle TTL elapsed: the sweep unloads the slot, stops the worker and frees the lease.
    let unloaded = runtime.sweep_idle_unloads(Instant::now() + Duration::from_secs(2));
    assert!(
        unloaded.contains(&VoiceSlot::Asr),
        "sweep must report the idle ASR slot: {unloaded:?}"
    );
    assert_eq!(
        asr_probe::active_worker_threads(),
        baseline_threads,
        "sweep must stop the cached worker thread"
    );
    assert!(!slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert!(
        exclusive_lock_free(&config_dir, &receipt.package),
        "sweep must release the shared package lease"
    );
    assert_eq!(asr_probe::engine_loads(), 1, "sweep itself does not reload");

    // Cache was cleared by the sweep: the next open rebuilds the worker.
    let events = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&events);
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned()],
        "events: {events:?}"
    );
    assert_eq!(asr_probe::engine_loads(), 2);
    assert_eq!(asr_probe::worker_sessions(), 2);
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);

    runtime.set_power_state(false, 2);
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads);
    assert!(exclusive_lock_free(&config_dir, &receipt.package));
}

// ───────────────────────────── TTS load failure, cache & sweep ─────────────────────────────

#[tokio::test]
async fn sherpa_tts_load_failure_keeps_slot_non_resident() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    tts_probe::install_backend_factory(None);
    let tmp = TempDir::new("tts-load-failure");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let runtime = VoiceRuntime::new(
        config_dir.clone(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let baseline_threads = tts_probe::active_worker_threads();
    tts_probe::reset_counters();
    let profile = base_tts_profile();

    // Missing model file: rejected before any worker or engine exists.
    let missing_root = tmp.mkdir("missing-melo");
    let missing = melo_tts_receipt(&missing_root);
    let items = collect_within(
        open_sherpa_tts(
            Arc::clone(&runtime),
            VoiceScope::All,
            missing.clone(),
            BTreeMap::new(),
            test_ctx(),
            "你好。".to_owned(),
            profile.clone(),
        ),
        10,
    )
    .await;
    assert_eq!(items.len(), 1, "items: {items:?}");
    match &items[0] {
        Err(ModelError::Unavailable(message)) => {
            assert!(message.contains("vits-zh.onnx"), "{message}");
        }
        other => panic!("expected Unavailable for missing model file, got {other:?}"),
    }
    assert_eq!(tts_probe::engine_loads(), 0);
    assert_eq!(tts_probe::active_worker_threads(), baseline_threads);
    assert!(!slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Tts).resident);
    assert!(exclusive_lock_free(&config_dir, &missing.package));

    // Engine creation fails on an unreadable/corrupt model: error surfaces, slot stays
    // non-resident, leases released and the failed handle is not cached.
    let root = write_melo_files(&tmp, "bad-melo");
    let receipt = melo_tts_receipt(&root);
    tts_probe::install_backend_factory(Some(Box::new(|_id, _recipe| {
        Err(ModelError::Unavailable(
            "failed to create sherpa TTS engine for package 'sherpa:melo-tts-zh'".into(),
        ))
    })));
    let items = collect_within(
        open_sherpa_tts(
            Arc::clone(&runtime),
            VoiceScope::All,
            receipt.clone(),
            BTreeMap::new(),
            test_ctx(),
            "你好。".to_owned(),
            profile.clone(),
        ),
        10,
    )
    .await;
    assert_eq!(
        items.len(),
        1,
        "failed load must yield exactly one error item: {items:?}"
    );
    match &items[0] {
        Err(ModelError::Unavailable(message)) => {
            assert!(
                message.contains("failed to create sherpa TTS engine"),
                "{message}"
            );
        }
        other => panic!("expected Unavailable from failed engine creation, got {other:?}"),
    }
    assert_eq!(tts_probe::engine_loads(), 1, "one engine creation was attempted");
    assert_eq!(
        tts_probe::worker_jobs(),
        0,
        "no synthesis job may run on a failed worker"
    );
    assert_eq!(tts_probe::active_worker_threads(), baseline_threads);
    assert!(
        !slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Tts).resident,
        "failed load must never mark the TTS slot resident"
    );
    assert!(exclusive_lock_free(&config_dir, &receipt.package));
    assert!(!runtime.snapshot().bindings.iter().any(|binding| binding.resident));

    // Working engine afterwards loads fresh and synthesizes non-silent PCM.
    let calls = Arc::new(AtomicU64::new(0));
    install_fake_tts(Arc::clone(&calls));
    let items = collect_within(
        open_sherpa_tts(
            Arc::clone(&runtime),
            VoiceScope::All,
            receipt.clone(),
            BTreeMap::new(),
            test_ctx(),
            "你好。".to_owned(),
            profile.clone(),
        ),
        10,
    )
    .await;
    assert_all_ok(&items);
    let pcm: Vec<i16> = items
        .into_iter()
        .flat_map(|item| item.expect("synthesized PCM chunk"))
        .collect();
    assert!(
        !pcm.is_empty() && pcm.iter().any(|&sample| sample != 0),
        "fake TTS must emit non-silent PCM"
    );
    assert_eq!(tts_probe::engine_loads(), 2);
    assert_eq!(tts_probe::worker_jobs(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(tts_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Tts).resident);

    runtime.set_power_state(false, 2);
    assert_eq!(tts_probe::active_worker_threads(), baseline_threads);
    assert!(exclusive_lock_free(&config_dir, &receipt.package));
}

#[tokio::test]
async fn sherpa_tts_persistent_worker_cache_reuses_and_unloads() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let tmp = TempDir::new("tts-cache");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let root = write_melo_files(&tmp, "melo");
    let receipt = melo_tts_receipt(&root);
    let runtime = VoiceRuntime::new(
        config_dir.clone(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let baseline_threads = tts_probe::active_worker_threads();
    tts_probe::reset_counters();
    let calls = Arc::new(AtomicU64::new(0));
    install_fake_tts(Arc::clone(&calls));
    let profile = base_tts_profile();

    let open = |rt: Arc<VoiceRuntime>| {
        open_sherpa_tts(
            rt,
            VoiceScope::All,
            receipt.clone(),
            BTreeMap::new(),
            test_ctx(),
            "你好。".to_owned(),
            profile.clone(),
        )
    };

    let items = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&items);
    let pcm: Vec<i16> = items
        .into_iter()
        .flat_map(|item| item.expect("synthesized PCM chunk"))
        .collect();
    assert!(!pcm.is_empty() && pcm.iter().any(|&sample| sample != 0));
    assert_eq!(tts_probe::engine_loads(), 1);
    assert_eq!(tts_probe::worker_jobs(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(tts_probe::active_worker_threads(), baseline_threads + 1);
    let state = slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Tts);
    assert!(state.resident, "worker creation must mark the TTS slot resident");
    assert_eq!(state.actual_backend.as_deref(), Some("sherpa"));
    assert_eq!(state.device.as_deref(), Some("CPU"));
    assert!(
        !exclusive_lock_free(&config_dir, &receipt.package),
        "cached TTS worker must keep its shared package lease"
    );

    // Second synthesis hits the cache: same worker thread, no engine reload.
    let items = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&items);
    let pcm: Vec<i16> = items
        .into_iter()
        .flat_map(|item| item.expect("synthesized PCM chunk"))
        .collect();
    assert!(!pcm.is_empty());
    assert_eq!(
        tts_probe::engine_loads(),
        1,
        "cached TTS worker must not reload the engine"
    );
    assert_eq!(tts_probe::worker_jobs(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(tts_probe::active_worker_threads(), baseline_threads + 1);

    // Unload stops the worker thread, clears the cache and releases the package lock.
    let unload = runtime
        .set_residency(SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        })
        .expect("unload result");
    assert!(unload.confirmed, "unload must be confirmed: {unload:?}");
    assert!(!unload.slot_state.resident);
    assert!(!slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Tts).resident);
    assert_eq!(
        tts_probe::active_worker_threads(),
        baseline_threads,
        "unload must stop the cached TTS worker thread"
    );
    assert!(
        exclusive_lock_free(&config_dir, &receipt.package),
        "unload must release the shared package lease"
    );

    // Cache was cleared: reopening rebuilds the engine on a fresh owner thread.
    let items = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&items);
    assert_eq!(
        tts_probe::engine_loads(),
        2,
        "unloaded TTS cache must rebuild the engine"
    );
    assert_eq!(tts_probe::worker_jobs(), 3);
    assert_eq!(tts_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Tts).resident);

    runtime.set_power_state(false, 2);
    assert_eq!(
        tts_probe::active_worker_threads(),
        baseline_threads,
        "power off must stop the cached TTS worker thread"
    );
    assert!(!slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Tts).resident);
    assert!(
        exclusive_lock_free(&config_dir, &receipt.package),
        "power off must release the shared package lease"
    );
}

#[tokio::test]
async fn sherpa_tts_idle_sweep_stops_worker_and_clears_cache() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let tmp = TempDir::new("tts-sweep");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let root = write_melo_files(&tmp, "melo");
    let receipt = melo_tts_receipt(&root);
    let mut cfg = VoiceConfig::default();
    cfg.default_idle_unload_secs = 1;
    let runtime = VoiceRuntime::new(config_dir.clone(), &cfg, VoiceHostKind::Embedded);
    runtime.set_power_state(true, 1);
    let baseline_threads = tts_probe::active_worker_threads();
    tts_probe::reset_counters();
    let calls = Arc::new(AtomicU64::new(0));
    install_fake_tts(calls);
    let profile = base_tts_profile();

    let open = |rt: Arc<VoiceRuntime>| {
        open_sherpa_tts(
            rt,
            VoiceScope::All,
            receipt.clone(),
            BTreeMap::new(),
            test_ctx(),
            "你好。".to_owned(),
            profile.clone(),
        )
    };

    let items = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&items);
    assert_eq!(tts_probe::engine_loads(), 1);
    assert_eq!(tts_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Tts).resident);
    assert!(!exclusive_lock_free(&config_dir, &receipt.package));

    // Idle TTL elapsed: the sweep unloads the TTS slot, stops the worker and frees the lease.
    let unloaded = runtime.sweep_idle_unloads(Instant::now() + Duration::from_secs(2));
    assert!(
        unloaded.contains(&VoiceSlot::Tts),
        "sweep must report the idle TTS slot: {unloaded:?}"
    );
    assert_eq!(
        tts_probe::active_worker_threads(),
        baseline_threads,
        "sweep must stop the cached TTS worker thread"
    );
    assert!(!slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Tts).resident);
    assert!(
        exclusive_lock_free(&config_dir, &receipt.package),
        "sweep must release the shared package lease"
    );

    // Cache was cleared by the sweep: the next open rebuilds the TTS worker.
    let items = collect_within(open(Arc::clone(&runtime)), 10).await;
    assert_all_ok(&items);
    assert_eq!(tts_probe::engine_loads(), 2);
    assert_eq!(tts_probe::worker_jobs(), 2);
    assert_eq!(tts_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Tts).resident);

    runtime.set_power_state(false, 2);
    assert_eq!(tts_probe::active_worker_threads(), baseline_threads);
    assert!(exclusive_lock_free(&config_dir, &receipt.package));
}

// ───────────────────────────── Existing Sherpa offline (SenseVoice) refiner ─────────────────────────────

#[tokio::test]
async fn sherpa_offline_refiner_sense_voice_still_refines_synchronously() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let tmp = TempDir::new("offline-refiner");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let primary_root = tmp.mkdir("sensevoice");
    tmp.write("sensevoice/model.int8.onnx", b"stub");
    tmp.write("sensevoice/tokens.txt", b"stub");
    tmp.write("sensevoice/silero_vad.onnx", b"stub");
    let primary = make_receipt(
        &primary_root,
        "sherpa:sense-voice-small",
        "SenseVoice Small",
        CatalogEntryKind::Asr,
        layout(&[
            ("model", "model.int8.onnx"),
            ("tokens", "tokens.txt"),
            ("silero_vad", "silero_vad.onnx"),
        ]),
        None,
    );
    let refiner_root = tmp.mkdir("sensevoice-refiner");
    tmp.write("sensevoice-refiner/model.int8.onnx", b"stub");
    tmp.write("sensevoice-refiner/tokens.txt", b"stub");
    let refiner_receipt = make_receipt(
        &refiner_root,
        "sherpa:sense-voice-refiner",
        "SenseVoice Refiner",
        CatalogEntryKind::Asr,
        layout(&[
            ("model", "model.int8.onnx"),
            ("tokens", "tokens.txt"),
        ]),
        None,
    );
    write_receipt_atomic(&config_dir, &refiner_receipt).unwrap();
    let runtime = VoiceRuntime::new(
        config_dir.clone(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let baseline_threads = asr_probe::active_worker_threads();
    asr_probe::reset_counters();
    asr_probe::install_backend_factory(Some(Box::new(|_package_id, online, sherpa_refiner| {
        assert!(!online, "SenseVoice must resolve to the offline primary recipe");
        assert!(
            sherpa_refiner,
            "Sherpa refiner config must be handed to the owning worker"
        );
        Ok(Box::new(FakeOfflineBackend::new(true)) as Box<dyn AsrBackend>)
    })));
    let refiner_binding = VoiceBinding::Package {
        package: refiner_receipt.package.clone(),
        runtime: None,
        options: BTreeMap::new(),
    };
    let events = collect_within(
        open_sherpa_asr(
            Arc::clone(&runtime),
            VoiceScope::All,
            primary.clone(),
            refiner_binding,
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(vec![speech_chunk(), silence_chunk()])),
        ),
        10,
    )
    .await;
    assert_all_ok(&events);
    assert_eq!(started_count(&events), 1, "events: {events:?}");
    assert!(
        partials_of(&events).is_empty(),
        "synchronous Sherpa refiner must not emit async preview partials: {events:?}"
    );
    assert_eq!(
        finals_of(&events),
        vec!["refined pass".to_owned()],
        "Sherpa offline refiner must still refine the first pass: {events:?}"
    );
    assert_eq!(asr_probe::engine_loads(), 1);
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads + 1);
    assert!(slot_snapshot(&runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert!(
        !exclusive_lock_free(&config_dir, &primary.package),
        "cached worker must lease the primary package"
    );
    assert!(
        !exclusive_lock_free(&config_dir, &refiner_receipt.package),
        "cached worker must lease the refiner package too"
    );

    runtime.set_power_state(false, 2);
    assert_eq!(asr_probe::active_worker_threads(), baseline_threads);
    assert!(exclusive_lock_free(&config_dir, &primary.package));
    assert!(exclusive_lock_free(&config_dir, &refiner_receipt.package));
}

// ───────────────────────────── X-ASR + transcribe_cpp second pass (B3-1) ─────────────────────────────

#[tokio::test]
async fn x_asr_transcribe_cpp_refiner_emits_preview_and_single_refined_final() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let fixture = tc_xasr_fixture("tc-refine-ok", "echo_bytes=1\n", None);
    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, crash);

    let events = collect_within(
        open_sherpa_asr(
            Arc::clone(&fixture.runtime),
            VoiceScope::All,
            fixture.xasr.clone(),
            fixture.refiner_binding.clone(),
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(vec![speech_chunk(), silence_chunk()])),
        ),
        10,
    )
    .await;
    assert_all_ok(&events);
    assert_eq!(
        speech_kinds(&events),
        vec!["started", "partial", "final"],
        "first pass previews as Partial and the refined text is the only Final: {events:?}"
    );
    assert_eq!(partials_of(&events), vec!["first pass".to_owned()]);
    assert_eq!(
        finals_of(&events),
        vec!["refined-8448".to_owned()],
        "exactly one Final carrying the transcribe_cpp refinement of the utterance PCM: {events:?}"
    );

    let log = std::fs::read_to_string(fixture.tmp.path().join("tc-refiner/log.txt")).unwrap_or_default();
    assert!(
        log.contains("event=load"),
        "transcribe_cpp refiner must load the bound model, log:\n{log}"
    );
    assert!(
        log.contains("event=run"),
        "finished first pass must route into the transcribe_cpp refiner, log:\n{log}"
    );
    assert!(
        log.contains("pcm_bytes=8448"),
        "the complete utterance (1600 + 512 i16 samples, 8448 f32 bytes) must reach refine_utterance, log:\n{log}"
    );
    assert!(
        fixture
            .runtime
            .get_or_init_tc_supervisor()
            .worker_pid()
            .is_some(),
        "successful refinement keeps the transcribe_cpp worker resident"
    );
    assert!(slot_snapshot(&fixture.runtime, VoiceScope::All, VoiceSlot::Asr).resident);
    assert!(
        !exclusive_lock_free(&fixture.config_dir, &fixture.xasr.package),
        "cached ASR worker must lease the primary package"
    );
    assert!(
        !exclusive_lock_free(&fixture.config_dir, &fixture.tc_package),
        "cached ASR worker must lease the refiner package too"
    );
}

#[tokio::test]
async fn x_asr_transcribe_cpp_refiner_timeout_falls_back_to_first_pass_once() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    // Wait budget is 1200 ms; the mock loads quickly and then hangs in Run until canceled.
    let fixture = tc_xasr_fixture("tc-refine-timeout", "hang=1\n", Some(1_200));
    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, crash);

    let started = Instant::now();
    let events = collect_within(
        open_sherpa_asr(
            Arc::clone(&fixture.runtime),
            VoiceScope::All,
            fixture.xasr.clone(),
            fixture.refiner_binding.clone(),
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(vec![speech_chunk(), silence_chunk()])),
        ),
        10,
    )
    .await;
    assert_all_ok(&events);
    assert_eq!(
        speech_kinds(&events),
        vec!["started", "partial", "final"],
        "timeout must still emit exactly one Final: {events:?}"
    );
    assert_eq!(partials_of(&events), vec!["first pass".to_owned()]);
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned()],
        "timed-out second pass must degrade to the first-pass text exactly once: {events:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "bounded wait must return promptly, took {:?}",
        started.elapsed()
    );
    let log = std::fs::read_to_string(fixture.tmp.path().join("tc-refiner/log.txt")).unwrap_or_default();
    assert!(
        log.contains("event=run"),
        "the refiner must have accepted Run before the bounded wait expired, log:\n{log}"
    );
}

#[tokio::test]
async fn x_asr_transcribe_cpp_refiner_load_failure_falls_back_to_first_pass_once() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let fixture = tc_xasr_fixture("tc-refine-fail", "fail_load=1\n", None);
    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, crash);

    let events = collect_within(
        open_sherpa_asr(
            Arc::clone(&fixture.runtime),
            VoiceScope::All,
            fixture.xasr.clone(),
            fixture.refiner_binding.clone(),
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(vec![speech_chunk(), silence_chunk()])),
        ),
        10,
    )
    .await;
    assert_all_ok(&events);
    assert_eq!(
        speech_kinds(&events),
        vec!["started", "partial", "final"],
        "failed second pass must still emit exactly one Final: {events:?}"
    );
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned()],
        "failed refinement must degrade to the first-pass text: {events:?}"
    );
    let log = std::fs::read_to_string(fixture.tmp.path().join("tc-refiner/log.txt")).unwrap_or_default();
    assert!(
        log.contains("event=load"),
        "the refiner load must have been attempted, log:\n{log}"
    );
    assert!(
        !log.contains("event=run"),
        "a model that failed to load must not receive Run, log:\n{log}"
    );
}

#[tokio::test]
async fn x_asr_transcribe_cpp_refiner_discards_superseded_utterance_result() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    // Default waitTimeoutMs (2500 ms) with a 300 ms mock delay: the first refinement is still
    // in flight when the next utterance starts.
    let fixture = tc_xasr_fixture("tc-refine-supersede", "echo_bytes=1\ndelay_ms=300\n", None);
    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, crash);

    let chunks = vec![
        speech_chunk(),
        silence_chunk(),
        vec![1200i16; 800],
        silence_chunk(),
    ];
    let events = collect_within(
        open_sherpa_asr(
            Arc::clone(&fixture.runtime),
            VoiceScope::All,
            fixture.xasr.clone(),
            fixture.refiner_binding.clone(),
            BTreeMap::new(),
            test_ctx(),
            Box::pin(stream::iter(chunks)),
        ),
        15,
    )
    .await;
    assert_all_ok(&events);
    assert_eq!(
        speech_kinds(&events),
        vec!["started", "partial", "final", "started", "partial", "final"],
        "two utterances, each with preview + single Final: {events:?}"
    );
    assert_eq!(started_count(&events), 2);
    assert_eq!(
        finals_of(&events),
        vec!["first pass".to_owned(), "refined-5248".to_owned()],
        "the superseded utterance commits its first pass and its late refinement must be dropped: {events:?}"
    );
    let log = std::fs::read_to_string(fixture.tmp.path().join("tc-refiner/log.txt")).unwrap_or_default();
    assert!(
        log.contains("pcm_bytes=5248"),
        "the second utterance (800 + 512 samples, 5248 f32 bytes) must be refined, log:\n{log}"
    );
}

#[tokio::test]
async fn b2_1_off_mode_sherpa_self_test_releases_worker_thread_residency_and_package_locks() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let dir = TempDir::new("b2-1-off-sherpa-selftest");
    // Build a Sherpa ASR package + Silero VAD placeholder and use the deterministic test seam
    // to exercise the full `execute_daemon_self_test` lifecycle while assistant power is Off.
    dir.write("asr/model.onnx", b"fake-onnx");
    dir.write("asr/tokens.txt", b"a 1\n");
    dir.write("vad/silero_vad.onnx", b"fake-vad");

    let mut vad_receipt = make_receipt(
        &dir.path().join("vad"),
        "sherpa:silero-vad",
        "Silero VAD",
        CatalogEntryKind::Runtime,
        layout(&[("model", "silero_vad.onnx")]),
        None,
    );
    vad_receipt.package.id = "sherpa:silero-vad".to_owned();
    write_receipt_atomic(dir.path(), &vad_receipt).expect("write vad receipt");

    let mut asr_receipt = make_receipt(
        &dir.path().join("asr"),
        "sherpa:sensevoice-zh-en-ja-ko-yue",
        "SenseVoice",
        CatalogEntryKind::Asr,
        layout(&[("model", "model.onnx"), ("tokens", "tokens.txt")]),
        None,
    );
    asr_receipt.dependencies = vec![vad_receipt.package.clone()];
    write_receipt_atomic(dir.path(), &asr_receipt).expect("write asr receipt");

    // Power is Off (`new_with_power(..., false)`).
    let runtime = VoiceRuntime::new_with_power(
        dir.path().to_path_buf(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
        false,
    );
    assert!(!runtime.is_powered_on());

    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, crash);
    let before_threads = asr_probe::active_worker_threads();

    let test_receipt = kiki_dive_runtime::models::voice::self_test::execute_daemon_self_test(
        Arc::clone(&runtime),
        kiki_dive_contract::voice_hub::DaemonVoiceSelfTestPayload {
            config_dir_id: dir.path().to_string_lossy().into_owned(),
            operation_id: "op-off-sherpa-asr".to_owned(),
            slot: VoiceSlot::Asr,
            package: Some(asr_receipt.package.clone()),
            runtime: None,
            profile_id: None,
            options: BTreeMap::new(),
            text: None,
            sample_id: None,
            sample_path: None,
        },
        CancellationToken::new(),
    )
    .await;
    // The fake ASR returns "first pass", which triggers keyword_mismatch on the built-in zh-en
    // probe; either way the worker genuinely loaded, ran inference, and returned.
    assert!(
        test_receipt.ok
            || test_receipt
                .error
                .as_ref()
                .is_some_and(|e| e.code == "keyword_mismatch"),
        "self-test must reach real ASR decode stage: {test_receipt:?}"
    );
    assert_eq!(
        asr_probe::active_worker_threads(),
        before_threads,
        "B2-1: Off-mode Sherpa ASR self-test must deterministically exit its worker thread"
    );
    assert!(
        runtime
            .snapshot()
            .bindings
            .iter()
            .all(|b| !b.resident),
        "B2-1: Off-mode self-test must never mark any slot resident"
    );
    // Exclusive package locks for BOTH model and VAD dependency must be genuinely acquired (`Some`).
    let _excl_model = PackageLeaseLock::try_acquire_exclusive(dir.path(), &asr_receipt.package)
        .expect("model exclusive lock probe")
        .expect("B1-2/B2-1: model exclusive lock must be free immediately after Off self-test");
    let _excl_vad = PackageLeaseLock::try_acquire_exclusive(dir.path(), &vad_receipt.package)
        .expect("dep exclusive lock probe")
        .expect("B1-2/B2-1: dep exclusive lock must be free immediately after Off self-test");
}

struct ScopedEnvVar {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl ScopedEnvVar {
    fn set(key: &'static str, val: impl AsRef<std::ffi::OsStr>) -> Self {
        let prev = std::env::var_os(key);
        unsafe {
            std::env::set_var(key, val);
        }
        Self { key, prev }
    }
}

impl Drop for ScopedEnvVar {
    fn drop(&mut self) {
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn extract_pids_from_log(log: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in log.lines() {
        if let Some(rest) = line.strip_prefix("pid=")
            && let Some(tok) = rest.split_whitespace().next()
            && let Ok(pid) = tok.parse::<u32>()
            && !pids.contains(&pid)
        {
            pids.push(pid);
        }
    }
    pids
}

fn is_os_pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("tasklist");
        cmd.args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]);
        cmd.creation_flags(0x0800_0000);
        match cmd.output() {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout);
                text.contains(&format!(",\"{pid}\","))
            }
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
}

#[tokio::test]
async fn b2_1_off_mode_sherpa_self_test_with_saved_tc_refiner_releases_refiner_worker_and_locks() {
    let _seam = seam_guard();
    let dir = TempDir::new("b2-1-off-sherpa-with-tc-refiner");
    dir.write("asr/model.onnx", b"fake-onnx");
    dir.write("asr/tokens.txt", b"a 1\n");
    dir.write("vad/silero_vad.onnx", b"fake-vad");
    dir.write("refiner/qwen3.gguf", b"GGUFmock-refiner");

    let mut vad_receipt = make_receipt(
        &dir.path().join("vad"),
        "sherpa:silero-vad",
        "Silero VAD",
        CatalogEntryKind::Runtime,
        layout(&[("model", "silero_vad.onnx")]),
        None,
    );
    vad_receipt.package.id = "sherpa:silero-vad".to_owned();
    write_receipt_atomic(dir.path(), &vad_receipt).expect("write vad receipt");

    let mut asr_receipt = make_receipt(
        &dir.path().join("asr"),
        "sherpa:sensevoice-zh-en-ja-ko-yue",
        "SenseVoice",
        CatalogEntryKind::Asr,
        layout(&[("model", "model.onnx"), ("tokens", "tokens.txt")]),
        None,
    );
    asr_receipt.dependencies = vec![vad_receipt.package.clone()];
    write_receipt_atomic(dir.path(), &asr_receipt).expect("write asr receipt");

    let tc_refiner_pkg = PackageRef {
        id: "tc:qwen3-asr-refiner-off".to_owned(),
        revision: "v1".to_owned(),
        package_key: "tc-qwen3-asr-refiner-off".to_owned(),
        target: "windows-x64".to_owned(),
    };
    let tc_receipt = InstalledPackageReceipt {
        package: tc_refiner_pkg.clone(),
        engine: "transcribe_cpp".to_owned(),
        kind: CatalogEntryKind::Asr,
        name: "Qwen3 Refiner".to_owned(),
        ownership: PackageOwnership::Managed,
        verification_level: VerificationLevel::UpstreamDigest,
        installed_at_ms: 0,
        root_path: dir.path().join("refiner").to_string_lossy().into_owned(),
        total_bytes: 16,
        expanded_bytes: 16,
        files: Vec::new(),
        layout: layout(&[("model", "qwen3.gguf")]),
        dependencies: Vec::new(),
        runtime_ref: None,
        missing_runtime: false,
        source_summary: None,
        needs_relocate: false,
        pending_cleanup: false,
        probed_capabilities: None,
    };
    write_receipt_atomic(dir.path(), &tc_receipt).expect("write tc refiner receipt");

    // Install mock transcribe worker and EXPLICITLY pin `KIKI_VOICE_TRANSCRIBE_EXE` via RAII guard
    // BEFORE `SeamReset`, so standalone `--exact` execution works identically even when the outer
    // test environment exports a real release `voice-transcribe.exe` (and restores it on drop).
    let bin_dir = dir.path().join("voice").join("bin");
    std::fs::create_dir_all(&bin_dir).expect("create voice bin dir");
    let worker_exe = bin_dir.join(format!("voice-transcribe{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(mock_tc_worker_exe(), &worker_exe).expect("copy mock tc worker");
    let _env_guard = ScopedEnvVar::set("KIKI_VOICE_TRANSCRIBE_EXE", &worker_exe);
    let _reset = SeamReset;
    let log_path = bin_dir.join("log.txt");
    std::fs::write(bin_dir.join("mock.cfg"), "text=你好 语音 测试 OK\n")
        .expect("write mock worker cfg");

    let mut cfg = VoiceConfig::default();
    let mut refiner_opts = BTreeMap::new();
    refiner_opts.insert("waitTimeoutMs".to_owned(), json!(5000));
    cfg.set_desired_binding(
        VoiceScope::All,
        VoiceSlot::Refiner,
        VoiceBinding::Package {
            package: tc_refiner_pkg.clone(),
            runtime: None,
            options: refiner_opts,
        },
    );
    let runtime = VoiceRuntime::new_with_power(
        dir.path().to_path_buf(),
        &cfg,
        VoiceHostKind::Embedded,
        false,
    );
    assert!(!runtime.is_powered_on());

    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, crash);
    let before_threads = asr_probe::active_worker_threads();

    // ── Phase 1: normal completion through ephemeral TC second pass ──
    let test_receipt = kiki_dive_runtime::models::voice::self_test::execute_daemon_self_test(
        Arc::clone(&runtime),
        kiki_dive_contract::voice_hub::DaemonVoiceSelfTestPayload {
            config_dir_id: dir.path().to_string_lossy().into_owned(),
            operation_id: "op-off-sherpa-with-tc-refiner".to_owned(),
            slot: VoiceSlot::Asr,
            package: Some(asr_receipt.package.clone()),
            runtime: None,
            profile_id: None,
            options: BTreeMap::new(),
            text: None,
            sample_id: None,
            sample_path: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(
        test_receipt.ok,
        "B2-1: Off self-test with saved TC second pass must complete through TC refiner: {test_receipt:?}"
    );
    assert_eq!(
        test_receipt.transcript.as_deref(),
        Some("你好 语音 测试 OK"),
        "B2-1: Off self-test transcript must carry the TC second-pass refined output"
    );
    let worker_log = std::fs::read_to_string(&log_path).expect("TC refiner worker must have run");
    assert!(
        worker_log.contains("event=run"),
        "B2-1: TC second pass must genuinely reach Run stage: {worker_log}"
    );
    let phase1_pids = extract_pids_from_log(&worker_log);
    assert!(!phase1_pids.is_empty(), "expected ephemeral TC worker PID in log: {worker_log}");
    for pid in &phase1_pids {
        assert!(
            !is_os_pid_alive(*pid),
            "B2-1: ephemeral TC worker PID {pid} must have exited after Off self-test"
        );
    }
    assert_eq!(
        asr_probe::active_worker_threads(),
        before_threads,
        "B2-1: Sherpa ASR worker thread must exit"
    );
    assert!(
        runtime.get_or_init_tc_supervisor().worker_pid().is_none(),
        "B2-1: shared TC supervisor must stay empty after Off self-test with TC refiner"
    );
    assert!(
        runtime.snapshot().bindings.iter().all(|b| !b.resident),
        "B2-1: neither ASR nor Refiner slot may be marked resident after Off self-test"
    );
    // All three package locks (Sherpa ASR, Silero VAD dep, AND TC Refiner) must be genuinely `Some`.
    {
        let _excl_model = PackageLeaseLock::try_acquire_exclusive(dir.path(), &asr_receipt.package)
            .expect("model lock probe")
            .expect("B2-1: Sherpa model exclusive lock must be Some after Off self-test");
        let _excl_vad = PackageLeaseLock::try_acquire_exclusive(dir.path(), &vad_receipt.package)
            .expect("vad lock probe")
            .expect("B2-1: VAD exclusive lock must be Some after Off self-test");
        let _excl_refiner = PackageLeaseLock::try_acquire_exclusive(dir.path(), &tc_refiner_pkg)
            .expect("refiner lock probe")
            .expect("B2-1: TC refiner exclusive lock must be Some after Off self-test");
    }

    // ── Phase 2: slow 12s TC Load hits 500ms waitTimeoutMs -> MUST kill the loading worker PID
    //    promptly (never wait out 12s or 6s shutdown timeout) and release all 3 exclusive locks.
    let _ = std::fs::remove_file(&log_path);
    std::fs::write(bin_dir.join("mock.cfg"), "load_delay_ms=12000\ntext=你好 语音 测试 OK\n")
        .expect("write slow load mock cfg");
    let mut slow_cfg = VoiceConfig::default();
    let mut slow_opts = BTreeMap::new();
    slow_opts.insert("waitTimeoutMs".to_owned(), json!(500));
    slow_cfg.set_desired_binding(
        VoiceScope::All,
        VoiceSlot::Refiner,
        VoiceBinding::Package {
            package: tc_refiner_pkg.clone(),
            runtime: None,
            options: slow_opts,
        },
    );
    let slow_runtime = VoiceRuntime::new_with_power(
        dir.path().to_path_buf(),
        &slow_cfg,
        VoiceHostKind::Embedded,
        false,
    );
    let slow_started = Instant::now();
    let slow_receipt = kiki_dive_runtime::models::voice::self_test::execute_daemon_self_test(
        Arc::clone(&slow_runtime),
        kiki_dive_contract::voice_hub::DaemonVoiceSelfTestPayload {
            config_dir_id: dir.path().to_string_lossy().into_owned(),
            operation_id: "op-off-sherpa-slow-tc-load".to_owned(),
            slot: VoiceSlot::Asr,
            package: Some(asr_receipt.package.clone()),
            runtime: None,
            profile_id: None,
            options: BTreeMap::new(),
            text: None,
            sample_id: None,
            sample_path: None,
        },
        CancellationToken::new(),
    )
    .await;
    let slow_elapsed = slow_started.elapsed();
    assert!(
        slow_elapsed < Duration::from_secs(4),
        "B2-1: slow 12s TC Load must cancel promptly on 500ms timeout, took {:?}",
        slow_elapsed
    );
    assert!(
        slow_receipt.ok
            || slow_receipt
                .error
                .as_ref()
                .is_some_and(|e| e.code == "keyword_mismatch"),
        "B2-1: slow Load timeout must fall back to first-pass Sherpa decode: {slow_receipt:?}"
    );
    let slow_log = std::fs::read_to_string(&log_path).expect("slow TC worker log must exist");
    assert!(
        slow_log.contains("event=load_begin") && !slow_log.contains("event=load "),
        "B2-1: slow TC worker must have entered Load and been killed before completing Load: {slow_log}"
    );
    let slow_pids = extract_pids_from_log(&slow_log);
    assert!(!slow_pids.is_empty(), "expected slow TC worker PID in log: {slow_log}");
    for pid in &slow_pids {
        assert!(
            !is_os_pid_alive(*pid),
            "B2-1: cancelled slow-Load TC worker PID {pid} must be truly exited at OS level"
        );
    }
    assert_eq!(asr_probe::active_worker_threads(), before_threads);
    let _excl_model2 = PackageLeaseLock::try_acquire_exclusive(dir.path(), &asr_receipt.package)
        .expect("model lock probe 2")
        .expect("B2-1: Sherpa model exclusive lock must be Some immediately after slow Load cancel");
    let _excl_vad2 = PackageLeaseLock::try_acquire_exclusive(dir.path(), &vad_receipt.package)
        .expect("vad lock probe 2")
        .expect("B2-1: VAD exclusive lock must be Some immediately after slow Load cancel");
    let _excl_refiner2 = PackageLeaseLock::try_acquire_exclusive(dir.path(), &tc_refiner_pkg)
        .expect("refiner lock probe 2")
        .expect("B2-1: TC refiner exclusive lock must be Some immediately after slow Load cancel");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b0_1_b0_3_unload_unrelated_scope_preserves_active_cached_sherpa_asr_stream() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    let dir = TempDir::new("b0-1-b0-3-cached-sherpa-cross-scope-unload");
    dir.write("asr/model.onnx", b"fake-onnx");
    dir.write("asr/tokens.txt", b"a 1\n");
    dir.write("vad/silero_vad.onnx", b"fake-vad");

    let mut vad_receipt = make_receipt(
        &dir.path().join("vad"),
        "sherpa:silero-vad",
        "Silero VAD",
        CatalogEntryKind::Runtime,
        layout(&[("model", "silero_vad.onnx")]),
        None,
    );
    vad_receipt.package.id = "sherpa:silero-vad".to_owned();
    write_receipt_atomic(dir.path(), &vad_receipt).expect("write vad receipt");

    let mut asr_receipt = make_receipt(
        &dir.path().join("asr"),
        "sherpa:sensevoice-zh-en-ja-ko-yue",
        "SenseVoice",
        CatalogEntryKind::Asr,
        layout(&[("model", "model.onnx"), ("tokens", "tokens.txt")]),
        None,
    );
    asr_receipt.dependencies = vec![vad_receipt.package.clone()];
    write_receipt_atomic(dir.path(), &asr_receipt).expect("write asr receipt");

    let mut cfg = VoiceConfig::default();
    cfg.set_desired_binding(
        VoiceScope::Chat,
        VoiceSlot::Asr,
        VoiceBinding::Package {
            package: asr_receipt.package.clone(),
            runtime: None,
            options: BTreeMap::new(),
        },
    );
    let runtime = VoiceRuntime::new_with_power(
        dir.path().to_path_buf(),
        &cfg,
        VoiceHostKind::Embedded,
        true,
    );
    runtime.set_active_scope(VoiceScope::Chat);

    let crash = Arc::new(AtomicBool::new(false));
    install_fake_asr(false, crash);

    // Open a REAL persistent cached Sherpa ASR stream on Chat scope.
    let (pcm_tx, pcm_rx) = futures::channel::mpsc::unbounded::<Pcm>();
    let speech = runtime.speech_adapter(VoiceScope::Chat);
    let mut events = speech.open(test_ctx(), pcm_rx.boxed());

    // Utterance #1: populate Chat's cached Sherpa ASR worker and verify first Final arrives.
    pcm_tx.unbounded_send(speech_chunk()).unwrap();
    pcm_tx.unbounded_send(silence_chunk()).unwrap();
    pcm_tx.unbounded_send(silence_chunk()).unwrap();
    let mut got_first = false;
    let first_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < first_deadline {
        if let Ok(Some(Ok(SpeechEvent::Final(text)))) =
            tokio::time::timeout(Duration::from_millis(500), events.next()).await
            && !text.is_empty()
        {
            got_first = true;
            break;
        }
    }
    assert!(got_first, "Chat cached Sherpa ASR must deliver utterance #1");
    assert!(
        PackageLeaseLock::try_acquire_exclusive(dir.path(), &asr_receipt.package)
            .expect("lock probe")
            .is_none(),
        "Chat cached Sherpa ASR must hold package lease while active"
    );

    // Unload UNRELATED scope (Skydive:Asr): MUST NOT tear down Chat:Asr's cached Sherpa worker
    // or cancel Chat's active listening stream!
    let rt_unload_skydive = Arc::clone(&runtime);
    let unload_skydive = tokio::task::spawn_blocking(move || {
        rt_unload_skydive.set_residency(kiki_dive_contract::voice_hub::SetVoiceResidencyRequest {
            scope: VoiceScope::Skydive,
            slot: VoiceSlot::Asr,
            action: kiki_dive_contract::voice_hub::VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        })
    })
    .await
    .expect("join skydive unload")
    .expect("unload skydive asr");
    assert!(unload_skydive.confirmed);

    // Utterance #2 on the EXACT SAME live Chat Sherpa stream MUST still succeed!
    pcm_tx.unbounded_send(speech_chunk()).unwrap();
    pcm_tx.unbounded_send(silence_chunk()).unwrap();
    pcm_tx.unbounded_send(silence_chunk()).unwrap();
    let mut got_second = false;
    let second_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < second_deadline {
        match tokio::time::timeout(Duration::from_millis(500), events.next()).await {
            Ok(Some(Ok(SpeechEvent::Final(text)))) if !text.is_empty() => {
                got_second = true;
                break;
            }
            Ok(Some(Err(err))) => panic!("Chat cached Sherpa stream errored after Skydive unload: {err}"),
            Ok(None) => panic!("B0-1/B0-3: Chat cached Sherpa stream was prematurely closed by Skydive unload"),
            _ => {}
        }
    }
    assert!(
        got_second,
        "B0-1/B0-3: Chat active cached Sherpa ASR must keep delivering new finals after unloading Skydive:Asr"
    );

    // Cleanup: close stream and unload Chat:Asr -> now exclusive lock is released (`Some`).
    drop(pcm_tx);
    drop(events);
    let rt_unload_chat = Arc::clone(&runtime);
    let unload_chat = tokio::task::spawn_blocking(move || {
        rt_unload_chat.set_residency(kiki_dive_contract::voice_hub::SetVoiceResidencyRequest {
            scope: VoiceScope::Chat,
            slot: VoiceSlot::Asr,
            action: kiki_dive_contract::voice_hub::VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        })
    })
    .await
    .expect("join chat unload")
    .expect("unload chat asr");
    assert!(unload_chat.confirmed);
    let _excl = PackageLeaseLock::try_acquire_exclusive(dir.path(), &asr_receipt.package)
        .expect("lock probe after chat unload")
        .expect("Chat cached Sherpa package lock must release after Chat:Asr unload");
}

#[tokio::test]
async fn b0_3_on_state_corrupt_onnx_with_valid_protobuf_header_reverts_and_keeps_active() {
    let _seam = seam_guard();
    let _reset = SeamReset;
    // Ensure NO fake hook is installed so real Sherpa/ORT native trial-load rejects the corrupt
    // ONNX graph AFTER passing recipe inference and file existence validation.
    let dir = TempDir::new("b0-3-corrupt-onnx-trial");
    // Valid protobuf varint header bytes (0x08 0x07 ...) >= 16 bytes, which previously fooled
    // header-only validation, yet invalid ONNX ModelProto for Sherpa/ORT.
    let mut forged = vec![0x08u8, 0x07, 0x12, 0x04, b'f', b'a', b'k', b'e'];
    forged.extend_from_slice(&[0xffu8; 64]);
    dir.write("tts/model.onnx", &forged);
    dir.write("tts/tokens.txt", b"a 1\n");
    dir.write("tts/lexicon.txt", b"ni ni3\n");
    let bad_tts = make_receipt(
        &dir.path().join("tts"),
        "sherpa:vits-melo-tts-zh_en-corrupt",
        "MeloTTS Corrupt",
        CatalogEntryKind::Tts,
        layout(&[
            ("model", "model.onnx"),
            ("tokens", "tokens.txt"),
            ("lexicon", "lexicon.txt"),
        ]),
        None,
    );
    write_receipt_atomic(dir.path(), &bad_tts).expect("write corrupt tts receipt");

    let mut cfg = VoiceConfig::default();
    cfg.selection_revision = 10;
    let runtime = VoiceRuntime::new_with_power(
        dir.path().to_path_buf(),
        &cfg,
        VoiceHostKind::External,
        true,
    );
    let ok = runtime
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: dir.path().to_string_lossy().into_owned(),
            session_epoch: 1,
            selection_revision: 11,
            operation_id: "op-good".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::NativeEngine,
            mic_route: None,
        })
        .expect("activate baseline");
    assert_eq!(ok.status, kiki_dive_contract::voice_hub::SelectVoiceStatus::Active);

    let mut opts = BTreeMap::new();
    opts.insert("recipe".to_owned(), json!("melo"));
    let reverted = runtime
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: dir.path().to_string_lossy().into_owned(),
            session_epoch: 1,
            selection_revision: 12,
            operation_id: "op-bad-onnx".to_owned(),
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            binding: VoiceBinding::Package {
                package: bad_tts.package.clone(),
                runtime: None,
                options: opts,
            },
            mic_route: None,
        })
        .expect("corrupt ONNX returns Reverted receipt");
    assert_eq!(
        reverted.status,
        kiki_dive_contract::voice_hub::SelectVoiceStatus::Reverted,
        "B0-3: forged-header corrupt ONNX must fail real trial-load and revert: {reverted:?}"
    );
    let err = reverted.error.as_ref().expect("trial-load error present");
    assert!(
        !err.message.contains("cannot infer sherpa TTS recipe"),
        "B0-3: test must pass recipe inference and hit real native ONNX load failure, got: {}",
        err.message
    );
    assert!(
        err.message.contains("failed trial load") || err.code == "load_failed",
        "B0-3: error must originate from real Sherpa ONNX trial-load: {err:?}"
    );
    assert_eq!(
        reverted.active_binding,
        VoiceBinding::NativeEngine,
        "B0-3: previous active binding must stay intact"
    );
    assert_eq!(
        runtime.effective_binding(VoiceScope::All, VoiceSlot::Tts),
        VoiceBinding::NativeEngine,
        "B0-3: independent readback must confirm previous active binding is preserved"
    );
}
