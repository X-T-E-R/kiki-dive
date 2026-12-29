//! Wave 3A contract tests for `cua-devices` optional multi-device assembly,
//! single-use zero-disk `CredentialVault` over IPC, real loopback RFB streaming,
//! and Android Tier-S `VisionGuard` enforcement.

#![cfg(feature = "all-devices")]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cua_contract::{MouseButton, Rect};
use cua_devices::adapters::{
    AndroidDeviceAdapter, RfbPveDeviceAdapter, UuRemoteDeviceAdapter, V42DeviceAdapter,
};
use cua_devices::{
    ActionEnvelope, ActionStep, ActorOrigin, AdapterConnectContext, AdapterConnectOutput,
    AdapterObserveOutput, AdapterStepOutcome, ControlKind, CoordinateMode,
    DIVE_SCREEN_HEADER_BYTES, DIVE_SCREEN_MAGIC, DIVE_SCREEN_VERSION, DeviceAdapter, DeviceError,
    DeviceIpcClient, DeviceIpcServer, DeviceKind, DeviceRuntime, DeviceStore, FrameEncoding,
    FrameRef, FrameTransform, LifecycleOp, LifecycleRequest, LifecycleStatus, MediaKind,
    ObserveOptions, SavedDeviceRecord, ScreenEvent, ScreenOffer, TargetEndpoint, TargetGeometry,
    TargetRecord, TomlConfigDeviceStore, UnifiedDomainArbiter, WriteFence, now_unix_ms,
};
use cua_devices_android::adb::{AdbCommandOutput, AdbExecutor, AndroidAdbClient};
use cua_devices_android::error::AndroidError;
use cua_devices_remote::rfb::unpack_dirty_rect_frame;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn test_ipc_endpoint(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let _ = dir;
        std::path::PathBuf::from(format!(
            r"\\.\pipe\kiki-dive-wave3a-{name}-{}",
            Uuid::new_v4().simple()
        ))
    }
    #[cfg(not(windows))]
    {
        dir.join(format!("{name}.sock"))
    }
}

#[test]
fn dynamic_capabilities_reflect_registered_adapters() {
    let rt = DeviceRuntime::new_in_memory();
    let base_caps = rt.advertised_capabilities();
    assert!(
        base_caps.iter().any(|c| c == "credentials.transient_ref.v1"),
        "base capabilities must include credentials.transient_ref.v1: {base_caps:?}"
    );
    for family in [
        "local.desktop.v1",
        "remote.uu.v1",
        "remote.rfb_pve.v1",
        "remote.v42.v1",
        "phone.android.v1",
    ] {
        assert!(
            !base_caps.iter().any(|c| c == family),
            "unregistered family '{family}' must not be advertised: {base_caps:?}"
        );
    }

    rt.register_adapter(Arc::new(UuRemoteDeviceAdapter::new()));
    rt.register_adapter(Arc::new(RfbPveDeviceAdapter::new(rt.store())));
    rt.register_adapter(Arc::new(V42DeviceAdapter::new()));
    rt.register_adapter(Arc::new(AndroidDeviceAdapter::new()));

    let full_caps = rt.advertised_capabilities();
    for expected in [
        "credentials.transient_ref.v1",
        "remote.uu.v1",
        "remote.rfb_pve.v1",
        "remote.v42.v1",
        "phone.android.v1",
    ] {
        assert!(
            full_caps.iter().any(|c| c == expected),
            "expected registered adapter capability '{expected}' in {full_caps:?}"
        );
    }
}

struct SecretCaptureAdapter {
    received_secrets: Arc<Mutex<Vec<String>>>,
}

impl DeviceAdapter for SecretCaptureAdapter {
    fn adapter_id(&self) -> &'static str {
        "secret-capture-probe"
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &["probe.secret.v1"]
    }

    fn owns_target(&self, target_key: &str) -> bool {
        target_key.starts_with("vnc:probe-")
    }

    fn discover_targets(
        &self,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn connect(
        &self,
        _target_key: &str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
        Box::pin(async {
            Err(DeviceError::InvalidRequest {
                message: "expected connect_with_context".to_owned(),
            })
        })
    }

    fn connect_with_context(
        &self,
        _target_key: &str,
        ctx: AdapterConnectContext,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
        let sink = Arc::clone(&self.received_secrets);
        Box::pin(async move {
            let debug_ctx = format!("{ctx:?}");
            if let Some(ref secret) = ctx.secret {
                assert!(
                    !debug_ctx.contains(secret.as_str()),
                    "AdapterConnectContext Debug leaked secret!"
                );
                sink.lock().push(secret.as_str().to_owned());
            }
            Ok(AdapterConnectOutput {
                live_ref: Some("probe-live".to_owned()),
                transport: "probe".to_owned(),
                geometry: Some(TargetGeometry {
                    rev: 1,
                    source_px: (640, 480),
                    logical_px: (640, 480),
                    origin_px: (0, 0),
                    crop: None,
                    content_rect: Rect {
                        x: 0,
                        y: 0,
                        width: 640,
                        height: 480,
                    },
                    rotation: 0,
                    dpi: 96.0,
                    display_id: None,
                }),
                supported_caps: vec!["observe".to_owned()],
                usable_caps: vec!["observe".to_owned()],
                blocked_by: BTreeMap::new(),
            })
        })
    }

    fn disconnect(
        &self,
        _target_key: &str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DeviceError>> {
        Box::pin(async { Ok(()) })
    }

    fn observe(
        &self,
        _target_key: &str,
        _options: &ObserveOptions,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
        Box::pin(async {
            Err(DeviceError::AdapterFailure {
                message: "probe observe unused".to_owned(),
            })
        })
    }

    fn execute_steps(
        &self,
        _target_key: &str,
        _geometry: &TargetGeometry,
        _observation_id: u64,
        _frame_transform: Option<&FrameTransform>,
        _write_fence: Option<&WriteFence>,
        _coordinate_mode: CoordinateMode,
        _steps: &[ActionStep],
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, AdapterStepOutcome> {
        Box::pin(async { AdapterStepOutcome::Executed { completed_steps: 0 } })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn credential_ref_ipc_single_use_and_zero_disk_persistence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("deskdive.toml");
    let store = Arc::new(TomlConfigDeviceStore::for_config_path(config_path.clone()));
    let runtime = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(UnifiedDomainArbiter::new()),
        Arc::clone(&store) as Arc<dyn cua_devices::DeviceStore>,
    );
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    runtime.register_adapter(Arc::new(SecretCaptureAdapter {
        received_secrets: Arc::clone(&captured),
    }));

    let endpoint = test_ipc_endpoint(dir.path(), "cred-vault");
    let cancel = CancellationToken::new();
    let server = DeviceIpcServer::new(endpoint.clone(), Arc::clone(&runtime), cancel.clone());
    let server_task = server.spawn().expect("spawn server");

    let client = DeviceIpcClient::new(endpoint);
    let ack = client
        .handshake("wave3a-test", vec!["credentials.transient_ref.v1".to_owned()])
        .await
        .expect("handshake");
    assert!(ack.capabilities.iter().any(|c| c == "probe.secret.v1"));

    let secret_value = "wave3a-super-secret-vnc-pass-98765";
    let issued = client
        .issue_credential_ref(secret_value, Some("vnc_connect".to_owned()), Some(60_000))
        .await
        .expect("issue_credential_ref");
    assert!(issued.credential_ref.starts_with("cred_"));

    // First lifecycle connect consumes the credential_ref once and passes secret in RAM.
    let receipt = client
        .lifecycle(LifecycleRequest {
            target: "vnc:probe-host:5900".to_owned(),
            op: LifecycleOp::Connect,
            owner: "agent-1".to_owned(),
            call_id: "call-1".to_owned(),
            scope: "default".to_owned(),
            address: None,
            ssh_host: None,
            credential_ref: Some(issued.credential_ref.clone()),
            session_id: None,
            wait_ms: Some(5_000),
        })
        .await
        .expect("first connect should succeed");
    assert_eq!(receipt.status, LifecycleStatus::Ready);
    assert_eq!(captured.lock().as_slice(), &[secret_value.to_owned()]);

    // Second consume with the same credential_ref (new call_id) MUST fail.
    let second = client
        .lifecycle(LifecycleRequest {
            target: "vnc:probe-host:5900".to_owned(),
            op: LifecycleOp::Reconnect,
            owner: "agent-1".to_owned(),
            call_id: "call-2".to_owned(),
            scope: "default".to_owned(),
            address: None,
            ssh_host: None,
            credential_ref: Some(issued.credential_ref.clone()),
            session_id: None,
            wait_ms: Some(5_000),
        })
        .await;
    assert!(
        matches!(second, Err(DeviceError::InvalidRequest { .. })),
        "reusing a single-use credential_ref must fail with InvalidRequest, got: {second:?}"
    );

    // Zero disk persistence check: scan every file under tempdir.
    for entry in walk_files(dir.path()) {
        if let Ok(text) = std::fs::read_to_string(&entry) {
            assert!(
                !text.contains(secret_value),
                "secret leaked to disk file {}",
                entry.display()
            );
            assert!(
                !text.contains(&issued.credential_ref),
                "credential_ref leaked to disk file {}",
                entry.display()
            );
        }
    }

    cancel.cancel();
    let _ = server_task.await;
}

fn walk_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return out;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            out.extend(walk_files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Minimal real RFB 3.8 TCP server (None auth, 8x6 solid teal RGBA framebuffer,
/// records incoming PointerEvent messages over TCP).
async fn spawn_loopback_rfb_server() -> (u16, Arc<AtomicUsize>, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind rfb");
    let port = listener.local_addr().unwrap().port();
    let pointer_events = Arc::new(AtomicUsize::new(0));
    let cancel = CancellationToken::new();

    let pe = Arc::clone(&pointer_events);
    let stop = cancel.clone();
    tokio::spawn(async move {
        let accept_res = tokio::select! {
            _ = stop.cancelled() => return,
            res = listener.accept() => res,
        };
        let Ok((mut sock, _)) = accept_res else {
            return;
        };

        // 1. Server protocol version 3.8
        if sock.write_all(b"RFB 003.008\n").await.is_err() {
            return;
        }
        let mut client_ver = [0u8; 12];
        if sock.read_exact(&mut client_ver).await.is_err() {
            return;
        }
        // 2. Security types: [1 = None]
        if sock.write_all(&[1u8, 1u8]).await.is_err() {
            return;
        }
        let mut chosen = [0u8; 1];
        if sock.read_exact(&mut chosen).await.is_err() {
            return;
        }
        // SecurityResult = OK (0)
        if sock.write_all(&0u32.to_be_bytes()).await.is_err() {
            return;
        }
        // 3. ClientInit (1 byte shared flag)
        let mut client_init = [0u8; 1];
        if sock.read_exact(&mut client_init).await.is_err() {
            return;
        }
        // 4. ServerInit: 8x6, 32bpp truecolor RGBA, desktop name "Wave3A-RFB"
        let width: u16 = 8;
        let height: u16 = 6;
        let mut init = Vec::new();
        init.extend_from_slice(&width.to_be_bytes());
        init.extend_from_slice(&height.to_be_bytes());
        // PixelFormat (16 bytes): 32bpp, depth 24, big_endian=0, true_color=1,
        // max=255, r_shift=0, g_shift=8, b_shift=16
        init.extend_from_slice(&[
            32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0,
        ]);
        let name = b"Wave3A-RFB";
        init.extend_from_slice(&(name.len() as u32).to_be_bytes());
        init.extend_from_slice(name);
        if sock.write_all(&init).await.is_err() {
            return;
        }

        // Handle RFB client messages until closed/cancelled.
        let mut msg_type = [0u8; 1];
        loop {
            let read_res = tokio::select! {
                _ = stop.cancelled() => break,
                r = sock.read_exact(&mut msg_type) => r,
            };
            if read_res.is_err() {
                break;
            }
            match msg_type[0] {
                0 => {
                    // SetPixelFormat: 3 pad + 16 pixel format
                    let mut buf = [0u8; 19];
                    if sock.read_exact(&mut buf).await.is_err() {
                        break;
                    }
                }
                2 => {
                    // SetEncodings: 1 pad + u16 count + 4*count
                    let mut hdr = [0u8; 3];
                    if sock.read_exact(&mut hdr).await.is_err() {
                        break;
                    }
                    let count = u16::from_be_bytes([hdr[1], hdr[2]]) as usize;
                    let mut enc = vec![0u8; count * 4];
                    if sock.read_exact(&mut enc).await.is_err() {
                        break;
                    }
                }
                3 => {
                    // FramebufferUpdateRequest: 9 bytes -> reply with Raw 8x6 teal frame
                    let mut req = [0u8; 9];
                    if sock.read_exact(&mut req).await.is_err() {
                        break;
                    }
                    let mut reply = Vec::new();
                    reply.push(0u8); // FramebufferUpdate
                    reply.push(0u8); // padding
                    reply.extend_from_slice(&1u16.to_be_bytes()); // 1 rect
                    reply.extend_from_slice(&0u16.to_be_bytes()); // x
                    reply.extend_from_slice(&0u16.to_be_bytes()); // y
                    reply.extend_from_slice(&width.to_be_bytes());
                    reply.extend_from_slice(&height.to_be_bytes());
                    reply.extend_from_slice(&0i32.to_be_bytes()); // Raw encoding
                    for _ in 0..(usize::from(width) * usize::from(height)) {
                        reply.extend_from_slice(&[0x10, 0x90, 0xC0, 0xFF]);
                    }
                    if sock.write_all(&reply).await.is_err() {
                        break;
                    }
                }
                4 => {
                    // KeyEvent: 7 bytes
                    let mut buf = [0u8; 7];
                    if sock.read_exact(&mut buf).await.is_err() {
                        break;
                    }
                }
                5 => {
                    // PointerEvent: 5 bytes
                    let mut buf = [0u8; 5];
                    if sock.read_exact(&mut buf).await.is_err() {
                        break;
                    }
                    pe.fetch_add(1, Ordering::SeqCst);
                }
                6 => {
                    // ClientCutText: 3 pad + u32 len + text
                    let mut hdr = [0u8; 7];
                    if sock.read_exact(&mut hdr).await.is_err() {
                        break;
                    }
                    let len = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]) as usize;
                    let mut text = vec![0u8; len];
                    if sock.read_exact(&mut text).await.is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
    });

    (port, pointer_events, cancel)
}

#[tokio::test]
async fn rfb_adapter_real_loopback_connect_observe_act_stream_and_takeover() {
    let (port, pointer_events, rfb_cancel) = spawn_loopback_rfb_server().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(TomlConfigDeviceStore::for_config_path(
        dir.path().join("deskdive.toml"),
    ));
    let target_key = format!("vnc:127.0.0.1:{port}");
    store
        .upsert_device(SavedDeviceRecord {
            key: target_key.clone(),
            table_key: None,
            kind: DeviceKind::VncDesktop,
            label: "Loopback VNC".to_owned(),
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
        Arc::clone(&store) as Arc<dyn cua_devices::DeviceStore>,
    );
    runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(
        Arc::clone(&store) as Arc<dyn cua_devices::DeviceStore>,
    )));

    let endpoint = test_ipc_endpoint(dir.path(), "rfb-e2e");
    let cancel = CancellationToken::new();
    let host_token = format!("tok-{}", Uuid::new_v4());
    let server = DeviceIpcServer::new(endpoint.clone(), Arc::clone(&runtime), cancel.clone())
        .with_host_control_token(host_token.clone());
    let server_task = server.spawn().expect("spawn server");

    let untrusted = DeviceIpcClient::new(endpoint.clone());
    let trusted = DeviceIpcClient::new(endpoint).with_host_token(host_token);

    let ack = untrusted
        .handshake("rfb-client", vec!["remote.rfb_pve.v1".to_owned()])
        .await
        .expect("handshake");
    assert!(ack.capabilities.iter().any(|c| c == "remote.rfb_pve.v1"));

    // Connect over real TCP RFB 3.8 handshake.
    let conn = untrusted
        .lifecycle(LifecycleRequest {
            target: target_key.clone(),
            op: LifecycleOp::Connect,
            owner: "agent-rfb".to_owned(),
            call_id: "rfb-connect-1".to_owned(),
            scope: "default".to_owned(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(5_000),
        })
        .await
        .expect("rfb connect");
    assert_eq!(conn.status, LifecycleStatus::Ready);

    // Observe returns real PNG matching 8x6 framebuffer.
    let frame = untrusted
        .observe(
            &target_key,
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
        )
        .await
        .expect("rfb observe");
    assert_eq!(frame.width, 8);
    assert_eq!(frame.height, 6);
    assert!(frame.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    // SubscribeScreen negotiates native RectV1 and delivers a real 32B `KD` v2 frame!
    let (ready, mut rx) = untrusted
        .subscribe_screen(
            frame.frame_ref.binding.clone(),
            ScreenOffer {
                offers: vec![MediaKind::RectV1],
                fps: Some(15),
                max_edge: None,
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .await
        .expect("subscribe_screen RectV1");
    assert_eq!(ready.actual_codec, MediaKind::RectV1);
    let pkt = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match rx.recv().await {
                Some(ScreenEvent::Frame(p)) => break p,
                Some(_) => continue,
                None => panic!("screen stream closed before first RectV1 frame"),
            }
        }
    })
    .await
    .expect("timed out waiting for RectV1 frame");
    let wire_bytes = pkt.to_wire_bytes();
    assert!(wire_bytes.len() > usize::from(DIVE_SCREEN_HEADER_BYTES));
    assert_eq!(&wire_bytes[0..2], &DIVE_SCREEN_MAGIC);
    assert_eq!(wire_bytes[2], DIVE_SCREEN_VERSION);
    let unpacked = unpack_dirty_rect_frame(&pkt.payload).expect("valid dirty-rect payload");
    assert_eq!(unpacked.fb_width, 8);
    assert_eq!(unpacked.fb_height, 6);

    // Claim & Act delivers real RFB PointerEvent over TCP!
    let lease = untrusted
        .claim(vec![target_key.clone()], "agent-rfb", false)
        .await
        .expect("claim");
    let act_receipt = untrusted
        .act(ActionEnvelope {
            binding: frame.frame_ref.binding.clone(),
            lease_epoch: lease.epoch,
            lease_id: Some(lease.lease_id),
            owner_id: "agent-rfb".to_owned(),
            frame_ref: Some(FrameRef {
                binding: frame.frame_ref.binding.clone(),
                observation_id: frame.frame_ref.observation_id,
                source_seq: frame.frame_ref.source_seq,
                captured_at_ms: frame.frame_ref.captured_at_ms,
                passive: false,
                transform: frame.frame_ref.transform.clone(),
            }),
            call_id: "rfb-click-1".to_owned(),
            coordinate_mode: CoordinateMode::TargetPixels,
            steps: vec![ActionStep::Click {
                x: 4.0,
                y: 3.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
            }],
            observe_after: false,
            override_human_takeover: Some(false),
        })
        .await
        .expect("rfb act");
    assert_eq!(act_receipt.completed_steps, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        pointer_events.load(Ordering::SeqCst) >= 1,
        "loopback RFB server must have received real PointerEvent over TCP"
    );

    // Security boundary: untrusted IPC client cannot engage Human takeover; trusted client can.
    let denied = untrusted
        .takeover(
            &target_key,
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-ui",
            Some("spoof".to_owned()),
        )
        .await;
    assert!(
        matches!(denied, Err(DeviceError::NotPermitted { .. })),
        "untrusted client must be rejected on Human takeover: {denied:?}"
    );
    trusted
        .takeover(
            &target_key,
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-ui",
            Some("user clicked lock".to_owned()),
        )
        .await
        .expect("trusted host token takeover must succeed");

    cancel.cancel();
    rfb_cancel.cancel();
    let _ = server_task.await;
}

struct FakeTierSAdbExecutor {
    pair_calls: Arc<Mutex<Vec<(Vec<String>, Option<Vec<u8>>)>>>,
}

impl AdbExecutor for FakeTierSAdbExecutor {
    fn adb_path(&self) -> Option<&std::path::Path> {
        None
    }

    fn run_adb<'a>(
        &'a self,
        args: &'a [String],
        stdin: Option<&'a [u8]>,
        _timeout: Duration,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
        Box::pin(async move {
            if args.first().map(String::as_str) == Some("pair") {
                self.pair_calls
                    .lock()
                    .push((args.to_vec(), stdin.map(|b| b.to_vec())));
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: b"Successfully paired to 192.168.1.9:37123 [guid=adb-test]".to_vec(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
            }
            if args.iter().any(|a| a == "devices") {
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: b"List of devices attached\nTESTSER123\tdevice product:x model:Pixel_9 device:p transport_id:1\n".to_vec(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
            }
            if args.iter().any(|a| a == "ro.serialno") {
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: b"TESTSER123\n".to_vec(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
            }
            if args.iter().any(|a| a == "dumpsys") {
                // Tier-S protected foreground app (WeChat)
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: b"  topResumedActivity=ActivityRecord{abc u0 com.tencent.mm/.ui.LauncherUI t1}\n".to_vec(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
            }
            if args.iter().any(|a| a == "screencap") {
                let mut png = Vec::new();
                let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([0x22, 0x88, 0x44, 0xFF]));
                let encoder = image::codecs::png::PngEncoder::new(&mut png);
                image::ImageEncoder::write_image(
                    encoder,
                    img.as_raw(),
                    4,
                    4,
                    image::ColorType::Rgba8.into(),
                )
                .expect("png");
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: png,
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
            }
            Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: b"Physical size: 1080x2400\n".to_vec(),
                stderr: String::new(),
                stdout_exceeded_limit: false,
            })
        })
    }
}

#[tokio::test]
async fn android_adapter_enforces_tier_s_vision_guard_and_zero_argv_pairing() {
    let pair_calls = Arc::new(Mutex::new(Vec::new()));
    let adb = AndroidAdbClient::with_executor(Arc::new(FakeTierSAdbExecutor {
        pair_calls: Arc::clone(&pair_calls),
    }));
    let adapter = Arc::new(AndroidDeviceAdapter::with_adb_client(adb));
    let runtime = DeviceRuntime::new_in_memory();
    runtime.register_android_adapter(Arc::clone(&adapter));
    let _ = runtime.refresh_all(CancellationToken::new()).await;

    // 1. Default config allows a11y on WeChat; explicit StrictVisionOnly skips accessibility tree
    //    while still returning the real pure-vision screenshot (`tree_skipped`, 禁树不禁图).
    adapter.update_config(cua_devices::AndroidAdapterConfig {
        vision_policy: cua_devices_android::vision_guard::VisionPolicy::strict_vision_only(),
        ..cua_devices::AndroidAdapterConfig::default()
    });
    let a11y_obs = runtime
        .observe(
            "phone:TESTSER123",
            ObserveOptions {
                passive: true,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: true,
            },
            CancellationToken::new(),
        )
        .await
        .expect("Tier-S foreground app must skip accessibility tree without rejecting screenshot");
    assert_eq!(a11y_obs.width, 4);
    assert_eq!(a11y_obs.height, 4);
    assert!(a11y_obs.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(
        a11y_obs
            .active_window_title
            .as_deref()
            .is_some_and(|t| t.starts_with("tree_skipped:")),
        "Tier-S foreground app with include_accessibility=true must report tree_skipped, got: {:?}",
        a11y_obs.active_window_title
    );
    assert!(adapter.vision_guard().a11y_blocked_count() >= 1);

    let pure_vision = runtime
        .observe(
            "phone:TESTSER123",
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
        .expect("pure-vision screenshot must succeed");
    assert_eq!(pure_vision.width, 4);
    assert_eq!(pure_vision.height, 4);
    assert!(pure_vision.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    // 2. Wireless ADB Pair via CredentialVault passes pairing code on stdin, NEVER argv, and consumes once.
    let issued = runtime
        .issue_credential_ref("482916".to_owned(), Some("adb_pair".to_owned()), Some(60_000))
        .expect("issue pairing ref");
    let pair_receipt = runtime
        .lifecycle(
            LifecycleRequest {
                target: "phone:TESTSER123".to_owned(),
                op: LifecycleOp::Pair,
                owner: "user-ui".to_owned(),
                call_id: "pair-1".to_owned(),
                scope: "default".to_owned(),
                address: Some("192.168.1.9:37123".to_owned()),
                ssh_host: None,
                credential_ref: Some(issued.credential_ref.clone()),
                session_id: None,
                wait_ms: Some(5_000),
            },
            CancellationToken::new(),
        )
        .await
        .expect("pair must succeed");
    assert_eq!(pair_receipt.status, LifecycleStatus::Ready);

    let recorded = pair_calls.lock();
    assert_eq!(recorded.len(), 1);
    let (argv, stdin_bytes) = &recorded[0];
    assert!(
        !argv.iter().any(|a| a.contains("482916")),
        "pairing code must NEVER appear in adb argv: {argv:?}"
    );
    assert_eq!(
        stdin_bytes.as_deref(),
        Some(b"482916\n".as_slice()),
        "pairing code must be fed via stdin"
    );
    drop(recorded);

    // Second use of same credential_ref must fail.
    let replay = runtime
        .lifecycle(
            LifecycleRequest {
                target: "phone:TESTSER123".to_owned(),
                op: LifecycleOp::Pair,
                owner: "user-ui".to_owned(),
                call_id: "pair-2".to_owned(),
                scope: "default".to_owned(),
                address: Some("192.168.1.9:37123".to_owned()),
                ssh_host: None,
                credential_ref: Some(issued.credential_ref),
                session_id: None,
                wait_ms: Some(5_000),
            },
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(replay, Err(DeviceError::InvalidRequest { .. })));
    let _ = now_unix_ms();
}

// ---------------------------------------------------------------------------
// Wave 3A R1 falsifiable regression tests (S01-S06, F01-F08, F10 IPC)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct RecordedRfbPointer {
    mask: u8,
    x: u16,
    y: u16,
    at: std::time::Instant,
}

#[derive(Clone, Debug)]
struct RecordedRfbKey {
    down: bool,
    keysym: u32,
}

#[derive(Clone)]
struct ProgrammableRfbState {
    pointer_events: Arc<Mutex<Vec<RecordedRfbPointer>>>,
    key_events: Arc<Mutex<Vec<RecordedRfbKey>>>,
    accepted_conns: Arc<AtomicUsize>,
    closed_conns: Arc<AtomicUsize>,
    fbur_count: Arc<AtomicUsize>,
    first_pointer_down_notify: Arc<tokio::sync::Notify>,
    fbur_received_notify: Arc<tokio::sync::Notify>,
    hold_fbur_index: Arc<AtomicUsize>,
    release_held_fbur: Arc<tokio::sync::Notify>,
    frame_rgba: Arc<Mutex<[u8; 4]>>,
    partial_only: Arc<std::sync::atomic::AtomicBool>,
}

impl ProgrammableRfbState {
    fn new(rgba: [u8; 4]) -> Self {
        Self {
            pointer_events: Arc::new(Mutex::new(Vec::new())),
            key_events: Arc::new(Mutex::new(Vec::new())),
            accepted_conns: Arc::new(AtomicUsize::new(0)),
            closed_conns: Arc::new(AtomicUsize::new(0)),
            fbur_count: Arc::new(AtomicUsize::new(0)),
            first_pointer_down_notify: Arc::new(tokio::sync::Notify::new()),
            fbur_received_notify: Arc::new(tokio::sync::Notify::new()),
            hold_fbur_index: Arc::new(AtomicUsize::new(0)),
            release_held_fbur: Arc::new(tokio::sync::Notify::new()),
            frame_rgba: Arc::new(Mutex::new(rgba)),
            partial_only: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

async fn spawn_programmable_rfb_server(
    state: ProgrammableRfbState,
) -> (u16, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind prog rfb");
    let port = listener.local_addr().unwrap().port();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();

    tokio::spawn(async move {
        loop {
            let accept_res = tokio::select! {
                _ = stop.cancelled() => break,
                r = listener.accept() => r,
            };
            let Ok((mut sock, _)) = accept_res else {
                break;
            };
            let st = state.clone();
            let conn_stop = stop.clone();
            st.accepted_conns.fetch_add(1, Ordering::SeqCst);

            tokio::spawn(async move {
                struct CloseGuard(Arc<AtomicUsize>);
                impl Drop for CloseGuard {
                    fn drop(&mut self) {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
                let _close_guard = CloseGuard(Arc::clone(&st.closed_conns));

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
                let width: u16 = 8;
                let height: u16 = 6;
                let mut init = Vec::new();
                init.extend_from_slice(&width.to_be_bytes());
                init.extend_from_slice(&height.to_be_bytes());
                init.extend_from_slice(&[
                    32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0,
                ]);
                let name = b"Prog-RFB";
                init.extend_from_slice(&(name.len() as u32).to_be_bytes());
                init.extend_from_slice(name);
                if sock.write_all(&init).await.is_err() {
                    return;
                }

                let mut msg_type = [0u8; 1];
                loop {
                    let read_res = tokio::select! {
                        _ = conn_stop.cancelled() => break,
                        r = sock.read_exact(&mut msg_type) => r,
                    };
                    if read_res.is_err() {
                        break;
                    }
                    match msg_type[0] {
                        0 => {
                            let mut buf = [0u8; 19];
                            if sock.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                        }
                        2 => {
                            let mut hdr = [0u8; 3];
                            if sock.read_exact(&mut hdr).await.is_err() {
                                break;
                            }
                            let count = u16::from_be_bytes([hdr[1], hdr[2]]) as usize;
                            let mut enc = vec![0u8; count * 4];
                            if sock.read_exact(&mut enc).await.is_err() {
                                break;
                            }
                        }
                        3 => {
                            let mut req = [0u8; 9];
                            if sock.read_exact(&mut req).await.is_err() {
                                break;
                            }
                            let req_idx = st.fbur_count.fetch_add(1, Ordering::SeqCst) + 1;
                            st.fbur_received_notify.notify_waiters();
                            let hold_target = st.hold_fbur_index.load(Ordering::SeqCst);
                            if hold_target > 0 && req_idx == hold_target {
                                // Snapshot color at capture-request time so late release carries the OLD frame!
                                let held_rgba = *st.frame_rgba.lock();
                                tokio::select! {
                                    _ = conn_stop.cancelled() => break,
                                    _ = st.release_held_fbur.notified() => {}
                                }
                                let rw = if st.partial_only.load(Ordering::SeqCst) { 2 } else { width };
                                let mut reply = Vec::new();
                                reply.push(0u8);
                                reply.push(0u8);
                                reply.extend_from_slice(&1u16.to_be_bytes());
                                reply.extend_from_slice(&0u16.to_be_bytes());
                                reply.extend_from_slice(&0u16.to_be_bytes());
                                reply.extend_from_slice(&rw.to_be_bytes());
                                reply.extend_from_slice(&height.to_be_bytes());
                                reply.extend_from_slice(&0i32.to_be_bytes());
                                for _ in 0..(usize::from(rw) * usize::from(height)) {
                                    reply.extend_from_slice(&held_rgba);
                                }
                                if sock.write_all(&reply).await.is_err() {
                                    break;
                                }
                            } else {
                                let cur_rgba = *st.frame_rgba.lock();
                                let rw = if st.partial_only.load(Ordering::SeqCst) { 2 } else { width };
                                let mut reply = Vec::new();
                                reply.push(0u8);
                                reply.push(0u8);
                                reply.extend_from_slice(&1u16.to_be_bytes());
                                reply.extend_from_slice(&0u16.to_be_bytes());
                                reply.extend_from_slice(&0u16.to_be_bytes());
                                reply.extend_from_slice(&rw.to_be_bytes());
                                reply.extend_from_slice(&height.to_be_bytes());
                                reply.extend_from_slice(&0i32.to_be_bytes());
                                for _ in 0..(usize::from(rw) * usize::from(height)) {
                                    reply.extend_from_slice(&cur_rgba);
                                }
                                if sock.write_all(&reply).await.is_err() {
                                    break;
                                }
                            }
                        }
                        4 => {
                            let mut buf = [0u8; 7];
                            if sock.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                            let down = buf[0] != 0;
                            let keysym = u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]);
                            st.key_events.lock().push(RecordedRfbKey { down, keysym });
                        }
                        5 => {
                            let mut buf = [0u8; 5];
                            if sock.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                            let mask = buf[0];
                            let x = u16::from_be_bytes([buf[1], buf[2]]);
                            let y = u16::from_be_bytes([buf[3], buf[4]]);
                            st.pointer_events.lock().push(RecordedRfbPointer {
                                mask,
                                x,
                                y,
                                at: std::time::Instant::now(),
                            });
                            if mask != 0 {
                                st.first_pointer_down_notify.notify_waiters();
                            }
                        }
                        6 => {
                            let mut hdr = [0u8; 7];
                            if sock.read_exact(&mut hdr).await.is_err() {
                                break;
                            }
                            let len = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]) as usize;
                            let mut text = vec![0u8; len];
                            if sock.read_exact(&mut text).await.is_err() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
            });
        }
    });

    (port, cancel)
}

#[tokio::test]
async fn r1_f01_cross_target_release_isolation_and_inflight_drag_takeover_abort() {
    let st_a = ProgrammableRfbState::new([0x10, 0x20, 0x30, 0xFF]);
    let st_b = ProgrammableRfbState::new([0x40, 0x50, 0x60, 0xFF]);
    let (port_a, stop_a) = spawn_programmable_rfb_server(st_a.clone()).await;
    let (port_b, stop_b) = spawn_programmable_rfb_server(st_b.clone()).await;

    let key_a = format!("vnc:127.0.0.1:{port_a}");
    let key_b = format!("vnc:127.0.0.1:{port_b}");

    let runtime = DeviceRuntime::new_in_memory();
    runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(runtime.store())));

    for (idx, k) in [&key_a, &key_b].iter().enumerate() {
        let r = runtime
            .lifecycle(
                LifecycleRequest {
                    target: (*k).clone(),
                    op: LifecycleOp::Connect,
                    owner: "agent-f01".to_owned(),
                    call_id: format!("conn-{idx}"),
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
            .expect("connect rfb");
        assert_eq!(r.status, LifecycleStatus::Ready);
    }

    let obs_b = runtime
        .observe(
            &key_b,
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
        .expect("observe b");

    let lease_a = runtime
        .claim(&[key_a.clone()], "owner-a", false)
        .expect("claim a");
    let lease_b = runtime
        .claim(&[key_b.clone()], "owner-b", false)
        .expect("claim b");

    // Hold left button down on B at (3, 2).
    let down_b = runtime
        .act(
            ActionEnvelope {
                binding: obs_b.frame_ref.binding.clone(),
                lease_epoch: lease_b.epoch,
                lease_id: Some(lease_b.lease_id),
                owner_id: "owner-b".to_owned(),
                frame_ref: Some(obs_b.frame_ref.clone()),
                call_id: "b-mousedown".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::MouseDown {
                    x: Some(3.0),
                    y: Some(2.0),
                    button: MouseButton::Left,
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("mouse down on b");
    assert_eq!(down_b.completed_steps, 1);
    tokio::time::sleep(Duration::from_millis(60)).await;
    {
        let evs = st_b.pointer_events.lock();
        assert!(
            evs.iter().any(|e| e.mask == 1 && e.x == 3 && e.y == 2),
            "B must have received MouseDown(3,2,mask=1): {evs:?}"
        );
    }
    let before_release_a_len = st_b.pointer_events.lock().len();

    // Part 1 (F01 cross-target isolation): Releasing A's lease MUST NOT release B's held button!
    runtime
        .release_lease(lease_a.lease_id)
        .await
        .expect("release lease A");
    tokio::time::sleep(Duration::from_millis(100)).await;
    {
        let evs = st_b.pointer_events.lock();
        let after_slice = &evs[before_release_a_len..];
        assert!(
            !after_slice.iter().any(|e| e.mask == 0),
            "releasing A must NEVER send mask=0 release to unrelated target B: {after_slice:?}"
        );
    }

    // Clear B's recorded pointer events and launch a long 1500ms Drag on B.
    st_b.pointer_events.lock().clear();
    let rt_drag = Arc::clone(&runtime);
    let drag_binding = obs_b.frame_ref.binding.clone();
    let drag_frame_ref = obs_b.frame_ref.clone();
    let drag_task = tokio::spawn(async move {
        rt_drag
            .act(
                ActionEnvelope {
                    binding: drag_binding,
                    lease_epoch: lease_b.epoch,
                    lease_id: Some(lease_b.lease_id),
                    owner_id: "owner-b".to_owned(),
                    frame_ref: Some(drag_frame_ref),
                    call_id: "b-long-drag".to_owned(),
                    coordinate_mode: CoordinateMode::TargetPixels,
                    steps: vec![ActionStep::Drag {
                        start_x: 1.0,
                        start_y: 1.0,
                        end_x: 7.0,
                        end_y: 5.0,
                        button: MouseButton::Left,
                        duration_ms: Some(1_500),
                    }],
                    observe_after: false,
                    override_human_takeover: Some(false),
                },
                CancellationToken::new(),
            )
            .await
    });

    // Wait for B's server to observe the first held Drag pointer event, then immediately trigger Human ManualLock!
    tokio::time::timeout(
        Duration::from_secs(2),
        st_b.first_pointer_down_notify.notified(),
    )
    .await
    .expect("drag must send initial mouse down");
    let takeover_at = std::time::Instant::now();
    runtime
        .takeover(
            &key_b,
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-ui",
            Some("urgent abort".to_owned()),
        )
        .await
        .expect("human manual lock");

    let drag_res = tokio::time::timeout(Duration::from_millis(700), drag_task)
        .await
        .expect("F01: in-flight 1500ms drag MUST abort promptly on Human takeover (not wait 1500ms!)")
        .expect("drag task join");
    let abort_elapsed = takeover_at.elapsed();
    assert!(
        abort_elapsed < Duration::from_millis(600),
        "drag abort took too long: {abort_elapsed:?}"
    );
    match drag_res {
        Ok(receipt) => {
            assert_ne!(
                receipt.outcome,
                "executed",
                "aborted drag MUST NOT report executed: {receipt:?}"
            );
        }
        Err(_) => {}
    }

    tokio::time::sleep(Duration::from_millis(80)).await;
    let evs = st_b.pointer_events.lock().clone();
    assert!(
        evs.last().is_some_and(|e| e.mask == 0),
        "B must release held button in-place (final mask=0): {evs:?}"
    );
    let late_held_moves: Vec<&RecordedRfbPointer> = evs
        .iter()
        .filter(|e| e.mask != 0 && e.at > takeover_at + Duration::from_millis(80))
        .collect();
    assert!(
        late_held_moves.is_empty(),
        "must NOT continue sending held drag moves >80ms after takeover: {late_held_moves:?}"
    );
    assert!(
        !evs.iter().any(|e| e.mask != 0 && e.x == 7 && e.y == 5),
        "aborted drag must NOT reach final drag destination (7,5) while held: {evs:?}"
    );

    stop_a.cancel();
    stop_b.cancel();
}

#[tokio::test]
async fn r1_f02_cancel_during_connect_cleans_up_session_and_distinct_params_do_not_coalesce() {
    let st = ProgrammableRfbState::new([0x22, 0x33, 0x44, 0xFF]);
    // Hold the 1st FramebufferUpdate so Connect pauses inside initial-frame wait.
    st.hold_fbur_index.store(1, Ordering::SeqCst);
    let (port, stop) = spawn_programmable_rfb_server(st.clone()).await;

    let key = format!("vnc:127.0.0.1:{port}");
    let runtime = DeviceRuntime::new_in_memory();
    runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(runtime.store())));

    let issued = runtime
        .issue_credential_ref("ephemeral-cancel-pass".to_owned(), Some("vnc".to_owned()), Some(60_000))
        .expect("issue cred");
    let cancel_conn = CancellationToken::new();
    let rt_c = Arc::clone(&runtime);
    let key_c = key.clone();
    let cred_c = issued.credential_ref.clone();
    let cancel_c = cancel_conn.clone();
    let conn_task = tokio::spawn(async move {
        rt_c.lifecycle(
            LifecycleRequest {
                target: key_c,
                op: LifecycleOp::Connect,
                owner: "agent-f02".to_owned(),
                call_id: "cancel-connect-1".to_owned(),
                scope: "default".to_owned(),
                address: None,
                ssh_host: None,
                credential_ref: Some(cred_c),
                session_id: None,
                wait_ms: Some(5_000),
            },
            cancel_c,
        )
        .await
    });

    // Wait until TCP handshake completed and FB update request #1 arrived at the server.
    tokio::time::timeout(Duration::from_secs(2), st.fbur_received_notify.notified())
        .await
        .expect("server must receive initial FB update request");
    assert_eq!(st.accepted_conns.load(Ordering::SeqCst), 1);

    // Cancel BEFORE releasing the initial frame.
    cancel_conn.cancel();
    let conn_res = tokio::time::timeout(Duration::from_secs(2), conn_task)
        .await
        .expect("cancelled connect must return promptly")
        .expect("join");
    assert!(
        matches!(
            conn_res,
            Err(DeviceError::Cancelled { .. })
                | Ok(cua_devices::LifecycleReceipt {
                    status: LifecycleStatus::Cancelled,
                    ..
                })
        ),
        "cancelled connect must return Cancelled, got: {conn_res:?}"
    );

    // Release the held frame now — must NOT resurrect the cancelled session.
    st.release_held_fbur.notify_waiters();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        st.closed_conns.load(Ordering::SeqCst),
        1,
        "F02: TCP connection from cancelled Connect MUST be closed"
    );

    // Refresh must NOT surface the cancelled target as Ready.
    let _ = runtime.refresh_all(CancellationToken::new()).await;
    let snap = runtime.snapshot(&cua_devices::CatalogScope::default());
    if let Some(rec) = snap.records.iter().find(|r| r.key == key) {
        assert_ne!(
            rec.connection.phase,
            cua_devices::ConnectionPhase::Ready,
            "cancelled connect must never resurrect as Ready after refresh: {rec:?}"
        );
    }

    // Part B (F02 distinct-params concurrency): concurrent Connect to SAME target key with
    // DIFFERENT address/credential MUST reject without consuming the 2nd credential_ref!
    let st2 = ProgrammableRfbState::new([0x77, 0x88, 0x99, 0xFF]);
    st2.hold_fbur_index.store(1, Ordering::SeqCst);
    let (port2, stop2) = spawn_programmable_rfb_server(st2.clone()).await;

    let alias_key = "vnc:shared-alias".to_owned();
    let cred_other = runtime
        .issue_credential_ref("second-secret-unconsumed".to_owned(), Some("vnc".to_owned()), Some(60_000))
        .expect("issue second cred");

    let rt_1 = Arc::clone(&runtime);
    let ak_1 = alias_key.clone();
    let first_task = tokio::spawn(async move {
        rt_1.lifecycle(
            LifecycleRequest {
                target: ak_1,
                op: LifecycleOp::Connect,
                owner: "agent-1".to_owned(),
                call_id: "distinct-1".to_owned(),
                scope: "default".to_owned(),
                address: Some(format!("127.0.0.1:{port2}")),
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(5_000),
            },
            CancellationToken::new(),
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), st2.fbur_received_notify.notified())
        .await
        .expect("first connect reached server");

    // Concurrent second Connect on SAME target key with DIFFERENT address + cred_other:
    let second_res = runtime
        .lifecycle(
            LifecycleRequest {
                target: alias_key.clone(),
                op: LifecycleOp::Connect,
                owner: "agent-2".to_owned(),
                call_id: "distinct-2".to_owned(),
                scope: "default".to_owned(),
                address: Some(format!("127.0.0.1:{port}")),
                ssh_host: None,
                credential_ref: Some(cred_other.credential_ref.clone()),
                session_id: None,
                wait_ms: Some(5_000),
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        second_res.is_err(),
        "F02: concurrent Connect with distinct address/credential MUST NOT coalesce with first: {second_res:?}"
    );
    // Verify `cred_other` was NOT wasted by the rejected distinct-params call!
    let still_valid = runtime.consume_credential_ref(&cred_other.credential_ref);
    assert!(
        still_valid.is_ok(),
        "rejected distinct-params Connect must NOT have consumed the 2nd credential_ref: {still_valid:?}"
    );

    st2.release_held_fbur.notify_waiters();
    let _ = first_task.await;
    stop.cancel();
    stop2.cancel();
}

#[tokio::test]
async fn r1_f03_f04_stream_capture_watermark_max_edge_monotonic_gen_and_reopen() {
    let st = ProgrammableRfbState::new([10, 20, 30, 255]);
    let (port, stop) = spawn_programmable_rfb_server(st.clone()).await;
    let key = format!("vnc:127.0.0.1:{port}");

    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(TomlConfigDeviceStore::for_config_path(
        dir.path().join("deskdive.toml"),
    ));
    store
        .upsert_device(SavedDeviceRecord {
            key: key.clone(),
            table_key: None,
            kind: DeviceKind::VncDesktop,
            label: "F03-F04 VNC".to_owned(),
            serial: None,
            provider: Some("vnc".to_owned()),
            resource_id: Some(key.clone()),
            endpoints: vec![TargetEndpoint {
                kind: "vnc".to_owned(),
                address: format!("127.0.0.1:{port}"),
                ssh_host: None,
                route_id: Some(key.clone()),
            }],
            metadata: BTreeMap::new(),
        })
        .expect("save");

    let runtime = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(UnifiedDomainArbiter::new()),
        Arc::clone(&store) as Arc<dyn DeviceStore>,
    );
    runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(
        Arc::clone(&store) as Arc<dyn DeviceStore>,
    )));

    let conn1 = runtime
        .lifecycle(
            LifecycleRequest {
                target: key.clone(),
                op: LifecycleOp::Connect,
                owner: "agent-stream".to_owned(),
                call_id: "f03-conn-1".to_owned(),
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
        .expect("connect 1");
    assert_eq!(conn1.status, LifecycleStatus::Ready);
    let rec1 = conn1.record.expect("record1");
    let binding1 = cua_devices::Binding {
        runtime_instance: runtime.runtime_instance(),
        key: rec1.key.clone(),
        connection_generation: rec1.connection.generation,
        geometry_rev: rec1.geometry.as_ref().map_or(1, |g| g.rev),
    };
    assert_eq!(binding1.connection_generation, 1);

    // F03 Part 1: Hold FB request #3 with distinctive old color [2, 120, 66, 255] while A1 is subscribed,
    // drop A1, open A2 with max_edge=4, then release held frame #3 and confirm A2 rejects stale old frame
    // and receives fresh downscaled 4x3 frame!
    let rx_a1 = runtime
        .subscribe(
            binding1.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::RectV1],
                fps: Some(20),
                max_edge: None,
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("sub A1");
    // Receive first frame on A1 so native stream loop is running.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ScreenEvent::Frame(p)) = rx_a1.recv().await {
                break p;
            }
        }
    })
    .await
    .expect("A1 first frame");

    // Set next FB request to hold with stale color [2, 120, 66, 255].
    let next_idx = st.fbur_count.load(Ordering::SeqCst) + 1;
    *st.frame_rgba.lock() = [2, 120, 66, 255];
    st.hold_fbur_index.store(next_idx, Ordering::SeqCst);
    // Wait until server actually receives that FB request (started before A2 exists).
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while st.fbur_count.load(Ordering::SeqCst) < next_idx {
        assert!(std::time::Instant::now() < wait_deadline, "timed out awaiting held FB req");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Close A1 and open A2 with max_edge = Some(4).
    drop(rx_a1);
    tokio::time::sleep(Duration::from_millis(30)).await;
    // Update server color for frames captured AFTER A2 opens.
    *st.frame_rgba.lock() = [99, 200, 33, 255];
    let rx_a2 = runtime
        .subscribe(
            binding1.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::RectV1],
                fps: Some(20),
                max_edge: Some(4),
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("sub A2");

    // Now release the old held frame from A1's era.
    st.hold_fbur_index.store(0, Ordering::SeqCst);
    st.release_held_fbur.notify_waiters();

    // F03 (R2 falsifiable): Drain packets on A2 until the NEW post-sub color [99, 200, 33, 255]
    // arrives, asserting that NOT A SINGLE packet (1st, 2nd, 3rd...) ever carries the old cached
    // color [10, 20, 30, 255] or the pre-sub held color [2, 120, 66, 255] and EVERY packet honors
    // max_edge=4!
    let mut saw_fresh_color = false;
    let mut frames_checked = 0usize;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while frames_checked < 3 && std::time::Instant::now() < deadline {
        let pkt_a2 = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match rx_a2.recv().await {
                    Some(ScreenEvent::Frame(p)) => break p,
                    Some(_) => continue,
                    None => panic!("A2 closed before fresh frame"),
                }
            }
        })
        .await
        .expect("A2 fresh frame");
        let unpacked_a2 = unpack_dirty_rect_frame(&pkt_a2.payload).expect("unpack A2");
        assert!(
            unpacked_a2.fb_width <= 4 && unpacked_a2.fb_height <= 4,
            "F03: max_edge=4 must downscale 8x6 to <=4x4 on every frame, got {}x{}",
            unpacked_a2.fb_width,
            unpacked_a2.fb_height
        );
        assert!(!unpacked_a2.rects.is_empty());
        let px = &unpacked_a2.rects[0].rgba[..4];
        assert_ne!(
            px,
            &[10, 20, 30, 255],
            "F03: A2 MUST NEVER receive initial cached connect frame [10,20,30,255]"
        );
        assert_ne!(
            px,
            &[2, 120, 66, 255],
            "F03: A2 MUST NEVER receive in-flight pre-subscribe frame [2,120,66,255] (frame #{frames_checked})"
        );
        if px == &[99, 200, 33, 255] {
            saw_fresh_color = true;
        }
        frames_checked += 1;
    }
    assert!(
        saw_fresh_color,
        "F03: A2 must receive real post-subscribe color [99,200,33,255]"
    );

    // F04 Part 1: Two concurrent RectV1 subscribers -> close one, other continues -> close both,
    // wait, reopen SAME binding -> immediately receives frames!
    let rx_s2 = runtime
        .subscribe(
            binding1.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::RectV1],
                fps: Some(20),
                max_edge: None,
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("sub 2");
    drop(rx_a2);
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ScreenEvent::Frame(_)) = rx_s2.recv().await {
                break;
            }
        }
    })
    .await
    .expect("F04: surviving subscriber must continue receiving frames");

    drop(rx_s2);
    tokio::time::sleep(Duration::from_millis(120)).await;

    let rx_reopen = runtime
        .subscribe(
            binding1.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::RectV1],
                fps: Some(20),
                max_edge: None,
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("F04 reopen same binding");
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ScreenEvent::Frame(_)) = rx_reopen.recv().await {
                break;
            }
        }
    })
    .await
    .expect("F04: reopened RectV1 stream on same binding MUST receive frames immediately");

    // F04 Part 2: Mixed RectV1 + JPEG -> drop JPEG while RectV1 stays open -> reopen JPEG -> works!
    let rx_jpg1 = runtime
        .subscribe(
            binding1.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::Jpeg],
                fps: Some(15),
                max_edge: None,
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("sub jpeg 1");
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ScreenEvent::Frame(_)) = rx_jpg1.recv().await {
                break;
            }
        }
    })
    .await
    .expect("jpeg 1 frame");
    drop(rx_jpg1);
    tokio::time::sleep(Duration::from_millis(120)).await;
    let rx_jpg2 = runtime
        .subscribe(
            binding1.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::Jpeg],
                fps: Some(15),
                max_edge: None,
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("F04 reopen jpeg while RectV1 active");
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ScreenEvent::Frame(p)) = rx_jpg2.recv().await {
                assert_eq!(p.header.kind, MediaKind::Jpeg);
                break;
            }
        }
    })
    .await
    .expect("F04: reopened JPEG stream while RectV1 active MUST receive JPEG frames");
    drop(rx_jpg2);
    drop(rx_reopen);

    // F03 Part 2: Disconnect -> Refresh -> Connect MUST strictly increase generation (never reset to 1!),
    // and old binding1 MUST be rejected with StaleObservation!
    let disc = runtime
        .lifecycle(
            LifecycleRequest {
                target: key.clone(),
                op: LifecycleOp::Disconnect,
                owner: "agent-stream".to_owned(),
                call_id: "f03-disc".to_owned(),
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
        .expect("disconnect");
    assert_eq!(disc.status, LifecycleStatus::Ready);

    let _ = runtime.refresh_all(CancellationToken::new()).await;

    let conn2 = runtime
        .lifecycle(
            LifecycleRequest {
                target: key.clone(),
                op: LifecycleOp::Connect,
                owner: "agent-stream".to_owned(),
                call_id: "f03-conn-2".to_owned(),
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
        .expect("connect 2");
    let rec2 = conn2.record.expect("record2");
    let binding2 = cua_devices::Binding {
        runtime_instance: runtime.runtime_instance(),
        key: rec2.key.clone(),
        connection_generation: rec2.connection.generation,
        geometry_rev: rec2.geometry.as_ref().map_or(1, |g| g.rev),
    };
    assert!(
        binding2.connection_generation > binding1.connection_generation,
        "F03: generation after Disconnect->Refresh->Connect MUST strictly increase ({} -> {})",
        binding1.connection_generation,
        binding2.connection_generation
    );

    let stale_sub = runtime.subscribe(
        binding1.clone(),
        &ScreenOffer {
            offers: vec![MediaKind::RectV1],
            ..ScreenOffer::default()
        },
    );
    assert!(
        matches!(stale_sub, Err(DeviceError::StaleObservation { .. })),
        "F03: old binding1 MUST be rejected with StaleObservation after reconnect, got: {:?}",
        stale_sub.err()
    );

    stop.cancel();
}

#[tokio::test]
async fn r1_s01_s04_f06_partial_frame_unsaved_refresh_route_identity_and_pair_detached() {
    // F06 Part 1: Server only sends a 2x6 partial rect for an 8x6 framebuffer -> Connect MUST NOT return Ready!
    let st_partial = ProgrammableRfbState::new([1, 2, 3, 255]);
    st_partial
        .partial_only
        .store(true, Ordering::SeqCst);
    let (port_partial, stop_partial) = spawn_programmable_rfb_server(st_partial).await;

    let rt_partial = DeviceRuntime::new_in_memory();
    let mgr_fast = cua_devices_remote::rfb::RfbSessionManager::with_config(
        cua_devices_remote::rfb::RfbSessionConfig {
            initial_frame_timeout: Duration::from_millis(250),
            ..Default::default()
        },
    );
    rt_partial.register_adapter(Arc::new(RfbPveDeviceAdapter::with_manager(
        rt_partial.store(),
        mgr_fast,
    )));
    let partial_res = rt_partial
        .lifecycle(
            LifecycleRequest {
                target: format!("vnc:127.0.0.1:{port_partial}"),
                op: LifecycleOp::Connect,
                owner: "agent-f06".to_owned(),
                call_id: "partial-1".to_owned(),
                scope: "default".to_owned(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(3_000),
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            partial_res,
            Err(_)
                | Ok(cua_devices::LifecycleReceipt {
                    status: LifecycleStatus::Failed,
                    ..
                })
        ),
        "F06: partial 2x6 initial frame MUST NOT report Ready: {partial_res:?}"
    );
    stop_partial.cancel();

    // F06 Part 2 + S01: Unsaved ad-hoc alias key with explicit `address` override:
    // Connect -> Observe -> Refresh (stays visible!) -> Disconnect (closes exact TCP connection!).
    let st_live = ProgrammableRfbState::new([11, 22, 33, 255]);
    let (port_live, stop_live) = spawn_programmable_rfb_server(st_live.clone()).await;
    let runtime = DeviceRuntime::new_in_memory();
    let rfb_adapter = Arc::new(RfbPveDeviceAdapter::new(runtime.store()));
    assert!(
        rfb_adapter.owns_target("vnc:localhost:5901@ssh:lab"),
        "S01: migrated @ssh key must be owned by RfbPveDeviceAdapter"
    );
    runtime.register_adapter(rfb_adapter);

    let alias_key = "vnc:temp-alias-b".to_owned();
    let c = runtime
        .lifecycle(
            LifecycleRequest {
                target: alias_key.clone(),
                op: LifecycleOp::Connect,
                owner: "agent-s01".to_owned(),
                call_id: "s01-conn".to_owned(),
                scope: "default".to_owned(),
                address: Some(format!("127.0.0.1:{port_live}")),
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(5_000),
            },
            CancellationToken::new(),
        )
        .await
        .expect("S01 connect alias");
    assert_eq!(c.status, LifecycleStatus::Ready);
    assert_eq!(st_live.accepted_conns.load(Ordering::SeqCst), 1);

    let obs = runtime
        .observe(
            &alias_key,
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
        .expect("S01 observe alias must use bound route");
    assert_eq!(obs.width, 8);
    assert_eq!(obs.height, 6);

    // Refresh must NOT delete active unsaved direct session!
    let _ = runtime.refresh_all(CancellationToken::new()).await;
    let snap = runtime.snapshot(&cua_devices::CatalogScope::default());
    let rec = snap
        .records
        .iter()
        .find(|r| r.key == alias_key)
        .expect("F06: active unsaved session must survive refresh_all");
    assert_eq!(rec.connection.phase, cua_devices::ConnectionPhase::Ready);

    // Disconnect alias MUST close the real TCP connection on port_live!
    runtime
        .lifecycle(
            LifecycleRequest {
                target: alias_key.clone(),
                op: LifecycleOp::Disconnect,
                owner: "agent-s01".to_owned(),
                call_id: "s01-disc".to_owned(),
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
        .expect("S01 disconnect alias");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        st_live.closed_conns.load(Ordering::SeqCst),
        1,
        "S01: Disconnect(alias) MUST close the bound TCP connection"
    );
    stop_live.cancel();

    // S04: LifecycleOp::Pair on an unconnected phone MUST stay Detached (NOT Online/Ready)!
    let pair_calls = Arc::new(Mutex::new(Vec::new()));
    let adb = AndroidAdbClient::with_executor(Arc::new(FakeTierSAdbExecutor { pair_calls }));
    let rt_pair = DeviceRuntime::new_in_memory();
    rt_pair.register_adapter(Arc::new(AndroidDeviceAdapter::with_adb_client(adb)));
    let issued = rt_pair
        .issue_credential_ref("123456".to_owned(), Some("adb_pair".to_owned()), Some(60_000))
        .expect("issue");
    let pair_receipt = rt_pair
        .lifecycle(
            LifecycleRequest {
                target: "phone:UNCONNECTED99".to_owned(),
                op: LifecycleOp::Pair,
                owner: "user-ui".to_owned(),
                call_id: "s04-pair".to_owned(),
                scope: "default".to_owned(),
                address: Some("192.168.1.99:37123".to_owned()),
                ssh_host: None,
                credential_ref: Some(issued.credential_ref),
                session_id: None,
                wait_ms: Some(5_000),
            },
            CancellationToken::new(),
        )
        .await
        .expect("pair succeeds");
    assert_eq!(pair_receipt.status, LifecycleStatus::Ready);
    let snap_pair = rt_pair.snapshot(&cua_devices::CatalogScope::default());
    let rec_pair = snap_pair
        .records
        .iter()
        .find(|r| r.key == "phone:UNCONNECTED99")
        .expect("paired phone record");
    assert_eq!(
        rec_pair.connection.phase,
        cua_devices::ConnectionPhase::Detached,
        "S04: Pair without Connect MUST stay Detached, not Ready: {rec_pair:?}"
    );
    assert_eq!(rec_pair.connection.generation, 0);
}

struct DualPhoneAdbExecutor {
    seen_args: Arc<Mutex<Vec<Vec<String>>>>,
}

impl AdbExecutor for DualPhoneAdbExecutor {
    fn adb_path(&self) -> Option<&std::path::Path> {
        None
    }

    fn run_adb<'a>(
        &'a self,
        args: &'a [String],
        _stdin: Option<&'a [u8]>,
        _timeout: Duration,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
        Box::pin(async move {
            self.seen_args.lock().push(args.to_vec());
            if args.iter().any(|a| a == "devices") {
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: b"List of devices attached\nSER_ALPHA\tdevice product:x model:PhoneA device:a transport_id:1\nSER_BETA\tdevice product:x model:PhoneB device:b transport_id:2\n".to_vec(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
            }
            Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: b"Physical size: 1080x2400\n".to_vec(),
                stderr: String::new(),
                stdout_exceeded_limit: false,
            })
        })
    }
}

#[tokio::test]
async fn r1_s03_f05_android_ambiguous_auto_dynamic_codecs_and_h264_config_recovery() {
    // S03: Dual online phones -> Connect("phone:auto") MUST fail with ambiguity and NEVER run `adb -s auto`!
    let seen = Arc::new(Mutex::new(Vec::new()));
    let dual_adb = AndroidAdbClient::with_executor(Arc::new(DualPhoneAdbExecutor {
        seen_args: Arc::clone(&seen),
    }));
    let rt_dual = DeviceRuntime::new_in_memory();
    rt_dual.register_adapter(Arc::new(AndroidDeviceAdapter::with_adb_client(dual_adb)));
    let auto_res = rt_dual
        .lifecycle(
            LifecycleRequest {
                target: "phone:auto".to_owned(),
                op: LifecycleOp::Connect,
                owner: "agent-s03".to_owned(),
                call_id: "auto-ambig".to_owned(),
                scope: "default".to_owned(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(3_000),
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            auto_res,
            Err(DeviceError::InvalidRequest { ref message }) if message.contains("ambiguous")
        ) || matches!(
            auto_res,
            Ok(cua_devices::LifecycleReceipt {
                status: LifecycleStatus::Failed,
                error_message: Some(ref msg),
                ..
            }) if msg.contains("ambiguous")
        ),
        "S03: phone:auto with 2 devices MUST fail with ambiguity error, got: {auto_res:?}"
    );
    for argv in seen.lock().iter() {
        assert!(
            !argv.windows(2).any(|w| w[0] == "-s" && w[1] == "auto"),
            "S03: must NEVER pass literal `-s auto` to adb: {argv:?}"
        );
    }

    // F05 Part 1: Single online phone without scrcpy -> H264-only offer fails honestly;
    // default [H264, JPEG, PNG] offer negotiates JPEG and delivers real JPEG frames!
    let adb = AndroidAdbClient::with_executor(Arc::new(FakeTierSAdbExecutor {
        pair_calls: Arc::new(Mutex::new(Vec::new())),
    }));
    let adapter = Arc::new(AndroidDeviceAdapter::with_adb_client(adb));
    assert_eq!(
        adapter.supported_codecs_for_target("phone:TESTSER123"),
        vec![MediaKind::Jpeg, MediaKind::Png],
        "F05: without live scrcpy, target must NOT advertise H264AnnexB"
    );
    let rt = DeviceRuntime::new_in_memory();
    rt.register_adapter(adapter);
    let _ = rt.refresh_all(CancellationToken::new()).await;
    let obs = rt
        .observe(
            "phone:TESTSER123",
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
        .expect("observe phone");

    let h264_only = rt.subscribe(
        obs.frame_ref.binding.clone(),
        &ScreenOffer {
            offers: vec![MediaKind::H264AnnexB],
            ..ScreenOffer::default()
        },
    );
    assert!(
        h264_only.is_err(),
        "F05: H264-only offer without scrcpy MUST fail instead of opening an empty stream"
    );

    let rx_def = rt
        .subscribe(
            obs.frame_ref.binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::H264AnnexB, MediaKind::Jpeg, MediaKind::Png],
                fps: Some(10),
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("F05: default offer must negotiate JPEG");
    assert_eq!(rx_def.ready().actual_codec, MediaKind::Jpeg);
    let jpg_pkt = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match rx_def.recv().await {
                Some(ScreenEvent::Frame(p)) => break p,
                Some(_) => continue,
                None => panic!("jpeg stream closed before frame"),
            }
        }
    })
    .await
    .expect("F05: negotiated JPEG stream must deliver real JPEG frame");
    assert!(
        jpg_pkt.payload.starts_with(&[0xFF, 0xD8]),
        "F05: payload must be real JPEG SOI bytes"
    );

    // F05 Part 2 (R2 real production path): Spawn a real loopback scrcpy v4 dual-socket
    // TCP server streaming 486x1080 H.264 while the Android device logical display is
    // 1080x2400; attach via `AndroidDeviceAdapter::attach_scrcpy_session_for_test` and
    // verify through `DeviceRuntime::subscribe` + `start_native_stream`:
    //   (a) default offer (`max_edge: None`) negotiates H264AnnexB and actually delivers
    //       486x1080 frames without being dropped by 1080x2400 GeometrySignature;
    //   (b) offer with `max_edge: Some(720)` falls back from 486x1080 H264 to JPEG and
    //       delivers real JPEG frames;
    //   (c) queue overflow on a 1-frame H264 subscriber recovers automatically when a real
    //       scrcpy IDR arrives (merged SPS+PPS+IDR tagged CONFIG|KEYFRAME by production
    //       `AndroidDeviceAdapter::start_native_stream`).
    let scrcpy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind scrcpy");
    let scrcpy_addr = scrcpy_listener.local_addr().unwrap();
    let (scrcpy_cmd_tx, mut scrcpy_cmd_rx) = tokio::sync::mpsc::unbounded_channel::<(bool, u8)>();
    let scrcpy_stop = CancellationToken::new();
    let scrcpy_stop_srv = scrcpy_stop.clone();
    tokio::spawn(async move {
        use cua_devices_android::scrcpy::protocol::{
            PACKET_FLAG_CONFIG, PACKET_FLAG_KEY_FRAME, PACKET_FLAG_SESSION,
        };
        let Ok((mut video_sock, _)) = scrcpy_listener.accept().await else {
            return;
        };
        let _ = video_sock.set_nodelay(true);
        let _ = video_sock.write_all(&[0x00]).await;
        let Ok((mut ctrl_sock, _)) = scrcpy_listener.accept().await else {
            return;
        };
        let _ = ctrl_sock.set_nodelay(true);
        // Keep control socket drained so control writes never block.
        let ctrl_stop = scrcpy_stop_srv.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            loop {
                tokio::select! {
                    _ = ctrl_stop.cancelled() => break,
                    r = ctrl_sock.read(&mut buf) => {
                        if r.unwrap_or(0) == 0 {
                            break;
                        }
                    }
                }
            }
        });
        let mut hdr = vec![0u8; 68];
        hdr[..7].copy_from_slice(b"Pixel_9");
        hdr[64..68].copy_from_slice(b"h264");
        let _ = video_sock.write_all(&hdr).await;

        let mut sess = [0u8; 12];
        sess[0..8].copy_from_slice(&(PACKET_FLAG_SESSION | 486u64).to_be_bytes());
        sess[8..12].copy_from_slice(&1080u32.to_be_bytes());
        let _ = video_sock.write_all(&sess).await;

        let sps_pps: &[u8] = &[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2a, 0xac, 0xd9, 0x00, 0x00, 0x00, 0x01,
            0x68, 0xee, 0x3c, 0x80,
        ];
        let mut cfg_hdr = [0u8; 12];
        cfg_hdr[0..8].copy_from_slice(&PACKET_FLAG_CONFIG.to_be_bytes());
        cfg_hdr[8..12].copy_from_slice(&(sps_pps.len() as u32).to_be_bytes());
        let _ = video_sock.write_all(&cfg_hdr).await;
        let _ = video_sock.write_all(sps_pps).await;

        // Send initial IDR so connect_dual_socket_tcp sees live geometry immediately.
        let mut pts = 1000u64;
        async fn send_frame(sock: &mut tokio::net::TcpStream, is_key: bool, tag: u8, pts_us: u64) {
            let nal = if is_key {
                vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, tag]
            } else {
                vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, tag]
            };
            let pts_flags = if is_key {
                PACKET_FLAG_KEY_FRAME | pts_us
            } else {
                pts_us
            };
            let mut pkt_hdr = [0u8; 12];
            pkt_hdr[0..8].copy_from_slice(&pts_flags.to_be_bytes());
            pkt_hdr[8..12].copy_from_slice(&(nal.len() as u32).to_be_bytes());
            let _ = sock.write_all(&pkt_hdr).await;
            let _ = sock.write_all(&nal).await;
        }
        send_frame(&mut video_sock, true, 1, pts).await;

        loop {
            tokio::select! {
                _ = scrcpy_stop_srv.cancelled() => break,
                cmd = scrcpy_cmd_rx.recv() => {
                    let Some((is_key, tag)) = cmd else { break };
                    pts += 33_000;
                    send_frame(&mut video_sock, is_key, tag, pts).await;
                }
            }
        }
    });

    let scrcpy_sess = Arc::new(
        cua_devices_android::scrcpy::session::ScrcpyV4Session::connect_dual_socket_tcp(
            "TESTSER123",
            scrcpy_addr,
            cua_devices_android::scrcpy::protocol::ScrcpyLaunchConfig::read_only_preview(),
            Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
        .expect("connect dual-socket loopback scrcpy"),
    );

    struct FullResScrcpyAdbExecutor;
    impl AdbExecutor for FullResScrcpyAdbExecutor {
        fn adb_path(&self) -> Option<&std::path::Path> {
            None
        }
        fn run_adb<'a>(
            &'a self,
            args: &'a [String],
            _stdin: Option<&'a [u8]>,
            _timeout: Duration,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
            Box::pin(async move {
                if args.iter().any(|a| a == "screencap") {
                    let mut png = Vec::new();
                    let img = image::RgbaImage::from_pixel(
                        1080,
                        2400,
                        image::Rgba([0x22, 0x88, 0x44, 0xFF]),
                    );
                    let encoder = image::codecs::png::PngEncoder::new(&mut png);
                    image::ImageEncoder::write_image(
                        encoder,
                        img.as_raw(),
                        1080,
                        2400,
                        image::ColorType::Rgba8.into(),
                    )
                    .expect("png");
                    return Ok(AdbCommandOutput {
                        status_code: Some(0),
                        stdout: png,
                        stderr: String::new(),
                        stdout_exceeded_limit: false,
                    });
                }
                Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: b"Physical size: 1080x2400\n".to_vec(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                })
            })
        }
    }

    let adb_scrcpy = AndroidAdbClient::with_executor(Arc::new(FullResScrcpyAdbExecutor));
    let scrcpy_adapter = Arc::new(AndroidDeviceAdapter::with_adb_client(adb_scrcpy.clone()));
    scrcpy_adapter.attach_scrcpy_session_for_test(
        "phone:TESTSER123",
        "TESTSER123",
        adb_scrcpy,
        Arc::clone(&scrcpy_sess),
    );
    let rt_scrcpy = DeviceRuntime::new_in_memory();
    rt_scrcpy.register_adapter(Arc::clone(&scrcpy_adapter) as Arc<dyn DeviceAdapter>);
    // Seed logical 1080x2400 Ready record (matching real ADB `wm size` 1080x2400 while scrcpy video is 486x1080!).
    let logical_geom = TargetGeometry {
        rev: 1,
        source_px: (1080, 2400),
        logical_px: (1080, 2400),
        origin_px: (0, 0),
        crop: None,
        content_rect: Rect {
            x: 0,
            y: 0,
            width: 1080,
            height: 2400,
        },
        rotation: 0,
        dpi: 160.0,
        display_id: None,
    };
    let phone_rec = rt_scrcpy.upsert_record(TargetRecord {
        key: "phone:TESTSER123".to_owned(),
        aliases: vec!["TESTSER123".to_owned()],
        kind: DeviceKind::AndroidPhone,
        label: "Pixel 9".to_owned(),
        origin: cua_devices::TargetOrigin::Discovered,
        saved: false,
        endpoints: Vec::new(),
        presence: cua_devices::TargetPresence::Online,
        connection: cua_devices::ConnectionState {
            phase: cua_devices::ConnectionPhase::Ready,
            generation: 1,
            live_ref: Some("TESTSER123".to_owned()),
            transport: Some("usb+scrcpy-v4".to_owned()),
            reason: None,
        },
        caps: cua_devices::CapabilityState {
            supported: vec!["observe".to_owned(), "act".to_owned(), "stream".to_owned()],
            usable: vec!["observe".to_owned(), "act".to_owned(), "stream".to_owned()],
            blocked_by: BTreeMap::new(),
        },
        last_verified_at_ms: Some(now_unix_ms()),
        stale_since_ms: None,
        geometry: Some(logical_geom),
        input_domains: cua_contract::canonical_domains_for_target("phone:TESTSER123"),
        control: cua_devices::ControlState::default(),
        revision: 0,
    });
    let scrcpy_binding = cua_devices::Binding {
        runtime_instance: rt_scrcpy.runtime_instance(),
        key: phone_rec.key.clone(),
        connection_generation: phone_rec.connection.generation,
        geometry_rev: 1,
    };

    // (a) Default offer on 1080x2400 binding negotiates H264AnnexB and delivers 486x1080 video frame!
    let sub_h264 = rt_scrcpy
        .subscribe(
            scrcpy_binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::H264AnnexB, MediaKind::Jpeg, MediaKind::Png],
                max_edge: None,
                max_buffered_frames: 1,
                ..ScreenOffer::default()
            },
        )
        .expect("subscribe H264 on 1080x2400 phone with 486x1080 scrcpy");
    assert_eq!(sub_h264.ready().actual_codec, MediaKind::H264AnnexB);
    tokio::time::sleep(Duration::from_millis(40)).await;
    let _ = scrcpy_cmd_tx.send((true, 2));
    let first_h264 = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match sub_h264.recv().await {
                Some(ScreenEvent::Frame(p)) => break p,
                Some(_) => continue,
                None => panic!("H264 stream closed before frame"),
            }
        }
    })
    .await
    .expect("F05: 486x1080 scrcpy frame MUST NOT be dropped on 1080x2400 binding");
    assert_eq!(first_h264.header.kind, MediaKind::H264AnnexB);
    assert_eq!(
        first_h264.header.flags & (cua_devices::media_flags::KEYFRAME | cua_devices::media_flags::CONFIG),
        cua_devices::media_flags::KEYFRAME | cua_devices::media_flags::CONFIG,
        "F05: production start_native_stream must tag merged SPS+PPS+IDR with CONFIG|KEYFRAME"
    );

    // (c) Overflow the 1-frame subscriber queue with 4 non-IDR P-frames, then send a real IDR
    //     over TCP and prove production `start_native_stream` + `ScreenHub` recover it!
    for tag in 10u8..14u8 {
        let _ = scrcpy_cmd_tx.send((false, tag));
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    let _ = scrcpy_cmd_tx.send((true, 0x77));
    let recovered = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match sub_h264.recv().await {
                Some(ScreenEvent::Frame(p))
                    if p.payload.ends_with(&[0x65, 0x88, 0x84, 0x77]) =>
                {
                    break p;
                }
                Some(_) => continue,
                None => panic!("H264 stream closed during overflow recovery"),
            }
        }
    })
    .await
    .expect("F05: production H264 stream must recover on merged SPS+PPS+IDR after overflow");
    assert_eq!(
        recovered.header.flags & (cua_devices::media_flags::KEYFRAME | cua_devices::media_flags::CONFIG),
        cua_devices::media_flags::KEYFRAME | cua_devices::media_flags::CONFIG
    );
    drop(sub_h264);

    // (b) Subscriber requesting `max_edge: Some(720)` against 486x1080 scrcpy MUST fall back
    //     to JPEG (not H264 which would be dropped by ScreenHub's max_edge check) and receive frames!
    let sub_small = rt_scrcpy
        .subscribe(
            scrcpy_binding,
            &ScreenOffer {
                offers: vec![MediaKind::H264AnnexB, MediaKind::Jpeg, MediaKind::Png],
                fps: Some(15),
                max_edge: Some(720),
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("F05: max_edge=720 offer must fall back from 1080p H264 to JPEG");
    assert_eq!(
        sub_small.ready().actual_codec,
        MediaKind::Jpeg,
        "F05: 486x1080 scrcpy must yield to JPEG when offer.max_edge=720"
    );
    let small_jpg = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match sub_small.recv().await {
                Some(ScreenEvent::Frame(p)) => break p,
                Some(_) => continue,
                None => panic!("fallback JPEG stream closed"),
            }
        }
    })
    .await
    .expect("F05: max_edge=720 fallback JPEG stream must deliver real JPEG frame");
    assert!(small_jpg.payload.starts_with(&[0xFF, 0xD8]));
    let decoded_small =
        image::load_from_memory(&small_jpg.payload).expect("decode fallback JPEG");
    assert!(
        decoded_small.width().max(decoded_small.height()) <= 720,
        "F05: max_edge=720 fallback JPEG must be scaled <=720, got {}x{}",
        decoded_small.width(),
        decoded_small.height()
    );
    drop(sub_small);
    scrcpy_stop.cancel();
    scrcpy_sess.shutdown().await;
}

struct RecordingUuOps {
    instance: cua_devices_remote::uu::WindowInstanceId,
    events: Arc<Mutex<Vec<cua_devices_remote::uu::UuInputEvent>>>,
}

impl cua_devices_remote::uu::UuWindowOps for RecordingUuOps {
    fn window_instance(&self, hwnd: isize) -> Option<cua_devices_remote::uu::WindowInstanceId> {
        (hwnd == self.instance.hwnd).then_some(self.instance)
    }

    fn foreground_hwnd(&self) -> isize {
        self.instance.hwnd
    }

    fn is_window(&self, hwnd: isize) -> bool {
        hwnd == self.instance.hwnd
    }

    fn check_uipi(&self, _hwnd: isize) -> Result<(), cua_devices_remote::error::RemoteDriverError> {
        Ok(())
    }

    fn apply_rescue_move(
        &self,
        _spec: &cua_devices_remote::uu::RescueWindowSpec,
    ) -> Result<(), cua_devices_remote::error::RemoteDriverError> {
        Ok(())
    }

    fn window_bounds(
        &self,
        _hwnd: isize,
    ) -> Result<Rect, cua_devices_remote::error::RemoteDriverError> {
        Ok(Rect {
            x: 200,
            y: 100,
            width: 1000,
            height: 600,
        })
    }

    fn send_input(
        &self,
        event: cua_devices_remote::uu::UuInputEvent,
    ) -> Result<(), cua_devices_remote::error::RemoteDriverError> {
        self.events.lock().push(event);
        Ok(())
    }

    fn held_inputs(&self) -> Vec<cua_devices_remote::uu::HeldInput> {
        Vec::new()
    }

    fn release_held_inputs(
        &self,
    ) -> Result<Vec<cua_devices_remote::uu::HeldInput>, cua_devices_remote::error::RemoteDriverError>
    {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn r1_s05_f07_f08_uu_coords_execution_mode_and_control_semantics() {
    use cua_contract::ExecutionMode;
    use cua_devices_remote::uu::{
        ClassifiedUuWindow, UuInputEvent, UuTopologySnapshot, UuWindowState, WindowInstanceId,
    };

    let inst = WindowInstanceId {
        hwnd: 4242,
        pid: 1001,
        process_start_time_100ns: 9999,
        instance_generation: 1,
    };
    let events = Arc::new(Mutex::new(Vec::<UuInputEvent>::new()));
    let ops = Arc::new(RecordingUuOps {
        instance: inst,
        events: Arc::clone(&events),
    });
    let topo = Arc::new(move || {
        Ok(UuTopologySnapshot {
            sessions: vec![ClassifiedUuWindow {
                id: "uu:4242".to_owned(),
                hwnd: 4242,
                stage_hwnd: 4242,
                has_inner_stage: false,
                instance: inst,
                pid: 1001,
                process_start_time_100ns: 9999,
                label: "Mock UU Session".to_owned(),
                class_name: "GameViewer".to_owned(),
                state: UuWindowState::Active,
                dpi: 96,
                scale_factor: 1.0,
                outer_bounds: Rect {
                    x: 200,
                    y: 100,
                    width: 1000,
                    height: 600,
                },
                canvas_bounds: Rect {
                    x: 200,
                    y: 100,
                    width: 1000,
                    height: 600,
                },
                official_device_id: None,
                official_connected: Some(true),
            }],
            launchers: Vec::new(),
            ignored: Vec::new(),
        })
    });

    // Mount UU adapter in DryRun mode (F07).
    let uu_adapter = Arc::new(UuRemoteDeviceAdapter::with_ops_and_topology(
        ops,
        topo,
        ExecutionMode::DryRun,
    ));
    let runtime = DeviceRuntime::new_in_memory();
    runtime.register_adapter(Arc::clone(&uu_adapter) as Arc<dyn DeviceAdapter>);
    let _ = runtime.refresh_all(CancellationToken::new()).await;

    // F07: Under DryRun, catalog must NOT advertise "act" as usable, and execute_steps MUST block with 0 events!
    let snap_dry = runtime.snapshot(&cua_devices::CatalogScope::default());
    let rec_dry = snap_dry
        .records
        .iter()
        .find(|r| r.key == "uu:4242")
        .expect("uu:4242 discovered");
    assert!(
        !rec_dry.caps.usable.iter().any(|c| c == "act"),
        "F07: UU target under DryRun must not advertise act as usable: {:?}",
        rec_dry.caps
    );

    let geom_80px_bar = TargetGeometry {
        rev: 1,
        source_px: (1000, 600),
        logical_px: (1000, 600),
        origin_px: (200, 100),
        crop: None,
        content_rect: Rect {
            x: 80,
            y: 0,
            width: 840,
            height: 600,
        },
        rotation: 0,
        dpi: 96.0,
        display_id: None,
    };

    let dry_out = uu_adapter
        .execute_steps(
            "uu:4242",
            &geom_80px_bar,
            1,
            None,
            None,
            CoordinateMode::ImagePixels,
            &[ActionStep::Click {
                x: 100.0,
                y: 50.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            dry_out,
            AdapterStepOutcome::FailedBeforeDispatch { ref error_code, .. }
                if error_code == "dry_run_mode"
        ),
        "F07: DryRun MUST reject UU write before dispatch with canonical dry_run_mode: {dry_out:?}"
    );
    assert!(events.lock().is_empty(), "F07: DryRun must emit ZERO events");

    // Hot-switch runtime to Standard -> UU becomes writable!
    runtime.set_local_execution_mode(ExecutionMode::Standard);
    let snap_std = runtime.snapshot(&cua_devices::CatalogScope::default());
    let rec_std = snap_std
        .records
        .iter()
        .find(|r| r.key == "uu:4242")
        .expect("uu:4242 after mode toggle");
    assert!(
        rec_std.caps.usable.iter().any(|c| c == "act"),
        "F07: toggling to Standard must restore act capability on UU target"
    );

    // S05: Exact 80px black-bar coordinate mapping!
    // Unscaled full-frame ImagePixels (100, 50) in a frame at origin (200, 100) with content_rect.x=80
    // MUST land at screen (300, 150) = origin + (100, 50), NEVER (380, 150)!
    let click_out = uu_adapter
        .execute_steps(
            "uu:4242",
            &geom_80px_bar,
            1,
            None,
            None,
            CoordinateMode::ImagePixels,
            &[ActionStep::Click {
                x: 100.0,
                y: 50.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
            }],
            CancellationToken::new(),
        )
        .await;
    assert_eq!(click_out, AdapterStepOutcome::Executed { completed_steps: 1 });
    {
        let evs = events.lock();
        assert!(
            evs.iter()
                .any(|e| matches!(e, UuInputEvent::MouseMove { x: 300, y: 150 })),
            "S05: ImagePixels(100,50) with 80px black bar MUST map to screen (300,150), got: {evs:?}"
        );
    }
    events.lock().clear();

    // F08 Part 1: UU Ctrl+F5 sends BOTH VK_CONTROL (0x11) and VK_F5 (0x74), NOT bare Ctrl!
    let chord_ok = uu_adapter
        .execute_steps(
            "uu:4242",
            &geom_80px_bar,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Key {
                keys: vec!["Ctrl".to_owned(), "F5".to_owned()],
            }],
            CancellationToken::new(),
        )
        .await;
    assert_eq!(chord_ok, AdapterStepOutcome::Executed { completed_steps: 1 });
    {
        let evs = events.lock();
        assert!(
            evs.iter().any(|e| matches!(e, UuInputEvent::KeyDown { vk: 0x11 }))
                && evs.iter().any(|e| matches!(e, UuInputEvent::KeyDown { vk: 0x74 })),
            "F08: Ctrl+F5 must emit both VK_CONTROL(0x11) and VK_F5(0x74): {evs:?}"
        );
    }
    events.lock().clear();

    // F08 Part 2: UU Ctrl+<unknown> fails BEFORE dispatch with ZERO events (never sends bare Ctrl)!
    let chord_bad = uu_adapter
        .execute_steps(
            "uu:4242",
            &geom_80px_bar,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Key {
                keys: vec!["Ctrl".to_owned(), "NotARealKeyXYZ".to_owned()],
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            chord_bad,
            AdapterStepOutcome::FailedBeforeDispatch { ref error_code, .. }
                if error_code == "unsupported_key"
        ),
        "F08: unknown key in chord MUST fail before dispatch: {chord_bad:?}"
    );
    assert!(
        events.lock().is_empty(),
        "F08: rejected chord MUST NOT emit bare Ctrl!"
    );

    // F08 Part 3: RFB Ctrl+Click sends modifier KeyEvent(down) + PointerEvent + KeyEvent(up),
    // AND non-ASCII Type without ExtendedClipboard/QGA returns FailedBeforeDispatch (NOT Uncertain)!
    let st_rfb = ProgrammableRfbState::new([5, 6, 7, 255]);
    let (port_rfb, stop_rfb) = spawn_programmable_rfb_server(st_rfb.clone()).await;
    let key_rfb = format!("vnc:127.0.0.1:{port_rfb}");
    let rfb_adapter = Arc::new(RfbPveDeviceAdapter::new(runtime.store()));
    runtime.register_adapter(Arc::clone(&rfb_adapter) as Arc<dyn DeviceAdapter>);
    runtime
        .lifecycle(
            LifecycleRequest {
                target: key_rfb.clone(),
                op: LifecycleOp::Connect,
                owner: "agent-f08".to_owned(),
                call_id: "f08-rfb-conn".to_owned(),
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
        .expect("rfb connect");
    let obs_rfb = runtime
        .observe(
            &key_rfb,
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
        .expect("rfb observe");

    let geom_rfb = TargetGeometry {
        rev: obs_rfb.frame_ref.binding.geometry_rev,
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
        rotation: 0,
        dpi: 96.0,
        display_id: None,
    };

    let ctrl_click = rfb_adapter
        .execute_steps(
            &key_rfb,
            &geom_rfb,
            obs_rfb.frame_ref.observation_id,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Click {
                x: 4.0,
                y: 3.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: vec!["Ctrl".to_owned()],
            }],
            CancellationToken::new(),
        )
        .await;
    assert_eq!(ctrl_click, AdapterStepOutcome::Executed { completed_steps: 1 });
    tokio::time::sleep(Duration::from_millis(60)).await;
    {
        let keys = st_rfb.key_events.lock();
        assert!(
            keys.iter().any(|k| k.down && k.keysym == 0xFFE3)
                && keys.iter().any(|k| !k.down && k.keysym == 0xFFE3),
            "F08: RFB Ctrl+Click must emit Control_L(0xFFE3) down and up: {keys:?}"
        );
    }

    let unicode_out = rfb_adapter
        .execute_steps(
            &key_rfb,
            &geom_rfb,
            obs_rfb.frame_ref.observation_id,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Type {
                text: "你好世界".to_owned(),
                submit: false,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            unicode_out,
            AdapterStepOutcome::FailedBeforeDispatch { ref error_code, .. }
                if error_code == "unicode_input_unsupported"
        ),
        "F08: UnicodeInputUnsupported on RFB MUST stay FailedBeforeDispatch, got: {unicode_out:?}"
    );
    stop_rfb.cancel();

    // F08 Part 4 (R2 falsifiable): Mount a REAL active `V42ControlSession::from_stdio` over
    // `tokio::io::duplex` (with `control: true`), prove `Ctrl+Click` forwards `"modifiers":["Ctrl"]`
    // on the wire AND prove plain `Click` writes a second click command without `modifiers`!
    let (client_read, mut peer_write) = tokio::io::duplex(4096);
    let (mut peer_read, client_write) = tokio::io::duplex(4096);
    let v42_wire_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
    let v42_wire_cmds_srv = Arc::clone(&v42_wire_cmds);
    let v42_peer_task = tokio::spawn(async move {
        use tokio::io::AsyncBufReadExt as _;
        let _ = peer_write
            .write_all(b"{\"event\":\"status\",\"control\":true,\"width\":1280,\"height\":720}\n")
            .await;
        let _ = peer_write.flush().await;
        let mut lines = tokio::io::BufReader::new(&mut peer_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            v42_wire_cmds_srv.lock().push(line.clone());
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line)
                && let Some(id) = val.get("id").cloned()
            {
                let resp = serde_json::json!({ "id": id, "ok": true, "result": {} });
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                let _ = peer_write.write_all(out.as_bytes()).await;
                let _ = peer_write.flush().await;
            }
        }
    });
    let v42_session = Arc::new(
        cua_devices_remote::v42::V42ControlSession::from_stdio(
            "comp-1",
            "v42:comp-1:desktop",
            client_read,
            client_write,
        )
        .await
        .expect("open duplex V42ControlSession"),
    );
    let v42 = V42DeviceAdapter::new();
    v42.attach_session_for_test("v42:comp-1:desktop", "comp-1", Arc::clone(&v42_session));

    let v42_mod = v42
        .execute_steps(
            "v42:comp-1:desktop",
            &geom_80px_bar,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Click {
                x: 10.0,
                y: 10.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: vec!["Ctrl".to_owned()],
            }],
            CancellationToken::new(),
        )
        .await;
    assert_eq!(
        v42_mod,
        AdapterStepOutcome::Executed { completed_steps: 1 },
        "active V42 session MUST pass Ctrl+Click through with modifiers instead of rejecting: {v42_mod:?}"
    );
    assert!(
        v42_wire_cmds
            .lock()
            .iter()
            .any(|line| line.contains("\"op\":\"click\"") && line.contains("\"modifiers\":[\"Ctrl\"]")),
        "V42 Ctrl+Click must forward modifiers on the wire, got: {:?}",
        *v42_wire_cmds.lock()
    );

    // Symmetric positive control: plain Click on the SAME active V42 session reaches the peer!
    let v42_plain = v42
        .execute_steps(
            "v42:comp-1:desktop",
            &geom_80px_bar,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Click {
                x: 10.0,
                y: 10.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
            }],
            CancellationToken::new(),
        )
        .await;
    assert_eq!(
        v42_plain,
        AdapterStepOutcome::Executed { completed_steps: 1 }
    );
    {
        let cmds = v42_wire_cmds.lock();
        assert_eq!(
            cmds.len(),
            2,
            "V42 Ctrl+Click + plain Click must deliver 2 wire commands, got: {cmds:?}"
        );
        assert!(
            cmds[1].contains("\"op\":\"click\"") && !cmds[1].contains("\"modifiers\""),
            "plain V42 Click must omit modifiers, got: {:?}",
            cmds[1]
        );
    }
    let _ = v42_session.disconnect().await;
    v42_peer_task.abort();
}

#[test]
fn r1_f10_ipc_debug_redacts_host_token() {
    let secret = "HOST_CONTROL_SECRET_NEVER_PRINT_42";
    let client = DeviceIpcClient::new(std::path::PathBuf::from("pipe-test"))
        .with_host_token(secret.to_owned());
    let dbg_client = format!("{client:?}");
    assert!(
        !dbg_client.contains(secret),
        "F10: DeviceIpcClient Debug leaked host_token: {dbg_client}"
    );
    assert!(
        dbg_client.contains("[REDACTED]"),
        "F10: DeviceIpcClient Debug must redact host_token: {dbg_client}"
    );
}

#[tokio::test]
async fn r1_b09_trusted_host_human_panel_act_under_manual_lock_and_estop() {
    let st = ProgrammableRfbState::new([0x30, 0x60, 0x90, 0xFF]);
    let (port, stop_rfb) = spawn_programmable_rfb_server(st.clone()).await;
    let target_key = format!("vnc:127.0.0.1:{port}");

    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = DeviceRuntime::new_in_memory();
    runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(runtime.store())));

    let endpoint = test_ipc_endpoint(dir.path(), "b09-human-lock");
    let cancel = CancellationToken::new();
    let host_token = format!("b09-host-tok-{}", Uuid::new_v4());
    let server = DeviceIpcServer::new(endpoint.clone(), Arc::clone(&runtime), cancel.clone())
        .with_host_control_token(host_token.clone());
    let server_task = server.spawn().expect("spawn server");

    let untrusted_agent = DeviceIpcClient::new(endpoint.clone());
    let trusted_human_panel = DeviceIpcClient::new(endpoint).with_host_token(host_token);

    let conn = trusted_human_panel
        .lifecycle(LifecycleRequest {
            target: target_key.clone(),
            op: LifecycleOp::Connect,
            owner: "human-panel".to_owned(),
            call_id: "b09-conn".to_owned(),
            scope: "default".to_owned(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(5_000),
        })
        .await
        .expect("connect rfb");
    assert_eq!(conn.status, LifecycleStatus::Ready);

    let obs = trusted_human_panel
        .observe(
            &target_key,
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
        )
        .await
        .expect("observe");

    // 1. Engage Human ManualLock via trusted host panel.
    let lock_receipt = trusted_human_panel
        .takeover(
            &target_key,
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-panel",
            Some("user engaged manual control".to_owned()),
        )
        .await
        .expect("engage manual lock");
    let lock_epoch = lock_receipt
        .control
        .as_ref()
        .expect("takeover control state")
        .epoch;
    st.pointer_events.lock().clear();

    // 2. Untrusted Agent `act` (NO host_token) under Human ManualLock MUST be rejected with 0 writes!
    let agent_res = untrusted_agent
        .act(ActionEnvelope {
            binding: obs.frame_ref.binding.clone(),
            lease_epoch: lock_epoch,
            lease_id: None,
            owner_id: "untrusted-agent".to_owned(),
            frame_ref: Some(obs.frame_ref.clone()),
            call_id: "b09-agent-blocked".to_owned(),
            coordinate_mode: CoordinateMode::TargetPixels,
            steps: vec![ActionStep::Click {
                x: 2.0,
                y: 2.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
            }],
            observe_after: false,
            override_human_takeover: Some(true),
        })
        .await
        .expect("act returns structured NotDispatched receipt");
    assert_eq!(
        agent_res.delivery_status,
        cua_devices::DeliveryStatus::NotDispatched
    );
    assert_eq!(
        agent_res.error_code.as_deref(),
        Some("human_takeover_active"),
        "B09: untrusted Agent must stay blocked by Human ManualLock: {agent_res:?}"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        st.pointer_events.lock().len(),
        0,
        "B09: blocked Agent must cause 0 physical writes"
    );

    // 3. Trusted host human panel `act` (WITH host_token) under Human ManualLock MUST succeed (+1 write)!
    let human_res = trusted_human_panel
        .act(ActionEnvelope {
            binding: obs.frame_ref.binding.clone(),
            lease_epoch: lock_epoch,
            lease_id: None,
            owner_id: "human-panel".to_owned(),
            frame_ref: Some(obs.frame_ref.clone()),
            call_id: "b09-human-allowed".to_owned(),
            coordinate_mode: CoordinateMode::TargetPixels,
            steps: vec![ActionStep::Click {
                x: 4.0,
                y: 3.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
            }],
            observe_after: false,
            override_human_takeover: Some(false),
        })
        .await
        .expect("trusted human panel act");
    assert_eq!(human_res.outcome, "executed");
    assert_eq!(human_res.completed_steps, 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let after_human_writes = st.pointer_events.lock().len();
    assert!(
        after_human_writes >= 1,
        "B09: trusted human panel click MUST reach loopback RFB server"
    );

    // Confirm ManualLock is STILL intact: a second untrusted Agent act is STILL rejected!
    let agent_still_blocked = untrusted_agent
        .act(ActionEnvelope {
            binding: obs.frame_ref.binding.clone(),
            lease_epoch: lock_epoch,
            lease_id: None,
            owner_id: "untrusted-agent".to_owned(),
            frame_ref: Some(obs.frame_ref.clone()),
            call_id: "b09-agent-still-blocked".to_owned(),
            coordinate_mode: CoordinateMode::TargetPixels,
            steps: vec![ActionStep::Click {
                x: 1.0,
                y: 1.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
            }],
            observe_after: false,
            override_human_takeover: Some(true),
        })
        .await
        .expect("second agent act");
    assert_eq!(
        agent_still_blocked.error_code.as_deref(),
        Some("human_takeover_active")
    );
    assert_eq!(st.pointer_events.lock().len(), after_human_writes);

    // 4. Engage EmergencyStop -> even trusted host human panel `act` MUST be rejected with 0 writes!
    let estop = trusted_human_panel
        .emergency_stop("b09 estop test")
        .await
        .expect("estop");
    let human_after_estop = trusted_human_panel
        .act(ActionEnvelope {
            binding: obs.frame_ref.binding.clone(),
            lease_epoch: estop
                .control
                .as_ref()
                .map_or(lock_epoch, |c| c.epoch),
            lease_id: None,
            owner_id: "human-panel".to_owned(),
            frame_ref: Some(obs.frame_ref.clone()),
            call_id: "b09-human-blocked-estop".to_owned(),
            coordinate_mode: CoordinateMode::TargetPixels,
            steps: vec![ActionStep::Click {
                x: 5.0,
                y: 4.0,
                button: MouseButton::Left,
                count: 1,
                modifiers: Vec::new(),
            }],
            observe_after: false,
            override_human_takeover: Some(false),
        })
        .await
        .expect("act under estop");
    assert_eq!(
        human_after_estop.delivery_status,
        cua_devices::DeliveryStatus::NotDispatched
    );
    assert_eq!(
        human_after_estop.error_code.as_deref(),
        Some("emergency_stop_latched"),
        "B09: EmergencyStop MUST block even trusted host human panel act: {human_after_estop:?}"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        st.pointer_events.lock().len(),
        after_human_writes,
        "B09: EmergencyStop must produce 0 additional writes"
    );

    cancel.cancel();
    stop_rfb.cancel();
    let _ = server_task.await;
}

// ---------------------------------------------------------------------------
// Wave 3A R2 falsifiable regression tests (S01/S03/B09, F01/B09, F03/F04, F07/F08)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn r2_s01_s03_b09_alias_and_canonical_share_single_physical_domain() {
    // Part 1 (RFB alias vs canonical): Connect `vnc:work-alias` -> 127.0.0.1:<port>,
    // lock canonical `vnc:127.0.0.1:<port>` with Human ManualLock -> untrusted Agent act
    // on `vnc:work-alias` MUST be blocked with human_takeover_active (0 writes)!
    let st = ProgrammableRfbState::new([0x21, 0x42, 0x63, 0xFF]);
    let (port, stop_rfb) = spawn_programmable_rfb_server(st.clone()).await;
    let canon_key = format!("vnc:127.0.0.1:{port}");
    let alias_key = "vnc:work-alias".to_owned();

    let runtime = DeviceRuntime::new_in_memory();
    runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(runtime.store())));

    let conn = runtime
        .lifecycle(
            LifecycleRequest {
                target: alias_key.clone(),
                op: LifecycleOp::Connect,
                owner: "agent-alias".to_owned(),
                call_id: "r2-alias-conn".to_owned(),
                scope: "default".to_owned(),
                address: Some(format!("127.0.0.1:{port}")),
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(5_000),
            },
            CancellationToken::new(),
        )
        .await
        .expect("connect alias");
    assert_eq!(conn.status, LifecycleStatus::Ready);
    let rec_alias = conn.record.expect("alias record");
    assert_eq!(
        rec_alias.input_domains,
        cua_contract::canonical_domains_for_target(&canon_key),
        "S01/B09: alias target record MUST resolve to the canonical RFB physical domain"
    );

    let obs_alias = runtime
        .observe(
            &alias_key,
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
        .expect("observe alias");

    // Lock CANONICAL key -> alias MUST be blocked!
    let lock = runtime
        .takeover(
            &canon_key,
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-ui",
            Some("locked canonical".to_owned()),
        )
        .await
        .expect("lock canonical");
    let lock_epoch = lock.control.as_ref().expect("ctrl").epoch;
    st.pointer_events.lock().clear();

    let blocked = runtime
        .act(
            ActionEnvelope {
                binding: obs_alias.frame_ref.binding.clone(),
                lease_epoch: lock_epoch,
                lease_id: None,
                owner_id: "sneaky-agent".to_owned(),
                frame_ref: Some(obs_alias.frame_ref.clone()),
                call_id: "r2-alias-bypass".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Click {
                    x: 3.0,
                    y: 2.0,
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
        .expect("act returns NotDispatched");
    assert_eq!(
        blocked.error_code.as_deref(),
        Some("human_takeover_active"),
        "S01/B09: alias act MUST NOT bypass canonical Human ManualLock: {blocked:?}"
    );
    assert_eq!(st.pointer_events.lock().len(), 0);

    // Reverse symmetry: release canonical, lock alias -> claiming canonical MUST fail!
    runtime
        .release_takeover(&canon_key, ActorOrigin::Human, Some("done".to_owned()))
        .await
        .expect("release canonical");
    runtime
        .takeover(
            &alias_key,
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-ui",
            Some("locked alias".to_owned()),
        )
        .await
        .expect("lock alias");
    let canon_claim = runtime.claim(&[canon_key.clone()], "agent-canon", true);
    assert!(
        matches!(canon_claim, Err(DeviceError::HumanTakeoverActive { .. })),
        "S01/B09: locking alias MUST also block canonical key claim: {canon_claim:?}"
    );

    // Non-canonical `pve:103` (missing ssh_host in key) with ssh_host override MUST be rejected
    // by donor `CanonicalRouteIdentity::parse_target_id` (proving manual colon-split fallback is gone).
    let malformed_pve = runtime
        .lifecycle(
            LifecycleRequest {
                target: "pve:103".to_owned(),
                op: LifecycleOp::Connect,
                owner: "agent-pve".to_owned(),
                call_id: "r2-pve-malformed".to_owned(),
                scope: "default".to_owned(),
                address: None,
                ssh_host: Some("pve-box".to_owned()),
                credential_ref: None,
                session_id: None,
                wait_ms: Some(2_000),
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            malformed_pve,
            Err(DeviceError::InvalidRequest { .. })
                | Ok(cua_devices::LifecycleReceipt {
                    status: LifecycleStatus::Failed,
                    ..
                })
        ),
        "S01: malformed PVE target must fail via donor parser, got: {malformed_pve:?}"
    );
    stop_rfb.cancel();

    // Part 2 (Android `phone:auto` vs `phone:TESTSER123`): single physical domain!
    let adb = AndroidAdbClient::with_executor(Arc::new(FakeTierSAdbExecutor {
        pair_calls: Arc::new(Mutex::new(Vec::new())),
    }));
    let rt_phone = DeviceRuntime::new_in_memory();
    rt_phone.register_adapter(Arc::new(AndroidDeviceAdapter::with_adb_client(adb)));
    let conn_auto = rt_phone
        .lifecycle(
            LifecycleRequest {
                target: "phone:auto".to_owned(),
                op: LifecycleOp::Connect,
                owner: "agent-phone".to_owned(),
                call_id: "r2-auto-conn".to_owned(),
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
        .expect("connect phone:auto");
    assert_eq!(conn_auto.status, LifecycleStatus::Ready);
    let rec_auto = conn_auto.record.expect("auto record");
    assert_eq!(
        rec_auto.input_domains,
        cua_contract::canonical_domains_for_target("phone:TESTSER123"),
        "S03/B09: phone:auto MUST collapse onto Phone(TESTSER123)"
    );

    rt_phone
        .takeover(
            "phone:TESTSER123",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-ui",
            Some("phone locked".to_owned()),
        )
        .await
        .expect("lock canonical phone");
    let auto_claim = rt_phone.claim(&["phone:auto".to_owned()], "agent-bypass", true);
    assert!(
        matches!(auto_claim, Err(DeviceError::HumanTakeoverActive { .. })),
        "S03/B09: claiming phone:auto MUST NOT bypass Human ManualLock on phone:TESTSER123: {auto_claim:?}"
    );
}

#[tokio::test]
async fn r2_f01_b09_nonblocking_rfb_connect_release_takeover_abort_and_pve_qga_abort() {
    // Part 1: Target A is connected with a held MouseDown while Target B is stuck waiting
    // for its initial frame -> Human ManualLock on A MUST complete in <150ms and release A!
    let st_a = ProgrammableRfbState::new([0x10, 0x30, 0x50, 0xFF]);
    let st_b = ProgrammableRfbState::new([0x70, 0x80, 0x90, 0xFF]);
    st_b.hold_fbur_index.store(1, Ordering::SeqCst);
    let (port_a, stop_a) = spawn_programmable_rfb_server(st_a.clone()).await;
    let (port_b, stop_b) = spawn_programmable_rfb_server(st_b.clone()).await;
    let key_a = format!("vnc:127.0.0.1:{port_a}");
    let key_b = format!("vnc:127.0.0.1:{port_b}");

    let runtime = DeviceRuntime::new_in_memory();
    runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(runtime.store())));

    runtime
        .lifecycle(
            LifecycleRequest {
                target: key_a.clone(),
                op: LifecycleOp::Connect,
                owner: "agent-a".to_owned(),
                call_id: "r2-conn-a".to_owned(),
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
        .expect("connect A");
    let obs_a = runtime
        .observe(
            &key_a,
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
        .expect("observe A");
    let lease_a = runtime.claim(&[key_a.clone()], "agent-a", false).expect("claim A");
    runtime
        .act(
            ActionEnvelope {
                binding: obs_a.frame_ref.binding.clone(),
                lease_epoch: lease_a.epoch,
                lease_id: Some(lease_a.lease_id),
                owner_id: "agent-a".to_owned(),
                frame_ref: Some(obs_a.frame_ref.clone()),
                call_id: "r2-a-down".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::MouseDown {
                    x: Some(2.0),
                    y: Some(2.0),
                    button: MouseButton::Left,
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("down A");
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Launch slow connect on B (blocked inside initial-frame wait!).
    let rt_b = Arc::clone(&runtime);
    let key_b_task = key_b.clone();
    let cancel_b = CancellationToken::new();
    let cancel_b_task = cancel_b.clone();
    let conn_b_task = tokio::spawn(async move {
        rt_b.lifecycle(
            LifecycleRequest {
                target: key_b_task,
                op: LifecycleOp::Connect,
                owner: "agent-b".to_owned(),
                call_id: "r2-conn-b-slow".to_owned(),
                scope: "default".to_owned(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(10_000),
            },
            cancel_b_task,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), st_b.fbur_received_notify.notified())
        .await
        .expect("B reached initial-frame wait");

    // While B is actively blocked awaiting its first frame, takeover A MUST complete immediately!
    let t0 = std::time::Instant::now();
    let lock_a = runtime
        .takeover(
            &key_a,
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-ui",
            Some("urgent while B connects".to_owned()),
        )
        .await
        .expect("takeover A while B connecting");
    let takeover_ms = t0.elapsed().as_millis();
    assert!(
        takeover_ms < 200,
        "F01: takeover on A MUST NOT block behind B's slow connect (took {takeover_ms}ms)"
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        st_a.pointer_events.lock().last().is_some_and(|e| e.mask == 0),
        "F01: A must immediately release held mouse button while B is still connecting"
    );
    cancel_b.cancel();
    let _ = conn_b_task.await;

    // Part 2 (B09): Under Human ManualLock on A, start a trusted-host 1500ms Drag on A,
    // then call `release_takeover(A, Human)` -> MUST abort the human Drag promptly and
    // flush mask=0 release BEFORE returning control to Free!
    let lock_epoch = lock_a.control.as_ref().expect("ctrl").epoch;
    st_a.pointer_events.lock().clear();
    let rt_human = Arc::clone(&runtime);
    let bind_a = obs_a.frame_ref.binding.clone();
    let fref_a = obs_a.frame_ref.clone();
    let human_drag = tokio::spawn(async move {
        rt_human
            .act_with_origin(
                ActionEnvelope {
                    binding: bind_a,
                    lease_epoch: lock_epoch,
                    lease_id: None,
                    owner_id: "human-ui".to_owned(),
                    frame_ref: Some(fref_a),
                    call_id: "r2-human-drag".to_owned(),
                    coordinate_mode: CoordinateMode::TargetPixels,
                    steps: vec![ActionStep::Drag {
                        start_x: 1.0,
                        start_y: 1.0,
                        end_x: 7.0,
                        end_y: 5.0,
                        button: MouseButton::Left,
                        duration_ms: Some(1_500),
                    }],
                    observe_after: false,
                    override_human_takeover: Some(false),
                },
                CancellationToken::new(),
                cua_contract::ActorOrigin::Human,
            )
            .await
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        st_a.first_pointer_down_notify.notified(),
    )
    .await
    .expect("human drag sent pointer down");

    let rel_at = std::time::Instant::now();
    runtime
        .release_takeover(&key_a, ActorOrigin::Human, Some("human done".to_owned()))
        .await
        .expect("release human takeover");
    let drag_res = tokio::time::timeout(Duration::from_millis(600), human_drag)
        .await
        .expect("B09: ReleaseTakeover MUST abort in-flight human Drag promptly")
        .expect("join");
    if let Ok(rec) = drag_res {
        assert_ne!(
            rec.outcome, "executed",
            "aborted human drag must not report executed: {rec:?}"
        );
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    let evs = st_a.pointer_events.lock().clone();
    assert!(
        evs.last().is_some_and(|e| e.mask == 0),
        "B09: ReleaseTakeover must leave mouse released (final mask=0): {evs:?}"
    );
    assert!(
        !evs.iter()
            .any(|e| e.mask != 0 && e.at > rel_at + Duration::from_millis(80)),
        "B09: aborted human drag must stop sending held moves after ReleaseTakeover: {evs:?}"
    );
    stop_a.cancel();
    stop_b.cancel();

    // Part 3 (F01 PVE QGA abort): Trigger abort right after `qga_clipboard_set` succeeds ->
    // `execute_actions_with_abort` MUST NOT send Ctrl+v / Enter over RFB and MUST return
    // `UnknownDelivery` (honestly reflecting that the guest clipboard was mutated).
    struct AbortTriggeringQgaTransport {
        abort_tx: tokio::sync::watch::Sender<bool>,
    }
    impl cua_devices_remote::pve_qmp::SshBridgeTransport for AbortTriggeringQgaTransport {
        fn call(
            &self,
            _ssh_host: &str,
            _request: serde_json::Value,
            _timeout: Duration,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            serde_json::Value,
                            cua_devices_remote::error::RemoteDriverError,
                        >,
                    > + Send,
            >,
        > {
            let tx = self.abort_tx.clone();
            Box::pin(async move {
                // Simulate takeover/estop firing right as clipboard_set completes.
                let _ = tx.send(true);
                Ok(serde_json::json!({ "ok": true, "mode": "powershell" }))
            })
        }
    }

    let st_pve = ProgrammableRfbState::new([0x33, 0x44, 0x55, 0xFF]);
    let (port_pve, stop_pve) = spawn_programmable_rfb_server(st_pve.clone()).await;
    let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
    let bridge = Arc::new(cua_devices_remote::pve_qmp::PveQmpBridge::new(Arc::new(
        AbortTriggeringQgaTransport { abort_tx },
    )));
    let mut mgr = cua_devices_remote::rfb::RfbSessionManager::new();
    mgr.set_pve_qmp_bridge(bridge);
    mgr.set_pve_bridge_opener(Arc::new(move |_route, _timeout| {
        Box::pin(async move {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port_pve))
                .await
                .map_err(|e| {
                    cua_devices_remote::error::RemoteDriverError::Transport(e.to_string())
                })?;
            Ok((
                cua_devices_remote::rfb::RfbStream::Tcp(stream),
                cua_devices_remote::types::SecretString::new(String::new()),
            ))
        })
    }));
    let pve_route = cua_devices_remote::types::CanonicalRouteIdentity::PveVncProxy {
        ssh_host: "pve-qga-test".to_owned(),
        vmid: 109,
    };
    mgr.set_pve_guest_capabilities(
        &pve_route,
        cua_devices_remote::rfb::PveGuestCapabilities {
            vdagent_configured: false,
            vdagent_connected: false,
            qga_available: true,
            os_type: Some("windows".to_owned()),
            is_legacy_nt5: false,
        },
    );
    mgr.connect_route(&pve_route, None)
        .await
        .expect("connect mock pve route");
    st_pve.key_events.lock().clear();

    let qga_res = mgr
        .execute_actions_with_abort(
            &pve_route,
            &cua_devices_remote::rfb::RfbActionBatch::new(vec![
                cua_devices_remote::rfb::RfbAction::Text {
                    text: "你好世界".to_owned(),
                    submit: true,
                },
            ]),
            abort_rx,
        )
        .await;
    assert!(
        matches!(
            qga_res,
            Err(cua_devices_remote::error::RemoteDriverError::UnknownDelivery { .. })
        ),
        "F01: abort after qga_clipboard_set MUST return UnknownDelivery, got: {qga_res:?}"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        st_pve.key_events.lock().is_empty(),
        "F01: abort after qga_clipboard_set MUST NOT send Ctrl+v or Enter over RFB: {:?}",
        st_pve.key_events.lock()
    );
    stop_pve.cancel();
}

#[tokio::test]
async fn r2_f03_f04_dual_target_refresh_keeps_generation_and_jpeg_only_advances() {
    let st_a = ProgrammableRfbState::new([10, 20, 30, 255]);
    let st_b = ProgrammableRfbState::new([40, 50, 60, 255]);
    let (port_a, stop_a) = spawn_programmable_rfb_server(st_a.clone()).await;
    let (port_b, stop_b) = spawn_programmable_rfb_server(st_b.clone()).await;
    let key_a = format!("vnc:127.0.0.1:{port_a}");
    let key_b = format!("vnc:127.0.0.1:{port_b}");

    let runtime = DeviceRuntime::new_in_memory();
    runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(runtime.store())));

    let conn_a = runtime
        .lifecycle(
            LifecycleRequest {
                target: key_a.clone(),
                op: LifecycleOp::Connect,
                owner: "agent-dual".to_owned(),
                call_id: "r2-dual-a".to_owned(),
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
        .expect("connect A");
    let rec_a = conn_a.record.expect("rec A");
    let gen_a_initial = rec_a.connection.generation;
    let binding_a = cua_devices::Binding {
        runtime_instance: runtime.runtime_instance(),
        key: key_a.clone(),
        connection_generation: gen_a_initial,
        geometry_rev: rec_a.geometry.as_ref().map_or(1, |g| g.rev),
    };

    // Open RectV1 stream on A before connecting B.
    let sub_a = runtime
        .subscribe(
            binding_a.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::RectV1],
                fps: Some(20),
                max_edge: None,
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("sub A");
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ScreenEvent::Frame(_)) = sub_a.recv().await {
                break;
            }
        }
    })
    .await
    .expect("A initial frame");

    // Connect B (manager global session id advances to 2), then Refresh all!
    runtime
        .lifecycle(
            LifecycleRequest {
                target: key_b.clone(),
                op: LifecycleOp::Connect,
                owner: "agent-dual".to_owned(),
                call_id: "r2-dual-b".to_owned(),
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
        .expect("connect B");

    let snap_after = runtime.refresh_all(CancellationToken::new()).await;
    let rec_a_after = snap_after
        .records
        .iter()
        .find(|r| r.key == key_a)
        .expect("A present after refresh");
    assert_eq!(
        rec_a_after.connection.generation, gen_a_initial,
        "F03/R2-3: connecting B + Refresh MUST NOT bump A's connection_generation!"
    );

    // Verify A's stream receives ZERO Lost events and continues delivering fresh frames.
    *st_a.frame_rgba.lock() = [111, 222, 33, 255];
    let next_a = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match sub_a.recv().await {
                Some(ScreenEvent::Lost(lost)) => {
                    panic!("F03/R2-3: A's stream received spurious Lost({lost:?}) on Refresh!")
                }
                Some(ScreenEvent::Frame(p)) => {
                    let u = unpack_dirty_rect_frame(&p.payload).expect("unpack");
                    if !u.rects.is_empty() && u.rects[0].rgba[..4] == [111, 222, 33, 255] {
                        break p;
                    }
                }
                Some(_) => continue,
                None => panic!("A stream closed unexpectedly"),
            }
        }
    })
    .await
    .expect("A continues receiving frames after B connect + Refresh");
    assert_eq!(next_a.header.kind, MediaKind::RectV1);
    drop(sub_a);

    // Part 2 (F04 JPEG-only active polling): Subscribe ONLY to JPEG on B (no RectV1!),
    // change framebuffer pixels between frames -> JPEG stream MUST advance seq AND payload!
    let rec_b = snap_after
        .records
        .iter()
        .find(|r| r.key == key_b)
        .expect("B record");
    let binding_b = cua_devices::Binding {
        runtime_instance: runtime.runtime_instance(),
        key: key_b.clone(),
        connection_generation: rec_b.connection.generation,
        geometry_rev: rec_b.geometry.as_ref().map_or(1, |g| g.rev),
    };
    *st_b.frame_rgba.lock() = [10, 200, 10, 255];
    let sub_jpg = runtime
        .subscribe(
            binding_b,
            &ScreenOffer {
                offers: vec![MediaKind::Jpeg],
                fps: Some(20),
                max_edge: None,
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
        )
        .expect("sub JPEG only on B");
    let first_jpg = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ScreenEvent::Frame(p)) = sub_jpg.recv().await {
                break p;
            }
        }
    })
    .await
    .expect("first JPEG frame");
    let first_seq = first_jpg.header.seq;
    let first_bytes = first_jpg.payload.to_vec();

    // Change B's screen to an unmistakably different color and verify JPEG updates without RectV1!
    *st_b.frame_rgba.lock() = [240, 20, 20, 255];
    let updated_jpg = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ScreenEvent::Frame(p)) = sub_jpg.recv().await {
                if p.header.seq > first_seq && p.payload.as_ref() != first_bytes.as_slice() {
                    break p;
                }
            }
        }
    })
    .await
    .expect("F04: JPEG-only RFB stream MUST actively refresh and deliver new framebuffer bytes");
    assert!(updated_jpg.payload.starts_with(&[0xFF, 0xD8]));
    drop(sub_jpg);

    stop_a.cancel();
    stop_b.cancel();
}

#[tokio::test]
async fn r2_f07_f08_uu_mid_batch_dry_run_offline_reason_and_numpad_zero_events() {
    use cua_contract::ExecutionMode;
    use cua_devices_remote::uu::{
        ClassifiedUuWindow, UuInputEvent, UuTopologySnapshot, UuWindowState, WindowInstanceId,
    };

    let inst = WindowInstanceId {
        hwnd: 7777,
        pid: 2002,
        process_start_time_100ns: 12345,
        instance_generation: 1,
    };
    let events = Arc::new(Mutex::new(Vec::<UuInputEvent>::new()));
    let ops = Arc::new(RecordingUuOps {
        instance: inst,
        events: Arc::clone(&events),
    });
    let topo = Arc::new(move || {
        Ok(UuTopologySnapshot {
            sessions: vec![ClassifiedUuWindow {
                id: "uu:7777".to_owned(),
                hwnd: 7777,
                stage_hwnd: 7777,
                has_inner_stage: false,
                instance: inst,
                pid: 2002,
                process_start_time_100ns: 12345,
                label: "R2 UU Session".to_owned(),
                class_name: "GameViewer".to_owned(),
                state: UuWindowState::Active,
                dpi: 96,
                scale_factor: 1.0,
                outer_bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                },
                canvas_bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                },
                official_device_id: None,
                official_connected: Some(true),
            }],
            launchers: Vec::new(),
            ignored: Vec::new(),
        })
    });

    let uu_adapter = Arc::new(UuRemoteDeviceAdapter::with_ops_and_topology(
        ops,
        topo,
        ExecutionMode::Standard,
    ));
    let runtime = DeviceRuntime::new_in_memory();
    runtime.register_adapter(Arc::clone(&uu_adapter) as Arc<dyn DeviceAdapter>);
    let _ = runtime.refresh_all(CancellationToken::new()).await;

    let geom = TargetGeometry {
        rev: 1,
        source_px: (800, 600),
        logical_px: (800, 600),
        origin_px: (0, 0),
        crop: None,
        content_rect: Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        },
        rotation: 0,
        dpi: 96.0,
        display_id: None,
    };

    // Part 1 (F08): `Ctrl+Numpad1` MUST fail before dispatch with 0 events (no orphaned Ctrl!)
    // because `win32_vk_to_desktop_key` does not support VK_NUMPAD1 (0x61).
    let numpad_out = uu_adapter
        .execute_steps(
            "uu:7777",
            &geom,
            1,
            None,
            None,
            CoordinateMode::TargetPixels,
            &[ActionStep::Key {
                keys: vec!["Ctrl".to_owned(), "Numpad1".to_owned()],
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            numpad_out,
            AdapterStepOutcome::FailedBeforeDispatch {
                completed_steps: 0,
                ref error_code,
                ..
            } if error_code == "unsupported_key"
        ),
        "F08: Ctrl+Numpad1 MUST reject before dispatch via single-source VK map: {numpad_out:?}"
    );
    assert!(
        events.lock().is_empty(),
        "F08: rejected Ctrl+Numpad1 MUST emit 0 events (no orphan Ctrl): {:?}",
        events.lock()
    );

    // Part 2 (F07): Hot-switch to DryRun mid-batch during `Wait(150ms) + Click` MUST block
    // the trailing Click with `dry_run_mode` and emit 0 input events!
    let uu_task = Arc::clone(&uu_adapter);
    let geom_task = geom.clone();
    let batch_task = tokio::spawn(async move {
        uu_task
            .execute_steps(
                "uu:7777",
                &geom_task,
                1,
                None,
                None,
                CoordinateMode::TargetPixels,
                &[
                    ActionStep::Wait { duration_ms: 150 },
                    ActionStep::Click {
                        x: 100.0,
                        y: 100.0,
                        button: MouseButton::Left,
                        count: 1,
                        modifiers: Vec::new(),
                    },
                ],
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(35)).await;
    runtime.set_local_execution_mode(ExecutionMode::DryRun);
    let mid_res = batch_task.await.expect("join mid-batch");
    assert!(
        matches!(
            mid_res,
            AdapterStepOutcome::FailedBeforeDispatch { ref error_code, .. }
                if error_code == "dry_run_mode"
        ),
        "F07: mid-batch hot-switch to DryRun MUST block subsequent Click with dry_run_mode: {mid_res:?}"
    );
    assert!(
        events.lock().is_empty(),
        "F07: mid-batch DryRun MUST emit 0 Click events: {:?}",
        events.lock()
    );

    // Part 3 (F07 offline reason preservation): Seed an unbound offline UU device record,
    // toggle DryRun -> Standard -> `act` MUST remain blocked by `paired_offline_not_bound`
    // and NEVER be flipped to usable by `set_local_execution_mode(Standard)`!
    let mut offline_blocked = BTreeMap::new();
    offline_blocked.insert("act".to_owned(), "paired_offline_not_bound".to_owned());
    offline_blocked.insert("observe".to_owned(), "paired_offline_not_bound".to_owned());
    runtime.upsert_record(TargetRecord {
        key: "uu-device:offline-dev-1".to_owned(),
        aliases: vec!["offline-dev-1".to_owned()],
        kind: DeviceKind::UuRemote,
        label: "Offline UU".to_owned(),
        origin: cua_devices::TargetOrigin::Discovered,
        saved: false,
        endpoints: Vec::new(),
        presence: cua_devices::TargetPresence::Configured,
        connection: cua_devices::ConnectionState {
            phase: cua_devices::ConnectionPhase::Detached,
            generation: 0,
            live_ref: None,
            transport: Some("uu-win32".to_owned()),
            reason: None,
        },
        caps: cua_devices::CapabilityState {
            supported: vec!["connect".to_owned(), "act".to_owned(), "observe".to_owned()],
            usable: vec!["connect".to_owned()],
            blocked_by: offline_blocked,
        },
        last_verified_at_ms: Some(now_unix_ms()),
        stale_since_ms: None,
        geometry: None,
        input_domains: cua_contract::canonical_domains_for_target("uu-device:offline-dev-1"),
        control: cua_devices::ControlState::default(),
        revision: 0,
    });
    runtime.set_local_execution_mode(ExecutionMode::DryRun);
    runtime.set_local_execution_mode(ExecutionMode::Standard);
    let snap_after = runtime.snapshot(&cua_devices::CatalogScope::default());
    let off_rec = snap_after
        .records
        .iter()
        .find(|r| r.key == "uu-device:offline-dev-1")
        .expect("offline UU record");
    assert!(
        !off_rec.caps.usable.iter().any(|c| c == "act"),
        "F07: switching Standard MUST NOT add act to an unbound offline UU device: {:?}",
        off_rec.caps
    );
    assert_eq!(
        off_rec.caps.blocked_by.get("act").map(String::as_str),
        Some("paired_offline_not_bound"),
        "F07: offline UU device must preserve paired_offline_not_bound reason: {:?}",
        off_rec.caps
    );
}

struct RecordingSinglePhoneAdbExecutor {
    input_cmds: Arc<Mutex<Vec<Vec<String>>>>,
}

impl AdbExecutor for RecordingSinglePhoneAdbExecutor {
    fn adb_path(&self) -> Option<&std::path::Path> {
        None
    }

    fn run_adb<'a>(
        &'a self,
        args: &'a [String],
        _stdin: Option<&'a [u8]>,
        _timeout: Duration,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<AdbCommandOutput, AndroidError>> {
        Box::pin(async move {
            if args.windows(2).any(|w| w[0] == "shell" && w[1] == "input") {
                self.input_cmds.lock().push(args.to_vec());
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: Vec::new(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
            }
            if args.iter().any(|a| a == "devices") {
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: b"List of devices attached\nTESTSER123\tdevice product:x model:Pixel_9 device:p transport_id:1\n".to_vec(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
            }
            if args.iter().any(|a| a == "ro.serialno") {
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: b"TESTSER123\n".to_vec(),
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
            }
            if args.iter().any(|a| a == "screencap") {
                let mut png = Vec::new();
                let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([0x22, 0x88, 0x44, 0xFF]));
                let encoder = image::codecs::png::PngEncoder::new(&mut png);
                image::ImageEncoder::write_image(
                    encoder,
                    img.as_raw(),
                    4,
                    4,
                    image::ColorType::Rgba8.into(),
                )
                .expect("png");
                return Ok(AdbCommandOutput {
                    status_code: Some(0),
                    stdout: png,
                    stderr: String::new(),
                    stdout_exceeded_limit: false,
                });
            }
            Ok(AdbCommandOutput {
                status_code: Some(0),
                stdout: b"Physical size: 1080x2400\n".to_vec(),
                stderr: String::new(),
                stdout_exceeded_limit: false,
            })
        })
    }
}

#[tokio::test]
async fn r2_delta_s03_b09_phone_auto_second_connect_preserves_canonical_domain_and_manual_lock() {
    let input_cmds = Arc::new(Mutex::new(Vec::new()));
    let adb = AndroidAdbClient::with_executor(Arc::new(RecordingSinglePhoneAdbExecutor {
        input_cmds: Arc::clone(&input_cmds),
    }));
    let runtime = DeviceRuntime::new_in_memory();
    runtime.register_adapter(Arc::new(AndroidDeviceAdapter::with_adb_client(adb)));

    let dir = tempfile::tempdir().expect("tempdir");
    let endpoint = test_ipc_endpoint(dir.path(), "r2-delta-s03-phone");
    let cancel = CancellationToken::new();
    let host_token = format!("phone-host-tok-{}", Uuid::new_v4());
    let server = DeviceIpcServer::new(endpoint.clone(), Arc::clone(&runtime), cancel.clone())
        .with_host_control_token(host_token.clone());
    let server_task = server.spawn().expect("spawn server");

    let untrusted = DeviceIpcClient::new(endpoint.clone());
    let trusted_panel = DeviceIpcClient::new(endpoint).with_host_token(host_token);
    let canonical_domains = cua_contract::canonical_domains_for_target("phone:TESTSER123");

    // 1. First ordinary Connect("phone:auto")
    let conn1 = untrusted
        .lifecycle(LifecycleRequest {
            target: "phone:auto".to_owned(),
            op: LifecycleOp::Connect,
            owner: "agent-1".to_owned(),
            call_id: "r2d-phone-conn-1".to_owned(),
            scope: "default".to_owned(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(5_000),
        })
        .await
        .expect("first connect phone:auto");
    assert_eq!(conn1.status, LifecycleStatus::Ready);
    let rec1 = conn1.record.expect("record1");
    assert_eq!(rec1.connection.live_ref.as_deref(), Some("TESTSER123"));
    assert_eq!(rec1.input_domains, canonical_domains);

    // 2. Trusted panel engages Human ManualLock on canonical `phone:TESTSER123`
    let lock_receipt = trusted_panel
        .takeover(
            "phone:TESTSER123",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-panel",
            Some("manual phone lock".to_owned()),
        )
        .await
        .expect("lock canonical phone");
    let lock_epoch = lock_receipt
        .control
        .as_ref()
        .expect("lock control state")
        .epoch;

    // 3. Without Disconnect and while ManualLock is active, issue a SECOND ordinary Connect("phone:auto")
    let conn2 = untrusted
        .lifecycle(LifecycleRequest {
            target: "phone:auto".to_owned(),
            op: LifecycleOp::Connect,
            owner: "agent-1".to_owned(),
            call_id: "r2d-phone-conn-2".to_owned(),
            scope: "default".to_owned(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(5_000),
        })
        .await
        .expect("second connect phone:auto");
    assert_eq!(conn2.status, LifecycleStatus::Ready);
    let rec2 = conn2.record.expect("record2");
    assert_eq!(rec2.connection.generation, 2);
    assert_eq!(rec2.connection.live_ref.as_deref(), Some("TESTSER123"));
    assert_eq!(
        rec2.input_domains, canonical_domains,
        "S03/B09: second Connect(phone:auto) MUST keep Phone(TESTSER123) domain, got: {:?}",
        rec2.input_domains
    );
    assert_eq!(
        rec2.control.kind,
        ControlKind::ManualLock,
        "S03/B09: second Connect(phone:auto) MUST preserve active ManualLock control state"
    );

    // Verify snapshot readback on both alias and canonical key points to Phone(TESTSER123)
    let snap = untrusted
        .snapshot(cua_devices::CatalogScope::default())
        .await
        .expect("snapshot");
    let auto_snap = snap
        .records
        .iter()
        .find(|r| r.key == "phone:auto")
        .expect("phone:auto in snapshot");
    assert_eq!(auto_snap.input_domains, canonical_domains);
    assert_eq!(auto_snap.control.kind, ControlKind::ManualLock);
    assert_eq!(
        runtime.arbiter().control_state(&canonical_domains[0]).kind,
        ControlKind::ManualLock
    );

    // 4. Re-observe on gen 2, then verify untrusted Claim & Act fail under BOTH override_soft_takeover=false and true with 0 ADB input commands
    let obs = untrusted
        .observe(
            "phone:auto",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                quality: None,
                max_size: None,
                roi: None,
                include_accessibility: false,
            },
        )
        .await
        .expect("observe gen 2");
    assert_eq!(obs.frame_ref.binding.connection_generation, 2);

    for override_soft in [false, true] {
        let claim_res = untrusted
            .claim(
                vec!["phone:auto".to_owned()],
                &format!("agent-claim-{override_soft}"),
                override_soft,
            )
            .await;
        assert!(
            matches!(claim_res, Err(DeviceError::HumanTakeoverActive { .. })),
            "S03/B09: untrusted claim(override={override_soft}) MUST fail with HumanTakeoverActive, got: {claim_res:?}"
        );

        let act_res = untrusted
            .act(ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: lock_epoch,
                lease_id: None,
                owner_id: format!("agent-act-{override_soft}"),
                frame_ref: Some(obs.frame_ref.clone()),
                call_id: format!("r2d-phone-blocked-{override_soft}"),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Click {
                    x: 120.0,
                    y: 240.0,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: Vec::new(),
                }],
                observe_after: false,
                override_human_takeover: Some(override_soft),
            })
            .await
            .expect("blocked act returns structured receipt");
        assert_eq!(act_res.delivery_status, cua_devices::DeliveryStatus::NotDispatched);
        assert_eq!(
            act_res.error_code.as_deref(),
            Some("human_takeover_active"),
            "S03/B09: untrusted act(override={override_soft}) MUST fail with human_takeover_active: {act_res:?}"
        );
    }
    let blocked_cmds = input_cmds.lock().clone();
    assert_eq!(
        blocked_cmds.len(),
        0,
        "S03/B09: blocked untrusted clients MUST produce 0 ADB input commands, got: {blocked_cmds:?}"
    );

    // An authenticated client is still an agent unless the preview explicitly selects Human.
    let mut panel_input = ActionEnvelope {
        binding: obs.frame_ref.binding.clone(),
        lease_epoch: lock_epoch,
        lease_id: None,
        owner_id: "human-panel".to_owned(),
        frame_ref: Some(obs.frame_ref.clone()),
        call_id: "r2d-phone-panel-agent".to_owned(),
        coordinate_mode: CoordinateMode::TargetPixels,
        steps: vec![ActionStep::Click {
            x: 120.0,
            y: 240.0,
            button: MouseButton::Left,
            count: 1,
            modifiers: Vec::new(),
        }],
        observe_after: false,
        override_human_takeover: Some(false),
    };
    let blocked = trusted_panel.act(panel_input.clone()).await.unwrap();
    assert_eq!(blocked.error_code.as_deref(), Some("human_takeover_active"));
    assert!(input_cmds.lock().is_empty());
    panel_input.call_id = "r2d-phone-panel-ok".to_owned();
    let panel_act = trusted_panel.act_with_origin(panel_input, ActorOrigin::Human)
        .await.expect("trusted panel act");
    assert_eq!(panel_act.outcome, "executed", "{panel_act:?}");
    assert_eq!(panel_act.completed_steps, 1);
    let recorded = input_cmds.lock().clone();
    assert!(
        !recorded.is_empty()
            && recorded
                .iter()
                .any(|args| args.windows(2).any(|w| w == ["-s", "TESTSER123"])),
        "S03/B09 positive control: trusted panel act MUST dispatch real ADB input to TESTSER123, got: {recorded:?}"
    );

    cancel.cancel();
    let _ = server_task.await;
}

#[tokio::test]
async fn r2_delta_f03_rfb_slow_release_past_500ms_timeout_never_leaks_a1_pixels_into_a2() {
    // Replicate exact A1 -> B -> A2 scenario across BOTH fast (+65ms) and slow (+650ms,
    // strictly past the default 500ms frame_wait_timeout) releases of A1's held RFB frame.
    for (label, release_delay) in [
        ("fast-65ms", Duration::from_millis(65)),
        ("slow-650ms", Duration::from_millis(650)),
    ] {
        let st_a = ProgrammableRfbState::new([10, 20, 30, 255]);
        let st_b = ProgrammableRfbState::new([40, 50, 60, 255]);
        let (port_a, stop_a) = spawn_programmable_rfb_server(st_a.clone()).await;
        let (port_b, stop_b) = spawn_programmable_rfb_server(st_b.clone()).await;
        let key_a = format!("vnc:127.0.0.1:{port_a}");
        let key_b = format!("vnc:127.0.0.1:{port_b}");

        let runtime = DeviceRuntime::new_in_memory();
        runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(runtime.store())));

        let conn_a = runtime
            .lifecycle(
                LifecycleRequest {
                    target: key_a.clone(),
                    op: LifecycleOp::Connect,
                    owner: "agent-f03".to_owned(),
                    call_id: format!("f03-conn-a-{label}"),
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
            .expect("connect A");
        let rec_a = conn_a.record.expect("rec A");
        let binding_a = cua_devices::Binding {
            runtime_instance: runtime.runtime_instance(),
            key: rec_a.key.clone(),
            connection_generation: rec_a.connection.generation,
            geometry_rev: rec_a.geometry.as_ref().map_or(1, |g| g.rev),
        };

        let conn_b = runtime
            .lifecycle(
                LifecycleRequest {
                    target: key_b.clone(),
                    op: LifecycleOp::Connect,
                    owner: "agent-f03".to_owned(),
                    call_id: format!("f03-conn-b-{label}"),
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
            .expect("connect B");
        let rec_b = conn_b.record.expect("rec B");
        let binding_b = cua_devices::Binding {
            runtime_instance: runtime.runtime_instance(),
            key: rec_b.key.clone(),
            connection_generation: rec_b.connection.generation,
            geometry_rev: rec_b.geometry.as_ref().map_or(1, |g| g.rev),
        };

        // 1. Open A1 and receive its first frame so the native stream loop is active.
        let rx_a1 = runtime
            .subscribe(
                binding_a.clone(),
                &ScreenOffer {
                    offers: vec![MediaKind::RectV1],
                    fps: Some(20),
                    max_edge: None,
                    max_buffered_frames: 4,
                    ..ScreenOffer::default()
                },
            )
            .expect("sub A1");
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(ScreenEvent::Frame(_)) = rx_a1.recv().await {
                    break;
                }
            }
        })
        .await
        .expect("A1 first frame");

        // 2. Hold A1's next FB request with frozen old color [2, 120, 66, 255].
        let held_idx = st_a.fbur_count.load(Ordering::SeqCst) + 1;
        *st_a.frame_rgba.lock() = [2, 120, 66, 255];
        st_a.hold_fbur_index.store(held_idx, Ordering::SeqCst);
        let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while st_a.fbur_count.load(Ordering::SeqCst) < held_idx {
            assert!(
                std::time::Instant::now() < wait_deadline,
                "F03({label}): timed out waiting for A1 held FB request"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 3. Close A1, then subscribe B and confirm B unpacks real fresh pixels [80, 90, 200, 255].
        drop(rx_a1);
        tokio::time::sleep(Duration::from_millis(30)).await;

        *st_b.frame_rgba.lock() = [80, 90, 200, 255];
        let rx_b = runtime
            .subscribe(
                binding_b.clone(),
                &ScreenOffer {
                    offers: vec![MediaKind::RectV1],
                    fps: Some(20),
                    max_edge: Some(4),
                    max_buffered_frames: 4,
                    ..ScreenOffer::default()
                },
            )
            .expect("sub B");
        let pkt_b = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(ScreenEvent::Frame(p)) = rx_b.recv().await {
                    break p;
                }
            }
        })
        .await
        .expect("B fresh frame");
        let unpacked_b = unpack_dirty_rect_frame(&pkt_b.payload).expect("unpack B");
        assert_eq!(&unpacked_b.rects[0].rgba[..4], &[80, 90, 200, 255]);
        drop(rx_b);

        // 4. Switch server A's future color to [99, 200, 33, 255], open A2 with max_edge=4,
        // and release A1's held request AFTER `release_delay` (65ms vs 650ms > 500ms timeout).
        *st_a.frame_rgba.lock() = [99, 200, 33, 255];
        let rx_a2 = runtime
            .subscribe(
                binding_a.clone(),
                &ScreenOffer {
                    offers: vec![MediaKind::RectV1],
                    fps: Some(20),
                    max_edge: Some(4),
                    max_buffered_frames: 4,
                    ..ScreenOffer::default()
                },
            )
            .expect("sub A2");

        let release_state = st_a.clone();
        let release_task = tokio::spawn(async move {
            tokio::time::sleep(release_delay).await;
            release_state.hold_fbur_index.store(0, Ordering::SeqCst);
            release_state.release_held_fbur.notify_waiters();
        });

        // 5. Continuously unpack 3 frames on A2: ZERO frames may ever carry initial [10,20,30,255]
        // or A1's held stale [2,120,66,255], and A2 MUST receive fresh [99,200,33,255] downscaled <=4x4!
        let mut fresh_count = 0usize;
        for frame_idx in 0..3 {
            let pkt_a2 = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match rx_a2.recv().await {
                        Some(ScreenEvent::Frame(p)) => break p,
                        Some(_) => continue,
                        None => panic!("F03({label}): A2 closed before frame #{frame_idx}"),
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("F03({label}): timed out waiting for A2 frame #{frame_idx}"));
            let unpacked = unpack_dirty_rect_frame(&pkt_a2.payload).expect("unpack A2");
            assert!(
                unpacked.fb_width <= 4 && unpacked.fb_height <= 4,
                "F03({label}): frame #{frame_idx} must respect max_edge=4, got {}x{}",
                unpacked.fb_width,
                unpacked.fb_height
            );
            let px = &unpacked.rects[0].rgba[..4];
            assert_ne!(
                px,
                &[10, 20, 30, 255],
                "F03({label}): A2 frame #{frame_idx} leaked initial cached connect color"
            );
            assert_ne!(
                px,
                &[2, 120, 66, 255],
                "F03({label}): A2 frame #{frame_idx} leaked A1 held stale color [2,120,66,255]!"
            );
            if px == &[99, 200, 33, 255] {
                fresh_count += 1;
            }
        }
        assert_eq!(
            fresh_count, 3,
            "F03({label}): all 3 unpacked A2 frames must carry post-subscribe color [99,200,33,255]"
        );

        let _ = release_task.await;
        drop(rx_a2);
        stop_a.cancel();
        stop_b.cancel();
    }
}

/// Minimal RFC 6143 coalescing loopback RFB server:
/// - Does NOT send a `FramebufferUpdate` for `incremental=true` while pixels have not changed
///   (coalescing any number of static incremental requests into one pending update).
/// - Replies with ONE coalesced full frame (with a small realistic reply delay) whenever
///   `incremental=false` arrives or when the framebuffer color actually changes.
async fn spawn_coalescing_rfb_server(
    frame_rgba: Arc<Mutex<[u8; 4]>>,
    reply_delay: Duration,
    incremental_reqs: Arc<AtomicUsize>,
    full_reqs: Arc<AtomicUsize>,
) -> (u16, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind coalescing rfb");
    let port = listener.local_addr().unwrap().port();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();

    tokio::spawn(async move {
        loop {
            let accept_res = tokio::select! {
                _ = stop.cancelled() => break,
                r = listener.accept() => r,
            };
            let Ok((mut sock, _)) = accept_res else {
                break;
            };
            let rgba = Arc::clone(&frame_rgba);
            let inc_cnt = Arc::clone(&incremental_reqs);
            let full_cnt = Arc::clone(&full_reqs);
            let conn_stop = stop.clone();

            tokio::spawn(async move {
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
                let width: u16 = 8;
                let height: u16 = 6;
                let mut init = Vec::new();
                init.extend_from_slice(&width.to_be_bytes());
                init.extend_from_slice(&height.to_be_bytes());
                init.extend_from_slice(&[
                    32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0,
                ]);
                let name = b"Coalescing-RFB";
                init.extend_from_slice(&(name.len() as u32).to_be_bytes());
                init.extend_from_slice(name);
                if sock.write_all(&init).await.is_err() {
                    return;
                }

                let mut last_sent_rgba: Option<[u8; 4]> = None;
                let mut msg_type = [0u8; 1];
                loop {
                    let read_res = tokio::select! {
                        _ = conn_stop.cancelled() => break,
                        r = sock.read_exact(&mut msg_type) => r,
                    };
                    if read_res.is_err() {
                        break;
                    }
                    match msg_type[0] {
                        0 => {
                            let mut buf = [0u8; 19];
                            if sock.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                        }
                        2 => {
                            let mut hdr = [0u8; 3];
                            if sock.read_exact(&mut hdr).await.is_err() {
                                break;
                            }
                            let count = u16::from_be_bytes([hdr[1], hdr[2]]) as usize;
                            let mut enc = vec![0u8; count * 4];
                            if sock.read_exact(&mut enc).await.is_err() {
                                break;
                            }
                        }
                        3 => {
                            let mut req = [0u8; 9];
                            if sock.read_exact(&mut req).await.is_err() {
                                break;
                            }
                            let incremental = req[0] != 0;
                            let cur = *rgba.lock();
                            if incremental {
                                inc_cnt.fetch_add(1, Ordering::SeqCst);
                                // Static screen: coalescing RFC 6143 server holds no separate
                                // response per static incremental request until screen changes
                                // or a non-incremental request arrives.
                                if last_sent_rgba == Some(cur) {
                                    continue;
                                }
                            } else {
                                full_cnt.fetch_add(1, Ordering::SeqCst);
                            }
                            if !reply_delay.is_zero() {
                                tokio::time::sleep(reply_delay).await;
                            }
                            let cur = *rgba.lock();
                            last_sent_rgba = Some(cur);
                            let mut reply = Vec::new();
                            reply.push(0u8);
                            reply.push(0u8);
                            reply.extend_from_slice(&1u16.to_be_bytes());
                            reply.extend_from_slice(&0u16.to_be_bytes());
                            reply.extend_from_slice(&0u16.to_be_bytes());
                            reply.extend_from_slice(&width.to_be_bytes());
                            reply.extend_from_slice(&height.to_be_bytes());
                            reply.extend_from_slice(&0i32.to_be_bytes());
                            for _ in 0..(usize::from(width) * usize::from(height)) {
                                reply.extend_from_slice(&cur);
                            }
                            if sock.write_all(&reply).await.is_err() {
                                break;
                            }
                        }
                        4 => {
                            let mut buf = [0u8; 7];
                            if sock.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                        }
                        5 => {
                            let mut buf = [0u8; 5];
                            if sock.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
            });
        }
    });
    (port, cancel)
}

#[tokio::test]
async fn r2_delta_f03_coalescing_static_jpeg_to_rect_no_linear_latency() {
    async fn run_case(
        static_polls: usize,
        flip_after_subscribe: bool,
        new_color: [u8; 4],
    ) -> Duration {
        let frame_rgba = Arc::new(Mutex::new([10, 20, 30, 255]));
        let inc_reqs = Arc::new(AtomicUsize::new(0));
        let full_reqs = Arc::new(AtomicUsize::new(0));
        let (port, stop) = spawn_coalescing_rfb_server(
            Arc::clone(&frame_rgba),
            Duration::from_millis(35),
            Arc::clone(&inc_reqs),
            Arc::clone(&full_reqs),
        )
        .await;
        let key = format!("vnc:127.0.0.1:{port}");
        let runtime = DeviceRuntime::new_in_memory();
        runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(runtime.store())));

        let conn = runtime
            .lifecycle(
                LifecycleRequest {
                    target: key.clone(),
                    op: LifecycleOp::Connect,
                    owner: "agent-coalesce".to_owned(),
                    call_id: format!("coalesce-conn-{static_polls}-{flip_after_subscribe}"),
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
            .expect("connect coalescing rfb");
        assert_eq!(conn.status, LifecycleStatus::Ready);
        let rec = conn.record.expect("record");
        let binding = cua_devices::Binding {
            runtime_instance: runtime.runtime_instance(),
            key: rec.key.clone(),
            connection_generation: rec.connection.generation,
            geometry_rev: rec.geometry.as_ref().map_or(1, |g| g.rev),
        };

        // Run `static_polls` static observe/JPEG polls where the coalescing server does not
        // send incremental responses (framebuffer unchanged).
        for _ in 0..static_polls {
            let obs = runtime
                .observe(
                    &key,
                    ObserveOptions {
                        passive: false,
                        encoding: FrameEncoding::Jpeg,
                        quality: Some(80),
                        max_size: None,
                        roi: None,
                        include_accessibility: false,
                    },
                    CancellationToken::new(),
                )
                .await
                .expect("static observe");
            assert!(!obs.bytes.is_empty());
        }
        if static_polls > 0 {
            assert_eq!(
                inc_reqs.load(Ordering::SeqCst),
                1,
                "coalescing server must observe 1 reused in-flight incremental request across {static_polls} static polls (strict 1:1 with queue sentinel)"
            );
        }

        if !flip_after_subscribe {
            *frame_rgba.lock() = new_color;
        }
        let started = std::time::Instant::now();
        let rx = runtime
            .subscribe(
                binding,
                &ScreenOffer {
                    offers: vec![MediaKind::RectV1],
                    fps: Some(20),
                    max_edge: None,
                    max_buffered_frames: 4,
                    ..ScreenOffer::default()
                },
            )
            .expect("subscribe RectV1");
        if flip_after_subscribe {
            *frame_rgba.lock() = new_color;
        }

        // Strict first-packet full-frame check: NEVER skip an older-color packet; the very
        // first delivered RectV1 packet MUST be 100% `new_color` across every pixel!
        let pkt = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match rx.recv().await {
                    Some(ScreenEvent::Frame(p)) => break p,
                    Some(_) => continue,
                    None => panic!("RectV1 stream closed before delivering first frame"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "F03 coalescing regression: static_polls={static_polls}, flip_after={flip_after_subscribe} timed out awaiting first frame"
            )
        });
        let elapsed = started.elapsed();
        let unpacked = unpack_dirty_rect_frame(&pkt.payload).expect("unpack verified");
        assert_eq!(unpacked.rects.len(), 1, "expected full-frame single rect");
        let rect = &unpacked.rects[0];
        let expected_bytes = usize::from(unpacked.fb_width) * usize::from(unpacked.fb_height) * 4;
        assert_eq!(rect.rgba.len(), expected_bytes);
        assert!(
            rect.rgba.chunks_exact(4).all(|px| px == new_color),
            "F03 coalescing first packet MUST be 100% new color {new_color:?} (static_polls={static_polls}, flip_after={flip_after_subscribe}), first pixel={:?}",
            &rect.rgba[..4]
        );

        drop(rx);
        stop.cancel();
        elapsed
    }

    let direct_0 = run_case(0, false, [99, 200, 33, 255]).await;
    let after_8_pre_flip = run_case(8, false, [99, 200, 33, 255]).await;
    let after_8_post_flip = run_case(8, true, [77, 188, 222, 255]).await;

    assert!(
        direct_0 < Duration::from_millis(500),
        "0-poll direct RectV1 should arrive well under 500ms, got {direct_0:?}"
    );
    assert!(
        after_8_pre_flip < Duration::from_millis(1_000),
        "F03 coalescing regression: 8 static JPEG polls -> RectV1 (pre-flip) must arrive <1000ms without linear 500ms*N stalls, got {after_8_pre_flip:?} (baseline direct={direct_0:?})"
    );
    assert!(
        after_8_post_flip < Duration::from_millis(1_000),
        "F03 coalescing regression: 8 static JPEG polls -> RectV1 (post-flip) must arrive <1000ms without linear 500ms*N stalls, got {after_8_post_flip:?} (baseline direct={direct_0:?})"
    );
}

#[tokio::test]
async fn r2_delta_f03_delayed_observe_switch_to_rect_never_leaks_stale_jpeg_frame() {
    // Replicate reviewer counterexample: 2 consecutive JPEG observes both hit the 120ms
    // timeout while server holds the response and switches color between the two windows;
    // then switch to RectV1 (max_edge=4) with fresh color and release delayed responses at
    // +65ms and +650ms. Verify 0 stale pixels on EVERY packet (starting at keyframe #0) and
    // 3/3 full-frame fresh packets, followed by live dynamic JPEG-only refresh (G -> R -> B).
    for (label, release_delay) in [
        ("fast-65ms", Duration::from_millis(65)),
        ("slow-650ms", Duration::from_millis(650)),
    ] {
        let st = ProgrammableRfbState::new([10, 20, 30, 255]);
        let (port, stop) = spawn_programmable_rfb_server(st.clone()).await;
        let key = format!("vnc:127.0.0.1:{port}");
        let runtime = DeviceRuntime::new_in_memory();
        runtime.register_adapter(Arc::new(RfbPveDeviceAdapter::new(runtime.store())));

        let conn = runtime
            .lifecycle(
                LifecycleRequest {
                    target: key.clone(),
                    op: LifecycleOp::Connect,
                    owner: "agent-delayed-obs".to_owned(),
                    call_id: format!("delayed-obs-conn-{label}"),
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
            .expect("connect rfb");
        assert_eq!(conn.status, LifecycleStatus::Ready);
        let rec = conn.record.expect("record");
        let binding = cua_devices::Binding {
            runtime_instance: runtime.runtime_instance(),
            key: rec.key.clone(),
            connection_generation: rec.connection.generation,
            geometry_rev: rec.geometry.as_ref().map_or(1, |g| g.rev),
        };

        // Hold observe #1's incremental FB request with stale color 1: [32, 92, 192, 255].
        let hold_idx = st.fbur_count.load(Ordering::SeqCst) + 1;
        *st.frame_rgba.lock() = [32, 92, 192, 255];
        st.hold_fbur_index.store(hold_idx, Ordering::SeqCst);

        let obs1 = runtime
            .observe(
                &key,
                ObserveOptions {
                    passive: false,
                    encoding: FrameEncoding::Jpeg,
                    quality: Some(80),
                    max_size: None,
                    roi: None,
                    include_accessibility: false,
                },
                CancellationToken::new(),
            )
            .await
            .expect("delayed observe #1 returns cached frame on 120ms wait timeout");
        assert!(!obs1.bytes.is_empty());
        assert_eq!(
            st.fbur_count.load(Ordering::SeqCst),
            hold_idx,
            "F03({label}): observe #1 must have issued 1 incremental request on the wire"
        );

        // Change server color to stale color 2: [2, 120, 66, 255] before observe #2.
        *st.frame_rgba.lock() = [2, 120, 66, 255];
        let obs2 = runtime
            .observe(
                &key,
                ObserveOptions {
                    passive: false,
                    encoding: FrameEncoding::Jpeg,
                    quality: Some(80),
                    max_size: None,
                    roi: None,
                    include_accessibility: false,
                },
                CancellationToken::new(),
            )
            .await
            .expect("delayed observe #2 reuses in-flight incremental request");
        assert!(!obs2.bytes.is_empty());
        assert_eq!(
            st.fbur_count.load(Ordering::SeqCst),
            hold_idx,
            "F03({label}): observe #2 MUST reuse in-flight wire request 1:1 with sentinel 0 (no duplicate wire packet)"
        );

        // Switch server color to fresh post-subscribe color [99, 200, 33, 255] and open RectV1.
        *st.frame_rgba.lock() = [99, 200, 33, 255];
        let rx = runtime
            .subscribe(
                binding,
                &ScreenOffer {
                    offers: vec![MediaKind::RectV1],
                    fps: Some(20),
                    max_edge: Some(4),
                    max_buffered_frames: 4,
                    ..ScreenOffer::default()
                },
            )
            .expect("subscribe RectV1 after delayed observes");

        let release_state = st.clone();
        let release_task = tokio::spawn(async move {
            tokio::time::sleep(release_delay).await;
            release_state.hold_fbur_index.store(0, Ordering::SeqCst);
            release_state.release_held_fbur.notify_waiters();
        });

        // Strict packet-by-packet full-frame check starting at frame #0 (NO skipping):
        for frame_idx in 0..3 {
            let pkt = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match rx.recv().await {
                        Some(ScreenEvent::Frame(p)) => break p,
                        Some(_) => continue,
                        None => panic!("F03({label}): stream closed before frame #{frame_idx}"),
                    }
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!("F03({label}): timed out waiting for RectV1 frame #{frame_idx}")
            });
            let unpacked = unpack_dirty_rect_frame(&pkt.payload).expect("unpack RectV1");
            assert_eq!(
                (unpacked.fb_width, unpacked.fb_height),
                (4, 3),
                "F03({label}): max_edge=4 must downscale 8x6 to 4x3"
            );
            if frame_idx == 0 {
                assert!(
                    unpacked.key_frame,
                    "F03({label}): first delivered RectV1 packet must be a keyframe"
                );
            }
            assert_eq!(unpacked.rects.len(), 1);
            let rgba = &unpacked.rects[0].rgba;
            assert_eq!(rgba.len(), 4 * 3 * 4);
            assert!(
                rgba.chunks_exact(4).all(|px| px == [99, 200, 33, 255]),
                "F03({label}): frame #{frame_idx} MUST be 100% fresh [99,200,33,255] with 0 stale JPEG pixels, got first pixel {:?}",
                &rgba[..4]
            );
        }

        let _ = release_task.await;
        drop(rx);
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Part 2: After closing RectV1, dynamic JPEG-only observe still refreshes every
        // color transition (Green -> Red -> Blue) with strictly increasing source_seq!
        let mut prev_seq = 0u64;
        for (color, expect_rgb) in [
            ([10u8, 201, 10, 255], [10u8, 201, 10]),
            ([240u8, 10, 10, 255], [240u8, 10, 10]),
            ([9u8, 10, 240, 255], [9u8, 10, 240]),
        ] {
            *st.frame_rgba.lock() = color;
            let obs = runtime
                .observe(
                    &key,
                    ObserveOptions {
                        passive: false,
                        encoding: FrameEncoding::Jpeg,
                        quality: Some(95),
                        max_size: None,
                        roi: None,
                        include_accessibility: false,
                    },
                    CancellationToken::new(),
                )
                .await
                .expect("dynamic JPEG observe after closing RectV1");
            assert!(
                obs.frame_ref.source_seq > prev_seq,
                "F04({label}): dynamic JPEG observe must advance source_seq ({} -> {})",
                prev_seq,
                obs.frame_ref.source_seq
            );
            prev_seq = obs.frame_ref.source_seq;
            let img = image::load_from_memory(&obs.bytes)
                .expect("decode JPEG")
                .to_rgb8();
            let px = img.get_pixel(0, 0).0;
            for ch in 0..3 {
                assert!(
                    px[ch].abs_diff(expect_rgb[ch]) <= 20,
                    "F04({label}): decoded JPEG pixel {px:?} must match {expect_rgb:?}"
                );
            }
        }

        stop.cancel();
    }
}
