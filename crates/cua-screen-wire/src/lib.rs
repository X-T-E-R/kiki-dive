//! Zero-Tokio, WASM-compatible `dive.screen.v2` wire framing and control/Ready projection crate.
//!
//! Shared as the single protocol source of truth by both native `cua-devices` runtimes
//! and browser / VS Code `wasm32-unknown-unknown` NSH clients without platform or
//! async-runtime dependencies.

pub mod control;
pub mod frame;

pub use control::{
    Binding, ScreenControlHolder, ScreenControlKind, ScreenControlPolicy, ScreenControlState,
    ScreenLost, ScreenMeta, ScreenOffer, ScreenReady, ScreenRect, TargetGeometry,
    WireScreenStreamFrame,
};
pub use frame::{
    DIVE_SCREEN_HEADER_BYTES, DIVE_SCREEN_MAGIC, DIVE_SCREEN_VERSION, MediaKind,
    SCREEN_HEADER_LEN, SCREEN_MAGIC, SCREEN_VERSION, ScreenFrameHeader, ScreenFramePacket,
    StreamFrameError, generation_to_wire_epoch, media_flags,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use uuid::Uuid;

    use super::*;

    const GOLDEN_HEADER_HEX: &str =
        "4b44020300030020000000070000000300000400000000000000000000bc614e";

    fn hex_to_bytes(hex: &str) -> Vec<u8> {
        assert_eq!(hex.len() % 2, 0);
        hex.as_bytes()
            .chunks_exact(2)
            .map(|pair| {
                let s = std::str::from_utf8(pair).expect("ascii hex");
                u8::from_str_radix(s, 16).expect("valid hex byte")
            })
            .collect()
    }

    fn bytes_to_hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    #[test]
    fn golden_32b_header_hex_round_trip_and_flag_helpers() {
        let golden_bytes = hex_to_bytes(GOLDEN_HEADER_HEX);
        assert_eq!(golden_bytes.len(), SCREEN_HEADER_LEN);
        assert_eq!(SCREEN_MAGIC, *b"KD");
        assert_eq!(SCREEN_VERSION, 2);
        assert_eq!(SCREEN_HEADER_LEN, 32);

        let decoded = ScreenFrameHeader::decode(&golden_bytes).expect("golden header decodes");
        let expected = ScreenFrameHeader::new(
            MediaKind::H264AnnexB,
            media_flags::CONFIG | media_flags::KEYFRAME,
            7,
            3,
            1024,
            0,
            12_345_678,
        );
        assert_eq!(decoded, expected);
        assert!(decoded.has_config());
        assert!(decoded.is_keyframe());
        assert!(decoded.is_config_or_keyframe());
        assert!(!decoded.is_full_frame());
        assert_eq!(decoded.kind.wire_name(), "h264-annexb");

        let reencoded = decoded.encode();
        assert_eq!(reencoded.as_slice(), golden_bytes.as_slice());
        assert_eq!(bytes_to_hex(&reencoded), GOLDEN_HEADER_HEX);

        // Full packet round-trip preserves exact 32-byte header prefix + payload bytes.
        let payload = vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1e];
        let pkt = ScreenFramePacket {
            header: decoded,
            payload: Arc::from(payload.clone().into_boxed_slice()),
        };
        let wire = pkt.to_wire_bytes();
        assert_eq!(wire.len(), SCREEN_HEADER_LEN + payload.len());
        assert_eq!(&wire[..SCREEN_HEADER_LEN], golden_bytes.as_slice());
        assert_eq!(&wire[SCREEN_HEADER_LEN..], payload.as_slice());

        let parsed = ScreenFramePacket::from_wire_bytes(&wire).expect("packet decodes");
        assert_eq!(parsed, pkt);
    }

    #[test]
    fn header_decode_rejects_truncated_bad_magic_version_kind_and_header_bytes() {
        let valid = hex_to_bytes(GOLDEN_HEADER_HEX);

        // Truncated inputs (0, 1, 16, 31 bytes)
        for len in [0usize, 1, 16, 31] {
            assert_eq!(
                ScreenFrameHeader::decode(&valid[..len]),
                Err(StreamFrameError::TooShort { len })
            );
            assert_eq!(
                ScreenFramePacket::from_wire_bytes(&valid[..len]),
                Err(StreamFrameError::TooShort { len })
            );
        }

        // Bad magic
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            ScreenFrameHeader::decode(&bad_magic),
            Err(StreamFrameError::InvalidMagic([b'X', b'D']))
        );

        // Bad version
        let mut bad_version = valid.clone();
        bad_version[2] = 1;
        assert_eq!(
            ScreenFrameHeader::decode(&bad_version),
            Err(StreamFrameError::UnsupportedVersion(1))
        );

        // Bad kind (0 and 6+)
        for raw_kind in [0u8, 6, 255] {
            let mut bad_kind = valid.clone();
            bad_kind[3] = raw_kind;
            assert_eq!(
                ScreenFrameHeader::decode(&bad_kind),
                Err(StreamFrameError::UnknownKind(raw_kind))
            );
        }

        // Bad header_bytes (16 and 64)
        for bad_len in [0u16, 16, 31, 33, 64] {
            let mut bad_hdr = valid.clone();
            bad_hdr[6..8].copy_from_slice(&bad_len.to_be_bytes());
            assert_eq!(
                ScreenFrameHeader::decode(&bad_hdr),
                Err(StreamFrameError::InvalidHeaderBytes(bad_len))
            );
        }
    }

    #[test]
    fn media_kind_round_trip_all_variants() {
        let variants = [
            (1u8, MediaKind::Jpeg, "jpeg"),
            (2, MediaKind::Png, "png"),
            (3, MediaKind::H264AnnexB, "h264-annexb"),
            (4, MediaKind::RectV1, "rect-v1"),
            (5, MediaKind::RgbaRaw, "rgba-raw"),
        ];
        for (code, kind, wire_name) in variants {
            assert_eq!(MediaKind::from_u8(code), Ok(kind));
            assert_eq!(kind as u8, code);
            assert_eq!(kind.wire_name(), wire_name);
        }
        assert_eq!(MediaKind::from_u8(0), Err(StreamFrameError::UnknownKind(0)));
        assert_eq!(MediaKind::from_u8(9), Err(StreamFrameError::UnknownKind(9)));
    }

    #[test]
    fn generation_to_wire_epoch_boundaries_saturate_at_u32_max() {
        assert_eq!(generation_to_wire_epoch(0), 0);
        assert_eq!(generation_to_wire_epoch(1), 1);
        assert_eq!(generation_to_wire_epoch(u64::from(u32::MAX)), u32::MAX);
        assert_eq!(generation_to_wire_epoch(4_294_967_296), u32::MAX);
        assert_eq!(generation_to_wire_epoch(u64::MAX), u32::MAX);
    }

    #[test]
    fn ready_meta_lost_and_wire_stream_frame_deserialize_from_canonical_json() {
        let ready_json = r#"{
            "subscription_id": "11111111-2222-4333-8444-555555555555",
            "binding": {
                "runtime_instance": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
                "key": "local:primary",
                "connection_generation": 4294967296,
                "geometry_rev": 3
            },
            "epoch": 4294967295,
            "actual_codec": "h264_annex_b",
            "geometry": {
                "rev": 3,
                "source_px": [3840, 2160],
                "logical_px": [1920, 1080],
                "origin_px": [-3840, -709],
                "content_rect": { "x": 0, "y": 0, "width": 3840, "height": 2160 },
                "rotation": 0,
                "dpi": 2.0,
                "display_id": "\\\\.\\DISPLAY1"
            },
            "control": {
                "holder": "human",
                "kind": "manual_lock",
                "policy": {
                    "auto_yield": false,
                    "deadband_px": 48,
                    "last_actor_wins": false
                },
                "epoch": 9,
                "cause": "panel_lock",
                "owner_id": "human"
            }
        }"#;
        let ready: ScreenReady = serde_json::from_str(ready_json).expect("deserialize ScreenReady");
        assert_eq!(
            ready.subscription_id,
            Uuid::parse_str("11111111-2222-4333-8444-555555555555").expect("valid uuid")
        );
        assert_eq!(
            ready.epoch,
            generation_to_wire_epoch(ready.binding.connection_generation)
        );
        assert_eq!(ready.actual_codec, MediaKind::H264AnnexB);
        assert_eq!(ready.reason, None);
        let geom = ready.geometry.as_ref().expect("geometry present");
        assert_eq!(geom.origin_px, (-3840, -709));
        assert!(geom.content_rect.contains(100, 100));
        assert!(!geom.content_rect.contains(3840, 2160));
        assert_eq!(ready.control.holder, ScreenControlHolder::Human);
        assert_eq!(ready.control.kind, ScreenControlKind::ManualLock);

        let meta_json = r#"{
            "epoch": 7,
            "geometry_rev": 4,
            "source_px": [2560, 1600],
            "content_rect": { "x": 3840, "y": -709, "width": 2560, "height": 1600 },
            "rotation": 90,
            "codec": "rect_v1"
        }"#;
        let meta: ScreenMeta = serde_json::from_str(meta_json).expect("deserialize ScreenMeta");
        assert_eq!(meta.epoch, 7);
        assert_eq!(meta.geometry_rev, 4);
        assert_eq!(meta.source_px, (2560, 1600));
        assert_eq!(meta.content_rect.y, -709);
        assert_eq!(meta.rotation, 90);
        assert_eq!(meta.codec, MediaKind::RectV1);

        let lost_json = r#"{
            "target_key": "uu-device:5900566",
            "epoch": 7,
            "reason": "usb_detached",
            "last_seq": 1024
        }"#;
        let lost: ScreenLost = serde_json::from_str(lost_json).expect("deserialize ScreenLost");
        assert_eq!(lost.target_key, "uu-device:5900566");
        assert_eq!(lost.epoch, 7);
        assert_eq!(lost.reason, "usb_detached");
        assert_eq!(lost.last_seq, 1024);

        // WireScreenStreamFrame envelope round-trip across Ready / Meta / Lost / Closed.
        let frame_ready = WireScreenStreamFrame::Ready(ready);
        let ser = serde_json::to_string(&frame_ready).expect("serialize frame");
        let de: WireScreenStreamFrame = serde_json::from_str(&ser).expect("deserialize frame");
        assert_eq!(de, frame_ready);

        // Offer defaults deserialize cleanly from empty JSON object `{}`.
        let default_offer: ScreenOffer = serde_json::from_str("{}").expect("default ScreenOffer");
        assert_eq!(default_offer.offers.len(), 4);
        assert_eq!(default_offer.max_buffered_frames, 4);
        assert_eq!(default_offer.max_buffered_bytes, 8 * 1024 * 1024);
    }
}
