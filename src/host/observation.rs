//! Compare the exact viewport before JPEG quantization, independently of FrameGate.
use image::RgbaImage;
use xxhash_rust::xxh3::xxh3_128;

use super::{HostError, HostObservation, ObserveToken};
use crate::desktop::{CaptureRequest, Observation, Rect, WindowInfo};
use divekit_frame::{SourceFrameError, SourceFramePool, ZoomCrop, crop_observation_hd, topology_hash};

fn active_window_key(window: Option<&WindowInfo>) -> Option<String> {
    let bytes = rmp_serde::to_vec_named(window?).ok()?;
    Some(format!("{:032x}", xxh3_128(&bytes)))
}

impl ObserveToken {
    pub(super) fn from_frame(
        obs: &Observation,
        request: CaptureRequest,
        roi: Option<Rect>,
        viewport: &RgbaImage,
    ) -> Self {
        Self {
            monitor_id: request.monitor_id,
            bounds: obs.bounds,
            topology_hash: topology_hash(&obs.monitors, obs.frame.dimensions(), viewport.dimensions()),
            roi,
            max_size: request.max_size,
            active_window_key: active_window_key(obs.active_window.as_ref()),
            pointer: obs.pointer,
            raw_digest: xxh3_128(viewport.as_raw()),
        }
    }

    /// Build a pre-JPEG differential token for a same-frame HD zoom crop.
    /// Serializes metadata defensively so the token is never built through a
    /// panicking unwrap path.
    pub fn from_zoom_crop(obs: &Observation, request: CaptureRequest, zoom: &ZoomCrop) -> Self {
        Self {
            monitor_id: request.monitor_id,
            bounds: obs.bounds,
            topology_hash: topology_hash(&obs.monitors, obs.frame.dimensions(), zoom.image.dimensions()),
            roi: Some(zoom.roi),
            max_size: request.max_size,
            active_window_key: active_window_key(obs.active_window.as_ref()),
            pointer: obs.pointer,
            raw_digest: zoom.crop_digest,
        }
    }
}

// IPC v2's full observation has only a JPEG and desktop metadata. A private
// APP15 segment after JFIF keeps it a decodable JPEG and the server stateless.
// Only ObserveSince emits this segment. Never send it on to the model.
const TAG: &[u8] = b"DeskDive\x01";
const MAX_TOKEN: usize = 1024;

fn after_jfif(jpeg: &[u8]) -> Option<usize> {
    jpeg.starts_with(&[0xff, 0xd8, 0xff, 0xe0]).then_some(())?;
    Some(4 + usize::from(u16::from_be_bytes(jpeg.get(4..6)?.try_into().ok()?)))
}

impl HostObservation {
    pub(super) fn attach_token(&mut self, token: &ObserveToken) -> Result<(), HostError> {
        let bytes = rmp_serde::to_vec_named(token).map_err(|e| HostError::Unavailable(e.to_string()))?;
        if bytes.len() > MAX_TOKEN {
            return Ok(());
        }
        let Some(at) = after_jfif(&self.image) else {
            return Err(HostError::Unavailable("JPEG image is missing a JFIF header".into()));
        };
        let len = (2 + TAG.len() + bytes.len()) as u16;
        let marker = [0xff, 0xef]
            .into_iter()
            .chain(len.to_be_bytes())
            .chain(TAG.iter().copied())
            .chain(bytes);
        self.image.splice(at..at, marker);
        Ok(())
    }

    /// Recover the comparison key, leaving just the original JPEG. Legacy
    /// observations have no key and must be treated as full images.
    pub fn take_observe_token(&mut self) -> Option<ObserveToken> {
        let at = after_jfif(&self.image)?;
        let segment = self.image.get(at..)?.strip_prefix(&[0xff, 0xef])?;
        let len = usize::from(u16::from_be_bytes(segment.get(..2)?.try_into().ok()?));
        let bytes = segment.get(2..len)?.strip_prefix(TAG)?;
        if bytes.len() > MAX_TOKEN {
            return None;
        }
        let token = rmp_serde::from_slice(bytes).ok()?;
        self.image.drain(at..at + 2 + len);
        Some(token)
    }
}

/// Cut a high-definition crop directly from one full-resolution frame without
/// passing it through any downscaling capture path.
pub fn crop_same_frame_hd(
    obs: &Observation,
    roi: Rect,
    max_size: Option<(u32, u32)>,
    scene_revision: u64,
) -> Result<ZoomCrop, SourceFrameError> {
    crop_observation_hd(obs, roi, max_size, scene_revision)
}

/// Cut a high-definition zoom view from a retained same-frame source slot.
/// Evicted and unknown observation IDs are reported explicitly.
pub fn derive_zoom_view(
    pool: &SourceFramePool,
    observation_id: u64,
    roi: Rect,
    max_size: Option<(u32, u32)>,
) -> Result<ZoomCrop, SourceFrameError> {
    pool.crop_hd(observation_id, roi, max_size)
}

// Delegate ROI cropping & scaling to the single shared view renderer in `crate::frame`.
pub(super) fn crop(frame: &RgbaImage, bounds: Rect, roi: Rect, max_size: Option<(u32, u32)>) -> RgbaImage {
    divekit_frame::render_view_raster(frame, bounds, Some(roi), max_size)
        .map(|(image, _)| image)
        .unwrap_or_else(|_| frame.clone())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use image::codecs::jpeg::JpegEncoder;
    use image::{Rgba, RgbaImage};
    use xxhash_rust::xxh3::xxh3_128;

    use super::*;
    use crate::desktop::{MonitorInfo, NormPoint, PointerState, WindowInfo};
    use divekit_frame::{SOURCE_POOL_MAX_SLOTS, SourceFrameError, SourceFramePool};

    fn monitor(id: &str, bounds: Rect, primary: bool) -> MonitorInfo {
        MonitorInfo {
            id: id.into(),
            bounds,
            scale_factor: 1.0,
            primary,
            work_area: None,
        }
    }

    fn observation(id: u64, bounds: Rect, frame: RgbaImage) -> Observation {
        Observation {
            observation_id: id,
            captured_at: tokio::time::Instant::now(),
            bounds,
            frame: Arc::new(frame),
            monitors: vec![monitor("primary", bounds, true)],
            active_window: Some(WindowInfo {
                id: "window-7".into(),
                title: "Editor".into(),
                app: Some("editor".into()),
                editable: Some(true),
                bounds: Some(Rect {
                    x: bounds.x + 10,
                    y: bounds.y + 10,
                    width: 400,
                    height: 300,
                }),
            }),
            pointer: Some(PointerState {
                point: NormPoint { x: 0.25, y: 0.75 },
                left: false,
                right: false,
                scroll: 3,
            }),
        }
    }

    #[test]
    fn crop_same_frame_hd_cuts_exact_4k_region_and_rejects_downsampled_sources() {
        let bounds = Rect {
            x: -1920,
            y: -1080,
            width: 3840,
            height: 2160,
        };
        let roi = Rect {
            x: -1120,
            y: -500,
            width: 500,
            height: 300,
        };
        let mut frame = RgbaImage::new(bounds.width, bounds.height);
        let local_x = (roi.x - bounds.x) as u32;
        let local_y = (roi.y - bounds.y) as u32;
        frame.put_pixel(local_x, local_y, Rgba([11, 22, 33, 255]));
        frame.put_pixel(local_x + roi.width - 1, local_y, Rgba([44, 55, 66, 255]));
        frame.put_pixel(local_x, local_y + roi.height - 1, Rgba([77, 88, 99, 255]));
        frame.put_pixel(
            local_x + roi.width - 1,
            local_y + roi.height - 1,
            Rgba([111, 122, 133, 255]),
        );
        let source = observation(77, bounds, frame);
        let expected_digest = xxh3_128(source.frame.as_raw());

        let crop = crop_same_frame_hd(&source, roi, None, 9).unwrap();
        assert_eq!(crop.observation_id, 77);
        assert_eq!(crop.scene_revision, 9);
        assert_eq!(crop.source_bounds, bounds);
        assert_eq!(crop.roi, roi);
        assert_eq!(crop.source_digest, expected_digest);
        assert_eq!(crop.crop_digest, xxh3_128(crop.image.as_raw()));
        assert_eq!(crop.monitors, source.monitors);
        assert_eq!(crop.active_window, source.active_window);
        assert_eq!(crop.image.dimensions(), (roi.width, roi.height));
        assert_eq!(crop.transform.crop_size, (roi.width, roi.height));
        assert_eq!(
            crop.transform.to_affine_coefficients(),
            [1.0, 0.0, 0.0, 1.0, -1120.0, -500.0]
        );

        let corners = [
            (0, 0, [11, 22, 33, 255]),
            (roi.width - 1, 0, [44, 55, 66, 255]),
            (0, roi.height - 1, [77, 88, 99, 255]),
            (roi.width - 1, roi.height - 1, [111, 122, 133, 255]),
        ];
        for (x, y, expected) in corners {
            assert_eq!(crop.image.get_pixel(x, y).0, expected);
            assert_eq!(
                crop.image.get_pixel(x, y),
                source.frame.get_pixel(local_x + x, local_y + y)
            );
            let (sx, sy) = crop
                .transform
                .crop_pixel_to_source_pixel(f64::from(x), f64::from(y))
                .unwrap();
            assert_eq!(sx, f64::from(roi.x) + f64::from(x));
            assert_eq!(sy, f64::from(roi.y) + f64::from(y));
            let (cx, cy) = crop.transform.source_pixel_to_crop_pixel(sx, sy).unwrap();
            assert_eq!(cx - f64::from(x), 0.0);
            assert_eq!(cy - f64::from(y), 0.0);
        }
        let norm = crop.transform.crop_pixel_to_norm_point(0.0, 0.0).unwrap();
        assert_eq!(norm, NormPoint::from_pixel(bounds, roi.x, roi.y).unwrap());

        // Proportional downscale preserves the exact affine transform.
        let scaled = crop_same_frame_hd(&source, roi, Some((250, 150)), 9).unwrap();
        assert_eq!(scaled.image.dimensions(), (250, 150));
        assert_eq!(scaled.transform.crop_size, (250, 150));
        assert_eq!(
            scaled.transform.to_affine_coefficients(),
            [2.0, 0.0, 0.0, 2.0, -1120.0, -500.0]
        );
        let (sx, sy) = scaled.transform.crop_pixel_to_source_pixel(249.0, 149.0).unwrap();
        assert_eq!((sx, sy), (-622.0, -202.0));
        let (cx, cy) = scaled.transform.source_pixel_to_crop_pixel(sx, sy).unwrap();
        assert_eq!((cx, cy), (249.0, 149.0));
        // Oversized max_size never enlarges a crop.
        let uncapped = crop_same_frame_hd(&source, roi, Some((4000, 4000)), 9).unwrap();
        assert_eq!(uncapped.image.dimensions(), (roi.width, roi.height));
        assert_eq!(
            uncapped.transform.to_affine_coefficients(),
            [1.0, 0.0, 0.0, 1.0, -1120.0, -500.0]
        );

        let thumb = observation(78, bounds, RgbaImage::new(1920, 1080));
        assert_eq!(
            crop_same_frame_hd(&thumb, roi, None, 9).unwrap_err(),
            SourceFrameError::DownsampledSourceRejected {
                expected: (3840, 2160),
                actual: (1920, 1080),
            }
        );
        let invalid_roi = Rect {
            x: bounds.x - 1,
            y: bounds.y,
            width: 10,
            height: 10,
        };
        assert_eq!(
            crop_same_frame_hd(&source, invalid_roi, None, 9).unwrap_err(),
            SourceFrameError::InvalidRoi {
                bounds,
                roi: invalid_roi,
            }
        );
        let zero_roi = Rect {
            x: bounds.x,
            y: bounds.y,
            width: 0,
            height: 10,
        };
        assert_eq!(
            crop_same_frame_hd(&source, zero_roi, None, 9).unwrap_err(),
            SourceFrameError::InvalidRoi { bounds, roi: zero_roi }
        );
        let bad_max_roi = Rect {
            x: bounds.x,
            y: bounds.y,
            width: 10,
            height: 10,
        };
        assert_eq!(
            crop_same_frame_hd(&source, bad_max_roi, Some((0, 10)), 9).unwrap_err(),
            SourceFrameError::InvalidMaxSize { max_size: (0, 10) }
        );
    }

    #[test]
    fn derive_zoom_view_matches_pool_crop_and_preserves_eviction_semantics() {
        let bounds = Rect {
            x: -16,
            y: -16,
            width: 32,
            height: 32,
        };
        let roi = Rect {
            x: -8,
            y: -8,
            width: 16,
            height: 12,
        };
        let source = observation(5, bounds, RgbaImage::new(32, 32));
        let mut pool = SourceFramePool::default();
        pool.insert(&source, 3).unwrap();
        let from_pool = pool.crop_hd(5, roi, None).unwrap();
        let derived = derive_zoom_view(&pool, 5, roi, None).unwrap();
        assert_eq!(derived.observation_id, from_pool.observation_id);
        assert_eq!(derived.scene_revision, 3);
        assert_eq!(derived.source_bounds, bounds);
        assert_eq!(derived.roi, roi);
        assert_eq!(derived.source_digest, from_pool.source_digest);
        assert_eq!(derived.crop_digest, from_pool.crop_digest);
        assert_eq!(derived.image.as_raw(), from_pool.image.as_raw());
        assert_eq!(derived.transform, from_pool.transform);
        assert_eq!(pool.len(), 1);

        assert!(matches!(
            derive_zoom_view(&pool, 999, roi, None),
            Err(SourceFrameError::UnknownObservation(999))
        ));
        let empty_roi = Rect {
            x: -16,
            y: -16,
            width: 0,
            height: 4,
        };
        assert_eq!(
            derive_zoom_view(&pool, 5, empty_roi, None).unwrap_err(),
            SourceFrameError::InvalidRoi { bounds, roi: empty_roi }
        );

        for id in 6..=(5 + SOURCE_POOL_MAX_SLOTS as u64) {
            pool.insert(&observation(id, bounds, RgbaImage::new(32, 32)), id)
                .unwrap();
        }
        assert_eq!(
            derive_zoom_view(&pool, 5, roi, None).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 5 }
        );
    }

    #[test]
    fn zoom_crop_token_matches_frame_token_and_survives_jpeg_roundtrip() {
        let bounds = Rect {
            x: -200,
            y: -100,
            width: 400,
            height: 200,
        };
        let roi = Rect {
            x: -50,
            y: -20,
            width: 200,
            height: 100,
        };
        let mut frame = RgbaImage::new(bounds.width, bounds.height);
        for y in 0..bounds.height {
            for x in 0..bounds.width {
                frame.put_pixel(x, y, Rgba([(x % 251) as u8, (y % 251) as u8, 7, 255]));
            }
        }
        let source = observation(13, bounds, frame);
        let request = CaptureRequest {
            monitor_id: Some("primary".into()),
            max_size: Some((100, 50)),
        };
        let zoom = crop_same_frame_hd(&source, roi, request.max_size, 4).unwrap();
        let frame_token = ObserveToken::from_frame(&source, request.clone(), Some(roi), &zoom.image);
        let zoom_token = ObserveToken::from_zoom_crop(&source, request.clone(), &zoom);
        assert_eq!(zoom_token, frame_token);
        assert_eq!(zoom_token.monitor_id.as_deref(), Some("primary"));
        assert_eq!(zoom_token.bounds, bounds);
        assert_eq!(zoom_token.roi, Some(roi));
        assert_eq!(zoom_token.max_size, Some((100, 50)));
        assert_eq!(zoom_token.raw_digest, zoom.crop_digest);
        assert_eq!(zoom_token.pointer, source.pointer);
        assert_eq!(zoom_token.active_window_key.as_ref().map(|key| key.len()), Some(32));

        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg).encode_image(source.frame.as_ref()).unwrap();
        let original = jpeg.clone();
        let mut host = HostObservation {
            observation_id: source.observation_id,
            bounds: source.bounds,
            image: jpeg,
            monitors: source.monitors.clone(),
            active_window: source.active_window.clone(),
            pointer: source.pointer,
        };
        host.attach_token(&zoom_token).unwrap();
        assert_ne!(host.image, original);
        let recovered = host.take_observe_token().unwrap();
        assert_eq!(recovered, zoom_token);
        assert_eq!(host.image, original);

        let mut empty = host.clone();
        empty.image.clear();
        assert!(matches!(
            empty.attach_token(&zoom_token),
            Err(HostError::Unavailable(_))
        ));
        let mut truncated = host.clone();
        truncated.image.truncate(4);
        assert!(matches!(
            truncated.attach_token(&zoom_token),
            Err(HostError::Unavailable(_))
        ));
        let mut non_jfif = host.clone();
        non_jfif.image = vec![0xff, 0xd8, 0xff, 0xdb, 0x00, 0x04, 0x00, 0x00];
        assert!(matches!(
            non_jfif.attach_token(&zoom_token),
            Err(HostError::Unavailable(_))
        ));
    }

    #[test]
    fn from_zoom_crop_handles_absent_metadata_without_panicking() {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut source = observation(1, bounds, RgbaImage::new(8, 8));
        source.active_window = None;
        source.pointer = None;
        source.monitors.clear();
        let roi = Rect {
            x: 1,
            y: 1,
            width: 4,
            height: 4,
        };
        let zoom = crop_same_frame_hd(&source, roi, None, 1).unwrap();
        let token = ObserveToken::from_zoom_crop(&source, CaptureRequest::default(), &zoom);
        assert!(token.active_window_key.is_none());
        assert!(token.pointer.is_none());
        assert_eq!(token.roi, Some(roi));
        assert_eq!(token.bounds, bounds);
        let frame_token = ObserveToken::from_frame(&source, CaptureRequest::default(), Some(roi), &zoom.image);
        assert_eq!(token.topology_hash, frame_token.topology_hash);
        assert_eq!(token.raw_digest, frame_token.raw_digest);
    }
}
