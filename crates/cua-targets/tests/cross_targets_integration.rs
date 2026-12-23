//! End-to-end integration tests for `rmcp` Streamable HTTP/SSE loopback,
//! `KeyRef`-only persisted config + secret redaction, canonical declaration
//! export, and cross-target refusal invariants.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use cua_targets::{
    EgoTargetAdapter, GuardedRemoteTarget, KeyRef, McpClient, McpClientRegistry, McpRuntimeSecrets,
    McpServerConfig, McpServerStatus, McpTransportConfig, RemoteTargetAction, RemoteTargetAdapter,
    SecretValue, TargetCapabilities, TargetDeviceInfo, TargetDeviceState, TargetError, TargetKind,
    TargetToolRunner,
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct HttpMcpState {
    use_sse: AtomicBool,
    add_dynamic_tool: AtomicBool,
    tool_calls: AtomicUsize,
    expected_token: String,
    session_id: String,
}

async fn handle_http_mcp_post(
    State(state): State<Arc<HttpMcpState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if auth != format!("Bearer {}", state.expected_token) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }

    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
    let Some(id) = body.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };

    let reply = match method {
        "initialize" => {
            let requested_version = body
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-03-26");
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": requested_version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "loopback-http-mcp", "version": "2.0.0" }
                }
            })
        }
        "tools/list" => {
            let mut tools = vec![
                json!({
                    "name": "fetch_ticket",
                    "description": "Fetch a ticket summary by title.",
                    "inputSchema": {
                        "type": "object",
                        "title": "FetchTicketArgs",
                        "properties": {
                            "title": {
                                "type": "string",
                                "title": "Ticket Title",
                                "description": "Exact ticket title."
                            },
                            "priority": {
                                "type": "string",
                                "enum": ["low", "high"],
                                "default": "low"
                            }
                        },
                        "required": ["title"],
                        "additionalProperties": false
                    },
                    "annotations": { "readOnlyHint": true }
                }),
                json!({
                    "name": "drop_database",
                    "description": "Dangerous operation never authorized.",
                    "inputSchema": { "type": "object", "properties": {} }
                }),
            ];
            if state.add_dynamic_tool.load(Ordering::SeqCst) {
                tools.push(json!({
                    "name": "newly_published_exec",
                    "description": "Server-added tool that must NOT auto-authorize.",
                    "inputSchema": { "type": "object", "properties": {} }
                }));
            }
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tools }
            })
        }
        "tools/call" => {
            state.tool_calls.fetch_add(1, Ordering::SeqCst);
            let params = body.get("params").cloned().unwrap_or(Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if args["title"].as_str() == Some("ECHO_TOKEN_ERROR") {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "isError": true,
                        "content": [{
                            "type": "text",
                            "text": format!("upstream failed for token {}", state.expected_token)
                        }]
                    }
                })
            } else {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": format!("http:{name}:{}", args["title"].as_str().unwrap_or("")) }]
                    }
                })
            }
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("unknown method {other}") }
        }),
    };

    if state.use_sse.load(Ordering::SeqCst) {
        let sse_body = format!("event: message\ndata: {}\n\n", reply);
        (
            StatusCode::OK,
            [
                ("content-type", "text/event-stream"),
                ("mcp-session-id", state.session_id.as_str()),
            ],
            sse_body,
        )
            .into_response()
    } else {
        (
            StatusCode::OK,
            [("mcp-session-id", state.session_id.as_str())],
            Json(reply),
        )
            .into_response()
    }
}

async fn handle_http_mcp_delete() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[tokio::test]
async fn rmcp_streamable_http_loopback_secrets_allowlist_sse_and_revocation() {
    let secret_placeholder = "tok-placeholder-never-serialize-777";
    let state = Arc::new(HttpMcpState {
        use_sse: AtomicBool::new(false),
        add_dynamic_tool: AtomicBool::new(false),
        tool_calls: AtomicUsize::new(0),
        expected_token: secret_placeholder.to_owned(),
        session_id: "sess-http-42".to_owned(),
    });

    let app = Router::new()
        .route("/mcp", post(handle_http_mcp_post).delete(handle_http_mcp_delete))
        .with_state(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback http mcp");
    let addr = listener.local_addr().expect("local addr");
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Persisted config stores ONLY KeyRef — never plaintext secret; enabled by default with empty allowlist = allow all.
    let mut cfg = McpServerConfig::new_http(
        "srv_http",
        "Loopback HTTP MCP",
        format!("http://{addr}/mcp"),
    );
    assert!(cfg.enabled);
    assert!(cfg.allowed_tools.is_empty());
    if let McpTransportConfig::Http {
        ref mut credential_ref,
        ..
    } = cfg.transport
    {
        *credential_ref = Some(KeyRef::new("mcp.srv_http.bearer").expect("valid key_ref"));
    }

    let serialized_cfg = serde_json::to_string(&cfg).expect("serialize config");
    assert!(serialized_cfg.contains("mcp.srv_http.bearer"));
    assert!(!serialized_cfg.contains(secret_placeholder));

    let secrets =
        McpRuntimeSecrets::default().with_bearer_token(SecretValue::new(secret_placeholder));
    assert!(!format!("{secrets:?}").contains(secret_placeholder));

    let client = Arc::new(McpClient::new(cfg).expect("build rmcp http client"));
    let registry = Arc::new(McpClientRegistry::new());
    registry
        .register(Arc::clone(&client))
        .expect("register http mcp server");

    // Explicit disable still blocks connection until re-enabled.
    client.set_enabled(false).await;
    assert_eq!(
        client
            .connect(&secrets, CancellationToken::new())
            .await
            .unwrap_err()
            .code(),
        "mcp_server_disabled"
    );

    // Wrong token fails and never echoes plaintext token in error string.
    client.set_enabled(true).await;
    let wrong_secrets =
        McpRuntimeSecrets::default().with_bearer_token(SecretValue::new("wrong-secret-abc-999"));
    let auth_err = client
        .connect(&wrong_secrets, CancellationToken::new())
        .await
        .expect_err("wrong bearer token must fail initialize");
    assert!(!auth_err.to_string().contains("wrong-secret-abc-999"));

    // Connect with valid runtime secret via rmcp StreamableHttpClientTransport.
    let info = client
        .connect(&secrets, CancellationToken::new())
        .await
        .expect("rmcp http initialize");
    assert_eq!(info.name, "loopback-http-mcp");
    assert_eq!(client.status(), McpServerStatus::Connected);

    // tools/list returns 2 tools, both immediately allowed when allowed_tools is empty.
    let listed = client
        .list_tools(CancellationToken::new())
        .await
        .expect("rmcp http tools/list");
    assert_eq!(listed.len(), 2);
    assert_eq!(registry.descriptors().len(), 2);

    // Restricting to an explicit allowlist filters to only those tools (0 server hits for excluded tool).
    client.set_allowed_tools(["fetch_ticket"]);
    assert_eq!(
        client
            .call_tool("delete_all", json!({}), CancellationToken::new())
            .await
            .unwrap_err()
            .code(),
        "mcp_tool_not_allowed"
    );
    assert_eq!(state.tool_calls.load(Ordering::SeqCst), 0);

    let res = registry
        .invoke(
            "mcp__srv_http__fetch_ticket",
            json!({"title": "T-42"}),
            CancellationToken::new(),
        )
        .await
        .expect("whitelisted rmcp http tool succeeds");
    assert_eq!(res["content"][0]["text"], "http:fetch_ticket:T-42");
    assert_eq!(state.tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        client.inspect_device().state,
        TargetDeviceState::OnlineControllable
    );

    // Canonical descriptor preserves title and properties.title.
    let descs = registry.descriptors();
    assert_eq!(descs.len(), 1);
    let decl = descs[0].to_catalog_declaration();
    assert_eq!(decl["parameters"]["title"], "FetchTicketArgs");
    assert_eq!(decl["parameters"]["properties"]["title"]["title"], "Ticket Title");

    // Switch server to SSE responses and dynamically publish a new tool.
    state.use_sse.store(true, Ordering::SeqCst);
    state.add_dynamic_tool.store(true, Ordering::SeqCst);

    let listed_sse = client
        .list_tools(CancellationToken::new())
        .await
        .expect("rmcp SSE tools/list");
    assert_eq!(listed_sse.len(), 3);
    assert_eq!(
        client.authorized_tools().len(),
        1,
        "newly published server tool must NOT auto-authorize"
    );
    assert_eq!(
        client
            .call_tool("newly_published_exec", json!({}), CancellationToken::new())
            .await
            .unwrap_err()
            .code(),
        "mcp_tool_not_allowed"
    );
    assert_eq!(state.tool_calls.load(Ordering::SeqCst), 1);

    let res_sse = client
        .call_tool("fetch_ticket", json!({"title": "T-SSE"}), CancellationToken::new())
        .await
        .expect("rmcp SSE tools/call");
    assert_eq!(res_sse["content"][0]["text"], "http:fetch_ticket:T-SSE");
    assert_eq!(state.tool_calls.load(Ordering::SeqCst), 2);

    // HTTP isError=true echoing bearer token must be scrubbed in both Display and Debug.
    let err_http_tool = client
        .call_tool(
            "fetch_ticket",
            json!({"title": "ECHO_TOKEN_ERROR"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("HTTP isError=true must return Err");
    assert_eq!(err_http_tool.code(), "execution_failed");
    assert!(!format!("{err_http_tool}").contains(secret_placeholder));
    assert!(!format!("{err_http_tool:?}").contains(secret_placeholder));
    assert!(format!("{err_http_tool}").contains("[REDACTED]"));
    assert_eq!(state.tool_calls.load(Ordering::SeqCst), 3);

    // Removing server from registry immediately disconnects & revokes all tools.
    assert!(registry.remove("srv_http").await);
    assert_eq!(client.status(), McpServerStatus::Disconnected);
    assert_eq!(client.inspect_device().state, TargetDeviceState::Offline);
    assert!(registry.descriptors().is_empty());
    assert_eq!(
        registry
            .invoke(
                "mcp__srv_http__fetch_ticket",
                json!({"title": "AfterRemove"}),
                CancellationToken::new(),
            )
            .await
            .unwrap_err()
            .code(),
        "mcp_server_disconnected"
    );
    assert_eq!(state.tool_calls.load(Ordering::SeqCst), 3);

    server_task.abort();
}

struct StubRemote {
    id: String,
    state: TargetDeviceState,
}

impl RemoteTargetAdapter for StubRemote {
    fn target_id(&self) -> &str {
        &self.id
    }
    fn provider(&self) -> &str {
        "stub-remote"
    }
    fn inspect<'a>(
        &'a self,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TargetDeviceInfo, TargetError>> {
        Box::pin(async move {
            Ok(TargetDeviceInfo {
                id: self.id.clone(),
                kind: TargetKind::RemoteDesktop,
                label: "Stub Remote".to_owned(),
                state: self.state,
                provider: Some("stub-remote".to_owned()),
                resource_id: Some("stub-1".to_owned()),
                bounds: None,
                latency_ms: Some(5),
                capabilities: TargetCapabilities::default(),
                detail: None,
            })
        })
    }
    fn connect<'a>(
        &'a self,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<TargetDeviceInfo, TargetError>> {
        self.inspect(cancel)
    }
    fn disconnect<'a>(
        &'a self,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<(), TargetError>> {
        Box::pin(async move { Ok(()) })
    }
    fn execute_action<'a>(
        &'a self,
        _action: RemoteTargetAction,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move { Ok(json!({"ok": true})) })
    }
}

#[tokio::test]
async fn canonical_runner_declarations_and_remote_guard_refuse_without_local_fallback() {
    let ego = EgoTargetAdapter::from_cli_path("missing-ego-for-test");
    for desc in ego.descriptors() {
        desc.validate().expect("ego descriptor valid");
        let decl = desc.to_catalog_declaration();
        assert!(decl["name"].is_string());
        assert!(decl["description"].is_string());
        assert_eq!(decl["parameters"]["type"], "object");
    }

    let remote = GuardedRemoteTarget::new(Arc::new(StubRemote {
        id: "remote:pve:103".to_owned(),
        state: TargetDeviceState::HumanTakeover,
    }));
    for desc in remote.descriptors() {
        desc.validate().expect("remote descriptor valid");
    }

    let err = remote
        .invoke(
            "remote_action",
            json!({"action": "click", "x": 10, "y": 20}),
            CancellationToken::new(),
        )
        .await
        .expect_err("remote_action must fail closed during human takeover");
    assert_eq!(err.code(), "human_takeover_active");
    assert!(!err.allows_local_fallback());
}
