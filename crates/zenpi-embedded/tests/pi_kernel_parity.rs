//! ZPP-003: Owned Rust `pi` Kernel 1:1 Learn-Back Parity Suite.
//!
//! Deterministic, offline, secret-free differential tests pinned against
//! `../pi-mono` / `../pi-agent` commit `bbb61e34a`. Zero real LLM calls and
//! zero API keys are required; SSE fixtures run over loopback `127.0.0.1:0`
//! and agent-loop fixtures use in-process scripted backends.

use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;
use zenpi::{
    approval::{
        ApprovalCoordinator, ApprovalDecision, ApprovalError, ApprovalPolicy, ApprovalRequest,
        ApprovalResponse,
    },
    backend::{
        Backend, BackendError, Completion, CompletionRequest, OpenAiCompatibleBackend,
        OpenAiWireApi, ProviderEvent, RequestControl, StopReason, Usage,
    },
    config::CompactionSettings,
    context::{
        ContextBudget, ContextError, estimate_context_tokens, prepare_semantic_compaction,
        restore_semantic_checkpoint,
    },
    core::{Agent, Turn, TurnInputRequest, TurnRole},
    headless::run_async_streams,
    providers::registry::ModelRegistry,
    session::SessionStore,
    tools::{
        SideEffectPolicy, ToolCall, ToolContext, ToolErrorCode, ToolRegistry, ToolResult,
        ToolSideEffect,
    },
};

fn read_http_request(stream: &mut TcpStream) -> Value {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        bytes.push(byte[0]);
        if bytes.ends_with(b"\r\n\r\n") {
            break bytes.len();
        }
        assert!(bytes.len() < 64 * 1024);
    };
    let headers = String::from_utf8_lossy(&bytes);
    let content_length = headers
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|value| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    bytes.resize(header_end + content_length, 0);
    if content_length > 0 {
        stream.read_exact(&mut bytes[header_end..]).unwrap();
    }
    serde_json::from_slice(&bytes[header_end..]).unwrap()
}

fn chat_sse_event(delta: Value, reason: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-parity-1",
            "model": "fixture-chat",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": reason }],
        })
    )
}

fn run_chat_sse(body: String) -> (Result<Completion, BackendError>, Vec<ProviderEvent>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let backend = OpenAiCompatibleBackend::new(
        format!("http://{}/v1", listener.local_addr().unwrap()),
        None,
        "fixture-chat",
    )
    .unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req = read_http_request(&mut stream);
        assert_eq!(req["stream"], true);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.write_all(body.as_bytes());
    });
    let mut events = Vec::new();
    let turns = [Turn::new("u-1", TurnRole::User, "hello")];
    let result = backend.complete_with_control(
        CompletionRequest::new("turn-1", &turns, None, &[]),
        &|| false,
        &mut |event| {
            events.push(event);
            Ok(())
        },
    );
    server.join().unwrap();
    (result, events)
}

fn finished_chat_sse(content: &str) -> Vec<u8> {
    let mut payload = chat_sse_event(json!({ "content": content }), json!("stop")).into_bytes();
    payload.extend_from_slice(b"data: [DONE]\n\n");
    payload
}

fn write_chunk(stream: &mut TcpStream, payload: &[u8]) {
    write!(stream, "{:x}\r\n", payload.len()).unwrap();
    stream.write_all(payload).unwrap();
    stream.write_all(b"\r\n").unwrap();
}

fn run_chat_sse_tcp(
    timeout: Duration,
    serve: impl FnOnce(&mut TcpStream) + Send + 'static,
) -> (Result<Completion, BackendError>, Vec<ProviderEvent>, Duration) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let backend = OpenAiCompatibleBackend::new_with_settings_and_timeout(
        format!("http://{}/v1", listener.local_addr().unwrap()),
        None,
        "fixture-chat",
        OpenAiWireApi::ChatCompletions,
        None,
        None,
        timeout,
    )
    .unwrap()
    .with_max_retries(0)
    .unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = read_http_request(&mut stream);
        assert_eq!(request["stream"], true);
        serve(&mut stream);
        let _ = stream.flush();
    });
    let mut events = Vec::new();
    let started = Instant::now();
    let result = backend.complete_with_control(
        CompletionRequest::new("turn-sse-tail", &[], None, &[]),
        &|| false,
        &mut |event| {
            events.push(event);
            Ok(())
        },
    );
    let elapsed = started.elapsed();
    drop(backend);
    server.join().unwrap();
    (result, events, elapsed)
}

fn run_anthropic_sse(body: String) -> (Result<Completion, BackendError>, Vec<ProviderEvent>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let backend = OpenAiCompatibleBackend::new_with_wire_api(
        format!("http://{}/v1", listener.local_addr().unwrap()),
        Some("test-key".into()),
        "claude-sonnet-4-6",
        OpenAiWireApi::AnthropicMessages,
    )
    .unwrap()
    .with_model_registry("anthropic".into(), ModelRegistry::default())
    .unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req = read_http_request(&mut stream);
        assert_eq!(req["stream"], true);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.write_all(body.as_bytes());
    });
    let mut events = Vec::new();
    let turns = [Turn::new("u-1", TurnRole::User, "hello")];
    let result = backend.complete_with_control(
        CompletionRequest::new("turn-1", &turns, None, &[]),
        &|| false,
        &mut |event| {
            events.push(event);
            Ok(())
        },
    );
    server.join().unwrap();
    (result, events)
}

fn anthropic_event(name: &str, data: Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

// ============================================================================
// 1. Streaming SSE / Provider Deltas (`pi-mono` openai-completions.ts, anthropic-messages.ts)
// ============================================================================

#[test]
fn chat_sse_accumulates_split_text_reasoning_tool_args_and_usage_chunk() {
    let mut sse = String::new();
    sse.push_str(&chat_sse_event(
        json!({"reasoning_content": "think "}),
        Value::Null,
    ));
    sse.push_str(&chat_sse_event(json!({"content": "hel"}), Value::Null));
    sse.push_str(&chat_sse_event(json!({"content": "lo"}), Value::Null));
    sse.push_str(&chat_sse_event(
        json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":"}}]}),
        Value::Null,
    ));
    sse.push_str(&chat_sse_event(
        json!({"tool_calls": [{"index": 0, "id": "", "function": {"name": "", "arguments": "\"src/lib.rs\"}"}}]}),
        json!("tool_calls"),
    ));
    sse.push_str(&format!(
        "data: {}\n\n",
        json!({"id":"chatcmpl-parity-1","model":"fixture-chat","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":8,"total_tokens":20}})
    ));
    sse.push_str("data: [DONE]\n\n");

    let (result, events) = run_chat_sse(sse);
    let completion = result.unwrap();
    assert_eq!(completion.content, "hello");
    assert_eq!(completion.stop_reason, StopReason::ToolUse);
    assert_eq!(completion.tool_calls.len(), 1);
    assert_eq!(completion.tool_calls[0].id, "call_1");
    assert_eq!(completion.tool_calls[0].name, "read_file");
    assert_eq!(
        completion.tool_calls[0].arguments,
        json!({"path": "src/lib.rs"})
    );
    assert_eq!(completion.usage.unwrap().total_tokens, 20);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ProviderEvent::ReasoningDelta { delta } if delta == "think "))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ProviderEvent::TextDone { text } if text == "hello"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ProviderEvent::ToolCallDone { call } if call.id == "call_1"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ProviderEvent::Completed { .. }))
    );
}

#[test]
fn chat_sse_rejects_done_without_finish_reason_trailing_data_and_error_events() {
    // pi-mono openai-completions.ts:692 — missing finish_reason fails closed.
    let no_finish = format!(
        "{}data: [DONE]\n\n",
        chat_sse_event(json!({"content": "partial"}), Value::Null)
    );
    let (err, events) = run_chat_sse(no_finish);
    assert!(
        matches!(err, Err(BackendError::InvalidResponse(ref msg)) if msg.contains("finish_reason"))
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ProviderEvent::Completed { .. }))
    );

    // A stream with no frames at all before `[DONE]` cannot complete.
    let (err, events) = run_chat_sse("data: [DONE]\n\n".into());
    assert!(matches!(err, Err(BackendError::InvalidResponse(ref msg)) if msg.contains("finish_reason")));
    assert!(!events.iter().any(|e| matches!(e, ProviderEvent::Completed { .. })));

    // Data after [DONE] fails closed.
    let after_done = format!(
        "{}data: [DONE]\n\n{}",
        chat_sse_event(json!({"content": "ok"}), json!("stop")),
        chat_sse_event(json!({"content": "smuggled"}), Value::Null)
    );
    let (err, _) = run_chat_sse(after_done);
    assert!(matches!(err, Err(BackendError::InvalidResponse(ref msg)) if msg.contains("[DONE]")));

    // In-stream error event terminates without Completed.
    let in_stream_err = format!(
        "{}data: {{\"error\":{{\"type\":\"server_error\",\"message\":\"boom\"}}}}\n\n",
        chat_sse_event(json!({"content": "hi"}), Value::Null)
    );
    let (err, events) = run_chat_sse(in_stream_err);
    assert!(matches!(err, Err(BackendError::InvalidResponse(ref msg)) if msg.contains("boom")));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ProviderEvent::Completed { .. }))
    );

    // Unterminated SSE frame at EOF fails closed.
    let partial_frame = format!(
        "data: {}",
        json!({"id":"chatcmpl-1","model":"fixture-chat","choices":[{"index":0,"delta":{"content":"x"},"finish_reason":"stop"}]})
    );
    let (err, _) = run_chat_sse(partial_frame);
    assert!(
        matches!(err, Err(BackendError::InvalidResponse(ref msg)) if msg.contains("partial SSE frame"))
    );
}

const CHUNKED_SSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";

#[test]
fn chat_sse_chunked_keepalive_reuses_one_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let backend = OpenAiCompatibleBackend::new(
        format!("http://{}/v1", listener.local_addr().unwrap()),
        None,
        "fixture-chat",
    )
    .unwrap()
    .with_max_retries(0)
    .unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        // Any reconnect must fail, so all three requests must reach this socket.
        drop(listener);
        for i in 0..3 {
            assert_eq!(read_http_request(&mut stream)["stream"], true);
            stream.write_all(CHUNKED_SSE).unwrap();
            let mut payload = finished_chat_sse(&format!("pooled-{i}"));
            if i == 0 {
                // Push the HTTP terminator beyond both ureq and SSE read buffers.
                payload.extend_from_slice(&b": keepalive\n\n".repeat(12_000));
            }
            write_chunk(&mut stream, &payload);
            if i == 1 {
                stream.flush().unwrap();
                thread::sleep(Duration::from_millis(80));
            }
            stream.write_all(b"0\r\n\r\n").unwrap();
        }
    });
    for i in 0..3 {
        let mut completed = 0;
        let result = backend
            .complete_with_control(
                CompletionRequest::new("turn-reuse", &[], None, &[]),
                &|| false,
                &mut |event| {
                    completed += usize::from(matches!(event, ProviderEvent::Completed { .. }));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(result.content, format!("pooled-{i}"));
        assert_eq!(completed, 1);
    }
    server.join().unwrap();
}

#[test]
fn chat_sse_done_tail_is_bounded_and_errors_before_completion_are_not_swallowed() {
    for chunked in [true, false] {
        let (result, _, elapsed) = run_chat_sse_tcp(Duration::from_secs(3), move |stream| {
            let payload = finished_chat_sse("held-open");
            if chunked {
                stream.write_all(CHUNKED_SSE).unwrap();
                write_chunk(stream, &payload);
            } else {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
                    .unwrap();
                stream.write_all(&payload).unwrap();
            }
            stream.flush().unwrap();
            match stream.read(&mut [0]) {
                Ok(0) => (),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
                other => panic!("incomplete framing must close the connection: {other:?}"),
            }
        });
        assert_eq!(result.unwrap().content, "held-open");
        assert!(elapsed < Duration::from_millis(900), "tail hung for {elapsed:?}");
    }

    let truncation = run_chat_sse_tcp(Duration::from_secs(3), |stream| {
        stream.write_all(CHUNKED_SSE).unwrap();
        write_chunk(stream, &finished_chat_sse("truncated-tail"));
        stream.write_all(b"80\r\ndata: partial").unwrap();
    });
    let timeout = run_chat_sse_tcp(Duration::from_millis(150), |stream| {
        stream.write_all(CHUNKED_SSE).unwrap();
        write_chunk(
            stream,
            chat_sse_event(json!({"content":"stalled"}), Value::Null).as_bytes(),
        );
        let _ = stream.read(&mut [0]);
    });
    for (result, events, _) in [truncation, timeout] {
        assert!(matches!(result, Err(BackendError::InvalidResponse(_))), "{result:?}");
        assert!(!events.iter().any(|e| matches!(e, ProviderEvent::Completed { .. })));
    }
}

#[test]
fn anthropic_sse_enforces_message_stop_error_framing_and_malformed_tool_json() {
    let start = anthropic_event(
        "message_start",
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":0}}}),
    );

    // pi-mono anthropic-messages.ts:498 — missing message_stop fails closed.
    let truncated_stream = format!(
        "{start}{}{}{}",
        anthropic_event(
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})
        ),
        anthropic_event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}})
        ),
        anthropic_event(
            "content_block_stop",
            json!({"type":"content_block_stop","index":0})
        ),
    );
    let (err, events) = run_anthropic_sse(truncated_stream);
    assert!(
        matches!(err, Err(BackendError::InvalidResponse(ref msg)) if msg.contains("message_stop"))
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ProviderEvent::Completed { .. }))
    );

    // pi-mono anthropic-messages.ts:473 — SSE error event fails closed.
    let error_stream = format!(
        "{start}{}",
        anthropic_event(
            "error",
            json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}})
        ),
    );
    let (err, _) = run_anthropic_sse(error_stream);
    assert!(matches!(err, Err(BackendError::InvalidResponse(ref msg)) if msg.contains("busy")));

    // Malformed tool JSON under non-truncated tool_use fails closed.
    let bad_tool = format!(
        "{start}{}{}{}{}{}{}",
        anthropic_event(
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}})
        ),
        anthropic_event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a.rs"}})
        ),
        anthropic_event(
            "content_block_stop",
            json!({"type":"content_block_stop","index":0})
        ),
        anthropic_event(
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}})
        ),
        anthropic_event("message_stop", json!({"type":"message_stop"})),
        "",
    );
    let (err, _) = run_anthropic_sse(bad_tool);
    assert!(
        matches!(err, Err(BackendError::InvalidResponse(ref msg)) if msg.contains("malformed Anthropic tool input JSON"))
    );

    // Truncated tool JSON under max_tokens surfaces StopReason::Length cleanly.
    let length_tool = format!(
        "{start}{}{}{}{}{}",
        anthropic_event(
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}})
        ),
        anthropic_event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a.rs"}})
        ),
        anthropic_event(
            "content_block_stop",
            json!({"type":"content_block_stop","index":0})
        ),
        anthropic_event(
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":16}})
        ),
        anthropic_event("message_stop", json!({"type":"message_stop"})),
    );
    let (res, _) = run_anthropic_sse(length_tool);
    let completion = res.unwrap();
    assert_eq!(completion.stop_reason, StopReason::Length);
    assert_eq!(completion.tool_calls.len(), 1);
    assert_eq!(completion.tool_calls[0].arguments, json!({}));
}

// ============================================================================
// 2. Tool-Call Error Framing & Length Truncation (`pi-mono` agent-loop.ts:231)
// ============================================================================

#[test]
fn chat_sse_rejects_malformed_tool_args_and_salvages_length_truncated_call_as_length_stop() {
    let malformed = format!(
        "{}data: [DONE]\n\n",
        chat_sse_event(
            json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":"}}]}),
            json!("tool_calls"),
        )
    );
    let (err, _) = run_chat_sse(malformed);
    assert!(
        matches!(err, Err(BackendError::InvalidResponse(ref msg)) if msg.contains("invalid tool call arguments"))
    );

    let mut truncated = String::new();
    truncated.push_str(&chat_sse_event(
        json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"secret.txt\",\"content\":\"half"}}]}),
        Value::Null,
    ));
    // Fragment cut off before ID/name has nothing to answer and is dropped.
    truncated.push_str(&chat_sse_event(
        json!({"tool_calls": [{"index": 1, "function": {"arguments": "{\"x\":"}}]}),
        json!("length"),
    ));
    truncated.push_str("data: [DONE]\n\n");
    let (res, _) = run_chat_sse(truncated);
    let completion = res.unwrap();
    assert_eq!(completion.stop_reason, StopReason::Length);
    assert_eq!(completion.tool_calls.len(), 1);
    assert_eq!(completion.tool_calls[0].id, "c1");
    assert_eq!(completion.tool_calls[0].arguments, json!({}));
}

struct ScriptedBackend {
    responses: Mutex<VecDeque<Result<Completion, BackendError>>>,
    seen_turns: Arc<Mutex<Vec<Vec<Turn>>>>,
}

impl ScriptedBackend {
    fn new(responses: Vec<Result<Completion, BackendError>>) -> (Self, Arc<Mutex<Vec<Vec<Turn>>>>) {
        let seen_turns = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                responses: Mutex::new(VecDeque::from(responses)),
                seen_turns: seen_turns.clone(),
            },
            seen_turns,
        )
    }
}

impl Backend for ScriptedBackend {
    fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        self.seen_turns.lock().unwrap().push(request.turns.to_vec());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted response")
    }

    fn complete_with_request_control(
        &self,
        request: CompletionRequest<'_>,
        control: &mut RequestControl<'_>,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        if (control.cancelled)() {
            return Err(BackendError::Cancelled);
        }
        let completion = self.complete(request)?;
        if (control.cancelled)() {
            return Err(BackendError::Cancelled);
        }
        if !completion.content.is_empty() {
            sink(ProviderEvent::TextDelta {
                delta: completion.content.clone(),
            })?;
        }
        Ok(completion)
    }

    fn name(&self) -> &'static str {
        "scripted-parity"
    }
}

#[test]
fn agent_refuses_to_execute_tool_calls_from_length_truncated_response() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("must_not_exist.txt");
    let (backend, seen_turns) = ScriptedBackend::new(vec![
        Ok(Completion {
            content: "partial".into(),
            tool_calls: vec![ToolCall {
                id: "call_trunc".into(),
                name: "write_file".into(),
                arguments: json!({"path": "must_not_exist.txt", "content": "corrupt"}),
            }],
            stop_reason: StopReason::Length,
            ..Completion::default()
        }),
        Ok(Completion {
            content: "retried cleanly".into(),
            stop_reason: StopReason::Stop,
            ..Completion::default()
        }),
    ]);

    let mut agent = Agent::new(
        SessionStore::open_in_workspace(dir.path().join("s.jsonl"), dir.path()).unwrap(),
        Box::new(backend),
    );
    let registry = ToolRegistry::with_all_builtins().unwrap();
    let context = ToolContext::new(dir.path()).unwrap();
    agent.set_tools(registry, context, SideEffectPolicy::all_builtins());

    let result = agent.process(TurnInputRequest::new("write file")).unwrap();
    assert_eq!(result.assistant.unwrap().content, "retried cleanly");
    assert!(!target.exists(), "truncated tool call must never execute");

    let recorded = seen_turns.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    let tool_msg = recorded[1]
        .iter()
        .find(|turn| turn.role == TurnRole::Tool)
        .expect("error tool result must be fed back to model");
    assert!(tool_msg.content.contains("output token limit reached"));
    assert_eq!(tool_msg.metadata.as_ref().unwrap()["is_error"], true);
}

// ============================================================================
// 3. Auto-Compaction Boundaries (`pi-mono` compaction.ts:findCutPoint, estimate.ts)
// ============================================================================

#[test]
fn compaction_preserves_system_and_tool_pairs_without_orphan_tool_results() {
    let sys = Turn::new("sys-0", TurnRole::System, "system rules");
    let u1 = Turn::with_parent("u-1", "sys-0", TurnRole::User, "x".repeat(400));
    let mut a1 = Turn::with_parent("a-1", "u-1", TurnRole::Assistant, "calling tool");
    a1.metadata = Some(json!({
        "tool_calls": [{"id": "c-1", "name": "read_file", "arguments": {"path": "src/core.rs"}}]
    }));
    let mut t1 = Turn::with_parent("t-1", "u-1", TurnRole::Tool, "y".repeat(400));
    t1.metadata = Some(json!({
        "tool_call_id": "c-1", "tool_name": "read_file", "outcome": "succeeded"
    }));
    let u2 = Turn::with_parent("u-2", "t-1", TurnRole::User, "z".repeat(400));
    let a2 = Turn::with_parent("a-2", "u-2", TurnRole::Assistant, "w".repeat(200));
    let turns = vec![sys, u1, a1, t1, u2, a2];

    let plan = prepare_semantic_compaction(&turns, "sess-1", "linear", 120, &|| false).unwrap();
    // Cut must land on a user or completed assistant turn, never on t-1.
    assert_ne!(turns[plan.source_end()].role, TurnRole::Tool);
    assert!(plan.source_end() >= 4, "must not split a-1 from t-1");

    let usage = Usage {
        input_tokens: 50,
        output_tokens: 20,
        total_tokens: 70,
        ..Usage::default()
    };
    let budget = ContextBudget {
        max_tokens: 2000,
        reserved_output_tokens: 200,
    };
    let checkpoint = plan
        .finalize(
            &turns,
            "summary of prior turn".into(),
            "mock".into(),
            "mock-model".into(),
            usage,
            budget,
            &|| false,
        )
        .unwrap();
    assert_eq!(checkpoint.read_files, vec!["src/core.rs".to_owned()]);

    let restored =
        restore_semantic_checkpoint(&turns, &checkpoint, "sess-1", "linear", budget).unwrap();
    assert_eq!(restored[0].role, TurnRole::System);
    assert_eq!(restored[0].content, "system rules");
    // No tool result appears without its preceding assistant tool call.
    for (idx, turn) in restored.iter().enumerate() {
        if turn.role == TurnRole::Tool {
            let call_id = turn.metadata.as_ref().unwrap()["tool_call_id"]
                .as_str()
                .unwrap();
            assert!(restored[..idx].iter().any(|prev| {
                prev.role == TurnRole::Assistant
                    && prev
                        .metadata
                        .as_ref()
                        .and_then(|m| m["tool_calls"].as_array())
                        .is_some_and(|calls| calls.iter().any(|c| c["id"] == call_id))
            }));
        }
    }

    // Split-turn compaction (tail starts with assistant) forces summary role User.
    let mut u_split = Turn::with_parent("u-s", "sys-0", TurnRole::User, "ask");
    u_split.content = "q".repeat(400);
    let a_split_1 = Turn::with_parent("a-s1", "u-s", TurnRole::Assistant, "r".repeat(400));
    let a_split_2 = Turn::with_parent("a-s2", "a-s1", TurnRole::Assistant, "s".repeat(400));
    let split_turns = vec![
        Turn::new("sys-0", TurnRole::System, "rules"),
        u_split,
        a_split_1,
        a_split_2,
    ];
    let split_plan =
        prepare_semantic_compaction(&split_turns, "sess-1", "linear", 80, &|| false).unwrap();
    assert_eq!(
        split_turns[split_plan.source_end()].role,
        TurnRole::Assistant
    );
    let split_cp = split_plan
        .finalize(
            &split_turns,
            "split summary".into(),
            "mock".into(),
            "mock-model".into(),
            usage,
            budget,
            &|| false,
        )
        .unwrap();
    let split_restored =
        restore_semantic_checkpoint(&split_turns, &split_cp, "sess-1", "linear", budget).unwrap();
    assert_eq!(split_restored[0].role, TurnRole::System);
    assert_eq!(split_restored[1].role, TurnRole::User);
    assert_eq!(split_restored[2].role, TurnRole::Assistant);

    // Unresolved tool call must never be placed inside the summarized prefix:
    // findCutPoint backs up to keep a-bad in the retained tail, and when no
    // earlier cut exists (or keep_recent_tokens forces cutting after it),
    // prepare_semantic_compaction returns InvalidCheckpoint.
    let mut unresolved_call = Turn::with_parent("a-bad", "u-1", TurnRole::Assistant, "");
    unresolved_call.metadata = Some(json!({
        "tool_calls": [{"id": "c-missing", "name": "read_file", "arguments": {"path": "x"}}]
    }));
    let broken = vec![
        Turn::new("u-1", TurnRole::User, "x".repeat(400)),
        unresolved_call.clone(),
        Turn::with_parent("u-2", "u-1", TurnRole::User, "y".repeat(400)),
    ];
    let backed_up =
        prepare_semantic_compaction(&broken, "sess-1", "linear", 50, &|| false).unwrap();
    assert_eq!(
        backed_up.source_end(),
        1,
        "unresolved call must remain in retained tail"
    );
    let no_safe_cut = vec![
        Turn::new("u-1", TurnRole::User, "x".repeat(16)),
        unresolved_call,
        Turn::with_parent("u-2", "u-1", TurnRole::User, "y".repeat(400)),
    ];
    let res = prepare_semantic_compaction(&no_safe_cut, "sess-1", "linear", 200, &|| false);
    assert!(matches!(res, Err(ContextError::InvalidCheckpoint)));

    // estimate_context_tokens uses the latest usable real assistant usage anchor.
    let mut anchored = Turn::new("a-ok", TurnRole::Assistant, "ok");
    anchored.metadata =
        Some(json!({"usage": {"input_tokens": 500, "output_tokens": 25, "total_tokens": 525}}));
    let trailing = Turn::new("u-tail", TurnRole::User, "a".repeat(80));
    let est_turns = vec![
        Turn::new("u-head", TurnRole::User, "hi"),
        anchored,
        trailing,
    ];
    assert_eq!(estimate_context_tokens(&est_turns, 10, &|_| true), 525 + 24);
    assert_eq!(
        estimate_context_tokens(&est_turns, 10, &|t| t.id != "a-ok"),
        zenpi::context::estimate_tokens(&est_turns).input_tokens + 10
    );
}

#[test]
fn context_overflow_triggers_single_auto_compaction_and_retry() {
    let dir = tempdir().unwrap();
    let mut store =
        SessionStore::open_in_workspace(dir.path().join("ovf.jsonl"), dir.path()).unwrap();
    store
        .append_turn(Turn::new("u-1", TurnRole::User, "a".repeat(400)))
        .unwrap();
    store
        .append_turn(Turn::with_parent(
            "a-1",
            "u-1",
            TurnRole::Assistant,
            "b".repeat(400),
        ))
        .unwrap();
    store
        .append_turn(Turn::with_parent(
            "u-2",
            "a-1",
            TurnRole::User,
            "c".repeat(400),
        ))
        .unwrap();
    store
        .append_turn(Turn::with_parent(
            "a-2",
            "u-2",
            TurnRole::Assistant,
            "d".repeat(400),
        ))
        .unwrap();

    let (backend, _seen) = ScriptedBackend::new(vec![
        // 1. Initial turn request overflows context.
        Err(BackendError::ContextOverflow {
            message: "context length exceeded".into(),
        }),
        // 2. Semantic compaction summary call succeeds.
        Ok(Completion {
            content: "## Goal\nContinue work.".into(),
            model: Some("mock-model".into()),
            usage: Some(Usage {
                input_tokens: 100,
                output_tokens: 12,
                total_tokens: 112,
                ..Usage::default()
            }),
            stop_reason: StopReason::Stop,
            ..Completion::default()
        }),
        // 3. Single retry succeeds.
        Ok(Completion {
            content: "recovered after compaction".into(),
            stop_reason: StopReason::Stop,
            ..Completion::default()
        }),
    ]);

    let mut agent = Agent::new(store, Box::new(backend));
    agent.set_context_budget(ContextBudget {
        max_tokens: 4096,
        reserved_output_tokens: 512,
    });
    agent.set_compaction_settings(CompactionSettings {
        enabled: true,
        reserve_tokens: 512,
        keep_recent_tokens: 100,
        auto_compact_tokens: None,
    });

    let result = agent
        .process(TurnInputRequest::new("e".repeat(400)))
        .unwrap();
    assert_eq!(
        result.assistant.unwrap().content,
        "recovered after compaction"
    );
    assert!(
        agent
            .session()
            .events()
            .iter()
            .any(|event| event["type"] == "semantic_checkpoint")
    );
}

// ============================================================================
// 4. Session Tree Branching, Cursor Stability & Gap Repair (Fixes Defects 1 & 4)
// ============================================================================

#[test]
fn session_tree_branching_fork_cursor_and_repair_gaps_stay_isolated() {
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("tree.jsonl");
    let mut store = SessionStore::open_in_workspace(&src_path, dir.path()).unwrap();
    store.enable_tree(Default::default(), &|| false).unwrap();

    store
        .append_turn(Turn::new("u-1", TurnRole::User, "root prompt"))
        .unwrap();
    let leaf_u1 = store.active_tree_leaf().unwrap().to_owned();

    // Branch A has an unanswered assistant tool call (simulated crash).
    let mut a_unanswered = Turn::with_parent("a-branch-a", "u-1", TurnRole::Assistant, "");
    a_unanswered.metadata = Some(json!({
        "tool_calls": [{"id": "call-orphan", "name": "read_file", "arguments": {"path": "x"}}]
    }));
    store.append_turn(a_unanswered).unwrap();
    let leaf_branch_a = store.active_tree_leaf().unwrap().to_owned();

    // Invalid selection must leave cursor intact.
    assert!(
        store
            .select_tree_leaf(Some("does-not-exist"), &|| false)
            .is_err()
    );
    assert_eq!(store.active_tree_leaf(), Some(leaf_branch_a.as_str()));

    // Switch back to u-1 and start Branch B.
    assert!(store.select_tree_leaf(Some(&leaf_u1), &|| false).unwrap());
    assert!(!store.select_tree_leaf(Some(&leaf_u1), &|| false).unwrap());
    store
        .append_turn(Turn::with_parent("u-2b", "u-1", TurnRole::User, "branch b"))
        .unwrap();
    let leaf_branch_b = store.active_tree_leaf().unwrap().to_owned();
    assert_ne!(store.selected_tree_branch(), "linear");

    // Forking Branch B succeeds atomically and does not move source cursor.
    let fork_path = dir.path().join("fork-b.jsonl");
    let fork = store
        .fork_at_tree_leaf(Some(&leaf_branch_b), &fork_path, &|| false)
        .unwrap();
    assert_eq!(store.active_tree_leaf(), Some(leaf_branch_b.as_str()));
    assert_eq!(fork.turns().len(), 2);
    assert!(fork_path.exists());
    // Refuses to overwrite existing destination.
    assert!(
        store
            .fork_at_tree_leaf(Some(&leaf_branch_b), &fork_path, &|| false)
            .is_err()
    );
    // Refuses to fork unfinished tool call on Branch A.
    assert!(
        store
            .fork_at_tree_leaf(
                Some(&leaf_branch_a),
                dir.path().join("fork-a.jsonl"),
                &|| false
            )
            .is_err()
    );
    drop(fork);

    // Defect 1 regression: repair_transcript_gaps() on Branch B must NOT synthesize
    // an orphan tool result for Branch A's unanswered call.
    let mut agent = Agent::with_echo(store);
    assert_eq!(agent.repair_transcript_gaps().unwrap(), 0);
    assert_eq!(agent.selected_history().unwrap().len(), 2);

    // Switching to root reset (None) also must not fail repair_transcript_gaps().
    agent
        .session_mut()
        .select_tree_leaf(None, &|| false)
        .unwrap();
    agent
        .session_mut()
        .append_turn(Turn::new("u-alt-root", TurnRole::User, "alt root"))
        .unwrap();
    assert_eq!(agent.repair_transcript_gaps().unwrap(), 0);

    // Switching back to Branch A repairs ONLY Branch A's unanswered call.
    agent
        .session_mut()
        .select_tree_leaf(Some(&leaf_branch_a), &|| false)
        .unwrap();
    assert_eq!(agent.repair_transcript_gaps().unwrap(), 1);
    let repaired = agent.selected_history().unwrap();
    assert_eq!(repaired.last().unwrap().role, TurnRole::Tool);
    assert_eq!(
        repaired.last().unwrap().metadata.as_ref().unwrap()["tool_call_id"],
        "call-orphan"
    );
    assert_eq!(agent.repair_transcript_gaps().unwrap(), 0);
}

// ============================================================================
// 5. Headless LF-JSONL v2 Replay & Idempotency
// ============================================================================

#[derive(Clone, Default)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn parse_jsonl(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn headless_v2_from_sequence_replay_bounds_and_idempotency() {
    let dir = tempdir().unwrap();
    let session_path = dir.path().join("headless.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&session_path).unwrap());

    let (stdin_tx, stdin_rx) = mpsc::channel();
    let writer = SharedWriter::default();
    let captured = writer.clone();
    let host = thread::spawn(move || {
        run_async_streams(
            agent,
            ChannelReader {
                rx: stdin_rx,
                buf: Vec::new(),
                pos: 0,
            },
            writer,
        )
    });

    let send_line = |v: Value| {
        stdin_tx.send(format!("{v}\n").into_bytes()).unwrap();
    };
    let wait_for = |pred: &dyn Fn(&[Value]) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let lines = parse_jsonl(&captured.0.lock().unwrap());
            if pred(&lines) {
                return lines;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for lines: {lines:?}"
            );
            thread::sleep(Duration::from_millis(2));
        }
    };

    send_line(json!({"schema_version": 2, "type": "prompt", "id": "p1", "text": "hello"}));
    wait_for(&|ls| {
        ls.iter()
            .any(|l| l["type"] == "response" && l["id"] == "p1")
    });

    send_line(json!({"schema_version": 2, "type": "prompt", "id": "p1", "text": "hello"}));
    wait_for(&|ls| {
        ls.iter()
            .filter(|l| l["type"] == "response" && l["id"] == "p1")
            .count()
            >= 2
    });

    send_line(json!({"schema_version": 2, "type": "prompt", "id": "p1", "text": "changed"}));
    wait_for(&|ls| {
        ls.iter()
            .filter(|l| l["type"] == "response" && l["id"] == "p1")
            .count()
            >= 3
    });

    send_line(json!({"schema_version": 2, "type": "resume", "id": "r0", "from_sequence": 0}));
    let lines = wait_for(&|ls| {
        ls.iter()
            .any(|l| l["type"] == "response" && l["id"] == "r0")
    });
    drop(stdin_tx);
    host.join().unwrap().unwrap();

    let p1_responses: Vec<_> = lines
        .iter()
        .filter(|line| line["type"] == "response" && line["id"] == "p1")
        .collect();
    assert_eq!(p1_responses.len(), 3);
    assert_eq!(p1_responses[0]["success"], true);
    assert_eq!(p1_responses[1]["success"], true);
    assert_eq!(p1_responses[2]["success"], false);
    assert_eq!(
        p1_responses[2]["code"], "request_id_conflict",
        "reusing request id with modified payload must be rejected: {p1_responses:?}"
    );

    let r0 = lines
        .iter()
        .find(|line| line["type"] == "response" && line["id"] == "r0")
        .unwrap();
    assert_eq!(r0["success"], true);
    assert_eq!(r0["data"]["replay_gap"], false);
    assert_eq!(r0["data"]["from_sequence"], 0);
    let replayed = r0["data"]["replayed"].as_u64().unwrap();
    let next_seq = r0["data"]["next_sequence"].as_u64().unwrap();
    assert!(replayed > 0);
    assert_eq!(replayed, next_seq);

    // Reopen and query caught-up and ahead cursors.
    let agent2 = Agent::with_echo(SessionStore::open(&session_path).unwrap());
    let input2 = [
        json!({"schema_version": 2, "type": "resume", "id": "r_caught", "from_sequence": next_seq}),
        json!({"schema_version": 2, "type": "resume", "id": "r_ahead", "from_sequence": next_seq + 5}),
    ]
    .into_iter()
    .map(|v| format!("{v}\n"))
    .collect::<String>();
    let writer2 = SharedWriter::default();
    let captured2 = writer2.clone();
    run_async_streams(agent2, std::io::Cursor::new(input2), writer2).unwrap();
    let lines2 = parse_jsonl(&captured2.0.lock().unwrap());

    let r_caught = lines2.iter().find(|l| l["id"] == "r_caught").unwrap();
    assert_eq!(r_caught["data"]["replayed"], 0);
    assert_eq!(r_caught["data"]["replay_gap"], false);

    let r_ahead = lines2.iter().find(|l| l["id"] == "r_ahead").unwrap();
    assert_eq!(r_ahead["data"]["replayed"], 0);
    assert_eq!(r_ahead["data"]["replay_gap"], true);
}

// ============================================================================
// 6. `stale_preview` Approval Hashing & Mismatch Rejection
// ============================================================================

#[test]
fn approval_digest_binds_preview_and_execute_approved_rejects_stale_workspace() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("target.txt");
    fs::write(&file, "before\n").unwrap();

    let registry = ToolRegistry::with_all_builtins().unwrap();
    let context = ToolContext::new(dir.path()).unwrap();
    let call = ToolCall {
        id: "call-edit".into(),
        name: "write_file".into(),
        arguments: json!({"path": "target.txt", "content": "after\n"}),
    };
    let preview = registry.approval_preview(&context, &call).unwrap().unwrap();
    let req = ApprovalRequest {
        request_id: "appr-1".into(),
        turn_id: "turn-1".into(),
        call_id: call.id.clone(),
        tool: call.name.clone(),
        side_effect: ToolSideEffect::WorkspaceWrite,
        arguments: call.arguments.clone(),
        preview: Some(preview.clone()),
        origin: Default::default(),
        policy_digest: Some("a".repeat(64)),
        lease_id: None,
    };
    let expected_digest = req.digest().unwrap();

    // Any argument or policy mutation alters the approval digest.
    let mut tampered = req.clone();
    tampered.arguments = json!({"path": "target.txt", "content": "evil\n"});
    assert_ne!(tampered.digest().unwrap(), expected_digest);
    let mut tampered_policy = req.clone();
    tampered_policy.policy_digest = Some("b".repeat(64));
    assert_ne!(tampered_policy.digest().unwrap(), expected_digest);

    // Mismatched digest is rejected without consuming the pending request.
    let coordinator = ApprovalCoordinator::new();
    let wait_coord = coordinator.clone();
    let handle = thread::spawn(move || {
        let mut policy = ApprovalPolicy::default();
        wait_coord.request_response(req, &mut policy, &|| false)
    });
    while !coordinator.is_pending("appr-1") {
        thread::yield_now();
    }
    let wrong = coordinator.respond_with_digest(
        ApprovalResponse {
            request_id: "appr-1".into(),
            decision: ApprovalDecision::Allow,
            remember: false,
            message: None,
        },
        &"0".repeat(64),
    );
    assert!(matches!(wrong, Err(ApprovalError::Invalid(ref msg)) if msg.contains("mismatch")));
    assert!(coordinator.is_pending("appr-1"));
    coordinator
        .respond_with_digest(
            ApprovalResponse {
                request_id: "appr-1".into(),
                decision: ApprovalDecision::Allow,
                remember: false,
                message: None,
            },
            &expected_digest,
        )
        .unwrap();
    assert_eq!(
        handle.join().unwrap().unwrap().decision,
        ApprovalDecision::Allow
    );

    // Modifying the file after preview generation rejects execution with StalePreview.
    fs::write(&file, "concurrent edit\n").unwrap();
    let outcome = registry.execute_approved(
        &context,
        SideEffectPolicy::all_builtins(),
        call,
        Some(&preview),
    );
    match outcome {
        ToolResult::Error { error, .. } => assert_eq!(error.code, ToolErrorCode::StalePreview),
        other => panic!("expected StalePreview error, got {other:?}"),
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "concurrent edit\n");
}

// ============================================================================
// 7. Fast Cancel Propagation (`<= 250 ms`)
// ============================================================================

struct BlockingBackend {
    started: mpsc::Sender<()>,
    saw_cancel: Arc<AtomicBool>,
}

impl Backend for BlockingBackend {
    fn complete(&self, _request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        Err(BackendError::Configuration("expected control path".into()))
    }

    fn complete_with_request_control(
        &self,
        _request: CompletionRequest<'_>,
        control: &mut RequestControl<'_>,
        _sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        let _ = self.started.send(());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if (control.cancelled)() {
                self.saw_cancel.store(true, Ordering::SeqCst);
                return Err(BackendError::Cancelled);
            }
            thread::sleep(Duration::from_millis(5));
        }
        Err(BackendError::Transport("cancel never arrived".into()))
    }

    fn name(&self) -> &'static str {
        "blocking-parity"
    }
}

struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = (self.buf.len() - self.pos).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn headless_cancel_and_approval_cancel_propagate_within_250ms() {
    let dir = tempdir().unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let agent = Agent::new(
        SessionStore::open(dir.path().join("cancel.jsonl")).unwrap(),
        Box::new(BlockingBackend {
            started: started_tx,
            saw_cancel: saw_cancel.clone(),
        }),
    );

    let (stdin_tx, stdin_rx) = mpsc::channel();
    let writer = SharedWriter::default();
    let captured = writer.clone();
    let host = thread::spawn(move || {
        run_async_streams(
            agent,
            ChannelReader {
                rx: stdin_rx,
                buf: Vec::new(),
                pos: 0,
            },
            writer,
        )
    });

    stdin_tx
        .send(
            b"{\"schema_version\":2,\"type\":\"prompt\",\"id\":\"slow-1\",\"text\":\"wait\"}\n"
                .to_vec(),
        )
        .unwrap();
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let cancel_started = Instant::now();
    stdin_tx
        .send(
            b"{\"schema_version\":2,\"type\":\"cancel\",\"id\":\"cancel-1\",\"target_id\":\"slow-1\"}\n"
                .to_vec(),
        )
        .unwrap();

    let terminal_elapsed = loop {
        let lines = parse_jsonl(&captured.0.lock().unwrap());
        if lines
            .iter()
            .any(|l| l["type"] == "response" && l["id"] == "slow-1")
        {
            break cancel_started.elapsed();
        }
        assert!(
            cancel_started.elapsed() < Duration::from_secs(2),
            "cancel timed out; saw_cancel={} lines={lines:?}",
            saw_cancel.load(Ordering::SeqCst)
        );
        thread::sleep(Duration::from_millis(2));
    };
    drop(stdin_tx);
    host.join().unwrap().unwrap();

    assert!(saw_cancel.load(Ordering::SeqCst));
    assert!(
        terminal_elapsed <= Duration::from_millis(250),
        "cancel latency {terminal_elapsed:?} exceeded 250ms SLA"
    );

    // Approval wait cancellation also returns well within 250ms.
    let coordinator = ApprovalCoordinator::new();
    let flag = Arc::new(AtomicBool::new(false));
    let cancel_flag = flag.clone();
    let wait_coord = coordinator.clone();
    let handle = thread::spawn(move || {
        let mut policy = ApprovalPolicy::default();
        wait_coord.request_response(
            ApprovalRequest {
                request_id: "appr-cancel".into(),
                turn_id: "t-1".into(),
                call_id: "c-1".into(),
                tool: "run_command".into(),
                side_effect: ToolSideEffect::CommandExecution,
                arguments: json!({"command": "true"}),
                preview: None,
                origin: Default::default(),
                policy_digest: None,
                lease_id: None,
            },
            &mut policy,
            &|| cancel_flag.load(Ordering::SeqCst),
        )
    });
    while !coordinator.is_pending("appr-cancel") {
        thread::yield_now();
    }
    let appr_cancel_at = Instant::now();
    flag.store(true, Ordering::SeqCst);
    let err = handle.join().unwrap().unwrap_err();
    let appr_elapsed = appr_cancel_at.elapsed();
    assert!(matches!(err, ApprovalError::Cancelled));
    assert!(
        appr_elapsed <= Duration::from_millis(250),
        "approval cancel latency {appr_elapsed:?} exceeded 250ms SLA"
    );
}

#[test]
fn streaming_sse_cancel_stops_mid_stream_before_next_chunk() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let backend = OpenAiCompatibleBackend::new(
        format!("http://{}/v1", listener.local_addr().unwrap()),
        None,
        "fixture-chat",
    )
    .unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nConnection: close\r\n\r\n",
        );
        let _ =
            stream.write_all(chat_sse_event(json!({"content": "chunk-1"}), Value::Null).as_bytes());
        let _ = stream.flush();
        thread::sleep(Duration::from_millis(40));
        let _ = stream
            .write_all(chat_sse_event(json!({"content": "chunk-2"}), json!("stop")).as_bytes());
        let _ = stream.write_all(b"data: [DONE]\n\n");
    });

    let cancelled = AtomicBool::new(false);
    let count = AtomicUsize::new(0);
    let result = backend.complete_with_control(
        CompletionRequest::new("turn-cancel", &[], None, &[]),
        &|| cancelled.load(Ordering::SeqCst),
        &mut |event| {
            if matches!(event, ProviderEvent::TextDelta { .. }) {
                count.fetch_add(1, Ordering::SeqCst);
                cancelled.store(true, Ordering::SeqCst);
            }
            Ok(())
        },
    );
    server.join().unwrap();
    assert!(matches!(result, Err(BackendError::Cancelled)));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}
