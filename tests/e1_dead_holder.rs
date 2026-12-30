//! E1 lease dead-holder reclaim verification over real IPC transports.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use divekit_contract::{
    CaptureRequest, ClientIdentity, ControlStatus, CoreAction, CoreIpcRequest, CoreIpcResponse,
    Envelope, GrantOwner, InputDomain, IpcErrorCode, LeaseToken, MouseButton, NormPoint, SessionState, Target,
};
use divekit_desktop::{CoreDaemonServer, spawn_core_ipc_server};
use kiki_dive_runtime::{
    control::{CoreControlConfig, CoreControlHandle},
    daemon::CoreLocalIpcClient,
    desktop::{
        Capabilities, DesktopBackend, DesktopError, FakeDesktop, InputEvent, InputKind, Observation, Primitive,
        Receipt,
    },
};
use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
#[cfg(windows)]
use uuid::Uuid;

fn unique_endpoint(tag: &str, dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let _ = dir;
        PathBuf::from(format!(r"\\.\pipe\e1-dead-holder-{tag}-{}", Uuid::new_v4()))
    }
    #[cfg(unix)]
    {
        // The server makes the socket's directory private, which macOS refuses
        // for the user's temporary directory itself.
        dir.join(tag)
    }
}

/// Test desktop wrapping `FakeDesktop` so held-input release can be gated and
/// counted without touching real input devices.
struct GatedReleaseDesktop {
    inner: FakeDesktop,
    gate: Arc<Semaphore>,
    block_next_release: AtomicBool,
    release_calls: AtomicUsize,
}

impl GatedReleaseDesktop {
    fn new(inner: FakeDesktop) -> Self {
        Self {
            inner,
            gate: Arc::new(Semaphore::new(0)),
            block_next_release: AtomicBool::new(false),
            release_calls: AtomicUsize::new(0),
        }
    }

    fn block_next_release(&self) {
        self.block_next_release.store(true, Ordering::SeqCst);
    }

    fn open_gate(&self) {
        self.gate.add_permits(1);
    }

    fn release_calls(&self) -> usize {
        self.release_calls.load(Ordering::SeqCst)
    }
}

impl DesktopBackend for GatedReleaseDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.inner.observe(request)
    }

    fn observe_passive(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.inner.observe_passive(request)
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.inner.apply(observation_id, primitive, token)
    }

    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: kiki_dive_runtime::control::ActionPacing,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.inner.apply_paced(observation_id, primitive, pacing, token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        let inner = self.inner.clone();
        let gate = self.gate.clone();
        let blocked = self.block_next_release.swap(false, Ordering::SeqCst);
        self.release_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if blocked {
                let permit = gate
                    .acquire()
                    .await
                    .map_err(|e| DesktopError::Backend(e.to_string()))?;
                drop(permit);
            }
            inner.release_all_inputs().await
        })
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn held_inputs(&self) -> divekit_contract::HeldInputs {
        self.inner.held_inputs()
    }
}

struct ChildGuard(Child);

impl ChildGuard {
    fn kill_and_wait(&mut self) -> std::process::ExitStatus {
        let _ = self.0.kill();
        self.0.wait().expect("wait child")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_child(endpoint: &Path, ready_file: &Path, ttl_ms: Option<u64>) -> ChildGuard {
    let exe = env::current_exe().expect("current test executable");
    let mut cmd = Command::new(exe);
    cmd.args(["--ignored", "--exact", "e1_dead_holder_child_entrypoint", "--nocapture"])
        .env("DESKDIVE_E1_DEAD_CHILD", "1")
        .env("DESKDIVE_E1_ENDPOINT", endpoint)
        .env("DESKDIVE_E1_READY_FILE", ready_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(ttl) = ttl_ms {
        cmd.env("DESKDIVE_E1_CHILD_TTL_MS", ttl.to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    ChildGuard(cmd.spawn().expect("spawn child holder process"))
}

#[derive(Debug, Serialize, Deserialize)]
struct ReadyMarker {
    pid: u32,
    status: ControlStatus,
    lease: LeaseToken,
    envelope: Envelope,
    observation_id: u64,
}

async fn wait_ready(child: &mut ChildGuard, ready_file: &Path) -> ReadyMarker {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(text) = fs::read_to_string(ready_file)
            && let Ok(marker) = serde_json::from_str::<ReadyMarker>(&text)
        {
            return marker;
        }
        if let Some(status) = child.0.try_wait().expect("poll child") {
            panic!("child exited before ready: {status}");
        }
        assert!(Instant::now() < deadline, "child did not become ready in time");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

struct ScenarioServer {
    endpoint: PathBuf,
    desktop: Arc<GatedReleaseDesktop>,
    fake: FakeDesktop,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
    dir: tempfile::TempDir,
}

impl ScenarioServer {
    async fn shutdown(self) {
        self.cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

async fn start_form_a() -> ScenarioServer {
    let dir = tempfile::tempdir().expect("tempdir");
    let fake = FakeDesktop::new();
    let desktop = Arc::new(GatedReleaseDesktop::new(fake.clone()));
    let config = CoreControlConfig {
        lock_root: Some(dir.path().to_path_buf()),
        ..CoreControlConfig::default()
    };
    let control = CoreControlHandle::start(config, desktop.clone())
        .await
        .expect("start Form A control");
    let server = CoreDaemonServer::new(control, None);
    let cancel = server.cancellation_token();
    let endpoint = unique_endpoint("a", dir.path());
    let task = spawn_core_ipc_server(&endpoint, server).expect("spawn Form A IPC");
    ScenarioServer {
        endpoint,
        desktop,
        fake,
        cancel,
        task,
        dir,
    }
}

#[cfg(feature = "byok")]
async fn start_form_b() -> ScenarioServer {
    use kiki_dive_runtime::{
        config::AppConfig,
        control::{ControlConfig, ControlHandle, ControlRuntime, desktop_ops::DesktopDirectHostMode},
        daemon::{DaemonServer, spawn_ipc_server},
        models::routing::build_models,
        overlay::FakeOverlay,
        telemetry::JsonlLedger,
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let fake = FakeDesktop::new();
    let desktop = Arc::new(GatedReleaseDesktop::new(fake.clone()));
    let overlay = Arc::new(FakeOverlay::new());
    let models = build_models(&Default::default()).expect("models");
    let control = ControlHandle::start_with_runtime_and_direct_mode(
        ControlConfig::default(),
        desktop.clone(),
        overlay.clone(),
        None,
        models,
        ControlRuntime::default(),
        DesktopDirectHostMode::Backend,
    )
    .await
    .expect("start Form B control");
    let server = DaemonServer::new(
        control,
        overlay,
        dir.path().join("config.toml"),
        &AppConfig::default(),
        JsonlLedger::new(dir.path().join("ledger")).expect("ledger"),
    )
    .expect("daemon server");
    let endpoint = unique_endpoint("b", dir.path());
    let cancel = server.cancellation_token();
    let task = spawn_ipc_server(&endpoint, server).expect("spawn Form B IPC");
    ScenarioServer {
        endpoint,
        desktop,
        fake,
        cancel,
        task,
        dir,
    }
}

fn envelope(status: &ControlStatus, seq: u64, command_id: &str, observation_id: Option<u64>) -> Envelope {
    Envelope {
        session_id: status.session_id.clone(),
        generation_id: status.generation_id,
        seq,
        command_id: command_id.into(),
        observation_id,
        scene_revision: status.scene_revision,
    }
}

async fn status_session(client: &CoreLocalIpcClient) -> ControlStatus {
    match client.request(CoreIpcRequest::Status).await.expect("status") {
        CoreIpcResponse::Status { session, .. } => session,
        other => panic!("expected Status, got {other:?}"),
    }
}

async fn acquire(client: &CoreLocalIpcClient, holder: &ClientIdentity) -> CoreIpcResponse {
    client
        .request(CoreIpcRequest::AcquireLease {
            holder: holder.clone(),
            domain: InputDomain::local_desktop(),
            ttl_ms: None,
        })
        .await
        .expect("acquire lease reply")
}

fn assert_cleanup_pending(response: &CoreIpcResponse) {
    match response {
        CoreIpcResponse::Error { code, message } => {
            assert_eq!(*code, IpcErrorCode::ControlUnavailable, "message: {message}");
            assert!(
                message.to_lowercase().contains("cleanup pending"),
                "message: {message}"
            );
        }
        other => panic!("expected cleanup-pending rejection, got {other:?}"),
    }
}

fn assert_lease_invalid(response: &CoreIpcResponse, context: &str) {
    assert!(
        matches!(
            response,
            CoreIpcResponse::Error {
                code: IpcErrorCode::LeaseInvalid,
                ..
            }
        ),
        "{context}: got {response:?}"
    );
}

async fn assert_held_released(
    server: &ScenarioServer,
    events: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
) {
    assert!(
        server.fake.held_buttons().is_empty(),
        "held buttons after reclaim: {:?}",
        server.fake.held_buttons()
    );
    assert!(
        server.fake.held_keys().is_empty(),
        "held keys after reclaim: {:?}",
        server.fake.held_keys()
    );
    assert!(server.desktop.release_calls() >= 1);

    let mut released_button = false;
    let mut released_key = false;
    while let Ok(Some(Ok(event))) = tokio::time::timeout(Duration::from_millis(100), events.next()).await {
        match event.kind {
            InputKind::Button {
                button: MouseButton::Left,
                pressed: false,
                ..
            } => released_button = true,
            InputKind::Key {
                ref key,
                pressed: false,
            } if key == "Shift" => released_key = true,
            _ => {}
        }
    }
    assert!(released_button, "missing synthetic Left button release event");
    assert!(released_key, "missing synthetic Shift key release event");
}

#[derive(Clone, Copy)]
enum ReclaimProbe {
    /// The first request after holder death is `AcquireLease`.
    AcquireFirst,
    /// The first request after holder death is a stale `Submit`.
    #[cfg(feature = "byok")]
    StaleSubmitFirst,
}

async fn run_scenario(server: ScenarioServer, probe: ReclaimProbe, gated: bool) {
    let client = CoreLocalIpcClient::new(&server.endpoint).with_timeout(Duration::from_secs(10));
    let mut events = server.fake.events();
    if gated {
        server.desktop.block_next_release();
    }
    let ready_file = server.dir.path().join("holder.ready");
    let mut child = spawn_child(&server.endpoint, &ready_file, None);
    let marker = wait_ready(&mut child, &ready_file).await;

    assert_eq!(marker.pid, child.0.id(), "ready marker reports the child PID");
    assert_eq!(
        marker.lease.holder.pid,
        Some(i32::MAX as u32),
        "child self-reported a nonexistent PID to prove the OS peer PID is used"
    );
    assert_eq!(marker.lease.ttl_ms, None);
    assert_eq!(server.fake.held_buttons(), vec![MouseButton::Left]);
    assert_eq!(server.fake.held_keys(), vec!["Shift".to_owned()]);

    let contender = ClientIdentity::new("e1-contender", GrantOwner::Cli, None);
    assert_eq!(
        acquire(&client, &contender).await,
        CoreIpcResponse::Busy { owner: GrantOwner::Cli }
    );

    let exit = child.kill_and_wait();
    assert!(
        !exit.success(),
        "terminated holder should not report a success exit: {exit}"
    );

    let new_lease = if gated {
        assert_cleanup_pending(&acquire(&client, &contender).await);
        assert_eq!(
            server.fake.held_buttons(),
            vec![MouseButton::Left],
            "held inputs must stay held while cleanup is gated"
        );
        let current = status_session(&client).await;
        let stale = client
            .request(CoreIpcRequest::Submit {
                lease: marker.lease.clone(),
                envelope: envelope(&current, current.next_seq, "cleanup-gated-submit", Some(marker.observation_id)),
                action: CoreAction::Inspect { target: None },
            })
            .await
            .expect("stale submit while cleanup pending");
        assert_cleanup_pending(&stale);
        assert_cleanup_pending(&acquire(&client, &contender).await);
        assert_eq!(
            server.fake.held_buttons(),
            vec![MouseButton::Left],
            "no new lease may take over before held inputs are released"
        );
        server.desktop.open_gate();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let reply = acquire(&client, &contender).await;
            match reply {
                CoreIpcResponse::LeaseGranted(token) => break token,
                response => {
                    assert_cleanup_pending(&response);
                    assert!(
                        Instant::now() < deadline,
                        "cleanup did not finish after gate opened: {response:?}"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    } else {
        match probe {
            ReclaimProbe::AcquireFirst => match acquire(&client, &contender).await {
                CoreIpcResponse::LeaseGranted(token) => token,
                other => panic!("first request after holder death must grant a new lease, got {other:?}"),
            },
            #[cfg(feature = "byok")]
            ReclaimProbe::StaleSubmitFirst => {
                let stale = client
                    .request(CoreIpcRequest::Submit {
                        lease: marker.lease.clone(),
                        envelope: marker.envelope.clone(),
                        action: CoreAction::Inspect { target: None },
                    })
                    .await
                    .expect("stale submit reply");
                assert_lease_invalid(&stale, "stale submit after holder death must be rejected");
                match acquire(&client, &contender).await {
                    CoreIpcResponse::LeaseGranted(token) => token,
                    other => panic!("expected LeaseGranted after stale submit, got {other:?}"),
                }
            }
        }
    };

    assert_ne!(new_lease.lease_id, marker.lease.lease_id);
    assert_eq!(new_lease.service_instance_id, marker.lease.service_instance_id);
    assert_eq!(new_lease.epoch, marker.lease.epoch);
    assert_eq!(new_lease.holder, contender);
    assert_eq!(new_lease.ttl_ms, None);

    assert_held_released(&server, &mut events).await;

    let current = status_session(&client).await;
    assert_eq!(current.state, SessionState::Ready);
    assert_eq!(current.grant_owner, Some(GrantOwner::Cli));
    assert_eq!(current.session_id, marker.status.session_id);
    assert_eq!(current.generation_id, marker.status.generation_id + 1);

    let old_again = client
        .request(CoreIpcRequest::Submit {
            lease: marker.lease.clone(),
            envelope: envelope(&current, current.next_seq, "old-token-after-takeover", None),
            action: CoreAction::Inspect { target: None },
        })
        .await
        .expect("old token reply");
    assert_lease_invalid(&old_again, "old token must stay invalid after takeover");

    let observation_id = match client
        .request(CoreIpcRequest::Observe(CaptureRequest::default()))
        .await
        .expect("observe")
    {
        CoreIpcResponse::Observation { observation_id, .. } => observation_id,
        other => panic!("expected Observation, got {other:?}"),
    };
    let submitted = client
        .request(CoreIpcRequest::Submit {
            lease: new_lease,
            envelope: envelope(&current, current.next_seq, "new-lease-move", Some(observation_id)),
            action: CoreAction::Move {
                target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            },
        })
        .await
        .expect("submit with new lease");
    assert!(
        matches!(submitted, CoreIpcResponse::Submitted { .. }),
        "new lease submit failed: {submitted:?}"
    );
    assert!(
        server
            .fake
            .recorded()
            .iter()
            .any(|p| matches!(p, Primitive::Move { .. })),
        "new lease action did not reach test desktop"
    );

    server.shutdown().await;
}

async fn run_stop_preserved(server: ScenarioServer) {
    let client = CoreLocalIpcClient::new(&server.endpoint).with_timeout(Duration::from_secs(10));
    let ready_file = server.dir.path().join("holder-stop.ready");
    let mut child = spawn_child(&server.endpoint, &ready_file, None);
    let _marker = wait_ready(&mut child, &ready_file).await;

    let stopped = client.request(CoreIpcRequest::Stop).await.expect("stop reply");
    assert!(
        matches!(stopped, CoreIpcResponse::Stopped(_)),
        "expected Stopped, got {stopped:?}"
    );
    let _exit = child.kill_and_wait();

    let resp = acquire(&client, &ClientIdentity::new("e1-contender-stop", GrantOwner::Cli, None)).await;
    assert!(
        matches!(
            resp,
            CoreIpcResponse::Error {
                code: IpcErrorCode::Blocked,
                ..
            }
        ),
        "emergency stop must stay Blocked, got {resp:?}"
    );
    let status = status_session(&client).await;
    assert_eq!(status.state, SessionState::Terminated);
    assert_eq!(status.grant_owner, None);
    server.shutdown().await;
}

const EXPIRED_HOLDER_TTL_MS: u64 = 1_000;

async fn run_expired_dead_holder(server: ScenarioServer) {
    let client = CoreLocalIpcClient::new(&server.endpoint).with_timeout(Duration::from_secs(10));
    let mut events = server.fake.events();
    let ready_file = server.dir.path().join("holder-expired.ready");
    let mut child = spawn_child(&server.endpoint, &ready_file, Some(EXPIRED_HOLDER_TTL_MS));
    let marker = wait_ready(&mut child, &ready_file).await;
    let ready_at = Instant::now();

    assert_eq!(marker.pid, child.0.id());
    assert_eq!(marker.lease.ttl_ms, Some(EXPIRED_HOLDER_TTL_MS));
    assert_eq!(marker.lease.holder.pid, Some(i32::MAX as u32));
    assert_eq!(server.fake.held_buttons(), vec![MouseButton::Left]);
    assert_eq!(server.fake.held_keys(), vec!["Shift".to_owned()]);

    let contender = ClientIdentity::new("e1-contender-expired", GrantOwner::Cli, None);
    assert_eq!(
        acquire(&client, &contender).await,
        CoreIpcResponse::Busy { owner: GrantOwner::Cli }
    );
    let exit = child.kill_and_wait();
    assert!(
        !exit.success(),
        "terminated holder should not report a success exit: {exit}"
    );

    // After the holder dies, send no requests: the lease TTL naturally expires
    // and the server must release residual held inputs on its own timer path.
    let deadline = ready_at + Duration::from_millis(EXPIRED_HOLDER_TTL_MS) + Duration::from_secs(3);
    loop {
        if server.fake.held_buttons().is_empty() && server.fake.held_keys().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "held inputs were not released after the dead holder lease naturally expired"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_held_released(&server, &mut events).await;

    let expired_submit = client
        .request(CoreIpcRequest::Submit {
            lease: marker.lease.clone(),
            envelope: marker.envelope.clone(),
            action: CoreAction::Inspect { target: None },
        })
        .await
        .expect("expired holder submit reply");
    assert!(
        matches!(
            expired_submit,
            CoreIpcResponse::Error {
                code: IpcErrorCode::LeaseExpired,
                ..
            }
        ),
        "expired dead holder token must stay LeaseExpired, got {expired_submit:?}"
    );

    let new_lease = match acquire(&client, &contender).await {
        CoreIpcResponse::LeaseGranted(token) => token,
        other => panic!("new lease must take over after expiry cleanup, got {other:?}"),
    };
    assert_ne!(new_lease.lease_id, marker.lease.lease_id);
    assert_eq!(new_lease.service_instance_id, marker.lease.service_instance_id);
    assert_eq!(new_lease.epoch, marker.lease.epoch);
    assert_eq!(new_lease.holder, contender);
    assert_eq!(new_lease.ttl_ms, None);

    let current = status_session(&client).await;
    assert_eq!(current.state, SessionState::Ready);
    assert_eq!(current.grant_owner, Some(GrantOwner::Cli));
    assert_eq!(current.session_id, marker.status.session_id);
    assert_eq!(current.generation_id, marker.status.generation_id);

    let old_again = client
        .request(CoreIpcRequest::Submit {
            lease: marker.lease.clone(),
            envelope: envelope(&current, current.next_seq, "expired-token-after-takeover", None),
            action: CoreAction::Inspect { target: None },
        })
        .await
        .expect("expired token after takeover reply");
    assert_lease_invalid(&old_again, "expired dead holder token must stay stale after takeover");

    let observation_id = match client
        .request(CoreIpcRequest::Observe(CaptureRequest::default()))
        .await
        .expect("observe")
    {
        CoreIpcResponse::Observation { observation_id, .. } => observation_id,
        other => panic!("expected Observation, got {other:?}"),
    };
    let submitted = client
        .request(CoreIpcRequest::Submit {
            lease: new_lease,
            envelope: envelope(&current, current.next_seq, "expired-takeover-move", Some(observation_id)),
            action: CoreAction::Move {
                target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            },
        })
        .await
        .expect("submit with takeover lease");
    assert!(
        matches!(submitted, CoreIpcResponse::Submitted { .. }),
        "takeover lease submit failed: {submitted:?}"
    );
    assert!(
        server
            .fake
            .recorded()
            .iter()
            .any(|p| matches!(p, Primitive::Move { .. })),
        "takeover lease action did not reach test desktop"
    );

    server.shutdown().await;
}

#[ignore = "child process entrypoint spawned by the dead-holder scenarios"]
#[tokio::test]
async fn e1_dead_holder_child_entrypoint() {
    assert!(
        env::var("DESKDIVE_E1_DEAD_CHILD").is_ok(),
        "child entrypoint only runs when spawned by the parent scenario"
    );
    let endpoint = PathBuf::from(env::var("DESKDIVE_E1_ENDPOINT").expect("endpoint"));
    let ready_file = PathBuf::from(env::var("DESKDIVE_E1_READY_FILE").expect("ready file"));
    let client = CoreLocalIpcClient::new(&endpoint).with_timeout(Duration::from_secs(10));
    let status = status_session(&client).await;
    let holder = ClientIdentity::new("e1-dead-holder", GrantOwner::Cli, Some(i32::MAX as u32));
    let ttl_ms = env::var("DESKDIVE_E1_CHILD_TTL_MS")
        .ok()
        .map(|value| value.parse::<u64>().expect("child TTL"));
    let lease = match client
        .request(CoreIpcRequest::AcquireLease {
            holder,
            domain: InputDomain::local_desktop(),
            ttl_ms,
        })
        .await
        .expect("child acquire lease")
    {
        CoreIpcResponse::LeaseGranted(token) => token,
        other => panic!("child expected LeaseGranted, got {other:?}"),
    };
    let observation_id = match client
        .request(CoreIpcRequest::Observe(CaptureRequest::default()))
        .await
        .expect("child observe")
    {
        CoreIpcResponse::Observation { observation_id, .. } => observation_id,
        other => panic!("child expected Observation, got {other:?}"),
    };
    let submit = |seq: u64, command_id: &str, action| {
        let client = client.clone();
        let lease = lease.clone();
        let envelope = envelope(&status, seq, command_id, Some(observation_id));
        async move {
            match client
                .request(CoreIpcRequest::Submit {
                    lease,
                    envelope,
                    action,
                })
                .await
                .expect("child submit")
            {
                CoreIpcResponse::Submitted { .. } => {}
                other => panic!("child submit expected Submitted, got {other:?}"),
            }
        }
    };
    submit(
        status.next_seq,
        "child-mousedown",
        CoreAction::MouseDown {
            target: Some(Target::Point(NormPoint { x: 0.25, y: 0.25 })),
            button: MouseButton::Left,
        },
    )
    .await;
    submit(
        status.next_seq + 1,
        "child-keydown",
        CoreAction::KeyDown { key: "Shift".into() },
    )
    .await;
    let latest = status_session(&client).await;
    let marker = ReadyMarker {
        pid: std::process::id(),
        status: latest.clone(),
        lease,
        envelope: envelope(&latest, latest.next_seq, "dead-holder-stale-submit", Some(observation_id)),
        observation_id,
    };
    let tmp = ready_file.with_extension("tmp");
    fs::write(&tmp, serde_json::to_string(&marker).expect("serialize ready marker")).expect("write child ready marker");
    fs::rename(&tmp, &ready_file).expect("publish child ready marker");
    std::future::pending::<()>().await;
}

#[tokio::test]
async fn form_a_dead_ipc_holder_reclaimed_and_held_inputs_released() {
    let server = start_form_a().await;
    run_scenario(server, ReclaimProbe::AcquireFirst, false).await;
}

#[tokio::test]
async fn form_a_dead_reclaim_waits_for_pending_cleanup() {
    let server = start_form_a().await;
    run_scenario(server, ReclaimProbe::AcquireFirst, true).await;
}

#[tokio::test]
async fn form_a_emergency_stop_is_not_downgraded_by_dead_holder_request() {
    let server = start_form_a().await;
    run_stop_preserved(server).await;
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn form_b_dead_ipc_holder_reclaimed_and_held_inputs_released() {
    let server = start_form_b().await;
    run_scenario(server, ReclaimProbe::StaleSubmitFirst, false).await;
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn form_b_dead_reclaim_waits_for_pending_cleanup() {
    let server = start_form_b().await;
    run_scenario(server, ReclaimProbe::AcquireFirst, true).await;
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn form_b_emergency_stop_is_not_downgraded_by_dead_holder_request() {
    let server = start_form_b().await;
    run_stop_preserved(server).await;
}

#[tokio::test]
async fn form_a_expired_dead_holder_lease_releases_held_inputs_before_takeover() {
    let server = start_form_a().await;
    run_expired_dead_holder(server).await;
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn form_b_expired_dead_holder_lease_releases_held_inputs_before_takeover() {
    let server = start_form_b().await;
    run_expired_dead_holder(server).await;
}
