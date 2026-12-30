//! One-click silent capture self-test runner for built-in & custom providers.
//!
//! Absolute silence invariants:
//! - Never opens a physical speaker, never calls `preview_voice`, never triggers `local_fallback`.
//! - ASR feeds the built-in real spoken zh-en fixture (`resolve_builtin_asr_sample`, default
//!   `"builtin-zh-en-short"`) or a user-selected sample file; it never opens the microphone.
//! - TTS synthesizes an editable short phrase and only collects normalized PCM chunks into an
//!   in-memory capture statistics sink (`audio_observed`, `frames`, `peak`, `duration_ms`, ...).
//! - Installed built-in packages run through the same engine entry points as the live runtime,
//!   hold shared `PackageLeaseLock` read leases for the whole test, and always return their leases.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, CustomProviderKind, DaemonVoiceSelfTestPayload, InstalledPackageReceipt,
    VoiceDefinitionKind, VoiceError, VoiceProviderDefinition, VoiceScope, VoiceSlot,
    VoiceTestReceipt,
};
use kiki_dive_contract::TtsBackendKind;
use futures::{StreamExt, stream};
use tokio_util::sync::CancellationToken;

use crate::models::tts::{TTS_SAMPLE_RATE_HZ, TtsSynthesisRequest};
use crate::models::{Ctx, Input, ModelError, Pcm, SpeechEvent};

use super::audio_norm::{float_to_i16, looks_like_wav, resolve_builtin_asr_sample};
use super::custom_http::{open_http_tts_stream_staged, run_http_asr_once_staged};
use super::custom_script::{
    PcmChunkStream, StageFailure, open_script_tts_stream_staged, run_script_asr_once_staged,
};
use super::definitions::{VoiceDefinitionStore, redact_voice_text};
use super::receipts::{PackageLeaseLock, load_receipt};
use super::runtime::VoiceRuntime;

const DEFAULT_SELF_TEST_PHRASE: &str = "你好，静音自检。";
const ASR_INPUT_RATE_HZ: u32 = 16_000;

enum SelfTestOutcome {
    Asr {
        transcript: String,
        expected_keywords: Option<Vec<String>>,
        actual_backend: Option<String>,
        device: Option<String>,
    },
    Tts {
        stats: PcmCaptureStats,
        actual_backend: Option<String>,
        device: Option<String>,
    },
}

struct TestFailure {
    failure: StageFailure,
    tts_stats: Option<PcmCaptureStats>,
    actual_backend: Option<String>,
    device: Option<String>,
}

impl TestFailure {
    fn plain(failure: StageFailure) -> Self {
        Self {
            failure,
            tts_stats: None,
            actual_backend: None,
            device: None,
        }
    }

    fn with_backend(
        mut self,
        actual_backend: Option<String>,
        device: Option<String>,
    ) -> Self {
        self.actual_backend = actual_backend;
        self.device = device;
        self
    }
}

#[derive(Clone, Debug, Default)]
struct PcmCaptureStats {
    chunk_count: u64,
    frames: u64,
    peak: f32,
    source_sample_rate_hz: Option<u32>,
    normalized_sample_rate_hz: Option<u32>,
    first_pcm_ms: Option<u64>,
}

impl PcmCaptureStats {
    fn observe(&mut self, pcm: &[i16], source_hz: Option<u32>, began: Instant) {
        if pcm.is_empty() {
            return;
        }
        self.chunk_count += 1;
        self.frames += pcm.len() as u64;
        self.normalized_sample_rate_hz = Some(TTS_SAMPLE_RATE_HZ);
        if self.source_sample_rate_hz.is_none() {
            self.source_sample_rate_hz = source_hz;
        }
        let mut chunk_peak: i32 = 0;
        let mut saw_nonzero = false;
        for &sample in pcm {
            let magnitude = i32::from(sample).abs();
            if magnitude > chunk_peak {
                chunk_peak = magnitude;
            }
            if sample != 0 {
                saw_nonzero = true;
            }
        }
        let peak = (chunk_peak as f32 / 32_768.0).min(1.0);
        if peak > self.peak {
            self.peak = peak;
        }
        if saw_nonzero && self.first_pcm_ms.is_none() {
            self.first_pcm_ms = Some(began.elapsed().as_millis() as u64);
        }
    }

    fn duration_ms(&self) -> Option<u64> {
        if self.frames == 0 {
            None
        } else {
            Some(self.frames * 1000 / u64::from(TTS_SAMPLE_RATE_HZ))
        }
    }

    fn audio_observed(&self) -> bool {
        self.frames > 0 && self.peak > 0.0
    }
}

fn self_test_ctx(cancel: CancellationToken) -> Ctx {
    Ctx {
        budget: None,
        memory: crate::config::MemoryConfig::default(),
        execution_mode: crate::control::ExecutionMode::default(),
        command_origin: None,
        session_id: "voice-self-test".to_owned(),
        generation_id: 1,
        deadline: tokio::time::Instant::now() + Duration::from_secs(24 * 60 * 60),
        cancellation_token: cancel,
    }
}

fn map_builtin_error(err: ModelError) -> StageFailure {
    let message = err.to_string();
    match err {
        ModelError::Cancelled => StageFailure::cancelled("voice self-test"),
        ModelError::DeadlineExceeded => StageFailure::new(
            "timeout",
            "timeout",
            "built-in engine self-test timed out".to_owned(),
            true,
        ),
        ModelError::Config(_) => StageFailure::new("config", "config_invalid", message, false),
        ModelError::MissingEnv { .. } => {
            StageFailure::new("config", "missing_env", message, false)
        }
        ModelError::Unavailable(_) | ModelError::ConfigFile { .. } => {
            StageFailure::new("load", "unavailable", message, false)
        }
        ModelError::Transport(_) => {
            StageFailure::new("connect", "transport_failed", message, true)
        }
        ModelError::Protocol(_) => StageFailure::new("decode", "decode_failed", message, false),
    }
}

struct AsrSample {
    pcm: Pcm,
    expected_keywords: Option<Vec<String>>,
}

fn keyword_matches(transcript: &str, expected: &[String]) -> Vec<String> {
    let haystack = transcript.to_lowercase();
    expected
        .iter()
        .filter(|keyword| {
            let needle = keyword.trim().to_lowercase();
            !needle.is_empty() && haystack.contains(&needle)
        })
        .cloned()
        .collect()
}

fn load_asr_sample(
    sample_id: Option<&str>,
    sample_path: Option<&str>,
    config_dir: &Path,
) -> Result<AsrSample, StageFailure> {
    let Some(raw_path) = sample_path.filter(|path| !path.trim().is_empty()) else {
        let (pcm, expected_keywords) = resolve_builtin_asr_sample(sample_id).map_err(|err| {
            let message = redact_voice_text(&err.to_string(), &[]);
            match err {
                ModelError::Config(_) => StageFailure::new("config", "config_invalid", message, false),
                _ => StageFailure::new("decode", "sample_decode_failed", message, false),
            }
        })?;
        return Ok(AsrSample {
            pcm,
            expected_keywords: Some(expected_keywords),
        });
    };
    let raw = Path::new(raw_path);
    let path = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        config_dir.join(raw)
    };
    let bytes = std::fs::read(&path).map_err(|err| {
        StageFailure::new(
            "decode",
            "sample_read_failed",
            format!(
                "failed to read ASR self-test sample '{}': {err}",
                path.display()
            ),
            false,
        )
    })?;
    if !looks_like_wav(&bytes) {
        return Err(StageFailure::new(
            "decode",
            "sample_decode_failed",
            "ASR self-test sample must be a RIFF/WAVE file",
            false,
        ));
    }
    let mut reader = hound::WavReader::new(std::io::Cursor::new(&bytes)).map_err(|err| {
        StageFailure::new(
            "decode",
            "sample_decode_failed",
            format!("invalid WAV sample: {err}"),
            false,
        )
    })?;
    let spec = reader.spec();
    if spec.sample_rate == 0 || spec.channels == 0 {
        return Err(StageFailure::new(
            "decode",
            "sample_decode_failed",
            "WAV sample declares zero sample rate or channels",
            false,
        ));
    }
    let channels = usize::from(spec.channels);
    let mono_f32: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Int, 16) => {
            let samples: Vec<i16> = reader
                .samples::<i16>()
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| {
                    StageFailure::new(
                        "decode",
                        "sample_decode_failed",
                        format!("invalid WAV sample data: {err}"),
                        false,
                    )
                })?;
            samples
                .chunks_exact(channels)
                .map(|frame| {
                    let sum: f32 = frame.iter().map(|&s| f32::from(s) / 32_768.0).sum();
                    sum / channels as f32
                })
                .collect()
        }
        (hound::SampleFormat::Float, 32) => {
            let samples: Vec<f32> = reader
                .samples::<f32>()
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| {
                    StageFailure::new(
                        "decode",
                        "sample_decode_failed",
                        format!("invalid WAV float sample data: {err}"),
                        false,
                    )
                })?;
            samples
                .chunks_exact(channels)
                .map(|frame| {
                    let sum: f32 = frame
                        .iter()
                        .map(|&s| if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 })
                        .sum();
                    sum / channels as f32
                })
                .collect()
        }
        (format, bits) => {
            return Err(StageFailure::new(
                "decode",
                "sample_decode_failed",
                format!("unsupported WAV sample format: {format:?} {bits}-bit"),
                false,
            ));
        }
    };
    let pcm: Pcm = if spec.sample_rate == ASR_INPUT_RATE_HZ {
        mono_f32.into_iter().map(float_to_i16).collect()
    } else {
        let mut converter =
            crate::audio::rate::Converter::new(spec.sample_rate, ASR_INPUT_RATE_HZ);
        let mut out = Vec::new();
        for sample in mono_f32 {
            let value = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            converter.push(value, |y| out.push(float_to_i16(y)));
        }
        out
    };
    Ok(AsrSample {
        pcm,
        expected_keywords: None,
    })
}

fn warn_keyword_miss(provider_kind: &str, transcript: &str, expected: &[String]) {
    let hits = keyword_matches(transcript, expected);
    if !expected.is_empty() && hits.is_empty() {
        tracing::warn!(
            provider_kind,
            expected_keyword_count = expected.len(),
            "ASR self-test transcript did not contain any expected keyword; non-empty custom transcript accepted"
        );
    }
}


fn ensure_tts_observed(
    stats: PcmCaptureStats,
    actual_backend: Option<String>,
    device: Option<String>,
) -> Result<SelfTestOutcome, TestFailure> {
    if !stats.audio_observed() {
        let message = if stats.frames == 0 {
            "TTS self-test produced no PCM samples"
        } else {
            "TTS self-test produced only silent PCM samples"
        };
        return Err(TestFailure {
            failure: StageFailure::new("decode", "empty_audio", message, false),
            tts_stats: Some(stats),
            actual_backend,
            device,
        });
    }
    Ok(SelfTestOutcome::Tts {
        stats,
        actual_backend,
        device,
    })
}

async fn collect_tts_stream(
    mut stream: PcmChunkStream,
    cancel: &CancellationToken,
) -> Result<PcmCaptureStats, TestFailure> {
    let began = Instant::now();
    let mut stats = PcmCaptureStats::default();
    loop {
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(TestFailure {
                    failure: StageFailure::cancelled("voice self-test"),
                    tts_stats: Some(stats),
                    actual_backend: None,
                    device: None,
                });
            }
            item = stream.next() => item,
        };
        match item {
            Some(Ok(chunk)) => stats.observe(
                &chunk.pcm,
                Some(chunk.source_sample_rate_hz),
                began,
            ),
            Some(Err(failure)) => {
                return Err(TestFailure {
                    failure,
                    tts_stats: Some(stats),
                    actual_backend: None,
                    device: None,
                });
            }
            None => break,
        }
    }
    Ok(stats)
}

async fn run_definition_self_test(
    config_dir: &Path,
    slot: VoiceSlot,
    draft: &VoiceProviderDefinition,
    sample_id: Option<&str>,
    sample_path: Option<&str>,
    text: Option<&str>,
    cancel: &CancellationToken,
) -> Result<SelfTestOutcome, TestFailure> {
    let is_tts = slot == VoiceSlot::Tts;
    match draft.kind {
        CustomProviderKind::Script => {
            let spec = draft.script.as_ref().ok_or_else(|| {
                TestFailure::plain(StageFailure::config(
                    "script provider is missing its script specification",
                ))
            })?;
            if is_tts {
                let phrase = text
                    .map(str::to_owned)
                    .unwrap_or_else(|| DEFAULT_SELF_TEST_PHRASE.to_owned());
                let stream = open_script_tts_stream_staged(
                    spec.clone(),
                    config_dir.to_path_buf(),
                    phrase,
                    String::new(),
                    String::new(),
                    cancel.clone(),
                );
                let stats = collect_tts_stream(stream, cancel).await.map_err(|f| {
                    f.with_backend(Some("script".to_owned()), Some("capture_silent".to_owned()))
                })?;
                ensure_tts_observed(
                    stats,
                    Some("script".to_owned()),
                    Some("capture_silent".to_owned()),
                )
            } else {
                let sample = load_asr_sample(sample_id, sample_path, config_dir)
                    .map_err(TestFailure::plain)?;
                let transcript = run_script_asr_once_staged(spec, config_dir, &sample.pcm, cancel)
                    .await
                    .map_err(TestFailure::plain)?;
                if transcript.trim().is_empty() {
                    return Err(TestFailure::plain(StageFailure::new(
                        "decode",
                        "empty_transcript",
                        "ASR self-test returned an empty transcript",
                        false,
                    )));
                }
                if let Some(expected) = sample.expected_keywords.as_deref() {
                    warn_keyword_miss("script", &transcript, expected);
                }
                Ok(SelfTestOutcome::Asr {
                    transcript,
                    expected_keywords: sample.expected_keywords,
                    actual_backend: Some("script".to_owned()),
                    device: None,
                })
            }
        }
        CustomProviderKind::Http => {
            let spec = draft.http.as_ref().ok_or_else(|| {
                TestFailure::plain(StageFailure::config(
                    "http provider is missing its http specification",
                ))
            })?;
            let secrets = VoiceDefinitionStore::extract_secrets_for_redaction(draft);
            if is_tts {
                let phrase = text
                    .map(str::to_owned)
                    .unwrap_or_else(|| DEFAULT_SELF_TEST_PHRASE.to_owned());
                let stream = open_http_tts_stream_staged(
                    spec.clone(),
                    secrets,
                    phrase,
                    cancel.clone(),
                    Some(config_dir.to_path_buf()),
                );
                let stats = collect_tts_stream(stream, cancel).await.map_err(|f| {
                    f.with_backend(Some("http".to_owned()), Some("capture_silent".to_owned()))
                })?;
                ensure_tts_observed(
                    stats,
                    Some("http".to_owned()),
                    Some("capture_silent".to_owned()),
                )
            } else {
                let sample = load_asr_sample(sample_id, sample_path, config_dir)
                    .map_err(TestFailure::plain)?;
                let transcript =
                    run_http_asr_once_staged(spec, &secrets, &sample.pcm, cancel, Some(config_dir))
                        .await
                        .map_err(TestFailure::plain)?;
                if transcript.trim().is_empty() {
                    return Err(TestFailure::plain(StageFailure::new(
                        "decode",
                        "empty_transcript",
                        "ASR self-test returned an empty transcript",
                        false,
                    )));
                }
                if let Some(expected) = sample.expected_keywords.as_deref() {
                    warn_keyword_miss("http", &transcript, expected);
                }
                Ok(SelfTestOutcome::Asr {
                    transcript,
                    expected_keywords: sample.expected_keywords,
                    actual_backend: Some("http".to_owned()),
                    device: None,
                })
            }
        }
    }
}

async fn run_package_asr(
    runtime: Arc<VoiceRuntime>,
    receipt: &InstalledPackageReceipt,
    payload: &DaemonVoiceSelfTestPayload,
    ctx: Ctx,
    cancel: &CancellationToken,
) -> Result<SelfTestOutcome, TestFailure> {
    let AsrSample {
        pcm,
        expected_keywords,
    } = load_asr_sample(
        payload.sample_id.as_deref(),
        payload.sample_path.as_deref(),
        runtime.config_dir(),
    )
    .map_err(TestFailure::plain)?;
    let input: Input<Pcm> = stream::iter(vec![pcm]).boxed();
    let scope = runtime.resolve_slot_scope(VoiceScope::All, payload.slot);
    let is_active_pkg = matches!(
        runtime.effective_binding(scope, payload.slot),
        kiki_dive_contract::voice_hub::VoiceBinding::Package { ref package, .. }
            if package == &receipt.package
    );
    let ephemeral = !runtime.is_powered_on() || !is_active_pkg;
    let tc_report: super::transcribe_asr::TranscribeBackendReport =
        Arc::new(std::sync::Mutex::new((None, None)));
    let mut events = match receipt.engine.as_str() {
        "sherpa" => {
            let refiner = runtime.effective_binding(scope, VoiceSlot::Refiner);
            super::sherpa_asr::open_sherpa_asr_with_mode(
                Arc::clone(&runtime),
                scope,
                receipt.clone(),
                refiner,
                payload.options.clone(),
                ctx,
                input,
                ephemeral,
            )
        }
        "transcribe_cpp" => super::transcribe_asr::open_transcribe_asr_with_report(
            Arc::clone(&runtime),
            scope,
            receipt.clone(),
            payload.options.clone(),
            ctx,
            input,
            ephemeral,
            Some(Arc::clone(&tc_report)),
        ),
        other => {
            return Err(TestFailure::plain(StageFailure::config(format!(
                "unsupported local ASR package engine: {other}"
            ))));
        }
    };
    let mut transcript = String::new();
    let mut stream_err: Option<TestFailure> = None;
    loop {
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                stream_err = Some(TestFailure::plain(StageFailure::cancelled("voice self-test")));
                break;
            }
            item = events.next() => item,
        };
        let Some(item) = item else { break };
        match item {
            Ok(SpeechEvent::Final(text)) => {
                if transcript.is_empty() {
                    transcript = text;
                }
            }
            Ok(_) => {}
            Err(err) => {
                stream_err = Some(TestFailure::plain(map_builtin_error(err)));
                break;
            }
        }
    }
    // Drain the stream completely so ephemeral Off-mode worker threads and subprocesses
    // have deterministically exited and released their package locks before returning.
    drop(events);
    let (actual_backend, device) = match receipt.engine.as_str() {
        "transcribe_cpp" => tc_report.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        "sherpa" => (Some("sherpa".to_owned()), Some("CPU".to_owned())),
        _ => (None, None),
    };
    if let Some(err) = stream_err {
        return Err(err.with_backend(actual_backend, device));
    }
    if transcript.trim().is_empty() {
        return Err(
            TestFailure::plain(StageFailure::new(
                "decode",
                "empty_transcript",
                "ASR self-test returned an empty transcript",
                false,
            ))
            .with_backend(actual_backend, device),
        );
    }
    if let Some(expected) = expected_keywords.as_deref()
        && !expected.is_empty()
        && keyword_matches(&transcript, expected).is_empty()
    {
        return Err(
            TestFailure::plain(StageFailure::new(
                "decode",
                "keyword_mismatch",
                "ASR self-test transcript did not contain any expected keyword",
                false,
            ))
            .with_backend(actual_backend, device),
        );
    }
    Ok(SelfTestOutcome::Asr {
        transcript,
        expected_keywords,
        actual_backend,
        device,
    })
}

async fn run_package_tts(
    runtime: Arc<VoiceRuntime>,
    receipt: &InstalledPackageReceipt,
    payload: &DaemonVoiceSelfTestPayload,
    ctx: Ctx,
    cancel: &CancellationToken,
) -> Result<SelfTestOutcome, TestFailure> {
    let phrase = payload
        .text
        .clone()
        .unwrap_or_else(|| DEFAULT_SELF_TEST_PHRASE.to_owned());
    let mut profile = TtsSynthesisRequest::default();
    profile.backend = TtsBackendKind::VoiceHub;
    if let Some(model) = payload.options.get("model").and_then(|value| value.as_str()) {
        profile.model = model.to_owned();
    }
    if let Some(voice) = payload.options.get("voice").and_then(|value| value.as_str()) {
        profile.voice = voice.to_owned();
    }
    let scope = runtime.resolve_slot_scope(VoiceScope::All, payload.slot);
    let is_active_pkg = matches!(
        runtime.effective_binding(scope, payload.slot),
        kiki_dive_contract::voice_hub::VoiceBinding::Package { ref package, .. }
            if package == &receipt.package
    );
    let ephemeral = !runtime.is_powered_on() || !is_active_pkg;
    let ac_report: super::audiocpp_tts::AudioCppBackendReport =
        Arc::new(std::sync::Mutex::new((None, None)));
    let mut chunks = match receipt.engine.as_str() {
        "sherpa" => super::sherpa_tts::open_sherpa_tts_with_mode(
            Arc::clone(&runtime),
            scope,
            receipt.clone(),
            payload.options.clone(),
            ctx,
            phrase,
            profile,
            ephemeral,
        ),
        "audio_cpp" => super::audiocpp_tts::open_audiocpp_tts_with_report(
            Arc::clone(&runtime),
            scope,
            receipt.clone(),
            payload.runtime.clone(),
            payload.options.clone(),
            ctx,
            phrase,
            profile,
            ephemeral,
            Some(Arc::clone(&ac_report)),
        ),
        other => {
            return Err(TestFailure::plain(StageFailure::config(format!(
                "unsupported local TTS package engine: {other}"
            ))));
        }
    };
    let began = Instant::now();
    let mut stats = PcmCaptureStats::default();
    let mut stream_err: Option<StageFailure> = None;
    loop {
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                stream_err = Some(StageFailure::cancelled("voice self-test"));
                break;
            }
            item = chunks.next() => item,
        };
        match item {
            Some(Ok(pcm)) => stats.observe(&pcm, None, began),
            Some(Err(err)) => {
                stream_err = Some(map_builtin_error(err));
                break;
            }
            None => break,
        }
    }
    drop(chunks);
    // `B4-1`: for `audio_cpp`, report ONLY the actual backend/device observed from the running
    // server (`None` when unreported) — never fabricate `"audio_cpp"` or `"capture_silent"`.
    let (actual_backend, device) = match receipt.engine.as_str() {
        "audio_cpp" => ac_report.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        "sherpa" => (Some("sherpa".to_owned()), Some("CPU".to_owned())),
        _ => (None, None),
    };
    if let Some(failure) = stream_err {
        return Err(TestFailure {
            failure,
            tts_stats: Some(stats),
            actual_backend,
            device,
        });
    }
    ensure_tts_observed(stats, actual_backend, device)
}

async fn run_package_self_test(
    runtime: Arc<VoiceRuntime>,
    receipt: &InstalledPackageReceipt,
    payload: &DaemonVoiceSelfTestPayload,
    package_leases: Vec<PackageLeaseLock>,
    cancel: &CancellationToken,
) -> Result<SelfTestOutcome, TestFailure> {
    let run_tts = match receipt.kind {
        CatalogEntryKind::Asr => {
            if payload.slot == VoiceSlot::Tts {
                return Err(TestFailure::plain(StageFailure::config(
                    "installed ASR package cannot be tested in the TTS slot",
                )));
            }
            false
        }
        CatalogEntryKind::Tts => {
            if payload.slot != VoiceSlot::Tts {
                return Err(TestFailure::plain(StageFailure::config(
                    "installed TTS package can only be tested in the TTS slot",
                )));
            }
            true
        }
        _ => {
            return Err(TestFailure::plain(StageFailure::config(
                "installed package is not an ASR or TTS model",
            )));
        }
    };
    let slot = payload.slot;
    // Hold the shared package leases + slot activity guard for the entire async self-test.
    // `begin_lease_guard` never marks `resident = true`; only an engine that actually loads
    // may mark residency through its own lease path.
    let scope = runtime.resolve_slot_scope(VoiceScope::All, slot);
    let guard = runtime.begin_lease_guard(scope, slot, package_leases);
    let ctx = self_test_ctx(cancel.clone());
    let result = if run_tts {
        run_package_tts(Arc::clone(&runtime), receipt, payload, ctx, cancel).await
    } else {
        run_package_asr(Arc::clone(&runtime), receipt, payload, ctx, cancel).await
    };
    drop(guard);
    result
}

fn build_receipt(
    slot: VoiceSlot,
    provider_kind: &str,
    started: Instant,
    outcome: Result<SelfTestOutcome, TestFailure>,
    operation_id: Option<&str>,
    redaction_secrets: &[String],
) -> VoiceTestReceipt {
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok(SelfTestOutcome::Asr {
            transcript,
            expected_keywords,
            actual_backend,
            device,
        }) => VoiceTestReceipt {
            slot,
            provider_kind: provider_kind.to_owned(),
            ok: true,
            stage: "decode".to_owned(),
            elapsed_ms,
            transcript: Some(transcript),
            expected_keywords,
            first_pcm_ms: None,
            source_sample_rate_hz: None,
            normalized_sample_rate_hz: None,
            frames: None,
            duration_ms: None,
            peak: None,
            chunk_count: None,
            audio_observed: false,
            actual_backend,
            device,
            error: None,
        },
        Ok(SelfTestOutcome::Tts {
            stats,
            actual_backend,
            device,
        }) => VoiceTestReceipt {
            slot,
            provider_kind: provider_kind.to_owned(),
            ok: true,
            stage: "decode".to_owned(),
            elapsed_ms,
            transcript: None,
            expected_keywords: None,
            first_pcm_ms: stats.first_pcm_ms,
            source_sample_rate_hz: stats.source_sample_rate_hz,
            normalized_sample_rate_hz: stats.normalized_sample_rate_hz,
            frames: Some(stats.frames),
            duration_ms: stats.duration_ms(),
            peak: Some(stats.peak),
            chunk_count: Some(stats.chunk_count),
            audio_observed: stats.audio_observed(),
            actual_backend,
            device,
            error: None,
        },
        Err(TestFailure {
            failure,
            tts_stats,
            actual_backend,
            device,
        }) => {
            let mut error = VoiceError::new(
                failure.code,
                failure.stage,
                redact_voice_text(&failure.message, redaction_secrets),
                failure.retryable,
            );
            if let Some(op_id) = operation_id
                && !op_id.is_empty()
            {
                error = error.with_operation_id(op_id);
            }
            let stats = tts_stats.unwrap_or_default();
            let (fallback_backend, fallback_device) = match provider_kind {
                "script" | "http" => (
                    Some(provider_kind.to_owned()),
                    (slot == VoiceSlot::Tts).then(|| "capture_silent".to_owned()),
                ),
                _ => (None, None),
            };
            VoiceTestReceipt {
                slot,
                provider_kind: provider_kind.to_owned(),
                ok: false,
                stage: failure.stage.to_owned(),
                elapsed_ms,
                transcript: None,
                expected_keywords: None,
                first_pcm_ms: stats.first_pcm_ms,
                source_sample_rate_hz: stats.source_sample_rate_hz,
                normalized_sample_rate_hz: stats.normalized_sample_rate_hz,
                frames: (stats.frames > 0).then_some(stats.frames),
                duration_ms: stats.duration_ms(),
                peak: (stats.frames > 0).then_some(stats.peak),
                chunk_count: (stats.chunk_count > 0).then_some(stats.chunk_count),
                audio_observed: stats.audio_observed(),
                actual_backend: actual_backend.or(fallback_backend),
                device: device.or(fallback_device),
                error: Some(error),
            }
        }
    }
}

/// Execute a silent self-test inside the resident runtime for an installed package or saved
/// custom provider profile, returning structured stage/audio receipts and releasing leases.
pub async fn execute_daemon_self_test(
    runtime: Arc<VoiceRuntime>,
    payload: DaemonVoiceSelfTestPayload,
    cancel: CancellationToken,
) -> VoiceTestReceipt {
    let started = Instant::now();
    let config_dir = runtime.config_dir().to_path_buf();
    let slot = payload.slot;
    let operation_id = payload.operation_id.clone();
    let mut redaction_secrets: Vec<String> = Vec::new();
    let (provider_kind, outcome) = if let Some(package) = &payload.package {
        match load_receipt(&config_dir, package) {
            Ok(receipt) => {
                let engine = receipt.engine.clone();
                let mut refs = vec![receipt.package.clone()];
                refs.extend(receipt.dependencies.iter().cloned());
                if let Some(rt) = &receipt.runtime_ref {
                    refs.push(rt.clone());
                }
                if let Some(rt) = &payload.runtime {
                    refs.push(rt.clone());
                }
                match runtime.acquire_package_leases(&refs) {
                    Ok(package_leases) => {
                        let result = run_package_self_test(
                            Arc::clone(&runtime),
                            &receipt,
                            &payload,
                            package_leases,
                            &cancel,
                        )
                        .await;
                        (engine, result)
                    }
                    Err(err) => (
                        engine,
                        Err(TestFailure::plain(StageFailure::new(
                            "load",
                            "package_locked",
                            redact_voice_text(&err.message, &[]),
                            true,
                        ))),
                    ),
                }
            }
            Err(err) => (
                "package".to_owned(),
                Err(TestFailure::plain(StageFailure::new(
                    "load",
                    "load_failed",
                    err.message,
                    false,
                ))),
            ),
        }
    } else if let Some(profile_id) = &payload.profile_id {
        let store = VoiceDefinitionStore::for_config_dir(&config_dir);
        match store.get(VoiceDefinitionKind::Provider, profile_id, None) {
            Ok(record) => match record.provider {
                Some(def) => {
                    redaction_secrets = VoiceDefinitionStore::extract_secrets_for_redaction(&def);
                    let kind = match def.kind {
                        CustomProviderKind::Script => "script",
                        CustomProviderKind::Http => "http",
                    };
                    let result = run_definition_self_test(
                        &config_dir,
                        slot,
                        &def,
                        payload.sample_id.as_deref(),
                        payload.sample_path.as_deref(),
                        payload.text.as_deref(),
                        &cancel,
                    )
                    .await;
                    (kind.to_owned(), result)
                }
                None => (
                    "profile".to_owned(),
                    Err(TestFailure::plain(StageFailure::config(format!(
                        "custom provider profile '{profile_id}' has no definition"
                    )))),
                ),
            },
            Err(err) => (
                "profile".to_owned(),
                Err(TestFailure::plain(StageFailure::new(
                    "load",
                    "load_failed",
                    err.message,
                    false,
                ))),
            ),
        }
    } else {
        (
            "unknown".to_owned(),
            Err(TestFailure::plain(StageFailure::config(
                "self-test requires either an installed package or a profile id",
            ))),
        )
    };
    build_receipt(
        slot,
        &provider_kind,
        started,
        outcome,
        Some(&operation_id),
        &redaction_secrets,
    )
}

/// Execute a silent self-test for an unsaved custom provider draft using the exact same
/// execution, normalization, cancellation, and redaction paths as saved profiles.
pub async fn execute_draft_self_test(
    config_dir: PathBuf,
    slot: VoiceSlot,
    draft: VoiceProviderDefinition,
    sample_path: Option<String>,
    text: Option<String>,
    cancel: CancellationToken,
) -> VoiceTestReceipt {
    execute_draft_self_test_with_sample(config_dir, slot, draft, None, sample_path, text, cancel)
        .await
}

pub async fn execute_draft_self_test_with_sample(
    config_dir: PathBuf,
    slot: VoiceSlot,
    draft: VoiceProviderDefinition,
    sample_id: Option<String>,
    sample_path: Option<String>,
    text: Option<String>,
    cancel: CancellationToken,
) -> VoiceTestReceipt {
    let started = Instant::now();
    let provider_kind = match draft.kind {
        CustomProviderKind::Script => "script",
        CustomProviderKind::Http => "http",
    };
    let redaction_secrets = VoiceDefinitionStore::extract_secrets_for_redaction(&draft);
    let outcome = run_definition_self_test(
        &config_dir,
        slot,
        &draft,
        sample_id.as_deref(),
        sample_path.as_deref(),
        text.as_deref(),
        &cancel,
    )
    .await;
    build_receipt(
        slot,
        provider_kind,
        started,
        outcome,
        None,
        &redaction_secrets,
    )
}
