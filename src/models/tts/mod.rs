//! Outbound TTS synthesis contracts and backends (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §4).
//!
//! Synthesis is strictly orthogonal to STT (`crate::models::speech`): every
//! backend implements the thin [`Synthesize`] trait yielding 24 kHz mono s16le
//! [`Pcm`] chunks into the single shared [`crate::audio::AudioBackend`].

pub mod mock;
pub mod openai;
pub mod winrt;

use kiki_dive_contract::{TtsBackendKind, TtsResponseFormat};
use futures::stream;

use super::{Ctx, ModelError, Output, Pcm};

pub use mock::{MockSynthBehavior, MockSynthesizer};
pub use openai::OpenAiCompatibleTts;
pub use winrt::WinRtTts;

/// Canonical playback sample rate for DeskDive TTS (`24 kHz` mono s16le).
pub const TTS_SAMPLE_RATE_HZ: u32 = 24_000;
/// 24 kHz * 2 bytes/sample = 48,000 bytes/sec -> 48 bytes/ms.
pub const TTS_SAMPLES_PER_MS: usize = 24;

/// Per-job synthesis profile resolved from trusted global configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TtsSynthesisRequest {
    pub backend: TtsBackendKind,
    pub endpoint: Option<String>,
    pub model: String,
    pub voice: String,
    pub format: TtsResponseFormat,
    /// Explicitly verified as 24 kHz mono s16le streaming PCM.
    pub verified_pcm_24k_stream: bool,
    pub max_audio_ms: u64,
    pub max_response_bytes: usize,
    pub local_only: bool,
}

impl Default for TtsSynthesisRequest {
    fn default() -> Self {
        Self {
            backend: TtsBackendKind::Disabled,
            endpoint: None,
            model: "tts-1".to_owned(),
            voice: "alloy".to_owned(),
            format: TtsResponseFormat::Pcm,
            verified_pcm_24k_stream: false,
            max_audio_ms: 30_000,
            max_response_bytes: 2_097_152,
            local_only: false,
        }
    }
}

/// Thin synthesis contract: `safe_text` is already sanitized and validated.
/// Whole-body backends yield one [`Pcm`] chunk; streaming backends yield multiple.
pub trait Synthesize: Send + Sync {
    fn open(&self, ctx: Ctx, safe_text: String, profile: TtsSynthesisRequest) -> Output<Pcm>;
}

/// Disabled synthesizer returning immediate unavailable error if invoked.
#[derive(Default)]
pub struct DisabledSynthesizer;

impl Synthesize for DisabledSynthesizer {
    fn open(&self, _ctx: Ctx, _safe_text: String, _profile: TtsSynthesisRequest) -> Output<Pcm> {
        Box::pin(stream::once(async {
            Err(ModelError::Unavailable("TTS backend is disabled".into()))
        }))
    }
}

#[cfg(feature = "voice-hub")]
struct UnboundVoiceHubSynthesizer;

#[cfg(feature = "voice-hub")]
impl Synthesize for UnboundVoiceHubSynthesizer {
    fn open(&self, _ctx: Ctx, _safe_text: String, _profile: TtsSynthesisRequest) -> Output<Pcm> {
        Box::pin(stream::once(async {
            Err(ModelError::Unavailable(
                "voice-hub TTS requires resident VoiceRuntime binding".into(),
            ))
        }))
    }
}

#[cfg(not(feature = "voice-hub"))]
struct UncompiledVoiceHubSynthesizer;

#[cfg(not(feature = "voice-hub"))]
impl Synthesize for UncompiledVoiceHubSynthesizer {
    fn open(&self, _ctx: Ctx, _safe_text: String, _profile: TtsSynthesisRequest) -> Output<Pcm> {
        Box::pin(stream::once(async {
            Err(ModelError::Unavailable(
                "voice-hub TTS backend is not compiled in this build".into(),
            ))
        }))
    }
}

/// Ported verbatim from `nb-speak/packages/dsh-plugin/src/tts.ts:163-169`:
/// normalizes an OpenAI-compatible base URL into `.../v1/audio/speech`.
pub fn resolve_openai_speech_endpoint(base_url: &str) -> Option<String> {
    let clean = base_url.trim().trim_end_matches('/');
    if clean.is_empty() {
        return None;
    }
    if clean.ends_with("/audio/speech") {
        return Some(clean.to_owned());
    }
    if clean.ends_with("/v1") {
        return Some(format!("{clean}/audio/speech"));
    }
    Some(format!("{clean}/v1/audio/speech"))
}

/// Convert streamed s16le byte slices into `i16` samples, carrying an unpaired
/// odd trailing byte across chunk boundaries.
pub fn decode_s16le_streaming_chunk(bytes: &[u8], residual: &mut Option<u8>) -> Vec<i16> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let total = bytes.len() + usize::from(residual.is_some());
    let mut out = Vec::with_capacity(total / 2);
    let mut slice = bytes;
    if let Some(prev) = residual.take() {
        out.push(i16::from_le_bytes([prev, slice[0]]));
        slice = &slice[1..];
    }
    let mut chunks = slice.chunks_exact(2);
    for pair in &mut chunks {
        out.push(i16::from_le_bytes([pair[0], pair[1]]));
    }
    if let Some(&odd) = chunks.remainder().first() {
        *residual = Some(odd);
    }
    out
}

/// Decode an uncompressed RIFF/WAVE PCM16 buffer via [`hound::WavReader`] and
/// resample to 24 kHz mono s16le via the shared [`crate::audio::resample_mono_to_24k`].
pub fn decode_wav_pcm16_to_24k(bytes: &[u8]) -> Result<Pcm, ModelError> {
    #[cfg(not(feature = "audio"))]
    {
        let _ = bytes;
        return Err(ModelError::Unavailable(
            "WAV audio decoding requires the 'audio' feature".into(),
        ));
    }
    #[cfg(feature = "audio")]
    {
        let mut reader = hound::WavReader::new(std::io::Cursor::new(bytes))
            .map_err(|e| ModelError::Protocol(format!("Invalid WAV payload: {e}")))?;
        let spec = reader.spec();
        if spec.sample_format != hound::SampleFormat::Int
            || spec.bits_per_sample != 16
            || spec.channels == 0
            || spec.sample_rate == 0
        {
            return Err(ModelError::Protocol(format!(
                "Unsupported WAV format (format={:?}, bits={}, ch={}, rate={})",
                spec.sample_format, spec.bits_per_sample, spec.channels, spec.sample_rate
            )));
        }
        let channels = usize::from(spec.channels);
        let interleaved: Vec<i16> = reader
            .samples::<i16>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| ModelError::Protocol(format!("Truncated or corrupt WAV samples: {e}")))?;
        if interleaved.is_empty() || interleaved.len() % channels != 0 {
            return Err(ModelError::Protocol(
                "WAV data chunk is empty or misaligned".into(),
            ));
        }
        let mono: Vec<i16> = if channels == 1 {
            interleaved
        } else {
            interleaved
                .chunks_exact(channels)
                .map(|frame| {
                    let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
                    (sum / channels as i32) as i16
                })
                .collect()
        };
        Ok(crate::audio::resample_mono_to_24k(spec.sample_rate, &mono))
    }
}

/// Build the single authoritative TTS synthesizer and normalized synthesis request
/// from resolved Form B configuration, local credentials, and optional resident `VoiceRuntime`.
#[cfg(feature = "voice-hub")]
pub fn build_tts_backend_with_voice_runtime(
    app: &crate::config::AppConfig,
    store: &crate::config::EnvFileStore,
    effective: &kiki_dive_contract::EffectiveDelivery,
    voice_runtime: Option<&std::sync::Arc<crate::models::voice::VoiceRuntime>>,
    scope: kiki_dive_contract::voice_hub::VoiceScope,
) -> (std::sync::Arc<dyn Synthesize>, TtsSynthesisRequest) {
    let (mut synth, req) = build_tts_backend(app, store, effective);
    if effective.tts.backend == TtsBackendKind::VoiceHub
        && let Some(rt) = voice_runtime
    {
        synth = rt.tts_adapter(scope);
    }
    (synth, req)
}

/// Build the single authoritative TTS synthesizer and normalized synthesis request
/// from resolved Form B configuration and local credentials.
pub fn build_tts_backend(
    app: &crate::config::AppConfig,
    store: &crate::config::EnvFileStore,
    effective: &kiki_dive_contract::EffectiveDelivery,
) -> (std::sync::Arc<dyn Synthesize>, TtsSynthesisRequest) {
    let profile_cfg = effective
        .tts
        .profile
        .as_deref()
        .and_then(|name| app.tts_profiles.get(name));
    let mut req = TtsSynthesisRequest {
        backend: effective.tts.backend,
        endpoint: profile_cfg.and_then(|p| p.endpoint.clone()),
        model: profile_cfg
            .and_then(|p| p.model.clone())
            .unwrap_or_else(|| "tts-1".to_owned()),
        voice: profile_cfg
            .and_then(|p| p.voice.clone())
            .unwrap_or_else(|| "alloy".to_owned()),
        format: profile_cfg
            .map(|p| p.format)
            .unwrap_or(TtsResponseFormat::Pcm),
        verified_pcm_24k_stream: profile_cfg
            .map(|p| p.verified_pcm_24k_stream)
            .unwrap_or(false),
        max_audio_ms: effective.tts.max_audio_ms,
        max_response_bytes: effective.tts.max_response_bytes,
        local_only: app.local_only,
    };
    let synth: std::sync::Arc<dyn Synthesize> = match effective.tts.backend {
        TtsBackendKind::Disabled => std::sync::Arc::new(DisabledSynthesizer),
        TtsBackendKind::Winrt => {
            if WinRtTts::is_supported_in_build() {
                std::sync::Arc::new(WinRtTts::new())
            } else {
                tracing::warn!("WinRT TTS requested but this build lacks `winrt-tts`; degrading to disabled");
                req.backend = TtsBackendKind::Disabled;
                std::sync::Arc::new(DisabledSynthesizer)
            }
        }
        TtsBackendKind::OpenAiCompatible => {
            if req.endpoint.as_deref().map(str::trim).unwrap_or("").is_empty() {
                tracing::warn!("OpenAI-compatible TTS profile missing endpoint; degrading to disabled");
                req.backend = TtsBackendKind::Disabled;
                std::sync::Arc::new(DisabledSynthesizer)
            } else {
                let api_key = profile_cfg
                    .and_then(|p| p.key_ref.as_deref())
                    .and_then(|key_ref| match store.resolve_key_ref(key_ref) {
                        Ok(Some(secret)) => Some(secret.expose().to_owned()),
                        Ok(None) => None,
                        Err(err) => {
                            tracing::warn!("TTS credential lookup warning: {err}");
                            None
                        }
                    });
                match OpenAiCompatibleTts::new(api_key) {
                    Ok(client) => std::sync::Arc::new(client),
                    Err(err) => {
                        tracing::warn!("OpenAI-compatible TTS init failed: {err}");
                        req.backend = TtsBackendKind::Disabled;
                        std::sync::Arc::new(DisabledSynthesizer)
                    }
                }
            }
        }
        TtsBackendKind::VoiceHub => {
            #[cfg(feature = "voice-hub")]
            {
                std::sync::Arc::new(UnboundVoiceHubSynthesizer)
            }
            #[cfg(not(feature = "voice-hub"))]
            {
                std::sync::Arc::new(UncompiledVoiceHubSynthesizer)
            }
        }
        TtsBackendKind::Elevenlabs | TtsBackendKind::Bridge => {
            tracing::warn!(
                backend = ?effective.tts.backend,
                "TTS backend is reserved/unmounted in this build; degrading to disabled synthesizer"
            );
            req.backend = TtsBackendKind::Disabled;
            std::sync::Arc::new(DisabledSynthesizer)
        }
    };
    (synth, req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_endpoint_normalization_matches_nb_speak() {
        assert_eq!(
            resolve_openai_speech_endpoint("https://api.openai.com"),
            Some("https://api.openai.com/v1/audio/speech".into())
        );
        assert_eq!(
            resolve_openai_speech_endpoint("https://api.openai.com/v1/"),
            Some("https://api.openai.com/v1/audio/speech".into())
        );
        assert_eq!(
            resolve_openai_speech_endpoint("http://127.0.0.1:8080/v1/audio/speech/"),
            Some("http://127.0.0.1:8080/v1/audio/speech".into())
        );
        assert_eq!(resolve_openai_speech_endpoint("   "), None);
    }

    #[test]
    fn s16le_streaming_chunk_preserves_odd_residual_byte_across_chunks() {
        let s1: i16 = 0x1234;
        let s2: i16 = -12345;
        let mut all = Vec::new();
        all.extend_from_slice(&s1.to_le_bytes());
        all.extend_from_slice(&s2.to_le_bytes());

        let mut residual = None;
        let p1 = decode_s16le_streaming_chunk(&all[..1], &mut residual);
        assert!(p1.is_empty());
        assert_eq!(residual, Some(all[0]));

        let p2 = decode_s16le_streaming_chunk(&all[1..3], &mut residual);
        assert_eq!(p2, vec![s1]);
        assert_eq!(residual, Some(all[2]));

        let p3 = decode_s16le_streaming_chunk(&all[3..], &mut residual);
        assert_eq!(p3, vec![s2]);
        assert_eq!(residual, None);
    }

    #[cfg(feature = "audio")]
    #[test]
    fn hound_wav_decoder_downmixes_stereo_and_resamples_to_24k() {
        let mut cursor = std::io::Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 12_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for _ in 0..120 {
                writer.write_sample(1_000i16).unwrap();
                writer.write_sample(3_000i16).unwrap();
            }
            writer.finalize().unwrap();
        }
        let pcm = decode_wav_pcm16_to_24k(&cursor.into_inner()).unwrap();
        assert_eq!(pcm.len(), 240);
        assert!(pcm.iter().all(|&s| (s - 2_000).abs() <= 1));
    }
}
