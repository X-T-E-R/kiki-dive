//! Wave D R1 contract tests proving real end-to-end fixes for:
//! - D03: RFB `DesktopSize(-223)` resolution changes rebind active consumers over
//!   `DeviceRuntime -> DeviceIpcServer -> DeviceIpcClient::subscribe_screen`,
//!   delivering `ScreenEvent::Meta` + a clean new-geometry `FULL_FRAME` and smoothly
//!   resuming incremental `RectV1` updates (while still rejecting same-rev drift).
//! - D04: Slow `RectV1` consumer overflow triggers a persistent `resync_epoch` so
//!   the same single consumer independently recovers a `FULL_FRAME` and resumes
//!   incremental chaining without any other subscriber joining.

#![cfg(feature = "all-devices")]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cua_contract::Rect;
use cua_devices::adapters::RfbPveDeviceAdapter;
use cua_devices::{
    Binding, ControlState, DeviceIpcClient, DeviceIpcServer, DeviceKind, DeviceRuntime,
    DeviceStore, FrameEncoding, LifecycleOp, LifecycleRequest, LifecycleStatus, MediaKind,
    ObserveOptions, SavedDeviceRecord, ScreenEvent, ScreenFrameHeader, ScreenFramePacket,
    ScreenHub, ScreenOffer, TargetEndpoint, TargetGeometry, TomlConfigDeviceStore,
    UnifiedDomainArbiter, generation_to_wire_epoch, media_flags,
};
use cua_devices_remote::rfb::{apply_dirty_rect_packet, unpack_dirty_rect_frame};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const ENC_RAW: i32 = 0;
const ENC_DESKTOP_SIZE: i32 = -223;

fn test_ipc_endpoint(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let _ = dir;
        std::path::PathBuf::from(format!(
            r"\\.\pipe\kiki-dive-wave-d-r1-{name}-{}",
            Uuid::new_v4().simple()
        ))
    }
    #[cfg(not(windows))]
    {
        dir.join(format!("{name}.sock"))
    }
}

fn fill_rgba(w: u16, h: u16, bg: [u8; 4]) -> Vec<u8> {
    let mut buf = vec![0u8; usize::from(w) * usize::from(h) * 4];
    for px in buf.chunks_exact_mut(4) {
        px.copy_from_slice(&bg);
    }
    buf
}

fn set_pixel(buf: &mut [u8], w: u16, x: u16, y: u16, rgba: [u8; 4]) {
    let off = (usize::from(y) * usize::from(w) + usize::from(x)) * 4;
    buf[off..off + 4].copy_from_slice(&rgba);
}

fn encode_fbu_raw(x: u16, y: u16, w: u16, h: u16, pixels: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 12 + pixels.len());
    out.push(0u8); // FramebufferUpdate
    out.push(0u8); // padding
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&x.to_be_bytes());
    out.extend_from_slice(&y.to_be_bytes());
    out.extend_from_slice(&w.to_be_bytes());
    out.extend_from_slice(&h.to_be_bytes());
    out.extend_from_slice(&ENC_RAW.to_be_bytes());
    out.extend_from_slice(pixels);
    out
}

fn encode_fbu_desktop_size_only(w: u16, h: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 12);
    out.push(0u8); // FramebufferUpdate
    out.push(0u8);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&w.to_be_bytes());
    out.extend_from_slice(&h.to_be_bytes());
    out.extend_from_slice(&ENC_DESKTOP_SIZE.to_be_bytes());
    out
}

fn encode_fbu_desktop_size_with_raw(w: u16, h: u16, pixels: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 24 + pixels.len());
    out.push(0u8); // FramebufferUpdate
    out.push(0u8);
    out.extend_from_slice(&2u16.to_be_bytes());
    // Rect 1: DesktopSize(-223)
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&w.to_be_bytes());
    out.extend_from_slice(&h.to_be_bytes());
    out.extend_from_slice(&ENC_DESKTOP_SIZE.to_be_bytes());
    // Rect 2: full Raw pixels
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&w.to_be_bytes());
    out.extend_from_slice(&h.to_be_bytes());
    out.extend_from_slice(&ENC_RAW.to_be_bytes());
    out.extend_from_slice(pixels);
    out
}

async fn rfb_server_handshake(
    sock: &mut tokio::net::TcpStream,
    init_w: u16,
    init_h: u16,
    name: &[u8],
) -> bool {
    if sock.write_all(b"RFB 003.008\n").await.is_err() {
        return false;
    }
    let mut client_ver = [0u8; 12];
    if sock.read_exact(&mut client_ver).await.is_err() {
        return false;
    }
    if sock.write_all(&[1u8, 1u8]).await.is_err() {
        return false;
    }
    let mut chosen = [0u8; 1];
    if sock.read_exact(&mut chosen).await.is_err() {
        return false;
    }
    if sock.write_all(&0u32.to_be_bytes()).await.is_err() {
        return false;
    }
    let mut client_init = [0u8; 1];
    if sock.read_exact(&mut client_init).await.is_err() {
        return false;
    }
    let mut init = Vec::new();
    init.extend_from_slice(&init_w.to_be_bytes());
    init.extend_from_slice(&init_h.to_be_bytes());
    // 32bpp RGBA8888 little-endian (R@0, G@8, B@16)
    init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0]);
    init.extend_from_slice(&(name.len() as u32).to_be_bytes());
    init.extend_from_slice(name);
    sock.write_all(&init).await.is_ok()
}

/// Read the next `FramebufferUpdateRequest` from a split TCP read half, consuming
/// other client control messages (`SetPixelFormat`, `SetEncodings`, etc.).
/// Returns `(incremental, w, h)`.
async fn read_next_fbu_request(
    rd: &mut tokio::net::tcp::OwnedReadHalf,
    stop: &CancellationToken,
) -> Option<(bool, u16, u16)> {
    let mut msg_type = [0u8; 1];
    loop {
        let res = tokio::select! {
            _ = stop.cancelled() => return None,
            r = rd.read_exact(&mut msg_type) => r,
        };
        if res.is_err() {
            return None;
        }
        match msg_type[0] {
            0 => {
                let mut buf = [0u8; 19];
                rd.read_exact(&mut buf).await.ok()?;
            }
            2 => {
                let mut hdr = [0u8; 3];
                rd.read_exact(&mut hdr).await.ok()?;
                let count = u16::from_be_bytes([hdr[1], hdr[2]]) as usize;
                let mut enc = vec![0u8; count * 4];
                rd.read_exact(&mut enc).await.ok()?;
            }
            3 => {
                let mut req = [0u8; 9];
                rd.read_exact(&mut req).await.ok()?;
                let incremental = req[0] != 0;
                let w = u16::from_be_bytes([req[5], req[6]]);
                let h = u16::from_be_bytes([req[7], req[8]]);
                return Some((incremental, w, h));
            }
            4 => {
                let mut buf = [0u8; 7];
                rd.read_exact(&mut buf).await.ok()?;
            }
            5 => {
                let mut buf = [0u8; 5];
                rd.read_exact(&mut buf).await.ok()?;
            }
            6 => {
                let mut hdr = [0u8; 7];
                rd.read_exact(&mut hdr).await.ok()?;
                let len = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]) as usize;
                let mut body = vec![0u8; len];
                rd.read_exact(&mut body).await.ok()?;
            }
            _ => return None,
        }
    }
}

#[tokio::test]
async fn d03_desktop_size_resize_delivers_meta_new_full_frame_and_resumes_incremental_over_ipc() {
    // Authoritative server canvases for the three geometries:
    // 1) 8x6 initial + 1x1 incremental at (2, 3)
    // 2) standalone DesktopSize(-223) 9x7 -> 9x7 full + 1x1 incremental at (4, 5)
    // 3) combined DesktopSize(-223) + Raw 10x8 -> 1x1 incremental at (6, 7)
    let fb_8x6_init = fill_rgba(8, 6, [10, 20, 30, 255]);
    let mut fb_9x7_init = fill_rgba(9, 7, [40, 80, 120, 255]);
    set_pixel(&mut fb_9x7_init, 9, 8, 6, [250, 10, 20, 255]);
    let mut fb_10x8_init = fill_rgba(10, 8, [70, 30, 90, 255]);
    set_pixel(&mut fb_10x8_init, 10, 9, 7, [15, 240, 200, 255]);

    let fb_8x6_expected_after_delta = {
        let mut c = fb_8x6_init.clone();
        set_pixel(&mut c, 8, 2, 3, [200, 100, 50, 255]);
        c
    };
    let fb_9x7_expected_initial = fb_9x7_init.clone();
    let fb_9x7_expected_after_delta = {
        let mut c = fb_9x7_init.clone();
        set_pixel(&mut c, 9, 4, 5, [11, 222, 33, 255]);
        c
    };
    let fb_10x8_expected_initial = fb_10x8_init.clone();
    let fb_10x8_expected_after_delta = {
        let mut c = fb_10x8_init.clone();
        set_pixel(&mut c, 10, 6, 7, [99, 88, 77, 255]);
        c
    };

    enum ServerCmd {
        Delta { x: u16, y: u16, rgba: [u8; 4] },
        StandaloneDesktopSize { w: u16, h: u16, next_fb: Vec<u8> },
        CombinedDesktopSizeAndRaw { w: u16, h: u16, next_fb: Vec<u8> },
    }
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ServerCmd>();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind rfb");
    let port = listener.local_addr().unwrap().port();
    let stop = CancellationToken::new();
    let stop_srv = stop.clone();
    let resize_full_req_dims = Arc::new(Mutex::new(None::<(bool, u16, u16)>));
    let resize_full_req_dims_srv = Arc::clone(&resize_full_req_dims);

    tokio::spawn(async move {
        let Ok((mut sock, _)) = (tokio::select! {
            _ = stop_srv.cancelled() => return,
            r = listener.accept() => r,
        }) else {
            return;
        };
        if !rfb_server_handshake(&mut sock, 8, 6, b"D03-Resize-RFB").await {
            return;
        }
        let (mut rd, mut wr) = sock.into_split();
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<(bool, u16, u16)>();
        let stop_rd = stop_srv.clone();
        tokio::spawn(async move {
            while let Some(req) = read_next_fbu_request(&mut rd, &stop_rd).await {
                if req_tx.send(req).is_err() {
                    break;
                }
            }
        });

        let mut cur_w: u16 = 8;
        let mut cur_h: u16 = 6;
        let mut cur_fb = fb_8x6_init;
        let mut pending_inc = false;
        let mut awaiting_post_resize_full = false;

        loop {
            tokio::select! {
                biased;
                _ = stop_srv.cancelled() => break,
                req = req_rx.recv() => {
                    let Some((inc, w, h)) = req else { break };
                    if awaiting_post_resize_full {
                        *resize_full_req_dims_srv.lock() = Some((inc, w, h));
                        awaiting_post_resize_full = false;
                    }
                    if !inc {
                        pending_inc = false;
                        if wr.write_all(&encode_fbu_raw(0, 0, cur_w, cur_h, &cur_fb)).await.is_err() {
                            break;
                        }
                    } else {
                        pending_inc = true;
                    }
                }
                cmd = cmd_rx.recv(), if pending_inc => {
                    let Some(cmd) = cmd else { break };
                    pending_inc = false;
                    match cmd {
                        ServerCmd::Delta { x, y, rgba } => {
                            set_pixel(&mut cur_fb, cur_w, x, y, rgba);
                            if wr.write_all(&encode_fbu_raw(x, y, 1, 1, &rgba)).await.is_err() {
                                break;
                            }
                        }
                        ServerCmd::StandaloneDesktopSize { w, h, next_fb } => {
                            cur_w = w;
                            cur_h = h;
                            cur_fb = next_fb;
                            awaiting_post_resize_full = true;
                            if wr.write_all(&encode_fbu_desktop_size_only(w, h)).await.is_err() {
                                break;
                            }
                        }
                        ServerCmd::CombinedDesktopSizeAndRaw { w, h, next_fb } => {
                            cur_w = w;
                            cur_h = h;
                            cur_fb = next_fb;
                            if wr.write_all(&encode_fbu_desktop_size_with_raw(w, h, &cur_fb)).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(TomlConfigDeviceStore::for_config_path(
        dir.path().join("devices.toml"),
    ));
    let target_key = format!("vnc:127.0.0.1:{port}");
    store
        .upsert_device(SavedDeviceRecord {
            key: target_key.clone(),
            table_key: None,
            kind: DeviceKind::VncDesktop,
            label: "D03 Resize RFB".to_owned(),
            serial: None,
            provider: Some("vnc".to_owned()),
            resource_id: Some(target_key.clone()),
            endpoints: vec![TargetEndpoint {
                kind: "vnc".to_owned(),
                address: format!("127.0.0.1:{port}"),
                ssh_host: None,
                route_id: Some(target_key.clone()),
            }],
            metadata: BTreeMap::new(),
        })
        .expect("save vnc target");

    let runtime = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(UnifiedDomainArbiter::new()),
        Arc::clone(&store) as Arc<dyn DeviceStore>,
    );
    runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(
        Arc::clone(&store) as Arc<dyn DeviceStore>,
    )));

    let endpoint = test_ipc_endpoint(dir.path(), "d03-resize");
    let ipc_cancel = CancellationToken::new();
    let server = DeviceIpcServer::new(endpoint.clone(), Arc::clone(&runtime), ipc_cancel.clone());
    let server_task = server.spawn().expect("spawn DeviceIpcServer");

    let client = DeviceIpcClient::new(endpoint);
    let _ack = client
        .handshake("d03-test-client", vec!["remote.rfb_pve.v1".to_owned()])
        .await
        .expect("handshake");

    let conn = client
        .lifecycle(LifecycleRequest {
            target: target_key.clone(),
            op: LifecycleOp::Connect,
            owner: "agent-d03".to_owned(),
            call_id: "d03-connect".to_owned(),
            scope: "default".to_owned(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(5_000),
        })
        .await
        .expect("connect");
    assert_eq!(conn.status, LifecycleStatus::Ready);

    let obs = client
        .observe(
            &target_key,
            ObserveOptions {
                passive: true,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
        )
        .await
        .expect("observe");
    assert_eq!((obs.width, obs.height), (8, 6));

    let (ready, mut rx) = client
        .subscribe_screen(
            obs.frame_ref.binding.clone(),
            ScreenOffer {
                offers: vec![MediaKind::RectV1],
                fps: Some(30),
                max_edge: None,
                max_buffered_frames: 16,
                ..ScreenOffer::default()
            },
        )
        .await
        .expect("subscribe_screen RectV1");
    assert_eq!(ready.actual_codec, MediaKind::RectV1);

    let mut canvas = Vec::new();
    let mut cw = 0u16;
    let mut ch = 0u16;

    // 1) Initial 8x6 FULL_FRAME
    let f1 = tokio::time::timeout(Duration::from_secs(3), async {
        match rx.recv().await {
            Some(ScreenEvent::Frame(p)) => p,
            other => panic!("expected initial 8x6 Frame, got {other:?}"),
        }
    })
    .await
    .expect("timeout initial 8x6 full frame");
    assert!(f1.header.is_full_frame(), "first 8x6 frame must be FULL_FRAME");
    assert_eq!(f1.header.geometry_rev, 1);
    let u1 = unpack_dirty_rect_frame(&f1.payload).expect("unpack 8x6 full");
    assert_eq!((u1.fb_width, u1.fb_height), (8, 6));
    apply_dirty_rect_packet(&mut canvas, &mut cw, &mut ch, &u1).expect("apply 8x6 full");

    // 2) Trigger 8x6 1x1 incremental update
    cmd_tx
        .send(ServerCmd::Delta {
            x: 2,
            y: 3,
            rgba: [200, 100, 50, 255],
        })
        .unwrap();
    let f2 = tokio::time::timeout(Duration::from_secs(3), async {
        match rx.recv().await {
            Some(ScreenEvent::Frame(p)) => p,
            other => panic!("expected 8x6 incremental Frame, got {other:?}"),
        }
    })
    .await
    .expect("timeout 8x6 incremental");
    assert!(!f2.header.is_full_frame(), "8x6 1x1 update must be incremental");
    assert_eq!(f2.header.base_seq, f1.header.seq);
    assert_eq!(f2.header.geometry_rev, 1);
    let u2 = unpack_dirty_rect_frame(&f2.payload).expect("unpack 8x6 delta");
    apply_dirty_rect_packet(&mut canvas, &mut cw, &mut ch, &u2).expect("apply 8x6 delta");
    assert_eq!(canvas, fb_8x6_expected_after_delta);

    // 3) Trigger standalone DesktopSize(-223) 9x7 -> reliable ScreenEvent::Meta(9x7, rev=2)
    cmd_tx
        .send(ServerCmd::StandaloneDesktopSize {
            w: 9,
            h: 7,
            next_fb: fb_9x7_init,
        })
        .unwrap();
    let meta_9x7 = tokio::time::timeout(Duration::from_secs(3), async {
        match rx.recv().await {
            Some(ScreenEvent::Meta(m)) => m,
            other => panic!("expected ScreenEvent::Meta(9x7) after DesktopSize, got {other:?}"),
        }
    })
    .await
    .expect("timeout Meta(9x7)");
    assert_eq!(meta_9x7.source_px, (9, 7));
    assert_eq!(meta_9x7.geometry_rev, 2);
    assert_eq!(meta_9x7.codec, MediaKind::RectV1);

    // Verify adapter issued non-incremental 9x7 request after standalone DesktopSize(-223)
    assert_eq!(
        *resize_full_req_dims.lock(),
        Some((false, 9, 7)),
        "adapter must request non-incremental 9x7 update after standalone DesktopSize"
    );

    // 4) Very first visible frame after Meta(9x7) MUST be 9x7 FULL_FRAME (zero 8x6 leakage)
    let f3 = tokio::time::timeout(Duration::from_secs(3), async {
        match rx.recv().await {
            Some(ScreenEvent::Frame(p)) => p,
            other => panic!("expected 9x7 FULL_FRAME after Meta, got {other:?}"),
        }
    })
    .await
    .expect("timeout 9x7 full frame");
    assert!(f3.header.is_full_frame(), "first 9x7 frame must be FULL_FRAME");
    assert_eq!(f3.header.geometry_rev, 2);
    let u3 = unpack_dirty_rect_frame(&f3.payload).expect("unpack 9x7 full");
    assert_eq!((u3.fb_width, u3.fb_height), (9, 7));
    apply_dirty_rect_packet(&mut canvas, &mut cw, &mut ch, &u3).expect("apply 9x7 full");
    assert_eq!((cw, ch), (9, 7));
    assert_eq!(canvas, fb_9x7_expected_initial);

    // 5) Trigger 9x7 1x1 incremental update -> chains cleanly onto f3.header.seq
    cmd_tx
        .send(ServerCmd::Delta {
            x: 4,
            y: 5,
            rgba: [11, 222, 33, 255],
        })
        .unwrap();
    let f4 = tokio::time::timeout(Duration::from_secs(3), async {
        match rx.recv().await {
            Some(ScreenEvent::Frame(p)) => p,
            other => panic!("expected 9x7 incremental Frame, got {other:?}"),
        }
    })
    .await
    .expect("timeout 9x7 incremental");
    assert!(!f4.header.is_full_frame(), "9x7 1x1 update must resume incremental");
    assert_eq!(f4.header.base_seq, f3.header.seq);
    assert_eq!(f4.header.geometry_rev, 2);
    let u4 = unpack_dirty_rect_frame(&f4.payload).expect("unpack 9x7 delta");
    apply_dirty_rect_packet(&mut canvas, &mut cw, &mut ch, &u4).expect("apply 9x7 delta");
    assert_eq!(canvas, fb_9x7_expected_after_delta);

    // 6) Trigger combined DesktopSize(-223) + Raw 10x8 -> Meta(10x8, rev=3) + 10x8 FULL_FRAME
    cmd_tx
        .send(ServerCmd::CombinedDesktopSizeAndRaw {
            w: 10,
            h: 8,
            next_fb: fb_10x8_init,
        })
        .unwrap();
    let meta_10x8 = tokio::time::timeout(Duration::from_secs(3), async {
        match rx.recv().await {
            Some(ScreenEvent::Meta(m)) => m,
            other => panic!("expected ScreenEvent::Meta(10x8), got {other:?}"),
        }
    })
    .await
    .expect("timeout Meta(10x8)");
    assert_eq!(meta_10x8.source_px, (10, 8));
    assert_eq!(meta_10x8.geometry_rev, 3);

    let f5 = tokio::time::timeout(Duration::from_secs(3), async {
        match rx.recv().await {
            Some(ScreenEvent::Frame(p)) => p,
            other => panic!("expected 10x8 FULL_FRAME, got {other:?}"),
        }
    })
    .await
    .expect("timeout 10x8 full frame");
    assert!(f5.header.is_full_frame());
    assert_eq!(f5.header.geometry_rev, 3);
    let u5 = unpack_dirty_rect_frame(&f5.payload).expect("unpack 10x8 full");
    apply_dirty_rect_packet(&mut canvas, &mut cw, &mut ch, &u5).expect("apply 10x8 full");
    assert_eq!((cw, ch), (10, 8));
    assert_eq!(canvas, fb_10x8_expected_initial);

    cmd_tx
        .send(ServerCmd::Delta {
            x: 6,
            y: 7,
            rgba: [99, 88, 77, 255],
        })
        .unwrap();
    let f6 = tokio::time::timeout(Duration::from_secs(3), async {
        match rx.recv().await {
            Some(ScreenEvent::Frame(p)) => p,
            other => panic!("expected 10x8 incremental Frame, got {other:?}"),
        }
    })
    .await
    .expect("timeout 10x8 incremental");
    assert!(!f6.header.is_full_frame());
    assert_eq!(f6.header.base_seq, f5.header.seq);
    assert_eq!(f6.header.geometry_rev, 3);
    let u6 = unpack_dirty_rect_frame(&f6.payload).expect("unpack 10x8 delta");
    apply_dirty_rect_packet(&mut canvas, &mut cw, &mut ch, &u6).expect("apply 10x8 delta");
    assert_eq!(canvas, fb_10x8_expected_after_delta);

    drop(rx);
    ipc_cancel.cancel();
    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
}

#[test]
fn d03_same_rev_geometry_drift_remains_strictly_rejected() {
    let hub = Arc::new(ScreenHub::new());
    let g1 = TargetGeometry {
        rev: 1,
        source_px: (8, 6),
        logical_px: (8, 6),
        origin_px: (0, 0),
        crop: None,
        content_rect: Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 6,
        },
        dpi: 1.0,
        rotation: 0,
        display_id: None,
    };
    let sub = hub
        .subscribe(
            Binding {
                runtime_instance: Uuid::new_v4(),
                key: "vnc:drift".to_owned(),
                connection_generation: 1,
                geometry_rev: 1,
            },
            &ScreenOffer {
                offers: vec![MediaKind::RectV1],
                ..ScreenOffer::default()
            },
            &[MediaKind::RectV1],
            Some(g1.clone()),
            ControlState::default(),
        )
        .expect("subscribe");

    let mut drifted = g1.clone();
    drifted.dpi = 1.5;
    // Same geometry_rev (1 == 1): rebind MUST NOT accept same-rev drift.
    assert_eq!(
        hub.rebind_geometry_for_generation("vnc:drift", 1, &drifted),
        0
    );
    let cap = hub.begin_capture("vnc:drift");
    hub.publish_frame_for_generation_with_capture(
        "vnc:drift",
        1,
        cap,
        Some(&drifted),
        ScreenFramePacket {
            header: ScreenFrameHeader::new(
                MediaKind::RectV1,
                media_flags::FULL_FRAME,
                generation_to_wire_epoch(1),
                1,
                1,
                0,
                1000,
            ),
            payload: Arc::from(vec![1u8, 2, 3]),
        },
    );
    assert!(
        sub.try_recv().is_none(),
        "same-rev DPI/crop drifted frame must remain strictly rejected"
    );
}

#[tokio::test]
async fn d04_slow_rect_consumer_overflow_recovers_independently_without_new_subscriber() {
    let width: u16 = 16;
    let height: u16 = 12;
    let server_fb = Arc::new(Mutex::new(fill_rgba(width, height, [30, 40, 50, 255])));
    let non_incremental_requests = Arc::new(AtomicUsize::new(0));

    enum Cmd {
        Delta { x: u16, y: u16, rgba: [u8; 4] },
    }
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Cmd>();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind rfb");
    let port = listener.local_addr().unwrap().port();
    let stop = CancellationToken::new();
    let stop_srv = stop.clone();
    let fb_srv = Arc::clone(&server_fb);
    let full_req_cnt = Arc::clone(&non_incremental_requests);

    tokio::spawn(async move {
        let Ok((mut sock, _)) = (tokio::select! {
            _ = stop_srv.cancelled() => return,
            r = listener.accept() => r,
        }) else {
            return;
        };
        if !rfb_server_handshake(&mut sock, width, height, b"D04-SlowSub-RFB").await {
            return;
        }
        let (mut rd, mut wr) = sock.into_split();
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<(bool, u16, u16)>();
        let stop_rd = stop_srv.clone();
        tokio::spawn(async move {
            while let Some(req) = read_next_fbu_request(&mut rd, &stop_rd).await {
                if req_tx.send(req).is_err() {
                    break;
                }
            }
        });

        let mut pending_inc = false;
        loop {
            tokio::select! {
                biased;
                _ = stop_srv.cancelled() => break,
                req = req_rx.recv() => {
                    let Some((incremental, _, _)) = req else { break };
                    if !incremental {
                        pending_inc = false;
                        full_req_cnt.fetch_add(1, Ordering::SeqCst);
                        let snap = fb_srv.lock().clone();
                        if wr
                            .write_all(&encode_fbu_raw(0, 0, width, height, &snap))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else {
                        pending_inc = true;
                    }
                }
                cmd = cmd_rx.recv(), if pending_inc => {
                    let Some(Cmd::Delta { x, y, rgba }) = cmd else {
                        break;
                    };
                    pending_inc = false;
                    set_pixel(&mut fb_srv.lock(), width, x, y, rgba);
                    if wr
                        .write_all(&encode_fbu_raw(x, y, 1, 1, &rgba))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(TomlConfigDeviceStore::for_config_path(
        dir.path().join("devices.toml"),
    ));
    let target_key = format!("vnc:127.0.0.1:{port}");
    store
        .upsert_device(SavedDeviceRecord {
            key: target_key.clone(),
            table_key: None,
            kind: DeviceKind::VncDesktop,
            label: "D04 Slow Consumer RFB".to_owned(),
            serial: None,
            provider: Some("vnc".to_owned()),
            resource_id: Some(target_key.clone()),
            endpoints: vec![TargetEndpoint {
                kind: "vnc".to_owned(),
                address: format!("127.0.0.1:{port}"),
                ssh_host: None,
                route_id: Some(target_key.clone()),
            }],
            metadata: BTreeMap::new(),
        })
        .expect("save vnc target");

    let runtime = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(UnifiedDomainArbiter::new()),
        Arc::clone(&store) as Arc<dyn DeviceStore>,
    );
    runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(
        Arc::clone(&store) as Arc<dyn DeviceStore>,
    )));

    let conn = runtime
        .lifecycle(
            LifecycleRequest {
                target: target_key.clone(),
                op: LifecycleOp::Connect,
                owner: "agent-d04".to_owned(),
                call_id: "d04-connect".to_owned(),
                scope: "default".to_owned(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(5_000),
            },
            CancellationToken::new(),
        )
        .await
        .expect("connect");
    assert_eq!(conn.status, LifecycleStatus::Ready);

    let obs = runtime
        .observe(
            &target_key,
            ObserveOptions {
                passive: true,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("observe");

    // Open ONE single RectV1 subscriber with a 4-frame queue.
    let sub = runtime
        .subscribe(
            obs.frame_ref.binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::RectV1],
                fps: Some(60),
                max_edge: None,
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("subscribe");
    assert_eq!(sub.ready().actual_codec, MediaKind::RectV1);
    assert_eq!(runtime.screen_hub().subscriber_count(&target_key), 1);

    // 1) Read initial FULL_FRAME and one clean incremental delta.
    let f1 = tokio::time::timeout(Duration::from_secs(3), async {
        match sub.recv().await {
            Some(ScreenEvent::Frame(p)) => p,
            other => panic!("expected initial FULL_FRAME, got {other:?}"),
        }
    })
    .await
    .expect("timeout f1");
    assert!(f1.header.is_full_frame());

    cmd_tx
        .send(Cmd::Delta {
            x: 1,
            y: 1,
            rgba: [101, 102, 103, 255],
        })
        .unwrap();
    let f2 = tokio::time::timeout(Duration::from_secs(3), async {
        match sub.recv().await {
            Some(ScreenEvent::Frame(p)) => p,
            other => panic!("expected first incremental, got {other:?}"),
        }
    })
    .await
    .expect("timeout f2");
    assert!(!f2.header.is_full_frame());
    assert_eq!(f2.header.base_seq, f1.header.seq);

    // 2) PAUSE reading on this single consumer and push 6 incremental deltas (> 4 queue capacity)
    //    so ConsumerQueue::push_frame deterministically overflows and enters awaiting_rect_full.
    let full_reqs_before_overflow = non_incremental_requests.load(Ordering::SeqCst);
    for i in 0u16..6 {
        cmd_tx
            .send(Cmd::Delta {
                x: 2 + i,
                y: 3,
                rgba: [10 + (i as u8) * 20, 200, 50, 255],
            })
            .unwrap();
    }

    let overflow_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let st = sub.stats();
        if st.dropped_frames > 0
            && st.full_frame_requests > 0
            && non_incremental_requests.load(Ordering::SeqCst) > full_reqs_before_overflow
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < overflow_deadline,
            "timed out waiting for overflow + automatic full-frame resync request: stats={:?} full_reqs={} (before={})",
            st,
            non_incremental_requests.load(Ordering::SeqCst),
            full_reqs_before_overflow
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Confirm ZERO other subscribers ever joined.
    assert_eq!(runtime.screen_hub().subscriber_count(&target_key), 1);

    // 3) RESUME reading on the SAME subscriber -> MUST deterministically receive a FULL_FRAME
    //    without any new subscriber joining, with pixels matching the server framebuffer.
    let mut canvas = Vec::new();
    let mut cw = 0u16;
    let mut ch = 0u16;

    let recovered_full = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match sub.recv().await {
                Some(ScreenEvent::Frame(p)) if p.header.is_full_frame() => break p,
                Some(ScreenEvent::Frame(_)) => continue,
                other => panic!("expected recovered FULL_FRAME, got {other:?}"),
            }
        }
    })
    .await
    .expect("D04 regression: slow consumer permanently blinded after overflow!");

    let u_rec = unpack_dirty_rect_frame(&recovered_full.payload).expect("unpack recovered full");
    apply_dirty_rect_packet(&mut canvas, &mut cw, &mut ch, &u_rec).expect("apply recovered full");
    assert_eq!((cw, ch), (width, height));

    // Drain any buffered incremental frames that already arrived on top of recovered_full,
    // keeping strict base_seq continuity.
    let mut last_seq = recovered_full.header.seq;
    while let Some(ScreenEvent::Frame(p)) = sub.try_recv() {
        if p.header.is_full_frame() {
            last_seq = p.header.seq;
        } else {
            assert_eq!(p.header.base_seq, last_seq, "post-recovery delta base_seq must chain");
            last_seq = p.header.seq;
        }
        let u = unpack_dirty_rect_frame(&p.payload).expect("unpack buffered post-recovery");
        apply_dirty_rect_packet(&mut canvas, &mut cw, &mut ch, &u).expect("apply post-recovery");
    }

    // 4) Push one brand-new incremental delta after recovery -> MUST arrive incrementally
    //    chained onto `last_seq` and make the client canvas byte-identical to server_fb.
    cmd_tx
        .send(Cmd::Delta {
            x: 11,
            y: 9,
            rgba: [255, 0, 128, 255],
        })
        .unwrap();

    let post_delta = tokio::time::timeout(Duration::from_secs(3), async {
        match sub.recv().await {
            Some(ScreenEvent::Frame(p)) => p,
            other => panic!("expected post-recovery incremental frame, got {other:?}"),
        }
    })
    .await
    .expect("timeout post-recovery incremental");
    assert!(
        !post_delta.header.is_full_frame(),
        "post-recovery 1x1 update must resume incremental RectV1"
    );
    assert_eq!(post_delta.header.base_seq, last_seq);
    let u_post = unpack_dirty_rect_frame(&post_delta.payload).expect("unpack post delta");
    apply_dirty_rect_packet(&mut canvas, &mut cw, &mut ch, &u_post).expect("apply post delta");

    let expected = server_fb.lock().clone();
    assert_eq!(
        canvas, expected,
        "recovered slow consumer canvas must match server framebuffer pixel-for-pixel"
    );

    sub.close();
    stop.cancel();
}
