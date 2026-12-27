//! Optional OpenH264 Annex-B -> RGBA software decoder (`feature = "openh264-decode"`).
//!
//! Kept strictly opt-in so 60 fps H.264 passthrough consumers (WebCodecs / hardware preview)
//! pay zero CPU decoding overhead unless RGBA pixel frames are explicitly requested.

use std::time::{Duration, Instant};

use image::RgbaImage;
use openh264::formats::YUVSource;

use crate::error::AndroidError;

/// Stateful Annex-B H.264 decoder backed by `openh264::decoder::Decoder`.
pub struct H264StreamDecoder {
    decoder: openh264::decoder::Decoder,
    pending_config: Option<Vec<u8>>,
    scratch: Vec<u8>,
}

impl H264StreamDecoder {
    pub fn new() -> Result<Self, AndroidError> {
        let decoder = openh264::decoder::Decoder::new()
            .map_err(|err| AndroidError::Protocol(format!("openh264 decoder init failed: {err}")))?;
        Ok(Self {
            decoder,
            pending_config: None,
            scratch: Vec::new(),
        })
    }

    /// Feeds one Annex-B H.264 packet (config or frame) and returns an `RgbaImage` when decoded.
    pub fn decode_packet(
        &mut self,
        is_config: bool,
        payload: &[u8],
    ) -> Result<Option<RgbaImage>, AndroidError> {
        if payload.is_empty() {
            return Ok(None);
        }
        if is_config {
            self.pending_config = Some(payload.to_vec());
            return Ok(None);
        }

        let input: &[u8] = if let Some(cfg) = self.pending_config.take() {
            self.scratch.clear();
            self.scratch.reserve(cfg.len() + payload.len());
            self.scratch.extend_from_slice(&cfg);
            self.scratch.extend_from_slice(payload);
            &self.scratch
        } else {
            payload
        };

        let decoded = self
            .decoder
            .decode(input)
            .map_err(|err| AndroidError::Protocol(format!("openh264 decode error: {err}")))?;
        match decoded {
            Some(yuv) => yuv_to_rgba_image(&yuv).map(Some),
            None => Ok(None),
        }
    }
}

/// Converts OpenH264 `DecodedYUV` to `RgbaImage` using SIMD `yuvutils-rs` on Windows when aligned.
pub fn yuv_to_rgba_image(
    yuv: &openh264::decoder::DecodedYUV<'_>,
) -> Result<RgbaImage, AndroidError> {
    let (w, h) = yuv.dimensions();
    if w == 0 || h == 0 {
        return Err(AndroidError::Protocol(format!(
            "decoded YUV frame has zero dimensions ({w}x{h})"
        )));
    }
    let width = u32::try_from(w)
        .map_err(|_| AndroidError::Protocol(format!("decoded width {w} overflows u32")))?;
    let height = u32::try_from(h)
        .map_err(|_| AndroidError::Protocol(format!("decoded height {h} overflows u32")))?;

    #[cfg(windows)]
    if w.is_multiple_of(2) && h.is_multiple_of(2) {
        let (y_stride, u_stride, v_stride) = yuv.strides();
        let planar = yuvutils_rs::YuvPlanarImage {
            y_plane: yuv.y(),
            y_stride: y_stride as u32,
            u_plane: yuv.u(),
            u_stride: u_stride as u32,
            v_plane: yuv.v(),
            v_stride: v_stride as u32,
            width,
            height,
        };
        let mut rgba = vec![255u8; w * h * 4];
        if yuvutils_rs::yuv420_to_rgba(
            &planar,
            &mut rgba,
            width * 4,
            yuvutils_rs::YuvRange::Limited,
            yuvutils_rs::YuvStandardMatrix::Bt601,
        )
        .is_ok()
        {
            return RgbaImage::from_raw(width, height, rgba).ok_or_else(|| {
                AndroidError::Protocol(format!("failed constructing RgbaImage {width}x{height}"))
            });
        }
    }

    let mut rgba = vec![255u8; w * h * 4];
    yuv.write_rgba8(&mut rgba);
    RgbaImage::from_raw(width, height, rgba).ok_or_else(|| {
        AndroidError::Protocol(format!("failed constructing RgbaImage {width}x{height}"))
    })
}

/// Decoded-frame-side rate sampler (e.g. 15 fps thumbnail/tile consumer) that decodes
/// every contiguous H.264 packet in full reference-chain order and only downsamples the
/// emitted RGBA frames, avoiding P-frame reference corruption in the compressed bitstream.
pub struct DecodedTileSampler {
    decoder: H264StreamDecoder,
    min_interval: Duration,
    last_emitted: Option<Instant>,
}

impl DecodedTileSampler {
    pub fn new(target_fps: u32) -> Result<Self, AndroidError> {
        let min_interval = if target_fps == 0 {
            Duration::ZERO
        } else {
            Duration::from_millis((1_000 / target_fps.max(1)).max(1) as u64)
        };
        Ok(Self {
            decoder: H264StreamDecoder::new()?,
            min_interval,
            last_emitted: None,
        })
    }

    /// Feeds one H.264 Annex-B packet into the stateful decoder and emits an `RgbaImage`
    /// only when the decoded-side sampling cadence has elapsed.
    pub fn push_packet(
        &mut self,
        is_config: bool,
        payload: &[u8],
        now: Instant,
    ) -> Result<Option<RgbaImage>, AndroidError> {
        let Some(frame) = self.decoder.decode_packet(is_config, payload)? else {
            return Ok(None);
        };
        if !self.min_interval.is_zero()
            && let Some(prev) = self.last_emitted
            && now.saturating_duration_since(prev) < self.min_interval
        {
            return Ok(None);
        }
        self.last_emitted = Some(now);
        Ok(Some(frame))
    }
}
