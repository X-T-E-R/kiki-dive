#![cfg(feature = "zenpi")]

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::tempdir;

use cua_brain::zenpi_bridge::{
    CatalogToolOutput, CatalogToolSpec, FallbackFinalRequest, FallbackPayload, HostDeliveryTicket,
    ZenpiBridgeConfig, ZenpiContextProvider, ZenpiFallbackPort, ZenpiToolCatalog,
    block_on_cancellable, install_on_idle_agent, run_root_turn_with_fallback,
};
use zenpi::backend::{
    Backend, BackendError, Completion, CompletionRequest, ProviderEvent, RequestControl,
};
use zenpi::core::{Agent, TurnInputRequest};
use zenpi::session::SessionStore;
use zenpi::tools::{
    CallInvocationMeta, ToolCall, ToolDefinition, ToolError, ToolExecutionMode, ToolSideEffect,
};

struct ScriptedBackend {
    responses: Mutex<VecDeque<Result<Completion, BackendError>>>,
    seen_instructions: Mutex<Vec<String>>,
    seen_tools: Mutex<Vec<Vec<ToolDefinition>>>,
    requests: AtomicUsize,
}

impl ScriptedBackend {
    fn new(responses: Vec<Result<Completion, BackendError>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            seen_instructions: Mutex::new(Vec::new()),
            seen_tools: Mutex::new(Vec::new()),
            requests: AtomicUsize::new(0),
        }
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

struct SharedBackend(Arc<ScriptedBackend>);

impl Backend for SharedBackend {
    fn name(&self) -> &str {
        "scripted-bridge"
    }

    fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        self.0.requests.fetch_add(1, Ordering::SeqCst);
        self.0
            .seen_instructions
            .lock()
            .unwrap()
            .push(request.instructions.unwrap_or_default().to_owned());
        self.0
            .seen_tools
            .lock()
            .unwrap()
            .push(request.tools.to_vec());
        self.0
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(BackendError::InvalidResponse("unexpected extra request".into())))
    }

    fn complete_with_request_control(
        &self,
        request: CompletionRequest<'_>,
        control: &mut RequestControl<'_>,
        _sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        control.check_cancelled()?;
        self.complete(request)
    }
}

/// Canonical B1-compatible `send_user_message` schema & parser fixture
/// (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §2, B1 `tool_catalog.rs:131-145`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FixtureMessageArgs {
    text: String,
    #[serde(default)]
    continue_work: bool,
    #[serde(default = "default_severity")]
    severity: String,
}

fn default_severity() -> String {
    "normal".into()
}

/// Canonical B1-compatible `send_artifact` schema & parser fixture
/// (`{title, kind, content, language?}` — B1 `tool_catalog.rs:152-185`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FixtureArtifactArgs {
    title: String,
    kind: String,
    content: String,
    #[serde(default)]
    language: Option<String>,
}

#[derive(Default)]
struct InMemoryFallbackPort {
    fallbacks: Mutex<Vec<FallbackFinalRequest>>,
    accepted_finals: Mutex<BTreeSet<(String, String, u64)>>,
    seq: AtomicUsize,
}

impl InMemoryFallbackPort {
    fn record_final(&self, session_id: &str, parent_turn_id: &str, input_segment: u64) {
        self.accepted_finals.lock().unwrap().insert((
            session_id.to_owned(),
            parent_turn_id.to_owned(),
            input_segment,
        ));
    }
}

impl ZenpiFallbackPort for InMemoryFallbackPort {
    fn has_accepted_final(
        &self,
        session_id: &str,
        parent_turn_id: &str,
        input_segment: u64,
    ) -> bool {
        self.accepted_finals.lock().unwrap().contains(&(
            session_id.to_owned(),
            parent_turn_id.to_owned(),
            input_segment,
        ))
    }

    fn accept_fallback_final<'a>(
        &'a self,
        request: FallbackFinalRequest,
    ) -> BoxFuture<'a, Result<HostDeliveryTicket, String>> {
        Box::pin(async move {
            let id = format!("fb-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
            self.record_final(
                &request.session_id,
                &request.parent_turn_id,
                request.input_segment,
            );
            self.fallbacks.lock().unwrap().push(request);
            Ok(HostDeliveryTicket {
                accepted_id: id,
                wants_stop: true,
            })
        })
    }
}

/// Injected trusted catalog fixture matching B1 `FrozenToolView` + `InvocationScope`
/// declarations, concurrency attributes, and authoritative `AcceptedDelivery` tickets.
struct B1CompatibleCatalogFixture {
    specs: Vec<CatalogToolSpec>,
    barrier: Arc<Barrier>,
    fallback_port: Arc<InMemoryFallbackPort>,
    messages: Mutex<Vec<(String, bool, String, u64)>>,
    artifacts: Mutex<Vec<FixtureArtifactArgs>>,
    seq: AtomicUsize,
}

impl B1CompatibleCatalogFixture {
    fn new(barrier: Arc<Barrier>, fallback_port: Arc<InMemoryFallbackPort>) -> Self {
        let send_message_decl = json!({
            "name": "send_user_message",
            "description": "Deliver a user-facing message. Set continue_work=true for progress updates; omit or set false for a final response.",
            "parameters": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "minLength": 1 },
                    "continue_work": { "type": "boolean" },
                    "severity": { "type": "string", "enum": ["normal", "alert"] }
                },
                "required": ["text"],
                "additionalProperties": false
            }
        });
        let send_artifact_decl = json!({
            "name": "send_artifact",
            "description": "Attach a copyable structured artifact card (code, markdown, diff, or table) without reading its body aloud or concluding the turn.",
            "parameters": {
                "type": "object",
                "properties": {
                    "title": { "type": "string", "minLength": 1 },
                    "kind": { "type": "string", "enum": ["code", "markdown", "diff", "table"] },
                    "content": { "type": "string", "minLength": 1 },
                    "language": { "type": "string" }
                },
                "required": ["title", "kind", "content"],
                "additionalProperties": false
            }
        });
        let win_a_decl = json!({
            "name": "window_query_a",
            "description": "Async read-only host tool A",
            "parameters": { "type": "object", "properties": {}, "additionalProperties": false }
        });
        let win_b_decl = json!({
            "name": "window_query_b",
            "description": "Async read-only host tool B",
            "parameters": { "type": "object", "properties": {}, "additionalProperties": false }
        });
        let specs = vec![
            CatalogToolSpec::from_catalog_declaration(
                &win_a_decl,
                ToolSideEffect::ReadOnly,
                ToolExecutionMode::Parallel,
            )
            .unwrap(),
            CatalogToolSpec::from_catalog_declaration(
                &win_b_decl,
                ToolSideEffect::ReadOnly,
                ToolExecutionMode::Parallel,
            )
            .unwrap(),
            CatalogToolSpec::from_catalog_declaration(
                &send_message_decl,
                ToolSideEffect::HostDelivery,
                ToolExecutionMode::Sequential,
            )
            .unwrap(),
            CatalogToolSpec::from_catalog_declaration(
                &send_artifact_decl,
                ToolSideEffect::HostDelivery,
                ToolExecutionMode::Sequential,
            )
            .unwrap(),
        ];
        Self {
            specs,
            barrier,
            fallback_port,
            messages: Mutex::new(Vec::new()),
            artifacts: Mutex::new(Vec::new()),
            seq: AtomicUsize::new(0),
        }
    }
}

impl ZenpiToolCatalog for B1CompatibleCatalogFixture {
    fn tools(&self) -> Vec<CatalogToolSpec> {
        self.specs.clone()
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        meta: Option<CallInvocationMeta>,
        arguments: Value,
    ) -> BoxFuture<'a, Result<CatalogToolOutput, ToolError>> {
        let name = name.to_owned();
        Box::pin(async move {
            match name.as_str() {
                "window_query_a" | "window_query_b" => {
                    let barrier = self.barrier.clone();
                    tokio::task::spawn_blocking(move || barrier.wait())
                        .await
                        .unwrap();
                    Ok(CatalogToolOutput {
                        output: json!({
                            "tool": name,
                            "call_id": meta.map(|m| m.call_id).unwrap_or_default()
                        }),
                        delivery_ticket: None,
                    })
                }
                "send_user_message" => {
                    let parsed: FixtureMessageArgs = serde_json::from_value(arguments)
                        .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
                    if parsed.text.trim().is_empty()
                        || !matches!(parsed.severity.as_str(), "normal" | "alert")
                    {
                        return Err(ToolError::InvalidArguments(
                            "invalid send_user_message arguments".into(),
                        ));
                    }
                    let meta = meta.ok_or_else(|| ToolError::PolicyDenied {
                        tool: "send_user_message".into(),
                        side_effect: ToolSideEffect::HostDelivery,
                    })?;
                    let id = format!("dlv-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
                    let wants_stop = !parsed.continue_work;
                    if wants_stop {
                        self.fallback_port.record_final(
                            &meta.session_id,
                            &meta.turn_id,
                            meta.input_segment,
                        );
                    }
                    self.messages.lock().unwrap().push((
                        parsed.text,
                        parsed.continue_work,
                        parsed.severity,
                        meta.input_segment,
                    ));
                    Ok(CatalogToolOutput {
                        output: json!({"accepted": true, "id": id}),
                        delivery_ticket: Some(HostDeliveryTicket {
                            accepted_id: id,
                            wants_stop,
                        }),
                    })
                }
                "send_artifact" => {
                    let parsed: FixtureArtifactArgs = serde_json::from_value(arguments)
                        .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
                    if parsed.title.trim().is_empty()
                        || parsed.content.trim().is_empty()
                        || !matches!(parsed.kind.as_str(), "code" | "markdown" | "diff" | "table")
                    {
                        return Err(ToolError::InvalidArguments(
                            "invalid send_artifact arguments".into(),
                        ));
                    }
                    let id = format!("art-{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
                    self.artifacts.lock().unwrap().push(parsed);
                    Ok(CatalogToolOutput {
                        output: json!({"accepted": true, "id": id}),
                        delivery_ticket: Some(HostDeliveryTicket {
                            accepted_id: id,
                            wants_stop: false,
                        }),
                    })
                }
                other => Err(ToolError::NotFound(other.into())),
            }
        })
    }
}

struct DesktopContextProvider;

impl ZenpiContextProvider for DesktopContextProvider {
    fn render_host_context(
        &self,
        _turn_id: &str,
        _visible_tools: &[ToolDefinition],
    ) -> Result<String, String> {
        Ok("Active window: RustCUA Test Harness".into())
    }
}

fn tc(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

fn call_completion(calls: Vec<ToolCall>) -> Completion {
    Completion {
        tool_calls: calls,
        ..Default::default()
    }
}

#[test]
fn bridge_refuses_current_thread_deadlock_and_supports_cancel_on_blocking_thread() {
    let single = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    single.block_on(async {
        let handle = tokio::runtime::Handle::current();
        let err =
            block_on_cancellable(&handle, &|| false, async { Ok::<_, ToolError>(1) }).unwrap_err();
        assert!(matches!(err, ToolError::Unsupported(_)));
    });

    let multi = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    multi.block_on(async {
        let handle = tokio::runtime::Handle::current();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = cancel.clone();
        let handle_clone = handle.clone();
        let task = tokio::task::spawn_blocking(move || {
            block_on_cancellable(&handle_clone, &|| cancel.load(Ordering::SeqCst), async {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                Ok::<_, ToolError>(42)
            })
        });
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        cancel_trigger.store(true, Ordering::SeqCst);
        let outcome = task.await.unwrap();
        assert!(matches!(outcome, Err(ToolError::Cancelled)));
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_projects_b1_catalog_artifact_schema_parallel_reads_and_weak_model_fallback() {
    let dir = tempdir().unwrap();
    let handle = tokio::runtime::Handle::current();
    let fallback_port = Arc::new(InMemoryFallbackPort::default());
    let fallback_dyn: Arc<dyn ZenpiFallbackPort> = fallback_port.clone();

    let barrier = Arc::new(Barrier::new(2));
    let catalog = Arc::new(B1CompatibleCatalogFixture::new(
        barrier,
        fallback_port.clone(),
    ));
    let catalog_dyn: Arc<dyn ZenpiToolCatalog> = catalog.clone();

    let code_body = "fn main() {\n    println!(\"hello\\nworld\");\n}\n";
    let backend = Arc::new(ScriptedBackend::new(vec![
        // Turn 1, step 1: parallel async ReadOnly tools from the injected catalog.
        Ok(call_completion(vec![
            tc("p1", "window_query_a", json!({})),
            tc("p2", "window_query_b", json!({})),
        ])),
        // Turn 1, step 2: obsolete {title, mime_type, body} MUST be rejected by B1 catalog,
        // preventing the trailing final message from executing or concluding.
        Ok(call_completion(vec![
            tc(
                "bad-art",
                "send_artifact",
                json!({"title": "Old", "mime_type": "text/plain", "body": "legacy"}),
            ),
            tc(
                "bad-final",
                "send_user_message",
                json!({"text": "Should be refused because card failed.", "continue_work": false}),
            ),
        ])),
        // Turn 1, step 3: valid B1 {title, kind:"code", content, language:"rust"} + final message
        // concludes the turn via private ticket transfer with ZERO extra requests!
        Ok(call_completion(vec![
            tc(
                "good-art",
                "send_artifact",
                json!({
                    "title": "Minimal patch",
                    "kind": "code",
                    "content": code_body,
                    "language": "rust"
                }),
            ),
            tc(
                "m1",
                "send_user_message",
                json!({"text": "Observed both windows and attached patch.", "continue_work": false}),
            ),
        ])),
        // Turn 2 (weak model): progress only, then plain assistant text -> InlineText fallback!
        Ok(call_completion(vec![tc(
            "m2",
            "send_user_message",
            json!({"text": "Checking status...", "continue_work": true}),
        )])),
        Ok(Completion::text("Final plain-text answer from weak model.")),
        // Turn 3 (> 4 KiB, <= 32 KiB) -> SummaryWithMarkdownArtifact fallback!
        Ok(Completion::text("X".repeat(5_000))),
        // Turn 4 (> 32 KiB) -> SummaryWithLocalTurnRef fallback!
        Ok(Completion::text("Y".repeat(35_000))),
        // Turn 5 (cancelled backend) -> ZERO fallback!
        Err(BackendError::Cancelled),
    ]));

    let config = ZenpiBridgeConfig::new(dir.path());
    let session = SessionStore::open(dir.path().join("bridge.jsonl")).unwrap();
    let backend_clone = backend.clone();
    let fallback_for_blocking = fallback_dyn.clone();
    let handle_for_blocking = handle.clone();

    tokio::task::spawn_blocking(move || {
        let mut agent = Agent::new(session, Box::new(SharedBackend(backend_clone.clone())));
        install_on_idle_agent(
            &mut agent,
            &config,
            handle_for_blocking.clone(),
            Some(catalog_dyn),
            Some(Arc::new(DesktopContextProvider)),
        )
        .unwrap();

        // Turn 1: parallel async reads + rejected legacy card + B1 code card + final conclude.
        let r1 = run_root_turn_with_fallback(
            &mut agent,
            &config,
            &handle_for_blocking,
            Some(&fallback_for_blocking),
            TurnInputRequest::new("inspect windows"),
            || false,
            |_| Ok(()),
        )
        .unwrap();
        assert!(
            r1.fallback_ticket.is_none(),
            "host_concluded turn must not double-deliver"
        );
        assert_eq!(backend_clone.request_count(), 3);

        // Turn 2: progress-only + plain text -> InlineText fallback.
        let r2 = run_root_turn_with_fallback(
            &mut agent,
            &config,
            &handle_for_blocking,
            Some(&fallback_for_blocking),
            TurnInputRequest::new("weak model turn"),
            || false,
            |_| Ok(()),
        )
        .unwrap();
        assert!(r2.fallback_ticket.is_some());

        // Turn 3: > 4 KiB text -> SummaryWithMarkdownArtifact fallback.
        let r3 = run_root_turn_with_fallback(
            &mut agent,
            &config,
            &handle_for_blocking,
            Some(&fallback_for_blocking),
            TurnInputRequest::new("long weak model turn"),
            || false,
            |_| Ok(()),
        )
        .unwrap();
        assert!(r3.fallback_ticket.is_some());

        // Turn 4: > 32 KiB text -> SummaryWithLocalTurnRef fallback.
        let r4 = run_root_turn_with_fallback(
            &mut agent,
            &config,
            &handle_for_blocking,
            Some(&fallback_for_blocking),
            TurnInputRequest::new("huge weak model turn"),
            || false,
            |_| Ok(()),
        )
        .unwrap();
        assert!(r4.fallback_ticket.is_some());

        // Turn 5: cancelled -> error, zero fallback.
        let r5 = run_root_turn_with_fallback(
            &mut agent,
            &config,
            &handle_for_blocking,
            Some(&fallback_for_blocking),
            TurnInputRequest::new("cancelled turn"),
            || false,
            |_| Ok(()),
        );
        assert!(r5.is_err());
    })
    .await
    .unwrap();

    // Verify exact B1 send_artifact schema projection reached the model (no mime_type/body!).
    let seen_tools = backend.seen_tools.lock().unwrap();
    let art_def = seen_tools[0]
        .iter()
        .find(|t| t.name == "send_artifact")
        .expect("send_artifact projected from catalog");
    assert_eq!(art_def.side_effect, ToolSideEffect::HostDelivery);
    assert_eq!(
        art_def.input_schema["required"],
        json!(["title", "kind", "content"])
    );
    assert!(art_def.input_schema["properties"].get("language").is_some());
    assert!(art_def.input_schema["properties"].get("mime_type").is_none());
    assert!(art_def.input_schema["properties"].get("body").is_none());

    // Verify context injection happened.
    let instructions = backend.seen_instructions.lock().unwrap();
    assert!(instructions[0].contains("User delivery rules:"));
    assert!(instructions[0].contains("Active window: RustCUA Test Harness"));

    // Verify B1 artifact arrived verbatim with kind="code", language="rust", and preserved newlines.
    let artifacts = catalog.artifacts.lock().unwrap();
    assert_eq!(artifacts.len(), 1);
    assert_eq!(
        artifacts[0],
        FixtureArtifactArgs {
            title: "Minimal patch".into(),
            kind: "code".into(),
            content: code_body.into(),
            language: Some("rust".into()),
        }
    );

    // Verify deliveries and fallbacks.
    let messages = catalog.messages.lock().unwrap();
    assert_eq!(messages.len(), 2); // 1 final (Turn 1) + 1 progress (Turn 2)
    let fallbacks = fallback_port.fallbacks.lock().unwrap();
    assert_eq!(fallbacks.len(), 3);
    assert_eq!(
        fallbacks[0].payload,
        FallbackPayload::InlineText {
            text: "Final plain-text answer from weak model.".into()
        }
    );
    assert!(matches!(
        &fallbacks[1].payload,
        FallbackPayload::SummaryWithMarkdownArtifact { full_content, .. } if full_content.len() == 5_000
    ));
    assert!(matches!(
        &fallbacks[2].payload,
        FallbackPayload::SummaryWithLocalTurnRef { summary_text, full_bytes: 35_000 }
            if summary_text.contains(&fallbacks[2].assistant_id)
    ));
}
