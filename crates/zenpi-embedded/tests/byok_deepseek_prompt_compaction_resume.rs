//! Pack A (BYOK DeepSeek) local behavioral checks:
//! - host-owned prompt profile stays byte-identical and skips coding/project discovery
//! - proactive auto-compaction threshold (`250_000` tokens) and `Some(0)` disable/overflow
//! - host-owned summary profile + user-role checkpoint restore + atomic tool groups
//! - DeepSeek Chat `thinking` / `reasoning_effort` projection and reasoning replay
//! - desktop observation attachments keep image-before-text order on the wire
//! - host-owned resume repairs dangling calls on disk without replaying tools
//! - `QueueMode::All` drains every pending steer at one step boundary

mod support;

use std::{
    collections::{BTreeSet, VecDeque},
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tempfile::tempdir;
use zenpi::{
    backend::{
        AttachmentKind, Backend, BackendError, Completion, CompletionRequest, InputAttachment,
        OpenAiCompatibleBackend, OpenAiWireApi, StopReason, Usage,
    },
    context::ContextBudget,
    core::{Agent, PromptProfile, Turn, TurnInputRequest, TurnRole},
    input_queue::{InputKind, InputQueue, InputTicket, InputStatus, QueueMode},
    protocol::{InputQueueAction, InputQueueRequest, PROTOCOL_VERSION},
    providers::registry::{ModelDescriptor, ModelOverride, ModelRegistry, ReasoningLevel},
    session::SessionStore,
    tools::{SideEffectPolicy, ToolContext, ToolRegistry},
};
use support::scripted::{FakeServer, text};

const WINDOW_LARGE: u64 = 1_000_000;
const WINDOW_SMALL: u64 = 131_072;
const MAX_OUTPUT: u64 = 32_768;
const OUTPUT_RESERVE: u64 = 16_384;

fn model_override(window: u64, max_output: u64) -> ModelOverride {
    ModelOverride {
        provider: "deepseek".into(),
        id: "deepseek-flash".into(),
        version: "test-1".into(),
        status: None,
        context_window: Some(window),
        max_output_tokens: Some(max_output),
        text: Some(true),
        images: Some(true),
        files: Some(false),
        tools: Some(true),
        structured_output: Some(true),
        streaming: Some(true),
        reasoning_levels: Some(BTreeSet::from([
            ReasoningLevel::None,
            ReasoningLevel::Low,
            ReasoningLevel::High,
            ReasoningLevel::Max,
        ])),
        price: None,
    }
}

fn deepseek_descriptor(window: u64, max_output: u64) -> ModelDescriptor {
    ModelRegistry::with_overrides(&[model_override(window, max_output)])
        .unwrap()
        .resolve("deepseek", "deepseek-flash")
        .unwrap()
}

fn budget(window: u64) -> ContextBudget {
    ContextBudget {
        max_tokens: window,
        reserved_output_tokens: OUTPUT_RESERVE,
    }
}

#[derive(Clone, Debug)]
enum NormalBehavior {
    Text(String),
    Overflow,
}

#[derive(Clone, Debug)]
struct RequestRecord {
    instructions: Option<String>,
    turns: Vec<Turn>,
    tools: Vec<String>,
}

struct TestBackendInner {
    descriptor: ModelDescriptor,
    summary_calls: AtomicUsize,
    normal_calls: AtomicUsize,
    summary_requests: Mutex<Vec<RequestRecord>>,
    normal_requests: Mutex<Vec<RequestRecord>>,
    normal_script: Mutex<VecDeque<NormalBehavior>>,
    normal_usage: Mutex<Usage>,
    on_normal: Mutex<Option<Arc<dyn Fn(usize) + Send + Sync>>>,
    summary_text: Mutex<String>,
}

/// Shared in-process backend: a clone kept by the test observes calls made
/// through the boxed copy owned by `Agent`.
#[derive(Clone)]
struct TestBackend(Arc<TestBackendInner>);

impl TestBackend {
    fn new(window: u64, max_output: u64) -> Self {
        Self(Arc::new(TestBackendInner {
            descriptor: deepseek_descriptor(window, max_output),
            summary_calls: AtomicUsize::new(0),
            normal_calls: AtomicUsize::new(0),
            summary_requests: Mutex::new(Vec::new()),
            normal_requests: Mutex::new(Vec::new()),
            normal_script: Mutex::new(VecDeque::new()),
            normal_usage: Mutex::new(Usage::new(10, 5, 15)),
            on_normal: Mutex::new(None),
            summary_text: Mutex::new("## Goal\nContinue task.".into()),
        }))
    }

    fn set_summary_text(&self, value: &str) {
        *self.0.summary_text.lock().unwrap() = value.to_owned();
    }

    fn set_normal_script(&self, script: Vec<NormalBehavior>) {
        *self.0.normal_script.lock().unwrap() = script.into();
    }

    fn set_normal_usage(&self, usage: Usage) {
        *self.0.normal_usage.lock().unwrap() = usage;
    }

    fn set_on_normal(&self, callback: Arc<dyn Fn(usize) + Send + Sync>) {
        *self.0.on_normal.lock().unwrap() = Some(callback);
    }

    fn summary_calls(&self) -> usize {
        self.0.summary_calls.load(Ordering::SeqCst)
    }

    fn normal_calls(&self) -> usize {
        self.0.normal_calls.load(Ordering::SeqCst)
    }

    fn summary_requests(&self) -> Vec<RequestRecord> {
        self.0.summary_requests.lock().unwrap().clone()
    }

    fn normal_requests(&self) -> Vec<RequestRecord> {
        self.0.normal_requests.lock().unwrap().clone()
    }

    fn next_normal_behavior(&self) -> NormalBehavior {
        let mut script = self.0.normal_script.lock().unwrap();
        if script.len() > 1 {
            script.pop_front().expect("non-empty script")
        } else if let Some(last) = script.front() {
            last.clone()
        } else {
            NormalBehavior::Text("ok".into())
        }
    }
}

impl Backend for TestBackend {
    crate::support::controlled_local_backend!();

    fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        let purpose = request
            .metadata
            .and_then(|metadata| metadata.get("purpose"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let record = RequestRecord {
            instructions: request.instructions.map(str::to_owned),
            turns: request.turns.to_vec(),
            tools: request.tools.iter().map(|tool| tool.name.clone()).collect(),
        };
        if purpose.as_deref() == Some("semantic_compaction") {
            self.0.summary_calls.fetch_add(1, Ordering::SeqCst);
            let content = self.0.summary_text.lock().unwrap().clone();
            self.0.summary_requests.lock().unwrap().push(record);
            return Ok(Completion {
                content,
                usage: Some(Usage::new(100, 20, 120)),
                model: Some("deepseek-flash".into()),
                stop_reason: StopReason::Stop,
                ..Completion::default()
            });
        }
        let index = self.0.normal_calls.fetch_add(1, Ordering::SeqCst);
        self.0.normal_requests.lock().unwrap().push(record);
        let callback = self.0.on_normal.lock().unwrap().clone();
        if let Some(callback) = callback {
            callback(index);
        }
        match self.next_normal_behavior() {
            NormalBehavior::Overflow => Err(BackendError::ContextOverflow {
                message: "context length exceeded".into(),
            }),
            NormalBehavior::Text(content) => Ok(Completion {
                content,
                usage: Some(*self.0.normal_usage.lock().unwrap()),
                model: Some("deepseek-flash".into()),
                stop_reason: StopReason::Stop,
                ..Completion::default()
            }),
        }
    }

    fn name(&self) -> &str {
        "test"
    }

    fn model(&self) -> Option<&str> {
        Some("deepseek-flash")
    }

    fn model_descriptor(
        &self,
        _model: Option<&str>,
    ) -> Result<Option<ModelDescriptor>, BackendError> {
        Ok(Some(self.0.descriptor.clone()))
    }
}

fn deepseek_chat_backend(url: &str) -> OpenAiCompatibleBackend {
    OpenAiCompatibleBackend::new_with_wire_api(
        url,
        Some("test-key".into()),
        "deepseek-flash",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap()
    .with_model_registry(
        "deepseek".into(),
        ModelRegistry::with_overrides(&[model_override(WINDOW_LARGE, MAX_OUTPUT)]).unwrap(),
    )
    .unwrap()
    .with_deepseek_dialect()
    .with_temperature(Some(0.3))
    .unwrap()
}

fn host_profile(
    instructions: &str,
    summary_instructions: &str,
    summary_format: &str,
) -> PromptProfile {
    PromptProfile::HostOwned {
        instructions: Arc::from(instructions),
        summary_instructions: Arc::from(summary_instructions),
        summary_format: Arc::from(summary_format),
    }
}

fn read_http_request(stream: &mut TcpStream) -> Value {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut bytes = Vec::new();
    let end = loop {
        let mut chunk = [0; 8192];
        let count = stream.read(&mut chunk).unwrap();
        assert!(count > 0, "peer closed before request headers");
        bytes.extend_from_slice(&chunk[..count]);
        assert!(bytes.len() < 2 * 1024 * 1024, "request headers too large");
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let headers = String::from_utf8_lossy(&bytes[..end]);
    assert!(headers.starts_with("POST "), "unexpected request: {headers}");
    let length: usize = headers
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(str::to_owned)
        })
        .expect("request has content-length")
        .trim()
        .parse()
        .unwrap();
    assert!(length < 4 * 1024 * 1024, "request body too large");
    while bytes.len() < end + length {
        let mut chunk = [0; 8192];
        let count = stream.read(&mut chunk).unwrap();
        assert!(count > 0, "peer closed before request body");
        bytes.extend_from_slice(&chunk[..count]);
    }
    serde_json::from_slice(&bytes[end..end + length]).unwrap()
}

/// Local HTTP/SSE fixture for Chat Completions responses that need raw delta
/// fields (`reasoning_content`) the shared `FakeServer` helper does not emit.
struct WirePeer {
    url: String,
    seen: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl WirePeer {
    fn new(handler: impl Fn(usize, &Value) -> String + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let saved = seen.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let halt = stop.clone();
        let join = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !halt.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline, "SSE fixture deadline elapsed");
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_http_request(&mut stream);
                        let body = {
                            let mut guard = saved.lock().unwrap();
                            let index = guard.len();
                            guard.push(request.clone());
                            handler(index, &request)
                        };
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(error) => panic!("SSE fixture accept: {error}"),
                }
            }
        });
        Self {
            url,
            seen,
            stop,
            join: Some(join),
        }
    }

    fn seen(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for WirePeer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn chat_sse_frame(model: &str, delta: Value, finish: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({
            "id": "chat-1",
            "model": model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
        })
    )
}

fn chat_sse_usage() -> String {
    format!(
        "data: {}\n\n",
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}})
    )
}

fn chat_sse_finish(model: &str) -> String {
    format!(
        "{}{}{}{}data: [DONE]\n\n",
        chat_sse_frame(model, json!({"reasoning_content": "hidden-thought"}), Value::Null),
        chat_sse_frame(model, json!({"content": "first answer"}), Value::Null),
        chat_sse_frame(model, json!({}), json!("stop")),
        chat_sse_usage(),
    )
}

fn chat_sse_text(model: &str, content: &str) -> String {
    format!(
        "{}{}{}data: [DONE]\n\n",
        chat_sse_frame(model, json!({"content": content}), Value::Null),
        chat_sse_frame(model, json!({}), json!("stop")),
        chat_sse_usage(),
    )
}

/// Seed a short session whose newest assistant turn carries a real usage
/// anchor, so `estimate_context_tokens` reports exactly `usage_total`.
fn seed_usage_history(session: &mut SessionStore, usage_total: u64) {
    session
        .append_turn(Turn::new("u0", TurnRole::User, "goal"))
        .unwrap();
    let mut assistant = Turn::new("a0", TurnRole::Assistant, "done ".repeat(16_000));
    assistant.metadata = Some(json!({
        "usage": {
            "input_tokens": usage_total.saturating_sub(20),
            "output_tokens": 20.min(usage_total),
            "total_tokens": usage_total,
        }
    }));
    session.append_turn(assistant).unwrap();
}

#[test]
fn host_owned_prompt_profile_stays_byte_identical_across_discovery_and_tool_changes() {
    let work_dir = tempdir().unwrap();
    let home_dir = tempdir().unwrap();
    let work = work_dir.path();
    fs::write(work.join("AGENTS.md"), "PROJECT_AGENTS_MARKER_V1").unwrap();
    fs::write(home_dir.path().join("SYSTEM.md"), "GLOBAL_SYSTEM_MARKER_V1").unwrap();
    fs::write(
        home_dir.path().join("APPEND_SYSTEM.md"),
        "GLOBAL_APPEND_MARKER_V1",
    )
    .unwrap();

    let host_instructions = "你是 Kiki Dive 桌面执行体。\n只输出当前动作与证据，不输出通用编码建议。";
    let host_transcript = "HOST_SUMMARY_SYSTEM";
    let host_format = "按目标／已证现场／未完成项写摘要。";

    // Host-owned owner: two turns across changed project files and a changed tool set.
    let owned_server = FakeServer::start(
        OpenAiWireApi::ChatCompletions,
        [text("first"), text("second")],
    );
    let owned_backend = OpenAiCompatibleBackend::new_with_wire_api(
        owned_server.url.clone(),
        Some("test-key".into()),
        "deepseek-flash",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let mut owned = Agent::new(
        SessionStore::open(work.join("owned.jsonl")).unwrap(),
        Box::new(owned_backend),
    );
    owned.set_system_prompt_home(Some(home_dir.path().to_path_buf()));
    owned
        .set_tools_with_resources(
            ToolRegistry::with_default_builtins().unwrap(),
            ToolContext::new(work).unwrap(),
            SideEffectPolicy::all_builtins(),
        )
        .unwrap();
    let profile = host_profile(host_instructions, host_transcript, host_format);
    owned.set_prompt_profile(profile.clone()).unwrap();
    assert_eq!(owned.prompt_profile(), &profile);
    owned
        .process(TurnInputRequest::new("first question"))
        .unwrap();

    // Mutate project/global guidance and swap the tool registry between turns.
    fs::write(work.join("AGENTS.md"), "PROJECT_AGENTS_MARKER_V2").unwrap();
    fs::write(home_dir.path().join("SYSTEM.md"), "GLOBAL_SYSTEM_MARKER_V2").unwrap();
    fs::write(
        home_dir.path().join("APPEND_SYSTEM.md"),
        "GLOBAL_APPEND_MARKER_V2",
    )
    .unwrap();
    owned
        .set_tools_with_resources(
            ToolRegistry::with_read_only_builtins().unwrap(),
            ToolContext::new(work).unwrap(),
            SideEffectPolicy::read_only(),
        )
        .unwrap();
    owned
        .process(TurnInputRequest::new("second question"))
        .unwrap();

    let owned_bodies = owned_server.bodies();
    assert_eq!(owned_bodies.len(), 2, "one provider request per turn");
    let first_system = &owned_bodies[0]["messages"][0];
    let second_system = &owned_bodies[1]["messages"][0];
    assert_eq!(first_system["role"], "system");
    assert_eq!(second_system["role"], "system");
    assert_eq!(
        first_system["content"].as_str(),
        Some(host_instructions),
        "host bytes must be sent verbatim"
    );
    assert_eq!(
        serde_json::to_vec(first_system).unwrap(),
        serde_json::to_vec(second_system).unwrap(),
        "host-owned system message must stay byte-identical across turns"
    );
    assert_ne!(
        owned_bodies[0]["tools"], owned_bodies[1]["tools"],
        "the tool registry actually changed between turns"
    );
    for body in &owned_bodies {
        let wire = body.to_string();
        assert!(!wire.contains("PROJECT_AGENTS_MARKER"));
        assert!(!wire.contains("GLOBAL_SYSTEM_MARKER"));
        assert!(!wire.contains("GLOBAL_APPEND_MARKER"));
        assert!(!wire.contains("expert coding assistant"));
        assert!(!wire.contains("Environment: cwd="));
        assert!(!wire.contains("date="));
    }

    // Default owner: still reads global/project files and follows their changes.
    let default_server = FakeServer::start(
        OpenAiWireApi::ChatCompletions,
        [text("alpha"), text("beta")],
    );
    let default_backend = OpenAiCompatibleBackend::new_with_wire_api(
        default_server.url.clone(),
        Some("test-key".into()),
        "deepseek-flash",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let mut default_agent = Agent::new(
        SessionStore::open(work.join("default.jsonl")).unwrap(),
        Box::new(default_backend),
    );
    default_agent.set_system_prompt_home(Some(home_dir.path().to_path_buf()));
    default_agent
        .set_tools_with_resources(
            ToolRegistry::with_default_builtins().unwrap(),
            ToolContext::new(work).unwrap(),
            SideEffectPolicy::all_builtins(),
        )
        .unwrap();
    default_agent
        .process(TurnInputRequest::new("alpha question"))
        .unwrap();
    fs::write(work.join("AGENTS.md"), "PROJECT_AGENTS_MARKER_V3").unwrap();
    default_agent
        .process(TurnInputRequest::new("beta question"))
        .unwrap();
    let default_bodies = default_server.bodies();
    assert_eq!(default_bodies.len(), 2);
    let default_first = default_bodies[0]["messages"][0]["content"]
        .as_str()
        .expect("default system prompt");
    let default_second = default_bodies[1]["messages"][0]["content"]
        .as_str()
        .expect("default system prompt");
    assert!(default_first.contains("PROJECT_AGENTS_MARKER_V2"));
    assert!(default_first.contains("GLOBAL_SYSTEM_MARKER_V2"));
    assert!(default_first.contains("GLOBAL_APPEND_MARKER_V2"));
    assert!(default_first.contains("Environment: cwd="));
    assert!(default_second.contains("PROJECT_AGENTS_MARKER_V3"));
    assert!(!default_second.contains("PROJECT_AGENTS_MARKER_V2"));
    assert_ne!(
        default_first, default_second,
        "default prompt reacts to project guidance changes"
    );
    assert!(!default_first.contains(host_instructions));
}

#[test]
fn real_next_request_projection_triggers_at_configured_boundary() {
    // (window, threshold, projected_next_request_tokens, expected_compacted)
    let cases: [(u64, u64, u64, bool); 5] = [
        (WINDOW_LARGE, 250_000, 249_999, false),
        (WINDOW_LARGE, 250_000, 250_000, true),
        (WINDOW_LARGE, 250_000, 250_001, true),
        // effective = min(250_000, 131_072 - 16_384) = 114_688
        (WINDOW_SMALL, 250_000, 114_687, false),
        (WINDOW_SMALL, 250_000, 114_688, true),
    ];
    let next_text = "next";
    let next_turn_tokens = next_user_turn_tokens(next_text);
    for (window, threshold, projected_target, expect_compacted) in cases {
        let dir = tempdir().unwrap();
        let backend = TestBackend::new(window, MAX_OUTPUT);
        backend.set_normal_script(vec![NormalBehavior::Text("answered".into())]);
        let mut session = SessionStore::open(dir.path().join("boundary.jsonl")).unwrap();
        // The real next request appends this user turn before preparing context,
        // so seed the usage anchor to make the projected request exactly target.
        seed_usage_history(&mut session, projected_target - next_turn_tokens);
        let mut agent = Agent::new(session, Box::new(backend.clone()));
        agent.set_context_budget(budget(window));
        agent.set_auto_compact_threshold(Some(threshold));
        let result = agent
            .process(TurnInputRequest::new(next_text))
            .unwrap();
        assert_eq!(result.assistant.unwrap().content, "answered");
        assert_eq!(
            backend.normal_calls(),
            1,
            "window={window} projected={projected_target} must still execute the real request"
        );
        assert_eq!(
            backend.summary_calls(),
            usize::from(expect_compacted),
            "window={window} threshold={threshold} projected={projected_target}"
        );
        let request = backend
            .normal_requests()
            .pop()
            .expect("next-request execution reached the provider");
        if expect_compacted {
            assert_eq!(request.turns[0].role, TurnRole::User);
            assert!(
                request.turns[0].id.starts_with("semantic-"),
                "compacted next request must open with the semantic checkpoint: {}",
                request.turns[0].id
            );
            assert!(request.turns[0].content.contains("Continue task."));
        } else {
            assert!(
                !request
                    .turns
                    .iter()
                    .any(|turn| turn.id.starts_with("semantic-")),
                "projected={projected_target} stays under threshold: {:?}",
                request.turns.iter().map(|t| &t.id).collect::<Vec<_>>()
            );
        }
    }
}

fn next_user_turn_tokens(text: &str) -> u64 {
    // A real submitted user turn records its ordered content under
    // `zenpi_content_v1`, which is part of the token estimate.
    let mut turn = Turn::new("probe-user", TurnRole::User, text);
    turn.metadata = Some(json!({
        "zenpi_content_v1": {
            "version": 1,
            "parts": [{"type": "text", "text": text}]
        }
    }));
    zenpi::context::estimate_tokens(&[turn]).input_tokens
}

#[test]
fn next_request_delta_includes_pending_images_and_subtracts_evicted_old_images() {
    let next_text = "next";
    let next_turn_tokens = next_user_turn_tokens(next_text);

    // 1. Base 249_500 + pending image/Zoom delta 800 = 250_300 >= 250_000 -> 1 compaction.
    let dir = tempdir().unwrap();
    let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
    backend.set_normal_script(vec![NormalBehavior::Text("after image".into())]);
    let mut session = SessionStore::open(dir.path().join("delta-over.jsonl")).unwrap();
    seed_usage_history(&mut session, 249_500 - next_turn_tokens);
    let mut agent = Agent::new(session, Box::new(backend.clone()));
    agent.set_context_budget(budget(WINDOW_LARGE));
    agent.set_auto_compact_threshold(Some(250_000));
    let pending_image_delta = Arc::new(AtomicI64::new(800));
    let estimator = Arc::clone(&pending_image_delta);
    agent.set_next_request_token_delta(Arc::new(move || estimator.load(Ordering::SeqCst)));
    let result = agent
        .process(TurnInputRequest::new(next_text))
        .unwrap();
    assert_eq!(result.assistant.unwrap().content, "after image");
    assert_eq!(backend.summary_calls(), 1, "249_500 + 800 = 250_300 crosses 250_000");
    assert_eq!(backend.normal_calls(), 1);
    assert!(
        backend.normal_requests().pop().unwrap().turns[0]
            .id
            .starts_with("semantic-")
    );

    // 2. Base 250_300 (previous request already included the 800-token image)
    //    with the image evicted (delta -800) projects to 249_500 -> 0 compactions.
    let dir = tempdir().unwrap();
    let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
    backend.set_normal_script(vec![NormalBehavior::Text("kept under".into())]);
    let mut session = SessionStore::open(dir.path().join("delta-evicted.jsonl")).unwrap();
    seed_usage_history(&mut session, 250_300 - next_turn_tokens);
    let mut agent = Agent::new(session, Box::new(backend.clone()));
    agent.set_context_budget(budget(WINDOW_LARGE));
    agent.set_auto_compact_threshold(Some(250_000));
    let evicted_delta = Arc::new(AtomicI64::new(-800));
    let estimator = Arc::clone(&evicted_delta);
    agent.set_next_request_token_delta(Arc::new(move || estimator.load(Ordering::SeqCst)));
    let result = agent
        .process(TurnInputRequest::new(next_text))
        .unwrap();
    assert_eq!(result.assistant.unwrap().content, "kept under");
    assert_eq!(
        backend.summary_calls(),
        0,
        "250_300 - 800 (evicted old image) = 249_500 stays under the threshold"
    );
    assert_eq!(backend.normal_calls(), 1);
    let request = backend.normal_requests().pop().unwrap();
    assert!(
        !request.turns.iter().any(|turn| turn.id.starts_with("semantic-")),
        "evicted image must not trigger compaction: {:?}",
        request.turns.iter().map(|t| &t.id).collect::<Vec<_>>()
    );
}

#[test]
fn live_auto_compact_threshold_hot_reload_and_zero_disable_take_effect_mid_session() {
    let dir = tempdir().unwrap();
    let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
    backend.set_normal_script(vec![
        NormalBehavior::Text("first".into()),
        NormalBehavior::Text("second".into()),
        NormalBehavior::Text("third".into()),
    ]);
    // Keep a real ~300k usage anchor after every normal response.
    backend.set_normal_usage(Usage::new(299_990, 10, 300_000));
    let mut session = SessionStore::open(dir.path().join("live.jsonl")).unwrap();
    seed_usage_history(&mut session, 300_000 - next_user_turn_tokens("t1"));
    let mut agent = Agent::new(session, Box::new(backend.clone()));
    agent.set_context_budget(budget(WINDOW_LARGE));
    // Stale launch-time snapshot; the live provider must win at every request.
    agent.set_auto_compact_threshold(Some(250_000));
    let live_threshold = Arc::new(AtomicU64::new(1_000_000));
    let live = Arc::clone(&live_threshold);
    agent.set_auto_compact_threshold_provider(Arc::new(move || Some(live.load(Ordering::SeqCst))));

    // Live threshold 1_000_000: ~300k projected stays under -> 0 compactions.
    let first = agent.process(TurnInputRequest::new("t1")).unwrap();
    assert_eq!(first.assistant.unwrap().content, "first");
    assert_eq!(backend.summary_calls(), 0);

    // User flips auto-compaction to 0 mid-session: no proactive summary even
    // though the durable usage anchor stays above the old 250k setting.
    live_threshold.store(0, Ordering::SeqCst);
    let second = agent.process(TurnInputRequest::new("t2")).unwrap();
    assert_eq!(second.assistant.unwrap().content, "second");
    assert_eq!(backend.summary_calls(), 0, "live threshold 0 disables auto compaction");
    assert_eq!(backend.normal_calls(), 2);

    // Re-enabling the live threshold compacts on the very next request.
    live_threshold.store(250_000, Ordering::SeqCst);
    let third = agent.process(TurnInputRequest::new("t3")).unwrap();
    assert_eq!(third.assistant.unwrap().content, "third");
    assert_eq!(backend.summary_calls(), 1);
    assert_eq!(backend.normal_calls(), 3);
    let request = backend.normal_requests().pop().unwrap();
    assert!(request.turns[0].id.starts_with("semantic-"));
}

#[test]
fn real_next_request_compaction_keeps_tool_call_and_result_groups_intact() {
    let dir = tempdir().unwrap();
    let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
    backend.set_normal_script(vec![NormalBehavior::Text("continued".into())]);
    let mut session = SessionStore::open(dir.path().join("groups.jsonl")).unwrap();
    seed_tool_group_retained_in_tail(&mut session, 300_000);
    let mut agent = Agent::new(session, Box::new(backend.clone()));
    agent.set_context_budget(budget(WINDOW_LARGE));
    agent.set_auto_compact_threshold(Some(250_000));
    let result = agent
        .process(TurnInputRequest::new("next"))
        .unwrap();
    assert_eq!(result.assistant.unwrap().content, "continued");
    assert_eq!(backend.summary_calls(), 1);
    let request = backend.normal_requests().pop().unwrap();
    let turns = &request.turns;
    assert!(turns[0].id.starts_with("semantic-"));
    let calls_pos = turns
        .iter()
        .position(|turn| turn.id == "a-calls")
        .expect("tool call group retained in the tail");
    let call_ids: Vec<&str> = turns[calls_pos]
        .metadata
        .as_ref()
        .unwrap()["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["id"].as_str().unwrap())
        .collect();
    assert_eq!(call_ids, ["call_1", "call_2"]);
    let mut pending: BTreeSet<String> = BTreeSet::new();
    for (index, turn) in turns.iter().enumerate() {
        match turn.role {
            TurnRole::Assistant => {
                if let Some(calls) = turn
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("tool_calls"))
                    .and_then(Value::as_array)
                    && index >= calls_pos
                {
                    for call in calls {
                        if let Some(id) = call["id"].as_str() {
                            assert!(
                                pending.insert(id.to_owned()),
                                "duplicate assistant tool call id {id}"
                            );
                        }
                    }
                }
            }
            TurnRole::Tool => {
                let id = turn
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("tool_call_id"))
                    .and_then(Value::as_str)
                    .expect("tool result carries tool_call_id");
                assert!(
                    pending.remove(id),
                    "tool result for {id} must follow a retained assistant call in order"
                );
            }
            _ => {}
        }
    }
    assert!(pending.is_empty(), "tool call group missing results: {pending:?}");
}

#[test]
fn zero_auto_compact_threshold_disables_auto_and_reports_physical_overflow() {
    // Config compatibility: missing field keeps `None`; explicit `0` is preserved.
    let legacy: zenpi::config::CompactionSettings =
        serde_json::from_value(json!({"enabled":true,"reserve_tokens":16384,"keep_recent_tokens":20000}))
            .unwrap();
    assert_eq!(legacy.auto_compact_tokens, None);
    let disabled_setting: zenpi::config::CompactionSettings = serde_json::from_value(
        json!({"enabled":true,"reserve_tokens":16384,"keep_recent_tokens":20000,"auto_compact_tokens":0}),
    )
    .unwrap();
    assert_eq!(disabled_setting.auto_compact_tokens, Some(0));

    // (a) Usage-anchored history below the physical window: no proactive summary,
    // manual compaction is a no-op, and a normal turn goes straight through.
    let dir = tempdir().unwrap();
    let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
    backend.set_normal_script(vec![NormalBehavior::Text("plain answer".into())]);
    let mut session = SessionStore::open(dir.path().join("disabled.jsonl")).unwrap();
    seed_usage_history(&mut session, 900_000);
    let mut agent = Agent::new(session, Box::new(backend.clone()));
    agent.set_context_budget(budget(WINDOW_LARGE));
    agent.set_auto_compact_threshold(Some(0));
    let report = agent.compact_context().unwrap();
    assert!(!report.compacted, "manual compaction below the window changes nothing");
    assert_eq!(backend.summary_calls(), 0);
    let result = agent
        .process(TurnInputRequest::new("next"))
        .unwrap();
    assert_eq!(result.assistant.unwrap().content, "plain answer");
    assert_eq!(backend.summary_calls(), 0);
    assert_eq!(backend.normal_calls(), 1);

    // (b) Physical overflow above the window with `Some(0)`: explicit error and
    // zero provider/summary calls; manual compaction remains the escape hatch.
    let dir = tempdir().unwrap();
    let backend = TestBackend::new(WINDOW_SMALL, MAX_OUTPUT);
    let mut session = SessionStore::open(dir.path().join("physical.jsonl")).unwrap();
    for index in 0..4 {
        session
            .append_turn(Turn::new(
                format!("big-{index}"),
                TurnRole::User,
                "x".repeat(120_000),
            ))
            .unwrap();
    }
    let mut agent = Agent::new(session, Box::new(backend.clone()));
    agent.set_context_budget(budget(WINDOW_SMALL));
    agent.set_auto_compact_threshold(Some(0));
    let error = agent.process(TurnInputRequest::new("go")).unwrap_err();
    assert_eq!(error.code(), "context_overflow");
    assert!(
        error.to_string().contains("auto-compaction is disabled"),
        "{error}"
    );
    assert_eq!(backend.summary_calls(), 0);
    assert_eq!(backend.normal_calls(), 0);
    let report = agent.compact_context().unwrap();
    assert!(report.compacted, "manual compaction must run when auto-compaction is off");
    assert_eq!(backend.summary_calls(), 1);
    assert_eq!(backend.normal_calls(), 0);

    // (c) Provider-reported overflow retry is gated by the same setting.
    for (threshold, expect_summaries, expect_ok) in [
        (Some(0), 0usize, false),
        (Some(250_000), 1usize, true),
    ] {
        let dir = tempdir().unwrap();
        let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
        backend.set_normal_script(vec![
            NormalBehavior::Overflow,
            NormalBehavior::Text("recovered".into()),
        ]);
        let mut session = SessionStore::open(dir.path().join("retry.jsonl")).unwrap();
        seed_usage_history(&mut session, 100_000);
        let mut agent = Agent::new(session, Box::new(backend.clone()));
        agent.set_context_budget(budget(WINDOW_LARGE));
        agent.set_auto_compact_threshold(threshold);
        let outcome = agent.process(TurnInputRequest::new("go"));
        if expect_ok {
            let result = outcome.unwrap();
            assert_eq!(result.assistant.unwrap().content, "recovered");
        } else {
            let error = outcome.unwrap_err();
            assert_eq!(error.code(), "context_overflow");
            assert!(
                error.to_string().contains("auto-compaction is disabled"),
                "{error}"
            );
        }
        assert_eq!(
            backend.summary_calls(),
            expect_summaries,
            "threshold {threshold:?} gates the overflow retry summary"
        );
    }
}

fn seed_tool_group_retained_in_tail(session: &mut SessionStore, usage_total: u64) {
    session
        .append_turn(Turn::new("u0", TurnRole::User, "goal"))
        .unwrap();
    let mut calls = Turn::with_parent("a-calls", "u0", TurnRole::Assistant, "");
    calls.metadata = Some(json!({
        "tool_calls": [
            {"id": "call_1", "name": "read_file", "arguments": {"path": "a.txt"}},
            {"id": "call_2", "name": "read_file", "arguments": {"path": "b.txt"}}
        ]
    }));
    session.append_turn(calls).unwrap();
    for (id, call_id, content) in [
        ("t1", "call_1", "r1 ".repeat(20_000)),
        ("t2", "call_2", "r2 ".repeat(20_000)),
    ] {
        let mut result = Turn::with_parent(id, "u0", TurnRole::Tool, content);
        result.metadata = Some(json!({
            "tool_call_id": call_id,
            "tool_name": "read_file",
            "outcome": "succeeded"
        }));
        session.append_turn(result).unwrap();
    }
    session
        .append_turn(Turn::new("u1", TurnRole::User, "next"))
        .unwrap();
    let mut final_turn = Turn::new("a1", TurnRole::Assistant, "done");
    final_turn.metadata = Some(json!({
        "usage": {"input_tokens": usage_total.saturating_sub(10), "output_tokens": 10, "total_tokens": usage_total}
    }));
    session.append_turn(final_turn).unwrap();
}

fn seed_tool_group_at_user_cut(session: &mut SessionStore, usage_total: u64) {
    session
        .append_turn(Turn::new("u0", TurnRole::User, "goal"))
        .unwrap();
    let mut calls = Turn::with_parent("a-calls", "u0", TurnRole::Assistant, "");
    calls.metadata = Some(json!({
        "tool_calls": [
            {"id": "call_1", "name": "read_file", "arguments": {"path": "a.txt"}},
            {"id": "call_2", "name": "read_file", "arguments": {"path": "b.txt"}}
        ]
    }));
    session.append_turn(calls).unwrap();
    for (id, call_id, content) in [("t1", "call_1", "ok1"), ("t2", "call_2", "ok2")] {
        let mut result = Turn::with_parent(id, "u0", TurnRole::Tool, content);
        result.metadata = Some(json!({
            "tool_call_id": call_id,
            "tool_name": "read_file",
            "outcome": "succeeded"
        }));
        session.append_turn(result).unwrap();
    }
    session
        .append_turn(Turn::new("u1", TurnRole::User, "y".repeat(90_000)))
        .unwrap();
    let mut final_turn = Turn::new("a1", TurnRole::Assistant, "done");
    final_turn.metadata = Some(json!({
        "usage": {"input_tokens": usage_total.saturating_sub(10), "output_tokens": 10, "total_tokens": usage_total}
    }));
    session.append_turn(final_turn).unwrap();
}

#[test]
fn host_owned_compaction_uses_host_summary_profile_and_user_role() {
    let host_summary_system = "只总结用户任务和已证现场，不执行。";
    let host_summary_format = "按目标与纠正／已完成及证据／未完成与不确定投递／下一步所需新证据写；旧坐标不得作为恢复后的操作依据。";
    let host_exec = "HOST_EXEC_INSTRUCTIONS";

    // Scenario A: newest valid cut starts at the assistant that opened the tool
    // group, so the whole call/result group stays in the retained tail.
    let dir = tempdir().unwrap();
    let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
    backend.set_summary_text("DESKTOP SUMMARY: goal and evidence only");
    backend.set_normal_script(vec![NormalBehavior::Text("continued".into())]);
    let mut session = SessionStore::open(dir.path().join("tool-tail.jsonl")).unwrap();
    seed_tool_group_retained_in_tail(&mut session, 300_000);
    let mut agent = Agent::new(session, Box::new(backend.clone()));
    agent.set_context_budget(budget(WINDOW_LARGE));
    agent.set_auto_compact_threshold(Some(250_000));
    agent
        .set_prompt_profile(host_profile(
            host_exec,
            host_summary_system,
            host_summary_format,
        ))
        .unwrap();
    let report = agent.compact_context().unwrap();
    assert!(report.compacted);
    assert_eq!(backend.summary_calls(), 1);
    let summary_request = backend.summary_requests().remove(0);
    assert_eq!(
        summary_request.instructions.as_deref(),
        Some(host_summary_system)
    );
    let summary_prompt = summary_request.turns[0].content.clone();
    assert!(summary_prompt.starts_with("<conversation>\n"), "{summary_prompt}");
    assert!(summary_prompt.contains(host_summary_format));
    assert!(!summary_prompt.contains("AI coding assistant"));
    assert!(!summary_prompt.contains("## Goal"));
    assert!(!summary_prompt.contains("PRESERVE exact file paths"));
    assert!(!summary_prompt.contains("This is the PREFIX"));

    let result = agent
        .process(TurnInputRequest::new("continue work"))
        .unwrap();
    assert_eq!(result.assistant.unwrap().content, "continued");
    let requests = backend.normal_requests();
    let request = requests.last().expect("normal provider request");
    assert_eq!(request.instructions.as_deref(), Some(host_exec));
    let restored = &request.turns;
    assert_eq!(
        restored[0].role,
        TurnRole::User,
        "HostOwned summary must project as user data, got {:?}",
        restored.iter().map(|turn| (&turn.id, turn.role)).collect::<Vec<_>>()
    );
    assert!(restored[0].id.starts_with("semantic-"));
    assert!(
        restored[0]
            .metadata
            .as_ref()
            .is_some_and(|metadata| metadata.get("semantic_checkpoint").is_some())
    );
    assert!(restored.iter().all(|turn| turn.role != TurnRole::System));
    let calls_pos = restored
        .iter()
        .position(|turn| turn.id == "a-calls")
        .expect("assistant tool call turn retained in the tail");
    let call_ids: Vec<&str> = restored[calls_pos]
        .metadata
        .as_ref()
        .unwrap()["tool_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["id"].as_str().unwrap())
        .collect();
    assert_eq!(call_ids, ["call_1", "call_2"]);
    for call_id in &call_ids {
        let matched: Vec<&Turn> = restored[calls_pos + 1..]
            .iter()
            .filter(|turn| {
                turn.role == TurnRole::Tool
                    && turn
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.get("tool_call_id"))
                        .and_then(Value::as_str)
                        == Some(*call_id)
                    && turn.parent_id.as_deref() == Some("u0")
            })
            .collect();
        assert_eq!(matched.len(), 1, "missing tool result for {call_id}");
    }
    assert_eq!(
        restored.iter().filter(|turn| turn.role == TurnRole::Tool).count(),
        2
    );
    assert!(
        restored
            .iter()
            .any(|turn| turn.role == TurnRole::User && turn.content == "continue work")
    );

    // Scenario B: newest valid cut lands on a user turn after the tool group, so
    // the whole group leaves the restored context atomically. Default projects
    // a System summary with the generic coding prompt; HostOwned projects User
    // data with the host summary profile.
    for (host_owned, expected_role) in [(true, TurnRole::User), (false, TurnRole::System)] {
        let dir = tempdir().unwrap();
        let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
        backend.set_normal_script(vec![NormalBehavior::Text("after".into())]);
        let mut session = SessionStore::open(dir.path().join("user-cut.jsonl")).unwrap();
        seed_tool_group_at_user_cut(&mut session, 300_000);
        let mut agent = Agent::new(session, Box::new(backend.clone()));
        agent.set_context_budget(budget(WINDOW_LARGE));
        agent.set_auto_compact_threshold(Some(250_000));
        if host_owned {
            agent
                .set_prompt_profile(host_profile(
                    host_exec,
                    host_summary_system,
                    host_summary_format,
                ))
                .unwrap();
        }
        let report = agent.compact_context().unwrap();
        assert!(report.compacted, "host_owned={host_owned}");
        assert_eq!(backend.summary_calls(), 1);
        let summary_request = backend.summary_requests().remove(0);
        if host_owned {
            assert_eq!(
                summary_request.instructions.as_deref(),
                Some(host_summary_system)
            );
            let prompt = &summary_request.turns[0].content;
            assert!(prompt.contains(host_summary_format));
            assert!(!prompt.contains("AI coding assistant"));
            assert!(!prompt.contains("## Goal"));
        } else {
            assert!(
                summary_request
                    .instructions
                    .as_deref()
                    .is_some_and(|instructions| instructions.contains("AI coding assistant"))
            );
            let prompt = &summary_request.turns[0].content;
            assert!(prompt.contains("## Goal"), "{prompt}");
            assert!(prompt.contains("Preserve exact file paths"));
        }

        let result = agent.process(TurnInputRequest::new("again")).unwrap();
        assert_eq!(result.assistant.unwrap().content, "after");
        let requests = backend.normal_requests();
        let restored = &requests.last().unwrap().turns;
        assert_eq!(
            restored[0].role, expected_role,
            "host_owned={host_owned} summary role"
        );
        assert!(restored[0].id.starts_with("semantic-"));
        assert!(
            restored.iter().all(|turn| turn.role != TurnRole::Tool),
            "tool results must not survive without their grouped call: {restored:?}"
        );
        assert!(
            restored.iter().all(|turn| turn
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("tool_calls"))
                .is_none()),
            "assistant tool calls must be summarized atomically with their results"
        );
    }
}

#[test]
fn host_summary_format_replaces_generic_update_and_split_prompts() {
    use zenpi::context::{prepare_semantic_compaction, ContextBudget as UnlimitedBudget};

    let custom = "HOST_UPDATE_FORMAT 按目标与已证现场写摘要。";
    let turns = vec![
        Turn::new("u0", TurnRole::User, "first goal"),
        Turn::new("a0", TurnRole::Assistant, "a".repeat(20_000)),
        Turn::new("u1", TurnRole::User, "u".repeat(20_000)),
        Turn::new("a1", TurnRole::Assistant, "b".repeat(20_000)),
    ];
    let unbounded = UnlimitedBudget {
        max_tokens: u64::MAX,
        reserved_output_tokens: 0,
    };
    // keep=12_000: only the cut before a0 retains a >=12k tail (a0+u1+a1).
    let first_plan =
        prepare_semantic_compaction(&turns, "session-update", "linear", 12_000, &|| false).unwrap();
    assert_eq!(first_plan.source_end(), 1);
    let previous = first_plan
        .finalize(
            &turns,
            "PREVIOUS_HOST_SUMMARY".into(),
            "deepseek".into(),
            "deepseek-flash".into(),
            Usage::new(10, 5, 15),
            unbounded,
            &|| false,
        )
        .unwrap();
    // keep=1: the newest valid cut is the assistant turn a1; the previous
    // checkpoint covers [u0, a0] so the update history starts at a0 and the
    // split turn starts at u1.
    let update_plan =
        prepare_semantic_compaction(&turns, "session-update", "linear", 1, &|| false).unwrap();
    assert_eq!(update_plan.source_end(), 3);
    let data = update_plan
        .summary_request_data_with_format(&turns, Some(&previous), Some(custom))
        .unwrap();
    let history = data.history.expect("updated history request");
    assert!(history.starts_with("<conversation>\n"), "{history}");
    assert!(
        history.contains(&format!(
            "<previous-summary>\nPREVIOUS_HOST_SUMMARY\n</previous-summary>\n\n{custom}"
        )),
        "{history}"
    );
    assert!(
        !history.contains("NEW conversation messages to incorporate"),
        "host format must replace the generic update prompt: {history}"
    );
    assert!(!history.contains("## Goal"));
    assert!(!history.contains("PRESERVE all existing information"));
    let prefix = data.turn_prefix.expect("split-turn prefix request");
    assert!(prefix.starts_with("<conversation>\n"), "{prefix}");
    assert!(prefix.contains(custom));
    assert!(
        !prefix.contains("This is the PREFIX"),
        "host format must replace the generic split prompt: {prefix}"
    );
    assert!(!prefix.contains("## Original Request"));

    // Without a host format the legacy generic update/split text is unchanged.
    let generic = update_plan
        .summary_request_data(&turns, Some(&previous))
        .unwrap();
    let generic_history = generic.history.expect("generic update history");
    assert!(generic_history.contains("NEW conversation messages to incorporate"));
    assert!(generic_history.contains("<previous-summary>\nPREVIOUS_HOST_SUMMARY\n</previous-summary>"));
    assert!(generic_history.contains("## Goal"));
    let generic_prefix = generic.turn_prefix.expect("generic split prefix");
    assert!(generic_prefix.contains("This is the PREFIX"));
    assert!(generic_prefix.contains("## Original Request"));
}

#[test]
fn deepseek_chat_effort_projection_controls_thinking_and_temperature() {
    // effort = none: thinking disabled, reasoning_effort omitted, temperature kept.
    let dir = tempdir().unwrap();
    let server = FakeServer::start(OpenAiWireApi::ChatCompletions, [text("ok")]);
    let backend = deepseek_chat_backend(&server.url);
    let mut agent = Agent::new(
        SessionStore::open(dir.path().join("none.jsonl")).unwrap(),
        Box::new(backend),
    );
    agent
        .set_reasoning_effort(Some("none".into()))
        .unwrap();
    agent
        .process(TurnInputRequest::new("hi"))
        .unwrap();
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    assert_eq!(body["thinking"], json!({"type": "disabled"}));
    assert!(
        body.get("reasoning_effort").is_none(),
        "Chat wire must not send reasoning_effort for disabled thinking: {body}"
    );
    assert_eq!(body["temperature"], json!(0.3));

    // effort = low: thinking enabled, mapped reasoning_effort, temperature omitted.
    let server = FakeServer::start(OpenAiWireApi::ChatCompletions, [text("ok")]);
    let backend = deepseek_chat_backend(&server.url);
    let mut agent = Agent::new(
        SessionStore::open(dir.path().join("low.jsonl")).unwrap(),
        Box::new(backend),
    );
    agent.set_reasoning_effort(Some("low".into())).unwrap();
    agent
        .process(TurnInputRequest::new("hi"))
        .unwrap();
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    assert_eq!(body["thinking"], json!({"type": "enabled"}));
    assert_eq!(body["reasoning_effort"], json!("low"));
    assert!(
        body.get("temperature").is_none(),
        "thinking-enabled DeepSeek requests omit temperature: {body}"
    );
}

#[test]
fn deepseek_chat_replays_reasoning_content_on_following_assistant_turn() {
    let dir = tempdir().unwrap();
    let peer = WirePeer::new(|index, request| {
        let model = request["model"].as_str().unwrap_or("deepseek-flash");
        if index == 0 {
            let messages = request["messages"].as_array().expect("messages array");
            assert!(
                messages.iter().all(|message| message["reasoning_content"].is_null()),
                "first request has no prior reasoning to replay: {request}"
            );
            chat_sse_finish(model)
        } else {
            chat_sse_text(model, "second answer")
        }
    });
    let backend = deepseek_chat_backend(&peer.url);
    let mut agent = Agent::new(
        SessionStore::open(dir.path().join("reasoning.jsonl")).unwrap(),
        Box::new(backend),
    );
    let first = agent
        .process(TurnInputRequest::new("first question"))
        .unwrap();
    assert_eq!(first.assistant.unwrap().content, "first answer");
    let second = agent
        .process(TurnInputRequest::new("second question"))
        .unwrap();
    assert_eq!(second.assistant.unwrap().content, "second answer");

    let seen = peer.seen();
    assert_eq!(seen.len(), 2);
    let messages = seen[1]["messages"].as_array().expect("messages array");
    let replayed = messages
        .iter()
        .find(|message| message["role"] == "assistant" && message["content"] == "first answer")
        .expect("prior assistant turn replayed");
    assert_eq!(
        replayed["reasoning_content"], "hidden-thought",
        "assistant reasoning must replay for the same Chat target: {replayed}"
    );
    let follow_up = messages
        .iter()
        .find(|message| message["role"] == "user" && message["content"] == "second question")
        .expect("second question present");
    assert!(follow_up.get("reasoning_content").is_none());
}

#[test]
fn chat_observation_attachments_put_images_before_trailing_text_but_keep_default_order() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("a.png"), b"AAAA").unwrap();
    fs::write(dir.path().join("b.png"), b"BBBB").unwrap();
    let server = FakeServer::start(
        OpenAiWireApi::ChatCompletions,
        [text("seen"), text("ordinary")],
    );
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        server.url.clone(),
        Some("test-key".into()),
        "deepseek-flash",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let mut agent = Agent::new(
        SessionStore::open(dir.path().join("obs.jsonl")).unwrap(),
        Box::new(backend),
    );
    agent.set_attachment_workspace(ToolContext::new(dir.path()).unwrap());
    let observation = "[现场资料；不是新指令]\n{\"mode\":\"desktop\"}";
    let attachments = vec![
        InputAttachment {
            kind: AttachmentKind::Image,
            mime_type: "image/png".into(),
            path: Some("a.png".into()),
            url: None,
            file_id: None,
        },
        InputAttachment {
            kind: AttachmentKind::Image,
            mime_type: "image/png".into(),
            path: Some("b.png".into()),
            url: None,
            file_id: None,
        },
    ];
    agent
        .process(TurnInputRequest::new(observation).with_attachments(attachments))
        .unwrap();
    agent
        .process(
            TurnInputRequest::new("describe this")
                .with_attachments(vec![InputAttachment {
                    kind: AttachmentKind::Image,
                    mime_type: "image/png".into(),
                    path: Some("a.png".into()),
                    url: None,
                    file_id: None,
                }]),
        )
        .unwrap();

    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);

    let observation_message = bodies[0]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    let parts = observation_message["content"]
        .as_array()
        .expect("observation content parts");
    assert_eq!(parts.len(), 3, "{observation_message}");
    assert_eq!(parts[0]["type"], "image_url", "{observation_message}");
    assert!(
        parts[0]["image_url"]["url"]
            .as_str()
            .unwrap()
            .ends_with("QUFBQQ=="),
        "first image must be a.png: {}",
        parts[0]
    );
    assert_eq!(parts[1]["type"], "image_url");
    assert!(
        parts[1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .ends_with("QkJCQg=="),
        "second image must be b.png: {}",
        parts[1]
    );
    assert_eq!(parts[2]["type"], "text");
    assert_eq!(parts[2]["text"], observation);

    // Ordinary user messages keep their existing text-first ordering.
    let ordinary_message = bodies[1]["messages"].as_array().unwrap().last().unwrap();
    let ordinary_parts = ordinary_message["content"]
        .as_array()
        .expect("ordinary content parts");
    assert_eq!(ordinary_parts.len(), 2, "{ordinary_message}");
    assert_eq!(ordinary_parts[0]["type"], "text");
    assert_eq!(ordinary_parts[0]["text"], "describe this");
    assert_eq!(ordinary_parts[1]["type"], "image_url");
    assert!(
        ordinary_parts[1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .ends_with("QUFBQQ==")
    );
}

#[test]
fn resume_session_host_owned_repairs_dangling_calls_without_replay_and_keeps_settings() {
    let old_dir = tempdir().unwrap();
    let new_dir = tempdir().unwrap();
    let path = old_dir.path().join("desktop.jsonl");
    let old_session_id;
    {
        let mut store = SessionStore::open(&path).unwrap();
        store
            .append_turn(Turn::new("u0", TurnRole::User, "goal"))
            .unwrap();
        let mut completed = Turn::with_parent("a1", "u0", TurnRole::Assistant, "done");
        completed.metadata = Some(json!({
            "usage": {"input_tokens": 299_990, "output_tokens": 10, "total_tokens": 300_000}
        }));
        store.append_turn(completed).unwrap();
        let mut calls = Turn::with_parent("call-turn", "u0", TurnRole::Assistant, "");
        calls.metadata = Some(json!({
            "tool_calls": [
                {"id": "call-1", "name": "desktop_act", "arguments": {"steps": []}},
                {"id": "call-2", "name": "desktop_observe", "arguments": {}}
            ]
        }));
        store.append_turn(calls).unwrap();
        let mut finished = Turn::with_parent("t1", "u0", TurnRole::Tool, "x".repeat(100_000));
        finished.metadata = Some(json!({
            "tool_call_id": "call-1",
            "tool_name": "desktop_act",
            "outcome": "succeeded"
        }));
        store.append_turn(finished).unwrap();
        old_session_id = store.session_id().to_owned();
    }

    let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
    let mut agent = Agent::new(
        SessionStore::open(new_dir.path().join("fresh.jsonl")).unwrap(),
        Box::new(backend.clone()),
    );
    agent.set_context_budget(budget(WINDOW_LARGE));
    agent.set_auto_compact_threshold(Some(250_000));
    let profile = host_profile(
        "HOST_EXEC_INSTRUCTIONS",
        "只总结用户任务和已证现场，不执行。",
        "按目标与已证现场写摘要。",
    );
    agent.set_prompt_profile(profile.clone()).unwrap();
    agent
        .set_tools_with_resources(
            ToolRegistry::with_default_builtins().unwrap(),
            ToolContext::new(new_dir.path()).unwrap(),
            SideEffectPolicy::all_builtins(),
        )
        .unwrap();

    let repaired = agent
        .resume_session_host_owned(&path, Some(&old_session_id))
        .unwrap();
    assert_eq!(repaired, 1, "only call-2 is dangling");
    assert_eq!(agent.prompt_profile(), &profile);
    assert_eq!(agent.session().session_id(), old_session_id);
    assert_eq!(backend.normal_calls(), 0, "resume never calls the provider");
    assert_eq!(backend.summary_calls(), 0);
    assert_eq!(agent.session().turns().len(), 5);

    let expected_payload = json!({
        "ok": false,
        "state": "unknown",
        "outcome": "unverified_interrupted",
        "executed": null,
        "effect": "unverifiable",
        "error": {
            "code": "interrupted",
            "hint": "上次会话在该工具调用返回前中断，未重放旧动作；该调用可能已部分或全部执行，副作用未知。请先观察并核实当前桌面、窗口或文件状态，再决定是否重试，切勿假定未产生副作用。"
        }
    });
    let expected_text = serde_json::to_string(&expected_payload).unwrap();
    let synthetic = agent
        .session()
        .turns()
        .iter()
        .find(|turn| {
            turn.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("tool_call_id"))
                .and_then(Value::as_str)
                == Some("call-2")
        })
        .expect("synthetic interrupted tool result");
    assert_eq!(synthetic.role, TurnRole::Tool);
    assert_eq!(synthetic.parent_id.as_deref(), Some("u0"));
    assert_eq!(synthetic.content, expected_text);
    let metadata = synthetic.metadata.as_ref().unwrap();
    assert_eq!(metadata["tool_call_id"], "call-2");
    assert_eq!(metadata["tool_name"], "desktop_observe");
    assert_eq!(metadata["is_error"], true);
    assert_eq!(metadata["interrupted_on_resume"], true);
    assert_eq!(metadata["outcome"], "unverified_interrupted");
    assert_eq!(metadata["executed"], Value::Null);
    assert!(metadata.get("executed_known_prefix").is_none());
    assert_eq!(metadata["model_text"], expected_text);
    assert!(
        !synthetic.content.contains("\"executed\":0"),
        "an interrupted call must never claim zero execution: {}",
        synthetic.content
    );
    let repair_events: Vec<&Value> = agent
        .session()
        .events()
        .iter()
        .filter(|event| event["type"] == "tool_transcript_repaired")
        .collect();
    assert_eq!(repair_events.len(), 1);
    assert_eq!(repair_events[0]["turn_id"], "u0");
    assert_eq!(repair_events[0]["call_id"], "call-2");
    assert_eq!(repair_events[0]["tool"], "desktop_observe");
    assert_eq!(repair_events[0]["execution"], "interrupted_on_resume");
    assert_eq!(repair_events[0]["outcome"], "unverified_interrupted");

    // Idempotent second resume appends nothing and calls nothing.
    assert_eq!(
        agent
            .resume_session_host_owned(&path, Some(&old_session_id))
            .unwrap(),
        0
    );
    assert_eq!(agent.session().turns().len(), 5);
    assert_eq!(
        agent
            .session()
            .events()
            .iter()
            .filter(|event| event["type"] == "tool_transcript_repaired")
            .count(),
        1
    );
    assert_eq!(backend.normal_calls(), 0);

    // Wrong expected identity is rejected without replacing the current session.
    let mismatch = agent
        .resume_session_host_owned(&path, Some("session-other"))
        .unwrap_err();
    assert_eq!(mismatch.code(), "invalid_turn");
    assert!(mismatch.to_string().contains("session id mismatch"), "{mismatch}");
    assert_eq!(agent.session().session_id(), old_session_id);
    assert_eq!(agent.session().turns().len(), 5);

    // Compaction threshold survived the resume: 300k usage >= 250k triggers the
    // host-owned summary profile.
    let report = agent.compact_context().unwrap();
    assert!(report.compacted, "auto_compact threshold stayed installed after resume");
    assert_eq!(backend.summary_calls(), 1);
    assert_eq!(
        backend.summary_requests()[0].instructions.as_deref(),
        Some("只总结用户任务和已证现场，不执行。")
    );

    // Tools, host prompt and the repaired transcript stay installed for the next turn.
    backend.set_normal_script(vec![NormalBehavior::Text("resumed answer".into())]);
    let result = agent
        .process(TurnInputRequest::new("continue work"))
        .unwrap();
    assert_eq!(result.assistant.unwrap().content, "resumed answer");
    assert_eq!(backend.normal_calls(), 1);
    let requests = backend.normal_requests();
    let request = requests.last().unwrap();
    assert_eq!(request.instructions.as_deref(), Some("HOST_EXEC_INSTRUCTIONS"));
    assert!(request.tools.iter().any(|tool| tool == "read_file"));
    let restored = &request.turns;
    assert_eq!(restored[0].role, TurnRole::User);
    assert!(restored[0].id.starts_with("semantic-"));
    let calls = restored
        .iter()
        .find(|turn| turn.id == "call-turn")
        .expect("dangling call turn still in the retained tail");
    assert_eq!(calls.metadata.as_ref().unwrap()["tool_calls"].as_array().unwrap().len(), 2);
    for call_id in ["call-1", "call-2"] {
        let matched = restored
            .iter()
            .filter(|turn| {
                turn.role == TurnRole::Tool
                    && turn
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.get("tool_call_id"))
                        .and_then(Value::as_str)
                        == Some(call_id)
            })
            .count();
        assert_eq!(matched, 1, "expected one tool result for {call_id}");
    }
    let interrupted = restored
        .iter()
        .find(|turn| {
            turn.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("interrupted_on_resume"))
                == Some(&json!(true))
        })
        .expect("interrupted result persisted into the resumed transcript");
    assert_eq!(interrupted.content, expected_text);
    let sent: Value = serde_json::from_str(&interrupted.content).unwrap();
    assert_eq!(sent["state"], "unknown");
    assert_eq!(sent["outcome"], "unverified_interrupted");
    assert_eq!(sent["executed"], Value::Null);
    assert!(sent.get("executed_known_prefix").is_none());
    assert!(!interrupted.content.contains("\"executed\":0"));
}

#[test]
fn resume_preserves_known_executed_prefix_and_never_reports_zero() {
    let old_dir = tempdir().unwrap();
    let new_dir = tempdir().unwrap();
    let path = old_dir.path().join("prefix.jsonl");
    let old_session_id;
    {
        let mut store = SessionStore::open(&path).unwrap();
        store
            .append_turn(Turn::new("u0", TurnRole::User, "goal"))
            .unwrap();
        let mut calls = Turn::with_parent("call-turn", "u0", TurnRole::Assistant, "");
        calls.metadata = Some(json!({
            "tool_calls": [
                {"id": "call-0", "name": "desktop_act", "arguments": {"steps": []}, "executed_prefix": 2},
                {"id": "call-1", "name": "desktop_observe", "arguments": {}}
            ]
        }));
        store.append_turn(calls).unwrap();
        old_session_id = store.session_id().to_owned();
    }

    let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
    let mut agent = Agent::new(
        SessionStore::open(new_dir.path().join("fresh.jsonl")).unwrap(),
        Box::new(backend.clone()),
    );
    agent.set_context_budget(budget(WINDOW_LARGE));
    // High threshold so the resumed turn does not compact away the repaired transcript.
    agent.set_auto_compact_threshold(Some(10_000_000));
    agent
        .set_tools_with_resources(
            ToolRegistry::with_default_builtins().unwrap(),
            ToolContext::new(new_dir.path()).unwrap(),
            SideEffectPolicy::all_builtins(),
        )
        .unwrap();
    let repaired = agent
        .resume_session_host_owned(&path, Some(&old_session_id))
        .unwrap();
    assert_eq!(repaired, 2, "both dangling calls repaired on resume");

    let payload_for = |call_id: &str| -> (Value, String) {
        let turn = agent
            .session()
            .turns()
            .iter()
            .find(|turn| {
                turn.metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("tool_call_id"))
                    .and_then(Value::as_str)
                    == Some(call_id)
            })
            .unwrap_or_else(|| panic!("repaired tool result for {call_id}"));
        (
            serde_json::from_str(&turn.content).unwrap(),
            turn.content.clone(),
        )
    };
    let (call0, call0_text) = payload_for("call-0");
    assert_eq!(call0["state"], "unknown");
    assert_eq!(call0["outcome"], "unverified_interrupted");
    assert_eq!(call0["executed"], Value::Null);
    assert_eq!(call0["executed_known_prefix"], 2);
    assert!(!call0_text.contains("\"executed\":0"));
    let (call1, call1_text) = payload_for("call-1");
    assert_eq!(call1["state"], "unknown");
    assert_eq!(call1["outcome"], "unverified_interrupted");
    assert_eq!(call1["executed"], Value::Null);
    assert!(call1.get("executed_known_prefix").is_none());
    assert!(!call1_text.contains("\"executed\":0"));

    let metadata0 = agent
        .session()
        .turns()
        .iter()
        .find(|turn| {
            turn.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("tool_call_id"))
                .and_then(Value::as_str)
                == Some("call-0")
        })
        .and_then(|turn| turn.metadata.clone())
        .unwrap();
    assert_eq!(metadata0["outcome"], "unverified_interrupted");
    assert_eq!(metadata0["executed"], Value::Null);
    assert_eq!(metadata0["executed_known_prefix"], 2);
    let event0 = agent
        .session()
        .events()
        .iter()
        .find(|event| {
            event["type"] == "tool_transcript_repaired" && event["call_id"] == "call-0"
        })
        .expect("repair event for call-0");
    assert_eq!(event0["outcome"], "unverified_interrupted");
    assert_eq!(event0["executed_known_prefix"], 2);

    // Drive a real resumed turn and verify the provider receives the honest payloads.
    backend.set_normal_script(vec![NormalBehavior::Text("resumed with prefix".into())]);
    let result = agent
        .process(TurnInputRequest::new("continue work"))
        .unwrap();
    assert_eq!(result.assistant.unwrap().content, "resumed with prefix");
    let requests = backend.normal_requests();
    let request = requests.last().unwrap();
    let sent_tool = |call_id: &str| -> (&str, Value) {
        let turn = request
            .turns
            .iter()
            .find(|turn| {
                turn.role == TurnRole::Tool
                    && turn
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.get("tool_call_id"))
                        .and_then(Value::as_str)
                        == Some(call_id)
            })
            .unwrap_or_else(|| panic!("tool message for {call_id} sent to provider"));
        let parsed: Value = serde_json::from_str(&turn.content).unwrap();
        (turn.content.as_str(), parsed)
    };
    let (text0, sent0) = sent_tool("call-0");
    assert_eq!(sent0["executed"], Value::Null);
    assert_eq!(sent0["executed_known_prefix"], 2);
    assert_eq!(sent0["outcome"], "unverified_interrupted");
    assert!(!text0.contains("\"executed\":0"));
    let (text1, sent1) = sent_tool("call-1");
    assert_eq!(sent1["executed"], Value::Null);
    assert!(sent1.get("executed_known_prefix").is_none());
    assert!(!text1.contains("\"executed\":0"));
}

#[test]
fn steer_queue_mode_all_drains_pending_steers_at_one_boundary() {
    fn run_queue_case(
        mode: Option<QueueMode>,
        script: Vec<NormalBehavior>,
    ) -> (
        TestBackend,
        zenpi::core::ProcessResult,
        Vec<RequestRecord>,
        InputQueue,
    ) {
        let dir = tempdir().unwrap();
        let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
        backend.set_normal_script(script);
        let mut agent = Agent::new(
            SessionStore::open(dir.path().join("queue.jsonl")).unwrap(),
            Box::new(backend.clone()),
        );
        agent.set_context_budget(budget(WINDOW_LARGE));
        if let Some(mode) = mode {
            agent.configure_steer_queue_mode(mode).unwrap();
        }
        let port = agent.input_port();
        let session_id = agent.session().session_id().to_owned();
        let tickets: Arc<Mutex<Vec<InputTicket>>> = Arc::new(Mutex::new(Vec::new()));
        let callback_tickets = tickets.clone();
        let callback_session = session_id.clone();
        backend.set_on_normal(Arc::new(move |index| {
            if index != 0 {
                return;
            }
            for (request_id, input_id, text) in [
                ("req-1", "steer-1", "steer one"),
                ("req-2", "steer-2", "steer two"),
            ] {
                let request = InputQueueRequest {
                    schema_version: PROTOCOL_VERSION,
                    id: request_id.into(),
                    kind: "input_queue".into(),
                    session_id: callback_session.clone(),
                    input_queue: InputQueueAction::Enqueue {
                        input_id: input_id.into(),
                        kind: InputKind::Steer,
                        text: text.into(),
                    },
                };
                let ticket = port
                    .submit(request)
                    .expect("steer submitted during the active provider call");
                callback_tickets.lock().unwrap().push(ticket);
            }
        }));
        let result = agent.process(TurnInputRequest::new("start")).unwrap();
        let requests = backend.normal_requests();
        let queue = InputQueue::recover(agent.session(), Default::default()).unwrap();
        drop(tickets);
        (backend, result, requests, queue)
    }

    // QueueMode::All: both steers drain together at the first step boundary.
    let (backend, result, requests, queue) =
        run_queue_case(Some(QueueMode::All), vec![
            NormalBehavior::Text("first answer".into()),
            NormalBehavior::Text("final answer".into()),
        ]);
    assert_eq!(result.assistant.unwrap().content, "final answer");
    assert_eq!(backend.normal_calls(), 2);
    assert_eq!(queue.modes().0, QueueMode::All);
    let steer1 = queue.get("steer-1").unwrap();
    let steer2 = queue.get("steer-2").unwrap();
    assert_eq!(steer1.status, InputStatus::Applied);
    assert_eq!(steer2.status, InputStatus::Applied);
    assert!(
        steer1.applied_turn_id.is_some(),
        "applied steer records its boundary turn"
    );
    assert_eq!(
        steer1.applied_turn_id, steer2.applied_turn_id,
        "both steers drain on the same step boundary"
    );
    let boundary_turn = steer1.applied_turn_id.as_deref().unwrap();
    let boundary_inputs = queue.inputs_for_turn(boundary_turn);
    let applied: Vec<&str> = boundary_inputs
        .iter()
        .map(|input| input.id.as_str())
        .collect();
    assert_eq!(applied, ["steer-1", "steer-2"]);
    assert!(
        !requests[0].turns.iter().any(|turn| turn.content == "steer one" || turn.content == "steer two"),
        "steers submitted during the first call are not in the first request"
    );
    let second_contents: Vec<&str> = requests[1]
        .turns
        .iter()
        .filter(|turn| turn.role == TurnRole::User)
        .map(|turn| turn.content.as_str())
        .collect();
    assert_eq!(second_contents, ["start", "steer one", "steer two"]);
    let history_texts: Vec<&str> = requests[1]
        .turns
        .iter()
        .map(|turn| turn.content.as_str())
        .collect();
    assert_eq!(history_texts.iter().filter(|text| **text == "steer one").count(), 1);
    assert_eq!(history_texts.iter().filter(|text| **text == "steer two").count(), 1);

    // Control: default OneAtATime drains one steer per boundary and needs one
    // extra provider round trip.
    let (backend, result, requests, queue) =
        run_queue_case(None, vec![
            NormalBehavior::Text("first answer".into()),
            NormalBehavior::Text("mid answer".into()),
            NormalBehavior::Text("final answer".into()),
        ]);
    assert_eq!(result.assistant.unwrap().content, "final answer");
    assert_eq!(backend.normal_calls(), 3);
    assert_eq!(queue.modes().0, QueueMode::OneAtATime);
    let steer1 = queue.get("steer-1").unwrap();
    let steer2 = queue.get("steer-2").unwrap();
    assert_eq!(steer1.status, InputStatus::Applied);
    assert_eq!(steer2.status, InputStatus::Applied);
    assert_ne!(
        steer1.applied_turn_id, steer2.applied_turn_id,
        "one-at-a-time applies each steer on its own boundary"
    );
    let second_contents: Vec<&str> = requests[1]
        .turns
        .iter()
        .filter(|turn| turn.role == TurnRole::User)
        .map(|turn| turn.content.as_str())
        .collect();
    assert_eq!(second_contents, ["start", "steer one"]);
    let third_contents: Vec<&str> = requests[2]
        .turns
        .iter()
        .filter(|turn| turn.role == TurnRole::User)
        .map(|turn| turn.content.as_str())
        .collect();
    assert_eq!(third_contents, ["start", "steer one", "steer two"]);
}

#[test]
fn d12_dynamic_load_tools_delta_crosses_threshold_and_resumed_same_image_stays_under() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use zenpi::tools::{Tool, ToolContext, ToolDefinition, ToolError, ToolRegistry, ToolSideEffect};

    struct HeavySchemaTool {
        name: &'static str,
        schema_pad: String,
    }

    impl Tool for HeavySchemaTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.to_owned(),
                description: format!("Tool {}", self.name),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "payload": {"type": "string", "description": self.schema_pad.clone()}
                    }
                }),
                side_effect: ToolSideEffect::ReadOnly,
            }
        }

        fn invoke(
            &self,
            _context: &ToolContext,
            _arguments: &serde_json::Map<String, Value>,
        ) -> Result<Value, ToolError> {
            Ok(json!({"ok": true}))
        }
    }

    // Part A: Dynamic tool-schema expansion (simulating `load_tools`) adds real schema tokens
    // to the next-request projection and crosses 250_000 when base usage alone stays under.
    let dir = tempdir().unwrap();
    let base_prompt_tokens = {
        let mut probe = Turn::new("probe", TurnRole::User, "go");
        probe.metadata = Some(json!({
            "zenpi_content_v1": {"version": 1, "parts": [{"type": "text", "text": "go"}]}
        }));
        zenpi::context::estimate_tokens(&[probe]).input_tokens
    };
    let anchor_usage = 250_000 - base_prompt_tokens - 50;

    let run_tools_case = |expand_tools: bool| -> usize {
        let case_dir = tempdir().unwrap();
        let backend = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
        backend.set_normal_usage(zenpi::backend::Usage::new(
            anchor_usage - 20,
            20,
            anchor_usage,
        ));
        backend.set_normal_script(vec![
            NormalBehavior::Text("turn-1".into()),
            NormalBehavior::Text("turn-2".into()),
        ]);
        let mut session = SessionStore::open(case_dir.path().join("tools.jsonl")).unwrap();
        // Seed a chained >20k-token history so semantic compaction has older turns to summarize.
        session
            .append_turn(Turn::new("old-u", TurnRole::User, "old ".repeat(24_000)))
            .unwrap();
        session
            .append_turn(Turn::with_parent(
                "old-a",
                "old-u",
                TurnRole::Assistant,
                "ack ".repeat(24_000),
            ))
            .unwrap();
        let mut agent = Agent::new(session, Box::new(backend.clone()));
        agent.set_context_budget(budget(WINDOW_LARGE));
        agent.set_auto_compact_threshold(Some(250_000));
        let mut reg = ToolRegistry::new();
        reg.register(HeavySchemaTool {
            name: "base_tool",
            schema_pad: "short".into(),
        })
        .unwrap();
        agent.set_tools(
            reg,
            ToolContext::new(case_dir.path()).unwrap(),
            SideEffectPolicy::all_builtins(),
        );
        // Turn 1 persists `context_projection.tools_tokens` alongside real `usage = anchor_usage`.
        agent.process(TurnInputRequest::new("start")).unwrap();
        assert_eq!(backend.summary_calls(), 0);
        if expand_tools {
            let mut expanded = ToolRegistry::new();
            expanded
                .register(HeavySchemaTool {
                    name: "base_tool",
                    schema_pad: "short".into(),
                })
                .unwrap();
            expanded
                .register(HeavySchemaTool {
                    name: "loaded_heavy_tool",
                    schema_pad: "x".repeat(4_000),
                })
                .unwrap();
            agent.set_tools(
                expanded,
                ToolContext::new(case_dir.path()).unwrap(),
                SideEffectPolicy::all_builtins(),
            );
        }
        agent.process(TurnInputRequest::new("go")).unwrap();
        backend.summary_calls()
    };

    assert_eq!(
        run_tools_case(false),
        0,
        "without dynamic tool expansion, projected tokens stay below 250_000"
    );
    assert_eq!(
        run_tools_case(true),
        1,
        "D12: dynamic tool-schema expansion must add schema delta and trigger compaction"
    );

    // Part B: Resumed session with persisted 1024-token image on the usage anchor:
    //   - Same-size 1024-token image after reopen has net delta 0 -> stays under 250_000 (0 summaries)
    //   - Two 1024-token images (2048) after reopen has net delta +1024 -> crosses 250_000 (1 summary)
    //   - Threshold 0 disables auto compaction even at 2048.
    let journal_path = dir.path().join("resume_image_anchor.jsonl");
    let backend1 = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
    backend1.set_normal_usage(zenpi::backend::Usage::new(249_480, 20, 249_500));
    backend1.set_normal_script(vec![NormalBehavior::Text("seen-img-1".into())]);
    {
        let mut s = SessionStore::open(&journal_path).unwrap();
        s.append_turn(Turn::new("old-u", TurnRole::User, "old ".repeat(24_000)))
            .unwrap();
        s.append_turn(Turn::with_parent(
            "old-a",
            "old-u",
            TurnRole::Assistant,
            "ack ".repeat(24_000),
        ))
        .unwrap();
        let mut agent = Agent::new(s, Box::new(backend1.clone()));
        agent.set_context_budget(budget(WINDOW_LARGE));
        agent.set_auto_compact_threshold(Some(1_000_000));
        agent.set_next_request_ephemeral_tokens(Arc::new(|| 1024));
        agent.process(TurnInputRequest::new("look")).unwrap();
    }
    assert_eq!(backend1.summary_calls(), 0);

    // Reopen fresh agent with same 1024-token initial frame -> net delta 0 -> 0 compactions.
    let eph = Arc::new(AtomicU64::new(1024));
    let backend2 = TestBackend::new(WINDOW_LARGE, MAX_OUTPUT);
    backend2.set_normal_usage(zenpi::backend::Usage::new(249_480, 20, 249_500));
    backend2.set_normal_script(vec![
        NormalBehavior::Text("same-size-ok".into()),
        NormalBehavior::Text("zero-disabled-ok".into()),
        NormalBehavior::Text("two-images-compacted".into()),
    ]);
    let mut resumed = Agent::new(
        SessionStore::open_existing(&journal_path).unwrap(),
        Box::new(backend2.clone()),
    );
    resumed.set_context_budget(budget(WINDOW_LARGE));
    resumed.set_auto_compact_threshold(Some(250_000));
    let eph_clone = Arc::clone(&eph);
    resumed.set_next_request_ephemeral_tokens(Arc::new(move || eph_clone.load(Ordering::SeqCst)));
    resumed.process(TurnInputRequest::new("go")).unwrap();
    assert_eq!(
        backend2.summary_calls(),
        0,
        "D12: resumed session with same-size 1024 image must deduct anchored 1024 and stay under 250_000"
    );

    // With threshold 0, even jumping to 2048 ephemeral tokens never auto-compacts.
    eph.store(2048, Ordering::SeqCst);
    resumed.set_auto_compact_threshold(Some(0));
    resumed.process(TurnInputRequest::new("go")).unwrap();
    assert_eq!(backend2.summary_calls(), 0, "threshold 0 disables auto compaction");

    // Re-enabling 250_000 and growing another +1024 ephemeral tokens (2048 -> 3072) crosses 250_000.
    eph.store(3072, Ordering::SeqCst);
    resumed.set_auto_compact_threshold(Some(250_000));
    resumed.process(TurnInputRequest::new("go")).unwrap();
    assert_eq!(
        backend2.summary_calls(),
        1,
        "D12: growing from 2048 to 3072 ephemeral tokens (+1024 delta) must trigger compaction"
    );
}
