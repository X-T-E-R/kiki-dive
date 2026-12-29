//! Falsifiable R2 closure contract tests for A07 / A01 / A02 / A03 / A04 / A05.
//!
//! Zero real Android devices, zero GUI popups, zero audible playback: uses real local `127.0.0.1`
//! loopback TCP scrcpy v4 sockets, real `DeviceRuntime` + `ScreenHub` + `TomlConfigDeviceStore`,
//! and deterministic mock ADB executors.

#![cfg(feature = "android")]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_contract::{DomainArbiter as _, DomainReservation, MouseButton, PhysicalDomainKey, Rect};
use cua_devices::adapter::WriteFence;
use cua_devices::arbiter::UnifiedDomainArbiter;
use cua_devices::model::{
    ActionEnvelope, ActionStep, Binding, CatalogScope, CoordinateMode, DeliveryStatus,
    DeviceError, DeviceKind, FrameEncoding, LifecycleOp, LifecycleRequest, ObserveOptions,
    TargetEndpoint, TargetGeometry,
};
use cua_devices::store::{DeviceStore, SavedDeviceRecord, TomlConfigDeviceStore};
use cua_devices::stream::{MediaKind, ScreenEvent, ScreenOffer};
use cua_devices::{
    AdapterStepOutcome, AndroidAdapterConfig, AndroidDeviceAdapter, DeviceAdapter, DeviceRuntime,
};
use cua_devices_android::adb::{AdbCommandOutput, AdbExecutor, AndroidAdbClient};
use cua_devices_android::error::AndroidError;
use cua_devices_android::input::{ClipboardRestorePolicy, HumanizeProfile, TouchTransport};
use cua_devices_android::scrcpy::assets::ScrcpyAssetDiscoveryOptions;
use cua_devices_android::scrcpy::protocol::{
    ControlMsgType, DeviceMsgType, PACKET_FLAG_CONFIG, PACKET_FLAG_KEY_FRAME, PACKET_FLAG_SESSION,
    ScrcpyLaunchConfig, TouchAction,
};
use cua_devices_android::scrcpy::session::ScrcpyV4Session;
use cua_devices_android::scrcpy::uhid::UhidDescriptorVersion;
use futures::future::BoxFuture;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

struct MockAdb {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    handler: Arc<dyn Fn(&[String]) -> Result<AdbCommandOutput, AndroidError> + Send + Sync>,
}

impl MockAdb {
    fn new(
        handler: impl Fn(&[String]) -> Result<AdbCommandOutput, AndroidError> + Send + Sync + 'static,
    ) -> (AndroidAdbClient, Arc<Mutex<Vec<Vec<String>>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let exec = Arc::new(Self {
            calls: Arc::clone(&calls),
            handler: Arc::new(handler),
        });
        (AndroidAdbClient::with_executor(exec), calls)
    }
}

impl AdbExecutor for MockAdb {
    fn run_adb<'a>(
        &'a self,
        args: &'a [String],
        _stdin_payload: Option<&'a [u8]>,
        _timeout: Duration,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
        let owned = args.to_vec();
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(owned.clone());
            (self.handler)(&owned)
        })
    }
}

fn ok_out(stdout: &str) -> Result<AdbCommandOutput, AndroidError> {
    Ok(AdbCommandOutput {
        status_code: Some(0),
        stdout: stdout.as_bytes().to_vec(),
        stderr: String::new(),
        stdout_exceeded_limit: false,
    })
}

fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
    let mut out = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut out);
    image::ImageEncoder::write_image(
        encoder,
        img.as_raw(),
        width,
        height,
        image::ExtendedColorType::Rgba8,
    )
    .expect("encode png");
    out
}

fn dummy_geometry(w: u32, h: u32) -> TargetGeometry {
    TargetGeometry {
        source_px: (w, h),
        logical_px: (w, h),
        origin_px: (0, 0),
        content_rect: Rect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        },
        crop: None,
        rotation: 0,
        dpi: 160.0,
        display_id: None,
        rev: 1,
    }
}

async fn spawn_mock_scrcpy_server(
    width: u32,
    height: u32,
    with_control: bool,
    ack_clipboard: bool,
) -> (
    SocketAddr,
    Arc<Mutex<Vec<Vec<u8>>>>,
    tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let pkt_log = Arc::clone(&packets);
    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();

    tokio::spawn(async move {
        let Ok((mut video_sock, _)) = listener.accept().await else {
            return;
        };
        let _ = video_sock.set_nodelay(true);
        let _ = video_sock.write_all(&[0x00]).await;

        let ctrl_opt = if with_control {
            match listener.accept().await {
                Ok((sock, _)) => {
                    let _ = sock.set_nodelay(true);
                    Some(sock)
                }
                Err(_) => return,
            }
        } else {
            None
        };

        let mut hdr = vec![0u8; 68];
        hdr[..9].copy_from_slice(b"MockPhone");
        hdr[64..68].copy_from_slice(b"h264");
        let _ = video_sock.write_all(&hdr).await;

        let mut sess = [0u8; 12];
        sess[0..8].copy_from_slice(&(PACKET_FLAG_SESSION | u64::from(width)).to_be_bytes());
        sess[8..12].copy_from_slice(&height.to_be_bytes());
        let _ = video_sock.write_all(&sess).await;

        let sps_pps: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2a, 0x00, 0x00, 0x00, 0x01, 0x68, 0xee,
        ];
        let mut cfg_hdr = [0u8; 12];
        cfg_hdr[0..8].copy_from_slice(&PACKET_FLAG_CONFIG.to_be_bytes());
        cfg_hdr[8..12].copy_from_slice(&(sps_pps.len() as u32).to_be_bytes());
        let _ = video_sock.write_all(&cfg_hdr).await;
        let _ = video_sock.write_all(&sps_pps).await;

        if let Some(mut ctrl_sock) = ctrl_opt {
            tokio::spawn(async move {
                loop {
                    let mut typ = [0u8; 1];
                    if ctrl_sock.read_exact(&mut typ).await.is_err() {
                        break;
                    }
                    let t = typ[0];
                    let mut full = vec![t];
                    let ok = if t == ControlMsgType::InjectTouchEvent as u8 {
                        let mut rest = [0u8; 31];
                        let r = ctrl_sock.read_exact(&mut rest).await.is_ok();
                        full.extend_from_slice(&rest);
                        r
                    } else if t == ControlMsgType::InjectKeycode as u8 {
                        let mut rest = [0u8; 13];
                        let r = ctrl_sock.read_exact(&mut rest).await.is_ok();
                        full.extend_from_slice(&rest);
                        r
                    } else if t == ControlMsgType::GetClipboard as u8 {
                        let mut rest = [0u8; 1];
                        let r = ctrl_sock.read_exact(&mut rest).await.is_ok();
                        full.extend_from_slice(&rest);
                        if r {
                            let resp = [DeviceMsgType::Clipboard as u8, 0, 0, 0, 0];
                            let _ = ctrl_sock.write_all(&resp).await;
                        }
                        r
                    } else if t == ControlMsgType::SetClipboard as u8 {
                        let mut hdr_b = [0u8; 13];
                        if ctrl_sock.read_exact(&mut hdr_b).await.is_err() {
                            false
                        } else {
                            let seq = u64::from_be_bytes(hdr_b[0..8].try_into().unwrap());
                            let len = u32::from_be_bytes(hdr_b[9..13].try_into().unwrap()) as usize;
                            let mut body = vec![0u8; len];
                            let r = ctrl_sock.read_exact(&mut body).await.is_ok();
                            full.extend_from_slice(&hdr_b);
                            full.extend_from_slice(&body);
                            if r && ack_clipboard {
                                let mut ack = [0u8; 9];
                                ack[0] = DeviceMsgType::AckClipboard as u8;
                                ack[1..9].copy_from_slice(&seq.to_be_bytes());
                                let _ = ctrl_sock.write_all(&ack).await;
                            }
                            r
                        }
                    } else if t == ControlMsgType::UhidCreate as u8 {
                        // id(2) + vid(2) + pid(2) + name_len(1) + name + desc_len(2) + desc
                        let mut pre = [0u8; 7];
                        if ctrl_sock.read_exact(&mut pre).await.is_err() {
                            false
                        } else {
                            full.extend_from_slice(&pre);
                            let name_len = pre[6] as usize;
                            let mut name = vec![0u8; name_len];
                            if ctrl_sock.read_exact(&mut name).await.is_err() {
                                false
                            } else {
                                full.extend_from_slice(&name);
                                let mut dlen_b = [0u8; 2];
                                if ctrl_sock.read_exact(&mut dlen_b).await.is_err() {
                                    false
                                } else {
                                    full.extend_from_slice(&dlen_b);
                                    let dlen = u16::from_be_bytes(dlen_b) as usize;
                                    let mut desc = vec![0u8; dlen];
                                    let r = ctrl_sock.read_exact(&mut desc).await.is_ok();
                                    full.extend_from_slice(&desc);
                                    r
                                }
                            }
                        }
                    } else if t == ControlMsgType::UhidInput as u8 {
                        let mut pre = [0u8; 4];
                        if ctrl_sock.read_exact(&mut pre).await.is_err() {
                            false
                        } else {
                            full.extend_from_slice(&pre);
                            let dlen = u16::from_be_bytes([pre[2], pre[3]]) as usize;
                            let mut data = vec![0u8; dlen];
                            let r = ctrl_sock.read_exact(&mut data).await.is_ok();
                            full.extend_from_slice(&data);
                            r
                        }
                    } else if t == ControlMsgType::UhidDestroy as u8 {
                        let mut id = [0u8; 2];
                        let r = ctrl_sock.read_exact(&mut id).await.is_ok();
                        full.extend_from_slice(&id);
                        r
                    } else if t == ControlMsgType::ResetVideo as u8 {
                        true
                    } else {
                        break;
                    };
                    if !ok {
                        break;
                    }
                    pkt_log.lock().unwrap().push(full);
                }
            });
        }

        let mut pts = 1_000u64;
        while let Some(nalu) = frame_rx.recv().await {
            let mut kh = [0u8; 12];
            kh[0..8].copy_from_slice(&(PACKET_FLAG_KEY_FRAME | pts).to_be_bytes());
            kh[8..12].copy_from_slice(&(nalu.len() as u32).to_be_bytes());
            if video_sock.write_all(&kh).await.is_err()
                || video_sock.write_all(&nalu).await.is_err()
            {
                break;
            }
            pts += 33_333;
        }
    });

    (addr, packets, frame_tx)
}

#[tokio::test]
async fn r2_a07_adapter_disconnect_flushes_uhid_up_and_destroy_before_cancel() {
    let (adb, _) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nUHID_07\tdevice model:Mi14\n");
        }
        ok_out("")
    });
    let (addr, pkts, _tx) = spawn_mock_scrcpy_server(1080, 2400, true, false).await;
    // Share ONE parent `session_cancel` token between `ScrcpyV4Session` TCP writer and
    // `AndroidDeviceAdapter` (identical to production `connect_session_inner` wiring) so
    // reversing `shutdown()` / `cancel()` order deterministically kills the TCP writer early.
    let shared_session_cancel = CancellationToken::new();
    let sess = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "UHID_07",
            addr,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            shared_session_cancel.clone(),
        )
        .await
        .expect("connect scrcpy"),
    );

    let ctrl = sess.control().expect("active control handle");
    ctrl.ensure_uhid_touch_registered(UhidDescriptorVersion::Baseline8B)
        .expect("create UHID baseline");
    ctrl.confirm_uhid_touch_mapped(
        UhidDescriptorVersion::Baseline8B,
        Some("/dev/input/event7".to_owned()),
        0,
    )
    .expect("confirm UHID mapped");
    ctrl.send_uhid_touch_8b(true, 1, 12000, 12000)
        .expect("touch down via UHID");

    let adapter = AndroidDeviceAdapter::with_adb_client(adb.clone());
    adapter.attach_scrcpy_session_with_cancel_for_test(
        "phone:UHID_07",
        "UHID_07",
        adb,
        Arc::clone(&sess),
        shared_session_cancel.clone(),
    );
    assert!(
        !shared_session_cancel.is_cancelled(),
        "shared parent session_cancel must stay live before disconnect"
    );

    // Disconnecting through the outer adapter MUST flush UHID UP (13, tip_down=0) and
    // UHID_DESTROY (14, [14, 0, 4]) BEFORE cancelling the shared parent session_cancel!
    adapter
        .disconnect("phone:UHID_07", CancellationToken::new())
        .await
        .expect("disconnect");
    assert!(
        shared_session_cancel.is_cancelled(),
        "adapter disconnect must cancel the shared parent session_cancel after flush"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;

    let recorded = pkts.lock().unwrap().clone();
    let classify = |p: &Vec<u8>| -> Option<&'static str> {
        if p.first().copied() == Some(ControlMsgType::UhidCreate as u8) {
            Some("UHID_CREATE(12)")
        } else if p.len() >= 13 && p[0] == ControlMsgType::UhidInput as u8 && (p[6] & 1) == 1 {
            Some("UHID_DOWN(13)")
        } else if p.len() >= 13 && p[0] == ControlMsgType::UhidInput as u8 && (p[6] & 1) == 0 {
            Some("UHID_UP(13)")
        } else if p.as_slice() == [ControlMsgType::UhidDestroy as u8, 0, 4] {
            Some("UHID_DESTROY(14)")
        } else {
            None
        }
    };
    let ordered: Vec<&'static str> = recorded.iter().filter_map(classify).collect();
    assert_eq!(
        ordered,
        vec![
            "UHID_CREATE(12)",
            "UHID_DOWN(13)",
            "UHID_UP(13)",
            "UHID_DESTROY(14)"
        ],
        "disconnect MUST flush exact ordered UHID wire sequence before cancelling shared parent token, raw={recorded:?}"
    );

    // Falsifiability guard: prove on the exact same TCP receiver & shared parent token that
    // cancelling the parent token BEFORE `shutdown()` drops UHID_DESTROY(14) (kills the old bug!).
    let (addr_bad, pkts_bad, _tx_bad) = spawn_mock_scrcpy_server(1080, 2400, true, false).await;
    let bad_parent_cancel = CancellationToken::new();
    let sess_bad = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "UHID_07_BAD",
            addr_bad,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            bad_parent_cancel.clone(),
        )
        .await
        .expect("connect scrcpy bad-order probe"),
    );
    let ctrl_bad = sess_bad.control().expect("active control handle");
    ctrl_bad
        .ensure_uhid_touch_registered(UhidDescriptorVersion::Baseline8B)
        .expect("create");
    ctrl_bad
        .confirm_uhid_touch_mapped(
            UhidDescriptorVersion::Baseline8B,
            Some("/dev/input/event7".to_owned()),
            0,
        )
        .expect("map");
    ctrl_bad
        .send_uhid_touch_8b(true, 1, 12000, 12000)
        .expect("down");
    tokio::time::sleep(Duration::from_millis(30)).await;
    // Simulate the old broken order: cancel shared parent token FIRST, then shutdown.
    bad_parent_cancel.cancel();
    tokio::time::sleep(Duration::from_millis(20)).await;
    sess_bad.shutdown().await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let bad_ordered: Vec<&'static str> = pkts_bad
        .lock()
        .unwrap()
        .iter()
        .filter_map(classify)
        .collect();
    assert!(
        !bad_ordered.contains(&"UHID_DESTROY(14)"),
        "cancelling shared parent token before shutdown MUST lose UHID_DESTROY(14) (proves test kills old bug), got {bad_ordered:?}"
    );
}

#[tokio::test]
async fn r2_a01_auto_pinned_phone_offline_refuses_drift_to_phone_b_with_zero_adb_writes() {
    // mode: 0 = only PHONE_A online; 1 = PHONE_A offline & only PHONE_B online; 2 = both online
    let mode = Arc::new(AtomicU32::new(0));
    let mode_bg = Arc::clone(&mode);
    let png_a = solid_png(16, 16, [10, 20, 30, 255]);
    let png_b = solid_png(16, 16, [200, 30, 40, 255]);

    let (adb, calls) = MockAdb::new(move |args| {
        if args.first().map(String::as_str) == Some("devices") {
            let listing = match mode_bg.load(Ordering::SeqCst) {
                0 => "List of devices attached\nPHONE_A\tdevice model:Mi12S\n",
                1 => "List of devices attached\nPHONE_B\tdevice model:Mi14\n",
                _ => "List of devices attached\nPHONE_A\tdevice model:Mi12S\nPHONE_B\tdevice model:Mi14\n",
            };
            return ok_out(listing);
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 1080x2400\n");
        }
        if args.iter().any(|a| a == "screencap") {
            let is_b = args.iter().any(|a| a == "PHONE_B");
            return Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: if is_b { png_b.clone() } else { png_a.clone() },
                stderr: String::new(),
                stdout_exceeded_limit: false,
            });
        }
        ok_out("")
    });

    let adapter = AndroidDeviceAdapter::with_adb_client(adb);
    let geom = dummy_geometry(1080, 2400);

    // 1. Only PHONE_A online -> `phone:auto` pins to `phone:PHONE_A`.
    let obs_a = adapter
        .observe(
            "phone:auto",
            &ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("initial single-phone auto observe pins PHONE_A");
    assert!(!obs_a.bytes.is_empty());

    // 2. PHONE_A drops offline and ONLY PHONE_B is online -> `phone:auto` MUST NOT drift to PHONE_B!
    mode.store(1, Ordering::SeqCst);
    calls.lock().unwrap().clear();

    let obs_err = adapter
        .observe(
            "phone:auto",
            &ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("observe(phone:auto) must fail instead of drifting to PHONE_B");
    assert!(
        matches!(obs_err, DeviceError::TargetNotFound { .. }),
        "expected TargetNotFound on bound phone:auto offline, got {obs_err:?}"
    );

    let act_out = adapter
        .execute_steps(
            "phone:auto",
            &geom,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Click {
                x: 200.0,
                y: 400.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            act_out,
            AdapterStepOutcome::FailedBeforeDispatch { ref error_code, completed_steps: 0, .. }
                if error_code == "target_not_found"
        ),
        "execute_steps(phone:auto) must fail before dispatch with target_not_found, got {act_out:?}"
    );

    let adb_calls_to_b: Vec<_> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|argv| argv.iter().any(|a| a == "PHONE_B") && argv.iter().any(|a| a == "input"))
        .cloned()
        .collect();
    assert!(
        adb_calls_to_b.is_empty(),
        "ZERO ADB input commands may ever reach PHONE_B after PHONE_A drops: {adb_calls_to_b:?}"
    );

    // 3. Both PHONE_A and PHONE_B online -> `phone:auto` STILL rejects with `ambiguous_target`.
    mode.store(2, Ordering::SeqCst);
    let amb_out = adapter
        .execute_steps(
            "phone:auto",
            &geom,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Key {
                keys: vec!["Back".to_owned()],
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            amb_out,
            AdapterStepOutcome::FailedBeforeDispatch { ref error_code, .. }
                if error_code == "ambiguous_target"
        ),
        "2 online phones must reject phone:auto with ambiguous_target, got {amb_out:?}"
    );

    // 4. Explicit disconnect("phone:auto") clears pin, allowing re-binding when ONLY PHONE_B is online.
    adapter
        .disconnect("phone:auto", CancellationToken::new())
        .await
        .expect("disconnect auto clears pin");
    mode.store(1, Ordering::SeqCst);
    let obs_b = adapter
        .observe(
            "phone:auto",
            &ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("after explicit disconnect, single PHONE_B can bind phone:auto");
    assert!(!obs_b.bytes.is_empty());
}

#[tokio::test]
async fn r2_a02_stream_swap_avoids_lost_and_refresh_preserves_negotiated_blocked_stream() {
    // Part A: REAL production preview -> active_control upgrade via `DeviceRuntime::subscribe`
    // -> `claim` -> `observe` -> `act` (NO manual pre-attach shortcut!):
    //   1. Cold Connect opens video-only preview scrcpy session (`preview_upgradeable=true`).
    //   2. `DeviceRuntime::subscribe(H264AnnexB)` receives IDR 1 from preview.
    //   3. First `DeviceRuntime::act(Key Back)` enters `execute_steps` -> `UpgradeSlotGuard`
    //      -> shuts down preview BEFORE connecting new active_control scrcpy session!
    //   4. Stream seamlessly swaps to active_control with 0 `ScreenEvent::Lost`, receives IDR 2,
    //      and 2nd `act(Key Back)` succeeds on control socket.
    //   5. True teardown with no replacement DOES emit `ScreenEvent::Lost`.
    let png_swap = solid_png(16, 16, [20, 40, 60, 255]);
    let (adb_swap, _) = MockAdb::new(move |args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nSWAP_02\tdevice model:Mi14\n");
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 1080x2400\n");
        }
        if args.iter().any(|a| a == "screencap") {
            return Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: png_swap.clone(),
                stderr: String::new(),
                stdout_exceeded_limit: false,
            });
        }
        ok_out("")
    });
    let (addr_preview, _, tx_preview) = spawn_mock_scrcpy_server(1080, 2400, false, false).await;
    let (addr_active, pkts_active, tx_active) =
        spawn_mock_scrcpy_server(1080, 2400, true, false).await;

    let adapter_swap = Arc::new(AndroidDeviceAdapter::with_adb_client(adb_swap));
    adapter_swap.enqueue_scrcpy_loopback_addr_for_test(addr_preview);
    adapter_swap.enqueue_scrcpy_loopback_addr_for_test(addr_active);

    let rt_swap = DeviceRuntime::new_in_memory();
    rt_swap.register_android_adapter(Arc::clone(&adapter_swap));
    rt_swap
        .refresh_adapter("android-phone", CancellationToken::new())
        .await
        .expect("discover SWAP_02");
    rt_swap
        .lifecycle(
            LifecycleRequest {
                target: "phone:SWAP_02".to_owned(),
                op: LifecycleOp::Connect,
                owner: "r2-a02-swap".to_owned(),
                call_id: "r2-a02-swap-connect".to_owned(),
                scope: "default".to_owned(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("cold preview connect");
    assert!(
        !adapter_swap.has_control_session("phone:SWAP_02"),
        "cold connect must start in video-only preview mode"
    );

    let snap_swap = rt_swap.snapshot(&CatalogScope::default());
    let rec_swap = snap_swap
        .records
        .iter()
        .find(|r| r.key == "phone:SWAP_02")
        .expect("SWAP_02 record");
    let binding_swap = Binding {
        runtime_instance: snap_swap.runtime_instance,
        key: rec_swap.key.clone(),
        connection_generation: rec_swap.connection.generation,
        geometry_rev: rec_swap.geometry.as_ref().map_or(1, |g| g.rev.max(1)),
    };
    let rx_swap = rt_swap
        .subscribe(
            binding_swap.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::H264AnnexB],
                max_edge: None,
                fps: Some(30),
                ..ScreenOffer::default()
            },
        )
        .expect("subscribe h264 preview");

    // Push IDR 1 on preview stream and verify subscriber receives it.
    let idr1 = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x01];
    tx_preview.send(idr1).expect("send preview IDR 1");
    let ev1 = tokio::time::timeout(Duration::from_secs(2), rx_swap.recv())
        .await
        .expect("recv preview frame 1")
        .expect("frame 1 event");
    assert!(
        matches!(ev1, ScreenEvent::Frame(_)),
        "expected Frame 1 from preview, got {ev1:?}"
    );

    // First write through REAL `DeviceRuntime::claim -> act` triggers production upgrade!
    let lease_swap = rt_swap
        .claim(&["phone:SWAP_02".to_owned()], "r2-a02-writer", false)
        .expect("claim SWAP_02");
    let act1 = rt_swap
        .act(
            ActionEnvelope {
                binding: binding_swap.clone(),
                lease_epoch: lease_swap.epoch,
                lease_id: Some(lease_swap.lease_id),
                owner_id: "r2-a02-writer".to_owned(),
                frame_ref: None,
                call_id: "r2-a02-upgrade-act-1".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Key {
                    keys: vec!["Back".to_owned()],
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("first act upgrading preview -> active_control");
    assert_eq!(
        act1.delivery_status,
        DeliveryStatus::Accepted,
        "first write upgrading preview -> active_control must succeed, got {act1:?}"
    );
    assert!(
        adapter_swap.has_control_session("phone:SWAP_02"),
        "adapter must now hold active_control session after first write"
    );

    // Push IDR 2 on the upgraded active_control stream -> MUST arrive WITHOUT any ScreenEvent::Lost!
    tokio::time::sleep(Duration::from_millis(30)).await;
    let idr2 = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x02];
    tx_active.send(idr2).expect("send active IDR 2");
    let ev2 = tokio::time::timeout(Duration::from_secs(2), rx_swap.recv())
        .await
        .expect("recv frame 2 after real upgrade")
        .expect("frame 2 event");
    assert!(
        matches!(ev2, ScreenEvent::Frame(_)),
        "real production preview->active_control upgrade MUST keep stream alive with 0 Lost, got {ev2:?}"
    );

    // Second write on upgraded control stream must also succeed!
    let act2 = rt_swap
        .act(
            ActionEnvelope {
                binding: binding_swap,
                lease_epoch: lease_swap.epoch,
                lease_id: Some(lease_swap.lease_id),
                owner_id: "r2-a02-writer".to_owned(),
                frame_ref: None,
                call_id: "r2-a02-upgrade-act-2".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Key {
                    keys: vec!["Back".to_owned()],
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("second act on upgraded control session");
    assert_eq!(act2.delivery_status, DeliveryStatus::Accepted);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let key_pkts = pkts_active
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.first().copied() == Some(ControlMsgType::InjectKeycode as u8))
        .count();
    assert!(
        key_pkts >= 4,
        "two Back key presses must emit >= 4 InjectKeycode packets (2x DOWN+UP) on upgraded control socket, got {key_pkts}"
    );
    rt_swap
        .release_lease(lease_swap.lease_id)
        .await
        .expect("release swap lease");

    // True teardown with NO replacement session MUST emit ScreenEvent::Lost.
    drop(tx_preview);
    drop(tx_active);
    adapter_swap
        .disconnect("phone:SWAP_02", CancellationToken::new())
        .await
        .expect("disconnect SWAP_02");
    let ev_lost = tokio::time::timeout(Duration::from_secs(2), rx_swap.recv())
        .await
        .expect("recv lost after real disconnect")
        .expect("lost event");
    assert!(
        matches!(ev_lost, ScreenEvent::Lost(_)),
        "true disconnect with no replacement must emit ScreenEvent::Lost, got {ev_lost:?}"
    );

    // Part B: REAL production preview -> ADB downgrade (when active_control scrcpy fails):
    //   1. Cold preview subscribes H.264 and gets IDR 1.
    //   2. First `act(Key Back)` triggers upgrade -> scrcpy unavailable -> falls back to ADB!
    //   3. First `act` succeeds via ADB (1 Back on ADB); video stream closes cleanly via
    //      `ScreenEvent::Closed` (NOT `ScreenEvent::Lost`), so target stays Ready (`lost=false`).
    //   4. `refresh_adapter` preserves `blocked_by["stream"]` & omits `"stream"` from `usable`.
    //   5. Subsequent `observe` + 2nd `act(Key Back)` BOTH succeed (`Accepted`, 2 Backs on ADB)!
    let png_dg = solid_png(16, 16, [80, 90, 100, 255]);
    let (adb_dg, adb_dg_calls) = MockAdb::new(move |args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nDOWNGRADE_02\tdevice model:Pixel\n");
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 1080x2400\n");
        }
        if args.iter().any(|a| a == "screencap") {
            return Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: png_dg.clone(),
                stderr: String::new(),
                stdout_exceeded_limit: false,
            });
        }
        ok_out("")
    });
    let (addr_dg_preview, _, tx_dg_preview) =
        spawn_mock_scrcpy_server(1080, 2400, false, false).await;
    let bad_asset_dir = tempfile::tempdir().expect("tempdir");
    let missing_jar = bad_asset_dir.path().join("does-not-exist-scrcpy.jar");
    let adapter_dg = Arc::new(
        AndroidDeviceAdapter::with_adb_client(adb_dg).with_scrcpy_asset_options(
            ScrcpyAssetDiscoveryOptions {
                explicit_path: Some(missing_jar),
                dive_data_dir: Some(bad_asset_dir.path().to_path_buf()),
                adb_path: None,
                legacy_probe_dirs: Vec::new(),
            },
        ),
    );
    // Only the initial cold preview gets a loopback scrcpy server; the first-write upgrade
    // falls through to missing scrcpy jar -> real ADB fallback!
    adapter_dg.enqueue_scrcpy_loopback_addr_for_test(addr_dg_preview);

    let rt_dg = DeviceRuntime::new_in_memory();
    rt_dg.register_android_adapter(Arc::clone(&adapter_dg));
    rt_dg
        .refresh_adapter("android-phone", CancellationToken::new())
        .await
        .expect("discover DOWNGRADE_02");
    rt_dg
        .lifecycle(
            LifecycleRequest {
                target: "phone:DOWNGRADE_02".to_owned(),
                op: LifecycleOp::Connect,
                owner: "r2-a02-dg".to_owned(),
                call_id: "r2-a02-dg-connect".to_owned(),
                scope: "default".to_owned(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("cold preview connect DOWNGRADE_02");

    let snap_dg = rt_dg.snapshot(&CatalogScope::default());
    let rec_dg = snap_dg
        .records
        .iter()
        .find(|r| r.key == "phone:DOWNGRADE_02")
        .expect("DOWNGRADE_02 record");
    let binding_dg = Binding {
        runtime_instance: snap_dg.runtime_instance,
        key: rec_dg.key.clone(),
        connection_generation: rec_dg.connection.generation,
        geometry_rev: rec_dg.geometry.as_ref().map_or(1, |g| g.rev.max(1)),
    };
    let rx_dg = rt_dg
        .subscribe(
            binding_dg.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::H264AnnexB],
                max_edge: None,
                fps: Some(30),
                ..ScreenOffer::default()
            },
        )
        .expect("subscribe h264 downgrade preview");

    tx_dg_preview
        .send(vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x09])
        .expect("send dg preview IDR");
    let ev_dg1 = tokio::time::timeout(Duration::from_secs(2), rx_dg.recv())
        .await
        .expect("recv dg frame 1")
        .expect("dg frame 1 event");
    assert!(matches!(ev_dg1, ScreenEvent::Frame(_)));

    let lease_dg = rt_dg
        .claim(&["phone:DOWNGRADE_02".to_owned()], "r2-a02-dg-writer", false)
        .expect("claim DOWNGRADE_02");
    let dg_act1 = rt_dg
        .act(
            ActionEnvelope {
                binding: binding_dg,
                lease_epoch: lease_dg.epoch,
                lease_id: Some(lease_dg.lease_id),
                owner_id: "r2-a02-dg-writer".to_owned(),
                frame_ref: None,
                call_id: "r2-a02-dg-act-1".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Key {
                    keys: vec!["Back".to_owned()],
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("first act triggering downgrade to ADB");
    assert_eq!(
        dg_act1.delivery_status,
        DeliveryStatus::Accepted,
        "first act downgrading to ADB must succeed, got {dg_act1:?}"
    );

    // H.264 video stream MUST end with `ScreenEvent::Closed` (NOT `ScreenEvent::Lost`)!
    let ev_dg_end = tokio::time::timeout(Duration::from_secs(2), rx_dg.recv())
        .await
        .expect("recv stream close on ADB downgrade")
        .expect("stream close event");
    assert!(
        matches!(ev_dg_end, ScreenEvent::Closed { .. }),
        "downgrading preview -> ADB must emit ScreenEvent::Closed instead of whole-target Lost, got {ev_dg_end:?}"
    );
    drop(tx_dg_preview);

    // Refresh MUST preserve negotiated `blocked_by["stream"]` and NOT advertise `stream` as usable!
    rt_dg
        .refresh_adapter("android-phone", CancellationToken::new())
        .await
        .expect("refresh after downgrade");
    let rec_dg_after = rt_dg
        .snapshot(&CatalogScope::default())
        .records
        .into_iter()
        .find(|r| r.key == "phone:DOWNGRADE_02")
        .expect("DOWNGRADE_02 record after refresh");
    assert!(
        rec_dg_after.caps.blocked_by.contains_key("stream"),
        "refresh must preserve negotiated blocked_by.stream after downgrade, got {:?}",
        rec_dg_after.caps
    );
    assert!(
        !rec_dg_after.caps.usable.iter().any(|c| c == "stream"),
        "refresh must NOT re-advertise stream as usable on downgraded ADB session"
    );

    // Re-observe over ADB and issue a SECOND write -> MUST succeed (`Accepted`, NOT stale_observation/lost=true)!
    let obs_dg2 = rt_dg
        .observe(
            "phone:DOWNGRADE_02",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("observe after downgrade to ADB");
    let dg_act2 = rt_dg
        .act(
            ActionEnvelope {
                binding: obs_dg2.frame_ref.binding.clone(),
                lease_epoch: lease_dg.epoch,
                lease_id: Some(lease_dg.lease_id),
                owner_id: "r2-a02-dg-writer".to_owned(),
                frame_ref: Some(obs_dg2.frame_ref),
                call_id: "r2-a02-dg-act-2".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Key {
                    keys: vec!["Back".to_owned()],
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("second act after downgrade to ADB");
    assert_eq!(
        dg_act2.delivery_status,
        DeliveryStatus::Accepted,
        "second act after ADB downgrade must be Accepted (never blocked by whole-target lost=true), got {dg_act2:?}"
    );
    let adb_back_count = adb_dg_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|args| args.iter().any(|a| a == "KEYCODE_BACK"))
        .count();
    assert_eq!(
        adb_back_count, 2,
        "ADB receiver must observe both Back presses (act1 + act2), calls={:?}",
        adb_dg_calls.lock().unwrap()
    );
    rt_dg
        .release_lease(lease_dg.lease_id)
        .await
        .expect("release dg lease");
}

#[tokio::test]
async fn r2_a03_store_metadata_roundtrip_per_device_isolation_and_observe_risk_wall_wiring() {
    // Part 1: TomlConfigDeviceStore persists and reloads per-device `[targets.devices.<id>.metadata]`.
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_path = tmp.path().join("config.toml");
    let store = TomlConfigDeviceStore::for_config_path(cfg_path.clone());

    let mut meta_a = BTreeMap::new();
    meta_a.insert("humanize_profile".to_owned(), "stealth".to_owned());
    meta_a.insert("bottom_edge_enabled".to_owned(), "true".to_owned());
    store
        .upsert_device(SavedDeviceRecord {
            key: "phone:DEV_A".to_owned(),
            table_key: Some("phone_a".to_owned()),
            kind: DeviceKind::AndroidPhone,
            label: "Phone A".to_owned(),
            serial: Some("DEV_A".to_owned()),
            provider: None,
            resource_id: Some("phone:DEV_A".to_owned()),
            endpoints: vec![TargetEndpoint {
                kind: "usb".to_owned(),
                address: "DEV_A".to_owned(),
                ssh_host: None,
                route_id: None,
            }],
            metadata: meta_a.clone(),
        })
        .expect("upsert phone A");

    let mut meta_b = BTreeMap::new();
    meta_b.insert("humanize_profile".to_owned(), "fast".to_owned());
    meta_b.insert("bottom_edge_enabled".to_owned(), "false".to_owned());
    store
        .upsert_device(SavedDeviceRecord {
            key: "phone:DEV_B".to_owned(),
            table_key: Some("phone_b".to_owned()),
            kind: DeviceKind::AndroidPhone,
            label: "Phone B".to_owned(),
            serial: Some("DEV_B".to_owned()),
            provider: None,
            resource_id: Some("phone:DEV_B".to_owned()),
            endpoints: vec![TargetEndpoint {
                kind: "usb".to_owned(),
                address: "DEV_B".to_owned(),
                ssh_host: None,
                route_id: None,
            }],
            metadata: meta_b.clone(),
        })
        .expect("upsert phone B");

    let reloaded = store.load_devices().expect("reload devices");
    let rec_a = reloaded
        .iter()
        .find(|r| r.key == "phone:DEV_A")
        .expect("DEV_A reloaded");
    let rec_b = reloaded
        .iter()
        .find(|r| r.key == "phone:DEV_B")
        .expect("DEV_B reloaded");
    assert_eq!(rec_a.metadata, meta_a, "DEV_A metadata must roundtrip");
    assert_eq!(rec_b.metadata, meta_b, "DEV_B metadata must roundtrip");

    // Part 2: Per-device isolation — loading & hot-updating DEV_B never overwrites DEV_A.
    let loaded_cfg = AndroidAdapterConfig::load_from_config_and_store(&cfg_path, &store);
    let eff_a = loaded_cfg.effective_config_for_device("phone:DEV_A", "DEV_A");
    let eff_b = loaded_cfg.effective_config_for_device("phone:DEV_B", "DEV_B");
    assert_eq!(eff_a.effective_profile(), HumanizeProfile::Stealth);
    assert!(eff_a.bottom_edge.enabled);
    assert_eq!(eff_b.effective_profile(), HumanizeProfile::Fast);
    assert!(!eff_b.bottom_edge.enabled);

    let (adb_iso, _) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nDEV_A\tdevice\nDEV_B\tdevice\n");
        }
        ok_out("")
    });
    let (addr_a, _, _tx_a) = spawn_mock_scrcpy_server(1080, 2400, true, false).await;
    let (addr_b, _, _tx_b) = spawn_mock_scrcpy_server(1080, 2400, true, false).await;
    let sess_a = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "DEV_A",
            addr_a,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("sess A"),
    );
    let sess_b = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "DEV_B",
            addr_b,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("sess B"),
    );
    let adapter_iso = AndroidDeviceAdapter::with_adb_client_and_config(adb_iso.clone(), loaded_cfg);
    adapter_iso.attach_scrcpy_session_for_test("phone:DEV_A", "DEV_A", adb_iso.clone(), Arc::clone(&sess_a));
    adapter_iso.attach_scrcpy_session_for_test("phone:DEV_B", "DEV_B", adb_iso, Arc::clone(&sess_b));

    assert_eq!(
        adapter_iso
            .active_input_router("phone:DEV_A")
            .unwrap()
            .human_config()
            .profile,
        HumanizeProfile::Stealth
    );
    assert_eq!(
        adapter_iso
            .active_input_router("phone:DEV_B")
            .unwrap()
            .human_config()
            .profile,
        HumanizeProfile::Fast
    );

    // Hot-update ONLY DEV_B to Raw -> DEV_A must remain Stealth!
    let mut updated = adapter_iso.config();
    updated
        .device_overrides
        .entry("phone:DEV_B".to_owned())
        .or_default()
        .insert("humanize_profile".to_owned(), "raw".to_owned());
    adapter_iso.update_config(updated);
    assert_eq!(
        adapter_iso
            .active_input_router("phone:DEV_A")
            .unwrap()
            .human_config()
            .profile,
        HumanizeProfile::Stealth,
        "updating DEV_B must NOT overwrite DEV_A"
    );
    assert_eq!(
        adapter_iso
            .active_input_router("phone:DEV_B")
            .unwrap()
            .human_config()
            .profile,
        HumanizeProfile::Raw
    );
    sess_a.shutdown().await;
    sess_b.shutdown().await;

    // Part 3: Production `observe` wires real foreground risk-wall detection -> halts automated
    // steps (`risk_wall_human_handoff`, 0 writes) while ALLOWING authenticated `ManualLock`
    // trusted human passthrough clicks (1 write) on the same target to solve the CAPTCHA, then
    // clears immediately (0 cooldown) once foreground settles back to a normal page.
    let on_risk_wall = Arc::new(AtomicBool::new(true));
    let rw_flag = Arc::clone(&on_risk_wall);
    let png = solid_png(8, 8, [50, 100, 150, 255]);
    let (adb_rw, rw_calls) = MockAdb::new(move |args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nRW_LIVE\tdevice model:Mi14\n");
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 1080x2400\n");
        }
        if args.iter().any(|a| a == "window") {
            if rw_flag.load(Ordering::SeqCst) {
                return ok_out(
                    "mCurrentFocus=Window{1 u0 com.taobao.taobao/com.taobao.taobao.baxia.BaxiaPunishActivity}\n",
                );
            }
            return ok_out(
                "mCurrentFocus=Window{2 u0 com.taobao.taobao/com.taobao.taobao.MainActivity}\n",
            );
        }
        if args.iter().any(|a| a == "screencap") {
            return Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: png.clone(),
                stderr: String::new(),
                stdout_exceeded_limit: false,
            });
        }
        ok_out("")
    });
    let rw_missing_dir = tempfile::tempdir().expect("tempdir");
    // 1. Default config (`risk_wall_handoff = false`) MUST NOT auto-lock writes on BaxiaPunishActivity!
    let adapter_rw = Arc::new(
        AndroidDeviceAdapter::with_adb_client(adb_rw).with_scrcpy_asset_options(
            ScrcpyAssetDiscoveryOptions {
                explicit_path: Some(rw_missing_dir.path().join("no-scrcpy.jar")),
                dive_data_dir: Some(rw_missing_dir.path().to_path_buf()),
                adb_path: None,
                legacy_probe_dirs: Vec::new(),
            },
        ),
    );
    let rt_rw = DeviceRuntime::new_in_memory();
    rt_rw.register_android_adapter(Arc::clone(&adapter_rw));
    rt_rw
        .refresh_adapter("android-phone", CancellationToken::new())
        .await
        .expect("discover RW_LIVE");
    rt_rw
        .lifecycle(
            LifecycleRequest {
                target: "phone:RW_LIVE".to_owned(),
                op: LifecycleOp::Connect,
                owner: "r2-a03-rw".to_owned(),
                call_id: "r2-a03-rw-connect".to_owned(),
                scope: "default".to_owned(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("connect RW_LIVE");

    let count_adb_inputs = |calls: &Arc<Mutex<Vec<Vec<String>>>>| -> usize {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.windows(2).any(|w| w[0] == "shell" && w[1] == "input"))
            .count()
    };

    // Under default config (`risk_wall_handoff = false`), observing BaxiaPunishActivity MUST NOT
    // latch a risk wall or block subsequent automated actions.
    let obs_default_rw = rt_rw
        .observe(
            "phone:RW_LIVE",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("observe on BaxiaPunishActivity under default config");
    assert_eq!(
        adapter_rw.vision_guard().risk_wall_stops_count(),
        0,
        "default risk_wall_handoff=false must NOT auto-trigger risk_wall_stops_count"
    );
    let default_lease = rt_rw
        .claim(&["phone:RW_LIVE".to_owned()], "auto-agent-default", false)
        .expect("claim default");
    let default_act = rt_rw
        .act(
            ActionEnvelope {
                binding: obs_default_rw.frame_ref.binding.clone(),
                lease_epoch: default_lease.epoch,
                lease_id: Some(default_lease.lease_id),
                owner_id: "auto-agent-default".to_owned(),
                frame_ref: Some(obs_default_rw.frame_ref.clone()),
                call_id: "r2-a03-default-allowed".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Click {
                    x: 20.0,
                    y: 30.0,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: Vec::new(),
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("default act");
    assert_eq!(
        default_act.delivery_status,
        DeliveryStatus::Accepted,
        "default risk_wall_handoff=false must allow writes even on risk-wall keyword activity"
    );
    let inputs_after_default = count_adb_inputs(&rw_calls);
    assert!(
        inputs_after_default >= 1,
        "default write must dispatch to ADB"
    );
    rt_rw
        .release_lease(default_lease.lease_id)
        .await
        .expect("release default");

    // 2. F3: Default `risk_wall_keywords` is empty (no hardcoded built-in keyword blocklist),
    //    so enabling `risk_wall_handoff = true` without explicit keywords emits 0 notices.
    adapter_rw.update_config(AndroidAdapterConfig {
        risk_wall_handoff: true,
        ..AndroidAdapterConfig::default()
    });
    let _ = rt_rw
        .observe(
            "phone:RW_LIVE",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("observe with empty risk_wall_keywords");
    assert!(
        adapter_rw.last_handoff_notice("phone:RW_LIVE").is_none(),
        "F3: empty default risk_wall_keywords must emit 0 handoff notices"
    );
    assert_eq!(adapter_rw.vision_guard().risk_wall_stops_count(), 0);

    // Explicitly configure user keywords -> observe emits a handoff notice AND forwards
    // the explicit user-configured handoff to UnifiedDomainArbiter via `bind_runtime ->
    // trigger_soft_handoff`, revoking any active Agent grant and transitioning the domain
    // into unified `Soft` takeover (with zero private driver shadow lock).
    let auto_lease = rt_rw
        .claim(&["phone:RW_LIVE".to_owned()], "auto-agent", false)
        .expect("claim auto before explicit handoff");
    adapter_rw.update_config(AndroidAdapterConfig {
        risk_wall_handoff: true,
        risk_wall_keywords: vec!["BaxiaPunish".to_owned()],
        ..AndroidAdapterConfig::default()
    });
    let obs_rw = rt_rw
        .observe(
            "phone:RW_LIVE",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("observe must still return screenshot on risk wall");
    assert!(!obs_rw.bytes.is_empty());
    assert!(
        adapter_rw.vision_guard().risk_wall_stops_count() >= 1,
        "observe must emit VisionGuard handoff notice on user-configured BaxiaPunish keyword"
    );
    assert!(
        adapter_rw
            .last_handoff_notice("phone:RW_LIVE")
            .is_some_and(|n| n.require_human_handoff),
        "F3: user-configured keyword must record handoff notice"
    );

    // Unified Soft takeover: the prior Agent grant MUST be revoked by UnifiedDomainArbiter
    // so stale writes using `auto_lease` are rejected with 0 new ADB inputs.
    let revoked_act = rt_rw
        .act(
            ActionEnvelope {
                binding: obs_rw.frame_ref.binding.clone(),
                lease_epoch: auto_lease.epoch,
                lease_id: Some(auto_lease.lease_id),
                owner_id: "auto-agent".to_owned(),
                frame_ref: Some(obs_rw.frame_ref.clone()),
                call_id: "r2-a03-auto-revoked-by-soft-handoff".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Click {
                    x: 20.0,
                    y: 30.0,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: Vec::new(),
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("revoked agent act");
    assert_eq!(
        revoked_act.delivery_status,
        DeliveryStatus::NotDispatched,
        "F3: explicit user-configured handoff must revoke prior agent grant via unified Soft takeover, got {revoked_act:?}"
    );
    let inputs_after_notice = count_adb_inputs(&rw_calls);
    assert_eq!(
        inputs_after_notice, inputs_after_default,
        "F3: revoked agent must produce 0 ADB inputs after unified Soft handoff"
    );
    let soft_ctl = rt_rw
        .arbiter()
        .control_state(&PhysicalDomainKey::Phone("RW_LIVE".to_owned()));
    assert_eq!(soft_ctl.holder, cua_contract::ControlHolder::Human);
    assert_eq!(soft_ctl.kind, cua_contract::ControlKind::Soft);

    // Authority remains solely in UnifiedDomainArbiter: engaging ManualLock blocks untrusted agents
    // with 0 new writes while allowing trusted human passthrough clicks to solve the CAPTCHA!
    let human_lock = rt_rw
        .takeover(
            "phone:RW_LIVE",
            cua_contract::ActorOrigin::Human,
            cua_contract::ControlKind::ManualLock,
            "trusted-human-panel",
            Some("solve baxia captcha".to_owned()),
        )
        .await
        .expect("engage ManualLock");
    let obs_human = rt_rw
        .observe(
            "phone:RW_LIVE",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("human observe under risk wall");
    let blocked_under_lock = rt_rw
        .act(
            ActionEnvelope {
                binding: obs_human.frame_ref.binding.clone(),
                lease_epoch: human_lock.revoked_epoch,
                lease_id: None,
                owner_id: "auto-agent".to_owned(),
                frame_ref: Some(obs_human.frame_ref.clone()),
                call_id: "r2-a03-auto-blocked-by-arbiter".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Click {
                    x: 20.0,
                    y: 30.0,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: Vec::new(),
                }],
                observe_after: false,
                override_human_takeover: Some(true),
            },
            CancellationToken::new(),
        )
        .await
        .expect("structured arbiter refusal");
    assert_eq!(blocked_under_lock.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(
        blocked_under_lock.error_code.as_deref(),
        Some("human_takeover_active")
    );
    assert_eq!(count_adb_inputs(&rw_calls), inputs_after_notice);

    let human_click = rt_rw
        .act_with_origin(
            ActionEnvelope {
                binding: obs_human.frame_ref.binding.clone(),
                lease_epoch: human_lock.revoked_epoch,
                lease_id: None,
                owner_id: "trusted-human-panel".to_owned(),
                frame_ref: Some(obs_human.frame_ref),
                call_id: "r2-a03-human-captcha-click".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Click {
                    x: 20.0,
                    y: 30.0,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: Vec::new(),
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
            cua_contract::ActorOrigin::Human,
        )
        .await
        .expect("trusted human click under ManualLock");
    assert_eq!(
        human_click.delivery_status,
        DeliveryStatus::Accepted,
        "authenticated ManualLock human click MUST pass through during risk wall, got {human_click:?}"
    );
    assert_eq!(
        count_adb_inputs(&rw_calls),
        inputs_after_notice + 1,
        "trusted human click MUST deliver 1 write while automated steps stay blocked"
    );
    rt_rw
        .release_takeover(
            "phone:RW_LIVE",
            cua_contract::ActorOrigin::Human,
            Some("captcha solved".to_owned()),
        )
        .await
        .expect("release ManualLock");

    // User resolves CAPTCHA -> foreground settles on MainActivity -> observe clears handoff notice.
    on_risk_wall.store(false, Ordering::SeqCst);
    let obs_clear = rt_rw
        .observe(
            "phone:RW_LIVE",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("observe normal page");
    assert!(
        adapter_rw.last_handoff_notice("phone:RW_LIVE").is_none(),
        "normal foreground observe must clear handoff notice"
    );
    let resume_lease = rt_rw
        .claim(&["phone:RW_LIVE".to_owned()], "auto-agent", false)
        .expect("claim resumed");
    let resumed = rt_rw
        .act(
            ActionEnvelope {
                binding: obs_clear.frame_ref.binding.clone(),
                lease_epoch: resume_lease.epoch,
                lease_id: Some(resume_lease.lease_id),
                owner_id: "auto-agent".to_owned(),
                frame_ref: Some(obs_clear.frame_ref),
                call_id: "r2-a03-auto-resumed".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Key {
                    keys: vec!["Back".to_owned()],
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("resumed act");
    assert_eq!(
        resumed.delivery_status,
        DeliveryStatus::Accepted,
        "after normal foreground observe, automation must resume immediately with 0 cooldown, got {resumed:?}"
    );
    assert_eq!(count_adb_inputs(&rw_calls), inputs_after_notice + 2);
    rt_rw
        .release_lease(resume_lease.lease_id)
        .await
        .expect("release resumed");

    // Part 4: `apply_preferences_map` exposes `allow_a11y_tree`, `risk_wall_handoff`, and
    // `tier_s_packages` (and passing an empty string/array clears `tier_s_packages`).
    let mut pref_cfg = AndroidAdapterConfig::default();
    assert!(pref_cfg.vision_policy.allow_a11y_tree);
    assert!(pref_cfg.vision_policy.tier_s_packages.is_empty());
    assert!(!pref_cfg.risk_wall_handoff);
    let mut prefs_enable = BTreeMap::new();
    prefs_enable.insert("allow_a11y_tree".to_owned(), "false".to_owned());
    prefs_enable.insert("risk_wall_handoff".to_owned(), "true".to_owned());
    prefs_enable.insert(
        "tier_s_packages".to_owned(),
        "com.taobao.taobao, com.tencent.mm".to_owned(),
    );
    pref_cfg.apply_preferences_map(&prefs_enable);
    assert!(!pref_cfg.vision_policy.allow_a11y_tree);
    assert!(pref_cfg.risk_wall_handoff);
    assert_eq!(
        pref_cfg.vision_policy.tier_s_packages,
        vec!["com.taobao.taobao".to_owned(), "com.tencent.mm".to_owned()]
    );
    let mut prefs_clear = BTreeMap::new();
    prefs_clear.insert("allow_a11y_tree".to_owned(), "true".to_owned());
    prefs_clear.insert("risk_wall_handoff".to_owned(), "false".to_owned());
    prefs_clear.insert("tier_s_packages".to_owned(), String::new());
    pref_cfg.apply_preferences_map(&prefs_clear);
    assert!(pref_cfg.vision_policy.allow_a11y_tree);
    assert!(!pref_cfg.risk_wall_handoff);
    assert!(
        pref_cfg.vision_policy.tier_s_packages.is_empty(),
        "empty tier_s_packages preference must clear the package list"
    );
}

#[tokio::test]
async fn r2_a04_clipboard_paste_submit_false_honest_unconfirmed_and_fenced_release_all_isolated() {
    let (adb, _) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nA04_DEV\tdevice model:Mi14\n");
        }
        ok_out("")
    });
    let (addr, pkts, _tx) = spawn_mock_scrcpy_server(1080, 2400, true, true).await;
    let sess = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "A04_DEV",
            addr,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect scrcpy"),
    );

    let mut cfg = AndroidAdapterConfig::default();
    cfg.humanize_profile = HumanizeProfile::Fast;
    cfg.touch_transport = TouchTransport::ScrcpyTouch;
    cfg.clipboard_restore = ClipboardRestorePolicy::Off;
    cfg.text_ack_timeout_ms = 500;
    let adapter = AndroidDeviceAdapter::with_adb_client_and_config(adb.clone(), cfg);
    adapter.attach_scrcpy_session_for_test("phone:A04_DEV", "A04_DEV", adb.clone(), Arc::clone(&sess));
    let geom = dummy_geometry(1080, 2400);

    // Part 1a: ACKed clipboard paste with submit=false returns Executed and sends 0 Enter keycodes.
    let out = adapter
        .execute_steps(
            "phone:A04_DEV",
            &geom,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Type {
                text: "你好小米风量调节阀2026".to_owned(),
                submit: false,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(out, AdapterStepOutcome::Executed { completed_steps: 1 }),
        "submit=false ACKed clipboard paste must return Executed, got {out:?}"
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    let saw_enter = pkts.lock().unwrap().iter().any(|p| {
        p[0] == ControlMsgType::InjectKeycode as u8
            && i32::from_be_bytes(p[2..6].try_into().unwrap()) == 66
    });
    assert!(!saw_enter, "submit=false must send 0 Enter keycodes");

    // Part 1b (R3-01): ACKed clipboard paste with submit=true MUST NOT blindly fire
    // KEYCODE_ENTER (66) before visual verification; it returns UncertainAfterDispatch
    // (`text_paste_needs_visual_verification`) with submit deferred and 0 Enter keycodes.
    pkts.lock().unwrap().clear();
    let out_submit = adapter
        .execute_steps(
            "phone:A04_DEV",
            &geom,
            10,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Type {
                text: "你好小米提交确认".to_owned(),
                submit: true,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            out_submit,
            AdapterStepOutcome::UncertainAfterDispatch {
                completed_steps: 0,
                first_unknown_step: 0,
                ref error_code,
                ..
            } if error_code == "text_paste_needs_visual_verification"
        ),
        "R3-01: submit=true clipboard paste must defer Enter and return text_paste_needs_visual_verification, got {out_submit:?}"
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    let saw_enter_submit = pkts.lock().unwrap().iter().any(|p| {
        p[0] == ControlMsgType::InjectKeycode as u8
            && i32::from_be_bytes(p[2..6].try_into().unwrap()) == 66
    });
    assert!(
        !saw_enter_submit,
        "R3-01: submit=true clipboard paste must send 0 blind KEYCODE_ENTER (66) keycodes before visual verification"
    );

    // Part 1c: Unacked clipboard paste (timeout, no ACK_CLIPBOARD) MUST still return
    // UncertainAfterDispatch (`clipboard_paste_unacked`) and send 0 Enter keycodes.
    let (addr_no_ack, pkts_no_ack, _tx_no_ack) =
        spawn_mock_scrcpy_server(1080, 2400, true, false).await;
    let sess_no_ack = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "A04_NOACK",
            addr_no_ack,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect scrcpy no-ack"),
    );
    let mut cfg_no_ack = AndroidAdapterConfig::default();
    cfg_no_ack.humanize_profile = HumanizeProfile::Fast;
    cfg_no_ack.touch_transport = TouchTransport::ScrcpyTouch;
    cfg_no_ack.clipboard_restore = ClipboardRestorePolicy::Off;
    cfg_no_ack.text_ack_timeout_ms = 60;
    let adapter_no_ack = AndroidDeviceAdapter::with_adb_client_and_config(adb.clone(), cfg_no_ack);
    adapter_no_ack.attach_scrcpy_session_for_test(
        "phone:A04_NOACK",
        "A04_NOACK",
        adb,
        Arc::clone(&sess_no_ack),
    );
    let out_unacked = adapter_no_ack
        .execute_steps(
            "phone:A04_NOACK",
            &geom,
            11,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Type {
                text: "中文超时未确认".to_owned(),
                submit: true,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            out_unacked,
            AdapterStepOutcome::UncertainAfterDispatch { ref error_code, .. }
                if error_code == "clipboard_paste_unacked"
        ),
        "unacked clipboard paste must return clipboard_paste_unacked, got {out_unacked:?}"
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    let saw_enter_unacked = pkts_no_ack.lock().unwrap().iter().any(|p| {
        p[0] == ControlMsgType::InjectKeycode as u8
            && i32::from_be_bytes(p[2..6].try_into().unwrap()) == 66
    });
    assert!(
        !saw_enter_unacked,
        "unacked clipboard paste must send 0 Enter keycodes"
    );
    sess_no_ack.shutdown().await;

    // Part 2: Owner A holds pointer down; Owner B calls explicit fenced ActionStep::ReleaseAll ->
    // MUST NOT release Owner A's held touch! Unfenced emergency ReleaseAll DOES release Owner A.
    pkts.lock().unwrap().clear();
    let arbiter = Arc::new(UnifiedDomainArbiter::new());
    let lease_a = arbiter
        .acquire_lease(
            "owner-A",
            &[DomainReservation::write(PhysicalDomainKey::Phone(
                "A04_DEV".to_owned(),
            ))],
            false,
        )
        .expect("claim A");
    let fence_a = WriteFence {
        call_id: "a04-a".into(),
        lease_id: lease_a.receipt.grant_id,
        lease_epoch: lease_a.receipt.epoch,
        owner_id: "owner-A".to_owned(),
        domains: vec![PhysicalDomainKey::Phone("A04_DEV".to_owned())],
        arbiter: Arc::clone(&arbiter),
        trusted_human_passthrough: false,
    };

    let down_a = adapter
        .execute_steps(
            "phone:A04_DEV",
            &geom,
            2,
            None,
            Some(&fence_a),
            CoordinateMode::TargetPixels,
            &[ActionStep::MouseDown {
                x: Some(400.0),
                y: Some(800.0),
                button: MouseButton::Left,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(down_a, AdapterStepOutcome::Executed { completed_steps: 1 }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let down_count = pkts
        .lock()
        .unwrap()
        .iter()
        .filter(|p| {
            p[0] == ControlMsgType::InjectTouchEvent as u8 && p[1] == TouchAction::Down as u8
        })
        .count();
    assert_eq!(down_count, 1, "Owner A must have 1 touch DOWN on wire");

    // Transfer lease to Owner B (simulating a second owner sending explicit fenced ReleaseAll).
    arbiter.release(lease_a.receipt.grant_id);
    let lease_b = arbiter
        .acquire_lease(
            "owner-B",
            &[DomainReservation::write(PhysicalDomainKey::Phone(
                "A04_DEV".to_owned(),
            ))],
            false,
        )
        .expect("claim B");
    let fence_b = WriteFence {
        call_id: "a04-b".into(),
        lease_id: lease_b.receipt.grant_id,
        lease_epoch: lease_b.receipt.epoch,
        owner_id: "owner-B".to_owned(),
        domains: vec![PhysicalDomainKey::Phone("A04_DEV".to_owned())],
        arbiter: Arc::clone(&arbiter),
        trusted_human_passthrough: false,
    };

    // Owner B sends explicit fenced ActionStep::ReleaseAll -> MUST NOT emit touch UP for Owner A!
    let rel_b = adapter
        .execute_steps(
            "phone:A04_DEV",
            &geom,
            3,
            None,
            Some(&fence_b),
            CoordinateMode::TargetPixels,
            &[ActionStep::ReleaseAll],
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(rel_b, AdapterStepOutcome::Executed { completed_steps: 1 }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let up_after_b = pkts
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p[0] == ControlMsgType::InjectTouchEvent as u8 && p[1] == TouchAction::Up as u8)
        .count();
    assert_eq!(
        up_after_b, 0,
        "Owner B's fenced ReleaseAll MUST NOT release Owner A's held finger"
    );

    // Unfenced global emergency ReleaseAll (fence = None) MUST release Owner A's held finger!
    let rel_global = adapter
        .execute_steps(
            "phone:A04_DEV",
            &geom,
            4,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::ReleaseAll],
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        rel_global,
        AdapterStepOutcome::Executed { completed_steps: 1 }
    ));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let up_after_global = pkts
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p[0] == ControlMsgType::InjectTouchEvent as u8 && p[1] == TouchAction::Up as u8)
        .count();
    assert_eq!(
        up_after_global, 1,
        "Unfenced global emergency ReleaseAll must release held finger"
    );
    // Part 3: R2 exact counterexample through REAL `DeviceRuntime::claim -> observe -> act -> release_lease`:
    //   - Owner A claims and sends `[MouseDown]` -> release_lease emits UP (`[0, 1]`).
    //   - Owner A claims and sends SAME-BATCH `[ReleaseAll, MouseDown(300, 400)]` -> `Accepted`
    //     with `completed_steps=2` (`[0, 1, 0]`).
    //   - Owner A calls `DeviceRuntime::release_lease` -> MUST emit A's UP (`[0, 1, 0, 1]`)
    //     because `MouseDown` re-registered A's owner epoch after in-batch `ReleaseAll`!
    //   - Owner B claims and sends `[ReleaseAll]` -> MUST be a clean no-op (`[0, 1, 0, 1]`).
    //   - And if Owner A holds `[ReleaseAll, MouseDown]` without releasing, Owner B sending
    //     fenced `[ReleaseAll]` MUST NOT emit A's UP!
    pkts.lock().unwrap().clear();
    let png_a04 = solid_png(16, 16, [12, 34, 56, 255]);
    let (adb_rt, _) = MockAdb::new(move |args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nA04_RT\tdevice model:Mi14\n");
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 1080x2400\n");
        }
        if args.iter().any(|a| a == "screencap") {
            return Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: png_a04.clone(),
                stderr: String::new(),
                stdout_exceeded_limit: false,
            });
        }
        ok_out("")
    });
    let (addr_rt, pkts_rt, _tx_rt) = spawn_mock_scrcpy_server(1080, 2400, true, true).await;
    let sess_rt = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "A04_RT",
            addr_rt,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect scrcpy rt"),
    );
    let mut cfg_rt = AndroidAdapterConfig::default();
    cfg_rt.humanize_profile = HumanizeProfile::Fast;
    cfg_rt.touch_transport = TouchTransport::ScrcpyTouch;
    let adapter_rt = Arc::new(AndroidDeviceAdapter::with_adb_client_and_config(
        adb_rt.clone(),
        cfg_rt,
    ));
    adapter_rt.attach_scrcpy_session_for_test("phone:A04_RT", "A04_RT", adb_rt, Arc::clone(&sess_rt));
    let rt_a04 = DeviceRuntime::new_in_memory();
    rt_a04.register_android_adapter(Arc::clone(&adapter_rt));
    rt_a04
        .refresh_adapter("android-phone", CancellationToken::new())
        .await
        .expect("discover A04_RT");
    let obs_a04 = rt_a04
        .observe(
            "phone:A04_RT",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("observe A04_RT");

    let touch_actions = |log: &Arc<Mutex<Vec<Vec<u8>>>>| -> Vec<u8> {
        log.lock()
            .unwrap()
            .iter()
            .filter(|p| p.len() >= 2 && p[0] == ControlMsgType::InjectTouchEvent as u8)
            .map(|p| p[1])
            .collect()
    };

    // 3a: A claims, MouseDown, release_lease -> [0, 1]
    let l_a1 = rt_a04
        .claim(&["phone:A04_RT".to_owned()], "owner-A", false)
        .expect("claim A1");
    let r_a1 = rt_a04
        .act(
            ActionEnvelope {
                binding: obs_a04.frame_ref.binding.clone(),
                lease_epoch: l_a1.epoch,
                lease_id: Some(l_a1.lease_id),
                owner_id: "owner-A".to_owned(),
                frame_ref: Some(obs_a04.frame_ref.clone()),
                call_id: "a04-a1-down".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::MouseDown {
                    x: Some(300.0),
                    y: Some(400.0),
                    button: MouseButton::Left,
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("A1 down");
    assert_eq!(r_a1.delivery_status, DeliveryStatus::Accepted);
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(touch_actions(&pkts_rt), vec![0]);
    rt_a04.release_lease(l_a1.lease_id).await.expect("release A1");
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(touch_actions(&pkts_rt), vec![0, 1]);

    // 3b: A claims, sends SAME-BATCH [ReleaseAll, MouseDown(300, 400)] -> A release_lease MUST send UP!
    let l_a2 = rt_a04
        .claim(&["phone:A04_RT".to_owned()], "owner-A", false)
        .expect("claim A2");
    let r_a2 = rt_a04
        .act(
            ActionEnvelope {
                binding: obs_a04.frame_ref.binding.clone(),
                lease_epoch: l_a2.epoch,
                lease_id: Some(l_a2.lease_id),
                owner_id: "owner-A".to_owned(),
                frame_ref: Some(obs_a04.frame_ref.clone()),
                call_id: "a04-a2-rel-down".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![
                    ActionStep::ReleaseAll,
                    ActionStep::MouseDown {
                        x: Some(300.0),
                        y: Some(400.0),
                        button: MouseButton::Left,
                    },
                ],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("A2 [ReleaseAll, MouseDown]");
    assert_eq!(r_a2.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(r_a2.completed_steps, 2);
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(touch_actions(&pkts_rt), vec![0, 1, 0]);
    rt_a04.release_lease(l_a2.lease_id).await.expect("release A2");
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        touch_actions(&pkts_rt),
        vec![0, 1, 0, 1],
        "A releasing lease after same-batch [ReleaseAll, MouseDown] MUST emit UP"
    );

    // 3c: B claims and sends [ReleaseAll] with no registered epoch -> MUST be clean no-op!
    let l_b1 = rt_a04
        .claim(&["phone:A04_RT".to_owned()], "owner-B", false)
        .expect("claim B1");
    let r_b1 = rt_a04
        .act(
            ActionEnvelope {
                binding: obs_a04.frame_ref.binding.clone(),
                lease_epoch: l_b1.epoch,
                lease_id: Some(l_b1.lease_id),
                owner_id: "owner-B".to_owned(),
                frame_ref: Some(obs_a04.frame_ref.clone()),
                call_id: "a04-b1-rel".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::ReleaseAll],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("B1 ReleaseAll");
    assert_eq!(r_b1.delivery_status, DeliveryStatus::Accepted);
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(
        touch_actions(&pkts_rt),
        vec![0, 1, 0, 1],
        "B fenced ReleaseAll with no owned epoch must be no-op"
    );
    rt_a04.release_lease(l_b1.lease_id).await.expect("release B1");

    sess_rt.shutdown().await;
    sess.shutdown().await;
}

#[tokio::test]
async fn r2_a05_passive_stream_no_freeze_and_rotation_invalidates_binding() {
    // Part 1: Passive stream MUST NOT freeze at 1 frame after an active observe bumps obs_seq!
    // Part 2: Production display_rotation 0° -> 180° (same 1080x2400 dims!) invalidates old geometry_rev.
    let frame_counter = Arc::new(AtomicUsize::new(0));
    let fc_bg = Arc::clone(&frame_counter);
    let rotation_code = Arc::new(AtomicU32::new(0)); // 0 => ROTATION_0, 2 => ROTATION_180
    let rot_bg = Arc::clone(&rotation_code);

    let (adb, _) = MockAdb::new(move |args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nA05_DEV\tdevice model:Mi14\n");
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 16x16\n");
        }
        if args.windows(2).any(|w| w[0] == "dumpsys" && w[1] == "input") {
            let rot = rot_bg.load(Ordering::SeqCst);
            return ok_out(&format!("  SurfaceOrientation: {rot}\n"));
        }
        if args.iter().any(|a| a == "screencap") {
            let n = fc_bg.fetch_add(1, Ordering::SeqCst) as u8;
            let bytes = solid_png(16, 16, [n.wrapping_mul(37), n.wrapping_mul(73), 128, 255]);
            return Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: bytes,
                stderr: String::new(),
                stdout_exceeded_limit: false,
            });
        }
        ok_out("")
    });

    let bad_dir = tempfile::tempdir().expect("tempdir");
    let adapter = Arc::new(
        AndroidDeviceAdapter::with_adb_client(adb).with_scrcpy_asset_options(
            ScrcpyAssetDiscoveryOptions {
                explicit_path: Some(bad_dir.path().join("no-scrcpy.jar")),
                dive_data_dir: Some(bad_dir.path().to_path_buf()),
                adb_path: None,
                legacy_probe_dirs: Vec::new(),
            },
        ),
    );
    let rt = DeviceRuntime::new_in_memory();
    rt.register_android_adapter(Arc::clone(&adapter));
    rt.refresh_adapter("android-phone", CancellationToken::new())
        .await
        .expect("discover");
    rt.lifecycle(
        LifecycleRequest {
            target: "phone:A05_DEV".to_owned(),
            op: LifecycleOp::Connect,
            owner: "r2-a05-test".to_owned(),
            call_id: "r2-a05-connect".to_owned(),
            scope: "default".to_owned(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("connect");

    // Trigger an active observe FIRST so `obs_seq` becomes 1 (the exact condition that froze
    // passive streaming before R2 fix!).
    let obs_rot0 = rt
        .observe(
            "phone:A05_DEV",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("active observe rot0");
    assert_eq!(obs_rot0.frame_ref.binding.geometry_rev, 1);

    // Subscribe to passive PNG stream -> MUST receive >= 4 distinct frames with increasing seq!
    let sub = rt
        .subscribe(
            obs_rot0.frame_ref.binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::Png],
                max_edge: None,
                fps: Some(30),
                ..ScreenOffer::default()
            },
        )
        .expect("subscribe passive png stream");
    let mut seqs = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while seqs.len() < 4 && tokio::time::Instant::now() < deadline {
        if let Ok(Some(ScreenEvent::Frame(pkt))) =
            tokio::time::timeout(Duration::from_millis(500), sub.recv()).await
        {
            seqs.push(pkt.header.seq);
        }
    }
    drop(sub);
    assert!(
        seqs.len() >= 4,
        "passive stream must NOT freeze at 1 frame after active observe; received seqs={seqs:?}"
    );
    for w in seqs.windows(2) {
        assert!(
            w[1] > w[0],
            "passive stream frame seqs must strictly advance on changing frames: {seqs:?}"
        );
    }

    // Flip display rotation from 0° -> 180° (IDENTICAL 1080x2400 dimensions!) and observe ->
    // production `query_display_rotation -> notify_display_rotation` MUST bump `geometry_rev`!
    rotation_code.store(2, Ordering::SeqCst);
    let obs_rot180 = rt
        .observe(
            "phone:A05_DEV",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("observe after 180 flip");
    assert!(
        obs_rot180.frame_ref.binding.geometry_rev > obs_rot0.frame_ref.binding.geometry_rev,
        "0°->180° flip with identical dimensions MUST bump geometry_rev (old={}, new={})",
        obs_rot0.frame_ref.binding.geometry_rev,
        obs_rot180.frame_ref.binding.geometry_rev
    );

    // Submitting an ActionEnvelope carrying the stale rot-0 binding MUST be rejected!
    let lease = rt
        .claim(&["phone:A05_DEV".to_owned()], "r2-a05-owner", false)
        .expect("claim");
    let stale_env = ActionEnvelope {
        binding: obs_rot0.frame_ref.binding.clone(),
        lease_epoch: lease.epoch,
        lease_id: Some(lease.lease_id),
        owner_id: "r2-a05-owner".to_owned(),
        frame_ref: Some(obs_rot0.frame_ref.clone()),
        call_id: "r2-a05-stale-rot".to_owned(),
        coordinate_mode: CoordinateMode::TargetPixels,
        steps: vec![ActionStep::Key {
            keys: vec!["Back".to_owned()],
        }],
        observe_after: false,
        override_human_takeover: Some(false),
    };
    let act_receipt = rt
        .act(stale_env, CancellationToken::new())
        .await
        .expect("act returns structured refusal receipt");
    assert_eq!(act_receipt.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(act_receipt.completed_steps, 0);
    assert_eq!(
        act_receipt.error_code.as_deref(),
        Some("stale_observation"),
        "stale geometry_rev after 0°->180° flip MUST be rejected with stale_observation, got {act_receipt:?}"
    );
    assert!(
        act_receipt
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("geometry_rev mismatch")),
        "expected geometry_rev mismatch detail, got {act_receipt:?}"
    );
    rt.release_lease(lease.lease_id).await.expect("release");

    // Part 3: R2 exact video action-barrier counterexample:
    //   Real 64x64 OpenH264 RED IDR video frame pushed -> stop video stream -> `act(Key Back)` ->
    //   TWO consecutive active `observe` calls (mock ADB screencap returns BLUE) -> BOTH MUST
    //   return BLUE (ADB fallback MUST NOT clear the action barrier and let the 2nd observe revert
    //   to the stale pre-action RED video frame!). Once a genuinely new post-action GREEN IDR
    //   video frame arrives, the 3rd active `observe` returns GREEN from video with 0 new ADB caps.
    let red_idr = cua_devices_android::scrcpy::decoder::encode_solid_rgb_idr_for_test(
        64,
        64,
        [255, 0, 0],
    );
    let green_idr = cua_devices_android::scrcpy::decoder::encode_solid_rgb_idr_for_test(
        64,
        64,
        [0, 255, 0],
    );
    let blue_png = solid_png(64, 64, [0, 0, 255, 255]);
    let screencap_count = Arc::new(AtomicUsize::new(0));
    let sc_bg = Arc::clone(&screencap_count);

    let (adb_vid, _) = MockAdb::new(move |args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nA05_VID\tdevice model:Mi14\n");
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 64x64\n");
        }
        if args.iter().any(|a| a == "screencap") {
            sc_bg.fetch_add(1, Ordering::SeqCst);
            return Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: blue_png.clone(),
                stderr: String::new(),
                stdout_exceeded_limit: false,
            });
        }
        ok_out("")
    });

    // Spawn a real dual-socket mock scrcpy server that sends ONLY real OpenH264 IDR frames
    // (no synthetic mismatched config packet) and honors ResetVideo.
    let listener_vid = TcpListener::bind("127.0.0.1:0").await.expect("bind vid");
    let addr_vid = listener_vid.local_addr().expect("addr vid");
    let (vid_tx, mut vid_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        let Ok((mut vs, _)) = listener_vid.accept().await else {
            return;
        };
        let _ = vs.set_nodelay(true);
        let _ = vs.write_all(&[0x00]).await;
        let Ok((mut cs, _)) = listener_vid.accept().await else {
            return;
        };
        let _ = cs.set_nodelay(true);
        let mut hdr = vec![0u8; 68];
        hdr[..9].copy_from_slice(b"MockPhone");
        hdr[64..68].copy_from_slice(b"h264");
        let _ = vs.write_all(&hdr).await;
        let mut sess_pkt = [0u8; 12];
        sess_pkt[0..8].copy_from_slice(&(PACKET_FLAG_SESSION | 64u64).to_be_bytes());
        sess_pkt[8..12].copy_from_slice(&64u32.to_be_bytes());
        let _ = vs.write_all(&sess_pkt).await;

        tokio::spawn(async move {
            loop {
                let mut typ = [0u8; 1];
                if cs.read_exact(&mut typ).await.is_err() {
                    break;
                }
                let t = typ[0];
                if t == ControlMsgType::InjectKeycode as u8 {
                    let mut rest = [0u8; 13];
                    if cs.read_exact(&mut rest).await.is_err() {
                        break;
                    }
                } else if t == ControlMsgType::ResetVideo as u8 {
                    // Accepted without sending a fake new video frame.
                } else {
                    break;
                }
            }
        });

        let mut pts = 1_000u64;
        while let Some(nalu) = vid_rx.recv().await {
            let mut kh = [0u8; 12];
            kh[0..8].copy_from_slice(&(PACKET_FLAG_KEY_FRAME | pts).to_be_bytes());
            kh[8..12].copy_from_slice(&(nalu.len() as u32).to_be_bytes());
            if vs.write_all(&kh).await.is_err() || vs.write_all(&nalu).await.is_err() {
                break;
            }
            pts += 33_333;
        }
    });

    let sess_vid = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "A05_VID",
            addr_vid,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect scrcpy vid"),
    );
    let _pixel_guard = sess_vid.ensure_pixel_decoder();
    vid_tx.send(red_idr).expect("send red IDR");
    // Wait until OpenH264 decodes the initial RED frame.
    for _ in 0..40 {
        if sess_vid.latest_decoded_frame().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        sess_vid.latest_decoded_frame().is_some(),
        "initial 64x64 RED IDR must decode"
    );

    let mut cfg_vid = AndroidAdapterConfig::default();
    cfg_vid.new_frame_budget_ms = 60;
    let adapter_vid = Arc::new(AndroidDeviceAdapter::with_adb_client_and_config(
        adb_vid.clone(),
        cfg_vid,
    ));
    adapter_vid.attach_scrcpy_session_for_test("phone:A05_VID", "A05_VID", adb_vid, Arc::clone(&sess_vid));
    let rt_vid = DeviceRuntime::new_in_memory();
    rt_vid.register_android_adapter(Arc::clone(&adapter_vid));
    rt_vid
        .refresh_adapter("android-phone", CancellationToken::new())
        .await
        .expect("discover A05_VID");

    let center_rgb = |png_bytes: &[u8]| -> [u8; 3] {
        let img = image::load_from_memory(png_bytes)
            .expect("decode observe png")
            .to_rgba8();
        let px = img.get_pixel(32, 32).0;
        [px[0], px[1], px[2]]
    };

    // Pre-action observe reads RED from scrcpy video (0 ADB screencaps).
    let obs_pre = rt_vid
        .observe(
            "phone:A05_VID",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("pre-action observe");
    let pre_rgb = center_rgb(&obs_pre.bytes);
    assert!(
        pre_rgb[0] > 200 && pre_rgb[1] < 50 && pre_rgb[2] < 50,
        "pre-action observe must be RED from video, got {pre_rgb:?}"
    );
    assert_eq!(screencap_count.load(Ordering::SeqCst), 0);

    // Execute Back action while video stream stops pushing new frames.
    let l_vid = rt_vid
        .claim(&["phone:A05_VID".to_owned()], "r2-a05-vid", false)
        .expect("claim A05_VID");
    let act_vid = rt_vid
        .act(
            ActionEnvelope {
                binding: obs_pre.frame_ref.binding.clone(),
                lease_epoch: l_vid.epoch,
                lease_id: Some(l_vid.lease_id),
                owner_id: "r2-a05-vid".to_owned(),
                frame_ref: Some(obs_pre.frame_ref),
                call_id: "r2-a05-vid-back".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Key {
                    keys: vec!["Back".to_owned()],
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("act Back");
    assert_eq!(act_vid.delivery_status, DeliveryStatus::Accepted);

    // Two CONSECUTIVE active observes with no new video frame -> BOTH must return BLUE (ADB
    // fallback), NEVER reverting to the stale pre-action RED video frame on observe #2!
    let obs_post1 = rt_vid
        .observe(
            "phone:A05_VID",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("post-action observe 1");
    let post1_rgb = center_rgb(&obs_post1.bytes);
    assert!(
        post1_rgb[2] > 200 && post1_rgb[0] < 50,
        "post-action observe #1 must fall back to BLUE adb screencap, got {post1_rgb:?}"
    );

    let obs_post2 = rt_vid
        .observe(
            "phone:A05_VID",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("post-action observe 2");
    let post2_rgb = center_rgb(&obs_post2.bytes);
    assert!(
        post2_rgb[2] > 200 && post2_rgb[0] < 50,
        "post-action observe #2 MUST STILL return BLUE (never revert to stale pre-action RED video frame!), got {post2_rgb:?}"
    );
    assert_eq!(screencap_count.load(Ordering::SeqCst), 2);

    // Now push a genuinely new post-action GREEN IDR frame -> observe #3 MUST serve GREEN from
    // video and clear the barrier (0 additional ADB screencaps)!
    vid_tx.send(green_idr).expect("send post-action GREEN IDR");
    tokio::time::sleep(Duration::from_millis(60)).await;
    let obs_post3 = rt_vid
        .observe(
            "phone:A05_VID",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("post-action observe 3 after new GREEN video frame");
    let post3_rgb = center_rgb(&obs_post3.bytes);
    assert!(
        post3_rgb[1] > 200 && post3_rgb[0] < 50 && post3_rgb[2] < 50,
        "observe #3 after genuine post-action GREEN IDR must serve GREEN from video, got {post3_rgb:?}"
    );
    assert_eq!(
        screencap_count.load(Ordering::SeqCst),
        2,
        "observe #3 must reuse fresh post-action video frame without extra adb screencap"
    );
    rt_vid.release_lease(l_vid.lease_id).await.expect("release");
    drop(vid_tx);
    sess_vid.shutdown().await;
}

#[tokio::test]
async fn gate_purge_post_action_barrier_timeout_falls_back_to_latest_valid_frame_when_screencap_fails() {
    let red_idr = cua_devices_android::scrcpy::decoder::encode_solid_rgb_idr_for_test(
        64,
        64,
        [255, 0, 0],
    );
    let (adb_vid, _) = MockAdb::new(move |args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nBAR_FB\tdevice model:Mi14\n");
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 64x64\n");
        }
        if args.iter().any(|a| a == "power") {
            return ok_out("mWakefulness=Awake\nDisplay Power: state=ON\n");
        }
        if args.iter().any(|a| a == "screencap") {
            return Ok(AdbCommandOutput {
                status_code: Some(1),
                stdout: Vec::new(),
                stderr: "screencap transiently failed".to_owned(),
                stdout_exceeded_limit: false,
            });
        }
        ok_out("")
    });

    let listener_vid = TcpListener::bind("127.0.0.1:0").await.expect("bind vid");
    let addr_vid = listener_vid.local_addr().expect("addr vid");
    let (vid_tx, mut vid_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        let Ok((mut vs, _)) = listener_vid.accept().await else {
            return;
        };
        let _ = vs.set_nodelay(true);
        let _ = vs.write_all(&[0x00]).await;
        let Ok((mut cs, _)) = listener_vid.accept().await else {
            return;
        };
        let _ = cs.set_nodelay(true);
        let mut hdr = vec![0u8; 68];
        hdr[..9].copy_from_slice(b"MockPhone");
        hdr[64..68].copy_from_slice(b"h264");
        let _ = vs.write_all(&hdr).await;
        let mut sess_pkt = [0u8; 12];
        sess_pkt[0..8].copy_from_slice(&(PACKET_FLAG_SESSION | 64u64).to_be_bytes());
        sess_pkt[8..12].copy_from_slice(&64u32.to_be_bytes());
        let _ = vs.write_all(&sess_pkt).await;

        tokio::spawn(async move {
            loop {
                let mut typ = [0u8; 1];
                if cs.read_exact(&mut typ).await.is_err() {
                    break;
                }
                if typ[0] == ControlMsgType::InjectKeycode as u8 {
                    let mut rest = [0u8; 13];
                    if cs.read_exact(&mut rest).await.is_err() {
                        break;
                    }
                } else if typ[0] != ControlMsgType::ResetVideo as u8 {
                    break;
                }
            }
        });

        let mut pts = 1_000u64;
        while let Some(nalu) = vid_rx.recv().await {
            let mut kh = [0u8; 12];
            kh[0..8].copy_from_slice(&(PACKET_FLAG_KEY_FRAME | pts).to_be_bytes());
            kh[8..12].copy_from_slice(&(nalu.len() as u32).to_be_bytes());
            if vs.write_all(&kh).await.is_err() || vs.write_all(&nalu).await.is_err() {
                break;
            }
            pts += 33_333;
        }
    });

    let sess_vid = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "BAR_FB",
            addr_vid,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect scrcpy vid"),
    );
    let _pixel_guard = sess_vid.ensure_pixel_decoder();
    vid_tx.send(red_idr).expect("send red IDR");
    for _ in 0..40 {
        if sess_vid.latest_decoded_frame().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(sess_vid.latest_decoded_frame().is_some());

    let mut cfg_vid = AndroidAdapterConfig::default();
    cfg_vid.new_frame_budget_ms = 40;
    let adapter_vid = Arc::new(AndroidDeviceAdapter::with_adb_client_and_config(
        adb_vid.clone(),
        cfg_vid,
    ));
    adapter_vid.attach_scrcpy_session_for_test(
        "phone:BAR_FB",
        "BAR_FB",
        adb_vid,
        Arc::clone(&sess_vid),
    );
    let rt = DeviceRuntime::new_in_memory();
    rt.register_android_adapter(Arc::clone(&adapter_vid));
    rt.refresh_adapter("android-phone", CancellationToken::new())
        .await
        .expect("discover BAR_FB");

    let obs_pre = rt
        .observe(
            "phone:BAR_FB",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect("pre-action observe");
    let lease = rt
        .claim(&["phone:BAR_FB".to_owned()], "barrier-fb", false)
        .expect("claim");
    rt.act(
        ActionEnvelope {
            binding: obs_pre.frame_ref.binding.clone(),
            lease_epoch: lease.epoch,
            lease_id: Some(lease.lease_id),
            owner_id: "barrier-fb".to_owned(),
            frame_ref: Some(obs_pre.frame_ref),
            call_id: "barrier-fb-back".to_owned(),
            coordinate_mode: CoordinateMode::TargetPixels,
            steps: vec![ActionStep::Key {
                keys: vec!["Back".to_owned()],
            }],
            observe_after: false,
            override_human_takeover: Some(false),
        },
        CancellationToken::new(),
    )
    .await
    .expect("act");

    // R3-02: No new video frame arrives AND adb screencap fails -> active post-action observe
    // MUST return an explicit `post_action_frame_stale` error instead of silently returning the
    // stale pre-action frame, while passive preview (`passive: true`) can still read cached frames!
    let active_err = rt
        .observe(
            "phone:BAR_FB",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("R3-02: active post-action observe must fail with post_action_frame_stale");
    assert!(
        active_err.to_string().contains("post_action_frame_stale"),
        "expected post_action_frame_stale error, got: {active_err}"
    );

    let obs_passive = rt
        .observe(
            "phone:BAR_FB",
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
        .expect("passive preview observe must still read latest cached decoded frame");
    assert!(!obs_passive.bytes.is_empty());
    let img = image::load_from_memory(&obs_passive.bytes)
        .expect("decode passive fallback png")
        .to_rgba8();
    let px = img.get_pixel(32, 32).0;
    assert!(
        px[0] > 200 && px[1] < 50 && px[2] < 50,
        "passive preview must return latest valid RED decoded frame, got {px:?}"
    );

    rt.release_lease(lease.lease_id).await.expect("release");
    drop(vid_tx);
    sess_vid.shutdown().await;
}
