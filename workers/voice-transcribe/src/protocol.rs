// SPDX-License-Identifier: MIT
// Ported from donors/Handy/src-tauri/src/engine_supervisor/protocol.rs:1-322
// (author: cjpais, Handy v0.10.3 / snapshot da0efb5, MIT license).
//
// Extensions for Kiki Dive Local Voice Hub (backwards-compatible with Handy
// serde JSON framing):
// - `PROTOCOL_VERSION` carried in `Response::Hello { protocol_version, devices }`.
// - Explicit `Request::Unload` and `Request::Shutdown` control messages
//   (stdin EOF shutdown from Handy remains fully supported).

//! Wire protocol between Kiki Dive (`EngineSupervisor`) and its resident
//! `voice-transcribe` (`transcribe.cpp`) worker process.
//!
//! Strict request/response: every [`Request`] gets exactly one [`Response`].
//! Each message is one frame: `[u32 json_len][json][u32 pcm_len][pcm bytes]`
//! (lengths little-endian, PCM as little-endian f32). JSON (not bincode) is
//! deliberate: `transcribe-cpp`'s serde impls round-trip NaN confidences through
//! `null`, which only works with a self-describing format.

use kiki_dive_contract::transcribe_wire::{self as wire, TranscribeDeviceType};
use transcribe_cpp::{
    Backend, Capabilities, DeviceType, RunOptions, StreamOptions, StreamText, StreamUpdate, Transcript,
};
pub use wire::{
    device_key, encode_message, read_message, write_message, DeviceSelector, TranscribeDeviceInfo as DeviceInfo,
    MAX_SECTION_BYTES, TRANSCRIBE_WIRE_PROTOCOL_VERSION as PROTOCOL_VERSION,
};

pub type Request = wire::Request<Backend, RunOptions, StreamOptions>;
pub type LoadedInfo = wire::LoadedInfo<Capabilities>;
pub type Response = wire::Response<LoadedInfo, Transcript, StreamUpdate, StreamText>;

pub fn device_info(device: &transcribe_cpp::Device) -> DeviceInfo {
    DeviceInfo {
        name: device.name.clone(),
        description: device.description.clone(),
        kind: device.kind.clone(),
        device_type: match device.device_type {
            DeviceType::Cpu => TranscribeDeviceType::Cpu,
            DeviceType::Gpu => TranscribeDeviceType::Gpu,
            DeviceType::Igpu => TranscribeDeviceType::Igpu,
            DeviceType::Accel => TranscribeDeviceType::Accel,
            DeviceType::Unknown => TranscribeDeviceType::Unknown,
        },
        device_id: device.device_id.clone(),
        device_uuid: device.device_uuid.clone(),
        memory_total: device.memory_total,
        index: device.index,
        key: device_key(&device.kind, device.device_id.as_deref(), &device.name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde::Deserialize;
    use std::io;
    #[test]
    fn round_trips_message_with_pcm() {
        let mut buf = Vec::new();
        let pcm = [0.0f32, -1.0, 0.5, f32::MIN_POSITIVE];
        write_message(
            &mut buf,
            &Request::Run {
                options: RunOptions::default(),
            },
            Some(&pcm),
        )
        .unwrap();
        let (req, got): (Request, Vec<f32>) = read_message(&mut buf.as_slice()).unwrap().unwrap();
        assert!(matches!(req, Request::Run { .. }));
        assert_eq!(got, pcm);
    }

    #[test]
    fn round_trips_unload_and_shutdown_requests() {
        for req in [Request::Unload, Request::Shutdown] {
            let mut buf = Vec::new();
            write_message(&mut buf, &req, None).unwrap();
            let (decoded, pcm): (Request, Vec<f32>) = read_message(&mut buf.as_slice()).unwrap().unwrap();
            assert!(pcm.is_empty());
            match (req, decoded) {
                (Request::Unload, Request::Unload) | (Request::Shutdown, Request::Shutdown) => {}
                other => panic!("unexpected round-trip pair: {other:?}"),
            }
        }
    }

    #[test]
    fn clean_eof_is_none() {
        let empty: &[u8] = &[];
        assert!(read_message::<Request>(&mut &*empty).unwrap().is_none());
    }

    #[test]
    fn truncated_frame_is_an_error() {
        let mut buf = Vec::new();
        write_message(
            &mut buf,
            &Request::Run {
                options: RunOptions::default(),
            },
            Some(&[0.5f32; 8]),
        )
        .unwrap();
        // Cut inside the length prefix, the JSON, the PCM length and the PCM.
        for cut in [1, 3, 6, buf.len() - 34, buf.len() - 1] {
            let partial = &buf[..cut];
            let err = read_message::<Request>(&mut &*partial).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "cut at {cut}");
        }
    }

    #[test]
    fn device_key_matches_legacy_format() {
        assert_eq!(device_key("metal", None, "Metal"), r#"["metal","name","Metal"]"#);
        assert_eq!(
            device_key("vulkan", Some("0000:01:00.0"), "Vulkan0"),
            r#"["vulkan","id","0000:01:00.0"]"#
        );
    }

    #[test]
    fn hello_response_is_backwards_compatible_with_handy_parent() {
        #[derive(Debug, Deserialize)]
        enum HandyCompatResponse {
            Hello { devices: Option<Vec<DeviceInfo>> },
        }

        let wire = encode_message(
            &Response::Hello {
                protocol_version: Some(PROTOCOL_VERSION),
                devices: Some(Vec::new()),
            },
            None,
        )
        .unwrap();
        let (decoded, pcm): (HandyCompatResponse, Vec<f32>) = read_message(&mut wire.as_slice()).unwrap().unwrap();
        assert!(pcm.is_empty());
        assert!(matches!(
            decoded,
            HandyCompatResponse::Hello { devices: Some(ref d) } if d.is_empty()
        ));
    }
}
