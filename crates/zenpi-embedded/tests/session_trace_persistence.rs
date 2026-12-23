use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

use serde_json::{Value, json};
use zenpi::{
    approval::{ApprovalMode, ApprovalPolicy},
    backend::{
        Backend, BackendError, Completion, CompletionRequest, ProviderEvent, RequestControl, Usage,
    },
    core::{Agent, TurnInputRequest},
    session::SessionStore,
    tools::{
        BuiltinSelection, SideEffectPolicy, ToolCall, ToolContext, ToolRegistry,
    },
};

struct ScriptedTraceBackend {
    step: AtomicUsize,
    trace_queue: Mutex<Vec<Value>>,
}

impl ScriptedTraceBackend {
    fn new() -> Self {
        Self {
            step: AtomicUsize::new(0),
            trace_queue: Mutex::new(Vec::new()),
        }
    }
}

impl Backend for ScriptedTraceBackend {
    fn name(&self) -> &str {
        "scripted-trace"
    }

    fn model(&self) -> Option<&str> {
        Some("trace-model-v1")
    }

    fn trace_identity(&self) -> (Option<&str>, Option<&str>) {
        (Some("chat"), Some("mock-provider"))
    }

    fn drain_trace_events(&self) -> Vec<Value> {
        std::mem::take(&mut *self.trace_queue.lock().unwrap())
    }

    fn complete(&self, _request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        Ok(Completion::text("unused"))
    }

    fn complete_with_request_control(
        &self,
        request: CompletionRequest<'_>,
        _control: &mut RequestControl<'_>,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        let idx = self.step.fetch_add(1, Ordering::SeqCst);
        self.trace_queue.lock().unwrap().push(json!({
            "type": "vision_frame_attached",
            "media_id": format!("deadbeef000000000000000{idx}"),
            "rel_path": format!("media/test/deadbeef000000000000000{idx}.jpg"),
            "mime_type": "image/jpeg",
            "width": 640,
            "height": 360,
            "bytes": 1234,
            "observation_id": (idx as u64) + 1,
            "monitor_id": "DISPLAY1",
            "source": if idx == 0 { "initial_screen" } else { "post_action" },
            "turn_id": request.turn_id,
            "tool_call_id": Value::Null,
            "label": format!("Step {idx}"),
        }));
        match idx {
            0 => {
                // Round 1: stream reasoning + call `load_tools` to expand deferred `read_file`
                sink(ProviderEvent::ReasoningDelta {
                    delta: "Need read_file tool first.".into(),
                })?;
                let mut completion = Completion::text("Loading file tools.");
                completion.model = Some("trace-model-v1".into());
                completion.usage = Some(Usage {
                    input_tokens: 100,
                    output_tokens: 30,
                    total_tokens: 130,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    reasoning_tokens: 12,
                });
                completion.tool_calls = vec![ToolCall {
                    id: "call_load_1".into(),
                    name: "load_tools".into(),
                    arguments: json!({ "names": ["read_file"] }),
                }];
                sink(ProviderEvent::Completed {
                    response_id: Some("resp-1".into()),
                    model: completion.model.clone(),
                })?;
                Ok(completion)
            }
            1 => {
                // Round 2: expanded toolset should include `read_file`; call `list_directory` (or return)
                assert!(
                    request.tools.iter().any(|t| t.name == "read_file"),
                    "round 2 must include expanded read_file tool"
                );
                sink(ProviderEvent::ReasoningDelta {
                    delta: "Tool read_file is now available; check list_directory.".into(),
                })?;
                let mut completion = Completion::text("Checking directory.");
                completion.model = Some("trace-model-v1".into());
                completion.tool_calls = vec![ToolCall {
                    id: "call_list_2".into(),
                    name: "list_directory".into(),
                    arguments: json!({ "path": "." }),
                }];
                sink(ProviderEvent::Completed {
                    response_id: Some("resp-2".into()),
                    model: completion.model.clone(),
                })?;
                Ok(completion)
            }
            _ => {
                // Round 3: identical toolset to round 2 -> must NOT emit a 3rd context_injected!
                sink(ProviderEvent::ReasoningDelta {
                    delta: "All done.".into(),
                })?;
                let mut completion = Completion::text("Finished checking.");
                completion.model = Some("trace-model-v1".into());
                sink(ProviderEvent::Completed {
                    response_id: Some("resp-3".into()),
                    model: completion.model.clone(),
                })?;
                Ok(completion)
            }
        }
    }
}

#[test]
fn context_injected_deduplicates_and_tracks_added_tools_reasoning_and_duration() {
    let dir = tempfile::tempdir().expect("tempdir");
    let session_path = dir.path().join("session.jsonl");
    let store = SessionStore::open(&session_path).expect("open session");

    let mut registry = ToolRegistry::with_builtin_selection(&BuiltinSelection {
        dag: false,
        websearch: false,
        only: Some(vec!["list_directory".into(), "read_file".into()]),
    })
    .expect("registry");
    registry
        .defer_matching(|tool| tool.name == "read_file")
        .expect("defer read_file");
    let context = ToolContext::new(dir.path()).expect("tool context");

    let mut agent = Agent::new(store, Box::new(ScriptedTraceBackend::new()));
    agent
        .set_tools_with_resources(registry, context, SideEffectPolicy::read_only())
        .expect("set tools");
    agent.set_approval_policy(ApprovalPolicy {
        mode: ApprovalMode::Never,
        ..ApprovalPolicy::default()
    });

    agent
        .submit_with_cancel(TurnInputRequest::new("Check workspace"), &|| false)
        .expect("submit");
    let final_turn = agent
        .run_active_turn_cancelable_with_events(&|| false, &mut |_| Ok(()))
        .expect("run turn")
        .expect("final assistant turn");
    assert_eq!(final_turn.content, "Finished checking.");

    let reopened = SessionStore::open_existing(&session_path).expect("reopen session");
    let ctx_events: Vec<&Value> = reopened
        .events()
        .iter()
        .filter(|e| e["type"] == "context_injected")
        .collect();
    assert_eq!(
        ctx_events.len(),
        2,
        "expected 2 context_injected events (initial + after load_tools, not round 3)"
    );
    assert_eq!(ctx_events[0]["engine"], "chat");
    assert_eq!(ctx_events[0]["provider"], "mock-provider");
    assert_eq!(ctx_events[0]["added_tools"], json!([]));
    assert!(
        ctx_events[1]["added_tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "read_file"),
        "second context_injected must report added_tools=['read_file']: {:?}",
        ctx_events[1]["added_tools"]
    );

    let vision_events: Vec<&Value> = reopened
        .events()
        .iter()
        .filter(|e| e["type"] == "vision_frame_attached")
        .collect();
    assert_eq!(vision_events.len(), 3, "drained all 3 trace events cleanly");

    let assistant_reasonings: Vec<&str> = reopened
        .turns()
        .iter()
        .filter_map(|t| t.metadata.as_ref()?.get("reasoning")?.as_str())
        .collect();
    assert_eq!(
        assistant_reasonings,
        vec![
            "Need read_file tool first.",
            "Tool read_file is now available; check list_directory.",
            "All done."
        ]
    );

    let tool_durations: Vec<u64> = reopened
        .turns()
        .iter()
        .filter_map(|t| t.metadata.as_ref()?.get("duration_ms")?.as_u64())
        .collect();
    assert_eq!(tool_durations.len(), 2, "both tool turns recorded duration_ms");
}

#[test]
fn f3_local_observability_metadata_never_shifts_estimate_tokens() {
    use zenpi::core::{Turn, TurnRole};

    let mut base_turns = Vec::new();
    for i in 0..18 {
        let mut user = Turn::new(format!("u-{i}"), TurnRole::User, format!("Step {i} prompt"));
        user.created_at_ms = 1_700_000_000_000 + i * 1000;
        base_turns.push(user);

        let mut assistant = Turn::new(
            format!("a-{i}"),
            TurnRole::Assistant,
            format!("Assistant reply {i}"),
        );
        assistant.created_at_ms = 1_700_000_000_500 + i * 1000;
        assistant.metadata = Some(json!({
            "model": "deepseek-flash",
            "annotations": [
                {
                    "type": "chat_reasoning",
                    "text": "Upstream wire reasoning that actually replays."
                }
            ],
            "usage": { "input_tokens": 1000, "output_tokens": 50 }
        }));
        base_turns.push(assistant);

        let mut tool = Turn::new(format!("t-{i}"), TurnRole::Tool, "{\"ok\":true}");
        tool.created_at_ms = 1_700_000_000_700 + i * 1000;
        tool.metadata = Some(json!({
            "tool_call_id": format!("call_{i}"),
            "tool_name": "desktop_act",
            "is_error": false,
        }));
        base_turns.push(tool);
    }

    let base_estimate = zenpi::context::estimate_tokens(&base_turns);

    // Inject large local-only observability fields (`reasoning`, `reasoning_duration_ms`,
    // `reasoning_truncated`, `duration_ms`, `request`) without touching genuine wire fields.
    let huge_local_reasoning = "local chain-of-thought observation ".repeat(2000);
    let mut observed_turns = base_turns.clone();
    for turn in &mut observed_turns {
        if let Some(meta) = turn.metadata.as_mut().and_then(Value::as_object_mut) {
            match turn.role {
                TurnRole::Assistant => {
                    meta.insert("reasoning".into(), json!(huge_local_reasoning));
                    meta.insert("reasoning_duration_ms".into(), json!(4321));
                    meta.insert("reasoning_truncated".into(), json!(true));
                    meta.insert(
                        zenpi::trajectory::REQUEST_METADATA_KEY.into(),
                        json!({
                            "instructions_digest": "abcdef123456",
                            "tools_digest": "123456abcdef",
                            "started_ms": 1,
                            "completed_ms": 2,
                        }),
                    );
                }
                TurnRole::Tool => {
                    meta.insert("duration_ms".into(), json!(987));
                }
                _ => {}
            }
        }
    }

    let observed_estimate = zenpi::context::estimate_tokens(&observed_turns);
    assert_eq!(
        observed_estimate, base_estimate,
        "local observability metadata must add 0 tokens to context budget estimate"
    );
}

#[test]
fn f4_parallel_tool_batch_records_independent_per_call_durations() {
    use serde_json::Map;
    use zenpi::tools::{Tool, ToolDefinition, ToolError, ToolExecutionMode, ToolSideEffect};

    struct ParallelProbeTool {
        def: ToolDefinition,
        delay_ms: u64,
    }

    impl Tool for ParallelProbeTool {
        fn execution_mode(&self) -> ToolExecutionMode {
            ToolExecutionMode::Parallel
        }

        fn definition(&self) -> ToolDefinition {
            self.def.clone()
        }

        fn invoke(
            &self,
            _context: &ToolContext,
            _arguments: &Map<String, Value>,
        ) -> Result<Value, ToolError> {
            if self.delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(self.delay_ms));
            }
            Ok(json!({ "ok": true, "delay_ms": self.delay_ms }))
        }
    }

    struct ParallelBatchBackend {
        step: AtomicUsize,
    }

    impl Backend for ParallelBatchBackend {
        fn name(&self) -> &str {
            "parallel-batch"
        }

        fn complete(&self, _request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
            Ok(Completion::text("unused"))
        }

        fn complete_with_request_control(
            &self,
            _request: CompletionRequest<'_>,
            _control: &mut RequestControl<'_>,
            sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
        ) -> Result<Completion, BackendError> {
            let idx = self.step.fetch_add(1, Ordering::SeqCst);
            if idx == 0 {
                let mut c = Completion::text("");
                c.tool_calls = vec![
                    ToolCall {
                        id: "call_fast".into(),
                        name: "fast_probe".into(),
                        arguments: json!({}),
                    },
                    ToolCall {
                        id: "call_slow".into(),
                        name: "slow_probe".into(),
                        arguments: json!({}),
                    },
                ];
                sink(ProviderEvent::Completed {
                    response_id: Some("r1".into()),
                    model: Some("test-model".into()),
                })?;
                Ok(c)
            } else {
                let c = Completion::text("Parallel batch done.");
                sink(ProviderEvent::Completed {
                    response_id: Some("r2".into()),
                    model: Some("test-model".into()),
                })?;
                Ok(c)
            }
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let session_path = dir.path().join("parallel.jsonl");
    let store = SessionStore::open(&session_path).expect("open session");

    let mut registry = ToolRegistry::new();
    let long_description = "Detailed description ".repeat(25); // >500 chars (must NOT be cut at 320)
    let mut props = Map::new();
    for i in 0..20 {
        props.insert(format!("field_{i:02}"), json!({ "type": "string" }));
    }
    registry
        .register(ParallelProbeTool {
            def: ToolDefinition {
                name: "fast_probe".into(),
                description: long_description.clone(),
                input_schema: json!({
                    "type": "object",
                    "properties": props,
                    "required": ["field_00"],
                }),
                side_effect: ToolSideEffect::ReadOnly,
            },
            delay_ms: 0,
        })
        .expect("register fast_probe");
    registry
        .register(ParallelProbeTool {
            def: ToolDefinition {
                name: "slow_probe".into(),
                description: "Sleeps 220ms".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
                side_effect: ToolSideEffect::ReadOnly,
            },
            delay_ms: 220,
        })
        .expect("register slow_probe");

    let context = ToolContext::new(dir.path()).expect("tool context");
    let mut agent = Agent::new(store, Box::new(ParallelBatchBackend { step: AtomicUsize::new(0) }));
    agent
        .set_tools_with_resources(registry, context, SideEffectPolicy::read_only())
        .expect("set tools");
    agent.set_approval_policy(ApprovalPolicy {
        mode: ApprovalMode::Never,
        ..ApprovalPolicy::default()
    });

    agent
        .submit_with_cancel(TurnInputRequest::new("Run fast and slow in parallel"), &|| false)
        .expect("submit");
    let final_turn = agent
        .run_active_turn_cancelable_with_events(&|| false, &mut |_| Ok(()))
        .expect("run turn")
        .expect("final turn");
    assert_eq!(final_turn.content, "Parallel batch done.");

    let reopened = SessionStore::open_existing(&session_path).expect("reopen");
    // Verify context_injected preserved full >500 char tool description & all 20 schema fields!
    let ctx_ev = reopened
        .events()
        .iter()
        .find(|e| e["type"] == "context_injected")
        .expect("context_injected event");
    assert_eq!(ctx_ev["truncated"], json!(false));
    let fast_tool_def = ctx_ev["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "fast_probe")
        .expect("fast_probe in context_injected.tools");
    assert_eq!(
        fast_tool_def["description"].as_str().unwrap(),
        long_description.trim(),
        "tool description must not be hard-truncated at 320 chars"
    );
    assert!(
        fast_tool_def["schema_summary"]
            .as_str()
            .unwrap()
            .contains("field_19?: string"),
        "schema_summary must retain all 20 properties instead of capping at 16"
    );

    // Verify independent per-call durations!
    let mut fast_dur = None;
    let mut slow_dur = None;
    for turn in reopened.turns() {
        let Some(meta) = turn.metadata.as_ref() else {
            continue;
        };
        match meta.get("tool_call_id").and_then(Value::as_str) {
            Some("call_fast") => fast_dur = meta.get("duration_ms").and_then(Value::as_u64),
            Some("call_slow") => slow_dur = meta.get("duration_ms").and_then(Value::as_u64),
            _ => {}
        }
    }
    let fast_ms = fast_dur.expect("fast_probe duration_ms");
    let slow_ms = slow_dur.expect("slow_probe duration_ms");
    assert!(
        fast_ms < 100,
        "fast_probe must record its own fast duration (<100ms), not slow batch end (got {fast_ms}ms vs slow {slow_ms}ms)"
    );
    assert!(
        slow_ms >= 180,
        "slow_probe must record its own slow duration (>=180ms), got {slow_ms}ms"
    );
}

#[test]
fn oversized_reasoning_sets_explicit_truncated_flag() {
    struct HugeReasoningBackend;

    impl Backend for HugeReasoningBackend {
        fn name(&self) -> &str {
            "huge-reasoning"
        }

        fn complete(&self, _request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
            Ok(Completion::text("unused"))
        }

        fn complete_with_request_control(
            &self,
            _request: CompletionRequest<'_>,
            _control: &mut RequestControl<'_>,
            sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
        ) -> Result<Completion, BackendError> {
            let chunk = "R".repeat(600 * 1024);
            sink(ProviderEvent::ReasoningDelta { delta: chunk })?;
            sink(ProviderEvent::Completed {
                response_id: Some("r-big".into()),
                model: Some("reasoner".into()),
            })?;
            Ok(Completion::text("Done."))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let session_path = dir.path().join("huge-reasoning.jsonl");
    let store = SessionStore::open(&session_path).expect("open");
    let mut agent = Agent::new(store, Box::new(HugeReasoningBackend));
    agent
        .submit_with_cancel(TurnInputRequest::new("Think very hard"), &|| false)
        .expect("submit");
    let _ = agent
        .run_active_turn_cancelable_with_events(&|| false, &mut |_| Ok(()))
        .expect("run");

    let reopened = SessionStore::open_existing(&session_path).expect("reopen");
    let assistant = reopened
        .turns()
        .iter()
        .find(|t| t.role == zenpi::core::TurnRole::Assistant)
        .expect("assistant turn");
    let meta = assistant.metadata.as_ref().expect("metadata");
    assert_eq!(meta["reasoning_truncated"], json!(true));
    assert_eq!(meta["reasoning"].as_str().unwrap().len(), 512 * 1024);
}
