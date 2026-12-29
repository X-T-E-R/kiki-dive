//! Comprehensive offline unit + local loopback mock dual-socket E2E tests for
//! `cua-devices-android`. Covers every R1 falsifiable regression (W2-01..W2-10),
//! never touches real connected Android phones, and never flashes console windows.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cua_devices_android::adb::{
    AdbCommandOutput, AdbDeviceState, AdbDiscoveryOptions, AdbExecutor, AndroidAdbClient,
    AndroidTransportKind, BoxFuture, build_shell_command, discover_adb_path,
    extract_canonical_mdns_serial, import_legacy_phone_config, parse_foreground_from_dumpsys,
    resolve_phone_target,
};
use cua_devices_android::input::{
    AndroidInputRouter, BottomEdgePolicy, DisplayGeometry, HumanInputConfig, InputChannel,
    TextInputChannel, TouchBox, TouchRng, build_human_tap_keyframes, sample_point_in_box,
};
use cua_devices_android::scrcpy::assets::{
    SCRCPY_SERVER_V4_SHA256, ScrcpyAssetDiscoveryOptions, ScrcpyAssetSource,
    resolve_scrcpy_v4_asset,
};
use cua_devices_android::scrcpy::protocol::{
    ControlMsgType, DeviceMsgType, KeyAction, MAX_SET_CLIPBOARD_BYTES, PACKET_FLAG_CONFIG,
    PACKET_FLAG_KEY_FRAME, PACKET_FLAG_SESSION, POINTER_ID_GENERIC_FINGER,
    POINTER_ID_VIRTUAL_FINGER, ScrcpyLaunchConfig, TouchAction, encode_set_clipboard, keycode,
};
use cua_devices_android::scrcpy::session::{ScrcpyV4Session, SubscriberConfig, SubscriberMode};
use cua_devices_android::{
    AndroidError, ForegroundState, RiskWallKind, VisionGuard, VisionMode, VisionPolicy,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
struct RecordedAdbCall {
    args: Vec<String>,
    stdin: Option<Vec<u8>>,
}

type MockHandler =
    Arc<dyn Fn(&[String], Option<&[u8]>) -> Result<AdbCommandOutput, AndroidError> + Send + Sync>;

struct MockAdbExecutor {
    calls: Arc<Mutex<Vec<RecordedAdbCall>>>,
    handler: MockHandler,
    per_call_delay: Duration,
}

impl MockAdbExecutor {
    fn new(
        handler: impl Fn(&[String], Option<&[u8]>) -> Result<AdbCommandOutput, AndroidError>
        + Send
        + Sync
        + 'static,
    ) -> (Arc<Self>, Arc<Mutex<Vec<RecordedAdbCall>>>) {
        Self::with_delay(Duration::ZERO, handler)
    }

    fn with_delay(
        per_call_delay: Duration,
        handler: impl Fn(&[String], Option<&[u8]>) -> Result<AdbCommandOutput, AndroidError>
        + Send
        + Sync
        + 'static,
    ) -> (Arc<Self>, Arc<Mutex<Vec<RecordedAdbCall>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let exec = Arc::new(Self {
            calls: Arc::clone(&calls),
            handler: Arc::new(handler),
            per_call_delay,
        });
        (exec, calls)
    }
}

impl AdbExecutor for MockAdbExecutor {
    fn run_adb<'a>(
        &'a self,
        args: &'a [String],
        stdin_payload: Option<&'a [u8]>,
        _timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(AndroidError::Cancelled {
                    operation: "mock_adb".to_owned(),
                });
            }
            if !self.per_call_delay.is_zero() {
                tokio::time::sleep(self.per_call_delay).await;
            }
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(RecordedAdbCall {
                    args: args.to_vec(),
                    stdin: stdin_payload.map(|b| b.to_vec()),
                });
            (self.handler)(args, stdin_payload)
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

fn err_out(code: i32, stdout: &str, stderr: &str) -> Result<AdbCommandOutput, AndroidError> {
    Ok(AdbCommandOutput {
        status_code: Some(code),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.to_owned(),
        stdout_exceeded_limit: false,
    })
}

#[derive(Debug, Clone)]
struct ReceivedControlPacket {
    msg_type: u8,
    raw: Vec<u8>,
}

enum MockServerCommand {
    SendSessionMeta { width: u32, height: u32 },
    SendFrame { is_keyframe: bool, seq_byte: u8 },
    CloseControl,
}

struct MockScrcpyServerHandle {
    addr: SocketAddr,
    ctrl_log: Arc<Mutex<Vec<ReceivedControlPacket>>>,
    cmd_tx: mpsc::UnboundedSender<MockServerCommand>,
}

/// Spawns a local loopback Mock scrcpy v4 dual-socket server (video + control) that supports
/// initial streaming plus live runtime commands (rotation SessionMeta, on-demand frames, close).
async fn spawn_mock_scrcpy_v4_server(
    device_name: &str,
    width: u32,
    height: u32,
    initial_frames: usize,
    ack_first_n_clipboards: usize,
    keyframe_period: usize,
) -> MockScrcpyServerHandle {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let received_ctrl = Arc::new(Mutex::new(Vec::new()));
    let ctrl_log = Arc::clone(&received_ctrl);
    let dev_name = device_name.to_owned();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<MockServerCommand>();
    let (ctrl_close_tx, mut ctrl_close_rx) = mpsc::unbounded_channel::<()>();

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

        // Video header: 64B device name + 4B "h264"
        let mut hdr = vec![0u8; 68];
        let name_bytes = dev_name.as_bytes();
        let copy_len = name_bytes.len().min(63);
        hdr[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
        hdr[64..68].copy_from_slice(b"h264");
        let _ = video_sock.write_all(&hdr).await;

        let write_session_meta = |w: u32, h: u32| -> [u8; 12] {
            let mut sess = [0u8; 12];
            sess[0..8].copy_from_slice(&(PACKET_FLAG_SESSION | u64::from(w)).to_be_bytes());
            sess[8..12].copy_from_slice(&h.to_be_bytes());
            sess
        };
        let _ = video_sock.write_all(&write_session_meta(width, height)).await;

        let sps_pps: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2a, 0xac, 0xd9, 0x00, 0x00, 0x00, 0x01,
            0x68, 0xee, 0x3c, 0x80,
        ];
        let mut cfg_hdr = [0u8; 12];
        cfg_hdr[0..8].copy_from_slice(&PACKET_FLAG_CONFIG.to_be_bytes());
        cfg_hdr[8..12].copy_from_slice(&(sps_pps.len() as u32).to_be_bytes());
        let _ = video_sock.write_all(&cfg_hdr).await;
        let _ = video_sock.write_all(&sps_pps).await;

        // Spawn control socket reader / ACK responder
        tokio::spawn(async move {
            let mut clip_seen = 0usize;
            let mut last_clipboard: Vec<u8> = Vec::new();
            loop {
                let mut typ = [0u8; 1];
                let read_res = tokio::select! {
                    biased;
                    _ = ctrl_close_rx.recv() => {
                        let _ = ctrl_sock.shutdown().await;
                        break;
                    }
                    r = ctrl_sock.read_exact(&mut typ) => r,
                };
                if read_res.is_err() {
                    break;
                }
                let t = typ[0];
                let mut full = vec![t];
                let ok = if t == ControlMsgType::InjectTouchEvent as u8 {
                    let mut rest = [0u8; 31];
                    let r = ctrl_sock.read_exact(&mut rest).await.is_ok();
                    full.extend_from_slice(&rest);
                    r
                } else if t == ControlMsgType::InjectScrollEvent as u8 {
                    let mut rest = [0u8; 20];
                    let r = ctrl_sock.read_exact(&mut rest).await.is_ok();
                    full.extend_from_slice(&rest);
                    r
                } else if t == ControlMsgType::InjectKeycode as u8 {
                    let mut rest = [0u8; 13];
                    let r = ctrl_sock.read_exact(&mut rest).await.is_ok();
                    full.extend_from_slice(&rest);
                    r
                } else if t == ControlMsgType::InjectText as u8 {
                    let mut len_b = [0u8; 4];
                    if ctrl_sock.read_exact(&mut len_b).await.is_err() {
                        false
                    } else {
                        let len = u32::from_be_bytes(len_b) as usize;
                        let mut body = vec![0u8; len];
                        let r = ctrl_sock.read_exact(&mut body).await.is_ok();
                        full.extend_from_slice(&len_b);
                        full.extend_from_slice(&body);
                        r
                    }
                } else if t == ControlMsgType::GetClipboard as u8 {
                    let mut copy_key = [0u8; 1];
                    let r = ctrl_sock.read_exact(&mut copy_key).await.is_ok();
                    full.extend_from_slice(&copy_key);
                    if r {
                        let mut resp = Vec::with_capacity(5 + last_clipboard.len());
                        resp.push(DeviceMsgType::Clipboard as u8);
                        resp.extend_from_slice(&(last_clipboard.len() as u32).to_be_bytes());
                        resp.extend_from_slice(&last_clipboard);
                        let _ = ctrl_sock.write_all(&resp).await;
                    }
                    r
                } else if t == ControlMsgType::SetClipboard as u8 {
                    let mut hdr_b = [0u8; 13];
                    if ctrl_sock.read_exact(&mut hdr_b).await.is_err() {
                        false
                    } else {
                        let seq = u64::from_be_bytes([
                            hdr_b[0], hdr_b[1], hdr_b[2], hdr_b[3], hdr_b[4], hdr_b[5], hdr_b[6],
                            hdr_b[7],
                        ]);
                        let len = u32::from_be_bytes([hdr_b[9], hdr_b[10], hdr_b[11], hdr_b[12]])
                            as usize;
                        let mut body = vec![0u8; len];
                        let r = ctrl_sock.read_exact(&mut body).await.is_ok();
                        full.extend_from_slice(&hdr_b);
                        full.extend_from_slice(&body);
                        if r {
                            last_clipboard = body;
                            clip_seen += 1;
                            if clip_seen <= ack_first_n_clipboards {
                                let mut ack = [0u8; 9];
                                ack[0] = DeviceMsgType::AckClipboard as u8;
                                ack[1..9].copy_from_slice(&seq.to_be_bytes());
                                let _ = ctrl_sock.write_all(&ack).await;
                            }
                        }
                        r
                    }
                } else if t == ControlMsgType::UhidCreate as u8 {
                    let mut hdr = [0u8; 7];
                    if ctrl_sock.read_exact(&mut hdr).await.is_err() {
                        false
                    } else {
                        full.extend_from_slice(&hdr);
                        let name_len = hdr[6] as usize;
                        let mut name = vec![0u8; name_len];
                        let mut desc_len_b = [0u8; 2];
                        if ctrl_sock.read_exact(&mut name).await.is_err()
                            || ctrl_sock.read_exact(&mut desc_len_b).await.is_err()
                        {
                            false
                        } else {
                            full.extend_from_slice(&name);
                            full.extend_from_slice(&desc_len_b);
                            let desc_len = u16::from_be_bytes(desc_len_b) as usize;
                            let mut desc = vec![0u8; desc_len];
                            let r = ctrl_sock.read_exact(&mut desc).await.is_ok();
                            full.extend_from_slice(&desc);
                            r
                        }
                    }
                } else if t == ControlMsgType::UhidInput as u8 {
                    let mut hdr = [0u8; 4];
                    if ctrl_sock.read_exact(&mut hdr).await.is_err() {
                        false
                    } else {
                        full.extend_from_slice(&hdr);
                        let data_len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
                        let mut data = vec![0u8; data_len];
                        let r = ctrl_sock.read_exact(&mut data).await.is_ok();
                        full.extend_from_slice(&data);
                        r
                    }
                } else if t == ControlMsgType::UhidDestroy as u8 {
                    let mut id_b = [0u8; 2];
                    let r = ctrl_sock.read_exact(&mut id_b).await.is_ok();
                    full.extend_from_slice(&id_b);
                    r
                } else if t == ControlMsgType::ResetVideo as u8
                    || t == ControlMsgType::RotateDevice as u8
                {
                    true
                } else {
                    false
                };
                if !ok {
                    break;
                }
                ctrl_log
                    .lock()
                    .unwrap()
                    .push(ReceivedControlPacket { msg_type: t, raw: full });
            }
        });

        let period = keyframe_period.max(1);
        let mut frame_idx = 0usize;
        for idx in 0..initial_frames {
            let is_key = idx % period == 0;
            let pts_us = (idx as u64) * 16_666;
            let mut payload = if is_key {
                vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, idx as u8]
            } else {
                vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, idx as u8]
            };
            payload.resize(if is_key { 4096 } else { 2048 }, (idx & 0xff) as u8);

            let mut pkt_hdr = [0u8; 12];
            let pts_flags = if is_key {
                PACKET_FLAG_KEY_FRAME | pts_us
            } else {
                pts_us
            };
            pkt_hdr[0..8].copy_from_slice(&pts_flags.to_be_bytes());
            pkt_hdr[8..12].copy_from_slice(&(payload.len() as u32).to_be_bytes());
            if video_sock.write_all(&pkt_hdr).await.is_err()
                || video_sock.write_all(&payload).await.is_err()
            {
                return;
            }
            frame_idx += 1;
            if idx > 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }

        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                MockServerCommand::SendSessionMeta { width, height } => {
                    if video_sock.write_all(&write_session_meta(width, height)).await.is_err() {
                        break;
                    }
                }
                MockServerCommand::SendFrame {
                    is_keyframe,
                    seq_byte,
                } => {
                    let pts_us = (frame_idx as u64) * 16_666;
                    frame_idx += 1;
                    let mut payload = if is_keyframe {
                        vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, seq_byte]
                    } else {
                        vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, seq_byte]
                    };
                    payload.resize(if is_keyframe { 1024 } else { 512 }, seq_byte);
                    let mut pkt_hdr = [0u8; 12];
                    let pts_flags = if is_keyframe {
                        PACKET_FLAG_KEY_FRAME | pts_us
                    } else {
                        pts_us
                    };
                    pkt_hdr[0..8].copy_from_slice(&pts_flags.to_be_bytes());
                    pkt_hdr[8..12].copy_from_slice(&(payload.len() as u32).to_be_bytes());
                    if video_sock.write_all(&pkt_hdr).await.is_err()
                        || video_sock.write_all(&payload).await.is_err()
                    {
                        break;
                    }
                }
                MockServerCommand::CloseControl => {
                    let _ = ctrl_close_tx.send(());
                }
            }
        }
    });

    MockScrcpyServerHandle {
        addr,
        ctrl_log: received_ctrl,
        cmd_tx,
    }
}

#[tokio::test]
async fn w2_01_live_focus_conflict_null_fallback_and_tier_s_risk_wall() {
    // 1. Unit verification of dumpsys focus/focusedApp conflict & null transitions.
    assert_eq!(
        parse_foreground_from_dumpsys(
            "mCurrentFocus=Window{a u0 com.android.settings/com.android.settings.Settings}\n\
             mFocusedApp=ActivityRecord{b u0 com.android.settings/.Settings t1}\n"
        ),
        ForegroundState::Settled {
            package: "com.android.settings".to_owned(),
            activity: Some("com.android.settings.Settings".to_owned()),
        }
    );
    assert!(matches!(
        parse_foreground_from_dumpsys(
            "mCurrentFocus=null\n\
             mFocusedApp=ActivityRecord{b u0 com.tencent.mm/.ui.LauncherUI t1}\n"
        ),
        ForegroundState::Transitioning {
            target_package: Some(ref p)
        } if p == "com.tencent.mm"
    ));
    assert!(matches!(
        parse_foreground_from_dumpsys(
            "mCurrentFocus=Window{a u0 NotificationShade}\n\
             mFocusedApp=ActivityRecord{b u0 com.android.settings/.Settings t1}\n"
        ),
        ForegroundState::Transitioning {
            target_package: Some(ref p)
        } if p == "com.android.settings"
    ));
    assert!(matches!(
        parse_foreground_from_dumpsys(
            "mCurrentFocus=Window{a u0 com.android.settings/com.android.settings.Settings}\n\
             mFocusedApp=ActivityRecord{b u0 com.tencent.mm/.ui.LauncherUI t1}\n"
        ),
        ForegroundState::Transitioning {
            target_package: Some(ref p)
        } if p == "com.tencent.mm"
    ));

    // 2. End-to-end live focus enforcement on dump_accessibility_tree!
    let live_dumpsys = Arc::new(Mutex::new(
        "mCurrentFocus=Window{a u0 com.android.settings/com.android.settings.Settings}\n\
         mFocusedApp=ActivityRecord{b u0 com.android.settings/.Settings t1}\n"
            .to_owned(),
    ));
    let fail_dev_tty = Arc::new(AtomicBool::new(false));
    let fail_fallback_dump = Arc::new(AtomicBool::new(false));
    let settings_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hierarchy rotation="0">
  <node text="显示" resource-id="android:id/title" class="android.widget.TextView"
        package="com.android.settings" content-desc="" clickable="true" enabled="true"
        bounds="[48,200][1032,340]" />
</hierarchy>"#;

    let dumpsys_ref = Arc::clone(&live_dumpsys);
    let tty_flag = Arc::clone(&fail_dev_tty);
    let fb_flag = Arc::clone(&fail_fallback_dump);
    let (exec, calls) = MockAdbExecutor::new(move |args, _| {
        if args.ends_with(&["dumpsys".to_owned(), "window".to_owned(), "displays".to_owned()]) {
            return ok_out(&dumpsys_ref.lock().unwrap());
        }
        if args.iter().any(|a| a == "uiautomator") {
            if args.last().map(String::as_str) == Some("/dev/tty") {
                if tty_flag.load(Ordering::Acquire) {
                    return err_out(1, "", "ERROR: could not dump to /dev/tty");
                }
                return ok_out(settings_xml);
            }
            if fb_flag.load(Ordering::Acquire) {
                return err_out(1, "", "ERROR: idle state timeout");
            }
            return ok_out("UI hierchary dumped to tmp\n");
        }
        if args.len() >= 4 && args[3] == "cat" {
            return ok_out(settings_xml);
        }
        ok_out("")
    });

    let client = AndroidAdbClient::with_executor(exec);
    let guard = VisionGuard::new(VisionPolicy {
        tier_s_packages: cua_devices_android::DEFAULT_TIER_S_PACKAGES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        ..VisionPolicy::default()
    });
    let cancel = CancellationToken::new();

    let count_uiautomator = || {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.args.iter().any(|a| a == "uiautomator"))
            .count()
    };

    // Positive control: live Settings -> succeeds, count=1, calls=1
    let dump = client
        .dump_accessibility_tree("DEMO_PHONE_01", &guard, None, cancel.clone())
        .await
        .expect("live Settings must allow a11y dump");
    assert_eq!(dump.nodes.len(), 1);
    assert_eq!(guard.a11y_requests_count(), 1);
    assert_eq!(count_uiautomator(), 1);

    // Forged override attack: live phone is WeChat, caller passes fake Settings override -> MUST BLOCK!
    *live_dumpsys.lock().unwrap() =
        "mCurrentFocus=Window{a u0 com.tencent.mm/com.tencent.mm.ui.LauncherUI}\n\
         mFocusedApp=ActivityRecord{b u0 com.tencent.mm/.ui.LauncherUI t2}\n"
            .to_owned();
    let err = client
        .dump_accessibility_tree(
            "DEMO_PHONE_01",
            &guard,
            Some(ForegroundState::settled("com.android.settings")),
            cancel.clone(),
        )
        .await
        .expect_err("forged foreground_override MUST NOT bypass live Tier S focus");
    assert!(matches!(err, AndroidError::TierSBlocked { .. }));
    assert_eq!(guard.a11y_requests_count(), 1);
    assert_eq!(count_uiautomator(), 1);

    // Live null focus + WeChat focusedApp -> Transitioning -> MUST BLOCK!
    *live_dumpsys.lock().unwrap() =
        "mCurrentFocus=null\nmFocusedApp=ActivityRecord{b u0 com.tencent.mm/.ui.LauncherUI t2}\n"
            .to_owned();
    assert!(matches!(
        client
            .dump_accessibility_tree("DEMO_PHONE_01", &guard, None, cancel.clone())
            .await,
        Err(AndroidError::TierSBlocked { .. })
    ));
    assert_eq!(guard.a11y_requests_count(), 1);
    assert_eq!(count_uiautomator(), 1);

    // Fallback dump path on live Settings: /dev/tty fails -> counts BOTH calls & uses unique tmp file!
    *live_dumpsys.lock().unwrap() =
        "mCurrentFocus=Window{a u0 com.android.settings/com.android.settings.Settings}\n\
         mFocusedApp=ActivityRecord{b u0 com.android.settings/.Settings t1}\n"
            .to_owned();
    fail_dev_tty.store(true, Ordering::Release);
    let fb_dump = client
        .dump_accessibility_tree("DEMO_PHONE_01", &guard, None, cancel.clone())
        .await
        .expect("fallback dump should succeed when dump2 + cat succeed");
    assert_eq!(fb_dump.nodes.len(), 1);
    // 1 initial + 1 (/dev/tty) + 1 (fallback unique tmp) = 3!
    assert_eq!(guard.a11y_requests_count(), 3);
    assert_eq!(count_uiautomator(), 3);
    let recorded = calls.lock().unwrap().clone();
    let tmp_dump_arg = recorded
        .iter()
        .find_map(|c| {
            c.args
                .last()
                .filter(|a| a.starts_with("/data/local/tmp/dive_window_dump_"))
                .cloned()
        })
        .expect("fallback must use unique PID+seq tmp path");
    assert_ne!(tmp_dump_arg, "/data/local/tmp/dive_window_dump.xml");
    assert!(
        recorded
            .iter()
            .any(|c| c.args.iter().any(|a| a == "rm") && c.args.contains(&tmp_dump_arg)),
        "fallback must always rm -f the unique tmp file"
    );

    // Fallback dump failure must error AND still rm -f without calling `cat` on stale XML!
    let cats_before = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.args.get(3).map(String::as_str) == Some("cat"))
        .count();
    fail_fallback_dump.store(true, Ordering::Release);
    assert!(
        client
            .dump_accessibility_tree("DEMO_PHONE_01", &guard, None, cancel.clone())
            .await
            .is_err()
    );
    let cats_after = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.args.get(3).map(String::as_str) == Some("cat"))
        .count();
    assert_eq!(cats_before, cats_after, "failed fallback dump must NEVER cat stale XML");

    // 3. Opted-in Tier S risk wall enforces 0 retries even when risk_wall_max_retries = 1!
    let retry_policy = VisionPolicy {
        tier_s_packages: cua_devices_android::DEFAULT_TIER_S_PACKAGES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        risk_wall_max_retries: 1,
        ..VisionPolicy::default()
    };
    let retry_guard = VisionGuard::new(retry_policy);
    let tier_s_decision = retry_guard.handle_risk_wall_for(
        &ForegroundState::settled("com.tencent.mm"),
        RiskWallKind::BaxiaOrPunish,
        0,
    );
    assert!(!tier_s_decision.allow_retry);
    assert_eq!(tier_s_decision.retries_remaining, 0);
    assert!(tier_s_decision.require_human_handoff);

    // Symmetric non-Tier-S check: Settings allows 1 configured retry when mode is Auto
    let normal_decision = retry_guard.handle_risk_wall_for(
        &ForegroundState::settled("com.android.settings"),
        RiskWallKind::SliderCaptcha,
        0,
    );
    assert!(normal_decision.allow_retry);
    assert_eq!(normal_decision.retries_remaining, 1);

    // VisionMode::VisionOnly blocks even Settings with 0 retries
    let vo_guard = VisionGuard::new(VisionPolicy {
        mode: VisionMode::VisionOnly,
        risk_wall_max_retries: 2,
        ..VisionPolicy::default()
    });
    let vo_decision = vo_guard.handle_risk_wall_for(
        &ForegroundState::settled("com.android.settings"),
        RiskWallKind::SliderCaptcha,
        0,
    );
    assert!(!vo_decision.allow_retry);
    assert_eq!(vo_decision.retries_remaining, 0);
}

#[tokio::test]
async fn w2_02_dual_coordinate_space_device_vs_video_and_landscape_rotation() {
    // Pure math check on Xiaomi 12S Ultra (1080x2400) & 14 Ultra (1440x3200) -> 486x1080 video.
    let g12 = DisplayGeometry::new((1080, 2400), (486, 1080), 1);
    assert_eq!(g12.map_device_to_video(540, 1200), (243, 540, 486, 1080));
    let g14 = DisplayGeometry::new((1440, 3200), (486, 1080), 1);
    assert_eq!(g14.map_device_to_video(720, 1600), (243, 540, 486, 1080));
    // Landscape video 1080x486 flips device_size to 2400x1080!
    let g12_land = DisplayGeometry::new((1080, 2400), (1080, 486), 2);
    assert_eq!((g12_land.device_width, g12_land.device_height), (2400, 1080));
    assert_eq!(g12_land.map_device_to_video(1200, 540), (540, 243, 1080, 486));

    // Wire-level verification against Mock scrcpy v4 server outputting 486x1080 video!
    let srv = spawn_mock_scrcpy_v4_server("Xiaomi 14 Ultra", 486, 1080, 2, 1, 30).await;
    let session = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_02",
        srv.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let (adb_exec, adb_calls) = MockAdbExecutor::new(|_, _| ok_out(""));
    let adb = AndroidAdbClient::with_executor(adb_exec);
    let ctrl = session.control().unwrap().clone();
    let router = AndroidInputRouter::new("DEMO_PHONE_02", adb, Some(ctrl))
        .with_human_config(HumanInputConfig::raw_passthrough());

    // 1. Tap in safe zone at physical (720, 1600) on 1440x3200 -> scrcpy wire MUST receive (243, 540) @ 486x1080!
    let rec = router
        .tap(720, 1600, 1440, 3200, Some(true), false, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(rec.channel, InputChannel::ScrcpyV4);
    assert_eq!(rec.duration_ms, 0, "raw tap default hold_ms must be 0");

    // 2. Scroll at physical (720, 1600) on 1440x3200 -> scrcpy wire MUST receive (243, 540) @ 486x1080!
    router
        .scroll(720, 1600, 1440, 3200, 0.0, -2.0, &CancellationToken::new())
        .unwrap();

    // 3. Default policy keeps bottom bar on ScrcpyV4; explicit `hyperos_compat` routes bottom edge
    //    at physical (720, 3150) on 1440x3200 (margin=134px -> y>=3066) to ADB with physical coords!
    router.set_bottom_edge_policy(BottomEdgePolicy::hyperos_compat());
    let bot = router
        .tap(720, 3150, 1440, 3200, Some(true), false, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(bot.channel, InputChannel::AdbInputFallback);
    let adb_recorded = adb_calls.lock().unwrap().clone();
    assert_eq!(adb_recorded.len(), 1);
    assert!(
        adb_recorded[0]
            .args
            .ends_with(&["input".into(), "tap".into(), "720".into(), "3150".into()]),
        "ADB fallback must use physical device_size coords: {:?}",
        adb_recorded[0].args
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    {
        let pkts = srv.ctrl_log.lock().unwrap();
        let touch = pkts
            .iter()
            .find(|p| p.msg_type == ControlMsgType::InjectTouchEvent as u8)
            .expect("touch packet received");
        let tx = i32::from_be_bytes(touch.raw[10..14].try_into().unwrap());
        let ty = i32::from_be_bytes(touch.raw[14..18].try_into().unwrap());
        let tw = u16::from_be_bytes(touch.raw[18..20].try_into().unwrap());
        let th = u16::from_be_bytes(touch.raw[20..22].try_into().unwrap());
        assert_eq!((tx, ty, tw, th), (243, 540, 486, 1080));

        let scroll = pkts
            .iter()
            .find(|p| p.msg_type == ControlMsgType::InjectScrollEvent as u8)
            .expect("scroll packet received");
        let sx = i32::from_be_bytes(scroll.raw[1..5].try_into().unwrap());
        let sy = i32::from_be_bytes(scroll.raw[5..9].try_into().unwrap());
        let sw = u16::from_be_bytes(scroll.raw[9..11].try_into().unwrap());
        let sh = u16::from_be_bytes(scroll.raw[11..13].try_into().unwrap());
        assert_eq!((sx, sy, sw, sh), (243, 540, 486, 1080));
    }

    // 4. Mid-gesture rotation invalidates old geometry_rev & releases old pointer cleanly!
    router.pointer_down(0, 720, 1600, 1440, 3200, false).unwrap();
    let rev_before = session.video_geometry().geometry_rev;
    let _ = srv.cmd_tx.send(MockServerCommand::SendSessionMeta {
        width: 1080,
        height: 486,
    });
    for _ in 0..40 {
        if session.video_geometry().geometry_rev > rev_before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(session.video_geometry().geometry_rev > rev_before);
    let rot_err = router
        .pointer_move(0, 800, 1500)
        .expect_err("pointer_move across geometry_rev change must reject and release");
    assert!(matches!(rot_err, AndroidError::Protocol(_)));

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn w2_03_identity_cache_transport_rebind_mdns_clue_only_and_parallel_probe() {
    // Part A: Same TCP address 127.0.0.1:5555 switches from transport_id:1 (Phone A)
    // to transport_id:2 (Phone B) within 50ms -> cache MUST NOT return stale Phone A!
    let phase = Arc::new(AtomicUsize::new(0));
    let phase_ref = Arc::clone(&phase);
    let (exec, _calls) = MockAdbExecutor::new(move |args, _| {
        let p = phase_ref.load(Ordering::Acquire);
        if args == ["devices", "-l"] {
            return if p == 0 {
                ok_out(
                    "List of devices attached\n\
                     127.0.0.1:5555 device model:2203121C transport_id:1\n\
                     adb-DEMO_PHONE_01-Spoof1._adb-tls-connect._tcp. device model:24031PN0DC transport_id:9\n\
                     adb-off12345-Off01._adb-tls-connect._tcp. offline transport_id:10\n",
                )
            } else {
                ok_out(
                    "List of devices attached\n\
                     127.0.0.1:5555 device model:24031PN0DC transport_id:2\n",
                )
            };
        }
        if args.len() == 5 && args[0] == "-s" && args[3] == "getprop" {
            return match (p, args[1].as_str()) {
                (0, "127.0.0.1:5555") => ok_out("DEMO_PHONE_01\n"),
                // Spoofed mDNS name claims DEMO_PHONE_01, but live ro.serialno is DEMO_PHONE_02!
                (0, "adb-DEMO_PHONE_01-Spoof1._adb-tls-connect._tcp.") => ok_out("DEMO_PHONE_02\n"),
                (1, "127.0.0.1:5555") => ok_out("DEMO_PHONE_02\n"),
                _ => ok_out(""),
            };
        }
        ok_out("")
    });

    let client = AndroidAdbClient::with_executor(exec);
    let cancel = CancellationToken::new();

    let devs0 = client.discover_canonical_devices(cancel.clone()).await.unwrap();
    // Spoofed online mDNS endpoint MUST be canonicalized by ro.serialno -> DEMO_PHONE_02, NOT DEMO_PHONE_01!
    let p14 = devs0.iter().find(|d| d.canonical_serial == "DEMO_PHONE_02").unwrap();
    assert!(p14.hardware_verified);
    assert_eq!(p14.endpoints[0].transport, AndroidTransportKind::WirelessMdns);
    // Offline mDNS endpoint is clue-only (hardware_verified = false)!
    let off = devs0.iter().find(|d| d.canonical_serial == "off12345").unwrap();
    assert!(!off.hardware_verified);
    assert!(!off.is_online());

    // Immediately switch 127.0.0.1:5555 to transport_id:2 (Phone B) within <10ms!
    phase.store(1, Ordering::Release);
    let devs1 = client.discover_canonical_devices(cancel.clone()).await.unwrap();
    assert_eq!(devs1.len(), 1);
    assert_eq!(devs1[0].canonical_serial, "DEMO_PHONE_02");
    // Locked to old phone DEMO_PHONE_01 -> MUST fail Offline instead of binding to Phone B!
    let err = resolve_phone_target("phone:auto", &devs1, None, Some("DEMO_PHONE_01"))
        .expect_err("must not reuse stale cache across transport_id change");
    assert!(matches!(err, AndroidError::Offline { .. }));

    // Part B: Parallel probing of 3 online endpoints (120ms delay each -> finishes < 320ms, not >= 360ms).
    let (slow_exec, _) = MockAdbExecutor::with_delay(Duration::from_millis(120), |args, _| {
        if args == ["devices", "-l"] {
            return ok_out(
                "List of devices attached\n\
                 usb1 device transport_id:1\n\
                 usb2 device transport_id:2\n\
                 usb3 device transport_id:3\n",
            );
        }
        if args.len() == 5 && args[3] == "getprop" {
            return ok_out(&format!("{}\n", args[1]));
        }
        ok_out("")
    });
    let slow_client = AndroidAdbClient::with_executor(slow_exec);
    let t0 = Instant::now();
    let parallel_devs = slow_client
        .discover_canonical_devices(cancel)
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(parallel_devs.len(), 3);
    // 1x 120ms for devices -l + 1x 120ms parallel getprop ≈ 240ms (serial would be 4x 120ms = 480ms).
    assert!(
        elapsed < Duration::from_millis(400),
        "expected parallel ro.serialno probing, took {elapsed:?}"
    );
}

#[tokio::test]
async fn w2_04_pre_cancelled_zero_packets_and_three_exit_paths_deliver_78b_up() {
    // 1. Pre-cancelled CancellationToken -> 0 bytes on control socket across all input methods!
    let srv = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let session = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let (adb_exec, adb_calls) = MockAdbExecutor::new(|_, _| ok_out(""));
    let router = AndroidInputRouter::new(
        "DEMO_PHONE_01",
        AndroidAdbClient::with_executor(adb_exec),
        session.control().cloned(),
    );

    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    assert!(matches!(
        router.tap(540, 1200, 1080, 2400, Some(true), false, pre_cancel.clone()).await,
        Err(AndroidError::Cancelled { .. })
    ));
    assert!(matches!(
        router.long_press(540, 1200, 1080, 2400, 400, false, pre_cancel.clone()).await,
        Err(AndroidError::Cancelled { .. })
    ));
    assert!(matches!(
        router
            .swipe(540, 1400, 540, 800, 1080, 2400, Some(200), Some(true), false, pre_cancel.clone())
            .await,
        Err(AndroidError::Cancelled { .. })
    ));
    assert!(matches!(
        router.type_text("你好", false, Duration::from_millis(100), pre_cancel.clone()).await,
        Err(AndroidError::Cancelled { .. })
    ));
    assert!(matches!(
        router.scroll(540, 1200, 1080, 2400, 0.0, 1.0, &pre_cancel),
        Err(AndroidError::Cancelled { .. })
    ));
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(srv.ctrl_log.lock().unwrap().len(), 0, "pre-cancelled operations must send 0 packets");
    assert_eq!(adb_calls.lock().unwrap().len(), 0);

    // 2. Exit Path A: shutdown().await with 2 held pointers + 1 held key -> 78B UP packets flushed!
    let ctrl = session.control().unwrap();
    ctrl.send_touch(TouchAction::Down, 0, 100, 200, 486, 1080, 1).unwrap();
    ctrl.send_touch(TouchAction::Down, 1, 300, 500, 486, 1080, 1).unwrap();
    ctrl.send_keycode(KeyAction::Down, keycode::VOLUME_UP, 0, 0).unwrap();
    let _ = session.shutdown().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_78b_up_delivered(&srv.ctrl_log);

    // 3. Exit Path B: direct Drop (runs on current_thread Tokio!) -> sync emergency flush delivers 78B UP!
    let srv_drop = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let sess_drop = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv_drop.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    {
        let c = sess_drop.control().unwrap();
        c.send_touch(TouchAction::Down, 0, 100, 200, 486, 1080, 1).unwrap();
        c.send_touch(TouchAction::Down, 1, 300, 500, 486, 1080, 1).unwrap();
        c.send_keycode(KeyAction::Down, keycode::VOLUME_UP, 0, 0).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    drop(sess_drop);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_78b_up_delivered(&srv_drop.ctrl_log);

    // 4. Exit Path C: peer closes control socket -> release_all_and_flush reports unknown_delivery = true!
    let srv_dead = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let sess_dead = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv_dead.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let c_dead = sess_dead.control().unwrap().clone();
    c_dead.send_touch(TouchAction::Down, 0, 100, 200, 486, 1080, 1).unwrap();
    let _ = srv_dead.cmd_tx.send(MockServerCommand::CloseControl);
    for _ in 0..40 {
        if c_dead.is_closed() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let receipt = c_dead.release_all_and_flush(Duration::from_millis(150)).await;
    assert_eq!(receipt.released_pointer_slots, vec![0]);
    assert!(!receipt.delivered);
    assert!(receipt.unknown_delivery);
    let _ = sess_dead.shutdown().await;
}

fn assert_78b_up_delivered(ctrl_log: &Arc<Mutex<Vec<ReceivedControlPacket>>>) {
    let pkts = ctrl_log.lock().unwrap();
    let up_bytes: usize = pkts
        .iter()
        .filter(|p| {
            (p.msg_type == ControlMsgType::InjectTouchEvent as u8
                && p.raw.get(1).copied() == Some(TouchAction::Up as u8))
                || (p.msg_type == ControlMsgType::InjectKeycode as u8
                    && p.raw.get(1).copied() == Some(KeyAction::Up as u8))
        })
        .map(|p| p.raw.len())
        .sum();
    assert_eq!(up_bytes, 32 + 32 + 14, "expected 78B of UP packets (2 touch + 1 key)");

    let up_ids: Vec<i64> = pkts
        .iter()
        .filter(|p| {
            p.msg_type == ControlMsgType::InjectTouchEvent as u8
                && p.raw.get(1).copied() == Some(TouchAction::Up as u8)
        })
        .map(|p| i64::from_be_bytes(p.raw[2..10].try_into().unwrap()))
        .collect();
    assert!(up_ids.contains(&POINTER_ID_GENERIC_FINGER));
    assert!(up_ids.contains(&POINTER_ID_VIRTUAL_FINGER));
}

#[tokio::test]
async fn w2_05_drop_immediately_closes_subscribers_and_post_close_subscribe_returns_eof() {
    let srv = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 0, 30).await;
    let session = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let mut sub = session.subscribe_video(SubscriberConfig::full_rate_h264("live"));
    // Drain initial replayed frame(s)
    while tokio::time::timeout(Duration::from_millis(40), sub.recv())
        .await
        .ok()
        .flatten()
        .is_some()
    {}

    // Drop session -> subscriber must see immediate None (EOF) without hanging!
    drop(session);
    let eof = tokio::time::timeout(Duration::from_millis(150), sub.recv())
        .await
        .expect("drop must immediately close subscriber channel");
    assert!(eof.is_none());

    // Post-shutdown subscribe_video must return immediately-closed channel with zero stale replay!
    let srv2 = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 0, 30).await;
    let session2 = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv2.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let _ = session2.shutdown().await;
    let mut after_sub = session2.subscribe_video(SubscriberConfig::full_rate_h264("late-closed"));
    let res = tokio::time::timeout(Duration::from_millis(100), after_sub.recv())
        .await
        .expect("post-shutdown subscribe must return immediate EOF");
    assert!(res.is_none(), "closed session must NEVER replay stale keyframe");
}

#[tokio::test]
async fn w2_06_bottom_edge_healthy_scrcpy_single_channel_multitouch_and_true_long_press() {
    // Default policy is disabled (normal bottom bar stays on scrcpy); opt-in `hyperos_compat`
    // enables bottom-edge ADB routing explicitly per device.
    let default_policy = BottomEdgePolicy::default();
    assert!(!default_policy.enabled);
    assert_eq!(default_policy.margin_px(2400), 0);
    assert!(!default_policy.is_in_bottom_edge(2350, 2400));

    let policy = BottomEdgePolicy::hyperos_compat();
    assert_eq!(policy.margin_px(2400), 101);
    assert!(!policy.is_in_bottom_edge(2298, 2400));
    assert!(policy.is_in_bottom_edge(2299, 2400));

    // Raw tap default hold_ms is 0; humanized stays in 44%x44% core.
    let mut rng = TouchRng::seeded(42);
    let raw_plan =
        build_human_tap_keyframes(500, 600, 1080, 2400, None, &HumanInputConfig::raw_passthrough(), &mut rng);
    assert_eq!(raw_plan.hold_ms, 0);
    let box_wide = TouchBox {
        x: 100,
        y: 500,
        width: 800,
        height: 200,
    };
    let mut unique = std::collections::HashSet::new();
    for _ in 0..80 {
        let (px, py) = sample_point_in_box(box_wide, &HumanInputConfig::default(), &mut rng);
        assert!((404..=596).contains(&px));
        assert!((556..=644).contains(&py));
        unique.insert((px, py));
    }
    assert!(unique.len() > 5);

    // Healthy scrcpy control handle (inject_events_blocked = false throughout bottom-edge tests!).
    let srv = spawn_mock_scrcpy_v4_server("Xiaomi 14 Ultra", 486, 1080, 2, 1, 30).await;
    let session = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_02",
        srv.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let (adb_exec, adb_calls) = MockAdbExecutor::new(|_, _| ok_out(""));
    let ctrl = session.control().unwrap().clone();
    assert!(!ctrl.is_inject_events_blocked());
    let router = AndroidInputRouter::new("DEMO_PHONE_02", AndroidAdbClient::with_executor(adb_exec), Some(ctrl.clone()))
        .with_bottom_edge_policy(BottomEdgePolicy::hyperos_compat())
        .with_rng(TouchRng::seeded(7));

    // Case 1: Primary finger starts in HyperOS bottom edge (y=2350) on HEALTHY scrcpy -> AdbBuffered!
    let ch_primary = router.pointer_down(0, 540, 2350, 1080, 2400, false).unwrap();
    assert_eq!(ch_primary, InputChannel::AdbInputFallback);

    // While primary finger is locked to AdbBuffered, secondary finger (slot 1) MUST be rejected
    // (never split slot 0 on ADB + slot 1 on scrcpy!) with ZERO scrcpy touch packets!
    let split_err = router
        .pointer_down(1, 300, 900, 1080, 2400, false)
        .expect_err("must reject secondary finger when primary gesture is on ADB");
    assert!(matches!(split_err, AndroidError::InjectEventsBlocked { .. }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        srv.ctrl_log
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.msg_type == ControlMsgType::InjectTouchEvent as u8)
            .count(),
        0,
        "rejected split multi-touch must emit 0 scrcpy touch packets"
    );

    // Hold primary finger >= 270ms at same spot -> pointer_up must emit ADB stationary `input swipe` (true long press)!
    tokio::time::sleep(Duration::from_millis(270)).await;
    let ch_up = router
        .pointer_up(0, 542, 2352, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(ch_up, InputChannel::AdbInputFallback);
    {
        let calls = adb_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].args.contains(&"swipe".to_owned()),
            "long-held AdbBuffered pointer_up must emit stationary input swipe, got {:?}",
            calls[0].args
        );
    }

    // Case 2: Explicit long_press on both scrcpy (safe zone) and ADB fallback (bottom edge).
    let t_lp = Instant::now();
    let lp_scrcpy = router
        .long_press(540, 1200, 1080, 2400, 180, false, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(lp_scrcpy.channel, InputChannel::ScrcpyV4);
    assert!(t_lp.elapsed() >= Duration::from_millis(160));

    let lp_adb = router
        .long_press(540, 2350, 1080, 2400, 350, false, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(lp_adb.channel, InputChannel::AdbInputFallback);
    {
        let calls = adb_calls.lock().unwrap();
        let last = calls.last().unwrap();
        assert!(
            last.args.ends_with(&[
                "input".into(),
                "swipe".into(),
                "540".into(),
                "2350".into(),
                "540".into(),
                "2350".into(),
                "350".into()
            ]),
            "ADB long_press must invoke stationary input swipe with duration_ms, got {:?}",
            last.args
        );
    }

    // Case 3: Mid-gesture lock when starting in safe zone (scrcpy) and dragging into bottom edge + blocked.
    let adb_before = adb_calls.lock().unwrap().len();
    assert_eq!(
        router.pointer_down(0, 540, 1200, 1080, 2400, false).unwrap(),
        InputChannel::ScrcpyV4
    );
    ctrl.mark_inject_events_blocked();
    assert_eq!(router.pointer_move(0, 540, 2360).unwrap(), InputChannel::ScrcpyV4);
    assert_eq!(
        router.pointer_up(0, 540, 2360, CancellationToken::new()).await.unwrap(),
        InputChannel::ScrcpyV4
    );
    assert_eq!(adb_calls.lock().unwrap().len(), adb_before);

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn w2_07_contiguous_epoch_replay_broken_epoch_reset_video_and_keyframes_only_mode() {
    // Part A: Within <= 12 deltas after IDR -> late joiner receives exact contiguous [IDR, P1..P4]!
    let srv = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 5, 0, 50).await;
    let session = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    // Wait until all 5 initial frames (1 IDR + 4 P-frames) are recorded in epoch.
    for _ in 0..50 {
        if session.frames_received() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(session.frames_received(), 5);

    let mut late_ok = session.subscribe_video(SubscriberConfig::full_rate_h264("late-contiguous"));
    let mut seqs = Vec::new();
    for _ in 0..5 {
        let f = tokio::time::timeout(Duration::from_millis(300), late_ok.recv())
            .await
            .expect("contiguous replay frame")
            .expect("some frame");
        seqs.push((f.seq, f.is_keyframe));
    }
    assert_eq!(
        seqs,
        vec![(0, true), (1, false), (2, false), (3, false), (4, false)],
        "late subscriber within 12 deltas must receive unbroken [IDR, P1..P4] chain"
    );

    // Push 11 more P-frames (total 15 deltas > MAX_EPOCH_DELTAS=12) -> epoch_broken = true!
    for i in 5u8..16u8 {
        let _ = srv.cmd_tx.send(MockServerCommand::SendFrame {
            is_keyframe: false,
            seq_byte: i,
        });
    }
    for _ in 0..50 {
        if session.frames_received() >= 16 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(session.frames_received(), 16);

    // Late joiner after broken epoch MUST NOT receive orphaned P-frames AND must trigger RESET_VIDEO!
    let mut late_broken = session.subscribe_video(SubscriberConfig::full_rate_h264("late-broken"));
    let _ = srv.cmd_tx.send(MockServerCommand::SendFrame {
        is_keyframe: false,
        seq_byte: 99,
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        late_broken.try_recv().is_none(),
        "late subscriber on broken epoch must drop orphaned P-frames until fresh IDR"
    );
    assert!(
        srv.ctrl_log
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.msg_type == ControlMsgType::ResetVideo as u8),
        "broken epoch late join must send ControlMsgType::ResetVideo"
    );
    // Fresh IDR arrives -> late_broken immediately resumes cleanly!
    let _ = srv.cmd_tx.send(MockServerCommand::SendFrame {
        is_keyframe: true,
        seq_byte: 100,
    });
    let resumed = tokio::time::timeout(Duration::from_millis(300), late_broken.recv())
        .await
        .expect("fresh IDR delivered")
        .expect("some frame");
    assert!(resumed.is_keyframe);
    let _ = session.shutdown().await;

    // Part B: Slow subscriber + KeyframesOnly tile observer never stall fast 60fps H.264 stream!
    let total_frames = 95usize;
    let srv_fan =
        spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, total_frames, 0, 30).await;
    let sess_fan = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv_fan.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let mut fast_sub = sess_fan.subscribe_video(SubscriberConfig {
        name: "fast-60fps".to_owned(),
        queue_capacity: 128,
        max_buffered_bytes: 0,
        mode: SubscriberMode::FullH264,
    });
    let slow_sub = sess_fan.subscribe_video(SubscriberConfig {
        name: "stalled-slow".to_owned(),
        queue_capacity: 2,
        max_buffered_bytes: 4096,
        mode: SubscriberMode::FullH264,
    });
    let mut tile_sub = sess_fan.subscribe_video(SubscriberConfig::keyframes_only("tile-keyframes"));

    let t0 = Instant::now();
    let mut fast_count = 0usize;
    let mut tile_count = 0usize;
    let target_min = total_frames - 10;
    while fast_count < target_min && t0.elapsed() < Duration::from_secs(3) {
        if let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(200), fast_sub.recv()).await
        {
            fast_count += 1;
        } else {
            break;
        }
        while let Some(tf) = tile_sub.try_recv() {
            assert!(tf.is_keyframe, "KeyframesOnly mode must NEVER deliver P-frames");
            tile_count += 1;
        }
    }
    while let Some(tf) = tile_sub.try_recv() {
        assert!(tf.is_keyframe);
        tile_count += 1;
    }

    assert!(fast_count >= target_min);
    assert_eq!(fast_sub.dropped_frames(), 0);
    assert!(slow_sub.dropped_frames() > 20);
    assert!(tile_count >= 1 && tile_count < fast_count, "tile_count={tile_count}, fast={fast_count}");
    let _ = sess_fan.shutdown().await;
}

#[tokio::test]
async fn w2_08_adb_exit_codes_secure_keyguard_no_dismiss_and_ime_quoting_readback() {
    // 1. Offline device returns Err(Offline) instead of fabricating unlocked=true or Ok(())!
    let (off_exec, _) =
        MockAdbExecutor::new(|_, _| err_out(1, "", "error: device 'DEMO_PHONE_01' not found"));
    let off_client = AndroidAdbClient::with_executor(off_exec);
    let cancel = CancellationToken::new();
    assert!(matches!(
        off_client.screen_state("DEMO_PHONE_01", cancel.clone()).await,
        Err(AndroidError::Offline { .. })
    ));
    assert!(matches!(
        off_client.query_ime("DEMO_PHONE_01", cancel.clone()).await,
        Err(AndroidError::Offline { .. })
    ));
    assert!(matches!(
        off_client
            .set_rotation(
                "DEMO_PHONE_01",
                cua_devices_android::adb::DeviceRotation::Portrait,
                cancel.clone()
            )
            .await,
        Err(AndroidError::Offline { .. })
    ));
    assert!(matches!(
        off_client.sleep("DEMO_PHONE_01", cancel.clone()).await,
        Err(AndroidError::Offline { .. })
    ));

    // 2. Secure keyguard MUST NOT call `wm dismiss-keyguard` OR `input swipe`!
    // 3. IME `$` inner-class quoting + ensure_clean_ime readback verification before disable!
    let (exec, calls) = MockAdbExecutor::new(|args, _| {
        if args.ends_with(&["dumpsys".to_owned(), "power".to_owned()]) {
            return ok_out("mWakefulness=Awake\nDisplay Power: state=ON\n");
        }
        if args.ends_with(&["dumpsys".to_owned(), "window".to_owned(), "policy".to_owned()]) {
            return ok_out("KeyguardServiceDelegate\n  showing=true\n  occluded=false\n  secure=true\n");
        }
        if args.ends_with(&["wm".to_owned(), "size".to_owned()]) {
            return ok_out("Physical size: 1080x2400\n");
        }
        if args.ends_with(&[
            "settings".to_owned(),
            "get".to_owned(),
            "secure".to_owned(),
            "default_input_method".to_owned(),
        ]) {
            // Simulates `ime set` silently failing to apply: readback still returns AdbIME!
            return ok_out("com.android.adbkeyboard/.AdbIME\n");
        }
        if args.ends_with(&["ime".to_owned(), "list".to_owned(), "-s".to_owned()]) {
            return ok_out("com.android.adbkeyboard/.AdbIME\ncom.sohu.inputmethod.sogou/.SogouIME$Inner\n");
        }
        ok_out("")
    });
    let client = AndroidAdbClient::with_executor(exec);

    let wake = client.wake("DEMO_PHONE_01", true, cancel.clone()).await.unwrap();
    assert!(!wake.unlocked);
    assert_eq!(wake.reason.as_deref(), Some("secure_keyguard"));
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.args.iter().any(|a| a == "dismiss-keyguard" || a == "swipe")),
        "secure keyguard must NEVER invoke wm dismiss-keyguard or blind swipe"
    );

    // set_ime with `$` inner class MUST single-quote it via build_shell_command!
    let _ = client
        .set_ime(
            "DEMO_PHONE_01",
            "com.sohu.inputmethod.sogou/.SogouIME$Inner",
            cancel.clone(),
        )
        .await
        .unwrap();
    assert!(
        calls.lock().unwrap().iter().any(|c| {
            c.args.last().map(String::as_str)
                == Some("'ime' 'set' 'com.sohu.inputmethod.sogou/.SogouIME$Inner'")
        }),
        "set_ime must POSIX single-quote IME IDs containing '$'"
    );

    // ensure_clean_ime when readback does NOT reflect the restored IME MUST NOT call `ime disable`!
    let clean = client.ensure_clean_ime("DEMO_PHONE_01", cancel).await.unwrap();
    assert!(!clean.changed);
    assert_eq!(clean.reason.as_deref(), Some("ime_switch_not_applied"));
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.args.iter().any(|a| a.contains("disable"))),
        "must NOT disable previous ADB IME when readback confirms switch did not apply"
    );

    // Oversized clipboard payload MUST return Err(InvalidArguments) instead of silently truncating!
    let oversized = "中".repeat((MAX_SET_CLIPBOARD_BYTES / 3) + 10);
    assert!(matches!(
        encode_set_clipboard(1, true, &oversized),
        Err(AndroidError::InvalidArguments(_))
    ));
}

#[tokio::test]
async fn pair_connect_disconnect_shell_and_clipboard_ack_honesty() {
    // 1. Pair over stdin only + secret redaction
    let secret_code = "948271";
    let (exec, calls) = MockAdbExecutor::new(move |args, stdin| {
        if args.first().map(String::as_str) == Some("pair") {
            let stdin_str = stdin
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            if stdin_str.trim() == "948271" {
                return err_out(
                    1,
                    "Enter pairing code: Failed: invalid code 948271",
                    "error: pairing rejected for 948271",
                );
            }
            return ok_out("Enter pairing code: Successfully paired to 192.168.1.50:37000");
        }
        ok_out("")
    });
    let client = AndroidAdbClient::with_executor(exec);
    let err = client
        .pair("192.168.1.50:37000", secret_code, CancellationToken::new())
        .await
        .expect_err("invalid code fails");
    assert!(!err.to_string().contains(secret_code));
    assert!(err.to_string().contains("[REDACTED]"));
    assert_eq!(calls.lock().unwrap()[0].args, vec!["pair", "192.168.1.50:37000"]);
    assert_eq!(calls.lock().unwrap()[0].stdin.as_deref(), Some(b"948271\n".as_slice()));

    // 2. Shell quoting + stdout_truncated propagation
    let argv = vec!["echo".to_owned(), "hello world".to_owned(), "it's ok".to_owned()];
    assert_eq!(
        build_shell_command(&argv, false).unwrap(),
        "'echo' 'hello world' 'it'\\''s ok'"
    );
    assert!(build_shell_command(&argv, true).unwrap().starts_with("su -c '"));
    let (trunc_exec, _) = MockAdbExecutor::new(|_, _| {
        Ok(AdbCommandOutput {
            status_code: Some(0),
            stdout: b"partial".to_vec(),
            stderr: String::new(),
            stdout_exceeded_limit: true,
        })
    });
    let trunc_client = AndroidAdbClient::with_executor(trunc_exec);
    let sh = trunc_client
        .shell("DEMO_PHONE_01", &["cat".to_owned()], false, CancellationToken::new())
        .await
        .unwrap();
    assert!(sh.stdout_truncated);

    // 3. Connect re-enumeration + targeted wireless disconnect + USB logical detach
    let devices_state = Arc::new(Mutex::new(
        "List of devices attached\nDEMO_PHONE_01\tdevice transport_id:2\n192.168.1.50:5555\tunauthorized\n"
            .to_owned(),
    ));
    let st = Arc::clone(&devices_state);
    let (c_exec, c_calls) = MockAdbExecutor::new(move |args, _| match args.first().map(String::as_str) {
        Some("connect") => ok_out("connected to 192.168.1.50:5555\n"),
        Some("devices") => ok_out(&st.lock().unwrap()),
        Some("disconnect") => {
            assert_eq!(args.len(), 2);
            *st.lock().unwrap() =
                "List of devices attached\nDEMO_PHONE_01\tdevice transport_id:2\n".to_owned();
            ok_out("disconnected")
        }
        _ => ok_out(""),
    });
    let c_client = AndroidAdbClient::with_executor(c_exec);
    let cancel = CancellationToken::new();
    let conn = c_client
        .connect_wireless("192.168.1.50:5555", cancel.clone())
        .await
        .unwrap();
    assert_eq!(conn.adb_state, AdbDeviceState::Unauthorized);
    assert!(!conn.authorized && !conn.controllable);
    let before = c_calls.lock().unwrap().len();
    assert!(c_client.disconnect_wireless("", cancel.clone()).await.is_err());
    assert!(c_client.disconnect_wireless("DEMO_PHONE_01", cancel.clone()).await.is_err());
    c_client.attach_usb_session("DEMO_PHONE_01");
    assert!(c_client.detach_usb_session("DEMO_PHONE_01"));
    assert_eq!(c_calls.lock().unwrap().len(), before);
    let disc = c_client.disconnect_wireless("192.168.1.50:5555", cancel).await.unwrap();
    assert!(disc.disconnected && disc.remaining_endpoints == 1);

    // 4. Clipboard ok vs acked separation (missing ACK never retries paste!)
    let srv = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let sess = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let ctrl = sess.control().unwrap();
    let r1 = ctrl
        .set_clipboard("你好世界", true, Duration::from_millis(400))
        .await
        .unwrap();
    assert!(r1.ok && r1.acked);
    let r2 = ctrl
        .set_clipboard("无ACK不重贴", true, Duration::from_millis(80))
        .await
        .unwrap();
    assert!(r2.ok && !r2.acked);
    tokio::time::sleep(Duration::from_millis(40)).await;
    let clip_cnt = srv
        .ctrl_log
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.msg_type == ControlMsgType::SetClipboard as u8)
        .count();
    assert_eq!(clip_cnt, 2);

    // Also verify Chinese text input through AndroidInputRouter uses ScrcpyClipboardPaste.
    let (adb_exec, _) = MockAdbExecutor::new(|_, _| ok_out(""));
    let router = AndroidInputRouter::new(
        "DEMO_PHONE_01",
        AndroidAdbClient::with_executor(adb_exec),
        Some(ctrl.clone()),
    );
    let txt = router
        .type_text("中文测试", false, Duration::from_millis(60), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(txt.channel, TextInputChannel::ScrcpyClipboardPaste);
    assert!(txt.ok && txt.needs_visual_verification);

    let _ = sess.shutdown().await;
}

#[test]
fn w2_10_dive_bundled_scrcpy_v4_asset_exact_source_and_legacy_config_import() {
    let resolved = resolve_scrcpy_v4_asset(&ScrcpyAssetDiscoveryOptions::default())
        .expect("Dive bundled scrcpy-server-v4.0.jar must resolve and verify SHA-256");
    assert!(resolved.sha256_verified);
    assert_eq!(resolved.sha256, SCRCPY_SERVER_V4_SHA256);
    assert_eq!(resolved.version.major, 4);
    assert_eq!(
        resolved.source,
        ScrcpyAssetSource::DiveBundled,
        "default resolution must strictly use DiveBundled asset (got {:?})",
        resolved.source
    );

    // mDNS parser verification.
    assert_eq!(
        extract_canonical_mdns_serial("adb-DEMO_PHONE_01-Xk9aB2._adb-tls-connect._tcp.").as_deref(),
        Some("DEMO_PHONE_01")
    );

    // Legacy kiki-phone config read-only import & ADB path priority check.
    let tmp = tempfile::tempdir().unwrap();
    let fake_adb = tmp.path().join("adb.exe");
    std::fs::write(&fake_adb, b"stub").unwrap();
    let explicit_adb = tmp.path().join("explicit-adb.exe");
    std::fs::write(&explicit_adb, b"stub2").unwrap();

    std::fs::write(
        tmp.path().join("adb.json"),
        serde_json::json!({ "adbPath": fake_adb.to_string_lossy() }).to_string(),
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("selected-device.json"),
        r#"{"id":"DEMO_PHONE_01","platform":"android"}"#,
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("remote-leases.json"),
        r#"{"schemaVersion":1,"leases":{},"takeovers":{"DEMO_PHONE_01":{"active":true}}}"#,
    )
    .unwrap();

    let imported = import_legacy_phone_config(tmp.path());
    assert!(imported.adb_path_valid);
    assert_eq!(imported.selected_device_id.as_deref(), Some("DEMO_PHONE_01"));
    assert_eq!(imported.persisted_takeover_keys, vec!["DEMO_PHONE_01".to_owned()]);
    assert!(imported.warnings.is_empty());

    let res = discover_adb_path(&AdbDiscoveryOptions {
        explicit_path: Some(explicit_adb.clone()),
        legacy_kiki_phone_dir: Some(tmp.path().to_path_buf()),
    })
    .unwrap();
    assert_eq!(res.path, explicit_adb);
}

#[tokio::test]
async fn w2_04_r2_release_all_manual_up_shutdown_drop_and_cancel_drops_normal_queue() {
    use cua_devices_android::scrcpy::protocol::MAX_SET_CLIPBOARD_BYTES;

    // (a) release_all().await followed IMMEDIATELY by shutdown().await -> 78/78 B UP on TCP!
    let srv_a = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let sess_a = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv_a.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let c_a = sess_a.control().unwrap().clone();
    c_a.send_touch(TouchAction::Down, 0, 100, 200, 486, 1080, 1).unwrap();
    c_a.send_touch(TouchAction::Down, 1, 300, 500, 486, 1080, 1).unwrap();
    c_a.send_keycode(KeyAction::Down, keycode::VOLUME_UP, 0, 0).unwrap();
    let rel_a = c_a.release_all().await;
    assert!(rel_a.delivered && !rel_a.unknown_delivery);
    let _ = sess_a.shutdown().await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_78b_up_delivered(&srv_a.ctrl_log);

    // (b) release_all().await followed IMMEDIATELY by Drop -> 78/78 B UP on TCP!
    let srv_b = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let sess_b = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv_b.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let c_b = sess_b.control().unwrap().clone();
    c_b.send_touch(TouchAction::Down, 0, 100, 200, 486, 1080, 1).unwrap();
    c_b.send_touch(TouchAction::Down, 1, 300, 500, 486, 1080, 1).unwrap();
    c_b.send_keycode(KeyAction::Down, keycode::VOLUME_UP, 0, 0).unwrap();
    let rel_b = c_b.release_all().await;
    assert!(rel_b.delivered && !rel_b.unknown_delivery);
    drop(sess_b);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_78b_up_delivered(&srv_b.ctrl_log);

    // (c) Manual UP for 2 pointers + 1 keycode followed IMMEDIATELY by shutdown().await -> 78/78 B UP!
    let srv_c = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let sess_c = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv_c.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let c_c = sess_c.control().unwrap().clone();
    c_c.send_touch(TouchAction::Down, 0, 100, 200, 486, 1080, 1).unwrap();
    c_c.send_touch(TouchAction::Down, 1, 300, 500, 486, 1080, 1).unwrap();
    c_c.send_keycode(KeyAction::Down, keycode::VOLUME_UP, 0, 0).unwrap();
    c_c.send_touch(TouchAction::Up, 0, 100, 200, 486, 1080, 0).unwrap();
    c_c.send_touch(TouchAction::Up, 1, 300, 500, 486, 1080, 0).unwrap();
    c_c.send_keycode(KeyAction::Up, keycode::VOLUME_UP, 0, 0).unwrap();
    let _ = sess_c.shutdown().await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_78b_up_delivered(&srv_c.ctrl_log);

    // (d) Key 24 DOWN -> wait until peer receives DOWN -> enqueue inject_text("ok") AND cancel
    // parent session token in the same turn -> peer MUST receive 0 B InjectText and 14 B key 24 UP!
    let srv_d = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let parent_cancel = CancellationToken::new();
    let sess_d = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv_d.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        parent_cancel.clone(),
    )
    .await
    .unwrap();
    let c_d = sess_d.control().unwrap().clone();
    c_d.send_keycode(KeyAction::Down, keycode::VOLUME_UP, 0, 0).unwrap();
    for _ in 0..40 {
        if !srv_d.ctrl_log.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(srv_d.ctrl_log.lock().unwrap().len(), 1);
    c_d.inject_text("ok").unwrap();
    parent_cancel.cancel();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let _ = sess_d.shutdown().await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let pkts = srv_d.ctrl_log.lock().unwrap();
        let text_bytes: usize = pkts
            .iter()
            .filter(|p| p.msg_type == ControlMsgType::InjectText as u8)
            .map(|p| p.raw.len())
            .sum();
        let key_up_bytes: usize = pkts
            .iter()
            .filter(|p| {
                p.msg_type == ControlMsgType::InjectKeycode as u8
                    && p.raw.get(1).copied() == Some(KeyAction::Up as u8)
            })
            .map(|p| p.raw.len())
            .sum();
        assert_eq!(
            text_bytes, 0,
            "parent token cancellation MUST drop queued normal InjectText packets"
        );
        assert_eq!(
            key_up_bytes, 14,
            "parent token cancellation MUST flush 14 B UP for held keycode"
        );
    }

    // (e) Clipboard exact scrcpy v4 limit (262,130 B accepted, 262,131 B rejected with 0 leaked ACK slot).
    assert_eq!(MAX_SET_CLIPBOARD_BYTES, 262_130);
    let exact_ok = "a".repeat(MAX_SET_CLIPBOARD_BYTES);
    assert!(encode_set_clipboard(1, true, &exact_ok).is_ok());
    let over_one = "a".repeat(MAX_SET_CLIPBOARD_BYTES + 1);
    let srv_e = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let sess_e = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv_e.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let c_e = sess_e.control().unwrap();
    assert!(matches!(
        c_e.set_clipboard(&over_one, true, Duration::from_millis(50)).await,
        Err(AndroidError::InvalidArguments(_))
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(srv_e.ctrl_log.lock().unwrap().len(), 0);
    // (f) Explicit TouchAction::Cancel(3) and KeyAction::Up metastate(4096) MUST be preserved on wire!
    let srv_f = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let sess_f = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv_f.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let c_f = sess_f.control().unwrap().clone();
    c_f.send_touch(TouchAction::Down, 0, 120, 240, 486, 1080, 1).unwrap();
    c_f.send_keycode(KeyAction::Down, 29, 0, 4096).unwrap();
    for _ in 0..40 {
        if srv_f.ctrl_log.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(srv_f.ctrl_log.lock().unwrap().len(), 2, "TCP peer must receive both DOWN packets first");
    c_f.send_touch(TouchAction::Cancel, 0, 120, 240, 486, 1080, 0).unwrap();
    c_f.send_keycode(KeyAction::Up, 29, 0, 4096).unwrap();
    let rel_f = c_f.release_all().await;
    assert!(rel_f.delivered && !rel_f.unknown_delivery);
    let _ = sess_f.shutdown().await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    {
        let pkts = srv_f.ctrl_log.lock().unwrap();
        let cancel_pkt = pkts
            .iter()
            .find(|p| {
                p.msg_type == ControlMsgType::InjectTouchEvent as u8
                    && p.raw.get(1).copied() == Some(TouchAction::Cancel as u8)
            })
            .expect("explicit TouchAction::Cancel(3) must arrive on TCP as action=3, not rewritten to Up(1)");
        let action_button = i32::from_be_bytes(cancel_pkt.raw[24..28].try_into().unwrap());
        assert_eq!(action_button, 0, "TouchAction::Cancel must preserve action_button=0");

        let key_up = pkts
            .iter()
            .find(|p| {
                p.msg_type == ControlMsgType::InjectKeycode as u8
                    && p.raw.get(1).copied() == Some(KeyAction::Up as u8)
            })
            .expect("explicit KeyAction::Up must arrive on TCP");
        let kc = i32::from_be_bytes(key_up.raw[2..6].try_into().unwrap());
        let meta = i32::from_be_bytes(key_up.raw[10..14].try_into().unwrap());
        assert_eq!(kc, 29);
        assert_eq!(meta, 4096, "explicit KeyAction::Up must preserve caller metastate=4096");
    }

    let _ = sess_e.shutdown().await;
}

#[tokio::test]
async fn w2_03_r2_unverified_wireless_never_locks_and_mdns_never_inherits_tcp_verified() {
    // Part A: Sole online unverified TCP 10.0.0.2:5555 (getprop fails) -> phone:auto refuses to hand out IP:port;
    // then transport switches 4 -> 5 with new verified phone DEMO_PHONE_02 on same IP -> locked=Some("10.0.0.2:5555") MUST fail Offline!
    let phase = Arc::new(AtomicUsize::new(0));
    let phase_ref = Arc::clone(&phase);
    let (exec_a, _) = MockAdbExecutor::new(move |args, _| {
        let p = phase_ref.load(Ordering::Acquire);
        if args == ["devices", "-l"] {
            return if p == 0 {
                ok_out("List of devices attached\n10.0.0.2:5555 device transport_id:4\n")
            } else {
                ok_out("List of devices attached\n10.0.0.2:5555 device transport_id:5\n")
            };
        }
        if args.len() == 5 && args[3] == "getprop" {
            return if p == 0 {
                err_out(1, "", "permission denied")
            } else {
                ok_out("DEMO_PHONE_02\n")
            };
        }
        ok_out("")
    });
    let client_a = AndroidAdbClient::with_executor(exec_a);
    let cancel = CancellationToken::new();

    let devs0 = client_a.discover_canonical_devices(cancel.clone()).await.unwrap();
    assert_eq!(devs0.len(), 1);
    assert!(!devs0[0].hardware_verified);
    assert!(matches!(
        resolve_phone_target("phone:auto", &devs0, None, None),
        Err(AndroidError::Offline { .. })
    ));

    phase.store(1, Ordering::Release);
    let devs1 = client_a.discover_canonical_devices(cancel.clone()).await.unwrap();
    assert_eq!(devs1.len(), 1);
    assert_eq!(devs1[0].canonical_serial, "DEMO_PHONE_02");
    assert!(devs1[0].hardware_verified);
    assert!(matches!(
        resolve_phone_target("phone:auto", &devs1, None, Some("10.0.0.2:5555")),
        Err(AndroidError::Offline { .. })
    ));
    assert!(matches!(
        resolve_phone_target("phone:auto", &devs1, None, Some("phone:10.0.0.2:5555")),
        Err(AndroidError::Offline { .. })
    ));

    // Part B: First-listed online mDNS fails both getprop probes while second-listed TCP proves DEMO_PHONE_01.
    // Verified DEMO_PHONE_01 MUST NOT merge the unverified mDNS and preferred_online_serial MUST choose TCP!
    let both_verified = Arc::new(AtomicBool::new(false));
    let both_ref = Arc::clone(&both_verified);
    let (exec_b, _) = MockAdbExecutor::new(move |args, _| {
        if args == ["devices", "-l"] {
            return ok_out(
                "List of devices attached\n\
                 adb-DEMO_PHONE_01-Unver1._adb-tls-connect._tcp. device transport_id:11\n\
                 192.168.1.20:5555 device transport_id:12\n",
            );
        }
        if args.len() == 5 && args[3] == "getprop" {
            if args[1] == "192.168.1.20:5555" {
                return ok_out("DEMO_PHONE_01\n");
            }
            if both_ref.load(Ordering::Acquire) {
                return ok_out("DEMO_PHONE_01\n");
            }
            return err_out(1, "", "error: closed");
        }
        ok_out("")
    });
    let client_b = AndroidAdbClient::with_executor(exec_b);
    let devs_mixed = client_b.discover_canonical_devices(cancel.clone()).await.unwrap();
    let verified_dev = devs_mixed
        .iter()
        .find(|d| d.canonical_serial == "DEMO_PHONE_01")
        .expect("verified TCP device must be present");
    assert!(verified_dev.hardware_verified);
    assert_eq!(verified_dev.endpoints.len(), 1);
    assert_eq!(verified_dev.preferred_online_serial(), Some("192.168.1.20:5555"));
    let auto_picked = resolve_phone_target("phone:auto", &devs_mixed, None, None).unwrap();
    assert_eq!(auto_picked.preferred_online_serial(), Some("192.168.1.20:5555"));

    // Positive control: when BOTH mDNS and TCP prove ro.serialno = DEMO_PHONE_01, they merge cleanly!
    both_verified.store(true, Ordering::Release);
    let devs_both = client_b.discover_canonical_devices(cancel).await.unwrap();
    assert_eq!(devs_both.len(), 1);
    assert_eq!(devs_both[0].canonical_serial, "DEMO_PHONE_01");
    assert!(devs_both[0].hardware_verified);
    assert_eq!(devs_both[0].endpoints.len(), 2);
    assert!(devs_both[0].endpoints.iter().all(|e| e.hardware_verified));
}

#[tokio::test]
async fn w2_02_r2_rotation_up_uses_live_video_dims_and_adb_buffered_discards_on_rev_change() {
    let srv = spawn_mock_scrcpy_v4_server("Xiaomi 12S Ultra", 486, 1080, 2, 1, 30).await;
    let session = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_01",
        srv.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let (adb_exec, adb_calls) = MockAdbExecutor::new(|_, _| ok_out(""));
    let router = AndroidInputRouter::new(
        "DEMO_PHONE_01",
        AndroidAdbClient::with_executor(adb_exec),
        session.control().cloned(),
    );

    // (a) Direct pointer_up after 486x1080 -> 1080x486 rotation MUST send wire UP with (1080, 486)!
    router.pointer_down(0, 540, 1200, 1080, 2400, false).unwrap();
    let rev1 = session.video_geometry().geometry_rev;
    let _ = srv.cmd_tx.send(MockServerCommand::SendSessionMeta {
        width: 1080,
        height: 486,
    });
    for _ in 0..40 {
        if session.video_geometry().geometry_rev > rev1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rev2 = session.video_geometry().geometry_rev;
    assert!(rev2 > rev1);
    router
        .pointer_up(0, 540, 1200, CancellationToken::new())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let pkts = srv.ctrl_log.lock().unwrap();
        let up = pkts
            .iter()
            .rev()
            .find(|p| {
                p.msg_type == ControlMsgType::InjectTouchEvent as u8
                    && p.raw.get(1).copied() == Some(TouchAction::Up as u8)
            })
            .expect("must emit TouchAction::Up on pointer_up after rotation");
        let w = u16::from_be_bytes(up.raw[18..20].try_into().unwrap());
        let h = u16::from_be_bytes(up.raw[20..22].try_into().unwrap());
        assert_eq!(
            (w, h),
            (1080, 486),
            "post-rotation pointer_up MUST encode live video_size (1080x486), not stale 486x1080"
        );
    }

    // (b) pointer_move after 1080x486 -> 486x1080 rotation MUST reject AND send wire UP with (486, 1080)!
    router.pointer_down(0, 1200, 540, 2400, 1080, false).unwrap();
    let _ = srv.cmd_tx.send(MockServerCommand::SendSessionMeta {
        width: 486,
        height: 1080,
    });
    for _ in 0..40 {
        if session.video_geometry().geometry_rev > rev2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rev3 = session.video_geometry().geometry_rev;
    assert!(rev3 > rev2);
    let move_err = router
        .pointer_move(0, 1250, 540)
        .expect_err("pointer_move across geometry_rev change must error");
    assert!(matches!(move_err, AndroidError::Protocol(_)));
    tokio::time::sleep(Duration::from_millis(40)).await;
    {
        let pkts = srv.ctrl_log.lock().unwrap();
        let up = pkts
            .iter()
            .rev()
            .find(|p| {
                p.msg_type == ControlMsgType::InjectTouchEvent as u8
                    && p.raw.get(1).copied() == Some(TouchAction::Up as u8)
            })
            .expect("must emit TouchAction::Up on pointer_move rotation abort");
        let w = u16::from_be_bytes(up.raw[18..20].try_into().unwrap());
        let h = u16::from_be_bytes(up.raw[20..22].try_into().unwrap());
        assert_eq!(
            (w, h),
            (486, 1080),
            "post-rotation pointer_move release MUST encode live video_size (486x1080)"
        );
    }

    // (c) ADB buffered gesture in landscape bottom-edge (560, 1060) rotated before pointer_up
    // MUST be discarded with Err(Protocol) and dispatch ZERO ADB input tap/swipe commands!
    let _ = srv.cmd_tx.send(MockServerCommand::SendSessionMeta {
        width: 1080,
        height: 486,
    });
    for _ in 0..40 {
        if session.video_geometry().geometry_rev > rev3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rev4 = session.video_geometry().geometry_rev;
    router.set_bottom_edge_policy(BottomEdgePolicy::hyperos_compat());
    assert_eq!(
        router.pointer_down(0, 560, 1060, 2400, 1080, false).unwrap(),
        InputChannel::AdbInputFallback
    );
    let _ = srv.cmd_tx.send(MockServerCommand::SendSessionMeta {
        width: 486,
        height: 1080,
    });
    for _ in 0..40 {
        if session.video_geometry().geometry_rev > rev4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let adb_rot_err = router
        .pointer_up(0, 560, 1060, CancellationToken::new())
        .await
        .expect_err("rotated AdbBuffered gesture must be discarded");
    assert!(matches!(adb_rot_err, AndroidError::Protocol(_)));
    assert_eq!(
        adb_calls.lock().unwrap().len(),
        0,
        "rotated AdbBuffered gesture MUST NOT dispatch stale input tap/swipe to new screen"
    );

    // (d) Rotation while control writer is ALREADY closed -> pointer_move MUST propagate Transport
    // with unknown release delivery semantics and NEVER lie "gesture released"!
    let ctrl = session.control().unwrap().clone();
    router.pointer_down(0, 540, 1200, 1080, 2400, false).unwrap();
    let rev_before_close = session.video_geometry().geometry_rev;
    let _ = srv.cmd_tx.send(MockServerCommand::SendSessionMeta {
        width: 1080,
        height: 486,
    });
    for _ in 0..40 {
        if session.video_geometry().geometry_rev > rev_before_close {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = srv.cmd_tx.send(MockServerCommand::CloseControl);
    for _ in 0..40 {
        if ctrl.is_closed() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ctrl.is_closed());
    let closed_err = router
        .pointer_move(0, 560, 1220)
        .expect_err("pointer_move after rotation on closed control channel must return Transport error");
    assert!(
        matches!(closed_err, AndroidError::Transport(_)),
        "expected AndroidError::Transport for unknown release delivery, got {closed_err:?}"
    );
    assert!(
        !closed_err.to_string().contains("gesture released"),
        "closed control channel must NOT falsely claim 'gesture released': {closed_err}"
    );
    let rel_after_close = router.release_all().await;
    assert!(!rel_after_close.delivered && rel_after_close.unknown_delivery);

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn w2_06_r2_slot0_reentry_at_bottom_edge_while_slot1_active_stays_on_scrcpy() {
    let srv = spawn_mock_scrcpy_v4_server("Xiaomi 14 Ultra", 486, 1080, 2, 1, 30).await;
    let session = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_02",
        srv.addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let (adb_exec, adb_calls) = MockAdbExecutor::new(|_, _| ok_out(""));
    let router = AndroidInputRouter::new(
        "DEMO_PHONE_02",
        AndroidAdbClient::with_executor(adb_exec),
        session.control().cloned(),
    )
    .with_bottom_edge_policy(BottomEdgePolicy::hyperos_compat());

    // Press slot 0 and slot 1 on scrcpy, lift slot 0 while slot 1 stays held.
    assert_eq!(
        router.pointer_down(0, 540, 1200, 1080, 2400, false).unwrap(),
        InputChannel::ScrcpyV4
    );
    assert_eq!(
        router.pointer_down(1, 300, 900, 1080, 2400, false).unwrap(),
        InputChannel::ScrcpyV4
    );
    assert_eq!(
        router.pointer_up(0, 540, 1200, CancellationToken::new()).await.unwrap(),
        InputChannel::ScrcpyV4
    );

    // Re-enter slot 0 inside bottom edge (y=2350) while slot 1 is still active -> MUST stay ScrcpyV4!
    assert_eq!(
        router.pointer_down(0, 540, 2350, 1080, 2400, false).unwrap(),
        InputChannel::ScrcpyV4
    );
    assert_eq!(
        router.pointer_up(0, 540, 2350, CancellationToken::new()).await.unwrap(),
        InputChannel::ScrcpyV4
    );
    assert_eq!(
        adb_calls.lock().unwrap().len(),
        0,
        "re-entering slot 0 at bottom edge while slot 1 is active MUST NOT emit ADB input tap"
    );

    // Explicit force_adb on slot 0 while slot 1 is active MUST be rejected (no mixed channel).
    assert!(matches!(
        router.pointer_down(0, 540, 2350, 1080, 2400, true),
        Err(AndroidError::InjectEventsBlocked { .. })
    ));

    // Positive control: once slot 1 is also lifted, bottom-edge slot 0 routes to ADB normally.
    assert_eq!(
        router.pointer_up(1, 300, 900, CancellationToken::new()).await.unwrap(),
        InputChannel::ScrcpyV4
    );
    assert_eq!(
        router.pointer_down(0, 540, 2350, 1080, 2400, false).unwrap(),
        InputChannel::AdbInputFallback
    );
    assert_eq!(
        router.pointer_up(0, 540, 2350, CancellationToken::new()).await.unwrap(),
        InputChannel::AdbInputFallback
    );
    assert_eq!(adb_calls.lock().unwrap().len(), 1);

    let _ = session.shutdown().await;
}

#[tokio::test]
async fn w2_08_r2_missing_keyguard_fields_fail_closed_ime_disable_error_and_push_install_timeouts() {
    let cancel = CancellationToken::new();

    // (a) Policy exits 0 with showing=true, occluded=false, but MISSING secure= -> 0 dismiss, 0 swipe!
    let (exec_no_sec, calls_no_sec) = MockAdbExecutor::new(|args, _| {
        if args.ends_with(&["dumpsys".to_owned(), "power".to_owned()]) {
            return ok_out("mWakefulness=Awake\nDisplay Power: state=ON\n");
        }
        if args.ends_with(&["dumpsys".to_owned(), "window".to_owned(), "policy".to_owned()]) {
            return ok_out("KeyguardServiceDelegate\n  showing=true\n  occluded=false\n");
        }
        if args.ends_with(&["wm".to_owned(), "size".to_owned()]) {
            return ok_out("Physical size: 1080x2400\n");
        }
        ok_out("")
    });
    let client_no_sec = AndroidAdbClient::with_executor(exec_no_sec);
    let wake_no_sec = client_no_sec.wake("DEMO_PHONE_01", true, cancel.clone()).await.unwrap();
    assert!(!wake_no_sec.unlocked);
    assert_eq!(wake_no_sec.state.secure, None);
    assert_eq!(wake_no_sec.reason.as_deref(), Some("keyguard_security_unknown"));
    assert!(
        !calls_no_sec
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.args.iter().any(|a| a == "dismiss-keyguard" || a == "swipe")),
        "missing secure= MUST NOT invoke dismiss-keyguard or blind swipe"
    );

    // (a2) Policy exits 0 with showing=true, occluded=true, MISSING secure= (AND showing=false, MISSING secure=)
    // MUST STILL return unlocked=false, reason=keyguard_security_unknown, 0 dismiss/0 swipe!
    for policy_out in [
        "KeyguardServiceDelegate\n  showing=true\n  occluded=true\n",
        "KeyguardServiceDelegate\n  showing=false\n  occluded=false\n",
    ] {
        let pol = policy_out.to_owned();
        let (exec_occ, calls_occ) = MockAdbExecutor::new(move |args, _| {
            if args.ends_with(&["dumpsys".to_owned(), "power".to_owned()]) {
                return ok_out("mWakefulness=Awake\nDisplay Power: state=ON\n");
            }
            if args.ends_with(&["dumpsys".to_owned(), "window".to_owned(), "policy".to_owned()]) {
                return ok_out(&pol);
            }
            if args.ends_with(&["wm".to_owned(), "size".to_owned()]) {
                return ok_out("Physical size: 1080x2400\n");
            }
            ok_out("")
        });
        let client_occ = AndroidAdbClient::with_executor(exec_occ);
        let wake_occ = client_occ.wake("DEMO_PHONE_01", true, cancel.clone()).await.unwrap();
        assert!(
            !wake_occ.unlocked,
            "missing secure= must NEVER report unlocked=true for policy: {policy_out:?}"
        );
        assert!(wake_occ.state.locked);
        assert_eq!(wake_occ.state.secure, None);
        assert_eq!(wake_occ.reason.as_deref(), Some("keyguard_security_unknown"));
        assert!(
            !calls_occ
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.args.iter().any(|a| a == "dismiss-keyguard" || a == "swipe")),
            "missing secure= must invoke 0 dismiss / 0 swipe for policy: {policy_out:?}"
        );
    }

    // (b) Policy exits 0 with permission denial text (missing showing=) -> locked=true, unlocked=false, 0 dismiss/swipe!
    let (exec_perm, calls_perm) = MockAdbExecutor::new(|args, _| {
        if args.ends_with(&["dumpsys".to_owned(), "power".to_owned()]) {
            return ok_out("mWakefulness=Awake\nDisplay Power: state=ON\n");
        }
        if args.ends_with(&["dumpsys".to_owned(), "window".to_owned(), "policy".to_owned()]) {
            return ok_out("Permission Denial: can't dump WindowManager from pid=999\n");
        }
        if args.ends_with(&["wm".to_owned(), "size".to_owned()]) {
            return ok_out("Physical size: 1080x2400\n");
        }
        ok_out("")
    });
    let client_perm = AndroidAdbClient::with_executor(exec_perm);
    let wake_perm = client_perm.wake("DEMO_PHONE_01", true, cancel.clone()).await.unwrap();
    assert!(!wake_perm.unlocked);
    assert!(wake_perm.state.locked);
    assert_eq!(wake_perm.state.showing, None);
    assert_eq!(wake_perm.reason.as_deref(), Some("keyguard_state_unknown"));
    assert!(
        !calls_perm
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.args.iter().any(|a| a == "dismiss-keyguard" || a == "swipe")),
        "unparseable policy output MUST NOT claim unlocked or invoke dismiss/swipe"
    );

    // (c) Positive control: explicit showing=true, occluded=false, secure=false DOES dismiss and unlock!
    let dismissed = Arc::new(AtomicBool::new(false));
    let dismissed_ref = Arc::clone(&dismissed);
    let (exec_ok, calls_ok) = MockAdbExecutor::new(move |args, _| {
        if args.ends_with(&["dumpsys".to_owned(), "power".to_owned()]) {
            return ok_out("mWakefulness=Awake\nDisplay Power: state=ON\n");
        }
        if args.ends_with(&["wm".to_owned(), "dismiss-keyguard".to_owned()]) {
            dismissed_ref.store(true, Ordering::Release);
            return ok_out("");
        }
        if args.ends_with(&["dumpsys".to_owned(), "window".to_owned(), "policy".to_owned()]) {
            return if dismissed_ref.load(Ordering::Acquire) {
                ok_out("KeyguardServiceDelegate\n  showing=false\n  occluded=false\n  secure=false\n")
            } else {
                ok_out("KeyguardServiceDelegate\n  showing=true\n  occluded=false\n  secure=false\n")
            };
        }
        if args.ends_with(&["wm".to_owned(), "size".to_owned()]) {
            return ok_out("Physical size: 1080x2400\n");
        }
        ok_out("")
    });
    let client_ok = AndroidAdbClient::with_executor(exec_ok);
    let wake_ok = client_ok.wake("DEMO_PHONE_01", true, cancel.clone()).await.unwrap();
    assert!(wake_ok.unlocked);
    assert!(calls_ok.lock().unwrap().iter().any(|c| c.args.iter().any(|a| a == "dismiss-keyguard")));

    // (d) ensure_clean_ime final `ime disable` failure MUST propagate Err instead of swallowing!
    let switched = Arc::new(AtomicBool::new(false));
    let switched_ref = Arc::clone(&switched);
    let (exec_ime, _) = MockAdbExecutor::new(move |args, _| {
        if args.ends_with(&[
            "settings".to_owned(),
            "get".to_owned(),
            "secure".to_owned(),
            "default_input_method".to_owned(),
        ]) {
            return if switched_ref.load(Ordering::Acquire) {
                ok_out("com.sohu.inputmethod.sogou/.SogouIME\n")
            } else {
                ok_out("com.android.adbkeyboard/.AdbIME\n")
            };
        }
        if args.ends_with(&["ime".to_owned(), "list".to_owned(), "-s".to_owned()]) {
            return ok_out("com.android.adbkeyboard/.AdbIME\ncom.sohu.inputmethod.sogou/.SogouIME\n");
        }
        if args.last().is_some_and(|a| a.contains("'ime' 'set'")) {
            switched_ref.store(true, Ordering::Release);
            return ok_out("Input method selected\n");
        }
        if args.last().is_some_and(|a| a.contains("'ime' 'disable'")) {
            return err_out(1, "", "SecurityException: cannot disable IME");
        }
        ok_out("")
    });
    let client_ime = AndroidAdbClient::with_executor(exec_ime);
    let ime_err = client_ime
        .ensure_clean_ime("DEMO_PHONE_01", cancel.clone())
        .await
        .expect_err("ensure_clean_ime must propagate ime disable failure");
    assert!(matches!(ime_err, AndroidError::ExecutionFailed(_)));

    // (e) push_file / install_apk generous default timeouts (60s / 120s) + explicit with_timeout(0).
    struct TimeoutRecorder {
        seen: Mutex<Vec<(String, Duration)>>,
    }
    impl AdbExecutor for TimeoutRecorder {
        fn run_adb<'a>(
            &'a self,
            args: &'a [String],
            _stdin_bytes: Option<&'a [u8]>,
            timeout: Duration,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
            let sub = args.get(2).cloned().unwrap_or_default();
            self.seen.lock().unwrap().push((sub, timeout));
            Box::pin(async move { ok_out("Success\n") })
        }
    }
    let rec = Arc::new(TimeoutRecorder {
        seen: Mutex::new(Vec::new()),
    });
    let def_client = AndroidAdbClient::with_executor(rec.clone());
    def_client
        .push_file("DEMO_PHONE_01", std::path::Path::new("a.bin"), "/data/local/tmp/a.bin", cancel.clone())
        .await
        .unwrap();
    def_client
        .install_apk("DEMO_PHONE_01", std::path::Path::new("app.apk"), cancel.clone())
        .await
        .unwrap();
    let zero_client = AndroidAdbClient::with_executor(rec.clone()).with_timeout(Duration::ZERO);
    zero_client
        .push_file("DEMO_PHONE_01", std::path::Path::new("a.bin"), "/data/local/tmp/a.bin", cancel.clone())
        .await
        .unwrap();
    zero_client
        .install_apk("DEMO_PHONE_01", std::path::Path::new("app.apk"), cancel)
        .await
        .unwrap();
    let recorded = rec.seen.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            ("push".to_owned(), Duration::from_secs(60)),
            ("install".to_owned(), Duration::from_secs(120)),
            ("push".to_owned(), Duration::ZERO),
            ("install".to_owned(), Duration::ZERO),
        ]
    );

    // (f) Multi-display dumpsys (scrcpy virtual mirror display mDisplayId=2758 before mDisplayId=0)
    // MUST scope focus extraction to primary Display 0 instead of reading null from virtual display!
    let multi_disp = "\
  Display: mDisplayId=2758\n\
    mCurrentFocus=null\n\
    mFocusedApp=null\n\
  Display: mDisplayId=0 (organized)\n\
    mCurrentFocus=Window{53a51 u0 com.android.settings/com.android.settings.MainSettings}\n\
    mFocusedApp=ActivityRecord{68992d9 u0 com.android.settings/.MainSettings t302}\n";
    assert_eq!(
        parse_foreground_from_dumpsys(multi_disp),
        ForegroundState::Settled {
            package: "com.android.settings".to_owned(),
            activity: Some("com.android.settings.MainSettings".to_owned()),
        }
    );
}

#[tokio::test]
async fn adb_input_text_rejects_unicode_pre_dispatch_and_standalone_control_channel_pastes_chinese() {
    use cua_devices_android::scrcpy::session::ScrcpyControlChannel;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    let cancel = CancellationToken::new();
    let (exec, calls) = MockAdbExecutor::new(|_, _| ok_out(""));
    let adb = AndroidAdbClient::with_executor(exec);

    // 1. Non-ASCII / Chinese text MUST fail pre-dispatch before spawning any `adb` subprocess.
    let err = adb
        .input_text("DEMO_PHONE_01", "150 手动风量调节阀", cancel.clone())
        .await
        .expect_err("non-ASCII text must be rejected before adb shell input text");
    assert!(
        matches!(err, AndroidError::UnsupportedUnicodeText(_)),
        "expected UnsupportedUnicodeText, got {err:?}"
    );
    assert!(
        calls.lock().unwrap().is_empty(),
        "must spawn ZERO adb subprocesses for non-ASCII text"
    );

    // 2. Symmetric positive control: printable ASCII still goes through `adb shell input text`.
    adb.input_text("DEMO_PHONE_01", "hello 150", cancel.clone())
        .await
        .expect("printable ASCII must succeed via adb input text");
    let recorded = calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].args,
        vec![
            "-s",
            "DEMO_PHONE_01",
            "shell",
            "input",
            "text",
            "'hello%s150'",
        ],
        "expected adb shell input text call, got {:?}",
        recorded[0].args
    );

    // 3. Standalone `ScrcpyControlChannel::attach_standalone_tcp` round-trips Chinese
    //    `SET_CLIPBOARD(seq, paste=true)` and `AckClipboard(seq)` cleanly over loopback TCP,
    //    and marks its handle closed on drop.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut hdr = [0u8; 14]; // 1 type + 8 seq + 1 paste + 4 len
        sock.read_exact(&mut hdr).await.expect("read header");
        assert_eq!(hdr[0], ControlMsgType::SetClipboard as u8);
        let seq = u64::from_be_bytes(hdr[1..9].try_into().unwrap());
        let paste = hdr[9];
        let len = u32::from_be_bytes(hdr[10..14].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len];
        sock.read_exact(&mut body).await.expect("read body");
        let text = String::from_utf8(body).expect("utf8");
        assert_eq!(paste, 1);
        assert_eq!(text, "150 手动风量调节阀");

        // Send DeviceMessage::AckClipboard (type=1, u64 seq).
        let mut ack = [0u8; 9];
        ack[0] = 1;
        ack[1..9].copy_from_slice(&seq.to_be_bytes());
        sock.write_all(&ack).await.expect("write ack");
        sock.flush().await.expect("flush ack");
        (seq, text)
    });

    let client_stream = TcpStream::connect(addr).await.expect("connect");
    let channel =
        ScrcpyControlChannel::attach_standalone_tcp(client_stream, false, cancel.child_token())
            .expect("attach standalone control channel");
    let handle = channel.handle();
    let receipt = handle
        .set_clipboard("150 手动风量调节阀", true, Duration::from_millis(500))
        .await
        .expect("set_clipboard must succeed");
    assert!(receipt.ok);
    assert!(receipt.acked);

    let (srv_seq, srv_text) = server.await.expect("server join");
    assert_eq!(srv_seq, receipt.sequence);
    assert_eq!(srv_text, "150 手动风量调节阀");

    drop(channel);
    assert!(handle.is_closed(), "dropping ScrcpyControlChannel must close its handle");
}

#[tokio::test]
async fn ce1_ce2_inject_text_partial_disconnect_and_clipboard_cancel_late_ack_cleanup() {
    use cua_devices_android::scrcpy::session::ScrcpyControlChannel;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    // --- CE1: Multi-packet INJECT_TEXT disconnects right after packet 1 (290 B) ---
    let listener1 = TcpListener::bind("127.0.0.1:0").await.expect("bind1");
    let addr1 = listener1.local_addr().expect("addr1");
    let srv1 = tokio::spawn(async move {
        let (mut sock, _) = listener1.accept().await.expect("accept1");
        let mut hdr = [0u8; 5]; // 1 type + 4 len
        sock.read_exact(&mut hdr).await.expect("read pkt1 hdr");
        assert_eq!(hdr[0], ControlMsgType::InjectText as u8);
        let len = u32::from_be_bytes(hdr[1..5].try_into().unwrap()) as usize;
        assert_eq!(len, 290);
        let mut body = vec![0u8; len];
        sock.read_exact(&mut body).await.expect("read pkt1 body");
        // Immediately drop control socket after receiving packet 1!
        drop(sock);
        len
    });

    let cancel = CancellationToken::new();
    let stream1 = TcpStream::connect(addr1).await.expect("connect1");
    let ch1 = ScrcpyControlChannel::attach_standalone_tcp(stream1, false, cancel.child_token())
        .expect("attach1");
    let h1 = ch1.handle();

    let long_ascii = "A".repeat(290 * 400);
    let err = h1
        .inject_text_flushed(&long_ascii, Duration::from_secs(2))
        .await
        .expect_err("mid-stream disconnect after packet 1 must error");
    assert!(
        err.any_dispatched && err.packets_sent >= 1 && err.packets_sent < err.packets_total,
        "must report partial dispatch after packet 1, got {err:?}"
    );
    assert!(matches!(err.error, AndroidError::Transport(_)));
    assert_eq!(srv1.await.expect("srv1 join"), 290);

    // Pre-send zero-dispatch case: handle already closed before chunk 0.
    for _ in 0..50 {
        if h1.is_closed() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let zero_err = h1
        .inject_text_flushed("short", Duration::from_secs(1))
        .await
        .expect_err("closed handle must error");
    assert!(
        !zero_err.any_dispatched && zero_err.packets_sent == 0,
        "already-closed handle must report zero-dispatch, got {zero_err:?}"
    );
    drop(ch1);

    // --- CE2: Cancel mid-await cleans pending_acks + late ACK never matches next seq ---
    let listener2 = TcpListener::bind("127.0.0.1:0").await.expect("bind2");
    let addr2 = listener2.local_addr().expect("addr2");
    let (seq1_seen_tx, seq1_seen_rx) = tokio::sync::oneshot::channel::<u64>();
    let (send_late_ack_tx, send_late_ack_rx) = tokio::sync::oneshot::channel::<()>();
    let srv2 = tokio::spawn(async move {
        let (mut sock, _) = listener2.accept().await.expect("accept2");
        let mut received_seqs = Vec::new();

        // Read seq=1 (withhold ACK until caller cancels and signals us to send late ACK).
        let mut hdr = [0u8; 14];
        sock.read_exact(&mut hdr).await.expect("hdr1");
        assert_eq!(hdr[0], ControlMsgType::SetClipboard as u8);
        let seq1 = u64::from_be_bytes(hdr[1..9].try_into().unwrap());
        let len1 = u32::from_be_bytes(hdr[10..14].try_into().unwrap()) as usize;
        let mut b1 = vec![0u8; len1];
        sock.read_exact(&mut b1).await.expect("body1");
        received_seqs.push(seq1);
        let _ = seq1_seen_tx.send(seq1);

        // Wait until caller cancels future #1, then emit a LATE AckClipboard(seq1).
        let _ = send_late_ack_rx.await;
        let mut late_ack = [0u8; 9];
        late_ack[0] = 1;
        late_ack[1..9].copy_from_slice(&seq1.to_be_bytes());
        sock.write_all(&late_ack).await.expect("late ack");
        sock.flush().await.expect("flush late ack");

        // Read seq=2 (withhold ACK so we prove late ACK(seq1) does NOT satisfy seq2!).
        sock.read_exact(&mut hdr).await.expect("hdr2");
        let seq2 = u64::from_be_bytes(hdr[1..9].try_into().unwrap());
        let len2 = u32::from_be_bytes(hdr[10..14].try_into().unwrap()) as usize;
        let mut b2 = vec![0u8; len2];
        sock.read_exact(&mut b2).await.expect("body2");
        received_seqs.push(seq2);

        // Read seq=3 (send real AckClipboard(seq3)).
        sock.read_exact(&mut hdr).await.expect("hdr3");
        let seq3 = u64::from_be_bytes(hdr[1..9].try_into().unwrap());
        let len3 = u32::from_be_bytes(hdr[10..14].try_into().unwrap()) as usize;
        let mut b3 = vec![0u8; len3];
        sock.read_exact(&mut b3).await.expect("body3");
        received_seqs.push(seq3);
        let mut ack3 = [0u8; 9];
        ack3[0] = 1;
        ack3[1..9].copy_from_slice(&seq3.to_be_bytes());
        sock.write_all(&ack3).await.expect("ack3");
        sock.flush().await.expect("flush ack3");

        received_seqs
    });

    let stream2 = TcpStream::connect(addr2).await.expect("connect2");
    let ch2 = ScrcpyControlChannel::attach_standalone_tcp(stream2, false, cancel.child_token())
        .expect("attach2");
    let h2 = ch2.handle();

    // Start seq=1 wait and cancel/drop the future as soon as server receives packet 1.
    let mut seen_rx = seq1_seen_rx;
    {
        let clip_fut = h2.set_clipboard("取消不留死槽", true, Duration::from_secs(5));
        tokio::pin!(clip_fut);
        let cancelled_after_send = tokio::select! {
            _ = &mut clip_fut => false,
            res = &mut seen_rx => {
                assert_eq!(res.expect("seq1 seen"), 1);
                assert_eq!(h2.pending_ack_count(), 1, "pending slot must be registered while awaiting");
                true
            }
        };
        assert!(cancelled_after_send);
    } // `clip_fut` drops right here -> PendingAckGuard::drop MUST remove seq=1!
    assert_eq!(
        h2.pending_ack_count(),
        0,
        "dropping/cancelling set_clipboard future MUST deterministically clear pending_acks slot"
    );

    // Trigger late AckClipboard(1), then issue seq=2 without server ACK.
    let _ = send_late_ack_tx.send(());
    tokio::time::sleep(Duration::from_millis(20)).await;
    let r2 = h2
        .set_clipboard("迟到ACK不串号", true, Duration::from_millis(80))
        .await
        .expect("seq2 send ok");
    assert_eq!(r2.sequence, 2);
    assert!(r2.ok && !r2.acked, "late AckClipboard(1) must NEVER satisfy seq=2");
    assert_eq!(h2.pending_ack_count(), 0);

    // Positive control: seq=3 gets its real ACK.
    let r3 = h2
        .set_clipboard("正常ACK确认", true, Duration::from_millis(500))
        .await
        .expect("seq3 send ok");
    assert_eq!(r3.sequence, 3);
    assert!(r3.ok && r3.acked);
    assert_eq!(h2.pending_ack_count(), 0);

    let seqs = srv2.await.expect("srv2 join");
    assert_eq!(seqs, vec![1, 2, 3], "must emit exactly 3 SET_CLIPBOARD packets with zero blind re-paste");
    drop(ch2);
}
