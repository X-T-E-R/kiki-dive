/// Average the area covered by each output sample. Measuring both sample
/// periods in integer ticks keeps fractional ratios exact across callbacks.
pub struct Converter {
    input_hz: u32,
    output_hz: u32,
    remaining: u32,
    sum: f64,
}

impl Converter {
    pub fn new(input_hz: u32, output_hz: u32) -> Self {
        Self {
            input_hz: input_hz.max(1),
            output_hz: output_hz.max(1),
            remaining: input_hz.max(1),
            sum: 0.0,
        }
    }

    pub fn push(&mut self, value: f32, mut emit: impl FnMut(f32)) {
        let mut ticks = self.output_hz;
        while ticks > 0 {
            let step = self.remaining.min(ticks);
            self.sum += f64::from(value) * f64::from(step);
            self.remaining -= step;
            ticks -= step;
            if self.remaining == 0 {
                emit((self.sum / f64::from(self.input_hz)) as f32);
                self.sum = 0.0;
                self.remaining = self.input_hz;
            }
        }
    }
}

/// 20 ms mono 48 kHz Opus packet size (`48_000 * 20 / 1_000 = 960` samples).
pub const OPUS_FRAME_SAMPLES_48K: usize = 960;

/// Continuous 16 kHz -> 48 kHz mono resampler emitting exact 960-sample (20 ms) frames
/// while preserving fractional converter remainder across callbacks.
pub struct Resampler16kTo48k {
    converter: Converter,
    pending: Vec<i16>,
}

impl Default for Resampler16kTo48k {
    fn default() -> Self {
        Self::new()
    }
}

impl Resampler16kTo48k {
    pub fn new() -> Self {
        Self {
            converter: Converter::new(16_000, 48_000),
            pending: Vec::with_capacity(OPUS_FRAME_SAMPLES_48K),
        }
    }

    pub fn reset(&mut self) {
        self.converter = Converter::new(16_000, 48_000);
        self.pending.clear();
    }

    /// Push arbitrary mono 16 kHz PCM samples and emit complete 960-sample 48 kHz frames.
    pub fn push_16k(&mut self, samples: &[i16], mut on_frame: impl FnMut(Vec<i16>)) {
        for &sample in samples {
            let normalized = f32::from(sample) / 32_768.0;
            self.converter.push(normalized, |out| {
                let clamped = (out * 32_768.0).clamp(f32::from(i16::MIN), f32::from(i16::MAX));
                self.pending.push(clamped.round() as i16);
                if self.pending.len() == OPUS_FRAME_SAMPLES_48K {
                    let frame = std::mem::replace(
                        &mut self.pending,
                        Vec::with_capacity(OPUS_FRAME_SAMPLES_48K),
                    );
                    on_frame(frame);
                }
            });
        }
    }
}

/// Resample mono i16 PCM from an arbitrary source sample rate into 24 kHz mono i16.
pub fn resample_mono_to_24k(input_hz: u32, samples: &[i16]) -> Vec<i16> {
    if samples.is_empty() {
        return Vec::new();
    }
    if input_hz == 24_000 {
        return samples.to_vec();
    }
    let mut converter = Converter::new(input_hz, 24_000);
    let estimated = (samples.len() as u64 * 24_000 / u64::from(input_hz.max(1))) as usize + 8;
    let mut out = Vec::with_capacity(estimated);
    for &sample in samples {
        let normalized = f32::from(sample) / 32_768.0;
        converter.push(normalized, |v| {
            let clamped = (v * 32_768.0).clamp(f32::from(i16::MIN), f32::from(i16::MAX));
            out.push(clamped.round() as i16);
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_16k_to_48k_emits_exact_960_sample_frames_across_split_calls() {
        let mut r = Resampler16kTo48k::new();
        let mut frames = Vec::new();
        // 320 samples at 16 kHz == 960 samples at 48 kHz.
        r.push_16k(&[1_000i16; 120], |f| frames.push(f));
        assert!(frames.is_empty());
        r.push_16k(&[1_000i16; 200], |f| frames.push(f));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 960);
        assert!(frames[0].iter().all(|&s| (s - 1_000).abs() <= 2));
    }
}
