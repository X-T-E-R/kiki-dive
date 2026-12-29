//! Falsifiable offline contract tests for Wave A Pillar 2 (`AndroidDeviceAdapter` + `DeviceRuntime`).
//!
//! Zero real Android devices, zero GUI popups, zero audible playback: uses real local `127.0.0.1`
//! loopback TCP scrcpy v4 sockets and deterministic mock ADB executors.

#![cfg(feature = "android")]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_devices::model::{
    ActionStep, CoordinateMode, DeviceError, FrameEncoding, ObserveOptions,
};
use cua_devices::{
    AdapterStepOutcome, AndroidAdapterConfig, AndroidDeviceAdapter, DeviceAdapter, DeviceRuntime,
};
use cua_devices_android::adb::{AdbCommandOutput, AdbExecutor, AndroidAdbClient};
use cua_devices_android::error::AndroidError;
use cua_devices_android::input::{ClipboardRestorePolicy, HumanizeProfile, TouchTransport};
use cua_devices_android::scrcpy::protocol::{
    ControlMsgType, DeviceMsgType, PACKET_FLAG_CONFIG, PACKET_FLAG_KEY_FRAME, PACKET_FLAG_SESSION,
    ScrcpyLaunchConfig, TouchAction,
};
use cua_devices_android::scrcpy::session::ScrcpyV4Session;
use cua_devices_android::vision_guard::{RiskWallKind, VisionMode, VisionPolicy};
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

async fn spawn_mock_scrcpy_server(
    width: u32,
    height: u32,
    ack_clipboard: bool,
) -> (SocketAddr, Arc<Mutex<Vec<Vec<u8>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let packets = Arc::new(Mutex::new(Vec::new()));
    let pkt_log = Arc::clone(&packets);

    tokio::spawn(async move {
        let Ok((mut video_sock, _)) = listener.accept().await else {
            return;
        };
        let _ = video_sock.set_nodelay(true);
        let _ = video_sock.write_all(&[0x00]).await;

        let Ok((mut ctrl_sock, _)) = listener.accept().await else {
            return;
        };
        let _ = ctrl_sock.set_nodelay(true);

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

        let idr = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x01];
        let mut key_hdr = [0u8; 12];
        key_hdr[0..8].copy_from_slice(&PACKET_FLAG_KEY_FRAME.to_be_bytes());
        key_hdr[8..12].copy_from_slice(&(idr.len() as u32).to_be_bytes());
        let _ = video_sock.write_all(&key_hdr).await;
        let _ = video_sock.write_all(&idr).await;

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
                } else {
                    false
                };
                if !ok {
                    break;
                }
                pkt_log.lock().unwrap().push(full);
            }
        });

        // Keep video socket open until client drops.
        let mut sink = [0u8; 64];
        let _ = video_sock.read(&mut sink).await;
    });

    (addr, packets)
}

fn default_geometry(w: u32, h: u32) -> cua_devices::TargetGeometry {
    cua_devices::TargetGeometry {
        rev: 1,
        source_px: (w, h),
        logical_px: (w, h),
        origin_px: (0, 0),
        crop: None,
        content_rect: cua_contract::Rect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        },
        rotation: 0,
        dpi: 160.0,
        display_id: None,
    }
}

#[tokio::test]
async fn raw_touch_mode_uses_scrcpy_raw_profile_and_never_forces_adb() {
    let (addr, pkts) = spawn_mock_scrcpy_server(1080, 2400, true).await;
    let (adb, adb_calls) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nDEMO_RAW\tdevice model:TestPhone\n");
        }
        ok_out("")
    });
    let sess = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "DEMO_RAW",
            addr,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect mock scrcpy"),
    );

    let cfg = AndroidAdapterConfig {
        raw_touch_mode: true,
        force_adb_fallback: false,
        ..AndroidAdapterConfig::default()
    };
    let adapter = AndroidDeviceAdapter::with_adb_client_and_config(adb.clone(), cfg);
    adapter.attach_scrcpy_session_for_test("phone:DEMO_RAW", "DEMO_RAW", adb, Arc::clone(&sess));

    let geom = default_geometry(1080, 2400);
    let out = adapter
        .execute_steps(
            "phone:DEMO_RAW",
            &geom,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[
                ActionStep::Click {
                    x: 540.0,
                    y: 1200.0,
                    button: cua_contract::MouseButton::Left,
                    count: 1,
                    modifiers: Vec::new(),
                },
                ActionStep::LongPress {
                    x: 400.0,
                    y: 1000.0,
                    duration_ms: 40,
                },
                ActionStep::Drag {
                    start_x: 300.0,
                    start_y: 1600.0,
                    end_x: 300.0,
                    end_y: 800.0,
                    button: cua_contract::MouseButton::Left,
                    duration_ms: Some(40),
                },
            ],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(out, AdapterStepOutcome::Executed { completed_steps: 3 }),
        "raw_touch_mode steps must succeed over scrcpy, got {out:?}"
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    let recorded_pkts = pkts.lock().unwrap().clone();
    let touch_pkts: Vec<&Vec<u8>> = recorded_pkts
        .iter()
        .filter(|p| p[0] == ControlMsgType::InjectTouchEvent as u8)
        .collect();
    assert!(
        touch_pkts.len() >= 6,
        "expected scrcpy INJECT_TOUCH_EVENT packets on wire, got {}",
        touch_pkts.len()
    );
    // First packet is Raw Click DOWN: pressure_q16 == 0xFFFF.
    assert_eq!(touch_pkts[0][1], TouchAction::Down as u8);
    let down_pressure = u16::from_be_bytes([touch_pkts[0][22], touch_pkts[0][23]]);
    assert_eq!(
        down_pressure, 0xFFFF,
        "raw_touch_mode must emit Raw scrcpy DOWN pressure 0xFFFF"
    );
    // Second packet is Raw Click UP: pressure_q16 == 0.
    assert_eq!(touch_pkts[1][1], TouchAction::Up as u8);
    let up_pressure = u16::from_be_bytes([touch_pkts[1][22], touch_pkts[1][23]]);
    assert_eq!(up_pressure, 0, "UP pressure must be 0");

    // Zero `adb shell input` subprocesses may have been spawned!
    let adb_input_calls: Vec<Vec<String>> = adb_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|a| a.iter().any(|tok| tok == "input"))
        .cloned()
        .collect();
    assert!(
        adb_input_calls.is_empty(),
        "raw_touch_mode=true MUST NEVER force adb shell input fallback, got {adb_input_calls:?}"
    );
    sess.shutdown().await;
}

#[tokio::test]
async fn hot_config_update_propagates_to_vision_guard_and_live_router() {
    let (addr, pkts) = spawn_mock_scrcpy_server(1080, 2400, true).await;
    let (adb, _) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nDEMO_HOT\tdevice model:TestPhone\n");
        }
        ok_out("")
    });
    let sess = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "DEMO_HOT",
            addr,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect mock scrcpy"),
    );

    let adapter = Arc::new(AndroidDeviceAdapter::with_adb_client(adb.clone()));
    adapter.attach_scrcpy_session_for_test("phone:DEMO_HOT", "DEMO_HOT", adb, Arc::clone(&sess));

    let rt = DeviceRuntime::new_in_memory();
    rt.register_android_adapter(Arc::clone(&adapter));

    // Default config is AutoByForeground (allow_a11y_tree=true, empty tier_s_packages) + Balanced + IfUnchanged.
    assert_eq!(
        adapter.vision_guard().policy().mode,
        VisionMode::AutoByForeground
    );
    assert!(adapter.vision_guard().policy().allow_a11y_tree);
    assert!(adapter.vision_guard().policy().tier_s_packages.is_empty());
    let live_router = adapter
        .active_input_router("phone:DEMO_HOT")
        .expect("live router");
    assert_eq!(live_router.human_config().profile, HumanizeProfile::Balanced);
    assert_eq!(
        live_router.human_config().clipboard_restore,
        ClipboardRestorePolicy::IfUnchanged
    );

    // Hot-update via DeviceRuntime without reconnecting scrcpy (explicitly opt into StrictVisionOnly).
    let updated = rt.update_android_config(AndroidAdapterConfig {
        humanize_profile: HumanizeProfile::Raw,
        touch_transport: TouchTransport::ScrcpyTouch,
        clipboard_restore: ClipboardRestorePolicy::Off,
        vision_policy: VisionPolicy::strict_vision_only(),
        ..AndroidAdapterConfig::default()
    });
    assert!(updated);
    assert_eq!(
        adapter.vision_guard().policy().mode,
        VisionMode::VisionOnly
    );
    assert_eq!(live_router.human_config().profile, HumanizeProfile::Raw);
    assert_eq!(
        live_router.human_config().clipboard_restore,
        ClipboardRestorePolicy::Off
    );

    // Subsequent tap immediately uses the hot-reloaded Raw profile on the same live session.
    let geom = default_geometry(1080, 2400);
    let out = adapter
        .execute_steps(
            "phone:DEMO_HOT",
            &geom,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Click {
                x: 500.0,
                y: 900.0,
                button: cua_contract::MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(out, AdapterStepOutcome::Executed { completed_steps: 1 }));
    tokio::time::sleep(Duration::from_millis(40)).await;
    let first_touch = pkts
        .lock()
        .unwrap()
        .iter()
        .find(|p| p[0] == ControlMsgType::InjectTouchEvent as u8)
        .cloned()
        .expect("touch packet on wire");
    assert_eq!(
        u16::from_be_bytes([first_touch[22], first_touch[23]]),
        0xFFFF,
        "hot-reloaded Raw profile must take effect immediately on the live session"
    );
    sess.shutdown().await;
}

#[tokio::test]
async fn scrcpy_keycode_distinguishes_backspace_67_from_delete_112_and_pointer_steps() {
    let (addr, pkts) = spawn_mock_scrcpy_server(1080, 2400, false).await;
    let (adb, adb_calls) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nDEMO_KEYS\tdevice model:TestPhone\n");
        }
        ok_out("")
    });
    let sess = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "DEMO_KEYS",
            addr,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect mock scrcpy"),
    );

    let adapter = AndroidDeviceAdapter::with_adb_client_and_config(
        adb.clone(),
        AndroidAdapterConfig {
            text_ack_timeout_ms: 60,
            ..AndroidAdapterConfig::default()
        },
    );
    adapter.attach_scrcpy_session_for_test("phone:DEMO_KEYS", "DEMO_KEYS", adb, Arc::clone(&sess));

    let geom = default_geometry(1080, 2400);
    let out = adapter
        .execute_steps(
            "phone:DEMO_KEYS",
            &geom,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[
                ActionStep::Key {
                    keys: vec!["backspace".to_owned(), "delete".to_owned()],
                },
                ActionStep::MouseDown {
                    x: Some(200.0),
                    y: Some(300.0),
                    button: cua_contract::MouseButton::Left,
                },
                ActionStep::Move { x: 250.0, y: 350.0 },
                ActionStep::MouseUp {
                    x: Some(250.0),
                    y: Some(350.0),
                    button: cua_contract::MouseButton::Left,
                },
            ],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(out, AdapterStepOutcome::Executed { completed_steps: 4 }),
        "key + pointer steps must succeed, got {out:?}"
    );

    // Unacked clipboard paste with submit=true MUST NOT fire Enter and must report Uncertain.
    let paste_out = adapter
        .execute_steps(
            "phone:DEMO_KEYS",
            &geom,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Type {
                text: "中文测试".to_owned(),
                submit: true,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            paste_out,
            AdapterStepOutcome::UncertainAfterDispatch { ref error_code, .. }
                if error_code == "clipboard_paste_unacked"
        ),
        "unacked clipboard paste with submit=true must suppress submit, got {paste_out:?}"
    );

    tokio::time::sleep(Duration::from_millis(40)).await;
    let recorded = pkts.lock().unwrap().clone();
    let keycodes: Vec<(u8, i32)> = recorded
        .iter()
        .filter(|p| p[0] == ControlMsgType::InjectKeycode as u8)
        .map(|p| (p[1], i32::from_be_bytes(p[2..6].try_into().unwrap())))
        .collect();
    // Expect Backspace (67) down/up and Delete (112) down/up, and NO Enter (66)!
    assert_eq!(keycodes, vec![(0, 67), (1, 67), (0, 112), (1, 112)]);

    let touch_actions: Vec<u8> = recorded
        .iter()
        .filter(|p| p[0] == ControlMsgType::InjectTouchEvent as u8)
        .map(|p| p[1])
        .collect();
    assert_eq!(
        touch_actions,
        vec![
            TouchAction::Down as u8,
            TouchAction::Move as u8,
            TouchAction::Up as u8
        ]
    );
    assert!(
        adb_calls
            .lock()
            .unwrap()
            .iter()
            .all(|a| !a.iter().any(|tok| tok == "input")),
        "keys and pointers must traverse scrcpy with zero adb shell input calls"
    );
    sess.shutdown().await;
}

#[tokio::test]
async fn discover_targets_reports_screen_off_when_asleep_and_clear_when_awake() {
    let (adb_asleep, _) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nSLEEP_01\tdevice model:Mi14\n");
        }
        if args.iter().any(|a| a == "power") {
            return ok_out("Display Power: state=OFF\nmWakefulness=Asleep\n");
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 1080x2400\n");
        }
        ok_out("")
    });
    let adapter_asleep = AndroidDeviceAdapter::with_adb_client(adb_asleep);
    let recs = adapter_asleep
        .discover_targets(CancellationToken::new())
        .await
        .expect("discover asleep");
    assert_eq!(recs.len(), 1);
    assert_eq!(
        recs[0].connection.reason.as_deref(),
        Some("screen_off"),
        "Asleep phone must explicitly report connection.reason = screen_off"
    );

    // Positive control: Awake phone has connection.reason = None.
    let tiny_png = {
        let mut buf = Vec::new();
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([0x12, 0x34, 0x56, 0xff]));
        let mut cursor = std::io::Cursor::new(&mut buf);
        img.write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode tiny png");
        buf
    };
    let png_for_mock = tiny_png.clone();
    let (adb_awake, _) = MockAdb::new(move |args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nAWAKE_01\tdevice model:Mi14\n");
        }
        if args.iter().any(|a| a == "power") {
            return ok_out("Display Power: state=ON\nmWakefulness=Awake\n");
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 1080x2400\n");
        }
        if args.iter().any(|a| a == "window") {
            return ok_out("mCurrentFocus=Window{123 u0 com.tencent.mm/com.tencent.mm.ui.LauncherUI}\n");
        }
        if args.iter().any(|a| a == "screencap") {
            return Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: png_for_mock.clone(),
                stderr: String::new(),
                stdout_exceeded_limit: false,
            });
        }
        ok_out("")
    });
    let adapter_awake = AndroidDeviceAdapter::with_adb_client(adb_awake);
    let recs_awake = adapter_awake
        .discover_targets(CancellationToken::new())
        .await
        .expect("discover awake");
    assert_eq!(recs_awake.len(), 1);
    assert_eq!(recs_awake[0].connection.reason, None);

    // Under default config (allow_a11y_tree=true, empty tier_s_packages), WeChat is NOT auto-blocked.
    let obs_default = adapter_awake
        .observe(
            "phone:AWAKE_01",
            &ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: true,
            },
            CancellationToken::new(),
        )
        .await
        .expect("default config allows observe with include_accessibility=true");
    assert!(!obs_default.bytes.is_empty());
    assert_eq!(obs_default.width, 4);
    assert_eq!(obs_default.height, 4);
    assert!(
        !obs_default
            .active_window_title
            .as_deref()
            .is_some_and(|t| t.starts_with("tree_skipped:")),
        "default empty tier_s_packages must NOT block a11y on WeChat, got {:?}",
        obs_default.active_window_title
    );

    // When user explicitly opts into StrictVisionOnly (禁树不禁图), observe skips the
    // accessibility tree while still returning the screenshot and incrementing a11y_blocked_count.
    adapter_awake.update_config(AndroidAdapterConfig {
        vision_policy: VisionPolicy::strict_vision_only(),
        ..AndroidAdapterConfig::default()
    });
    let obs = adapter_awake
        .observe(
            "phone:AWAKE_01",
            &ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: true,
            },
            CancellationToken::new(),
        )
        .await
        .expect("StrictVisionOnly must skip accessibility tree without rejecting screenshot");
    assert!(!obs.bytes.is_empty());
    assert_eq!(obs.width, 4);
    assert_eq!(obs.height, 4);
    assert!(
        obs.active_window_title
            .as_deref()
            .is_some_and(|t| t.starts_with("tree_skipped:")),
        "explicit StrictVisionOnly observe must honestly report tree_skipped, got {:?}",
        obs.active_window_title
    );
    assert!(adapter_awake.vision_guard().a11y_blocked_count() >= 1);
}

#[tokio::test]
async fn r2_a01_two_online_phones_reject_auto_even_when_one_is_cached() {
    let (adb, _) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out(
                "List of devices attached\nPHONE_A\tdevice model:Mi12S\nPHONE_B\tdevice model:Mi14\n",
            );
        }
        if args.iter().any(|a| a == "size") {
            return ok_out("Physical size: 1080x2400\n");
        }
        ok_out("")
    });
    let (addr, _pkts) = spawn_mock_scrcpy_server(1080, 2400, false).await;
    let sess_a = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "PHONE_A",
            addr,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect mock A"),
    );

    let adapter = AndroidDeviceAdapter::with_adb_client(adb.clone());
    adapter.attach_scrcpy_session_for_test("phone:PHONE_A", "PHONE_A", adb, Arc::clone(&sess_a));

    // Even though PHONE_A is cached as the sole session, `phone:auto` must NOT silently reuse
    // PHONE_A when two phones are online!
    let err = match adapter
        .ensure_phone_session(Some("phone:auto"), CancellationToken::new())
        .await
    {
        Ok(_) => panic!("auto must fail with AmbiguousTarget when 2 phones are online"),
        Err(e) => e,
    };
    assert!(
        matches!(err, DeviceError::InvalidRequest { ref message } if message.contains("ambiguous")),
        "expected ambiguous target error, got {err:?}"
    );
    sess_a.shutdown().await;
}

#[tokio::test]
async fn r2_a03_risk_wall_halts_steps_with_zero_cooldown_and_clears_immediately() {
    let (adb, _) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nRW_01\tdevice model:Mi14\n");
        }
        ok_out("")
    });
    let (addr, _pkts) = spawn_mock_scrcpy_server(1080, 2400, false).await;
    let sess = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "RW_01",
            addr,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect mock"),
    );
    let adapter = AndroidDeviceAdapter::with_adb_client(adb.clone());
    adapter.attach_scrcpy_session_for_test("phone:RW_01", "RW_01", adb, Arc::clone(&sess));

    // Default config (`risk_wall_handoff = false`) MUST NOT auto-lock writes on risk-wall reports.
    let disabled_decision = adapter.report_risk_wall(
        "phone:RW_01",
        Some("com.taobao.taobao"),
        RiskWallKind::SliderCaptcha,
        0,
    );
    assert!(!disabled_decision.require_human_handoff);
    let geom = default_geometry(1080, 2400);
    let allowed_default = adapter
        .execute_steps(
            "phone:RW_01",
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
        matches!(allowed_default, AdapterStepOutcome::Executed { completed_steps: 1 }),
        "default risk_wall_handoff=false must NOT block steps, got {allowed_default:?}"
    );

    // Explicitly opt into `risk_wall_handoff = true` -> now halts steps with 0 cooldown and clears immediately.
    adapter.update_config(AndroidAdapterConfig {
        risk_wall_handoff: true,
        ..AndroidAdapterConfig::default()
    });
    let decision = adapter.report_risk_wall(
        "phone:RW_01",
        Some("com.taobao.taobao"),
        RiskWallKind::SliderCaptcha,
        0,
    );
    assert!(!decision.allow_retry);
    assert!(decision.require_human_handoff);
    assert_eq!(decision.cooldown_secs, 0, "risk wall must impose 0 forced cooldown");

    let blocked = adapter
        .execute_steps(
            "phone:RW_01",
            &geom,
            2,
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
            blocked,
            AdapterStepOutcome::FailedBeforeDispatch { ref error_code, .. }
                if error_code == "risk_wall_human_handoff"
        ),
        "latched risk wall must stop steps before dispatch, got {blocked:?}"
    );

    // Clearing immediately resumes execution with zero wait.
    adapter.clear_risk_wall("phone:RW_01");
    let resumed = adapter
        .execute_steps(
            "phone:RW_01",
            &geom,
            2,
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
        matches!(resumed, AdapterStepOutcome::Executed { completed_steps: 1 }),
        "cleared risk wall must resume immediately, got {resumed:?}"
    );
    sess.shutdown().await;
}

#[tokio::test]
async fn r2_a04_unacked_paste_submit_false_not_executed_and_acked_paste_suppresses_enter_and_release_unconfirmed() {
    let (adb, _) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nPASTE_01\tdevice model:Mi14\n");
        }
        ok_out("")
    });
    // 1. Server does NOT send clipboard ACK -> both `submit=false` and `submit=true` MUST return
    // `clipboard_paste_unacked` and send 0 Enter keycodes.
    let (addr_no_ack, pkts_no_ack) = spawn_mock_scrcpy_server(1080, 2400, false).await;
    let sess_no_ack = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "PASTE_01",
            addr_no_ack,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect no-ack"),
    );
    let adapter_no_ack = AndroidDeviceAdapter::with_adb_client(adb.clone());
    let mut fast_cfg = AndroidAdapterConfig::default();
    fast_cfg.text_ack_timeout_ms = 60;
    adapter_no_ack.update_config(fast_cfg.clone());
    adapter_no_ack.attach_scrcpy_session_for_test(
        "phone:PASTE_01",
        "PASTE_01",
        adb.clone(),
        Arc::clone(&sess_no_ack),
    );
    let geom = default_geometry(1080, 2400);
    let out_submit_false = adapter_no_ack
        .execute_steps(
            "phone:PASTE_01",
            &geom,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Type {
                text: "中文未确认".to_owned(),
                submit: false,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            out_submit_false,
            AdapterStepOutcome::UncertainAfterDispatch { ref error_code, .. }
                if error_code == "clipboard_paste_unacked"
        ),
        "unacked clipboard paste with submit=false MUST NOT report Executed, got {out_submit_false:?}"
    );
    let out_unacked_submit = adapter_no_ack
        .execute_steps(
            "phone:PASTE_01",
            &geom,
            2,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Type {
                text: "中文未确认不发回车".to_owned(),
                submit: true,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            out_unacked_submit,
            AdapterStepOutcome::UncertainAfterDispatch { ref error_code, .. }
                if error_code == "clipboard_paste_unacked"
        ),
        "unacked clipboard paste with submit=true MUST return clipboard_paste_unacked, got {out_unacked_submit:?}"
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    let saw_enter_unacked = pkts_no_ack.lock().unwrap().iter().any(|p| {
        p[0] == ControlMsgType::InjectKeycode as u8
            && i32::from_be_bytes(p[2..6].try_into().unwrap()) == 66
    });
    assert!(!saw_enter_unacked, "unacked clipboard paste must send 0 Enter keycodes");
    sess_no_ack.shutdown().await;

    // 2. Server DOES send matching ACK_CLIPBOARD -> `submit=true` returns Executed and sends
    // KEYCODE_ENTER (66).
    let (addr_ack, pkts_ack) = spawn_mock_scrcpy_server(1080, 2400, true).await;
    let sess_ack = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "PASTE_01",
            addr_ack,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect ack"),
    );
    let adapter_ack = AndroidDeviceAdapter::with_adb_client(adb.clone());
    adapter_ack.update_config(fast_cfg);
    adapter_ack.attach_scrcpy_session_for_test(
        "phone:PASTE_01",
        "PASTE_01",
        adb,
        Arc::clone(&sess_ack),
    );
    let out_submit_true = adapter_ack
        .execute_steps(
            "phone:PASTE_01",
            &geom,
            3,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Type {
                text: "中文确认后发回车".to_owned(),
                submit: true,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            out_submit_true,
            AdapterStepOutcome::Executed { completed_steps: 1 }
        ),
        "acked clipboard paste with submit=true must return Executed, got {out_submit_true:?}"
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    let recorded = pkts_ack.lock().unwrap().clone();
    let saw_enter = recorded.iter().any(|p| {
        p[0] == ControlMsgType::InjectKeycode as u8
            && i32::from_be_bytes(p[2..6].try_into().unwrap()) == 66
    });
    assert!(saw_enter, "acked clipboard paste with submit=true must press KEYCODE_ENTER (66)");

    // 3. Pointer down then forcibly break server control socket (no graceful shutdown!) ->
    // `release_inputs_for_target` MUST return Err("release_unconfirmed") instead of Ok(()).
    let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<()>();
    let listener_drop = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let drop_addr = listener_drop.local_addr().expect("local addr");
    tokio::spawn(async move {
        let Ok((mut vs, _)) = listener_drop.accept().await else {
            return;
        };
        let _ = vs.write_all(&[0x00]).await;
        let Ok((mut cs, _)) = listener_drop.accept().await else {
            return;
        };
        let mut hdr = vec![0u8; 68];
        hdr[..9].copy_from_slice(b"MockDropP");
        hdr[64..68].copy_from_slice(b"h264");
        let _ = vs.write_all(&hdr).await;
        let mut sess_pkt = [0u8; 12];
        sess_pkt[0..8].copy_from_slice(&(PACKET_FLAG_SESSION | 1080u64).to_be_bytes());
        sess_pkt[8..12].copy_from_slice(&2400u32.to_be_bytes());
        let _ = vs.write_all(&sess_pkt).await;
        // Wait for pointer down to arrive, then immediately drop both sockets on kill signal.
        let mut buf = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(2), cs.read(&mut buf)).await;
        let _ = kill_rx.await;
        drop(cs);
        drop(vs);
    });
    let sess_drop = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "DROP_01",
            drop_addr,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect drop mock"),
    );
    let (adb_drop, _) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nDROP_01\tdevice model:Mi14\n");
        }
        ok_out("")
    });
    let adapter_drop = AndroidDeviceAdapter::with_adb_client(adb_drop.clone());
    adapter_drop.attach_scrcpy_session_for_test("phone:DROP_01", "DROP_01", adb_drop, Arc::clone(&sess_drop));
    let down_out = adapter_drop
        .execute_steps(
            "phone:DROP_01",
            &geom,
            3,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::MouseDown {
                x: Some(500.0),
                y: Some(1000.0),
                button: cua_contract::MouseButton::Left,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(down_out, AdapterStepOutcome::Executed { completed_steps: 1 }));
    // Sever server sockets while pointer 0 is still held!
    let _ = kill_tx.send(());
    tokio::time::sleep(Duration::from_millis(80)).await;
    let rel_err = adapter_drop
        .release_inputs_for_target("phone:DROP_01", None)
        .await
        .expect_err("release on severed transport with held pointer must return Err");
    assert!(
        rel_err.to_string().contains("release_unconfirmed"),
        "expected release_unconfirmed error, got {rel_err:?}"
    );
    sess_ack.shutdown().await;
    sess_drop.shutdown().await;
}

#[tokio::test]
async fn r2_a05_rotation_0_to_180_bumps_geometry_rev_and_preferences_parse_scroll_optional() {
    let (adb, _) = MockAdb::new(|args| {
        if args.first().map(String::as_str) == Some("devices") {
            return ok_out("List of devices attached\nROT_01\tdevice model:Mi14\n");
        }
        ok_out("")
    });
    let (addr, _pkts) = spawn_mock_scrcpy_server(1080, 2400, false).await;
    let sess = Arc::new(
        ScrcpyV4Session::connect_dual_socket_tcp(
            "ROT_01",
            addr,
            ScrcpyLaunchConfig::active_control(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect mock"),
    );
    let adapter = AndroidDeviceAdapter::with_adb_client(adb.clone());
    adapter.attach_scrcpy_session_for_test("phone:ROT_01", "ROT_01", adb, Arc::clone(&sess));

    let rev_before = sess.video_geometry().geometry_rev;
    let rev_after = adapter
        .notify_display_rotation("phone:ROT_01", 180)
        .expect("notify rotation 0->180");
    assert!(
        rev_after > rev_before,
        "0->180 same-dimensions rotation must bump geometry_rev (before={rev_before}, after={rev_after})"
    );

    // Default config: scroll_duration_ms is None (does not clobber Fast) and bottom_edge is disabled.
    let mut cfg = AndroidAdapterConfig::default();
    assert_eq!(cfg.scroll_duration_ms, None);
    assert!(!cfg.bottom_edge.enabled);
    let mut prefs = std::collections::BTreeMap::new();
    prefs.insert("humanize_profile".to_owned(), "fast".to_owned());
    prefs.insert("touch_transport".to_owned(), "uhid_touch".to_owned());
    prefs.insert("clipboard_restore".to_owned(), "off".to_owned());
    prefs.insert("bottom_edge_enabled".to_owned(), "true".to_owned());
    cfg.apply_preferences_map(&prefs);
    assert_eq!(cfg.humanize_profile, HumanizeProfile::Fast);
    assert_eq!(cfg.touch_transport, TouchTransport::UhidTouch);
    assert_eq!(cfg.clipboard_restore, ClipboardRestorePolicy::Off);
    assert!(cfg.bottom_edge.enabled);
    sess.shutdown().await;
}
