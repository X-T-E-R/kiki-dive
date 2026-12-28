#![cfg(feature = "skydive-client")]

//! SCTP dcID-0, OpenH264 Baseline, Opus 48 kHz mono, and worker process checks.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use cua_brain::skydive::transport::native_worker::{
    H264FrameEncoder, NativeRtcConfig, NativeWorkerTransport, OpusFrameEncoder,
    WORKER_BINARY_NAME, WorkerPacket, classify_worker_packet, encode_audio_packet,
    encode_raw_frame_header, h264_contains_idr, parse_audio_packet, worker_env_allowlist,
};
use cua_brain::skydive::transport::{
    RtcTrackSelection, RtcTransportConfig, SkydiveRtcTransport, VideoPixelFormat, open_transport,
};
use openh264::formats::YUVSource;
use serde_json::json;

#[tokio::test]
async fn session_created_can_arrive_before_the_local_channel_opens()
-> Result<(), Box<dyn std::error::Error>> {
    use webrtc::data::data_channel::{Config as ChannelConfig, DataChannel};
    use webrtc::sctp::association::{Association, Config};
    use webrtc::sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;
    use webrtc::util::conn::conn_pipe::pipe;

    let config = |net_conn| Config {
        net_conn,
        max_receive_buffer_size: 0,
        max_message_size: 65536,
        mtu: 0,
        name: String::new(),
        local_port: 5000,
        remote_port: 5000,
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        let (a, b) = pipe();
        let (local, remote) = tokio::try_join!(
            Association::client(config(Arc::new(a))),
            Association::server(config(Arc::new(b))),
        )?;
        let local = Arc::new(local);
        let stream = remote
            .open_stream(0, PayloadProtocolIdentifier::String)
            .await?;
        let first = Bytes::from_static(br#"{"type":"session.created"}"#);
        stream.write(&first).await?;
        // Leave the local channel unopened until the peer's first message has been acknowledged.
        while stream.buffered_amount() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let cfg = ChannelConfig {
            negotiated: true,
            ..Default::default()
        };
        let dc = DataChannel::dial(&local, 0, cfg).await?;
        let mut buf = [0u8; 128];
        let (n, text) = dc
            .read_message(&mut buf)
            .await?
            .ok_or_else(|| "early EOF before session.created".to_string())?;
        assert!(text);
        assert_eq!(&buf[..n], first.as_ref());
        // The vendored webrtc-sctp patch reserves stream 0 on the client, so a
        // direct open_stream(0) must fail even after the channel is live.
        assert!(
            local
                .open_stream(0, PayloadProtocolIdentifier::Binary)
                .await
                .is_err()
        );
        remote.close().await?;
        local.close().await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    })
    .await??;
    Ok(())
}

#[test]
fn worker_wire_framing_distinguishes_raw_repeat_audio_and_json()
-> Result<(), Box<dyn std::error::Error>> {
    // Raw RGB24 frame header.
    let header = encode_raw_frame_header(VideoPixelFormat::Rgb24, 4, 2);
    assert_eq!(&header[..4], &[0x00, b'F', b'F', b'R']);
    assert_eq!(header[4], 1);
    assert_eq!(&header[5..8], &[0, 0, 0]);
    assert_eq!(&header[8..12], &4u32.to_be_bytes());
    assert_eq!(&header[12..16], &2u32.to_be_bytes());
    let mut packet = header.to_vec();
    packet.extend_from_slice(&[42u8; 24]);
    match classify_worker_packet(&packet)? {
        WorkerPacket::Raw {
            format,
            width,
            height,
            data,
        } => {
            assert_eq!(format, VideoPixelFormat::Rgb24);
            assert_eq!((width, height), (4, 2));
            assert_eq!(data.len(), 24);
        }
        other => return Err(format!("expected Raw packet, got {other:?}").into()),
    }

    // I420 payload length requires even dimensions.
    assert_eq!(VideoPixelFormat::I420.payload_len(4, 2)?, 12);
    assert!(VideoPixelFormat::I420.payload_len(3, 2).is_err());
    assert!(VideoPixelFormat::Rgb24.payload_len(0, 2).is_err());

    // Repeat marker must be exactly four bytes.
    assert_eq!(
        classify_worker_packet(&[0x00, b'F', b'F', b'K'])?,
        WorkerPacket::Repeat
    );
    assert!(classify_worker_packet(&[0x00, b'F', b'F', b'K', 0]).is_err());

    // JSON control packets stay untouched.
    let json_packet = br#"{"kind":"close"}"#;
    match classify_worker_packet(json_packet)? {
        WorkerPacket::Json(bytes) => assert_eq!(bytes, json_packet),
        other => return Err(format!("expected Json packet, got {other:?}").into()),
    }

    // Malformed raw headers are rejected.
    assert!(classify_worker_packet(&[0x00, b'F', b'F', b'R']).is_err());
    let mut bad_tag = header.to_vec();
    bad_tag[4] = 99;
    bad_tag.extend_from_slice(&[0u8; 24]);
    assert!(classify_worker_packet(&bad_tag).is_err());
    let mut reserved = header.to_vec();
    reserved[5] = 1;
    reserved.extend_from_slice(&[0u8; 24]);
    assert!(classify_worker_packet(&reserved).is_err());
    let mut short = header.to_vec();
    short.extend_from_slice(&[0u8; 10]);
    assert!(classify_worker_packet(&short).is_err());

    // Audio packet round trip.
    let samples: Vec<i16> = (0..960).map(|i| ((i * 37) % 4096 - 2048) as i16).collect();
    let audio = encode_audio_packet(&samples)?;
    assert_eq!(audio.len(), 8 + 960 * 2);
    assert_eq!(&audio[..4], &[0x00, b'F', b'F', b'A']);
    assert_eq!(&audio[4..8], &960u32.to_be_bytes());
    assert_eq!(parse_audio_packet(&audio)?, samples);
    match classify_worker_packet(&audio)? {
        WorkerPacket::Audio(bytes) => assert_eq!(parse_audio_packet(bytes)?, samples),
        other => return Err(format!("expected Audio packet, got {other:?}").into()),
    }
    assert!(encode_audio_packet(&samples[..480]).is_err());
    assert!(parse_audio_packet(&audio[..audio.len() - 1]).is_err());
    Ok(())
}

#[test]
fn openh264_baseline_encodes_idr_and_decodes_rgb_and_i420()
-> Result<(), Box<dyn std::error::Error>> {
    let config = NativeRtcConfig::default();
    let mut encoder = H264FrameEncoder::new(&config)?;

    // 128x64 solid red RGB24.
    let (width, height) = (128u32, 64u32);
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for _ in 0..(width * height) {
        rgb.extend_from_slice(&[255, 0, 0]);
    }
    let first = encoder.encode_frame(VideoPixelFormat::Rgb24, width, height, &rgb)?;
    assert!(!first.is_empty());
    assert!(
        h264_contains_idr(&first),
        "first OpenH264 frame must be an IDR keyframe"
    );

    let mut decoder = openh264::decoder::Decoder::new()?;
    let decoded = decoder
        .decode(&first)?
        .ok_or_else(|| "decoder produced no frame for IDR".to_string())?;
    assert_eq!(decoded.dimensions(), (128, 64));
    let y_len = 128 * 64;
    let luma_mean: f64 =
        decoded.y()[..y_len].iter().map(|&v| f64::from(v)).sum::<f64>() / y_len as f64;
    assert!(
        (55.0..=115.0).contains(&luma_mean),
        "red RGB24 luma mean {luma_mean} out of range"
    );
    let u_mean: f64 = decoded.u().iter().map(|&v| f64::from(v)).sum::<f64>()
        / decoded.u().len().max(1) as f64;
    let v_mean: f64 = decoded.v().iter().map(|&v| f64::from(v)).sum::<f64>()
        / decoded.v().len().max(1) as f64;
    assert!(
        v_mean > u_mean + 40.0,
        "red frame should be V-dominant (u={u_mean}, v={v_mean})"
    );

    // I420 frame with known planes, encoded as a forced IDR via encode_repeat.
    let mut i420 = Vec::with_capacity((width * height * 3 / 2) as usize);
    i420.extend(std::iter::repeat_n(128u8, y_len));
    i420.extend(std::iter::repeat_n(100u8, y_len / 4));
    i420.extend(std::iter::repeat_n(200u8, y_len / 4));
    let second = encoder.encode_frame(VideoPixelFormat::I420, width, height, &i420)?;
    assert!(!second.is_empty());
    encoder.request_keyframe();
    let forced = encoder.encode_repeat()?;
    assert!(!forced.is_empty());
    assert!(
        h264_contains_idr(&forced),
        "request_keyframe + encode_repeat must produce IDR"
    );
    let mut decoder2 = openh264::decoder::Decoder::new()?;
    let decoded2 = decoder2
        .decode(&forced)?
        .ok_or_else(|| "decoder produced no frame for I420 IDR".to_string())?;
    assert_eq!(decoded2.dimensions(), (128, 64));
    let u2: f64 = decoded2.u().iter().map(|&v| f64::from(v)).sum::<f64>()
        / decoded2.u().len().max(1) as f64;
    let v2: f64 = decoded2.v().iter().map(|&v| f64::from(v)).sum::<f64>()
        / decoded2.v().len().max(1) as f64;
    assert!(
        (80.0..=120.0).contains(&u2),
        "I420 U mean {u2} did not round-trip near 100"
    );
    assert!(
        (180.0..=220.0).contains(&v2),
        "I420 V mean {v2} did not round-trip near 200"
    );

    // Validation failures.
    assert!(encoder.encode_frame(VideoPixelFormat::Rgb24, 3, 2, &[0u8; 18]).is_err());
    assert!(encoder.encode_frame(VideoPixelFormat::Rgb24, 4, 2, &[0u8; 10]).is_err());
    assert!(encoder.encode_frame(VideoPixelFormat::I420, 4, 2, &[0u8; 11]).is_err());
    let mut empty = H264FrameEncoder::new(&config)?;
    assert!(empty.encode_repeat().is_err());
    assert_eq!(encoder.last_dimensions(), Some((width, height)));
    Ok(())
}

#[test]
fn opus_encodes_20ms_packets_at_48k_mono() -> Result<(), Box<dyn std::error::Error>> {
    let mut encoder = OpusFrameEncoder::new(32_000)?;
    let tone: Vec<i16> = (0..960)
        .map(|i| {
            let phase = (i as f32) * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0;
            (phase.sin() * 12_000.0) as i16
        })
        .collect();
    let packets = encoder.encode(&tone)?;
    assert_eq!(packets.len(), 1);
    assert!(!packets[0].is_empty());
    assert!(packets[0].len() <= 4_000);

    let twice: Vec<i16> = tone.iter().chain(tone.iter()).copied().collect();
    let packets2 = encoder.encode(&twice)?;
    assert_eq!(packets2.len(), 2);
    assert!(!packets2[0].is_empty());
    assert!(!packets2[1].is_empty());

    // Invalid sample counts are rejected: 0, 480 (10 ms), 10560 (>200 ms).
    assert!(encoder.encode(&[]).is_err());
    assert!(encoder.encode(&tone[..480]).is_err());
    let too_long: Vec<i16> = (0..10_560).map(|i| ((i % 1000) as i16) - 500).collect();
    assert!(encoder.encode(&too_long).is_err());

    // Decode the Opus packet at 48 kHz mono and verify one 20 ms frame.
    let mut decoder = opus::Decoder::new(48_000, opus::Channels::Mono)?;
    let mut pcm = vec![0i16; 5_760];
    let decoded = decoder.decode(&packets[0], &mut pcm, false)?;
    assert_eq!(decoded, 960);
    assert!(pcm[..decoded].iter().any(|&sample| sample != 0));
    Ok(())
}

fn worker_binary_path() -> Option<PathBuf> {
    if let Some(path) = option_env!("CARGO_BIN_EXE_cua-skydive-rtc") {
        let candidate = PathBuf::from(path);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.parent()?;
    let name = if cfg!(windows) {
        format!("{WORKER_BINARY_NAME}.exe")
    } else {
        WORKER_BINARY_NAME.to_owned()
    };
    let candidate = dir.join(name);
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

#[tokio::test]
async fn worker_binary_produces_h264_opus_sctp_offer()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(binary) = worker_binary_path() else {
        return Err("cua-skydive-rtc worker binary was not built for this test run".into());
    };
    let config = RtcTransportConfig {
        selection: RtcTrackSelection::NativeRust,
        use_worker_process: true,
        worker_binary: Some(binary),
        ..RtcTransportConfig::default()
    };
    let transport = open_transport(&config).await?;
    assert_eq!(transport.selection(), RtcTrackSelection::NativeRust);
    let offer = tokio::time::timeout(Duration::from_secs(25), transport.create_offer()).await??;
    assert!(offer.contains("v=0"), "offer missing SDP version line");
    assert!(offer.contains("m=video"), "offer missing video m-line");
    assert!(offer.contains("H264"), "offer missing H264 codec");
    assert!(
        offer.contains("42e01f"),
        "offer missing Baseline profile-level-id 42e01f"
    );
    assert!(offer.contains("m=audio"), "offer missing audio m-line");
    assert!(offer.contains("opus"), "offer missing opus codec");
    assert!(
        offer.contains("m=application"),
        "offer missing application m-line"
    );
    assert!(offer.contains("sctp-port"), "offer missing sctp-port");
    assert!(offer.contains("webrtc-datachannel"), "offer missing dcid 0 data channel");

    // Stats request round-trips through the worker stdin/stdout event loop.
    let stats = tokio::time::timeout(Duration::from_secs(5), transport.stats()).await??;
    assert_eq!(stats.frames_sent, 0);

    // Pushing a raw frame before DTLS connects is accepted and ingested.
    let frame = vec![128u8; 32 * 16 * 3];
    transport
        .push_video_rgb_or_i420(VideoPixelFormat::Rgb24, 32, 16, frame)
        .await?;
    // Invalid payload size is rejected before reaching the worker.
    assert!(transport
        .push_video_rgb_or_i420(VideoPixelFormat::Rgb24, 32, 16, vec![0u8; 5])
        .await
        .is_err());

    let audio: Vec<i16> = (0..960).map(|i| ((i % 200) as i16) - 100).collect();
    transport.push_audio_pcm16(audio).await?;
    assert!(transport.push_audio_pcm16(vec![0i16; 480]).await.is_err());
    transport.request_keyframe().await?;
    transport.close().await?;
    Ok(())
}

#[test]
fn worker_event_json_round_trips() {
    use cua_brain::skydive::transport::native_worker::WorkerEvent;
    use cua_brain::skydive::transport::{
        RtcHandshakeDiagnostics, SdpCandidateCounts, TransportStats,
    };

    let events = [
        WorkerEvent::Offer {
            sdp: "v=0\r\n".to_owned(),
        },
        WorkerEvent::IceState("connected".to_owned()),
        WorkerEvent::HandshakeState(RtcHandshakeDiagnostics {
            ice_connection_state: "checking".to_owned(),
            peer_connection_state: "connecting".to_owned(),
            dtls_state: "new".to_owned(),
            sctp_state: "connecting".to_owned(),
            data_channel_ready_state: "connecting".to_owned(),
            ice_selected_pair: false,
            offer_candidates: Some(SdpCandidateCounts {
                total: 6,
                host: 6,
                udp: 6,
                ipv4: 6,
                host_udp_v4: 6,
                ..SdpCandidateCounts::default()
            }),
            answer_candidates: Some(SdpCandidateCounts {
                total: 1,
                host: 1,
                udp: 1,
                ipv4: 1,
                host_udp_v4: 1,
                ..SdpCandidateCounts::default()
            }),
            first_inbound_event_type: Some("session.created".to_owned()),
            last_stage: "waiting_session_created".to_owned(),
            elapsed_ms: 412,
        }),
        WorkerEvent::DataChannelOpen,
        WorkerEvent::DataChannelClosed,
        WorkerEvent::DataMessage(json!({"type":"session.created"}).to_string()),
        WorkerEvent::Stats(TransportStats {
            bytes_sent: 10,
            frames_sent: 2,
            packets_sent: 3,
            rtt_ms: 4.5,
            audio_frames_sent: 5,
            data_messages_sent: 6,
            data_messages_received: 7,
        }),
        WorkerEvent::Log("hello".to_owned()),
        WorkerEvent::Fatal("boom".to_owned()),
        WorkerEvent::ControlAck {
            req_id: 7,
            ok: true,
            error: None,
        },
        WorkerEvent::ControlAck {
            req_id: 8,
            ok: false,
            error: Some("dc_send failed: data channel error: data channel is not open (state Connecting)".to_owned()),
        },
    ];
    for event in events {
        let encoded = event.to_json();
        let decoded = WorkerEvent::from_json(&encoded);
        assert_eq!(decoded, Some(event));
    }
    assert_eq!(WorkerEvent::from_json(&json!({"kind": "unknown"})), None);
    assert_eq!(WorkerEvent::from_json(&json!({"kind": "offer"})), None);
    assert_eq!(
        WorkerEvent::from_json(&json!({"kind": "control_ack", "req_id": 1})),
        None
    );
}

#[tokio::test]
async fn worker_process_isolated_from_parent_credentials()
-> Result<(), Box<dyn std::error::Error>> {
    let default_config = RtcTransportConfig::default();
    assert!(
        default_config.use_worker_process,
        "isolated worker process must be the default RTC track"
    );
    assert!(default_config.worker_args.is_empty());
    let Some(binary) = worker_binary_path() else {
        return Err("cua-skydive-rtc worker binary was not built for this test run".into());
    };
    // SAFETY: this test binary's other tests neither read nor mutate process
    // environment variables; the worker is spawned with env_clear plus the
    // explicit OS allowlist, so the synthetic parent sentinels cannot leak.
    unsafe {
        std::env::set_var("CPR_SKYDIVE_API_KEY", "cpr-parent-sentinel-4e5f6a7b8c9d");
        std::env::set_var("OPENAI_API_KEY", "sk-parent-sentinel-0a1b2c3d4e5f");
        std::env::set_var("RUSTCUA_INTERNAL_TOKEN", "token-parent-sentinel-112233");
    }
    let config = RtcTransportConfig {
        selection: RtcTrackSelection::NativeRust,
        use_worker_process: true,
        worker_binary: Some(binary),
        ..RtcTransportConfig::default()
    };
    let transport = NativeWorkerTransport::spawn(&config).await?;
    let offer = tokio::time::timeout(Duration::from_secs(25), transport.create_offer()).await??;
    assert!(offer.contains("v=0"), "worker offer missing SDP version");
    assert!(offer.contains("webrtc-datachannel"), "offer missing dcid 0 data channel");
    assert!(offer.contains("sctp-port"), "offer missing sctp-port");

    let names = transport.probe_environment().await?;
    let allowlist: Vec<String> = worker_env_allowlist()
        .iter()
        .map(|name| name.to_ascii_uppercase())
        .collect();
    assert!(
        names.iter().any(|name| name.eq_ignore_ascii_case("PATH")),
        "worker must retain PATH for runtime libraries: {names:?}"
    );
    for name in &names {
        let upper = name.to_ascii_uppercase();
        assert!(
            upper != "CPR_SKYDIVE_API_KEY"
                && upper != "OPENAI_API_KEY"
                && upper != "RUSTCUA_INTERNAL_TOKEN",
            "worker inherited parent credential variable {name}"
        );
        assert!(
            !upper.starts_with("CPR_")
                && !upper.starts_with("OPENAI_")
                && !upper.starts_with("ANTHROPIC_")
                && !upper.starts_with("GEMINI_")
                && !upper.starts_with("DEEPSEEK_")
                && !upper.starts_with("RUSTCUA_"),
            "worker inherited forbidden namespace variable {name}"
        );
        if !allowlist.contains(&upper) {
            assert!(
                !upper.contains("KEY") && !upper.contains("TOKEN") && !upper.contains("SECRET"),
                "worker inherited credential-like variable {name}"
            );
        }
    }
    // Early dcid=0 message handling shares the same NativeRtcSession/SCTP stack
    // verified by `session_created_can_arrive_before_the_local_channel_opens`.
    transport.close().await?;
    Ok(())
}

#[tokio::test]
async fn worker_control_ack_rejects_unopened_dc_and_invalid_sdp()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(binary) = worker_binary_path() else {
        return Err("cua-skydive-rtc worker binary was not built for this test run".into());
    };
    let config = RtcTransportConfig {
        selection: RtcTrackSelection::NativeRust,
        use_worker_process: true,
        worker_binary: Some(binary),
        ..RtcTransportConfig::default()
    };
    let transport = NativeWorkerTransport::spawn(&config).await?;
    let offer = tokio::time::timeout(Duration::from_secs(25), transport.create_offer()).await??;
    assert!(offer.contains("webrtc-datachannel"), "offer missing dcid 0 data channel");

    // Data channel is not open: the parent must receive the worker's real
    // negative ack instead of treating a stdin write as delivery success.
    let dc_error = tokio::time::timeout(
        Duration::from_secs(10),
        transport.send_event(json!({"type":"session.created"}).to_string()),
    )
    .await
    .map_err(|_| "send_event ack timed out".to_string())?
    .err()
    .ok_or("send_event must fail while the data channel is not open")?;
    assert!(
        dc_error.to_string().contains("dc_send failed"),
        "unexpected dc_send error: {dc_error}"
    );

    // Invalid SDP must also surface the worker's negative answer ack.
    let answer_error = tokio::time::timeout(
        Duration::from_secs(10),
        transport.set_answer("not-a-valid-sdp".to_owned()),
    )
    .await
    .map_err(|_| "set_answer ack timed out".to_string())?
    .err()
    .ok_or("set_answer must fail for an invalid SDP")?;
    assert!(
        answer_error.to_string().contains("set_remote_answer failed"),
        "unexpected answer error: {answer_error}"
    );

    transport.close().await?;
    Ok(())
}
