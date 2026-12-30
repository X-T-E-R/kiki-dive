//! End-to-end tests for `kikidive run --prompt` against real local services.
//!
//! These tests attach the single binary to a real Form B resident service
//! (backed by a real E1 control runtime and a fake desktop), call a loopback
//! OpenAI-compatible model fixture, and verify the redacted JSON result, the
//! desktop primitives, the telemetry ledger, the usage meter cost and the
//! persisted read-only replay guard.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use divekit_contract::{CoreIpcRequest, CoreIpcResponse, SessionState};
use kiki_dive_runtime::cli::ExitStatusCode;
use kiki_dive_runtime::daemon::{CoreLocalIpcClient, DaemonIpc as _, IpcRequest, IpcResponse, LocalIpcClient};
use divekit_desktop::desktop::{DesktopBackend, FakeDesktop, MouseButton, Primitive};
use kiki_dive_runtime::telemetry::JsonlLedger;
use kiki_dive_cli::replay::{
    ContinuationGuard, REPLAY_GUARD_FILE, load_replay_guard, read_b1_task_evidence,
    save_replay_guard,
};
use serde_json::{Value, json};
use uuid::Uuid;

mod support;
use support::{
    FormBDaemon, HttpFixture, MockHttpResponse, binary, isolated_home, non_blank_frame,
    shared_app_configs,
};

const MODEL_DONE: &str = "done";
const MODEL_TOOL_CALL_ID: &str = "call_desktop_1";
const MODEL_TOOL_ARGS: &str = r#"{"steps":[{"op":"move","target":{"x":0.25,"y":0.5}},{"op":"click","target":{"x":0.25,"y":0.5},"button":"left","count":1},{"op":"text","text":"hello"}]}"#;

fn chat_completion_text(content: &str) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": "chatcmpl-test-done",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 100,
                "total_tokens": 1100
            }
        }),
    )
}

fn chat_completion_tool_call() -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": "chatcmpl-test-tool-1",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": MODEL_TOOL_CALL_ID,
                        "type": "function",
                        "function": {
                            "name": "desktop_act",
                            "arguments": MODEL_TOOL_ARGS
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 100,
                "total_tokens": 1100
            }
        }),
    )
}

fn local_model_config(endpoint: &str) -> String {
    format!(
        r#"version = 1
local_only = true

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

fn cloud_resident_config(endpoint: &str) -> String {
    format!(
        r#"version = 1
local_only = false

[providers.openai]
kind = "openai-compat"
model = "gpt-5"
endpoint = "{endpoint}/v1"

[routing]
speech = "disabled"
brain = "openai"
decide = "local"
motor = "direct"
verify = "os"
"#
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_prompt_uses_the_selected_local_route_e1_and_records_evidence() {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                chat_completion_tool_call()
            } else {
                chat_completion_text(MODEL_DONE)
            }
        } else {
            MockHttpResponse::json(
                404,
                json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });
    let config_toml = local_model_config(&model.base_url);
    let (desk_app, _brain_app) = shared_app_configs(&config_toml);
    let fake = Arc::new(FakeDesktop::new());
    fake.set_frame(non_blank_frame()).expect("seed fake desktop frame");
    let fake_arc: Arc<FakeDesktop> = Arc::clone(&fake);
    let desktop: Arc<dyn DesktopBackend> = fake_arc;
    let daemon = FormBDaemon::start(&desk_app, desktop).await;

    let home = tempfile::tempdir().expect("temp home");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");
    let endpoint = daemon.endpoint.clone();

    let mut command = binary();
    isolated_home(&mut command, home.path());
    let output = tokio::task::spawn_blocking(move || {
        command
            .arg("run")
            .arg("--config")
            .arg(&config_path)
            .args(["--prompt", "do the thing", "--headless", "--json", "--ipc-endpoint"])
            .arg(&endpoint)
            .output()
            .expect("run kikidive run --prompt")
    })
    .await
    .expect("join run command");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        output.status.success(),
        "run --prompt failed (status {:?})\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code()
    );
    let value: Value = serde_json::from_str(stdout.trim()).expect("run --json emits JSON");
    assert_eq!(value["route"], "local/gpt-4o");
    assert_eq!(value["provider"], "local");
    assert_eq!(value["model"], "gpt-4o");
    assert_eq!(value["local_only"], true);
    assert_eq!(value["summary"], "done");
    assert_eq!(value["actions_planned"], 3);
    assert_eq!(value["actions_executed"], 3);
    assert_eq!(value["cost_micro_usd"], 7_000);
    assert_eq!(value["usage"]["input_tokens"], 2_000);
    assert_eq!(value["usage"]["output_tokens"], 200);
    assert_eq!(value["usage"]["total_tokens"], 2_200);
    assert_eq!(value["replay_completed"], false);
    assert_eq!(value["replay_elapsed_ms"], 0);

    let evidence = &value["evidence"];
    assert_eq!(evidence["schema_version"], 1);
    assert_eq!(evidence["model_route"]["role"], "brain");
    assert_eq!(evidence["model_route"]["provider"], "local");
    assert_eq!(evidence["model_route"]["model"], "gpt-4o");
    assert_eq!(evidence["cost_micro_usd"], 7_000);
    assert!(evidence["replay"].is_null());
    let frame_id = evidence["action_receipt"]["observation_id"]
        .as_u64()
        .expect("action receipt observation id");
    assert!(frame_id > 0);

    // The loopback model was called once to plan and once for the bounded
    // feedback round before replying with no further actions.
    let requests = model.requests();
    assert_eq!(requests.len(), 2, "expected two model requests: {requests:?}");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/chat/completions");
    let body: Value = serde_json::from_str(&requests[0].body).expect("chat request JSON");
    assert_eq!(body["model"], "gpt-4o");
    assert_eq!(body["stream"], true);
    let tools = body["tools"].as_array().expect("native tools array");
    assert!(
        tools.iter().any(|tool| tool["function"]["name"] == "desktop_act"),
        "chat request must declare native desktop_act tool: {tools:?}"
    );
    assert!(
        tools.iter().any(|tool| tool["function"]["name"] == "desktop_observe"),
        "chat request must declare native desktop_observe tool: {tools:?}"
    );
    let messages = body["messages"].as_array().expect("messages array");
    assert!(
        ["do the thing", r#"\"frame\":\"v1\""#].iter().all(|said| {
            messages
                .iter()
                .any(|message| message["role"] == "user" && message["content"].to_string().contains(said))
        }),
        "chat request must carry the user prompt and what is on the screen"
    );
    let round2_body: Value = serde_json::from_str(&requests[1].body).expect("round 2 JSON");
    let round2_messages = round2_body["messages"].as_array().expect("round 2 messages");
    assert!(
        round2_messages.iter().any(|message| {
            message["role"] == "tool" && message["tool_call_id"] == MODEL_TOOL_CALL_ID
        }),
        "round 2 must feed back tool_result with original tool_call_id: {round2_messages:?}"
    );

    // E1 executed the planned actions against the desktop.
    let recorded = fake.recorded();
    assert_eq!(recorded.len(), 3, "expected 3 primitives: {recorded:?}");
    check_move(&recorded[0], 0.25, 0.5).expect("first primitive is Move");
    check_click(&recorded[1], 0.25, 0.5, MouseButton::Left, 1)
        .expect("second primitive is Click");
    check_text(&recorded[2], "hello").expect("third primitive is Text");

    // The telemetry ledger carries the B1 evidence, the priced usage row and
    // the read-only replay history.
    let run_dir = home.path().join(".kikidive").join("run");
    let ledger = JsonlLedger::new(home.path().join(".kikidive").join("telemetry"))
        .expect("ledger");
    let rows = read_b1_task_evidence(&ledger).expect("read B1 evidence");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].cost_micro_usd, 7_000);
    assert_eq!(rows[0].model_route.provider, "local");
    assert_eq!(rows[0].model_route.model, "gpt-4o");
    assert!(rows[0].replay.is_none());
    assert_eq!(
        rows[0]
            .action_receipt
            .as_ref()
            .map(|receipt| receipt.observation_id),
        Some(frame_id)
    );
    let usage = ledger.usage_records(1).expect("usage records");
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].role, "brain");
    assert_eq!(usage[0].provider, "local");
    assert_eq!(usage[0].model, "gpt-4o");
    assert_eq!(usage[0].input_tokens, 2_000);
    assert_eq!(usage[0].output_tokens, 200);
    assert_eq!(usage[0].micro_usd, Some(7_000));
    let history = ledger.history_records(1).expect("history records");
    assert_eq!(history.len(), 1);
    let session_id = Uuid::parse_str(value["session_id"].as_str().expect("session id"))
        .expect("session id uuid");
    assert_eq!(history[0].session_id, session_id);
    assert_eq!(history[0].steps.steps().len(), 3);
    assert!(
        history[0].steps.steps().iter().all(|step| {
            step.disposition == kiki_dive_runtime::telemetry::history::HistoryDisposition::Executed
                && !step.confirmed
        }),
        "submitted actions are Executed and never reported as confirmed"
    );

    // `run` no longer starts a visual replay or persists a replay guard.
    assert!(
        load_replay_guard(&run_dir)
            .expect("load replay guard")
            .is_none(),
        "run must not persist a visual replay guard"
    );

    daemon.shutdown().await;
}

/// What the model points at lands on a whole pixel.
const ONE_PIXEL: f64 = 1.0 / 720.0;

/// The user takes the keyboard and mouse in the middle of a step and gives them
/// back. The assistant learns why the step was cut, looks again and goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_turn_goes_on_after_the_user_took_over_and_gave_back() {
    let act = |id: &str, steps: Value| {
        let arguments = json!({ "steps": steps }).to_string();
        let call = json!({"index": 0, "id": id, "type": "function",
            "function": {"name": "desktop_act", "arguments": arguments}});
        MockHttpResponse::json(
            200,
            json!({
                "id": id, "object": "chat.completion",
                "choices": [{"index": 0, "finish_reason": "tool_calls",
                    "message": {"role": "assistant", "content": "", "tool_calls": [call]}}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11}
            }),
        )
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let asked = Arc::clone(&calls);
    let (given_back, wait_for_it) = std::sync::mpsc::channel::<()>();
    let wait_for_it = std::sync::Mutex::new(wait_for_it);
    let model = HttpFixture::start(move |_| match calls.fetch_add(1, Ordering::SeqCst) {
        0 => act("call_wait", json!([{"op": "wait_ms", "ms": 20_000}, {"op": "text", "text": "cut"}])),
        1 => {
            let _ = wait_for_it.lock().unwrap().recv_timeout(std::time::Duration::from_secs(20));
            act("call_again", json!([{"op": "text", "text": "again"}]))
        }
        _ => chat_completion_text(MODEL_DONE),
    });
    let config_toml = local_model_config(&model.base_url);
    let (desk_app, _brain_app) = shared_app_configs(&config_toml);
    let fake = Arc::new(FakeDesktop::new());
    fake.set_frame(non_blank_frame()).expect("seed fake desktop frame");
    let desktop: Arc<dyn DesktopBackend> = fake.clone();
    let daemon = FormBDaemon::start(&desk_app, desktop).await;
    let home = tempfile::tempdir().expect("temp home");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");

    let mut command = binary();
    isolated_home(&mut command, home.path());
    let endpoint = daemon.endpoint.clone();
    let run = tokio::task::spawn_blocking(move || {
        command
            .arg("run")
            .arg("--config")
            .arg(&config_path)
            .args(["--prompt", "do the thing", "--headless", "--json", "--ipc-endpoint"])
            .arg(&endpoint)
            .output()
            .expect("run kikidive run --prompt")
    });

    let user = LocalIpcClient::new(daemon.endpoint.clone());
    let core = CoreLocalIpcClient::new(daemon.endpoint.clone());
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let status = core.request(CoreIpcRequest::Status).await.expect("status");
        let CoreIpcResponse::Status { session, .. } = status else {
            panic!("expected a status, got {status:?}")
        };
        if session.state == SessionState::Running {
            break;
        }
        assert!(tokio::time::Instant::now() < until, "the step never started: {session:?}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    for request in [IpcRequest::Pause, IpcRequest::Resume] {
        let answer = user.request(request).await.expect("pause and resume");
        assert!(matches!(answer, IpcResponse::Accepted), "{answer:?}");
        while asked.load(Ordering::SeqCst) < 2 {
            assert!(tokio::time::Instant::now() < until, "the model was not told");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    given_back.send(()).expect("the model waits");

    let output = run.await.expect("join run command");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(output.status.success(), "stdout: {stdout}\nstderr: {stderr}");
    let result: Value = serde_json::from_str(stdout.trim()).expect("run --json emits JSON");
    assert_eq!(result["summary"], "done");
    assert_eq!(result["warnings"].as_array().map_or(0, Vec::len), 0, "{result}");
    let requests = model.requests();
    assert!(requests[1].body.contains("human_takeover_active"), "{}", requests[1].body);
    let recorded = fake.recorded();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    check_text(&recorded[0], "again").expect("only what came after was typed");
    daemon.shutdown().await;
}

fn check_move(primitive: &Primitive, x: f64, y: f64) -> Result<(), String> {
    match primitive {
        Primitive::Move { point } => {
            if (point.x - x).abs() < ONE_PIXEL && (point.y - y).abs() < ONE_PIXEL {
                Ok(())
            } else {
                Err(format!("move point {:?}", (point.x, point.y)))
            }
        }
        other => Err(format!("expected Move, got {other:?}")),
    }
}

fn check_click(
    primitive: &Primitive,
    x: f64,
    y: f64,
    button: MouseButton,
    count: u8,
) -> Result<(), String> {
    match primitive {
        Primitive::Click {
            point,
            button: actual_button,
            count: actual_count,
        } if (point.x - x).abs() < ONE_PIXEL
            && (point.y - y).abs() < ONE_PIXEL
            && *actual_button == button
            && *actual_count == count =>
        {
            Ok(())
        }
        other => Err(format!("expected Click, got {other:?}")),
    }
}

fn check_text(primitive: &Primitive, expected: &str) -> Result<(), String> {
    match primitive {
        Primitive::Text(text) if text == expected => Ok(()),
        other => Err(format!("expected Text({expected}), got {other:?}")),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_prompt_refuses_a_resident_bound_to_a_conflicting_route() {
    let resident_model = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            chat_completion_tool_call()
        } else {
            MockHttpResponse::json(
                404,
                json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });
    let cli_model = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            chat_completion_tool_call()
        } else {
            MockHttpResponse::json(
                404,
                json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });

    let server_toml = cloud_resident_config(&resident_model.base_url);
    let (server_app, _) = shared_app_configs(&server_toml);
    let fake = Arc::new(FakeDesktop::new());
    let fake_arc: Arc<FakeDesktop> = Arc::clone(&fake);
    let desktop: Arc<dyn DesktopBackend> = fake_arc;
    let daemon = FormBDaemon::start(&server_app, desktop).await;

    let home = tempfile::tempdir().expect("temp home");
    let cli_toml = local_model_config(&cli_model.base_url);
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &cli_toml).expect("write config");
    let endpoint = daemon.endpoint.clone();

    let mut command = binary();
    isolated_home(&mut command, home.path());
    let output = tokio::task::spawn_blocking(move || {
        command
            .arg("run")
            .arg("--config")
            .arg(&config_path)
            .args(["--prompt", "do the thing", "--headless", "--json", "--ipc-endpoint"])
            .arg(&endpoint)
            .output()
            .expect("run kikidive run --prompt")
    })
    .await
    .expect("join run command");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(!output.status.success(), "conflicting routes must fail: {stdout}");
    assert_eq!(
        output.status.code(),
        Some(i32::from(ExitStatusCode::Blocked as u8)),
        "route policy conflict must exit Blocked\nstdout: {stdout}\nstderr: {stderr}"
    );
    let value: Value = serde_json::from_str(stdout.trim()).expect("failure emits JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"], "route_policy_conflict");
    let detail = value["detail"].as_str().expect("error detail");
    assert!(
        detail.contains("openai/gpt-5") && detail.contains("local/gpt-4o"),
        "detail must name both routes: {detail}"
    );
    assert_eq!(
        resident_model.request_count(),
        0,
        "conflicting resident must not call its model"
    );
    assert_eq!(
        cli_model.request_count(),
        0,
        "conflicting run must not call the CLI model"
    );
    assert!(
        fake.recorded().is_empty(),
        "conflicting run must not touch the desktop: {:?}",
        fake.recorded()
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_prompt_consumes_a_persisted_replay_guard_with_a_fresh_e1_observation() {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                chat_completion_tool_call()
            } else {
                chat_completion_text(MODEL_DONE)
            }
        } else {
            MockHttpResponse::json(
                404,
                json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });
    let config_toml = local_model_config(&model.base_url);
    let (desk_app, _brain_app) = shared_app_configs(&config_toml);
    let fake = Arc::new(FakeDesktop::new());
    fake.set_frame(non_blank_frame()).expect("seed fake desktop frame");
    let fake_arc: Arc<FakeDesktop> = Arc::clone(&fake);
    let desktop: Arc<dyn DesktopBackend> = fake_arc;
    let daemon = FormBDaemon::start(&desk_app, desktop).await;

    let home = tempfile::tempdir().expect("temp home");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");
    let run_dir = home.path().join(".kikidive").join("run");

    let client = CoreLocalIpcClient::new(daemon.endpoint.clone());
    let session_id = match client.request(CoreIpcRequest::Status).await {
        Ok(CoreIpcResponse::Status { session, .. }) => {
            Uuid::parse_str(&session.session_id).expect("daemon session id")
        }
        other => {
            let description = format!("{other:?}");
            assert!(description.is_empty(), "unexpected status response: {description}");
            Uuid::nil()
        }
    };
    let completed_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64;
    let stale_guard = ContinuationGuard::new(session_id, Some(u64::MAX)).finish_at(completed_at);
    save_replay_guard(&run_dir, &stale_guard).expect("save stale guard");

    let endpoint = daemon.endpoint.clone();
    let config_arg = config_path.clone();
    let home_path = home.path().to_path_buf();
    let mut command = binary();
    isolated_home(&mut command, &home_path);
    let output = tokio::task::spawn_blocking(move || {
        command
            .arg("run")
            .arg("--config")
            .arg(&config_arg)
            .args(["--prompt", "do the thing", "--headless", "--json", "--ipc-endpoint"])
            .arg(&endpoint)
            .output()
            .expect("run kikidive run --prompt")
    })
    .await
    .expect("join run command");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        !output.status.success(),
        "a stale replay guard must block continuation: {stdout}"
    );
    assert_eq!(
        output.status.code(),
        Some(i32::from(ExitStatusCode::Blocked as u8)),
        "guard rejection must exit Blocked: {stdout}"
    );
    let value: Value = serde_json::from_str(stdout.trim()).expect("failure JSON");
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"], "blocked");
    let detail = value["detail"].as_str().expect("detail");
    assert!(detail.contains("fresh observation"), "detail: {detail}");
    assert_eq!(
        model.request_count(),
        0,
        "a rejected continuation must not call the model"
    );
    assert!(
        fake.recorded().is_empty(),
        "a rejected continuation must not touch the desktop: {:?}",
        fake.recorded()
    );
    assert_eq!(
        load_replay_guard(&run_dir).expect("load guard"),
        Some(stale_guard),
        "a rejected continuation keeps the persisted guard"
    );

    // Removing the unreachable guard lets the same run capture a fresh E1
    // observation and proceed through the real model and desktop path.
    std::fs::remove_file(run_dir.join(REPLAY_GUARD_FILE)).expect("remove stale guard");
    let endpoint = daemon.endpoint.clone();
    let config_arg = config_path.clone();
    let home_path = home.path().to_path_buf();
    let mut command = binary();
    isolated_home(&mut command, &home_path);
    let output = tokio::task::spawn_blocking(move || {
        command
            .arg("run")
            .arg("--config")
            .arg(&config_arg)
            .args(["--prompt", "do the thing", "--headless", "--json", "--ipc-endpoint"])
            .arg(&endpoint)
            .output()
            .expect("run kikidive run --prompt")
    })
    .await
    .expect("join run command");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        output.status.success(),
        "run failed after clearing the guard\nstdout: {stdout}\nstderr: {stderr}"
    );
    let value: Value = serde_json::from_str(stdout.trim()).expect("run JSON");
    assert_eq!(value["actions_executed"], 3);
    let new_frame_id = value["evidence"]["action_receipt"]["observation_id"]
        .as_u64()
        .expect("fresh observation frame id");
    assert!(new_frame_id > 0 && new_frame_id < u64::MAX);
    assert!(
        load_replay_guard(&run_dir)
            .expect("load guard after run")
            .is_none(),
        "a successful explicit continuation clears the guard and run does not persist a new one"
    );
    assert_eq!(model.request_count(), 2);

    daemon.shutdown().await;
}
