//! Windows local WinRT `SpeechSynthesizer` fallback backend.
//!
//! Gated behind `#[cfg(all(target_os = "windows", feature = "winrt-tts"))]`.
//! Synthesizes strictly into an in-memory stream (`SynthesizeTextToStreamAsync`)
//! and feeds decoded 24 kHz mono PCM into the single shared `AudioBackend` —
//! never speaks directly to the sound card.

use futures::stream;

use super::TtsSynthesisRequest;
use crate::models::{Ctx, ModelError, Output, Pcm};

#[derive(Clone, Default)]
pub struct WinRtTts;

impl WinRtTts {
    pub fn new() -> Self {
        Self
    }

    pub const fn is_supported_in_build() -> bool {
        cfg!(all(target_os = "windows", feature = "winrt-tts"))
    }
}

impl super::Synthesize for WinRtTts {
    fn open(&self, ctx: Ctx, safe_text: String, profile: TtsSynthesisRequest) -> Output<Pcm> {
        #[cfg(all(target_os = "windows", feature = "winrt-tts"))]
        {
            Box::pin(stream::once(async move {
                if ctx.cancellation_token.is_cancelled() {
                    return Err(ModelError::Cancelled);
                }
                let max_bytes = profile.max_response_bytes;
                let max_samples = if profile.max_audio_ms == 0 {
                    0
                } else {
                    (profile.max_audio_ms as usize).saturating_mul(super::TTS_SAMPLES_PER_MS)
                };
                let voice = profile.voice.clone();
                let wav = tokio::task::spawn_blocking(move || {
                    synthesize_winrt_wav_bytes(&safe_text, &voice, max_bytes)
                })
                .await
                .map_err(|e| ModelError::Unavailable(format!("WinRT worker join failed: {e}")))??;
                if ctx.cancellation_token.is_cancelled() {
                    return Err(ModelError::Cancelled);
                }
                let pcm = super::decode_wav_pcm16_to_24k(&wav)?;
                if pcm.is_empty() {
                    return Err(ModelError::Protocol("WinRT returned empty WAV".into()));
                }
                if max_samples > 0 && pcm.len() > max_samples {
                    return Err(ModelError::Protocol(format!(
                        "WinRT audio exceeded max_audio_ms ({} ms)",
                        profile.max_audio_ms
                    )));
                }
                Ok(pcm)
            }))
        }
        #[cfg(not(all(target_os = "windows", feature = "winrt-tts")))]
        {
            let _ = (ctx, safe_text, profile);
            Box::pin(stream::once(async {
                Err(ModelError::Unavailable(
                    "WinRT TTS requires Windows with feature `winrt-tts` enabled".into(),
                ))
            }))
        }
    }
}

#[cfg(all(target_os = "windows", feature = "winrt-tts"))]
fn synthesize_winrt_wav_bytes(
    text: &str,
    voice_hint: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, ModelError> {
    use windows::Media::SpeechSynthesis::SpeechSynthesizer;
    use windows::Storage::Streams::DataReader;
    use windows::core::HSTRING;

    let synth = SpeechSynthesizer::new()
        .map_err(|e| ModelError::Unavailable(format!("WinRT SpeechSynthesizer init failed: {e}")))?;

    let hint = voice_hint.trim();
    if !hint.is_empty() && !hint.eq_ignore_ascii_case("default") && !hint.eq_ignore_ascii_case("auto")
    {
        if let Ok(voices) = SpeechSynthesizer::AllVoices() {
            for voice in voices {
                let display = voice
                    .DisplayName()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_default();
                let id = voice
                    .Id()
                    .map(|s| s.to_string_lossy())
                    .unwrap_or_default();
                if display.eq_ignore_ascii_case(hint) || id.eq_ignore_ascii_case(hint) {
                    let _ = synth.SetVoice(&voice);
                    break;
                }
            }
        }
    }

    let htext = HSTRING::from(text);
    let stream = synth
        .SynthesizeTextToStreamAsync(&htext)
        .map_err(|e| ModelError::Unavailable(format!("WinRT SynthesizeTextToStreamAsync failed: {e}")))?
        .join()
        .map_err(|e| ModelError::Unavailable(format!("WinRT synthesis failed: {e}")))?;

    let size = stream
        .Size()
        .map_err(|e| ModelError::Protocol(format!("WinRT stream size error: {e}")))? as usize;
    if size == 0 {
        return Err(ModelError::Protocol("WinRT stream was empty".into()));
    }
    if max_bytes > 0 && size > max_bytes {
        return Err(ModelError::Protocol(format!(
            "WinRT stream exceeded max_response_bytes ({size} > {max_bytes})"
        )));
    }

    let input = stream
        .GetInputStreamAt(0)
        .map_err(|e| ModelError::Protocol(format!("WinRT GetInputStreamAt error: {e}")))?;
    let reader = DataReader::CreateDataReader(&input)
        .map_err(|e| ModelError::Protocol(format!("WinRT DataReader error: {e}")))?;
    reader
        .LoadAsync(size as u32)
        .map_err(|e| ModelError::Protocol(format!("WinRT LoadAsync start error: {e}")))?
        .join()
        .map_err(|e| ModelError::Protocol(format!("WinRT LoadAsync error: {e}")))?;
    let mut buf = vec![0u8; size];
    reader
        .ReadBytes(&mut buf)
        .map_err(|e| ModelError::Protocol(format!("WinRT ReadBytes error: {e}")))?;
    Ok(buf)
}
