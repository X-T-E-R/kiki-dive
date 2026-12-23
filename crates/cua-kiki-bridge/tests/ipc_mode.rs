//! External core IPC mode tests against both the real E1 `CoreDaemonServer`
//! (`deskdive::daemon::spawn_core_ipc_server`) and a protocol-mismatch mock
//! peer speaking the same 4-byte big-endian length + named MessagePack framing.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use cua_contract::{
    CaptureRequest, CoexistencePolicy, ControlStatus, CoreAction, CoreIpcRequest, CoreIpcResponse, Envelope,
    ExecutionEpoch, GrantId, IPC_PROTOCOL_VERSION, InputDomain, InstanceMetadata, IpcErrorCode, LeaseToken, NormPoint,
    ObserveViewRequest, Rect as ContractRect, SessionState, StepOutcome, Target,
};
use cua_kiki_bridge::backend::{BridgeBackend, BridgeError, IpcBackend, StatusSnapshot, SubmitOutcome, default_holder};
use cua_kiki_bridge::protocol::{kiki_capabilities_for, serve_kiki};
use deskdive::{
    control::{CoreControlConfig, CoreControlHandle, ExecutionMode},
    daemon::{CoreDaemonServer, CoreLocalIpcClient, spawn_core_ipc_server},
    desktop::{DesktopBackend, FakeDesktop, MonitorInfo, Rect},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

#[derive(Deserialize)]
struct MockWireEnvelope {
    protocol_version: u32,
    #[serde(default)]
    #[allow(dead_code)]
    surface: Option<String>,
    request: CoreIpcRequest,
}

struct MockState {
    mismatch: bool,
    protocol_version: u32,
    legacy: bool,
    observed: AtomicUsize,
    observe_view_calls: AtomicUsize,
    submit_calls: AtomicUsize,
}

impl MockState {
    fn new(mismatch: bool, protocol_version: u32) -> Arc<Self> {
        Arc::new(Self {
            mismatch,
            protocol_version,
            legacy: false,
            observed: AtomicUsize::new(0),
            observe_view_calls: AtomicUsize::new(0),
            submit_calls: AtomicUsize::new(0),
        })
    }

    /// Legacy v2 resident daemon: omits the new ServiceCapabilities flags and
    /// only implements the old Observe/ObservePassive/Submit surface.
    fn legacy() -> Arc<Self> {
        Arc::new(Self {
            mismatch: false,
            protocol_version: IPC_PROTOCOL_VERSION,
            legacy: true,
            observed: AtomicUsize::new(0),
            observe_view_calls: AtomicUsize::new(0),
            submit_calls: AtomicUsize::new(0),
        })
    }

    fn respond(&self, request: &CoreIpcRequest) -> CoreIpcResponse {
        if self.mismatch {
            return CoreIpcResponse::Error {
                code: IpcErrorCode::ProtocolMismatch,
                message: format!("core IPC protocol v{IPC_PROTOCOL_VERSION} required"),
            };
        }
        match request {
            CoreIpcRequest::Status => CoreIpcResponse::Status {
                session: ControlStatus {
                    state: SessionState::Ready,
                    session_id: "ipc-session".into(),
                    generation_id: 3,
                    scene_revision: 4,
                    observation_id: None,
                    next_seq: 5,
                    review_id: None,
                    execution_epoch: ExecutionEpoch(2),
                    grant_owner: None,
                },
                coexistence: CoexistencePolicy::default(),
                instance: InstanceMetadata {
                    pid: 4242,
                    nonce: uuid::Uuid::from_u128(9),
                    protocol_version: self.protocol_version,
                },
                capabilities: Default::default(),
                route: None,
            },
            CoreIpcRequest::AcquireLease { holder, domain, ttl_ms } => CoreIpcResponse::LeaseGranted(LeaseToken {
                lease_id: GrantId(7),
                holder: holder.clone(),
                domain: domain.clone(),
                service_instance_id: uuid::Uuid::from_u128(9),
                epoch: ExecutionEpoch(2),
                ttl_ms: *ttl_ms,
            }),
            CoreIpcRequest::ReleaseLease { .. } => CoreIpcResponse::LeaseReleased,
            CoreIpcRequest::ListMonitors => CoreIpcResponse::Error {
                code: IpcErrorCode::InvalidRequest,
                message: "mock peer does not implement list_monitors".into(),
            },
            CoreIpcRequest::Observe(_) | CoreIpcRequest::ObservePassive(_) if self.legacy => {
                self.observed.fetch_add(1, Ordering::SeqCst);
                CoreIpcResponse::Observation {
                    observation_id: 7,
                    bounds: ContractRect {
                        x: 0,
                        y: 0,
                        width: 64,
                        height: 48,
                    },
                    image: legacy_png_frame(64, 48),
                    monitors: vec![],
                    active_window: None,
                    pointer: None,
                }
            }
            CoreIpcRequest::ObserveView(_) if self.legacy => {
                self.observe_view_calls.fetch_add(1, Ordering::SeqCst);
                CoreIpcResponse::Error {
                    code: IpcErrorCode::InvalidRequest,
                    message: "legacy daemon has no observe_view".into(),
                }
            }
            CoreIpcRequest::Observe(_)
            | CoreIpcRequest::ObservePassive(_)
            | CoreIpcRequest::ObserveView(_)
            | CoreIpcRequest::Stop
            | CoreIpcRequest::Pause
            | CoreIpcRequest::Resume
            | CoreIpcRequest::ResetSession
            | CoreIpcRequest::UpdateCoexistence(_)
            | CoreIpcRequest::Browser(_)
            | CoreIpcRequest::BrowserCancel { .. }
            | CoreIpcRequest::Shutdown => CoreIpcResponse::Accepted,
            CoreIpcRequest::Submit { .. } => {
                self.submit_calls.fetch_add(1, Ordering::SeqCst);
                CoreIpcResponse::Accepted
            }
            // Building the whole workspace gives deskdive features, and requests,
            // that this crate builds without.
            #[allow(unreachable_patterns)]
            _ => CoreIpcResponse::Error {
                code: IpcErrorCode::InvalidRequest,
                message: "mock peer does not implement it".into(),
            },
        }
    }
}

fn legacy_png_frame(width: u32, height: u32) -> Vec<u8> {
    use image::ImageEncoder;
    let image = image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]));
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(image.as_raw(), width, height, image::ExtendedColorType::Rgba8)
        .expect("encode legacy png frame");
    out
}

async fn serve_mock_connection<S>(stream: &mut S, state: &MockState)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut length = [0u8; 4];
    if stream.read_exact(&mut length).await.is_err() {
        return;
    }
    let size = u32::from_be_bytes(length) as usize;
    let mut body = vec![0u8; size];
    if stream.read_exact(&mut body).await.is_err() {
        return;
    }
    let Ok(envelope) = rmp_serde::from_slice::<MockWireEnvelope>(&body) else {
        return;
    };
    let response = if envelope.protocol_version == IPC_PROTOCOL_VERSION {
        state.respond(&envelope.request)
    } else {
        CoreIpcResponse::Error {
            code: IpcErrorCode::ProtocolMismatch,
            message: "protocol version mismatch".into(),
        }
    };
    let Ok(encoded) = rmp_serde::to_vec_named(&response) else {
        return;
    };
    let mut frame = Vec::with_capacity(4 + encoded.len());
    frame.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
    frame.extend_from_slice(&encoded);
    let _ = stream.write_all(&frame).await;
    let _ = stream.flush().await;
}

#[cfg(unix)]
fn spawn_mock(endpoint: PathBuf, state: Arc<MockState>) {
    let listener = tokio::net::UnixListener::bind(&endpoint).expect("bind mock unix socket");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                serve_mock_connection(&mut stream, &state).await;
            });
        }
    });
}

#[cfg(windows)]
fn spawn_mock(endpoint: PathBuf, state: Arc<MockState>) {
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&endpoint)
        .expect("create mock named pipe");
    tokio::spawn(async move {
        loop {
            if server.connect().await.is_err() {
                break;
            }
            let Ok(next) = ServerOptions::new().create(&endpoint) else {
                break;
            };
            let mut connected = std::mem::replace(&mut server, next);
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                serve_mock_connection(&mut connected, &state).await;
            });
        }
    });
}

fn endpoint_for(name: &str) -> PathBuf {
    let unique = uuid::Uuid::new_v4().simple().to_string();
    if cfg!(windows) {
        return PathBuf::from(format!(r"\\.\pipe\cua-kiki-bridge-{name}-{unique}"));
    }
    // In a directory of its own, which the service makes private. A socket's path is
    // limited to about 100 bytes, most of which the temporary directory takes on macOS.
    let dir = std::env::temp_dir().join(format!("kiki-{}", &unique[..12]));
    std::fs::create_dir(&dir).expect("a directory for the socket");
    dir.join("s.sock")
}

#[cfg(unix)]
fn cleanup_endpoint(endpoint: &Path) {
    let _ = std::fs::remove_file(endpoint);
    let _ = std::fs::remove_dir(endpoint.parent().expect("the socket's directory"));
}

#[cfg(windows)]
fn cleanup_endpoint(_endpoint: &Path) {}

fn small_desktop() -> Arc<dyn DesktopBackend> {
    Arc::new(
        FakeDesktop::with_monitors(vec![MonitorInfo {
            id: "primary".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 48,
            },
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }])
        .expect("fake desktop"),
    )
}

async fn start_real_core(
    name: &str,
    execution_mode: ExecutionMode,
) -> (
    PathBuf,
    CoreDaemonServer,
    tokio::task::JoinHandle<std::io::Result<()>>,
    PathBuf,
) {
    let lock_root = std::env::temp_dir().join(format!("cua-kiki-ipc-lock-{name}-{}", uuid::Uuid::new_v4()));
    let config = CoreControlConfig {
        execution_mode,
        lock_root: Some(lock_root.clone()),
        ..CoreControlConfig::default()
    };
    let control = CoreControlHandle::start(config, small_desktop())
        .await
        .expect("start core control");
    let server = CoreDaemonServer::new(control, None);
    let endpoint = endpoint_for(name);
    let handle = spawn_core_ipc_server(endpoint.clone(), server.clone()).expect("spawn core ipc server");
    (endpoint, server, handle, lock_root)
}

#[tokio::test(flavor = "multi_thread")]
async fn ipc_backend_roundtrips_real_core_daemon_observation_submit_planned_and_stop() {
    let (endpoint, server, handle, lock_root) = start_real_core("real-standard", ExecutionMode::Standard).await;
    let backend = IpcBackend::new(
        CoreLocalIpcClient::new(endpoint.clone()),
        default_holder(),
        InputDomain::local_desktop(),
    );

    let snapshot: StatusSnapshot = backend.status().await.expect("status");
    assert_eq!(snapshot.session.state, SessionState::Ready);
    assert_eq!(snapshot.instance.protocol_version, IPC_PROTOCOL_VERSION);

    // Active observation decodes the real JPEG payload from CoreIpcResponse::Observation.
    let frame = backend.observe(CaptureRequest::default()).await.expect("observe");
    assert_eq!(frame.observation_id, 1);
    assert_eq!(frame.frame.dimensions(), (64, 48));

    // Ephemeral submission borrows a short lease, executes, and returns Executed receipt.
    let status = backend.status().await.expect("status after observe");
    let envelope = Envelope {
        session_id: status.session.session_id.clone(),
        generation_id: status.session.generation_id,
        seq: status.session.next_seq,
        command_id: "ipc-cmd-1".into(),
        observation_id: Some(frame.observation_id),
        scene_revision: status.session.scene_revision,
    };
    let outcome = backend
        .submit(
            None,
            envelope,
            CoreAction::Move {
                target: Target::Point(NormPoint { x: 0.5, y: 0.25 }),
            },
        )
        .await
        .expect("ephemeral submit");
    assert!(
        matches!(outcome, SubmitOutcome::Executed { observation_id, .. } if observation_id >= 1),
        "expected Executed receipt, got: {outcome:?}"
    );

    // Policy update and pause/preview/stop/resume flow through CoreLocalIpcClient.
    let policy = CoexistencePolicy {
        operation_mode: cua_contract::OperationMode::Foreground,
        ..CoexistencePolicy::default()
    };
    assert_eq!(backend.update_coexistence(policy).await.expect("coexist"), policy);

    let paused = backend.pause().await.expect("pause");
    assert_eq!(paused.state, SessionState::Paused);
    // Passive preview stays readable during Paused without advancing observation_id.
    let preview = backend
        .observe_preview(CaptureRequest::default())
        .await
        .expect("passive preview during pause");
    assert_eq!(preview.frame.dimensions(), (64, 48));

    let stopped = backend.stop().await.expect("stop");
    assert_eq!(stopped.state, SessionState::Terminated);
    let preview_after_stop = backend
        .observe_preview(CaptureRequest::default())
        .await
        .expect("passive preview after stop");
    assert_eq!(preview_after_stop.frame.dimensions(), (64, 48));

    let resumed = backend.resume().await.expect("resume");
    assert_eq!(resumed.state, SessionState::Ready);

    // Unsupported Form A surfaces in IPC mode stay explicit.
    for error in [
        backend.list_windows(String::new()).await.expect_err("windows"),
        backend.focus_window("0x1".into()).await.expect_err("focus"),
        backend.restore_window("0x1".into()).await.expect_err("restore"),
        backend.release_all_inputs().await.expect_err("release all"),
        backend.clipboard_get().await.expect_err("clipboard get"),
        backend.clipboard_set("x".into()).await.expect_err("clipboard set"),
    ] {
        assert!(
            matches!(error, BridgeError::Unsupported(_)),
            "unexpected error: {error}"
        );
    }

    // Bridge shutdown never tears down a shared resident daemon.
    backend.shutdown().await.expect("shutdown");
    assert_eq!(backend.status().await.expect("still alive").session.state, SessionState::Ready);

    server.cancellation_token().cancel();
    let _ = handle.await;
    cleanup_endpoint(&endpoint);
    let _ = std::fs::remove_dir_all(&lock_root);

    // DryRun core daemon returns CoreIpcResponse::Planned, mapped to SubmitOutcome::Accepted.
    let (dry_ep, dry_server, dry_handle, dry_lock_root) = start_real_core("real-dryrun", ExecutionMode::DryRun).await;
    let dry_backend = IpcBackend::new(
        CoreLocalIpcClient::new(dry_ep.clone()),
        default_holder(),
        InputDomain::local_desktop(),
    );
    let dry_status = dry_backend.status().await.expect("dry status");
    let dry_obs = dry_backend
        .observe(CaptureRequest::default())
        .await
        .expect("dry observe");
    let dry_env = Envelope {
        session_id: dry_status.session.session_id,
        generation_id: dry_status.session.generation_id,
        seq: dry_status.session.next_seq,
        command_id: "ipc-dry-1".into(),
        observation_id: Some(dry_obs.observation_id),
        scene_revision: dry_status.session.scene_revision,
    };
    let dry_outcome = dry_backend
        .submit(
            None,
            dry_env,
            CoreAction::Key {
                chord: vec!["Enter".into()],
            },
        )
        .await
        .expect("dry submit");
    assert_eq!(
        dry_outcome,
        SubmitOutcome::Accepted {
            observation_id: Some(dry_obs.observation_id)
        }
    );
    dry_server.cancellation_token().cancel();
    let _ = dry_handle.await;
    cleanup_endpoint(&dry_ep);
    let _ = std::fs::remove_dir_all(&dry_lock_root);
}

#[tokio::test(flavor = "multi_thread")]
async fn ipc_backend_roundtrips_observe_view_and_batch_receipt_against_real_core_daemon() {
    let (endpoint, server, handle, lock_root) = start_real_core("real-view-batch", ExecutionMode::Standard).await;
    let backend = IpcBackend::new(
        CoreLocalIpcClient::new(endpoint.clone()),
        default_holder(),
        InputDomain::local_desktop(),
    );

    // Fresh ObserveView over IPC publishes observation 1 with a real image payload.
    let (meta, image_bytes) = backend
        .observe_view(ObserveViewRequest::default())
        .await
        .expect("ipc observe_view");
    assert_eq!(meta.observation_id, 1);
    assert_eq!(meta.geometry.source_bounds, Rect { x: 0, y: 0, width: 64, height: 48 });
    assert_eq!(meta.derived_from_source, false);
    assert_eq!(meta.same_frame_zoom_available, true);
    let decoded = image::load_from_memory(&image_bytes)
        .expect("decode observe_view image")
        .to_rgba8();
    assert_eq!(decoded.dimensions(), (64, 48));

    // Same-frame zoom over IPC derives from observation 1 without advancing it.
    let derived_req = ObserveViewRequest {
        source_id: Some(1),
        roi: Some(Rect {
            x: 8,
            y: 8,
            width: 32,
            height: 24,
        }),
        ..ObserveViewRequest::default()
    };
    let (derived_meta, derived_bytes) = backend
        .observe_view(derived_req)
        .await
        .expect("ipc derived observe_view");
    assert_eq!(derived_meta.observation_id, 1);
    assert_eq!(derived_meta.derived_from_source, true);
    let derived_image = image::load_from_memory(&derived_bytes)
        .expect("decode derived image")
        .to_rgba8();
    assert_eq!(derived_image.dimensions(), (32, 24));

    // Unknown source observation ids surface CoreIpcResponse::Error{StaleBinding}.
    let stale = backend
        .observe_view(ObserveViewRequest {
            source_id: Some(999),
            ..ObserveViewRequest::default()
        })
        .await
        .expect_err("unknown source must be stale");
    assert!(matches!(stale, BridgeError::StaleBinding(_)), "unexpected error: {stale}");
    assert_eq!(stale.rpc_code(), -32005);
    assert_eq!(stale.kind(), "stale_binding");

    // Batch submission over IPC maps CoreIpcResponse::BatchSubmitted into a structured receipt.
    let status = backend.status().await.expect("status after views");
    assert!(status.capabilities.desktop_batch);
    assert!(status.capabilities.observe_view);
    assert_eq!(status.session.observation_id, Some(1));
    let envelope = Envelope {
        session_id: status.session.session_id.clone(),
        generation_id: status.session.generation_id,
        seq: status.session.next_seq,
        command_id: "ipc-batch-1".into(),
        observation_id: Some(1),
        scene_revision: status.session.scene_revision,
    };
    let outcome = backend
        .submit(
            None,
            envelope,
            CoreAction::Batch {
                steps: vec![
                    CoreAction::WaitMs(1),
                    CoreAction::Move {
                        target: Target::Point(NormPoint { x: 0.5, y: 0.25 }),
                    },
                ],
            },
        )
        .await
        .expect("ipc batch submit");
    match outcome {
        SubmitOutcome::Batch { receipt } => {
            assert_eq!(receipt.source_observation_id, 1);
            assert_eq!(receipt.items.len(), 2);
            for (index, item) in receipt.items.iter().enumerate() {
                assert_eq!(item.index, index);
                assert_eq!(item.outcome, StepOutcome::Executed, "unexpected item {index}: {item:?}");
                let step_receipt = item.receipt.as_ref().expect("execution receipt");
                assert_eq!(step_receipt.observation_id, 1);
            }
            assert_eq!(receipt.cleanup.attempted, false);
            assert!(receipt.held.buttons.is_empty());
        }
        other => panic!("expected Batch outcome, got {other:?}"),
    }

    server.cancellation_token().cancel();
    let _ = handle.await;
    cleanup_endpoint(&endpoint);
    let _ = std::fs::remove_dir_all(&lock_root);
}

async fn send_kiki_call<W, R>(
    writer: &mut W,
    lines: &mut tokio::io::Lines<R>,
    id: u64,
    method: &str,
    params: Value,
) -> Value
where
    W: AsyncWrite + Unpin,
    R: AsyncBufRead + Unpin,
{
    let mut line = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    }))
    .expect("encode request");
    line.push(b'\n');
    writer.write_all(&line).await.expect("write request");
    writer.flush().await.expect("flush request");
    let reply_line = tokio::time::timeout(std::time::Duration::from_secs(2), lines.next_line())
        .await
        .expect("reply within 2s")
        .expect("read reply")
        .expect("reply line present");
    serde_json::from_str::<Value>(&reply_line).expect("reply json")
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_daemon_without_observe_view_or_batch_falls_back_and_rejects_unsupported() {
    let endpoint = endpoint_for("legacy-caps");
    let state = MockState::legacy();
    spawn_mock(endpoint.clone(), Arc::clone(&state));
    let backend = IpcBackend::new(
        CoreLocalIpcClient::new(endpoint.clone()),
        default_holder(),
        InputDomain::local_desktop(),
    );
    let snapshot = backend.status().await.expect("legacy status");
    assert!(!snapshot.capabilities.observe_view);
    assert!(!snapshot.capabilities.desktop_batch);

    let (mut writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, client_reader) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(serve_kiki(
        Arc::new(backend),
        BufReader::new(server_reader),
        server_writer,
    ));
    let mut lines = BufReader::new(client_reader).lines();

    let ready_line = tokio::time::timeout(std::time::Duration::from_secs(1), lines.next_line())
        .await
        .expect("legacy ready within 1s")
        .expect("read legacy ready")
        .expect("legacy ready present");
    let ready: Value = serde_json::from_str(&ready_line).expect("legacy ready json");
    let expected_legacy_caps = json!(kiki_capabilities_for(
        cua_kiki_bridge::backend::BackendMode::Ipc,
        &cua_contract::ServiceCapabilities::default(),
    ));
    assert_eq!(ready["params"]["capabilities"], expected_legacy_caps);
    let caps = ready["params"]["capabilities"].as_array().expect("capabilities array");
    assert_eq!(caps.len(), 10);
    assert!(!caps.iter().any(|entry| entry == "executeBatch"));

    let status = send_kiki_call(&mut writer, &mut lines, 1, "status", json!({})).await;
    assert_eq!(status["result"]["capabilities"], expected_legacy_caps);
    assert_eq!(status["result"]["capabilities"].as_array().map(Vec::len), Some(10));

    // Ordinary capture without observe_view features cleanly falls back to the
    // legacy Observe request plus bridge-side crop/fit/encode.
    let capture = send_kiki_call(
        &mut writer,
        &mut lines,
        2,
        "capture",
        json!({
            "originX": 0, "originY": 0, "targetW": 32, "targetH": 24,
            "maxWidth": 32, "maxHeight": 24, "format": "png", "overlay": "none",
        }),
    )
    .await;
    assert!(capture.get("error").is_none(), "legacy capture failed: {capture}");
    let shot = &capture["result"];
    assert_eq!(shot["observationId"], 7);
    assert_eq!(shot["imageSize"], json!({"width": 32, "height": 24}));
    assert_eq!(shot["derivedFromSource"], false);
    assert_eq!(shot["sameFrameZoomAvailable"], false);
    assert_eq!(
        shot["geometry"]["source_bounds"],
        json!({"x": 0, "y": 0, "width": 64, "height": 48})
    );
    assert_eq!(
        shot["geometry"]["roi"],
        json!({"x": 0, "y": 0, "width": 32, "height": 24})
    );
    let decoded = image::load_from_memory(
        &STANDARD
            .decode(shot["imageBase64"].as_str().expect("legacy image base64"))
            .expect("decode legacy base64"),
    )
    .expect("decode legacy png")
    .to_rgba8();
    assert_eq!(decoded.dimensions(), (32, 24));
    assert_eq!(state.observed.load(Ordering::SeqCst), 1);
    assert_eq!(state.observe_view_calls.load(Ordering::SeqCst), 0);

    // Same-frame zoom (sourceObservationId) is explicitly unsupported.
    let zoom = send_kiki_call(&mut writer, &mut lines, 3, "capture", json!({"sourceObservationId": 7})).await;
    assert_eq!(zoom["error"]["code"], -32004, "{zoom}");
    assert_eq!(zoom["error"]["data"]["code"], "unsupported", "{zoom}");
    assert!(
        zoom["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("observe_view")),
        "{zoom}"
    );

    // Accessibility requests are explicitly unsupported as well.
    let accessibility =
        send_kiki_call(&mut writer, &mut lines, 4, "capture", json!({"includeAccessibility": true})).await;
    assert_eq!(accessibility["error"]["code"], -32004, "{accessibility}");
    assert!(
        accessibility["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("observe_view")),
        "{accessibility}"
    );

    // executeBatch requires desktop_batch; legacy daemons reject before any
    // capture or submission.
    let batch = send_kiki_call(
        &mut writer,
        &mut lines,
        5,
        "executeBatch",
        json!({
            "sourceObservationId": 7,
            "coordinateMode": "target_pixels",
            "steps": [{"kind": "move", "x": 10, "y": 10}],
        }),
    )
    .await;
    assert_eq!(batch["error"]["code"], -32004, "{batch}");
    assert_eq!(batch["error"]["data"]["code"], "unsupported", "{batch}");
    assert!(
        batch["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("desktop_batch")),
        "{batch}"
    );
    assert_eq!(state.observed.load(Ordering::SeqCst), 1);
    assert_eq!(state.observe_view_calls.load(Ordering::SeqCst), 0);
    assert_eq!(state.submit_calls.load(Ordering::SeqCst), 0);

    let shutdown = send_kiki_call(&mut writer, &mut lines, 6, "shutdown", json!({})).await;
    assert!(shutdown.get("error").is_none(), "{shutdown}");
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("legacy server exits");
    cleanup_endpoint(&endpoint);
}

#[tokio::test(flavor = "multi_thread")]
async fn ipc_backend_distinguishes_protocol_mismatch_from_connection_refused() {
    // Peer answers with an explicit protocol-mismatch error.
    let mismatch_endpoint = endpoint_for("mismatch");
    let state = MockState::new(true, IPC_PROTOCOL_VERSION);
    spawn_mock(mismatch_endpoint.clone(), Arc::clone(&state));
    let backend = IpcBackend::new(
        CoreLocalIpcClient::new(mismatch_endpoint.clone()),
        default_holder(),
        InputDomain::local_desktop(),
    );
    let error = backend.status().await.expect_err("backend mismatch must fail");
    assert!(
        matches!(error, BridgeError::ProtocolMismatch(_)),
        "unexpected error: {error}"
    );
    assert_eq!(error.rpc_code(), -32005);
    assert_eq!(error.kind(), "protocol_mismatch");
    cleanup_endpoint(&mismatch_endpoint);

    // Peer reports an older protocol version inside a Status response.
    let old_endpoint = endpoint_for("old-proto");
    let state = MockState::new(false, IPC_PROTOCOL_VERSION - 1);
    spawn_mock(old_endpoint.clone(), Arc::clone(&state));
    let backend = IpcBackend::new(
        CoreLocalIpcClient::new(old_endpoint.clone()),
        default_holder(),
        InputDomain::local_desktop(),
    );
    let error = backend.status().await.expect_err("old peer must fail");
    assert!(
        matches!(&error, BridgeError::ProtocolMismatch(message) if message.contains("protocol")),
        "unexpected error: {error}"
    );
    cleanup_endpoint(&old_endpoint);

    // Absent endpoint is a connection refusal, not a protocol mismatch.
    let missing_endpoint = endpoint_for("absent");
    let backend = IpcBackend::new(
        CoreLocalIpcClient::new(missing_endpoint),
        default_holder(),
        InputDomain::local_desktop(),
    );
    let error = backend.status().await.expect_err("absent endpoint must fail");
    assert!(
        matches!(error, BridgeError::ConnectionRefused(_)),
        "unexpected error: {error}"
    );
    assert_eq!(error.rpc_code(), -32006);
    assert_eq!(error.kind(), "connection_refused");
}

#[tokio::test(flavor = "multi_thread")]
async fn ipc_mode_ready_and_status_only_advertise_supported_capabilities() {
    let (endpoint, server, handle, lock_root) = start_real_core("capabilities", ExecutionMode::Standard).await;
    let backend = IpcBackend::new(
        CoreLocalIpcClient::new(endpoint.clone()),
        default_holder(),
        InputDomain::local_desktop(),
    );
    let (mut writer, server_reader) = tokio::io::duplex(64 * 1024);
    let (server_writer, client_reader) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(serve_kiki(
        Arc::new(backend),
        BufReader::new(server_reader),
        server_writer,
    ));
    let mut lines = BufReader::new(client_reader).lines();

    let ready_line = tokio::time::timeout(std::time::Duration::from_secs(1), lines.next_line())
        .await
        .expect("ready line within 1s")
        .expect("read ready")
        .expect("ready line present");
    let ready: Value = serde_json::from_str(&ready_line).expect("ready json");
    let expected_caps = json!(kiki_capabilities_for(
        cua_kiki_bridge::backend::BackendMode::Ipc,
        &cua_contract::ServiceCapabilities {
            ego_v1: false,
            desktop_batch: true,
            observe_view: true,
        },
    ));
    assert_eq!(ready["params"]["capabilities"], expected_caps);
    assert_eq!(ready["params"]["capabilities"].as_array().map(Vec::len), Some(11));

    writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"status\",\"params\":{}}\n")
        .await
        .expect("write status");
    writer.flush().await.expect("flush status");
    let status_line = tokio::time::timeout(std::time::Duration::from_secs(1), lines.next_line())
        .await
        .expect("status within 1s")
        .expect("read status")
        .expect("status line present");
    let status: Value = serde_json::from_str(&status_line).expect("status json");
    assert_eq!(status["id"], 1);
    assert_eq!(status["result"]["mode"], "ipc");
    assert_eq!(status["result"]["capabilities"], expected_caps);
    for unsupported in [
        "windows_list",
        "windows_focus",
        "som",
        "clipboard",
        "window_capture",
        "windows_restore",
    ] {
        let capabilities = ready["params"]["capabilities"].as_array().expect("capabilities array");
        assert!(!capabilities.iter().any(|entry| entry == unsupported));
    }

    drop(writer);
    drop(lines);
    tokio::time::timeout(std::time::Duration::from_secs(1), task)
        .await
        .expect("serve_kiki must finish after stdin closes")
        .expect("serve_kiki task")
        .expect("serve_kiki result");
    server.cancellation_token().cancel();
    let _ = handle.await;
    cleanup_endpoint(&endpoint);
    let _ = std::fs::remove_dir_all(&lock_root);
}
