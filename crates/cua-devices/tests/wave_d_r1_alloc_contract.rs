//! Wave D R1 D05 contract test (dedicated binary with a counting global allocator):
//! Proves that on a real 1024x768 (3,145,728-byte RGBA) TCP RFB stream over
//! `DeviceRuntime -> RfbPveDeviceAdapter -> ScreenHub -> ScreenSubscription`,
//! 10 consecutive 1x1 incremental dirty-rect updates perform ZERO >= 3 MiB
//! full-frame allocations/copies while keeping the receiver's 1024x768 canvas
//! pixel-for-pixel identical to the server framebuffer.

#![cfg(feature = "all-devices")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use cua_devices::adapters::RfbPveDeviceAdapter;
use cua_devices::{
    DeviceKind, DeviceRuntime, DeviceStore, FrameEncoding, LifecycleOp, LifecycleRequest,
    LifecycleStatus, MediaKind, ObserveOptions, SavedDeviceRecord, ScreenEvent, ScreenOffer,
    TargetEndpoint, TomlConfigDeviceStore, UnifiedDomainArbiter,
};
use cua_devices_remote::rfb::{apply_dirty_rect_packet, unpack_dirty_rect_frame};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const FB_W: u16 = 1024;
const FB_H: u16 = 768;
/// Exact RGBA8888 full-frame byte size (`1024 * 768 * 4 = 3,145,728` bytes = 3 MiB).
const FULL_FRAME_BYTES: usize = (FB_W as usize) * (FB_H as usize) * 4;
/// Threshold catching any accidental full-frame clone (>= 2 MiB; full frame is 3 MiB).
const LARGE_ALLOC_THRESHOLD: usize = 2 * 1024 * 1024;

static TRACK_LARGE_ALLOCS: AtomicBool = AtomicBool::new(false);
static LARGE_ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static LARGE_ALLOC_TOTAL_BYTES: AtomicUsize = AtomicUsize::new(0);

struct CountingAllocator;

// SAFETY: Pure pass-through to `std::alloc::System` with lock-free atomic accounting.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() >= LARGE_ALLOC_THRESHOLD && TRACK_LARGE_ALLOCS.load(Ordering::Relaxed) {
            LARGE_ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            LARGE_ALLOC_TOTAL_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if layout.size() >= LARGE_ALLOC_THRESHOLD && TRACK_LARGE_ALLOCS.load(Ordering::Relaxed) {
            LARGE_ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            LARGE_ALLOC_TOTAL_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size >= LARGE_ALLOC_THRESHOLD && TRACK_LARGE_ALLOCS.load(Ordering::Relaxed) {
            LARGE_ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            LARGE_ALLOC_TOTAL_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAllocator = CountingAllocator;

const ENC_RAW: i32 = 0;

fn build_gradient_1024x768() -> Vec<u8> {
    let mut buf = vec![0u8; FULL_FRAME_BYTES];
    for y in 0..usize::from(FB_H) {
        for x in 0..usize::from(FB_W) {
            let off = (y * usize::from(FB_W) + x) * 4;
            buf[off] = (x & 0xff) as u8;
            buf[off + 1] = (y & 0xff) as u8;
            buf[off + 2] = ((x ^ y) & 0xff) as u8;
            buf[off + 3] = 255;
        }
    }
    buf
}

fn set_pixel(buf: &mut [u8], x: u16, y: u16, rgba: [u8; 4]) {
    let off = (usize::from(y) * usize::from(FB_W) + usize::from(x)) * 4;
    buf[off..off + 4].copy_from_slice(&rgba);
}

async fn send_fbu_raw(
    wr: &mut tokio::net::tcp::OwnedWriteHalf,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    pixels: &[u8],
) -> std::io::Result<()> {
    let mut hdr = [0u8; 16];
    hdr[0] = 0; // FramebufferUpdate
    hdr[1] = 0;
    hdr[2..4].copy_from_slice(&1u16.to_be_bytes());
    hdr[4..6].copy_from_slice(&x.to_be_bytes());
    hdr[6..8].copy_from_slice(&y.to_be_bytes());
    hdr[8..10].copy_from_slice(&w.to_be_bytes());
    hdr[10..12].copy_from_slice(&h.to_be_bytes());
    hdr[12..16].copy_from_slice(&ENC_RAW.to_be_bytes());
    wr.write_all(&hdr).await?;
    wr.write_all(pixels).await
}

async fn read_next_fbu_request(
    rd: &mut tokio::net::tcp::OwnedReadHalf,
    stop: &CancellationToken,
) -> Option<bool> {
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
                return Some(req[0] != 0);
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
async fn d05_1024x768_ten_1x1_incremental_updates_perform_zero_3mib_allocations_and_match_pixels() {
    let server_fb = Arc::new(Mutex::new(build_gradient_1024x768()));
    let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<(u16, u16, [u8; 4])>();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind rfb");
    let port = listener.local_addr().unwrap().port();
    let stop = CancellationToken::new();
    let stop_srv = stop.clone();
    let fb_srv = Arc::clone(&server_fb);

    tokio::spawn(async move {
        let Ok((mut sock, _)) = (tokio::select! {
            _ = stop_srv.cancelled() => return,
            r = listener.accept() => r,
        }) else {
            return;
        };
        if sock.write_all(b"RFB 003.008\n").await.is_err() {
            return;
        }
        let mut client_ver = [0u8; 12];
        if sock.read_exact(&mut client_ver).await.is_err() {
            return;
        }
        if sock.write_all(&[1u8, 1u8]).await.is_err() {
            return;
        }
        let mut chosen = [0u8; 1];
        if sock.read_exact(&mut chosen).await.is_err() {
            return;
        }
        if sock.write_all(&0u32.to_be_bytes()).await.is_err() {
            return;
        }
        let mut client_init = [0u8; 1];
        if sock.read_exact(&mut client_init).await.is_err() {
            return;
        }
        let mut init = Vec::new();
        init.extend_from_slice(&FB_W.to_be_bytes());
        init.extend_from_slice(&FB_H.to_be_bytes());
        init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0]);
        let name = b"D05-1024x768-RFB";
        init.extend_from_slice(&(name.len() as u32).to_be_bytes());
        init.extend_from_slice(name);
        if sock.write_all(&init).await.is_err() {
            return;
        }

        let (mut rd, mut wr) = sock.into_split();
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<bool>();
        let stop_rd = stop_srv.clone();
        tokio::spawn(async move {
            while let Some(inc) = read_next_fbu_request(&mut rd, &stop_rd).await {
                if req_tx.send(inc).is_err() {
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
                    let Some(incremental) = req else { break };
                    if !incremental {
                        pending_inc = false;
                        let snap = fb_srv.lock().clone();
                        if send_fbu_raw(&mut wr, 0, 0, FB_W, FB_H, &snap)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else {
                        pending_inc = true;
                    }
                }
                d = delta_rx.recv(), if pending_inc => {
                    let Some((x, y, rgba)) = d else {
                        break;
                    };
                    pending_inc = false;
                    set_pixel(&mut fb_srv.lock(), x, y, rgba);
                    if send_fbu_raw(&mut wr, x, y, 1, 1, &rgba).await.is_err() {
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
            label: "D05 1024x768 RFB".to_owned(),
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
        .expect("save target");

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
                owner: "agent-d05".to_owned(),
                call_id: "d05-connect".to_owned(),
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
    assert_eq!((obs.width, obs.height), (u32::from(FB_W), u32::from(FB_H)));

    let sub = runtime
        .subscribe(
            obs.frame_ref.binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::RectV1],
                fps: Some(60),
                max_edge: None,
                max_buffered_frames: 16,
                ..ScreenOffer::default()
            },
        )
        .expect("subscribe");

    // 1) Receive initial 1024x768 FULL_FRAME and decode into pre-allocated receiver canvas.
    let mut client_canvas = Vec::new();
    let mut cw = 0u16;
    let mut ch = 0u16;
    let f0 = tokio::time::timeout(Duration::from_secs(5), async {
        match sub.recv().await {
            Some(ScreenEvent::Frame(p)) => p,
            other => panic!("expected initial 1024x768 FULL_FRAME, got {other:?}"),
        }
    })
    .await
    .expect("timeout initial 1024x768 full frame");
    assert!(f0.header.is_full_frame());
    let u0 = unpack_dirty_rect_frame(&f0.payload).expect("unpack 1024x768 full");
    apply_dirty_rect_packet(&mut client_canvas, &mut cw, &mut ch, &u0).expect("apply 1024x768 full");
    assert_eq!((cw, ch), (FB_W, FB_H));
    assert_eq!(client_canvas.len(), FULL_FRAME_BYTES);
    assert_eq!(client_canvas, *server_fb.lock());

    // 2) Arm the global allocator counter BEFORE sending 10 consecutive 1x1 incremental updates.
    LARGE_ALLOC_COUNT.store(0, Ordering::SeqCst);
    LARGE_ALLOC_TOTAL_BYTES.store(0, Ordering::SeqCst);
    TRACK_LARGE_ALLOCS.store(true, Ordering::SeqCst);

    let mut prev_seq = f0.header.seq;
    for step in 0u16..10 {
        let x = 17 + step * 97;
        let y = 23 + step * 71;
        let rgba = [
            200u8.wrapping_add(step as u8 * 5),
            40u8.wrapping_add(step as u8 * 17),
            10u8.wrapping_add(step as u8 * 23),
            255,
        ];
        delta_tx.send((x, y, rgba)).expect("send 1x1 delta");

        let pkt = tokio::time::timeout(Duration::from_secs(3), async {
            match sub.recv().await {
                Some(ScreenEvent::Frame(p)) => p,
                other => panic!("expected incremental frame #{step}, got {other:?}"),
            }
        })
        .await
        .expect("timeout incremental 1x1 update");

        assert!(
            !pkt.header.is_full_frame(),
            "step {step}: 1x1 update on 1024x768 must emit incremental RectV1, not FULL_FRAME"
        );
        assert_eq!(
            pkt.header.base_seq, prev_seq,
            "step {step}: incremental base_seq must strictly chain"
        );
        assert!(
            pkt.payload.len() < 128,
            "step {step}: 1x1 dirty-rect wire payload must stay tiny, got {} bytes",
            pkt.payload.len()
        );
        prev_seq = pkt.header.seq;

        let unpacked = unpack_dirty_rect_frame(&pkt.payload).expect("unpack 1x1 delta");
        assert_eq!(unpacked.rects.len(), 1);
        assert_eq!((unpacked.rects[0].x, unpacked.rects[0].y), (x, y));
        assert_eq!((unpacked.rects[0].width, unpacked.rects[0].height), (1, 1));
        apply_dirty_rect_packet(&mut client_canvas, &mut cw, &mut ch, &unpacked)
            .expect("apply 1x1 delta");
    }

    // 3) Disarm allocator counter and assert ZERO >= 2 MiB (3 MiB full-frame) allocations!
    TRACK_LARGE_ALLOCS.store(false, Ordering::SeqCst);
    let large_allocs = LARGE_ALLOC_COUNT.load(Ordering::SeqCst);
    let large_bytes = LARGE_ALLOC_TOTAL_BYTES.load(Ordering::SeqCst);
    assert_eq!(
        large_allocs, 0,
        "D05 regression: 10x 1x1 incremental updates on 1024x768 triggered {large_allocs} large allocations ({large_bytes} bytes)"
    );

    // 4) Independent receiver pixel-for-pixel equality across all 3,145,728 bytes!
    let expected = server_fb.lock().clone();
    assert_eq!(
        client_canvas, expected,
        "1024x768 receiver canvas must match server framebuffer byte-for-byte after 10 incremental deltas"
    );

    sub.close();
    stop.cancel();
}
