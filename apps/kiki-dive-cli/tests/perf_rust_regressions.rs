//! Falsifiable regression tests for Rust performance optimizations in `kikidive`:
//! - P0-1: zero-pixel `ListMonitors` selection (`local:primary` with negative-origin
//!   non-primary monitor first, plus `target_unavailable` negative case with 0 captures)
//! - P1-2: single post-turn final capture on BYOK bare-JSON completion (eliminates
//!   the duplicate 5th full-screen capture)
//! - P1-4: production `CancelWaker` wiring in `brain_run` interrupting a silent
//!   stalled HTTP LLM socket promptly without waiting for a 250ms read-timeout slice

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use divekit_contract::{
    AxNodeSummary, AxStatus, AxSummary, CaptureRequest, DisplayTopology, MonitorInfo, Rect,
    WindowInfo,
};
use kiki_dive_runtime::daemon::{
    ArtifactKind, DaemonIpc as _, DaemonServer, DeliveryMode, EvidenceMode, IpcRequest,
    IpcResponse, LocalIpcClient, OperatorControlV2, OperatorControlV2Response, OperatorReceipt,
    OperatorRunAck, OperatorRunRequest, OperatorStatus, OperatorTaskContract, spawn_ipc_server,
};
use divekit_desktop::desktop::{
    Capabilities, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate, HotkeyClaims,
    InputEvent, Observation, PassiveRoiCapture, Primitive, Receipt,
};
use kiki_dive_runtime::overlay::{HudOptions, NoopOverlay};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use kiki_dive_cli::operator::FormBOperatorRunner;
use kiki_dive_cli::resident_daemon::{Backends, launch_resident_daemon_with_backends};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod support;
use support::{HttpFixture, MockHttpResponse, binary, isolated_home, unique_pipe};

struct CountingDesktop {
    inner: Arc<FakeDesktop>,
    display_topology_calls: AtomicUsize,
    observe_calls: AtomicUsize,
    observe_passive_calls: AtomicUsize,
    observe_passive_roi_calls: AtomicUsize,
    recorded_events: Mutex<Vec<String>>,
}

impl CountingDesktop {
    fn new_multi_monitor() -> Arc<Self> {
        let monitors = vec![
            MonitorInfo {
                id: "display-left".into(),
                bounds: Rect {
                    x: -640,
                    y: 0,
                    width: 640,
                    height: 720,
                },
                scale_factor: 1.5,
                primary: false,
                work_area: None,
            },
            MonitorInfo {
                id: "display-main".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            },
        ];
        let inner = Arc::new(FakeDesktop::with_monitors(monitors).expect("multi-monitor fake"));
        let frame = image::RgbaImage::from_fn(1920, 720, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        inner.set_frame(frame).expect("seed multi-monitor frame");
        inner.set_active_window(Some(WindowInfo {
            id: "win-main".into(),
            title: "Perf Verify Window".into(),
            app: Some("app.exe".into()),
            bounds: Some(Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            }),
            editable: Some(true),
        }));

        Arc::new(Self {
            inner,
            display_topology_calls: AtomicUsize::new(0),
            observe_calls: AtomicUsize::new(0),
            observe_passive_calls: AtomicUsize::new(0),
            observe_passive_roi_calls: AtomicUsize::new(0),
            recorded_events: Mutex::new(Vec::new()),
        })
    }

    fn total_pixel_captures(&self) -> usize {
        self.observe_calls.load(Ordering::SeqCst)
            + self.observe_passive_calls.load(Ordering::SeqCst)
            + self.observe_passive_roi_calls.load(Ordering::SeqCst)
    }

    fn events_snapshot(&self) -> Vec<String> {
        self.recorded_events.lock().unwrap().clone()
    }
}

impl DesktopBackend for CountingDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.observe_calls.fetch_add(1, Ordering::SeqCst);
        self.recorded_events.lock().unwrap().push(format!(
            "observe(max_size={:?},monitor={:?})",
            request.max_size, request.monitor_id
        ));
        self.inner.observe(request)
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.observe_passive_calls.fetch_add(1, Ordering::SeqCst);
        self.recorded_events.lock().unwrap().push(format!(
            "observe_passive(max_size={:?},monitor={:?})",
            request.max_size, request.monitor_id
        ));
        self.inner.observe_passive(request)
    }

    fn observe_passive_roi(
        &self,
        request: CaptureRequest,
        roi: Rect,
    ) -> BoxFuture<'_, Result<PassiveRoiCapture, DesktopError>> {
        self.observe_passive_roi_calls
            .fetch_add(1, Ordering::SeqCst);
        self.recorded_events.lock().unwrap().push(format!(
            "observe_passive_roi(roi={roi:?},monitor={:?})",
            request.monitor_id
        ));
        self.inner.observe_passive_roi(request, roi)
    }

    fn display_topology(&self) -> BoxFuture<'_, Result<DisplayTopology, DesktopError>> {
        self.display_topology_calls.fetch_add(1, Ordering::SeqCst);
        self.recorded_events
            .lock()
            .unwrap()
            .push("display_topology".into());
        self.inner.display_topology()
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.inner
            .apply(observation_id, primitive, cancellation_token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn events_claiming(
        &self,
        hotkeys: Arc<HotkeyClaims>,
    ) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events_claiming(hotkeys)
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.inner.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        self.inner.list_windows()
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        self.inner.focus_window_by_id(id)
    }

    fn source_frame_pool(&self) -> Option<Arc<divekit_frame::SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn accessibility_summary(
        &self,
        _window_id: Option<&str>,
        _max_nodes: u32,
    ) -> BoxFuture<'_, AxSummary> {
        Box::pin(async move {
            AxSummary {
                status: AxStatus::Ok,
                detail: None,
                window_id: Some("win-main".into()),
                window_title: Some("Perf Verify Window".into()),
                sampled_at_ms: 1_700_000_000_001,
                nodes: vec![AxNodeSummary {
                    node_ref: "ax-1".into(),
                    role: "TextField".into(),
                    label: Some("Status".into()),
                    value: Some("ready".into()),
                    states: vec!["enabled".into()],
                    bounds: Some(Rect {
                        x: 10,
                        y: 10,
                        width: 200,
                        height: 30,
                    }),
                    is_password: false,
                }],
            }
        })
    }
}

struct TestDaemon {
    endpoint: PathBuf,
    server: DaemonServer,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TestDaemon {
    async fn start(
        home_dir: &std::path::Path,
        config_toml: &str,
        desktop: Arc<dyn DesktopBackend>,
    ) -> Self {
        let config_path = home_dir.join("deskdive.toml");
        std::fs::write(&config_path, config_toml).expect("write deskdive.toml");
        let desk_app =
            kiki_dive_runtime::config::AppConfig::from_toml_str(config_toml).expect("parse deskdive.toml");
        let server = launch_resident_daemon_with_backends(
            desk_app,
            HudOptions::default(),
            Some(home_dir.to_path_buf()),
            config_path,
            true,
            false,
            Backends {
                audio: None,
                overlay: Some(Arc::new(NoopOverlay::new())),
                desktop: Some(desktop),
                operator_runner: Some(Arc::new(FormBOperatorRunner::new())),
            },
        )
        .await
        .expect("launch resident daemon");
        let endpoint = unique_pipe("perf-rust");
        let handle = spawn_ipc_server(endpoint.clone(), server.clone()).expect("spawn ipc");
        Self {
            endpoint,
            server,
            handle,
        }
    }

    fn client(&self) -> LocalIpcClient {
        LocalIpcClient::new(self.endpoint.clone())
    }

    async fn shutdown(self) {
        self.server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.handle).await;
        self.server.release_operator_store();
        drop(self.server);
    }
}

fn chat_tool_call(call_id: &str, name: &str, arguments: Value) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": format!("chatcmpl-{call_id}"),
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": call_id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": arguments.to_string()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 120, "completion_tokens": 35, "total_tokens": 155}
        }),
    )
}

fn chat_text(content: &str) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": "chatcmpl-text",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 80, "completion_tokens": 20, "total_tokens": 100}
        }),
    )
}

async fn run_v2(client: &LocalIpcClient, req: OperatorRunRequest) -> OperatorRunAck {
    match client
        .request(IpcRequest::OperatorRunV2(req))
        .await
        .expect("ipc OperatorRunV2")
    {
        IpcResponse::OperatorRunV2(ack) => ack,
        other => panic!("expected OperatorRunV2 ack, got {other:?}"),
    }
}

async fn wait_task_v2(client: &LocalIpcClient, task_id: Uuid) -> OperatorReceipt {
    match client
        .request(IpcRequest::OperatorControlV2(OperatorControlV2::Wait {
            tasks: vec![task_id],
            wait_ms: 20_000,
        }))
        .await
        .expect("ipc Wait")
    {
        IpcResponse::OperatorControlV2(OperatorControlV2Response::Wait(w)) => {
            assert!(
                !w.timed_out,
                "timed out waiting for task {task_id}: pending={:?}",
                w.pending
            );
            w.ready
                .into_iter()
                .find(|t| t.task_id == task_id)
                .and_then(|t| t.receipt)
                .expect("ready task must include receipt")
        }
        other => panic!("expected Wait response, got {other:?}"),
    }
}

fn make_observe_contract(target: &str, goal: &str, evidence_mode: EvidenceMode) -> OperatorTaskContract {
    let ev = match evidence_mode {
        EvidenceMode::Metadata => "metadata",
        EvidenceMode::Screenshot => "screenshot",
    };
    serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "goal": goal,
        "mode": "observe",
        "target": target,
        "evidence_mode": ev,
        "acceptance_criteria": [{"id": "c1", "description": "Check Perf Verify Window"}],
        "allowed_side_effects": []
    }))
    .expect("valid observe contract")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p0_1_zero_pixel_monitor_selection_and_p1_2_single_final_capture_byok() {
    let call_seq = Arc::new(AtomicUsize::new(0));
    let call_seq_ref = Arc::clone(&call_seq);
    let llm_http = HttpFixture::start(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            let body: Value = serde_json::from_str(&req.body).expect("json body");
            let idx = call_seq_ref.fetch_add(1, Ordering::SeqCst);
            let tool_msgs: Vec<&Value> = body["messages"]
                .as_array()
                .map(|arr| arr.iter().filter(|m| m["role"] == "tool").collect())
                .unwrap_or_default();

            if tool_msgs.is_empty() {
                return chat_tool_call(&format!("obs_{idx}"), "desktop_observe", json!({}));
            }
            // Return bare JSON OperatorReport (no send_user_message tool call) so
            // brain_run exercises `accept_byok_final_text_with_sample` reuse.
            let report = json!({
                "rev": 0,
                "status": "completed",
                "summary": "Verified Perf Verify Window on local:primary.",
                "findings": [{"criterion_id": "c1", "observed": "Perf Verify Window is visible"}],
                "blocker": null,
                "side_finds": []
            });
            return chat_text(&report.to_string());
        }
        MockHttpResponse::json(404, json!({"error": "not_found"}))
    });

    let cfg_toml = format!(
        r#"version = 1
local_only = true

[providers.primary]
kind = "openai-compat"
model = "byok-perf-test"
endpoint = "{base}/v1"

[routing]
speech = "disabled"
brain = "primary"
decide = "primary"
motor = "direct"
verify = "os"
"#,
        base = llm_http.base_url
    );

    let home = tempfile::tempdir().expect("temp home");
    let desktop = CountingDesktop::new_multi_monitor();
    let daemon = TestDaemon::start(home.path(), &cfg_toml, desktop.clone()).await;
    let client = daemon.client();

    // 1. Positive case: `local:primary` with negative-origin secondary monitor listed first,
    //    `mode: Observe`, `evidence_mode: Screenshot`, 1 `desktop_observe` tool call + bare JSON final.
    let ack = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_observe_contract(
                "local:primary",
                "Verify Perf Verify Window with minimal captures",
                EvidenceMode::Screenshot,
            )),
        },
    )
    .await;
    let receipt = wait_task_v2(&client, ack.task_id).await;
    let events = desktop.events_snapshot();
    let topo_calls = desktop.display_topology_calls.load(Ordering::SeqCst);
    let total_captures = desktop.total_pixel_captures();

    assert_eq!(
        receipt.status,
        OperatorStatus::Completed,
        "expected Completed receipt, got {receipt:?}; events={events:?}"
    );
    assert!(
        topo_calls >= 1,
        "P0-1: local:primary target resolution MUST query display_topology (ListMonitors), events={events:?}"
    );
    assert_eq!(
        events.first().map(String::as_str),
        Some("display_topology"),
        "P0-1: first desktop operation must be zero-pixel display_topology, not observe_passive; events={events:?}"
    );
    assert_eq!(
        total_captures, 3,
        "P0-1 + P1-2: expected strictly 3 pixel captures (initial + 1 tool observe + 1 final evidence), got {total_captures}; events={events:?}"
    );
    // Verify the resolved monitor was `display-main` (primary at 0,0), NOT `display-left` (-2560,0).
    let observe_events: Vec<&String> = events
        .iter()
        .filter(|e| e.starts_with("observe"))
        .collect();
    assert!(
        observe_events
            .iter()
            .all(|e| e.contains("display-main") || e.contains("monitor=None")),
        "P0-1: primary resolution must select display-main, never display-left; events={observe_events:?}"
    );
    // Independently verify the saved screenshot evidence artifact decodes cleanly from disk.
    let shot_artifact = receipt
        .artifacts
        .iter()
        .find(|a| a.kind == ArtifactKind::Screenshot)
        .expect("EvidenceMode::Screenshot must produce a screenshot artifact");
    let shot_bytes =
        std::fs::read(&shot_artifact.path).expect("screenshot artifact must exist on disk");
    let decoded =
        image::load_from_memory(&shot_bytes).expect("screenshot artifact must be valid image bytes");
    assert!(decoded.width() > 0 && decoded.height() > 0);
    eprintln!(
        "[PERF] p0_1_p1_2_byok_captures={total_captures} display_topology_calls={topo_calls} events={events:?} artifact={}x{} ({} bytes)",
        decoded.width(),
        decoded.height(),
        shot_bytes.len()
    );

    // 2. Negative P0-1 case: non-existent local display selector must fail with
    //    `target_unavailable` using ONLY `display_topology` and ZERO pixel captures.
    let captures_before_missing = desktop.total_pixel_captures();
    let topo_before_missing = desktop.display_topology_calls.load(Ordering::SeqCst);
    let ack_missing = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_observe_contract(
                "local:monitor-9",
                "Non-existent monitor must fail zero-pixel",
                EvidenceMode::Metadata,
            )),
        },
    )
    .await;
    let receipt_missing = wait_task_v2(&client, ack_missing.task_id).await;
    assert_eq!(receipt_missing.status, OperatorStatus::Blocked);
    assert_eq!(
        receipt_missing
            .blocker
            .as_ref()
            .map(|b| b.code.as_str()),
        Some("target_unavailable"),
        "missing local monitor must report target_unavailable: {receipt_missing:?}"
    );
    assert_eq!(
        desktop.display_topology_calls.load(Ordering::SeqCst),
        topo_before_missing + 1,
        "missing local monitor must still check live display_topology"
    );
    assert_eq!(
        desktop.total_pixel_captures(),
        captures_before_missing,
        "P0-1 negative: missing local monitor must perform ZERO pixel captures"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_4_brain_run_cancel_waker_interrupts_silent_llm_http_promptly() {
    // Silent HTTP server: accepts the POST /v1/chat/completions request, notifies the test,
    // and then holds the TCP socket completely silent for 5 seconds.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind silent http listener");
    let addr = listener.local_addr().expect("local addr");
    let request_arrived = Arc::new(Notify::new());
    let request_arrived_srv = Arc::clone(&request_arrived);
    let release_srv = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release_srv_bg = Arc::clone(&release_srv);

    let srv_thread = std::thread::spawn(move || {
        listener.set_nonblocking(false).ok();
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            request_arrived_srv.notify_waiters();
            // Hold silent until test finishes or 5 seconds elapse.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !release_srv_bg.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = stream.write_all(b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n");
        }
    });

    let cfg_toml = format!(
        r#"version = 1
local_only = true

[providers.primary]
kind = "openai-compat"
model = "byok-silent-cancel"
endpoint = "http://{addr}/v1"

[routing]
speech = "disabled"
brain = "primary"
decide = "primary"
motor = "direct"
verify = "os"
"#
    );

    let home = tempfile::tempdir().expect("temp home");
    let desktop = CountingDesktop::new_multi_monitor();
    let daemon = TestDaemon::start(home.path(), &cfg_toml, desktop).await;
    let client = daemon.client();

    let ack = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_observe_contract(
                "local:primary",
                "Wait on silent LLM then cancel promptly",
                EvidenceMode::Metadata,
            )),
        },
    )
    .await;

    // Wait until the real HTTP request is actually in flight on the silent socket.
    tokio::time::timeout(Duration::from_secs(10), request_arrived.notified())
        .await
        .expect("BYOK turn must issue real HTTP request to silent server");
    // Give the blocking socket read a tiny beat to enter wait_read_or_cancel.
    tokio::time::sleep(Duration::from_millis(25)).await;

    let cancel_started = Instant::now();
    let _ = client
        .request(IpcRequest::OperatorControlV2(OperatorControlV2::Cancel {
            task_id: ack.task_id,
        }))
        .await
        .expect("ipc Cancel");
    let receipt = wait_task_v2(&client, ack.task_id).await;
    let cancel_elapsed = cancel_started.elapsed();

    release_srv.store(true, Ordering::Release);
    let _ = srv_thread.join();

    eprintln!(
        "[PERF] p1_4_brain_run_silent_http_cancel_ms={:.2} status={:?}",
        cancel_elapsed.as_secs_f64() * 1000.0,
        receipt.status
    );
    assert_eq!(
        receipt.status,
        OperatorStatus::Cancelled,
        "silent HTTP BYOK turn must settle Cancelled: {receipt:?}"
    );
    assert!(
        cancel_elapsed < Duration::from_millis(200),
        "P1-4: CancelWaker must interrupt silent HTTP socket well below the old 250ms read slice (got {:?})",
        cancel_elapsed
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn perf_seam_1_mcp_no_auto_launch_offline_and_config_mismatch_contract() {
    // 1. Offline daemon + `--headless --no-auto-launch` MUST fail fast with
    //    ExitStatusCode::Unavailable (4), report `service_unavailable` on stderr,
    //    emit nothing on stdout, and NOT auto-launch any daemon on the pipe.
    let offline_home = tempfile::tempdir().expect("offline temp home");
    let offline_ep = unique_pipe("perf-seam1-offline");
    let mut cmd = binary();
    isolated_home(&mut cmd, offline_home.path());
    let out = cmd
        .arg("--ipc-endpoint")
        .arg(&offline_ep)
        .args(["mcp", "--headless", "--no-auto-launch"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("run kikidive mcp --no-auto-launch");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(4),
        "offline mcp --no-auto-launch must exit Unavailable (4); stdout={stdout:?}, stderr={stderr:?}"
    );
    assert!(
        stderr.contains("service_unavailable"),
        "offline mcp --no-auto-launch stderr must contain service_unavailable: {stderr:?}"
    );
    assert!(
        stdout.trim().is_empty(),
        "offline mcp --no-auto-launch must keep stdout clean: {stdout:?}"
    );
    // Independent readback: pipe MUST still be unreachable (no daemon was spawned).
    let probe = LocalIpcClient::new(offline_ep)
        .request(IpcRequest::Status)
        .await;
    assert!(
        probe.is_err(),
        "offline mcp --no-auto-launch must NOT auto-launch a resident daemon: {probe:?}"
    );

    // 2. Running daemon with config A + `kikidive --config <cfg_b> mcp --headless`
    //    MUST refuse attachment with ExitStatusCode::Config (3) and `config_mismatch`.
    let running_home = tempfile::tempdir().expect("running temp home");
    let cfg_toml = "version = 1\nlocal_only = true\n";
    let desktop = CountingDesktop::new_multi_monitor();
    let daemon = TestDaemon::start(running_home.path(), cfg_toml, desktop).await;
    let cfg_a = running_home.path().join("deskdive.toml");
    let cfg_b = running_home.path().join("other-config.toml");
    std::fs::write(&cfg_b, cfg_toml).expect("write other-config.toml");

    let mut mismatch_cmd = binary();
    isolated_home(&mut mismatch_cmd, running_home.path());
    let mismatch_out = mismatch_cmd
        .arg("--ipc-endpoint")
        .arg(&daemon.endpoint)
        .arg("--config")
        .arg(&cfg_b)
        .args(["mcp", "--headless"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("run kikidive mcp with mismatched config");
    let mismatch_stdout = String::from_utf8_lossy(&mismatch_out.stdout);
    let mismatch_stderr = String::from_utf8_lossy(&mismatch_out.stderr);
    assert_eq!(
        mismatch_out.status.code(),
        Some(3),
        "mismatched --config mcp must exit Config (3); stdout={mismatch_stdout:?}, stderr={mismatch_stderr:?}"
    );
    assert!(
        mismatch_stderr.contains("config_mismatch"),
        "mismatched --config mcp stderr must contain config_mismatch: {mismatch_stderr:?}"
    );
    assert!(
        mismatch_stdout.trim().is_empty(),
        "mismatched --config mcp must keep stdout clean: {mismatch_stdout:?}"
    );

    // 3. Positive control: matching `--config <cfg_a>` with `--headless --no-auto-launch`
    //    attaches cleanly and completes a real MCP `initialize` JSON-RPC handshake on stdout.
    let mut ok_cmd = binary();
    isolated_home(&mut ok_cmd, running_home.path());
    let mut child = ok_cmd
        .arg("--ipc-endpoint")
        .arg(&daemon.endpoint)
        .arg("--config")
        .arg(&cfg_a)
        .args(["mcp", "--headless", "--no-auto-launch"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn matching kikidive mcp");
    {
        let mut stdin = child.stdin.take().expect("mcp stdin");
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "perf-seam1-test", "version": "1.0"}
            }
        });
        writeln!(stdin, "{init_req}").expect("write initialize");
        stdin.flush().expect("flush initialize");
        // Drop stdin so MCP exits cleanly after answering initialize.
    }
    let ok_out = child.wait_with_output().expect("wait matching mcp");
    let ok_stdout = String::from_utf8_lossy(&ok_out.stdout);
    let ok_stderr = String::from_utf8_lossy(&ok_out.stderr);
    let first_line = ok_stdout
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_else(|| {
            panic!("matching mcp must reply to initialize on stdout; stderr={ok_stderr:?}")
        });
    let init_resp: Value = serde_json::from_str(first_line)
        .unwrap_or_else(|e| panic!("invalid JSON-RPC initialize reply ({e}): {first_line:?}"));
    assert_eq!(init_resp["id"], 1);
    assert!(
        init_resp.get("result").is_some(),
        "matching --config mcp must complete initialize cleanly: {init_resp}"
    );

    daemon.shutdown().await;
}
