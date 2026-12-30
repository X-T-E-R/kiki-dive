//! End-to-end integration tests for session trace persistence (Gap 1/2/3)
//! and the `session_trace` commands, plus read-only compatibility
//! verification across all real historical `brain-session-*.jsonl` journals.

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::Engine as _;
use kiki_dive_runtime::{
    audio::AudioDuplexGate,
    config::{AppConfig as DeskAppConfig, EnvFileStore},
    control::{ControlConfig, ControlHandle, ControlRuntime},
    daemon::{DaemonServer, spawn_ipc_server},
    delivery::{DeliveryStore, RuntimeEventHub, UserMessageDeliveryService},
    desktop::{DesktopBackend, FakeDesktop},
    models::tts::TtsSynthesisRequest,
    overlay::{NoopOverlay, Overlay},
    telemetry::JsonlLedger,
};
use kiki_desktop_core::{
    DesktopApp, DesktopEvent, Received,
    commands::{
        DesktopAppState, StepStatus, TurnProgress, TurnStage, start_assistant_session_impl, start_local_daemon_impl,
        submit_capsule_task,
    },
    session_trace::{
        ListAgentSessionsParams, SessionStatus, ToolCallStatus, TraceBlock, delete_agent_session_in_dir,
        get_agent_session_detail_in_dir, list_agent_sessions_in_dir, read_agent_session_media_in_dir,
        rename_agent_session_in_dir, set_agent_session_archived_in_dir, set_agent_session_pinned_in_dir,
    },
};
use kiki_dive_cli::brain_run::{BrainConfig, ChatSessionHooks, execute_prompt_with_telemetry};
use serde_json::{Value, json};
use uuid::Uuid;

fn unique_pipe(prefix: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(format!(
            r"\\.\pipe\rustcua-{prefix}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ))
    }
    #[cfg(unix)]
    {
        // The listener makes the socket's directory private, so it needs its own.
        std::env::temp_dir()
            .join(format!("{prefix}-{}", Uuid::new_v4().simple()))
            .join("d.sock")
    }
}

struct MockHttpServer {
    base_url: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockHttpServer {
    fn start(handler: impl Fn(usize, &str) -> (u16, String, String) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&shutdown);
        let calls = Arc::new(AtomicUsize::new(0));
        let handle = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stream.set_nonblocking(false).is_err() {
                            continue;
                        }
                        if let Some(body) = read_http_body(&mut stream) {
                            let idx = calls.fetch_add(1, Ordering::SeqCst);
                            let (status, content_type, resp_body) = handler(idx, &body);
                            let raw = format!(
                                "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let _ = stream.write_all(raw.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_body(stream: &mut TcpStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut content_length = 0usize;
    for line in head.split("\r\n") {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    Some(String::from_utf8_lossy(&body).into_owned())
}

struct LocalDaemonGuard {
    endpoint: PathBuf,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
    _cfg_dir: tempfile::TempDir,
    _ledger_dir: tempfile::TempDir,
    _env_dir: tempfile::TempDir,
}

impl LocalDaemonGuard {
    async fn start(app: &DeskAppConfig, desktop: Arc<dyn DesktopBackend>) -> Self {
        let env_dir = tempfile::tempdir().expect("env dir");
        let store = EnvFileStore::new(env_dir.path());
        let models = kiki_dive_runtime::models::routing::build_models_for_app(app, &store)
            .expect("build server models");
        let overlay: Arc<dyn Overlay> = Arc::new(NoopOverlay::new());
        let control = ControlHandle::start_with_runtime(
            ControlConfig::from(app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .expect("control handle");
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let cfg_path = cfg_dir.path().join("deskdive.toml");
        std::fs::write(&cfg_path, "").expect("placeholder config");
        let ledger_dir = tempfile::tempdir().expect("ledger dir");
        let ledger = Arc::new(JsonlLedger::new(ledger_dir.path().to_path_buf()).expect("ledger"));
        let mut server = DaemonServer::new_with_options(
            control,
            overlay,
            cfg_path,
            app,
            ledger,
            None,
            None,
            None,
            Some(Arc::clone(&desktop)),
        )
        .expect("daemon server");
        let effective_delivery = app
            .resolve_delivery(None, None, false)
            .map(|r| r.effective)
            .unwrap_or_default();
        let delivery_store = DeliveryStore::open_in_memory().expect("delivery store");
        let delivery = UserMessageDeliveryService::new(
            delivery_store,
            RuntimeEventHub::default(),
            None,
            AudioDuplexGate::new(),
            None,
            None,
            effective_delivery,
            TtsSynthesisRequest::default(),
        );
        server = server.with_delivery(delivery);
        let endpoint = unique_pipe("trace-e2e");
        let handle = spawn_ipc_server(endpoint.clone(), server.clone()).expect("spawn ipc");
        Self {
            endpoint,
            handle,
            _cfg_dir: cfg_dir,
            _ledger_dir: ledger_dir,
            _env_dir: env_dir,
        }
    }
}

impl Drop for LocalDaemonGuard {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_brain_run_persists_full_trace_and_all_7_commands_roundtrip() {
    let model = MockHttpServer::start(|call_idx, _req_body| {
        if call_idx == 0 {
            // Round 1: SSE stream with reasoning_content + assistant note + desktop_act tool call + usage
            let sse = [
                format!(
                    "data: {}\n\n",
                    json!({
                        "id": "chatcmpl-trace-1",
                        "model": "gpt-4o",
                        "choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "先检查初始截图，目标按钮位于 (0.42, 0.65)。"}}],
                    })
                ),
                format!(
                    "data: {}\n\n",
                    json!({
                        "id": "chatcmpl-trace-1",
                        "model": "gpt-4o",
                        "choices": [{"index": 0, "delta": {"reasoning_content": "我将先点击该按钮再输入 hello。"}}],
                    })
                ),
                format!(
                    "data: {}\n\n",
                    json!({
                        "id": "chatcmpl-trace-1",
                        "model": "gpt-4o",
                        "choices": [{"index": 0, "delta": {"content": "正在点击目标区域并输入文本。"}}],
                    })
                ),
                format!(
                    "data: {}\n\n",
                    json!({
                        "id": "chatcmpl-trace-1",
                        "model": "gpt-4o",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_trace_act_1",
                                    "type": "function",
                                    "function": {
                                        "name": "desktop_act",
                                        "arguments": "{\"steps\":[{\"op\":\"click\",\"target\":{\"x\":0.42,\"y\":0.65},\"button\":\"left\",\"count\":1},{\"op\":\"text\",\"text\":\"hello\"}]}"
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                    })
                ),
                format!(
                    "data: {}\n\n",
                    json!({
                        "id": "chatcmpl-trace-1",
                        "model": "gpt-4o",
                        "choices": [],
                        "usage": {
                            "prompt_tokens": 1820,
                            "completion_tokens": 112,
                            "total_tokens": 1932,
                            "prompt_tokens_details": {"cached_tokens": 512},
                            "completion_tokens_details": {"reasoning_tokens": 48}
                        }
                    })
                ),
                "data: [DONE]\n\n".to_owned(),
            ]
            .concat();
            (200, "text/event-stream".to_owned(), sse)
        } else {
            // Round 2: SSE stream with reasoning_content + final assistant answer
            let sse = [
                format!(
                    "data: {}\n\n",
                    json!({
                        "id": "chatcmpl-trace-2",
                        "model": "gpt-4o",
                        "choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "已看到动作后的回看截图，操作已注入完成。"}}],
                    })
                ),
                format!(
                    "data: {}\n\n",
                    json!({
                        "id": "chatcmpl-trace-2",
                        "model": "gpt-4o",
                        "choices": [{"index": 0, "delta": {"content": "已完成点击并输入 hello。"}, "finish_reason": "stop"}],
                    })
                ),
                format!(
                    "data: {}\n\n",
                    json!({
                        "id": "chatcmpl-trace-2",
                        "model": "gpt-4o",
                        "choices": [],
                        "usage": {
                            "prompt_tokens": 2150,
                            "completion_tokens": 64,
                            "total_tokens": 2214,
                            "prompt_tokens_details": {"cached_tokens": 1536},
                            "completion_tokens_details": {"reasoning_tokens": 22}
                        }
                    })
                ),
                "data: [DONE]\n\n".to_owned(),
            ]
            .concat();
            (200, "text/event-stream".to_owned(), sse)
        }
    });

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

[chat]
system_prompt = "你正在运行可观测端到端验证测试。"
"#,
        model.base_url
    );
    let app = DeskAppConfig::from_toml_str(&config_toml).expect("parse AppConfig");
    let brain_cfg = BrainConfig::from_app(&app).expect("BrainConfig::from_app");

    let fake = Arc::new(FakeDesktop::new());
    let desktop: Arc<dyn DesktopBackend> = fake;
    let daemon = LocalDaemonGuard::start(&app, desktop).await;

    let run_root = tempfile::tempdir().expect("temp run dir");
    let run_dir = run_root.path().join("run");
    std::fs::create_dir_all(&run_dir).expect("create run_dir");
    let ledger = JsonlLedger::new(run_dir.clone()).expect("ledger");

    let outcome = execute_prompt_with_telemetry(
        "帮我点击页面中间按钮并输入 hello",
        &brain_cfg,
        &daemon.endpoint,
        &ledger,
        &run_dir,
        None,
        ChatSessionHooks::default(),
    )
    .await
    .expect("execute_prompt_with_telemetry succeeded");

    assert!(outcome.result.completed);
    assert_eq!(outcome.result.actions_executed, 2);

    // 1. Inspect raw JSONL directly on disk for all 3 persistence gaps
    let jsonl_files: Vec<PathBuf> = std::fs::read_dir(&run_dir)
        .expect("read run_dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("brain-session-") && n.ends_with(".jsonl"))
        })
        .collect();
    assert_eq!(jsonl_files.len(), 1, "expected exactly 1 session jsonl");
    let raw_jsonl = std::fs::read_to_string(&jsonl_files[0]).expect("read jsonl");
    let mut ctx_events = Vec::new();
    let mut vision_events = Vec::new();
    let mut assistant_reasonings = Vec::new();
    let mut tool_durations = Vec::new();
    for line in raw_jsonl.lines().filter(|l| !l.trim().is_empty()) {
        assert!(
            line.len() < 64 * 1024,
            "JSONL line must stay lightweight (no inline base64 images): len={}",
            line.len()
        );
        assert!(
            !line.contains("data:image/"),
            "JSONL must never contain inline data:image base64"
        );
        let rec: Value = serde_json::from_str(line).expect("valid JSON line");
        match rec["kind"].as_str() {
            Some("event") => match rec["event"]["type"].as_str() {
                Some("context_injected") => ctx_events.push(rec["event"].clone()),
                Some("vision_frame_attached") => vision_events.push(rec["event"].clone()),
                _ => {}
            },
            Some("turn") => {
                let turn = &rec["turn"];
                if turn["role"] == "assistant"
                    && let Some(r) = turn["metadata"]["reasoning"].as_str()
                {
                    assistant_reasonings.push(r.to_owned());
                }
                if turn["role"] == "tool"
                    && let Some(d) = turn["metadata"]["duration_ms"].as_u64()
                {
                    tool_durations.push(d);
                }
            }
            _ => {}
        }
    }

    assert_eq!(
        ctx_events.len(),
        1,
        "identical prefix across round 1 & round 2 must deduplicate context_injected to 1 event"
    );
    assert!(
        ctx_events[0]["system_prompt"]
            .as_str()
            .unwrap_or("")
            .contains("你正在运行可观测端到端验证测试")
    );
    let ctx_tools = ctx_events[0]["tools"].as_array().expect("tools array");
    assert!(ctx_tools.iter().any(|t| t["name"] == "desktop_act"));
    assert!(ctx_tools.iter().any(|t| t["name"] == "desktop_observe"));
    assert_eq!(ctx_events[0]["engine"], "chat");
    assert_eq!(ctx_events[0]["provider"], "local");
    assert_eq!(ctx_events[0]["model"], "gpt-4o");

    assert!(
        vision_events.len() >= 2,
        "expected initial_screen + post_action vision frames, got {}",
        vision_events.len()
    );
    assert!(vision_events.iter().any(|v| v["source"] == "initial_screen"));
    assert!(vision_events.iter().any(|v| {
        v["source"] == "post_action" && v["tool_call_id"] == "call_trace_act_1"
    }));
    for ev in &vision_events {
        let rel = ev["rel_path"].as_str().expect("rel_path");
        let media_path = run_dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        assert!(media_path.is_file(), "media file must exist on disk: {}", media_path.display());
        let file_bytes = std::fs::read(&media_path).expect("read persisted media");
        assert_eq!(file_bytes.len() as u64, ev["bytes"].as_u64().unwrap());
        assert!(
            file_bytes.starts_with(&[0xFF, 0xD8]) || file_bytes.starts_with(b"\x89PNG"),
            "persisted media must be real JPEG or PNG bytes"
        );
    }

    assert_eq!(assistant_reasonings.len(), 2, "both assistant turns captured reasoning");
    assert!(assistant_reasonings[0].contains("目标按钮位于 (0.42, 0.65)"));
    assert!(assistant_reasonings[1].contains("操作已注入完成"));
    assert_eq!(tool_durations.len(), 1, "tool turn persisted duration_ms");

    // 2. Exercise all 7 session_trace commands
    let list_resp = list_agent_sessions_in_dir(&run_dir, None, None).expect("list sessions");
    assert_eq!(list_resp.counts.total, 1);
    assert_eq!(list_resp.counts.active, 1);
    assert_eq!(list_resp.counts.archived, 0);
    assert_eq!(list_resp.sessions.len(), 1);
    let item = &list_resp.sessions[0];
    assert_eq!(item.title, "帮我点击页面中间按钮并输入 hello");
    assert!(!item.title.contains("Initial desktop observation"));
    assert!(item.has_context_trace);
    assert!(item.has_media);
    assert!(item.image_count >= 2);
    assert_eq!(item.tool_call_count, 1);
    assert_eq!(item.reasoning_tokens, 70);
    assert_eq!(item.status, SessionStatus::Completed);

    let sid = item.session_id.clone();
    let detail = get_agent_session_detail_in_dir(&run_dir, &sid, None).expect("session detail");
    assert_eq!(detail.context_injections.len(), 1);
    assert!(detail.context_injections[0].body_captured);
    // The desktop state travels in the ephemeral tail; the journal keeps the
    // user's words alone and the first screen as a picture.
    assert!(
        !raw_jsonl.contains("Initial desktop observation:"),
        "the user turn must not carry the desktop observation"
    );
    assert!(detail.context_injections[0].initial_observation.is_none());
    assert!(detail.media.len() >= 2);
    assert!(detail.media.iter().all(|m| m.available_on_disk));

    let has_ctx_block = detail
        .timeline
        .iter()
        .any(|b| matches!(b, TraceBlock::ContextInjection { body_captured: true, .. }));
    let user_block = detail.timeline.iter().find_map(|b| match b {
        TraceBlock::UserMessage {
            text,
            initial_observation,
            images,
            ..
        } => Some((text, initial_observation, images)),
        _ => None,
    });
    let (user_text, user_obs, user_imgs) = user_block.expect("user_message block");
    assert_eq!(user_text, "帮我点击页面中间按钮并输入 hello");
    assert!(user_obs.is_none());
    assert!(
        user_imgs.iter().any(|img| img.source == "initial_screen"),
        "initial_screen image must attach to user_message"
    );

    let thinking_blocks: Vec<&str> = detail
        .timeline
        .iter()
        .filter_map(|b| match b {
            TraceBlock::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking_blocks.len(), 2);
    assert!(thinking_blocks[0].contains("目标按钮位于 (0.42, 0.65)"));

    let tool_block = detail.timeline.iter().find_map(|b| match b {
        TraceBlock::ToolCall {
            call_id,
            tool_name,
            status,
            duration_ms,
            images,
            click_points,
            ..
        } => Some((call_id, tool_name, status, duration_ms, images, click_points)),
        _ => None,
    });
    let (call_id, tool_name, status, duration_ms, tool_imgs, click_points) =
        tool_block.expect("tool_call block");
    assert_eq!(call_id, "call_trace_act_1");
    assert_eq!(tool_name, "desktop_act");
    assert_eq!(*status, ToolCallStatus::Succeeded);
    assert!(duration_ms.is_some());
    assert!(
        tool_imgs.iter().any(|img| img.source == "post_action"),
        "post_action screenshot must attach to desktop_act tool_call"
    );
    assert_eq!(click_points.len(), 1);
    assert_eq!(click_points[0].op, "click");
    assert!((click_points[0].x - 0.42).abs() < 1e-6);
    assert!((click_points[0].y - 0.65).abs() < 1e-6);
    assert!(click_points[0].observation_id.is_some());
    assert!(has_ctx_block);

    // 3. read_agent_session_media + byte-for-byte decode + path traversal rejection
    let first_media = &detail.media[0];
    let media_payload =
        read_agent_session_media_in_dir(&run_dir, &sid, &first_media.media_id).expect("read media");
    assert_eq!(media_payload.media_id, first_media.media_id);
    assert!(media_payload.data_url.starts_with("data:image/"));
    assert!(media_payload.width > 0 && media_payload.height > 0);
    let b64 = media_payload
        .data_url
        .split_once(";base64,")
        .expect("data_url base64 prefix")
        .1;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("decode base64");
    let disk_raw = std::fs::read(
        run_dir.join(first_media.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR)),
    )
    .expect("read original disk file");
    assert_eq!(decoded, disk_raw, "data_url must decode back to exact disk bytes");

    assert!(read_agent_session_media_in_dir(&run_dir, "../escape", &first_media.media_id).is_err());
    assert!(read_agent_session_media_in_dir(&run_dir, &sid, "../../secret").is_err());
    assert!(read_agent_session_media_in_dir(&run_dir, &sid, "bad.id").is_err());

    // 4. Archive / unarchive roundtrip
    let arch = set_agent_session_archived_in_dir(&run_dir, &sid, true).expect("archive");
    assert!(arch.archived);
    assert!(arch.archived_at_ms.is_some());
    let active_after = list_agent_sessions_in_dir(
        &run_dir,
        Some(ListAgentSessionsParams {
            archived: Some("active".into()),
            ..Default::default()
        }),
        None,
    )
    .expect("list active");
    assert!(active_after.sessions.is_empty());
    assert_eq!(active_after.counts.active, 0);
    assert_eq!(active_after.counts.archived, 1);

    let archived_after = list_agent_sessions_in_dir(
        &run_dir,
        Some(ListAgentSessionsParams {
            archived: Some("archived".into()),
            ..Default::default()
        }),
        None,
    )
    .expect("list archived");
    assert_eq!(archived_after.sessions.len(), 1);
    assert_eq!(archived_after.sessions[0].session_id, sid);

    let unarch = set_agent_session_archived_in_dir(&run_dir, &sid, false).expect("unarchive");
    assert!(!unarch.archived);
    assert!(unarch.archived_at_ms.is_none());

    // 5. Pin & sort priority + rename & clear rename
    let pinned = set_agent_session_pinned_in_dir(&run_dir, &sid, true).expect("pin");
    assert!(pinned.pinned);

    let renamed = rename_agent_session_in_dir(&run_dir, &sid, "  端到端核验会话  ").expect("rename");
    assert_eq!(renamed.custom_title.as_deref(), Some("端到端核验会话"));
    let listed_renamed = list_agent_sessions_in_dir(&run_dir, None, None).expect("list renamed");
    assert_eq!(listed_renamed.sessions[0].title, "端到端核验会话");
    assert!(listed_renamed.sessions[0].pinned);

    let cleared = rename_agent_session_in_dir(&run_dir, &sid, "   ").expect("clear rename");
    assert!(cleared.custom_title.is_none());
    let listed_cleared = list_agent_sessions_in_dir(&run_dir, None, None).expect("list cleared");
    assert_eq!(
        listed_cleared.sessions[0].title,
        "帮我点击页面中间按钮并输入 hello"
    );

    // 6. Delete removes jsonl, media dir, and meta entry
    let media_dir = run_dir.join("media").join(&sid);
    assert!(media_dir.is_dir(), "media dir should exist before delete");
    let del = delete_agent_session_in_dir(&run_dir, &sid).expect("delete session");
    assert!(del.deleted);
    assert_eq!(del.session_id, sid);
    assert!(!jsonl_files[0].exists(), "jsonl must be deleted");
    assert!(!media_dir.exists(), "session media dir must be deleted");
    let final_list = list_agent_sessions_in_dir(
        &run_dir,
        Some(ListAgentSessionsParams {
            archived: Some("all".into()),
            ..Default::default()
        }),
        None,
    )
    .expect("list after delete");
    assert_eq!(final_list.counts.total, 0);

    // Optional: emit real sanitized contract sample for all 7 commands when requested
    if std::env::var("WRITE_SESSION_TRACE_SAMPLES").as_deref() == Ok("1") {
        let mut sanitized_list = list_resp.clone();
        sanitized_list.run_dir = "<config_dir>/run".to_owned();
        for s in &mut sanitized_list.sessions {
            s.file_path = format!("<config_dir>/run/{}", s.file_name);
        }
        let mut sanitized_detail = detail.clone();
        sanitized_detail.summary.file_path =
            format!("<config_dir>/run/{}", sanitized_detail.summary.file_name);
        for ctx in &mut sanitized_detail.context_injections {
            if let Some(prompt) = ctx.system_prompt.as_mut()
                && let Some(start) = prompt.find("Environment: cwd=")
                && let Some(rel_end) = prompt[start..].find(';')
            {
                prompt.replace_range(start..(start + rel_end), "Environment: cwd=<workspace>");
            }
        }
        let mut sanitized_media = media_payload.clone();
        if sanitized_media.data_url.len() > 160 {
            let prefix = sanitized_media.data_url.chars().take(120).collect::<String>();
            sanitized_media.data_url =
                format!("{prefix}...<truncated {} total chars>", sanitized_media.data_url.len());
        }

        // Also capture 1 real historical sample from KIKIDIVE_RUN_DIR if present (read-only)
        let real_run_dir = std::env::var_os("KIKIDIVE_RUN_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("C:/Users/demo/.kikidive/run"));
        let legacy_sample = if real_run_dir.is_dir() {
            let preferred = "brain-session-047b79ffeabd4c009488acb1caff875f";
            let fallback = "brain-session-f09a8a8cac2742d593c2acd580af29aa";
            let det = get_agent_session_detail_in_dir(&real_run_dir, preferred, None)
                .or_else(|_| get_agent_session_detail_in_dir(&real_run_dir, fallback, None))
                .ok();
            det.map(|mut d| {
                d.summary.file_path = format!("<config_dir>/run/{}", d.summary.file_name);
                serde_json::to_value(d).expect("serialize legacy detail")
            })
        } else {
            None
        };

        let samples = json!({
            "schema_version": 1,
            "generated_by": "crates/kiki-desktop-core/tests/session_trace_e2e.rs",
            "list_agent_sessions": sanitized_list,
            "get_agent_session_detail_full_v2": sanitized_detail,
            "get_agent_session_detail_legacy_compat": legacy_sample,
            "read_agent_session_media": sanitized_media,
            "set_agent_session_archived": arch,
            "set_agent_session_pinned": pinned,
            "rename_agent_session": renamed,
            "delete_agent_session": del,
        });
        let contract_dir = std::env::var_os("KIKIDIVE_CONTRACTS_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("kiki-dive-contracts"));
        std::fs::create_dir_all(&contract_dir).expect("create contracts dir");
        std::fs::write(
            contract_dir.join("session_trace_samples.json"),
            serde_json::to_string_pretty(&samples).expect("pretty samples json"),
        )
        .expect("write session_trace_samples.json");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_shows_its_steps_and_words_while_it_runs() {
    let model = MockHttpServer::start(|asked, _| {
        let (message, end) = if asked == 0 {
            let call = json!({"id": "c", "type": "function", "function": {
                "name": "read_file", "arguments": r#"{"path":"nowhere.txt"}"#
            }});
            (
                json!({"role": "assistant", "content": "我先找找。", "tool_calls": [call]}),
                "tool_calls",
            )
        } else {
            (json!({"role": "assistant", "content": "没有这个文件。"}), "stop")
        };
        let body = json!({"choices": [{"index": 0, "message": message, "finish_reason": end}]});
        (200, "application/json".to_owned(), body.to_string())
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(dir.path().to_path_buf());
    let app = DesktopApp::new(state, tokio::runtime::Handle::current());
    let config = DeskAppConfig::from_toml_str(&format!(
        r#"version = 1
local_only = true
[providers.local]
kind = "openai-compat"
model = "m"
endpoint = "{}/v1"
[routing]
speech = "disabled"
brain = "local"
[delivery]
mode = "text_only"
[audio_input]
mic_mode = "off"
"#,
        model.base_url
    ))
    .expect("config");
    app.save_config(&config).expect("save");
    start_local_daemon_impl(&app, Some(&app)).await.expect("service");
    start_assistant_session_impl(&app, Some(&app), Some("chat".to_owned()), None)
        .await
        .expect("chat");
    let mut events = app.subscribe();

    let receipt = submit_capsule_task(&app, "读一下文件".to_owned(), None, None, None, None).await;
    assert_eq!(receipt.summary.as_deref(), Some("没有这个文件。"), "{receipt:?}");

    let mut shown = Vec::new();
    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(50), events.recv()).await {
        if let Received::Event(event) = event
            && let DesktopEvent::Turn(Some(turn)) = *event
            && turn.is_running()
        {
            shown.push(turn);
        }
    }
    // The look at the screen before the first request is a step too.
    let named = |turn: &TurnProgress| {
        let steps = turn.steps.iter().filter(|step| step.label.contains("nowhere.txt"));
        steps.cloned().collect::<Vec<_>>()
    };
    let step = |status| {
        shown.iter().find_map(|turn| {
            let step = named(turn).first()?.clone();
            (step.status == status).then(|| (turn.reply.clone(), step))
        })
    };
    let (said, _) = step(StepStatus::Running).expect("the step shows while it runs");
    assert_eq!(said, "我先找找。");
    let (_, failed) = step(StepStatus::Failed).expect("and how it went");
    assert!(failed.error.is_some());
    let last = shown.last().expect("turn");
    assert_eq!(
        (last.stage, last.reply.as_str()),
        (TurnStage::Replying, "没有这个文件。")
    );
    assert_eq!(named(last).len(), 1);
    app.shutdown_embedded_daemon_async().await;
}

#[test]
fn compat_parse_all_real_historical_sessions_readonly() {
    let real_run_dir = std::env::var_os("KIKIDIVE_RUN_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("C:/Users/demo/.kikidive/run"));
    if !real_run_dir.is_dir() {
        return;
    }
    let list = list_agent_sessions_in_dir(
        &real_run_dir,
        Some(ListAgentSessionsParams {
            archived: Some("all".into()),
            ..Default::default()
        }),
        None,
    )
    .expect("list real historical sessions");
    assert!(
        !list.sessions.is_empty(),
        "expected existing historical brain-session-*.jsonl files in ~/.kikidive/run"
    );
    let mut parsed_count = 0usize;
    let mut stripped_obs_count = 0usize;
    let mut recovered_tool_durations = 0usize;
    let mut exact_duration_checks = 0usize;
    let mut recovered_historical_thinking = 0usize;
    for item in &list.sessions {
        let detail = get_agent_session_detail_in_dir(&real_run_dir, &item.session_id, None)
            .unwrap_or_else(|err| panic!("failed parsing {}: {err}", item.file_name));
        parsed_count += 1;

        // F4 exact check: compute ground-truth finished - started per operation_id via native SessionStore
        let store = cua_brain::session_history::SessionJournalReader::open_existing(
            real_run_dir.join(&item.file_name),
        )
        .expect("open real historical session via zenpi");
        assert!(store.has_valid_header());
        let mut op_started: std::collections::HashMap<String, (String, u64)> =
            std::collections::HashMap::new();
        let mut expected_durations_by_call: std::collections::HashMap<String, Vec<u64>> =
            std::collections::HashMap::new();
        for rec in store.records() {
            if rec.kind != "event" {
                continue;
            }
            let val = rec.value();
            let ts = val.get("timestamp_ms").and_then(|v| v.as_u64()).unwrap_or(0);
            let Some(ev) = val.get("event") else {
                continue;
            };
            match ev.get("type").and_then(|v| v.as_str()) {
                Some("tool_execution_started") => {
                    if let (Some(op), Some(cid)) = (
                        ev.get("operation_id").and_then(|v| v.as_str()),
                        ev.get("call_id").and_then(|v| v.as_str()),
                    ) {
                        op_started.insert(op.to_owned(), (cid.to_owned(), ts));
                    }
                }
                Some("tool_execution_finished") => {
                    if let Some(op) = ev.get("operation_id").and_then(|v| v.as_str())
                        && let Some((cid, started_ts)) = op_started.get(op)
                    {
                        let expected = ev
                            .get("duration_ms")
                            .and_then(|v| v.as_u64())
                            .unwrap_or_else(|| ts.saturating_sub(*started_ts));
                        expected_durations_by_call
                            .entry(cid.clone())
                            .or_default()
                            .push(expected);
                    }
                }
                _ => {}
            }
        }

        let mut seen_call_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for block in &detail.timeline {
            match block {
                TraceBlock::UserMessage {
                    text,
                    initial_observation,
                    ..
                } => {
                    assert!(
                        !text.contains("Initial desktop observation:"),
                        "session {} leaked Initial desktop observation into UserMessage.text",
                        item.file_name
                    );
                    if initial_observation.is_some() {
                        stripped_obs_count += 1;
                    }
                }
                TraceBlock::ToolCall {
                    call_id,
                    duration_ms,
                    status,
                    ..
                } => {
                    // Non-active historical sessions must never leave tools stuck in "running"
                    assert_ne!(
                        *status,
                        ToolCallStatus::Running,
                        "historical session {} tool {} must not remain 'running'",
                        item.file_name, call_id
                    );
                    if let Some(actual) = duration_ms {
                        recovered_tool_durations += 1;
                        let idx = seen_call_counts.entry(call_id.clone()).or_insert(0);
                        if let Some(expected_list) = expected_durations_by_call.get(call_id)
                            && let Some(&expected) = expected_list.get(*idx)
                        {
                            assert_eq!(
                                *actual, expected,
                                "F4 mismatch in {} for call {}: actual {}ms != finished-started {}ms",
                                item.file_name, call_id, actual, expected
                            );
                            exact_duration_checks += 1;
                        }
                        *idx += 1;
                    }
                }
                TraceBlock::Thinking { text, .. } => {
                    if !text.is_empty() {
                        recovered_historical_thinking += 1;
                    }
                }
                _ => {}
            }
        }
    }
    assert_eq!(parsed_count, list.sessions.len());
    assert!(
        stripped_obs_count > 0,
        "expected Initial desktop observation to be split out of historical prompts"
    );
    assert!(
        exact_duration_checks >= 600,
        "expected >=600 exact finished-started duration verifications across 106 real files, got {exact_duration_checks}"
    );
    eprintln!(
        "Historical compat verified: {parsed_count}/{} sessions parsed (obs_split={stripped_obs_count}, tool_durations={recovered_tool_durations}, exact_f4_matches={exact_duration_checks}, thinking_blocks={recovered_historical_thinking})",
        list.sessions.len()
    );
}

#[test]
fn s0_1_plain_jsonl_with_matching_prefix_is_never_listed_or_deleted() {
    use cua_brain::session_history::SessionJournalWriter as SessionStore;

    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();

    // 1. Plain non-session JSONL file that happens to share the `brain-session-*.jsonl` prefix
    let plain_path = run_dir.join("brain-session-personal-notes.jsonl");
    let plain_body = "{\"note\":\"do not delete my notes\"}\n";
    std::fs::write(&plain_path, plain_body).expect("write plain jsonl");

    // 2. Genuine zenpi session journal
    let real_path = run_dir.join("brain-session-real-1.jsonl");
    let real_store = SessionStore::open(&real_path).expect("open real session");
    let real_sid = real_store.session_id().to_owned();
    drop(real_store);

    let list = list_agent_sessions_in_dir(
        run_dir,
        Some(ListAgentSessionsParams {
            archived: Some("all".into()),
            ..Default::default()
        }),
        None,
    )
    .expect("list");
    assert_eq!(list.sessions.len(), 1, "plain JSONL must not be listed");
    assert_eq!(list.sessions[0].session_id, real_sid);

    assert!(get_agent_session_detail_in_dir(run_dir, "brain-session-personal-notes", None).is_err());
    assert!(set_agent_session_archived_in_dir(run_dir, "brain-session-personal-notes", true).is_err());
    assert!(rename_agent_session_in_dir(run_dir, "brain-session-personal-notes", "hack").is_err());
    assert!(delete_agent_session_in_dir(run_dir, "brain-session-personal-notes").is_err());

    // Plain file must remain completely untouched on disk
    assert_eq!(
        std::fs::read_to_string(&plain_path).expect("plain file preserved"),
        plain_body
    );
}

#[test]
fn s0_2_read_media_uses_image_crate_for_png_and_jpeg_dimensions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let sid = "session-img-test-1";
    let media_dir = run_dir.join("media").join(sid);
    std::fs::create_dir_all(&media_dir).expect("mkdir media");

    // Generate genuine PNG (320x240) and JPEG (640x360) via `image` crate
    let png_img = image::RgbImage::from_pixel(320, 240, image::Rgb([12, 34, 56]));
    png_img
        .save_with_format(media_dir.join("sample_png.png"), image::ImageFormat::Png)
        .expect("save png");
    let jpg_img = image::RgbImage::from_pixel(640, 360, image::Rgb([200, 100, 50]));
    jpg_img
        .save_with_format(media_dir.join("sample_jpg.jpg"), image::ImageFormat::Jpeg)
        .expect("save jpg");

    let png_payload =
        read_agent_session_media_in_dir(run_dir, sid, "sample_png").expect("read png");
    assert_eq!(png_payload.mime_type, "image/png");
    assert_eq!((png_payload.width, png_payload.height), (320, 240));
    assert!(png_payload.data_url.starts_with("data:image/png;base64,"));

    let jpg_payload =
        read_agent_session_media_in_dir(run_dir, sid, "sample_jpg").expect("read jpg");
    assert_eq!(jpg_payload.mime_type, "image/jpeg");
    assert_eq!((jpg_payload.width, jpg_payload.height), (640, 360));
    assert!(jpg_payload.data_url.starts_with("data:image/jpeg;base64,"));
}

#[test]
fn f1_active_writer_status_and_delete_protection_preserve_live_session() {
    use cua_brain::session_history::{
        JournalOperation as InterruptedOperation, JournalOperationKind as OperationKind,
        JournalOperationOutcome as OperationOutcome, JournalTurn as Turn,
        JournalTurnRole as TurnRole, SessionJournalWriter as SessionStore,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let path = run_dir.join("brain-session-live-1.jsonl");
    let mut store = SessionStore::open(&path).expect("open live writer");
    let sid = store.session_id().to_owned();
    store
        .begin_operation(&InterruptedOperation {
            operation_id: "provider-live-1".into(),
            kind: OperationKind::Provider,
            turn_id: "turn-1".into(),
            retry_requires_confirmation: false,
        })
        .expect("begin op");

    // 1. Active writer is accurately reported as `running` without passing any E1 ID
    let list_live = list_agent_sessions_in_dir(run_dir, None, None).expect("list live");
    assert_eq!(list_live.sessions.len(), 1);
    assert_eq!(list_live.sessions[0].status, SessionStatus::Running);

    // 2. Delete MUST be refused while writer is active, and original writer keeps working cleanly
    let del_err = delete_agent_session_in_dir(run_dir, &sid)
        .expect_err("must refuse deleting active running session");
    assert!(
        del_err.contains("会话正在进行"),
        "unexpected error: {del_err}"
    );
    assert!(path.is_file(), "journal must remain intact on disk");

    store
        .finish_operation("provider-live-1", OperationOutcome::Succeeded)
        .expect("original writer must continue appending without stale-writer error");
    store
        .append_turn(Turn::new("turn-1", TurnRole::Assistant, "Completed cleanly."))
        .expect("append turn after refused delete");

    // 3. Once the live writer drops, status transitions to `completed`
    drop(store);
    let list_done = list_agent_sessions_in_dir(run_dir, None, None).expect("list done");
    assert_eq!(list_done.sessions[0].status, SessionStatus::Completed);

    // 4. If media cleanup fails (locked file inside media/<sid>/), delete MUST surface Err
    //    rather than silently returning `deleted: true`.
    let media_dir = run_dir.join("media").join(&sid);
    std::fs::create_dir_all(&media_dir).expect("mkdir media");
    let locked_file_path = media_dir.join("locked.jpg");
    std::fs::write(&locked_file_path, b"fake").expect("write locked file");
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Share mode 0 prevents deletion while handle is open on Windows.
        let lock_handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked_file_path)
            .expect("open exclusive lock");
        let media_err = delete_agent_session_in_dir(run_dir, &sid)
            .expect_err("media cleanup failure must surface as Err, not silent deleted=true");
        assert!(
            media_err.contains("无法删除会话截图"),
            "unexpected media cleanup error: {media_err}"
        );
        assert!(path.is_file(), "journal must remain when media cleanup fails");
        drop(lock_handle);
    }

    let del_ok = delete_agent_session_in_dir(run_dir, &sid).expect("delete after unlock");
    assert!(del_ok.deleted);
    assert!(!path.exists());
    assert!(!media_dir.exists());
}

#[test]
fn f2_concurrent_sidecar_mutations_zero_loss_corrupt_guard_and_missing_rejected() {
    use cua_brain::session_history::SessionJournalWriter as SessionStore;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path().to_path_buf();

    // Create 106 real session journals + pre-archive 48 of them (matching R1 stress harness)
    let mut sids = Vec::with_capacity(106);
    let mut initial_bytes = Vec::with_capacity(106);
    for i in 0..106 {
        let p = run_dir.join(format!("brain-session-stress-{i:03}.jsonl"));
        let store = SessionStore::open(&p).expect("open stress session");
        let sid = store.session_id().to_owned();
        drop(store);
        initial_bytes.push((p.clone(), std::fs::read(&p).expect("read initial")));
        sids.push(sid);
    }
    for sid in &sids[..48] {
        set_agent_session_archived_in_dir(&run_dir, sid, true).expect("pre-archive");
    }

    // 20 concurrent pairs: thread A archives sids[48 + k], thread B pins sids[68 + k]
    let run_dir_arc = Arc::new(run_dir.clone());
    let mut handles = Vec::new();
    for k in 0..20 {
        let dir_a = Arc::clone(&run_dir_arc);
        let sid_a = sids[48 + k].clone();
        handles.push(std::thread::spawn(move || {
            let r = set_agent_session_archived_in_dir(&dir_a, &sid_a, true)
                .expect("concurrent archive");
            assert!(r.archived && r.archived_at_ms.is_some());
        }));
        let dir_b = Arc::clone(&run_dir_arc);
        let sid_b = sids[68 + k].clone();
        handles.push(std::thread::spawn(move || {
            let r = set_agent_session_pinned_in_dir(&dir_b, &sid_b, true)
                .expect("concurrent pin");
            assert!(r.pinned);
        }));
    }
    for h in handles {
        h.join().expect("worker thread panicked");
    }

    // Verify 0 lost writes across all 106 sessions (48 + 20 = 68 archived, 20 pinned)
    let all = list_agent_sessions_in_dir(
        &run_dir,
        Some(ListAgentSessionsParams {
            archived: Some("all".into()),
            ..Default::default()
        }),
        None,
    )
    .expect("list all after concurrent writes");
    assert_eq!(all.counts.total, 106);
    assert_eq!(all.counts.archived, 68, "0 archive updates may be lost");
    assert_eq!(all.counts.active, 38);
    let pinned_count = all.sessions.iter().filter(|s| s.pinned).count();
    assert_eq!(pinned_count, 20, "0 pin updates may be lost");

    // Verify original JSONL files untouched byte-for-byte
    for (p, expected) in &initial_bytes {
        assert_eq!(&std::fs::read(p).expect("read jsonl"), expected);
    }

    // Nonexistent session MUST be rejected (not silently succeed)
    assert!(set_agent_session_archived_in_dir(&run_dir, "nonexistent-session-xyz", true).is_err());
    assert!(set_agent_session_pinned_in_dir(&run_dir, "nonexistent-session-xyz", true).is_err());
    assert!(rename_agent_session_in_dir(&run_dir, "nonexistent-session-xyz", "Nope").is_err());

    // Corrupt sidecar file MUST cause mutating commands to error and NEVER overwrite the file
    let meta_path = run_dir.join("sessions-meta.json");
    let corrupt_payload = "{corrupt-sidecar-json";
    std::fs::write(&meta_path, corrupt_payload).expect("corrupt sidecar");
    assert!(set_agent_session_pinned_in_dir(&run_dir, &sids[0], true).is_err());
    assert!(rename_agent_session_in_dir(&run_dir, &sids[0], "Title").is_err());
    assert_eq!(
        std::fs::read_to_string(&meta_path).expect("read corrupt sidecar"),
        corrupt_payload,
        "corrupt sidecar must not be overwritten with empty store"
    );
}

#[test]
fn f5_reused_call_id_across_turns_attaches_each_frame_to_its_own_turn() {
    use cua_brain::session_history::{
        JournalTurn as Turn, JournalTurnRole as TurnRole, SessionJournalWriter as SessionStore,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let path = run_dir.join("brain-session-reuse-callid.jsonl");
    let mut store = SessionStore::open(&path).expect("open session");
    let sid = store.session_id().to_owned();

    // Turn 1 uses call_id = "call_0" -> obs #1
    store
        .append_turn(Turn::new("turn-1", TurnRole::User, "First click"))
        .expect("u1");
    let mut a1 = Turn::new("asst-1", TurnRole::Assistant, "");
    a1.metadata = Some(json!({
        "tool_calls": [{ "id": "call_0", "name": "desktop_act", "arguments": { "steps": [{ "op": "click", "target": { "x": 0.1, "y": 0.2 } }] } }]
    }));
    store.append_turn(a1).expect("a1");
    let mut t1 = Turn::new(
        "tool-1",
        TurnRole::Tool,
        "{\"output\":{\"observation_id\":1,\"after_observation_id\":2,\"ok\":true}}",
    );
    t1.metadata = Some(json!({
        "tool_call_id": "call_0",
        "tool_name": "desktop_act",
        "operation_id": "tool-turn-1-call_0",
        "is_error": false,
        "duration_ms": 111
    }));
    store.append_turn(t1).expect("t1");
    store
        .append_event(json!({
            "type": "vision_frame_attached",
            "media_id": "aaaa1111bbbb2222cccc3333",
            "rel_path": format!("media/{sid}/aaaa1111bbbb2222cccc3333.jpg"),
            "mime_type": "image/jpeg",
            "width": 1280,
            "height": 720,
            "bytes": 100,
            "observation_id": 2,
            "source": "post_action",
            "turn_id": "turn-1",
            "tool_call_id": "call_0",
            "label": "Turn 1 obs 2",
        }))
        .expect("v1");

    // Turn 2 REUSES call_id = "call_0" -> obs #3
    store
        .append_turn(Turn::new("turn-2", TurnRole::User, "Second click"))
        .expect("u2");
    let mut a2 = Turn::new("asst-2", TurnRole::Assistant, "");
    a2.metadata = Some(json!({
        "tool_calls": [{ "id": "call_0", "name": "desktop_act", "arguments": { "steps": [{ "op": "click", "target": { "x": 0.8, "y": 0.9 } }] } }]
    }));
    store.append_turn(a2).expect("a2");
    let mut t2 = Turn::new(
        "tool-2",
        TurnRole::Tool,
        "{\"output\":{\"observation_id\":2,\"after_observation_id\":3,\"ok\":true}}",
    );
    t2.metadata = Some(json!({
        "tool_call_id": "call_0",
        "tool_name": "desktop_act",
        "operation_id": "tool-turn-2-call_0",
        "is_error": false,
        "duration_ms": 222
    }));
    store.append_turn(t2).expect("t2");
    store
        .append_event(json!({
            "type": "vision_frame_attached",
            "media_id": "dddd4444eeee5555ffff6666",
            "rel_path": format!("media/{sid}/dddd4444eeee5555ffff6666.jpg"),
            "mime_type": "image/jpeg",
            "width": 1280,
            "height": 720,
            "bytes": 100,
            "observation_id": 3,
            "source": "post_action",
            "turn_id": "turn-2",
            "tool_call_id": "call_0",
            "label": "Turn 2 obs 3",
        }))
        .expect("v2");
    drop(store);

    let detail = get_agent_session_detail_in_dir(run_dir, &sid, None).expect("detail");
    let tool_calls: Vec<(&str, Vec<Option<u64>>, Vec<&str>)> = detail
        .timeline
        .iter()
        .filter_map(|b| match b {
            TraceBlock::ToolCall {
                call_id, images, ..
            } => Some((
                call_id.as_str(),
                images.iter().map(|m| m.observation_id).collect(),
                images.iter().map(|m| m.media_id.as_str()).collect(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(tool_calls.len(), 2);
    assert_eq!(tool_calls[0].0, "call_0");
    assert_eq!(tool_calls[0].1, vec![Some(2)], "Turn 1 must receive its own obs #2");
    assert_eq!(tool_calls[0].2, vec!["aaaa1111bbbb2222cccc3333"]);
    assert_eq!(tool_calls[1].0, "call_0");
    assert_eq!(tool_calls[1].1, vec![Some(3)], "Turn 2 must receive its own obs #3");
    assert_eq!(tool_calls[1].2, vec!["dddd4444eeee5555ffff6666"]);
}

#[test]
fn f1_same_process_dual_writers_shared_lock_and_lock_cleanup() {
    use cua_brain::session_history::{
        JournalOperation as InterruptedOperation, JournalOperationKind as OperationKind,
        JournalOperationOutcome as OperationOutcome, JournalTurn as Turn,
        JournalTurnRole as TurnRole, SessionJournalWriter as SessionStore,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let path = run_dir.join("brain-session-dual-writer.jsonl");
    let lock_path = SessionStore::writer_lock_path(&path);

    let mut writer_a = SessionStore::open(&path).expect("open first writer");
    let sid = writer_a.session_id().to_owned();
    writer_a
        .begin_operation(&InterruptedOperation {
            operation_id: "op-dual-1".into(),
            kind: OperationKind::Provider,
            turn_id: "turn-dual-1".into(),
            retry_requires_confirmation: false,
        })
        .expect("begin op");

    // Second concurrent writable handle to the same journal acquires shared lock cleanly.
    let mut writer_b =
        SessionStore::open_existing_writable(&path).expect("open second writable handle");
    assert!(lock_path.is_file(), "sidecar lock file should exist for writable handles");
    assert!(SessionStore::is_active_writer(&path, &sid));
    assert!(delete_agent_session_in_dir(run_dir, &sid).is_err());

    // Dropping the first writer MUST keep the session active while the second holds its shared lock.
    drop(writer_a);
    assert!(
        SessionStore::is_active_writer(&path, &sid),
        "second writer shared lock must remain active after first writer drops"
    );
    let detail_mid = get_agent_session_detail_in_dir(run_dir, &sid, None).expect("detail mid");
    assert_eq!(detail_mid.summary.status, SessionStatus::Running);
    assert!(
        delete_agent_session_in_dir(run_dir, &sid).is_err(),
        "delete must still be refused while second writer is live"
    );

    writer_b
        .finish_operation("op-dual-1", OperationOutcome::Succeeded)
        .expect("second writer finish op");
    writer_b
        .append_turn(Turn::new("turn-dual-1", TurnRole::Assistant, "Dual writer completed."))
        .expect("second writer append turn");

    // Dropping the final writer releases the last OS shared lock.
    drop(writer_b);
    assert!(
        !SessionStore::is_active_writer(&path, &sid),
        "session must become inactive after all writers drop"
    );
    let detail_done = get_agent_session_detail_in_dir(run_dir, &sid, None).expect("detail done");
    assert_eq!(detail_done.summary.status, SessionStatus::Completed);

    let receipt = delete_agent_session_in_dir(run_dir, &sid).expect("delete after all writers drop");
    assert!(receipt.deleted);
    assert!(!path.exists(), "journal must be deleted");
    assert!(
        !lock_path.exists(),
        "sidecar .lock file must be cleaned up alongside deleted journal"
    );
}

#[test]
#[ignore]
fn f1_cross_process_writer_child() {
    use cua_brain::session_history::{
        JournalOperation as InterruptedOperation, JournalOperationKind as OperationKind,
        JournalOperationOutcome as OperationOutcome, JournalTurn as Turn,
        JournalTurnRole as TurnRole, SessionJournalWriter as SessionStore,
    };
    use std::io::{BufRead, Write};

    let Ok(journal_path) = std::env::var("KIKI_F1_CROSS_PROC_JOURNAL") else {
        return;
    };
    let mut store = SessionStore::open(&journal_path).expect("child open writable session");
    let sid = store.session_id().to_owned();
    store
        .begin_operation(&InterruptedOperation {
            operation_id: "op-xproc-1".into(),
            kind: OperationKind::Provider,
            turn_id: "turn-xproc-1".into(),
            retry_requires_confirmation: false,
        })
        .expect("child begin_operation");

    println!("READY {sid}");
    std::io::stdout().flush().expect("flush READY");

    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .expect("read release command from parent");
    assert_eq!(line.trim(), "FINISH");

    store
        .finish_operation("op-xproc-1", OperationOutcome::Succeeded)
        .expect("child finish_operation must succeed without stale-writer error");
    store
        .append_turn(Turn::new(
            "turn-xproc-1",
            TurnRole::Assistant,
            "Cross-process finish ok.",
        ))
        .expect("child append_turn");
    println!("FINISHED");
    std::io::stdout().flush().expect("flush FINISHED");
}

#[test]
fn f1_cross_process_active_writer_status_and_delete_protection() {
    use cua_brain::session_history::SessionJournalWriter as SessionStore;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let path = run_dir.join("brain-session-xproc-live.jsonl");
    let lock_path = SessionStore::writer_lock_path(&path);

    let exe = std::env::current_exe().expect("current test binary");
    let mut child = Command::new(exe)
        .arg("--exact")
        .arg("f1_cross_process_writer_child")
        .arg("--ignored")
        .arg("--nocapture")
        .env("KIKI_F1_CROSS_PROC_JOURNAL", &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn cross-process writer child");

    let mut child_stdin = child.stdin.take().expect("child stdin");
    let child_stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(child_stdout);

    // Wait until the independent OS process has opened SessionStore and called begin_operation.
    let mut ready_sid = None;
    let mut line = String::new();
    while reader.read_line(&mut line).expect("read child stdout") > 0 {
        if let Some(rest) = line.trim().strip_prefix("READY ") {
            ready_sid = Some(rest.to_owned());
            break;
        }
        line.clear();
    }
    let sid = ready_sid.expect("child process did not emit READY <session_id>");

    // While child process is alive: parent (different OS process) MUST see `running`,
    // MUST be able to read `.jsonl` concurrently without lock contention, and MUST refuse delete.
    assert!(
        SessionStore::is_active_writer(&path, &sid),
        "parent process must detect cross-process shared lock on sidecar .lock file"
    );
    let list_live = list_agent_sessions_in_dir(run_dir, None, None).expect("list live cross-proc");
    assert_eq!(list_live.sessions.len(), 1);
    assert_eq!(list_live.sessions[0].status, SessionStatus::Running);

    let detail_live =
        get_agent_session_detail_in_dir(run_dir, &sid, None).expect("detail live cross-proc");
    assert_eq!(detail_live.summary.status, SessionStatus::Running);

    let del_err = delete_agent_session_in_dir(run_dir, &sid)
        .expect_err("parent process must refuse deleting journal owned by live child process");
    assert!(
        del_err.contains("会话正在进行"),
        "unexpected delete error: {del_err}"
    );
    assert!(path.is_file(), "journal must remain intact on disk");

    // Signal child to finish cleanly and verify zero stale-writer failure & non-zero journal.
    writeln!(child_stdin, "FINISH").expect("write FINISH to child");
    child_stdin.flush().expect("flush child stdin");
    drop(child_stdin);

    let mut saw_finished = false;
    line.clear();
    while reader.read_line(&mut line).expect("read child finish") > 0 {
        if line.trim() == "FINISHED" {
            saw_finished = true;
            break;
        }
        line.clear();
    }
    let status = child.wait().expect("wait child");
    assert!(status.success(), "child writer exited with failure: {status}");
    assert!(saw_finished, "child writer must report FINISHED");

    // After child exits: OS kernel has released shared lock; session is completed and deletable.
    assert!(!SessionStore::is_active_writer(&path, &sid));
    let journal_len = std::fs::metadata(&path).expect("journal stat").len();
    assert!(journal_len > 0, "journal must not be left 0 bytes");

    let detail_done =
        get_agent_session_detail_in_dir(run_dir, &sid, None).expect("detail after child exit");
    assert_eq!(detail_done.summary.status, SessionStatus::Completed);
    assert!(
        detail_done.timeline.iter().any(|block| matches!(
            block,
            TraceBlock::AssistantMessage { text, .. } if text == "Cross-process finish ok."
        )),
        "child final assistant turn must be persisted cleanly"
    );

    let del_ok = delete_agent_session_in_dir(run_dir, &sid).expect("delete after child exit");
    assert!(del_ok.deleted);
    assert!(!path.exists(), "journal must be deleted");
    assert!(!lock_path.exists(), "sidecar .lock file must be removed on delete");
}

#[test]
fn f2_delete_rejects_corrupt_sidecar_before_touching_media_or_journal() {
    use cua_brain::session_history::{
        JournalTurn as Turn, JournalTurnRole as TurnRole, SessionJournalWriter as SessionStore,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let journal_path = run_dir.join("brain-session-corrupt-delete.jsonl");
    let mut store = SessionStore::open(&journal_path).expect("open session");
    let sid = store.session_id().to_owned();
    store
        .append_turn(Turn::new("u1", TurnRole::User, "Keep my data safe"))
        .expect("append user");
    store
        .append_turn(Turn::new("a1", TurnRole::Assistant, "Saved."))
        .expect("append assistant");
    drop(store);

    let media_dir = run_dir.join("media").join(&sid);
    std::fs::create_dir_all(&media_dir).expect("mkdir media");
    let media_file = media_dir.join("shot.jpg");
    let media_bytes = b"\xff\xd8\xff\xe0test-jpeg-bytes".to_vec();
    std::fs::write(&media_file, &media_bytes).expect("write media");

    let meta_path = run_dir.join("sessions-meta.json");
    let corrupt_meta = "{corrupt-sidecar-before-delete";
    std::fs::write(&meta_path, corrupt_meta).expect("write corrupt sidecar");

    let original_journal_bytes = std::fs::read(&journal_path).expect("read original journal");

    let err = delete_agent_session_in_dir(run_dir, &sid)
        .expect_err("delete MUST fail when existing sessions-meta.json is corrupt");
    assert!(
        err.contains("损坏"),
        "unexpected error message: {err}"
    );

    // Crucial F2 invariant: media directory, journal `.jsonl`, and corrupt sidecar are ALL untouched.
    assert!(journal_path.is_file(), "journal must NOT be deleted when sidecar is corrupt");
    assert_eq!(
        std::fs::read(&journal_path).expect("read journal after failed delete"),
        original_journal_bytes,
        "journal bytes must be completely intact"
    );
    assert!(media_file.is_file(), "media file must NOT be deleted when sidecar is corrupt");
    assert_eq!(
        std::fs::read(&media_file).expect("read media after failed delete"),
        media_bytes,
        "media bytes must be completely intact"
    );
    assert_eq!(
        std::fs::read_to_string(&meta_path).expect("read corrupt sidecar after failed delete"),
        corrupt_meta,
        "corrupt sidecar must remain untouched"
    );
}
