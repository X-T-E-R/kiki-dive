//! Falsifiable offline integration contract for the Wave A anti-detect changes.
//!
//! Zero real Android devices, zero GUI windows/popups, zero audible output: every test uses
//! local `127.0.0.1` loopback TCP mocks and/or a deterministic mock ADB executor.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cua_devices_android::AndroidError;
use cua_devices_android::adb::{AdbCommandOutput, AdbExecutor, AndroidAdbClient, BoxFuture};
use cua_devices_android::input::{
    AndroidInputRouter, ClipboardRestoreOutcome, ClipboardRestorePolicy, GestureKeyframe,
    GesturePhase, HumanInputConfig, HumanizeProfile, InputChannel, SwipeGesturePlan, SwipeKind,
    SwipeOptions, TapOptions, TextInputChannel, TouchRng, TouchTransport,
    build_swipe_keyframes_with_kind,
};
use cua_devices_android::scrcpy::decoder::has_vcl_slice_nalu;
use cua_devices_android::scrcpy::protocol::{
    ControlMsgType, DeviceMsgType, PACKET_FLAG_KEY_FRAME, PACKET_FLAG_SESSION, ScrcpyLaunchConfig,
    TouchAction, has_sps_nalu, pressure_to_q16,
};
use cua_devices_android::scrcpy::session::{
    ClipboardSnapshot, DeviceSessionLock, LatestDecodedFrame, ScrcpyControlChannel,
    ScrcpyV4Session,
};
use cua_devices_android::scrcpy::uhid::{
    UHID_TOUCH_DEVICE_ID, UHID_TOUCH_DEVICE_NAME, UHID_TOUCH_PRODUCT_ID,
    UHID_TOUCH_REPORT_DESC_14B, UHID_TOUCH_REPORT_DESC_8B, UHID_TOUCH_VENDOR_ID,
    UhidDescriptorVersion, UhidState, UhidTestedAxes, UhidTouchCapability,
    encode_uhid_touch_report_14b, encode_uhid_touch_report_8b, map_logical_to_uhid_natural,
    q16_to_uhid_pressure,
};
use cua_devices_android::vision_guard::{
    DEFAULT_TIER_S_PACKAGES, ForegroundState, RiskWallKind, VisionGuard, VisionPolicy,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
struct RecordedAdbCall {
    args: Vec<String>,
}

type MockAdbHandler = Arc<dyn Fn(&[String]) -> Result<AdbCommandOutput, AndroidError> + Send + Sync>;

struct MockAdbExecutor {
    calls: Arc<Mutex<Vec<RecordedAdbCall>>>,
    handler: MockAdbHandler,
}

impl MockAdbExecutor {
    fn new(
        handler: impl Fn(&[String]) -> Result<AdbCommandOutput, AndroidError> + Send + Sync + 'static,
    ) -> (Arc<Self>, Arc<Mutex<Vec<RecordedAdbCall>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Arc::new(Self {
                calls: Arc::clone(&calls),
                handler: Arc::new(handler),
            }),
            calls,
        )
    }
}

impl AdbExecutor for MockAdbExecutor {
    fn run_adb<'a>(
        &'a self,
        args: &'a [String],
        _stdin_payload: Option<&'a [u8]>,
        _timeout: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(AndroidError::Cancelled {
                    operation: "mock_adb".to_owned(),
                });
            }
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(RecordedAdbCall {
                    args: args.to_vec(),
                });
            (self.handler)(args)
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

async fn read_control_packet<R>(r: &mut R) -> std::io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut typ = [0u8; 1];
    r.read_exact(&mut typ).await?;
    let t = typ[0];
    let mut full = vec![t];
    match t {
        x if x == ControlMsgType::InjectKeycode as u8 => {
            let mut rest = [0u8; 13];
            r.read_exact(&mut rest).await?;
            full.extend_from_slice(&rest);
        }
        x if x == ControlMsgType::InjectText as u8 => {
            let mut len_b = [0u8; 4];
            r.read_exact(&mut len_b).await?;
            let len = u32::from_be_bytes(len_b) as usize;
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).await?;
            full.extend_from_slice(&len_b);
            full.extend_from_slice(&body);
        }
        x if x == ControlMsgType::InjectTouchEvent as u8 => {
            let mut rest = [0u8; 31];
            r.read_exact(&mut rest).await?;
            full.extend_from_slice(&rest);
        }
        x if x == ControlMsgType::InjectScrollEvent as u8 => {
            let mut rest = [0u8; 20];
            r.read_exact(&mut rest).await?;
            full.extend_from_slice(&rest);
        }
        x if x == ControlMsgType::BackOrScreenOn as u8
            || x == ControlMsgType::SetDisplayPower as u8 =>
        {
            let mut rest = [0u8; 1];
            r.read_exact(&mut rest).await?;
            full.extend_from_slice(&rest);
        }
        x if x == ControlMsgType::ExpandNotificationPanel as u8
            || x == ControlMsgType::ExpandSettingsPanel as u8
            || x == ControlMsgType::CollapsePanels as u8
            || x == ControlMsgType::RotateDevice as u8
            || x == ControlMsgType::ResetVideo as u8 => {}
        x if x == ControlMsgType::GetClipboard as u8 => {
            let mut rest = [0u8; 1];
            r.read_exact(&mut rest).await?;
            full.extend_from_slice(&rest);
        }
        x if x == ControlMsgType::SetClipboard as u8 => {
            let mut hdr_b = [0u8; 13];
            r.read_exact(&mut hdr_b).await?;
            let len = u32::from_be_bytes([hdr_b[9], hdr_b[10], hdr_b[11], hdr_b[12]]) as usize;
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).await?;
            full.extend_from_slice(&hdr_b);
            full.extend_from_slice(&body);
        }
        x if x == ControlMsgType::UhidCreate as u8 => {
            let mut hdr = [0u8; 7];
            r.read_exact(&mut hdr).await?;
            let name_len = hdr[6] as usize;
            let mut name = vec![0u8; name_len];
            r.read_exact(&mut name).await?;
            let mut desc_len_b = [0u8; 2];
            r.read_exact(&mut desc_len_b).await?;
            let desc_len = u16::from_be_bytes(desc_len_b) as usize;
            let mut desc = vec![0u8; desc_len];
            r.read_exact(&mut desc).await?;
            full.extend_from_slice(&hdr);
            full.extend_from_slice(&name);
            full.extend_from_slice(&desc_len_b);
            full.extend_from_slice(&desc);
        }
        x if x == ControlMsgType::UhidInput as u8 => {
            let mut hdr = [0u8; 4];
            r.read_exact(&mut hdr).await?;
            let len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).await?;
            full.extend_from_slice(&hdr);
            full.extend_from_slice(&body);
        }
        x if x == ControlMsgType::UhidDestroy as u8 => {
            let mut rest = [0u8; 2];
            r.read_exact(&mut rest).await?;
            full.extend_from_slice(&rest);
        }
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown client control message type {other}"),
            ));
        }
    }
    Ok(full)
}

fn encode_device_clipboard(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(5 + bytes.len());
    out.push(DeviceMsgType::Clipboard as u8);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

fn encode_device_ack(seq: u64) -> [u8; 9] {
    let mut ack = [0u8; 9];
    ack[0] = DeviceMsgType::AckClipboard as u8;
    ack[1..9].copy_from_slice(&seq.to_be_bytes());
    ack
}

#[derive(Clone, Copy, Debug)]
struct ParsedTouch {
    action: u8,
    pointer_id: i64,
    x: i32,
    y: i32,
    screen_w: u16,
    screen_h: u16,
    pressure_q16: u16,
    action_button: i32,
    buttons: i32,
}

fn parse_touch_packet(raw: &[u8]) -> ParsedTouch {
    assert_eq!(raw.len(), 32, "INJECT_TOUCH_EVENT must be exactly 32 bytes");
    assert_eq!(raw[0], ControlMsgType::InjectTouchEvent as u8);
    ParsedTouch {
        action: raw[1],
        pointer_id: i64::from_be_bytes(raw[2..10].try_into().unwrap()),
        x: i32::from_be_bytes(raw[10..14].try_into().unwrap()),
        y: i32::from_be_bytes(raw[14..18].try_into().unwrap()),
        screen_w: u16::from_be_bytes(raw[18..20].try_into().unwrap()),
        screen_h: u16::from_be_bytes(raw[20..22].try_into().unwrap()),
        pressure_q16: u16::from_be_bytes(raw[22..24].try_into().unwrap()),
        action_button: i32::from_be_bytes(raw[24..28].try_into().unwrap()),
        buttons: i32::from_be_bytes(raw[28..32].try_into().unwrap()),
    }
}

fn parse_uhid_create(raw: &[u8]) -> (u16, u16, u16, String, Vec<u8>) {
    assert_eq!(raw[0], ControlMsgType::UhidCreate as u8);
    assert!(raw.len() >= 10, "UHID_CREATE packet too short");
    let id = u16::from_be_bytes([raw[1], raw[2]]);
    let vendor = u16::from_be_bytes([raw[3], raw[4]]);
    let product = u16::from_be_bytes([raw[5], raw[6]]);
    let name_len = raw[7] as usize;
    let name = String::from_utf8(raw[8..8 + name_len].to_vec()).expect("utf8 uhid name");
    let desc_off = 8 + name_len;
    let desc_len = u16::from_be_bytes([raw[desc_off], raw[desc_off + 1]]) as usize;
    let desc = raw[desc_off + 2..desc_off + 2 + desc_len].to_vec();
    assert_eq!(raw.len(), desc_off + 2 + desc_len);
    (id, vendor, product, name, desc)
}

fn decode_uhid_input(raw: &[u8]) -> (u16, Vec<u8>) {
    assert_eq!(raw[0], ControlMsgType::UhidInput as u8);
    assert!(raw.len() >= 5, "UHID_INPUT packet too short");
    let id = u16::from_be_bytes([raw[1], raw[2]]);
    let len = u16::from_be_bytes([raw[3], raw[4]]) as usize;
    assert_eq!(raw.len(), 5 + len, "UHID_INPUT report length mismatch");
    (id, raw[5..].to_vec())
}

async fn collect_packets(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>, n: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(n);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while out.len() < n {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for {n} control packets; received {}",
            out.len()
        );
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(pkt)) => out.push(pkt),
            Ok(None) => panic!(
                "control socket closed before {n} packets; received {}",
                out.len()
            ),
            Err(_) => panic!(
                "timed out waiting for {n} control packets; received {}",
                out.len()
            ),
        }
    }
    out
}

struct StandaloneControl {
    router: AndroidInputRouter,
    channel: ScrcpyControlChannel,
    adb_calls: Arc<Mutex<Vec<RecordedAdbCall>>>,
    pkt_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    server: JoinHandle<()>,
}

async fn spawn_standalone_control(
    config: HumanInputConfig,
    serial: &str,
) -> StandaloneControl {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind standalone control listener");
    let addr = listener.local_addr().expect("standalone control addr");
    let (pkt_tx, pkt_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let server = tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let _ = sock.set_nodelay(true);
        loop {
            match read_control_packet(&mut sock).await {
                Ok(pkt) => {
                    if pkt_tx.send(pkt).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let stream = TcpStream::connect(addr)
        .await
        .expect("connect standalone control socket");
    let channel = ScrcpyControlChannel::attach_standalone_tcp(
        stream,
        false, // clipboard_autosync = false throughout
        CancellationToken::new(),
    )
    .expect("attach standalone control channel");
    let ctrl = channel.handle();
    let (adb_exec, adb_calls) = MockAdbExecutor::new(|_| ok_out(""));
    let router = AndroidInputRouter::new(
        serial,
        AndroidAdbClient::with_executor(adb_exec),
        Some(ctrl),
    )
    .with_human_config(config);
    StandaloneControl {
        router,
        channel,
        adb_calls,
        pkt_rx,
        server,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClipboardWireMsg {
    Get {
        copy_key: u8,
    },
    Set {
        seq: u64,
        paste: bool,
        text: String,
    },
    Other(u8),
}

fn decode_clipboard_msg(raw: &[u8]) -> ClipboardWireMsg {
    match raw[0] {
        x if x == ControlMsgType::GetClipboard as u8 => {
            assert_eq!(raw.len(), 2, "GET_CLIPBOARD is exactly 2 bytes");
            ClipboardWireMsg::Get { copy_key: raw[1] }
        }
        x if x == ControlMsgType::SetClipboard as u8 => {
            assert!(raw.len() >= 14, "SET_CLIPBOARD header too short");
            let seq = u64::from_be_bytes(raw[1..9].try_into().unwrap());
            let paste = raw[9] != 0;
            let len = u32::from_be_bytes(raw[10..14].try_into().unwrap()) as usize;
            assert_eq!(raw.len(), 14 + len);
            let text = String::from_utf8(raw[14..14 + len].to_vec()).expect("utf8 clipboard");
            ClipboardWireMsg::Set { seq, paste, text }
        }
        other => ClipboardWireMsg::Other(other),
    }
}

// ---------------------------------------------------------------------------
// 1. Cross-config non-blocking DeviceSessionLock
// ---------------------------------------------------------------------------

#[test]
fn device_session_lock_cross_config_non_blocking_and_releases_on_drop() {
    let dir = tempfile::tempdir().expect("tempdir for lock dir");
    let key = "phone:DEMO_LOCK_01";

    let first = DeviceSessionLock::try_acquire_in_dir(dir.path(), key)
        .expect("first try_acquire_in_dir must succeed");
    assert_eq!(first.device_key(), key);
    assert!(first.path().starts_with(dir.path()));

    let started = Instant::now();
    let second = DeviceSessionLock::try_acquire_in_dir(dir.path(), key);
    let waited = started.elapsed();
    match second {
        Err(AndroidError::DeviceBusy { target_id, .. }) => assert_eq!(target_id, key),
        Ok(_) => panic!("second try_acquire while lock is held MUST fail with DeviceBusy"),
        Err(other) => panic!("expected DeviceBusy, got {other:?}"),
    }
    assert!(
        waited < Duration::from_millis(250),
        "try_acquire_in_dir must fail immediately (non-blocking), waited {waited:?}"
    );

    drop(first);
    let third = DeviceSessionLock::try_acquire_in_dir(dir.path(), key)
        .expect("third try_acquire after dropping first lock must succeed");
    assert_eq!(third.device_key(), key);
}

// ---------------------------------------------------------------------------
// 2. Dynamic pressure_q16 on wire (Balanced vs Raw)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn l1_dynamic_pressure_q16_on_wire_balanced_vs_raw() {
    let mut ctx = spawn_standalone_control(
        HumanInputConfig::for_profile(HumanizeProfile::Balanced),
        "DEMO_PHONE_PRESSURE",
    )
    .await;

    let bal = ctx
        .router
        .tap_with_options(
            540,
            1200,
            1080,
            2400,
            TapOptions {
                profile: Some(HumanizeProfile::Balanced),
                transport: Some(TouchTransport::ScrcpyTouch),
                hold_ms: Some(80),
                bounds: None,
                rotation_deg: 0,
            },
            CancellationToken::new(),
        )
        .await
        .expect("balanced tap");
    assert_eq!(bal.channel, InputChannel::ScrcpyV4);

    let bal_pkts = collect_packets(&mut ctx.pkt_rx, 3).await;
    let bal_down = parse_touch_packet(&bal_pkts[0]);
    assert_eq!(bal_down.action, TouchAction::Down as u8);
    assert_eq!(bal_down.pointer_id, -2, "slot 0 must use generic finger pointer id -2");
    assert_eq!((bal_down.x, bal_down.y), (540, 1200));
    assert_eq!((bal_down.screen_w, bal_down.screen_h), (1080, 2400));
    assert_eq!(bal_down.action_button, 1);
    assert_eq!(bal_down.buttons, 1);
    assert!(
        bal_down.pressure_q16 > 0 && bal_down.pressure_q16 < 0xFFFF,
        "Balanced DOWN pressure must be > 0 and < 0xFFFF, got {:#06x}",
        bal_down.pressure_q16
    );
    assert_eq!(
        bal_down.pressure_q16,
        pressure_to_q16(0.4 * 0.7).max(1),
        "Balanced DOWN pressure must encode base_pressure * 0.7"
    );
    let bal_move = parse_touch_packet(&bal_pkts[1]);
    assert_eq!(bal_move.action, TouchAction::Move as u8, "Balanced hold must emit HOLD MOVE frame");
    assert_eq!((bal_move.pointer_id, bal_move.x, bal_move.y), (-2, 540, 1200));
    assert_eq!(bal_move.action_button, 0);
    assert!(bal_move.pressure_q16 > 0, "HOLD MOVE pressure must be > 0");
    assert_ne!(
        bal_move.pressure_q16, bal_down.pressure_q16,
        "HOLD MOVE pressure must change/vary from DOWN pressure"
    );
    let bal_up = parse_touch_packet(&bal_pkts[2]);
    assert_eq!(bal_up.action, TouchAction::Up as u8);
    assert_eq!(bal_up.pressure_q16, 0, "UP pressure must be 0");
    assert_eq!(bal_up.buttons, 0);

    let raw = ctx
        .router
        .tap_with_options(
            540,
            1200,
            1080,
            2400,
            TapOptions {
                profile: Some(HumanizeProfile::Raw),
                transport: Some(TouchTransport::ScrcpyTouch),
                hold_ms: Some(50),
                bounds: None,
                rotation_deg: 0,
            },
            CancellationToken::new(),
        )
        .await
        .expect("raw tap");
    assert_eq!(raw.channel, InputChannel::ScrcpyV4);
    let raw_pkts = collect_packets(&mut ctx.pkt_rx, 2).await;
    let raw_down = parse_touch_packet(&raw_pkts[0]);
    assert_eq!(raw_down.action, TouchAction::Down as u8);
    assert_eq!(raw_down.pressure_q16, 0xFFFF, "Raw DOWN must use protocol baseline 0xFFFF");
    let raw_up = parse_touch_packet(&raw_pkts[1]);
    assert_eq!(raw_up.action, TouchAction::Up as u8);
    assert_eq!(raw_up.pressure_q16, 0, "Raw UP pressure must be 0");

    assert!(
        ctx.adb_calls.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "explicit scrcpy_touch must issue zero ADB calls"
    );
    drop(ctx.channel);
    let _ = tokio::time::timeout(Duration::from_secs(1), ctx.server).await;
}

// ---------------------------------------------------------------------------
// 3. UHID 8B/14B wire packets + never reroute after DOWN disconnect
// ---------------------------------------------------------------------------

async fn uhid_explicit_8b_contract() {
    let mut ctx = spawn_standalone_control(
        HumanInputConfig {
            transport: TouchTransport::UhidTouch,
            ..HumanInputConfig::default()
        },
        "DEMO_PHONE_UHID_8B",
    )
    .await;

    let ctrl = ctx.router.scrcpy_control().unwrap().clone();
    // Enqueueing UHID_CREATE alone MUST stop at Creating (never fabricate Mapped!).
    let st = ctrl
        .ensure_uhid_touch_registered(UhidDescriptorVersion::Baseline8B)
        .expect("enqueue UHID_CREATE");
    assert_eq!(
        st,
        UhidState::Creating {
            descriptor: UhidDescriptorVersion::Baseline8B
        }
    );
    assert!(
        ctx.router.pointer_down(0, 540, 1200, 1080, 2400, false).is_err(),
        "must refuse UHID touch before real kernel/display Mapped confirmation"
    );
    // Confirm kernel node + display association -> transitions to Mapped.
    let mapped = ctrl
        .confirm_uhid_touch_mapped(
            UhidDescriptorVersion::Baseline8B,
            Some("/dev/input/event9".to_owned()),
            0,
        )
        .expect("confirm UHID mapped");
    assert_eq!(
        mapped,
        UhidState::Mapped {
            descriptor: UhidDescriptorVersion::Baseline8B,
            device_id: UHID_TOUCH_DEVICE_ID,
            kernel_node: Some("/dev/input/event9".to_owned()),
            display_id: 0,
        }
    );

    assert_eq!(
        ctx.router.pointer_down(0, 540, 1200, 1080, 2400, false).unwrap(),
        InputChannel::UhidTouch
    );
    assert_eq!(
        ctx.router.pointer_move(0, 600, 1300).unwrap(),
        InputChannel::UhidTouch
    );
    assert_eq!(
        ctx.router
            .pointer_up(0, 600, 1300, CancellationToken::new())
            .await
            .unwrap(),
        InputChannel::UhidTouch
    );
    assert_eq!(
        ctx.router.scrcpy_control().unwrap().uhid_state(),
        UhidState::Mapped {
            descriptor: UhidDescriptorVersion::Baseline8B,
            device_id: UHID_TOUCH_DEVICE_ID,
            kernel_node: Some("/dev/input/event9".to_owned()),
            display_id: 0,
        }
    );

    let pkts = collect_packets(&mut ctx.pkt_rx, 4).await;

    // UHID_CREATE(12, id=4) with 8B baseline descriptor.
    let create = parse_uhid_create(&pkts[0]);
    assert_eq!(pkts[0][0], ControlMsgType::UhidCreate as u8);
    assert_eq!(create.0, UHID_TOUCH_DEVICE_ID);
    assert_eq!(create.1, UHID_TOUCH_VENDOR_ID);
    assert_eq!(create.2, UHID_TOUCH_PRODUCT_ID);
    assert_eq!(create.3, UHID_TOUCH_DEVICE_NAME);
    assert_eq!(create.4, UHID_TOUCH_REPORT_DESC_8B);
    assert_eq!(pkts[0][1] as u16, 0);
    assert_eq!(pkts[0][2], 4, "UHID outer device id must be big-endian 4");

    // UHID_INPUT(13, 8B) DOWN.
    let (down_x, down_y) = map_logical_to_uhid_natural(540, 1200, 1080, 2400, 0);
    let expected_down = encode_uhid_touch_report_8b(true, 0, down_x, down_y);
    let (id_down, report_down) = decode_uhid_input(&pkts[1]);
    assert_eq!(id_down, UHID_TOUCH_DEVICE_ID);
    assert_eq!(report_down.len(), 8, "baseline UHID report must be exactly 8 bytes");
    assert_eq!(report_down, expected_down.as_slice());

    // UHID_INPUT(13, 8B) pointer_move.
    let (move_x, move_y) = map_logical_to_uhid_natural(600, 1300, 1080, 2400, 0);
    let expected_move = encode_uhid_touch_report_8b(true, 0, move_x, move_y);
    let (id_move, report_move) = decode_uhid_input(&pkts[2]);
    assert_eq!(id_move, UHID_TOUCH_DEVICE_ID);
    assert_eq!(report_move.len(), 8);
    assert_eq!(report_move, expected_move.as_slice());

    // UHID_INPUT(13, 8B) pointer_up -> tip and contact count zeroed.
    let expected_up = encode_uhid_touch_report_8b(false, 0, move_x, move_y);
    let (id_up, report_up) = decode_uhid_input(&pkts[3]);
    assert_eq!(id_up, UHID_TOUCH_DEVICE_ID);
    assert_eq!(report_up.len(), 8);
    assert_eq!(report_up, expected_up.as_slice());
    assert_eq!(report_up[0], 1, "report id stays 1");
    assert_eq!(report_up[1], 0, "UP tip switch must be 0");
    assert_eq!(report_up[7], 0, "UP contact count must be 0");

    // Held UHID contact + destroy_uhid_touch_and_flush must flush all-up AND UHID_DESTROY(14) over TCP.
    ctrl.send_uhid_touch_8b(true, 0, move_x, move_y).unwrap();
    let flushed = ctrl
        .destroy_uhid_touch_and_flush(Duration::from_millis(500))
        .await
        .expect("destroy_uhid_touch_and_flush");
    assert!(flushed, "destroy_uhid_touch_and_flush must flush over TCP");
    let teardown_pkts = collect_packets(&mut ctx.pkt_rx, 3).await;
    // [0] held DOWN, [1] forced UP, [2] UHID_DESTROY(14, id=4)
    let (_, td_up) = decode_uhid_input(&teardown_pkts[1]);
    assert_eq!(td_up[1], 0, "teardown must emit tip=0 all-up before destroy");
    assert_eq!(teardown_pkts[2], vec![ControlMsgType::UhidDestroy as u8, 0, 4]);

    assert!(ctx.adb_calls.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    drop(ctx.channel);
    let _ = tokio::time::timeout(Duration::from_secs(1), ctx.server).await;
}

async fn uhid_auto_promotion_14b_contract() {
    let mut ctx = spawn_standalone_control(
        HumanInputConfig {
            transport: TouchTransport::Auto,
            ..HumanInputConfig::default()
        },
        "DEMO_PHONE_UHID_14B",
    )
    .await;
    // Populate verified device/build/server_sha256 metadata on router.
    ctx.router = ctx
        .router
        .with_device_key("phone:DEMO_PHONE_UHID_14B")
        .with_android_build("AP3A")
        .with_server_sha256("84924bd5")
        .with_display_id(0);

    let cap_unverified = UhidTouchCapability {
        device_key: "phone:DEMO_PHONE_UHID_14B".to_owned(),
        android_build: "AP3A".to_owned(),
        server_sha256: "84924bd5".to_owned(),
        descriptor_version: UhidDescriptorVersion::Extended14B,
        display_id: 0,
        supported_rotations: vec![0, 90, 180, 270],
        tested: None,
    };

    // 1. Auto without capability -> ScrcpyV4.
    let raw1 = ctx
        .router
        .tap_with_options(
            540,
            1200,
            1080,
            2400,
            TapOptions {
                profile: Some(HumanizeProfile::Raw),
                transport: None, // Auto
                hold_ms: Some(20),
                bounds: None,
                rotation_deg: 0,
            },
            CancellationToken::new(),
        )
        .await
        .expect("auto raw tap without capability");
    assert_eq!(raw1.channel, InputChannel::ScrcpyV4);
    assert_eq!(raw1.requested_transport, TouchTransport::Auto);
    assert_eq!(raw1.actual_transport, TouchTransport::ScrcpyTouch);
    let raw1_pkts = collect_packets(&mut ctx.pkt_rx, 2).await;
    assert_eq!(raw1_pkts[0][0], ControlMsgType::InjectTouchEvent as u8);

    // 2. Auto with capability that lacks tested.xy=true -> still ScrcpyV4, UHID stays unregistered.
    ctx.router.set_uhid_capability(Some(cap_unverified.clone()));
    let raw2 = ctx
        .router
        .tap_with_options(
            540,
            1200,
            1080,
            2400,
            TapOptions {
                profile: Some(HumanizeProfile::Raw),
                transport: None,
                hold_ms: Some(20),
                bounds: None,
                rotation_deg: 0,
            },
            CancellationToken::new(),
        )
        .await
        .expect("auto raw tap with unverified capability");
    assert_eq!(raw2.channel, InputChannel::ScrcpyV4);
    let raw2_pkts = collect_packets(&mut ctx.pkt_rx, 2).await;
    assert_eq!(raw2_pkts[0][0], ControlMsgType::InjectTouchEvent as u8);
    assert_eq!(
        ctx.router.scrcpy_control().unwrap().uhid_state(),
        UhidState::Absent,
        "UHID must NOT be registered before tested.xy == true"
    );

    // 3. Record tested.xy = true AND confirm real kernel/display mapping -> Auto promotes to UHID 14B.
    let cap_tested = UhidTouchCapability {
        tested: Some(UhidTestedAxes {
            xy: true,
            pressure: true,
            touch_major: true,
            touch_minor: true,
            max_contacts: 1,
        }),
        ..cap_unverified
    };
    ctx.router.set_uhid_capability(Some(cap_tested));
    // Without confirmed Mapped state, Auto stays on ScrcpyV4!
    let ctrl_14b = ctx.router.scrcpy_control().unwrap().clone();
    ctrl_14b
        .ensure_uhid_touch_registered(UhidDescriptorVersion::Extended14B)
        .expect("enqueue 14B create");
    ctrl_14b
        .confirm_uhid_touch_mapped(
            UhidDescriptorVersion::Extended14B,
            Some("/dev/input/event10".to_owned()),
            0,
        )
        .expect("confirm 14B mapped");
    let promoted = ctx
        .router
        .tap_with_options(
            540,
            1200,
            1080,
            2400,
            TapOptions {
                profile: Some(HumanizeProfile::Balanced),
                transport: None,
                hold_ms: Some(80),
                bounds: None,
                rotation_deg: 0,
            },
            CancellationToken::new(),
        )
        .await
        .expect("auto promoted uhid tap");
    assert_eq!(promoted.channel, InputChannel::UhidTouch);
    assert_eq!(promoted.requested_transport, TouchTransport::Auto);
    assert_eq!(promoted.actual_transport, TouchTransport::UhidTouch);
    assert!(
        promoted.reason.starts_with("auto_promoted_uhid"),
        "promotion reason={}",
        promoted.reason
    );
    assert_eq!(
        ctx.router.scrcpy_control().unwrap().uhid_state(),
        UhidState::Mapped {
            descriptor: UhidDescriptorVersion::Extended14B,
            device_id: UHID_TOUCH_DEVICE_ID,
            kernel_node: Some("/dev/input/event10".to_owned()),
            display_id: 0,
        }
    );

    let uhid_pkts = collect_packets(&mut ctx.pkt_rx, 4).await;
    let create = parse_uhid_create(&uhid_pkts[0]);
    assert_eq!(uhid_pkts[0][0], ControlMsgType::UhidCreate as u8);
    assert_eq!(create.0, UHID_TOUCH_DEVICE_ID);
    assert_eq!(
        create.4, UHID_TOUCH_REPORT_DESC_14B,
        "promoted UHID must register 14B descriptor"
    );

    let (down_x, down_y) = map_logical_to_uhid_natural(540, 1200, 1080, 2400, 0);
    let p_down_expected_q16 = pressure_to_q16(0.4 * 0.7).max(1);
    let p_down_expected = q16_to_uhid_pressure(p_down_expected_q16);

    // 14B DOWN report carries real pressure and coordinates.
    let (id_down, rep_down) = decode_uhid_input(&uhid_pkts[1]);
    assert_eq!(id_down, UHID_TOUCH_DEVICE_ID);
    assert_eq!(rep_down.len(), 14, "extended UHID report must be exactly 14 bytes");
    assert_eq!(rep_down[0], 1);
    assert_eq!(rep_down[1], 1, "DOWN tip must be 1");
    assert_eq!(rep_down[2], 0, "contact id 0");
    assert_eq!(u16::from_le_bytes([rep_down[3], rep_down[4]]), down_x);
    assert_eq!(u16::from_le_bytes([rep_down[5], rep_down[6]]), down_y);
    let down_pressure = u16::from_le_bytes([rep_down[7], rep_down[8]]);
    assert_eq!(
        down_pressure, p_down_expected,
        "14B DOWN pressure must be q16_to_uhid_pressure(real pressure_q16)"
    );
    assert!(down_pressure > 0 && down_pressure < 1023);
    assert_eq!(u16::from_le_bytes([rep_down[9], rep_down[10]]), 0);
    assert_eq!(u16::from_le_bytes([rep_down[11], rep_down[12]]), 0);
    assert_eq!(rep_down[13], 1);

    // 14B HOLD MOVE report carries changed real pressure.
    let (id_move, rep_move) = decode_uhid_input(&uhid_pkts[2]);
    assert_eq!(id_move, UHID_TOUCH_DEVICE_ID);
    assert_eq!(rep_move.len(), 14);
    assert_eq!(rep_move[1], 1, "HOLD MOVE tip must stay 1");
    assert_eq!(u16::from_le_bytes([rep_move[3], rep_move[4]]), down_x);
    assert_eq!(u16::from_le_bytes([rep_move[5], rep_move[6]]), down_y);
    let move_pressure = u16::from_le_bytes([rep_move[7], rep_move[8]]);
    assert!(move_pressure > 0);
    assert_ne!(
        move_pressure, down_pressure,
        "HOLD MOVE 14B pressure must vary from DOWN"
    );
    assert_eq!(rep_move[13], 1);

    // 14B UP clears tip, pressure, width, height and contact count.
    let (id_up, rep_up) = decode_uhid_input(&uhid_pkts[3]);
    assert_eq!(id_up, UHID_TOUCH_DEVICE_ID);
    assert_eq!(rep_up.len(), 14);
    assert_eq!(rep_up[1], 0, "UP tip must be 0");
    assert_eq!(u16::from_le_bytes([rep_up[7], rep_up[8]]), 0, "UP pressure must be 0");
    assert_eq!(u16::from_le_bytes([rep_up[9], rep_up[10]]), 0);
    assert_eq!(u16::from_le_bytes([rep_up[11], rep_up[12]]), 0);
    assert_eq!(rep_up[13], 0);

    // Direct 14B positive control: real width/height/pressure bytes on the wire.
    let ctrl = ctx.router.scrcpy_control().unwrap().clone();
    ctrl.send_uhid_touch_14b(true, 0, 12_345, 23_456, 512, 256, 384)
        .unwrap();
    ctrl.send_uhid_touch_14b(false, 0, 12_345, 23_456, 512, 256, 384)
        .unwrap();
    let direct_pkts = collect_packets(&mut ctx.pkt_rx, 2).await;
    let (_, direct_down) = decode_uhid_input(&direct_pkts[0]);
    assert_eq!(
        direct_down,
        encode_uhid_touch_report_14b(true, 0, 12_345, 23_456, 512, 256, 384).as_slice()
    );
    let (_, direct_up) = decode_uhid_input(&direct_pkts[1]);
    assert_eq!(
        direct_up,
        encode_uhid_touch_report_14b(false, 0, 12_345, 23_456, 512, 256, 384).as_slice()
    );

    assert!(ctx.adb_calls.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    drop(ctx.channel);
    let _ = tokio::time::timeout(Duration::from_secs(1), ctx.server).await;
}

async fn uhid_down_disconnect_never_reroutes_to_adb() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind disconnect mock");
    let addr = listener.local_addr().expect("disconnect mock addr");
    let server = tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            panic!("control accept failed");
        };
        let _ = sock.set_nodelay(true);
        let first = read_control_packet(&mut sock)
            .await
            .expect("server must receive DOWN touch before disconnect");
        // Peer dies immediately after DOWN was delivered.
        drop(sock);
        first
    });
    let stream = TcpStream::connect(addr).await.expect("connect");
    let channel = ScrcpyControlChannel::attach_standalone_tcp(
        stream,
        false,
        CancellationToken::new(),
    )
    .expect("attach standalone control");
    let ctrl = channel.handle();
    let (adb_exec, adb_calls) = MockAdbExecutor::new(|_| ok_out(""));
    let router = AndroidInputRouter::new(
        "DEMO_PHONE_DROP",
        AndroidAdbClient::with_executor(adb_exec),
        Some(ctrl),
    )
    .with_human_config(HumanInputConfig {
        transport: TouchTransport::Auto,
        ..HumanInputConfig::default()
    });

    let result = router
        .tap_with_options(
            540,
            1200,
            1080,
            2400,
            TapOptions {
                profile: Some(HumanizeProfile::Balanced),
                transport: Some(TouchTransport::Auto),
                hold_ms: Some(200),
                bounds: None,
                rotation_deg: 0,
            },
            CancellationToken::new(),
        )
        .await;
    let err = result.expect_err("tap must return error after control socket dies post-DOWN");
    assert!(
        matches!(err, AndroidError::Transport(_)),
        "expected Transport error after post-DOWN disconnect, got {err:?}"
    );

    let first = tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("disconnect server join timeout")
        .expect("disconnect server task");
    let down = parse_touch_packet(&first);
    assert_eq!(
        down.action,
        TouchAction::Down as u8,
        "first wire packet must be DOWN before the simulated disconnect"
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        adb_calls.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "DOWN entered then control socket death MUST NOT trigger any ADB replay subprocess"
    );
    drop(channel);
}

#[tokio::test]
async fn l1_uhid_8b_14b_auto_promotion_and_no_reroute_after_down_disconnect() {
    uhid_explicit_8b_contract().await;
    uhid_auto_promotion_14b_contract().await;
    uhid_down_disconnect_never_reroutes_to_adb().await;
}

// ---------------------------------------------------------------------------
// 4. L2 Read vs Fling vs Drag + no 180..720 ms clamp + sleep_until timing
// ---------------------------------------------------------------------------

fn moves_of(plan: &SwipeGesturePlan) -> Vec<GestureKeyframe> {
    plan.points
        .iter()
        .copied()
        .filter(|p| p.phase == GesturePhase::Move)
        .collect()
}

#[test]
fn l2_swipe_read_fling_drag_and_explicit_durations_contract() {
    let sw = 1080u32;
    let sh = 2400u32;

    // 1. Read (Balanced & Stealth): last two MOVE frames dwell at endpoint (zero end velocity),
    //    and the first moving frame obeys min_jerk with no legacy 0.05 jump.
    for profile in [HumanizeProfile::Balanced, HumanizeProfile::Stealth] {
        let cfg = HumanInputConfig::for_profile(profile);
        let mut rng = TouchRng::seeded(42);
        let plan = build_swipe_keyframes_with_kind(
            540,
            1900,
            540,
            800,
            sw,
            sh,
            None,
            SwipeKind::Read,
            &cfg,
            &mut rng,
        );
        let moves = moves_of(&plan);
        assert!(
            moves.len() >= 4,
            "{profile:?} Read needs interior + tail settle MOVE frames"
        );
        let last = moves[moves.len() - 1];
        let prev = moves[moves.len() - 2];
        assert_eq!(
            (last.x, last.y),
            (plan.x2, plan.y2),
            "{profile:?} Read final MOVE must sit at endpoint"
        );
        assert_eq!(
            (prev.x, prev.y),
            (plan.x2, plan.y2),
            "{profile:?} Read last two MOVE frames must both dwell at endpoint"
        );
        assert_eq!((last.x, last.y), (prev.x, prev.y), "final MOVE velocity must be 0");
        let up = plan.points.last().expect("UP frame");
        assert_eq!(up.phase, GesturePhase::Up);
        assert_eq!((up.x, up.y), (plan.x2, plan.y2));
        assert_eq!(up.pressure_q16, 0);

        let start = (plan.x1, plan.y1);
        let end = (plan.x2, plan.y2);
        let first_moving = moves
            .iter()
            .find(|m| (m.x, m.y) != start)
            .expect("must have a first moving MOVE frame");
        let dx = (end.0 - start.0) as f64;
        let dy = (end.1 - start.1) as f64;
        let len_sq = (dx * dx + dy * dy).max(1.0);
        let projection =
            ((first_moving.x - start.0) as f64 * dx + (first_moving.y - start.1) as f64 * dy)
                / len_sq;
        assert!(
            (0.0..0.025).contains(&projection),
            "{profile:?} first min_jerk frame must not have legacy >=0.05 jump, projection={projection}"
        );
        let total_dist = len_sq.sqrt();
        let first_dist = ((first_moving.x - start.0) as f64).hypot((first_moving.y - start.1) as f64);
        assert!(
            first_dist < total_dist * 0.045,
            "{profile:?} first frame moved {first_dist}px out of {total_dist}px (legacy 0.05 jump?)"
        );
    }

    // 2. Fling has zero tail settle frames and its final step velocity is clearly larger than Read.
    let cfg = HumanInputConfig::for_profile(HumanizeProfile::Balanced);
    let mut rng_read = TouchRng::seeded(7);
    let read_plan = build_swipe_keyframes_with_kind(
        540,
        1900,
        540,
        800,
        sw,
        sh,
        None,
        SwipeKind::Read,
        &cfg,
        &mut rng_read,
    );
    let mut rng_fling = TouchRng::seeded(7);
    let fling_plan = build_swipe_keyframes_with_kind(
        540,
        1900,
        540,
        800,
        sw,
        sh,
        None,
        SwipeKind::Fling,
        &cfg,
        &mut rng_fling,
    );
    let read_moves = moves_of(&read_plan);
    let fling_moves = moves_of(&fling_plan);
    assert!(fling_moves.len() >= 3, "Fling needs interior trajectory moves");
    let f_last = fling_moves[fling_moves.len() - 1];
    let f_prev = fling_moves[fling_moves.len() - 2];
    assert_eq!(
        (f_last.x, f_last.y),
        (fling_plan.x2, fling_plan.y2),
        "Fling final MOVE reaches endpoint"
    );
    assert_ne!(
        (f_last.x, f_last.y),
        (f_prev.x, f_prev.y),
        "Fling must have NO stationary tail settle frame before UP"
    );
    let fling_last_step = ((f_last.x - f_prev.x) as f64).hypot((f_last.y - f_prev.y) as f64);
    let r_last = read_moves[read_moves.len() - 1];
    let r_prev = read_moves[read_moves.len() - 2];
    let read_last_step = ((r_last.x - r_prev.x) as f64).hypot((r_last.y - r_prev.y) as f64);
    assert_eq!(read_last_step, 0.0, "Read must settle to zero velocity at endpoint");
    assert!(
        fling_last_step > 100.0,
        "Fling last step velocity must be much larger than Read's settled step, got {fling_last_step}px"
    );
    assert!(fling_last_step > read_last_step + 50.0);
    let fling_up = fling_plan.points.last().expect("Fling UP");
    assert_eq!(fling_up.phase, GesturePhase::Up);
    assert_eq!(fling_up.pressure_q16, 0);

    // 3. Drag endpoints are exact input coordinates (zero endpoint jitter).
    let mut rng_drag = TouchRng::seeded(99);
    let drag_plan = build_swipe_keyframes_with_kind(
        123,
        987,
        876,
        432,
        sw,
        sh,
        Some(260),
        SwipeKind::Drag,
        &cfg,
        &mut rng_drag,
    );
    assert_eq!((drag_plan.x1, drag_plan.y1), (123, 987));
    assert_eq!((drag_plan.x2, drag_plan.y2), (876, 432));
    let drag_down = drag_plan.points.first().expect("Drag DOWN");
    assert_eq!((drag_down.phase, drag_down.x, drag_down.y), (GesturePhase::Down, 123, 987));
    let drag_second = drag_plan.points[1];
    assert_eq!(
        (drag_second.phase, drag_second.x, drag_second.y),
        (GesturePhase::Move, 123, 987),
        "Drag lead settle must stay at exact start endpoint"
    );
    let drag_moves = moves_of(&drag_plan);
    let drag_last_move = drag_moves.last().expect("Drag final MOVE");
    assert_eq!(
        (drag_last_move.x, drag_last_move.y),
        (876, 432),
        "Drag final MOVE must equal exact input endpoint"
    );
    let drag_up = drag_plan.points.last().expect("Drag UP");
    assert_eq!((drag_up.phase, drag_up.x, drag_up.y), (GesturePhase::Up, 876, 432));

    // 4. Explicit 100ms and 950ms durations are preserved exactly (never clamped to 180..720ms).
    for (duration, kind, profile) in [
        (100u32, SwipeKind::Read, HumanizeProfile::Balanced),
        (100u32, SwipeKind::Fling, HumanizeProfile::Fast),
        (950u32, SwipeKind::Drag, HumanizeProfile::Stealth),
        (950u32, SwipeKind::Read, HumanizeProfile::Balanced),
    ] {
        let cfg = HumanInputConfig::for_profile(profile);
        let mut rng = TouchRng::seeded(11);
        let plan = build_swipe_keyframes_with_kind(
            300,
            1800,
            700,
            600,
            sw,
            sh,
            Some(duration),
            kind,
            &cfg,
            &mut rng,
        );
        assert_eq!(
            plan.duration_ms, duration,
            "explicit duration_ms={duration} must not be clamped to 180..720"
        );
        assert_eq!(plan.points.first().unwrap().time_ms, 0);
        assert_eq!(plan.points.last().unwrap().time_ms, duration);
        assert_eq!(plan.points.last().unwrap().phase, GesturePhase::Up);
        assert!(plan.points.windows(2).all(|w| w[0].time_ms <= w[1].time_ms));
    }
}

#[tokio::test]
async fn l2_sleep_until_short_swipe_tap_and_explicit_durations_no_thinking_wait() {
    let ctx = spawn_standalone_control(HumanInputConfig::default(), "DEMO_PHONE_TIMING").await;

    // 60ms Read swipe: real elapsed ~60ms, never clamped to 180ms, zero extra thinking wait.
    let t0 = Instant::now();
    let r_swipe60 = ctx
        .router
        .swipe_with_options(
            540,
            1900,
            540,
            1100,
            1080,
            2400,
            SwipeOptions {
                kind: SwipeKind::Read,
                profile: Some(HumanizeProfile::Balanced),
                transport: Some(TouchTransport::ScrcpyTouch),
                duration_ms: Some(60),
                rotation_deg: 0,
            },
            CancellationToken::new(),
        )
        .await
        .expect("60ms swipe");
    let wall_swipe60 = t0.elapsed();
    assert_eq!(r_swipe60.planned_ms, 60);
    assert_eq!(r_swipe60.duration_ms, 60);
    assert_eq!(r_swipe60.channel, InputChannel::ScrcpyV4);
    assert!(
        wall_swipe60 >= Duration::from_millis(50),
        "sleep_until must actually wait ~60ms, took {wall_swipe60:?}"
    );
    assert!(
        wall_swipe60 < Duration::from_millis(170),
        "60ms swipe took {wall_swipe60:?}; legacy 180ms clamp or added thinking wait detected"
    );
    assert!(
        (50..170).contains(&r_swipe60.elapsed_ms),
        "router elapsed_ms={} for 60ms swipe",
        r_swipe60.elapsed_ms
    );

    // 60ms tap (Balanced hold): same absolute-clock sleep_until behavior, zero thinking wait.
    let t0 = Instant::now();
    let r_tap60 = ctx
        .router
        .tap_with_options(
            540,
            1200,
            1080,
            2400,
            TapOptions {
                profile: Some(HumanizeProfile::Balanced),
                transport: Some(TouchTransport::ScrcpyTouch),
                hold_ms: Some(60),
                bounds: None,
                rotation_deg: 0,
            },
            CancellationToken::new(),
        )
        .await
        .expect("60ms tap");
    let wall_tap60 = t0.elapsed();
    assert_eq!(r_tap60.planned_ms, 60);
    assert_eq!(r_tap60.duration_ms, 60);
    assert!(
        wall_tap60 >= Duration::from_millis(50),
        "60ms tap must wait ~60ms, took {wall_tap60:?}"
    );
    assert!(
        wall_tap60 < Duration::from_millis(170),
        "60ms tap took {wall_tap60:?}; added thinking wait detected"
    );
    assert!(
        (50..170).contains(&r_tap60.elapsed_ms),
        "router elapsed_ms={} for 60ms tap",
        r_tap60.elapsed_ms
    );

    // Explicit 100ms swipe (below legacy 180ms lower clamp) through real router.
    let t0 = Instant::now();
    let r_swipe100 = ctx
        .router
        .swipe_with_options(
            540,
            1900,
            540,
            1100,
            1080,
            2400,
            SwipeOptions {
                kind: SwipeKind::Read,
                profile: Some(HumanizeProfile::Balanced),
                transport: Some(TouchTransport::ScrcpyTouch),
                duration_ms: Some(100),
                rotation_deg: 0,
            },
            CancellationToken::new(),
        )
        .await
        .expect("100ms swipe");
    let wall_swipe100 = t0.elapsed();
    assert_eq!(r_swipe100.planned_ms, 100);
    assert_eq!(r_swipe100.duration_ms, 100);
    assert!(
        wall_swipe100 >= Duration::from_millis(88),
        "100ms swipe returned too early: {wall_swipe100:?}"
    );
    assert!(
        wall_swipe100 < Duration::from_millis(180),
        "100ms swipe took {wall_swipe100:?}; legacy 180ms lower clamp detected"
    );

    // Explicit 950ms swipe (above legacy 720ms upper clamp) through real router.
    let t0 = Instant::now();
    let r_swipe950 = ctx
        .router
        .swipe_with_options(
            540,
            1900,
            540,
            1100,
            1080,
            2400,
            SwipeOptions {
                kind: SwipeKind::Read,
                profile: Some(HumanizeProfile::Balanced),
                transport: Some(TouchTransport::ScrcpyTouch),
                duration_ms: Some(950),
                rotation_deg: 0,
            },
            CancellationToken::new(),
        )
        .await
        .expect("950ms swipe");
    let wall_swipe950 = t0.elapsed();
    assert_eq!(r_swipe950.planned_ms, 950);
    assert_eq!(r_swipe950.duration_ms, 950);
    assert!(
        wall_swipe950 >= Duration::from_millis(900),
        "950ms swipe took only {wall_swipe950:?}; legacy 720ms upper clamp detected"
    );
    assert!(
        wall_swipe950 < Duration::from_millis(1500),
        "950ms swipe unexpectedly slow: {wall_swipe950:?}"
    );

    assert!(ctx.adb_calls.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    drop(ctx.channel);
    let _ = tokio::time::timeout(Duration::from_secs(1), ctx.server).await;
}

// ---------------------------------------------------------------------------
// 5. L3 GET_CLIPBOARD with clipboard_autosync=false, IfUnchanged/Off, correlation loss
// ---------------------------------------------------------------------------

#[tokio::test]
async fn l3_get_clipboard_with_autosync_off_restore_policies_and_correlation_loss() {
    // Case A: IfUnchanged normal restoration with clipboard_autosync=false.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept A");
            let _ = sock.set_nodelay(true);
            let mut log = Vec::new();

            let p = read_control_packet(&mut sock).await.expect("A GET1");
            log.push(decode_clipboard_msg(&p));
            sock.write_all(&encode_device_clipboard("old-clip")).await.unwrap();

            let p = read_control_packet(&mut sock).await.expect("A SET1");
            let msg = decode_clipboard_msg(&p);
            if let ClipboardWireMsg::Set { seq, .. } = msg {
                sock.write_all(&encode_device_ack(seq)).await.unwrap();
            }
            log.push(msg);

            let p = read_control_packet(&mut sock).await.expect("A GET2");
            log.push(decode_clipboard_msg(&p));
            sock.write_all(&encode_device_clipboard("你好世界")).await.unwrap();

            let p = read_control_packet(&mut sock).await.expect("A SET2");
            let msg = decode_clipboard_msg(&p);
            if let ClipboardWireMsg::Set { seq, .. } = msg {
                sock.write_all(&encode_device_ack(seq)).await.unwrap();
            }
            log.push(msg);

            let p = read_control_packet(&mut sock).await.expect("A GET3");
            log.push(decode_clipboard_msg(&p));
            sock.write_all(&encode_device_clipboard("old-clip")).await.unwrap();

            while let Ok(p) = read_control_packet(&mut sock).await {
                log.push(decode_clipboard_msg(&p));
            }
            log
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let channel = ScrcpyControlChannel::attach_standalone_tcp(
            stream,
            false, // clipboard_autosync = false
            CancellationToken::new(),
        )
        .expect("attach A");
        let handle = channel.handle();
        let (adb_exec, _) = MockAdbExecutor::new(|_| ok_out(""));
        let router = AndroidInputRouter::new(
            "DEMO_CLIP_A",
            AndroidAdbClient::with_executor(adb_exec),
            Some(handle),
        )
        .with_human_config(HumanInputConfig {
            clipboard_restore: ClipboardRestorePolicy::IfUnchanged,
            clipboard_get_timeout_ms: 300,
            clipboard_consume_wait_ms: 0,
            ..HumanInputConfig::default()
        });

        let receipt = router
            .type_text(
                "你好世界",
                false,
                Duration::from_millis(500),
                CancellationToken::new(),
            )
            .await
            .expect("A type_text");
        assert!(receipt.ok, "receipt.ok must be true");
        assert!(receipt.acked, "receipt.acked must be true");
        assert_eq!(receipt.channel, TextInputChannel::ScrcpyClipboardPaste);
        // A04: ACK alone NEVER proves app consumption; type_text MUST NOT sleep & blindly overwrite!
        assert_eq!(
            receipt.restore,
            ClipboardRestoreOutcome::SkippedConsumptionUnknown
        );
        let old_clip = receipt
            .previous_clipboard
            .as_deref()
            .expect("previous_clipboard must be snapshotted for verified restore");
        assert_eq!(old_clip, "old-clip");

        // Without consumption_verified=true, restore must still skip.
        assert_eq!(
            router
                .restore_clipboard_if_unchanged(
                    "你好世界",
                    old_clip,
                    false,
                    Duration::from_millis(500),
                    CancellationToken::new(),
                )
                .await,
            ClipboardRestoreOutcome::SkippedConsumptionUnknown
        );

        // Once independent receiver/visual evidence proves consumption (consumption_verified=true),
        // restore compares current clipboard, writes old value, and verifies readback.
        let restore_outcome = router
            .restore_clipboard_if_unchanged(
                "你好世界",
                old_clip,
                true,
                Duration::from_millis(500),
                CancellationToken::new(),
            )
            .await;
        assert_eq!(restore_outcome, ClipboardRestoreOutcome::RestoredTextVerified);

        drop(channel);
        let log = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("A server join timeout")
            .expect("A server task");
        assert_eq!(
            log.len(),
            5,
            "expected exact GET, SET(paste), GET, SET(restore), GET sequence, got {log:?}"
        );
        assert_eq!(log[0], ClipboardWireMsg::Get { copy_key: 0 });
        match &log[1] {
            ClipboardWireMsg::Set { seq, paste, text } => {
                assert_eq!(*seq, receipt.sequence.expect("paste receipt seq"));
                assert!(*paste, "paste SET must have paste=true");
                assert_eq!(text, "你好世界");
            }
            other => panic!("expected paste SET, got {other:?}"),
        }
        assert_eq!(log[2], ClipboardWireMsg::Get { copy_key: 0 });
        match &log[3] {
            ClipboardWireMsg::Set { seq, paste, text } => {
                assert!(!*paste, "restore SET must have paste=false");
                assert_eq!(text, "old-clip");
                if let ClipboardWireMsg::Set { seq: first_seq, .. } = &log[1] {
                    assert!(*seq > *first_seq, "restore sequence must be monotonic");
                }
            }
            other => panic!("expected restore SET, got {other:?}"),
        }
        assert_eq!(log[4], ClipboardWireMsg::Get { copy_key: 0 });
    }

    // Case B: IfUnchanged where the user changed clipboard mid-flow -> no restore SET.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept B");
            let _ = sock.set_nodelay(true);
            let mut log = Vec::new();

            let p = read_control_packet(&mut sock).await.expect("B GET1");
            log.push(decode_clipboard_msg(&p));
            sock.write_all(&encode_device_clipboard("old-clip")).await.unwrap();

            let p = read_control_packet(&mut sock).await.expect("B SET1");
            let msg = decode_clipboard_msg(&p);
            if let ClipboardWireMsg::Set { seq, .. } = msg {
                sock.write_all(&encode_device_ack(seq)).await.unwrap();
            }
            log.push(msg);

            let p = read_control_packet(&mut sock).await.expect("B GET2");
            log.push(decode_clipboard_msg(&p));
            sock.write_all(&encode_device_clipboard("user-new-clip")).await.unwrap();

            while let Ok(p) = read_control_packet(&mut sock).await {
                log.push(decode_clipboard_msg(&p));
            }
            log
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let channel = ScrcpyControlChannel::attach_standalone_tcp(
            stream,
            false,
            CancellationToken::new(),
        )
        .expect("attach B");
        let handle = channel.handle();
        let (adb_exec, _) = MockAdbExecutor::new(|_| ok_out(""));
        let router = AndroidInputRouter::new(
            "DEMO_CLIP_B",
            AndroidAdbClient::with_executor(adb_exec),
            Some(handle),
        )
        .with_human_config(HumanInputConfig {
            clipboard_restore: ClipboardRestorePolicy::IfUnchanged,
            clipboard_get_timeout_ms: 300,
            clipboard_consume_wait_ms: 0,
            ..HumanInputConfig::default()
        });

        let receipt = router
            .type_text(
                "你好世界",
                false,
                Duration::from_millis(500),
                CancellationToken::new(),
            )
            .await
            .expect("B type_text");
        assert!(receipt.ok && receipt.acked);
        assert_eq!(
            receipt.restore,
            ClipboardRestoreOutcome::SkippedConsumptionUnknown
        );
        let restore_outcome = router
            .restore_clipboard_if_unchanged(
                "你好世界",
                receipt.previous_clipboard.as_deref().unwrap(),
                true,
                Duration::from_millis(500),
                CancellationToken::new(),
            )
            .await;
        assert_eq!(restore_outcome, ClipboardRestoreOutcome::SkippedUserModified);

        // Give a rogue restore packet time to hit the wire before closing.
        tokio::time::sleep(Duration::from_millis(60)).await;
        drop(channel);
        let log = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("B server join timeout")
            .expect("B server task");
        assert_eq!(
            log.len(),
            3,
            "user-modified clipboard must NOT receive a restore SET_CLIPBOARD; log={log:?}"
        );
        assert_eq!(log[0], ClipboardWireMsg::Get { copy_key: 0 });
        assert!(matches!(
            &log[1],
            ClipboardWireMsg::Set { paste: true, text, .. } if text == "你好世界"
        ));
        assert_eq!(log[2], ClipboardWireMsg::Get { copy_key: 0 });
    }

    // Case C: Off -> zero GET_CLIPBOARD, only one paste SET, restore Disabled.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept C");
            let _ = sock.set_nodelay(true);
            let mut log = Vec::new();

            let p = read_control_packet(&mut sock).await.expect("C SET");
            let msg = decode_clipboard_msg(&p);
            if let ClipboardWireMsg::Set { seq, .. } = msg {
                sock.write_all(&encode_device_ack(seq)).await.unwrap();
            }
            log.push(msg);

            while let Ok(p) = read_control_packet(&mut sock).await {
                log.push(decode_clipboard_msg(&p));
            }
            log
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let channel = ScrcpyControlChannel::attach_standalone_tcp(
            stream,
            false,
            CancellationToken::new(),
        )
        .expect("attach C");
        let handle = channel.handle();
        let (adb_exec, _) = MockAdbExecutor::new(|_| ok_out(""));
        let router = AndroidInputRouter::new(
            "DEMO_CLIP_C",
            AndroidAdbClient::with_executor(adb_exec),
            Some(handle),
        )
        .with_human_config(HumanInputConfig {
            clipboard_restore: ClipboardRestorePolicy::Off,
            clipboard_get_timeout_ms: 300,
            clipboard_consume_wait_ms: 0,
            ..HumanInputConfig::default()
        });

        let receipt = router
            .type_text(
                "你好世界",
                false,
                Duration::from_millis(500),
                CancellationToken::new(),
            )
            .await
            .expect("C type_text");
        assert!(receipt.ok && receipt.acked);
        assert_eq!(receipt.restore, ClipboardRestoreOutcome::Disabled);

        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(channel);
        let log = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("C server join timeout")
            .expect("C server task");
        assert_eq!(
            log.len(),
            1,
            "Off policy must send zero GET_CLIPBOARD and exactly one SET_CLIPBOARD; log={log:?}"
        );
        assert!(matches!(
            &log[0],
            ClipboardWireMsg::Set { paste: true, text, .. } if text == "你好世界"
        ));
    }

    // Case D: GET timeout marks correlation lost; late reply never mispaired with next GET.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (late_tx, late_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept D");
            let _ = sock.set_nodelay(true);
            let mut log = Vec::new();

            let p = read_control_packet(&mut sock).await.expect("D GET1");
            log.push(decode_clipboard_msg(&p));

            // Wait until first GET timed out, then emit a LATE clipboard reply.
            let _ = late_rx.await;
            sock.write_all(&encode_device_clipboard("late-clip-reply"))
                .await
                .unwrap();
            sock.flush().await.ok();

            tokio::select! {
                r = read_control_packet(&mut sock) => {
                    if let Ok(p) = r {
                        log.push(decode_clipboard_msg(&p));
                    }
                }
                _ = done_rx => {}
            }
            log
        });

        let stream = TcpStream::connect(addr).await.unwrap();
        let channel = ScrcpyControlChannel::attach_standalone_tcp(
            stream,
            false, // clipboard_autosync = false
            CancellationToken::new(),
        )
        .expect("attach D");
        let handle = channel.handle();
        assert!(!handle.is_clipboard_read_corrupted());

        let snap1 = handle
            .get_clipboard(Duration::from_millis(40))
            .await
            .expect("first GET must return Unavailable on timeout, not Err");
        match &snap1 {
            ClipboardSnapshot::Unavailable(reason) => assert!(
                reason.contains("clipboard_get_timeout"),
                "expected timeout reason, got {reason}"
            ),
            other => panic!("expected Unavailable timeout, got {other:?}"),
        }
        assert!(
            handle.is_clipboard_read_corrupted(),
            "GET timeout MUST mark clipboard_read_corrupted=true"
        );

        // Server emits late reply while caller is between requests.
        let _ = late_tx.send(());
        tokio::time::sleep(Duration::from_millis(30)).await;

        let second_started = Instant::now();
        let snap2 = tokio::time::timeout(
            Duration::from_millis(200),
            handle.get_clipboard(Duration::from_millis(500)),
        )
        .await
        .expect("second GET after correlation loss must return immediately")
        .expect("second GET must return Ok(Unavailable(..))");
        assert!(
            second_started.elapsed() < Duration::from_millis(100),
            "corrupted GET must short-circuit without waiting for timeout"
        );
        match snap2 {
            ClipboardSnapshot::Unavailable(reason) => assert_eq!(
                reason, "clipboard_read_correlation_lost",
                "subsequent GET must return exact clipboard_read_correlation_lost"
            ),
            ClipboardSnapshot::TextOnly(text) => panic!(
                "late server reply must NEVER be mispaired to the next GET_CLIPBOARD (got {text:?})"
            ),
        }

        let _ = done_tx.send(());
        let log = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("D server join timeout")
            .expect("D server task");
        assert_eq!(
            log,
            vec![ClipboardWireMsg::Get { copy_key: 0 }],
            "only the first GET may hit the wire; second GET must not be sent after correlation loss"
        );
        drop(channel);
    }
}

// ---------------------------------------------------------------------------
// 6. L4 VisionGuard xhs/meituan configurable Tier S + risk wall cooldown=0 + temporary IME restore
// ---------------------------------------------------------------------------

#[test]
fn l4_vision_guard_xhs_meituan_tier_s_configurable_and_risk_wall_no_lockout() {
    // Default policy has empty tier_s_packages and allow_a11y_tree=true (no hardcoded 15-app auto-lock).
    let default_policy = VisionPolicy::default();
    assert!(default_policy.allow_a11y_tree);
    assert!(default_policy.tier_s_packages.is_empty());
    assert!(
        DEFAULT_TIER_S_PACKAGES.contains(&"com.xingin.xhs")
            && DEFAULT_TIER_S_PACKAGES.contains(&"com.sankuai.meituan"),
        "optional DEFAULT_TIER_S_PACKAGES preset stays available for opt-in"
    );

    let default_guard = VisionGuard::new(default_policy.clone());
    for pkg in ["com.xingin.xhs", "com.sankuai.meituan", "com.taobao.taobao"] {
        let fg = ForegroundState::settled(pkg);
        assert!(!default_guard.is_vision_only(&fg), "default empty tier_s_packages must not force pure vision on {pkg}");
        default_guard
            .check_a11y_allowed(&fg)
            .expect("default empty tier_s_packages must allow a11y");
    }

    // Opting into the preset enables per-package Tier S pure-vision enforcement.
    let preset_policy = VisionPolicy {
        tier_s_packages: DEFAULT_TIER_S_PACKAGES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        ..VisionPolicy::default()
    };
    let guard = VisionGuard::new(preset_policy.clone());
    for pkg in ["com.xingin.xhs", "com.sankuai.meituan"] {
        let fg = ForegroundState::settled(pkg);
        assert!(guard.is_vision_only(&fg), "{pkg} must enforce pure vision when in tier_s_packages");
        let err = guard
            .check_a11y_allowed(&fg)
            .expect_err("opted-in Tier S package must block a11y tree");
        assert!(matches!(err, AndroidError::TierSBlocked { .. }));
    }
    // Positive control under the same policy: non-Tier-S Settings is allowed.
    assert!(
        guard
            .check_a11y_allowed(&ForegroundState::settled("com.android.settings"))
            .is_ok()
    );
    // Strict pure-vision policy blocks even Settings.
    let strict_guard = VisionGuard::new(VisionPolicy::strict_vision_only());
    assert!(
        strict_guard
            .check_a11y_allowed(&ForegroundState::settled("com.android.settings"))
            .is_err()
    );

    // User removes xhs & meituan from configurable tier_s_packages -> both are allowed.
    let mut custom_policy = preset_policy;
    custom_policy
        .tier_s_packages
        .retain(|p| p != "com.xingin.xhs" && p != "com.sankuai.meituan");
    guard.set_policy(custom_policy);
    for pkg in ["com.xingin.xhs", "com.sankuai.meituan"] {
        let fg = ForegroundState::settled(pkg);
        assert!(!guard.is_vision_only(&fg), "{pkg} must be allowed after user removal");
        guard
            .check_a11y_allowed(&fg)
            .expect("user-removed Tier S package must be allowed");
    }
    // Other opted-in Tier S entries remain enforced.
    assert!(
        guard
            .check_a11y_allowed(&ForegroundState::settled("com.taobao.taobao"))
            .is_err()
    );

    // Risk wall decision: zero cooldown (no 1800s lockout), no retry when Tier S opted in.
    let retry_guard = VisionGuard::new(VisionPolicy {
        tier_s_packages: DEFAULT_TIER_S_PACKAGES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        risk_wall_max_retries: 3,
        ..VisionPolicy::default()
    });
    for (pkg, kind) in [
        ("com.xingin.xhs", RiskWallKind::BaxiaOrPunish),
        ("com.sankuai.meituan", RiskWallKind::SliderCaptcha),
        ("com.tencent.mm", RiskWallKind::ForcedLoginWall),
    ] {
        let decision = retry_guard.handle_risk_wall_for(&ForegroundState::settled(pkg), kind, 0);
        assert_eq!(
            decision.cooldown_secs, 0,
            "{pkg} risk wall must have zero cooldown (legacy 1800s lockout removed)"
        );
        assert!(!decision.allow_retry, "{pkg} Tier S risk wall must not retry");
        assert!(
            decision.require_human_handoff,
            "{pkg} Tier S risk wall must require human handoff"
        );
        assert_eq!(decision.retries_remaining, 0);
    }
    assert_eq!(
        retry_guard.risk_wall_stops_count(),
        3,
        "each forced risk-wall stop must increment counter"
    );

    // Symmetric contrast: settled non-Tier-S package still honors configured retry budget (cooldown stays 0).
    let normal_decision = retry_guard.handle_risk_wall_for(
        &ForegroundState::settled("com.android.settings"),
        RiskWallKind::SliderCaptcha,
        0,
    );
    assert!(normal_decision.allow_retry);
    assert_eq!(normal_decision.retries_remaining, 3);
    assert!(!normal_decision.require_human_handoff);
    assert_eq!(normal_decision.cooldown_secs, 0);
}

fn spawn_ime_mock(
    initial_current: &str,
    installed: &'static str,
    original: &'static str,
    temporary: &'static str,
) -> (AndroidAdbClient, Arc<Mutex<Vec<RecordedAdbCall>>>) {
    let current = Arc::new(Mutex::new(initial_current.to_owned()));
    let current_ref = Arc::clone(&current);
    let (exec, calls) = MockAdbExecutor::new(move |args| {
        if args.ends_with(&[
            "settings".to_owned(),
            "get".to_owned(),
            "secure".to_owned(),
            "default_input_method".to_owned(),
        ]) {
            return ok_out(&format!(
                "{}\n",
                current_ref.lock().unwrap_or_else(|e| e.into_inner())
            ));
        }
        if args.ends_with(&["ime".to_owned(), "list".to_owned(), "-s".to_owned()]) {
            return ok_out(installed);
        }
        if let Some(last) = args.last() {
            if last.contains(&format!("'ime' 'set' '{original}'")) {
                *current_ref.lock().unwrap_or_else(|e| e.into_inner()) = original.to_owned();
                return ok_out("Input method selected\n");
            }
            if last.contains(&format!("'ime' 'disable' '{temporary}'")) {
                return ok_out("Input method disabled\n");
            }
            if last.contains("'ime' 'disable'") {
                return err_out(1, "", "unexpected disable target");
            }
        }
        ok_out("")
    });
    (AndroidAdbClient::with_executor(exec), calls)
}

#[tokio::test]
async fn l4_temporary_ime_restore_exact_and_zero_adb_when_unchanged() {
    let original = "com.sohu.inputmethod.sogou/.SogouIME$Inner";
    let temporary = "com.kiki.dive.tempime/.TempIme";
    let installed = "com.sohu.inputmethod.sogou/.SogouIME$Inner\ncom.kiki.dive.tempime/.TempIme\ncom.android.adbkeyboard/.AdbIME\n";

    // (a) Tool never changed IME -> zero ADB calls.
    {
        let (exec, calls) = MockAdbExecutor::new(|_| ok_out(""));
        let client = AndroidAdbClient::with_executor(exec);
        assert!(!client.has_pending_temporary_ime_change("DEMO_IME_NOOP"));
        let out = client
            .ensure_clean_ime_if_tool_changed("DEMO_IME_NOOP", CancellationToken::new())
            .await
            .expect("no-op clean check");
        assert!(!out.changed);
        assert_eq!(out.reason.as_deref(), Some("no_tool_ime_change"));
        assert!(
            calls.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "must issue ZERO adb calls when tool never changed IME"
        );
    }

    // (b) Recorded temporary change (enabled by tool) -> restore exact original component and disable ONLY temporary.
    {
        let (client, calls) = spawn_ime_mock(temporary, installed, original, temporary);
        client.record_temporary_ime_change_with_enabled("DEMO_IME_RESTORE", original, temporary, true);
        assert!(client.has_pending_temporary_ime_change("DEMO_IME_RESTORE"));

        let out = client
            .ensure_clean_ime_if_tool_changed("DEMO_IME_RESTORE", CancellationToken::new())
            .await
            .expect("restore temporary IME");
        assert!(out.changed);
        assert_eq!(out.previous, temporary);
        assert_eq!(out.current, original);
        assert_eq!(out.restored.as_deref(), Some(original));
        assert_eq!(out.reason, None);
        assert!(!client.has_pending_temporary_ime_change("DEMO_IME_RESTORE"));

        let recorded = calls.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            recorded.len(),
            6,
            "expected query, list, set, query, list, disable; got {recorded:?}"
        );
        assert_eq!(
            recorded[2].args.last().unwrap(),
            &format!("'ime' 'set' '{original}'"),
            "must restore exact original IME component"
        );
        assert_eq!(
            recorded[5].args.last().unwrap(),
            &format!("'ime' 'disable' '{temporary}'"),
            "must disable ONLY the temporary IME component"
        );
        assert!(
            recorded[2..5].iter().all(|c| {
                !c.args
                    .last()
                    .is_some_and(|a| a.contains("'ime' 'disable'"))
            }),
            "must read back restored IME before disabling temporary IME"
        );
        assert!(
            !recorded
                .iter()
                .any(|c| c.args.last().is_some_and(|a| a.contains("'ime' 'disable'") && a.contains(original))),
            "must NEVER disable the original user IME"
        );
    }

    // (c) User already switched away -> stop cleanup, leave user's current keyboard untouched.
    {
        let user_ime = "com.user.custom/.UserKeyboard";
        let (client, calls) = spawn_ime_mock(user_ime, installed, original, temporary);
        client.record_temporary_ime_change("DEMO_IME_SWITCHED", original, temporary);

        let out = client
            .ensure_clean_ime_if_tool_changed("DEMO_IME_SWITCHED", CancellationToken::new())
            .await
            .expect("user switched away");
        assert!(!out.changed);
        assert_eq!(out.reason.as_deref(), Some("user_switched_ime"));
        assert_eq!(out.previous, user_ime);
        assert_eq!(out.current, user_ime);
        assert_eq!(out.restored, None);
        assert!(!client.has_pending_temporary_ime_change("DEMO_IME_SWITCHED"));

        let recorded = calls.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            recorded.len(),
            2,
            "only IME read queries are allowed when user already switched; got {recorded:?}"
        );
        assert!(
            recorded.iter().all(|c| {
                !c.args.last().is_some_and(|a| {
                    a.contains("'ime' 'set'") || a.contains("'ime' 'disable'")
                })
            }),
            "must not change or disable anything once user switched keyboard"
        );
    }
}

// ---------------------------------------------------------------------------
// 7. Shared on-demand H.264 decoder + CONFIG|KEYFRAME first frame decoded 64x64
// ---------------------------------------------------------------------------

async fn wait_for_decoded_frame(
    rx: &mut cua_devices_android::scrcpy::session::PixelDecoderSubscription,
) -> Arc<LatestDecodedFrame> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = rx.borrow().clone() {
            return frame;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for LatestDecodedFrame"
        );
        tokio::time::timeout(remaining, rx.changed())
            .await
            .expect("timed out waiting for decoder watch change")
            .expect("decoder task exited before producing frame");
    }
}

#[tokio::test]
async fn l5_shared_on_demand_h264_decoder_decodes_combined_config_keyframe_64x64() {
    use openh264::encoder::Encoder;
    use openh264::formats::{RgbSliceU8, YUVBuffer};

    // Encode a real 64x64 IDR containing inline SPS/PPS using OpenH264.
    let width = 64usize;
    let height = 64usize;
    let mut rgb = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        for x in 0..width {
            rgb.extend_from_slice(&[(x * 4) as u8, (y * 4) as u8, 128]);
        }
    }
    let mut encoder = Encoder::new().expect("openh264 Encoder::new");
    let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (width, height)));
    let bitstream = encoder.encode(&yuv).expect("openh264 encode 64x64 IDR");
    let annex_b = bitstream.to_vec();
    assert!(!annex_b.is_empty(), "encoded IDR must be non-empty");
    assert!(
        has_sps_nalu(&annex_b),
        "encoder IDR must carry inline SPS/PPS NALU"
    );
    assert!(
        has_vcl_slice_nalu(&annex_b),
        "encoder IDR must carry VCL coded slice NALU"
    );

    // Local mock scrcpy v4 dual-socket server: header + 64x64 SessionMeta + single KEYFRAME
    // packet whose payload already contains inline SPS/PPS + IDR (no separate config packet).
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind video mock");
    let addr: SocketAddr = listener.local_addr().expect("video mock addr");
    let server = tokio::spawn(async move {
        let Ok((mut video_sock, _)) = listener.accept().await else {
            return;
        };
        let _ = video_sock.set_nodelay(true);
        let _ = video_sock.write_all(&[0x00]).await;
        let Ok((mut ctrl_sock, _)) = listener.accept().await else {
            return;
        };
        let _ = ctrl_sock.set_nodelay(true);

        let mut hdr = [0u8; 68];
        let name = b"Mock 64x64 H264";
        hdr[..name.len()].copy_from_slice(name);
        hdr[64..68].copy_from_slice(b"h264");
        let _ = video_sock.write_all(&hdr).await;

        let mut sess = [0u8; 12];
        sess[0..8].copy_from_slice(&(PACKET_FLAG_SESSION | u64::from(64u32)).to_be_bytes());
        sess[8..12].copy_from_slice(&64u32.to_be_bytes());
        let _ = video_sock.write_all(&sess).await;

        let mut pkt_hdr = [0u8; 12];
        pkt_hdr[0..8].copy_from_slice(&PACKET_FLAG_KEY_FRAME.to_be_bytes());
        pkt_hdr[8..12].copy_from_slice(&(annex_b.len() as u32).to_be_bytes());
        let _ = video_sock.write_all(&pkt_hdr).await;
        let _ = video_sock.write_all(&annex_b).await;
        let _ = video_sock.flush().await;

        let mut video_buf = [0u8; 128];
        let mut ctrl_buf = [0u8; 128];
        loop {
            tokio::select! {
                r = video_sock.read(&mut video_buf) => if matches!(r, Ok(0) | Err(_)) { break; },
                r = ctrl_sock.read(&mut ctrl_buf) => if matches!(r, Ok(0) | Err(_)) { break; },
            }
        }
    });

    let session = ScrcpyV4Session::connect_dual_socket_tcp(
        "DEMO_PHONE_H264",
        addr,
        ScrcpyLaunchConfig::read_only_preview(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .expect("connect mock scrcpy v4 session");
    assert_eq!(session.info().width, 64);
    assert_eq!(session.info().height, 64);
    assert!(session.frames_received() >= 1);
    assert!(session.keyframes_received() >= 1);

    // Without explicit ensure_pixel_decoder(): zero software decoding overhead.
    assert!(
        !session.pixel_decoder_spawned(),
        "pixel decoder must NOT spawn before ensure_pixel_decoder()"
    );
    assert!(
        session.latest_decoded_frame().is_none(),
        "no decoded frame may exist before ensure_pixel_decoder()"
    );

    // Two calls spawn at most one shared decoder; both receivers see the same frame.
    let mut rx1 = session.ensure_pixel_decoder();
    assert!(session.pixel_decoder_spawned());
    let mut rx2 = session.ensure_pixel_decoder();
    assert!(session.pixel_decoder_spawned());

    let frame1 = wait_for_decoded_frame(&mut rx1).await;
    assert_eq!(frame1.session_epoch, session.session_epoch());
    assert_eq!((frame1.video_width, frame1.video_height), (64, 64));
    assert_eq!(frame1.rgba.dimensions(), (64, 64));
    assert_eq!(frame1.rgba.as_raw().len(), 64 * 64 * 4);
    assert!(
        frame1
            .rgba
            .as_raw()
            .chunks_exact(4)
            .all(|px| px[3] == 255),
        "decoded RGBA alpha must be opaque"
    );

    let frame2 = wait_for_decoded_frame(&mut rx2).await;
    assert_eq!(frame1.seq, frame2.seq);
    assert!(
        Arc::ptr_eq(&frame1, &frame2),
        "both ensure_pixel_decoder receivers must share the single decoder's LatestDecodedFrame"
    );
    let latest = session
        .latest_decoded_frame()
        .expect("latest_decoded_frame after decode");
    assert_eq!(latest.seq, frame1.seq);
    assert!(Arc::ptr_eq(&latest, &frame1));

    // A05: Dropping one subscription keeps the shared decoder alive; dropping the LAST
    // pixel subscription stops the software H.264 decoder immediately (0 soft-decode overhead).
    drop(rx1);
    assert!(
        session.pixel_decoder_spawned(),
        "decoder must stay active while rx2 is still alive"
    );
    drop(rx2);
    assert!(
        !session.pixel_decoder_spawned(),
        "decoder must stop immediately once the last pixel consumer drops"
    );
    assert!(
        session.latest_decoded_frame().is_none(),
        "no stale decoded frame may remain after pixel decoder stops"
    );

    let _ = session.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
}

#[tokio::test]
async fn r2_a04_clipboard_262131_limit_write_epoch_fence_and_ime_enabled_flag() {
    // 1. 262_131..=262_138 B snapshot must be rejected as Unavailable (cannot fit in SET_CLIPBOARD 262_130 B).
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_control_packet(&mut sock).await.unwrap();
            let oversized = "x".repeat(262_134);
            sock.write_all(&encode_device_clipboard(&oversized))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });
        let stream = TcpStream::connect(addr).await.unwrap();
        let channel =
            ScrcpyControlChannel::attach_standalone_tcp(stream, false, CancellationToken::new())
                .unwrap();
        let snap = channel
            .handle()
            .get_clipboard(Duration::from_millis(500))
            .await
            .unwrap();
        assert!(
            matches!(snap, ClipboardSnapshot::Unavailable(ref r) if r.contains("262134")),
            "262_134 B snapshot must be rejected as Unavailable, got {snap:?}"
        );
        drop(channel);
        let _ = server.await;
    }

    // 2. Owner-scoped release_all_for_epoch(Some(old_epoch)) must NOT release new owner's finger.
    {
        let mut ctx = spawn_standalone_control(HumanInputConfig::default(), "DEMO_EPOCH_FENCE").await;
        let ctrl = ctx.router.scrcpy_control().unwrap().clone();
        let epoch_a = ctrl.current_write_epoch();
        ctrl.send_touch(TouchAction::Down, 0, 100, 100, 1080, 2400, 0)
            .unwrap();
        let _ = collect_packets(&mut ctx.pkt_rx, 1).await;

        // Owner B takes over: revoke epoch A, press slot 1 under epoch B.
        let epoch_b = ctrl.revoke_write_epoch();
        assert_eq!(epoch_b, epoch_a + 1);
        ctrl.send_touch(TouchAction::Down, 1, 500, 500, 1080, 2400, 0)
            .unwrap();
        let _ = collect_packets(&mut ctx.pkt_rx, 1).await;

        // Late cleanup for old owner A releases slot 0 ONLY, leaving owner B's slot 1 held!
        let rec = ctrl
            .release_all_for_epoch(Some(epoch_a), Duration::from_millis(500))
            .await;
        assert!(rec.delivered);
        assert_eq!(rec.released_pointer_slots, vec![0]);
        assert_eq!(
            ctrl.active_pointer_slots(),
            vec![1],
            "late cleanup of epoch A must never release epoch B's held slot 1"
        );
        drop(ctx.channel);
        let _ = tokio::time::timeout(Duration::from_secs(1), ctx.server).await;
    }

    // 3. IME restore when was_enabled_by_tool=false restores original IME without running `ime disable`.
    {
        let original = "com.sohu.inputmethod.sogou/.SogouIME$Inner";
        let temporary = "com.kiki.dive.tempime/.TempIme";
        let installed = "com.sohu.inputmethod.sogou/.SogouIME$Inner\ncom.kiki.dive.tempime/.TempIme\n";
        let (client, calls) = spawn_ime_mock(temporary, installed, original, temporary);
        client.record_temporary_ime_change("DEMO_IME_NO_DISABLE", original, temporary);
        let out = client
            .ensure_clean_ime_if_tool_changed("DEMO_IME_NO_DISABLE", CancellationToken::new())
            .await
            .unwrap();
        assert!(out.changed);
        assert_eq!(out.current, original);
        let recorded = calls.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(
            !recorded
                .iter()
                .any(|c| c.args.last().is_some_and(|a| a.contains("'ime' 'disable'"))),
            "must NOT disable a temporary IME that was already enabled before our tool ran: {recorded:?}"
        );
    }
}
