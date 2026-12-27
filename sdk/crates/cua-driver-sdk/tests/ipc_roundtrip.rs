// Integration test: real Named Pipe (Windows) / Unix-domain socket loopback
// mock E1 service + the public SDK/observer surface. No production code in the
// SDK opens a listener; the mock server lives only in this test crate.
#![allow(clippy::unwrap_used, clippy::clone_on_ref_ptr)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cua_contract::{
    CoexistencePolicy, ControlStatus, CoreAction, CoreIpcRequest, CoreIpcResponse, Envelope, ExecutionEpoch, GrantId,
    GrantOwner, IPC_PROTOCOL_VERSION, InstanceMetadata, IpcWireEnvelope, LeaseToken, SessionState,
};
use cua_driver_sdk::{
    CuaDriver, DriverActivityEvent, DriverActivityKind, DriverActivityObserver, DriverError, DriverOptions,
    SessionPermissionMode, TrustedSessionOptions,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

#[derive(Debug, Clone)]
struct RecordedRequest {
    prefix_bytes: [u8; 4],
    payload_len: usize,
    envelope: IpcWireEnvelope<CoreIpcRequest>,
    reencoded_matches: bool,
}

struct MockState {
    requests: Mutex<Vec<RecordedRequest>>,
    next_lease_id: AtomicU64,
}

impl MockState {
    fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            next_lease_id: AtomicU64::new(0),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn respond(request: &CoreIpcRequest, state: &MockState) -> CoreIpcResponse {
    match request {
        CoreIpcRequest::Status => CoreIpcResponse::Status {
            session: ControlStatus {
                state: SessionState::Ready,
                session_id: "stub-session".to_owned(),
                generation_id: 1,
                scene_revision: 0,
                observation_id: None,
                next_seq: 0,
                review_id: None,
                execution_epoch: ExecutionEpoch(1),
                grant_owner: None,
            },
            coexistence: CoexistencePolicy::default(),
            instance: InstanceMetadata {
                pid: std::process::id(),
                nonce: Uuid::from_u128(0xaaaa_bbbb_cccc_dddd_eeee_ffff_0000_1111),
                protocol_version: IPC_PROTOCOL_VERSION,
            },
            capabilities: cua_contract::ServiceCapabilities::default(),
            route: None,
        },
        CoreIpcRequest::Observe(_) | CoreIpcRequest::ObserveView(_) => CoreIpcResponse::Accepted,
        CoreIpcRequest::AcquireLease { holder, domain, ttl_ms } => {
            let lease_id = state.next_lease_id.fetch_add(1, Ordering::SeqCst) + 1;
            CoreIpcResponse::LeaseGranted(LeaseToken {
                lease_id: GrantId(lease_id),
                holder: holder.clone(),
                domain: domain.clone(),
                service_instance_id: Uuid::from_u128(0x1234_5678_9abc_def0_1122_3344_5566_7788),
                epoch: ExecutionEpoch(1),
                ttl_ms: *ttl_ms,
            })
        }
        CoreIpcRequest::ReleaseLease { .. } => CoreIpcResponse::LeaseReleased,
        CoreIpcRequest::Submit { .. } => CoreIpcResponse::Accepted,
        CoreIpcRequest::Pause => CoreIpcResponse::Busy {
            owner: GrantOwner::Voice,
        },
        CoreIpcRequest::Stop
        | CoreIpcRequest::ObservePassive(_)
        | CoreIpcRequest::Resume
        | CoreIpcRequest::ResetSession
        | CoreIpcRequest::UpdateCoexistence(_)
        | CoreIpcRequest::Browser(_)
        | CoreIpcRequest::BrowserCancel { .. }
        | CoreIpcRequest::Shutdown => CoreIpcResponse::Accepted,
    }
}

async fn serve_stream<S>(stream: &mut S, state: Arc<MockState>) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut prefix_bytes = [0u8; 4];
    stream.read_exact(&mut prefix_bytes).await?;
    let payload_len = u32::from_be_bytes(prefix_bytes) as usize;
    if payload_len > 1024 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "request frame too large",
        ));
    }
    let mut payload = vec![0u8; payload_len];
    stream.read_exact(&mut payload).await?;
    let envelope: IpcWireEnvelope<CoreIpcRequest> = rmp_serde::from_slice(&payload).map_err(std::io::Error::other)?;
    let reencoded = rmp_serde::to_vec_named(&envelope).map_err(std::io::Error::other)?;
    let reencoded_matches = reencoded == payload;
    state.requests.lock().unwrap().push(RecordedRequest {
        prefix_bytes,
        payload_len,
        envelope: envelope.clone(),
        reencoded_matches,
    });
    let response = respond(&envelope.request, &state);
    let response_bytes = rmp_serde::to_vec_named(&response).map_err(std::io::Error::other)?;
    let response_len = u32::try_from(response_bytes.len()).map_err(|_| std::io::Error::other("response too large"))?;
    stream.write_u32(response_len).await?;
    stream.write_all(&response_bytes).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(windows)]
mod server {
    use super::*;
    use tokio::net::windows::named_pipe::ServerOptions;

    pub struct MockServer {
        endpoint: String,
        state: Arc<MockState>,
        task: tokio::task::JoinHandle<()>,
    }

    impl MockServer {
        pub async fn start() -> Self {
            let endpoint = format!(r"\\.\pipe\cua-wu12-ipc-test-{}", Uuid::new_v4());
            let state = Arc::new(MockState::new());
            let first = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&endpoint)
                .unwrap();
            let state_for_task = Arc::clone(&state);
            let endpoint_for_task = endpoint.clone();
            let task = tokio::spawn(async move {
                let mut current = first;
                loop {
                    if current.connect().await.is_err() {
                        break;
                    }
                    let next = match ServerOptions::new()
                        .first_pipe_instance(false)
                        .create(&endpoint_for_task)
                    {
                        Ok(next) => next,
                        Err(_) => break,
                    };
                    let mut connection = std::mem::replace(&mut current, next);
                    if serve_stream(&mut connection, Arc::clone(&state_for_task))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            Self { endpoint, state, task }
        }

        pub fn endpoint(&self) -> String {
            self.endpoint.clone()
        }

        pub fn state(&self) -> Arc<MockState> {
            Arc::clone(&self.state)
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }
}

#[cfg(unix)]
mod server {
    use super::*;
    use std::path::PathBuf;
    use tokio::net::UnixListener;

    pub struct MockServer {
        endpoint: String,
        path: PathBuf,
        state: Arc<MockState>,
        task: tokio::task::JoinHandle<()>,
    }

    impl MockServer {
        pub async fn start() -> Self {
            let path = std::env::temp_dir().join(format!("cua-wu12-ipc-test-{}.sock", Uuid::new_v4()));
            let listener = UnixListener::bind(&path).unwrap();
            let endpoint = path.to_string_lossy().into_owned();
            let state = Arc::new(MockState::new());
            let state_for_task = Arc::clone(&state);
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let state = Arc::clone(&state_for_task);
                    tokio::spawn(async move {
                        let _ = serve_stream(&mut stream, state).await;
                    });
                }
            });
            Self {
                endpoint,
                path,
                state,
                task,
            }
        }

        pub fn endpoint(&self) -> String {
            self.endpoint.clone()
        }

        pub fn state(&self) -> Arc<MockState> {
            Arc::clone(&self.state)
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.task.abort();
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Default)]
struct RecordingObserver {
    events: Mutex<Vec<DriverActivityEvent>>,
}

impl RecordingObserver {
    fn events(&self) -> Vec<DriverActivityEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl DriverActivityObserver for RecordingObserver {
    fn on_activity(&self, event: DriverActivityEvent) {
        self.events.lock().unwrap().push(event);
    }
}

fn missing_endpoint() -> String {
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\cua-wu12-missing-{}", Uuid::new_v4())
    }
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("cua-wu12-missing-{}.sock", Uuid::new_v4()))
            .to_string_lossy()
            .into_owned()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipc_roundtrip_holds_lease_submits_action_and_stops_with_observer_events() {
    let server = server::MockServer::start().await;
    let observer_impl = Arc::new(RecordingObserver::default());
    let observer: Arc<dyn DriverActivityObserver> = observer_impl.clone();
    let driver = CuaDriver::create_with_activity_observer(
        DriverOptions {
            ipc_endpoint: Some(server.endpoint()),
            timeout_ms: Some(5_000),
        },
        observer,
    )
    .unwrap();

    let metadata = driver.metadata().unwrap();
    assert_eq!(metadata.transport, "ipc");
    assert!(!metadata.native_desktop_write);
    assert!(!metadata.embedded);
    assert_eq!(metadata.ipc_protocol_version, IPC_PROTOCOL_VERSION);
    assert_eq!(metadata.ipc_endpoint, server.endpoint());
    assert!(driver.is_available());

    let tools_text = driver.list_tools_json().unwrap();
    let tools: Value = serde_json::from_str(&tools_text).unwrap();
    assert_eq!(tools["transport"], "ipc");
    let names: Vec<&str> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for expected in ["status", "observe", "acquire_lease", "release_lease", "submit", "stop"] {
        assert!(names.contains(&expected), "tool inventory omitted {expected}");
    }

    let session = driver
        .create_session(TrustedSessionOptions {
            public_session: "integration".to_owned(),
            mode: SessionPermissionMode::Standard,
            ttl_seconds: 60,
            idle_ttl_seconds: 30,
        })
        .unwrap();
    assert_eq!(session.public_session(), "integration");

    // Driver identity status round trip.
    let status = driver.call_tool("status".to_owned(), "{}".to_owned()).await.unwrap();
    assert!(!status.is_error);
    assert_eq!(status.transport, "ipc");
    let status_envelope: Value = serde_json::from_str(&status.raw_json).unwrap();
    assert_eq!(status_envelope["tool"], "status");
    assert_eq!(status_envelope["is_error"], false);
    assert_eq!(
        status_envelope["response"]["status"]["session"]["session_id"],
        "stub-session"
    );

    // Session-bound observe round trip.
    let observe = session
        .call_tool("observe".to_owned(), r#"{"max_size":[640,480]}"#.to_owned())
        .await
        .unwrap();
    assert!(!observe.is_error);
    let observe_envelope: Value = serde_json::from_str(&observe.raw_json).unwrap();
    assert_eq!(observe_envelope["tool"], "observe");
    assert_eq!(observe_envelope["response"], "accepted");

    // Invalid tool arguments are rejected before any IPC frame is sent.
    let requests_before_invalid = server.state().requests().len();
    let invalid = session
        .call_tool("observe".to_owned(), r#"{"unexpected":1}"#.to_owned())
        .await;
    assert!(matches!(invalid, Err(DriverError::InvalidArguments { .. })));
    assert_eq!(server.state().requests().len(), requests_before_invalid);

    // Acquire a real lease through the stub, then submit an action and stop.
    let lease_result = session
        .call_tool(
            "acquire_lease".to_owned(),
            r#"{"domain":"local:desktop","ttl_ms":5000}"#.to_owned(),
        )
        .await
        .unwrap();
    assert!(!lease_result.is_error);
    let lease_response: CoreIpcResponse = serde_json::from_str(&lease_result.response_json).unwrap();
    let lease = match lease_response {
        CoreIpcResponse::LeaseGranted(lease) => lease,
        other => panic!("expected LeaseGranted, got {other:?}"),
    };
    assert_eq!(lease.lease_id, GrantId(1));
    assert_eq!(lease.domain.0, "local:desktop");
    assert_eq!(lease.ttl_ms, Some(5000));
    assert_eq!(lease.holder.owner, GrantOwner::Cli);
    assert!(lease.holder.client_id.starts_with("cua-driver-sdk:session:"));

    let action = CoreAction::WaitMs(10);
    let envelope = Envelope {
        session_id: "integration".to_owned(),
        generation_id: 1,
        seq: 1,
        command_id: "cmd-1".to_owned(),
        observation_id: Some(42),
        scene_revision: 0,
    };
    let submit_args = serde_json::json!({
        "lease": &lease,
        "envelope": &envelope,
        "action": &action,
    });
    let submit = session
        .call_tool("submit".to_owned(), submit_args.to_string())
        .await
        .unwrap();
    assert!(!submit.is_error);
    let submit_envelope: Value = serde_json::from_str(&submit.raw_json).unwrap();
    assert_eq!(submit_envelope["response"], "accepted");

    let stop = driver.call_tool("stop".to_owned(), "{}".to_owned()).await.unwrap();
    assert!(!stop.is_error);

    let release_args = serde_json::json!({
        "lease_id": lease.lease_id.0,
        "holder": &lease.holder,
    });
    let release = session
        .call_tool("release_lease".to_owned(), release_args.to_string())
        .await
        .unwrap();
    assert!(!release.is_error);
    let release_envelope: Value = serde_json::from_str(&release.raw_json).unwrap();
    assert_eq!(release_envelope["response"], "lease_released");

    // A server refusal is a structured error result, never a fake success.
    let pause = driver.call_tool("pause".to_owned(), "{}".to_owned()).await.unwrap();
    assert!(pause.is_error);
    assert_eq!(pause.error_code.as_deref(), Some("busy"));
    assert!(pause.message.as_deref().unwrap_or_default().contains("busy"));
    let pause_envelope: Value = serde_json::from_str(&pause.raw_json).unwrap();
    assert_eq!(pause_envelope["is_error"], true);
    assert_eq!(pause_envelope["error_code"], "busy");

    // Shutdown closes only this SDK client: admission stops and local calls are
    // rejected while the stub service remains independent.
    driver.shutdown().await.unwrap();
    driver.shutdown().await.unwrap();
    assert!(!driver.is_available());
    assert!(matches!(driver.metadata(), Err(DriverError::Shutdown)));
    assert!(matches!(
        driver.call_tool("status".to_owned(), "{}".to_owned()).await,
        Err(DriverError::Shutdown)
    ));

    session.close();
    session.close();
    drop(session);

    let events = observer_impl.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == DriverActivityKind::SessionStarted)
            .count(),
        1
    );
    let started = events
        .iter()
        .find(|event| event.kind == DriverActivityKind::SessionStarted)
        .unwrap();
    assert_eq!(started.tool_name, "session_create");
    assert_eq!(started.public_session.as_deref(), Some("integration"));

    let authorized: Vec<&str> = events
        .iter()
        .filter(|event| event.kind == DriverActivityKind::AuthorizedAction)
        .map(|event| event.tool_name.as_str())
        .collect();
    for expected in ["status", "observe", "acquire_lease", "submit", "stop", "release_lease"] {
        assert!(
            authorized.contains(&expected),
            "observer missed AuthorizedAction for {expected}: {authorized:?}"
        );
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == DriverActivityKind::GrantIssued)
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == DriverActivityKind::GrantRevoked)
            .count(),
        1
    );
    let refused = events
        .iter()
        .find(|event| event.kind == DriverActivityKind::AuthorizationRefused)
        .unwrap();
    assert_eq!(refused.tool_name, "pause");
    assert_eq!(refused.refusal_code.as_deref(), Some("busy"));
    assert_eq!(refused.public_session, None);
    let failed = events
        .iter()
        .find(|event| event.kind == DriverActivityKind::ActionFailed)
        .unwrap();
    assert_eq!(failed.tool_name, "observe");
    assert_eq!(failed.public_session.as_deref(), Some("integration"));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == DriverActivityKind::SessionEnded)
            .count(),
        1
    );
    let submit_event = events
        .iter()
        .find(|event| event.kind == DriverActivityKind::AuthorizedAction && event.tool_name == "submit")
        .unwrap();
    assert_eq!(submit_event.public_session.as_deref(), Some("integration"));
    assert_eq!(submit_event.risk_class, "r1");
    assert_eq!(submit_event.adapter_ids, vec!["ipc_core".to_owned()]);
    assert!(events.iter().all(|event| event.unix_ms > 0));

    // Wire-level evidence: u32 big-endian length prefix, named MessagePack
    // envelope, protocol version 2, and exactly one CoreIpcRequest per frame.
    let recorded = server.state().requests();
    assert_eq!(recorded.len(), 7, "expected 7 IPC requests");
    for request in &recorded {
        assert_eq!(request.prefix_bytes, (request.payload_len as u32).to_be_bytes());
        assert!(request.reencoded_matches, "frame was not rmp_serde::to_vec_named");
        assert_eq!(request.envelope.protocol_version, IPC_PROTOCOL_VERSION);
    }
    assert!(matches!(recorded[0].envelope.request, CoreIpcRequest::Status));
    assert!(matches!(
        recorded[1].envelope.request,
        CoreIpcRequest::Observe(ref request)
            if request.monitor_id.is_none() && request.max_size == Some((640, 480))
    ));
    match &recorded[2].envelope.request {
        CoreIpcRequest::AcquireLease { holder, domain, ttl_ms } => {
            assert!(holder.client_id.starts_with("cua-driver-sdk:session:"));
            assert_eq!(holder.owner, GrantOwner::Cli);
            assert_eq!(domain.0, "local:desktop");
            assert_eq!(*ttl_ms, Some(5000));
        }
        other => panic!("expected AcquireLease, got {other:?}"),
    }
    match &recorded[3].envelope.request {
        CoreIpcRequest::Submit {
            lease: submitted_lease,
            envelope: submitted_envelope,
            action: submitted_action,
        } => {
            assert_eq!(submitted_lease, &lease);
            assert_eq!(submitted_envelope, &envelope);
            assert_eq!(submitted_action, &action);
        }
        other => panic!("expected Submit, got {other:?}"),
    }
    assert!(matches!(recorded[4].envelope.request, CoreIpcRequest::Stop));
    assert!(matches!(
        recorded[5].envelope.request,
        CoreIpcRequest::ReleaseLease { lease_id, .. } if lease_id == GrantId(1)
    ));
    assert!(matches!(recorded[6].envelope.request, CoreIpcRequest::Pause));
}

#[tokio::test]
async fn unreachable_endpoint_reports_runtime_unavailable_and_observer_failure() {
    let endpoint = missing_endpoint();
    let observer_impl = Arc::new(RecordingObserver::default());
    let observer: Arc<dyn DriverActivityObserver> = observer_impl.clone();
    let driver = CuaDriver::create_with_activity_observer(
        DriverOptions {
            ipc_endpoint: Some(endpoint.clone()),
            timeout_ms: Some(250),
        },
        observer,
    )
    .unwrap();

    // Metadata and inventory are local and never require a live service.
    assert_eq!(driver.metadata().unwrap().transport, "ipc");
    assert!(driver.is_available());

    let error = driver
        .call_tool("status".to_owned(), "{}".to_owned())
        .await
        .unwrap_err();
    match error {
        DriverError::RuntimeUnavailable {
            endpoint: reported,
            reason,
        } => {
            assert_eq!(reported, endpoint);
            assert!(!reason.is_empty());
        }
        other => panic!("expected RuntimeUnavailable, got {other:?}"),
    }

    let events = observer_impl.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, DriverActivityKind::ActionFailed);
    assert_eq!(events[0].tool_name, "status");
    assert_eq!(events[0].public_session, None);

    driver.shutdown().await.unwrap();
    assert!(!driver.is_available());
    assert!(matches!(
        driver.call_tool("status".to_owned(), "{}".to_owned()).await,
        Err(DriverError::Shutdown)
    ));
}

#[test]
fn driver_options_reject_unknown_fields() {
    let parsed: Result<DriverOptions, _> = serde_json::from_str(r#"{"claude_code_compatibility":true}"#);
    assert!(parsed.is_err());
    let parsed: Result<DriverOptions, _> =
        serde_json::from_str(r#"{"ipc_endpoint":"\\\\.\\pipe\\test","timeout_ms":25}"#);
    let options = parsed.unwrap();
    assert_eq!(options.ipc_endpoint.as_deref(), Some(r"\\.\pipe\test"));
    assert_eq!(options.timeout_ms, Some(25));
}
