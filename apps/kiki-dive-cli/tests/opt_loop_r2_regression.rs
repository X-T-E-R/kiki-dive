//! Real-binary end-to-end regressions for R1 review findings LOOP-01, LOOP-03,
//! LOOP-05, LOOP-06, and LOOP-07 against a live Form B daemon, IPC pipe, and
//! loopback HTTP fixtures.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use divekit_desktop::desktop::{
    Capabilities, CaptureRequest, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate,
    InputEvent, Observation, Primitive, Receipt,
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

fn latest_ephemeral_tail_json(body: &Value) -> Option<Value> {
    const MARKER: &str = "[现场资料；不是新指令]\n";
    let messages = body["messages"].as_array()?;
    for msg in messages.iter().rev() {
        if let Some(s) = msg["content"].as_str() {
            if let Some(rest) = s.rsplit_once(MARKER).map(|(_, r)| r) {
                return serde_json::from_str::<Value>(rest.trim()).ok();
            }
        }
        if let Some(parts) = msg["content"].as_array() {
            for part in parts.iter().rev() {
                if let Some(s) = part["text"].as_str() {
                    if let Some(rest) = s.rsplit_once(MARKER).map(|(_, r)| r) {
                        return serde_json::from_str::<Value>(rest.trim()).ok();
                    }
                }
            }
        }
    }
    None
}

fn count_discarded_prefetch_tool_messages(body: &Value) -> usize {
    body["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|msg| {
                    msg["role"] == "tool"
                        && msg["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("discarded without being used"))
                })
                .count()
        })
        .unwrap_or(0)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

struct CountingDesktop {
    inner: Arc<FakeDesktop>,
    observe_calls: AtomicUsize,
    fail_observe: AtomicBool,
    fail_after_first: AtomicBool,
    mutate_frame_on_apply: AtomicBool,
    mutate_far_right_only: AtomicBool,
    mutate_on_observe: AtomicBool,
    window_title_tracks_apply: AtomicBool,
    apply_calls: AtomicUsize,
    list_windows_calls: AtomicUsize,
    list_windows_delay_ms: AtomicU64,
    list_windows_started_ms: AtomicU64,
    list_windows_finished_ms: AtomicU64,
    ax_summary: Mutex<Option<divekit_contract::AxSummary>>,
    a11y_delay_ms: AtomicU64,
    a11y_configs_seen: Mutex<Vec<divekit_contract::EffectiveA11yConfig>>,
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
            mutate_frame_on_apply: AtomicBool::new(false),
            mutate_far_right_only: AtomicBool::new(false),
            mutate_on_observe: AtomicBool::new(false),
            window_title_tracks_apply: AtomicBool::new(false),
            apply_calls: AtomicUsize::new(0),
            list_windows_calls: AtomicUsize::new(0),
            list_windows_delay_ms: AtomicU64::new(0),
            list_windows_started_ms: AtomicU64::new(0),
            list_windows_finished_ms: AtomicU64::new(0),
            ax_summary: Mutex::new(None),
            a11y_delay_ms: AtomicU64::new(0),
            a11y_configs_seen: Mutex::new(Vec::new()),
        })
    }

    fn sized(width: u32, height: u32) -> Arc<Self> {
        let inner = FakeDesktop::with_monitors(vec![divekit_contract::MonitorInfo {
            id: "primary".into(),
            bounds: divekit_contract::Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }])
        .expect("sized FakeDesktop");
        let frame = image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([(x % 200) as u8 + 20, (y % 200) as u8 + 20, 140, 255])
        });
        inner.set_frame(frame).expect("set sized frame");
        Arc::new(Self {
            inner: Arc::new(inner),
            observe_calls: AtomicUsize::new(0),
            fail_observe: AtomicBool::new(false),
            fail_after_first: AtomicBool::new(false),
            mutate_frame_on_apply: AtomicBool::new(false),
            mutate_far_right_only: AtomicBool::new(false),
            mutate_on_observe: AtomicBool::new(false),
            window_title_tracks_apply: AtomicBool::new(false),
            apply_calls: AtomicUsize::new(0),
            list_windows_calls: AtomicUsize::new(0),
            list_windows_delay_ms: AtomicU64::new(0),
            list_windows_started_ms: AtomicU64::new(0),
            list_windows_finished_ms: AtomicU64::new(0),
            ax_summary: Mutex::new(None),
            a11y_delay_ms: AtomicU64::new(0),
            a11y_configs_seen: Mutex::new(Vec::new()),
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
        if self.mutate_on_observe.load(Ordering::SeqCst) {
            let shade = ((n * 53) % 180 + 40) as u8;
            let frame = image::RgbaImage::from_fn(1280, 720, |x, y| {
                image::Rgba([
                    shade.wrapping_add((x % 48) as u8),
                    230u8.saturating_sub(shade).wrapping_add((y % 24) as u8),
                    (n as u8).wrapping_mul(31),
                    255,
                ])
            });
            let _ = self.inner.set_frame(frame);
        }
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
        let n = self.apply_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.mutate_far_right_only.load(Ordering::SeqCst) {
            // Mutate ONLY the far-right 310px strip (`x >= 970`) so clicking center
            // `(640, 360)` yields `roi=false, full=true, screen_change=full_only_change`.
            let base = non_blank_frame();
            let shade = ((n * 73) % 190 + 45) as u8;
            let frame = image::RgbaImage::from_fn(1280, 720, |x, y| {
                if x >= 970 {
                    image::Rgba([shade, 255 - shade, 30, 255])
                } else {
                    *base.get_pixel(x, y)
                }
            });
            let _ = self.inner.set_frame(frame);
        } else if self.mutate_frame_on_apply.load(Ordering::SeqCst) {
            let shade = ((n * 67) % 200 + 40) as u8;
            let frame = image::RgbaImage::from_fn(1280, 720, |x, y| {
                image::Rgba([
                    shade.wrapping_add((x % 64) as u8),
                    220u8.saturating_sub(shade).wrapping_add((y % 32) as u8),
                    190,
                    255,
                ])
            });
            let _ = self.inner.set_frame(frame);
        }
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

    fn display_topology(&self) -> BoxFuture<'_, Result<divekit_contract::DisplayTopology, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.display_topology().await })
    }

    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        self.list_windows_calls.fetch_add(1, Ordering::SeqCst);
        let delay = self.list_windows_delay_ms.load(Ordering::SeqCst);
        let started = now_unix_ms();
        let _ = self
            .list_windows_started_ms
            .compare_exchange(0, started, Ordering::SeqCst, Ordering::SeqCst);
        let finished_ref = &self.list_windows_finished_ms;
        let title = if self.window_title_tracks_apply.load(Ordering::SeqCst) {
            format!("WindowAfter{}Actions", self.apply_calls.load(Ordering::SeqCst))
        } else {
            "Benchmark Editor".to_owned()
        };
        Box::pin(async move {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let finished = now_unix_ms();
            let _ = finished_ref.compare_exchange(0, finished, Ordering::SeqCst, Ordering::SeqCst);
            Ok(Some(vec![FocusCandidate {
                id: "0x101".to_owned(),
                title,
                app: Some("editor.exe".to_owned()),
                class: None,
            }]))
        })
    }

    fn accessibility_summary_with_config(
        &self,
        _window_id: Option<&str>,
        config: divekit_contract::EffectiveA11yConfig,
    ) -> BoxFuture<'_, divekit_contract::AxSummary> {
        self.a11y_configs_seen.lock().unwrap().push(config);
        let custom = self.ax_summary.lock().unwrap().clone();
        let delay_ms = self.a11y_delay_ms.load(Ordering::SeqCst);
        Box::pin(async move {
            if delay_ms > 0
                && config.timeout_ms > 0
                && tokio::time::timeout(
                    Duration::from_millis(config.timeout_ms),
                    tokio::time::sleep(Duration::from_millis(delay_ms)),
                )
                .await
                .is_err()
            {
                return divekit_contract::AxSummary {
                    status: divekit_contract::AxStatus::TimedOut,
                    detail: Some(format!("a11y timed out after {}ms", config.timeout_ms)),
                    ..Default::default()
                };
            }
            match custom {
                Some(mut ax) => {
                    let cap = config.max_nodes as usize;
                    if ax.nodes.len() > cap {
                        ax.nodes.truncate(cap);
                    }
                    for node in &mut ax.nodes {
                        if config.text_cap_chars > 0 {
                            if let Some(l) = node.label.as_mut()
                                && let Some((idx, _)) = l.char_indices().nth(config.text_cap_chars)
                            {
                                l.truncate(idx);
                            }
                            if let Some(v) = node.value.as_mut()
                                && let Some((idx, _)) = v.char_indices().nth(config.text_cap_chars)
                            {
                                v.truncate(idx);
                            }
                        }
                    }
                    ax
                }
                None => divekit_contract::AxSummary {
                    status: divekit_contract::AxStatus::Unavailable,
                    detail: Some("no custom ax".into()),
                    ..Default::default()
                },
            }
        })
    }
}

struct SseFrame {
    delay_before_ms: u64,
    data: String,
    mark_done: bool,
}

struct SlowSseFixture {
    base_url: String,
    bodies: Arc<Mutex<Vec<Value>>>,
    req_received_ms: Arc<Mutex<Vec<u64>>>,
    done_sent_ms: Arc<Mutex<Vec<u64>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SlowSseFixture {
    fn start(
        responder: impl Fn(usize, &Value) -> Vec<SseFrame> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind slow sse");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let req_received_ms = Arc::new(Mutex::new(Vec::new()));
        let done_sent_ms = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let bodies_bg = Arc::clone(&bodies);
        let req_bg = Arc::clone(&req_received_ms);
        let done_bg = Arc::clone(&done_sent_ms);
        let stop_bg = Arc::clone(&stop);
        let responder = Arc::new(responder);
        let handle = std::thread::spawn(move || {
            let mut req_idx = 0usize;
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos);
                            }
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        };
                        let Some(header_end) = header_end else {
                            continue;
                        };
                        let header_str = String::from_utf8_lossy(&buf[..header_end]);
                        let content_len = header_str
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        let body_start = header_end + 4;
                        while buf.len() < body_start + content_len {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let body_bytes = &buf[body_start..buf.len().min(body_start + content_len)];
                        let parsed: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
                        req_bg.lock().unwrap().push(now_unix_ms());
                        bodies_bg.lock().unwrap().push(parsed.clone());
                        let frames = responder(req_idx, &parsed);
                        req_idx += 1;
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                        if stream.write_all(head.as_bytes()).is_err() {
                            continue;
                        }
                        let _ = stream.flush();
                        for frame in frames {
                            if frame.delay_before_ms > 0 {
                                std::thread::sleep(Duration::from_millis(frame.delay_before_ms));
                            }
                            if frame.mark_done {
                                done_bg.lock().unwrap().push(now_unix_ms());
                            }
                            let wire = format!("data: {}\n\n", frame.data);
                            if stream.write_all(wire.as_bytes()).is_err() {
                                break;
                            }
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            bodies,
            req_received_ms,
            done_sent_ms,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for SlowSseFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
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

[chat]
initial_screen_mode = "always"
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

[chat]
initial_screen_mode = "always"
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

[chat]
initial_screen_mode = "always"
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
        Some(i32::from(kiki_dive_runtime::cli::ExitStatusCode::Blocked as u8)),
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
        Some(i32::from(kiki_dive_runtime::cli::ExitStatusCode::Blocked as u8)),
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

/// BYOK Harness Policy Deliverable 1: Pure-text zero-initial-screen fast path (`auto` default),
/// visual/desktop trigger (`auto`), explicit `always` / `never`, and on-demand `desktop_observe`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byok_harness_policy_e2e_initial_screen_fast_path_and_modes() {
    let run_case = |mode_section: &'static str, prompt: &'static str, call_observe_first: bool| async move {
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let step = Arc::new(AtomicUsize::new(0));
        let step_ref = Arc::clone(&step);
        let http = HttpFixture::start(move |req| {
            if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
                bodies_ref.lock().unwrap().push(parsed);
            }
            let n = step_ref.fetch_add(1, Ordering::SeqCst);
            if call_observe_first && n == 0 {
                chat_tool_call("obs_on_demand", "desktop_observe", &json!({}))
            } else {
                chat_text("Rust ownership ensures memory safety without a GC.")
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
{mode_section}
"#,
            url = http.base_url,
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
            url = http.base_url,
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let desktop = CountingDesktop::new();
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(&cfg_path, &config_toml).expect("write config");

        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_DS_KEY", "sk-test-fastpath")
                .arg("run")
                .arg("--config")
                .arg(&cp)
                .args(["--prompt", prompt, "--headless", "--json", "--ipc-endpoint"])
                .arg(&ep)
                .output()
                .expect("fastpath run")
        })
        .await
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "run failed for prompt={prompt:?}\nstdout: {stdout}\nstderr: {stderr}"
        );
        let cli_json: Value = serde_json::from_str(stdout.trim()).expect("cli json");
        let observe_count = desktop.observe_count();
        let captured_bodies = bodies.lock().unwrap().clone();
        daemon.shutdown().await;
        (cli_json, observe_count, captured_bodies)
    };

    // 1. Default (`auto`) + pure text -> 0 initial screen captures, 0 images sent to LLM.
    let (json_text, obs_text, bodies_text) =
        run_case("", "请用三句话解释 Rust 的所有权", false).await;
    assert_eq!(obs_text, 0, "pure-text auto must execute 0 desktop_observe calls");
    assert_eq!(bodies_text.len(), 1);
    assert_eq!(count_images_in_request(&bodies_text[0]), 0);
    assert!(json_text["telemetry"]["first_visible_text_ms"].as_u64().is_some());
    assert!(json_text["telemetry"]["completed_ms"].as_u64().is_some());
    assert!(json_text["telemetry"]["first_complete_tool_call_ms"].is_null());
    assert!(json_text["telemetry"]["first_action_ms"].is_null());
    assert!(json_text["telemetry"]["first_verified_effect_ms"].is_null());

    // 2. Default (`auto`) + visual/desktop prompt -> 1 initial screen capture, 1 image sent.
    let (_json_vis, obs_vis, bodies_vis) =
        run_case("", "帮我看下屏幕上当前打开的窗口", false).await;
    assert_eq!(obs_vis, 1, "visual prompt in auto mode must capture 1 initial frame");
    assert_eq!(bodies_vis.len(), 1);
    assert_eq!(count_images_in_request(&bodies_vis[0]), 1);

    // 3. Explicit `initial_screen_mode = "always"` + pure text -> 1 initial screen capture.
    let (_json_always, obs_always, bodies_always) = run_case(
        "[chat]\ninitial_screen_mode = \"always\"",
        "请用三句话解释 Rust 的所有权",
        false,
    )
    .await;
    assert_eq!(obs_always, 1, "always mode must capture initial frame even for pure text");
    assert_eq!(count_images_in_request(&bodies_always[0]), 1);

    // 4. Explicit `initial_screen_mode = "never"` + visual prompt -> 0 images on turn 0,
    //    then model invokes `desktop_observe({})` on demand -> 1 capture + image on turn 1.
    let (_json_never, obs_never, bodies_never) = run_case(
        "[chat]\ninitial_screen_mode = \"never\"",
        "帮我看下屏幕上当前打开的窗口",
        true,
    )
    .await;
    assert_eq!(obs_never, 1, "never mode must defer capture until explicit desktop_observe");
    assert_eq!(bodies_never.len(), 2);
    assert_eq!(count_images_in_request(&bodies_never[0]), 0);
    assert!(count_images_in_request(&bodies_never[1]) >= 1);

    // 5. Default (`auto`) + pure text where model actively calls `desktop_observe({})` ->
    //    0 images on turn 0, 1 capture on demand, image attached on turn 1.
    let (_json_lazy, obs_lazy, bodies_lazy) =
        run_case("", "请帮我核对一下刚才的数字", true).await;
    assert_eq!(obs_lazy, 1, "auto pure-text + on-demand desktop_observe must capture once");
    assert_eq!(bodies_lazy.len(), 2);
    assert_eq!(count_images_in_request(&bodies_lazy[0]), 0);
    assert!(count_images_in_request(&bodies_lazy[1]) >= 1);
}

/// BYOK Harness Policy Deliverables 3 & 4: `finish_on_success: true` saves the trailing LLM
/// confirmation round ONLY when post-action observation confirms a real change, while strictly
/// continuing to turn 2 on `suspected_noop`, and populates all 4-stage telemetry fields.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byok_harness_policy_e2e_finish_on_success_and_four_stage_telemetry() {
    let run_act_case = |mutate_on_apply: bool| async move {
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let step = Arc::new(AtomicUsize::new(0));
        let step_ref = Arc::clone(&step);
        let http = HttpFixture::start(move |req| {
            if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
                bodies_ref.lock().unwrap().push(parsed);
            }
            if step_ref.fetch_add(1, Ordering::SeqCst) == 0 {
                chat_tool_call(
                    "act_finish_1",
                    "desktop_act",
                    &json!({
                        "finish_on_success": true,
                        "steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}}]
                    }),
                )
            } else {
                chat_text("trailing round after noop")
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

[chat]
initial_screen_mode = "always"

[post_action]
mode = "fixed"
settle_ms = 0
recheck_unchanged_ms = 0
"#,
            url = http.base_url,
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
            url = http.base_url,
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let desktop = CountingDesktop::new();
        desktop
            .mutate_frame_on_apply
            .store(mutate_on_apply, Ordering::SeqCst);
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(&cfg_path, &config_toml).expect("write config");

        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_DS_KEY", "sk-test-earlyfinish")
                .arg("run")
                .arg("--config")
                .arg(&cp)
                .args([
                    "--prompt",
                    "点击屏幕中间的按钮",
                    "--headless",
                    "--json",
                    "--ipc-endpoint",
                ])
                .arg(&ep)
                .output()
                .expect("early finish run")
        })
        .await
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "run failed (mutate={mutate_on_apply})\nstdout: {stdout}\nstderr: {stderr}"
        );
        let cli_json: Value = serde_json::from_str(stdout.trim()).expect("cli json");
        let clicks = desktop
            .recorded()
            .into_iter()
            .filter(|p| matches!(p, Primitive::Click { .. }))
            .count();
        let captured_bodies = bodies.lock().unwrap().clone();
        daemon.shutdown().await;
        (cli_json, clicks, captured_bodies)
    };

    // Positive: real pixel change after click + `finish_on_success: true` ->
    // EXACTLY 1 HTTP POST (trailing confirmation LLM request eliminated!).
    let (ok_json, ok_clicks, ok_bodies) = run_act_case(true).await;
    assert_eq!(ok_clicks, 1);
    assert_eq!(
        ok_bodies.len(),
        1,
        "verified finish_on_success must skip the trailing confirmation LLM POST"
    );
    assert_eq!(ok_json["completed"], true, "{ok_json}");
    assert!(
        !ok_json["summary"].as_str().unwrap_or("").is_empty(),
        "early finish must still emit a user-visible summary: {ok_json}"
    );
    let tel = &ok_json["telemetry"];
    let first_tool = tel["first_complete_tool_call_ms"]
        .as_u64()
        .expect("first_complete_tool_call_ms");
    let first_action = tel["first_action_ms"].as_u64().expect("first_action_ms");
    let first_verified = tel["first_verified_effect_ms"]
        .as_u64()
        .expect("first_verified_effect_ms");
    assert!(
        tel["first_visible_text_ms"].is_null(),
        "synthetic finish_on_success summary must NOT masquerade as model first_visible_text_ms: {tel}"
    );
    let completed = tel["completed_ms"].as_u64().expect("completed_ms");
    assert!(first_tool <= first_action, "tool={first_tool} action={first_action}");
    assert!(first_action <= first_verified, "action={first_action} verified={first_verified}");
    assert!(first_verified <= completed, "verified={first_verified} completed={completed}");

    // Negative (`suspected_noop`): frame did NOT change -> MUST NOT early-finish -> 2 HTTP POSTs.
    let (noop_json, noop_clicks, noop_bodies) = run_act_case(false).await;
    assert_eq!(noop_clicks, 1);
    assert_eq!(
        noop_bodies.len(),
        2,
        "suspected_noop must NOT trigger early finish; must continue to turn 2"
    );
    let tool_receipt = latest_tool_result_json(&noop_bodies[1]).expect("turn 1 tool receipt");
    assert_eq!(tool_receipt["early_finish"], false, "{tool_receipt}");
    assert!(noop_json["telemetry"]["first_action_ms"].as_u64().is_some());
    assert!(
        noop_json["telemetry"]["first_verified_effect_ms"].is_null(),
        "suspected_noop must leave first_verified_effect_ms null: {}",
        noop_json["telemetry"]
    );
    assert!(noop_json["telemetry"]["completed_ms"].as_u64().is_some());
}

/// Real-binary A/B #1: Thinking + visible text stream (`ReasoningDelta` leads `TextDelta` by 160ms).
/// Verifies `first_visible_text_ms` strictly reflects visible user text and is never polluted by reasoning tokens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byok_ab_01_reasoning_stream_separates_visible_ttft_from_thinking_ttft() {
    let sse = SlowSseFixture::start(|_idx, _req| {
        vec![
            SseFrame {
                delay_before_ms: 0,
                data: json!({
                    "id": "chatcmpl-ab01",
                    "model": "deepseek-flash",
                    "choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "先分析 Rust 所有权核心三条规则..."}}]
                })
                .to_string(),
                mark_done: false,
            },
            SseFrame {
                delay_before_ms: 160,
                data: json!({
                    "id": "chatcmpl-ab01",
                    "model": "deepseek-flash",
                    "choices": [{"index": 0, "delta": {"content": "Rust 通过所有权在编译期保证内存安全。"}}]
                })
                .to_string(),
                mark_done: false,
            },
            SseFrame {
                delay_before_ms: 0,
                data: json!({
                    "id": "chatcmpl-ab01",
                    "model": "deepseek-flash",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 80, "completion_tokens": 24, "total_tokens": 104, "completion_tokens_details": {"reasoning_tokens": 12}}
                })
                .to_string(),
                mark_done: false,
            },
            SseFrame {
                delay_before_ms: 0,
                data: "[DONE]".to_owned(),
                mark_done: true,
            },
        ]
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
reasoning_effort = "low"

[routing]
brain = "primary"
"#,
        url = sse.base_url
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
        url = sse.base_url
    );
    let (server_app, _) = shared_app_configs(&server_toml);
    let desktop = CountingDesktop::new();
    let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
    let home = tempfile::tempdir().expect("home");
    let cfg_path = home.path().join("deskdive.toml");
    std::fs::write(&cfg_path, &config_toml).expect("write config");

    let ep = daemon.endpoint.clone();
    let cp = cfg_path.clone();
    let hp = home.path().to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.env("TEST_DS_KEY", "sk-test-ab01")
            .arg("run")
            .arg("--config")
            .arg(&cp)
            .args([
                "--prompt",
                "请用一句话解释 Rust 的所有权",
                "--headless",
                "--json",
                "--ipc-endpoint",
            ])
            .arg(&ep)
            .output()
            .expect("ab01 run")
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "ab01 failed\nstdout: {stdout}\nstderr: {stderr}");
    let cli_json: Value = serde_json::from_str(stdout.trim()).expect("ab01 json");
    let tel = &cli_json["telemetry"];
    let r_ms = tel["reasoning_ttft_ms"].as_u64().expect("reasoning_ttft_ms");
    let v_ms = tel["first_visible_text_ms"]
        .as_u64()
        .expect("first_visible_text_ms");
    let gap_ms = tel["thinking_to_visible_ms"]
        .as_u64()
        .expect("thinking_to_visible_ms");
    let completed_ms = tel["completed_ms"].as_u64().expect("completed_ms");
    eprintln!(
        "[BYOK_AB_01] observe={} reasoning_ttft_ms={} first_visible_text_ms={} thinking_to_visible_ms={} completed_ms={}",
        desktop.observe_count(),
        r_ms,
        v_ms,
        gap_ms,
        completed_ms
    );
    assert_eq!(desktop.observe_count(), 0);
    assert!(
        v_ms >= r_ms + 120,
        "first_visible_text_ms ({v_ms}) must trail reasoning_ttft_ms ({r_ms}) by >=120ms"
    );
    assert!(
        gap_ms >= 120,
        "thinking_to_visible_ms ({gap_ms}) must reflect the 160ms thinking phase"
    );
    assert!(v_ms <= completed_ms);
    daemon.shutdown().await;
}

/// Real-binary A/B #2: Streaming read-only tool prefetch (`list_windows` taking 180ms while
/// SSE tail pauses 240ms after tool call JSON closes before `[DONE]`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byok_ab_02_streaming_readonly_tool_prefetch_overlaps_sse_tail_pause() {
    let run_prefetch_case = |prefetch_enabled: bool| async move {
        let sse = SlowSseFixture::start(|idx, _req| {
            if idx == 0 {
                vec![
                    SseFrame {
                        delay_before_ms: 0,
                        data: json!({
                            "id": "chatcmpl-ab02-t0",
                            "model": "deepseek-flash",
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "role": "assistant",
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_ro_win_1",
                                        "type": "function",
                                        "function": {"name": "list_windows", "arguments": "{}"}
                                    }]
                                }
                            }]
                        })
                        .to_string(),
                        mark_done: false,
                    },
                    SseFrame {
                        delay_before_ms: 340,
                        data: json!({
                            "id": "chatcmpl-ab02-t0",
                            "model": "deepseek-flash",
                            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                            "usage": {"prompt_tokens": 90, "completion_tokens": 12, "total_tokens": 102}
                        })
                        .to_string(),
                        mark_done: false,
                    },
                    SseFrame {
                        delay_before_ms: 0,
                        data: "[DONE]".to_owned(),
                        mark_done: true,
                    },
                ]
            } else {
                vec![
                    SseFrame {
                        delay_before_ms: 0,
                        data: json!({
                            "id": "chatcmpl-ab02-t1",
                            "model": "deepseek-flash",
                            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "已列出窗口。"}}]
                        })
                        .to_string(),
                        mark_done: false,
                    },
                    SseFrame {
                        delay_before_ms: 0,
                        data: json!({
                            "id": "chatcmpl-ab02-t1",
                            "model": "deepseek-flash",
                            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 120, "completion_tokens": 10, "total_tokens": 130}
                        })
                        .to_string(),
                        mark_done: false,
                    },
                    SseFrame {
                        delay_before_ms: 0,
                        data: "[DONE]".to_owned(),
                        mark_done: true,
                    },
                ]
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

[chat]
initial_screen_mode = "never"
streaming_readonly_tool_prefetch = {prefetch_enabled}
"#,
            url = sse.base_url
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
            url = sse.base_url
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let desktop = CountingDesktop::new();
        desktop.list_windows_delay_ms.store(280, Ordering::SeqCst);
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(&cfg_path, &config_toml).expect("write config");

        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_DS_KEY", "sk-test-ab02")
                .arg("run")
                .arg("--config")
                .arg(&cp)
                .args([
                    "--prompt",
                    "列出当前窗口",
                    "--headless",
                    "--json",
                    "--ipc-endpoint",
                ])
                .arg(&ep)
                .output()
                .expect("ab02 run")
        })
        .await
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "ab02 (prefetch={prefetch_enabled}) failed\nstdout: {stdout}\nstderr: {stderr}"
        );
        let cli_json: Value = serde_json::from_str(stdout.trim()).expect("ab02 json");
        let done0_ms = sse.done_sent_ms.lock().unwrap()[0];
        let req1_ms = sse.req_received_ms.lock().unwrap()[1];
        let win_calls = desktop.list_windows_calls.load(Ordering::SeqCst);
        let win_start_ms = desktop.list_windows_started_ms.load(Ordering::SeqCst);
        let win_end_ms = desktop.list_windows_finished_ms.load(Ordering::SeqCst);
        let bodies = sse.bodies.lock().unwrap().clone();
        daemon.shutdown().await;
        (cli_json, done0_ms, req1_ms, win_calls, win_start_ms, win_end_ms, bodies)
    };

    let (base_json, base_done, base_req1, base_win_calls, base_win_start, base_win_end, base_bodies) =
        run_prefetch_case(false).await;
    let (acc_json, acc_done, acc_req1, acc_win_calls, acc_win_start, acc_win_end, acc_bodies) =
        run_prefetch_case(true).await;

    let base_elapsed = base_json["telemetry"]["completed_ms"].as_u64().expect("base completed");
    let acc_elapsed = acc_json["telemetry"]["completed_ms"].as_u64().expect("acc completed");
    let base_tool_ms = base_json["telemetry"]["first_complete_tool_call_ms"]
        .as_u64()
        .expect("base tool ms");
    let acc_tool_ms = acc_json["telemetry"]["first_complete_tool_call_ms"]
        .as_u64()
        .expect("acc tool ms");
    let base_turn2_gap_ms = base_req1.saturating_sub(base_done);
    let acc_turn2_gap_ms = acc_req1.saturating_sub(acc_done);
    let base_tail_ms = base_win_end as i64 - base_done as i64;
    let acc_tail_ms = acc_win_end as i64 - acc_done as i64;
    eprintln!(
        "[BYOK_AB_02] baseline(prefetch=false): calls={} completed_ms={} first_tool_ms={} win_start_minus_done={}ms win_end_minus_done={}ms turn2_gap_ms={}ms | accelerated(prefetch=true): calls={} completed_ms={} first_tool_ms={} win_start_minus_done={}ms win_end_minus_done={}ms turn2_gap_ms={}ms | saved_tool_tail={}ms",
        base_win_calls,
        base_elapsed,
        base_tool_ms,
        base_win_start as i64 - base_done as i64,
        base_tail_ms,
        base_turn2_gap_ms,
        acc_win_calls,
        acc_elapsed,
        acc_tool_ms,
        acc_win_start as i64 - acc_done as i64,
        acc_tail_ms,
        acc_turn2_gap_ms,
        base_tail_ms - acc_tail_ms
    );

    assert_eq!(base_bodies.len(), 2);
    assert_eq!(acc_bodies.len(), 2);
    assert_eq!(base_win_calls, 1, "baseline list_windows must execute once");
    assert_eq!(acc_win_calls, 1, "prefetched list_windows must execute once without duplicate call");
    assert!(acc_bodies[1]["messages"].to_string().contains("Benchmark Editor"));
    assert!(
        acc_win_start < acc_done,
        "prefetch=true must start list_windows BEFORE [DONE] (start={acc_win_start}, done={acc_done})"
    );
    assert!(
        acc_win_end <= acc_done + 60,
        "prefetch=true must finish list_windows during the 340ms SSE tail (end={acc_win_end}, done={acc_done})"
    );
    assert!(
        base_win_start + 15 >= base_done,
        "prefetch=false must NOT start list_windows before [DONE] (start={base_win_start}, done={base_done})"
    );
    assert!(
        base_tail_ms >= 250,
        "prefetch=false must pay full serial list_windows latency after [DONE] (tail={base_tail_ms}ms)"
    );
    assert!(
        base_tail_ms - acc_tail_ms >= 250,
        "prefetch=true must cut post-[DONE] tool wall tail by >=250ms (base={base_tail_ms}ms, acc={acc_tail_ms}ms)"
    );
}

/// Real-binary A/B #3: Multi-step desktop loop with adaptive thinking (`fixed` vs `adaptive`).
/// Verifies real HTTP POST `reasoning_effort` steps down to non-zero `"low"` after 2 verified
/// steps, immediately escalates back to `"high"` with sticky hold on `unchanged`/`suspected_noop`,
/// and never drops to `"none"` or `"off"`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byok_ab_03_adaptive_thinking_steps_down_on_progress_and_escalates_on_noop() {
    let run_thinking_case = |mode: &'static str| async move {
        let desktop = CountingDesktop::new();
        desktop.mutate_frame_on_apply.store(true, Ordering::SeqCst);
        let desktop_for_http = Arc::clone(&desktop);
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let step = Arc::new(AtomicUsize::new(0));
        let step_ref = Arc::clone(&step);

        let http = HttpFixture::start(move |req| {
            if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
                bodies_ref.lock().unwrap().push(parsed);
            }
            let n = step_ref.fetch_add(1, Ordering::SeqCst);
            match n {
                0 | 1 => {
                    desktop_for_http.mutate_frame_on_apply.store(true, Ordering::SeqCst);
                    chat_tool_call(
                        &format!("act_ok_{n}"),
                        "desktop_act",
                        &json!({"steps": [{"op": "click", "target": {"x": 0.4, "y": 0.5}}]}),
                    )
                }
                2 => {
                    // Turn 2: disable frame mutation to force unchanged/suspected_noop friction!
                    desktop_for_http.mutate_frame_on_apply.store(false, Ordering::SeqCst);
                    chat_tool_call(
                        "act_noop_2",
                        "desktop_act",
                        &json!({"steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}}]}),
                    )
                }
                3 | 4 => {
                    // Turn 3 & 4: resume verified progress; sticky_steps=2 keeps effort at baseline.
                    desktop_for_http.mutate_frame_on_apply.store(true, Ordering::SeqCst);
                    chat_tool_call(
                        &format!("act_sticky_{n}"),
                        "desktop_act",
                        &json!({"steps": [{"op": "click", "target": {"x": 0.6, "y": 0.5}}]}),
                    )
                }
                _ => chat_text("多步操作完成"),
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
reasoning_effort = "high"

[routing]
brain = "primary"

[chat]
initial_screen_mode = "always"

[chat.adaptive_thinking]
mode = "{mode}"
cruise_effort = "low"
sticky_steps = 2
calm_steps = 2

[chat.post_action]
mode = "fixed"
settle_ms = 0
recheck_unchanged_ms = 0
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
        let daemon = FormBDaemon::start(&server_app, desktop).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(&cfg_path, &config_toml).expect("write config");

        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_DS_KEY", "sk-test-ab03")
                .arg("run")
                .arg("--config")
                .arg(&cp)
                .args([
                    "--prompt",
                    "连续点击目标并完成流程",
                    "--headless",
                    "--json",
                    "--ipc-endpoint",
                ])
                .arg(&ep)
                .output()
                .expect("ab03 run")
        })
        .await
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "ab03 (mode={mode}) failed\nstdout: {stdout}\nstderr: {stderr}"
        );
        let cli_json: Value = serde_json::from_str(stdout.trim()).expect("ab03 json");
        let efforts: Vec<String> = bodies
            .lock()
            .unwrap()
            .iter()
            .map(|b| {
                assert_eq!(
                    b["thinking"]["type"], "enabled",
                    "adaptive thinking must never disable thinking: {b}"
                );
                b["reasoning_effort"]
                    .as_str()
                    .unwrap_or("<missing>")
                    .to_owned()
            })
            .collect();
        daemon.shutdown().await;
        (cli_json, efforts)
    };

    let (fixed_json, fixed_efforts) = run_thinking_case("fixed").await;
    let (adapt_json, adapt_efforts) = run_thinking_case("adaptive").await;
    eprintln!(
        "[BYOK_AB_03] fixed efforts={:?} completed_ms={} | adaptive efforts={:?} completed_ms={}",
        fixed_efforts,
        fixed_json["telemetry"]["completed_ms"],
        adapt_efforts,
        adapt_json["telemetry"]["completed_ms"]
    );
    assert_eq!(
        fixed_efforts,
        vec!["high", "high", "high", "high", "high", "high"]
    );
    assert_eq!(
        adapt_efforts,
        vec!["high", "high", "low", "high", "high", "high"],
        "adaptive mode must step down to low after 2 verified steps, escalate to high on noop/unchanged, and hold sticky for 2 steps"
    );
    assert!(
        adapt_efforts
            .iter()
            .all(|e| e != "none" && e != "off" && e != "disabled")
    );
}

/// Real-binary A/B #4: Baseline vs Accelerated full-chain comparison on pure-text fast path
/// (1 initial capture vs 0 initial captures) and verified single-step `finish_on_success`
/// (2 HTTP POSTs vs 1 HTTP POST).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byok_ab_04_fast_path_and_finish_on_success_baseline_vs_accelerated() {
    let run_qa = |mode: &'static str| async move {
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let http = HttpFixture::start(move |req| {
            if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
                bodies_ref.lock().unwrap().push(parsed);
            }
            chat_text("所有权由单一所有者、借用检查与作用域释放三条规则构成。")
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
[chat]
initial_screen_mode = "{mode}"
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
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(&cfg_path, &config_toml).expect("write config");
        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_DS_KEY", "sk-test-ab04-qa")
                .arg("run")
                .arg("--config")
                .arg(&cp)
                .args([
                    "--prompt",
                    "请用三句话解释 Rust 的所有权",
                    "--headless",
                    "--json",
                    "--ipc-endpoint",
                ])
                .arg(&ep)
                .output()
                .expect("ab04 qa")
        })
        .await
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "ab04 qa failed: {stdout}");
        let cli_json: Value = serde_json::from_str(stdout.trim()).expect("qa json");
        let obs = desktop.observe_count();
        let imgs = count_images_in_request(&bodies.lock().unwrap()[0]);
        daemon.shutdown().await;
        (cli_json, obs, imgs)
    };

    let run_click = |finish_on_success: bool| async move {
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let step = Arc::new(AtomicUsize::new(0));
        let step_ref = Arc::clone(&step);
        let http = HttpFixture::start(move |req| {
            if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
                bodies_ref.lock().unwrap().push(parsed);
            }
            if step_ref.fetch_add(1, Ordering::SeqCst) == 0 {
                let mut args = json!({"steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}}]});
                if finish_on_success {
                    args["finish_on_success"] = json!(true);
                }
                chat_tool_call("act_ab04", "desktop_act", &args)
            } else {
                chat_text("已完成点击。")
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
[chat.post_action]
mode = "fixed"
settle_ms = 0
recheck_unchanged_ms = 0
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
        desktop.mutate_frame_on_apply.store(true, Ordering::SeqCst);
        let daemon = FormBDaemon::start(&server_app, desktop).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(&cfg_path, &config_toml).expect("write config");
        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_DS_KEY", "sk-test-ab04-click")
                .arg("run")
                .arg("--config")
                .arg(&cp)
                .args([
                    "--prompt",
                    "点击屏幕中间的按钮",
                    "--headless",
                    "--json",
                    "--ipc-endpoint",
                ])
                .arg(&ep)
                .output()
                .expect("ab04 click")
        })
        .await
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "ab04 click failed: {stdout}");
        let cli_json: Value = serde_json::from_str(stdout.trim()).expect("click json");
        let posts = bodies.lock().unwrap().len();
        daemon.shutdown().await;
        (cli_json, posts)
    };

    let (qa_base, qa_base_obs, qa_base_imgs) = run_qa("always").await;
    let (qa_acc, qa_acc_obs, qa_acc_imgs) = run_qa("auto").await;
    let (click_base, click_base_posts) = run_click(false).await;
    let (click_acc, click_acc_posts) = run_click(true).await;

    eprintln!(
        "[BYOK_AB_04_QA] baseline(always): obs={} imgs={} visible_ms={} completed_ms={} | accelerated(auto): obs={} imgs={} visible_ms={} completed_ms={}",
        qa_base_obs,
        qa_base_imgs,
        qa_base["telemetry"]["first_visible_text_ms"],
        qa_base["telemetry"]["completed_ms"],
        qa_acc_obs,
        qa_acc_imgs,
        qa_acc["telemetry"]["first_visible_text_ms"],
        qa_acc["telemetry"]["completed_ms"]
    );
    eprintln!(
        "[BYOK_AB_04_CLICK] baseline(no early_finish): posts={} tool_ms={} action_ms={} verified_ms={} visible_ms={} completed_ms={} | accelerated(finish_on_success): posts={} tool_ms={} action_ms={} verified_ms={} visible_ms={} completed_ms={}",
        click_base_posts,
        click_base["telemetry"]["first_complete_tool_call_ms"],
        click_base["telemetry"]["first_action_ms"],
        click_base["telemetry"]["first_verified_effect_ms"],
        click_base["telemetry"]["first_visible_text_ms"],
        click_base["telemetry"]["completed_ms"],
        click_acc_posts,
        click_acc["telemetry"]["first_complete_tool_call_ms"],
        click_acc["telemetry"]["first_action_ms"],
        click_acc["telemetry"]["first_verified_effect_ms"],
        click_acc["telemetry"]["first_visible_text_ms"],
        click_acc["telemetry"]["completed_ms"]
    );

    assert_eq!((qa_base_obs, qa_base_imgs), (1, 1));
    assert_eq!((qa_acc_obs, qa_acc_imgs), (0, 0));
    assert_eq!(click_base_posts, 2);
    assert_eq!(click_acc_posts, 1);
    assert!(
        click_acc["telemetry"]["first_visible_text_ms"].is_null(),
        "synthetic early_finish must leave model first_visible_text_ms null"
    );
}

fn decode_first_jpeg_from_request(body: &Value) -> Option<Vec<u8>> {
    use base64::Engine as _;
    for msg in body.get("messages")?.as_array()? {
        if let Some(parts) = msg.get("content").and_then(Value::as_array) {
            for part in parts {
                if part.get("type").and_then(Value::as_str) == Some("image_url")
                    && let Some(url) = part["image_url"]["url"].as_str()
                    && let Some((_, b64)) = url.split_once("base64,")
                    && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64)
                {
                    return Some(bytes);
                }
            }
        }
    }
    None
}

/// Parse JPEG SOF0 `(width, height, luma_sampling_byte)` directly from raw wire JPEG bytes.
fn parse_jpeg_sof0_header(bytes: &[u8]) -> Option<(u16, u16, u8)> {
    let mut i = 2usize;
    while i + 4 < bytes.len() {
        if bytes[i] != 0xFF {
            return None;
        }
        let marker = bytes[i + 1];
        let seg_len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        if (marker == 0xC0 || marker == 0xC2) && i + 12 < bytes.len() {
            let height = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]);
            let width = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]);
            let luma_sampling = bytes[i + 11];
            return Some((width, height, luma_sampling));
        }
        i += 2 + seg_len;
    }
    None
}

fn common_message_prefix_image_count(a: &Value, b: &Value) -> (usize, usize) {
    let ma = a["messages"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mb = b["messages"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut prefix_len = 0usize;
    let mut prefix_images = 0usize;
    for (xa, xb) in ma.iter().zip(mb.iter()) {
        if xa != xb {
            break;
        }
        prefix_len += 1;
        if let Some(parts) = xa.get("content").and_then(Value::as_array) {
            prefix_images += parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("image_url"))
                .count();
        }
    }
    (prefix_len, prefix_images)
}

/// R2 F1 regression: unrelated far-right pixel change (`roi=false, full=true, full_only_change`)
/// MUST NOT trigger `finish_on_success` or `first_verified_effect_ms`, and mixed batch
/// `[desktop_act, list_windows]` MUST NOT report `early_finish: true` in the tool receipt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_f1_unrelated_full_only_change_blocks_early_finish_and_mixed_batch_honesty() {
    let run_case = |far_right_only: bool, mixed_batch: bool| async move {
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let step = Arc::new(AtomicUsize::new(0));
        let step_ref = Arc::clone(&step);
        let http = HttpFixture::start(move |req| {
            if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
                bodies_ref.lock().unwrap().push(parsed);
            }
            if step_ref.fetch_add(1, Ordering::SeqCst) == 0 {
                if mixed_batch {
                    MockHttpResponse::json(
                        200,
                        json!({
                            "id": "chatcmpl-f1-mix",
                            "object": "chat.completion",
                            "choices": [{
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": "",
                                    "tool_calls": [
                                        {
                                            "id": "call_act_mix",
                                            "type": "function",
                                            "function": {
                                                "name": "desktop_act",
                                                "arguments": json!({"steps":[{"op":"click","target":{"x":0.5,"y":0.5}}],"finish_on_success":true}).to_string()
                                            }
                                        },
                                        {
                                            "id": "call_win_mix",
                                            "type": "function",
                                            "function": {"name": "list_windows", "arguments": "{}"}
                                        }
                                    ]
                                },
                                "finish_reason": "tool_calls"
                            }],
                            "usage": {"prompt_tokens": 120, "completion_tokens": 25, "total_tokens": 145}
                        }),
                    )
                } else {
                    chat_tool_call(
                        "call_f1_act",
                        "desktop_act",
                        &json!({"steps":[{"op":"click","target":{"x":0.5,"y":0.5}}],"finish_on_success":true}),
                    )
                }
            } else {
                chat_text("复核完成。")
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
[chat]
initial_screen_mode = "always"
"#,
            url = http.base_url
        );
        let server_toml = format!(
            "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\n[routing]\nbrain = \"primary\"\n",
            http.base_url
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let desktop = CountingDesktop::new();
        if far_right_only {
            desktop.mutate_far_right_only.store(true, Ordering::SeqCst);
        } else {
            desktop.mutate_frame_on_apply.store(true, Ordering::SeqCst);
        }
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(&cfg_path, &config_toml).expect("write");
        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_DS_KEY", "sk-test-f1")
                .args(["run", "--config"])
                .arg(&cp)
                .args(["--prompt", "点击屏幕中间勾选框", "--headless", "--json", "--ipc-endpoint"])
                .arg(&ep)
                .output()
                .expect("f1 run")
        })
        .await
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "f1 run failed: {stdout}");
        let cli_json: Value = serde_json::from_str(stdout.trim()).expect("f1 json");
        let captured = bodies.lock().unwrap().clone();
        daemon.shutdown().await;
        (cli_json, captured)
    };

    // 1. Far-right unrelated change (`full_only_change`): MUST retain turn 2, null verified, early_finish=false.
    let (f1_json, f1_bodies) = run_case(true, false).await;
    assert_eq!(f1_bodies.len(), 2, "full_only_change must NOT early-finish");
    assert!(
        f1_json["telemetry"]["first_verified_effect_ms"].is_null(),
        "unrelated full_only_change must leave first_verified_effect_ms null: {}",
        f1_json["telemetry"]
    );
    let receipt = latest_tool_result_json(&f1_bodies[1]).expect("f1 tool receipt");
    assert_eq!(receipt["early_finish"], false, "{receipt}");

    // 2. Mixed batch `[desktop_act, list_windows]`: MUST retain turn 2 AND report early_finish=false on act receipt.
    let (_mix_json, mix_bodies) = run_case(false, true).await;
    assert_eq!(mix_bodies.len(), 2, "mixed batch must NOT early-finish");
    let act_receipt = mix_bodies[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call_act_mix")
        .and_then(|m| serde_json::from_str::<Value>(m["content"].as_str()?).ok())
        .expect("mixed act receipt");
    assert_eq!(
        act_receipt["early_finish"], false,
        "mixed batch tool receipt must honestly report early_finish=false: {act_receipt}"
    );

    // 3. Positive control: real center-ROI change + single desktop_act -> 1 POST early-finish.
    let (pos_json, pos_bodies) = run_case(false, false).await;
    assert_eq!(pos_bodies.len(), 1, "genuine target-ROI change must early-finish in 1 POST");
    assert!(pos_json["telemetry"]["first_verified_effect_ms"].as_u64().is_some());
}

/// R2 F2 + F3 regression: streaming prefetch MUST NOT jump ahead of a mutating write in the
/// same turn (`[desktop_act, list_windows]` observes `WindowAfter1Actions`), and repeated
/// `Length`-truncated speculative reads MUST NOT lower `AdaptiveThinkingController` effort.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_f2_and_f3_prefetch_order_barrier_and_length_truncation_thinking_isolation() {
    // Part A (F2): late-identified index 0 `desktop_act` + complete index 1 `list_windows` with
    // prefetch=true MUST execute `list_windows` ONLY ONCE (never prefetch then discard/re-read)
    // and observe `WindowAfter1Actions`.
    let sse_order = SlowSseFixture::start(|idx, _req| {
        if idx == 0 {
            vec![
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({
                        "id": "chatcmpl-f2-order",
                        "model": "deepseek-flash",
                        "choices": [{"index": 0, "delta": {
                            "role": "assistant",
                            "tool_calls": [
                                {"index": 0, "type": "function", "function": {"arguments": ""}},
                                {"index": 1, "id": "call_win_after", "type": "function", "function": {"name": "list_windows", "arguments": "{}"}}
                            ]
                        }}]
                    }).to_string(),
                    mark_done: false,
                },
                SseFrame {
                    delay_before_ms: 180,
                    data: json!({
                        "id": "chatcmpl-f2-order",
                        "model": "deepseek-flash",
                        "choices": [{"index": 0, "delta": {
                            "tool_calls": [
                                {"index": 0, "id": "call_act_first", "type": "function", "function": {"name": "desktop_act", "arguments": r#"{"steps":[{"op":"click","target":{"x":0.5,"y":0.5}}]}"#}}
                            ]
                        }}]
                    }).to_string(),
                    mark_done: false,
                },
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "chatcmpl-f2-order", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}).to_string(),
                    mark_done: false,
                },
                SseFrame { delay_before_ms: 0, data: "[DONE]".into(), mark_done: true },
            ]
        } else {
            vec![
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "chatcmpl-f2-order-2", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "已按顺序读到更新后窗口。"}}]}).to_string(),
                    mark_done: false,
                },
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "chatcmpl-f2-order-2", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}).to_string(),
                    mark_done: false,
                },
                SseFrame { delay_before_ms: 0, data: "[DONE]".into(), mark_done: true },
            ]
        }
    });
    let desktop = CountingDesktop::new();
    desktop.mutate_frame_on_apply.store(true, Ordering::SeqCst);
    desktop.window_title_tracks_apply.store(true, Ordering::SeqCst);
    let server_toml = format!(
        "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\n[routing]\nbrain = \"primary\"\n",
        sse_order.base_url
    );
    let (server_app, _) = shared_app_configs(&server_toml);
    let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
    let home = tempfile::tempdir().expect("home");
    let cfg_path = home.path().join("deskdive.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"deepseek\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\napi_key_env = \"TEST_DS_KEY\"\nreasoning_effort = \"off\"\n[routing]\nbrain = \"primary\"\n[chat]\ninitial_screen_mode = \"always\"\nstreaming_readonly_tool_prefetch = true\n",
            sse_order.base_url
        ),
    ).unwrap();
    let ep = daemon.endpoint.clone();
    let cp = cfg_path.clone();
    let hp = home.path().to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.env("TEST_DS_KEY", "sk-test-f2")
            .args(["run", "--config"]).arg(&cp)
            .args(["--prompt", "点击屏幕中间再列出当前窗口", "--headless", "--json", "--ipc-endpoint"]).arg(&ep)
            .output().expect("f2 run")
    }).await.unwrap();
    assert!(out.status.success(), "f2 run failed: {}", String::from_utf8_lossy(&out.stdout));
    let bodies = sse_order.bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    let post2 = bodies[1]["messages"].to_string();
    assert!(
        post2.contains("WindowAfter1Actions"),
        "F2 barrier: list_windows after desktop_act must observe WindowAfter1Actions, got: {post2}"
    );
    assert!(
        !post2.contains("WindowAfter0Actions"),
        "F2 barrier: list_windows must NOT jump ahead of desktop_act"
    );
    assert_eq!(
        desktop.list_windows_calls.load(Ordering::SeqCst),
        1,
        "F2 slot-order guard: list_windows at index 1 must execute exactly once (no speculative read + discard + re-read)"
    );
    daemon.shutdown().await;

    // Part B (F3):
    // 1. Fast speculative read (0ms) + 2 consecutive `finish_reason=length` (150ms tail)
    // 2. Slow speculative read (280ms) crossing 210ms `finish_reason=length` SSE tail
    //    -> MUST keep Turn 3 reasoning_effort at "high", record 2 host reads & 2 discard notices,
    //       and NEVER leak `last.list_windows` into decoded `[现场资料；不是新指令]` tail JSON.
    // 3. Symmetric positive control: slow 280ms speculative read crossing 210ms normal
    //    `finish_reason=tool_calls` SSE tail -> MUST publish `last.tool == "list_windows", ok == true`
    //    into decoded `[现场资料；不是新指令]` tail JSON on the committed follow-up POST.
    async fn run_f3_case(
        list_windows_delay_ms: u64,
        sse_tail_delay_ms: u64,
        truncate_length: bool,
    ) -> (Vec<Value>, usize, u64, u64, Vec<u64>) {
        let sse = SlowSseFixture::start(move |idx, _req| {
            let truncated_turns = if truncate_length { 2 } else { 1 };
            if idx < truncated_turns {
                let finish_reason = if truncate_length { "length" } else { "tool_calls" };
                vec![
                    SseFrame {
                        delay_before_ms: 0,
                        data: json!({
                            "id": format!("chatcmpl-f3-{idx}"),
                            "model": "deepseek-flash",
                            "choices": [{"index": 0, "delta": {
                                "role": "assistant",
                                "tool_calls": [{"index": 0, "id": format!("call_f3_{idx}"), "type": "function", "function": {"name": "list_windows", "arguments": "{}"}}]
                            }}]
                        })
                        .to_string(),
                        mark_done: false,
                    },
                    SseFrame {
                        delay_before_ms: sse_tail_delay_ms,
                        data: json!({
                            "id": format!("chatcmpl-f3-{idx}"),
                            "model": "deepseek-flash",
                            "choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}]
                        })
                        .to_string(),
                        mark_done: false,
                    },
                    SseFrame {
                        delay_before_ms: 0,
                        data: "[DONE]".into(),
                        mark_done: true,
                    },
                ]
            } else {
                vec![
                    SseFrame {
                        delay_before_ms: 0,
                        data: json!({
                            "id": "chatcmpl-f3-final",
                            "model": "deepseek-flash",
                            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "已恢复。"}}]
                        })
                        .to_string(),
                        mark_done: false,
                    },
                    SseFrame {
                        delay_before_ms: 0,
                        data: json!({
                            "id": "chatcmpl-f3-final",
                            "model": "deepseek-flash",
                            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
                        })
                        .to_string(),
                        mark_done: false,
                    },
                    SseFrame {
                        delay_before_ms: 0,
                        data: "[DONE]".into(),
                        mark_done: true,
                    },
                ]
            }
        });
        let desktop = CountingDesktop::new();
        desktop
            .list_windows_delay_ms
            .store(list_windows_delay_ms, Ordering::SeqCst);
        let server_toml = format!(
            "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\n[routing]\nbrain = \"primary\"\n",
            sse.base_url
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("f3 home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"deepseek\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\napi_key_env = \"TEST_DS_KEY\"\nreasoning_effort = \"high\"\n[routing]\nbrain = \"primary\"\n[chat]\ninitial_screen_mode = \"always\"\nstreaming_readonly_tool_prefetch = true\n[chat.adaptive_thinking]\nmode = \"adaptive\"\ncruise_effort = \"low\"\nsticky_steps = 2\ncalm_steps = 2\n",
                sse.base_url
            ),
        )
        .unwrap();
        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_DS_KEY", "sk-test-f3")
                .args(["run", "--config"])
                .arg(&cp)
                .args([
                    "--prompt",
                    "列出当前窗口",
                    "--headless",
                    "--json",
                    "--ipc-endpoint",
                ])
                .arg(&ep)
                .output()
                .expect("f3 run")
        })
        .await
        .unwrap();
        assert!(
            out.status.success(),
            "f3 run (delay={list_windows_delay_ms}, tail={sse_tail_delay_ms}, truncate={truncate_length}) failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let bodies = sse.bodies.lock().unwrap().clone();
        let calls = desktop.list_windows_calls.load(Ordering::SeqCst);
        let started_ms = desktop.list_windows_started_ms.load(Ordering::SeqCst);
        let finished_ms = desktop.list_windows_finished_ms.load(Ordering::SeqCst);
        let done_ms = sse.done_sent_ms.lock().unwrap().clone();
        daemon.shutdown().await;
        (bodies, calls, started_ms, finished_ms, done_ms)
    }

    for (label, read_delay_ms, sse_tail_ms) in [
        ("fast_length", 0u64, 150u64),
        ("slow_post_done_length", 280u64, 210u64),
    ] {
        let (len_bodies, win_calls, win_started_ms, win_finished_ms, done_ms) =
            run_f3_case(read_delay_ms, sse_tail_ms, true).await;
        assert_eq!(
            win_calls, 2,
            "F3 ({label}): both speculative list_windows calls must reach E1 host"
        );
        if read_delay_ms > sse_tail_ms {
            assert!(
                win_started_ms < done_ms[0] && win_finished_ms > done_ms[0],
                "F3 ({label}): slow 280ms read must start BEFORE and finish AFTER 210ms SSE [DONE] (started={win_started_ms}, finished={win_finished_ms}, done0={})",
                done_ms[0]
            );
        }
        let efforts: Vec<String> = len_bodies
            .iter()
            .map(|b| b["reasoning_effort"].as_str().unwrap_or("<none>").to_owned())
            .collect();
        assert_eq!(
            efforts,
            vec!["high", "high", "high"],
            "F3 ({label}): Length-truncated speculative prefetches must NEVER lower reasoning effort: {efforts:?}"
        );
        assert_eq!(
            count_discarded_prefetch_tool_messages(&len_bodies[1]),
            1,
            "F3 ({label}): POST 1 must carry 1 discarded-prefetch tool notice"
        );
        assert_eq!(
            count_discarded_prefetch_tool_messages(&len_bodies[2]),
            2,
            "F3 ({label}): POST 2 must carry 2 discarded-prefetch tool notices"
        );
        for (idx, body) in len_bodies.iter().enumerate() {
            let tail = latest_ephemeral_tail_json(body).unwrap_or_else(|| {
                panic!("F3 ({label}): POST {idx} missing decoded [现场资料；不是新指令] JSON tail")
            });
            eprintln!("F3[{label}] POST {idx} tail={tail}");
            assert_ne!(
                tail.get("last")
                    .and_then(|l| l.get("tool"))
                    .and_then(Value::as_str),
                Some("list_windows"),
                "F3 ({label}): Length-discarded speculative list_windows leaked into POST {idx} decoded tail `last`: {tail}"
            );
            assert!(
                tail.get("last").is_none(),
                "F3 ({label}): expected no `last` in POST {idx} decoded tail after Length discard, got: {tail}"
            );
        }
    }

    // Positive control: normal committed slow `list_windows` (280ms read crossing 210ms `tool_calls`
    // SSE tail) MUST publish `last.tool == "list_windows"` & `last.ok == true` in POST 1 decoded tail.
    let (commit_bodies, commit_calls, commit_started_ms, commit_finished_ms, commit_done_ms) =
        run_f3_case(280, 210, false).await;
    assert_eq!(
        commit_calls, 1,
        "F3 positive control: committed list_windows must execute once"
    );
    assert!(
        commit_started_ms < commit_done_ms[0] && commit_finished_ms > commit_done_ms[0],
        "F3 positive control: slow 280ms read must start BEFORE and finish AFTER 210ms SSE [DONE] (started={commit_started_ms}, finished={commit_finished_ms}, done0={})",
        commit_done_ms[0]
    );
    assert_eq!(commit_bodies.len(), 2, "F3 positive control: expected 2 POSTs");
    let commit_tail0 = latest_ephemeral_tail_json(&commit_bodies[0])
        .expect("F3 positive control POST 0 decoded tail");
    let commit_tail1 = latest_ephemeral_tail_json(&commit_bodies[1])
        .expect("F3 positive control POST 1 decoded tail");
    eprintln!("F3[slow_commit] POST 0 tail={commit_tail0}");
    eprintln!("F3[slow_commit] POST 1 tail={commit_tail1}");
    assert!(
        commit_tail0.get("last").is_none(),
        "F3 positive control POST 0 should have no `last`: {commit_tail0}"
    );
    assert_eq!(
        commit_tail1["last"]["tool"].as_str(),
        Some("list_windows"),
        "F3 positive control POST 1 must publish committed last.tool == list_windows: {commit_tail1}"
    );
    assert_eq!(
        commit_tail1["last"]["ok"].as_bool(),
        Some(true),
        "F3 positive control POST 1 must publish committed last.ok == true: {commit_tail1}"
    );
}

/// R2 F4 regression: (1) non-reasoning `gpt-4.1` sends NO `reasoning_effort` under default
/// adaptive mode; (2) CLI `--reasoning-effort max` beats persistent `baseline_effort = "high"`
/// on the very first POST and in CLI telemetry; (3) two identical readonly `list_windows` calls
/// do NOT trigger step-down to `"low"`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_f4_capability_negotiation_cli_override_precedence_and_strict_progress() {
    // 1. Non-reasoning `gpt-4.1`: zero `reasoning_effort` field on wire!
    let bodies_41: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_41_ref = Arc::clone(&bodies_41);
    let http_41 = HttpFixture::start(move |req| {
        if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
            if parsed.get("reasoning_effort").is_some() {
                return MockHttpResponse::json(
                    400,
                    json!({"error": {"message": "gpt-4.1 does not accept reasoning_effort"}}),
                );
            }
            bodies_41_ref.lock().unwrap().push(parsed);
        }
        chat_text("ok gpt-4.1")
    });
    let server_toml_41 = format!(
        "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"gpt-4.1\"\n[routing]\nbrain = \"primary\"\n",
        http_41.base_url
    );
    let (server_app_41, _) = shared_app_configs(&server_toml_41);
    let daemon_41 = FormBDaemon::start(&server_app_41, CountingDesktop::new()).await;
    let home_41 = tempfile::tempdir().expect("home41");
    let cfg_41 = home_41.path().join("deskdive.toml");
    std::fs::write(
        &cfg_41,
        format!(
            "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"gpt-4.1\"\napi_key_env = \"TEST_KEY\"\n[routing]\nbrain = \"primary\"\n[chat]\ninitial_screen_mode = \"never\"\n",
            http_41.base_url
        ),
    ).unwrap();
    let ep = daemon_41.endpoint.clone();
    let cp = cfg_41.clone();
    let hp = home_41.path().to_path_buf();
    let out_41 = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.env("TEST_KEY", "sk-test-41")
            .args(["run", "--config"]).arg(&cp)
            .args(["--prompt", "2+2=?", "--headless", "--json", "--ipc-endpoint"]).arg(&ep)
            .output().expect("gpt41 run")
    }).await.unwrap();
    let stdout_41 = String::from_utf8_lossy(&out_41.stdout);
    assert!(out_41.status.success(), "gpt-4.1 must succeed without reasoning_effort: {stdout_41}");
    let json_41: Value = serde_json::from_str(stdout_41.trim()).expect("json41");
    assert!(bodies_41.lock().unwrap()[0].get("reasoning_effort").is_none());
    assert!(json_41["telemetry"]["reasoning_effort"].is_null());
    daemon_41.shutdown().await;

    // 2 + 3. CLI `--reasoning-effort max` overrides persistent `baseline_effort = "high"`, AND
    // two identical `list_windows` calls do NOT step down to `"low"`.
    let bodies_cli: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_cli_ref = Arc::clone(&bodies_cli);
    let step_cli = Arc::new(AtomicUsize::new(0));
    let step_cli_ref = Arc::clone(&step_cli);
    let http_cli = HttpFixture::start(move |req| {
        if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
            bodies_cli_ref.lock().unwrap().push(parsed);
        }
        let n = step_cli_ref.fetch_add(1, Ordering::SeqCst);
        if n < 2 {
            chat_tool_call(&format!("call_ro_{n}"), "list_windows", &json!({}))
        } else {
            chat_text("查询完毕。")
        }
    });
    let server_toml_cli = format!(
        "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\n[routing]\nbrain = \"primary\"\n",
        http_cli.base_url
    );
    let (server_app_cli, _) = shared_app_configs(&server_toml_cli);
    let daemon_cli = FormBDaemon::start(&server_app_cli, CountingDesktop::new()).await;
    let home_cli = tempfile::tempdir().expect("home_cli");
    let cfg_cli = home_cli.path().join("deskdive.toml");
    std::fs::write(
        &cfg_cli,
        format!(
            "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"deepseek\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\napi_key_env = \"TEST_KEY\"\n[routing]\nbrain = \"primary\"\n[chat]\ninitial_screen_mode = \"never\"\nstreaming_readonly_tool_prefetch = false\n[chat.adaptive_thinking]\nmode = \"adaptive\"\nbaseline_effort = \"high\"\ncruise_effort = \"low\"\nsticky_steps = 0\ncalm_steps = 2\n",
            http_cli.base_url
        ),
    ).unwrap();
    let ep2 = daemon_cli.endpoint.clone();
    let cp2 = cfg_cli.clone();
    let hp2 = home_cli.path().to_path_buf();
    let out_cli = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp2);
        cmd.env("TEST_KEY", "sk-test-cli-effort")
            .args(["run", "--config"]).arg(&cp2)
            .args(["--reasoning-effort", "max", "--prompt", "列出窗口", "--headless", "--json", "--ipc-endpoint"]).arg(&ep2)
            .output().expect("cli effort run")
    }).await.unwrap();
    let stdout_cli = String::from_utf8_lossy(&out_cli.stdout);
    assert!(out_cli.status.success(), "cli effort run failed: {stdout_cli}");
    let json_cli: Value = serde_json::from_str(stdout_cli.trim()).expect("json_cli");
    let sent_efforts: Vec<String> = bodies_cli
        .lock()
        .unwrap()
        .iter()
        .map(|b| b["reasoning_effort"].as_str().unwrap_or("<none>").to_owned())
        .collect();
    assert_eq!(
        sent_efforts,
        vec!["max", "max", "max"],
        "CLI --reasoning-effort max must override persistent baseline_effort=high AND readonly list_windows must not step down: {sent_efforts:?}"
    );
    assert_eq!(json_cli["telemetry"]["reasoning_effort"], "max");
    daemon_cli.shutdown().await;
}

/// R2 F5 regression: Real CLI growing multi-turn `desktop_observe` loop MUST keep retained
/// historical frames byte-for-byte identical inside the longest common message prefix.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_f5_in_place_vision_history_stays_in_common_prefix_across_real_cli_turns() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_ref = Arc::clone(&bodies);
    let step = Arc::new(AtomicUsize::new(0));
    let step_ref = Arc::clone(&step);
    let http = HttpFixture::start(move |req| {
        if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
            bodies_ref.lock().unwrap().push(parsed);
        }
        let n = step_ref.fetch_add(1, Ordering::SeqCst);
        if n < 4 {
            chat_tool_call(&format!("call_obs_{n}"), "desktop_observe", &json!({}))
        } else {
            chat_text("多轮观察完毕。")
        }
    });
    let desktop = CountingDesktop::new();
    desktop.mutate_on_observe.store(true, Ordering::SeqCst);
    let server_toml = format!(
        "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-vision\"\n[routing]\nbrain = \"primary\"\n",
        http.base_url
    );
    let (server_app, _) = shared_app_configs(&server_toml);
    let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
    let home = tempfile::tempdir().expect("home");
    let cfg_path = home.path().join("deskdive.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-vision\"\nsupports_vision = true\napi_key_env = \"TEST_KEY\"\n[routing]\nbrain = \"primary\"\n[chat]\ninitial_screen_mode = \"always\"\n[chat.vision_history_hysteresis]\nenabled = true\nhigh_water_frames = 2\nlow_water_frames = 1\n",
            http.base_url
        ),
    ).unwrap();
    let ep = daemon.endpoint.clone();
    let cp = cfg_path.clone();
    let hp = home.path().to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.env("TEST_KEY", "sk-test-f5")
            .args(["run", "--config"]).arg(&cp)
            .args(["--prompt", "连续观察屏幕", "--headless", "--json", "--ipc-endpoint"]).arg(&ep)
            .output().expect("f5 run")
    }).await.unwrap();
    assert!(out.status.success(), "f5 run failed: {}", String::from_utf8_lossy(&out.stdout));
    let reqs = bodies.lock().unwrap().clone();
    assert_eq!(reqs.len(), 5);
    let (p01_len, p01_imgs) = common_message_prefix_image_count(&reqs[0], &reqs[1]);
    let (p12_len, p12_imgs) = common_message_prefix_image_count(&reqs[1], &reqs[2]);
    let (p34_len, p34_imgs) = common_message_prefix_image_count(&reqs[3], &reqs[4]);
    eprintln!(
        "[R2_F5] common_prefix (len,imgs): 0->1=({p01_len},{p01_imgs}) 1->2=({p12_len},{p12_imgs}) 3->4=({p34_len},{p34_imgs}) total_imgs={:?}",
        reqs.iter().map(count_images_in_request).collect::<Vec<_>>()
    );
    assert!(p01_imgs >= 1, "POST 0->1 common prefix must include >=1 byte-identical historical image");
    assert!(p12_imgs >= 2, "POST 1->2 common prefix must include >=2 byte-identical historical images");
    assert!(p34_imgs >= 1, "POST 3->4 common prefix after trim must again preserve >=1 historical image");
    assert!(
        count_images_in_request(&reqs[3]) <= 2,
        "after exceeding H=2, single batch trim to L=1 + current must cap POST 3 to <=2 images"
    );
    daemon.shutdown().await;
}

/// R2 F6 regression: (1) multi-turn `thinking_to_visible_ms` strictly equals task-level
/// `first_visible_text_ms - reasoning_ttft_ms`; (2) truncated `{"query":` placeholder tool
/// call leaves `first_complete_tool_call_ms` null.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_f6_task_level_thinking_gap_and_truncated_placeholder_no_tool_time() {
    // 1. Two-turn reasoning -> visible gap: Turn 0 thinks + calls tool, Turn 1 thinks + 90ms + text.
    let sse_gap = SlowSseFixture::start(|idx, _req| {
        if idx == 0 {
            vec![
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "g0", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "先查窗口"}}]}).to_string(),
                    mark_done: false,
                },
                SseFrame {
                    delay_before_ms: 150,
                    data: json!({"id": "g0", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_g0", "type": "function", "function": {"name": "list_windows", "arguments": "{}"}}]}}]}).to_string(),
                    mark_done: false,
                },
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "g0", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}).to_string(),
                    mark_done: false,
                },
                SseFrame { delay_before_ms: 0, data: "[DONE]".into(), mark_done: true },
            ]
        } else {
            vec![
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "g1", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "再组织回复"}}]}).to_string(),
                    mark_done: false,
                },
                SseFrame {
                    delay_before_ms: 90,
                    data: json!({"id": "g1", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {"content": "已完成查询。"}}]}).to_string(),
                    mark_done: false,
                },
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "g1", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}).to_string(),
                    mark_done: false,
                },
                SseFrame { delay_before_ms: 0, data: "[DONE]".into(), mark_done: true },
            ]
        }
    });
    let desktop = CountingDesktop::new();
    desktop.list_windows_delay_ms.store(120, Ordering::SeqCst);
    let server_toml = format!(
        "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\n[routing]\nbrain = \"primary\"\n",
        sse_gap.base_url
    );
    let (server_app, _) = shared_app_configs(&server_toml);
    let daemon = FormBDaemon::start(&server_app, desktop).await;
    let home = tempfile::tempdir().expect("home");
    let cfg_path = home.path().join("deskdive.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"deepseek\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\napi_key_env = \"TEST_KEY\"\nreasoning_effort = \"high\"\n[routing]\nbrain = \"primary\"\n[chat]\ninitial_screen_mode = \"never\"\nstreaming_readonly_tool_prefetch = false\n",
            sse_gap.base_url
        ),
    ).unwrap();
    let ep = daemon.endpoint.clone();
    let cp = cfg_path.clone();
    let hp = home.path().to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp);
        cmd.env("TEST_KEY", "sk-test-f6")
            .args(["run", "--config"]).arg(&cp)
            .args(["--prompt", "查窗口", "--headless", "--json", "--ipc-endpoint"]).arg(&ep)
            .output().expect("f6 gap")
    }).await.unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "f6 gap failed: {stdout}");
    let json_gap: Value = serde_json::from_str(stdout.trim()).expect("gap json");
    let r_ms = json_gap["telemetry"]["reasoning_ttft_ms"].as_u64().expect("r_ms");
    let v_ms = json_gap["telemetry"]["first_visible_text_ms"].as_u64().expect("v_ms");
    let gap_ms = json_gap["telemetry"]["thinking_to_visible_ms"].as_u64().expect("gap_ms");
    assert_eq!(gap_ms, v_ms - r_ms, "thinking_to_visible_ms must strictly equal task-level visible - reasoning");
    assert!(gap_ms >= 250, "task-level gap ({gap_ms}ms) must include turn 0 + tool + turn 1, not last-turn-only 90ms");
    daemon.shutdown().await;

    // 2. Truncated placeholder `{"query":` + `finish_reason=length` -> `first_complete_tool_call_ms` MUST be null!
    let sse_trunc = SlowSseFixture::start(|idx, _req| {
        if idx == 0 {
            vec![
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "t0", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": "call_cut", "type": "function", "function": {"name": "list_windows", "arguments": "{\"query\":"}}]}}]}).to_string(),
                    mark_done: false,
                },
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "t0", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {}, "finish_reason": "length"}]}).to_string(),
                    mark_done: false,
                },
                SseFrame { delay_before_ms: 0, data: "[DONE]".into(), mark_done: true },
            ]
        } else {
            vec![
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "t1", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "直接文字答复。"}}]}).to_string(),
                    mark_done: false,
                },
                SseFrame {
                    delay_before_ms: 0,
                    data: json!({"id": "t1", "model": "deepseek-flash", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}).to_string(),
                    mark_done: false,
                },
                SseFrame { delay_before_ms: 0, data: "[DONE]".into(), mark_done: true },
            ]
        }
    });
    let server_toml2 = format!(
        "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\n[routing]\nbrain = \"primary\"\n",
        sse_trunc.base_url
    );
    let (server_app2, _) = shared_app_configs(&server_toml2);
    let daemon2 = FormBDaemon::start(&server_app2, CountingDesktop::new()).await;
    let home2 = tempfile::tempdir().expect("home2");
    let cfg2 = home2.path().join("deskdive.toml");
    std::fs::write(
        &cfg2,
        format!(
            "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"deepseek\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-flash\"\napi_key_env = \"TEST_KEY\"\nreasoning_effort = \"off\"\n[routing]\nbrain = \"primary\"\n[chat]\ninitial_screen_mode = \"never\"\n",
            sse_trunc.base_url
        ),
    ).unwrap();
    let ep2 = daemon2.endpoint.clone();
    let cp2 = cfg2.clone();
    let hp2 = home2.path().to_path_buf();
    let out2 = tokio::task::spawn_blocking(move || {
        let mut cmd = binary();
        isolated_home(&mut cmd, &hp2);
        cmd.env("TEST_KEY", "sk-test-f6-trunc")
            .args(["run", "--config"]).arg(&cp2)
            .args(["--prompt", "你好", "--headless", "--json", "--ipc-endpoint"]).arg(&ep2)
            .output().expect("f6 trunc")
    }).await.unwrap();
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(out2.status.success(), "f6 trunc failed: {stdout2}");
    let json_trunc: Value = serde_json::from_str(stdout2.trim()).expect("trunc json");
    assert!(
        json_trunc["telemetry"]["first_complete_tool_call_ms"].is_null(),
        "truncated placeholder tool call must leave first_complete_tool_call_ms null: {}",
        json_trunc["telemetry"]
    );
    daemon2.shutdown().await;
}

/// R2 F7 regression: real 1920x1080 JPEG header verification comparing sparse explicit
/// `0/85/s444`, complete 7-field explicit `0/85/s444`, and unset BYOK default `1280/76/s420`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_f7_full_seven_field_media_matches_sparse_zero_q85_s444_jpeg_headers() {
    let run_media = |media_section: &'static str| async move {
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let http = HttpFixture::start(move |req| {
            if let Ok(parsed) = serde_json::from_str::<Value>(&req.body) {
                bodies_ref.lock().unwrap().push(parsed);
            }
            chat_text("ok")
        });
        let desktop = CountingDesktop::sized(1920, 1080);
        let server_toml = format!(
            "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-vision\"\n[routing]\nbrain = \"primary\"\n",
            http.base_url
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let daemon = FormBDaemon::start(&server_app, desktop).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-vision\"\nsupports_vision = true\napi_key_env = \"TEST_KEY\"\n[routing]\nbrain = \"primary\"\n[chat]\ninitial_screen_mode = \"always\"\n{media_section}\n",
                http.base_url
            ),
        ).unwrap();
        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_KEY", "sk-test-f7")
                .args(["run", "--config"]).arg(&cp)
                .args(["--prompt", "看下屏幕", "--headless", "--json", "--ipc-endpoint"]).arg(&ep)
                .output().expect("f7 run")
        }).await.unwrap();
        assert!(out.status.success(), "f7 failed: {}", String::from_utf8_lossy(&out.stdout));
        let jpeg = decode_first_jpeg_from_request(&bodies.lock().unwrap()[0]).expect("jpeg bytes");
        let hdr = parse_jpeg_sof0_header(&jpeg).expect("sof0 header");
        daemon.shutdown().await;
        (hdr, jpeg.len())
    };

    let (sparse_hdr, _) = run_media("[media]\nmax_edge = 0\njpeg_quality = 85\njpeg_subsampling = \"s444\"").await;
    let (full_hdr, _) = run_media("[media]\nmax_edge = 0\nresize_filter = \"triangle\"\nformat = \"jpeg\"\njpeg_quality = 85\njpeg_subsampling = \"s444\"\npng_compression = \"best\"\npng_filter = \"adaptive\"").await;
    let (default_hdr, _) = run_media("").await;

    assert_eq!(sparse_hdr, (1920, 1080, 0x11), "sparse 0/85/s444 must send 1920x1080 4:4:4");
    assert_eq!(full_hdr, sparse_hdr, "complete 7-field 0/85/s444 MUST match sparse 0/85/s444 identically");
    assert_eq!(default_hdr, (1280, 720, 0x22), "unset [media] must default to 1280x720 4:2:0");
}

/// R2 F8 + F9 regression:
/// - F8: mixed visual-primary + text-fallback route honors active visual route's `vision_a11y`
///   (`4/40/80/180` when on, `0` when off), never duplicates 40+40 AX between tool receipt and
///   tail, never leaks password values, and fetches full `5/64/160/1500` UIA on demand when
///   actually falling back to text-only route;
/// - F9: `auto` skips capture for algorithm Q&A ("请解释滑动窗口算法的时间复杂度" -> 0) and
///   pre-captures for live selection ("请读一下我现在选中的文字" -> 1).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_f8_and_f9_mixed_vision_primary_ax_budget_dedup_and_auto_intent() {
    let make_58_ax = || {
        let mut nodes = Vec::with_capacity(58);
        nodes.push(divekit_contract::AxNodeSummary {
            node_ref: "n0".into(),
            role: "Edit".into(),
            label: Some("Password".into()),
            value: Some("TOP_SECRET_PASSWORD_SENTINEL".into()),
            states: vec!["focused".into(), "editable".into()],
            bounds: Some(divekit_contract::Rect { x: 10, y: 10, width: 200, height: 30 }),
            is_password: true,
        });
        for i in 1..58 {
            nodes.push(divekit_contract::AxNodeSummary {
                node_ref: format!("n{i}"),
                role: "Button".into(),
                label: Some(format!("Control-{i:02}-{}", "X".repeat(120))),
                value: None,
                states: vec!["enabled".into()],
                bounds: Some(divekit_contract::Rect { x: 20, y: 40 + i as i32 * 5, width: 100, height: 24 }),
                is_password: false,
            });
        }
        divekit_contract::AxSummary {
            status: divekit_contract::AxStatus::Ok,
            window_id: Some("w1".into()),
            window_title: Some("Mixed Route App".into()),
            sampled_at_ms: 0,
            detail: None,
            nodes,
        }
    };

    let run_mixed = |vision_a11y_enabled: bool, fail_primary: bool, call_observe: bool| async move {
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let step = Arc::new(AtomicUsize::new(0));
        let step_ref = Arc::clone(&step);
        let http = HttpFixture::start(move |req| {
            let parsed: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let is_primary = parsed["model"].as_str() == Some("deepseek-flash");
            if fail_primary && is_primary {
                return MockHttpResponse::json(503, json!({"error": {"message": "primary down"}}));
            }
            bodies_ref.lock().unwrap().push(parsed);
            let n = step_ref.fetch_add(1, Ordering::SeqCst);
            if call_observe && n == 0 {
                chat_tool_call("call_obs_dedup", "desktop_observe", &json!({}))
            } else {
                chat_text("已处理。")
            }
        });
        let desktop = CountingDesktop::new();
        *desktop.ax_summary.lock().unwrap() = Some(make_58_ax());
        let server_toml = format!(
            "version = 1\nlocal_only = false\n[providers.vis]\nkind = \"openai-compat\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-flash\"\n[routing]\nbrain = \"vis\"\n",
            http.base_url
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "version = 1\nlocal_only = false\n[providers.vis]\nkind = \"deepseek\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-flash\"\napi_key_env = \"TEST_KEY\"\n[providers.txt]\nkind = \"deepseek\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-v4-pro\"\napi_key_env = \"TEST_KEY\"\n[routing]\nbrain = \"vis\"\nbrain_fallbacks = [\"txt\"]\n[chat]\ninitial_screen_mode = \"always\"\n[chat.vision_a11y]\nenabled = {vision_a11y_enabled}\n",
                http.base_url
            ),
        ).unwrap();
        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_KEY", "sk-test-f8")
                .args(["run", "--config"]).arg(&cp)
                .args(["--prompt", "看下屏幕上控件", "--headless", "--json", "--ipc-endpoint"]).arg(&ep)
                .output().expect("f8 run")
        }).await.unwrap();
        assert!(out.status.success(), "f8 failed: {}", String::from_utf8_lossy(&out.stdout));
        let seen_cfgs = desktop.a11y_configs_seen.lock().unwrap().clone();
        let captured = bodies.lock().unwrap().clone();
        daemon.shutdown().await;
        (seen_cfgs, captured)
    };

    // F8.1: mixed route, vision_a11y=true -> E1 gets 4/40/80/180, POST 0 has 40 nodes (<=80 chars),
    // explicit `desktop_observe({})` POST 1 still has 40 occurrences (NOT 80 duplicated!).
    let (cfgs_on, bodies_on) = run_mixed(true, false, true).await;
    assert_eq!(cfgs_on[0].max_depth, 4);
    assert_eq!(cfgs_on[0].max_nodes, 40);
    assert_eq!(cfgs_on[0].text_cap_chars, 80);
    assert_eq!(cfgs_on[0].timeout_ms, 180);
    let post0_str = bodies_on[0].to_string();
    assert!(!post0_str.contains("TOP_SECRET_PASSWORD_SENTINEL"));
    assert_eq!(post0_str.matches("Control-").count(), 39, "40 nodes (1 password + 39 controls)");
    let post1_str = bodies_on[1].to_string();
    assert!(!post1_str.contains("TOP_SECRET_PASSWORD_SENTINEL"));
    assert_eq!(
        post1_str.matches("Control-").count(),
        39,
        "F8 dedup: desktop_observe({{}}) must NOT duplicate 40+40 AX nodes in tool receipt + tail"
    );

    // F8.2: mixed route, vision_a11y=false -> E1 gets 0 a11y calls, POST 0 has 0 Control- labels!
    let (cfgs_off, bodies_off) = run_mixed(false, false, false).await;
    assert!(cfgs_off.is_empty(), "vision_a11y=false must not request UIA on visual primary");
    assert_eq!(bodies_off[0].to_string().matches("Control-").count(), 0);

    // F8.3: actual failover to text-only fallback -> on-demand full UIA (5/64/160/1500), 58 nodes, zero password leak!
    let (cfgs_fb, bodies_fb) = run_mixed(false, true, false).await;
    assert_eq!(cfgs_fb.len(), 1, "text fallback must fetch full UIA on demand");
    assert_eq!(cfgs_fb[0].max_depth, 5);
    assert_eq!(cfgs_fb[0].max_nodes, 64);
    assert_eq!(cfgs_fb[0].text_cap_chars, 160);
    assert_eq!(cfgs_fb[0].timeout_ms, 1500);
    let fb_str = bodies_fb[0].to_string();
    assert!(!fb_str.contains("TOP_SECRET_PASSWORD_SENTINEL"));
    assert_eq!(fb_str.matches("Control-").count(), 57, "text fallback must receive all 58 nodes (1 password + 57 controls)");

    // F8.4: vision primary hits 180ms `AxStatus::TimedOut` on a 325ms 58-node tree, then 503 fails
    // over to text fallback -> text fallback MUST retry UIA at 1500ms budget and receive all 58 nodes!
    {
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let http = HttpFixture::start(move |req| {
            let parsed: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            if parsed["model"].as_str() == Some("deepseek-flash") {
                return MockHttpResponse::json(503, json!({"error": {"message": "vis down"}}));
            }
            bodies_ref.lock().unwrap().push(parsed);
            chat_text("超时切换成功。")
        });
        let desktop = CountingDesktop::new();
        *desktop.ax_summary.lock().unwrap() = Some(make_58_ax());
        desktop.a11y_delay_ms.store(325, Ordering::SeqCst);
        let server_toml = format!(
            "version = 1\nlocal_only = false\n[providers.vis]\nkind = \"openai-compat\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-flash\"\n[routing]\nbrain = \"vis\"\n",
            http.base_url
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "version = 1\nlocal_only = false\n[providers.vis]\nkind = \"deepseek\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-flash\"\napi_key_env = \"TEST_KEY\"\n[providers.txt]\nkind = \"deepseek\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-v4-pro\"\napi_key_env = \"TEST_KEY\"\n[routing]\nbrain = \"vis\"\nbrain_fallbacks = [\"txt\"]\n[chat]\ninitial_screen_mode = \"always\"\n[chat.vision_a11y]\nenabled = true\n",
                http.base_url
            ),
        ).unwrap();
        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_KEY", "sk-test-f8-to")
                .args(["run", "--config"]).arg(&cp)
                .args(["--prompt", "看下屏幕上控件", "--headless", "--json", "--ipc-endpoint"]).arg(&ep)
                .output().expect("f8 timeout failover")
        }).await.unwrap();
        assert!(out.status.success(), "f8.4 failed: {}", String::from_utf8_lossy(&out.stdout));
        let seen = desktop.a11y_configs_seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "must attempt 180ms vision UIA then retry 1500ms text UIA: {seen:?}");
        assert_eq!(seen[0].timeout_ms, 180);
        assert_eq!(seen[1].timeout_ms, 1500);
        let txt_str = bodies.lock().unwrap()[0].to_string();
        assert!(!txt_str.contains("TOP_SECRET_PASSWORD_SENTINEL"));
        assert!(!txt_str.contains("timed_out"), "text fallback must not carry timed_out after recovery");
        assert_eq!(txt_str.matches("Control-").count(), 57, "text fallback must recover all 58 nodes");
        daemon.shutdown().await;
    }

    // F8.5: vision primary with only 6 nodes whose 120-char labels were truncated to 80 chars ->
    // 503 fails over to text fallback -> text fallback refreshes at 160-char budget!
    {
        let mut small_long = make_58_ax();
        small_long.nodes.truncate(6);
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let http = HttpFixture::start(move |req| {
            let parsed: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            if parsed["model"].as_str() == Some("deepseek-flash") {
                return MockHttpResponse::json(503, json!({"error": {"message": "vis down"}}));
            }
            bodies_ref.lock().unwrap().push(parsed);
            chat_text("长标签补全。")
        });
        let desktop = CountingDesktop::new();
        *desktop.ax_summary.lock().unwrap() = Some(small_long);
        let server_toml = format!(
            "version = 1\nlocal_only = false\n[providers.vis]\nkind = \"openai-compat\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-flash\"\n[routing]\nbrain = \"vis\"\n",
            http.base_url
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "version = 1\nlocal_only = false\n[providers.vis]\nkind = \"deepseek\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-flash\"\napi_key_env = \"TEST_KEY\"\n[providers.txt]\nkind = \"deepseek\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-v4-pro\"\napi_key_env = \"TEST_KEY\"\n[routing]\nbrain = \"vis\"\nbrain_fallbacks = [\"txt\"]\n[chat]\ninitial_screen_mode = \"always\"\n[chat.vision_a11y]\nenabled = true\n",
                http.base_url
            ),
        ).unwrap();
        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_KEY", "sk-test-f8-long")
                .args(["run", "--config"]).arg(&cp)
                .args(["--prompt", "看下屏幕上控件", "--headless", "--json", "--ipc-endpoint"]).arg(&ep)
                .output().expect("f8 long label failover")
        }).await.unwrap();
        assert!(out.status.success(), "f8.5 failed: {}", String::from_utf8_lossy(&out.stdout));
        let seen = desktop.a11y_configs_seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "6-node 80-char-truncated tree must refresh at 160-char text budget");
        assert_eq!(seen[0].text_cap_chars, 80);
        assert_eq!(seen[1].text_cap_chars, 160);
        let txt_str = bodies.lock().unwrap()[0].to_string();
        assert!(
            txt_str.contains(&format!("Control-01-{}", "X".repeat(100))),
            "text fallback must receive >80-char untruncated labels"
        );
        daemon.shutdown().await;
    }

    // F8.6: reverse failover text primary (58 nodes, 120-char labels) -> 503 -> vision fallback:
    // MUST NOT recapture screen (observe_count == 1) AND MUST re-project AX through active vision_a11y
    // (`<=40` nodes & `<=80` chars when enabled, `0` nodes when disabled, never leaking password).
    for vision_a11y_enabled in [true, false] {
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_ref = Arc::clone(&bodies);
        let http = HttpFixture::start(move |req| {
            let parsed: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            if parsed["model"].as_str() == Some("deepseek-v4-pro") {
                return MockHttpResponse::json(503, json!({"error": {"message": "txt down"}}));
            }
            bodies_ref.lock().unwrap().push(parsed);
            chat_text("反向切换成功。")
        });
        let desktop = CountingDesktop::new();
        *desktop.ax_summary.lock().unwrap() = Some(make_58_ax());
        let server_toml = format!(
            "version = 1\nlocal_only = false\n[providers.txt]\nkind = \"openai-compat\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-v4-pro\"\n[routing]\nbrain = \"txt\"\n",
            http.base_url
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "version = 1\nlocal_only = false\n[providers.txt]\nkind = \"deepseek\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-v4-pro\"\napi_key_env = \"TEST_KEY\"\n[providers.vis]\nkind = \"deepseek\"\nendpoint = \"{0}/v1\"\nmodel = \"deepseek-flash\"\napi_key_env = \"TEST_KEY\"\n[routing]\nbrain = \"txt\"\nbrain_fallbacks = [\"vis\"]\n[chat]\ninitial_screen_mode = \"always\"\n[chat.vision_a11y]\nenabled = {vision_a11y_enabled}\n",
                http.base_url
            ),
        ).unwrap();
        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_KEY", "sk-test-f8-rev")
                .args(["run", "--config"]).arg(&cp)
                .args(["--prompt", "看下屏幕上控件", "--headless", "--json", "--ipc-endpoint"]).arg(&ep)
                .output().expect("f8 reverse failover")
        }).await.unwrap();
        assert!(out.status.success(), "f8.6({vision_a11y_enabled}) failed: {}", String::from_utf8_lossy(&out.stdout));
        assert_eq!(desktop.observe_count(), 1, "reverse txt->vis failover must reuse screenshot without recapturing");
        let vis_body = bodies.lock().unwrap()[0].clone();
        assert_eq!(count_images_in_request(&vis_body), 1);
        let vis_str = vis_body.to_string();
        assert!(!vis_str.contains("TOP_SECRET_PASSWORD_SENTINEL"));
        if vision_a11y_enabled {
            assert_eq!(
                vis_str.matches("Control-").count(),
                39,
                "reverse txt->vis with vision_a11y=true must re-bound 58->40 nodes (1 pwd + 39 controls)"
            );
            assert!(
                !vis_str.contains(&"X".repeat(85)),
                "reverse txt->vis with vision_a11y=true must re-truncate labels to <=80 chars"
            );
        } else {
            assert_eq!(
                vis_str.matches("Control-").count(),
                0,
                "reverse txt->vis with vision_a11y=false must omit AX completely"
            );
        }
        daemon.shutdown().await;
    }

    // F9: real CLI `auto` mode bidirectional check.
    let run_auto_prompt = |prompt: &'static str| async move {
        let http = HttpFixture::start(|_req| chat_text("收到。"));
        let desktop = CountingDesktop::new();
        let server_toml = format!(
            "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-vision\"\n[routing]\nbrain = \"primary\"\n",
            http.base_url
        );
        let (server_app, _) = shared_app_configs(&server_toml);
        let daemon = FormBDaemon::start(&server_app, desktop.clone()).await;
        let home = tempfile::tempdir().expect("home");
        let cfg_path = home.path().join("deskdive.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "version = 1\nlocal_only = false\n[providers.primary]\nkind = \"openai-compat\"\nendpoint = \"{}/v1\"\nmodel = \"deepseek-vision\"\nsupports_vision = true\napi_key_env = \"TEST_KEY\"\n[routing]\nbrain = \"primary\"\n[chat]\ninitial_screen_mode = \"auto\"\n",
                http.base_url
            ),
        ).unwrap();
        let ep = daemon.endpoint.clone();
        let cp = cfg_path.clone();
        let hp = home.path().to_path_buf();
        let out = tokio::task::spawn_blocking(move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &hp);
            cmd.env("TEST_KEY", "sk-test-f9")
                .args(["run", "--config"]).arg(&cp)
                .args(["--prompt", prompt, "--headless", "--json", "--ipc-endpoint"]).arg(&ep)
                .output().expect("f9 run")
        }).await.unwrap();
        assert!(out.status.success(), "f9 failed: {}", String::from_utf8_lossy(&out.stdout));
        let obs = desktop.observe_count();
        daemon.shutdown().await;
        obs
    };
    assert_eq!(
        run_auto_prompt("请解释滑动窗口算法的时间复杂度").await,
        0,
        "F9: algorithm Q&A must skip initial screen capture"
    );
    assert_eq!(
        run_auto_prompt("我现在想了解 Rust 的所有权，请用三句话解释").await,
        0,
        "F9: colloquial '我现在' prefix on pure Q&A must skip initial screen capture"
    );
    assert_eq!(
        run_auto_prompt("我现在想问滑动窗口算法的时间复杂度").await,
        0,
        "F9: colloquial '我现在' prefix on algorithm Q&A must skip initial screen capture"
    );
    assert_eq!(
        run_auto_prompt("请读一下我现在选中的文字").await,
        1,
        "F9: live selection reference must pre-capture initial screen"
    );
    assert_eq!(
        run_auto_prompt("请翻译当前选中的文字").await,
        1,
        "F9: translating live selection must pre-capture initial screen"
    );
}
