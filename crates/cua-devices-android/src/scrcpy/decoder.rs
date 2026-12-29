//! Optional OpenH264 Annex-B -> RGBA software decoder (`feature = "openh264-decode"`).
//!
//! Kept strictly on-demand so H.264 passthrough consumers pay zero CPU decoding
//! overhead unless RGBA pixel frames are explicitly requested.

use image::RgbaImage;
use openh264::formats::YUVSource;

use crate::error::AndroidError;

/// Returns `true` when `annex_b` contains at least one VCL coded-slice NALU
/// (non-IDR slice types 1..=4 or IDR slice type 5).
///
/// scrcpy v4 merges inline SPS/PPS config NALUs into the first IDR keyframe packet
/// (`CONFIG | KEYFRAME`), so a packet with `is_config == true` that also carries a
/// VCL slice MUST be decoded immediately rather than stashed as config-only.
#[must_use]
pub fn has_vcl_slice_nalu(annex_b: &[u8]) -> bool {
    let len = annex_b.len();
    let mut i = 0usize;
    while i + 3 < len {
        let nal_pos = if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            Some(i + 3)
        } else if i + 4 < len
            && annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            Some(i + 4)
        } else {
            None
        };
        if let Some(pos) = nal_pos {
            if pos < len {
                let nal_type = annex_b[pos] & 0x1F;
                if (1..=5).contains(&nal_type) {
                    return true;
                }
            }
            i = pos;
        } else {
            i += 1;
        }
    }
    false
}

/// Stateful Annex-B H.264 decoder backed by `openh264::decoder::Decoder`.
pub struct H264StreamDecoder {
    decoder: openh264::decoder::Decoder,
    pending_config: Option<Vec<u8>>,
    scratch: Vec<u8>,
}

impl H264StreamDecoder {
    pub fn new() -> Result<Self, AndroidError> {
        let decoder = openh264::decoder::Decoder::new().map_err(|err| {
            AndroidError::Protocol(format!("openh264 decoder init failed: {err}"))
        })?;
        Ok(Self {
            decoder,
            pending_config: None,
            scratch: Vec::new(),
        })
    }

    /// Re-initializes the underlying OpenH264 decoder after a broken reference chain
    /// or geometry reconfiguration, dropping any stale buffered config.
    pub fn reset(&mut self) -> Result<(), AndroidError> {
        self.decoder = openh264::decoder::Decoder::new().map_err(|err| {
            AndroidError::Protocol(format!("openh264 decoder reset failed: {err}"))
        })?;
        self.pending_config = None;
        self.scratch.clear();
        Ok(())
    }

    /// Feeds one Annex-B H.264 packet (pure config, `CONFIG | KEYFRAME`, or delta frame)
    /// and returns an `RgbaImage` when decoded.
    pub fn decode_packet_with_flags(
        &mut self,
        is_config: bool,
        is_keyframe: bool,
        payload: &[u8],
    ) -> Result<Option<RgbaImage>, AndroidError> {
        if payload.is_empty() {
            return Ok(None);
        }
        // Only stash pure config packets (SPS/PPS with no VCL slice).
        // Combined `CONFIG | KEYFRAME` packets (inline SPS/PPS + IDR) MUST be decoded
        // immediately so the very first keyframe produces pixels!
        if is_config && !is_keyframe && !has_vcl_slice_nalu(payload) {
            self.pending_config = Some(payload.to_vec());
            return Ok(None);
        }

        let input: &[u8] = if is_config {
            // Packet already carries inline SPS/PPS + VCL slice; drop any older stashed config.
            self.pending_config = None;
            payload
        } else if let Some(cfg) = self.pending_config.take() {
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

    /// Feeds one Annex-B H.264 packet (config or frame) and returns an `RgbaImage` when decoded.
    ///
    /// Automatically detects inline VCL slices inside `CONFIG | KEYFRAME` packets so
    /// combined packets decode on arrival rather than being stashed without decoding.
    pub fn decode_packet(
        &mut self,
        is_config: bool,
        payload: &[u8],
    ) -> Result<Option<RgbaImage>, AndroidError> {
        self.decode_packet_with_flags(is_config, false, payload)
    }
}

/// Converts OpenH264 `DecodedYUV` to `RgbaImage` using cross-platform SIMD `yuv::yuv420_to_rgba`
/// when dimensions/strides satisfy planar alignment, falling back to `write_rgba8` otherwise.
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

    if w.is_multiple_of(2) && h.is_multiple_of(2) {
        let (y_stride, u_stride, v_stride) = yuv.strides();
        if let (Ok(y_stride), Ok(u_stride), Ok(v_stride), Some(rgba_stride)) = (
            u32::try_from(y_stride),
            u32::try_from(u_stride),
            u32::try_from(v_stride),
            width.checked_mul(4),
        ) {
            let planar = yuv::YuvPlanarImage {
                y_plane: yuv.y(),
                y_stride,
                u_plane: yuv.u(),
                u_stride,
                v_plane: yuv.v(),
                v_stride,
                width,
                height,
            };
            let mut rgba = vec![255u8; w * h * 4];
            if yuv::yuv420_to_rgba(
                &planar,
                &mut rgba,
                rgba_stride,
                yuv::YuvRange::Limited,
                yuv::YuvStandardMatrix::Bt601,
            )
            .is_ok()
            {
                return RgbaImage::from_raw(width, height, rgba).ok_or_else(|| {
                    AndroidError::Protocol(format!(
                        "failed constructing RgbaImage {width}x{height}"
                    ))
                });
            }
        }
    }

    let mut rgba = vec![255u8; w * h * 4];
    yuv.write_rgba8(&mut rgba);
    RgbaImage::from_raw(width, height, rgba).ok_or_else(|| {
        AndroidError::Protocol(format!("failed constructing RgbaImage {width}x{height}"))
    })
}

/// Encodes a real solid-color RGB frame into an Annex-B H.264 IDR keyframe carrying inline
/// SPS/PPS using the workspace's `openh264` crate (for deterministic end-to-end video tests).
#[doc(hidden)]
#[cfg(feature = "openh264-decode")]
pub fn encode_solid_rgb_idr_for_test(width: usize, height: usize, rgb: [u8; 3]) -> Vec<u8> {
    use openh264::encoder::Encoder;
    use openh264::formats::{RgbSliceU8, YUVBuffer};

    let mut pixels = Vec::with_capacity(width * height * 3);
    for _ in 0..(width * height) {
        pixels.extend_from_slice(&rgb);
    }
    let mut encoder = Encoder::new().expect("openh264 Encoder::new");
    let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&pixels, (width, height)));
    encoder
        .encode(&yuv)
        .expect("openh264 encode solid IDR")
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::encoder::Encoder;
    use openh264::formats::YUVBuffer;

    fn encode_test_keyframe_with_sps(width: usize, height: usize) -> Vec<u8> {
        let mut enc = Encoder::new().expect("openh264 encoder init");
        let rgb = vec![0x64u8; width * height * 3];
        let yuv = YUVBuffer::from_rgb_source(openh264::formats::RgbSliceU8::new(
            &rgb,
            (width, height),
        ));
        let bitstream = enc.encode(&yuv).expect("openh264 encode");
        bitstream.to_vec()
    }

    #[test]
    fn config_plus_keyframe_combined_packet_decodes_first_frame_immediately() {
        let annex_b = encode_test_keyframe_with_sps(64, 64);
        assert!(
            has_vcl_slice_nalu(&annex_b),
            "encoded IDR keyframe must contain VCL slice NALU"
        );

        let mut dec = H264StreamDecoder::new().expect("decoder init");
        // Calling with is_config=true on a combined CONFIG|KEYFRAME packet MUST decode
        // immediately instead of stashing and returning None.
        let frame = dec
            .decode_packet(true, &annex_b)
            .expect("decode must succeed")
            .expect("combined CONFIG|KEYFRAME must immediately emit first RgbaImage");
        assert_eq!(frame.dimensions(), (64, 64));
        let px = frame.get_pixel(32, 32).0;
        assert_eq!(px[3], 255, "decoded RGBA alpha must be opaque");
        for (ch, &val) in px[..3].iter().enumerate() {
            assert!(
                val.abs_diff(0x64) <= 12,
                "channel {ch} expected near 0x64, got {val} (px={px:?})"
            );
        }

        // Explicit flags API also works identically.
        dec.reset().expect("decoder reset");
        let frame2 = dec
            .decode_packet_with_flags(true, true, &annex_b)
            .expect("decode_packet_with_flags must succeed")
            .expect("CONFIG|KEYFRAME must emit first RgbaImage");
        assert_eq!(frame2.dimensions(), (64, 64));
    }

    #[test]
    fn pure_config_packet_is_stashed_until_idr_slice() {
        let pure_sps_pps = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xE0, 0x1E, // SPS (type 7)
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x38, 0x80, // PPS (type 8)
        ];
        assert!(!has_vcl_slice_nalu(&pure_sps_pps));
        let mut dec = H264StreamDecoder::new().expect("decoder init");
        let res = dec
            .decode_packet(true, &pure_sps_pps)
            .expect("stashing pure config must succeed");
        assert!(res.is_none());
        assert!(dec.pending_config.is_some());
    }
}
