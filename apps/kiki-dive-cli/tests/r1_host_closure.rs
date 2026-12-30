//! R1 Phase 2A host closure proofs for the `kikidive` production CLI path:
//!
//! 1. `SessionMeter` enforces an explicit `max_session_micro_usd` before the
//!    next HTTP call on a priced route (D10).
//! 2. Initial + `desktop_observe` frames travel as native multimodal images honoring
//!    `media.max_edge`, never as `image_base64` JSON text (D10).
//! 3. `routing.brain_fallbacks` switches on unreachable primary before output/action
//!    and never switches after auth failure or side effects (D10).
//! 4. `send_user_message` delivers through the resident daemon over IPC and the final
//!    is readable back from `DeliveryWindow` / `DeliveryHistory` (D03).
//! 5. Live `SharedToolAuthorization` revocation denies a revoked tool on an active
//!    zenpi host catalog while non-revoked tools stay callable (D12).
//! 6. External MCP servers resolve `KeyRef` credentials through the formal key
//!    store (`connect`, never `connect_keyless`), allow all exported tools when
//!    `allowed_tools` is empty, and honor live revocation (D12).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use cua_brain::catalog::{DiveToolCatalog, ToolChannel, ViewFilter};
use cua_brain::key_ref::EnvAndFileKeyStore;
use cua_brain::skydive::{
    DisplayController, DisplayListSnapshot, DisplayStrategy, DisplaySwitchReceipt,
    NegotiatedToolSet, SessionFuture, SharedToolAuthorization,
};
use cua_brain::turn_engine::{CallInvocationMeta, ToolError as EngineToolError, ToolHost};
use divekit_contract::{ExecutionEpoch, MonitorInfo, Rect};
use kiki_dive_contract::UserMessageItem;
use kiki_dive_runtime::daemon::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient};
use kiki_dive_runtime::delivery::StoredEntryKind;
use divekit_desktop::desktop::{DesktopBackend, FakeDesktop};
use kiki_dive_cli::tool_wiring::{
    FrozenViewZenpiCatalog, HostInvocationConfig, all_tool_capabilities, mount_configured_targets,
    register_display_tools,
};
use serde_json::{Value, json};

mod support;
use support::{FormBDaemon, HttpFixture, MockHttpResponse, binary, isolated_home, non_blank_frame};

fn local_model_config(endpoint: &str, extra: &str) -> String {
    format!(
        r#"version = 1
local_only = true

[providers.local]
kind = "openai-compat"
model = "gpt-4o"
endpoint = "{endpoint}/v1"

[routing]
speech = "disabled"
brain = "local"
decide = "local"
motor = "direct"
verify = "os"

{extra}
"#
    )
}

fn chat_completion_text(content: &str) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": "chatcmpl-test-text",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100}
        }),
    )
}

fn chat_completion_tool_call(call_id: &str, name: &str, args: &Value) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": "chatcmpl-test-tool",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": call_id,
                        "type": "function",
                        "function": {"name": name, "arguments": args.to_string()}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100}
        }),
    )
}

async fn run_cli(
    home: &std::path::Path,
    config_path: &std::path::Path,
    endpoint: &std::path::Path,
    prompt: &str,
) -> (i32, String, String) {
    let config_arg = config_path.to_path_buf();
    let endpoint = endpoint.to_path_buf();
    let home_path = home.to_path_buf();
    let prompt = prompt.to_owned();
    let mut command = binary();
    isolated_home(&mut command, &home_path);
    tokio::task::spawn_blocking(move || {
        let output = command
            .arg("run")
            .arg("--config")
            .arg(&config_arg)
            .args(["--prompt", &prompt, "--headless", "--json", "--ipc-endpoint"])
            .arg(&endpoint)
            .output()
            .expect("run kikidive run --prompt");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    })
    .await
    .expect("join CLI run")
}

async fn start_daemon(
    config_toml: &str,
    with_frame: bool,
) -> (FormBDaemon, Arc<FakeDesktop>) {
    let desk_app = kiki_dive_runtime::config::AppConfig::from_toml_str(config_toml)
        .expect("Kiki Dive config parses");
    let fake = Arc::new(FakeDesktop::new());
    if with_frame {
        fake.set_frame(non_blank_frame())
            .expect("seed fake desktop frame");
    }
    let desktop: Arc<dyn DesktopBackend> = Arc::clone(&fake) as Arc<dyn DesktopBackend>;
    let daemon = FormBDaemon::start(&desk_app, desktop).await;
    (daemon, fake)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_budget_stops_before_the_next_request_once_spent() {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                chat_completion_tool_call("call_observe_budget", "desktop_observe", &json!({}))
            } else {
                chat_completion_text("COMPLETED_WITH_ACCOUNTING")
            }
        } else {
            MockHttpResponse::json(
                404,
                json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });
    let config_toml = local_model_config(&model.base_url, "[control]\nmax_session_micro_usd = 1\n");
    let (daemon, _fake) = start_daemon(&config_toml, true).await;
    let home = tempfile::tempdir().expect("temp home");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");
    let (code, stdout, stderr) = run_cli(home.path(), &config_path, &daemon.endpoint, "hi").await;
    assert_ne!(code, 0, "a spent cap must not report success\nstdout: {stdout}");
    assert!(
        format!("{stdout}{stderr}").contains("budget_exceeded"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        model.request_count(),
        1,
        "the request after the cap is spent must never be sent"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unused_fallback_missing_credential_never_blocks_healthy_primary_route() {
    let model = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            chat_completion_text("PRIMARY_SUCCEEDED_WITHOUT_FALLBACK_KEY")
        } else {
            MockHttpResponse::json(
                404,
                json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });
    let config_toml = format!(
        r#"
version = 1
local_only = false

[providers.primary]
kind = "openai-compat"
endpoint = "{base}/v1"
model = "gpt-4o"

[providers.unconfigured_backup]
kind = "openai"
model = "gpt-4o-mini"
api_key_env = "RUSTCUA_MISSING_FALLBACK_KEY_99999"

[routing]
speech = "disabled"
brain = "primary"
brain_fallbacks = ["unconfigured_backup"]
decide = "local"
motor = "direct"
verify = "os"
"#,
        base = model.base_url
    );
    let (daemon, _fake) = start_daemon(&config_toml, true).await;
    let home = tempfile::tempdir().expect("temp home");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");
    let (code, stdout, stderr) = run_cli(home.path(), &config_path, &daemon.endpoint, "hi").await;
    assert_eq!(
        code, 0,
        "healthy primary route must succeed even when unused fallback lacks credentials\nstdout: {stdout}\nstderr: {stderr}"
    );
    let value: Value = serde_json::from_str(stdout.trim()).expect("success JSON");
    assert_eq!(value["completed"], true);
    assert_eq!(value["summary"], "PRIMARY_SUCCEEDED_WITHOUT_FALLBACK_KEY");
    daemon.shutdown().await;
}

fn collect_image_data_urls(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("image_url") {
                let url = map
                    .get("image_url")
                    .and_then(|inner| inner.get("url").and_then(Value::as_str).or_else(|| inner.as_str()));
                if let Some(url) = url
                    && url.starts_with("data:image/")
                {
                    out.push(url.to_owned());
                }
            }
            for child in map.values() {
                collect_image_data_urls(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_image_data_urls(item, out);
            }
        }
        _ => {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initial_and_observe_frames_travel_as_native_resized_images() {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                chat_completion_tool_call("call_observe_1", "desktop_observe", &json!({}))
            } else {
                chat_completion_text("visual done")
            }
        } else {
            MockHttpResponse::json(
                404,
                json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });
    let config_toml = local_model_config(
        &model.base_url,
        "[ui.media_transform]\nmax_edge_px = 320\n",
    );
    let (daemon, _fake) = start_daemon(&config_toml, true).await;
    let home = tempfile::tempdir().expect("temp home");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");
    let (code, stdout, stderr) = run_cli(home.path(), &config_path, &daemon.endpoint, "look").await;
    assert_eq!(code, 0, "run must succeed\nstdout: {stdout}\nstderr: {stderr}");
    let value: Value = serde_json::from_str(stdout.trim()).expect("run JSON");
    assert_eq!(value["summary"], "visual done");

    let requests = model.requests();
    assert_eq!(requests.len(), 2, "expected plan + follow-up requests: {requests:?}");
    let widths: Vec<u32> = vec![1280, 720];
    let source_ratio = f64::from(widths[0]) / f64::from(widths[1]);
    for (index, request) in requests.iter().enumerate() {
        let body: Value = serde_json::from_str(&request.body).expect("request JSON");
        let mut urls = Vec::new();
        collect_image_data_urls(&body, &mut urls);
        assert!(
            !urls.is_empty(),
            "request #{index} must carry a native multimodal image block: {body}"
        );
        for url in urls {
            let (header, encoded) = url
                .split_once(";base64,")
                .expect("data URL must carry base64 payload");
            assert!(
                header.contains("image/jpeg") || header.contains("image/png"),
                "unexpected image mime in {header}"
            );
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .expect("decode image base64");
            let image = image::load_from_memory(&bytes).expect("decode image bytes");
            assert!(
                image.width() <= 320 && image.height() <= 320,
                "request #{index} image {}x{} exceeds media max_edge 320",
                image.width(),
                image.height()
            );
            assert!(image.width() >= 2 && image.height() >= 2);
            let ratio = f64::from(image.width()) / f64::from(image.height());
            assert!(
                (ratio - source_ratio).abs() < 0.08,
                "request #{index} image aspect ratio {ratio} deviates from {source_ratio}"
            );
        }
        if index == 1 {
            let messages = body["messages"].as_array().expect("messages");
            let tool_message = messages
                .iter()
                .find(|message| message["role"] == "tool")
                .expect("follow-up request must carry the tool result");
            let serialized = tool_message.to_string();
            assert!(
                !serialized.contains("image_base64"),
                "tool result must never embed image_base64 JSON: {serialized}"
            );
            assert!(
                serialized.contains(r#"\"frame\":\"v"#),
                "tool result must describe the observation: {serialized}"
            );
        }
    }

    daemon.shutdown().await;
}

fn fallback_config(primary_endpoint: &str, backup_endpoint: &str) -> String {
    format!(
        r#"version = 1
local_only = true

[providers.primary]
kind = "openai-compat"
model = "primary-model"
endpoint = "{primary_endpoint}/v1"

[providers.backup]
kind = "openai-compat"
model = "backup-model"
endpoint = "{backup_endpoint}/v1"

[routing]
speech = "disabled"
brain = "primary"
brain_fallbacks = ["backup"]
decide = "local"
motor = "direct"
verify = "os"
"#
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn brain_fallbacks_switch_only_before_output_action_or_auth_denial() {
    // Positive: unreachable primary switches to the configured backup route.
    let backup = HttpFixture::start(|request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            chat_completion_text("fallback done")
        } else {
            MockHttpResponse::json(
                404,
                json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });
    let config_toml = fallback_config("http://127.0.0.1:1", &backup.base_url);
    let (daemon, _fake) = start_daemon(&config_toml, true).await;
    let home = tempfile::tempdir().expect("temp home");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");
    let (code, stdout, stderr) = run_cli(home.path(), &config_path, &daemon.endpoint, "hi").await;
    assert_eq!(code, 0, "fallback run must succeed\nstdout: {stdout}\nstderr: {stderr}");
    let value: Value = serde_json::from_str(stdout.trim()).expect("run JSON");
    assert_eq!(value["provider"], "backup");
    assert_eq!(value["model"], "backup-model");
    assert_eq!(value["route"], "backup/backup-model");
    assert_eq!(value["summary"], "fallback done");
    assert_eq!(backup.request_count(), 1, "backup route must be called exactly once");
    daemon.shutdown().await;

    // Negative (a): an authentication denial never retries another provider.
    let denied_primary = HttpFixture::start(|request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            MockHttpResponse::json(
                401,
                json!({"error": {"code": "invalid_api_key", "message": "unauthorized"}}),
            )
        } else {
            MockHttpResponse::json(404, json!({"error": {"message": "unexpected"}}))
        }
    });
    let backup_denied = HttpFixture::start(|request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            chat_completion_text("should not be used")
        } else {
            MockHttpResponse::json(404, json!({"error": {"message": "unexpected"}}))
        }
    });
    let config_toml = fallback_config(&denied_primary.base_url, &backup_denied.base_url);
    let (daemon, _fake) = start_daemon(&config_toml, true).await;
    let home = tempfile::tempdir().expect("temp home a");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config a");
    let (code, stdout, stderr) = run_cli(home.path(), &config_path, &daemon.endpoint, "hi").await;
    assert_ne!(code, 0, "401 must fail the run\nstdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        backup_denied.request_count(),
        0,
        "auth denial must not fall back to backup"
    );
    daemon.shutdown().await;

    // Negative (b): a run that already invoked a tool with side effects never falls back.
    let primary_calls = Arc::new(AtomicUsize::new(0));
    let side_effect_primary = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            if primary_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                chat_completion_tool_call(
                    "call_move_1",
                    "desktop_act",
                    &json!({"steps": [{"op": "move", "target": {"x": 0.25, "y": 0.5}}]}),
                )
            } else {
                MockHttpResponse::json(
                    503,
                    json!({"error": {"code": "unavailable", "message": "temporarily unavailable"}}),
                )
            }
        } else {
            MockHttpResponse::json(404, json!({"error": {"message": "unexpected"}}))
        }
    });
    let backup_side_effect = HttpFixture::start(|request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            chat_completion_text("should not be used after action")
        } else {
            MockHttpResponse::json(404, json!({"error": {"message": "unexpected"}}))
        }
    });
    let config_toml = fallback_config(&side_effect_primary.base_url, &backup_side_effect.base_url);
    let (daemon, fake) = start_daemon(&config_toml, true).await;
    let home = tempfile::tempdir().expect("temp home b");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config b");
    let (code, stdout, stderr) = run_cli(home.path(), &config_path, &daemon.endpoint, "move").await;
    assert_ne!(code, 0, "503 after action must fail\nstdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        fake.recorded().len(),
        1,
        "desktop must have received the planned move primitive: {:?}",
        fake.recorded()
    );
    assert_eq!(
        backup_side_effect.request_count(),
        0,
        "a run with side effects must not retry on a fallback provider"
    );
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_delivery_final_is_readable_from_the_resident_daemon() {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = HttpFixture::start(move |request| {
        if request.method == "POST" && request.path == "/v1/chat/completions" {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                chat_completion_tool_call(
                    "call_message_1",
                    "send_user_message",
                    &json!({"text": "final from host", "continue_work": false}),
                )
            } else {
                chat_completion_text("unexpected follow-up")
            }
        } else {
            MockHttpResponse::json(
                404,
                json!({"error": {"code": "not_found", "message": "unexpected route"}}),
            )
        }
    });
    let config_toml = local_model_config(&model.base_url, "");
    let (daemon, _fake) = start_daemon(&config_toml, true).await;
    let home = tempfile::tempdir().expect("temp home");
    let config_path = home.path().join("deskdive.toml");
    std::fs::write(&config_path, &config_toml).expect("write config");
    let (code, stdout, stderr) =
        run_cli(home.path(), &config_path, &daemon.endpoint, "notify me").await;
    assert_eq!(code, 0, "run must succeed\nstdout: {stdout}\nstderr: {stderr}");
    let value: Value = serde_json::from_str(stdout.trim()).expect("run JSON");
    assert_eq!(value["summary"], "final from host", "value: {value}");
    let session_id = value["session_id"]
        .as_str()
        .expect("run session id")
        .to_owned();

    let client = LocalIpcClient::new(daemon.endpoint.clone());
    let window = client
        .request(IpcRequest::DeliveryWindow {
            session_id: session_id.clone(),
        })
        .await
        .expect("DeliveryWindow request");
    match window {
        IpcResponse::DeliveryWindow(window) => {
            assert!(
                window.items.iter().any(|item| matches!(
                    item,
                    UserMessageItem::Final { text, .. } if text == "final from host"
                )),
                "resident delivery window must expose the accepted final: {:?}",
                window.items
            );
        }
        other => panic!("unexpected DeliveryWindow response: {other:?}"),
    }
    let history = client
        .request(IpcRequest::DeliveryHistory {
            session_id,
            before_id: None,
            limit: Some(50),
        })
        .await
        .expect("DeliveryHistory request");
    match history {
        IpcResponse::DeliveryHistory(records) => {
            assert!(
                records.iter().any(|record| {
                    matches!(record.kind, StoredEntryKind::Final | StoredEntryKind::Alert)
                        && record.text_preview.contains("final from host")
                }),
                "resident delivery history must persist the accepted final: {records:?}"
            );
        }
        other => panic!("unexpected DeliveryHistory response: {other:?}"),
    }

    daemon.shutdown().await;
}

struct MockDisplayController;

impl DisplayController for MockDisplayController {
    fn list_displays(&self) -> SessionFuture<'_, Result<DisplayListSnapshot, String>> {
        Box::pin(async {
            Ok(DisplayListSnapshot {
                strategy: DisplayStrategy::PrimaryOnly,
                active_display_id: Some("disp-1".to_owned()),
                pointer_display_id: Some("disp-1".to_owned()),
                allowed_monitor_ids: Some(vec!["disp-1".to_owned(), "disp-2".to_owned()]),
                displays: vec![
                    MonitorInfo {
                        id: "disp-1".to_owned(),
                        bounds: Rect {
                            x: 0,
                            y: 0,
                            width: 1280,
                            height: 720,
                        },
                        scale_factor: 1.0,
                        primary: true,
                        work_area: None,
                    },
                    MonitorInfo {
                        id: "disp-2".to_owned(),
                        bounds: Rect {
                            x: 1280,
                            y: 0,
                            width: 1920,
                            height: 1080,
                        },
                        scale_factor: 1.0,
                        primary: false,
                        work_area: None,
                    },
                ],
            })
        })
    }

    fn switch_display(
        &self,
        display_id: String,
    ) -> SessionFuture<'_, Result<DisplaySwitchReceipt, String>> {
        Box::pin(async move {
            Ok(DisplaySwitchReceipt {
                display_id,
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
                observation_id: 9,
                frame_width: 1280,
                frame_height: 720,
                released_inputs_count: 0,
            })
        })
    }
}

#[tokio::test]
async fn live_revocation_denies_revoked_tool_on_active_zenpi_catalog() {
    let mut catalog = DiveToolCatalog::new();
    register_display_tools(&mut catalog, Arc::new(MockDisplayController))
        .expect("register display tools");
    let capabilities = all_tool_capabilities();
    let view = Arc::new(catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: capabilities.clone(),
        user_grants: capabilities,
        is_root_session: true,
    }));
    let names = view.names();
    let authorization = SharedToolAuthorization::new(NegotiatedToolSet::reconcile(&names, &names));
    let catalog = FrozenViewZenpiCatalog::new(
        view,
        HostInvocationConfig::new("session-live", "task-live", ExecutionEpoch(1)),
    )
    .with_authorization(authorization.clone());
    let meta = |call_key: &str| {
        Some(CallInvocationMeta {
            session_id: "session-live".to_owned(),
            turn_id: "turn-1".to_owned(),
            call_id: call_key.to_owned(),
            input_segment: 0,
            delivery_conclude_eligible: false,
        })
    };

    let before = catalog
        .invoke("list_displays", meta("call-1"), json!({}))
        .await
        .expect("authorized tool must execute before revocation");
    assert!(
        before.output["displays"].is_array(),
        "list_displays output: {}",
        before.output
    );

    assert!(
        authorization.revoke_tool("list_displays"),
        "revoking an authorized tool must succeed"
    );
    let denied = catalog
        .invoke("list_displays", meta("call-2"), json!({}))
        .await;
    match denied {
        Err(EngineToolError::PolicyDenied { tool, .. }) => {
            assert_eq!(tool, "list_displays");
        }
        Err(other) => panic!("expected PolicyDenied after revocation, got {other:?}"),
        Ok(_) => panic!("revoked tool must not execute on the active session"),
    }

    let still = catalog
        .invoke("switch_display", meta("call-3"), json!({"display_id": "disp-2"}))
        .await
        .expect("non-revoked tool must stay callable");
    assert_eq!(still.output["switched"], true);
    assert_eq!(still.output["display_id"], "disp-2");
}


fn mcp_fixture_response(request: &support::RecordedHttpRequest) -> MockHttpResponse {
    if request.method != "POST" {
        return MockHttpResponse::raw(405, "text/plain", "");
    }
    let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
    let Some(id) = body.get("id").cloned() else {
        // JSON-RPC notification (`notifications/initialized`): 202 Accepted, no body.
        return MockHttpResponse::raw(202, "text/plain", "");
    };
    let reply = match method {
        "initialize" => {
            let requested = body
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-03-26");
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": requested,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "fixture-mcp", "version": "0.1.0" }
                }
            })
        }
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [{
                    "name": "echo",
                    "description": "Echo text back.",
                    "inputSchema": {
                        "type": "object",
                        "properties": { "text": { "type": "string" } },
                        "required": ["text"]
                    }
                }]
            }
        }),
        "tools/call" => {
            let text = body
                .pointer("/params/arguments/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": format!("pong:{text}") }]
                }
            })
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("unknown method {other}") }
        }),
    };
    MockHttpResponse::json(200, reply).with_header("mcp-session-id", "sess-r1-mcp")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_servers_resolve_keyref_credentials_and_allow_all_tools_by_default() {
    let _configuration = MCP_CONFIGURATION.lock().await;
    const ENV_NAME: &str = "R1_MCP_DEMO_TOKEN_4E7A";
    const TOKEN: &str = "mcp-bearer-sentinel-4e7a9c";
    let fixture = HttpFixture::start(mcp_fixture_response);
    let config_toml = format!(
        r#"version = 1

[routing]

[tools.mcp.servers.demo]
name = "Demo MCP"
transport = "http"
url = "{}/mcp"
credential_ref = "{ENV_NAME}"
"#,
        fixture.base_url
    );
    let app =
        kiki_dive_runtime::config::AppConfig::from_toml_str(&config_toml).expect("parse DeskAppConfig");
    let entry = &app.tools.mcp.servers["demo"];
    assert!(entry.enabled, "user-added MCP servers default to enabled = true");
    assert!(
        entry.allowed_tools.is_empty(),
        "omitted allowed_tools must default to the allow-all empty list"
    );

    // SAFETY: this test binary uses a unique, test-only environment variable
    // name; no other test reads or writes it.
    unsafe { std::env::set_var(ENV_NAME, TOKEN) };
    let home = tempfile::tempdir().expect("temp home");
    let key_store = EnvAndFileKeyStore::new(home.path().join("credentials.toml"));
    let mut catalog = DiveToolCatalog::new();
    let mounted = mount_configured_targets(
        &mut catalog,
        &app.targets,
        &app.tools,
        "skydive",
        &key_store,
        home.path(),
    )
    .await
    .expect("mount configured targets");
    assert_eq!(mounted.mcp_servers, vec!["demo".to_owned()]);
    let requests_after_first_turn = fixture.request_count();
    let next_turn = mount_configured_targets(
        &mut DiveToolCatalog::new(),
        &app.targets,
        &app.tools,
        "chat",
        &key_store,
        home.path(),
    )
    .await
    .expect("mount for the next turn");
    let reports = kiki_dive_cli::mcp_runtime::mcp_connection_reports(&app.tools, &key_store);
    unsafe { std::env::remove_var(ENV_NAME) };
    assert_eq!(next_turn.mcp_servers, vec!["demo".to_owned()]);
    assert_eq!(
        fixture.request_count(),
        requests_after_first_turn,
        "the next turn must reuse the open connection"
    );
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].state, cua_targets::McpConnectionState::Connected);
    assert_eq!(reports[0].tool_count, 1);

    let requests = fixture.requests();
    let initialize = requests
        .iter()
        .find(|request| {
            request.method == "POST" && request.body.contains("\"method\":\"initialize\"")
        })
        .unwrap_or_else(|| panic!("expected an MCP initialize request: {requests:?}"));
    let expected_auth = format!("Bearer {TOKEN}");
    assert_eq!(
        initialize.header("authorization"),
        Some(expected_auth.as_str()),
        "initialize headers: {:?}",
        initialize.headers
    );
    let post_count = requests
        .iter()
        .filter(|request| request.method == "POST")
        .count();
    assert!(post_count >= 3, "initialize + tools/list + notifications/initialized expected: {requests:?}");
    assert!(
        requests
            .iter()
            .filter(|request| request.method == "POST")
            .all(|request| request.header("authorization") == Some(expected_auth.as_str())),
        "every MCP request must carry the resolved KeyRef bearer credential: {requests:?}"
    );

    // Empty `allowed_tools` allows every exported tool through the live host
    // catalog; revocation is enforced locally before touching the server.
    let capabilities = all_tool_capabilities();
    let view = Arc::new(catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: capabilities.clone(),
        user_grants: capabilities,
        is_root_session: true,
    }));
    let names = view.names();
    assert!(
        names.iter().any(|name| name == "mcp__demo__echo"),
        "MCP tools must mount by default when allowed_tools is empty: {names:?}"
    );
    let authorization = SharedToolAuthorization::new(NegotiatedToolSet::reconcile(&names, &names));
    let live = FrozenViewZenpiCatalog::new(
        view,
        HostInvocationConfig::new("session-mcp", "task-mcp", ExecutionEpoch(1)),
    )
    .with_authorization(authorization.clone());
    let meta = |call_key: &str| {
        Some(CallInvocationMeta {
            session_id: "session-mcp".to_owned(),
            turn_id: "turn-1".to_owned(),
            call_id: call_key.to_owned(),
            input_segment: 0,
            delivery_conclude_eligible: false,
        })
    };
    let echoed = live
        .invoke("mcp__demo__echo", meta("call-mcp-1"), json!({"text": "hello"}))
        .await
        .expect("allow-by-default MCP tool must invoke");
    assert!(
        echoed.output.to_string().contains("pong:hello"),
        "MCP tool output: {}",
        echoed.output
    );

    assert!(
        authorization.revoke_tool("mcp__demo__echo"),
        "revoking an MCP tool must succeed"
    );
    let requests_before_revoked_call = fixture.request_count();
    match live
        .invoke("mcp__demo__echo", meta("call-mcp-2"), json!({"text": "blocked"}))
        .await
    {
        Err(EngineToolError::PolicyDenied { tool, .. }) => {
            assert_eq!(tool, "mcp__demo__echo");
        }
        Err(other) => panic!("expected PolicyDenied after MCP revocation, got {other:?}"),
        Ok(_) => panic!("revoked MCP tool must not execute on the active session"),
    }
    assert_eq!(
        fixture.request_count(),
        requests_before_revoked_call,
        "a revoked MCP tool must be denied locally without reaching the server"
    );
}

/// MCP connections are process-wide and follow the latest configuration.
static MCP_CONFIGURATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_server_with_unresolved_or_disabled_entry_never_connects() {
    let _configuration = MCP_CONFIGURATION.lock().await;
    const ENV_NAME: &str = "R1_MCP_MISSING_TOKEN_C21B";
    let fixture = HttpFixture::start(|_request| {
        MockHttpResponse::json(
            500,
            json!({"error": {"code": "unexpected", "message": "must never be called"}}),
        )
    });
    let config_toml = format!(
        r#"version = 1

[routing]

[tools.mcp.servers.missing]
name = "Missing Credential MCP"
transport = "http"
url = "{}/missing"
credential_ref = "{ENV_NAME}"

[tools.mcp.servers.off]
name = "Disabled MCP"
transport = "http"
url = "{}/off"
enabled = false
"#,
        fixture.base_url, fixture.base_url
    );
    let app =
        kiki_dive_runtime::config::AppConfig::from_toml_str(&config_toml).expect("parse DeskAppConfig");
    assert!(!app.tools.mcp.servers["off"].enabled);
    let home = tempfile::tempdir().expect("temp home");
    let key_store = EnvAndFileKeyStore::new(home.path().join("credentials.toml"));
    let mut catalog = DiveToolCatalog::new();
    let mounted = mount_configured_targets(
        &mut catalog,
        &app.targets,
        &app.tools,
        "skydive",
        &key_store,
        home.path(),
    )
    .await
    .expect("mount continues past unusable MCP entries");
    assert!(
        mounted.mcp_servers.is_empty(),
        "unresolved or disabled MCP servers must not mount: {:?}",
        mounted.mcp_servers
    );
    assert_eq!(
        fixture.request_count(),
        0,
        "missing KeyRef credentials and disabled entries must never connect keyless"
    );
}
