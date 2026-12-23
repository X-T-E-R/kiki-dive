//! Real-binary end-to-end regressions for R1 review findings LOOP-01, LOOP-03,
//! LOOP-05, LOOP-06, and LOOP-07 against a live Form B daemon, IPC pipe, and
//! loopback HTTP fixtures.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use deskdive::desktop::{
    Capabilities, CaptureRequest, DesktopBackend, DesktopError, FakeDesktop, InputEvent,
    Observation, Primitive, Receipt,
};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

mod support;
use support::{
    FormBDaemon, HttpFixture, MockHttpResponse, binary, isolated_home, non_blank_frame,
    shared_app_configs,
};

fn chat_text(content: &str) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": "chatcmpl-r2-text",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 10,
                "total_tokens": 110
            }
        }),
    )
}

fn chat_tool_call(id: &str, name: &str, args: &Value) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": format!("chatcmpl-{id}"),
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args.to_string()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 10,
                "total_tokens": 110
            }
        }),
    )
}

fn count_images_in_request(body: &Value) -> usize {
    body["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter_map(|msg| msg["content"].as_array())
                .flatten()
                .filter(|part| part["type"] == "image_url")
                .count()
        })
        .unwrap_or(0)
}

/// Whether the note about the screen tells the model that it is shown pictures.
fn told_it_sees(body: &Value) -> bool {
    let messages = body["messages"].to_string();
    let told = [true, false].map(|sees| messages.contains(&format!(r#"\"vision\":{sees}"#)));
    assert_ne!(told[0], told[1], "{messages}");
    told[0]
}

fn latest_tool_result_json(body: &Value) -> Option<Value> {
    let envelope = body["messages"]
        .as_array()?
        .iter()
        .rev()
        .find(|msg| msg["role"] == "tool")
        .and_then(|msg| msg["content"].as_str())
        .and_then(|content| serde_json::from_str::<Value>(content).ok())?;
    Some(envelope.get("output").cloned().unwrap_or(envelope))
}

struct CountingDesktop {
    inner: Arc<FakeDesktop>,
    observe_calls: AtomicUsize,
    fail_observe: AtomicBool,
    fail_after_first: AtomicBool,
}

impl CountingDesktop {
    fn new() -> Arc<Self> {
        let inner = FakeDesktop::new();
        inner.set_frame(non_blank_frame()).expect("set frame");
        Arc::new(Self {
            inner: Arc::new(inner),
            observe_calls: AtomicUsize::new(0),
            fail_observe: AtomicBool::new(false),
            fail_after_first: AtomicBool::new(false),
        })
    }

    fn observe_count(&self) -> usize {
        self.observe_calls.load(Ordering::SeqCst)
    }

    fn recorded(&self) -> Vec<Primitive> {
        self.inner.recorded()
    }
}

impl DesktopBackend for CountingDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let n = self.observe_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let fail_now = self.fail_observe.load(Ordering::SeqCst)
            || (self.fail_after_first.load(Ordering::SeqCst) && n >= 2);
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if fail_now {
                return Err(DesktopError::Backend("simulated capture failure".into()));
            }
            inner.observe(request).await
        })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.apply(observation_id, primitive, token).await })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.release_all_inputs().await })
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn display_topology(&self) -> BoxFuture<'_, Result<cua_contract::DisplayTopology, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.display_topology().await })
    }
}

/// LOOP-01 & LOOP-07: explicit `--model`, `--provider`, `--reasoning-effort`,
/// `--temperature`, and `--max-tokens` overrides reach the client's real model
/// HTTP POSTs without hitting `route_policy_conflict` or mutating `deskdive.toml`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop01_and_loop07_cli_overrides_reach_real_model_without_mutating_disk() {
    let primary_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let primary_capture = Arc::clone(&primary_bodies);
    let primary_http = HttpFixture::start(move |req| {
        if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
            primary_capture.lock().unwrap().push(parsed);
        }
        chat_text("ok from primary")
    });

    let other_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let other_capture = Arc::clone(&other_bodies);
    let other_http = HttpFixture::start(move |req| {
        if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
            other_capture.lock().unwrap().push(parsed);
        }
        chat_text("ok from other")
    });

    let config_toml = format!(
        r#"
version = 1
local_only = false

[providers.primary]
kind = "deepseek"
endpoint = "{primary_url}/v1"
model = "deepseek-flash"
api_key_env = "TEST_DS_KEY"
reasoning_effort = "high"

[providers.other]
kind = "deepseek"
endpoint = "{other_url}/v1"
model = "deepseek-flash"
api_key_env = "TEST_DS_KEY"
reasoning_effort = "low"

[routing]
brain = "primary"
"#,
        primary_url = primary_http.base_url,
        other_url = other_http.base_url,
    );

    let server_toml = format!(
        r#"
version = 1
local_only = false

[providers.primary]
kind = "openai-compat"
endpoint = "{primary_url}/v1"
model = "deepseek-flash"

[routing]
brain = "primary"
"#,
        primary_url = primary_http.base_url,
    );
    let (server_app, _) = shared_app_configs(&server_toml);
    let desktop_impl = CountingDesktop::new();
    let desktop: Arc<dyn DesktopBackend> = desktop_impl.clone();
    let daemon = FormBDaemon::start(&server_app, desktop).await;

    let home = tempfile::tempdir().expect("home");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");

    // 1. --model deepseek-v4-pro + --reasoning-effort off + --temperature 0.0 + --max-tokens 512
    let endpoint = daemon.endpoint.clone();
    let cfg = config_path.clone();
    let home_path = home.path().to_path_buf();
    let out1 = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &home_path);
        cmd.env("TEST_DS_KEY", "sk-test-loop01")
            .arg("run")
            .arg("--config")
            .arg(&cfg)
            .args([
                "--prompt",
                "hello pro off",
                "--headless",
                "--json",
                "--ipc-endpoint",
            ])
            .arg(&endpoint)
            .args([
                "--model",
                "deepseek-v4-pro",
                "--reasoning-effort",
                "off",
                "--temperature",
                "0.0",
                "--max-tokens",
                "512",
            ])
            .output()
            .expect("run 1")
    })
    .await
    .unwrap();
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        out1.status.success(),
        "explicit --model override must not fail with route_policy_conflict\nstdout: {stdout1}\nstderr: {stderr1}"
    );
    let json1: Value = serde_json::from_str(stdout1.trim()).expect("json 1");
    assert_eq!(json1["telemetry"]["model"], "deepseek-v4-pro");
    assert_eq!(json1["telemetry"]["thinking_enabled"], false);
    {
        let bodies = primary_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["model"], "deepseek-v4-pro");
        assert_eq!(bodies[0]["thinking"]["type"], "disabled");
        assert!(bodies[0].get("reasoning_effort").is_none(), "there is no effort to ask for");
        assert_eq!(bodies[0]["max_tokens"], 512);
        assert_eq!(bodies[0]["temperature"], 0.0);
        assert_eq!(count_images_in_request(&bodies[0]), 0, "Pro must receive 0 images");
    }

    // 2. --provider other + --reasoning-effort low + --temperature 0.0 + --max-tokens 2048
    let endpoint = daemon.endpoint.clone();
    let cfg = config_path.clone();
    let home_path = home.path().to_path_buf();
    let out2 = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &home_path);
        cmd.env("TEST_DS_KEY", "sk-test-loop01")
            .arg("run")
            .arg("--config")
            .arg(&cfg)
            .args([
                "--prompt",
                "hello other low",
                "--headless",
                "--json",
                "--ipc-endpoint",
            ])
            .arg(&endpoint)
            .args([
                "--provider",
                "other",
                "--reasoning-effort",
                "low",
                "--temperature",
                "0.0",
                "--max-tokens",
                "2048",
            ])
            .output()
            .expect("run 2")
    })
    .await
    .unwrap();
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        out2.status.success(),
        "explicit --provider override must not fail with route_policy_conflict\nstdout: {stdout2}\nstderr: {stderr2}"
    );
    let json2: Value = serde_json::from_str(stdout2.trim()).expect("json 2");
    assert_eq!(json2["telemetry"]["provider"], "other");
    assert_eq!(json2["telemetry"]["thinking_enabled"], true);
    {
        let bodies = other_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["model"], "deepseek-flash");
        assert_eq!(bodies[0]["thinking"]["type"], "enabled");
        assert_eq!(bodies[0]["reasoning_effort"], "low");
        assert_eq!(bodies[0]["max_tokens"], 2048);
        assert!(
            bodies[0].get("temperature").is_none(),
            "thinking enabled must omit temperature even when --temperature was passed"
        );
        assert_eq!(count_images_in_request(&bodies[0]), 1, "Flash must receive 1 initial image");
    }

    // 3. Default run without --max-tokens/--temperature must NOT lock an artificial cap.
    let endpoint = daemon.endpoint.clone();
    let cfg = config_path.clone();
    let home_path = home.path().to_path_buf();
    let out3 = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &home_path);
        cmd.env("TEST_DS_KEY", "sk-test-loop01")
            .arg("run")
            .arg("--config")
            .arg(&cfg)
            .args([
                "--prompt",
                "hello default",
                "--headless",
                "--json",
                "--ipc-endpoint",
            ])
            .arg(&endpoint)
            .output()
            .expect("run 3")
    })
    .await
    .unwrap();
    assert!(out3.status.success());
    {
        let bodies = primary_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[1].get("max_tokens").is_none());
        assert!(bodies[1].get("temperature").is_none());
    }

    // Disk deskdive.toml must remain byte-identical.
    let on_disk = std::fs::read_to_string(&config_path).expect("read config");
    assert_eq!(on_disk, config_toml);

    daemon.shutdown().await;
}

/// LOOP-03: fallback between text-only Pro and vision Flash updates runtime
/// `with_vision`, initial frame (reusing the single E1 capture), static system
/// prompt, and `desktop_observe` `vision_attached` cleanly in both directions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop03_fallback_updates_vision_prompt_and_attachments_both_directions() {
    // Direction A: Pro (503) -> Flash (vision)
    let pro_503 = HttpFixture::start(|_| MockHttpResponse::json(503, json!({"error": "overloaded"})));
    let flash_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let flash_capture = Arc::clone(&flash_bodies);
    let flash_step = Arc::new(AtomicUsize::new(0));
    let flash_step_ref = Arc::clone(&flash_step);
    let flash_http = HttpFixture::start(move |req| {
        if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
            flash_capture.lock().unwrap().push(parsed);
        }
        let n = flash_step_ref.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            chat_tool_call("obs_fb_1", "desktop_observe", &json!({}))
        } else {
            chat_text("flash fallback succeeded")
        }
    });

    let cfg_pro_to_flash = format!(
        r#"
version = 1
local_only = false

[providers.pro_primary]
kind = "deepseek"
endpoint = "{pro_url}/v1"
model = "deepseek-v4-pro"
api_key_env = "TEST_DS_KEY"
reasoning_effort = "low"

[providers.flash_fb]
kind = "deepseek"
endpoint = "{flash_url}/v1"
model = "deepseek-flash"
api_key_env = "TEST_DS_KEY"
reasoning_effort = "low"

[routing]
brain = "pro_primary"
brain_fallbacks = ["flash_fb"]
"#,
        pro_url = pro_503.base_url,
        flash_url = flash_http.base_url,
    );

    let server_toml_a = format!(
        r#"
version = 1
local_only = false

[providers.pro_primary]
kind = "openai-compat"
endpoint = "{pro_url}/v1"
model = "deepseek-v4-pro"

[routing]
brain = "pro_primary"
"#,
        pro_url = pro_503.base_url,
    );
    let (server_app, _) = shared_app_configs(&server_toml_a);
    let desktop_a = CountingDesktop::new();
    let daemon_a = FormBDaemon::start(&server_app, desktop_a.clone()).await;
    let home_a = tempfile::tempdir().expect("home_a");
    let cfg_path_a = home_a.path().join("deskdive.toml");
    std::fs::write(&cfg_path_a, &cfg_pro_to_flash).unwrap();

    let ep = daemon_a.endpoint.clone();
    let cp = cfg_path_a.clone();
    let hp = home_a.path().to_path_buf();
    let out_a = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.env("TEST_DS_KEY", "sk-test-loop03")
            .arg("run")
            .arg("--config")
            .arg(&cp)
            .args(["--prompt", "inspect screen", "--headless", "--json", "--ipc-endpoint"])
            .arg(&ep)
            .output()
            .expect("pro->flash run")
    })
    .await
    .unwrap();
    let stdout_a = String::from_utf8_lossy(&out_a.stdout);
    assert!(out_a.status.success(), "pro->flash failed: {stdout_a}");
    {
        let bodies = flash_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(
            count_images_in_request(&bodies[0]),
            1,
            "Flash fallback first POST must receive the reused initial screenshot"
        );
        assert!(told_it_sees(&bodies[0]));
        let obs_receipt = latest_tool_result_json(&bodies[1]).expect("tool receipt");
        assert_eq!(obs_receipt["captured"], true, "{obs_receipt}");
        assert!(
            count_images_in_request(&bodies[1]) >= 1,
            "Flash fallback second POST after desktop_observe must carry screenshot"
        );
    }
    // 1 initial observe (shared, not recaptured on fallback) + 1 tool observe = 2 total.
    assert_eq!(desktop_a.observe_count(), 2, "must not recapture E1 for fallback candidate");
    daemon_a.shutdown().await;

    // Direction B: Flash (503) -> Pro (text-only)
    let flash_503 =
        HttpFixture::start(|_| MockHttpResponse::json(503, json!({"error": "overloaded"})));
    let pro_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let pro_capture = Arc::clone(&pro_bodies);
    let pro_step = Arc::new(AtomicUsize::new(0));
    let pro_step_ref = Arc::clone(&pro_step);
    let pro_http = HttpFixture::start(move |req| {
        if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
            pro_capture.lock().unwrap().push(parsed);
        }
        let n = pro_step_ref.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            chat_tool_call("obs_fb_2", "desktop_observe", &json!({}))
        } else {
            chat_text("pro fallback succeeded")
        }
    });

    let cfg_flash_to_pro = format!(
        r#"
version = 1
local_only = false

[providers.flash_primary]
kind = "deepseek"
endpoint = "{flash_url}/v1"
model = "deepseek-flash"
api_key_env = "TEST_DS_KEY"
reasoning_effort = "low"

[providers.pro_fb]
kind = "deepseek"
endpoint = "{pro_url}/v1"
model = "deepseek-v4-pro"
api_key_env = "TEST_DS_KEY"
reasoning_effort = "low"

[routing]
brain = "flash_primary"
brain_fallbacks = ["pro_fb"]
"#,
        flash_url = flash_503.base_url,
        pro_url = pro_http.base_url,
    );

    let server_toml_b = format!(
        r#"
version = 1
local_only = false

[providers.flash_primary]
kind = "openai-compat"
endpoint = "{flash_url}/v1"
model = "deepseek-flash"

[routing]
brain = "flash_primary"
"#,
        flash_url = flash_503.base_url,
    );
    let (server_app_b, _) = shared_app_configs(&server_toml_b);
    let desktop_b = CountingDesktop::new();
    let daemon_b = FormBDaemon::start(&server_app_b, desktop_b.clone()).await;
    let home_b = tempfile::tempdir().expect("home_b");
    let cfg_path_b = home_b.path().join("deskdive.toml");
    std::fs::write(&cfg_path_b, &cfg_flash_to_pro).unwrap();

    let ep = daemon_b.endpoint.clone();
    let cp = cfg_path_b.clone();
    let hp = home_b.path().to_path_buf();
    let out_b = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.env("TEST_DS_KEY", "sk-test-loop03")
            .arg("run")
            .arg("--config")
            .arg(&cp)
            .args(["--prompt", "inspect text", "--headless", "--json", "--ipc-endpoint"])
            .arg(&ep)
            .output()
            .expect("flash->pro run")
    })
    .await
    .unwrap();
    let stdout_b = String::from_utf8_lossy(&out_b.stdout);
    assert!(out_b.status.success(), "flash->pro failed: {stdout_b}");
    {
        let bodies = pro_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(count_images_in_request(&bodies[0]), 0, "Pro fallback first POST must have 0 images");
        assert!(!told_it_sees(&bodies[0]));
        assert_eq!(count_images_in_request(&bodies[1]), 0, "Pro fallback second POST must have 0 images");
    }
    assert_eq!(desktop_b.observe_count(), 2);
    daemon_b.shutdown().await;
}

/// LOOP-05: post-action observe failure invalidates the actionable snapshot so
/// a subsequent `desktop_act` MUST refresh first (refusing to inject a second
/// click while capture still fails), and once capture recovers it binds the new
/// observation_id without replaying the first click.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop05_post_observe_failure_invalidates_stale_snapshot_and_blocks_second_click() {
    let desktop = CountingDesktop::new();
    desktop.fail_after_first.store(true, Ordering::SeqCst);

    let desktop_for_http = Arc::clone(&desktop);
    let step = Arc::new(AtomicUsize::new(0));
    let step_ref = Arc::clone(&step);
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_capture = Arc::clone(&bodies);

    let model_http = HttpFixture::start(move |req| {
        if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
            bodies_capture.lock().unwrap().push(parsed);
        }
        let n = step_ref.fetch_add(1, Ordering::SeqCst);
        match n {
            // Turn 0: click #1 -> post-action observe fails & invalidates actionable obs 1.
            0 => chat_tool_call(
                "act_1",
                "desktop_act",
                &json!({"steps": [{"op": "click", "target": {"x": 0.25, "y": 0.5}}]}),
            ),
            // Turn 1: model tries click #2 directly while capture is STILL broken.
            // Because obs 1 was invalidated, desktop_act must refresh first -> fails -> NO 2nd click!
            1 => chat_tool_call(
                "act_2_blocked",
                "desktop_act",
                &json!({"steps": [{"op": "click", "target": {"x": 0.60, "y": 0.5}}]}),
            ),
            // Turn 2: allow capture to recover, then model refreshes via desktop_observe({}).
            2 => {
                desktop_for_http.fail_after_first.store(false, Ordering::SeqCst);
                chat_tool_call("obs_recover", "desktop_observe", &json!({}))
            }
            // Turn 3: now click #2 on the freshly captured observation_id!
            3 => chat_tool_call(
                "act_2_recovered",
                "desktop_act",
                &json!({"steps": [{"op": "click", "target": {"x": 0.60, "y": 0.5}}]}),
            ),
            _ => chat_text("recovered and completed"),
        }
    });

    let config_toml = format!(
        r#"
version = 1
local_only = false

[providers.primary]
kind = "deepseek"
endpoint = "{url}/v1"
model = "deepseek-flash"
api_key_env = "TEST_DS_KEY"
reasoning_effort = "off"

[routing]
brain = "primary"
"#,
        url = model_http.base_url
    );

    let server_toml = format!(
        r#"
version = 1
local_only = false

[providers.primary]
kind = "openai-compat"
endpoint = "{url}/v1"
model = "deepseek-flash"

[routing]
brain = "primary"
"#,
        url = model_http.base_url
    );
    let (server_app, _) = shared_app_configs(&server_toml);
    let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
    let home = tempfile::tempdir().expect("home");
    let cfg_path = home.path().join("deskdive.toml");
    std::fs::write(&cfg_path, &config_toml).unwrap();

    let ep = daemon.endpoint.clone();
    let cp = cfg_path.clone();
    let hp = home.path().to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.env("TEST_DS_KEY", "sk-test-loop05")
            .arg("run")
            .arg("--config")
            .arg(&cp)
            .args(["--prompt", "click twice safely", "--headless", "--json", "--ipc-endpoint"])
            .arg(&ep)
            .output()
            .expect("loop05 run")
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "loop05 run failed: {stdout}");

    // Exactly 2 clicks total: click #1 + recovered click #2. The blocked click #2 NEVER executed!
    let clicks_count = desktop
        .recorded()
        .into_iter()
        .filter(|p| matches!(p, Primitive::Click { .. }))
        .count();
    assert_eq!(
        clicks_count,
        2,
        "blocked stale click must NOT execute; expected exactly 2 clicks total, got: {:?}",
        desktop.recorded()
    );

    let recorded_bodies = bodies.lock().unwrap();
    assert_eq!(recorded_bodies.len(), 5);
    // After turn 0: act_1 failed post-observe -> ok=false and why.
    let turn1_tool = latest_tool_result_json(&recorded_bodies[1]).expect("turn 1 tool result");
    assert_eq!(turn1_tool["ok"], false);
    assert!(turn1_tool["post_observe_error"].is_string(), "{turn1_tool}");
    assert!(turn1_tool.get("after_frame").is_none(), "{turn1_tool}");

    // After turn 1: act_2_blocked failed refresh BEFORE injecting (error message in tool turn).
    let turn2_tool_str = recorded_bodies[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .unwrap_or("");
    assert!(
        turn2_tool_str.contains("desktop_act_observe_failed"),
        "second click on invalidated frame must fail refresh before injection, got: {turn2_tool_str}"
    );

    // After turn 3: recovered click bound a FRESH observation_id (> 1).
    let turn4_tool = latest_tool_result_json(&recorded_bodies[4]).expect("turn 4 tool result");
    assert_eq!(turn4_tool["ok"], true);
    let frame = turn4_tool["after_frame"].as_str().expect("a frame");
    assert!(frame.starts_with('v') && frame != "v1", "{frame}");

    daemon.shutdown().await;
}

/// LOOP-06: `first_action_ms` measures the first side-effectful input boundary
/// and does NOT include a trailing `wait_ms`; pure `wait_ms` keeps
/// `first_action_ms: null`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop06_first_action_ms_excludes_trailing_wait_and_pure_wait_has_none() {
    async fn run_with_steps(steps: Value) -> (Value, Option<Value>) {
        let step_idx = Arc::new(AtomicUsize::new(0));
        let step_ref = Arc::clone(&step_idx);
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_capture = Arc::clone(&bodies);
        let steps_clone = steps.clone();
        let http = HttpFixture::start(move |req| {
            if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
                bodies_capture.lock().unwrap().push(parsed);
            }
            if step_ref.fetch_add(1, Ordering::SeqCst) == 0 {
                chat_tool_call("act_wait", "desktop_act", &json!({"steps": steps_clone}))
            } else {
                chat_text("done")
            }
        });
        let config_toml = format!(
            r#"
version = 1
local_only = false

[providers.primary]
kind = "deepseek"
endpoint = "{url}/v1"
model = "deepseek-flash"
api_key_env = "TEST_DS_KEY"
reasoning_effort = "off"

[routing]
brain = "primary"
"#,
            url = http.base_url
        );
        let server_toml = format!(
            r#"
version = 1
local_only = false

[providers.primary]
kind = "openai-compat"
endpoint = "{url}/v1"
model = "deepseek-flash"

[routing]
brain = "primary"
"#,
            url = http.base_url
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let desktop = CountingDesktop::new();
        let daemon = FormBDaemon::start(&server_app, desktop).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(&cfg_path, &config_toml).unwrap();

        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_DS_KEY", "sk-test-loop06")
                .arg("run")
                .arg("--config")
                .arg(&cp)
                .args(["--prompt", "timing check", "--headless", "--json", "--ipc-endpoint"])
                .arg(&ep)
                .output()
                .expect("loop06 run")
        })
        .await
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "loop06 run failed: {stdout}");
        let cli_json: Value = serde_json::from_str(stdout.trim()).expect("cli json");
        let tool_json = bodies
            .lock()
            .unwrap()
            .get(1)
            .and_then(latest_tool_result_json);
        daemon.shutdown().await;
        (cli_json, tool_json)
    }

    let (fast_json, fast_tool) = run_with_steps(json!([
        {"op": "click", "target": {"x": 0.25, "y": 0.5}},
        {"op": "wait_ms", "ms": 0}
    ]))
    .await;
    let (slow_json, slow_tool) = run_with_steps(json!([
        {"op": "click", "target": {"x": 0.25, "y": 0.5}},
        {"op": "wait_ms", "ms": 800}
    ]))
    .await;

    assert_eq!(fast_tool.as_ref().unwrap()["state"], "executed");
    assert_eq!(slow_tool.as_ref().unwrap()["state"], "executed");

    let fast_first = fast_json["telemetry"]["first_action_ms"]
        .as_u64()
        .expect("fast first_action_ms");
    let slow_first = slow_json["telemetry"]["first_action_ms"]
        .as_u64()
        .expect("slow first_action_ms");
    let slow_elapsed = slow_json["telemetry"]["elapsed_ms"]
        .as_u64()
        .expect("slow elapsed_ms");
    assert!(
        slow_elapsed >= slow_first + 650,
        "trailing 800ms wait must NOT be folded into first_action_ms (first={slow_first}ms, elapsed={slow_elapsed}ms)"
    );
    assert!(
        // The first of the two runs may start slowly; only the longer wait may not show.
        slow_first < fast_first + 500,
        "the 800ms trailing wait shows in first_action_ms (0ms wait: {fast_first}ms, 800ms wait: {slow_first}ms)"
    );

    // Only waiting is carried out, and no input was made.
    let (wait_json, wait_tool) = run_with_steps(json!([{"op": "wait_ms", "ms": 50}])).await;
    assert_eq!(wait_tool.as_ref().unwrap()["state"], "executed");
    assert!(
        wait_json["telemetry"]["first_action_ms"].is_null(),
        "pure wait_ms must keep first_action_ms=null, got: {}",
        wait_json["telemetry"]
    );
}

/// LOOP-01 (R2 delta): under `local_only = true`, an unused cloud entry in
/// `brain_fallbacks` must NOT block a healthy local loopback primary (with or
/// without `--reasoning-effort low`), whereas explicitly targeting the cloud
/// provider via `--provider` (or as primary) still fails closed before any
/// request with `local_mode_violation` and exit code 5 (`Blocked`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop01_local_only_unused_cloud_fallback_allows_healthy_local_primary_and_blocks_cloud_override()
{
    let local_posts = Arc::new(AtomicUsize::new(0));
    let local_posts_ref = Arc::clone(&local_posts);
    let local_http = HttpFixture::start(move |_| {
        local_posts_ref.fetch_add(1, Ordering::SeqCst);
        chat_text("ok from healthy local primary")
    });

    let config_toml = format!(
        r#"
version = 1
local_only = true

[providers.primary]
kind = "openai-compat"
endpoint = "{local_url}/v1"
model = "local-brain"

[providers.cloud_backup]
kind = "openai-compat"
endpoint = "https://remote.invalid/v1"
model = "cloud-model"

[routing]
brain = "primary"
brain_fallbacks = ["cloud_backup"]
"#,
        local_url = local_http.base_url
    );

    let (server_app, _) = shared_app_configs(&config_toml);
    let desktop = CountingDesktop::new();
    let daemon = FormBDaemon::start(&server_app, desktop).await;

    let home = tempfile::tempdir().expect("home");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");

    // 1a. Healthy local primary + unused cloud fallback -> 1 local POST, exit 0.
    let ep = daemon.endpoint.clone();
    let cp = config_path.clone();
    let hp = home.path().to_path_buf();
    let out1 = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.arg("run")
            .arg("--config")
            .arg(&cp)
            .args([
                "--prompt",
                "local with cloud fallback",
                "--headless",
                "--json",
                "--ipc-endpoint",
            ])
            .arg(&ep)
            .output()
            .expect("run 1a")
    })
    .await
    .unwrap();
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        out1.status.success(),
        "healthy local primary with unused cloud fallback must succeed\nstdout: {stdout1}\nstderr: {stderr1}"
    );
    assert_eq!(local_posts.load(Ordering::SeqCst), 1);

    // 1b. Same with `--reasoning-effort low` -> 1 more local POST (2 total), exit 0.
    let ep = daemon.endpoint.clone();
    let cp = config_path.clone();
    let hp = home.path().to_path_buf();
    let out2 = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.arg("run")
            .arg("--config")
            .arg(&cp)
            .args([
                "--prompt",
                "local with effort override",
                "--headless",
                "--json",
                "--ipc-endpoint",
            ])
            .arg(&ep)
            .args(["--reasoning-effort", "low"])
            .output()
            .expect("run 1b")
    })
    .await
    .unwrap();
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        out2.status.success(),
        "healthy local primary + --reasoning-effort low with unused cloud fallback must succeed\nstdout: {stdout2}\nstderr: {stderr2}"
    );
    assert_eq!(local_posts.load(Ordering::SeqCst), 2);

    // 2a. Explicit `--provider cloud_backup` under `local_only = true` -> exit 5, `local_mode_violation`, 0 new POSTs.
    let ep = daemon.endpoint.clone();
    let cp = config_path.clone();
    let hp = home.path().to_path_buf();
    let out3 = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.arg("run")
            .arg("--config")
            .arg(&cp)
            .args([
                "--prompt",
                "attempt cloud override",
                "--headless",
                "--json",
                "--ipc-endpoint",
            ])
            .arg(&ep)
            .args(["--provider", "cloud_backup"])
            .output()
            .expect("run 2a")
    })
    .await
    .unwrap();
    let stdout3 = String::from_utf8_lossy(&out3.stdout);
    assert_eq!(
        out3.status.code(),
        Some(i32::from(deskdive::cli::ExitStatusCode::Blocked as u8)),
        "explicit cloud override under local_only must exit Blocked (5): {stdout3}"
    );
    let err3: Value = serde_json::from_str(stdout3.trim()).expect("err3 json");
    assert_eq!(err3["ok"], false);
    assert_eq!(err3["error"], "local_mode_violation");
    assert_eq!(local_posts.load(Ordering::SeqCst), 2, "must emit 0 new POSTs");

    // 2b. Cloud configured directly as primary (same route label as resident) under
    // `local_only = true` -> exit 5, `local_mode_violation`, 0 new POSTs.
    let cloud_primary_toml = r#"
version = 1
local_only = true

[providers.primary]
kind = "openai-compat"
endpoint = "https://remote.invalid/v1"
model = "local-brain"

[routing]
brain = "primary"
"#;
    let cloud_cfg_path = home.path().join("deskdive-cloud-primary.toml");
    std::fs::write(&cloud_cfg_path, cloud_primary_toml).expect("write cloud primary config");
    let ep = daemon.endpoint.clone();
    let hp = home.path().to_path_buf();
    let out4 = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.arg("run")
            .arg("--config")
            .arg(&cloud_cfg_path)
            .args([
                "--prompt",
                "cloud primary under local_only",
                "--headless",
                "--json",
                "--ipc-endpoint",
            ])
            .arg(&ep)
            .output()
            .expect("run 2b")
    })
    .await
    .unwrap();
    let stdout4 = String::from_utf8_lossy(&out4.stdout);
    assert_eq!(
        out4.status.code(),
        Some(i32::from(deskdive::cli::ExitStatusCode::Blocked as u8)),
        "cloud primary under local_only must exit Blocked (5): {stdout4}"
    );
    let err4: Value = serde_json::from_str(stdout4.trim()).expect("err4 json");
    assert_eq!(err4["ok"], false);
    assert_eq!(err4["error"], "local_mode_violation");
    assert_eq!(local_posts.load(Ordering::SeqCst), 2, "must emit 0 new POSTs");

    // Disk config must remain untouched.
    assert_eq!(
        std::fs::read_to_string(&config_path).expect("read config"),
        config_toml
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_run_loads_only_requested_schemas_then_uses_the_real_workspace_tool() {
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let requests = bodies.clone();
    let http = HttpFixture::start(move |req| {
        let mut requests = requests.lock().unwrap();
        requests.push(serde_json::from_str(&req.body).unwrap());
        match requests.len() {
            1 => chat_tool_call("invalid", "load_tools", &json!({"names":["read_file", "unknown"]})),
            2 => chat_tool_call("load", "load_tools", &json!({"names":["read_file"]})),
            3 => chat_tool_call("read", "read_file", &json!({"path":"fixture.txt"})),
            _ => chat_text("done"),
        }
    });
    let config = format!(r#"
version = 1
local_only = false
[providers.primary]
kind = "openai-compat"
endpoint = "{}/v1"
model = "deepseek-flash"
[routing]
brain = "primary"
"#, http.base_url);
    let (server, _) = shared_app_configs(&config);
    let daemon = FormBDaemon::start(&server, CountingDesktop::new()).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("fixture.txt"), "unique-workspace-contents").unwrap();
    let cfg = home.path().join("deskdive.toml");
    std::fs::write(&cfg, config.replace("kind = \"openai-compat\"", "kind = \"deepseek\"\napi_key_env = \"TEST_DS_KEY\"\nreasoning_effort = \"off\"")
        + "\n[chat.tools]\ninline_tools = [\"list_directory\"]\nenable_run_command = false\n").unwrap();
    let endpoint = daemon.endpoint.clone();
    let output = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, home.path());
        cmd.current_dir(home.path())
            .env("TEST_DS_KEY", "sk-test-deferred")
            .args(["run", "--config"]).arg(cfg)
            .args(["--prompt", "read fixture.txt", "--headless", "--json", "--ipc-endpoint"])
            .arg(endpoint).output().unwrap()
    }).await.unwrap();
    daemon.shutdown().await;
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    let requests = bodies.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for (i, req) in requests.iter().enumerate() {
        let tools = req["tools"].as_array().unwrap();
        let has = |name: &str| tools.iter().any(|t| t["function"]["name"] == name);
        assert!(has("desktop_observe") && has("desktop_act") && has("send_user_message"));
        assert!(has("list_directory") && has("load_tools"));
        assert_eq!(has("read_file"), i >= 2);
        assert!(!has("remote_action") && !has("write_file"));
        assert!(!req["tools"].to_string().contains("run_command"));
    }
    assert!(requests[3]["messages"].to_string().contains("unique-workspace-contents"));
}
