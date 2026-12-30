use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use divekit_contract::{JpegSubsampling, ResizeFilter};
use image::RgbaImage;
use serde_json::Value;

use divekit_frame::{encode_jpeg_rgba, resize_rgba};
use crate::{
    control::ResultMsg,
    models::ModelError,
};

#[derive(Clone, Debug)]
pub struct Vision {
    pub vision_max_edge: u32,
    pub image_detail: String,
}

impl Default for Vision {
    fn default() -> Self {
        Self {
            vision_max_edge: 1024,
            image_detail: "auto".into(),
        }
    }
}

impl From<&crate::config::ProviderConfig> for Vision {
    fn from(provider: &crate::config::ProviderConfig) -> Self {
        let defaults = Self::default();
        Self {
            vision_max_edge: provider.vision_max_edge.unwrap_or(defaults.vision_max_edge),
            image_detail: provider
                .vision_detail
                .clone()
                .unwrap_or(defaults.image_detail),
        }
    }
}

impl Vision {
    pub(in crate::models) fn validate(self) -> Result<Self, ModelError> {
        if !matches!(
            self.image_detail.as_str(),
            "auto" | "high" | "low" | "original"
        ) {
            return Err(ModelError::Config(
                "Invalid brain viewport size or image detail".into(),
            ));
        }
        Ok(self)
    }
}

/// Encode off the async executor, preserving aspect ratio without upscaling.
pub async fn jpeg(frame: Arc<RgbaImage>, limit: u32) -> Result<String, ModelError> {
    encode(frame, limit, usize::MAX).await
}

pub(in crate::models) async fn realtime_jpeg(
    frame: Arc<RgbaImage>,
    limit: u32,
) -> Result<String, ModelError> {
    encode(frame, limit, 256 * 1024).await
}

async fn encode(frame: Arc<RgbaImage>, limit: u32, max_bytes: usize) -> Result<String, ModelError> {
    tokio::task::spawn_blocking(move || encode_sync(&frame, limit, max_bytes))
        .await
        .map_err(|_| ModelError::Unavailable("Image encoder".into()))?
}

fn encode_sync(frame: &RgbaImage, limit: u32, max_bytes: usize) -> Result<String, ModelError> {
    let (src_w, src_h) = frame.dimensions();
    if src_w == 0 || src_h == 0 {
        return Err(ModelError::Protocol("Empty screen capture".into()));
    }
    let (mut target_w, mut target_h) = if limit > 0 && src_w.max(src_h) > limit {
        let scale = f64::from(limit) / f64::from(src_w.max(src_h));
        (
            (f64::from(src_w) * scale).round().max(1.0) as u32,
            (f64::from(src_h) * scale).round().max(1.0) as u32,
        )
    } else {
        (src_w, src_h)
    };

    loop {
        let resized;
        let candidate: &RgbaImage = if target_w == src_w && target_h == src_h {
            frame
        } else {
            // Always resample directly from the original source frame rather than
            // iteratively downscaling a previously downscaled buffer.
            resized = resize_rgba(frame, target_w, target_h, ResizeFilter::FastBilinear)
                .map_err(|_| ModelError::Protocol("Cannot resize screen capture".into()))?;
            &resized
        };
        let bytes = encode_jpeg_rgba(candidate, 85, JpegSubsampling::S444)
            .map_err(|_| ModelError::Protocol("Cannot encode screen capture".into()))?;
        if bytes.len().div_ceil(3) * 4 <= max_bytes {
            return Ok(STANDARD.encode(bytes));
        }
        let next_w = (target_w * 3 / 4).max(1);
        let next_h = (target_h * 3 / 4).max(1);
        if (next_w, next_h) == (target_w, target_h) {
            return Err(ModelError::Protocol(
                "Screen capture exceeds realtime Base64 byte budget".into(),
            ));
        }
        target_w = next_w;
        target_h = next_h;
    }
}

pub fn tool_result(result: ResultMsg) -> Value {
    result.wire_payload()
}

pub(in crate::models) fn pcm(encoded: &str) -> Result<crate::models::Pcm, ModelError> {
    use super::transport::invalid_response;
    let bytes = STANDARD.decode(encoded).map_err(|_| invalid_response())?;
    if !bytes.len().is_multiple_of(2) {
        return Err(invalid_response());
    }
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| i16::from_le_bytes(*s))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    fn noisy_rgba(width: u32, height: u32) -> RgbaImage {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut raw = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            raw.push((state & 0xff) as u8);
            raw.push(((state >> 8) & 0xff) as u8);
            raw.push(((state >> 16) & 0xff) as u8);
            raw.push(255);
        }
        RgbaImage::from_raw(width, height, raw).expect("noisy RGBA")
    }

    #[test]
    fn realtime_jpeg_budget_resamples_from_original_source_under_256kib() {
        // High-entropy 1280x960 frame whose initial q85 S444 JPEG Base64 exceeds 256 KiB,
        // forcing at least one 3/4 step-down directly from the original source frame.
        let src = noisy_rgba(1280, 960);
        let initial_bytes = encode_jpeg_rgba(&src, 85, JpegSubsampling::S444).expect("initial jpeg");
        assert!(
            initial_bytes.len().div_ceil(3) * 4 > 256 * 1024,
            "test fixture must exceed 256 KiB Base64 at full size (got {} B)",
            initial_bytes.len().div_ceil(3) * 4
        );

        let b64 = encode_sync(&src, 1280, 256 * 1024).expect("realtime budget encode");
        assert!(
            b64.len() <= 256 * 1024,
            "Base64 output {} exceeds 256 KiB budget",
            b64.len()
        );
        let decoded_bytes = STANDARD.decode(&b64).expect("valid base64");
        assert!(decoded_bytes.starts_with(&[0xFF, 0xD8]));
        let decoded = image::load_from_memory(&decoded_bytes).expect("valid JPEG");
        assert!(decoded.width() < 1280 && decoded.height() < 960);
        // Verify the delivered dimensions match direct-from-source FIR scaling to that step.
        let direct = resize_rgba(&src, decoded.width(), decoded.height(), ResizeFilter::FastBilinear)
            .expect("direct source resize");
        let direct_jpeg = encode_jpeg_rgba(&direct, 85, JpegSubsampling::S444).expect("direct jpeg");
        assert_eq!(decoded_bytes, direct_jpeg);
    }

    #[test]
    fn jpeg_preserves_aspect_without_upscaling() {
        let src = noisy_rgba(320, 160);
        let b64_no_up = encode_sync(&src, 1024, usize::MAX).expect("no upscale");
        let img = image::load_from_memory(&STANDARD.decode(&b64_no_up).expect("b64"))
            .expect("decode");
        assert_eq!(img.dimensions(), (320, 160));

        let b64_down = encode_sync(&src, 160, usize::MAX).expect("downscale");
        let img2 = image::load_from_memory(&STANDARD.decode(&b64_down).expect("b64"))
            .expect("decode");
        assert_eq!(img2.dimensions(), (160, 80));
    }
}
