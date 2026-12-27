//! Feature-gated thin [`crate::DeviceAdapter`] implementations mounting
//! `cua-devices-remote` (UU / PVE-RFB / V42) and `cua-devices-android`
//! (ADB / scrcpy v4) directly onto [`crate::DeviceRuntime`].
//!
//! Each adapter is intentionally thin: all wire protocols, window topology/binding,
//! black-bar math, RFB dirty-rect framing, V42 Annex-B assembly, ADB lifecycle,
//! scrcpy v4 streaming, and Tier-S VisionGuard policy live in their dedicated
//! driver crates (`cua-devices-remote` and `cua-devices-android`).

use std::io::Cursor;
use std::sync::Arc;

use cua_contract::Rect;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, DynamicImage, ImageEncoder, RgbaImage};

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

/// Resize an RGBA8 buffer proportionally so neither edge exceeds `max_edge`.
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
    let Some(limit) = max_edge.filter(|&e| e > 0) else {
        return Some((rgba[..expected].to_vec(), width, height));
    };
    if width <= limit && height <= limit {
        return Some((rgba[..expected].to_vec(), width, height));
    }
    let img = RgbaImage::from_raw(width, height, rgba[..expected].to_vec())?;
    let scale = (f64::from(limit) / f64::from(width)).min(f64::from(limit) / f64::from(height));
    let dst_w = ((f64::from(width) * scale).round() as u32).max(1);
    let dst_h = ((f64::from(height) * scale).round() as u32).max(1);
    let resized = image::imageops::resize(&img, dst_w, dst_h, image::imageops::FilterType::Triangle);
    Some((resized.into_raw(), dst_w, dst_h))
}

/// Crop (optional ROI), downscale (optional `max_size`), and encode an RGBA buffer
/// into PNG / JPEG / raw RGBA according to [`ObserveOptions`].
pub(crate) fn encode_rgba_for_observe(
    rgba: Vec<u8>,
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
        .saturating_mul(height as usize)
        .saturating_mul(4);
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
    let mut img = RgbaImage::from_raw(width, height, rgba[..expected_len].to_vec()).ok_or_else(
        || DeviceError::AdapterFailure {
            message: format!("invalid RGBA buffer dimensions {width}x{height}"),
        },
    )?;

    let mut crop_applied = None;
    if let Some(roi) = options.roi {
        let rx = roi.x.max(0) as u32;
        let ry = roi.y.max(0) as u32;
        if rx < width && ry < height && roi.width > 0 && roi.height > 0 {
            let rw = roi.width.min(width - rx);
            let rh = roi.height.min(height - ry);
            if rw > 0 && rh > 0 {
                img = image::imageops::crop_imm(&img, rx, ry, rw, rh).to_image();
                crop_applied = Some(Rect {
                    x: rx as i32,
                    y: ry as i32,
                    width: rw,
                    height: rh,
                });
            }
        }
    }

    if let Some((max_w, max_h)) = options.max_size {
        let cur_w = img.width();
        let cur_h = img.height();
        if max_w > 0 && max_h > 0 && (cur_w > max_w || cur_h > max_h) {
            let scale_w = f64::from(max_w) / f64::from(cur_w);
            let scale_h = f64::from(max_h) / f64::from(cur_h);
            let scale = scale_w.min(scale_h);
            let dst_w = ((f64::from(cur_w) * scale).round() as u32).max(1);
            let dst_h = ((f64::from(cur_h) * scale).round() as u32).max(1);
            img = image::imageops::resize(
                &img,
                dst_w,
                dst_h,
                image::imageops::FilterType::Triangle,
            );
        }
    }

    let out_w = img.width();
    let out_h = img.height();
    let bytes: Vec<u8> = match options.encoding {
        FrameEncoding::RgbaRaw => img.into_raw(),
        FrameEncoding::Png => {
            let mut buf = Vec::new();
            let encoder = PngEncoder::new(&mut buf);
            encoder
                .write_image(img.as_raw(), out_w, out_h, ColorType::Rgba8.into())
                .map_err(|e| DeviceError::AdapterFailure {
                    message: format!("png encode failed: {e}"),
                })?;
            buf
        }
        FrameEncoding::Jpeg => {
            let rgb = DynamicImage::ImageRgba8(img).to_rgb8();
            let mut buf = Vec::new();
            let quality = options.quality.unwrap_or(82).clamp(1, 100);
            let mut encoder = JpegEncoder::new_with_quality(Cursor::new(&mut buf), quality);
            encoder
                .encode(rgb.as_raw(), out_w, out_h, ColorType::Rgb8.into())
                .map_err(|e| DeviceError::AdapterFailure {
                    message: format!("jpeg encode failed: {e}"),
                })?;
            buf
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
                    bytes: Arc::from(raw_encoded.to_vec()),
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
    let rgba = decoded.to_rgba8();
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
