//! Falsifiable end-to-end loopback SSE tests for BYOK Engine & Stream (Package 1):
//! 1. Four-stage timing (`first_token_ms`, `first_reasoning_ms`, `first_visible_text_ms`,
//!    `first_complete_tool_call_ms` + `thinking_to_visible_ms`).
//! 2. `PromptCacheOptions` 6-field wire propagation & zero-extra-field guarantee.
//! 3. `ProviderEvent::ToolCallReady` across Chat, Responses, Anthropic, and Google.
//! 4. ReadOnly streaming tool pre-execution with strict negative guards:
//!    partial JSON, mutating / HostDelivery tools, and `finish_reason="length"`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::tempdir;
use zenpi::approval::{ApprovalMode, ApprovalPolicy};
use zenpi::backend::{
    Backend, CompletionRequest, OpenAiCompatibleBackend, OpenAiWireApi, PromptCacheOptions,
    ProviderEvent, RequestControl, RequestPurpose, RequestScope,
};
use zenpi::core::{Agent, Turn, TurnInputRequest, TurnRole};
use zenpi::session::SessionStore;
use zenpi::tools::{
    SideEffectPolicy, Tool, ToolContext, ToolDefinition, ToolError, ToolExecutionMode,
    ToolRegistry, ToolSideEffect,
};
use zenpi::trajectory::RequestRecord;

fn read_http_request(stream: &mut TcpStream) -> (String, Value) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone tcp stream"));
    let mut request_line = String::new();
    reader
        .read_line(&mut request_line)
        .expect("read HTTP request line");
    let mut content_length = 0_usize;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).expect("read HTTP header");
        if header == "\r\n" || header == "\n" || header.is_empty() {
            break;
        }
        if let Some((name, val)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = val.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0_u8; content_length];
    reader.read_exact(&mut body).expect("read HTTP body");
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    (request_line, parsed)
}

fn write_sse_headers(stream: &mut TcpStream) {
    let _ = stream.set_nodelay(true);
    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        )
        .expect("write SSE headers");
    stream.flush().expect("flush SSE headers");
}

fn write_sse_data(stream: &mut TcpStream, payload: &str) {
    stream
        .write_all(format!("data: {payload}\n\n").as_bytes())
        .expect("write SSE data");
    stream.flush().expect("flush SSE data");
}

struct TimestampedTool {
    def: ToolDefinition,
    mode: ToolExecutionMode,
    calls: Arc<AtomicUsize>,
    start_times: Arc<Mutex<Vec<Instant>>>,
    sleep_ms: u64,
}

fn make_scope(session_id: &str, binding: zenpi::backend::BackendRequestBinding) -> RequestScope {
    RequestScope {
        owner_id: "test-owner".into(),
        session_id: session_id.into(),
        operation_id: "t1".into(),
        purpose: RequestPurpose::Turn,
        route_digest: binding.route_digest,
        identity_scope: binding.identity_scope,
        policy_digest: None,
        lease_id: None,
    }
}

fn run_single_prompt(agent: &mut Agent, prompt: &str) -> String {
    let _ = agent.submit(TurnInputRequest::new(prompt)).unwrap();
    let reply = agent
        .run_active_turn_cancelable_with_events(&|| false, &mut |_| Ok(()))
        .unwrap()
        .expect("assistant reply");
    reply.content
}

fn auto_approve_policy() -> ApprovalPolicy {
    ApprovalPolicy {
        mode: ApprovalMode::Never,
        ..Default::default()
    }
}

impl Tool for TimestampedTool {
    fn definition(&self) -> ToolDefinition {
        self.def.clone()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        self.mode
    }

    fn invoke(
        &self,
        _context: &ToolContext,
        arguments: &serde_json::Map<String, Value>,
    ) -> Result<Value, ToolError> {
        let started = Instant::now();
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.start_times.lock().unwrap().push(started);
        if self.sleep_ms > 0 {
            thread::sleep(Duration::from_millis(self.sleep_ms));
        }
        Ok(json!({
            "tool": self.def.name,
            "echo": Value::Object(arguments.clone()),
        }))
    }
}

#[test]
fn four_stage_timing_separates_reasoning_from_visible_ttft_loopback_sse() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept connection");
        let _ = read_http_request(&mut stream);
        write_sse_headers(&mut stream);
        thread::sleep(Duration::from_millis(20));
        write_sse_data(
            &mut stream,
            &json!({
                "id": "chatcmpl-timing-1",
                "model": "test-reasoner",
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant", "reasoning_content": "step 1 analyze"},
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(160));
        write_sse_data(
            &mut stream,
            &json!({
                "id": "chatcmpl-timing-1",
                "model": "test-reasoner",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "Final visible answer"},
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        write_sse_data(
            &mut stream,
            &json!({
                "id": "chatcmpl-timing-1",
                "model": "test-reasoner",
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 20, "completion_tokens": 12, "total_tokens": 32}
            })
            .to_string(),
        );
        write_sse_data(&mut stream, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-reasoner",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let mut agent = Agent::new(session, Box::new(backend));
    let reply = run_single_prompt(&mut agent, "explain timing");
    assert_eq!(reply, "Final visible answer");
    server.join().unwrap();

    let assistant_turn = agent
        .session()
        .turns()
        .iter()
        .rev()
        .find(|t| t.role == TurnRole::Assistant)
        .expect("assistant turn persisted");
    let metadata = assistant_turn.metadata.as_ref().expect("turn metadata");
    let record = RequestRecord::from_turn_metadata(metadata).expect("RequestRecord present");

    let first_reasoning = record.first_reasoning_ms.expect("first_reasoning_ms");
    let first_visible = record
        .first_visible_text_ms
        .expect("first_visible_text_ms");
    assert!(
        first_reasoning < first_visible,
        "expected first_reasoning_ms ({first_reasoning}) < first_visible_text_ms ({first_visible})"
    );
    let gap = first_visible - first_reasoning;
    assert!(
        gap >= 120,
        "expected reasoning-to-visible gap >= 120ms, got {gap}ms"
    );
    assert_eq!(record.thinking_to_visible_ms(), Some(gap));
    assert_eq!(record.ttft_ms(), record.reasoning_ttft_ms());
    let visible_ttft = record.visible_ttft_ms().expect("visible_ttft_ms");
    let legacy_ttft = record.ttft_ms().expect("ttft_ms");
    eprintln!(
        "[MEASURED-T1] legacy_ttft_ms={legacy_ttft}ms, reasoning_ttft_ms={:?}ms, visible_ttft_ms={visible_ttft}ms, thinking_to_visible_ms={gap}ms",
        record.reasoning_ttft_ms()
    );
    assert!(
        visible_ttft >= legacy_ttft + 120,
        "visible_ttft_ms ({visible_ttft}) must separate cleanly from legacy ttft_ms ({legacy_ttft})"
    );
    assert_eq!(record.first_complete_tool_call_ms(), None);
}

#[test]
fn prompt_cache_options_wire_body_and_zero_extra_fields_loopback_http() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_server = Arc::clone(&captured);

    let server = thread::spawn(move || {
        // Expect 6 requests:
        // 0: Chat with explicit cache options
        // 1: Chat with default (empty) cache options
        // 2: Responses with explicit prompt_cache_key
        // 3: Responses with default cache options (uses session_id)
        // 4: Anthropic with anthropic_breakpoint=Some(false)
        // 5: Anthropic with default (ephemeral breakpoints present)
        for idx in 0..6 {
            let (mut stream, _) = listener.accept().expect("accept connection");
            let (_req_line, body) = read_http_request(&mut stream);
            captured_server.lock().unwrap().push(body);
            write_sse_headers(&mut stream);
            match idx {
                0 | 1 => {
                    write_sse_data(
                        &mut stream,
                        &json!({
                            "id": format!("chat-{idx}"),
                            "model": "gpt-4o-mini",
                            "choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"}]
                        })
                        .to_string(),
                    );
                    write_sse_data(&mut stream, "[DONE]");
                }
                2 | 3 => {
                    write_sse_data(
                        &mut stream,
                        &json!({
                            "type": "response.completed",
                            "response": {
                                "id": format!("resp-{idx}"),
                                "model": "gpt-5.2",
                                "status": "completed",
                                "output": [{
                                    "type": "message",
                                    "role": "assistant",
                                    "content": [{"type": "output_text", "text": "ok"}]
                                }]
                            }
                        })
                        .to_string(),
                    );
                }
                4 | 5 => {
                    write_sse_data(
                        &mut stream,
                        &json!({
                            "type": "message_start",
                            "message": {
                                "id": format!("msg-{idx}"),
                                "type": "message",
                                "role": "assistant",
                                "model": "claude-sonnet-4-5",
                                "content": [],
                                "stop_reason": null,
                                "usage": {"input_tokens": 10, "output_tokens": 1}
                            }
                        })
                        .to_string(),
                    );
                    write_sse_data(
                        &mut stream,
                        &json!({
                            "type": "content_block_start",
                            "index": 0,
                            "content_block": {"type": "text", "text": "ok"}
                        })
                        .to_string(),
                    );
                    write_sse_data(
                        &mut stream,
                        &json!({"type": "content_block_stop", "index": 0}).to_string(),
                    );
                    write_sse_data(
                        &mut stream,
                        &json!({
                            "type": "message_delta",
                            "delta": {"stop_reason": "end_turn"},
                            "usage": {"output_tokens": 2}
                        })
                        .to_string(),
                    );
                    write_sse_data(&mut stream, &json!({"type": "message_stop"}).to_string());
                }
                _ => unreachable!(),
            }
        }
    });

    let turns = vec![Turn::new("u1", TurnRole::User, "hello")];
    let req = CompletionRequest::new("t1", &turns, None, &[]).with_instructions(Some("sys"));

    let send_one = |backend: &OpenAiCompatibleBackend, session_id: &str| {
        let binding = backend.request_binding(None).unwrap();
        let scope = make_scope(session_id, binding);
        let cancelled = || false;
        let mut before_send = |_, _: &RequestScope| Ok(());
        let mut control = RequestControl {
            cancelled: &cancelled,
            deadline: None,
            scope,
            before_send: &mut before_send,
        };
        backend
            .complete_with_request_control(req.clone_for_test(), &mut control, &mut |_| Ok(()))
            .unwrap()
    };

    // 0: Chat with explicit 4 fields
    let chat_cached = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "gpt-4o-mini",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap()
    .with_prompt_cache_options(PromptCacheOptions {
        prompt_cache_key: Some("chat-cache-key-1".into()),
        anthropic_breakpoint: None,
        gemini_prefix: None,
        cache_prompt: Some(true),
        id_slot: Some(7),
        keep_alive: Some("10m".into()),
    })
    .unwrap();
    send_one(&chat_cached, "sess-chat-1");

    // 1: Chat with default (zero extra fields)
    let chat_plain = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "gpt-4o-mini",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    send_one(&chat_plain, "sess-chat-2");

    // 2: Responses with explicit prompt_cache_key overriding session_id
    let resp_override = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "gpt-5.2",
        OpenAiWireApi::Responses,
    )
    .unwrap()
    .with_prompt_cache_options(PromptCacheOptions {
        prompt_cache_key: Some("override-resp-key".into()),
        ..Default::default()
    })
    .unwrap();
    send_one(&resp_override, "sess-resp-ignored");

    // 3: Responses with default -> falls back to session_id, zero llama/ollama keys
    let resp_default = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "gpt-5.2",
        OpenAiWireApi::Responses,
    )
    .unwrap();
    send_one(&resp_default, "sess-resp-default");

    // 4: Anthropic with anthropic_breakpoint = Some(false)
    let anth_off = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "claude-sonnet-4-5",
        OpenAiWireApi::AnthropicMessages,
    )
    .unwrap()
    .with_prompt_cache_options(PromptCacheOptions {
        anthropic_breakpoint: Some(false),
        ..Default::default()
    })
    .unwrap();
    send_one(&anth_off, "sess-anth-1");

    // 5: Anthropic with default -> preserves two ephemeral breakpoints
    let anth_default = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "claude-sonnet-4-5",
        OpenAiWireApi::AnthropicMessages,
    )
    .unwrap();
    send_one(&anth_default, "sess-anth-2");

    server.join().unwrap();

    let bodies = captured.lock().unwrap();
    assert_eq!(bodies.len(), 6);

    // 0: Chat explicit
    assert_eq!(bodies[0]["prompt_cache_key"], "chat-cache-key-1");
    assert_eq!(bodies[0]["cache_prompt"], true);
    assert_eq!(bodies[0]["id_slot"], 7);
    assert_eq!(bodies[0]["keep_alive"], "10m");

    // 1: Chat plain -> ZERO extra cache keys
    for key in [
        "prompt_cache_key",
        "cache_prompt",
        "id_slot",
        "keep_alive",
        "anthropic_breakpoint",
        "gemini_prefix",
    ] {
        assert!(
            bodies[1].get(key).is_none(),
            "plain chat request must not emit extra key `{key}`"
        );
    }

    // 2: Responses override
    assert_eq!(bodies[2]["prompt_cache_key"], "override-resp-key");
    assert!(bodies[2].get("cache_prompt").is_none());

    // 3: Responses default -> session_id
    assert_eq!(bodies[3]["prompt_cache_key"], "sess-resp-default");
    assert!(bodies[3].get("cache_prompt").is_none());
    assert!(bodies[3].get("id_slot").is_none());
    assert!(bodies[3].get("keep_alive").is_none());

    // 4: Anthropic breakpoints disabled
    assert!(bodies[4]["system"][0].get("cache_control").is_none());
    assert!(bodies[4]["messages"][0]["content"][0].get("cache_control").is_none());

    // 5: Anthropic default preserves both ephemeral breakpoints
    assert_eq!(bodies[5]["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(
        bodies[5]["messages"][0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );

    // Also verify Google gemini_prefix preview (true vs false, zero unknown keys)
    let gemini_on = OpenAiCompatibleBackend::new_with_wire_api(
        "http://127.0.0.1:9/v1beta",
        None,
        "gemini-2.5-pro",
        OpenAiWireApi::GoogleGenerativeAi,
    )
    .unwrap()
    .with_prompt_cache_options(PromptCacheOptions {
        gemini_prefix: Some(true),
        ..Default::default()
    })
    .unwrap();
    let gemini_on_body = gemini_on.encode_request_preview(&req).unwrap();
    assert_eq!(gemini_on_body["systemInstruction"]["parts"][0]["text"], "sys");
    assert!(gemini_on_body.get("gemini_prefix").is_none());

    let gemini_off = OpenAiCompatibleBackend::new_with_wire_api(
        "http://127.0.0.1:9/v1beta",
        None,
        "gemini-2.5-pro",
        OpenAiWireApi::GoogleGenerativeAi,
    )
    .unwrap()
    .with_prompt_cache_options(PromptCacheOptions {
        gemini_prefix: Some(false),
        ..Default::default()
    })
    .unwrap();
    let gemini_off_body = gemini_off.encode_request_preview(&req).unwrap();
    assert!(gemini_off_body.get("systemInstruction").is_none());
    assert_eq!(gemini_off_body["contents"][0]["parts"][0]["text"], "sys");
    assert_eq!(gemini_off_body["contents"][0]["parts"][1]["text"], "hello");
}

#[test]
fn streaming_readonly_tool_prefetch_starts_before_sse_done_and_executes_once() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let done_sent_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let done_sent_server = Arc::clone(&done_sent_at);
    let chunk2_sent_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let chunk2_sent_server = Arc::clone(&chunk2_sent_at);

    let server = thread::spawn(move || {
        // Turn 1: stream call_1 closed at t=20ms, then sleep 250ms before tail text + [DONE]
        let (mut stream1, _) = listener.accept().expect("accept turn 1");
        let _ = read_http_request(&mut stream1);
        write_sse_headers(&mut stream1);
        thread::sleep(Duration::from_millis(20));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-prefetch-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_read_1",
                            "type": "function",
                            "function": {"name": "read_probe", "arguments": "{\"target\":"}
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-prefetch-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": {"arguments": "\"alpha\"}"}
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        *chunk2_sent_server.lock().unwrap() = Some(Instant::now());
        // Hold SSE stream open (>=250ms, 300ms for Windows scheduler headroom) while read_probe runs in parallel
        thread::sleep(Duration::from_millis(300));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-prefetch-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "checking probe result"},
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string(),
        );
        *done_sent_server.lock().unwrap() = Some(Instant::now());
        write_sse_data(&mut stream1, "[DONE]");

        // Turn 2: final answer after tool result
        let (mut stream2, _) = listener.accept().expect("accept turn 2");
        let _ = read_http_request(&mut stream2);
        write_sse_headers(&mut stream2);
        write_sse_data(
            &mut stream2,
            &json!({
                "id": "chatcmpl-prefetch-2",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "probe succeeded"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream2, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(TimestampedTool {
            def: ToolDefinition {
                name: "read_probe".into(),
                description: "readonly probe".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"target": {"type": "string"}},
                    "required": ["target"]
                }),
                side_effect: ToolSideEffect::ReadOnly,
            },
            mode: ToolExecutionMode::Parallel,
            calls: Arc::clone(&calls),
            start_times: Arc::clone(&starts),
            sleep_ms: 15,
        })
        .unwrap();

    let mut agent = Agent::new(session, Box::new(backend));
    assert!(agent.streaming_readonly_tool_prefetch());
    agent.set_tools(
        registry,
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::read_only(),
    );
    agent.set_approval_policy(auto_approve_policy());

    let reply = run_single_prompt(&mut agent, "run read probe");
    assert_eq!(reply, "probe succeeded");
    server.join().unwrap();

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "prefetched ReadOnly tool must execute exactly once (zero duplicate execution)"
    );
    let exec_start = starts.lock().unwrap()[0];
    let done_at = done_sent_at.lock().unwrap().expect("done timestamp");
    let chunk2_at = chunk2_sent_at.lock().unwrap().expect("chunk2 timestamp");
    assert!(
        exec_start < done_at,
        "ReadOnly tool execution must begin BEFORE SSE [DONE] (chunk2->exec={}ms, chunk2->done={}ms)",
        exec_start.saturating_duration_since(chunk2_at).as_millis(),
        done_at.saturating_duration_since(chunk2_at).as_millis()
    );
    let lead = done_at.duration_since(exec_start);
    eprintln!(
        "[MEASURED-T4] readonly_prefetch_lead_before_done_ms={}ms, chunk2_to_exec_ms={}ms, exec_count={}",
        lead.as_millis(),
        exec_start.saturating_duration_since(chunk2_at).as_millis(),
        calls.load(Ordering::SeqCst)
    );
    assert!(
        lead >= Duration::from_millis(150),
        "expected ReadOnly tool prefetch to start >=150ms before [DONE], actual lead = {}ms",
        lead.as_millis()
    );

    // Confirm first_complete_tool_call_ms was persisted on the tool-call assistant turn
    let call_turn = agent
        .session()
        .turns()
        .iter()
        .find(|t| {
            t.role == TurnRole::Assistant
                && t.metadata
                    .as_ref()
                    .and_then(|m| m.get("tool_calls"))
                    .is_some()
        })
        .expect("assistant tool call turn");
    let record = RequestRecord::from_turn_metadata(call_turn.metadata.as_ref().unwrap())
        .expect("request record on tool call turn");
    let first_tool_ms = record
        .first_complete_tool_call_ms()
        .expect("first_complete_tool_call_ms recorded");
    assert!(
        record.duration_ms() >= first_tool_ms + 150,
        "first_complete_tool_call_ms ({first_tool_ms}ms) must precede full duration ({}ms) by >=150ms",
        record.duration_ms()
    );
}

#[test]
fn streaming_tool_call_ready_negative_partial_json_never_fires() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let _ = read_http_request(&mut stream);
        write_sse_headers(&mut stream);
        write_sse_data(
            &mut stream,
            &json!({
                "id": "chatcmpl-partial",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_cut",
                            "type": "function",
                            "function": {"name": "read_probe", "arguments": "{\"target\":\"unterminated"}
                        }]
                    },
                    "finish_reason": "length"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream, "[DONE]");
    });

    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let turns = vec![Turn::new("u1", TurnRole::User, "partial test")];
    let req = CompletionRequest::new("t1", &turns, None, &[]);
    let binding = backend.request_binding(None).unwrap();
    let scope = make_scope("sess-partial", binding);
    let cancelled = || false;
    let mut before_send = |_, _: &RequestScope| Ok(());
    let mut control = RequestControl {
        cancelled: &cancelled,
        deadline: None,
        scope,
        before_send: &mut before_send,
    };

    let mut ready_count = 0_usize;
    let completion = backend
        .complete_with_request_control(req, &mut control, &mut |event| {
            if matches!(event, ProviderEvent::ToolCallReady { .. }) {
                ready_count += 1;
            }
            Ok(())
        })
        .unwrap();
    server.join().unwrap();

    assert_eq!(
        ready_count, 0,
        "partial/unclosed JSON must NEVER trigger ToolCallReady"
    );
    assert_eq!(
        completion.stop_reason,
        zenpi::backend::StopReason::Length
    );
}

#[test]
fn streaming_mutating_and_host_delivery_tools_never_prefetch() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let done_sent_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let done_sent_server = Arc::clone(&done_sent_at);

    let server = thread::spawn(move || {
        // Turn 1: send closed WorkspaceWrite + HostDelivery calls, sleep 220ms before [DONE]
        let (mut stream1, _) = listener.accept().expect("accept turn 1");
        let _ = read_http_request(&mut stream1);
        write_sse_headers(&mut stream1);
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-mutate-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_write_1",
                                "type": "function",
                                "function": {"name": "write_probe", "arguments": "{\"val\":1}"}
                            },
                            {
                                "index": 1,
                                "id": "call_deliver_1",
                                "type": "function",
                                "function": {"name": "send_artifact", "arguments": "{\"path\":\"a.txt\"}"}
                            }
                        ]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(220));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-mutate-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string(),
        );
        *done_sent_server.lock().unwrap() = Some(Instant::now());
        write_sse_data(&mut stream1, "[DONE]");

        // Turn 2: final answer
        let (mut stream2, _) = listener.accept().expect("accept turn 2");
        let _ = read_http_request(&mut stream2);
        write_sse_headers(&mut stream2);
        write_sse_data(
            &mut stream2,
            &json!({
                "id": "chatcmpl-mutate-2",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "write done"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream2, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();

    let write_calls = Arc::new(AtomicUsize::new(0));
    let write_starts = Arc::new(Mutex::new(Vec::new()));
    let delivery_calls = Arc::new(AtomicUsize::new(0));
    let delivery_starts = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(TimestampedTool {
            def: ToolDefinition {
                name: "write_probe".into(),
                description: "mutating probe".into(),
                input_schema: json!({"type": "object", "properties": {"val": {"type": "integer"}}}),
                side_effect: ToolSideEffect::WorkspaceWrite,
            },
            mode: ToolExecutionMode::Sequential,
            calls: Arc::clone(&write_calls),
            start_times: Arc::clone(&write_starts),
            sleep_ms: 0,
        })
        .unwrap();
    registry
        .register(TimestampedTool {
            def: ToolDefinition {
                name: "send_artifact".into(),
                description: "host delivery probe".into(),
                input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
                side_effect: ToolSideEffect::HostDelivery,
            },
            mode: ToolExecutionMode::Sequential,
            calls: Arc::clone(&delivery_calls),
            start_times: Arc::clone(&delivery_starts),
            sleep_ms: 0,
        })
        .unwrap();

    let mut agent = Agent::new(session, Box::new(backend));
    agent.set_tools(
        registry,
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::read_only()
            .with_workspace_writes(true)
            .with_host_delivery(true),
    );
    agent.set_approval_policy(auto_approve_policy());

    let reply = run_single_prompt(&mut agent, "run mutating write");
    assert_eq!(reply, "write done");
    server.join().unwrap();

    assert_eq!(write_calls.load(Ordering::SeqCst), 1);
    assert_eq!(delivery_calls.load(Ordering::SeqCst), 1);
    let write_start = write_starts.lock().unwrap()[0];
    let delivery_start = delivery_starts.lock().unwrap()[0];
    let done_at = done_sent_at.lock().unwrap().expect("done timestamp");
    assert!(
        write_start >= done_at,
        "WorkspaceWrite tool MUST NOT start before SSE [DONE]"
    );
    assert!(
        delivery_start >= done_at,
        "HostDelivery tool MUST NOT start before SSE [DONE]"
    );
}

#[test]
fn streaming_length_cutoff_discards_prefetched_result_and_refuses_call() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        // Turn 1: closed ReadOnly call_1, then truncated finish_reason="length"
        let (mut stream1, _) = listener.accept().expect("accept turn 1");
        let _ = read_http_request(&mut stream1);
        write_sse_headers(&mut stream1);
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-len-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_len_1",
                            "type": "function",
                            "function": {"name": "read_probe", "arguments": "{\"target\":\"x\"}"}
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(80));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-len-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "length"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream1, "[DONE]");

        // Turn 2: model receives LimitExceeded error tool result and replies cleanly
        let (mut stream2, _) = listener.accept().expect("accept turn 2");
        let (_line, body2) = read_http_request(&mut stream2);
        let tool_msg = body2["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool")
            .expect("tool error message sent on retry");
        let tool_content = tool_msg["content"].as_str().unwrap_or("");
        assert!(
            tool_content.contains("output token limit reached"),
            "length-truncated call must be refused with LimitExceeded, got: {tool_content}"
        );
        write_sse_headers(&mut stream2);
        write_sse_data(
            &mut stream2,
            &json!({
                "id": "chatcmpl-len-2",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "retried cleanly"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream2, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(TimestampedTool {
            def: ToolDefinition {
                name: "read_probe".into(),
                description: "readonly probe".into(),
                input_schema: json!({"type": "object", "properties": {"target": {"type": "string"}}}),
                side_effect: ToolSideEffect::ReadOnly,
            },
            mode: ToolExecutionMode::Parallel,
            calls: Arc::clone(&calls),
            start_times: Arc::clone(&starts),
            sleep_ms: 5,
        })
        .unwrap();

    let mut agent = Agent::new(session, Box::new(backend));
    agent.set_tools(
        registry,
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::read_only(),
    );
    agent.set_approval_policy(auto_approve_policy());

    let reply = run_single_prompt(&mut agent, "length cutoff test");
    assert_eq!(reply, "retried cleanly");
    server.join().unwrap();

    let tool_turn = agent
        .session()
        .turns()
        .iter()
        .find(|t| t.role == TurnRole::Tool)
        .expect("persisted tool result turn");
    assert_eq!(
        tool_turn
            .metadata
            .as_ref()
            .and_then(|m| m.get("outcome"))
            .and_then(Value::as_str),
        Some("failed"),
        "prefetched result MUST be discarded and recorded as failed on finish_reason=length"
    );
}

#[test]
fn tool_call_ready_fires_on_responses_anthropic_and_google_streams() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        // 0: Responses SSE
        let (mut s0, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut s0);
        write_sse_headers(&mut s0);
        write_sse_data(
            &mut s0,
            &json!({
                "type": "response.function_call_arguments.delta",
                "call_id": "resp_c1",
                "name": "lookup",
                "delta": "{\"q\":"
            })
            .to_string(),
        );
        write_sse_data(
            &mut s0,
            &json!({
                "type": "response.function_call_arguments.done",
                "call_id": "resp_c1",
                "name": "lookup",
                "arguments": "{\"q\":\"hi\"}"
            })
            .to_string(),
        );
        write_sse_data(
            &mut s0,
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "model": "gpt-5.2",
                    "status": "completed",
                    "output": [{
                        "type": "function_call",
                        "call_id": "resp_c1",
                        "name": "lookup",
                        "arguments": "{\"q\":\"hi\"}"
                    }]
                }
            })
            .to_string(),
        );
        drop(s0);

        // 1: Anthropic SSE
        let (mut s1, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut s1);
        write_sse_headers(&mut s1);
        write_sse_data(
            &mut s1,
            &json!({
                "type": "message_start",
                "message": {
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-5",
                    "content": [],
                    "stop_reason": null,
                    "usage": {"input_tokens": 5, "output_tokens": 1}
                }
            })
            .to_string(),
        );
        write_sse_data(
            &mut s1,
            &json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "tool_use", "id": "anth_c1", "name": "lookup", "input": {}}
            })
            .to_string(),
        );
        write_sse_data(
            &mut s1,
            &json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": "{\"q\":\"hi\"}"}
            })
            .to_string(),
        );
        write_sse_data(
            &mut s1,
            &json!({"type": "content_block_stop", "index": 0}).to_string(),
        );
        write_sse_data(
            &mut s1,
            &json!({
                "type": "message_delta",
                "delta": {"stop_reason": "tool_use"},
                "usage": {"output_tokens": 5}
            })
            .to_string(),
        );
        write_sse_data(&mut s1, &json!({"type": "message_stop"}).to_string());
        drop(s1);

        // 2: Google SSE
        let (mut s2, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut s2);
        write_sse_headers(&mut s2);
        write_sse_data(
            &mut s2,
            &json!({
                "responseId": "gem_resp_1",
                "modelVersion": "gemini-2.5-pro",
                "candidates": [{
                    "index": 0,
                    "content": {
                        "role": "model",
                        "parts": [{"functionCall": {"id": "gem_c1", "name": "lookup", "args": {"q": "hi"}}}]
                    },
                    "finishReason": "STOP"
                }]
            })
            .to_string(),
        );
        drop(s2);
    });

    let turns = vec![Turn::new("u1", TurnRole::User, "call lookup")];
    let tools = vec![ToolDefinition {
        name: "lookup".into(),
        description: "lookup".into(),
        input_schema: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
        side_effect: ToolSideEffect::ReadOnly,
    }];

    for (wire, model, expected_id) in [
        (OpenAiWireApi::Responses, "gpt-5.2", "resp_c1"),
        (
            OpenAiWireApi::AnthropicMessages,
            "claude-sonnet-4-5",
            "anth_c1",
        ),
        (
            OpenAiWireApi::GoogleGenerativeAi,
            "gemini-2.5-pro",
            "gem_c1",
        ),
    ] {
        let base = if wire == OpenAiWireApi::GoogleGenerativeAi {
            format!("http://{addr}/v1beta")
        } else {
            format!("http://{addr}/v1")
        };
        let backend = OpenAiCompatibleBackend::new_with_wire_api(base, None, model, wire).unwrap();
        let req = CompletionRequest::new("t1", &turns, None, &tools);
        let binding = backend.request_binding(None).unwrap();
        let scope = make_scope("sess-proto", binding);
        let cancelled = || false;
        let mut before_send = |_, _: &RequestScope| Ok(());
        let mut control = RequestControl {
            cancelled: &cancelled,
            deadline: None,
            scope,
            before_send: &mut before_send,
        };
        let mut ready = Vec::new();
        backend
            .complete_with_request_control(req, &mut control, &mut |event| {
                if let ProviderEvent::ToolCallReady {
                    call_id,
                    name,
                    arguments,
                } = event
                {
                    ready.push((call_id, name, arguments));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(
            ready,
            vec![(expected_id.to_owned(), "lookup".to_owned(), json!({"q": "hi"}))],
            "wire {wire:?} must emit exactly one ToolCallReady"
        );
    }

    server.join().unwrap();
}

#[test]
fn prompt_cache_and_dynamic_effort_gate_cut_accepts_long_and_blank_values() {
    let turns = vec![Turn::new("u1", TurnRole::User, "hello")];
    let req = CompletionRequest::new("t1", &turns, None, &[]);
    let long_key = "k".repeat(300);
    let long_keep_alive = "10m-".repeat(100);
    let long_effort = "e".repeat(80);

    let options = PromptCacheOptions {
        prompt_cache_key: Some(long_key.clone()),
        keep_alive: Some(long_keep_alive.clone()),
        ..Default::default()
    };
    options
        .validate()
        .expect("long prompt_cache_key/keep_alive must be accepted");

    let long_effort_for_resolver = long_effort.clone();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        "http://127.0.0.1:9/v1",
        None,
        "gpt-4o-mini",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap()
    .with_prompt_cache_options(options)
    .unwrap()
    .with_dynamic_reasoning_effort(Arc::new(move || Some(long_effort_for_resolver.clone())));
    let body = backend.encode_request_preview(&req).unwrap();
    assert_eq!(body["prompt_cache_key"].as_str(), Some(long_key.as_str()));
    assert_eq!(
        body["keep_alive"].as_str(),
        Some(long_keep_alive.as_str())
    );
    assert_eq!(body["reasoning_effort"].as_str(), Some(long_effort.as_str()));

    let fallback = OpenAiCompatibleBackend::new_with_settings(
        "http://127.0.0.1:9/v1",
        None,
        "gpt-4o-mini",
        OpenAiWireApi::ChatCompletions,
        Some("medium".into()),
        None,
    )
    .unwrap()
    .with_dynamic_reasoning_effort(Arc::new(|| Some("   ".into())));
    let fallback_body = fallback.encode_request_preview(&req).unwrap();
    assert_eq!(fallback_body["reasoning_effort"].as_str(), Some("medium"));

    let blank_cache = OpenAiCompatibleBackend::new_with_wire_api(
        "http://127.0.0.1:9/v1",
        None,
        "gpt-4o-mini",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap()
    .with_prompt_cache_options(PromptCacheOptions {
        prompt_cache_key: Some("   ".into()),
        keep_alive: Some(" \t ".into()),
        ..Default::default()
    })
    .unwrap();
    let blank_body = blank_cache.encode_request_preview(&req).unwrap();
    assert!(blank_body.get("prompt_cache_key").is_none());
    assert!(blank_body.get("keep_alive").is_none());
}

struct BarrierProbeTool {
    def: ToolDefinition,
    mode: ToolExecutionMode,
    mutate: bool,
    state: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    starts: Arc<Mutex<Vec<(String, Instant)>>>,
    finishes: Arc<Mutex<Vec<(String, Instant)>>>,
    observed: Arc<Mutex<Vec<(String, usize)>>>,
    sleep_ms: u64,
}

impl Tool for BarrierProbeTool {
    fn definition(&self) -> ToolDefinition {
        self.def.clone()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        self.mode
    }

    fn invoke(
        &self,
        _context: &ToolContext,
        arguments: &serde_json::Map<String, Value>,
    ) -> Result<Value, ToolError> {
        let started = Instant::now();
        self.calls.fetch_add(1, Ordering::SeqCst);
        let label = if self.mutate {
            "write".to_owned()
        } else {
            arguments
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("read")
                .to_owned()
        };
        self.starts
            .lock()
            .unwrap()
            .push((label.clone(), started));
        if self.mutate {
            if self.sleep_ms > 0 {
                thread::sleep(Duration::from_millis(self.sleep_ms));
            }
            let mutated_to = self.state.fetch_add(1, Ordering::SeqCst) + 1;
            self.finishes
                .lock()
                .unwrap()
                .push((label, Instant::now()));
            Ok(json!({"mutated_to": mutated_to}))
        } else {
            let observed_state = self.state.load(Ordering::SeqCst);
            self.observed
                .lock()
                .unwrap()
                .push((label.clone(), observed_state));
            Ok(json!({"query": label, "observed_state": observed_state}))
        }
    }
}

struct RecordingReadTool {
    def: ToolDefinition,
    calls: Arc<AtomicUsize>,
    arguments: Arc<Mutex<Vec<Value>>>,
}

impl Tool for RecordingReadTool {
    fn definition(&self) -> ToolDefinition {
        self.def.clone()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    fn invoke(
        &self,
        _context: &ToolContext,
        arguments: &serde_json::Map<String, Value>,
    ) -> Result<Value, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let value = Value::Object(arguments.clone());
        self.arguments.lock().unwrap().push(value.clone());
        Ok(json!({"ok": true, "echo": value}))
    }
}

fn record_time(records: &Arc<Mutex<Vec<(String, Instant)>>>, label: &str) -> Instant {
    records
        .lock()
        .unwrap()
        .iter()
        .find(|(seen, _)| seen == label)
        .unwrap_or_else(|| panic!("missing timing record for `{label}`"))
        .1
}

fn recorded_state(records: &Arc<Mutex<Vec<(String, usize)>>>, label: &str) -> usize {
    records
        .lock()
        .unwrap()
        .iter()
        .find(|(seen, _)| seen == label)
        .unwrap_or_else(|| panic!("missing state record for `{label}`"))
        .1
}

#[test]
fn streaming_readonly_prefetch_barrier_blocks_read_after_mutating_write() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let done_sent_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let done_sent_server = Arc::clone(&done_sent_at);
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_server = Arc::clone(&captured);

    let server = thread::spawn(move || {
        let (mut stream1, _) = listener.accept().expect("accept turn 1");
        let (_line, body1) = read_http_request(&mut stream1);
        captured_server.lock().unwrap().push(body1);
        write_sse_headers(&mut stream1);
        thread::sleep(Duration::from_millis(10));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-barrier-wr-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_write_1",
                                "type": "function",
                                "function": {"name": "write_probe", "arguments": "{\"val\":1}"}
                            },
                            {
                                "index": 1,
                                "id": "call_read_1",
                                "type": "function",
                                "function": {"name": "read_probe", "arguments": "{\"query\":\"Window\"}"}
                            }
                        ]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(280));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-barrier-wr-1",
                "model": "test-model",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })
            .to_string(),
        );
        *done_sent_server.lock().unwrap() = Some(Instant::now());
        write_sse_data(&mut stream1, "[DONE]");

        let (mut stream2, _) = listener.accept().expect("accept turn 2");
        let (_line, body2) = read_http_request(&mut stream2);
        captured_server.lock().unwrap().push(body2);
        write_sse_headers(&mut stream2);
        write_sse_data(
            &mut stream2,
            &json!({
                "id": "chatcmpl-barrier-wr-2",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "post-write state seen"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream2, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let state = Arc::new(AtomicUsize::new(0));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let read_calls = Arc::new(AtomicUsize::new(0));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let finishes = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(BarrierProbeTool {
            def: ToolDefinition {
                name: "write_probe".into(),
                description: "mutating probe".into(),
                input_schema: json!({"type": "object", "properties": {"val": {"type": "integer"}}}),
                side_effect: ToolSideEffect::WorkspaceWrite,
            },
            mode: ToolExecutionMode::Sequential,
            mutate: true,
            state: Arc::clone(&state),
            calls: Arc::clone(&write_calls),
            starts: Arc::clone(&starts),
            finishes: Arc::clone(&finishes),
            observed: Arc::clone(&observed),
            sleep_ms: 20,
        })
        .unwrap();
    registry
        .register(BarrierProbeTool {
            def: ToolDefinition {
                name: "read_probe".into(),
                description: "readonly probe".into(),
                input_schema: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
                side_effect: ToolSideEffect::ReadOnly,
            },
            mode: ToolExecutionMode::Parallel,
            mutate: false,
            state: Arc::clone(&state),
            calls: Arc::clone(&read_calls),
            starts: Arc::clone(&starts),
            finishes: Arc::clone(&finishes),
            observed: Arc::clone(&observed),
            sleep_ms: 0,
        })
        .unwrap();

    let mut agent = Agent::new(session, Box::new(backend));
    assert!(agent.streaming_readonly_tool_prefetch());
    agent.set_tools(
        registry,
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::read_only().with_workspace_writes(true),
    );
    agent.set_approval_policy(auto_approve_policy());

    let reply = run_single_prompt(&mut agent, "write then read windows");
    server.join().unwrap();
    assert_eq!(reply, "post-write state seen");
    assert_eq!(write_calls.load(Ordering::SeqCst), 1);
    assert_eq!(read_calls.load(Ordering::SeqCst), 1);

    let write_finish = record_time(&finishes, "write");
    let read_start = record_time(&starts, "Window");
    let done_at = done_sent_at.lock().unwrap().expect("done timestamp");
    assert!(
        read_start >= write_finish,
        "readonly call must not start before the earlier mutating write finishes"
    );
    assert!(
        read_start >= done_at,
        "readonly call after a mutating sibling must not prefetch before SSE [DONE]"
    );
    assert_eq!(
        recorded_state(&observed, "Window"),
        1,
        "readonly call must observe post-write state"
    );

    let bodies = captured.lock().unwrap();
    let tool_content = bodies[1]["messages"]
        .as_array()
        .expect("turn 2 messages")
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call_read_1")
        .and_then(|m| m["content"].as_str())
        .expect("read tool result message");
    assert!(
        tool_content.contains("\"observed_state\":1"),
        "model must receive post-write read result, got: {tool_content}"
    );
}

#[test]
fn streaming_readonly_prefetch_barrier_prefetches_only_leading_read_prefix() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let done_sent_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let done_sent_server = Arc::clone(&done_sent_at);
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_server = Arc::clone(&captured);

    let server = thread::spawn(move || {
        let (mut stream1, _) = listener.accept().expect("accept turn 1");
        let (_line, body1) = read_http_request(&mut stream1);
        captured_server.lock().unwrap().push(body1);
        write_sse_headers(&mut stream1);
        thread::sleep(Duration::from_millis(10));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-barrier-rwr-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_read_1",
                                "type": "function",
                                "function": {"name": "read_probe", "arguments": "{\"query\":\"r1\"}"}
                            },
                            {
                                "index": 1,
                                "id": "call_write_1",
                                "type": "function",
                                "function": {"name": "write_probe", "arguments": "{\"val\":1}"}
                            },
                            {
                                "index": 2,
                                "id": "call_read_2",
                                "type": "function",
                                "function": {"name": "read_probe", "arguments": "{\"query\":\"r2\"}"}
                            }
                        ]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(280));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-barrier-rwr-1",
                "model": "test-model",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })
            .to_string(),
        );
        *done_sent_server.lock().unwrap() = Some(Instant::now());
        write_sse_data(&mut stream1, "[DONE]");

        let (mut stream2, _) = listener.accept().expect("accept turn 2");
        let (_line, body2) = read_http_request(&mut stream2);
        captured_server.lock().unwrap().push(body2);
        write_sse_headers(&mut stream2);
        write_sse_data(
            &mut stream2,
            &json!({
                "id": "chatcmpl-barrier-rwr-2",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "ordered prefix"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream2, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let state = Arc::new(AtomicUsize::new(0));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let read_calls = Arc::new(AtomicUsize::new(0));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let finishes = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(BarrierProbeTool {
            def: ToolDefinition {
                name: "write_probe".into(),
                description: "mutating probe".into(),
                input_schema: json!({"type": "object", "properties": {"val": {"type": "integer"}}}),
                side_effect: ToolSideEffect::WorkspaceWrite,
            },
            mode: ToolExecutionMode::Sequential,
            mutate: true,
            state: Arc::clone(&state),
            calls: Arc::clone(&write_calls),
            starts: Arc::clone(&starts),
            finishes: Arc::clone(&finishes),
            observed: Arc::clone(&observed),
            sleep_ms: 20,
        })
        .unwrap();
    registry
        .register(BarrierProbeTool {
            def: ToolDefinition {
                name: "read_probe".into(),
                description: "readonly probe".into(),
                input_schema: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
                side_effect: ToolSideEffect::ReadOnly,
            },
            mode: ToolExecutionMode::Parallel,
            mutate: false,
            state: Arc::clone(&state),
            calls: Arc::clone(&read_calls),
            starts: Arc::clone(&starts),
            finishes: Arc::clone(&finishes),
            observed: Arc::clone(&observed),
            sleep_ms: 0,
        })
        .unwrap();

    let mut agent = Agent::new(session, Box::new(backend));
    assert!(agent.streaming_readonly_tool_prefetch());
    agent.set_tools(
        registry,
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::read_only().with_workspace_writes(true),
    );
    agent.set_approval_policy(auto_approve_policy());

    let reply = run_single_prompt(&mut agent, "read write read");
    server.join().unwrap();
    assert_eq!(reply, "ordered prefix");
    assert_eq!(write_calls.load(Ordering::SeqCst), 1);
    assert_eq!(read_calls.load(Ordering::SeqCst), 2);

    let read_1_start = record_time(&starts, "r1");
    let read_2_start = record_time(&starts, "r2");
    let write_finish = record_time(&finishes, "write");
    let done_at = done_sent_at.lock().unwrap().expect("done timestamp");
    assert!(
        read_1_start < done_at,
        "leading readonly call must still prefetch before SSE [DONE]"
    );
    assert_eq!(
        recorded_state(&observed, "r1"),
        0,
        "leading readonly call runs before the write"
    );
    assert!(
        read_2_start >= write_finish,
        "trailing readonly call must wait for the earlier mutating write"
    );
    assert!(
        read_2_start >= done_at,
        "trailing readonly call after a mutating sibling must not prefetch"
    );
    assert_eq!(
        recorded_state(&observed, "r2"),
        1,
        "trailing readonly call must observe post-write state"
    );

    let bodies = captured.lock().unwrap();
    let r2_content = bodies[1]["messages"]
        .as_array()
        .expect("turn 2 messages")
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call_read_2")
        .and_then(|m| m["content"].as_str())
        .expect("r2 tool result message");
    assert!(
        r2_content.contains("\"observed_state\":1"),
        "model must receive post-write r2 result, got: {r2_content}"
    );
}

#[test]
fn streaming_interleaved_empty_arg_headers_prefetch_once_with_final_arguments() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_server = Arc::clone(&captured);

    let server = thread::spawn(move || {
        let (mut stream1, _) = listener.accept().expect("accept turn 1");
        let (_line, body1) = read_http_request(&mut stream1);
        captured_server.lock().unwrap().push(body1);
        write_sse_headers(&mut stream1);
        thread::sleep(Duration::from_millis(10));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-empty-args-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_empty_0",
                                "type": "function",
                                "function": {"name": "read_probe", "arguments": ""}
                            },
                            {
                                "index": 1,
                                "id": "call_empty_1",
                                "type": "function",
                                "function": {"name": "read_probe", "arguments": ""}
                            }
                        ]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(20));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-empty-args-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "planning"},
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(30));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-empty-args-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [
                            {"index": 0, "function": {"arguments": "{\"query\":\"Window\"}"}},
                            {"index": 1, "function": {"arguments": "{\"query\":\"Window\"}"}}
                        ]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(280));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-empty-args-1",
                "model": "test-model",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })
            .to_string(),
        );
        write_sse_data(&mut stream1, "[DONE]");

        let (mut stream2, _) = listener.accept().expect("accept turn 2");
        let (_line, body2) = read_http_request(&mut stream2);
        captured_server.lock().unwrap().push(body2);
        write_sse_headers(&mut stream2);
        write_sse_data(
            &mut stream2,
            &json!({
                "id": "chatcmpl-empty-args-2",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "interleaved ok"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream2, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_arguments: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(RecordingReadTool {
            def: ToolDefinition {
                name: "read_probe".into(),
                description: "readonly probe".into(),
                input_schema: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
                side_effect: ToolSideEffect::ReadOnly,
            },
            calls: Arc::clone(&calls),
            arguments: Arc::clone(&seen_arguments),
        })
        .unwrap();

    let mut agent = Agent::new(session, Box::new(backend));
    assert!(agent.streaming_readonly_tool_prefetch());
    agent.set_tools(
        registry,
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::read_only(),
    );
    agent.set_approval_policy(auto_approve_policy());

    let reply = run_single_prompt(&mut agent, "interleaved empty headers");
    server.join().unwrap();
    assert_eq!(reply, "interleaved ok");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "each interleaved tool call must execute exactly once (no empty-arg prefetch + rerun)"
    );
    let seen = seen_arguments.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for arguments in seen.iter() {
        assert_eq!(
            arguments,
            &json!({"query": "Window"}),
            "prefetch must use the final arguments, never empty `{{}}`"
        );
    }

    let bodies = captured.lock().unwrap();
    let tool_messages: Vec<&str> = bodies[1]["messages"]
        .as_array()
        .expect("turn 2 messages")
        .iter()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert_eq!(tool_messages.len(), 2);
    for content in tool_messages {
        assert!(
            content.contains("\"query\":\"Window\""),
            "model must receive final `Window` query result, got: {content}"
        );
    }
}

fn run_length_cut_complete_read(tool_mode: ToolExecutionMode) -> (usize, String, bool, String) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut stream1, _) = listener.accept().expect("accept turn 1");
        let _ = read_http_request(&mut stream1);
        write_sse_headers(&mut stream1);
        thread::sleep(Duration::from_millis(10));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-len-read-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_len_1",
                            "type": "function",
                            "function": {"name": "read_probe", "arguments": "{}"}
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(80));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-len-read-1",
                "model": "test-model",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "length"}]
            })
            .to_string(),
        );
        write_sse_data(&mut stream1, "[DONE]");

        let (mut stream2, _) = listener.accept().expect("accept turn 2");
        let _ = read_http_request(&mut stream2);
        write_sse_headers(&mut stream2);
        write_sse_data(
            &mut stream2,
            &json!({
                "id": "chatcmpl-len-read-2",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "retried cleanly"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream2, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(TimestampedTool {
            def: ToolDefinition {
                name: "read_probe".into(),
                description: "readonly probe".into(),
                input_schema: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
                side_effect: ToolSideEffect::ReadOnly,
            },
            mode: tool_mode,
            calls: Arc::clone(&calls),
            start_times: Arc::clone(&starts),
            sleep_ms: 10,
        })
        .unwrap();

    let mut agent = Agent::new(session, Box::new(backend));
    agent.set_tools(
        registry,
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::read_only(),
    );
    agent.set_approval_policy(auto_approve_policy());

    let reply = run_single_prompt(&mut agent, "length truncated read");
    assert_eq!(reply, "retried cleanly");
    server.join().unwrap();

    let tool_turn = agent
        .session()
        .turns()
        .iter()
        .find(|t| t.role == TurnRole::Tool)
        .expect("persisted tool result turn");
    let metadata = tool_turn.metadata.as_ref().expect("tool metadata");
    let model_text = metadata
        .get("model_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let is_error = metadata
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let outcome = metadata
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    (calls.load(Ordering::SeqCst), model_text, is_error, outcome)
}

#[test]
fn length_truncated_sequential_read_never_executes_and_reports_not_executed() {
    let (calls, model_text, is_error, outcome) =
        run_length_cut_complete_read(ToolExecutionMode::Sequential);
    assert_eq!(
        calls, 0,
        "Sequential ReadOnly tool must not be speculatively prefetched"
    );
    assert_eq!(outcome, "failed");
    assert!(is_error);
    assert!(
        model_text.contains("output token limit reached"),
        "ledger must keep LimitExceeded context: {model_text}"
    );
    assert!(
        model_text.contains("was not executed"),
        "a genuinely unexecuted truncated call must keep the not-executed message: {model_text}"
    );
}

#[test]
fn length_truncated_parallel_read_discards_speculative_output_with_truthful_ledger() {
    let (calls, model_text, is_error, outcome) =
        run_length_cut_complete_read(ToolExecutionMode::Parallel);
    assert_eq!(
        calls, 1,
        "Parallel ReadOnly tool runs speculatively once before the length cut"
    );
    assert_eq!(outcome, "failed");
    assert!(is_error);
    assert!(
        model_text.contains("output token limit reached"),
        "ledger must keep LimitExceeded context: {model_text}"
    );
    assert!(
        model_text.contains("discarded") && model_text.contains("finish_reason=length"),
        "ledger must report the discarded speculative output honestly: {model_text}"
    );
    assert!(
        !model_text.contains("was not executed"),
        "ledger must not falsely claim the speculative read never executed: {model_text}"
    );
}

#[test]
fn truncated_tool_placeholder_does_not_record_first_complete_tool_call_ms() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut stream1, _) = listener.accept().expect("accept turn 1");
        let _ = read_http_request(&mut stream1);
        write_sse_headers(&mut stream1);
        thread::sleep(Duration::from_millis(10));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-cut-timing-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_cut_1",
                            "type": "function",
                            "function": {"name": "read_probe", "arguments": "{\"query\":"}
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(30));
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-cut-timing-1",
                "model": "test-model",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "length"}]
            })
            .to_string(),
        );
        write_sse_data(&mut stream1, "[DONE]");

        let (mut stream2, _) = listener.accept().expect("accept turn 2");
        let _ = read_http_request(&mut stream2);
        write_sse_headers(&mut stream2);
        write_sse_data(
            &mut stream2,
            &json!({
                "id": "chatcmpl-cut-timing-2",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "short retry"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream2, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(TimestampedTool {
            def: ToolDefinition {
                name: "read_probe".into(),
                description: "readonly probe".into(),
                input_schema: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
                side_effect: ToolSideEffect::ReadOnly,
            },
            mode: ToolExecutionMode::Parallel,
            calls: Arc::clone(&calls),
            start_times: Arc::clone(&starts),
            sleep_ms: 0,
        })
        .unwrap();

    let mut agent = Agent::new(session, Box::new(backend));
    agent.set_tools(
        registry,
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::read_only(),
    );
    agent.set_approval_policy(auto_approve_policy());

    let reply = run_single_prompt(&mut agent, "truncated placeholder timing");
    assert_eq!(reply, "short retry");
    server.join().unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let call_turn = agent
        .session()
        .turns()
        .iter()
        .find(|t| {
            t.role == TurnRole::Assistant
                && t.metadata
                    .as_ref()
                    .and_then(|m| m.get("tool_calls"))
                    .is_some()
        })
        .expect("assistant tool call turn");
    let record = RequestRecord::from_turn_metadata(call_turn.metadata.as_ref().unwrap())
        .expect("request record on tool call turn");
    assert_eq!(
        record.first_complete_tool_call_ms(),
        None,
        "truncated placeholder tool must not contribute first_complete_tool_call_ms"
    );
    assert!(
        record.first_token_ms.is_some(),
        "stream deltas still record legacy first_token_ms"
    );

    let tool_turn = agent
        .session()
        .turns()
        .iter()
        .find(|t| t.role == TurnRole::Tool)
        .expect("persisted tool result turn");
    let metadata = tool_turn.metadata.as_ref().expect("tool metadata");
    assert_eq!(
        metadata.get("outcome").and_then(Value::as_str),
        Some("failed")
    );
    assert_eq!(
        metadata.get("is_error").and_then(Value::as_bool),
        Some(true)
    );
    let model_text = metadata
        .get("model_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(model_text.contains("output token limit reached"));
    assert!(model_text.contains("was not executed"));
}

#[test]
fn anthropic_truncated_tool_placeholder_never_emits_tool_call_done() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let _ = read_http_request(&mut stream);
        write_sse_headers(&mut stream);
        write_sse_data(
            &mut stream,
            &json!({
                "type": "message_start",
                "message": {
                    "id": "msg-cut-1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-5",
                    "content": [],
                    "stop_reason": null,
                    "usage": {"input_tokens": 5, "output_tokens": 1}
                }
            })
            .to_string(),
        );
        write_sse_data(
            &mut stream,
            &json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "tool_use", "id": "cut_1", "name": "read_file", "input": {}}
            })
            .to_string(),
        );
        write_sse_data(
            &mut stream,
            &json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": "{\"query\":"}
            })
            .to_string(),
        );
        write_sse_data(
            &mut stream,
            &json!({"type": "content_block_stop", "index": 0}).to_string(),
        );
        write_sse_data(
            &mut stream,
            &json!({
                "type": "message_delta",
                "delta": {"stop_reason": "max_tokens"},
                "usage": {"output_tokens": 5}
            })
            .to_string(),
        );
        write_sse_data(&mut stream, &json!({"type": "message_stop"}).to_string());
    });

    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "claude-sonnet-4-5",
        OpenAiWireApi::AnthropicMessages,
    )
    .unwrap();
    let turns = vec![Turn::new("u1", TurnRole::User, "cut tool")];
    let tools = vec![ToolDefinition {
        name: "read_file".into(),
        description: "read".into(),
        input_schema: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
        side_effect: ToolSideEffect::ReadOnly,
    }];
    let req = CompletionRequest::new("t1", &turns, None, &tools);
    let binding = backend.request_binding(None).unwrap();
    let scope = make_scope("sess-anthropic-cut", binding);
    let cancelled = || false;
    let mut before_send = |_, _: &RequestScope| Ok(());
    let mut control = RequestControl {
        cancelled: &cancelled,
        deadline: None,
        scope,
        before_send: &mut before_send,
    };
    let mut ready_count = 0_usize;
    let mut done_count = 0_usize;
    let completion = backend
        .complete_with_request_control(req, &mut control, &mut |event| {
            match event {
                ProviderEvent::ToolCallReady { .. } => ready_count += 1,
                ProviderEvent::ToolCallDone { .. } => done_count += 1,
                _ => {}
            }
            Ok(())
        })
        .unwrap();
    server.join().unwrap();

    assert_eq!(completion.stop_reason, zenpi::backend::StopReason::Length);
    assert_eq!(completion.tool_calls.len(), 1);
    assert_eq!(completion.tool_calls[0].id, "cut_1");
    assert_eq!(completion.tool_calls[0].arguments, json!({}));
    assert_eq!(
        ready_count, 0,
        "truncated Anthropic tool placeholder must not emit ToolCallReady"
    );
    assert_eq!(
        done_count, 0,
        "truncated Anthropic tool placeholder must not emit ToolCallDone"
    );
}

#[test]
fn streaming_late_identified_index0_write_never_double_executes_index1_read() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_server = Arc::clone(&captured);

    let server = thread::spawn(move || {
        let (mut stream1, _) = listener.accept().expect("accept turn 1");
        let (_line, body1) = read_http_request(&mut stream1);
        captured_server.lock().unwrap().push(body1);
        write_sse_headers(&mut stream1);
        // Chunk 1: index 0 has empty arguments & NO id/name yet, while index 1 is a complete read!
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-late-id-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [
                            {
                                "index": 0,
                                "type": "function",
                                "function": {"arguments": ""}
                            },
                            {
                                "index": 1,
                                "id": "call_read_after",
                                "type": "function",
                                "function": {"name": "read_probe", "arguments": "{}"}
                            }
                        ]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(220));
        // Chunk 2: index 0 identity + mutating write finally arrive.
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-late-id-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_write_first",
                            "type": "function",
                            "function": {"name": "write_probe", "arguments": "{\"val\":7}"}
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-late-id-1",
                "model": "test-model",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })
            .to_string(),
        );
        write_sse_data(&mut stream1, "[DONE]");

        let (mut stream2, _) = listener.accept().expect("accept turn 2");
        let (_line, body2) = read_http_request(&mut stream2);
        captured_server.lock().unwrap().push(body2);
        write_sse_headers(&mut stream2);
        write_sse_data(
            &mut stream2,
            &json!({
                "id": "chatcmpl-late-id-2",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "single read after write"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream2, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let state = Arc::new(AtomicUsize::new(0));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let read_calls = Arc::new(AtomicUsize::new(0));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let finishes = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(BarrierProbeTool {
            def: ToolDefinition {
                name: "write_probe".into(),
                description: "mutating probe".into(),
                input_schema: json!({"type": "object", "properties": {"val": {"type": "integer"}}}),
                side_effect: ToolSideEffect::WorkspaceWrite,
            },
            mode: ToolExecutionMode::Sequential,
            mutate: true,
            state: Arc::clone(&state),
            calls: Arc::clone(&write_calls),
            starts: Arc::clone(&starts),
            finishes: Arc::clone(&finishes),
            observed: Arc::clone(&observed),
            sleep_ms: 15,
        })
        .unwrap();
    registry
        .register(BarrierProbeTool {
            def: ToolDefinition {
                name: "read_probe".into(),
                description: "readonly probe".into(),
                input_schema: json!({"type": "object"}),
                side_effect: ToolSideEffect::ReadOnly,
            },
            mode: ToolExecutionMode::Parallel,
            mutate: false,
            state: Arc::clone(&state),
            calls: Arc::clone(&read_calls),
            starts: Arc::clone(&starts),
            finishes: Arc::clone(&finishes),
            observed: Arc::clone(&observed),
            sleep_ms: 0,
        })
        .unwrap();

    let mut agent = Agent::new(session, Box::new(backend));
    assert!(agent.streaming_readonly_tool_prefetch());
    agent.set_tools(
        registry,
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::read_only().with_workspace_writes(true),
    );
    agent.set_approval_policy(auto_approve_policy());
    let reply = run_single_prompt(&mut agent, "late index 0 identity");
    server.join().unwrap();

    assert_eq!(reply, "single read after write");
    assert_eq!(write_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        read_calls.load(Ordering::SeqCst),
        1,
        "index 1 read must NOT prefetch before index 0 identity resolves (must run once, not twice)"
    );
    assert_eq!(
        *observed.lock().unwrap(),
        vec![("read".to_owned(), 1)],
    );
}

#[test]
fn streaming_out_of_order_index1_read_before_index0_write_never_double_executes() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut stream1, _) = listener.accept().expect("accept turn 1");
        let _ = read_http_request(&mut stream1);
        write_sse_headers(&mut stream1);
        // Chunk 1: index 1 arrives complete BEFORE index 0 has appeared at all!
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-ooo-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 1,
                            "id": "call_read_ooo",
                            "type": "function",
                            "function": {"name": "read_probe", "arguments": "{}"}
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        thread::sleep(Duration::from_millis(220));
        // Chunk 2: index 0 mutating write arrives later.
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-ooo-1",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_write_ooo",
                            "type": "function",
                            "function": {"name": "write_probe", "arguments": "{\"val\":9}"}
                        }]
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        );
        write_sse_data(
            &mut stream1,
            &json!({
                "id": "chatcmpl-ooo-1",
                "model": "test-model",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })
            .to_string(),
        );
        write_sse_data(&mut stream1, "[DONE]");

        let (mut stream2, _) = listener.accept().expect("accept turn 2");
        let _ = read_http_request(&mut stream2);
        write_sse_headers(&mut stream2);
        write_sse_data(
            &mut stream2,
            &json!({
                "id": "chatcmpl-ooo-2",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "delta": {"content": "ordered single read"},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        );
        write_sse_data(&mut stream2, "[DONE]");
    });

    let dir = tempdir().unwrap();
    let session = SessionStore::open(dir.path().join("session.jsonl")).unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{addr}/v1"),
        None,
        "test-model",
        OpenAiWireApi::ChatCompletions,
    )
    .unwrap();
    let state = Arc::new(AtomicUsize::new(0));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let read_calls = Arc::new(AtomicUsize::new(0));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let finishes = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(BarrierProbeTool {
            def: ToolDefinition {
                name: "write_probe".into(),
                description: "mutating probe".into(),
                input_schema: json!({"type": "object", "properties": {"val": {"type": "integer"}}}),
                side_effect: ToolSideEffect::WorkspaceWrite,
            },
            mode: ToolExecutionMode::Sequential,
            mutate: true,
            state: Arc::clone(&state),
            calls: Arc::clone(&write_calls),
            starts: Arc::clone(&starts),
            finishes: Arc::clone(&finishes),
            observed: Arc::clone(&observed),
            sleep_ms: 15,
        })
        .unwrap();
    registry
        .register(BarrierProbeTool {
            def: ToolDefinition {
                name: "read_probe".into(),
                description: "readonly probe".into(),
                input_schema: json!({"type": "object"}),
                side_effect: ToolSideEffect::ReadOnly,
            },
            mode: ToolExecutionMode::Parallel,
            mutate: false,
            state: Arc::clone(&state),
            calls: Arc::clone(&read_calls),
            starts: Arc::clone(&starts),
            finishes: Arc::clone(&finishes),
            observed: Arc::clone(&observed),
            sleep_ms: 0,
        })
        .unwrap();

    let mut agent = Agent::new(session, Box::new(backend));
    assert!(agent.streaming_readonly_tool_prefetch());
    agent.set_tools(
        registry,
        ToolContext::new(dir.path()).unwrap(),
        SideEffectPolicy::read_only().with_workspace_writes(true),
    );
    agent.set_approval_policy(auto_approve_policy());
    let reply = run_single_prompt(&mut agent, "out of order index 1 before index 0");
    server.join().unwrap();

    assert_eq!(reply, "ordered single read");
    assert_eq!(write_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        read_calls.load(Ordering::SeqCst),
        1,
        "out-of-order index 1 read must NOT prefetch while slot 0 is unseen (must execute once, not twice)"
    );
    assert_eq!(
        *observed.lock().unwrap(),
        vec![("read".to_owned(), 1)],
    );
}

trait CloneForTest<'a> {
    fn clone_for_test(&self) -> CompletionRequest<'a>;
}

impl<'a> CloneForTest<'a> for CompletionRequest<'a> {
    fn clone_for_test(&self) -> CompletionRequest<'a> {
        CompletionRequest {
            turn_id: self.turn_id,
            turns: self.turns,
            model: self.model,
            tools: self.tools,
            instructions: self.instructions,
            metadata: self.metadata,
            attachments: self.attachments,
            response_format: self.response_format,
            max_output_tokens: self.max_output_tokens,
        }
    }
}
