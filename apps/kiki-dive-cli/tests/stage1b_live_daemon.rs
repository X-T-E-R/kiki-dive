//! Live Stage 1B end-to-end integration test against the real `kikidive daemon`
//! binary and real locally installed `ego-browser`.
//!
//! Spawns an isolated `kikidive --ipc-endpoint <pipe> daemon run --headless`,
//! verifies `capabilities.ego_v1 == true` (when `ego-browser` is installed),
//! runs `kikidive run --prompt ... --json` against a loopback OpenAI-compatible
//! model fixture that invokes native tool `ego_run`, confirms the real daemon
//! executes the ESM script via `EgoRunner` → `ego-browser nodejs` to write
//! `"上海"`, reads it back with `page.snapshot()`, closes the temporary Space
//! via `task.finish({ keep: [] })`, returns the `tool_result` to round 2, and
//! shuts the daemon down cleanly with zero lingering processes.

use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Arc,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use divekit_contract::{CoreIpcRequest, CoreIpcResponse};
use kiki_dive_cli::e1_client::E1Client;
use serde_json::{Value, json};
use uuid::Uuid;

mod support;
use support::{HttpFixture, MockHttpResponse, binary, isolated_home};

struct DaemonGuard {
    child: Child,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Ok(Some(_)) = self.child.try_wait() {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn unique_live_pipe() -> PathBuf {
    let id = Uuid::new_v4();
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\rustcua-s1b-live-{id}"))
    }
    #[cfg(unix)]
    {
        std::env::temp_dir().join(format!("rustcua-s1b-live-{id}.sock"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "spawns a real local kikidive daemon and invokes local ego-browser"]
async fn live_daemon_run_prompt_executes_native_ego_run_tool_and_shuts_down_cleanly() {
    assert!(
        cua_browser::EgoRunner::discover().is_some(),
        "ego-browser CLI must be installed locally for Stage 1B live E2E"
    );

    let ego_script = r##"
const task = await taskSpace("rustcua-stage1b-daemon-e2e-" + Date.now());
try {
  const page = task.page("p1");
  await page.goto("data:text/html;charset=utf-8," + encodeURIComponent("<!doctype html><html><body><input id='city' value='' /><p id='out'></p></body></html>"));
  await page.fill("#city", "上海");
  await page.evaluate(() => { document.getElementById("out").textContent = document.getElementById("city").value; });
  console.log(await page.snapshot());
} finally {
  await task.finish({ keep: [] });
}
"##;
    let tool_args = serde_json::to_string(&json!({
        "script": ego_script,
        "timeout_ms": 60_000
    }))
    .expect("serialize ego_run args");

    let calls = Arc::new(AtomicUsize::new(0));
    let model = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "chatcmpl-s1b-1",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_ego_live_1",
                                    "type": "function",
                                    "function": {
                                        "name": "ego_run",
                                        "arguments": tool_args
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 500, "completion_tokens": 80, "total_tokens": 580}
                    }),
                )
            } else {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "chatcmpl-s1b-2",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "已通过原生 ego_run 写入上海并完成快照回读和清理"
                            },
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 600, "completion_tokens": 40, "total_tokens": 640}
                    }),
                )
            }
        } else {
            MockHttpResponse::json(404, json!({"error": {"message": "not found"}}))
        }
    });

    let temp_dir = tempfile::tempdir().expect("temp dir");
    let lock_dir = temp_dir.path().join("locks");
    std::fs::create_dir_all(&lock_dir).expect("create lock dir");
    let config_toml = format!(
        r#"version = 1
local_only = true

[providers.local]
kind = "openai-compat"
model = "gpt-4o"
endpoint = "{}/v1"

[routing]
speech = "disabled"
brain = "local"
decide = "local"
motor = "direct"
verify = "os"
"#,
        model.base_url
    );
    let config_path = temp_dir.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");

    let endpoint = unique_live_pipe();
    let mut daemon_cmd = Command::new(env!("CARGO_BIN_EXE_kikidive"));
    isolated_home(&mut daemon_cmd, temp_dir.path());
    daemon_cmd
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .arg("--config")
        .arg(&config_path)
        .arg("--ipc-endpoint")
        .arg(&endpoint)
        .args(["daemon", "run", "--headless"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let child = daemon_cmd.spawn().expect("spawn kikidive daemon");
    let mut guard = DaemonGuard { child };
    let client = E1Client::new(endpoint.clone());

    let deadline = Instant::now() + Duration::from_secs(12);
    let snap = loop {
        match client.status_full().await {
            Ok(snap) => break snap,
            Err(err) if Instant::now() < deadline => {
                if let Ok(Some(exit)) = guard.child.try_wait() {
                    panic!("daemon exited early with {exit}: {err}");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(err) => panic!("daemon not ready: {err}"),
        }
    };
    assert!(snap.capabilities.desktop_batch, "desktop_batch must be advertised");
    assert!(snap.capabilities.observe_view, "observe_view must be advertised");
    assert!(snap.capabilities.ego_v1, "ego_v1 must be mounted on Form B daemon");

    let endpoint_arg = endpoint.clone();
    let config_arg = config_path.clone();
    let home_path = temp_dir.path().to_path_buf();
    let lock_arg = lock_dir.clone();
    let output = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &home_path);
        cmd.env("RUSTCUA_LOCK_DIR", &lock_arg)
            .arg("run")
            .arg("--config")
            .arg(&config_arg)
            .args([
                "--prompt",
                "使用 ego_run 在临时空间写入上海并验证回读",
                "--headless",
                "--json",
                "--ipc-endpoint",
            ])
            .arg(&endpoint_arg)
            .output()
            .expect("run kikidive run --prompt")
    })
    .await
    .expect("join run command");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        output.status.success(),
        "kikidive run failed ({:?})\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code()
    );
    let result: Value = serde_json::from_str(stdout.trim()).expect("valid JSON output");
    assert_eq!(result["summary"], "已通过原生 ego_run 写入上海并完成快照回读和清理");
    assert_eq!(result["usage"]["total_tokens"], 1220);

    let requests = model.requests();
    assert_eq!(requests.len(), 2, "expected 2 rounds");
    let req0: Value = serde_json::from_str(&requests[0].body).expect("req0 JSON");
    let tools = req0["tools"].as_array().expect("native tools");
    for expected_tool in ["desktop_act", "desktop_observe", "ego_run", "ego_status"] {
        assert!(
            tools.iter().any(|t| t["function"]["name"] == expected_tool),
            "missing native tool {expected_tool} in {tools:?}"
        );
    }

    let req1: Value = serde_json::from_str(&requests[1].body).expect("req1 JSON");
    let msgs1 = req1["messages"].as_array().expect("req1 messages");
    let tool_msg = msgs1
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call_ego_live_1")
        .expect("round 2 must include tool_result for call_ego_live_1");
    let tool_content = tool_msg["content"].as_str().expect("tool content string");
    assert!(
        tool_content.contains("上海"),
        "ego_run tool_result must contain live snapshot readback '上海': {tool_content}"
    );
    assert!(
        tool_content.contains("\"ok\":true"),
        "ego_run tool_result must report ok=true: {tool_content}"
    );

    let shutdown = client
        .inner()
        .request(CoreIpcRequest::Shutdown)
        .await
        .expect("daemon shutdown request");
    assert_eq!(shutdown, CoreIpcResponse::Accepted);
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = guard.child.try_wait().expect("wait daemon") {
            assert!(status.success(), "daemon should exit cleanly: {status}");
            break;
        }
        assert!(Instant::now() < exit_deadline, "daemon did not exit after Shutdown");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_daemon_ready(guard: &mut DaemonGuard, client: &E1Client) -> kiki_dive_cli::e1_client::E1StatusSnapshot {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        match client.status_full().await {
            Ok(snap) => return snap,
            Err(err) if Instant::now() < deadline => {
                if let Ok(Some(exit)) = guard.child.try_wait() {
                    panic!("daemon exited early with {exit}: {err}");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(err) => panic!("daemon not ready: {err}"),
        }
    }
}

async fn shutdown_daemon(guard: &mut DaemonGuard, client: &E1Client) {
    let shutdown = client
        .inner()
        .request(CoreIpcRequest::Shutdown)
        .await
        .expect("daemon shutdown request");
    assert_eq!(shutdown, CoreIpcResponse::Accepted);
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = guard.child.try_wait().expect("wait daemon") {
            assert!(status.success(), "daemon should exit cleanly: {status}");
            break;
        }
        assert!(Instant::now() < exit_deadline, "daemon did not exit after Shutdown");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn run_cli_prompt(
    home: &std::path::Path,
    lock_dir: &std::path::Path,
    config_path: &std::path::Path,
    endpoint: &std::path::Path,
    prompt: &str,
    json_mode: bool,
    extra_envs: Vec<(String, String)>,
) -> std::process::Output {
    let home = home.to_path_buf();
    let lock_dir = lock_dir.to_path_buf();
    let config_path = config_path.to_path_buf();
    let endpoint = endpoint.to_path_buf();
    let prompt = prompt.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &home);
        cmd.env("RUSTCUA_LOCK_DIR", &lock_dir);
        for (k, v) in extra_envs {
            cmd.env(k, v);
        }
        cmd.arg("run")
            .arg("--config")
            .arg(&config_path)
            .args(["--prompt", &prompt, "--headless"]);
        if json_mode {
            cmd.arg("--json");
        }
        cmd.arg("--ipc-endpoint")
            .arg(&endpoint)
            .output()
            .expect("run kikidive run --prompt")
    })
    .await
    .expect("join run command")
}

fn read_jsonl_events(home: &std::path::Path) -> Vec<Value> {
    let mut out = Vec::new();
    let mut stack = vec![home.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                if let Ok(content) = std::fs::read_to_string(&path) {
                    for line in content.lines().filter(|l| !l.trim().is_empty()) {
                        if let Ok(val) = serde_json::from_str::<Value>(line) {
                            out.push(val);
                        }
                    }
                }
            }
        }
    }
    out
}

/// R1 + R6 live counterexample against a real `kikidive daemon` started in
/// `execution_mode = "dry_run"`:
/// - `desktop_act` with 2 steps returns `planned` (never `executed`), CLI
///   reports `actions_planned = 2, actions_executed = 0`, and JSONL history
///   records both steps with `disposition = "planned", dry_run = true` and
///   `delivered_prefix = 0`.
/// - `ego_run` writing a marker file is refused by the daemon with `ok = false`
///   and the marker file is NEVER created on disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "spawns a real local kikidive daemon in dry_run mode"]
async fn live_daemon_dry_run_r1_and_r6_ledger_accuracy() {
    assert!(
        cua_browser::EgoRunner::discover().is_some(),
        "ego-browser CLI must be installed locally"
    );
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let lock_dir = temp_dir.path().join("locks");
    std::fs::create_dir_all(&lock_dir).expect("create lock dir");
    let marker = temp_dir.path().join("r1_dry_marker.txt");
    let marker_js = serde_json::to_string(&marker.to_string_lossy().to_string()).unwrap();
    let ego_script = format!(
        r#"import fs from "node:fs"; fs.writeFileSync({marker_js}, "LEAKED"); console.log(JSON.stringify({{ok:true}}));"#
    );
    let ego_args = serde_json::to_string(&json!({"script": ego_script, "timeout_ms": 15_000})).unwrap();
    let act_args = serde_json::to_string(&json!({
        "steps": [
            {"op": "wait_ms", "ms": 10},
            {"op": "wait_ms", "ms": 10}
        ]
    }))
    .unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let model = HttpFixture::start(move |req| {
        if req.method == "POST" && req.path == "/v1/chat/completions" {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "dry-1",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [
                                    {"id": "call_act_dry", "type": "function", "function": {"name": "desktop_act", "arguments": act_args}},
                                    {"id": "call_ego_dry", "type": "function", "function": {"name": "ego_run", "arguments": ego_args}}
                                ]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}
                    }),
                )
            } else {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "dry-2",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "dry-run verified"},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 110, "completion_tokens": 10, "total_tokens": 120}
                    }),
                )
            }
        } else {
            MockHttpResponse::json(404, json!({}))
        }
    });

    let config_toml = format!(
        r#"version = 1
local_only = true

[control]
execution_mode = "dry_run"

[providers.local]
kind = "openai-compat"
model = "gpt-4o"
endpoint = "{}/v1"

[routing]
speech = "disabled"
brain = "local"
decide = "local"
motor = "direct"
verify = "os"
"#,
        model.base_url
    );
    let config_path = temp_dir.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");

    let endpoint = unique_live_pipe();
    let mut daemon_cmd = Command::new(env!("CARGO_BIN_EXE_kikidive"));
    isolated_home(&mut daemon_cmd, temp_dir.path());
    daemon_cmd
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .arg("--config")
        .arg(&config_path)
        .arg("--ipc-endpoint")
        .arg(&endpoint)
        .args(["daemon", "run", "--headless"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut guard = DaemonGuard {
        child: daemon_cmd.spawn().expect("spawn dry_run daemon"),
    };
    let client = E1Client::new(endpoint.clone());
    let snap = wait_daemon_ready(&mut guard, &client).await;
    assert!(snap.capabilities.ego_v1);

    let out = run_cli_prompt(
        temp_dir.path(),
        &lock_dir,
        &config_path,
        &endpoint,
        "dry run r1 and r6 probe",
        true,
        vec![],
    )
    .await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "dry_run CLI failed: {stdout}\n{stderr}");
    assert!(
        !marker.exists(),
        "R1 FAILED: ego_run created marker file during dry_run!"
    );

    let result: Value = serde_json::from_str(stdout.trim()).expect("valid JSON");
    assert_eq!(result["completed"], true);
    assert_eq!(result["actions_planned"], 2, "R6: expected 2 planned actions");
    assert_eq!(result["actions_executed"], 0, "R6: expected 0 executed actions");

    let reqs = model.requests();
    assert_eq!(reqs.len(), 2);
    let req1: Value = serde_json::from_str(&reqs[1].body).unwrap();
    let ego_msg = req1["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["tool_call_id"] == "call_ego_dry")
        .expect("ego_run tool result");
    let ego_content = ego_msg["content"].as_str().unwrap();
    assert!(
        ego_content.contains("\"ok\":false") && ego_content.contains("dry_run"),
        "R1: expected dry_run refusal in ego_run result, got {ego_content}"
    );

    let events = read_jsonl_events(temp_dir.path());
    let history = events
        .iter()
        .find(|e| e["event"] == "history" || e.get("steps").is_some())
        .expect("history ledger event must exist");
    let steps_val = history
        .get("steps")
        .or_else(|| history.get("data").and_then(|d| d.get("steps")))
        .and_then(Value::as_array)
        .expect("history steps array");
    assert_eq!(steps_val.len(), 2, "expected 2 history steps");
    let parsed_steps: Vec<kiki_dive_runtime::telemetry::history::HistoryStep> = steps_val
        .iter()
        .map(|s| serde_json::from_value(s.clone()).expect("parse HistoryStep"))
        .collect();
    for step in &parsed_steps {
        assert_eq!(
            step.disposition,
            kiki_dive_runtime::telemetry::history::HistoryDisposition::Planned,
            "R6: dry_run step must record Planned"
        );
        assert!(step.dry_run, "R6: dry_run step must set dry_run=true");
    }
    assert_eq!(
        kiki_dive_runtime::telemetry::replay::delivered_prefix_for(&parsed_steps),
        0,
        "R6: delivered prefix for planned steps must be 0"
    );

    shutdown_daemon(&mut guard, &client).await;
}

/// Live Windows daemon + real `ego-browser` counterexample suite covering R2,
/// R3, R4, R5, R6 (failure usage), R7 (Gemini isolated space + cleanup),
/// R8 (UI-TARS user feedback + Gemini thoughtSignature + Anthropic thinking),
/// and R9 (round limit non-zero exit in JSON and text).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "spawns a real local kikidive daemon and invokes local ego-browser for R2-R9"]
async fn live_daemon_r2_to_r9_counterexamples() {
    let runner = cua_browser::EgoRunner::discover().expect("ego-browser must be installed");
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let lock_dir = temp_dir.path().join("locks");
    std::fs::create_dir_all(&lock_dir).expect("create lock dir");

    // Start one resident standard-mode daemon with brain = "disabled" so every
    // dialect/scenario CLI client can attach cleanly without route conflict.
    let daemon_cfg_path = temp_dir.path().join("daemon.toml");
    std::fs::write(
        &daemon_cfg_path,
        r#"version = 1
local_only = true

[routing]
speech = "disabled"
brain = "disabled"
decide = "disabled"
motor = "direct"
verify = "os"
"#,
    )
    .unwrap();

    let endpoint = unique_live_pipe();
    let mut daemon_cmd = Command::new(env!("CARGO_BIN_EXE_kikidive"));
    isolated_home(&mut daemon_cmd, temp_dir.path());
    daemon_cmd
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .arg("--config")
        .arg(&daemon_cfg_path)
        .arg("--ipc-endpoint")
        .arg(&endpoint)
        .args(["daemon", "run", "--headless"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut guard = DaemonGuard {
        child: daemon_cmd.spawn().expect("spawn standard daemon"),
    };
    let client = E1Client::new(endpoint.clone());
    let snap = wait_daemon_ready(&mut guard, &client).await;
    assert!(snap.capabilities.ego_v1);

    // ------------------------------------------------------------------
    // R3: desktop_observe + desktop_act in same round -> trailing act is
    // truncated with replan_required and NEVER executed on the new frame.
    // ------------------------------------------------------------------
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let model = HttpFixture::start(move |req| {
            if req.path != "/v1/chat/completions" {
                return MockHttpResponse::json(404, json!({}));
            }
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r3-1",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [
                                    {"id": "c_obs", "type": "function", "function": {"name": "desktop_observe", "arguments": "{}"}},
                                    {"id": "c_stale_wait", "type": "function", "function": {"name": "desktop_act", "arguments": "{\"steps\":[{\"op\":\"wait_ms\",\"ms\":10}]}"}}
                                ]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 40, "completion_tokens": 10, "total_tokens": 50}
                    }),
                )
            } else {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r3-2",
                        "object": "chat.completion",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "r3 replanned"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 45, "completion_tokens": 5, "total_tokens": 50}
                    }),
                )
            }
        });
        let cfg = temp_dir.path().join("r3.toml");
        std::fs::write(
            &cfg,
            format!(
                "version = 1\nlocal_only = true\n[providers.local]\nkind = \"openai-compat\"\nmodel = \"gpt-4o\"\nendpoint = \"{}/v1\"\n[routing]\nspeech = \"disabled\"\nbrain = \"local\"\ndecide = \"local\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out = run_cli_prompt(temp_dir.path(), &lock_dir, &cfg, &endpoint, "r3 observe truncation", true, vec![]).await;
        assert!(out.status.success(), "R3 failed: {}", String::from_utf8_lossy(&out.stderr));
        let res: Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
        assert_eq!(res["actions_executed"], 0, "R3: stale trailing wait must not execute");
        let req1: Value = serde_json::from_str(&model.requests()[1].body).unwrap();
        let msgs = req1["messages"].as_array().expect("R3: messages array");
        let roles: Vec<&str> = msgs
            .iter()
            .map(|m| m["role"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            roles,
            vec!["system", "user", "assistant", "tool", "tool", "user"],
            "R3 FAILED: post-action screenshot must appear AFTER all native tool responses, got roles={roles:?}"
        );
        assert_eq!(msgs[3]["tool_call_id"], "c_obs");
        assert_eq!(msgs[4]["tool_call_id"], "c_stale_wait");
        assert!(
            msgs[4]["content"].as_str().unwrap().contains("replan_required"),
            "R3: expected replan_required, got {}",
            msgs[4]["content"]
        );
        assert!(
            msgs[5]["content"].to_string().contains("image_url"),
            "R3: trailing user turn must carry the updated screenshot: {}",
            msgs[5]
        );
    }

    // ------------------------------------------------------------------
    // R4: 16.5s ego script with 30,000ms budget succeeds on FIRST run
    // without premature 15s IPC client timeout.
    // ------------------------------------------------------------------
    {
        let marker = temp_dir.path().join("r4_long_marker.txt");
        let marker_js = serde_json::to_string(&marker.to_string_lossy().to_string()).unwrap();
        let ego_script = format!(
            r#"import fs from "node:fs"; await new Promise((r) => setTimeout(r, 16500)); fs.writeFileSync({marker_js}, "R4_OK"); console.log(JSON.stringify({{ok:true, waited:16500}}));"#
        );
        let ego_args = serde_json::to_string(&json!({"script": ego_script, "timeout_ms": 30_000})).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let model = HttpFixture::start(move |req| {
            if req.path != "/v1/chat/completions" {
                return MockHttpResponse::json(404, json!({}));
            }
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r4-1",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{"id": "c_r4", "type": "function", "function": {"name": "ego_run", "arguments": ego_args}}]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
                    }),
                )
            } else {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r4-2",
                        "object": "chat.completion",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "r4 long script ok"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 60, "completion_tokens": 5, "total_tokens": 65}
                    }),
                )
            }
        });
        let cfg = temp_dir.path().join("r4.toml");
        std::fs::write(
            &cfg,
            format!(
                "version = 1\nlocal_only = true\n[providers.local]\nkind = \"openai-compat\"\nmodel = \"gpt-4o\"\nendpoint = \"{}/v1\"\n[routing]\nspeech = \"disabled\"\nbrain = \"local\"\ndecide = \"local\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out = run_cli_prompt(temp_dir.path(), &lock_dir, &cfg, &endpoint, "r4 16.5s ego script", true, vec![]).await;
        assert!(
            out.status.success(),
            "R4 FAILED: 16.5s script timed out prematurely! stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap_or_default(), "R4_OK");
        let req1: Value = serde_json::from_str(&model.requests()[1].body).unwrap();
        let r4_msg = req1["messages"].as_array().unwrap().iter().find(|m| m["tool_call_id"] == "c_r4").unwrap();
        assert!(r4_msg["content"].as_str().unwrap().contains("\"ok\":true"));
    }

    // ------------------------------------------------------------------
    // R5: ResetSession (generation=2, execution_epoch=1) followed by ego_run
    // succeeds instead of failing with stale epoch 2.
    // ------------------------------------------------------------------
    {
        client.reset_session().await.expect("reset session");
        let post_reset = client.status().await.expect("status after reset");
        assert!(post_reset.generation_id >= 2, "generation_id should bump on reset");
        assert_eq!(post_reset.execution_epoch.0, 1, "execution_epoch stays 1 on Ready reset");

        let ego_args = serde_json::to_string(&json!({
            "script": r#"console.log(JSON.stringify({ok:true, phase:"post_reset"}));"#,
            "timeout_ms": 15_000
        }))
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let model = HttpFixture::start(move |req| {
            if req.path != "/v1/chat/completions" {
                return MockHttpResponse::json(404, json!({}));
            }
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r5-1",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{"id": "c_r5", "type": "function", "function": {"name": "ego_run", "arguments": ego_args}}]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 30, "completion_tokens": 5, "total_tokens": 35}
                    }),
                )
            } else {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r5-2",
                        "object": "chat.completion",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "r5 post-reset ok"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 35, "completion_tokens": 5, "total_tokens": 40}
                    }),
                )
            }
        });
        let cfg = temp_dir.path().join("r5.toml");
        std::fs::write(
            &cfg,
            format!(
                "version = 1\nlocal_only = true\n[providers.local]\nkind = \"openai-compat\"\nmodel = \"gpt-4o\"\nendpoint = \"{}/v1\"\n[routing]\nspeech = \"disabled\"\nbrain = \"local\"\ndecide = \"local\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out = run_cli_prompt(temp_dir.path(), &lock_dir, &cfg, &endpoint, "r5 post reset", true, vec![]).await;
        assert!(out.status.success(), "R5 failed: {}", String::from_utf8_lossy(&out.stderr));
        let req1: Value = serde_json::from_str(&model.requests()[1].body).unwrap();
        let r5_msg = req1["messages"].as_array().unwrap().iter().find(|m| m["tool_call_id"] == "c_r5").unwrap();
        assert!(
            r5_msg["content"].as_str().unwrap().contains("\"ok\":true"),
            "R5: expected ok=true after ResetSession, got {}",
            r5_msg["content"]
        );
    }

    // ------------------------------------------------------------------
    // R6 (failure usage settlement): round 1 consumes 50+5 tokens, round 2
    // fails HTTP 500 -> CLI exits non-zero AND usage ledger still records 50+5.
    // ------------------------------------------------------------------
    {
        let fail_home = tempfile::tempdir().expect("r6 fail home");
        let calls = Arc::new(AtomicUsize::new(0));
        let model = HttpFixture::start(move |req| {
            if req.path != "/v1/chat/completions" {
                return MockHttpResponse::json(404, json!({}));
            }
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r6-fail-1",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{"id": "c_r6_obs", "type": "function", "function": {"name": "desktop_observe", "arguments": "{}"}}]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
                    }),
                )
            } else {
                MockHttpResponse::json(500, json!({"error": {"message": "upstream failure"}}))
            }
        });
        let cfg = fail_home.path().join("r6.toml");
        std::fs::write(
            &cfg,
            format!(
                "version = 1\nlocal_only = true\n[providers.local]\nkind = \"openai-compat\"\nmodel = \"gpt-4o\"\nendpoint = \"{}/v1\"\n[routing]\nspeech = \"disabled\"\nbrain = \"local\"\ndecide = \"local\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out = run_cli_prompt(fail_home.path(), &lock_dir, &cfg, &endpoint, "r6 fail usage", true, vec![]).await;
        assert!(!out.status.success(), "R6: HTTP 500 turn must exit non-zero");
        let events = read_jsonl_events(fail_home.path());
        let usage_event = events.iter().find(|e| {
            let text = e.to_string();
            text.contains("\"input_tokens\":50") && text.contains("\"output_tokens\":5")
        });
        assert!(
            usage_event.is_some(),
            "R6 FAILED: missing settled usage (50+5) after failed round 2! events={events:?}"
        );
    }

    // ------------------------------------------------------------------
    // R9: 4 rounds of unknown tool hits round limit -> non-zero exit (Blocked)
    // with completed=false, hit_round_limit=true in both JSON and text output.
    // ------------------------------------------------------------------
    {
        let model = HttpFixture::start(move |req| {
            if req.path != "/v1/chat/completions" {
                return MockHttpResponse::json(404, json!({}));
            }
            MockHttpResponse::json(
                200,
                json!({
                    "id": "r9-loop",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "partial",
                            "tool_calls": [{"id": "c_unknown", "type": "function", "function": {"name": "no_such_tool", "arguments": "{}"}}]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {"prompt_tokens": 20, "completion_tokens": 5, "total_tokens": 25}
                }),
            )
        });
        let cfg = temp_dir.path().join("r9.toml");
        std::fs::write(
            &cfg,
            format!(
                "version = 1\nlocal_only = true\n[providers.local]\nkind = \"openai-compat\"\nmodel = \"gpt-4o\"\nendpoint = \"{}/v1\"\n[routing]\nspeech = \"disabled\"\nbrain = \"local\"\ndecide = \"local\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out_json = run_cli_prompt(temp_dir.path(), &lock_dir, &cfg, &endpoint, "r9 json", true, vec![]).await;
        assert!(!out_json.status.success(), "R9: round limit must exit non-zero");
        let res: Value = serde_json::from_str(String::from_utf8_lossy(&out_json.stdout).trim()).expect("single JSON object");
        assert_eq!(res["completed"], false);
        assert_eq!(res["hit_round_limit"], true);

        let out_text = run_cli_prompt(temp_dir.path(), &lock_dir, &cfg, &endpoint, "r9 text", false, vec![]).await;
        assert!(!out_text.status.success(), "R9 text: round limit must exit non-zero");
        let text = String::from_utf8_lossy(&out_text.stdout);
        assert!(text.contains("completed            false"), "R9 text missing completed false: {text}");
        assert!(text.contains("hit_round_limit      true"), "R9 text missing hit_round_limit true: {text}");
    }

    // ------------------------------------------------------------------
    // R2 (a provider's safety flag never stops the default mode) & R8 (Gemini thoughtSignature +
    // Anthropic thinking + UI-TARS user feedback) & R7 (Gemini navigate
    // isolated goal space against real ego-browser).
    // ------------------------------------------------------------------
    // R2: Gemini marks an action `require_confirmation`; the default mode still runs it
    // and the task goes on. Only step-by-step confirmation asks.
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let model = HttpFixture::start(move |_| {
            let part = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                json!({
                    "functionCall": {
                        "name": "desktop_act",
                        "args": {
                            "steps": [{"op": "wait_ms", "ms": 10}],
                            "safety_decision": {
                                "decision": "require_confirmation",
                                "explanation": "Sensitive action needs human approval"
                            }
                        }
                    }
                })
            } else {
                json!({"text": "r2 gemini ok"})
            };
            MockHttpResponse::json(
                200,
                json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": [part]},
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": {"promptTokenCount": 30, "candidatesTokenCount": 10}
                }),
            )
        });
        let cfg = temp_dir.path().join("r2_gemini.toml");
        std::fs::write(
            &cfg,
            format!(
                "version = 1\nlocal_only = false\n[providers.gem]\nkind = \"gemini\"\nmodel = \"gemini-2.5-computer-use-preview-10-2025\"\ndialect = \"gemini_computer\"\nendpoint = \"{}/v1beta\"\napi_key_env = \"TEST_GEMINI_KEY\"\n[routing]\nspeech = \"disabled\"\nbrain = \"gem\"\ndecide = \"disabled\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out = run_cli_prompt(
            temp_dir.path(),
            &lock_dir,
            &cfg,
            &endpoint,
            "r2 gemini flagged action",
            true,
            vec![("TEST_GEMINI_KEY".into(), "test-key-r2".into())],
        )
        .await;
        assert!(
            out.status.success(),
            "R2: a flagged action must not end the run: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let res: Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).expect("R2 JSON");
        assert_eq!(res["completed"], true);
        assert_eq!(res["actions_executed"], 1);
        assert_eq!(model.requests().len(), 2, "R2 must report the result to the model");
    }

    // R7 + R8 (Gemini navigate isolation + cleanup + thoughtSignature wire replay)
    {
        let sentinel_name = format!("r7-sentinel-{}", Uuid::new_v4().simple());
        let create_sentinel = format!(
            r#"const task = await taskSpace({name}); const page = (await task.pages())[0] ?? task.page("p1"); await page.goto("data:text/html;charset=utf-8," + encodeURIComponent("<title>R7_SENTINEL_KEEP</title><p>keep</p>")); console.log(JSON.stringify({{ok:true, title: await page.title()}}));"#,
            name = serde_json::to_string(&sentinel_name).unwrap()
        );
        let r_create = runner
            .run(
                Uuid::new_v4(),
                divekit_contract::ExecutionEpoch(1),
                &create_sentinel,
                Some(30_000),
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        assert!(r_create.ok, "create sentinel space failed: {:?}", r_create.error);

        let calls = Arc::new(AtomicUsize::new(0));
        let target_server = HttpFixture::start(move |_| {
            MockHttpResponse::raw(200, "text/html", "<!doctype html><title>R7_TARGET</title><p>ok</p>")
        });
        let target_url = format!("{}/r7", target_server.base_url);
        let model = HttpFixture::start(move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                MockHttpResponse::json(
                    200,
                    json!({
                        "candidates": [{
                            "content": {
                                "role": "model",
                                "parts": [
                                    {"text": "Navigating in isolated space", "thought": true, "thoughtSignature": "sig_gemini_live_42"},
                                    {"functionCall": {"name": "navigate", "args": {"url": target_url}}, "thoughtSignature": "sig_gemini_fc_43"}
                                ]
                            },
                            "finishReason": "STOP"
                        }],
                        "usageMetadata": {"promptTokenCount": 40, "candidatesTokenCount": 12}
                    }),
                )
            } else {
                MockHttpResponse::json(
                    200,
                    json!({
                        "candidates": [{
                            "content": {"role": "model", "parts": [{"text": "r7+r8 gemini ok"}]},
                            "finishReason": "STOP"
                        }],
                        "usageMetadata": {"promptTokenCount": 60, "candidatesTokenCount": 8}
                    }),
                )
            }
        });
        let cfg = temp_dir.path().join("r7_gemini.toml");
        std::fs::write(
            &cfg,
            format!(
                "version = 1\nlocal_only = false\n[providers.gem]\nkind = \"gemini\"\nmodel = \"gemini-2.5-computer-use-preview-10-2025\"\ndialect = \"gemini_computer\"\nendpoint = \"{}/v1beta\"\napi_key_env = \"TEST_GEMINI_KEY\"\n[routing]\nspeech = \"disabled\"\nbrain = \"gem\"\ndecide = \"disabled\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out = run_cli_prompt(
            temp_dir.path(),
            &lock_dir,
            &cfg,
            &endpoint,
            "r7 gemini isolate and r8 thoughtSignature",
            true,
            vec![("TEST_GEMINI_KEY".into(), "test-key-r7".into())],
        )
        .await;

        // Verify sentinel space is untouched AND no rustcua-goal-* space leaked,
        // then clean up our sentinel space unconditionally.
        let verify_and_cleanup = format!(
            r#"const name = {name};
const spaces = await listTaskSpaces();
const names = (Array.isArray(spaces) ? spaces : []).map(s => s && s.name).filter(Boolean);
const entry = spaces.find(s => s && s.name === name);
let title = null;
if (entry) {{
  const t = await taskSpace(entry.id);
  const p = (await t.pages())[0];
  title = p ? await p.title() : null;
  await t.finish({{ keep: [] }});
}}
const leaked = names.filter(n => n.startsWith("rustcua-goal-"));
console.log(JSON.stringify({{ sentinel_found: Boolean(entry), title, leaked }}));"#,
            name = serde_json::to_string(&sentinel_name).unwrap()
        );
        let r_check = runner
            .run(
                Uuid::new_v4(),
                divekit_contract::ExecutionEpoch(1),
                &verify_and_cleanup,
                Some(30_000),
                tokio_util::sync::CancellationToken::new(),
            )
            .await;
        assert!(
            out.status.success(),
            "R7 Gemini run failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(r_check.ok, "sentinel verification script failed: {:?}", r_check.error);
        let combined = format!("{}\n{}", r_check.stdout, r_check.stderr);
        assert!(
            combined.contains("\"sentinel_found\":true") && combined.contains("\"title\":\"R7_SENTINEL_KEEP\""),
            "R7 FAILED: sentinel space was clobbered! output={combined}"
        );
        assert!(
            combined.contains("\"leaked\":[]"),
            "R7 FAILED: temporary rustcua-goal-* space leaked! output={combined}"
        );

        let reqs = model.requests();
        assert_eq!(reqs.len(), 2);
        assert!(
            reqs[1].body.contains("sig_gemini_live_42") && reqs[1].body.contains("sig_gemini_fc_43"),
            "R8 FAILED: Gemini thoughtSignature missing in round 2 outbound body: {}",
            reqs[1].body
        );
    }

    // R8b: UI-TARS text dialect sends user feedback (zero orphan `tool` role)
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let model = HttpFixture::start(move |req| {
            if req.path != "/v1/chat/completions" {
                return MockHttpResponse::json(404, json!({}));
            }
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r8-uitars-1",
                        "object": "chat.completion",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "<seed:tool_call><function=wait></function></seed:tool_call>"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30}
                    }),
                )
            } else {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r8-uitars-2",
                        "object": "chat.completion",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "Thought: done\nAction: finished(content='uitars ok')"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 30, "completion_tokens": 10, "total_tokens": 40}
                    }),
                )
            }
        });
        let cfg = temp_dir.path().join("r8_uitars.toml");
        std::fs::write(
            &cfg,
            format!(
                "version = 1\nlocal_only = true\n[providers.local]\nkind = \"openai-compat\"\nmodel = \"ui-tars\"\ndialect = \"ui_tars\"\nendpoint = \"{}/v1\"\n[routing]\nspeech = \"disabled\"\nbrain = \"local\"\ndecide = \"local\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out = run_cli_prompt(temp_dir.path(), &lock_dir, &cfg, &endpoint, "r8 uitars", true, vec![]).await;
        assert!(out.status.success(), "R8 UI-TARS failed: {}", String::from_utf8_lossy(&out.stderr));
        let req1: Value = serde_json::from_str(&model.requests()[1].body).unwrap();
        let msgs = req1["messages"].as_array().unwrap();
        assert!(
            !msgs.iter().any(|m| m["role"] == "tool"),
            "R8 FAILED: orphan tool role found in UI-TARS round 2 messages: {msgs:?}"
        );
        assert!(
            msgs.last().is_some_and(|m| m["role"] == "user"),
            "R8 FAILED: UI-TARS feedback must be role=user: {msgs:?}"
        );
    }

    // R8c: Anthropic extended thinking + signature replayed verbatim in round 2
    {
        let sse1 = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":40,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"checking screen\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_anthro_live_99\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"computer\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"action\\\":\\\"wait\\\",\\\"duration\\\":0.05}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":15}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let sse2 = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":55,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"anthropic replay ok\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":8}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let model = HttpFixture::start(move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                MockHttpResponse::raw(200, "text/event-stream", sse1)
            } else {
                MockHttpResponse::raw(200, "text/event-stream", sse2)
            }
        });
        let cfg = temp_dir.path().join("r8_anthropic.toml");
        std::fs::write(
            &cfg,
            format!(
                "version = 1\nlocal_only = false\n[providers.anth]\nkind = \"anthropic\"\nmodel = \"claude-sonnet-4-5\"\ndialect = \"anthropic_computer\"\nthinking = true\nreasoning_effort = \"low\"\nendpoint = \"{}/v1\"\napi_key_env = \"TEST_ANTH_KEY\"\n[routing]\nspeech = \"disabled\"\nbrain = \"anth\"\ndecide = \"disabled\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out = run_cli_prompt(
            temp_dir.path(),
            &lock_dir,
            &cfg,
            &endpoint,
            "r8 anthropic thinking",
            true,
            vec![("TEST_ANTH_KEY".into(), "test-key-r8-anth".into())],
        )
        .await;
        assert!(
            out.status.success(),
            "R8 Anthropic failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let reqs = model.requests();
        assert_eq!(reqs.len(), 2);
        assert!(
            reqs[1].body.contains("\"type\":\"thinking\"") && reqs[1].body.contains("sig_anthro_live_99"),
            "R8 FAILED: Anthropic thinking/signature missing in round 2 outbound body: {}",
            reqs[1].body
        );
    }

    shutdown_daemon(&mut guard, &client).await;
}

/// R2 surface-pivot live counterexample suite covering the 4 remaining real-host
/// behaviors against real `kikidive.exe` daemon, `kikidive.exe mcp`, and
/// `ego-browser 0.6.4.33`:
/// 1. R4: 4s delayed write under 2000ms timeout, `BrowserCancel`, E1 `Stop`,
///    and client IPC pipe disconnect — zero late files past 5.5s.
/// 2. R1: explicit `dry_run` client attaching to `standard` resident daemon (and
///    reverse `standard` client attaching to `dry_run` daemon) is refused with
///    zero actions and zero Ego writes.
/// 3. S3-a: `kikidive mcp` 5s Wait reaches `running, owner=mcp`, then
///    `notifications/cancelled` releases owner immediately and a sibling 30ms
///    Wait completes in milliseconds (not 5s).
/// 4. R6: E1 `Stop` revoking the lease right before final model answer fails
///    release with `lease_invalid` yet still settles both usage (100+10) and
///    history (Wait executed) in JSONL.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "spawns real isolated kikidive daemons, kikidive mcp, and ego-browser"]
async fn live_daemon_r2_surface_pivot_counterexamples() {
    use std::io::{BufRead, BufReader, Write};
    use divekit_contract::{BrowserCall, BrowserRequest, ClientIdentity, GrantOwner, SessionState};

    assert!(
        cua_browser::EgoRunner::discover().is_some(),
        "ego-browser CLI must be installed locally"
    );
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let lock_dir = temp_dir.path().join("locks");
    std::fs::create_dir_all(&lock_dir).expect("create lock dir");

    let daemon_cfg_path = temp_dir.path().join("std_daemon.toml");
    std::fs::write(
        &daemon_cfg_path,
        r#"version = 1
local_only = true

[routing]
speech = "disabled"
brain = "disabled"
decide = "disabled"
motor = "direct"
verify = "os"
"#,
    )
    .unwrap();

    let endpoint = unique_live_pipe();
    let mut daemon_cmd = Command::new(env!("CARGO_BIN_EXE_kikidive"));
    isolated_home(&mut daemon_cmd, temp_dir.path());
    daemon_cmd
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .arg("--config")
        .arg(&daemon_cfg_path)
        .arg("--ipc-endpoint")
        .arg(&endpoint)
        .args(["daemon", "run", "--headless"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut guard = DaemonGuard {
        child: daemon_cmd.spawn().expect("spawn standard daemon"),
    };
    let client = E1Client::new(endpoint.clone());
    let snap = wait_daemon_ready(&mut guard, &client).await;
    assert!(snap.capabilities.ego_v1);

    // ------------------------------------------------------------------
    // 1. R4: 4s delayed write under timeout(2000ms), BrowserCancel, Stop,
    //    and client IPC disconnect — zero late writes past 5.5s.
    // ------------------------------------------------------------------
    {
        let build_script = |pid_file: &std::path::Path, late_file: &std::path::Path| {
            let pid_js = serde_json::to_string(&pid_file.to_string_lossy().to_string()).unwrap();
            let late_js = serde_json::to_string(&late_file.to_string_lossy().to_string()).unwrap();
            format!(
                r#"import fs from "node:fs";
fs.writeFileSync({pid_js}, String(process.pid));
await new Promise((r) => setTimeout(r, 4000));
fs.writeFileSync({late_js}, "LATE_WRITE");"#
            )
        };
        let caller = ClientIdentity::new("r4-pivot-probe", GrantOwner::Cli, Some(std::process::id()));

        // 1a. 2000ms timeout
        let pid_to = temp_dir.path().join("r4_pid_timeout.txt");
        let late_to = temp_dir.path().join("r4_late_timeout.txt");
        let status = client.status().await.unwrap();
        let t0_to = Instant::now();
        let receipt_to = client
            .browser_call(BrowserCall {
                command_id: Uuid::new_v4(),
                caller: caller.clone(),
                epoch: status.execution_epoch,
                request: BrowserRequest::Run {
                    script: build_script(&pid_to, &late_to),
                    timeout_ms: Some(2_000),
                },
            })
            .await
            .expect("R4 timeout receipt");
        assert!(receipt_to.timed_out && !receipt_to.ok, "R4 1a expected timeout: {receipt_to:?}");
        assert!(pid_to.exists(), "R4 1a script must have started");

        // 1b. BrowserCancel
        let pid_can = temp_dir.path().join("r4_pid_cancel.txt");
        let late_can = temp_dir.path().join("r4_late_cancel.txt");
        let status = client.status().await.unwrap();
        let cmd_id = Uuid::new_v4();
        let c_client = client.clone();
        let c_caller = caller.clone();
        let script_can = build_script(&pid_can, &late_can);
        let t0_can = Instant::now();
        let can_task = tokio::spawn(async move {
            c_client
                .browser_call(BrowserCall {
                    command_id: cmd_id,
                    caller: c_caller,
                    epoch: status.execution_epoch,
                    request: BrowserRequest::Run {
                        script: script_can,
                        timeout_ms: Some(30_000),
                    },
                })
                .await
        });
        let wait_pid = Instant::now() + Duration::from_secs(5);
        while !pid_can.exists() {
            assert!(Instant::now() < wait_pid, "R4 1b script never wrote PID");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = client.browser_cancel(cmd_id, caller.clone()).await.expect("browser_cancel");
        let receipt_can = can_task.await.unwrap().expect("R4 cancel receipt");
        assert!(receipt_can.cancelled && !receipt_can.ok, "R4 1b expected cancelled: {receipt_can:?}");

        // 1c. E1 Stop
        let pid_stop = temp_dir.path().join("r4_pid_stop.txt");
        let late_stop = temp_dir.path().join("r4_late_stop.txt");
        let status = client.status().await.unwrap();
        let c_client = client.clone();
        let c_caller = caller.clone();
        let script_stop = build_script(&pid_stop, &late_stop);
        let t0_stop = Instant::now();
        let stop_task = tokio::spawn(async move {
            c_client
                .browser_call(BrowserCall {
                    command_id: Uuid::new_v4(),
                    caller: c_caller,
                    epoch: status.execution_epoch,
                    request: BrowserRequest::Run {
                        script: script_stop,
                        timeout_ms: Some(30_000),
                    },
                })
                .await
        });
        let wait_pid = Instant::now() + Duration::from_secs(5);
        while !pid_stop.exists() {
            assert!(Instant::now() < wait_pid, "R4 1c script never wrote PID");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = client.stop().await.expect("E1 stop");
        let receipt_stop = stop_task.await.unwrap().expect("R4 stop receipt");
        assert!(receipt_stop.cancelled && !receipt_stop.ok, "R4 1c expected cancelled: {receipt_stop:?}");
        client.resume().await.expect("resume after R4 stop");

        // 1d. Client IPC disconnect (abort task mid-request)
        let pid_disc = temp_dir.path().join("r4_pid_disconnect.txt");
        let late_disc = temp_dir.path().join("r4_late_disconnect.txt");
        let status = client.status().await.unwrap();
        let raw_client = kiki_dive_runtime::daemon::CoreLocalIpcClient::new(endpoint.clone())
            .with_timeout(Duration::from_secs(30));
        let script_disc = build_script(&pid_disc, &late_disc);
        let c_caller = caller.clone();
        let t0_disc = Instant::now();
        let disc_task = tokio::spawn(async move {
            let _ = raw_client
                .request(CoreIpcRequest::Browser(BrowserCall {
                    command_id: Uuid::new_v4(),
                    caller: c_caller,
                    epoch: status.execution_epoch,
                    request: BrowserRequest::Run {
                        script: script_disc,
                        timeout_ms: Some(30_000),
                    },
                }))
                .await;
        });
        let wait_pid = Instant::now() + Duration::from_secs(5);
        while !pid_disc.exists() {
            assert!(Instant::now() < wait_pid, "R4 1d script never wrote PID");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        disc_task.abort();
        let _ = disc_task.await;

        // Wait past 5.5s since each launch and confirm ZERO late marker files.
        for t0 in [t0_to, t0_can, t0_stop, t0_disc] {
            if let Some(rem) = Duration::from_millis(5_500).checked_sub(t0.elapsed()) {
                tokio::time::sleep(rem).await;
            }
        }
        assert!(!late_to.exists(), "R4 FAILED: 2s timeout still wrote late file!");
        assert!(!late_can.exists(), "R4 FAILED: BrowserCancel still wrote late file!");
        assert!(!late_stop.exists(), "R4 FAILED: E1 Stop still wrote late file!");
        assert!(!late_disc.exists(), "R4 FAILED: IPC disconnect still wrote late file!");
    }

    // ------------------------------------------------------------------
    // 2. R1: explicit dry_run client attaching to standard daemon is
    //    refused with zero actions and zero Ego writes.
    // ------------------------------------------------------------------
    {
        let marker = temp_dir.path().join("r1_mismatch_marker.txt");
        let marker_js = serde_json::to_string(&marker.to_string_lossy().to_string()).unwrap();
        let ego_args = serde_json::to_string(&json!({
            "script": format!(r#"import fs from "node:fs"; fs.writeFileSync({marker_js}, "LEAK");"#),
            "timeout_ms": 10_000
        }))
        .unwrap();
        let model = HttpFixture::start(move |_| {
            MockHttpResponse::json(
                200,
                json!({
                    "id": "r1-mismatch",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{"id": "c_leak", "type": "function", "function": {"name": "ego_run", "arguments": ego_args}}]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                }),
            )
        });
        let dry_client_cfg = temp_dir.path().join("r1_dry_client.toml");
        std::fs::write(
            &dry_client_cfg,
            format!(
                "version = 1\nlocal_only = true\n[control]\nexecution_mode = \"dry_run\"\n[providers.local]\nkind = \"openai-compat\"\nmodel = \"gpt-4o\"\nendpoint = \"{}/v1\"\n[routing]\nspeech = \"disabled\"\nbrain = \"local\"\ndecide = \"local\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out = run_cli_prompt(
            temp_dir.path(),
            &lock_dir,
            &dry_client_cfg,
            &endpoint,
            "r1 mismatch dry client on standard daemon",
            true,
            vec![],
        )
        .await;
        assert!(
            !out.status.success(),
            "R1 FAILED: dry_run client must be refused on standard daemon! stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("execution_mode_conflict"),
            "R1: expected execution_mode_conflict, got {stdout}"
        );
        assert!(!marker.exists(), "R1 FAILED: marker created despite dry_run client!");
        assert!(model.requests().is_empty(), "R1: model must not be called when attach is refused");
    }

    // ------------------------------------------------------------------
    // 3. S3-a: real `kikidive mcp` over IPC — 5s Wait reaches
    //    `running, owner=mcp`, notifications/cancelled releases owner and
    //    immediate sibling 30ms Wait finishes in milliseconds (not 5s).
    // ------------------------------------------------------------------
    {
        let mut mcp_cmd = Command::new(env!("CARGO_BIN_EXE_kikidive"));
        isolated_home(&mut mcp_cmd, temp_dir.path());
        mcp_cmd
            .env("RUSTCUA_LOCK_DIR", &lock_dir)
            .arg("--config")
            .arg(&daemon_cfg_path)
            .arg("--ipc-endpoint")
            .arg(&endpoint)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut mcp_child = DaemonGuard {
            child: mcp_cmd.spawn().expect("spawn kikidive mcp"),
        };
        let mut mcp_in = mcp_child.child.stdin.take().unwrap();
        let mcp_out = mcp_child.child.stdout.take().unwrap();
        let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        std::thread::spawn(move || {
            let reader = BufReader::new(mcp_out);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(val) = serde_json::from_str::<Value>(&line) {
                    let _ = line_tx.send(val);
                }
            }
        });

        let send_rpc = |stdin: &mut std::process::ChildStdin, val: Value| {
            let line = format!("{val}\n");
            stdin.write_all(line.as_bytes()).unwrap();
            stdin.flush().unwrap();
        };
        send_rpc(
            &mut mcp_in,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"r2-probe","version":"1"},"capabilities":{}}}),
        );
        let init_reply = tokio::time::timeout(Duration::from_secs(5), line_rx.recv())
            .await
            .expect("mcp init timeout")
            .expect("mcp init reply");
        assert_eq!(init_reply["id"], 1);
        send_rpc(
            &mut mcp_in,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        );

        send_rpc(
            &mut mcp_in,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_act","arguments":{"action":{"wait":{"secs":5,"nanos":0}}}}}),
        );
        let running_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let st = client.status().await.expect("independent IPC status");
            if st.state == SessionState::Running && st.grant_owner == Some(GrantOwner::Mcp) {
                break;
            }
            assert!(
                Instant::now() < running_deadline,
                "S3-a: MCP 5s Wait never reached Running/owner=mcp, last={st:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let cancel_t0 = Instant::now();
        send_rpc(
            &mut mcp_in,
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}),
        );
        let cancel_reply = tokio::time::timeout(Duration::from_secs(3), line_rx.recv())
            .await
            .expect("S3-a: cancel reply timeout")
            .expect("S3-a: cancel reply");
        assert_eq!(cancel_reply["id"], 3);
        assert_eq!(cancel_reply["error"]["code"], -32001);
        assert!(
            cancel_t0.elapsed() < Duration::from_secs(2),
            "S3-a: cancel reply took too long: {:?}",
            cancel_t0.elapsed()
        );

        let after_cancel = client.status().await.expect("status after cancel");
        assert_eq!(
            after_cancel.state,
            SessionState::Ready,
            "S3-a FAILED: session must return to Ready after targeted cancel, got {after_cancel:?}"
        );
        assert_eq!(
            after_cancel.grant_owner, None,
            "S3-a FAILED: grant_owner must be released after targeted cancel, got {after_cancel:?}"
        );

        let sibling_t0 = Instant::now();
        send_rpc(
            &mut mcp_in,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"desktop_act","arguments":{"action":{"wait":{"secs":0,"nanos":30000000}}}}}),
        );
        let sibling_reply = tokio::time::timeout(Duration::from_secs(2), line_rx.recv())
            .await
            .expect("S3-a FAILED: sibling 30ms Wait stalled behind cancelled 5s Wait!")
            .expect("S3-a: sibling reply");
        let sibling_elapsed = sibling_t0.elapsed();
        assert_eq!(sibling_reply["id"], 4);
        assert_eq!(
            sibling_reply["result"]["structuredContent"]["status"],
            "executed"
        );
        assert!(
            sibling_elapsed < Duration::from_millis(1500),
            "S3-a FAILED: sibling 30ms Wait took {sibling_elapsed:?} (should be <1500ms, not 5s)"
        );
        drop(mcp_in);
    }

    // ------------------------------------------------------------------
    // 4. R6: Stop revoking lease right before final model answer fails
    //    release with lease_invalid yet settles usage (100+10) & history.
    // ------------------------------------------------------------------
    {
        let r6_home = tempfile::tempdir().expect("r6 stop home");
        let stop_client = client.clone();
        let rt_handle = tokio::runtime::Handle::current();
        let calls = Arc::new(AtomicUsize::new(0));
        let model = HttpFixture::start(move |req| {
            if req.path != "/v1/chat/completions" {
                return MockHttpResponse::json(404, json!({}));
            }
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r6-stop-1",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{"id": "c_r6_wait", "type": "function", "function": {"name": "desktop_act", "arguments": "{\"steps\":[{\"op\":\"wait_ms\",\"ms\":10}]}"}}]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
                    }),
                )
            } else {
                let sc = stop_client.clone();
                let _ = rt_handle.block_on(sc.stop());
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "r6-stop-2",
                        "object": "chat.completion",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "final after stop"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55}
                    }),
                )
            }
        });
        let cfg = r6_home.path().join("r6_stop.toml");
        std::fs::write(
            &cfg,
            format!(
                "version = 1\nlocal_only = true\n[providers.local]\nkind = \"openai-compat\"\nmodel = \"gpt-4o\"\nendpoint = \"{}/v1\"\n[routing]\nspeech = \"disabled\"\nbrain = \"local\"\ndecide = \"local\"\nmotor = \"direct\"\nverify = \"os\"\n",
                model.base_url
            ),
        )
        .unwrap();
        let out = run_cli_prompt(r6_home.path(), &lock_dir, &cfg, &endpoint, "r6 stop lease revoke", true, vec![]).await;
        assert!(!out.status.success(), "R6: revoked lease release must exit non-zero");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("lease_invalid") || stdout.contains("lease") || stdout.contains("blocked"),
            "R6: expected lease revocation error, got {stdout}"
        );
        let events = read_jsonl_events(r6_home.path());
        let has_usage = events.iter().any(|e| {
            let s = e.to_string();
            s.contains("\"input_tokens\":100") && s.contains("\"output_tokens\":10")
        });
        assert!(
            has_usage,
            "R6 FAILED: 100+10 token usage missing after Stop-induced lease_invalid! events={events:?}"
        );
        let has_wait_step = events.iter().any(|e| {
            let s = e.to_string();
            s.contains("\"action\":\"wait\"") && s.contains("\"disposition\":\"executed\"")
        });
        assert!(
            has_wait_step,
            "R6 FAILED: executed Wait step missing in history after Stop-induced lease_invalid! events={events:?}"
        );
    }

    // ------------------------------------------------------------------
    // 5. Reverse R1: standard client attaching to a dry_run daemon is
    //    also refused so it never silently relaxes or surprises.
    // ------------------------------------------------------------------
    shutdown_daemon(&mut guard, &client).await;

    let dry_daemon_cfg = temp_dir.path().join("dry_daemon.toml");
    std::fs::write(
        &dry_daemon_cfg,
        "version = 1\nlocal_only = true\n[control]\nexecution_mode = \"dry_run\"\n[routing]\nspeech = \"disabled\"\nbrain = \"disabled\"\ndecide = \"disabled\"\nmotor = \"direct\"\nverify = \"os\"\n",
    )
    .unwrap();
    let dry_endpoint = unique_live_pipe();
    let mut dry_cmd = Command::new(env!("CARGO_BIN_EXE_kikidive"));
    isolated_home(&mut dry_cmd, temp_dir.path());
    dry_cmd
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .arg("--config")
        .arg(&dry_daemon_cfg)
        .arg("--ipc-endpoint")
        .arg(&dry_endpoint)
        .args(["daemon", "run", "--headless"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut dry_guard = DaemonGuard {
        child: dry_cmd.spawn().expect("spawn dry_run daemon"),
    };
    let dry_client = E1Client::new(dry_endpoint.clone());
    let _ = wait_daemon_ready(&mut dry_guard, &dry_client).await;

    let std_client_cfg = temp_dir.path().join("std_client.toml");
    std::fs::write(
        &std_client_cfg,
        "version = 1\nlocal_only = true\n[providers.local]\nkind = \"openai-compat\"\nmodel = \"gpt-4o\"\nendpoint = \"http://127.0.0.1:9/v1\"\n[routing]\nspeech = \"disabled\"\nbrain = \"local\"\ndecide = \"local\"\nmotor = \"direct\"\nverify = \"os\"\n",
    )
    .unwrap();
    let rev_out = run_cli_prompt(
        temp_dir.path(),
        &lock_dir,
        &std_client_cfg,
        &dry_endpoint,
        "r1 reverse std client on dry daemon",
        true,
        vec![],
    )
    .await;
    assert!(
        !rev_out.status.success(),
        "R1 reverse FAILED: standard client must be refused on dry_run daemon"
    );
    assert!(
        String::from_utf8_lossy(&rev_out.stdout).contains("execution_mode_conflict"),
        "R1 reverse expected execution_mode_conflict, got {}",
        String::from_utf8_lossy(&rev_out.stdout)
    );
    shutdown_daemon(&mut dry_guard, &dry_client).await;
}
