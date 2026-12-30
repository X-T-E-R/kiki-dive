//! Offline falsifiable end-to-end tests for Kiki Dive Operator protocol v1.
//!
//! Runs with zero GUI windows, zero audible audio, zero real mouse/keyboard input,
//! isolated `HOME`/`USERPROFILE` temp directories, unique IPC pipes, loopback HTTP
//! model fixtures, a mutable independent AX `DesktopBackend`, and scripted SkyDive
//! transports.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_brain::skydive::transport::TransportFuture;
use cua_brain::skydive::{
    RtcTrackSelection, SkydiveRtcTransport, TransportEvent, TransportStats, VideoPixelFormat,
};
use divekit_contract::{AxNodeSummary, AxStatus, AxSummary, CaptureRequest, WindowInfo};
use kiki_dive_runtime::control::{ControlConfig, ControlHandle, ControlRuntime, ExecutionMode};
use kiki_dive_runtime::daemon::{
    AcceptanceCriterion, CriterionCheck, CriterionWhen, DaemonIpc as _, DaemonServer, IpcRequest,
    IpcResponse, JobRef, LocalIpcClient, OperatorEngine, OperatorMode, OperatorReceipt,
    OperatorStatus, OperatorTaskContract, SteerAck, SteerDelivery, TargetBinding, TaskState,
    TaskView, VerificationResult, spawn_ipc_server,
};
use divekit_desktop::desktop::{
    Capabilities, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate, HotkeyClaims,
    InputEvent, Observation, Primitive, Receipt,
};
use kiki_dive_runtime::mcp::{serve_rw, serve_rw_over_ipc};
use kiki_dive_runtime::overlay::{HudOptions, NoopOverlay};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use kiki_dive_cli::operator::FormBOperatorRunner;
use kiki_dive_cli::operator::delivery::{
    AcceptedOperatorReport, ModelBlocker, ModelFinding, ModelReportPayload, ModelReportStatus,
    ModelSideNote,
};
use kiki_dive_cli::operator::evidence::{
    HostObservationSample, SettlementInput, settle_operator_receipt,
};
use kiki_dive_cli::resident_daemon::{Backends, launch_resident_daemon_with_backends};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod support;
use support::{
    FormBDaemon, HttpFixture, MockHttpResponse, binary, isolated_home, non_blank_frame,
    shared_app_configs, unique_pipe,
};

// ---------------------------------------------------------------------------
// Independent mutable AX DesktopBackend wrapper (never controlled by the model)
// ---------------------------------------------------------------------------

struct MutableAxState {
    window_title: String,
    window_id: String,
    version_value: String,
    is_password: bool,
    mutate_on_text: Option<String>,
    observe_count: usize,
    apply_count: usize,
}

struct MutableAxDesktop {
    inner: Arc<FakeDesktop>,
    ax: Arc<Mutex<MutableAxState>>,
}

impl MutableAxDesktop {
    fn new(window_title: &str, initial_value: &str) -> Arc<Self> {
        let inner = Arc::new(FakeDesktop::new());
        inner
            .set_frame(non_blank_frame())
            .expect("seed non-blank frame");
        let win = WindowInfo {
            id: "win-report-1".into(),
            title: window_title.into(),
            app: Some("report-app.exe".into()),
            bounds: Some(divekit_contract::Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            }),
            editable: Some(true),
        };
        inner.set_active_window(Some(win));
        Arc::new(Self {
            inner,
            ax: Arc::new(Mutex::new(MutableAxState {
                window_title: window_title.into(),
                window_id: "win-report-1".into(),
                version_value: initial_value.into(),
                is_password: false,
                mutate_on_text: None,
                observe_count: 0,
                apply_count: 0,
            })),
        })
    }

    fn set_mutate_on_text(&self, new_val: &str) {
        self.ax.lock().unwrap().mutate_on_text = Some(new_val.to_owned());
    }

    fn observe_count(&self) -> usize {
        self.ax.lock().unwrap().observe_count
    }

    fn apply_count(&self) -> usize {
        self.ax.lock().unwrap().apply_count
    }

    fn recorded_primitives(&self) -> Vec<Primitive> {
        self.inner.recorded()
    }
}

impl DesktopBackend for MutableAxDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.ax.lock().unwrap().observe_count += 1;
        self.inner.observe(request)
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.ax.lock().unwrap().observe_count += 1;
        self.inner.observe_passive(request)
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        {
            let mut st = self.ax.lock().unwrap();
            st.apply_count += 1;
            if matches!(primitive, Primitive::Text { .. } | Primitive::Click { .. })
                && let Some(next_val) = st.mutate_on_text.clone()
            {
                st.version_value = next_val;
            }
        }
        self.inner.apply(observation_id, primitive, cancellation_token)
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
        let st = self.ax.lock().unwrap();
        let summary = AxSummary {
            status: AxStatus::Ok,
            detail: None,
            window_id: Some(st.window_id.clone()),
            window_title: Some(st.window_title.clone()),
            sampled_at_ms: 1_700_000_000_001,
            nodes: vec![AxNodeSummary {
                node_ref: "ax-version-1".into(),
                role: "TextField".into(),
                label: Some("版本".into()),
                value: Some(st.version_value.clone()),
                states: vec!["enabled".into(), "focused".into()],
                bounds: Some(divekit_contract::Rect {
                    x: 100,
                    y: 100,
                    width: 200,
                    height: 32,
                }),
                is_password: st.is_password,
            }],
        };
        Box::pin(async move { summary })
    }
}

// ---------------------------------------------------------------------------
// Helpers to launch a real Form B daemon with FormBOperatorRunner mounted
// ---------------------------------------------------------------------------

struct LiveOperatorDaemon {
    endpoint: PathBuf,
    server: DaemonServer,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
    _home: tempfile::TempDir,
}

impl LiveOperatorDaemon {
    async fn start(
        config_toml: &str,
        desktop: Arc<dyn DesktopBackend>,
        runner: Option<Arc<dyn kiki_dive_runtime::daemon::OperatorRunner>>,
    ) -> Self {
        let home = tempfile::tempdir().expect("temp home");
        let config_path = home.path().join("deskdive.toml");
        std::fs::write(&config_path, config_toml).expect("write deskdive.toml");
        let desk_app = kiki_dive_runtime::config::AppConfig::from_toml_str(config_toml)
            .expect("Kiki Dive config parses");
        let server = launch_resident_daemon_with_backends(
            desk_app,
            HudOptions::default(),
            Some(home.path().to_path_buf()),
            config_path.clone(),
            true,
            false,
            Backends {
                audio: None,
                overlay: Some(Arc::new(NoopOverlay::new())),
                desktop: Some(desktop),
                operator_runner: runner,
            },
        )
        .await
        .expect("launch resident daemon with backends");
        let endpoint = unique_pipe("op");
        let handle = spawn_ipc_server(endpoint.clone(), server.clone()).expect("spawn ipc");
        // Verify the daemon is immediately answering with operator_version == Some(1).
        let client = LocalIpcClient::new(endpoint.clone());
        match client.request(IpcRequest::Status).await.expect("status ipc") {
            IpcResponse::Status(st) => {
                assert_eq!(st.operator_version, Some(1));
                assert!(st.config_path.is_some());
            }
            other => panic!("expected Status, got {other:?}"),
        }
        Self {
            endpoint,
            server,
            handle,
            _home: home,
        }
    }

    async fn shutdown(self) {
        self.server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.handle).await;
    }
}

fn local_byok_config(endpoint: &str, execution_mode: &str) -> String {
    format!(
        r#"version = 1
local_only = true

[control]
execution_mode = "{execution_mode}"

[providers.local]
kind = "openai-compat"
model = "gpt-4o"
endpoint = "{endpoint}/v1"

[routing]
speech = "disabled"
brain = "local"
decide = "local"
motor = "direct"
verify = "os"
"#
    )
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
            "usage": {"prompt_tokens": 120, "completion_tokens": 40, "total_tokens": 160}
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
            "usage": {"prompt_tokens": 120, "completion_tokens": 40, "total_tokens": 160}
        }),
    )
}

fn run_cli_with_stdin(
    home: &std::path::Path,
    args: &[&str],
    stdin_payload: Option<&str>,
) -> std::process::Output {
    let mut cmd = binary();
    isolated_home(&mut cmd, home);
    cmd.args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_payload.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn kikidive binary");
    if let Some(payload) = stdin_payload {
        let mut stdin = child.stdin.take().expect("stdin handle");
        stdin
            .write_all(payload.as_bytes())
            .expect("write stdin contract");
        drop(stdin);
    }
    child.wait_with_output().expect("wait kikidive output")
}

// ---------------------------------------------------------------------------
// Test 1: Real two-process CLI sync, detach, follow (NDJSON), steer, cancel,
//         config_mismatch, and prompt verification
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_cli_two_process_sync_detach_follow_steer_cancel_and_config_mismatch() {
    let model_calls = Arc::new(AtomicUsize::new(0));
    let slow_mode = Arc::new(AtomicBool::new(false));
    let slow_flag = Arc::clone(&slow_mode);
    let calls_ref = Arc::clone(&model_calls);
    let model = HttpFixture::start(move |req| {
        if req.method != "POST" || req.path != "/v1/chat/completions" {
            return MockHttpResponse::json(404, json!({"error": "not_found"}));
        }
        if slow_flag.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(800));
            return chat_tool_call("call_obs_slow", "desktop_observe", json!({}));
        }
        let n = calls_ref.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            // Confirm Operator BYOK system prompt replaced normal chat prompt.
            assert!(
                req.body.contains("你是 Kiki Dive Operator"),
                "first BYOK Operator request must carry OPERATOR_BYOK_SYSTEM_PROMPT"
            );
            let report = json!({
                "rev": 0,
                "status": "completed",
                "summary": "版本字段核对为 v3。",
                "findings": [{"criterion_id": "version", "observed": "v3"}],
                "blocker": null,
                "side_finds": []
            });
            chat_tool_call(
                "call_report_1",
                "send_user_message",
                json!({
                    "text": report.to_string(),
                    "continue_work": false
                }),
            )
        } else {
            chat_text("done")
        }
    });

    let cfg_toml = local_byok_config(&model.base_url, "standard");
    let desktop = MutableAxDesktop::new("报告详情", "v3");
    let daemon = LiveOperatorDaemon::start(&cfg_toml, desktop.clone(), None).await;
    let client_home = tempfile::tempdir().expect("client home");
    let endpoint_str = daemon.endpoint.to_string_lossy().into_owned();

    // 1a) Explicit --config pointing elsewhere -> config_mismatch (exit 3)
    let wrong_cfg = client_home.path().join("other.toml");
    std::fs::write(&wrong_cfg, &cfg_toml).expect("write wrong config");
    let contract_json = json!({
        "schema_version": 1,
        "engine": "byok",
        "mode": "observe",
        "goal": "确认报告详情页的版本字段为 v3。",
        "acceptance_criteria": [{
            "id": "version",
            "description": "核对版本字段",
            "check": {
                "kind": "ax_value_eq",
                "window_title": "报告详情",
                "role": "TextField",
                "label": "版本",
                "value": "v3"
            }
        }]
    })
    .to_string();

    let wrong_cfg_str = wrong_cfg.to_string_lossy().into_owned();
    let out_mismatch = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = endpoint_str.clone();
        let body = contract_json.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &[
                    "--json",
                    "--ipc-endpoint",
                    &ep,
                    "--config",
                    &wrong_cfg_str,
                    "operator",
                    "run",
                    "--task",
                    "-",
                ],
                Some(&body),
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(out_mismatch.status.code(), Some(3));
    let err_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&out_mismatch.stdout).trim())
            .expect("single-line RequestError JSON");
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["error"], "config_mismatch");

    // 1b) --follow and --json are compatible (both emit NDJSON; unknown task returns exit 5 + JSON)
    let random_id = Uuid::new_v4().to_string();
    let out_follow_json = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = endpoint_str.clone();
        let id = random_id.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &[
                    "--json",
                    "--ipc-endpoint",
                    &ep,
                    "operator",
                    "status",
                    &id,
                    "--follow",
                ],
                None,
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(out_follow_json.status.code(), Some(5));
    let follow_err_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&out_follow_json.stdout).trim())
            .expect("--follow --json must emit NDJSON RequestError on stdout");
    assert_eq!(follow_err_json["error"], "unknown_task");

    // 1c) Synchronous `--json operator run --task -` succeeds with verified: true, exit 0, zero physical input!
    let sync_task_id = Uuid::new_v4();
    let sync_id_str = sync_task_id.to_string();
    let out_sync = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = endpoint_str.clone();
        let body = contract_json.clone();
        let tid = sync_id_str.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &[
                    "--json",
                    "--ipc-endpoint",
                    &ep,
                    "operator",
                    "run",
                    "--task",
                    "-",
                    "--task-id",
                    &tid,
                ],
                Some(&body),
            )
        }
    })
    .await
    .unwrap();
    let stdout_sync = String::from_utf8_lossy(&out_sync.stdout);
    let stderr_sync = String::from_utf8_lossy(&out_sync.stderr);
    assert_eq!(
        out_sync.status.code(),
        Some(0),
        "sync run failed: stdout={stdout_sync} stderr={stderr_sync}"
    );
    let lines: Vec<&str> = stdout_sync.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "sync stdout must be exactly one JSON line");
    let receipt: OperatorReceipt = serde_json::from_str(lines[0]).expect("parse OperatorReceipt");
    assert_eq!(receipt.task_id, sync_task_id);
    assert_eq!(receipt.status, OperatorStatus::Completed);
    assert!(receipt.completed);
    assert!(receipt.verified);
    assert_eq!(receipt.actions_executed, 0);
    assert_eq!(desktop.apply_count(), 0, "observe must emit zero physical inputs");
    assert!(desktop.recorded_primitives().is_empty());

    // 1d) Detached run -> steer (with idempotency + id_conflict) -> cancel -> follow NDJSON
    slow_mode.store(true, Ordering::Release);
    let detach_id = Uuid::new_v4();
    let detach_id_str = detach_id.to_string();
    let out_detach = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = endpoint_str.clone();
        let body = contract_json.clone();
        let tid = detach_id_str.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &[
                    "--json",
                    "--ipc-endpoint",
                    &ep,
                    "operator",
                    "run",
                    "--task",
                    "-",
                    "--task-id",
                    &tid,
                    "--detach",
                ],
                Some(&body),
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(out_detach.status.code(), Some(0));
    let view: TaskView =
        serde_json::from_str(String::from_utf8_lossy(&out_detach.stdout).trim())
            .expect("parse detached TaskView");
    assert_eq!(view.task_id, detach_id);
    assert_eq!(view.state, TaskState::Running);

    // Spawn a separate process running `operator status <id> --follow` (NDJSON)
    let follow_handle = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = endpoint_str.clone();
        let tid = detach_id_str.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &[
                    "--ipc-endpoint",
                    &ep,
                    "operator",
                    "status",
                    &tid,
                    "--after-seq",
                    "0",
                    "--follow",
                ],
                None,
            )
        }
    });

    // Give the BYOK loop a brief beat to bind its steer mailbox, then steer + idempotency + conflict.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let sub_id = Uuid::new_v4();
    let sub_id_str = sub_id.to_string();
    let out_steer = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = endpoint_str.clone();
        let tid = detach_id_str.clone();
        let sid = sub_id_str.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &[
                    "--json",
                    "--ipc-endpoint",
                    &ep,
                    "operator",
                    "steer",
                    &tid,
                    "--text=只核对当前工作区版本",
                    "--submission-id",
                    &sid,
                ],
                None,
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(
        out_steer.status.code(),
        Some(0),
        "steer stderr: {}",
        String::from_utf8_lossy(&out_steer.stderr)
    );
    let steer_ack: SteerAck =
        serde_json::from_str(String::from_utf8_lossy(&out_steer.stdout).trim())
            .expect("parse SteerAck");
    assert_eq!(steer_ack.task_id, detach_id);
    assert_eq!(steer_ack.submission_id, sub_id);
    assert_eq!(steer_ack.rev, 1);
    assert_eq!(steer_ack.delivery, SteerDelivery::Queued);

    // Same submission_id + different text -> id_conflict (exit 5)
    let out_conflict = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = endpoint_str.clone();
        let tid = detach_id_str.clone();
        let sid = sub_id_str.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &[
                    "--json",
                    "--ipc-endpoint",
                    &ep,
                    "operator",
                    "steer",
                    &tid,
                    "--text=不同内容触发冲突",
                    "--submission-id",
                    &sid,
                ],
                None,
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(out_conflict.status.code(), Some(5));
    let conflict_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&out_conflict.stdout).trim()).unwrap();
    assert_eq!(conflict_json["error"], "id_conflict");

    // Cancel from a separate process
    let out_cancel = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = endpoint_str.clone();
        let tid = detach_id_str.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &["--json", "--ipc-endpoint", &ep, "operator", "cancel", &tid],
                None,
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(out_cancel.status.code(), Some(0));

    // Follow stream must emit NDJSON TaskView lines ending in Finished + Cancelled receipt.
    let out_follow = tokio::time::timeout(Duration::from_secs(10), follow_handle)
        .await
        .expect("follow completed in time")
        .unwrap();
    assert_eq!(out_follow.status.code(), Some(0));
    let follow_stdout = String::from_utf8_lossy(&out_follow.stdout);
    let views: Vec<TaskView> = follow_stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("NDJSON TaskView line"))
        .collect();
    assert!(!views.is_empty(), "follow must emit at least one TaskView");
    let last_view = views.last().unwrap();
    assert_eq!(last_view.state, TaskState::Finished);
    let final_receipt = last_view.receipt.as_ref().expect("final receipt present");
    assert_eq!(final_receipt.status, OperatorStatus::Cancelled);
    assert!(!final_receipt.completed);
    assert!(!final_receipt.verified);
    assert_eq!(
        final_receipt.blocker.as_ref().unwrap().code,
        "caller_cancelled"
    );

    daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Test 2: Model lying vs real AX change, plus checkpoint vs final & edge rules
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_falsifies_model_lying_and_verifies_real_ax_change() {
    let phase = Arc::new(AtomicUsize::new(0));
    let step_in_phase = Arc::new(AtomicUsize::new(0));
    let phase_ref = Arc::clone(&phase);
    let step_ref = Arc::clone(&step_in_phase);
    let model = HttpFixture::start(move |req| {
        if req.method != "POST" || req.path != "/v1/chat/completions" {
            return MockHttpResponse::json(404, json!({"error": "not_found"}));
        }
        let p = phase_ref.load(Ordering::Acquire);
        let s = step_ref.fetch_add(1, Ordering::SeqCst);
        if p == 0 {
            // Phase 0: lying model claims completed="v3" without changing backend (still "v2")!
            if s == 0 {
                let report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": "我把版本改成了 v3。",
                    "findings": [{"criterion_id": "version", "observed": "v3"}],
                    "blocker": null,
                    "side_finds": []
                });
                chat_tool_call(
                    "call_lie",
                    "send_user_message",
                    json!({"text": report.to_string(), "continue_work": false}),
                )
            } else {
                chat_text("done")
            }
        } else {
            // Phase 1: model executes desktop_act (mutating independent AX backend to "v3") then reports!
            match s {
                0 => chat_tool_call("call_obs", "desktop_observe", json!({})),
                1 => chat_tool_call(
                    "call_act",
                    "desktop_act",
                    json!({
                        "steps": [
                            {"op": "click", "target": {"x": 200, "y": 150}, "button": "left", "count": 1},
                            {"op": "text", "text": "v3"}
                        ]
                    }),
                ),
                2 => {
                    let report = json!({
                        "rev": 0,
                        "status": "completed",
                        "summary": "已将版本更新为 v3。",
                        "findings": [{"criterion_id": "version", "observed": "v3"}],
                        "blocker": null,
                        "side_finds": []
                    });
                    chat_tool_call(
                        "call_true_report",
                        "send_user_message",
                        json!({"text": report.to_string(), "continue_work": false}),
                    )
                }
                _ => chat_text("done"),
            }
        }
    });

    let cfg_toml = local_byok_config(&model.base_url, "standard");
    let desktop = MutableAxDesktop::new("报告详情", "v2");
    let daemon = LiveOperatorDaemon::start(&cfg_toml, desktop.clone(), None).await;
    let client_home = tempfile::tempdir().expect("client home");
    let endpoint_str = daemon.endpoint.to_string_lossy().into_owned();

    // Case A: Observe contract where model lies ("v3") while independent AX backend holds "v2".
    let observe_contract = json!({
        "schema_version": 1,
        "engine": "byok",
        "mode": "observe",
        "goal": "确认报告详情的版本字段为 v3。",
        "acceptance_criteria": [{
            "id": "version",
            "description": "核对版本字段",
            "check": {
                "kind": "ax_value_eq",
                "window_title": "报告详情",
                "role": "TextField",
                "label": "版本",
                "value": "v3"
            }
        }]
    })
    .to_string();

    let out_lie = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = endpoint_str.clone();
        let body = observe_contract.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &["--json", "--ipc-endpoint", &ep, "operator", "run", "--task", "-"],
                Some(&body),
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(out_lie.status.code(), Some(5), "lying model must exit 5 (blocked)");
    let lie_receipt: OperatorReceipt =
        serde_json::from_str(String::from_utf8_lossy(&out_lie.stdout).trim())
            .expect("parse lie receipt");
    assert_eq!(lie_receipt.status, OperatorStatus::Blocked);
    assert!(!lie_receipt.completed);
    assert!(!lie_receipt.verified);
    assert_eq!(
        lie_receipt.blocker.as_ref().unwrap().code,
        "verification_mismatch"
    );
    assert_eq!(
        lie_receipt.verification_evidence[0].result,
        VerificationResult::Mismatch
    );
    assert_eq!(lie_receipt.verification_evidence[0].observed, "v2");

    // Case B: Execute contract where independent AX backend flips to "v3" on real text input!
    phase.store(1, Ordering::Release);
    step_in_phase.store(0, Ordering::Release);
    desktop.set_mutate_on_text("v3");
    let exec_contract = json!({
        "schema_version": 1,
        "engine": "byok",
        "mode": "execute",
        "goal": "将报告详情的版本字段改为 v3。",
        "allowed_side_effects": ["在版本输入框写入 v3"],
        "acceptance_criteria": [{
            "id": "version",
            "description": "核对版本字段",
            "check": {
                "kind": "ax_value_eq",
                "window_title": "报告详情",
                "role": "TextField",
                "label": "版本",
                "value": "v3"
            }
        }]
    })
    .to_string();

    let out_real = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = endpoint_str.clone();
        let body = exec_contract.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &["--json", "--ipc-endpoint", &ep, "operator", "run", "--task", "-"],
                Some(&body),
            )
        }
    })
    .await
    .unwrap();
    let real_stdout = String::from_utf8_lossy(&out_real.stdout);
    let real_stderr = String::from_utf8_lossy(&out_real.stderr);
    assert_eq!(
        out_real.status.code(),
        Some(0),
        "real AX change must succeed: stdout={real_stdout} stderr={real_stderr}"
    );
    let real_receipt: OperatorReceipt =
        serde_json::from_str(real_stdout.trim()).expect("parse real receipt");
    assert_eq!(real_receipt.status, OperatorStatus::Completed);
    assert!(real_receipt.completed);
    assert!(real_receipt.verified);
    assert!(real_receipt.actions_executed >= 1);
    assert_eq!(
        real_receipt.verification_evidence[0].result,
        VerificationResult::Matched
    );
    assert_eq!(real_receipt.verification_evidence[0].observed, "v3");

    daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Test 3: Execute rejects DryRun (`mode_blocked`) & zero-execution (`evidence_missing`),
//         plus checkpoint preservation vs final-state revert & AX hardening
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_execute_rejects_dry_run_zero_exec_and_preserves_checkpoints() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let model = HttpFixture::start(move |req| {
        if req.method != "POST" || req.path != "/v1/chat/completions" {
            return MockHttpResponse::json(404, json!({"error": "not_found"}));
        }
        if calls_ref.fetch_add(1, Ordering::SeqCst) % 2 == 0 {
            let report = json!({
                "rev": 0,
                "status": "completed",
                "summary": "已执行提交。",
                "findings": [{"criterion_id": "version", "observed": "v3"}],
                "blocker": null,
                "side_finds": []
            });
            chat_tool_call(
                "call_zero_exec",
                "send_user_message",
                json!({"text": report.to_string(), "continue_work": false}),
            )
        } else {
            chat_text("done")
        }
    });

    // 3a) DryRun execution mode blocks `execute` tasks (`mode_blocked`, exit 5).
    let dry_cfg = local_byok_config(&model.base_url, "dry_run");
    let desktop = MutableAxDesktop::new("报告详情", "v3");
    let dry_daemon = LiveOperatorDaemon::start(&dry_cfg, desktop.clone(), None).await;
    let client_home = tempfile::tempdir().expect("client home");
    let dry_ep = dry_daemon.endpoint.to_string_lossy().into_owned();
    let exec_contract = json!({
        "schema_version": 1,
        "engine": "byok",
        "mode": "execute",
        "goal": "提交终稿",
        "allowed_side_effects": ["点击提交一次"],
        "acceptance_criteria": [{
            "id": "version",
            "description": "核对版本字段",
            "check": {
                "kind": "ax_value_eq",
                "window_title": "报告详情",
                "role": "TextField",
                "label": "版本",
                "value": "v3"
            }
        }]
    })
    .to_string();
    let out_dry = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = dry_ep.clone();
        let body = exec_contract.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &["--json", "--ipc-endpoint", &ep, "operator", "run", "--task", "-"],
                Some(&body),
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(out_dry.status.code(), Some(5));
    let dry_receipt: OperatorReceipt =
        serde_json::from_str(String::from_utf8_lossy(&out_dry.stdout).trim()).unwrap();
    assert_eq!(dry_receipt.status, OperatorStatus::Blocked);
    assert!(!dry_receipt.completed);
    assert!(!dry_receipt.verified);
    assert_eq!(dry_receipt.blocker.as_ref().unwrap().code, "mode_blocked");
    dry_daemon.shutdown().await;

    // 3b) Standard mode with 0 actions executed in `execute` settles `Completed` (exit 0) when
    //     independent host criteria already match target state.
    calls.store(0, Ordering::Release);
    let auto_cfg = local_byok_config(&model.base_url, "standard");
    let auto_daemon = LiveOperatorDaemon::start(&auto_cfg, desktop.clone(), None).await;
    let auto_ep = auto_daemon.endpoint.to_string_lossy().into_owned();
    let out_zero = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = auto_ep.clone();
        let body = exec_contract.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &["--json", "--ipc-endpoint", &ep, "operator", "run", "--task", "-"],
                Some(&body),
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(out_zero.status.code(), Some(0));
    let zero_receipt: OperatorReceipt =
        serde_json::from_str(String::from_utf8_lossy(&out_zero.stdout).trim()).unwrap();
    assert_eq!(zero_receipt.status, OperatorStatus::Completed);
    assert!(zero_receipt.completed);
    assert!(zero_receipt.verified);
    assert!(zero_receipt.blocker.is_none());
    auto_daemon.shutdown().await;

    // 3c) Direct host settlement invariant checks: checkpoint preserved across pages,
    //     final criterion NOT fooled by old checkpoint, password/truncated/derived rejected.
    let checkpoint_sample = HostObservationSample {
        observation_id: "10".into(),
        at_ms: 1_700_000_000_010,
        target: "local:desktop".into(),
        tile: None,
        derived_from_source: false,
        is_placeholder: false,
        active_window: Some(WindowInfo {
            id: "w1".into(),
            title: "Page1-Receipt".into(),
            app: Some("app.exe".into()),
            bounds: Some(divekit_contract::Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            }),
            editable: Some(false),
        }),
        accessibility: None,
        bound_monitor_id: None,
        observed_monitor_id: None,
        active_window_on_bound_monitor: None,
        ax_text_cap_chars: Some(200),
        artifact_id: None,
        windows: None,
        ax_complete: false,
        observed_text: None,
    };
    let final_sample_reverted = HostObservationSample {
        observation_id: "20".into(),
        at_ms: 1_700_000_000_020,
        target: "local:desktop".into(),
        tile: None,
        derived_from_source: false,
        is_placeholder: false,
        active_window: Some(WindowInfo {
            id: "w2".into(),
            title: "Page2-WrongTitle".into(),
            app: Some("app.exe".into()),
            bounds: Some(divekit_contract::Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            }),
            editable: Some(false),
        }),
        accessibility: None,
        bound_monitor_id: None,
        observed_monitor_id: None,
        active_window_on_bound_monitor: None,
        ax_text_cap_chars: Some(200),
        artifact_id: None,
        windows: None,
        ax_complete: false,
        observed_text: None,
    };
    let mut checkpoints = HashMap::new();
    checkpoints.insert(
        "cp".to_owned(),
        kiki_dive_cli::operator::delivery::CheckpointEvidenceRecord {
            criterion_id: "cp".into(),
            observed: "Page1-Receipt".into(),
            rev: 0,
            sample: Some(checkpoint_sample.clone()),
            recorded_at_ms: 1_700_000_000_010,
        },
    );
    checkpoints.insert(
        "fin".to_owned(),
        kiki_dive_cli::operator::delivery::CheckpointEvidenceRecord {
            criterion_id: "fin".into(),
            observed: "Page1-Receipt".into(),
            rev: 0,
            sample: Some(checkpoint_sample),
            recorded_at_ms: 1_700_000_000_010,
        },
    );
    let receipt = settle_operator_receipt(SettlementInput {
        schema_version: 1,
        task_id: Uuid::new_v4(),
        session_id: Some("sess-cp".into()),
        engine: OperatorEngine::Byok,
        mode: OperatorMode::ReadOnly,
        execution_mode: ExecutionMode::default(),
        criteria: vec![
            AcceptanceCriterion {
                id: "cp".into(),
                description: "Page 1 receipt checkpoint".into(),
                tile: None,
                when: CriterionWhen::Checkpoint,
                check: Some(CriterionCheck::WindowTitleEq {
                    title: "Page1-Receipt".into(),
                }),
                wait_for: None,
            },
            AcceptanceCriterion {
                id: "fin".into(),
                description: "Final page title".into(),
                tile: None,
                when: CriterionWhen::Final,
                check: Some(CriterionCheck::WindowTitleEq {
                    title: "Page1-Receipt".into(),
                }),
                wait_for: None,
            },
        ],
        targets: vec![TargetBinding {
            tile: None,
            target: "local:desktop".into(),
        }],
        rev: 0,
        has_pending_steer: false,
        has_unknown_delivery: false,
        binding: None,
        action_deliveries: Vec::new(),
        accepted_report: Some(AcceptedOperatorReport {
            report: ModelReportPayload {
                rev: 0,
                status: ModelReportStatus::Completed,
                summary: "两项都核对完成".into(),
                findings: vec![ModelFinding {
                    criterion_id: "fin".into(),
                    observed: "Page1-Receipt".into(),
                }],
                blocker: None,
                side_finds: Vec::new(),
            },
            final_sample: Some(final_sample_reverted),
            accepted_at_ms: 1_700_000_000_020,
        }),
        checkpoints,
        final_samples: Vec::new(),
        min_fresh_observation_id: None,
        actions_planned: 1,
        actions_executed: 1,
        cost_micro_usd: None,
        elapsed_ms: 42,
        artifacts: Vec::new(),
        warnings: Vec::new(),
        cleanup_confirmed: true,
        cancel_reason: None,
        host_blocker: None,
    });
    assert_eq!(receipt.verification_evidence[0].criterion_id, "cp");
    assert_eq!(
        receipt.verification_evidence[0].result,
        VerificationResult::Matched,
        "checkpoint criterion must stay matched after navigating away"
    );
    assert_eq!(receipt.verification_evidence[1].criterion_id, "fin");
    assert_eq!(
        receipt.verification_evidence[1].result,
        VerificationResult::Mismatch,
        "final criterion must NOT pass using stale mid-run checkpoint"
    );
    assert_eq!(receipt.status, OperatorStatus::Blocked);
    assert!(!receipt.verified);
}

// ---------------------------------------------------------------------------
// Test 4: SkyDive real bootstrap + session loop with scripted transport:
//   - continue_work:true does NOT hang up; continue_work:false closes cleanly
//   - pending steer rev blocks stale RemoteBatch (zero desktop input)
//   - missing send_user_message in negotiated tools fails cleanly
//   - pure non-desktop mosaic (`camera:test:...`) touches ZERO local desktop capture
// ---------------------------------------------------------------------------

struct ScriptedSkydiveTransport {
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<TransportEvent>>,
    tx: mpsc::UnboundedSender<TransportEvent>,
    sent_events: Arc<Mutex<Vec<String>>>,
    frames_sent: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    on_answer: Arc<dyn Fn(&mpsc::UnboundedSender<TransportEvent>) + Send + Sync>,
    on_send: Arc<dyn Fn(&str, &mpsc::UnboundedSender<TransportEvent>) + Send + Sync>,
}

impl SkydiveRtcTransport for ScriptedSkydiveTransport {
    fn selection(&self) -> RtcTrackSelection {
        RtcTrackSelection::NativeRust
    }

    fn create_offer(&self) -> TransportFuture<'_, String> {
        Box::pin(async { Ok("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n".into()) })
    }

    fn set_answer(&self, _sdp: String) -> TransportFuture<'_, ()> {
        (self.on_answer)(&self.tx);
        Box::pin(async { Ok(()) })
    }

    fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            self.sent_events.lock().unwrap().push(json.clone());
            (self.on_send)(&json, &self.tx);
            Ok(())
        })
    }

    fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
        Box::pin(async move { Ok(self.rx.lock().await.recv().await) })
    }

    fn push_video_rgb_or_i420(
        &self,
        _f: VideoPixelFormat,
        _w: u32,
        _h: u32,
        _d: Vec<u8>,
    ) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let n = self.frames_sent.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = self
                .tx
                .send(TransportEvent::VideoDelivered { frames_sent: n });
            Ok(())
        })
    }

    fn push_audio_pcm16(&self, _s: Vec<i16>) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn stats(&self) -> TransportFuture<'_, TransportStats> {
        Box::pin(async { Ok(TransportStats::default()) })
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        self.closed.store(true, Ordering::Release);
        let _ = self.tx.send(TransportEvent::Closed("closed".into()));
        Box::pin(async { Ok(()) })
    }
}

fn skydive_test_config(cpr_base_url: &str, key_env: &str) -> String {
    format!(
        r#"version = 1
local_only = true

[ui.skydive_gateway]
base_url = "{cpr_base_url}"
key_env = "{key_env}"

[skydive]
access_method = "relay"
headless = true
"#
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_skydive_graceful_close_rev_guard_and_pure_non_desktop_no_local_capture() {
    // Set an isolated test credential env var for the scripted SkyDive gateway.
    let key_env = "KIKIDIVE_OP_TEST_SKYDIVE_KEY";
    unsafe {
        std::env::set_var(key_env, "sk-test-skydive-offline-key-12345");
    }

    // Loopback CPR HTTP bootstrap endpoint accepting real SkydiveAppBootstrap JSON -> WebRTC answer JSON.
    let scenario = Arc::new(AtomicUsize::new(0));
    let scenario_for_http = Arc::clone(&scenario);
    let cpr_http = HttpFixture::start(move |req| {
        if req.method == "POST" {
            let mode = scenario_for_http.load(Ordering::Acquire);
            MockHttpResponse::json(
                201,
                json!({
                    "transport": {
                        "type": "webrtc",
                        "sdp": "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n"
                    },
                    "session": {
                        "id": format!("sd-op-sess-{mode}")
                    }
                }),
            )
            .with_header("x-cpr-skydive-media-mode", "cpr_relay")
        } else {
            MockHttpResponse::json(404, json!({"error": "not_found"}))
        }
    });

    let sent_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let closed_flag = Arc::new(AtomicBool::new(false));

    let sent_for_factory = Arc::clone(&sent_events);
    let closed_for_factory = Arc::clone(&closed_flag);
    let scenario_for_factory = Arc::clone(&scenario);
    let frames = Arc::new(AtomicU64::new(0));
    let frames_for_factory = frames.clone();
    let (session_tx, mut sessions) = mpsc::unbounded_channel();

    let factory: kiki_dive_cli::operator::SkydiveTransportFactory = Arc::new(move || {
        let (tx, rx) = mpsc::unbounded_channel();
        let mode = scenario_for_factory.load(Ordering::Acquire);
        if mode >= 2 {
            session_tx.send(tx.clone()).unwrap();
        }
        let stage = Arc::new(AtomicUsize::new(0));

        let on_answer: Arc<dyn Fn(&mpsc::UnboundedSender<TransportEvent>) + Send + Sync> =
            Arc::new(move |tx: &mpsc::UnboundedSender<TransportEvent>| {
                let tools = if mode == 0 {
                    // Scenario 0: missing `send_user_message` -> must fail cleanly!
                    json!(["surface_manage"])
                } else {
                    json!(["surface_manage", "send_user_message"])
                };
                let _ = tx.send(TransportEvent::DataChannelOpen);
                let _ = tx.send(TransportEvent::DataMessage(
                    json!({
                        "type": "session.created",
                        "session": {
                            "id": format!("sd-op-sess-{mode}"),
                            "tools": tools
                        }
                    })
                    .to_string(),
                ));
                if mode == 1 {
                    let progress = json!({
                        "rev": 0,
                        "summary": "正在核对监控画面。",
                        "findings": [{"criterion_id": "cam", "observed": "状态灯绿色"}]
                    });
                    let _ = tx.send(TransportEvent::DataMessage(
                        json!({
                            "type": "tool.call",
                            "call_id": "tc-prog-1",
                            "name": "send_user_message",
                            "arguments": {
                                "text": progress.to_string(),
                                "continue_work": true
                            }
                        })
                        .to_string(),
                    ));
                }
            });

        let on_send: Arc<dyn Fn(&str, &mpsc::UnboundedSender<TransportEvent>) + Send + Sync> =
            Arc::new(move |raw: &str, tx: &mpsc::UnboundedSender<TransportEvent>| {
                let Ok(val) = serde_json::from_str::<Value>(raw) else {
                    return;
                };
                let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                if ev_type == "tool.result.submit" && mode == 1 {
                    let s = stage.fetch_add(1, Ordering::SeqCst);
                    if s == 0 {
                        // Progress result sent and session stayed alive! Now send final report.
                        let final_report = json!({
                            "rev": 0,
                            "status": "completed",
                            "summary": "监控画面状态灯绿色已确认。",
                            "findings": [{"criterion_id": "cam", "observed": "状态灯绿色"}],
                            "blocker": null,
                            "side_finds": []
                        });
                        let _ = tx.send(TransportEvent::DataMessage(
                            json!({
                                "type": "tool.call",
                                "call_id": "tc-final-1",
                                "name": "send_user_message",
                                "arguments": {
                                    "text": final_report.to_string(),
                                    "continue_work": false
                                }
                            })
                            .to_string(),
                        ));
                    }
                }
            });

        Box::new(ScriptedSkydiveTransport {
            rx: tokio::sync::Mutex::new(rx),
            tx,
            sent_events: Arc::clone(&sent_for_factory),
            frames_sent: Arc::clone(&frames_for_factory),
            closed: Arc::clone(&closed_for_factory),
            on_answer,
            on_send,
        })
    });

    let cfg_toml = skydive_test_config(&cpr_http.base_url, key_env);
    let desktop = MutableAxDesktop::new("Local desktop", "unused");
    let runner = Arc::new(FormBOperatorRunner::new().with_skydive_transport_factory(factory));
    let daemon = LiveOperatorDaemon::start(&cfg_toml, desktop.clone(), Some(runner)).await;
    let client = LocalIpcClient::new(daemon.endpoint.clone());

    // Exclude the resident's startup discovery; count only work done by Operator.
    let startup_observations = desktop.observe_count();
    // Scenario 0: Missing `send_user_message` in negotiated tools -> fails cleanly.
    scenario.store(0, Ordering::Release);
    let contract_non_desktop: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 1,
        "engine": "skydive",
        "mode": "observe",
        "goal": "检查测试摄像头画面状态。",
        "surfaces": {
            "layout": "single",
            "main": "C1",
            "tiles": [{"id": "C1", "ref": "camera:test:desk-sim", "mode": "observe"}]
        },
        "acceptance_criteria": [{"id": "cam", "tile": "C1", "description": "确认状态灯"}]
    }))
    .expect("valid skydive contract");

    let task0 = JobRef(Uuid::new_v4());
    let resp0 = client
        .request(IpcRequest::OperatorStart {
            task_id: task0,
            contract: contract_non_desktop.clone(),
        })
        .await
        .expect("start task0");
    assert!(matches!(resp0, IpcResponse::OperatorTask(_)));

    let mut rx0 = client.watch_operator(task0, 0, None).await.expect("watch0");
    let mut receipt0 = None;
    while let Some(Ok(view)) = rx0.recv().await {
        if view.state == TaskState::Finished {
            receipt0 = view.receipt;
            break;
        }
    }
    let receipt0 = receipt0.expect("receipt0");
    assert_eq!(receipt0.status, OperatorStatus::Failed);
    assert_eq!(
        receipt0.blocker.as_ref().unwrap().code,
        "engine_error",
        "unexpected receipt0: {receipt0:?}"
    );

    // Scenario 1: Negotiates `send_user_message`, sends `continue_work:true` (stays alive!)
    // then `continue_work:false` -> closes cleanly, ZERO local desktop captures!
    scenario.store(1, Ordering::Release);
    sent_events.lock().unwrap().clear();
    let task1 = JobRef(Uuid::new_v4());
    let resp1 = client
        .request(IpcRequest::OperatorStart {
            task_id: task1,
            contract: contract_non_desktop,
        })
        .await
        .expect("start task1");
    assert!(matches!(resp1, IpcResponse::OperatorTask(_)));

    let mut rx1 = client.watch_operator(task1, 0, None).await.expect("watch1");
    let mut receipt1 = None;
    while let Some(Ok(view)) = rx1.recv().await {
        if view.state == TaskState::Finished {
            receipt1 = view.receipt;
            break;
        }
    }
    let receipt1 = receipt1.expect("receipt1");
    assert_eq!(
        receipt1.status,
        OperatorStatus::Completed,
        "skydive receipt1: {receipt1:?}"
    );
    assert!(receipt1.completed);
    // Pure visual criterion -> completed: true, verified: false, result: review
    assert!(!receipt1.verified);
    assert_eq!(
        receipt1.verification_evidence[0].result,
        VerificationResult::Review
    );
    assert_eq!(
        desktop.observe_count(),
        startup_observations,
        "pure non-desktop mosaic MUST perform ZERO local desktop captures"
    );
    assert_eq!(
        desktop.apply_count(),
        0,
        "observe SkyDive session MUST perform ZERO physical desktop inputs"
    );
    // Confirm Prompt 2 was carried in the real CPR HTTP bootstrap `session.context`
    // and both progress (`continue_work:true`) and final (`continue_work:false`) tool results were submitted!
    let cpr_reqs = cpr_http.requests();
    assert!(
        cpr_reqs
            .iter()
            .any(|r| r.body.contains("你是 Kiki Dive Operator")),
        "SkyDive CPR HTTP bootstrap must carry Prompt 2 in session.context"
    );
    let sent = sent_events.lock().unwrap().clone();
    let submit_count = sent
        .iter()
        .filter(|e| e.contains("\"tool.result.submit\""))
        .count();
    assert_eq!(
        submit_count, 2,
        "both continue_work:true progress and continue_work:false final must be submitted"
    );

    // Single display (no mosaic): require real video before the model asks to inspect.
    for (index, mode) in [(2, "observe"), (3, "execute")] {
        scenario.store(index, Ordering::Release);
        frames.store(0, Ordering::Release);
        sent_events.lock().unwrap().clear();
        let task_id = JobRef(Uuid::new_v4());
        let e1 = kiki_dive_cli::e1_client::E1Client::new(daemon.endpoint.clone());
        let original = e1.observe(CaptureRequest::default()).await.unwrap().observation_id;
        let initial = desktop.observe_count();
        let contract = serde_json::from_value(json!({
            "schema_version": 2, "engine": "skydive", "mode": mode, "target": "local:desktop",
            "goal": "Inspect the local screen", "budget": {"timeout_ms": 10000},
            "allowed_side_effects": if mode == "execute" { vec!["click"] } else { vec![] },
            "acceptance_criteria": [{"id": "cam", "description": "screen visible"}]
        })).unwrap();
        let started = client.request(IpcRequest::OperatorStart { task_id, contract }).await.unwrap();
        assert!(matches!(started, IpcResponse::OperatorTask(_)), "{started:?}");
        let peer = tokio::time::timeout(Duration::from_secs(4), sessions.recv()).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(4), async {
            while frames.load(Ordering::Acquire) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("single local desktop must continuously stream video");
        let before = desktop.observe_count();
        assert!(before >= initial + 2, "display probe and baseline capture");
        let mut updates = vec![json!({"op":"ready", "command_id":"inspect-local", "command":{"type":"inspect"}})];
        if mode == "observe" {
            updates.push(json!({"op":"ready", "command_id":"write-local", "command":{"type":"click", "x":4, "y":6}}));
        }
        peer.send(TransportEvent::DataMessage(json!({
            "type":"computer.commands", "batch_seq":1, "updates":updates,
        }).to_string())).unwrap();
        let ack = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let Some(ack) = sent_events.lock().unwrap().iter()
                    .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
                    .find(|event| event["type"] == "computer.command.results") {
                    return ack;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("inspect and rejected input must get an ACK");
        assert_eq!(ack["results"][0]["status"], "succeeded", "{ack}");
        assert_eq!(ack["results"][0]["command_id"], "inspect-local");
        if mode == "observe" {
            assert!(desktop.observe_count() > before, "Inspect must reach E1");
            assert_eq!(e1.status().await.unwrap().observation_id, Some(original), "passive captures must preserve a writer's observation");
            assert_eq!(ack["results"][1]["code"], "observe_mode_read_only", "{ack}");
            assert!(!daemon.server.domain_arbiter().has_active_write(&divekit_contract::PhysicalDomainKey::Local));
            assert_eq!(desktop.apply_count(), 0);
        }
        peer.send(TransportEvent::DataMessage(json!({
            "type":"tool.call", "call_id":"finish-local", "name":"send_user_message",
            "arguments":{"continue_work":false, "text":json!({
                "rev":0, "status":"completed", "summary":"Screen inspected",
                "findings":[{"criterion_id":"cam", "observed":"visible"}], "blocker":null, "side_finds":[]
            }).to_string()}
        }).to_string())).unwrap();
        let mut watch = client.watch_operator(task_id, 0, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while watch.recv().await.unwrap().unwrap().state != TaskState::Finished {}
        }).await.unwrap();
    }

    // Verify OperatorSessionGuard rev gating blocks inputs when task_rev > ack_rev.
    let task_rev = Arc::new(AtomicU64::new(1));
    let ack_rev = Arc::new(AtomicU64::new(0));
    let guard = cua_brain::skydive::OperatorSessionGuard {
        task_rev: Arc::clone(&task_rev),
        ack_rev: Arc::clone(&ack_rev),
        observe_only: false,
        is_terminal_accepted: Arc::new(|| false),
    };
    assert!(
        guard.blocks_input(),
        "unacknowledged steer rev must block device input"
    );
    ack_rev.store(1, Ordering::Release);
    assert!(
        !guard.blocks_input(),
        "once model acknowledges rev 1 via Progress, input unlocks"
    );

    daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Test 5: MCP stdio dynamic 6-tool vs 8-tool surface & operator_run/control
// ---------------------------------------------------------------------------

async fn mcp_rpc(
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    msg: Value,
) -> Value {
    let mut encoded = serde_json::to_string(&msg).unwrap();
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("mcp response timeout")
        .expect("read line")
        .expect("eof");
    serde_json::from_str(&line).expect("jsonrpc response")
}

async fn mcp_handshake(
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
) {
    let init = mcp_rpc(
        writer,
        lines,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "op-test", "version": "1.0"}
            }
        }),
    )
    .await;
    assert!(init.get("result").is_some(), "initialize failed: {init}");
    let notif = "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
    writer.write_all(notif.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_mcp_stdio_dynamic_6_vs_8_tools_and_oob_session_stop() {
    // 5a) Unmounted Form B daemon (no OperatorRunner -> operator_version: None) => 6 tools.
    let model = HttpFixture::start(|_| chat_text("ok"));
    let cfg_toml = local_byok_config(&model.base_url, "standard");
    let (desk_app, _) = shared_app_configs(&cfg_toml);
    let fake = Arc::new(FakeDesktop::new());
    fake.set_frame(non_blank_frame()).unwrap();
    let unmounted = FormBDaemon::start(&desk_app, fake.clone()).await;
    let ipc_unmounted: Arc<dyn kiki_dive_runtime::daemon::DaemonIpc> =
        Arc::new(LocalIpcClient::new(unmounted.endpoint.clone()));
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (r_srv, w_srv) = tokio::io::split(server_io);
    let (r_cli, mut w_cli) = tokio::io::split(client_io);
    let mut lines = BufReader::new(r_cli).lines();
    let srv_task =
        tokio::spawn(async move { serve_rw_over_ipc(ipc_unmounted, BufReader::new(r_srv), w_srv).await });

    mcp_handshake(&mut w_cli, &mut lines).await;
    let list_6 = mcp_rpc(
        &mut w_cli,
        &mut lines,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    )
    .await;
    let tools_6: Vec<&str> = list_6["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools_6.len(), 6, "unmounted daemon must expose 6 tools: {tools_6:?}");
    assert!(!tools_6.contains(&"operator_run"));
    assert!(!tools_6.contains(&"operator_control"));
    drop(w_cli);
    drop(lines);
    let _ = srv_task.await;
    unmounted.shutdown().await;

    // 5b) Pure `serve_rw` (no IPC control port) => also 6 tools.
    let desktop_ro = MutableAxDesktop::new("报告详情", "v3");
    let env_tmp = tempfile::tempdir().unwrap();
    let models_plain = kiki_dive_runtime::models::routing::build_models_for_app(
        &desk_app,
        &kiki_dive_runtime::config::EnvFileStore::new(env_tmp.path()),
    )
    .unwrap();
    let control_plain = ControlHandle::start_with_runtime(
        ControlConfig::from(&desk_app),
        desktop_ro.clone(),
        Arc::new(NoopOverlay::new()),
        None,
        models_plain,
        ControlRuntime::default(),
    )
    .await
    .unwrap();
    let (client_io2, server_io2) = tokio::io::duplex(64 * 1024);
    let (r_srv2, w_srv2) = tokio::io::split(server_io2);
    let (r_cli2, mut w_cli2) = tokio::io::split(client_io2);
    let mut lines2 = BufReader::new(r_cli2).lines();
    let srv_task2 =
        tokio::spawn(async move { serve_rw(control_plain, BufReader::new(r_srv2), w_srv2).await });
    mcp_handshake(&mut w_cli2, &mut lines2).await;
    let list_plain = mcp_rpc(
        &mut w_cli2,
        &mut lines2,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    )
    .await;
    assert_eq!(list_plain["result"]["tools"].as_array().unwrap().len(), 6);
    drop(w_cli2);
    drop(lines2);
    let _ = srv_task2.await;

    // 5c) Mounted Form B daemon over `serve_rw_over_ipc` => 8 tools, live `operator_run` + `operator_control` + `session_stop`!
    let mounted = LiveOperatorDaemon::start(&cfg_toml, desktop_ro.clone(), None).await;
    let ipc_mounted: Arc<dyn kiki_dive_runtime::daemon::DaemonIpc> =
        Arc::new(LocalIpcClient::new(mounted.endpoint.clone()));
    let (client_io3, server_io3) = tokio::io::duplex(64 * 1024);
    let (r_srv3, w_srv3) = tokio::io::split(server_io3);
    let (r_cli3, mut w_cli3) = tokio::io::split(client_io3);
    let mut lines3 = BufReader::new(r_cli3).lines();
    let srv_task3 =
        tokio::spawn(async move { serve_rw_over_ipc(ipc_mounted, BufReader::new(r_srv3), w_srv3).await });

    mcp_handshake(&mut w_cli3, &mut lines3).await;
    let list_8 = mcp_rpc(
        &mut w_cli3,
        &mut lines3,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    )
    .await;
    let tools_8: Vec<&str> = list_8["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools_8.len(), 8, "mounted daemon must expose 8 tools: {tools_8:?}");
    assert!(tools_8.contains(&"operator_run"));
    assert!(tools_8.contains(&"operator_control"));

    // Call `operator_run` (async TaskView), then `operator_control(status)` and `session_stop`.
    let tid = Uuid::new_v4();
    let run_res = mcp_rpc(
        &mut w_cli3,
        &mut lines3,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "operator_run",
                "arguments": {
                    "task_id": tid.to_string(),
                    "contract": {
                        "schema_version": 1,
                        "engine": "byok",
                        "mode": "observe",
                        "goal": "确认报告详情的版本字段为 v3。",
                        "acceptance_criteria": [{
                            "id": "version",
                            "description": "核对版本字段",
                            "check": {
                                "kind": "ax_value_eq",
                                "window_title": "报告详情",
                                "role": "TextField",
                                "label": "版本",
                                "value": "v3"
                            }
                        }]
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(
        run_res["result"]["structuredContent"]["task_id"],
        tid.to_string(),
        "operator_run response: {run_res}"
    );

    let status_res = mcp_rpc(
        &mut w_cli3,
        &mut lines3,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "operator_control",
                "arguments": {
                    "op": "status",
                    "task_id": tid.to_string(),
                    "after_seq": 0
                }
            }
        }),
    )
    .await;
    assert_eq!(
        status_res["result"]["structuredContent"]["task_id"],
        tid.to_string()
    );

    // Out-of-band `session_stop` stays callable cleanly.
    let stop_res = mcp_rpc(
        &mut w_cli3,
        &mut lines3,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {"name": "session_stop", "arguments": {}}
        }),
    )
    .await;
    assert!(stop_res.get("result").is_some(), "session_stop failed: {stop_res}");

    drop(w_cli3);
    drop(lines3);
    let _ = srv_task3.await;
    mounted.shutdown().await;
}

// ---------------------------------------------------------------------------
// Test 6: Secret sentinel scrubbed across every Operator output surface
// ---------------------------------------------------------------------------

#[test]
fn operator_secret_sentinel_redacted_across_all_outputs() {
    let sentinel = "sk-ant-api03-OPERATOR_SENTINEL_SECRET_99887766554433221100";
    let receipt = settle_operator_receipt(SettlementInput {
        schema_version: 1,
        task_id: Uuid::new_v4(),
        session_id: Some("sess-redact".into()),
        engine: OperatorEngine::Byok,
        mode: OperatorMode::Observe,
        execution_mode: ExecutionMode::default(),
        criteria: vec![AcceptanceCriterion {
            id: "c1".into(),
            description: "check secret handling".into(),
            tile: None,
            when: CriterionWhen::Final,
            check: None,
            wait_for: None,
        }],
        targets: vec![TargetBinding {
            tile: None,
            target: "local:desktop".into(),
        }],
        rev: 0,
        has_pending_steer: false,
        has_unknown_delivery: false,
        binding: None,
        action_deliveries: Vec::new(),
        accepted_report: Some(AcceptedOperatorReport {
            report: ModelReportPayload {
                rev: 0,
                status: ModelReportStatus::Blocked,
                summary: format!("Failed with bearer {sentinel}"),
                findings: vec![ModelFinding {
                    criterion_id: "c1".into(),
                    observed: format!("Observed token={sentinel}"),
                }],
                blocker: Some(ModelBlocker {
                    code: "evidence_missing".into(),
                    detail: format!("Upstream echoed {sentinel}"),
                    next_step: format!("Rotate {sentinel}"),
                }),
                side_finds: vec![ModelSideNote {
                    category: kiki_dive_runtime::daemon::SideFindCategory::Risk,
                    title: format!("Key {sentinel}"),
                    detail: format!("Found {sentinel} on screen"),
                    anchor: format!("panel/{sentinel}"),
                }],
            },
            final_sample: Some(HostObservationSample {
                observation_id: "77".into(),
                at_ms: 1_700_000_000_077,
                target: "local:desktop".into(),
                tile: None,
                derived_from_source: false,
                is_placeholder: false,
                active_window: None,
                accessibility: None,
                bound_monitor_id: None,
                observed_monitor_id: None,
                active_window_on_bound_monitor: None,
                ax_text_cap_chars: None,
                artifact_id: None,
                windows: None,
                ax_complete: false,
                observed_text: None,
            }),
            accepted_at_ms: 1_700_000_000_077,
        }),
        checkpoints: HashMap::new(),
        final_samples: Vec::new(),
        min_fresh_observation_id: None,
        actions_planned: 0,
        actions_executed: 0,
        cost_micro_usd: None,
        elapsed_ms: 12,
        artifacts: Vec::new(),
        warnings: vec![format!("warning leaked {sentinel}")],
        cleanup_confirmed: true,
        cancel_reason: None,
        host_blocker: None,
    });

    let serialized_receipt = serde_json::to_string(&receipt).unwrap();
    assert!(
        !serialized_receipt.contains(sentinel),
        "secret sentinel leaked in OperatorReceipt: {serialized_receipt}"
    );
    let resume_summary = receipt.to_resume_summary("local:desktop".into());
    let serialized_resume = serde_json::to_string(&resume_summary).unwrap();
    assert!(
        !serialized_resume.contains(sentinel),
        "secret sentinel leaked in OperatorResumeSummary: {serialized_resume}"
    );
    assert_eq!(receipt.side_finds.len(), 1);
    assert!(!receipt.side_finds[0].trusted);
}

// ---------------------------------------------------------------------------
// Test 7 (R1 OP-RUST-1, OP-RUST-2, OP-RUST-4):
//   - `operator status <missing_id> --follow` emits stdout RequestError JSON (`unknown_task`, admitted: false, exit 5)
//   - `operator status <id> --follow` on unreachable pipe emits stdout RequestError JSON (`service_unavailable`, admitted: false, exit 4)
//   - Concurrent `operator run` while slot is occupied returns `error: "busy"`, `admitted: false`, exit 5 (never `admission_unknown` / exit 1)
//   - Invalid `resume_from` returns `error: "resume_unavailable"`, `admitted: false`, exit 5
//   - Successful `steer` writes exactly ONE `steer:<sid>:queued` event (no double-write)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_cli_follow_errors_emit_stdout_json_and_busy_resume_exit_codes() {
    let hold_model = Arc::new(AtomicBool::new(true));
    let hold_ref = Arc::clone(&hold_model);
    let model = HttpFixture::start(move |req| {
        if req.method != "POST" || req.path != "/v1/chat/completions" {
            return MockHttpResponse::json(404, json!({"error": "not_found"}));
        }
        while hold_ref.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(30));
        }
        let report = json!({
            "rev": 1,
            "status": "completed",
            "summary": "纠偏后核对完成。",
            "findings": [{"criterion_id": "version", "observed": "v3"}],
            "blocker": null,
            "side_finds": []
        });
        chat_tool_call(
            "call_r2_done",
            "send_user_message",
            json!({"text": report.to_string(), "continue_work": false}),
        )
    });

    let cfg_toml = local_byok_config(&model.base_url, "standard");
    let desktop = MutableAxDesktop::new("报告详情", "v3");
    let daemon = LiveOperatorDaemon::start(&cfg_toml, desktop.clone(), None).await;
    let client_home = tempfile::tempdir().expect("client home");
    let ep = daemon.endpoint.to_string_lossy().into_owned();

    // 7a) OP-RUST-1: `status <missing_id> --follow` MUST emit single-line RequestError JSON on stdout + exit 5.
    let missing_id = Uuid::new_v4().to_string();
    let out_missing = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = ep.clone();
        let id = missing_id.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &["--ipc-endpoint", &ep, "operator", "status", &id, "--follow"],
                None,
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(
        out_missing.status.code(),
        Some(5),
        "unknown_task under --follow must exit 5; stderr={}",
        String::from_utf8_lossy(&out_missing.stderr)
    );
    let stdout_missing = String::from_utf8_lossy(&out_missing.stdout);
    let first_line = stdout_missing
        .lines()
        .next()
        .expect("status --follow error must write RequestError JSON line to stdout");
    let err_missing: kiki_dive_runtime::daemon::RequestError =
        serde_json::from_str(first_line).expect("parse stdout RequestError for unknown_task");
    assert!(!err_missing.ok);
    assert_eq!(err_missing.error, "unknown_task");
    assert_eq!(err_missing.admitted, Some(false));

    // 7b) OP-RUST-1: `status <id> --follow` on nonexistent IPC pipe MUST emit stdout JSON (`service_unavailable`, exit 4).
    let dead_ep = unique_pipe("r2-nonexistent").to_string_lossy().into_owned();
    let out_unavail = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = dead_ep.clone();
        let id = missing_id.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &["--ipc-endpoint", &ep, "operator", "status", &id, "--follow"],
                None,
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(out_unavail.status.code(), Some(4));
    let stdout_unavail = String::from_utf8_lossy(&out_unavail.stdout);
    let first_unavail = stdout_unavail
        .lines()
        .next()
        .expect("unreachable --follow must write RequestError JSON line to stdout");
    let err_unavail: kiki_dive_runtime::daemon::RequestError =
        serde_json::from_str(first_unavail).expect("parse stdout RequestError for service_unavailable");
    assert_eq!(err_unavail.error, "service_unavailable");
    assert_eq!(err_unavail.admitted, Some(false));

    // 7c) OP-RUST-2: Invalid `resume_from` returns `resume_unavailable`, `admitted: false`, exit 5.
    let bad_resume_contract = json!({
        "schema_version": 1,
        "engine": "byok",
        "mode": "observe",
        "goal": "尝试续接不存在的前置任务",
        "resume_from": Uuid::new_v4(),
        "acceptance_criteria": [{
            "id": "version",
            "description": "核对版本字段",
            "check": {
                "kind": "ax_value_eq",
                "window_title": "报告详情",
                "role": "TextField",
                "label": "版本",
                "value": "v3"
            }
        }]
    })
    .to_string();
    let out_resume = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = ep.clone();
        let body = bad_resume_contract.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &["--json", "--ipc-endpoint", &ep, "operator", "run", "--task", "-"],
                Some(&body),
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(
        out_resume.status.code(),
        Some(5),
        "resume_unavailable must exit 5; stdout={} stderr={}",
        String::from_utf8_lossy(&out_resume.stdout),
        String::from_utf8_lossy(&out_resume.stderr)
    );
    let err_resume: kiki_dive_runtime::daemon::RequestError =
        serde_json::from_str(String::from_utf8_lossy(&out_resume.stdout).trim())
            .expect("parse resume_unavailable RequestError");
    assert_eq!(err_resume.error, "resume_unavailable");
    assert_eq!(err_resume.admitted, Some(false));

    // 7d) OP-RUST-2 + OP-RUST-4: Start a long task with --detach, then hit concurrent busy slot AND steer once.
    let contract_json = json!({
        "schema_version": 1,
        "engine": "byok",
        "mode": "observe",
        "goal": "核对版本字段为 v3",
        "acceptance_criteria": [{
            "id": "version",
            "description": "核对版本字段",
            "check": {
                "kind": "ax_value_eq",
                "window_title": "报告详情",
                "role": "TextField",
                "label": "版本",
                "value": "v3"
            }
        }]
    })
    .to_string();
    let tid1 = Uuid::new_v4();
    let tid1_str = tid1.to_string();
    let out_detach = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = ep.clone();
        let body = contract_json.clone();
        let id = tid1_str.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &[
                    "--json",
                    "--ipc-endpoint",
                    &ep,
                    "operator",
                    "run",
                    "--task",
                    "-",
                    "--task-id",
                    &id,
                    "--detach",
                ],
                Some(&body),
            )
        }
    })
    .await
    .unwrap();
    assert!(out_detach.status.success());

    // Concurrent second task must get `busy`, `admitted: false`, exit 5 (NOT `admission_unknown` / exit 1).
    let out_busy = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = ep.clone();
        let body = contract_json.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &["--json", "--ipc-endpoint", &ep, "operator", "run", "--task", "-"],
                Some(&body),
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(
        out_busy.status.code(),
        Some(5),
        "busy slot must exit 5; stdout={} stderr={}",
        String::from_utf8_lossy(&out_busy.stdout),
        String::from_utf8_lossy(&out_busy.stderr)
    );
    let err_busy: kiki_dive_runtime::daemon::RequestError =
        serde_json::from_str(String::from_utf8_lossy(&out_busy.stdout).trim())
            .expect("parse busy RequestError");
    assert_eq!(err_busy.error, "busy");
    assert_eq!(err_busy.admitted, Some(false));

    // Steer the running task once and verify only ONE `steer:<sid>:queued` event is written!
    let sid = Uuid::new_v4();
    let sid_str = sid.to_string();
    let out_steer = tokio::task::spawn_blocking({
        let home = client_home.path().to_path_buf();
        let ep = ep.clone();
        let id = tid1_str.clone();
        let sid_s = sid_str.clone();
        move || {
            run_cli_with_stdin(
                &home,
                &[
                    "--json",
                    "--ipc-endpoint",
                    &ep,
                    "operator",
                    "steer",
                    &id,
                    "--text",
                    "确认后立即结束",
                    "--submission-id",
                    &sid_s,
                ],
                None,
            )
        }
    })
    .await
    .unwrap();
    assert!(
        out_steer.status.success(),
        "steer failed: {}",
        String::from_utf8_lossy(&out_steer.stderr)
    );
    let ack: SteerAck =
        serde_json::from_str(String::from_utf8_lossy(&out_steer.stdout).trim()).unwrap();
    assert_eq!(ack.rev, 1);
    assert_eq!(ack.delivery, SteerDelivery::Queued);

    let view = match LocalIpcClient::new(daemon.endpoint.clone())
        .request(IpcRequest::OperatorControl(
            kiki_dive_runtime::daemon::OperatorControl::Status {
                task_id: tid1,
                after_seq: Some(0),
                limit: None,
            },
        ))
        .await
        .expect("status ipc after steer")
    {
        IpcResponse::OperatorTask(v) => v,
        other => panic!("expected OperatorTask view, got {other:?}"),
    };
    let marker = format!("steer:{sid}:queued");
    assert_eq!(
        view.events.iter().filter(|e| e.message == marker).count(),
        1,
        "each accepted steer must write exactly one progress event, got {:?}",
        view.events
    );

    hold_model.store(false, Ordering::Release);
    let mut rx = LocalIpcClient::new(daemon.endpoint.clone())
        .watch_operator(JobRef(tid1), 0, None)
        .await
        .unwrap();
    while let Some(Ok(v)) = rx.recv().await {
        if v.state == TaskState::Finished {
            break;
        }
    }
    daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Test 8 (R1 OP-RUST-3 + SkyDive `evidence_mode: "screenshot"`):
//   Mosaic `surfaces: [S1=display:primary, C1=camera:test:desk-sim]` with `when: "final"`
//   `window_title_eq` on `S1` settles `Matched` (NOT `evidence_missing`) AND writes real
//   on-disk screenshot artifacts for `evidence_mode: "screenshot"`.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_skydive_mosaic_local_display_window_check_and_screenshot_artifacts() {
    let key_env = "RUSTCUA_TEST_OP_SKYDIVE_MOSAIC_KEY";
    unsafe {
        std::env::set_var(key_env, "test-skydive-mosaic-token");
    }

    let cpr_http = HttpFixture::start(move |req| {
        if req.method == "POST" {
            MockHttpResponse::json(
                201,
                json!({
                    "transport": {
                        "type": "webrtc",
                        "sdp": "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n"
                    },
                    "session": {
                        "id": "sd-mosaic-sess-1"
                    }
                }),
            )
            .with_header("x-cpr-skydive-media-mode", "cpr_relay")
        } else {
            MockHttpResponse::json(404, json!({"error": "not_found"}))
        }
    });

    let sent_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let closed_flag = Arc::new(AtomicBool::new(false));
    let sent_for_factory = Arc::clone(&sent_events);
    let closed_for_factory = Arc::clone(&closed_flag);

    let factory: kiki_dive_cli::operator::SkydiveTransportFactory = Arc::new(move || {
        let (tx, rx) = mpsc::unbounded_channel();
        let on_answer: Arc<dyn Fn(&mpsc::UnboundedSender<TransportEvent>) + Send + Sync> =
            Arc::new(move |tx: &mpsc::UnboundedSender<TransportEvent>| {
                let _ = tx.send(TransportEvent::DataChannelOpen);
                let _ = tx.send(TransportEvent::DataMessage(
                    json!({
                        "type": "session.created",
                        "session": {
                            "id": "sd-mosaic-sess-1",
                            "tools": ["surface_manage", "send_user_message"]
                        }
                    })
                    .to_string(),
                ));
                let final_report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": "S1 主屏窗口标题与 C1 画面均已核对。",
                    "findings": [
                        {"criterion_id": "win_s1", "observed": "Settings"},
                        {"criterion_id": "cam_c1", "observed": "模拟画面正常"}
                    ],
                    "blocker": null,
                    "side_finds": []
                });
                let _ = tx.send(TransportEvent::DataMessage(
                    json!({
                        "type": "tool.call",
                        "call_id": "tc-mosaic-final",
                        "name": "send_user_message",
                        "arguments": {
                            "text": final_report.to_string(),
                            "continue_work": false
                        }
                    })
                    .to_string(),
                ));
            });
        let on_send: Arc<dyn Fn(&str, &mpsc::UnboundedSender<TransportEvent>) + Send + Sync> =
            Arc::new(|_, _| {});
        Box::new(ScriptedSkydiveTransport {
            rx: tokio::sync::Mutex::new(rx),
            tx,
            sent_events: Arc::clone(&sent_for_factory),
            frames_sent: Arc::new(AtomicU64::new(0)),
            closed: Arc::clone(&closed_for_factory),
            on_answer,
            on_send,
        })
    });

    let cfg_toml = skydive_test_config(&cpr_http.base_url, key_env);
    let desktop = MutableAxDesktop::new("Settings", "v3");
    let runner = Arc::new(FormBOperatorRunner::new().with_skydive_transport_factory(factory));
    let daemon = LiveOperatorDaemon::start(&cfg_toml, desktop.clone(), Some(runner)).await;
    let client = LocalIpcClient::new(daemon.endpoint.clone());

    let contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 1,
        "engine": "skydive",
        "mode": "observe",
        "evidence_mode": "screenshot",
        "goal": "核对主屏 Settings 窗口与测试摄像头画面。",
        "surfaces": {
            "layout": "split",
            "main": "S1",
            "tiles": [
                {"id": "S1", "ref": "display:primary", "mode": "observe"},
                {"id": "C1", "ref": "camera:test:desk-sim", "mode": "observe"}
            ]
        },
        "acceptance_criteria": [
            {
                "id": "win_s1",
                "tile": "S1",
                "when": "final",
                "description": "核对 S1 活动窗口标题为 Settings",
                "check": {"kind": "window_title_eq", "title": "Settings"}
            },
            {
                "id": "cam_c1",
                "tile": "C1",
                "when": "final",
                "description": "核对 C1 摄像头画面"
            }
        ]
    }))
    .expect("valid mosaic contract");

    let tid = JobRef(Uuid::new_v4());
    let resp = client
        .request(IpcRequest::OperatorStart {
            task_id: tid,
            contract,
        })
        .await
        .expect("start mosaic task");
    assert!(matches!(resp, IpcResponse::OperatorTask(_)));

    let mut rx = client.watch_operator(tid, 0, None).await.expect("watch");
    let mut receipt = None;
    while let Some(Ok(view)) = rx.recv().await {
        if view.state == TaskState::Finished {
            receipt = view.receipt;
            break;
        }
    }
    let receipt = receipt.expect("mosaic receipt");
    assert_eq!(
        receipt.status,
        OperatorStatus::Completed,
        "mosaic local display window_title_eq must settle Completed, got {receipt:?}"
    );
    assert!(receipt.completed);
    let ev_s1 = receipt
        .verification_evidence
        .iter()
        .find(|e| e.criterion_id == "win_s1")
        .expect("win_s1 evidence");
    assert_eq!(
        ev_s1.result,
        VerificationResult::Matched,
        "S1 window_title_eq must be Matched (not Missing from empty router snapshot): {ev_s1:?}"
    );
    assert_eq!(ev_s1.observed, "Settings");
    assert!(
        !receipt.artifacts.is_empty(),
        "SkyDive evidence_mode=screenshot must persist on-disk screenshot artifacts: {receipt:?}"
    );
    for art in &receipt.artifacts {
        assert!(
            std::fs::metadata(&art.path).is_ok(),
            "artifact file must exist on disk: {}",
            art.path
        );
    }
    daemon.shutdown().await;
}

// ---------------------------------------------------------------------------
// Test 9 (R1 OP-RUST-4):
//   Late `steer` arriving during the post-`send_user_message` pre-release finalization
//   window returns `task_finished`, does NOT bump `rev`, and leaves the completed task
//   settled as `Completed` + `verified: true` (never corrupted to `Blocked`).
// ---------------------------------------------------------------------------

struct DelayedFinalObserveDesktop {
    inner: Arc<MutableAxDesktop>,
    in_final_window: Arc<tokio::sync::Notify>,
    release_final_window: Arc<tokio::sync::Notify>,
    armed: Arc<AtomicBool>,
    post_arm_calls: Arc<AtomicUsize>,
}

impl DelayedFinalObserveDesktop {
    async fn maybe_pause_final(&self) {
        if self.armed.load(Ordering::Acquire) {
            // Call 0 after arming is `final_hook` inside `send_user_message`;
            // Call 1 after arming is `pre_release_operator_sample` right after
            // `send_user_message(continue_work: false)` has already accepted the final report!
            if self.post_arm_calls.fetch_add(1, Ordering::AcqRel) == 1 {
                self.in_final_window.notify_one();
                self.release_final_window.notified().await;
            }
        }
    }
}

impl DesktopBackend for DelayedFinalObserveDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            self.maybe_pause_final().await;
            self.inner.observe(request).await
        })
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            self.maybe_pause_final().await;
            self.inner.observe_passive(request).await
        })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.inner.apply(observation_id, primitive, cancellation_token)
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
        window_id: Option<&str>,
        max_nodes: u32,
    ) -> BoxFuture<'_, AxSummary> {
        self.inner.accessibility_summary(window_id, max_nodes)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_late_steer_during_finalization_does_not_corrupt_completed_receipt() {
    let armed = Arc::new(AtomicBool::new(false));
    let in_final_window = Arc::new(tokio::sync::Notify::new());
    let release_final_window = Arc::new(tokio::sync::Notify::new());

    let armed_for_model = Arc::clone(&armed);
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let model = HttpFixture::start(move |req| {
        if req.method != "POST" || req.path != "/v1/chat/completions" {
            return MockHttpResponse::json(404, json!({"error": "not_found"}));
        }
        let n = calls_ref.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            armed_for_model.store(true, Ordering::Release);
            let report = json!({
                "rev": 0,
                "status": "completed",
                "summary": "版本字段核对为 v3。",
                "findings": [{"criterion_id": "version", "observed": "v3"}],
                "blocker": null,
                "side_finds": []
            });
            chat_tool_call(
                "call_late_steer_final",
                "send_user_message",
                json!({"text": report.to_string(), "continue_work": false}),
            )
        } else {
            chat_text("done")
        }
    });

    let cfg_toml = local_byok_config(&model.base_url, "standard");
    let base_desktop = MutableAxDesktop::new("报告详情", "v3");
    let delayed_desktop = Arc::new(DelayedFinalObserveDesktop {
        inner: base_desktop,
        in_final_window: Arc::clone(&in_final_window),
        release_final_window: Arc::clone(&release_final_window),
        armed: Arc::clone(&armed),
        post_arm_calls: Arc::new(AtomicUsize::new(0)),
    });
    let daemon = LiveOperatorDaemon::start(&cfg_toml, delayed_desktop, None).await;
    let client = LocalIpcClient::new(daemon.endpoint.clone());

    let tid = Uuid::new_v4();
    let contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 1,
        "engine": "byok",
        "mode": "observe",
        "goal": "核对报告详情的版本字段为 v3",
        "acceptance_criteria": [{
            "id": "version",
            "description": "核对版本字段",
            "check": {
                "kind": "ax_value_eq",
                "window_title": "报告详情",
                "role": "TextField",
                "label": "版本",
                "value": "v3"
            }
        }]
    }))
    .unwrap();

    let started = client
        .request(IpcRequest::OperatorStart {
            task_id: JobRef(tid),
            contract,
        })
        .await
        .expect("start task");
    assert!(matches!(started, IpcResponse::OperatorTask(_)));

    // Wait until execution is deterministically paused inside the post-turn pre-release window!
    tokio::time::timeout(Duration::from_secs(10), in_final_window.notified())
        .await
        .expect("entered pre-release finalization window");

    // Fire a late steer right inside the finalization window!
    let late_resp = client
        .request(IpcRequest::OperatorControl(kiki_dive_runtime::daemon::OperatorControl::Steer {
            task_id: tid,
            text: "too late steer".into(),
            submission_id: Some(Uuid::new_v4()),
        }))
        .await
        .expect("late steer ipc");
    assert!(
        matches!(late_resp, IpcResponse::Error { ref code, .. } if code == "task_finished"),
        "late steer during finalization must return task_finished, got {late_resp:?}"
    );

    // Let pre-release observation complete and check the final settled receipt.
    release_final_window.notify_one();
    let mut rx = client.watch_operator(JobRef(tid), 0, None).await.unwrap();
    let mut final_receipt = None;
    while let Some(Ok(view)) = rx.recv().await {
        if view.state == TaskState::Finished {
            final_receipt = view.receipt;
            break;
        }
    }
    let receipt = final_receipt.expect("final receipt");
    assert_eq!(
        receipt.status,
        OperatorStatus::Completed,
        "late failed steer MUST NOT corrupt completed receipt into Blocked: {receipt:?}"
    );
    assert!(receipt.completed);
    assert!(receipt.verified);
    assert_eq!(receipt.rev, 0);

    daemon.shutdown().await;
}
