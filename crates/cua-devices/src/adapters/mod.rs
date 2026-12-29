//! Feature-gated thin [`crate::DeviceAdapter`] implementations mounting
//! `cua-devices-remote` (UU / PVE-RFB / V42) and `cua-devices-android`
//! (ADB / scrcpy v4) directly onto [`crate::DeviceRuntime`].
//!
//! Each adapter is intentionally thin: all wire protocols, window topology/binding,
//! black-bar math, RFB dirty-rect framing, V42 Annex-B assembly, ADB lifecycle,
//! scrcpy v4 streaming, and Tier-S VisionGuard policy live in their dedicated
//! driver crates (`cua-devices-remote` and `cua-devices-android`).

use std::cell::RefCell;
use std::sync::Arc;

use cua_contract::Rect;
use fast_image_resize::images::{CroppedImage as FirCroppedImage, Image as FirImage, ImageRef as FirImageRef};
use fast_image_resize::{
    FilterType as FirFilterType, PixelType as FirPixelType, ResizeAlg as FirResizeAlg,
    ResizeOptions as FirResizeOptions, Resizer as FirResizer,
};
use image::RgbaImage;
#[cfg(not(any(feature = "desktop", feature = "ipc")))]
use image::ImageEncoder;
#[cfg(not(any(feature = "desktop", feature = "ipc")))]
use image::codecs::png::{CompressionType as PngCompressionType, FilterType as PngFilterType, PngEncoder};

use crate::model::{
    CoordinateMode, DeviceError, FrameEncoding, FrameTransform, ObserveOptions, TargetGeometry,
};

#[cfg(feature = "android")]
pub mod android;
#[cfg(feature = "rfb")]
pub mod rfb_pve;
#[cfg(feature = "uu-window")]
pub mod uu;
#[cfg(feature = "v42-cli")]
pub mod v42;

#[cfg(feature = "android")]
pub use android::AndroidDeviceAdapter;
#[cfg(feature = "rfb")]
pub use rfb_pve::RfbPveDeviceAdapter;
#[cfg(feature = "uu-window")]
pub use uu::UuRemoteDeviceAdapter;
#[cfg(feature = "v42-cli")]
pub use v42::V42DeviceAdapter;

#[cfg(test)]
async fn begin_preview(runtime: &crate::DeviceRuntime, target: &str, owner: &str) -> crate::WriteFence {
    let begin = runtime.human_preempt_begin(target, owner, owner, None).await.unwrap();
    assert!(begin.cleanup_unconfirmed.is_empty());
    let arbiter = runtime.arbiter();
    crate::WriteFence {
        call_id: uuid::Uuid::new_v4().to_string(),
        lease_epoch: begin.domains.iter().map(|d| arbiter.domain_epoch(d)).sum(),
        domains: begin.domains,
        owner_id: owner.into(),
        arbiter,
        lease_id: 0,
        trusted_human_passthrough: true,
    }
}

#[cfg(test)]
async fn end_preview(runtime: &crate::DeviceRuntime, target: &str, owner: &str, still_active: bool) {
    let end = runtime.human_gesture_end(target, owner, None).await.unwrap();
    assert!(end.cleanup_unconfirmed.is_empty(), "{end:?}");
    assert_eq!(end.released_adapters.len(), 1);
    assert!(!end.domains.is_empty());
    for domain in &end.domains {
        assert_eq!(runtime.arbiter().has_active_human_gesture(domain), still_active);
    }
}

/// Encoded observation output produced by [`encode_rgba_for_observe`].
pub(crate) struct EncodedFrame {
    pub bytes: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    pub encoding: FrameEncoding,
    pub crop_applied: Option<Rect>,
}

/// Construct a canonical [`TargetGeometry`] with explicit donor-provided topology
/// (`logical_px`, `origin_px`, `content_rect`, `rotation`, `dpi`, `display_id`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_target_geometry_full(
    width: u32,
    height: u32,
    logical_px: (u32, u32),
    origin_px: (i32, i32),
    content_rect: Option<Rect>,
    rotation: u16,
    dpi: f32,
    display_id: Option<String>,
    rev: u32,
) -> TargetGeometry {
    let full = Rect {
        x: 0,
        y: 0,
        width,
        height,
    };
    TargetGeometry {
        rev: rev.max(1),
        source_px: (width, height),
        logical_px: if logical_px.0 > 0 && logical_px.1 > 0 {
            logical_px
        } else {
            (width, height)
        },
        origin_px,
        crop: None,
        content_rect: content_rect.unwrap_or(full),
        rotation,
        dpi: if dpi.is_finite() && dpi > 0.0 {
            dpi
        } else {
            96.0
        },
        display_id,
    }
}

/// Construct a canonical [`TargetGeometry`] for `(width, height)` with optional `content_rect`.
pub(crate) fn build_target_geometry(
    width: u32,
    height: u32,
    origin_px: (i32, i32),
    content_rect: Option<Rect>,
    rev: u32,
) -> TargetGeometry {
    build_target_geometry_full(
        width,
        height,
        (width, height),
        origin_px,
        content_rect,
        0,
        96.0,
        None,
        rev,
    )
}

thread_local! {
    static ADAPTER_RESIZER: RefCell<FirResizer> = RefCell::new(FirResizer::new());
}

fn is_fully_opaque_rgba_region(
    raw: &[u8],
    width: u32,
    height: u32,
    crop: Option<(u32, u32, u32, u32)>,
) -> bool {
    let (cx, cy, cw, ch) = crop.unwrap_or((0, 0, width, height));
    if cx == 0 && cy == 0 && cw == width && ch == height {
        return raw.chunks_exact(4).all(|px| px[3] == 255);
    }
    let stride = (width as usize).saturating_mul(4);
    for row in cy..cy.saturating_add(ch) {
        let start = (row as usize).saturating_mul(stride) + (cx as usize).saturating_mul(4);
        let end = start.saturating_add((cw as usize).saturating_mul(4));
        if let Some(slice) = raw.get(start..end)
            && !slice.chunks_exact(4).all(|px| px[3] == 255)
        {
            return false;
        }
    }
    true
}

fn fir_resize_rgba_slice(
    raw: &[u8],
    src_w: u32,
    src_h: u32,
    crop: Option<(u32, u32, u32, u32)>,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, String> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Err(format!(
            "invalid resize dimensions {src_w}x{src_h} -> {dst_w}x{dst_h}"
        ));
    }
    let total_bytes = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| format!("target resize dimensions overflow: {dst_w}x{dst_h}"))?;
    let mut dst_buf = vec![0u8; total_bytes];
    let mut dst = FirImage::from_slice_u8(dst_w, dst_h, &mut dst_buf, FirPixelType::U8x4)
        .map_err(|e| format!("fast_image_resize dst error: {e}"))?;
    let opaque = is_fully_opaque_rgba_region(raw, src_w, src_h, crop);
    let options = FirResizeOptions::new()
        .resize_alg(FirResizeAlg::Convolution(FirFilterType::Bilinear))
        .use_alpha(!opaque);
    let src_ref = FirImageRef::new(src_w, src_h, raw, FirPixelType::U8x4)
        .map_err(|e| format!("fast_image_resize src error: {e}"))?;
    ADAPTER_RESIZER.with(|cell| {
        let mut resizer = cell.borrow_mut();
        if let Some((cx, cy, cw, ch)) = crop {
            let cropped = FirCroppedImage::new(&src_ref, cx, cy, cw, ch)
                .map_err(|e| format!("fast_image_resize crop error: {e}"))?;
            resizer
                .resize(&cropped, &mut dst, &options)
                .map_err(|e| format!("fast_image_resize failed: {e}"))
        } else {
            resizer
                .resize(&src_ref, &mut dst, &options)
                .map_err(|e| format!("fast_image_resize failed: {e}"))
        }
    })?;
    Ok(dst_buf)
}

fn crop_rgba_tight(raw: &[u8], src_w: u32, rx: u32, ry: u32, rw: u32, rh: u32) -> Vec<u8> {
    let src_stride = (src_w as usize).saturating_mul(4);
    let dst_stride = (rw as usize).saturating_mul(4);
    let mut out = Vec::with_capacity(dst_stride.saturating_mul(rh as usize));
    for row in ry..ry.saturating_add(rh) {
        let start = (row as usize).saturating_mul(src_stride) + (rx as usize).saturating_mul(4);
        out.extend_from_slice(&raw[start..start + dst_stride]);
    }
    out
}

fn encode_png_fast_sub(img: &RgbaImage) -> Result<Vec<u8>, DeviceError> {
    #[cfg(any(feature = "desktop", feature = "ipc"))]
    {
        deskdive::frame::encode_png_rgba(
            img,
            cua_contract::PngCompression::Fast,
            cua_contract::PngFilter::Sub,
        )
        .map_err(|message| DeviceError::AdapterFailure { message })
    }
    #[cfg(not(any(feature = "desktop", feature = "ipc")))]
    {
        let mut buf = Vec::with_capacity((img.width() as usize * img.height() as usize) / 4);
        let encoder = PngEncoder::new_with_quality(
            &mut buf,
            PngCompressionType::Fast,
            PngFilterType::Sub,
        );
        encoder
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|e| DeviceError::AdapterFailure {
                message: format!("png encode failed: {e}"),
            })?;
        Ok(buf)
    }
}

fn encode_jpeg_fast(img: &RgbaImage, quality: u8) -> Result<Vec<u8>, DeviceError> {
    let q = quality.clamp(1, 100);
    #[cfg(any(feature = "desktop", feature = "ipc"))]
    {
        deskdive::frame::encode_jpeg_rgba(img, q, cua_contract::JpegSubsampling::S444)
            .map_err(|message| DeviceError::AdapterFailure { message })
    }
    #[cfg(not(any(feature = "desktop", feature = "ipc")))]
    {
        let w = u16::try_from(img.width()).map_err(|_| DeviceError::AdapterFailure {
            message: format!("JPEG width {} exceeds u16::MAX", img.width()),
        })?;
        let h = u16::try_from(img.height()).map_err(|_| DeviceError::AdapterFailure {
            message: format!("JPEG height {} exceeds u16::MAX", img.height()),
        })?;
        let mut buf = Vec::with_capacity((img.width() as usize * img.height() as usize) / 8);
        let mut encoder = jpeg_encoder::Encoder::new(&mut buf, q);
        encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_4_4);
        encoder
            .encode(img.as_raw(), w, h, jpeg_encoder::ColorType::Rgba)
            .map_err(|e| DeviceError::AdapterFailure {
                message: format!("jpeg encode failed: {e}"),
            })?;
        Ok(buf)
    }
}

/// Resize an RGBA8 buffer proportionally so neither edge exceeds `max_edge`,
/// using zero-copy `fast_image_resize` directly over the borrowed input slice.
pub(crate) fn downscale_rgba_for_max_edge(
    rgba: &[u8],
    width: u32,
    height: u32,
    max_edge: Option<u32>,
) -> Option<(Vec<u8>, u32, u32)> {
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if width == 0 || height == 0 || rgba.len() < expected {
        return None;
    }
    let src = &rgba[..expected];
    let Some(limit) = max_edge.filter(|&e| e > 0) else {
        return Some((src.to_vec(), width, height));
    };
    if width <= limit && height <= limit {
        return Some((src.to_vec(), width, height));
    }
    let scale = (f64::from(limit) / f64::from(width)).min(f64::from(limit) / f64::from(height));
    let dst_w = ((f64::from(width) * scale).round() as u32).max(1);
    let dst_h = ((f64::from(height) * scale).round() as u32).max(1);
    let resized = fir_resize_rgba_slice(src, width, height, None, dst_w, dst_h).ok()?;
    Some((resized, dst_w, dst_h))
}

/// Crop (optional ROI), downscale (optional `max_size`) in a single `fast_image_resize` pass,
/// and encode an owned RGBA buffer into PNG (`Fast + Sub`) / JPEG (WIC or SIMD 4:4:4) / raw RGBA
/// according to [`ObserveOptions`] without redundant full-frame copies.
pub(crate) fn encode_rgba_for_observe(
    mut rgba: Vec<u8>,
    width: u32,
    height: u32,
    options: &ObserveOptions,
) -> Result<EncodedFrame, DeviceError> {
    if width == 0 || height == 0 {
        return Err(DeviceError::AdapterFailure {
            message: "captured frame has zero dimensions".to_owned(),
        });
    }
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| DeviceError::AdapterFailure {
            message: format!("RGBA dimensions overflow {width}x{height}"),
        })?;
    if rgba.len() < expected_len {
        return Err(DeviceError::AdapterFailure {
            message: format!(
                "captured RGBA buffer too short: got {} bytes for {}x{}",
                rgba.len(),
                width,
                height
            ),
        });
    }
    rgba.truncate(expected_len);

    let mut crop_applied = None;
    let mut active_crop: Option<(u32, u32, u32, u32)> = None;
    let (mut cur_w, mut cur_h) = (width, height);
    if let Some(roi) = options.roi {
        let rx = roi.x.max(0) as u32;
        let ry = roi.y.max(0) as u32;
        if rx < width && ry < height && roi.width > 0 && roi.height > 0 {
            let rw = roi.width.min(width - rx);
            let rh = roi.height.min(height - ry);
            if rw > 0 && rh > 0 {
                crop_applied = Some(Rect {
                    x: rx as i32,
                    y: ry as i32,
                    width: rw,
                    height: rh,
                });
                if !(rx == 0 && ry == 0 && rw == width && rh == height) {
                    active_crop = Some((rx, ry, rw, rh));
                }
                cur_w = rw;
                cur_h = rh;
            }
        }
    }

    let resize_target = options.max_size.and_then(|(max_w, max_h)| {
        if max_w > 0 && max_h > 0 && (cur_w > max_w || cur_h > max_h) {
            let scale_w = f64::from(max_w) / f64::from(cur_w);
            let scale_h = f64::from(max_h) / f64::from(cur_h);
            let scale = scale_w.min(scale_h);
            let dst_w = ((f64::from(cur_w) * scale).round() as u32).max(1);
            let dst_h = ((f64::from(cur_h) * scale).round() as u32).max(1);
            Some((dst_w, dst_h))
        } else {
            None
        }
    });

    let (out_rgba, out_w, out_h) = if let Some((dst_w, dst_h)) = resize_target {
        let resized = fir_resize_rgba_slice(&rgba, width, height, active_crop, dst_w, dst_h)
            .map_err(|message| DeviceError::AdapterFailure { message })?;
        (resized, dst_w, dst_h)
    } else if let Some((rx, ry, rw, rh)) = active_crop {
        (crop_rgba_tight(&rgba, width, rx, ry, rw, rh), rw, rh)
    } else {
        // Move owned buffer directly without copying.
        (rgba, width, height)
    };

    let bytes: Vec<u8> = match options.encoding {
        FrameEncoding::RgbaRaw => out_rgba,
        FrameEncoding::Png => {
            let img = RgbaImage::from_raw(out_w, out_h, out_rgba).ok_or_else(|| {
                DeviceError::AdapterFailure {
                    message: format!("invalid RGBA buffer dimensions {out_w}x{out_h}"),
                }
            })?;
            encode_png_fast_sub(&img)?
        }
        FrameEncoding::Jpeg => {
            let img = RgbaImage::from_raw(out_w, out_h, out_rgba).ok_or_else(|| {
                DeviceError::AdapterFailure {
                    message: format!("invalid RGBA buffer dimensions {out_w}x{out_h}"),
                }
            })?;
            let quality = options.quality.unwrap_or(82).clamp(1, 100);
            encode_jpeg_fast(&img, quality)?
        }
    };

    Ok(EncodedFrame {
        bytes: Arc::from(bytes),
        width: out_w,
        height: out_h,
        encoding: options.encoding,
        crop_applied,
    })
}

/// Decode an encoded PNG/JPEG image into RGBA and re-encode according to [`ObserveOptions`].
pub(crate) fn transcode_image_bytes_for_observe(
    raw_encoded: &[u8],
    options: &ObserveOptions,
) -> Result<(EncodedFrame, u32, u32), DeviceError> {
    // True zero-decode fast path for PNG when no ROI and dimensions already fit `max_size`.
    if options.encoding == FrameEncoding::Png
        && options.roi.is_none()
        && raw_encoded.len() >= 24
        && raw_encoded.starts_with(b"\x89PNG\r\n\x1a\n")
        && &raw_encoded[12..16] == b"IHDR"
    {
        let src_w = u32::from_be_bytes([
            raw_encoded[16],
            raw_encoded[17],
            raw_encoded[18],
            raw_encoded[19],
        ]);
        let src_h = u32::from_be_bytes([
            raw_encoded[20],
            raw_encoded[21],
            raw_encoded[22],
            raw_encoded[23],
        ]);
        if src_w > 0
            && src_h > 0
            && options
                .max_size
                .is_none_or(|(mw, mh)| (mw == 0 || src_w <= mw) && (mh == 0 || src_h <= mh))
        {
            return Ok((
                EncodedFrame {
                    bytes: Arc::from(raw_encoded),
                    width: src_w,
                    height: src_h,
                    encoding: FrameEncoding::Png,
                    crop_applied: None,
                },
                src_w,
                src_h,
            ));
        }
    }

    let decoded = image::load_from_memory(raw_encoded).map_err(|e| DeviceError::AdapterFailure {
        message: format!("failed to decode captured image: {e}"),
    })?;
    let rgba = decoded.into_rgba8();
    let src_w = rgba.width();
    let src_h = rgba.height();

    let encoded = encode_rgba_for_observe(rgba.into_raw(), src_w, src_h, options)?;
    Ok((encoded, src_w, src_h))
}

/// Map a point in [`CoordinateMode`] (optionally through a cropped [`FrameTransform`])
/// into target-local integer pixel coordinates `(x, y)`.
pub(crate) fn map_point_to_target_px(
    x: f64,
    y: f64,
    mode: CoordinateMode,
    geometry: &TargetGeometry,
    frame_transform: Option<&FrameTransform>,
) -> (i32, i32) {
    let (src_w, src_h) = (
        geometry.source_px.0.max(1) as f64,
        geometry.source_px.1.max(1) as f64,
    );
    let (base_x, base_y, span_w, span_h) = if let Some(ft) = frame_transform {
        if let Some(crop) = ft.crop_bounds {
            (
                f64::from(crop.x),
                f64::from(crop.y),
                f64::from(crop.width.max(1)),
                f64::from(crop.height.max(1)),
            )
        } else {
            (0.0, 0.0, src_w, src_h)
        }
    } else if geometry.content_rect.width > 0 && geometry.content_rect.height > 0 {
        let content = geometry.content_rect;
        (
            f64::from(content.x),
            f64::from(content.y),
            f64::from(content.width.max(1)),
            f64::from(content.height.max(1)),
        )
    } else {
        (0.0, 0.0, src_w, src_h)
    };

    let (px, py) = match mode {
        CoordinateMode::Normalized1000 => {
            let nx = x.clamp(0.0, 1000.0) / 1000.0;
            let ny = y.clamp(0.0, 1000.0) / 1000.0;
            (base_x + nx * (span_w - 1.0), base_y + ny * (span_h - 1.0))
        }
        CoordinateMode::Normalized01 => {
            let nx = x.clamp(0.0, 1.0);
            let ny = y.clamp(0.0, 1.0);
            (base_x + nx * (span_w - 1.0), base_y + ny * (span_h - 1.0))
        }
        CoordinateMode::TargetPixels => (x, y),
        CoordinateMode::ImagePixels => {
            if let Some(ft) = frame_transform {
                let scale_x = span_w / f64::from(ft.delivered_px.0.max(1));
                let scale_y = span_h / f64::from(ft.delivered_px.1.max(1));
                (base_x + x * scale_x, base_y + y * scale_y)
            } else {
                (x, y)
            }
        }
    };

    (
        (px.round() as i32).clamp(0, geometry.source_px.0.saturating_sub(1) as i32),
        (py.round() as i32).clamp(0, geometry.source_px.1.saturating_sub(1) as i32),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_gradient_rgba(width: u32, height: u32, with_alpha: bool) -> Vec<u8> {
        let mut buf = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let r = ((x * 255) / width.max(1)) as u8;
                let g = ((y * 255) / height.max(1)) as u8;
                let b = (((x + y) * 127) / (width + height).max(1)) as u8;
                let a = if with_alpha && x < width / 2 { 0 } else { 255 };
                if a == 0 {
                    // Transparent black pixels next to bright opaque pixels test alpha premultiply fidelity.
                    buf.extend_from_slice(&[0, 0, 0, 0]);
                } else {
                    buf.extend_from_slice(&[r, g, b, a]);
                }
            }
        }
        buf
    }

    #[test]
    fn fir_crop_and_scale_preserves_transparent_alpha_without_dark_halo() {
        // Left half transparent black [0,0,0,0], right half opaque pure red [255,0,0,255].
        let w = 64u32;
        let h = 32u32;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                if x < w / 2 {
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                } else {
                    rgba.extend_from_slice(&[255, 0, 0, 255]);
                }
            }
        }
        let encoded = encode_rgba_for_observe(
            rgba,
            w,
            h,
            &ObserveOptions {
                encoding: FrameEncoding::Png,
                max_size: Some((32, 16)),
                ..ObserveOptions::default()
            },
        )
        .expect("encode translucent scaled PNG");
        assert_eq!((encoded.width, encoded.height), (32, 16));
        let decoded = image::load_from_memory(&encoded.bytes)
            .expect("decode PNG")
            .to_rgba8();
        // Transparent side stays alpha == 0; opaque red side stays red; seam pixel must not darken R<200 if premultiplied properly.
        assert_eq!(decoded.get_pixel(2, 8).0[3], 0);
        let right = decoded.get_pixel(28, 8).0;
        assert_eq!(right, [255, 0, 0, 255]);
        // At seam (x=15 or 16), any pixel with non-zero alpha must preserve pure red hue (R >= 240, G == 0, B == 0).
        for x in 14..=18 {
            let px = decoded.get_pixel(x, 8).0;
            if px[3] > 0 {
                assert!(
                    px[0] >= 240 && px[1] == 0 && px[2] == 0,
                    "alpha premultiplication halo at x={x}: {px:?}"
                );
            }
        }
    }

    #[test]
    fn encode_rgba_for_observe_png_lossless_and_roi_single_pass() {
        let rgba = synthetic_gradient_rgba(80, 60, false);
        let full = encode_rgba_for_observe(
            rgba.clone(),
            80,
            60,
            &ObserveOptions {
                encoding: FrameEncoding::Png,
                ..ObserveOptions::default()
            },
        )
        .expect("full PNG");
        assert_eq!((full.width, full.height), (80, 60));
        assert!(full.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = image::load_from_memory(&full.bytes)
            .expect("decode lossless PNG")
            .to_rgba8();
        assert_eq!(decoded.as_raw().as_slice(), rgba.as_slice());

        let cropped_scaled = encode_rgba_for_observe(
            rgba,
            80,
            60,
            &ObserveOptions {
                encoding: FrameEncoding::RgbaRaw,
                roi: Some(Rect {
                    x: 10,
                    y: 10,
                    width: 60,
                    height: 40,
                }),
                max_size: Some((30, 20)),
                ..ObserveOptions::default()
            },
        )
        .expect("roi + scale");
        assert_eq!((cropped_scaled.width, cropped_scaled.height), (30, 20));
        assert_eq!(
            cropped_scaled.crop_applied,
            Some(Rect {
                x: 10,
                y: 10,
                width: 60,
                height: 40
            })
        );
        assert_eq!(cropped_scaled.bytes.len(), 30 * 20 * 4);
    }

    #[test]
    fn encode_rgba_for_observe_jpeg_respects_caller_quality_and_dimensions() {
        let mut rgba = Vec::with_capacity(128 * 96 * 4);
        for y in 0..96u32 {
            for x in 0..128u32 {
                let r = ((x * 13 + y * 7) % 256) as u8;
                let g = ((x * 5 + y * 19) % 256) as u8;
                let b = ((x * 23 + y * 3) % 256) as u8;
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        let low_q = encode_rgba_for_observe(
            rgba.clone(),
            128,
            96,
            &ObserveOptions {
                encoding: FrameEncoding::Jpeg,
                quality: Some(35),
                ..ObserveOptions::default()
            },
        )
        .expect("q35 jpeg");
        let high_q = encode_rgba_for_observe(
            rgba.clone(),
            128,
            96,
            &ObserveOptions {
                encoding: FrameEncoding::Jpeg,
                quality: Some(95),
                ..ObserveOptions::default()
            },
        )
        .expect("q95 jpeg");
        let default_q = encode_rgba_for_observe(
            rgba,
            128,
            96,
            &ObserveOptions {
                encoding: FrameEncoding::Jpeg,
                quality: None,
                ..ObserveOptions::default()
            },
        )
        .expect("default q82 jpeg");

        assert!(low_q.bytes.starts_with(&[0xFF, 0xD8]));
        assert!(high_q.bytes.starts_with(&[0xFF, 0xD8]));
        assert!(default_q.bytes.starts_with(&[0xFF, 0xD8]));
        assert!(
            low_q.bytes.len() < high_q.bytes.len(),
            "caller JPEG quality must take effect (q35={} vs q95={})",
            low_q.bytes.len(),
            high_q.bytes.len()
        );
        let dec = image::load_from_memory(&default_q.bytes).expect("decode default JPEG");
        assert_eq!((dec.width(), dec.height()), (128, 96));
    }

    #[test]
    fn transcode_png_passthrough_fast_path_preserves_exact_bytes() {
        let rgba = synthetic_gradient_rgba(40, 30, false);
        let original = encode_rgba_for_observe(
            rgba,
            40,
            30,
            &ObserveOptions {
                encoding: FrameEncoding::Png,
                ..ObserveOptions::default()
            },
        )
        .expect("original PNG");
        // Fit within max_size and no ROI -> must forward exact bytes untouched.
        let (passthru, src_w, src_h) = transcode_image_bytes_for_observe(
            &original.bytes,
            &ObserveOptions {
                encoding: FrameEncoding::Png,
                max_size: Some((80, 80)),
                ..ObserveOptions::default()
            },
        )
        .expect("png passthrough");
        assert_eq!((src_w, src_h), (40, 30));
        assert_eq!(passthru.bytes.as_ref(), original.bytes.as_ref());

        // Downscaling must actually resize instead of passing through.
        let (scaled, src_w2, src_h2) = transcode_image_bytes_for_observe(
            &original.bytes,
            &ObserveOptions {
                encoding: FrameEncoding::Png,
                max_size: Some((20, 20)),
                ..ObserveOptions::default()
            },
        )
        .expect("png downscale");
        assert_eq!((src_w2, src_h2), (40, 30));
        assert_eq!((scaled.width, scaled.height), (20, 15));
        assert_ne!(scaled.bytes.as_ref(), original.bytes.as_ref());
    }

    #[test]
    fn downscale_rgba_for_max_edge_scales_proportionally() {
        let rgba = synthetic_gradient_rgba(120, 60, false);
        let (same, w0, h0) =
            downscale_rgba_for_max_edge(&rgba, 120, 60, Some(200)).expect("no-op");
        assert_eq!((w0, h0), (120, 60));
        assert_eq!(same, rgba);

        let (scaled, w1, h1) =
            downscale_rgba_for_max_edge(&rgba, 120, 60, Some(60)).expect("downscale");
        assert_eq!((w1, h1), (60, 30));
        assert_eq!(scaled.len(), 60 * 30 * 4);
    }
}
