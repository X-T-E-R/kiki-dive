// Integration test: compile the real C consumer against sdk/include/cua_driver_abi.h
// and the built cua_driver_sdk shared library, then run it in offline mode and
// live mode against an in-test loopback E1 IPC stub.
#![allow(clippy::unwrap_used, clippy::clone_on_ref_ptr, clippy::panic)]

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cua_contract::{
    CoexistencePolicy, ControlStatus, CoreIpcRequest, CoreIpcResponse, ExecutionEpoch, GrantId, GrantOwner,
    IPC_PROTOCOL_VERSION, InstanceMetadata, IpcWireEnvelope, LeaseToken, SessionState,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

#[derive(Debug, Clone)]
struct RecordedRequest {
    prefix_bytes: [u8; 4],
    payload_len: usize,
    envelope: IpcWireEnvelope<CoreIpcRequest>,
    reencoded_matches: bool,
}

struct StubState {
    requests: Mutex<Vec<RecordedRequest>>,
    next_lease_id: AtomicU64,
}

impl StubState {
    fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            next_lease_id: AtomicU64::new(0),
        }
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn respond(request: &CoreIpcRequest, state: &StubState) -> CoreIpcResponse {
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
                nonce: Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888),
                protocol_version: IPC_PROTOCOL_VERSION,
            },
            capabilities: cua_contract::ServiceCapabilities::default(),
            route: None,
        },
        CoreIpcRequest::Observe(_) | CoreIpcRequest::ObservePassive(_) | CoreIpcRequest::ObserveView(_) => {
            CoreIpcResponse::Accepted
        }
        CoreIpcRequest::AcquireLease { holder, domain, ttl_ms } => {
            let lease_id = state.next_lease_id.fetch_add(1, Ordering::SeqCst) + 1;
            CoreIpcResponse::LeaseGranted(LeaseToken {
                lease_id: GrantId(lease_id),
                holder: holder.clone(),
                domain: domain.clone(),
                service_instance_id: Uuid::from_u128(0xaaaa_bbbb_cccc_dddd_eeee_ffff_0000_1111),
                epoch: ExecutionEpoch(1),
                ttl_ms: *ttl_ms,
            })
        }
        CoreIpcRequest::Stop
        | CoreIpcRequest::Resume
        | CoreIpcRequest::ResetSession
        | CoreIpcRequest::UpdateCoexistence(_)
        | CoreIpcRequest::ReleaseLease { .. }
        | CoreIpcRequest::Submit { .. }
        | CoreIpcRequest::Browser(_)
        | CoreIpcRequest::BrowserCancel { .. }
        | CoreIpcRequest::Shutdown => CoreIpcResponse::Accepted,
        CoreIpcRequest::Pause => CoreIpcResponse::Busy {
            owner: GrantOwner::Voice,
        },
    }
}

async fn serve_stream<S>(stream: &mut S, state: Arc<StubState>) -> std::io::Result<()>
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

    pub struct LiveServer {
        endpoint: String,
        state: Arc<StubState>,
        task: tokio::task::JoinHandle<()>,
    }

    impl LiveServer {
        pub async fn start() -> Self {
            let endpoint = format!(r"\\.\pipe\cua-wu12-c-live-{}", Uuid::new_v4());
            let state = Arc::new(StubState::new());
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

        pub fn recorded(&self) -> Vec<RecordedRequest> {
            self.state.recorded()
        }
    }

    impl Drop for LiveServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }
}

#[cfg(unix)]
mod server {
    use super::*;
    use tokio::net::UnixListener;

    pub struct LiveServer {
        endpoint: String,
        path: PathBuf,
        state: Arc<StubState>,
        task: tokio::task::JoinHandle<()>,
    }

    impl LiveServer {
        pub async fn start() -> Self {
            let path = std::env::temp_dir().join(format!("cua-wu12-c-live-{}.sock", Uuid::new_v4()));
            let listener = UnixListener::bind(&path).unwrap();
            let endpoint = path.to_string_lossy().into_owned();
            let state = Arc::new(StubState::new());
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

        pub fn recorded(&self) -> Vec<RecordedRequest> {
            self.state.recorded()
        }
    }

    impl Drop for LiveServer {
        fn drop(&mut self) {
            self.task.abort();
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

use server::LiveServer;

fn find_c_compiler() -> Option<String> {
    if let Ok(compiler) = std::env::var("CC") {
        let trimmed = compiler.trim();
        if !trimmed.is_empty()
            && Command::new(trimmed)
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
        {
            return Some(trimmed.to_owned());
        }
    }
    let candidates: &[&str] = if cfg!(windows) {
        &[
            "C:/Strawberry/c/bin/gcc.exe",
            "C:/msys64/ucrt64/bin/gcc.exe",
            "gcc.exe",
            "gcc",
            "clang.exe",
            "clang",
        ]
    } else {
        &["cc", "gcc", "clang"]
    };
    candidates.iter().find_map(|candidate| {
        Command::new(candidate)
            .arg("--version")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|_| (*candidate).to_owned())
    })
}

fn run_process(command: &mut Command, label: &str) -> Output {
    let output = command.output().unwrap_or_else(|error| panic!("run {label}: {error}"));
    println!("--- {label} stdout ---");
    print!("{}", String::from_utf8_lossy(&output.stdout));
    println!("--- {label} stderr ---");
    print!("{}", String::from_utf8_lossy(&output.stderr));
    output
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(stripped) => PathBuf::from(stripped),
        None => path,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c_consumer_smoke_compiles_and_runs_against_real_loopback_ipc_stub() {
    let sdk_dir = strip_verbatim_prefix(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap(),
    );
    let header_dir = sdk_dir.join("include");
    let source = sdk_dir.join("tests/c_consumer_smoke.c");
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "debug".to_owned());
    let lib_dir = match std::env::var_os("CUA_SDK_LIB_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => sdk_dir.join("target").join(&profile),
    };
    let library = if cfg!(windows) {
        lib_dir.join("cua_driver_sdk.dll")
    } else if cfg!(target_os = "macos") {
        lib_dir.join("libcua_driver_sdk.dylib")
    } else {
        lib_dir.join("libcua_driver_sdk.so")
    };
    assert!(
        library.is_file(),
        "missing {}; run `cargo build -p cua-driver-sdk` first",
        library.display()
    );
    assert!(header_dir.join("cua_driver_abi.h").is_file());
    assert!(source.is_file());

    let Some(compiler) = find_c_compiler() else {
        assert!(
            std::env::var_os("CUA_REQUIRE_C_COMPILER").is_none(),
            "CUA_REQUIRE_C_COMPILER=1 but no C compiler was found"
        );
        println!("SKIP: no C compiler available for the C consumer smoke test");
        return;
    };

    let exe = lib_dir.join(if cfg!(windows) {
        "c_consumer_smoke_test.exe"
    } else {
        "c_consumer_smoke_test"
    });
    let compile_exe = exe.clone();
    let compile_source = source.clone();
    let compile_header = header_dir.clone();
    let compile_lib = lib_dir.clone();
    let compile_output = tokio::task::spawn_blocking(move || {
        let mut command = Command::new(&compiler);
        command
            .arg("-std=c11")
            .arg("-Wall")
            .arg("-Wextra")
            .arg("-Werror")
            .arg("-I")
            .arg(&compile_header)
            .arg(&compile_source)
            .arg("-L")
            .arg(&compile_lib)
            .arg("-lcua_driver_sdk")
            .arg("-o")
            .arg(&compile_exe);
        run_process(&mut command, "C compile")
    })
    .await
    .unwrap();
    assert!(
        compile_output.status.success(),
        "C compiler failed with status {:?}",
        compile_output.status
    );

    let run_smoke = |args: Vec<String>| {
        let exe = exe.clone();
        let lib_dir = lib_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut command = Command::new(&exe);
            command.args(&args);
            if cfg!(unix) {
                let mut paths = vec![lib_dir.clone()];
                if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
                    paths.extend(std::env::split_paths(&existing));
                }
                if let Ok(joined) = std::env::join_paths(paths) {
                    command.env("LD_LIBRARY_PATH", joined);
                }
            }
            run_process(&mut command, "C consumer smoke")
        })
    };

    // Offline mode: deterministic missing endpoint must report RuntimeUnavailable.
    let offline = run_smoke(Vec::new()).await.unwrap();
    assert!(
        offline.status.success(),
        "offline smoke failed with status {:?}",
        offline.status
    );
    let offline_text = String::from_utf8_lossy(&offline.stdout);
    assert!(offline_text.contains("C_SMOKE_OK mode=offline"));
    assert!(offline_text.contains("IPC runtime unavailable"));
    assert!(offline_text.contains("\"transport\":\"ipc\""));
    assert!(offline_text.contains("\"native_desktop_write\":false"));

    // Live mode: real Named Pipe / UDS loopback stub receives status, observe,
    // acquire_lease, stop, and pause (structured Busy).
    let server = LiveServer::start().await;
    let endpoint = server.endpoint();
    let live = run_smoke(vec!["--endpoint".to_owned(), endpoint.clone()])
        .await
        .unwrap();
    assert!(live.status.success(), "live smoke failed with status {:?}", live.status);
    let live_text = String::from_utf8_lossy(&live.stdout);
    assert!(live_text.contains("C_SMOKE_OK mode=live"));
    assert!(live_text.contains("\"tool\":\"status\""));
    assert!(live_text.contains("\"response\":{\"lease_granted\":"));
    assert!(live_text.contains("\"error_code\":\"busy\""));
    assert!(live_text.contains("\"tool\":\"stop\""));

    let recorded = server.recorded();
    assert_eq!(recorded.len(), 5, "expected 5 live IPC requests");
    for request in &recorded {
        assert_eq!(request.prefix_bytes, (request.payload_len as u32).to_be_bytes());
        assert!(request.reencoded_matches);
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
    assert!(matches!(recorded[3].envelope.request, CoreIpcRequest::Stop));
    assert!(matches!(recorded[4].envelope.request, CoreIpcRequest::Pause));
}
