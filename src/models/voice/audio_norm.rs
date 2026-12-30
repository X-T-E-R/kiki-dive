//! Shared streaming audio normalization and silent self-test fixture primitives.
//!
//! Reuses `crate::audio::rate::Converter` (persistent cross-chunk resampler — NEVER
//! re-instantiated per chunk) and `crate::models::tts::decode_wav_pcm16_to_24k` /
//! `decode_s16le_streaming_chunk` to normalize Sherpa, audio.cpp, custom scripts,
//! and custom HTTP audio outputs cleanly to 24 kHz mono `i16` PCM.

use std::io::Cursor;

use kiki_dive_contract::voice_hub::{PcmSampleFormat, ScriptAudioFormat};

use crate::audio::rate::Converter;
use crate::models::tts::{TTS_SAMPLE_RATE_HZ, decode_s16le_streaming_chunk, decode_wav_pcm16_to_24k};
use crate::models::{ModelError, Pcm};

/// Persistent streaming PCM normalizer converting arbitrary `(sample_rate_hz, channels, format)`
/// byte streams into 24 kHz mono `i16` PCM while preserving cross-chunk byte/frame residuals
/// and resampler filter state.
pub struct StreamingPcmNormalizer {
    source_hz: u32,
    channels: usize,
    sample_format: PcmSampleFormat,
    residual_bytes: Vec<u8>,
    converter: Option<Converter>,
    total_output_samples: u64,
    peak_abs: f32,
}

impl StreamingPcmNormalizer {
    pub fn new(
        source_hz: u32,
        channels: u16,
        sample_format: PcmSampleFormat,
    ) -> Result<Self, ModelError> {
        if source_hz == 0 {
            return Err(ModelError::Protocol(
                "audio source sampleRateHz must be > 0".into(),
            ));
        }
        let channels = usize::from(channels.max(1));
        let converter = if source_hz != TTS_SAMPLE_RATE_HZ {
            Some(Converter::new(source_hz, TTS_SAMPLE_RATE_HZ))
        } else {
            None
        };
        Ok(Self {
            source_hz,
            channels,
            sample_format,
            residual_bytes: Vec::new(),
            converter,
            total_output_samples: 0,
            peak_abs: 0.0,
        })
    }

    pub fn source_hz(&self) -> u32 {
        self.source_hz
    }

    pub fn total_output_samples(&self) -> u64 {
        self.total_output_samples
    }

    pub fn peak_abs(&self) -> f32 {
        self.peak_abs
    }

    /// Push a chunk of raw interleaved PCM bytes (`s16le` or `f32le`) and emit
    /// normalized 24 kHz mono `i16` PCM samples.
    pub fn push_bytes(&mut self, incoming: &[u8]) -> Pcm {
        if incoming.is_empty() {
            return Vec::new();
        }
        let bytes_per_sample = match self.sample_format {
            PcmSampleFormat::S16le => 2usize,
            PcmSampleFormat::F32le => 4usize,
        };
        let frame_bytes = bytes_per_sample * self.channels;

        // Fast path: mono s16le with existing `decode_s16le_streaming_chunk` residual semantics.
        if self.channels == 1 && self.sample_format == PcmSampleFormat::S16le {
            let mut single_residual = self.residual_bytes.pop();
            let mono_i16 = decode_s16le_streaming_chunk(incoming, &mut single_residual);
            if let Some(b) = single_residual {
                self.residual_bytes.push(b);
            }
            return self.push_mono_i16(&mono_i16);
        }

        self.residual_bytes.extend_from_slice(incoming);
        let full_frames = self.residual_bytes.len() / frame_bytes;
        if full_frames == 0 {
            return Vec::new();
        }
        let consume_bytes = full_frames * frame_bytes;
        let mut mono_f32 = Vec::with_capacity(full_frames);

        for frame in self.residual_bytes[..consume_bytes].chunks_exact(frame_bytes) {
            let mut sum = 0.0f32;
            match self.sample_format {
                PcmSampleFormat::S16le => {
                    for s in frame.chunks_exact(2) {
                        let v = i16::from_le_bytes([s[0], s[1]]);
                        sum += f32::from(v) / 32768.0;
                    }
                }
                PcmSampleFormat::F32le => {
                    for s in frame.chunks_exact(4) {
                        let v = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                        sum += if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
                    }
                }
            }
            mono_f32.push((sum / self.channels as f32).clamp(-1.0, 1.0));
        }

        self.residual_bytes.drain(..consume_bytes);
        self.push_mono_f32(&mono_f32)
    }

    /// Push mono `f32` samples (range `[-1.0, 1.0]`) and emit 24 kHz mono `i16`.
    pub fn push_mono_f32(&mut self, samples: &[f32]) -> Pcm {
        if samples.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(
            (samples.len() as u64 * u64::from(TTS_SAMPLE_RATE_HZ) / u64::from(self.source_hz) + 4)
                as usize,
        );
        if let Some(conv) = self.converter.as_mut() {
            for &sample in samples {
                let clamped = if sample.is_finite() {
                    sample.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                conv.push(clamped, |y| {
                    let s = float_to_i16(y);
                    self.total_output_samples = self.total_output_samples.saturating_add(1);
                    let mag = (f32::from(s).abs() / 32768.0).min(1.0);
                    if mag > self.peak_abs {
                        self.peak_abs = mag;
                    }
                    out.push(s);
                });
            }
        } else {
            for &sample in samples {
                let s = float_to_i16(sample);
                self.record_sample(s);
                out.push(s);
            }
        }
        out
    }

    /// Push mono `i16` samples and emit 24 kHz mono `i16`.
    pub fn push_mono_i16(&mut self, samples: &[i16]) -> Pcm {
        if samples.is_empty() {
            return Vec::new();
        }
        if self.converter.is_none() {
            for &s in samples {
                self.record_sample(s);
            }
            return samples.to_vec();
        }
        let f32s: Vec<f32> = samples.iter().map(|&s| f32::from(s) / 32768.0).collect();
        self.push_mono_f32(&f32s)
    }

    /// Verify no trailing unpaired bytes remain at clean EOF.
    pub fn finish(&self) -> Result<(), ModelError> {
        if !self.residual_bytes.is_empty() {
            return Err(ModelError::Protocol(format!(
                "PCM stream ended with {} unpaired trailing byte(s)",
                self.residual_bytes.len()
            )));
        }
        Ok(())
    }

    fn record_sample(&mut self, sample: i16) {
        self.total_output_samples = self.total_output_samples.saturating_add(1);
        let mag = (f32::from(sample).abs() / 32768.0).min(1.0);
        if mag > self.peak_abs {
            self.peak_abs = mag;
        }
    }
}

pub fn float_to_i16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let clamped = sample.clamp(-1.0, 1.0);
    (clamped * 32767.0).round() as i16
}

/// Detect RIFF/WAVE header prefix.
pub fn looks_like_wav(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

/// Decode a complete WAV buffer (PCM16 or IEEE float 32, mono or multi-channel)
/// into 24 kHz mono `i16` PCM, also returning the original source sample rate.
pub fn decode_wav_any_to_24k(bytes: &[u8]) -> Result<(Pcm, u32), ModelError> {
    if !looks_like_wav(bytes) {
        return Err(ModelError::Protocol(
            "payload does not begin with a valid RIFF/WAVE header".into(),
        ));
    }
    let mut reader = hound::WavReader::new(Cursor::new(bytes))
        .map_err(|e| ModelError::Protocol(format!("invalid WAV stream: {e}")))?;
    let spec = reader.spec();
    if spec.sample_rate == 0 || spec.channels == 0 {
        return Err(ModelError::Protocol(
            "WAV header declares zero sample rate or channels".into(),
        ));
    }
    // Reuse existing `decode_wav_pcm16_to_24k` directly for 16-bit integer WAVs.
    if spec.sample_format == hound::SampleFormat::Int && spec.bits_per_sample == 16 {
        let pcm = decode_wav_pcm16_to_24k(bytes)?;
        return Ok((pcm, spec.sample_rate));
    }
    // Support 32-bit float WAVs as emitted by some TTS engines/scripts.
    if spec.sample_format == hound::SampleFormat::Float && spec.bits_per_sample == 32 {
        let channels = usize::from(spec.channels);
        let raw: Vec<f32> = reader
            .samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| ModelError::Protocol(format!("invalid float WAV samples: {e}")))?;
        let mut mono = Vec::with_capacity(raw.len() / channels);
        for frame in raw.chunks_exact(channels) {
            let avg = frame.iter().copied().sum::<f32>() / channels as f32;
            mono.push(avg.clamp(-1.0, 1.0));
        }
        let mut norm = StreamingPcmNormalizer::new(spec.sample_rate, 1, PcmSampleFormat::F32le)?;
        let out = norm.push_mono_f32(&mono);
        return Ok((out, spec.sample_rate));
    }
    Err(ModelError::Protocol(format!(
        "unsupported WAV format: {:?} {}-bit",
        spec.sample_format, spec.bits_per_sample
    )))
}

/// Decode a whole audio payload (`wav`, `pcm`, or `auto`) into 24 kHz mono `i16` PCM.
pub fn decode_whole_audio_to_24k(
    bytes: &[u8],
    format: ScriptAudioFormat,
    sample_rate_hz: Option<u32>,
    channels: Option<u16>,
    sample_format: Option<PcmSampleFormat>,
) -> Result<(Pcm, u32), ModelError> {
    if bytes.is_empty() {
        return Err(ModelError::Protocol("audio payload was empty".into()));
    }
    let is_wav = match format {
        ScriptAudioFormat::Wav => true,
        ScriptAudioFormat::Pcm => false,
        ScriptAudioFormat::Auto => looks_like_wav(bytes),
    };
    if is_wav {
        return decode_wav_any_to_24k(bytes);
    }
    let hz = sample_rate_hz.ok_or_else(|| {
        ModelError::Config(
            "raw PCM audio requires explicit sampleRateHz (unknown format will not guess 24 kHz)"
                .into(),
        )
    })?;
    let ch = channels.unwrap_or(1);
    let sf = sample_format.unwrap_or(PcmSampleFormat::S16le);
    let mut norm = StreamingPcmNormalizer::new(hz, ch, sf)?;
    let out = norm.push_bytes(bytes);
    norm.finish()?;
    if out.is_empty() {
        return Err(ModelError::Protocol("raw PCM audio decoded zero samples".into()));
    }
    Ok((out, hz))
}

/// Encode 16 kHz mono `i16` PCM into a complete RIFF/WAVE byte buffer.
pub fn encode_pcm16_wav(pcm: &[i16], sample_rate_hz: u32) -> Result<Vec<u8>, ModelError> {
    let mut buf = Cursor::new(Vec::new());
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: sample_rate_hz,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    {
        let mut writer = hound::WavWriter::new(&mut buf, spec)
            .map_err(|e| ModelError::Unavailable(format!("failed to create WAV writer: {e}")))?;
        for &s in pcm {
            writer
                .write_sample(s)
                .map_err(|e| ModelError::Unavailable(format!("failed to write WAV sample: {e}")))?;
        }
        writer
            .finalize()
            .map_err(|e| ModelError::Unavailable(format!("failed to finalize WAV: {e}")))?;
    }
    Ok(buf.into_inner())
}

/// Default built-in ASR self-test sample identifier (short spoken zh-en speech, 16 kHz mono).
pub const BUILTIN_ASR_SAMPLE_ID: &str = "builtin-zh-en-short";

/// Expected keywords spoken in `builtin_zh_en_short.wav` ("你好，语音测试 OK").
pub const BUILTIN_ASR_EXPECTED_KEYWORDS: &[&str] = &["你好", "语音", "测试", "ok"];

/// Real spoken Mandarin + English 16 kHz mono 16-bit PCM WAV synthesized offline ("你好，语音测试 OK").
/// Never played to physical speakers; fed in-memory to ASR self-tests only.
static BUILTIN_ZH_EN_SHORT_WAV: &[u8] = include_bytes!("builtin_zh_en_short.wav");

/// Decode the built-in real spoken zh-en 16 kHz mono probe fixture into `Pcm`.
pub fn builtin_asr_probe_pcm_16k() -> Pcm {
    let mut reader = hound::WavReader::new(Cursor::new(BUILTIN_ZH_EN_SHORT_WAV))
        .expect("embedded builtin_zh_en_short.wav must be a valid RIFF/WAVE");
    debug_assert_eq!(reader.spec().sample_rate, 16_000);
    debug_assert_eq!(reader.spec().channels, 1);
    reader
        .samples::<i16>()
        .filter_map(Result::ok)
        .collect()
}

/// Resolve a built-in ASR self-test sample by `sample_id` (or default when `None` / empty).
/// Returns `(pcm_16k_mono, expected_keywords)`.
pub fn resolve_builtin_asr_sample(sample_id: Option<&str>) -> Result<(Pcm, Vec<String>), ModelError> {
    let id = sample_id.map(str::trim).filter(|s| !s.is_empty());
    match id {
        None | Some(BUILTIN_ASR_SAMPLE_ID) | Some("default") => Ok((
            builtin_asr_probe_pcm_16k(),
            BUILTIN_ASR_EXPECTED_KEYWORDS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        )),
        Some(other) => Err(ModelError::Config(format!(
            "unknown built-in ASR self-test sampleId '{other}'; supported: '{BUILTIN_ASR_SAMPLE_ID}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_normalizer_resamples_48k_stereo_f32le_across_odd_chunks() {
        let mut norm = StreamingPcmNormalizer::new(48_000, 2, PcmSampleFormat::F32le).unwrap();
        // 480 frames (10 ms) of stereo f32le = 480 * 2 * 4 = 3840 bytes.
        let mut raw = Vec::new();
        for i in 0..480 {
            let v = ((i as f32 / 48_000.0) * 440.0 * std::f32::consts::TAU).sin() * 0.5;
            raw.extend_from_slice(&v.to_le_bytes());
            raw.extend_from_slice(&v.to_le_bytes());
        }
        // Feed in prime-sized chunks to test cross-chunk byte/frame residual preservation.
        let mut total_out = Vec::new();
        for chunk in raw.chunks(13) {
            total_out.extend(norm.push_bytes(chunk));
        }
        norm.finish().unwrap();
        assert!(!total_out.is_empty());
        // 10 ms at 24 kHz is ~240 samples.
        assert!((230..=250).contains(&total_out.len()), "len={}", total_out.len());
        assert!(norm.peak_abs() > 0.2);
    }

    #[test]
    fn unpaired_trailing_pcm_bytes_fail_finish() {
        let mut norm = StreamingPcmNormalizer::new(24_000, 1, PcmSampleFormat::S16le).unwrap();
        let _ = norm.push_bytes(&[0x01, 0x02, 0x03]);
        assert!(norm.finish().is_err());
    }

    #[test]
    fn raw_pcm_without_sample_rate_is_rejected_instead_of_guessing_24k() {
        let err = decode_whole_audio_to_24k(&[0u8; 64], ScriptAudioFormat::Pcm, None, None, None)
            .unwrap_err();
        assert!(err.to_string().contains("sampleRateHz"));
    }
}
