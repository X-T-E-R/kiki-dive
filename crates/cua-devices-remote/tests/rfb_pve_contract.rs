//! Contract tests for the pure-Rust RFB 3.8 driver and the PVE QMP/QGA bridge.
//!
//! All RFB servers are in-process mock RFB 3.8 peers bound to `127.0.0.1:0`
//! (or `tokio::io::duplex` free); no external network or SSH host is touched.

use std::io::{Read as _, Write as _};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cua_devices_remote::error::UnicodeCapabilityDetail;
use cua_devices_remote::pve_qmp::{
    PveQmpBridge, PveStatus, PveVmState, QgaProbeResult, QmpStep, RealSshBridgeTransport,
    REMOTE_PYTHON_BRIDGE, SshBridgeTransport, UnicodeRoute, check_pve_unicode_support, parse_ppm_p6,
    remote_bridge_b64,
};
use cua_devices_remote::rfb::passwords::RoutePasswordStore;
use cua_devices_remote::rfb::client::{
    CLIENT_ENCODINGS, CLIPBOARD_CAPS, CLIPBOARD_NOTIFY, CLIPBOARD_PEEK, CLIPBOARD_PROVIDE,
    CLIPBOARD_REQUEST, CLIPBOARD_TEXT, DirtyRect, DirtyRectFrameOptions, PixelFormat, RfbAction,
    RfbActionBatch, RfbClient, RfbClientOptions, RfbTiming, pack_dirty_rect_frame,
    unpack_dirty_rect_frame, vnc_auth_response, vnc_des_key,
};
use cua_devices_remote::rfb::scancode::{
    ALL_MODIFIER_KEYS, SHIFT_LEFT_KEY, normalize_rfb_key_chord, resolve_key_token,
};
use cua_devices_remote::rfb::session::{
    PveBridgeOpener, PveGuestCapabilities, RfbSessionConfig, RfbSessionManager, RfbStream,
    TunnelOpener,
};
use cua_devices_remote::rfb::transport::{
    assert_valid_pve_vmid, assert_valid_ssh_host, assert_valid_vnc_host, assert_valid_vnc_port,
    build_pve_vncproxy_ssh_args, build_ssh_bridge_args, build_vnc_ssh_tunnel_args, extract_pve_ticket,
    is_valid_rfb_banner, parse_pve_target_id, parse_vnc_target_id, redact_bridge_diagnostic,
};
use cua_devices_remote::types::{
    CanonicalRouteIdentity, ConnectionPhase, DeliveryOutcome, SecretString,
};
use cua_devices_remote::{RemoteDriverError, redact_secret, redact_secrets};
use flate2::read::ZlibDecoder;
use flate2::write::{GzEncoder, ZlibEncoder};
use flate2::{Compress, Compression, FlushCompress};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PF_RGBA8888: [u8; 16] = [
    32, 24, 0, 1, // bpp, depth, big-endian=0, true-color=1
    0, 255, 0, 255, 0, 255, // max r/g/b
    0, 8, 16, // shifts r/g/b
    0, 0, 0, // padding
];

fn hex_bytes(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0);
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

fn rect_header(x: u16, y: u16, w: u16, h: u16, encoding: i32) -> Vec<u8> {
    let mut v = Vec::with_capacity(12);
    v.extend_from_slice(&x.to_be_bytes());
    v.extend_from_slice(&y.to_be_bytes());
    v.extend_from_slice(&w.to_be_bytes());
    v.extend_from_slice(&h.to_be_bytes());
    v.extend_from_slice(&encoding.to_be_bytes());
    v
}

fn framebuffer_update(rects: &[Vec<u8>]) -> Vec<u8> {
    let mut v = Vec::new();
    v.push(0u8); // FramebufferUpdate
    v.push(0u8); // padding
    v.extend_from_slice(&(rects.len() as u16).to_be_bytes());
    for rect in rects {
        v.extend_from_slice(rect);
    }
    v
}

fn raw_rect_rgb(x: u16, y: u16, w: u16, h: u16, pixels: &[[u8; 3]]) -> Vec<u8> {
    assert_eq!(pixels.len(), usize::from(w) * usize::from(h));
    let mut v = rect_header(x, y, w, h, 0);
    for px in pixels {
        v.extend_from_slice(&[px[0], px[1], px[2], 0]);
    }
    v
}

fn expand_rgb(pixels: &[[u8; 3]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.len() * 4);
    for px in pixels {
        out.extend_from_slice(&[px[0], px[1], px[2], 255]);
    }
    out
}

/// Compresses `input` as the next chunk of a persistent zlib stream, flushing
/// with `Z_SYNC_FLUSH` exactly like QEMU's RFB Zlib encoding.
fn sync_flush_chunk(comp: &mut Compress, input: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; input.len() + input.len() / 8 + 256];
    let mut fed = 0usize;
    let mut produced_total = 0usize;
    loop {
        let in_before = comp.total_in() as usize;
        let out_before = comp.total_out() as usize;
        let _status = comp
            .compress(
                &input[fed..],
                &mut out[produced_total..],
                FlushCompress::Sync,
            )
            .unwrap();
        let consumed = comp.total_in() as usize - in_before;
        let produced = comp.total_out() as usize - out_before;
        fed += consumed;
        produced_total += produced;
        if fed == input.len() && produced_total < out.len() {
            break;
        }
        out.resize(out.len() + input.len() + 256, 0);
    }
    out.truncate(produced_total);
    out
}

fn zlib_rect_from_chunk(
    comp: &mut Compress,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    pixels: &[[u8; 3]],
) -> Vec<u8> {
    assert_eq!(pixels.len(), usize::from(w) * usize::from(h));
    let mut raw = Vec::with_capacity(pixels.len() * 4);
    for px in pixels {
        raw.extend_from_slice(&[px[0], px[1], px[2], 0]);
    }
    let compressed = sync_flush_chunk(comp, &raw);
    let mut rect = rect_header(x, y, w, h, 6);
    rect.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
    rect.extend_from_slice(&compressed);
    rect
}

fn cut_text_extended_payload(payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + payload.len());
    v.push(3u8);
    v.extend_from_slice(&[0, 0, 0]);
    v.extend_from_slice(&(-(payload.len() as i32)).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

fn server_cut_text_latin1(bytes: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + bytes.len());
    v.push(3u8);
    v.extend_from_slice(&[0, 0, 0]);
    v.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    v.extend_from_slice(bytes);
    v
}

fn server_caps_payload(flags: u32, text_limit: u32) -> Vec<u8> {
    assert_ne!(flags & CLIPBOARD_TEXT, 0);
    let mut v = Vec::with_capacity(8);
    v.extend_from_slice(&flags.to_be_bytes());
    v.extend_from_slice(&text_limit.to_be_bytes());
    v
}

fn server_provide_payload(text: &str, finish_stream: bool) -> Vec<u8> {
    let mut raw = Vec::new();
    let declared = (text.len() + 1) as u32;
    raw.extend_from_slice(&declared.to_be_bytes());
    raw.extend_from_slice(text.as_bytes());
    raw.push(0);
    let compressed = if finish_stream {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&raw).unwrap();
        enc.finish().unwrap()
    } else {
        let mut comp = Compress::new(Compression::fast(), true);
        sync_flush_chunk(&mut comp, &raw)
    };
    let mut payload = Vec::with_capacity(4 + compressed.len());
    payload.extend_from_slice(&(CLIPBOARD_PROVIDE | CLIPBOARD_TEXT).to_be_bytes());
    payload.extend_from_slice(&compressed);
    payload
}

fn parse_extended_provide(payload: &[u8]) -> String {
    assert!(payload.len() > 4, "short extended clipboard provide");
    let flags = u32::from_be_bytes(payload[0..4].try_into().unwrap());
    assert_ne!(flags & CLIPBOARD_PROVIDE, 0);
    assert_ne!(flags & CLIPBOARD_TEXT, 0);
    let mut decoder = ZlibDecoder::new(&payload[4..]);
    let mut raw = Vec::new();
    decoder.read_to_end(&mut raw).unwrap();
    assert!(raw.len() >= 4);
    let declared = u32::from_be_bytes(raw[0..4].try_into().unwrap()) as usize;
    assert_eq!(raw.len(), 4 + declared);
    let mut value = &raw[4..4 + declared];
    if let Some(pos) = value.iter().position(|&b| b == 0) {
        value = &value[..pos];
    }
    String::from_utf8(value.to_vec()).unwrap()
}

async fn server_exchange_versions(stream: &mut TcpStream) {
    stream.write_all(b"RFB 003.008\n").await.unwrap();
    let mut client_ver = [0u8; 12];
    stream.read_exact(&mut client_ver).await.unwrap();
    assert_eq!(&client_ver, b"RFB 003.008\n");
}

async fn server_send_no_auth_and_result(stream: &mut TcpStream) {
    stream.write_all(&[1u8, 1u8]).await.unwrap(); // one security type: None
    let mut choice = [0u8; 1];
    stream.read_exact(&mut choice).await.unwrap();
    assert_eq!(choice[0], 1);
    stream.write_all(&0u32.to_be_bytes()).await.unwrap();
}

async fn server_expect_client_init_send_server_init(
    stream: &mut TcpStream,
    width: u16,
    height: u16,
    name: &str,
) {
    let mut shared = [0u8; 1];
    stream.read_exact(&mut shared).await.unwrap();
    assert_eq!(shared[0], 1, "client must request a shared session");
    let mut msg = Vec::new();
    msg.extend_from_slice(&width.to_be_bytes());
    msg.extend_from_slice(&height.to_be_bytes());
    msg.extend_from_slice(&PF_RGBA8888);
    msg.extend_from_slice(&(name.len() as u32).to_be_bytes());
    msg.extend_from_slice(name.as_bytes());
    stream.write_all(&msg).await.unwrap();
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClientSetup {
    pf: [u8; 16],
    encodings: Vec<i32>,
}

async fn server_read_client_setup(stream: &mut TcpStream) -> ClientSetup {
    let mut spf = [0u8; 20];
    stream.read_exact(&mut spf).await.unwrap();
    assert_eq!(spf[0], 0, "expected SetPixelFormat");
    let mut pf = [0u8; 16];
    pf.copy_from_slice(&spf[4..20]);
    let mut enc_head = [0u8; 4];
    stream.read_exact(&mut enc_head).await.unwrap();
    assert_eq!(enc_head[0], 2, "expected SetEncodings");
    let count = u16::from_be_bytes([enc_head[2], enc_head[3]]) as usize;
    let mut enc_bytes = vec![0u8; count * 4];
    stream.read_exact(&mut enc_bytes).await.unwrap();
    let encodings: Vec<i32> = enc_bytes
        .chunks_exact(4)
        .map(|c| i32::from_be_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    ClientSetup { pf, encodings }
}

async fn server_handshake_no_auth(
    stream: &mut TcpStream,
    width: u16,
    height: u16,
    name: &str,
) -> ClientSetup {
    server_exchange_versions(stream).await;
    server_send_no_auth_and_result(stream).await;
    server_expect_client_init_send_server_init(stream, width, height, name).await;
    server_read_client_setup(stream).await
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClientMsg {
    Fbur {
        incremental: bool,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
    },
    Key {
        down: bool,
        keysym: u32,
    },
    QemuKey {
        down: bool,
        keysym: u32,
        scancode: u32,
    },
    Pointer {
        mask: u16,
        x: u16,
        y: u16,
        extended_wire: bool,
    },
    CutText {
        length: i32,
        payload: Vec<u8>,
    },
    Fence {
        flags: u32,
        payload: Vec<u8>,
    },
}

async fn read_client_msg(
    stream: &mut TcpStream,
    extended_mouse: bool,
) -> std::io::Result<ClientMsg> {
    let kind = stream.read_u8().await?;
    match kind {
        3 => {
            let mut b = [0u8; 9];
            stream.read_exact(&mut b).await?;
            Ok(ClientMsg::Fbur {
                incremental: b[0] != 0,
                x: u16::from_be_bytes([b[1], b[2]]),
                y: u16::from_be_bytes([b[3], b[4]]),
                w: u16::from_be_bytes([b[5], b[6]]),
                h: u16::from_be_bytes([b[7], b[8]]),
            })
        }
        4 => {
            let mut b = [0u8; 7];
            stream.read_exact(&mut b).await?;
            Ok(ClientMsg::Key {
                down: b[0] != 0,
                keysym: u32::from_be_bytes([b[3], b[4], b[5], b[6]]),
            })
        }
        5 => {
            let mut b = [0u8; 5];
            stream.read_exact(&mut b).await?;
            let first_mask = b[0];
            let extended_wire = extended_mouse && (first_mask & 0x80) != 0;
            let extra = if extended_wire {
                let mut e = [0u8; 1];
                stream.read_exact(&mut e).await?;
                e[0]
            } else {
                0
            };
            let mask = if extended_wire {
                u16::from(first_mask & 0x7f) | (u16::from(extra) << 7)
            } else {
                u16::from(first_mask)
            };
            Ok(ClientMsg::Pointer {
                mask,
                x: u16::from_be_bytes([b[1], b[2]]),
                y: u16::from_be_bytes([b[3], b[4]]),
                extended_wire,
            })
        }
        6 => {
            let mut b = [0u8; 7];
            stream.read_exact(&mut b).await?;
            let length = i32::from_be_bytes([b[3], b[4], b[5], b[6]]);
            let size = length.unsigned_abs() as usize;
            let mut payload = vec![0u8; size];
            stream.read_exact(&mut payload).await?;
            Ok(ClientMsg::CutText { length, payload })
        }
        248 => {
            let mut b = [0u8; 8];
            stream.read_exact(&mut b).await?;
            let flags = u32::from_be_bytes([b[3], b[4], b[5], b[6]]);
            let len = usize::from(b[7]);
            let mut payload = vec![0u8; len];
            stream.read_exact(&mut payload).await?;
            Ok(ClientMsg::Fence { flags, payload })
        }
        255 => {
            let mut b = [0u8; 11];
            stream.read_exact(&mut b).await?;
            assert_eq!(b[0], 0, "QEMU message subtype 0 required for key event");
            let down = u16::from_be_bytes([b[1], b[2]]) != 0;
            let keysym = u32::from_be_bytes([b[3], b[4], b[5], b[6]]);
            let scancode = u32::from_be_bytes([b[7], b[8], b[9], b[10]]);
            Ok(ClientMsg::QemuKey {
                down,
                keysym,
                scancode,
            })
        }
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unexpected client message type {other}"),
        )),
    }
}

async fn drain_until_eof(stream: &mut TcpStream, extended_mouse: bool) -> Vec<ClientMsg> {
    let mut out = Vec::new();
    loop {
        match read_client_msg(stream, extended_mouse).await {
            Ok(msg) => out.push(msg),
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => break,
            // Windows reports a peer-aborted loopback socket as ConnectionAborted (WSAECONNABORTED 10053).
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionAborted => break,
            Err(err) => panic!("mock server read failed: {err}"),
        }
    }
    out
}

async fn expect_no_client_msg(stream: &mut TcpStream, extended_mouse: bool, wait: Duration) {
    match tokio::time::timeout(wait, read_client_msg(stream, extended_mouse)).await {
        Err(_) => {}
        // EOF/reset within the window still proves no client message bytes arrived.
        Ok(Err(_)) => {}
        Ok(Ok(msg)) => panic!("expected no client message, got {msg:?}"),
    }
}

async fn wait_until<F, Fut>(label: &str, timeout: Duration, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if check().await {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {label}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn join_server(handle: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(8), handle)
        .await
        .expect("mock server task hung")
        .expect("mock server task panicked");
}

async fn bind_loopback() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn default_client_options() -> RfbClientOptions {
    RfbClientOptions {
        target_id: "vnc:127.0.0.1:5900".to_owned(),
        timing: RfbTiming::instant(),
        ..RfbClientOptions::default()
    }
}

#[tokio::test]
async fn rfb_vnc_auth_des_known_vectors_and_failure_redaction() {
    let challenge: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    // Independent Node `des.js` vectors for RFC 6143 VNC authentication.
    assert_eq!(
        vnc_auth_response(&challenge, "secret12").unwrap().to_vec(),
        hex_bytes("817402416b165d7ade9c46b5faa42370")
    );
    assert_eq!(
        vnc_auth_response(&challenge, "SuperSecret!42").unwrap().to_vec(),
        hex_bytes("837e90698af4c607697bdd15e32b67d1")
    );
    assert_eq!(
        vnc_auth_response(&challenge, "password").unwrap().to_vec(),
        hex_bytes("b7b9c87777661a7a2299733209bfdfce")
    );
    assert_eq!(
        vnc_auth_response(&challenge, "").unwrap().to_vec(),
        hex_bytes("74f4ae777aa431e89ca4757b2414f4d7")
    );
    assert_eq!(
        vnc_des_key("secret12").to_vec(),
        vec![0xce, 0xa6, 0xc6, 0x4e, 0xa6, 0x2e, 0x8c, 0x4c]
    );
    assert_eq!(vnc_des_key("").to_vec(), vec![0u8; 8]);
    assert_eq!(
        vnc_des_key("123456789").to_vec(),
        vnc_des_key("12345678").to_vec()
    );

    // Scenario A: valid VNC-auth handshake.
    let (listener, port) = bind_loopback().await;
    let expected_resp = hex_bytes("817402416b165d7ade9c46b5faa42370");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        server_exchange_versions(&mut stream).await;
        stream.write_all(&[1u8, 2u8]).await.unwrap(); // VncAuth only
        let mut choice = [0u8; 1];
        stream.read_exact(&mut choice).await.unwrap();
        assert_eq!(choice[0], 2);
        stream.write_all(&challenge).await.unwrap();
        let mut resp = [0u8; 16];
        stream.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp.to_vec(), expected_resp);
        stream.write_all(&0u32.to_be_bytes()).await.unwrap();
        server_expect_client_init_send_server_init(&mut stream, 8, 6, "QEMU").await;
        let setup = server_read_client_setup(&mut stream).await;
        assert_eq!(setup.pf, PF_RGBA8888);
        let _ = drain_until_eof(&mut stream, false).await;
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut opts = default_client_options();
    opts.target_id = format!("vnc:127.0.0.1:{port}");
    opts.password = Some(SecretString::new("secret12"));
    let client = RfbClient::connect(stream, opts).await.unwrap();
    assert!(client.is_connected());
    assert_eq!(client.desktop_name().await, "QEMU");
    let fb = client.framebuffer().await;
    assert_eq!((fb.width, fb.height), (8, 6));
    client.close().await;
    join_server(server).await;

    // Scenario B: rejected VNC auth scrubs password and ticket tokens.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        server_exchange_versions(&mut stream).await;
        stream.write_all(&[1u8, 2u8]).await.unwrap();
        let mut choice = [0u8; 1];
        stream.read_exact(&mut choice).await.unwrap();
        assert_eq!(choice[0], 2);
        stream.write_all(&challenge).await.unwrap();
        let mut resp = [0u8; 16];
        stream.read_exact(&mut resp).await.unwrap();
        stream.write_all(&1u32.to_be_bytes()).await.unwrap();
        let reason = "denied for password SuperSecret!42 reason_detail=auth_mismatch";
        stream
            .write_all(&(reason.len() as u32).to_be_bytes())
            .await
            .unwrap();
        stream.write_all(reason.as_bytes()).await.unwrap();
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut opts = default_client_options();
    opts.target_id = "vnc:127.0.0.1:5900-authfail".to_owned();
    opts.password = Some(SecretString::new("SuperSecret!42"));
    let err = match RfbClient::connect(stream, opts).await {
        Ok(_) => panic!("authentication must fail"),
        Err(err) => err,
    };
    match &err {
        RemoteDriverError::AuthFailed { target_id, message } => {
            assert_eq!(target_id, "vnc:127.0.0.1:5900-authfail");
            assert!(message.contains("[REDACTED]"), "message: {message}");
            assert!(
                !message.contains("SuperSecret!42"),
                "raw password leaked: {message}"
            );
            assert!(
                message.contains("reason_detail=auth_mismatch"),
                "non-secret diagnostic context must stay intact: {message}"
            );
        }
        other => panic!("expected AuthFailed, got {other:?}"),
    }
    let rendered = err.to_string();
    assert!(!rendered.contains("SuperSecret!42"));
    assert!(rendered.contains("reason_detail=auth_mismatch"));
    join_server(server).await;

    // Scenario C: VNC auth required but no password supplied.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        server_exchange_versions(&mut stream).await;
        stream.write_all(&[1u8, 2u8]).await.unwrap();
        let mut buf = [0u8; 1];
        let _ = stream.read(&mut buf).await;
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let err = match RfbClient::connect(stream, default_client_options()).await {
        Ok(_) => panic!("expected AuthRequired"),
        Err(err) => err,
    };
    match err {
        RemoteDriverError::AuthRequired { .. } => {}
        other => panic!("expected AuthRequired, got {other:?}"),
    }
    join_server(server).await;

    // Scenario D: RFB 3.3 version negotiation (u32 security type, no result for None).
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.write_all(b"RFB 003.003\n").await.unwrap();
        let mut ver = [0u8; 12];
        stream.read_exact(&mut ver).await.unwrap();
        assert_eq!(&ver, b"RFB 003.003\n");
        stream.write_all(&1u32.to_be_bytes()).await.unwrap();
        server_expect_client_init_send_server_init(&mut stream, 3, 2, "old").await;
        let setup = server_read_client_setup(&mut stream).await;
        assert_eq!(setup.pf, PF_RGBA8888);
        let _ = drain_until_eof(&mut stream, false).await;
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, default_client_options()).await.unwrap();
    assert_eq!(client.desktop_name().await, "old");
    let fb = client.framebuffer().await;
    assert_eq!((fb.width, fb.height), (3, 2));
    client.close().await;
    join_server(server).await;
}

#[tokio::test]
async fn rfb_initial_frame_guard_ignores_pseudo_rects_and_negotiates_qemu_extensions() {
    let (listener, port) = bind_loopback().await;
    let fbur_count = Arc::new(AtomicUsize::new(0));
    let fbur_count_server = Arc::clone(&fbur_count);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let setup = server_handshake_no_auth(&mut stream, 4, 3, "QEMU").await;
        assert_eq!(setup.pf, PF_RGBA8888);
        let first = read_client_msg(&mut stream, false).await.unwrap();
        match first {
            ClientMsg::Fbur { incremental, w, h, .. } => {
                assert!(!incremental);
                assert_eq!((w, h), (4, 3));
            }
            other => panic!("expected FBUR, got {other:?}"),
        }
        fbur_count_server.fetch_add(1, Ordering::SeqCst);
        // Pseudo-only update: QemuExtendedKeyEvent (-258) + DesktopName (-307) "QEMU-PVE".
        let mut dn = rect_header(0, 0, 0, 0, -307);
        dn.extend_from_slice(&8u32.to_be_bytes());
        dn.extend_from_slice(b"QEMU-PVE");
        let pseudo = framebuffer_update(&[rect_header(0, 0, 0, 0, -258), dn]);
        stream.write_all(&pseudo).await.unwrap();
        // The client must keep asking (non-incremental) instead of accepting pseudo-rects.
        let second = read_client_msg(&mut stream, false).await.unwrap();
        match second {
            ClientMsg::Fbur { incremental, .. } => assert!(!incremental),
            other => panic!("expected second FBUR, got {other:?}"),
        }
        fbur_count_server.fetch_add(1, Ordering::SeqCst);
        // Hold real pixels back: pseudo-only updates must never satisfy the initial frame.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let pixels: Vec<[u8; 3]> = (0..12)
            .map(|i| [i as u8 * 10, 0x40 + i as u8, 0x80 + i as u8])
            .collect();
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 4, 3, &pixels)]))
            .await
            .unwrap();
        let extra = drain_until_eof(&mut stream, false).await;
        let more = extra
            .iter()
            .filter(|m| matches!(m, ClientMsg::Fbur { .. }))
            .count();
        fbur_count_server.fetch_add(more, Ordering::SeqCst);
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, default_client_options()).await.unwrap();
    let started_at = tokio::time::Instant::now();
    let fb = client
        .wait_for_initial_frame(Duration::from_secs(3))
        .await
        .unwrap();
    let elapsed = started_at.elapsed();
    assert!(
        elapsed >= Duration::from_millis(100),
        "wait_for_initial_frame returned too early ({elapsed:?}); pseudo-rects must not satisfy it"
    );
    assert_eq!((fb.width, fb.height), (4, 3));
    let pixels: Vec<[u8; 3]> = (0..12)
        .map(|i| [i as u8 * 10, 0x40 + i as u8, 0x80 + i as u8])
        .collect();
    assert_eq!(fb.rgba, expand_rgb(&pixels));
    assert_eq!(fb.geometry_rev, 1);
    assert_eq!(fb.frame_seq, 1);
    let supports = client.supports().await;
    assert!(supports.qemu_extended_key_event);
    assert!(!supports.extended_clipboard);
    assert_eq!(client.desktop_name().await, "QEMU-PVE");
    client.close().await;
    join_server(server).await;
    assert!(
        fbur_count.load(Ordering::SeqCst) >= 2,
        "client must issue at least two FramebufferUpdateRequests"
    );
}

#[tokio::test]
async fn rfb_zlib_stream_raw_copyrect_overlap_and_client_setup_order() {
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let setup = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        assert_eq!(setup.pf, PF_RGBA8888);
        assert_eq!(setup.encodings, CLIENT_ENCODINGS.to_vec());

        // Update #1: two Zlib rects sharing one persistent stream.
        let msg = read_client_msg(&mut stream, false).await.unwrap();
        match msg {
            ClientMsg::Fbur { incremental, .. } => assert!(!incremental),
            other => panic!("expected FBUR, got {other:?}"),
        }
        let mut comp = Compress::new(Compression::fast(), true);
        let top: Vec<[u8; 3]> = (0..8)
            .map(|i| {
                let x = i % 4;
                let y = i / 4;
                [10 * x as u8 + 1, 10 * y as u8 + 2, 100]
            })
            .collect();
        let bottom: Vec<[u8; 3]> = (0..8)
            .map(|i| {
                let x = i % 4;
                let y = 2 + i / 4;
                [10 * x as u8 + 1, 10 * y as u8 + 2, 100]
            })
            .collect();
        let rect_a = zlib_rect_from_chunk(&mut comp, 0, 0, 4, 2, &top);
        let rect_b = zlib_rect_from_chunk(&mut comp, 0, 2, 4, 2, &bottom);
        stream
            .write_all(&framebuffer_update(&[rect_a, rect_b]))
            .await
            .unwrap();

        // Update #2: third Zlib chunk overwrites (0,0), then overlapping CopyRect downward.
        let msg = read_client_msg(&mut stream, false).await.unwrap();
        match msg {
            ClientMsg::Fbur { incremental, .. } => assert!(incremental),
            other => panic!("expected FBUR, got {other:?}"),
        }
        let rect_c = zlib_rect_from_chunk(&mut comp, 0, 0, 1, 1, &[[250, 10, 20]]);
        let mut copy_down = rect_header(1, 2, 3, 2, 1);
        copy_down.extend_from_slice(&0u16.to_be_bytes());
        copy_down.extend_from_slice(&1u16.to_be_bytes());
        stream
            .write_all(&framebuffer_update(&[rect_c, copy_down]))
            .await
            .unwrap();

        // Update #3: overlapping CopyRect upward + Raw rect.
        let msg = read_client_msg(&mut stream, false).await.unwrap();
        match msg {
            ClientMsg::Fbur { incremental, .. } => assert!(incremental),
            other => panic!("expected FBUR, got {other:?}"),
        }
        let mut copy_up = rect_header(0, 1, 3, 2, 1);
        copy_up.extend_from_slice(&1u16.to_be_bytes());
        copy_up.extend_from_slice(&2u16.to_be_bytes());
        let raw = raw_rect_rgb(3, 3, 1, 1, &[[9, 8, 7]]);
        stream
            .write_all(&framebuffer_update(&[copy_up, raw]))
            .await
            .unwrap();
        let _ = drain_until_eof(&mut stream, false).await;
    });

    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, default_client_options()).await.unwrap();
    assert_eq!(client.pixel_format().await, PixelFormat::RGBA8888);
    assert_eq!(client.server_pixel_format().await, PixelFormat::RGBA8888);

    let pix = |x: usize, y: usize| -> [u8; 3] { [10 * x as u8 + 1, 10 * y as u8 + 2, 100] };
    let mut expected: Vec<[u8; 3]> = (0..16)
        .map(|i| pix(i % 4, i / 4))
        .collect();
    let get = |grid: &[[u8; 3]], x: usize, y: usize| grid[y * 4 + x];

    client.request_update(false).await.unwrap();
    wait_until("frame_seq 1", Duration::from_secs(3), || async {
        client.framebuffer().await.frame_seq >= 1
    })
    .await;
    let fb1 = client.framebuffer().await;
    assert_eq!(fb1.rgba, expand_rgb(&expected));
    assert_eq!(fb1.frame_seq, 1);

    // Update #2: overwrite (0,0), then copy (0,1,3,2) -> (1,2,3,2) overlap-safe.
    expected[0] = [250, 10, 20];
    let src2: Vec<[u8; 3]> = (0..2)
        .flat_map(|dy| (0..3).map(move |dx| (dx, 1 + dy)))
        .map(|(x, y)| get(&expected, x, y))
        .collect();
    for dy in 0..2 {
        for dx in 0..3 {
            expected[(2 + dy) * 4 + (1 + dx)] = src2[dy * 3 + dx];
        }
    }
    client.request_update(true).await.unwrap();
    wait_until("frame_seq 2", Duration::from_secs(3), || async {
        client.framebuffer().await.frame_seq >= 2
    })
    .await;
    let fb2 = client.framebuffer().await;
    assert_eq!(fb2.rgba, expand_rgb(&expected));
    assert_eq!(fb2.frame_seq, 2);

    // Update #3: copy (1,2,3,2) -> (0,1,3,2), then raw pixel at (3,3).
    let src3: Vec<[u8; 3]> = (0..2)
        .flat_map(|dy| (0..3).map(move |dx| (1 + dx, 2 + dy)))
        .map(|(x, y)| get(&expected, x, y))
        .collect();
    for dy in 0..2 {
        for dx in 0..3 {
            expected[(1 + dy) * 4 + dx] = src3[dy * 3 + dx];
        }
    }
    expected[3 * 4 + 3] = [9, 8, 7];
    client.request_update(true).await.unwrap();
    wait_until("frame_seq 3", Duration::from_secs(3), || async {
        client.framebuffer().await.frame_seq >= 3
    })
    .await;
    let fb3 = client.framebuffer().await;
    assert_eq!(fb3.rgba, expand_rgb(&expected));
    assert_eq!(fb3.frame_seq, 3);
    assert_eq!(fb3.geometry_rev, 1);
    assert_eq!((fb3.width, fb3.height), (4, 4));
    client.close().await;
    join_server(server).await;
}

#[tokio::test]
async fn rfb_desktop_size_and_extended_desktop_size_resize() {
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;

        let _ = read_client_msg(&mut stream, false).await.unwrap();
        let pixels: Vec<[u8; 3]> = (0..16).map(|i| [i as u8, 20, 30]).collect();
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 4, 4, &pixels)]))
            .await
            .unwrap();

        // DesktopSize(-223) -> 6x2
        let _ = read_client_msg(&mut stream, false).await.unwrap();
        stream
            .write_all(&framebuffer_update(&[rect_header(0, 0, 6, 2, -223)]))
            .await
            .unwrap();

        // ExtendedDesktopSize(-308) -> 3x3 with one screen
        let _ = read_client_msg(&mut stream, false).await.unwrap();
        let mut eds = rect_header(0, 0, 3, 3, -308);
        eds.extend_from_slice(&[1u8, 0, 0, 0]);
        eds.extend_from_slice(&1u32.to_be_bytes());
        eds.extend_from_slice(&0u16.to_be_bytes());
        eds.extend_from_slice(&0u16.to_be_bytes());
        eds.extend_from_slice(&3u16.to_be_bytes());
        eds.extend_from_slice(&3u16.to_be_bytes());
        eds.extend_from_slice(&0u32.to_be_bytes());
        stream.write_all(&framebuffer_update(&[eds])).await.unwrap();

        // ExtendedDesktopSize client-initiated failure (reason=1,status=1) -> no resize
        let _ = read_client_msg(&mut stream, false).await.unwrap();
        let mut eds_noop = rect_header(1, 1, 5, 5, -308);
        eds_noop.extend_from_slice(&[0u8, 0, 0, 0]);
        stream
            .write_all(&framebuffer_update(&[eds_noop]))
            .await
            .unwrap();

        // 1x1 Raw pixel follows immediately; reaching it proves update #4 was a no-op.
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(2, 2, 1, 1, &[[77, 88, 99]])]))
            .await
            .unwrap();
        let _ = drain_until_eof(&mut stream, false).await;
    });

    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, default_client_options()).await.unwrap();

    client.request_update(false).await.unwrap();
    wait_until("frame_seq 1", Duration::from_secs(3), || async {
        client.framebuffer().await.frame_seq >= 1
    })
    .await;
    let fb = client.framebuffer().await;
    assert_eq!((fb.width, fb.height), (4, 4));
    assert_eq!(fb.geometry_rev, 1);

    client.request_update(true).await.unwrap();
    wait_until("resize 6x2", Duration::from_secs(3), || async {
        let fb = client.framebuffer().await;
        fb.width == 6 && fb.height == 2
    })
    .await;
    let fb = client.framebuffer().await;
    assert_eq!(fb.frame_seq, 2);
    assert_eq!(fb.geometry_rev, 2);
    assert_eq!(fb.rgba.len(), 6 * 2 * 4);
    for y in 0..2usize {
        for x in 0..4usize {
            let idx = (y * 6 + x) * 4;
            let old = (y * 4 + x) as u8;
            assert_eq!(&fb.rgba[idx..idx + 3], &[old, 20, 30]);
            assert_eq!(fb.rgba[idx + 3], 255);
        }
    }
    assert_eq!(fb.pixel_rgba(4, 0), Some([0, 0, 0, 255]));
    assert_eq!(fb.pixel_rgba(5, 1), Some([0, 0, 0, 255]));

    client.request_update(true).await.unwrap();
    wait_until("resize 3x3", Duration::from_secs(3), || async {
        let fb = client.framebuffer().await;
        fb.width == 3 && fb.height == 3
    })
    .await;
    let fb = client.framebuffer().await;
    assert_eq!(fb.frame_seq, 3);
    assert_eq!(fb.geometry_rev, 3);
    assert!(client.supports().await.extended_desktop_size);
    assert_eq!(fb.rgba.len(), 3 * 3 * 4);
    for y in 0..2usize {
        for x in 0..3usize {
            let idx = (y * 3 + x) * 4;
            let old = (y * 4 + x) as u8;
            assert_eq!(&fb.rgba[idx..idx + 3], &[old, 20, 30]);
            assert_eq!(fb.rgba[idx + 3], 255);
        }
    }
    assert_eq!(fb.pixel_rgba(1, 2), Some([0, 0, 0, 255]));

    client.request_update(true).await.unwrap();
    wait_until("update 5 raw pixel", Duration::from_secs(3), || async {
        client.framebuffer().await.pixel_rgba(2, 2) == Some([77, 88, 99, 255])
    })
    .await;
    let fb = client.framebuffer().await;
    assert_eq!((fb.width, fb.height), (3, 3));
    assert_eq!(fb.geometry_rev, 3);
    assert_eq!(fb.frame_seq, 4);
    client.close().await;
    join_server(server).await;
}

#[tokio::test]
async fn rfb_extended_clipboard_caps_notify_provide_request_roundtrip() {
    let (listener, port) = bind_loopback().await;
    let caps_replies = Arc::new(AtomicUsize::new(0));
    let caps_replies_server = Arc::clone(&caps_replies);
    let parsed_provides = Arc::new(AtomicUsize::new(0));
    let parsed_provides_server = Arc::clone(&parsed_provides);
    let limit = 2 * 1024 * 1024u32;
    let all_flags = CLIPBOARD_CAPS
        | CLIPBOARD_TEXT
        | CLIPBOARD_REQUEST
        | CLIPBOARD_PEEK
        | CLIPBOARD_NOTIFY
        | CLIPBOARD_PROVIDE;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 3, "QEMU").await;
        let caps1 = server_caps_payload(all_flags, limit);
        stream
            .write_all(&cut_text_extended_payload(&caps1))
            .await
            .unwrap();
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert_eq!(length, -8);
                let flags = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                let max = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                assert_eq!(flags, all_flags);
                assert_eq!(max, limit);
            }
            other => panic!("expected client CAPS, got {other:?}"),
        }
        caps_replies_server.fetch_add(1, Ordering::SeqCst);

        // Server NOTIFY|TEXT -> client REQUEST|TEXT
        stream
            .write_all(&cut_text_extended_payload(
                &(CLIPBOARD_NOTIFY | CLIPBOARD_TEXT).to_be_bytes(),
            ))
            .await
            .unwrap();
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert_eq!(length, -4);
                assert_eq!(
                    u32::from_be_bytes(payload[..4].try_into().unwrap()),
                    CLIPBOARD_REQUEST | CLIPBOARD_TEXT
                );
            }
            other => panic!("expected REQUEST|TEXT, got {other:?}"),
        }
        // Server PROVIDE|TEXT (finished zlib stream) with CRLF content.
        let provide = server_provide_payload("你好世界\r\n第二行", true);
        stream
            .write_all(&cut_text_extended_payload(&provide))
            .await
            .unwrap();

        // Client sends direct PROVIDE|TEXT because CAPS1 announced PROVIDE + limit.
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert!(length < 0);
                assert_eq!(parse_extended_provide(&payload), "你好世界");
                parsed_provides_server.fetch_add(1, Ordering::SeqCst);
            }
            other => panic!("expected client PROVIDE, got {other:?}"),
        }

        // CAPS2 without PROVIDE: client replies CAPS; that peer is treated as
        // a legacy-copy peer (`wants_legacy_copy`), so sending text emits a
        // legacy Latin-1 copy FIRST and then NOTIFY|TEXT.
        let caps2 = server_caps_payload(
            CLIPBOARD_CAPS | CLIPBOARD_TEXT | CLIPBOARD_REQUEST | CLIPBOARD_PEEK | CLIPBOARD_NOTIFY,
            limit,
        );
        stream
            .write_all(&cut_text_extended_payload(&caps2))
            .await
            .unwrap();
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert_eq!(length, -8);
                assert_eq!(
                    u32::from_be_bytes(payload[0..4].try_into().unwrap()),
                    all_flags
                );
            }
            other => panic!("expected second CAPS reply, got {other:?}"),
        }
        caps_replies_server.fetch_add(1, Ordering::SeqCst);

        // 1) legacy Latin-1 copy first (non-Latin-1 chars become '?').
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert_eq!(length, 4, "peer without PROVIDE must get legacy copy first");
                assert_eq!(payload, b"????");
            }
            other => panic!("expected legacy copy before NOTIFY, got {other:?}"),
        }
        // 2) then NOTIFY|TEXT (peer takes notify).
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert_eq!(length, -4);
                assert_eq!(
                    u32::from_be_bytes(payload[..4].try_into().unwrap()),
                    CLIPBOARD_NOTIFY | CLIPBOARD_TEXT
                );
            }
            other => panic!("expected NOTIFY|TEXT, got {other:?}"),
        }
        // Server REQUEST|TEXT -> client PROVIDE|TEXT from outbound clipboard.
        stream
            .write_all(&cut_text_extended_payload(
                &(CLIPBOARD_REQUEST | CLIPBOARD_TEXT).to_be_bytes(),
            ))
            .await
            .unwrap();
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert!(length < 0);
                assert_eq!(parse_extended_provide(&payload), "第二段😀");
                parsed_provides_server.fetch_add(1, Ordering::SeqCst);
            }
            other => panic!("expected client PROVIDE reply, got {other:?}"),
        }
        let _ = drain_until_eof(&mut stream, false).await;
    });

    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, default_client_options()).await.unwrap();
    let text = client
        .wait_for_clipboard_change(0, Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(text.as_deref(), Some("你好世界\n第二行"));
    assert_eq!(
        client.last_clipboard_text().await.as_deref(),
        Some("你好世界\n第二行")
    );
    let supports = client.supports().await;
    assert!(supports.extended_clipboard);
    assert!(supports.unicode_clipboard);

    client.send_extended_clipboard_text("你好世界").await.unwrap();
    assert_eq!(
        client.last_clipboard_text().await.as_deref(),
        Some("你好世界")
    );
    wait_until("first client PROVIDE parsed", Duration::from_secs(3), || async {
        parsed_provides.load(Ordering::SeqCst) >= 1
    })
    .await;
    wait_until("second CAPS reply observed by server", Duration::from_secs(3), || async {
        caps_replies.load(Ordering::SeqCst) >= 2
    })
    .await;
    client.send_extended_clipboard_text("第二段😀").await.unwrap();
    assert_eq!(
        client.last_clipboard_text().await.as_deref(),
        Some("第二段😀")
    );
    wait_until("second client PROVIDE parsed", Duration::from_secs(3), || async {
        parsed_provides.load(Ordering::SeqCst) >= 2
    })
    .await;
    client.close().await;
    join_server(server).await;
}

fn server_provide_from_raw(raw: &[u8], finish_stream: bool) -> Vec<u8> {
    let compressed = if finish_stream {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    } else {
        let mut comp = Compress::new(Compression::fast(), true);
        sync_flush_chunk(&mut comp, raw)
    };
    let mut payload = Vec::with_capacity(4 + compressed.len());
    payload.extend_from_slice(&(CLIPBOARD_PROVIDE | CLIPBOARD_TEXT).to_be_bytes());
    payload.extend_from_slice(&compressed);
    payload
}

#[tokio::test]
async fn rfb_clipboard_zip_bomb_guard_latin1_oversize_skip_and_fallback() {
    // Part A: max_clipboard_bytes = 64; bomb and oversized inputs are ignored/skipped.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        let limit = 64u32;
        let caps = server_caps_payload(
            CLIPBOARD_CAPS
                | CLIPBOARD_TEXT
                | CLIPBOARD_NOTIFY
                | CLIPBOARD_PROVIDE
                | CLIPBOARD_REQUEST
                | CLIPBOARD_PEEK,
            limit,
        );
        stream
            .write_all(&cut_text_extended_payload(&caps))
            .await
            .unwrap();
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert_eq!(length, -8);
                assert_eq!(
                    u32::from_be_bytes(payload[4..8].try_into().unwrap()),
                    64
                );
            }
            other => panic!("expected client CAPS, got {other:?}"),
        }
        // 1) 1000-byte inflated payload exceeds the 4 + 64 output guard.
        let mut raw_bomb = Vec::new();
        raw_bomb.extend_from_slice(&1000u32.to_be_bytes());
        raw_bomb.extend_from_slice(&[b'A'; 1000]);
        let bomb = server_provide_from_raw(&raw_bomb, true);
        assert!(bomb.len() < 200);
        stream
            .write_all(&cut_text_extended_payload(&bomb))
            .await
            .unwrap();
        // 2) Declared size 100 exceeds max 64 despite a tiny inflated body.
        let mut raw_decl = Vec::new();
        raw_decl.extend_from_slice(&100u32.to_be_bytes());
        raw_decl.extend_from_slice(b"abcd");
        let decl = server_provide_from_raw(&raw_decl, false);
        stream
            .write_all(&cut_text_extended_payload(&decl))
            .await
            .unwrap();
        // 3) Oversized Latin-1 ServerCutText (1000 > 64) is skipped cleanly.
        let mut oversized = Vec::new();
        oversized.push(3u8);
        oversized.extend_from_slice(&[0, 0, 0]);
        oversized.extend_from_slice(&1000u32.to_be_bytes());
        oversized.extend_from_slice(&[b'Z'; 1000]);
        stream.write_all(&oversized).await.unwrap();
        // 4) Valid Latin-1 cut text arrives next.
        stream
            .write_all(&server_cut_text_latin1(&[0x63, 0x61, 0x66, 0xe9]))
            .await
            .unwrap();
        let _ = drain_until_eof(&mut stream, false).await;
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut opts = default_client_options();
    opts.max_clipboard_bytes = 64;
    let client = RfbClient::connect(stream, opts).await.unwrap();
    let text = client
        .wait_for_clipboard_change(0, Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(text.as_deref(), Some("café"));
    assert!(client.is_connected());
    assert_eq!(client.clipboard_generation().await, 1);
    client.close().await;
    join_server(server).await;

    // Part B: without ExtendedClipboard, non-ASCII is refused and ASCII uses Latin-1.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert_eq!(length, 5);
                assert_eq!(payload, b"Hello");
            }
            other => panic!("expected Latin-1 ClientCutText, got {other:?}"),
        }
        let _ = drain_until_eof(&mut stream, false).await;
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, default_client_options()).await.unwrap();
    let batch = RfbActionBatch::new(vec![RfbAction::ClipboardSet {
        text: "你好".to_owned(),
    }]);
    match client.execute_actions(&batch).await.unwrap_err() {
        RemoteDriverError::UnicodeInputUnsupported { capabilities, .. } => {
            assert!(!capabilities.rfb_extended_clipboard_negotiated);
            assert!(!capabilities.unicode_clipboard);
        }
        other => panic!("expected UnicodeInputUnsupported, got {other:?}"),
    }
    assert!(matches!(
        client.send_extended_clipboard_text("你好").await.unwrap_err(),
        RemoteDriverError::UnicodeInputUnsupported { .. }
    ));
    // Only the valid ASCII fallback reaches the wire.
    client.send_extended_clipboard_text("Hello").await.unwrap();
    client.close().await;
    join_server(server).await;
}

async fn expect_qemu_key(
    stream: &mut TcpStream,
    extended_mouse: bool,
    down: bool,
    keysym: u32,
    scancode: u32,
) {
    match read_client_msg(stream, extended_mouse).await.unwrap() {
        ClientMsg::QemuKey {
            down: d,
            keysym: k,
            scancode: s,
        } => {
            assert_eq!(
                (d, k, s),
                (down, keysym, scancode),
                "QemuExtendedKeyEvent mismatch"
            );
        }
        other => panic!("expected QemuKey({down},{keysym:#x},{scancode:#x}), got {other:?}"),
    }
}

async fn expect_pointer(
    stream: &mut TcpStream,
    extended_mouse: bool,
    mask: u16,
    x: u16,
    y: u16,
    extended_wire: bool,
) {
    match read_client_msg(stream, extended_mouse).await.unwrap() {
        ClientMsg::Pointer {
            mask: m,
            x: px,
            y: py,
            extended_wire: wire,
        } => {
            assert_eq!(
                (m, px, py, wire),
                (mask, x, y, extended_wire),
                "PointerEvent mismatch"
            );
        }
        other => panic!("expected Pointer({mask:#x},{x},{y}), got {other:?}"),
    }
}

#[tokio::test]
async fn rfb_qemu_key_event_chords_release_and_extended_mouse_buttons() {
    // Chord normalization never blocks Ctrl+Alt+Delete / Ctrl+Alt+F1.
    let chord = normalize_rfb_key_chord("Ctrl+Alt+Delete").unwrap();
    assert_eq!(
        chord.iter().map(|k| k.keysym).collect::<Vec<_>>(),
        vec![0xffe3, 0xffe9, 0xffff]
    );
    assert_eq!(
        chord.iter().map(|k| k.xt_scancode).collect::<Vec<_>>(),
        vec![0x1d, 0x38, 0xd3]
    );
    let chord_f1 = normalize_rfb_key_chord("Ctrl+Alt+F1").unwrap();
    assert_eq!(
        chord_f1.iter().map(|k| k.keysym).collect::<Vec<_>>(),
        vec![0xffe3, 0xffe9, 0xffbe]
    );
    assert_eq!(
        chord_f1.iter().map(|k| k.xt_scancode).collect::<Vec<_>>(),
        vec![0x1d, 0x38, 0x3b]
    );
    assert_eq!(ALL_MODIFIER_KEYS.len(), 8);
    assert_eq!(SHIFT_LEFT_KEY.xt_scancode, 0x2a);
    assert_eq!(resolve_key_token("Ctrl").unwrap()[0].keysym, 0xffe3);
    assert_eq!(resolve_key_token("Delete").unwrap()[0].keysym, 0xffff);

    // R0 regression: single digit tokens resolve through DOM `DigitN` names
    // (never the old ASCII-byte splice `Digit49`).
    let expected_digits: [(char, u32, u32); 10] = [
        ('0', 0x30, 0x0b),
        ('1', 0x31, 0x02),
        ('2', 0x32, 0x03),
        ('3', 0x33, 0x04),
        ('4', 0x34, 0x05),
        ('5', 0x35, 0x06),
        ('6', 0x36, 0x07),
        ('7', 0x37, 0x08),
        ('8', 0x38, 0x09),
        ('9', 0x39, 0x0a),
    ];
    for (ch, keysym, scancode) in expected_digits {
        let token = resolve_key_token(&ch.to_string()).unwrap_or_else(|err| {
            panic!("digit token {ch:?} must resolve: {err}");
        });
        assert_eq!(token.len(), 1);
        assert_eq!(token[0].keysym, keysym, "digit {ch} keysym");
        assert_eq!(token[0].xt_scancode, scancode, "digit {ch} scancode");
        let ascii = cua_devices_remote::rfb::scancode::ascii_char_to_rfb_key(ch).unwrap();
        assert_eq!((ascii.keysym, ascii.xt_scancode), (keysym, scancode));
    }
    let ctrl_1 = normalize_rfb_key_chord("Ctrl+1").unwrap();
    assert_eq!(
        ctrl_1
            .iter()
            .map(|k| (k.keysym, k.xt_scancode))
            .collect::<Vec<_>>(),
        vec![(0xffe3, 0x1d), (0x31, 0x02)]
    );

    // Part A: server advertises QemuExtendedKeyEvent (-258) and ExtendedMouseButtons (-316).
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 64, 64, "QEMU").await;
        let pseudo = framebuffer_update(&[
            rect_header(0, 0, 0, 0, -258),
            rect_header(0, 0, 0, 0, -316),
        ]);
        stream.write_all(&pseudo).await.unwrap();

        // 1) Normal key: 'a' down/up uses the exact 12-byte QEMU layout.
        expect_qemu_key(&mut stream, true, true, 0x61, 0x1e).await;
        expect_qemu_key(&mut stream, true, false, 0x61, 0x1e).await;
        // 2) Extended key: Delete (0xe0 0x53 -> 0xd3) down, then released via release_all_inputs.
        expect_qemu_key(&mut stream, true, true, 0xffff, 0xd3).await;
        expect_qemu_key(&mut stream, true, false, 0xffff, 0xd3).await;
        // 3) Ctrl+Alt+Delete chord is dispatched verbatim.
        let delete_seq = [
            (true, 0xffe3u32, 0x1du32),
            (true, 0xffe9, 0x38),
            (true, 0xffff, 0xd3),
            (false, 0xffff, 0xd3),
            (false, 0xffe9, 0x38),
            (false, 0xffe3, 0x1d),
        ];
        for (down, keysym, scancode) in delete_seq {
            expect_qemu_key(&mut stream, true, down, keysym, scancode).await;
        }
        // 4) Ctrl+Alt+F1 chord is dispatched verbatim.
        let f1_seq = [
            (true, 0xffe3u32, 0x1du32),
            (true, 0xffe9, 0x38),
            (true, 0xffbe, 0x3b),
            (false, 0xffbe, 0x3b),
            (false, 0xffe9, 0x38),
            (false, 0xffe3, 0x1d),
        ];
        for (down, keysym, scancode) in f1_seq {
            expect_qemu_key(&mut stream, true, down, keysym, scancode).await;
        }
        // 5) Extended mouse button mask 0x81 uses the 7-byte PointerEvent form.
        expect_pointer(&mut stream, true, 0x81, 10, 20, true).await;
        // release_all_inputs sends a standard 6-byte PointerEvent with mask 0.
        expect_pointer(&mut stream, true, 0x00, 10, 20, false).await;
        // Interleaved preview masks are merged, including during moves and cleanup.
        for mask in [1, 5, 5, 4, 0] {
            expect_pointer(&mut stream, true, mask, 10, 20, false).await;
        }
        // 6) Plain mask stays 6 bytes.
        expect_pointer(&mut stream, true, 0x01, 5, 6, false).await;
        let extra = drain_until_eof(&mut stream, true).await;
        assert!(extra.is_empty(), "unexpected extra messages: {extra:?}");
    });

    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, default_client_options()).await.unwrap();
    wait_until("QEMU extensions advertised", Duration::from_secs(3), || async {
        let s = client.supports().await;
        s.qemu_extended_key_event && s.extended_mouse_buttons
    })
    .await;
    client.send_key_event(true, 0x61, 0x1e).await.unwrap();
    client.send_key_event(false, 0x61, 0x1e).await.unwrap();
    client.send_key_event(true, 0xffff, 0xd3).await.unwrap();
    client.release_all_inputs().await.unwrap();

    let batch_delete = RfbActionBatch::new(vec![RfbAction::Key {
        keys: "Ctrl+Alt+Delete".to_owned(),
    }]);
    let result = client.execute_actions(&batch_delete).await.unwrap();
    assert_eq!(result.outcome, DeliveryOutcome::Accepted);
    assert_eq!(result.completed_steps, 1);
    assert!(result.bytes_sent);
    assert_eq!(result.step_results[0].kind, "key");
    assert_eq!(result.step_results[0].detail.as_deref(), Some("ctrl+alt+delete"));

    let batch_f1 = RfbActionBatch::new(vec![RfbAction::Key {
        keys: "Ctrl+Alt+F1".to_owned(),
    }]);
    let result = client.execute_actions(&batch_f1).await.unwrap();
    assert_eq!(result.outcome, DeliveryOutcome::Accepted);
    assert_eq!(result.completed_steps, 1);

    client.send_pointer_event(0x81, 10, 20).await.unwrap();
    client.release_all_inputs().await.unwrap();
    for (owner, button) in [("a", 1), ("b", 4)] {
        let mut batch = RfbActionBatch::new(vec![RfbAction::MouseDown { x: None, y: None, button }]);
        batch.owner_id = Some(owner.into());
        client.execute_actions(&batch).await.unwrap();
    }
    client.execute_actions(&RfbActionBatch::new(vec![RfbAction::Move { x: 10, y: 20 }])).await.unwrap();
    client.release_inputs_for_owner(Some("a")).await.unwrap();
    client.release_all_inputs().await.unwrap();
    client.send_pointer_event(0x01, 5, 6).await.unwrap();
    client.close().await;
    join_server(server).await;

    // Part B: server does NOT advertise -258 -> standard 8-byte KeyEvent fallback.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 64, 64, "QEMU").await;
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::Key { down, keysym } => assert_eq!((down, keysym), (true, 0x61)),
            other => panic!("expected standard KeyEvent, got {other:?}"),
        }
        let expected = [
            (true, 0xffe3u32),
            (true, 0xffe9),
            (true, 0xffff),
            (false, 0xffff),
            (false, 0xffe9),
            (false, 0xffe3),
        ];
        for (down, keysym) in expected {
            match read_client_msg(&mut stream, false).await.unwrap() {
                ClientMsg::Key { down: d, keysym: k } => assert_eq!((d, k), (down, keysym)),
                other => panic!("expected standard KeyEvent, got {other:?}"),
            }
        }
        // Invalid batch must fail validation before any wire write.
        expect_no_client_msg(&mut stream, false, Duration::from_millis(120)).await;
        let extra = drain_until_eof(&mut stream, false).await;
        assert!(extra.is_empty(), "invalid batch leaked messages: {extra:?}");
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, default_client_options()).await.unwrap();
    assert!(!client.supports().await.qemu_extended_key_event);
    client.send_key_event(true, 0x61, 0x1e).await.unwrap();
    client
        .execute_actions(&batch_delete)
        .await
        .unwrap();
    let invalid_batch = RfbActionBatch::new(vec![
        RfbAction::Move { x: 1, y: 1 },
        RfbAction::Click {
            x: 2,
            y: 2,
            button: 7,
            count: 1,
        },
    ]);
    match client.execute_actions(&invalid_batch).await.unwrap_err() {
        RemoteDriverError::InvalidArguments(_) => {}
        other => panic!("expected InvalidArguments, got {other:?}"),
    }
    client.close().await;
    join_server(server).await;
}

#[tokio::test]
async fn rfb_delivery_semantics_not_dispatched_and_unknown_delivery_no_replay() {
    // Part A: peer closes right after setup -> batch is NotDispatched.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        drop(stream);
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, default_client_options()).await.unwrap();
    wait_until("client notices EOF", Duration::from_secs(3), || async {
        !client.is_connected()
    })
    .await;
    let batch = RfbActionBatch::new(vec![RfbAction::Click {
        x: 10,
        y: 10,
        button: 1,
        count: 1,
    }]);
    match client.execute_actions(&batch).await.unwrap_err() {
        RemoteDriverError::NotDispatched { reason } => {
            assert!(reason.contains("closed"), "reason: {reason}");
        }
        other => panic!("expected NotDispatched, got {other:?}"),
    }
    join_server(server).await;
    let manager = RfbSessionManager::new();
    let route = CanonicalRouteIdentity::DirectVnc {
        host: "127.0.0.1".to_owned(),
        port,
    };
    match manager.execute_actions(&route, &batch).await.unwrap_err() {
        RemoteDriverError::NotDispatched { .. } => {}
        other => panic!("expected NotDispatched, got {other:?}"),
    }

    // Part B: connection drops after first wire writes -> UnknownDelivery, no replay.
    let (listener, port) = bind_loopback().await;
    let seen = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let seen_server = Arc::clone(&seen);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 64, 64, "QEMU").await;
        // Move(5,5) pointer event.
        let msg = read_client_msg(&mut stream, false).await.unwrap();
        seen_server.lock().unwrap().push(msg);
        // Click move-to(10,20) with no button.
        let msg = read_client_msg(&mut stream, false).await.unwrap();
        seen_server.lock().unwrap().push(msg);
        // Click left button down at (10,20) -> drop while client sleeps click_down_ms.
        let msg = read_client_msg(&mut stream, false).await.unwrap();
        seen_server.lock().unwrap().push(msg);
        drop(stream);
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut opts = default_client_options();
    let mut timing = RfbTiming::instant();
    timing.click_down_ms = 120;
    opts.timing = timing;
    let client = RfbClient::connect(stream, opts).await.unwrap();
    let empty = RfbActionBatch::new(Vec::new());
    let res = client.execute_actions(&empty).await.unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    assert_eq!(res.completed_steps, 0);
    assert!(!res.bytes_sent);
    assert!(res.step_results.is_empty());

    let batch = RfbActionBatch::new(vec![
        RfbAction::Move { x: 5, y: 5 },
        RfbAction::Click {
            x: 10,
            y: 20,
            button: 1,
            count: 1,
        },
    ]);
    let err = client.execute_actions(&batch).await.unwrap_err();
    match &err {
        RemoteDriverError::UnknownDelivery {
            completed_steps,
            replay_suppressed,
            reason,
        } => {
            assert_eq!(*completed_steps, 1, "Move completed before Click failed");
            assert!(*replay_suppressed);
            assert!(reason.contains("NOT replayed"), "reason: {reason}");
        }
        other => panic!("expected UnknownDelivery, got {other:?}"),
    }
    assert!(err.is_unknown_delivery());
    join_server(server).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let events = seen.lock().unwrap().clone();
    assert_eq!(events.len(), 3, "events: {events:?}");
    assert_eq!(
        events[0],
        ClientMsg::Pointer {
            mask: 0,
            x: 5,
            y: 5,
            extended_wire: false
        }
    );
    assert_eq!(
        events[1],
        ClientMsg::Pointer {
            mask: 0,
            x: 10,
            y: 20,
            extended_wire: false
        }
    );
    assert_eq!(
        events[2],
        ClientMsg::Pointer {
            mask: 1,
            x: 10,
            y: 20,
            extended_wire: false
        }
    );
    let left_down_count = events
        .iter()
        .filter(|m| matches!(m, ClientMsg::Pointer { mask, .. } if mask & 1 != 0))
        .count();
    assert_eq!(left_down_count, 1, "no replay after UnknownDelivery");
    client.close().await;
}

#[tokio::test]
async fn rfb_route_identity_password_store_isolation_and_session_manager() {
    let route_a = CanonicalRouteIdentity::SshTunnelVnc {
        ssh_host: "bastion-a".to_owned(),
        vnc_host: "localhost".to_owned(),
        vnc_port: 5900,
    };
    let route_b = CanonicalRouteIdentity::SshTunnelVnc {
        ssh_host: "bastion-b".to_owned(),
        vnc_host: "localhost".to_owned(),
        vnc_port: 5900,
    };
    let direct = CanonicalRouteIdentity::DirectVnc {
        host: "localhost".to_owned(),
        port: 5900,
    };
    let pve = CanonicalRouteIdentity::PveVncProxy {
        ssh_host: "bastion-a".to_owned(),
        vmid: 5900,
    };
    assert_ne!(route_a, route_b);
    assert_ne!(route_a.target_id(), route_b.target_id());
    assert_eq!(route_a.target_id(), "vnc:localhost:5900@ssh:bastion-a");
    assert_eq!(route_b.target_id(), "vnc:localhost:5900@ssh:bastion-b");
    assert_eq!(direct.target_id(), "vnc:localhost:5900");
    assert_eq!(pve.target_id(), "pve:bastion-a:5900");
    let mut unique = std::collections::HashSet::new();
    assert!(unique.insert(route_a.clone()));
    assert!(unique.insert(route_b.clone()));
    assert!(unique.insert(direct.clone()));
    assert!(unique.insert(pve.clone()));

    // RoutePasswordStore generation/route scoping.
    let mut store = RoutePasswordStore::new();
    assert!(store.is_empty());
    store.store(route_a.clone(), 1, SecretString::new("pw-a"));
    store.store(route_b.clone(), 2, SecretString::new("pw-b"));
    assert_eq!(store.len(), 2);
    assert_eq!(store.get_secret(&route_a, 1), Some("pw-a"));
    assert_eq!(store.get_secret(&route_b, 2), Some("pw-b"));
    assert!(store.get(&route_a, 2).is_none());
    assert!(store.contains(&route_b, 2));
    let debug = format!("{store:?}");
    assert!(!debug.contains("pw-a") && !debug.contains("pw-b"), "debug: {debug}");
    assert!(store.clear_generation(&route_a, 1));
    assert!(!store.clear_generation(&route_a, 1));
    assert_eq!(store.len(), 1);
    assert_eq!(store.clear_route(&route_a), 0);
    assert_eq!(store.clear_route(&route_b), 1);
    assert!(store.is_empty());
    store.store(route_a.clone(), 3, SecretString::new("pw-a2"));
    store.clear_all();
    assert!(store.is_empty());

    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);
    let gen_a = manager.allocate_generation();
    let gen_b = manager.allocate_generation();
    assert_eq!((gen_a, gen_b), (1, 2));
    manager.store_vnc_password(&route_a, gen_a, SecretString::new("pw-a"));
    manager.store_vnc_password(&route_b, gen_b, SecretString::new("pw-b"));
    manager.disconnect(&route_a).await.unwrap();
    assert!(!manager.has_password(&route_a, gen_a));
    assert!(manager.has_password(&route_b, gen_b));
    manager.disconnect(&route_b).await.unwrap();
    assert!(!manager.has_password(&route_b, gen_b));

    // Manager connect_direct with VNC auth: password lives in store only during session.
    let challenge: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    let expected_resp = hex_bytes("817402416b165d7ade9c46b5faa42370");
    let (listener, port) = bind_loopback().await;
    let observed = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let observed_server = Arc::clone(&observed);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        server_exchange_versions(&mut stream).await;
        stream.write_all(&[1u8, 2u8]).await.unwrap();
        let mut choice = [0u8; 1];
        stream.read_exact(&mut choice).await.unwrap();
        assert_eq!(choice[0], 2);
        stream.write_all(&challenge).await.unwrap();
        let mut resp = [0u8; 16];
        stream.read_exact(&mut resp).await.unwrap();
        assert_eq!(resp.to_vec(), expected_resp);
        stream.write_all(&0u32.to_be_bytes()).await.unwrap();
        server_expect_client_init_send_server_init(&mut stream, 2, 2, "QEMU").await;
        let setup = server_read_client_setup(&mut stream).await;
        assert_eq!(setup.pf, PF_RGBA8888);
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::Fbur { incremental, .. } => assert!(!incremental),
            other => panic!("expected FBUR, got {other:?}"),
        }
        let pixels: Vec<[u8; 3]> = vec![[1, 2, 3], [4, 5, 6], [7, 8, 9], [10, 11, 12]];
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 2, 2, &pixels)]))
            .await
            .unwrap();
        loop {
            match read_client_msg(&mut stream, false).await {
                Ok(msg) => observed_server.lock().unwrap().push(msg),
                Err(err)
                    if err.kind() == std::io::ErrorKind::UnexpectedEof
                        || err.kind() == std::io::ErrorKind::ConnectionReset =>
                {
                    break;
                }
                Err(err) => panic!("mock server read failed: {err}"),
            }
        }
    });
    let route = CanonicalRouteIdentity::DirectVnc {
        host: "127.0.0.1".to_owned(),
        port,
    };
    let info = manager
        .connect_direct("127.0.0.1", port, Some(SecretString::new("secret12")))
        .await
        .unwrap();
    assert_eq!(info.route, route);
    assert_eq!(info.target_id, format!("vnc:127.0.0.1:{port}"));
    assert_eq!(info.generation, 3);
    assert_eq!((info.width, info.height), (2, 2));
    assert_eq!(info.desktop_name, "QEMU");
    assert_eq!(info.frame_seq, 1);
    assert_eq!(info.geometry_rev, 1);
    assert!(manager.is_connected(&route));
    assert_eq!(manager.session_generation(&route), Some(3));
    assert!(manager.has_password(&route, 3));
    assert_eq!(
        manager.password_store().get_secret(&route, 3),
        Some("secret12")
    );
    let fb = manager.framebuffer(&route).await.unwrap();
    assert_eq!(
        fb.rgba,
        expand_rgb(&[[1, 2, 3], [4, 5, 6], [7, 8, 9], [10, 11, 12]])
    );
    let info2 = manager.session_info(&route).await.unwrap();
    assert_eq!(info2.route, route);
    assert_eq!(info2.width, 2);
    let batch = RfbActionBatch::new(vec![RfbAction::Move { x: 1, y: 1 }]);
    let res = manager.execute_actions(&route, &batch).await.unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    assert_eq!(res.completed_steps, 1);
    wait_until("server observed manager pointer", Duration::from_secs(3), || async {
        observed
            .lock()
            .unwrap()
            .iter()
            .any(|m| matches!(m, ClientMsg::Pointer { x: 1, y: 1, .. }))
    })
    .await;
    manager.disconnect(&route).await.unwrap();
    assert!(!manager.has_password(&route, 3));
    assert_eq!(manager.password_store().len(), 0);
    assert!(!manager.is_connected(&route));
    assert!(manager.session_generation(&route).is_none());
    assert!(manager.framebuffer(&route).await.is_none());
    match manager.execute_actions(&route, &batch).await.unwrap_err() {
        RemoteDriverError::NotDispatched { .. } => {}
        other => panic!("expected NotDispatched after disconnect, got {other:?}"),
    }
    // Disconnect is idempotent and never touches other routes' stored passwords.
    manager.store_vnc_password(&route_b, 99, SecretString::new("keep-me"));
    manager.disconnect(&route).await.unwrap();
    assert!(manager.has_password(&route_b, 99));
    join_server(server).await;
    manager.disconnect(&route_b).await.unwrap();
    assert!(!manager.has_password(&route_b, 99));

    // Manager auth failure scrubs the password and leaves no session.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        server_exchange_versions(&mut stream).await;
        stream.write_all(&[1u8, 2u8]).await.unwrap();
        let mut choice = [0u8; 1];
        stream.read_exact(&mut choice).await.unwrap();
        assert_eq!(choice[0], 2);
        stream.write_all(&challenge).await.unwrap();
        let mut resp = [0u8; 16];
        stream.read_exact(&mut resp).await.unwrap();
        stream.write_all(&1u32.to_be_bytes()).await.unwrap();
        let reason = "bad password badpass123 diagnostic=vnc_challenge_rejected";
        stream
            .write_all(&(reason.len() as u32).to_be_bytes())
            .await
            .unwrap();
        stream.write_all(reason.as_bytes()).await.unwrap();
    });
    let route_fail = CanonicalRouteIdentity::DirectVnc {
        host: "127.0.0.1".to_owned(),
        port,
    };
    let err = manager
        .connect_direct("127.0.0.1", port, Some(SecretString::new("badpass123")))
        .await
        .unwrap_err();
    let rendered = err.to_string();
    assert!(rendered.contains("[REDACTED]"), "rendered: {rendered}");
    assert!(!rendered.contains("badpass123"), "leaked password: {rendered}");
    assert!(
        rendered.contains("diagnostic=vnc_challenge_rejected"),
        "non-secret diagnostic lost: {rendered}"
    );
    assert!(matches!(err, RemoteDriverError::AuthFailed { .. }));
    assert!(!manager.has_password(&route_fail, 4));
    assert!(manager.password_store().is_empty());
    assert!(manager.session_generation(&route_fail).is_none());
    assert!(!manager.is_connected(&route_fail));
    join_server(server).await;
}

#[tokio::test]
async fn rfb_secret_redaction_and_transport_helpers() {
    let secret = SecretString::new("hunter2-secret");
    assert_eq!(format!("{secret:?}"), "SecretString([REDACTED])");
    assert_eq!(format!("{secret}"), "[REDACTED]");
    assert!(!format!("{secret:?}").contains("hunter2"));
    assert!(!format!("{secret}").contains("hunter2"));
    assert_eq!(secret.expose(), "hunter2-secret");
    assert!(!secret.is_empty());
    assert!(SecretString::new("").is_empty());

    let mut opts = RfbClientOptions::default();
    opts.password = Some(SecretString::new("hunter2-secret"));
    let dbg = format!("{opts:?}");
    assert!(!dbg.contains("hunter2-secret"), "options debug leaked: {dbg}");
    assert!(dbg.contains("[REDACTED]"));

    assert_eq!(
        redact_secret(
            "pw=hunter2-secret ticket=KIKI_PVE_TICKET:deadbeef",
            Some("hunter2-secret")
        ),
        "pw=[REDACTED] ticket=KIKI_PVE_TICKET:deadbeef"
    );
    assert_eq!(redact_secret("no secrets here", None), "no secrets here");
    assert_eq!(
        redact_secret("KIKI_PVE_TICKET:deadbeef", Some("")),
        "KIKI_PVE_TICKET:deadbeef"
    );
    assert_eq!(
        redact_secrets("a=one b=two KIKI_PVE_TICKET:abc123", ["one", "two"]),
        "a=[REDACTED] b=[REDACTED] KIKI_PVE_TICKET:abc123"
    );

    let diag = redact_bridge_diagnostic(
        "bridge failed",
        "line\nKIKI_PVE_TICKET:deadbeef more",
        None,
    );
    assert!(diag.contains("bridge failed"));
    assert!(diag.contains("KIKI_PVE_TICKET:[REDACTED]"));
    assert!(!diag.contains("deadbeef"));
    let diag2 = redact_bridge_diagnostic("bridge failed", "ticket cafebabe leaked", Some("cafebabe"));
    assert!(!diag2.contains("cafebabe"));
    assert!(diag2.contains("[REDACTED]"));

    assert_eq!(
        extract_pve_ticket("noise\nKIKI_PVE_TICKET:deadbeef\n").as_deref(),
        Some("deadbeef")
    );
    assert_eq!(extract_pve_ticket("noise\nKIKI_PVE_TICKET:1234\n").as_deref(), None);
    assert_eq!(
        extract_pve_ticket("KIKI_PVE_TICKET:deadbeef extra\nKIKI_PVE_TICKET:0011aabb\r\n").as_deref(),
        Some("0011aabb")
    );
    assert_eq!(extract_pve_ticket("nothing"), None);

    assert!(is_valid_rfb_banner(b"RFB 003.008\n"));
    assert!(is_valid_rfb_banner(b"RFB 003.003\n"));
    assert!(!is_valid_rfb_banner(b"RFB 003.008"));
    assert!(!is_valid_rfb_banner(b"RFB 003.00x\n"));
    assert!(!is_valid_rfb_banner(b"SSH-2.0-OpenSSH\n"));

    let parsed_pve = parse_pve_target_id("pve:pve-lab:103").unwrap();
    assert_eq!(parsed_pve.id, "pve:pve-lab:103");
    assert_eq!(parsed_pve.ssh_host, "pve-lab");
    assert_eq!(parsed_pve.vmid, 103);
    assert!(parse_pve_target_id("pve:host:0").is_err());
    assert!(parse_pve_target_id("pve:-bad:10").is_err());
    assert!(parse_pve_target_id("vnc:host:5900").is_err());
    assert!(parse_pve_target_id("pve:host:10:extra").is_err());

    let parsed_vnc = parse_vnc_target_id("vnc:[::1]:5901").unwrap();
    assert_eq!(parsed_vnc.id, "vnc:[::1]:5901");
    assert_eq!(parsed_vnc.host, "::1");
    assert_eq!(parsed_vnc.port, 5901);
    let parsed_vnc2 = parse_vnc_target_id("vnc:10.0.0.5").unwrap();
    assert_eq!(parsed_vnc2.port, 5900);
    assert_eq!(parsed_vnc2.id, "vnc:10.0.0.5:5900");
    assert!(parse_vnc_target_id("vnc:::1:5900").is_err());
    assert!(parse_vnc_target_id("vnc:host:0").is_err());
    assert!(parse_vnc_target_id("notvnc:host:5900").is_err());
    // Canonical SSH-tunnel IDs round-trip with the tunnel identity preserved.
    let parsed_tunnel = parse_vnc_target_id("vnc:localhost:5900@ssh:host-a").unwrap();
    assert_eq!(parsed_tunnel.id, "vnc:localhost:5900@ssh:host-a");
    assert_eq!(parsed_tunnel.host, "localhost");
    assert_eq!(parsed_tunnel.port, 5900);
    assert_eq!(parsed_tunnel.ssh_host.as_deref(), Some("host-a"));
    assert_eq!(
        CanonicalRouteIdentity::parse_target_id(&parsed_tunnel.id)
            .unwrap()
            .target_id(),
        parsed_tunnel.id
    );
    let parsed_tunnel6 = parse_vnc_target_id("vnc:[::1]:5901@ssh:host-b").unwrap();
    assert_eq!(parsed_tunnel6.host, "::1");
    assert_eq!(parsed_tunnel6.port, 5901);
    assert_eq!(parsed_tunnel6.ssh_host.as_deref(), Some("host-b"));
    assert!(parse_vnc_target_id("vnc:localhost:5900@ssh:-oProxyCommand=calc").is_err());
    assert!(parse_vnc_target_id("vnc:localhost:5900@ssh:").is_err());

    assert_eq!(assert_valid_ssh_host("  pve-1.local ").unwrap(), "pve-1.local");
    assert!(assert_valid_ssh_host("-oProxyCommand=calc").is_err());
    assert!(assert_valid_ssh_host("bad host").is_err());
    assert!(assert_valid_ssh_host("host;rm").is_err());
    assert_eq!(assert_valid_pve_vmid(1).unwrap(), 1);
    assert_eq!(assert_valid_pve_vmid(999_999_999).unwrap(), 999_999_999);
    assert!(assert_valid_pve_vmid(0).is_err());
    assert!(assert_valid_pve_vmid(1_000_000_000).is_err());
    assert_eq!(assert_valid_vnc_host("[::1]").unwrap(), "::1");
    assert_eq!(assert_valid_vnc_host("127.0.0.1").unwrap(), "127.0.0.1");
    assert!(assert_valid_vnc_host("host name").is_err());
    assert!(assert_valid_vnc_host("").is_err());
    assert_eq!(assert_valid_vnc_port(5900).unwrap(), 5900);
    assert!(assert_valid_vnc_port(0).is_err());

    let args = build_pve_vncproxy_ssh_args("pve-host", 103, 99).unwrap();
    assert_eq!(args[0], "-T");
    assert_eq!(args[1], "-e");
    assert_eq!(args[2], "none");
    assert!(args.contains(&"BatchMode=yes".to_owned()));
    // Caller budget is honored verbatim (no 2..30 s hard clamp).
    assert!(args.contains(&"ConnectTimeout=99".to_owned()));
    assert!(!args.iter().any(|a| a == "ConnectTimeout=30"));
    assert!(args.contains(&"ServerAliveInterval=15".to_owned()));
    assert!(args.contains(&"ServerAliveCountMax=2".to_owned()));
    let sep = args.iter().position(|a| a == "--").unwrap();
    assert_eq!(args[sep + 1], "pve-host");
    let remote_cmd = &args[sep + 2];
    assert!(remote_cmd.starts_with(
        "python3 -u -c 'import base64,sys;exec(base64.b64decode(sys.argv[1]))' "
    ));
    assert!(
        !remote_cmd.contains('"'),
        "remote command must not contain double quotes: {remote_cmd}"
    );
    let b64 = remote_cmd.split_whitespace().last().unwrap();
    let py = String::from_utf8(STANDARD.decode(b64).unwrap()).unwrap();
    assert!(py.contains("import os,secrets,sys"));
    assert!(py.contains("sys.stderr.write(\"KIKI_PVE_TICKET:\"+t+\"\\n\")"));
    assert!(py.contains("os.environ[\"LC_PVE_TICKET\"]=t"));
    assert!(py.contains("os.execvp(\"qm\",[\"qm\",\"vncproxy\",\"103\"])"));
    let args_zero = build_pve_vncproxy_ssh_args("pve-host", 103, 0).unwrap();
    assert!(
        !args_zero.iter().any(|a| a.starts_with("ConnectTimeout=")),
        "0 must omit ConnectTimeout and use the OpenSSH default: {args_zero:?}"
    );
    let args_short = build_pve_vncproxy_ssh_args("pve-host", 103, 1).unwrap();
    assert!(args_short.contains(&"ConnectTimeout=1".to_owned()));

    let tunnel = build_vnc_ssh_tunnel_args("bastion-a", "localhost", 5900, 8).unwrap();
    assert!(tunnel.contains(&"ConnectTimeout=8".to_owned()));
    let tunnel_zero = build_vnc_ssh_tunnel_args("bastion-a", "localhost", 5900, 0).unwrap();
    assert!(!tunnel_zero.iter().any(|a| a.starts_with("ConnectTimeout=")));
    let w_idx = tunnel.iter().position(|a| a == "-W").unwrap();
    assert_eq!(tunnel[w_idx + 1], "localhost:5900");
    let sep = tunnel.iter().position(|a| a == "--").unwrap();
    assert_eq!(tunnel[sep + 1], "bastion-a");
    let tunnel_v6 = build_vnc_ssh_tunnel_args("bastion-a", "::1", 5901, 8).unwrap();
    let w_idx = tunnel_v6.iter().position(|a| a == "-W").unwrap();
    assert_eq!(tunnel_v6[w_idx + 1], "[::1]:5901");
    assert!(build_vnc_ssh_tunnel_args("-bad", "localhost", 5900, 8).is_err());

    let bridge_args = build_ssh_bridge_args("pve-host", 8).unwrap();
    assert_eq!(bridge_args[0], "-T");
    assert!(bridge_args.contains(&"BatchMode=yes".to_owned()));
    assert!(bridge_args.contains(&"ConnectTimeout=8".to_owned()));
    let sep = bridge_args.iter().position(|a| a == "--").unwrap();
    assert_eq!(bridge_args[sep + 1], "pve-host");
    assert_eq!(
        bridge_args[sep + 2],
        "python3 -u -c 'import sys,base64;exec(base64.b64decode(sys.stdin.readline()))'"
    );
    let bridge_zero = build_ssh_bridge_args("pve-host", 0).unwrap();
    assert!(!bridge_zero.iter().any(|a| a.starts_with("ConnectTimeout=")));
    assert!(build_ssh_bridge_args("bad host", 8).is_err());
}

type BridgeResponder =
    Box<dyn Fn(&str, &Value) -> Result<Value, RemoteDriverError> + Send + Sync>;

struct MockBridgeTransport {
    requests: Mutex<Vec<(String, Value, Duration)>>,
    responder: BridgeResponder,
}

impl MockBridgeTransport {
    fn new<F>(responder: F) -> Arc<Self>
    where
        F: Fn(&str, &Value) -> Result<Value, RemoteDriverError> + Send + Sync + 'static,
    {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            responder: Box::new(responder),
        })
    }

    fn calls(&self) -> Vec<(String, Value, Duration)> {
        self.requests.lock().unwrap().clone()
    }
}

impl SshBridgeTransport for MockBridgeTransport {
    fn call(
        &self,
        ssh_host: &str,
        request: Value,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RemoteDriverError>> + Send>> {
        self.requests
            .lock()
            .unwrap()
            .push((ssh_host.to_owned(), request.clone(), timeout));
        let outcome = (self.responder)(ssh_host, &request);
        Box::pin(async move { outcome })
    }
}

fn sample_ppm_2x2() -> Vec<u8> {
    let mut ppm = Vec::new();
    ppm.extend_from_slice(b"P6\n# sample\n2 2\n255\n");
    let rgb: [[u8; 3]; 4] = [[10, 20, 30], [40, 50, 60], [70, 80, 90], [100, 110, 120]];
    for px in rgb {
        ppm.extend_from_slice(&px);
    }
    ppm
}

#[tokio::test]
async fn pve_qmp_ppm_status_screendump_qmp_qga_and_unicode_gate() {
    // Embedded bridge script carries the hardened guest-confirmation flow and is sent base64 on stdin line 1.
    assert_eq!(REMOTE_PYTHON_BRIDGE.len(), 18447);
    assert!(REMOTE_PYTHON_BRIDGE.starts_with(
        "import base64, gzip, hashlib, json, os, re, socket, subprocess, sys, time"
    ));
    assert!(REMOTE_PYTHON_BRIDGE.contains("def handle_screendump(req):"));
    assert!(REMOTE_PYTHON_BRIDGE.contains("def handle_qga_clipboard_set(req):"));
    assert!(REMOTE_PYTHON_BRIDGE.contains("def parse_guest_exec_output(proc):"));
    assert!(REMOTE_PYTHON_BRIDGE.contains("def require_guest_marker(data, marker):"));
    assert!(REMOTE_PYTHON_BRIDGE.contains("def decode_qga_get_output(data):"));
    assert!(REMOTE_PYTHON_BRIDGE.contains("guest execution not confirmed"));
    assert!(REMOTE_PYTHON_BRIDGE.contains("KIKI_CLIP_OK"));
    assert!(REMOTE_PYTHON_BRIDGE.contains("KIKI_GET:"));
    assert!(REMOTE_PYTHON_BRIDGE.contains("if \"exited\" in data and not data[\"exited\"]:"));
    assert!(!REMOTE_PYTHON_BRIDGE.contains("catch(e){}"));
    assert!(!REMOTE_PYTHON_BRIDGE.contains("return {\"ok\": True, \"mode\": \"qga_powershell\"}"));
    assert!(REMOTE_PYTHON_BRIDGE.ends_with("sys.stdout.flush()"));
    assert_eq!(
        STANDARD.decode(remote_bridge_b64()).unwrap(),
        REMOTE_PYTHON_BRIDGE.as_bytes()
    );

    // PPM P6 parsing: comments, 8-bit scaling, 16-bit big-endian samples, errors.
    let ppm = sample_ppm_2x2();
    let img = parse_ppm_p6(&ppm).unwrap();
    assert_eq!((img.width, img.height), (2, 2));
    assert_eq!(
        img.rgba,
        expand_rgb(&[[10, 20, 30], [40, 50, 60], [70, 80, 90], [100, 110, 120]])
    );

    let mut ppm15 = Vec::new();
    ppm15.extend_from_slice(b"P6 1 1 #comment\n15\n");
    ppm15.extend_from_slice(&[15, 7, 0]);
    let img15 = parse_ppm_p6(&ppm15).unwrap();
    assert_eq!(img15.rgba, vec![255, 119, 0, 255]);

    let mut ppm16 = Vec::new();
    ppm16.extend_from_slice(b"P6\n1 1\n65535\n");
    ppm16.extend_from_slice(&0xFFFFu16.to_be_bytes());
    ppm16.extend_from_slice(&0x8000u16.to_be_bytes());
    ppm16.extend_from_slice(&0x0000u16.to_be_bytes());
    let img16 = parse_ppm_p6(&ppm16).unwrap();
    assert_eq!(img16.rgba, vec![255, 128, 0, 255]);

    assert!(parse_ppm_p6(b"P61").is_err());
    match parse_ppm_p6(b"P3 1 1 255\n\x01\x02\x03").unwrap_err() {
        RemoteDriverError::Protocol(msg) => assert!(msg.contains("Unsupported PPM header")),
        other => panic!("expected Protocol error, got {other:?}"),
    }
    assert!(parse_ppm_p6(b"P6 0 1 255\n").is_err());
    assert!(parse_ppm_p6(b"P6 1 1 0\n\x00").is_err());
    assert!(parse_ppm_p6(b"P6 1 1 70000\n").is_err());
    assert!(parse_ppm_p6(b"P6 10 10 255").is_err());
    assert!(parse_ppm_p6(b"P6 1 1 255#c\n\x00\x00\x00").is_err());
    match parse_ppm_p6(b"P6 1 1 255\nab").unwrap_err() {
        RemoteDriverError::Protocol(msg) => assert!(msg.contains("Truncated")),
        other => panic!("expected Protocol error, got {other:?}"),
    }
    assert!(parse_ppm_p6(b"P6 1000000000 1000000000 255\n").is_err());

    // Direct state mapping edge cases.
    assert_eq!(
        PveStatus {
            running: true,
            width: Some(0),
            height: Some(100),
            ..PveStatus::default()
        }
        .into_state(),
        PveVmState::RunningNoFrame
    );
    assert_eq!(
        PveStatus {
            running: false,
            vm_status: "STOPPED".to_owned(),
            ..PveStatus::default()
        }
        .into_state(),
        PveVmState::Stopped
    );
    assert_eq!(PveStatus::default().into_state(), PveVmState::Registered);
    assert_eq!(
        PveStatus {
            running: true,
            width: Some(10),
            height: Some(20),
            vm_name: Some("vm".to_owned()),
            ..PveStatus::default()
        }
        .into_state(),
        PveVmState::Ready {
            width: 10,
            height: 20,
            vm_name: Some("vm".to_owned()),
            vdagent_configured: false,
            vdagent_connected: false,
        }
    );

    // Unicode route gate: RFB ExtendedClipboard alone is insufficient without a connected vdagent.
    assert_eq!(
        check_pve_unicode_support("pve:pve-host:103", true, true, true, false).unwrap(),
        UnicodeRoute::RfbExtendedClipboard
    );
    match check_pve_unicode_support("pve:pve-host:103", true, true, false, false).unwrap_err() {
        RemoteDriverError::UnicodeInputUnsupported {
            target_id,
            reason,
            capabilities,
        } => {
            assert_eq!(target_id, "pve:pve-host:103");
            assert!(!reason.is_empty());
            assert_eq!(
                capabilities,
                UnicodeCapabilityDetail {
                    rfb_extended_clipboard_negotiated: true,
                    vdagent_configured: true,
                    vdagent_connected: false,
                    unicode_clipboard: false,
                    guest_agent: false,
                    clipboard: false,
                }
            );
        }
        other => panic!("expected UnicodeInputUnsupported, got {other:?}"),
    }
    assert_eq!(
        check_pve_unicode_support("pve:pve-host:103", true, false, false, true).unwrap(),
        UnicodeRoute::QgaGuestAgent
    );
    assert_eq!(
        check_pve_unicode_support("pve:pve-host:103", false, false, false, true).unwrap(),
        UnicodeRoute::QgaGuestAgent
    );
    assert_eq!(
        check_pve_unicode_support("pve:pve-host:103", true, true, true, true).unwrap(),
        UnicodeRoute::RfbExtendedClipboard
    );
    match check_pve_unicode_support("pve:pve-host:103", false, true, true, false).unwrap_err() {
        RemoteDriverError::UnicodeInputUnsupported { capabilities, .. } => {
            assert!(!capabilities.rfb_extended_clipboard_negotiated);
            assert!(capabilities.vdagent_configured);
            assert!(capabilities.vdagent_connected);
            assert!(!capabilities.unicode_clipboard);
            assert!(!capabilities.clipboard);
        }
        other => panic!("expected UnicodeInputUnsupported, got {other:?}"),
    }

    // Mock bridge transport covering status, screendump, qmp_batch, qga_probe, clipboard ops.
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_closure = Arc::clone(&mode);
    let transport: Arc<MockBridgeTransport> = MockBridgeTransport::new(move |_host, req| {
        let op = req["op"].as_str().unwrap_or("");
        let vmid = req["vmid"].as_u64().unwrap_or(0);
        match op {
            "status" => {
                assert_eq!(vmid, 103);
                assert!(req.get("probeResolution").and_then(Value::as_bool).is_some());
                match mode_closure.load(Ordering::SeqCst) {
                    0 => Ok(json!({
                        "vmid": 103, "vmStatus": "stopped", "running": false,
                        "vmName": "winxp", "width": null, "height": null,
                        "vdagentConfigured": false, "vdagentConnected": false
                    })),
                    1 => Ok(json!({
                        "vmid": 103, "vmStatus": "running", "running": true,
                        "vmName": "winxp", "width": null, "height": null,
                        "vdagentConfigured": true, "vdagentConnected": false
                    })),
                    2 => Ok(json!({
                        "vmid": 103, "vmStatus": "running", "running": true,
                        "vmName": "winxp", "width": 1024, "height": 768,
                        "vdagentConfigured": true, "vdagentConnected": true
                    })),
                    3 => Ok(json!({
                        "vmid": 103, "vmStatus": "paused", "running": false,
                        "vmName": null, "width": null, "height": null,
                        "vdagentConfigured": false, "vdagentConnected": false
                    })),
                    _ => Err(RemoteDriverError::Transport(
                        "ssh failed with KIKI_PVE_TICKET:deadbeef".to_owned(),
                    )),
                }
            }
            "screendump" => {
                assert_eq!(vmid, 103);
                match req.get("lastHash").and_then(Value::as_str) {
                    Some("abc123") => Ok(json!({
                        "unchanged": true, "hash": "abc123",
                        "rawBytes": 48, "compressedBytes": 0
                    })),
                    Some("bad-gzip") => Ok(json!({
                        "unchanged": false, "hash": "bad",
                        "encoding": "ppm-gzip-base64",
                        "data": STANDARD.encode(b"not gzip"),
                        "rawBytes": 0, "compressedBytes": 8
                    })),
                    Some("bad-b64") => Ok(json!({
                        "unchanged": false, "hash": "bad",
                        "encoding": "ppm-base64", "data": "!!!notbase64"
                    })),
                    Some("raw-ppm") => {
                        let raw = sample_ppm_2x2();
                        Ok(json!({
                            "unchanged": false, "hash": "rawhash",
                            "encoding": "ppm-base64",
                            "data": STANDARD.encode(&raw),
                            "rawBytes": raw.len(), "compressedBytes": raw.len()
                        }))
                    }
                    _ => {
                        let raw = sample_ppm_2x2();
                        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
                        gz.write_all(&raw).unwrap();
                        let gz = gz.finish().unwrap();
                        Ok(json!({
                            "unchanged": false, "hash": "abc123",
                            "encoding": "ppm-gzip-base64",
                            "data": STANDARD.encode(&gz),
                            "rawBytes": raw.len(), "compressedBytes": gz.len()
                        }))
                    }
                }
            }
            "qmp_batch" => {
                assert_eq!(vmid, 103);
                let steps = req["steps"].as_array().expect("steps array");
                assert_eq!(steps.len(), 3);
                assert_eq!(steps[0]["op"], json!("qmp"));
                assert_eq!(steps[0]["execute"], json!("input-send-event"));
                assert!(steps[0]["arguments"].is_object());
                assert_eq!(steps[1]["op"], json!("sleep"));
                assert_eq!(steps[1]["ms"], json!(10));
                assert_eq!(steps[2]["op"], json!("qmp"));
                assert_eq!(steps[2]["execute"], json!("query-status"));
                assert!(steps[2].get("arguments").is_none());
                Ok(json!({"executed": 2}))
            }
            "qga_probe" => {
                if vmid == 104 {
                    Ok(json!({
                        "available": false, "socketExists": false,
                        "osType": "", "osVersion": "", "isLegacyNt5": false
                    }))
                } else {
                    Ok(json!({
                        "available": true, "socketExists": true,
                        "osType": "windows", "osVersion": "5.1.2600", "isLegacyNt5": true
                    }))
                }
            }
            "qga_clipboard_set" => match vmid {
                103 => {
                    let text_b64 = req["textB64"].as_str().unwrap();
                    assert_eq!(
                        STANDARD.decode(text_b64).unwrap(),
                        "你好clipboard".as_bytes()
                    );
                    assert_eq!(req["osType"], json!("windows"));
                    assert_eq!(req["isLegacyNt5"], json!(true));
                    Ok(json!({"ok": true, "mode": "qga_mshta"}))
                }
                104 => {
                    assert_eq!(req["textB64"], json!(STANDARD.encode(b"abc")));
                    assert_eq!(req["osType"], json!("linux"));
                    assert_eq!(req["isLegacyNt5"], json!(false));
                    Ok(json!({"ok": true, "mode": ""}))
                }
                105 => {
                    let text_b64 = req["textB64"].as_str().unwrap_or("");
                    Err(RemoteDriverError::ExecutionFailed(format!(
                        "guest exec failed for {text_b64} KIKI_PVE_TICKET:deadbeef"
                    )))
                }
                107 => Ok(json!({"ok": false, "mode": "qga_powershell"})),
                _ => Err(RemoteDriverError::ExecutionFailed("unknown vmid".to_owned())),
            },
            "qga_clipboard_get" => match vmid {
                103 => {
                    assert_eq!(req["osType"], json!("windows"));
                    assert_eq!(req["isLegacyNt5"], json!(true));
                    Ok(json!({
                        "textB64": STANDARD.encode("你好\nsecond".as_bytes()),
                        "mode": "qga_powershell"
                    }))
                }
                104 => Ok(json!({"textB64": "", "mode": ""})),
                105 => Ok(json!({"textB64": "!!!bad"})),
                106 => Ok(json!({
                    "textB64": STANDARD.encode([b'f', b'o', b'o', 0xff, 0xfe])
                })),
                108 => Ok(json!({"mode": "qga_posix"})),
                _ => Err(RemoteDriverError::ExecutionFailed("unknown vmid".to_owned())),
            },
            other => Err(RemoteDriverError::ExecutionFailed(format!(
                "unexpected op {other}"
            ))),
        }
    });
    let transport_dyn: Arc<dyn SshBridgeTransport> = transport.clone();
    let bridge = PveQmpBridge::with_timeouts(
        transport_dyn,
        Duration::from_secs(7),
        Duration::from_secs(3),
    );

    mode.store(0, Ordering::SeqCst);
    let status = bridge.probe_status("pve-host", 103, true).await.unwrap();
    assert_eq!(status.vmid, 103);
    assert_eq!(status.vm_status, "stopped");
    assert!(!status.running);
    assert_eq!(status.vm_name.as_deref(), Some("winxp"));
    assert_eq!(status.into_state(), PveVmState::Stopped);

    mode.store(1, Ordering::SeqCst);
    assert_eq!(
        bridge.vm_state("pve-host", 103, true).await,
        PveVmState::RunningNoFrame
    );

    mode.store(2, Ordering::SeqCst);
    assert_eq!(
        bridge.vm_state("pve-host", 103, true).await,
        PveVmState::Ready {
            width: 1024,
            height: 768,
            vm_name: Some("winxp".to_owned()),
            vdagent_configured: true,
            vdagent_connected: true,
        }
    );

    mode.store(3, Ordering::SeqCst);
    assert_eq!(
        bridge.vm_state("pve-host", 103, false).await,
        PveVmState::Registered
    );

    mode.store(4, Ordering::SeqCst);
    match bridge.vm_state("pve-host", 103, false).await {
        PveVmState::Unreachable { reason } => {
            assert!(reason.contains("[REDACTED]"), "reason: {reason}");
            assert!(!reason.contains("deadbeef"), "reason: {reason}");
        }
        other => panic!("expected Unreachable, got {other:?}"),
    }

    let calls_before_validation = transport.calls().len();
    assert!(matches!(
        bridge
            .probe_status("-oProxyCommand=calc", 103, false)
            .await
            .unwrap_err(),
        RemoteDriverError::InvalidArguments(_)
    ));
    assert!(matches!(
        bridge.probe_status("pve-host", 0, false).await.unwrap_err(),
        RemoteDriverError::InvalidArguments(_)
    ));
    assert!(matches!(
        bridge
            .screendump("bad host", 103, None)
            .await
            .unwrap_err(),
        RemoteDriverError::InvalidArguments(_)
    ));
    assert!(matches!(
        bridge
            .qmp_batch("pve-host", 1_000_000_000, &[])
            .await
            .unwrap_err(),
        RemoteDriverError::InvalidArguments(_)
    ));
    assert_eq!(transport.calls().len(), calls_before_validation);
    assert_eq!(
        bridge.qmp_batch("pve-host", 103, &[]).await.unwrap().executed,
        0
    );
    assert_eq!(transport.calls().len(), calls_before_validation);

    // Screendump: gzip+base64, unchanged cache hit, raw base64, corrupt payloads.
    let shot = bridge.screendump("pve-host", 103, None).await.unwrap();
    assert!(!shot.unchanged);
    assert_eq!(shot.hash, "abc123");
    assert_eq!(shot.raw_bytes, sample_ppm_2x2().len());
    assert!(shot.compressed_bytes > 0);
    let image = shot.image.unwrap();
    assert_eq!((image.width, image.height), (2, 2));
    assert_eq!(
        image.rgba,
        expand_rgb(&[[10, 20, 30], [40, 50, 60], [70, 80, 90], [100, 110, 120]])
    );

    let unchanged = bridge
        .screendump("pve-host", 103, Some("abc123"))
        .await
        .unwrap();
    assert!(unchanged.unchanged);
    assert_eq!(unchanged.hash, "abc123");
    assert!(unchanged.image.is_none());
    assert_eq!(unchanged.raw_bytes, 48);
    assert_eq!(unchanged.compressed_bytes, 0);

    let raw_shot = bridge
        .screendump("pve-host", 103, Some("raw-ppm"))
        .await
        .unwrap();
    assert!(!raw_shot.unchanged);
    assert_eq!(raw_shot.hash, "rawhash");
    assert_eq!(
        raw_shot.image.unwrap().rgba,
        expand_rgb(&[[10, 20, 30], [40, 50, 60], [70, 80, 90], [100, 110, 120]])
    );
    match bridge
        .screendump("pve-host", 103, Some("bad-gzip"))
        .await
        .unwrap_err()
    {
        RemoteDriverError::Protocol(msg) => assert!(msg.contains("gzip"), "msg: {msg}"),
        other => panic!("expected Protocol error, got {other:?}"),
    }
    match bridge
        .screendump("pve-host", 103, Some("bad-b64"))
        .await
        .unwrap_err()
    {
        RemoteDriverError::Protocol(msg) => assert!(msg.contains("base64"), "msg: {msg}"),
        other => panic!("expected Protocol error, got {other:?}"),
    }

    // QMP batch serialization + executed count.
    let steps = vec![
        QmpStep::Qmp {
            execute: "input-send-event".to_owned(),
            arguments: Some(json!({
                "events": [{"type": "btn", "data": {"down": true, "button": "left"}}]
            })),
        },
        QmpStep::Sleep { ms: 10 },
        QmpStep::Qmp {
            execute: "query-status".to_owned(),
            arguments: None,
        },
    ];
    let res = bridge.qmp_batch("pve-host", 103, &steps).await.unwrap();
    assert_eq!(res.executed, 2);

    // QGA probe.
    let probe = bridge.qga_probe("pve-host", 103).await.unwrap();
    assert_eq!(
        probe,
        QgaProbeResult {
            available: true,
            socket_exists: true,
            os_type: "windows".to_owned(),
            os_version: "5.1.2600".to_owned(),
            is_legacy_nt5: true,
        }
    );
    let probe_empty = bridge.qga_probe("pve-host", 104).await.unwrap();
    assert_eq!(probe_empty.os_type, "unknown");
    assert!(!probe_empty.available);
    assert_eq!(probe_empty, QgaProbeResult::default());

    // QGA clipboard set/get with 2 MiB limit, default mode normalization, error scrubbing.
    let set_res = bridge
        .qga_clipboard_set("pve-host", 103, "你好clipboard", Some("Windows"), Some(true))
        .await
        .unwrap();
    assert!(set_res.ok);
    assert_eq!(set_res.mode, "qga_mshta");
    let set_default = bridge
        .qga_clipboard_set("pve-host", 104, "abc", None, None)
        .await
        .unwrap();
    assert!(set_default.ok);
    assert_eq!(set_default.mode, "qga_guest_exec");

    let calls_before_too_big = transport.calls().len();
    let too_big = "a".repeat(cua_devices_remote::pve_qmp::MAX_QGA_CLIPBOARD_BYTES + 1);
    assert!(matches!(
        bridge
            .qga_clipboard_set("pve-host", 103, &too_big, None, None)
            .await
            .unwrap_err(),
        RemoteDriverError::InvalidArguments(_)
    ));
    assert_eq!(transport.calls().len(), calls_before_too_big);

    let secret_b64 = STANDARD.encode(b"secretclip");
    let err = bridge
        .qga_clipboard_set("pve-host", 105, "secretclip", None, None)
        .await
        .unwrap_err();
    let rendered = err.to_string();
    assert!(!rendered.contains(&secret_b64), "base64 leaked: {rendered}");
    assert!(rendered.contains("[REDACTED]"), "rendered: {rendered}");
    assert!(!rendered.contains("deadbeef"), "rendered: {rendered}");

    let text = bridge
        .qga_clipboard_get("pve-host", 103, Some("windows"), Some(true))
        .await
        .unwrap();
    assert_eq!(text, "你好\nsecond");
    assert_eq!(
        bridge
            .qga_clipboard_get("pve-host", 104, None, None)
            .await
            .unwrap(),
        ""
    );
    assert!(matches!(
        bridge
            .qga_clipboard_get("pve-host", 105, None, None)
            .await
            .unwrap_err(),
        RemoteDriverError::Protocol(_)
    ));
    let lossy = bridge
        .qga_clipboard_get("pve-host", 106, None, None)
        .await
        .unwrap();
    assert!(lossy.starts_with("foo"));
    assert!(lossy.contains('\u{FFFD}'));

    // A guest-side ok=false or a response without a confirmed textB64 is never treated as success.
    let unconfirmed = bridge
        .qga_clipboard_set("pve-host", 107, "abc", None, None)
        .await
        .unwrap_err();
    match unconfirmed {
        RemoteDriverError::ExecutionFailed(msg) => {
            assert!(msg.contains("not confirmed"), "msg: {msg}");
            assert!(msg.contains("ok=false"), "msg: {msg}");
        }
        other => panic!("expected ExecutionFailed for ok=false, got {other:?}"),
    }
    match bridge
        .qga_clipboard_get("pve-host", 108, None, None)
        .await
        .unwrap_err()
    {
        RemoteDriverError::Protocol(msg) => {
            assert!(msg.contains("missing confirmed textB64"), "msg: {msg}");
        }
        other => panic!("expected Protocol error for missing textB64, got {other:?}"),
    }

    // Every mock RPC carried sequential ids and the configured per-op timeouts.
    let calls = transport.calls();
    assert!(!calls.is_empty());
    for (idx, (host, req, timeout)) in calls.iter().enumerate() {
        assert_eq!(host, "pve-host");
        assert_eq!(req["id"].as_u64(), Some((idx + 1) as u64));
        let op = req["op"].as_str().unwrap();
        if op == "status" {
            assert_eq!(*timeout, Duration::from_secs(3));
        } else {
            assert_eq!(*timeout, Duration::from_secs(7));
        }
    }
    let first_shot = calls
        .iter()
        .find(|(_, req, _)| req["op"] == json!("screendump"))
        .unwrap();
    assert!(first_shot.1.get("lastHash").is_none());
    let last_shot = calls
        .iter()
        .rev()
        .find(|(_, req, _)| req["op"] == json!("screendump"))
        .unwrap();
    assert_eq!(last_shot.1["lastHash"], json!("bad-b64"));

    // RealSshBridgeTransport surface + missing binary classification (no network touched).
    let default_real = RealSshBridgeTransport::default();
    assert_eq!(default_real.ssh_binary(), "ssh");
    assert_eq!(default_real.connect_timeout_sec(), 8);
    let real = RealSshBridgeTransport::with_binary("kiki-nonexistent-ssh-binary-xyz", 8);
    assert_eq!(real.ssh_binary(), "kiki-nonexistent-ssh-binary-xyz");
    let real_err = real
        .call(
            "pve-host",
            json!({"id": 1, "op": "status", "vmid": 103, "probeResolution": false}),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    match real_err {
        RemoteDriverError::NotFound(msg) => {
            assert!(msg.contains("kiki-nonexistent-ssh-binary-xyz"), "msg: {msg}");
        }
        other => panic!("expected NotFound, got {other:?}"),
    }
    let real_bridge = PveQmpBridge::with_real_transport_binary("kiki-nonexistent-ssh-binary-xyz", 8);
    assert!(matches!(
        real_bridge.probe_status("pve-host", 103, false).await.unwrap_err(),
        RemoteDriverError::NotFound(_)
    ));
}

#[test]
fn dirty_rect_frame_roundtrip_and_validation() {
    let raw = DirtyRect::rgba(1, 2, 2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    let large_rgba = vec![0x5Au8; 4096];
    let compressed = DirtyRect::rgba(0, 0, 64, 16, large_rgba.clone());
    let copy = DirtyRect::copy_rect(3, 4, 5, 6, 7, 8);
    let options = DirtyRectFrameOptions {
        frame_seq: 42,
        fb_width: 64,
        fb_height: 16,
        key_frame: true,
        takeover_active: true,
        stream_epoch: 7,
    };
    let packed = pack_dirty_rect_frame(&options, &[raw.clone(), compressed.clone(), copy.clone()])
        .unwrap();
    assert_eq!(packed[0], 0x02);
    let pkt = unpack_dirty_rect_frame(&packed).unwrap();
    assert!(pkt.key_frame);
    assert!(pkt.takeover_active);
    assert_eq!(pkt.stream_epoch, 7);
    assert_eq!(pkt.frame_seq, 42);
    assert_eq!((pkt.fb_width, pkt.fb_height), (64, 16));
    assert_eq!(pkt.rects.len(), 3);
    assert_eq!(pkt.rects[0].encoding, 0);
    assert_eq!(
        (
            pkt.rects[0].x,
            pkt.rects[0].y,
            pkt.rects[0].width,
            pkt.rects[0].height
        ),
        (1, 2, 2, 1)
    );
    assert_eq!(pkt.rects[0].rgba, raw.rgba);
    assert_eq!(pkt.rects[1].encoding, 1);
    assert_eq!(pkt.rects[1].rgba, large_rgba);
    assert_eq!(pkt.rects[2].encoding, 2);
    assert_eq!(
        (
            pkt.rects[2].x,
            pkt.rects[2].y,
            pkt.rects[2].width,
            pkt.rects[2].height,
            pkt.rects[2].src_x,
            pkt.rects[2].src_y
        ),
        (3, 4, 5, 6, 7, 8)
    );
    assert!(unpack_dirty_rect_frame(&[]).is_err());
    assert!(unpack_dirty_rect_frame(&[0u8; 12]).is_err());
    let mut wrong_magic = packed.clone();
    wrong_magic[0] = 3;
    assert!(unpack_dirty_rect_frame(&wrong_magic).is_err());
    assert!(unpack_dirty_rect_frame(&packed[..16]).is_err());

    // A raw rect whose declared payload is longer than the remaining bytes fails cleanly.
    let mut truncated = Vec::new();
    truncated.push(2u8);
    truncated.push(0u8);
    truncated.extend_from_slice(&1u32.to_be_bytes());
    truncated.extend_from_slice(&1u16.to_be_bytes());
    truncated.extend_from_slice(&1u16.to_be_bytes());
    truncated.extend_from_slice(&1u16.to_be_bytes());
    truncated.push(0u8); // raw
    truncated.extend_from_slice(&0u16.to_be_bytes());
    truncated.extend_from_slice(&0u16.to_be_bytes());
    truncated.extend_from_slice(&1u16.to_be_bytes());
    truncated.extend_from_slice(&1u16.to_be_bytes());
    truncated.extend_from_slice(&10u32.to_be_bytes());
    truncated.extend_from_slice(&[1, 2]);
    assert!(unpack_dirty_rect_frame(&truncated).is_err());
}


// ---------------------------------------------------------------------------
// R1–R4 remediation regressions (real loopback / manager entry points)
// ---------------------------------------------------------------------------

async fn server_handshake_vnc_auth(
    stream: &mut TcpStream,
    width: u16,
    height: u16,
    name: &str,
    challenge: &[u8; 16],
    password: &str,
) -> ClientSetup {
    server_exchange_versions(stream).await;
    stream.write_all(&[1u8, 2u8]).await.unwrap();
    let mut choice = [0u8; 1];
    stream.read_exact(&mut choice).await.unwrap();
    assert_eq!(choice[0], 2, "client must choose VncAuth");
    stream.write_all(challenge).await.unwrap();
    let mut resp = [0u8; 16];
    stream.read_exact(&mut resp).await.unwrap();
    let expected = vnc_auth_response(challenge, password).unwrap();
    assert_eq!(resp.to_vec(), expected.to_vec());
    stream.write_all(&0u32.to_be_bytes()).await.unwrap();
    server_expect_client_init_send_server_init(stream, width, height, name).await;
    server_read_client_setup(stream).await
}

/// Mock RFB peer used by the R1–R4 regression tests. Optional VncAuth, optional
/// ExtendedClipboard CAPS announcement, a real initial pixel frame, then records
/// every client message until EOF.
async fn server_rfb_peer(
    listener: TcpListener,
    auth: Option<(&'static str, [u8; 16])>,
    width: u16,
    height: u16,
    caps_limit: Option<u32>,
    pixels: Vec<[u8; 3]>,
    observed: Arc<Mutex<Vec<ClientMsg>>>,
) {
    let (mut stream, _) = listener.accept().await.unwrap();
    if let Some((password, challenge)) = auth {
        let _ = server_handshake_vnc_auth(&mut stream, width, height, "QEMU", &challenge, password)
            .await;
    } else {
        let _ = server_handshake_no_auth(&mut stream, width, height, "QEMU").await;
    }
    if let Some(limit) = caps_limit {
        let flags = CLIPBOARD_CAPS
            | CLIPBOARD_TEXT
            | CLIPBOARD_REQUEST
            | CLIPBOARD_PEEK
            | CLIPBOARD_NOTIFY
            | CLIPBOARD_PROVIDE;
        let caps = cut_text_extended_payload(&server_caps_payload(flags, limit));
        stream.write_all(&caps).await.unwrap();
    }
    loop {
        let msg = read_client_msg(&mut stream, false).await.unwrap();
        let is_initial = matches!(msg, ClientMsg::Fbur { incremental: false, .. });
        observed.lock().unwrap().push(msg);
        if is_initial {
            break;
        }
    }
    stream
        .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, width, height, &pixels)]))
        .await
        .unwrap();
    loop {
        match read_client_msg(&mut stream, false).await {
            Ok(msg) => observed.lock().unwrap().push(msg),
            Err(err)
                if err.kind() == std::io::ErrorKind::UnexpectedEof
                    || err.kind() == std::io::ErrorKind::ConnectionReset =>
            {
                break;
            }
            Err(err) => panic!("mock RFB peer read failed: {err}"),
        }
    }
}

#[tokio::test]
async fn rfb_r1_password_guard_clears_on_cancel_and_passive_eof() {
    // Part A: outer connect future cancelled while the server withholds its banner.
    let (listener, port) = bind_loopback().await;
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = accepted_tx.send(());
        let mut buf = [0u8; 64];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.connect_timeout = Duration::from_secs(5);
    cfg.banner_timeout = Duration::from_secs(5);
    cfg.initial_frame_timeout = Duration::from_secs(5);
    let mut manager = RfbSessionManager::with_config(cfg);
    let store = manager.password_store_handle();
    let route = CanonicalRouteIdentity::DirectVnc {
        host: "127.0.0.1".to_owned(),
        port,
    };
    let mut connect = Box::pin(manager.connect_direct(
        "127.0.0.1",
        port,
        Some(SecretString::new("cancel-secret-pw")),
    ));
    tokio::select! {
        _ = &mut connect => panic!("connect_direct must stay pending while the banner is withheld"),
        _ = accepted_rx => {}
    }
    wait_until(
        "password stored while banner is withheld",
        Duration::from_secs(2),
        || async { store.lock().unwrap().len() == 1 },
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(80), connect.as_mut())
            .await
            .is_err(),
        "connect_direct must not complete without a banner"
    );
    drop(connect);
    // Independent readback through the shared handle and through the manager.
    assert_eq!(
        store.lock().unwrap().len(),
        0,
        "cancelled connect left its password in memory"
    );
    assert_eq!(manager.password_store().len(), 0);
    assert!(!manager.is_connected(&route));
    assert!(manager.session_generation(&route).is_none());
    assert!(manager.framebuffer(&route).await.is_none());
    join_server(server).await;

    // Part B: established session, peer drops the TCP connection (passive EOF).
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::Fbur {
                incremental: false, ..
            } => {}
            other => panic!("expected initial FBUR, got {other:?}"),
        }
        let pixels: Vec<[u8; 3]> = vec![[9, 8, 7]; 16];
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 4, 4, &pixels)]))
            .await
            .unwrap();
        // Wait for one input message so the session is known live, then drop the peer.
        let _ = read_client_msg(&mut stream, false).await.unwrap();
        drop(stream);
    });
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);
    let info = manager
        .connect_direct("127.0.0.1", port, Some(SecretString::new("eof-secret-pw")))
        .await
        .unwrap();
    let route = info.route.clone();
    assert_eq!(info.frame_seq, 1);
    assert_eq!(manager.password_store().len(), 1);
    assert!(manager.has_password(&route, info.generation));
    let batch = RfbActionBatch::new(vec![RfbAction::Move { x: 2, y: 2 }]);
    manager.execute_actions(&route, &batch).await.unwrap();
    wait_until(
        "passive EOF scrubs the password",
        Duration::from_secs(3),
        || async { manager.password_store().len() == 0 },
    )
    .await;
    assert!(!manager.is_connected(&route));
    assert!(manager.session_generation(&route).is_none());
    assert!(manager.framebuffer(&route).await.is_none());
    assert_eq!(
        manager.session_count(),
        0,
        "passive EOF must remove the lost session slot immediately"
    );
    let err = manager.execute_actions(&route, &batch).await.unwrap_err();
    assert!(
        err.is_not_dispatched(),
        "expected NotDispatched after passive EOF, got {err:?}"
    );
    join_server(server).await;
    manager.disconnect(&route).await.unwrap();

    // Part C: the live client's cached full password copy (used for live
    // diagnostic scrubbing) is zeroized the moment passive EOF ends its
    // connection generation — not only at a later explicit teardown/drop.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::Fbur {
                incremental: false, ..
            } => {}
            other => panic!("expected initial FBUR, got {other:?}"),
        }
        let pixels: Vec<[u8; 3]> = vec![[1, 2, 3]; 16];
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 4, 4, &pixels)]))
            .await
            .unwrap();
        let _ = read_client_msg(&mut stream, false).await.unwrap();
        drop(stream);
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut opts = default_client_options();
    opts.password = Some(SecretString::new("live-copy-secret"));
    let client = RfbClient::connect(stream, opts).await.unwrap();
    assert!(
        client.has_cached_password_copy(),
        "live client holds the redaction copy while connected"
    );
    client
        .wait_for_initial_frame(Duration::from_secs(3))
        .await
        .unwrap();
    let move_batch = RfbActionBatch::new(vec![RfbAction::Move { x: 1, y: 1 }]);
    client.execute_actions(&move_batch).await.unwrap();
    wait_until(
        "passive EOF clears the client password copy",
        Duration::from_secs(3),
        || async { !client.is_connected() && !client.has_cached_password_copy() },
    )
    .await;
    assert!(
        !client.has_cached_password_copy(),
        "cached password copy survived passive EOF"
    );
    let err = client.execute_actions(&move_batch).await.unwrap_err();
    assert!(err.is_not_dispatched());
    assert!(!err.to_string().contains("live-copy-secret"));
    join_server(server).await;
}

#[tokio::test]
async fn rfb_r2_dual_tunnel_routes_and_passwords_are_isolated() {
    let challenge_a: [u8; 16] = [0x11; 16];
    let challenge_b: [u8; 16] = [0x22; 16];
    let (listener_a, port_a) = bind_loopback().await;
    let (listener_b, port_b) = bind_loopback().await;
    let observed_a = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let observed_b = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let server_a = tokio::spawn(server_rfb_peer(
        listener_a,
        Some(("alpha111", challenge_a)),
        4,
        4,
        None,
        vec![[10, 0, 0]; 16],
        Arc::clone(&observed_a),
    ));
    let server_b = tokio::spawn(server_rfb_peer(
        listener_b,
        Some(("beta2222", challenge_b)),
        4,
        4,
        None,
        vec![[0, 20, 0]; 16],
        Arc::clone(&observed_b),
    ));

    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);

    let seen_routes = Arc::new(Mutex::new(Vec::<CanonicalRouteIdentity>::new()));
    let seen_routes_opener = Arc::clone(&seen_routes);
    let mut ports = std::collections::HashMap::new();
    ports.insert("host-a".to_owned(), port_a);
    ports.insert("host-b".to_owned(), port_b);
    let opener: TunnelOpener = Arc::new(move |route, _timeout| {
        let seen = Arc::clone(&seen_routes_opener);
        let port = match route {
            CanonicalRouteIdentity::SshTunnelVnc {
                ssh_host,
                vnc_host,
                vnc_port,
            } => {
                assert_eq!(vnc_host, "localhost");
                assert_eq!(*vnc_port, 5900);
                *ports.get(ssh_host).expect("known mock ssh host")
            }
            other => panic!("unexpected tunnel opener route: {other:?}"),
        };
        seen.lock().unwrap().push(route.clone());
        Box::pin(async move {
            let stream = TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|err| {
                    RemoteDriverError::Transport(format!("mock tunnel connect failed: {err}"))
                })?;
            Ok(RfbStream::Tcp(stream))
        })
    });
    manager.set_tunnel_opener(opener);

    let route_a = CanonicalRouteIdentity::SshTunnelVnc {
        ssh_host: "host-a".to_owned(),
        vnc_host: "localhost".to_owned(),
        vnc_port: 5900,
    };
    let route_b = CanonicalRouteIdentity::SshTunnelVnc {
        ssh_host: "host-b".to_owned(),
        vnc_host: "localhost".to_owned(),
        vnc_port: 5900,
    };
    let info_a = manager
        .connect_target_id(
            "vnc:localhost:5900@ssh:host-a",
            Some(SecretString::new("alpha111")),
        )
        .await
        .unwrap();
    let info_b = manager
        .connect_target_id(
            "vnc:localhost:5900@ssh:host-b",
            Some(SecretString::new("beta2222")),
        )
        .await
        .unwrap();
    assert_eq!(info_a.route, route_a);
    assert_eq!(info_b.route, route_b);
    assert_eq!(info_a.target_id, "vnc:localhost:5900@ssh:host-a");
    assert_eq!(info_b.target_id, "vnc:localhost:5900@ssh:host-b");
    assert_ne!(info_a.generation, info_b.generation);
    assert_eq!(
        seen_routes.lock().unwrap().as_slice(),
        &[route_a.clone(), route_b.clone()][..]
    );
    assert_eq!(manager.password_store().len(), 2);
    assert_eq!(
        manager
            .password_store()
            .get_secret(&route_a, info_a.generation),
        Some("alpha111")
    );
    assert_eq!(
        manager
            .password_store()
            .get_secret(&route_b, info_b.generation),
        Some("beta2222")
    );
    let fb_a = manager.framebuffer(&route_a).await.unwrap();
    let fb_b = manager.framebuffer(&route_b).await.unwrap();
    assert_eq!(fb_a.pixel_rgba(0, 0), Some([10, 0, 0, 255]));
    assert_eq!(fb_b.pixel_rgba(0, 0), Some([0, 20, 0, 255]));

    // Ambiguous short ID must be rejected instead of picking the first tunnel.
    match manager.resolve_route("vnc:localhost:5900").unwrap_err() {
        RemoteDriverError::InvalidArguments(msg) => {
            assert!(msg.contains("ambiguous"), "msg: {msg}");
            assert!(msg.contains("host-a") && msg.contains("host-b"), "msg: {msg}");
        }
        other => panic!("expected InvalidArguments for ambiguous short id, got {other:?}"),
    }
    assert_eq!(
        manager
            .resolve_route("vnc:localhost:5900@ssh:host-a")
            .unwrap(),
        route_a
    );
    assert_eq!(
        manager
            .resolve_route("vnc:localhost:5900@ssh:host-b")
            .unwrap(),
        route_b
    );

    let batch_a = RfbActionBatch::new(vec![RfbAction::Move { x: 1, y: 2 }]);
    let batch_b = RfbActionBatch::new(vec![RfbAction::Move { x: 2, y: 3 }]);
    assert_eq!(
        manager
            .execute_actions(&route_a, &batch_a)
            .await
            .unwrap()
            .completed_steps,
        1
    );
    assert_eq!(
        manager
            .execute_actions(&route_b, &batch_b)
            .await
            .unwrap()
            .completed_steps,
        1
    );
    wait_until(
        "tunnel A peer receives its own pointer",
        Duration::from_secs(3),
        || async {
            observed_a
                .lock()
                .unwrap()
                .iter()
                .any(|m| matches!(m, ClientMsg::Pointer { x: 1, y: 2, .. }))
        },
    )
    .await;
    wait_until(
        "tunnel B peer receives its own pointer",
        Duration::from_secs(3),
        || async {
            observed_b
                .lock()
                .unwrap()
                .iter()
                .any(|m| matches!(m, ClientMsg::Pointer { x: 2, y: 3, .. }))
        },
    )
    .await;
    let ptrs_a: Vec<(u16, u16)> = observed_a
        .lock()
        .unwrap()
        .iter()
        .filter_map(|m| match m {
            ClientMsg::Pointer { x, y, .. } => Some((*x, *y)),
            _ => None,
        })
        .collect();
    let ptrs_b: Vec<(u16, u16)> = observed_b
        .lock()
        .unwrap()
        .iter()
        .filter_map(|m| match m {
            ClientMsg::Pointer { x, y, .. } => Some((*x, *y)),
            _ => None,
        })
        .collect();
    assert_eq!(ptrs_a, vec![(1, 2)], "tunnel A stream was cross-contaminated");
    assert_eq!(ptrs_b, vec![(2, 3)], "tunnel B stream was cross-contaminated");

    // Disconnecting tunnel A must leave tunnel B's session and password intact.
    manager.disconnect(&route_a).await.unwrap();
    assert!(!manager.is_connected(&route_a));
    assert!(manager.is_connected(&route_b));
    assert_eq!(manager.password_store().len(), 1);
    assert_eq!(
        manager
            .password_store()
            .get_secret(&route_b, info_b.generation),
        Some("beta2222")
    );
    assert!(
        manager
            .password_store()
            .get_secret(&route_a, info_a.generation)
            .is_none()
    );
    // With only one matching tunnel left, the legacy short id resolves unambiguously.
    assert_eq!(
        manager.resolve_route("vnc:localhost:5900").unwrap(),
        route_b
    );
    manager.disconnect(&route_b).await.unwrap();
    assert_eq!(manager.password_store().len(), 0);
    assert!(manager.active_routes().is_empty());
    join_server(server_a).await;
    join_server(server_b).await;
}

#[tokio::test]
async fn rfb_r3_zero_pixel_and_resize_are_not_ready_until_pixels_arrive() {
    // Part A: zero-pixel ServerInit times out, cleans up and scrubs the password.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        let _ = read_client_msg(&mut stream, false).await.unwrap();
        let mut buf = [0u8; 64];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_millis(120);
    let mut manager = RfbSessionManager::with_config(cfg);
    let route = CanonicalRouteIdentity::DirectVnc {
        host: "127.0.0.1".to_owned(),
        port,
    };
    let err = manager
        .connect_direct(
            "127.0.0.1",
            port,
            Some(SecretString::new("zero-pixel-pw")),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, RemoteDriverError::Timeout { .. }),
        "expected Timeout for zero-pixel initial frame, got {err:?}"
    );
    assert_eq!(manager.password_store().len(), 0);
    assert!(!manager.is_connected(&route));
    assert!(manager.session_generation(&route).is_none());
    assert!(manager.framebuffer(&route).await.is_none());
    let batch = RfbActionBatch::new(vec![RfbAction::Move { x: 1, y: 1 }]);
    let err = manager.execute_actions(&route, &batch).await.unwrap_err();
    assert!(err.is_not_dispatched());
    join_server(server).await;

    // Part B: connect without waiting for the initial frame -> Verifying until real
    // pixels arrive; a resize drops back to Verifying until new-size pixels land.
    let (listener, port) = bind_loopback().await;
    let (pixels_tx, pixels_rx) = tokio::sync::oneshot::channel::<()>();
    let (resize_tx, resize_rx) = tokio::sync::oneshot::channel::<()>();
    let (new_pixels_tx, new_pixels_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        pixels_rx.await.unwrap();
        let pixels: Vec<[u8; 3]> = vec![[5, 6, 7]; 16];
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 4, 4, &pixels)]))
            .await
            .unwrap();
        resize_rx.await.unwrap();
        stream
            .write_all(&framebuffer_update(&[rect_header(0, 0, 6, 6, -223)]))
            .await
            .unwrap();
        new_pixels_rx.await.unwrap();
        let pixels6: Vec<[u8; 3]> = vec![[8, 9, 10]; 36];
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 6, 6, &pixels6)]))
            .await
            .unwrap();
        let _ = drain_until_eof(&mut stream, false).await;
    });
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    cfg.wait_for_initial_frame_on_connect = false;
    let mut manager = RfbSessionManager::with_config(cfg);
    let info = manager
        .connect_direct(
            "127.0.0.1",
            port,
            Some(SecretString::new("gating-pw")),
        )
        .await
        .unwrap();
    let route = info.route.clone();
    assert_eq!(info.phase, ConnectionPhase::Verifying);
    assert!(!info.ready);
    assert_eq!(info.frame_seq, 0);
    assert!(manager.is_connected(&route));
    assert_eq!(manager.session_generation(&route), Some(info.generation));
    assert_eq!(manager.password_store().len(), 1);
    let batch = RfbActionBatch::new(vec![
        RfbAction::Move { x: 1, y: 1 },
        RfbAction::Key {
            keys: "a".to_owned(),
        },
    ]);
    let err = manager.execute_actions(&route, &batch).await.unwrap_err();
    assert!(err.is_not_dispatched(), "non-ready input must be NotDispatched: {err:?}");
    match &err {
        RemoteDriverError::NotDispatched { reason } => {
            assert!(reason.contains("not ready"), "reason: {reason}");
        }
        other => panic!("expected NotDispatched, got {other:?}"),
    }

    pixels_tx.send(()).unwrap();
    wait_until(
        "ready after real pixels",
        Duration::from_secs(3),
        || async {
            manager
                .session_info(&route)
                .await
                .is_some_and(|i| i.ready && i.phase == ConnectionPhase::Ready)
        },
    )
    .await;
    let info = manager.session_info(&route).await.unwrap();
    assert_eq!(info.frame_seq, 1);
    assert_eq!(info.geometry_rev, 1);
    let res = manager.execute_actions(&route, &batch).await.unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    assert_eq!(res.completed_steps, 2);

    resize_tx.send(()).unwrap();
    wait_until(
        "resize resets readiness",
        Duration::from_secs(3),
        || async {
            manager.session_info(&route).await.is_some_and(|i| {
                i.width == 6 && i.height == 6 && !i.ready && i.phase == ConnectionPhase::Verifying
            })
        },
    )
    .await;
    let resized = manager.session_info(&route).await.unwrap();
    assert!(!resized.ready);
    assert_eq!(resized.geometry_rev, 2);
    let err = manager.execute_actions(&route, &batch).await.unwrap_err();
    assert!(err.is_not_dispatched(), "post-resize input must be NotDispatched: {err:?}");

    new_pixels_tx.send(()).unwrap();
    wait_until(
        "ready after new-size pixels",
        Duration::from_secs(3),
        || async {
            manager
                .session_info(&route)
                .await
                .is_some_and(|i| i.ready && i.phase == ConnectionPhase::Ready)
        },
    )
    .await;
    let res = manager.execute_actions(&route, &batch).await.unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    manager.disconnect(&route).await.unwrap();
    assert_eq!(manager.password_store().len(), 0);
    join_server(server).await;
}

#[tokio::test]
async fn rfb_r4_pve_unicode_gate_rejects_unconfirmed_route_before_wire() {
    let challenge = [0x33u8; 16];
    let (listener, port) = bind_loopback().await;
    let observed = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let server = tokio::spawn(server_rfb_peer(
        listener,
        Some(("12345678", challenge)),
        4,
        4,
        None,
        vec![[4, 5, 6]; 16],
        Arc::clone(&observed),
    ));
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);
    let opener: PveBridgeOpener = Arc::new(move |route, _timeout| {
        assert!(matches!(
            route,
            CanonicalRouteIdentity::PveVncProxy { vmid: 103, .. }
        ));
        Box::pin(async move {
            let stream = TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|err| {
                    RemoteDriverError::Transport(format!("mock pve bridge connect failed: {err}"))
                })?;
            Ok((RfbStream::Tcp(stream), SecretString::new("12345678")))
        })
    });
    manager.set_pve_bridge_opener(opener);
    let info = manager.connect_pve("pve-host", 103).await.unwrap();
    let route = CanonicalRouteIdentity::PveVncProxy {
        ssh_host: "pve-host".to_owned(),
        vmid: 103,
    };
    assert_eq!(info.route, route);
    assert_eq!(info.target_id, "pve:pve-host:103");
    assert_eq!(info.frame_seq, 1);
    assert_eq!(manager.password_store().len(), 1);
    assert_eq!(
        manager.password_store().get_secret(&route, info.generation),
        Some("12345678")
    );

    // No guest capabilities recorded: non-ASCII clipboard and text fail closed before
    // any wire byte, even when a valid Move precedes them in the same batch.
    let clipboard_batch = RfbActionBatch::new(vec![
        RfbAction::Move { x: 3, y: 3 },
        RfbAction::ClipboardSet {
            text: "你好clipboard".to_owned(),
        },
    ]);
    let err = manager
        .execute_actions(&route, &clipboard_batch)
        .await
        .unwrap_err();
    assert!(err.is_not_dispatched(), "gate error must be NotDispatched: {err:?}");
    match err {
        RemoteDriverError::UnicodeInputUnsupported {
            target_id,
            reason,
            capabilities,
        } => {
            assert_eq!(target_id, "pve:pve-host:103");
            assert!(reason.contains("ExtendedClipboard"), "reason: {reason}");
            assert!(!capabilities.rfb_extended_clipboard_negotiated);
            assert!(!capabilities.vdagent_configured);
            assert!(!capabilities.vdagent_connected);
            assert!(!capabilities.unicode_clipboard);
            assert!(!capabilities.guest_agent);
            assert!(!capabilities.clipboard);
        }
        other => panic!("expected UnicodeInputUnsupported, got {other:?}"),
    }
    let text_batch = RfbActionBatch::new(vec![RfbAction::Text {
        text: "café".to_owned(),
        submit: false,
    }]);
    let err = manager.execute_actions(&route, &text_batch).await.unwrap_err();
    assert!(err.is_not_dispatched());
    assert!(matches!(err, RemoteDriverError::UnicodeInputUnsupported { .. }));

    // Pure ASCII actions still work on the unconfirmed PVE route.
    let ascii_batch = RfbActionBatch::new(vec![RfbAction::Text {
        text: "hello".to_owned(),
        submit: false,
    }]);
    let res = manager.execute_actions(&route, &ascii_batch).await.unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    assert_eq!(res.completed_steps, 1);

    manager.disconnect(&route).await.unwrap();
    assert_eq!(manager.password_store().len(), 0);
    join_server(server).await;
    let msgs = observed.lock().unwrap().clone();
    assert!(msgs
        .iter()
        .any(|m| matches!(m, ClientMsg::Fbur { incremental: false, .. })));
    assert!(
        !msgs.iter().any(|m| matches!(m, ClientMsg::CutText { .. })),
        "gate-rejected clipboard leaked CutText: {msgs:?}"
    );
    assert!(
        !msgs
            .iter()
            .any(|m| matches!(m, ClientMsg::Pointer { x: 3, y: 3, .. })),
        "gate-rejected batch leaked pointer: {msgs:?}"
    );
    assert!(
        msgs.iter()
            .any(|m| matches!(m, ClientMsg::Key { down: true, keysym: 0x68 })),
        "ASCII text should still be typed: {msgs:?}"
    );
}

#[tokio::test]
async fn rfb_r4_pve_vdagent_caps_routes_unicode_over_rfb_extended_clipboard() {
    let challenge = [0x44u8; 16];
    let limit = 2 * 1024 * 1024u32;
    let (listener, port) = bind_loopback().await;
    let observed = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let server = tokio::spawn(server_rfb_peer(
        listener,
        Some(("12345678", challenge)),
        4,
        4,
        Some(limit),
        vec![[7, 8, 9]; 16],
        Arc::clone(&observed),
    ));
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);
    let opener: PveBridgeOpener = Arc::new(move |_route, _timeout| {
        Box::pin(async move {
            let stream = TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|err| {
                    RemoteDriverError::Transport(format!("mock pve bridge connect failed: {err}"))
                })?;
            Ok((RfbStream::Tcp(stream), SecretString::new("12345678")))
        })
    });
    manager.set_pve_bridge_opener(opener);
    let info = manager.connect_pve("pve-host", 105).await.unwrap();
    let route = info.route.clone();
    assert_eq!(route.target_id(), "pve:pve-host:105");
    let supports = manager.supports(&route).await.unwrap();
    assert!(supports.extended_clipboard);
    assert!(supports.unicode_clipboard);

    // Negotiated ExtendedClipboard alone is insufficient: vdagent configured but not connected.
    manager.set_pve_guest_capabilities(
        &route,
        PveGuestCapabilities {
            vdagent_configured: true,
            vdagent_connected: false,
            qga_available: false,
            os_type: Some("linux".to_owned()),
            is_legacy_nt5: false,
        },
    );
    let clip_batch = RfbActionBatch::new(vec![RfbAction::ClipboardSet {
        text: "你好clipboard".to_owned(),
    }]);
    let err = manager
        .execute_actions(&route, &clip_batch)
        .await
        .unwrap_err();
    assert!(err.is_not_dispatched());
    match err {
        RemoteDriverError::UnicodeInputUnsupported {
            reason,
            capabilities,
            ..
        } => {
            assert!(capabilities.rfb_extended_clipboard_negotiated);
            assert!(capabilities.vdagent_configured);
            assert!(!capabilities.vdagent_connected);
            assert!(reason.contains("not connected"), "reason: {reason}");
        }
        other => panic!("expected UnicodeInputUnsupported, got {other:?}"),
    }

    manager.set_pve_guest_capabilities(
        &route,
        PveGuestCapabilities {
            vdagent_configured: true,
            vdagent_connected: true,
            qga_available: false,
            os_type: Some("linux".to_owned()),
            is_legacy_nt5: false,
        },
    );
    let res = manager
        .execute_actions(&route, &clip_batch)
        .await
        .unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    assert_eq!(res.completed_steps, 1);
    assert_eq!(res.step_results[0].kind, "clipboard_set");
    assert!(res.bytes_sent);

    let text_batch = RfbActionBatch::new(vec![RfbAction::Text {
        text: "café 😀".to_owned(),
        submit: false,
    }]);
    let res = manager.execute_actions(&route, &text_batch).await.unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    assert_eq!(res.completed_steps, 1);
    assert_eq!(res.step_results[0].kind, "text");

    manager.disconnect(&route).await.unwrap();
    join_server(server).await;
    let msgs = observed.lock().unwrap().clone();
    let caps_reply = msgs
        .iter()
        .find_map(|m| match m {
            ClientMsg::CutText {
                length: -8,
                payload,
            } if payload.len() == 8 => Some(payload.clone()),
            _ => None,
        })
        .expect("client must answer server CAPS");
    let caps_flags = u32::from_be_bytes(caps_reply[0..4].try_into().unwrap());
    assert_eq!(
        caps_flags,
        CLIPBOARD_CAPS
            | CLIPBOARD_TEXT
            | CLIPBOARD_REQUEST
            | CLIPBOARD_PEEK
            | CLIPBOARD_NOTIFY
            | CLIPBOARD_PROVIDE
    );
    assert_eq!(
        u32::from_be_bytes(caps_reply[4..8].try_into().unwrap()),
        limit
    );
    let provides: Vec<String> = msgs
        .iter()
        .filter_map(|m| match m {
            ClientMsg::CutText { length, payload } if *length < 0 && payload.len() > 8 => {
                let flags = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                if flags & CLIPBOARD_PROVIDE != 0 && flags & CLIPBOARD_CAPS == 0 {
                    Some(parse_extended_provide(payload))
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        provides,
        vec!["你好clipboard".to_owned(), "café 😀".to_owned()],
        "only the two accepted clipboard writes may hit the wire"
    );
    let keys: Vec<(bool, u32)> = msgs
        .iter()
        .filter_map(|m| match m {
            ClientMsg::Key { down, keysym } => Some((*down, *keysym)),
            _ => None,
        })
        .collect();
    assert_eq!(
        keys,
        vec![
            (true, 0xffe3),
            (true, 0x76),
            (false, 0x76),
            (false, 0xffe3)
        ]
    );
}

#[tokio::test]
async fn rfb_r4_pve_qga_bridge_consumes_unicode_gate_and_delivers_clipboard() {
    let challenge = [0x55u8; 16];
    let (listener, port) = bind_loopback().await;
    let observed = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let server = tokio::spawn(server_rfb_peer(
        listener,
        Some(("12345678", challenge)),
        4,
        4,
        None,
        vec![[6, 7, 8]; 16],
        Arc::clone(&observed),
    ));
    let transport: Arc<MockBridgeTransport> = MockBridgeTransport::new(|host, req| {
        let op = req["op"].as_str().unwrap_or("");
        assert_eq!(op, "qga_clipboard_set", "unexpected bridge op {op}");
        assert_eq!(host, "pve-host");
        assert_eq!(req["vmid"], json!(106));
        assert_eq!(req["osType"], json!("windows"));
        assert_eq!(req["isLegacyNt5"], json!(true));
        Ok(json!({"ok": true, "mode": "qga_powershell"}))
    });
    let dyn_transport: Arc<dyn SshBridgeTransport> = transport.clone();
    let bridge = Arc::new(PveQmpBridge::new(dyn_transport));

    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);
    let opener: PveBridgeOpener = Arc::new(move |_route, _timeout| {
        Box::pin(async move {
            let stream = TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|err| {
                    RemoteDriverError::Transport(format!("mock pve bridge connect failed: {err}"))
                })?;
            Ok((RfbStream::Tcp(stream), SecretString::new("12345678")))
        })
    });
    manager.set_pve_bridge_opener(opener);
    let info = manager.connect_pve("pve-host", 106).await.unwrap();
    let route = info.route.clone();
    assert_eq!(route.target_id(), "pve:pve-host:106");
    let caps = PveGuestCapabilities {
        vdagent_configured: false,
        vdagent_connected: false,
        qga_available: true,
        os_type: Some("windows".to_owned()),
        is_legacy_nt5: true,
    };
    manager.set_pve_guest_capabilities(&route, caps);

    // QGA route without an attached bridge fails closed before any wire byte.
    let clip_batch = RfbActionBatch::new(vec![RfbAction::ClipboardSet {
        text: "你好clipboard".to_owned(),
    }]);
    let err = manager
        .execute_actions(&route, &clip_batch)
        .await
        .unwrap_err();
    match err {
        RemoteDriverError::Unsupported(msg) => {
            assert!(msg.contains("PveQmpBridge"), "msg: {msg}");
        }
        other => panic!("expected Unsupported without bridge, got {other:?}"),
    }
    assert_eq!(manager.password_store().len(), 1);
    assert!(transport.calls().is_empty());

    manager.set_pve_qmp_bridge(bridge);
    let res = manager
        .execute_actions(&route, &clip_batch)
        .await
        .unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    assert_eq!(res.completed_steps, 1);
    assert_eq!(res.step_results[0].kind, "clipboard_set");
    assert_eq!(
        res.step_results[0].detail.as_deref(),
        Some("clipboard_set(bytes=15)")
    );

    let text_batch = RfbActionBatch::new(vec![RfbAction::Text {
        text: "café".to_owned(),
        submit: false,
    }]);
    let res = manager.execute_actions(&route, &text_batch).await.unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    assert_eq!(res.completed_steps, 1);

    manager.disconnect(&route).await.unwrap();
    assert_eq!(manager.password_store().len(), 0);
    join_server(server).await;

    let calls = transport.calls();
    assert_eq!(
        calls.len(),
        2,
        "expected one QGA clipboard_set per unicode action: {calls:?}"
    );
    let first = &calls[0].1;
    assert_eq!(first["op"], json!("qga_clipboard_set"));
    assert_eq!(first["vmid"], json!(106));
    assert_eq!(
        STANDARD
            .decode(first["textB64"].as_str().unwrap())
            .unwrap(),
        "你好clipboard".as_bytes()
    );
    let second = &calls[1].1;
    assert_eq!(
        STANDARD
            .decode(second["textB64"].as_str().unwrap())
            .unwrap(),
        "café".as_bytes()
    );

    // No RFB clipboard transfer on the QGA route; the unicode Text pasted via Ctrl+v.
    let msgs = observed.lock().unwrap().clone();
    assert!(
        !msgs
            .iter()
            .any(|m| matches!(m, ClientMsg::CutText { .. })),
        "QGA route must not send RFB clipboard: {msgs:?}"
    );
    let keys: Vec<(bool, u32)> = msgs
        .iter()
        .filter_map(|m| match m {
            ClientMsg::Key { down, keysym } => Some((*down, *keysym)),
            _ => None,
        })
        .collect();
    assert_eq!(
        keys,
        vec![
            (true, 0xffe3),
            (true, 0x76),
            (false, 0x76),
            (false, 0xffe3)
        ]
    );
}

#[tokio::test]
async fn rfb_r4_direct_vnc_unicode_is_not_gated_by_pve_guest_caps() {
    let limit = 2 * 1024 * 1024u32;
    let (listener, port) = bind_loopback().await;
    let observed = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let server = tokio::spawn(server_rfb_peer(
        listener,
        None,
        4,
        4,
        Some(limit),
        vec![[1, 2, 3]; 16],
        Arc::clone(&observed),
    ));
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);
    let info = manager.connect_direct("127.0.0.1", port, None).await.unwrap();
    let route = info.route.clone();
    assert!(matches!(route, CanonicalRouteIdentity::DirectVnc { .. }));
    let supports = manager.supports(&route).await.unwrap();
    assert!(supports.extended_clipboard);
    assert!(supports.unicode_clipboard);

    // No PVE guest capabilities are set: direct VNC uses its negotiated RFB capability.
    let clip_batch = RfbActionBatch::new(vec![RfbAction::ClipboardSet {
        text: "直接VNC😀".to_owned(),
    }]);
    let res = manager
        .execute_actions(&route, &clip_batch)
        .await
        .unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    assert_eq!(res.completed_steps, 1);
    let text_batch = RfbActionBatch::new(vec![RfbAction::Text {
        text: "café".to_owned(),
        submit: false,
    }]);
    let res = manager.execute_actions(&route, &text_batch).await.unwrap();
    assert_eq!(res.outcome, DeliveryOutcome::Accepted);
    manager.disconnect(&route).await.unwrap();
    join_server(server).await;
    let msgs = observed.lock().unwrap().clone();
    let provides: Vec<String> = msgs
        .iter()
        .filter_map(|m| match m {
            ClientMsg::CutText { length, payload } if *length < 0 && payload.len() > 8 => {
                let flags = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                if flags & CLIPBOARD_PROVIDE != 0 && flags & CLIPBOARD_CAPS == 0 {
                    Some(parse_extended_provide(payload))
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        provides,
        vec!["直接VNC😀".to_owned(), "café".to_owned()]
    );

    // Negative control on the same DirectVnc route: without negotiated ExtendedClipboard
    // the RFB client itself rejects non-ASCII clipboard (no PVE guest gate involved).
    let (listener, port) = bind_loopback().await;
    let observed_neg = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let server_neg = tokio::spawn(server_rfb_peer(
        listener,
        None,
        4,
        4,
        None,
        vec![[1, 1, 1]; 16],
        Arc::clone(&observed_neg),
    ));
    let info_neg = manager.connect_direct("127.0.0.1", port, None).await.unwrap();
    let route_neg = info_neg.route.clone();
    let err = manager
        .execute_actions(&route_neg, &clip_batch)
        .await
        .unwrap_err();
    assert!(err.is_not_dispatched());
    match err {
        RemoteDriverError::UnicodeInputUnsupported {
            target_id,
            reason,
            capabilities,
        } => {
            assert!(target_id.starts_with("vnc:127.0.0.1:"), "target: {target_id}");
            assert!(reason.contains("ExtendedClipboard"), "reason: {reason}");
            assert!(!capabilities.rfb_extended_clipboard_negotiated);
            assert!(!capabilities.vdagent_configured);
            assert!(!capabilities.vdagent_connected);
            assert!(!capabilities.guest_agent);
        }
        other => panic!("expected UnicodeInputUnsupported without ExtendedClipboard, got {other:?}"),
    }
    manager.disconnect(&route_neg).await.unwrap();
    join_server(server_neg).await;
    let neg_msgs = observed_neg.lock().unwrap().clone();
    assert!(
        !neg_msgs
            .iter()
            .any(|m| matches!(m, ClientMsg::CutText { .. })),
        "rejected direct clipboard leaked CutText: {neg_msgs:?}"
    );
}

#[tokio::test]
async fn rfb_timing_limits_are_configurable_and_zero_disables_clamps() {
    let defaults = RfbTiming::default();
    assert_eq!(defaults.click_count_max, 0);
    assert_eq!((defaults.drag_min_ms, defaults.drag_max_ms), (0, 0));
    assert_eq!(defaults.wait_max_ms, 0);
    assert_eq!(defaults.hold_key_min_ms, 0);
    assert_eq!(defaults.hold_key_max_ms, 0);
    let instant = RfbTiming::instant();
    assert_eq!(instant.pointer_settle_ms, 0);
    assert_eq!(instant.drag_min_ms, 0);
    assert_eq!(instant.drag_step_ms, 0);
    assert_eq!(instant.drag_max_segments, 0);
    assert_eq!(instant.click_count_max, 0);
    assert_eq!(instant.wait_max_ms, 0);

    // Client A: 0 disables every clamp (5 clicks stay 5, 1 ms drag stays 1 ms, single segment).
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 8, 8, "QEMU").await;
        // Click count=5: move(0,4,5) + 5x down/up.
        expect_pointer(&mut stream, false, 0x00, 4, 5, false).await;
        for _ in 0..5 {
            expect_pointer(&mut stream, false, 0x01, 4, 5, false).await;
            expect_pointer(&mut stream, false, 0x00, 4, 5, false).await;
        }
        // Drag 1 ms, single segment: move(start), down(start), step(end), up(end).
        expect_pointer(&mut stream, false, 0x00, 1, 1, false).await;
        expect_pointer(&mut stream, false, 0x01, 1, 1, false).await;
        expect_pointer(&mut stream, false, 0x01, 7, 7, false).await;
        expect_pointer(&mut stream, false, 0x00, 7, 7, false).await;
        let extra = drain_until_eof(&mut stream, false).await;
        assert!(extra.is_empty(), "unexpected extra messages: {extra:?}");
    });
    let mut opts = default_client_options();
    opts.timing = RfbTiming {
        click_count_max: 0,
        drag_min_ms: 0,
        drag_max_ms: 0,
        drag_step_ms: 0,
        drag_min_segments: 0,
        drag_max_segments: 0,
        wait_max_ms: 0,
        ..RfbTiming::instant()
    };
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, opts).await.unwrap();
    let click_res = client
        .execute_actions(&RfbActionBatch::new(vec![RfbAction::Click {
            x: 4,
            y: 5,
            button: 1,
            count: 5,
        }]))
        .await
        .unwrap();
    assert_eq!(click_res.step_results[0].detail.as_deref(), Some("click(button=1,count=5)"));
    let drag_res = client
        .execute_actions(&RfbActionBatch::new(vec![RfbAction::Drag {
            start_x: 1,
            start_y: 1,
            end_x: 7,
            end_y: 7,
            button: 1,
            duration_ms: 1,
        }]))
        .await
        .unwrap();
    assert_eq!(
        drag_res.step_results[0].detail.as_deref(),
        Some("drag(button=1,duration_ms=1)")
    );
    let wait_res = client
        .execute_actions(&RfbActionBatch::new(vec![RfbAction::Wait { duration_ms: 25 }]))
        .await
        .unwrap();
    assert_eq!(wait_res.step_results[0].detail.as_deref(), Some("wait(25ms)"));
    client.close().await;
    join_server(server).await;

    // Client B: click_count_max=2 caps repeats at the configured limit.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 8, 8, "QEMU").await;
        expect_pointer(&mut stream, false, 0x00, 4, 5, false).await;
        for _ in 0..2 {
            expect_pointer(&mut stream, false, 0x01, 4, 5, false).await;
            expect_pointer(&mut stream, false, 0x00, 4, 5, false).await;
        }
        let extra = drain_until_eof(&mut stream, false).await;
        assert!(extra.is_empty(), "unexpected extra messages: {extra:?}");
    });
    let mut opts = default_client_options();
    opts.timing = RfbTiming {
        click_count_max: 2,
        ..RfbTiming::instant()
    };
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, opts).await.unwrap();
    let res = client
        .execute_actions(&RfbActionBatch::new(vec![RfbAction::Click {
            x: 4,
            y: 5,
            button: 1,
            count: 5,
        }]))
        .await
        .unwrap();
    assert_eq!(res.step_results[0].detail.as_deref(), Some("click(button=1,count=2)"));
    client.close().await;
    join_server(server).await;
}

#[tokio::test]
async fn rfb_r0_legacy_copy_for_peer_without_notify_then_provide() {
    // Old libvncserver announces CAPS + TEXT/REQUEST/PEEK/PROVIDE but no
    // ACTION_NOTIFY: `wants_legacy_copy()` must emit the legacy Latin-1 copy
    // first, then the extended PROVIDE payload.
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        let caps = server_caps_payload(
            CLIPBOARD_CAPS | CLIPBOARD_TEXT | CLIPBOARD_REQUEST | CLIPBOARD_PEEK | CLIPBOARD_PROVIDE,
            1024,
        );
        stream
            .write_all(&cut_text_extended_payload(&caps))
            .await
            .unwrap();
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length: -8, .. } => {}
            other => panic!("expected client CAPS reply, got {other:?}"),
        }
        // Legacy copy first (lossy Latin-1).
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert_eq!(length, 7);
                assert_eq!(payload, b"??lab-1");
            }
            other => panic!("expected legacy copy first, got {other:?}"),
        }
        // Then direct PROVIDE|TEXT within the announced limit.
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::CutText { length, payload } => {
                assert!(length < 0);
                assert_eq!(parse_extended_provide(&payload), "你好lab-1");
            }
            other => panic!("expected PROVIDE|TEXT, got {other:?}"),
        }
        let _ = drain_until_eof(&mut stream, false).await;
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let client = RfbClient::connect(stream, default_client_options()).await.unwrap();
    wait_until("caps negotiated", Duration::from_secs(3), || async {
        client.supports().await.extended_clipboard
    })
    .await;
    let supports = client.supports().await;
    assert!(supports.extended_clipboard);
    assert!(
        !supports.unicode_clipboard,
        "peer without NOTIFY must not be advertised as unicode_clipboard"
    );
    client.send_extended_clipboard_text("你好lab-1").await.unwrap();
    client.close().await;
    join_server(server).await;
}

#[tokio::test]
async fn rfb_r2_direct_and_tunnel_same_endpoint_short_id_is_ambiguous() {
    let (direct_listener, direct_port) = bind_loopback().await;
    let (tunnel_listener, tunnel_port) = bind_loopback().await;
    let observed_direct = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let observed_tunnel = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let server_direct = tokio::spawn(server_rfb_peer(
        direct_listener,
        None,
        4,
        4,
        None,
        vec![[3, 0, 0]; 16],
        Arc::clone(&observed_direct),
    ));
    let server_tunnel = tokio::spawn(server_rfb_peer(
        tunnel_listener,
        None,
        4,
        4,
        None,
        vec![[0, 0, 9]; 16],
        Arc::clone(&observed_tunnel),
    ));
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);
    let opener: TunnelOpener = Arc::new(move |_route, _timeout| {
        Box::pin(async move {
            let stream = TcpStream::connect(("127.0.0.1", tunnel_port))
                .await
                .map_err(|err| {
                    RemoteDriverError::Transport(format!("mock tunnel connect failed: {err}"))
                })?;
            Ok(RfbStream::Tcp(stream))
        })
    });
    manager.set_tunnel_opener(opener);
    let direct = manager
        .connect_direct("127.0.0.1", direct_port, None)
        .await
        .unwrap();
    let short = format!("vnc:127.0.0.1:{direct_port}");
    assert_eq!(direct.target_id, short);
    let tunnel = manager
        .connect_target_id(&format!("{short}@ssh:host-a"), None)
        .await
        .unwrap();
    assert_eq!(tunnel.target_id, format!("{short}@ssh:host-a"));
    // Bare short id is shared by DirectVnc and SshTunnelVnc: must be ambiguous.
    match manager.resolve_route(&short).unwrap_err() {
        RemoteDriverError::InvalidArguments(msg) => {
            assert!(msg.contains("ambiguous"), "msg: {msg}");
            assert!(msg.contains("@direct"), "msg: {msg}");
            assert!(msg.contains("@ssh:host-a"), "msg: {msg}");
        }
        other => panic!("expected InvalidArguments ambiguity, got {other:?}"),
    }
    // Explicit qualifiers resolve each route exactly.
    assert_eq!(
        manager.resolve_route(&format!("{short}@direct")).unwrap(),
        CanonicalRouteIdentity::DirectVnc {
            host: "127.0.0.1".to_owned(),
            port: direct_port,
        }
    );
    assert_eq!(
        manager.resolve_route(&format!("{short}@ssh:host-a")).unwrap(),
        CanonicalRouteIdentity::SshTunnelVnc {
            ssh_host: "host-a".to_owned(),
            vnc_host: "127.0.0.1".to_owned(),
            vnc_port: direct_port,
        }
    );
    assert_eq!(
        manager
            .framebuffer(&direct.route)
            .await
            .unwrap()
            .pixel_rgba(0, 0),
        Some([3, 0, 0, 255])
    );
    assert_eq!(
        manager
            .framebuffer(&tunnel.route)
            .await
            .unwrap()
            .pixel_rgba(0, 0),
        Some([0, 0, 9, 255])
    );
    manager.disconnect_all().await;
    assert_eq!(manager.password_store().len(), 0);
    assert_eq!(manager.session_count(), 0);
    join_server(server_direct).await;
    join_server(server_tunnel).await;
}

#[tokio::test]
async fn rfb_r3_mid_batch_resize_stops_remaining_actions_and_reports_partial_progress() {
    let (listener, port) = bind_loopback().await;
    let observed = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let observed_server = Arc::clone(&observed);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::Fbur {
                incremental: false, ..
            } => {}
            other => panic!("expected initial FBUR, got {other:?}"),
        }
        let pixels: Vec<[u8; 3]> = vec![[5; 3]; 16];
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 4, 4, &pixels)]))
            .await
            .unwrap();
        // First action lands, then the server resizes to 2x2 with no new pixels.
        let first = read_client_msg(&mut stream, false).await.unwrap();
        observed_server.lock().unwrap().push(first);
        stream
            .write_all(&framebuffer_update(&[rect_header(0, 0, 2, 2, -223)]))
            .await
            .unwrap();
        loop {
            match read_client_msg(&mut stream, false).await {
                Ok(msg) => observed_server.lock().unwrap().push(msg),
                Err(err)
                    if err.kind() == std::io::ErrorKind::UnexpectedEof
                        || err.kind() == std::io::ErrorKind::ConnectionReset =>
                {
                    break;
                }
                Err(err) => panic!("mock RFB peer read failed: {err}"),
            }
        }
    });
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);
    let info = manager.connect_direct("127.0.0.1", port, None).await.unwrap();
    let route = info.route.clone();
    assert!(info.ready);
    let batch = RfbActionBatch::new(vec![
        RfbAction::Move { x: 0, y: 0 },
        RfbAction::Wait { duration_ms: 120 },
        RfbAction::Move { x: 3, y: 3 },
    ]);
    let err = manager.execute_actions(&route, &batch).await.unwrap_err();
    match &err {
        RemoteDriverError::UnknownDelivery {
            completed_steps,
            replay_suppressed,
            reason,
        } => {
            assert_eq!(
                *completed_steps, 1,
                "only the first Move completed before the resize; Wait was aborted"
            );
            assert!(*replay_suppressed);
            assert!(reason.contains("geometry"), "reason: {reason}");
        }
        other => panic!("expected UnknownDelivery for mid-batch resize, got {other:?}"),
    }
    assert!(
        !err.is_not_dispatched(),
        "partial progress must not be reported as undispatched"
    );
    let session = manager.session_info(&route).await.unwrap();
    assert_eq!((session.width, session.height), (2, 2));
    assert_eq!(session.geometry_rev, 2);
    assert!(!session.ready);
    assert_eq!(session.phase, ConnectionPhase::Verifying);
    manager.disconnect_all().await;
    join_server(server).await;
    let msgs = observed.lock().unwrap().clone();
    let pointers: Vec<(u16, u16)> = msgs
        .iter()
        .filter_map(|m| match m {
            ClientMsg::Pointer { x, y, .. } => Some((*x, *y)),
            _ => None,
        })
        .collect();
    assert_eq!(
        pointers,
        vec![(0, 0)],
        "second Move must never reach the resized geometry: {msgs:?}"
    );
}

#[tokio::test]
async fn rfb_r3_partial_pixel_coverage_never_marks_ready_until_full() {
    let (listener, port) = bind_loopback().await;
    let (rest_tx, rest_rx) = tokio::sync::oneshot::channel::<()>();
    let observed = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let observed_server = Arc::clone(&observed);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::Fbur {
                incremental: false, ..
            } => {}
            other => panic!("expected initial FBUR, got {other:?}"),
        }
        // Only the top-left 1x1 pixel of a 4x4 screen.
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 1, 1, &[[90, 0, 0]])]))
            .await
            .unwrap();
        rest_rx.await.unwrap();
        // Remaining 15 pixels in two rects.
        let rest_a: Vec<[u8; 3]> = vec![[10, 0, 0]; 3];
        let rest_b: Vec<[u8; 3]> = vec![[20, 0, 0]; 12];
        stream
            .write_all(&framebuffer_update(&[
                raw_rect_rgb(1, 0, 3, 1, &rest_a),
                raw_rect_rgb(0, 1, 4, 3, &rest_b),
            ]))
            .await
            .unwrap();
        loop {
            match read_client_msg(&mut stream, false).await {
                Ok(msg) => observed_server.lock().unwrap().push(msg),
                Err(err)
                    if err.kind() == std::io::ErrorKind::UnexpectedEof
                        || err.kind() == std::io::ErrorKind::ConnectionReset =>
                {
                    break;
                }
                Err(err) => panic!("mock RFB peer read failed: {err}"),
            }
        }
    });
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    cfg.wait_for_initial_frame_on_connect = false;
    let mut manager = RfbSessionManager::with_config(cfg);
    let info = manager.connect_direct("127.0.0.1", port, None).await.unwrap();
    let route = info.route.clone();
    assert!(!info.ready);
    // 1x1 rect then silence: never Ready; wait_for_initial_frame must time out.
    let started = tokio::time::Instant::now();
    let err = manager
        .wait_for_initial_frame(&route, Duration::from_millis(150))
        .await
        .unwrap_err();
    assert!(
        matches!(err, RemoteDriverError::Timeout { .. }),
        "expected Timeout for partial coverage, got {err:?}"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(120),
        "returned too early: {:?}",
        started.elapsed()
    );
    let session = manager.session_info(&route).await.unwrap();
    assert!(!session.ready);
    assert_eq!(session.phase, ConnectionPhase::Verifying);
    let click = RfbActionBatch::new(vec![RfbAction::Click {
        x: 3,
        y: 3,
        button: 1,
        count: 1,
    }]);
    let err = manager.execute_actions(&route, &click).await.unwrap_err();
    assert!(
        err.is_not_dispatched(),
        "partial frame must reject input until covered: {err:?}"
    );
    // Completing coverage flips Ready immediately (no quiet-window dependence).
    let ready_started = tokio::time::Instant::now();
    rest_tx.send(()).unwrap();
    wait_until("ready after full coverage", Duration::from_secs(2), || async {
        manager
            .session_info(&route)
            .await
            .is_some_and(|i| i.ready && i.phase == ConnectionPhase::Ready)
    })
    .await;
    assert!(
        ready_started.elapsed() < Duration::from_millis(800),
        "ready took {:?}",
        ready_started.elapsed()
    );
    let fb = manager.framebuffer(&route).await.unwrap();
    assert_eq!(fb.pixel_rgba(0, 0), Some([90, 0, 0, 255]));
    assert_eq!(fb.pixel_rgba(3, 0), Some([10, 0, 0, 255]));
    assert_eq!(fb.pixel_rgba(3, 3), Some([20, 0, 0, 255]));
    let res = manager
        .execute_actions(
            &route,
            &RfbActionBatch::new(vec![RfbAction::Move { x: 3, y: 3 }]),
        )
        .await
        .unwrap();
    assert_eq!(res.completed_steps, 1);
    manager.disconnect_all().await;
    join_server(server).await;
    let msgs = observed.lock().unwrap().clone();
    assert!(
        msgs.iter()
            .any(|m| matches!(m, ClientMsg::Pointer { x: 3, y: 3, .. })),
        "move after coverage must reach server: {msgs:?}"
    );
    let pointer_count = msgs
        .iter()
        .filter(|m| matches!(m, ClientMsg::Pointer { .. }))
        .count();
    assert_eq!(
        pointer_count, 1,
        "the rejected click must not reach the wire: {msgs:?}"
    );
}

#[tokio::test]
async fn rfb_r3_stalled_rect_body_does_not_block_initial_frame_timeout() {
    let (listener, port) = bind_loopback().await;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::Fbur {
                incremental: false, ..
            } => {}
            other => panic!("expected initial FBUR, got {other:?}"),
        }
        // Valid FramebufferUpdate header + raw rect header, then stall the body.
        stream
            .write_all(&framebuffer_update(&[rect_header(0, 0, 4, 4, 0)]))
            .await
            .unwrap();
        stream.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        let _ = stream.write_all(&vec![0u8; 4 * 4 * 4]).await;
        let _ = drain_until_eof(&mut stream, false).await;
    });
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_millis(200);
    let mut manager = RfbSessionManager::with_config(cfg);
    let started = tokio::time::Instant::now();
    let outer = tokio::time::timeout(
        Duration::from_millis(350),
        manager.connect_direct("127.0.0.1", port, None),
    )
    .await;
    let elapsed = started.elapsed();
    let inner = outer.expect("outer timeout fired: stalled rect body blocked the state lock");
    let err = inner.expect_err("stalled body must time out, not connect");
    assert!(
        matches!(err, RemoteDriverError::Timeout { .. }),
        "expected inner Timeout, got {err:?}"
    );
    assert!(elapsed < Duration::from_millis(350), "timeout took {elapsed:?}");
    assert_eq!(manager.session_count(), 0);
    assert_eq!(manager.password_store().len(), 0);
    join_server(server).await;
}

#[tokio::test]
async fn rfb_r4_qga_mixed_batch_preflights_and_never_erases_partial_side_effects() {
    let challenge = [0x66u8; 16];
    let (listener, port) = bind_loopback().await;
    let observed = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let server = tokio::spawn(server_rfb_peer(
        listener,
        Some(("12345678", challenge)),
        4,
        4,
        None,
        vec![[2, 3, 4]; 16],
        Arc::clone(&observed),
    ));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls_closure = Arc::clone(&calls);
    let transport: Arc<MockBridgeTransport> = MockBridgeTransport::new(move |host, req| {
        assert_eq!(host, "pve-host");
        assert_eq!(req["op"], json!("qga_clipboard_set"));
        assert_eq!(req["vmid"], json!(107));
        calls_closure.lock().unwrap().push(req.clone());
        let text_b64 = req["textB64"].as_str().unwrap_or("");
        let decoded = STANDARD.decode(text_b64).unwrap_or_default();
        if decoded == "中文".as_bytes() {
            Ok(json!({"ok": true, "mode": "qga_mshta"}))
        } else {
            Err(RemoteDriverError::ExecutionFailed(
                "guest confirmation marker KIKI_CLIP_OK missing".to_owned(),
            ))
        }
    });
    let dyn_transport: Arc<dyn SshBridgeTransport> = transport.clone();
    let bridge = Arc::new(PveQmpBridge::new(dyn_transport));
    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);
    let opener: PveBridgeOpener = Arc::new(move |_route, _timeout| {
        Box::pin(async move {
            let stream = TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|err| {
                    RemoteDriverError::Transport(format!("mock pve bridge connect failed: {err}"))
                })?;
            Ok((RfbStream::Tcp(stream), SecretString::new("12345678")))
        })
    });
    manager.set_pve_bridge_opener(opener);
    let info = manager.connect_pve("pve-host", 107).await.unwrap();
    let route = info.route.clone();
    manager.set_pve_guest_capabilities(
        &route,
        PveGuestCapabilities {
            vdagent_configured: false,
            vdagent_connected: false,
            qga_available: true,
            os_type: Some("windows".to_owned()),
            is_legacy_nt5: true,
        },
    );
    manager.set_pve_qmp_bridge(bridge);

    // 1) Whole-batch preflight: invalid trailing key rejects before any QGA write.
    let preflight_batch = RfbActionBatch::new(vec![
        RfbAction::ClipboardSet {
            text: "中文".to_owned(),
        },
        RfbAction::Key {
            keys: "NoSuchKey".to_owned(),
        },
    ]);
    let err = manager
        .execute_actions(&route, &preflight_batch)
        .await
        .unwrap_err();
    assert!(
        matches!(err, RemoteDriverError::InvalidArguments(_)),
        "expected InvalidArguments preflight rejection, got {err:?}"
    );
    assert!(err.is_not_dispatched());
    assert!(
        calls.lock().unwrap().is_empty(),
        "preflight rejection must not call QGA: {:?}",
        calls.lock().unwrap()
    );

    // 2) Partial side effects: step 1 writes the guest clipboard, step 2 fails
    //    with a guest confirmation error -> UnknownDelivery{completed_steps:1}.
    let partial_batch = RfbActionBatch::new(vec![
        RfbAction::ClipboardSet {
            text: "中文".to_owned(),
        },
        RfbAction::ClipboardSet {
            text: "café".to_owned(),
        },
    ]);
    let err = manager
        .execute_actions(&route, &partial_batch)
        .await
        .unwrap_err();
    match &err {
        RemoteDriverError::UnknownDelivery {
            completed_steps,
            replay_suppressed,
            ..
        } => {
            assert_eq!(*completed_steps, 1);
            assert!(*replay_suppressed);
        }
        other => panic!("expected UnknownDelivery after partial QGA side effect, got {other:?}"),
    }
    assert!(!err.is_not_dispatched());
    assert!(err.is_unknown_delivery());
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "one confirmed write plus one failed write"
    );
    assert_eq!(
        STANDARD
            .decode(calls.lock().unwrap()[0]["textB64"].as_str().unwrap())
            .unwrap(),
        "中文".as_bytes()
    );
    manager.disconnect_all().await;
    join_server(server).await;
    let msgs = observed.lock().unwrap().clone();
    assert!(!msgs.iter().any(|m| matches!(m, ClientMsg::CutText { .. })));
}

#[tokio::test]
async fn rfb_r4_qmp_batch_requires_executed_confirmation() {
    let transport: Arc<MockBridgeTransport> = MockBridgeTransport::new(|_host, req| {
        let vmid = req["vmid"].as_u64().unwrap_or(0);
        match vmid {
            201 => Ok(json!({})),
            202 => Ok(json!({"executed": 0})),
            203 => Ok(json!({"executed": "two"})),
            204 => Ok(json!({"executed": 2})),
            205 => Ok(json!({"executed": 0})),
            206 => Ok(json!({})),
            other => panic!("unexpected qmp_batch vmid {other}"),
        }
    });
    let dyn_transport: Arc<dyn SshBridgeTransport> = transport.clone();
    let bridge = PveQmpBridge::new(dyn_transport);
    let qmp_steps = vec![QmpStep::Qmp {
        execute: "query-status".to_owned(),
        arguments: None,
    }];
    let sleep_steps = vec![QmpStep::Sleep { ms: 5 }];
    // Non-empty QMP batch + `{}` (missing executed) -> Protocol error, never Ok(0).
    match bridge.qmp_batch("pve-host", 201, &qmp_steps).await.unwrap_err() {
        RemoteDriverError::Protocol(msg) => assert!(msg.contains("executed"), "msg: {msg}"),
        other => panic!("expected Protocol error for missing executed, got {other:?}"),
    }
    // Confirmed count does not match the QMP instructions sent.
    match bridge.qmp_batch("pve-host", 202, &qmp_steps).await.unwrap_err() {
        RemoteDriverError::Protocol(msg) => assert!(msg.contains("mismatch"), "msg: {msg}"),
        other => panic!("expected Protocol mismatch, got {other:?}"),
    }
    // Non-integer executed is rejected too.
    match bridge.qmp_batch("pve-host", 203, &qmp_steps).await.unwrap_err() {
        RemoteDriverError::Protocol(msg) => {
            assert!(msg.contains("unsigned integer"), "msg: {msg}");
        }
        other => panic!("expected Protocol type error, got {other:?}"),
    }
    match bridge.qmp_batch("pve-host", 204, &qmp_steps).await.unwrap_err() {
        RemoteDriverError::Protocol(msg) => assert!(msg.contains("mismatch"), "msg: {msg}"),
        other => panic!("expected Protocol mismatch for over-count, got {other:?}"),
    }
    // Sleep-only batch: expected QMP count 0 matches an explicit executed:0.
    let res = bridge.qmp_batch("pve-host", 205, &sleep_steps).await.unwrap();
    assert_eq!(res.executed, 0);
    // ...but a sleep-only batch with `{}` still lacks the confirmation field.
    match bridge.qmp_batch("pve-host", 206, &sleep_steps).await.unwrap_err() {
        RemoteDriverError::Protocol(msg) => assert!(msg.contains("executed"), "msg: {msg}"),
        other => panic!("expected Protocol error for sleep-only missing executed, got {other:?}"),
    }
    // Empty batch returns Ok(0) without touching the transport.
    let before = transport.calls().len();
    assert_eq!(
        bridge.qmp_batch("pve-host", 299, &[]).await.unwrap().executed,
        0
    );
    assert_eq!(transport.calls().len(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rfb_r3_r4_qga_mixed_batch_preserves_geometry_rev_and_stops_move_after_resize() {
    let (listener, port) = bind_loopback().await;
    let observed = Arc::new(Mutex::new(Vec::<ClientMsg>::new()));
    let observed_server = Arc::clone(&observed);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = server_handshake_no_auth(&mut stream, 4, 4, "QEMU").await;
        match read_client_msg(&mut stream, false).await.unwrap() {
            ClientMsg::Fbur {
                incremental: false, ..
            } => {}
            other => panic!("expected initial FBUR, got {other:?}"),
        }
        let pixels: Vec<[u8; 3]> = vec![[9; 3]; 16];
        stream
            .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 4, 4, &pixels)]))
            .await
            .unwrap();
        // First Move lands on 4x4; immediately resize to 2x2 with NO new pixels.
        let first = read_client_msg(&mut stream, false).await.unwrap();
        observed_server.lock().unwrap().push(first);
        stream
            .write_all(&framebuffer_update(&[rect_header(0, 0, 2, 2, -223)]))
            .await
            .unwrap();
        // Record any further client messages until EOF/reset.
        loop {
            match read_client_msg(&mut stream, false).await {
                Ok(msg) => observed_server.lock().unwrap().push(msg),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    break;
                }
                Err(err) => panic!("mock RFB peer read failed: {err}"),
            }
        }
    });

    let qga_calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let qga_calls_cb = Arc::clone(&qga_calls);
    let transport: Arc<MockBridgeTransport> = MockBridgeTransport::new(move |host, req| {
        assert_eq!(host, "pve-host");
        assert_eq!(req["op"], json!("qga_clipboard_set"));
        assert_eq!(req["vmid"], json!(109));
        qga_calls_cb.lock().unwrap().push(req.clone());
        // Simulate real QGA roundtrip latency so the DesktopSize 2x2 update has
        // already been processed before the trailing Move executes.
        std::thread::sleep(Duration::from_millis(120));
        Ok(json!({"ok": true, "mode": "qga_mshta"}))
    });
    let dyn_transport: Arc<dyn SshBridgeTransport> = transport.clone();
    let bridge = Arc::new(PveQmpBridge::new(dyn_transport));

    let mut cfg = RfbSessionConfig::default();
    cfg.timing = RfbTiming::instant();
    cfg.initial_frame_timeout = Duration::from_secs(3);
    let mut manager = RfbSessionManager::with_config(cfg);
    let opener: PveBridgeOpener = Arc::new(move |_route, _timeout| {
        Box::pin(async move {
            let stream = TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|err| RemoteDriverError::Transport(err.to_string()))?;
            Ok((RfbStream::Tcp(stream), SecretString::new("unused00")))
        })
    });
    manager.set_pve_bridge_opener(opener);
    let info = manager.connect_pve("pve-host", 109).await.unwrap();
    let route = info.route.clone();
    assert!(info.ready);
    manager.set_pve_guest_capabilities(
        &route,
        PveGuestCapabilities {
            vdagent_configured: false,
            vdagent_connected: false,
            qga_available: true,
            os_type: Some("windows".to_owned()),
            is_legacy_nt5: true,
        },
    );
    manager.set_pve_qmp_bridge(bridge);

    let batch = RfbActionBatch::new(vec![
        RfbAction::Move { x: 1, y: 1 },
        RfbAction::ClipboardSet {
            text: "你好".to_owned(),
        },
        RfbAction::Move { x: 3, y: 3 },
    ]);
    let err = manager.execute_actions(&route, &batch).await.unwrap_err();
    match &err {
        RemoteDriverError::UnknownDelivery {
            completed_steps,
            replay_suppressed,
            ..
        } => {
            assert_eq!(
                *completed_steps, 2,
                "Move(1,1) + QGA ClipboardSet completed; trailing Move(3,3) must stop on stale geometry"
            );
            assert!(*replay_suppressed);
        }
        other => panic!("expected UnknownDelivery after mid-batch resize across QGA, got {other:?}"),
    }
    assert!(!err.is_not_dispatched());
    assert!(err.is_unknown_delivery());
    assert_eq!(qga_calls.lock().unwrap().len(), 1);
    assert_eq!(
        STANDARD
            .decode(qga_calls.lock().unwrap()[0]["textB64"].as_str().unwrap())
            .unwrap(),
        "你好".as_bytes()
    );

    manager.disconnect_all().await;
    join_server(server).await;

    let pointers: Vec<_> = observed
        .lock()
        .unwrap()
        .iter()
        .filter(|m| matches!(m, ClientMsg::Pointer { .. }))
        .cloned()
        .collect();
    assert_eq!(
        pointers.len(),
        1,
        "trailing Move(3,3) after DesktopSize 2x2 must send 0 pointer bytes, got: {pointers:?}"
    );
}

#[tokio::test]
async fn rfb_r1_initial_frame_followed_by_immediate_eof_leaves_zero_sessions() {
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    // Case A: 4x4 RAW full initial frame immediately followed by TCP EOF.
    {
        let challenge = [0x51u8; 16];
        let (listener, port) = bind_loopback().await;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = server_handshake_vnc_auth(&mut stream, 4, 4, "raw-eof", &challenge, "pass1234")
                .await;
            let _ = read_client_msg(&mut stream, false).await.unwrap();
            let pixels = vec![[11u8, 22, 33]; 16];
            stream
                .write_all(&framebuffer_update(&[raw_rect_rgb(0, 0, 4, 4, &pixels)]))
                .await
                .unwrap();
            stream.flush().await.unwrap();
            // Immediately close socket without waiting for any user input.
            drop(stream);
        });
        let mut cfg = RfbSessionConfig::default();
        cfg.initial_frame_timeout = Duration::from_secs(3);
        let mut manager = RfbSessionManager::with_config(cfg);
        let _ = manager
            .connect_direct("127.0.0.1", port, Some(SecretString::new("pass1234")))
            .await;
        join_server(server).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            manager.session_count(),
            0,
            "4x4 RAW initial frame + immediate EOF must not leave a dead session slot"
        );
        assert!(manager.active_routes().is_empty());
        assert_eq!(manager.password_store().len(), 0);
    }

    // Case B: 1024x768 Zlib full initial frame immediately followed by TCP EOF.
    {
        let challenge = [0x52u8; 16];
        let (listener, port) = bind_loopback().await;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = server_handshake_vnc_auth(
                &mut stream,
                1024,
                768,
                "zlib-eof",
                &challenge,
                "pass5678",
            )
            .await;
            let _ = read_client_msg(&mut stream, false).await.unwrap();
            let raw_bgra = vec![0x42u8; 1024 * 768 * 4];
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(&raw_bgra).unwrap();
            let compressed = enc.finish().unwrap();
            let mut rect = rect_header(0, 0, 1024, 768, 6);
            rect.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
            rect.extend_from_slice(&compressed);
            stream.write_all(&framebuffer_update(&[rect])).await.unwrap();
            stream.flush().await.unwrap();
            drop(stream);
        });
        let mut cfg = RfbSessionConfig::default();
        cfg.initial_frame_timeout = Duration::from_secs(3);
        let mut manager = RfbSessionManager::with_config(cfg);
        let _ = manager
            .connect_direct("127.0.0.1", port, Some(SecretString::new("pass5678")))
            .await;
        join_server(server).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            manager.session_count(),
            0,
            "1024x768 Zlib initial frame + immediate EOF must not leave a dead session slot"
        );
        assert!(manager.active_routes().is_empty());
        assert_eq!(manager.password_store().len(), 0);
    }
}
