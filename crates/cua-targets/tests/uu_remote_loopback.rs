//! End-to-end loopback integration tests for the thin NetEase UU Remote /
//! `kiki.cua.provider.v1` bus adapter and `uuyc-cli` wrapper.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use cua_targets::{
    CUA_PROVIDER_PROTOCOL, CuaProviderLease, GuardedRemoteTarget, REMOTE_ACTION_TOOL,
    REMOTE_INSPECT_TOOL, REMOTE_OBSERVE_TOOL, REMOTE_TAKEOVER_TOOL, REMOTE_TARGETS_TOOL,
    RemoteTargetAction, TargetDeviceState, TargetError, TargetToolRunner, UU_PROVIDER_ID,
    UuActRequest, UuObserveRequest, UuRemoteBusClient, UuRemoteBusTarget, UuRemoteFleetRunner,
    UuTakeoverRequest, UuycCliExecutor, UuycCommandOutput, connect_uuyc_device_with_executor,
    disconnect_uuyc_device_with_executor, discover_healthy_providers,
    list_uuyc_devices_with_executor, now_unix_ms, parse_uuyc_json_output,
    resolve_cua_provider_bus_dir_with_env, scan_provider_leases, validate_loopback_endpoint,
    validate_uuyc_device_id,
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

struct MockBusState {
    expected_token: String,
    takeover_uu: Mutex<bool>,
    recorded_actions: Mutex<Vec<Value>>,
    fail_with_token_echo: Mutex<bool>,
}

fn check_bearer(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {expected}"))
}

async fn handle_health(State(state): State<Arc<MockBusState>>, headers: HeaderMap) -> Response {
    if !check_bearer(&headers, &state.expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "code": "unauthorized", "message": "Invalid Bearer token." })),
        )
            .into_response();
    }
    Json(json!({
        "ok": true,
        "providerId": UU_PROVIDER_ID,
        "pid": 4242,
        "updatedAtMs": now_unix_ms(),
    }))
    .into_response()
}

async fn handle_targets(State(state): State<Arc<MockBusState>>, headers: HeaderMap) -> Response {
    if !check_bearer(&headers, &state.expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "code": "unauthorized", "message": "Invalid Bearer token." })),
        )
            .into_response();
    }
    let uu_takeover = *state.takeover_uu.lock().unwrap();
    Json(json!({
        "ok": true,
        "targets": [
            {
                "id": "uu:1000001",
                "providerId": "kiki-uu-remote",
                "provider": "uu-remote",
                "transport": "uu-win32",
                "kind": "remote-desktop",
                "label": "workstation-demo-01",
                "platform": "desktop",
                "online": true,
                "state": "active",
                "takeoverActive": uu_takeover,
                "controlledBy": if uu_takeover { "human" } else { "agent" },
                "dimensions": { "width": 2043, "height": 1150, "scaleFactor": 1 },
                "capabilities": ["screenshot", "zoom", "click", "type", "key", "clipboard", "takeover"]
            },
            {
                "id": "pve:pve-demo:103",
                "providerId": "kiki-uu-remote",
                "provider": "pve-qmp",
                "transport": "pve-rfb",
                "kind": "remote-desktop",
                "label": "vm-demo-01",
                "platform": "desktop",
                "online": true,
                "state": "active",
                "takeoverActive": false,
                "controlledBy": "agent",
                "dimensions": { "width": 1024, "height": 768, "scaleFactor": 1 },
                "capabilities": ["screenshot", "click", "type", "key", "takeover"]
            },
            {
                "id": "vnc:10.0.0.5:5900",
                "providerId": "kiki-uu-remote",
                "provider": "rfb",
                "transport": "vnc-rfb",
                "kind": "remote-desktop",
                "label": "lab-workstation",
                "platform": "desktop",
                "online": true,
                "state": "active",
                "takeoverActive": false,
                "controlledBy": "agent",
                "dimensions": { "width": 1920, "height": 1080, "scaleFactor": 1 },
                "capabilities": ["screenshot", "click", "type", "key", "takeover"]
            }
        ]
    }))
    .into_response()
}

async fn handle_observe(
    State(state): State<Arc<MockBusState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_bearer(&headers, &state.expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "code": "unauthorized", "message": "Invalid Bearer token." })),
        )
            .into_response();
    }
    if *state.fail_with_token_echo.lock().unwrap() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "ok": false,
                "code": "internal_error",
                "message": format!("upstream leak {}", state.expected_token)
            })),
        )
            .into_response();
    }
    let target_id = body
        .get("targetId")
        .and_then(Value::as_str)
        .unwrap_or("uu:1000001");
    Json(json!({
        "ok": true,
        "targetId": target_id,
        "transport": "uu-win32",
        "screenshotId": "shot-001",
        "frameHash": "abc123",
        "mimeType": "image/png",
        "imageBase64": "iVBORw0KGgo=",
        "logicalSize": { "width": 2043, "height": 1150 },
        "takeoverActive": *state.takeover_uu.lock().unwrap(),
    }))
    .into_response()
}

async fn handle_act(
    State(state): State<Arc<MockBusState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_bearer(&headers, &state.expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "code": "unauthorized", "message": "Invalid Bearer token." })),
        )
            .into_response();
    }
    let target_id = body
        .get("targetId")
        .and_then(Value::as_str)
        .unwrap_or("uu:1000001");
    if target_id == "uu:1000001" && *state.takeover_uu.lock().unwrap() {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "code": "human_takeover_active",
                "targetId": target_id,
                "takeoverActive": true,
                "controlledBy": "human",
                "message": "Human takeover active on uu:1000001"
            })),
        )
            .into_response();
    }
    state.recorded_actions.lock().unwrap().push(body.clone());
    Json(json!({
        "ok": true,
        "targetId": target_id,
        "executed": body["actions"].as_array().map_or(0, Vec::len),
        "effect": "applied",
        "latencyMs": 14,
    }))
    .into_response()
}

async fn handle_takeover(
    State(state): State<Arc<MockBusState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_bearer(&headers, &state.expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "code": "unauthorized", "message": "Invalid Bearer token." })),
        )
            .into_response();
    }
    let target_id = body
        .get("targetId")
        .and_then(Value::as_str)
        .unwrap_or("uu:1000001");
    let active = body.get("active").and_then(Value::as_bool).unwrap_or(true);
    if target_id == "uu:1000001" {
        *state.takeover_uu.lock().unwrap() = active;
    }
    Json(json!({
        "ok": true,
        "targetId": target_id,
        "takeoverActive": active,
        "controlledBy": if active { "human" } else { "agent" },
    }))
    .into_response()
}

async fn spawn_mock_bus(token: &str) -> (String, Arc<MockBusState>) {
    let state = Arc::new(MockBusState {
        expected_token: token.to_owned(),
        takeover_uu: Mutex::new(false),
        recorded_actions: Mutex::new(Vec::new()),
        fail_with_token_echo: Mutex::new(false),
    });
    let app = Router::new()
        .route("/v1/health", get(handle_health))
        .route("/v1/targets", get(handle_targets))
        .route("/v1/observe", post(handle_observe))
        .route("/v1/act", post(handle_act))
        .route("/v1/takeover", post(handle_takeover))
        .with_state(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

#[tokio::test]
async fn bus_lease_discovery_auth_actions_takeover_and_zero_secret_leak() {
    let auth_token = "uu_bus_secret_token_9f8e7d6c5b4a3210fedcba98";
    let panel_token = "uu_panel_secret_token_1234567890abcdef987654";
    let (endpoint, state) = spawn_mock_bus(auth_token).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let now = now_unix_ms();

    // Valid active lease
    std::fs::write(
        tmp.path().join("kiki-uu-remote.json"),
        serde_json::to_string_pretty(&json!({
            "protocol": CUA_PROVIDER_PROTOCOL,
            "providerId": UU_PROVIDER_ID,
            "displayName": "NetEase UU Remote",
            "pid": 4242,
            "endpoint": endpoint,
            "authToken": auth_token,
            "humanPanelToken": panel_token,
            "startedAtMs": now.saturating_sub(10_000),
            "updatedAtMs": now,
            "ttlMs": 35_000,
            "capabilities": ["targets", "observe", "act", "clipboard", "takeover"]
        }))
        .unwrap(),
    )
    .unwrap();

    // Expired lease -> must be skipped
    std::fs::write(
        tmp.path().join("expired.json"),
        serde_json::to_string_pretty(&json!({
            "protocol": CUA_PROVIDER_PROTOCOL,
            "providerId": "expired-provider",
            "endpoint": endpoint,
            "authToken": auth_token,
            "updatedAtMs": now.saturating_sub(90_000),
            "ttlMs": 35_000
        }))
        .unwrap(),
    )
    .unwrap();

    // Non-loopback lease -> must be rejected
    std::fs::write(
        tmp.path().join("remote-ip.json"),
        serde_json::to_string_pretty(&json!({
            "protocol": CUA_PROVIDER_PROTOCOL,
            "providerId": "evil-remote",
            "endpoint": "http://192.168.1.9:49992",
            "authToken": auth_token,
            "updatedAtMs": now,
            "ttlMs": 35_000
        }))
        .unwrap(),
    )
    .unwrap();

    // 1. Scan & health probe
    let leases = scan_provider_leases(tmp.path(), now);
    assert_eq!(leases.len(), 1);
    let lease = &leases[0];

    // Zero secret leakage in Serialize & Debug
    let serialized = serde_json::to_string(lease).expect("serialize lease");
    assert!(!serialized.contains(auth_token));
    assert!(!serialized.contains(panel_token));
    assert!(!serialized.contains("authToken"));
    assert!(!serialized.contains("humanPanelToken"));

    let debug_str = format!("{lease:?}");
    assert!(!debug_str.contains(auth_token));
    assert!(!debug_str.contains(panel_token));
    assert!(debug_str.contains("[REDACTED]"));

    let providers =
        discover_healthy_providers(tmp.path(), Duration::from_secs(2), CancellationToken::new())
            .await;
    assert_eq!(providers.len(), 1);
    let client = Arc::clone(&providers[0]);

    let client_debug = format!("{client:?}");
    assert!(!client_debug.contains(auth_token));
    assert!(!client_debug.contains(panel_token));

    // 2. Enumerate uu:*, pve:*, vnc:* targets
    let targets = client
        .list_targets(CancellationToken::new())
        .await
        .expect("list targets");
    assert_eq!(targets.len(), 3);
    assert_eq!(targets[0].id, "uu:1000001");
    assert_eq!(targets[1].id, "pve:pve-demo:103");
    assert_eq!(targets[2].id, "vnc:10.0.0.5:5900");

    // 3. Observe & Act via GuardedRemoteTarget<UuRemoteBusTarget>
    let uu_target = Arc::new(UuRemoteBusTarget::new(
        Arc::clone(&client),
        "uu:1000001",
        "uu-win32",
    ));
    let guarded = GuardedRemoteTarget::new(uu_target);
    let info = guarded
        .inspect(CancellationToken::new())
        .await
        .expect("inspect uu target");
    assert_eq!(info.state, TargetDeviceState::OnlineControllable);
    assert!(info.capabilities.clipboard);

    let obs = guarded
        .execute_action(RemoteTargetAction::Observe, CancellationToken::new())
        .await
        .expect("observe uu target");
    assert_eq!(obs["screenshotId"], "shot-001");

    let click_res = guarded
        .execute_action(
            RemoteTargetAction::Click {
                x: 320,
                y: 480,
                button: "left".to_owned(),
                count: 1,
            },
            CancellationToken::new(),
        )
        .await
        .expect("click uu target");
    assert_eq!(click_res["ok"], true);

    let type_res = guarded
        .execute_action(
            RemoteTargetAction::TypeText {
                text: "hello uu".to_owned(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("type uu target");
    assert_eq!(type_res["ok"], true);

    let key_res = guarded
        .execute_action(
            RemoteTargetAction::KeyPress {
                key: "Enter".to_owned(),
            },
            CancellationToken::new(),
        )
        .await
        .expect("key uu target");
    assert_eq!(key_res["ok"], true);

    {
        let recorded = state.recorded_actions.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0]["coordinateMode"], "target_pixels");
        assert_eq!(recorded[0]["actions"][0]["kind"], "click");
        assert_eq!(recorded[0]["actions"][0]["x"], 320);
        assert_eq!(recorded[1]["actions"][0]["kind"], "type");
        assert_eq!(recorded[2]["actions"][0]["kind"], "key");
    }

    // 4. Engage human takeover -> mutating actions MUST fail closed with zero local fallback
    let takeover = client
        .set_takeover(
            &UuTakeoverRequest {
                target_id: "uu:1000001".to_owned(),
                active: true,
                reason: Some("user clicked".to_owned()),
            },
            CancellationToken::new(),
        )
        .await
        .expect("set takeover true");
    assert!(takeover.takeover_active);
    assert_eq!(takeover.controlled_by, "human");

    let blocked = guarded
        .execute_action(
            RemoteTargetAction::KeyPress {
                key: "Escape".to_owned(),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(blocked.code(), "human_takeover_active");
    assert!(!blocked.allows_local_fallback());

    // Direct bus /v1/act also maps HTTP 409 human_takeover_active cleanly
    let direct_blocked = client
        .act(
            &UuActRequest::new("uu:1000001", vec![json!({ "kind": "key", "key": "a" })]),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(direct_blocked.code(), "human_takeover_active");
    assert!(!direct_blocked.allows_local_fallback());

    // Passive observe remains permitted during human takeover
    let obs_during_takeover = guarded
        .execute_action(RemoteTargetAction::Observe, CancellationToken::new())
        .await
        .expect("passive observe allowed during takeover");
    assert_eq!(obs_during_takeover["ok"], true);

    // 5. Multi-target UuRemoteFleetRunner exposes all 5 canonical tools
    let fleet = UuRemoteFleetRunner::new(vec![Arc::clone(&client)]);
    let tool_names: Vec<String> = fleet.descriptors().into_iter().map(|d| d.name).collect();
    assert_eq!(
        tool_names,
        vec![
            REMOTE_TARGETS_TOOL,
            REMOTE_INSPECT_TOOL,
            REMOTE_OBSERVE_TOOL,
            REMOTE_ACTION_TOOL,
            REMOTE_TAKEOVER_TOOL,
        ]
    );
    let listed = fleet
        .invoke(REMOTE_TARGETS_TOOL, json!({}), CancellationToken::new())
        .await
        .expect("fleet list");
    assert_eq!(listed["targets"].as_array().unwrap().len(), 3);

    // Control pve target through fleet runner while uu:1000001 is in human takeover
    let pve_act = fleet
        .invoke(
            REMOTE_ACTION_TOOL,
            json!({
                "target_id": "pve:pve-demo:103",
                "action": "click",
                "x": 100,
                "y": 200
            }),
            CancellationToken::new(),
        )
        .await
        .expect("pve click through fleet");
    assert_eq!(pve_act["ok"], true);

    for (args, kind) in [
        (json!({ "action": "double_click", "x": 7, "y": 8 }), "click"),
        (json!({ "action": "drag", "x": 1, "y": 2, "to_x": 30, "to_y": 40 }), "drag"),
        (json!({ "action": "scroll", "x": 5, "y": 6, "delta_y": 240 }), "scroll"),
    ] {
        let mut args = args;
        args["target_id"] = json!("pve:pve-demo:103");
        fleet
            .invoke(REMOTE_ACTION_TOOL, args, CancellationToken::new())
            .await
            .expect(kind);
    }
    {
        let recorded = state.recorded_actions.lock().unwrap();
        let sent: Vec<&Value> = recorded[recorded.len() - 3..]
            .iter()
            .map(|request| &request["actions"][0])
            .collect();
        assert_eq!(sent[0]["kind"], "click");
        assert_eq!(sent[0]["count"], 2);
        assert_eq!(sent[1]["kind"], "drag");
        assert_eq!((&sent[1]["startX"], &sent[1]["endY"]), (&json!(1), &json!(40)));
        assert_eq!(sent[2]["kind"], "scroll");
        assert_eq!((&sent[2]["deltaX"], &sent[2]["deltaY"]), (&json!(0), &json!(240)));
    }

    // The model cannot end a takeover that belongs to a person.
    let release = fleet
        .invoke(
            REMOTE_TAKEOVER_TOOL,
            json!({ "target_id": "uu:1000001", "active": false }),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(release.code(), "human_takeover_active");
    assert!(*state.takeover_uu.lock().unwrap());

    // 6. Error message scrubbing prevents token echo from leaking
    *state.fail_with_token_echo.lock().unwrap() = true;
    let err = client
        .observe(
            &UuObserveRequest::for_target("uu:1000001"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(!err.to_string().contains(auth_token));
    assert!(err.to_string().contains("[REDACTED]"));

    // 7. Wrong Bearer token fails with TargetError::Unauthorized
    let wrong_lease = CuaProviderLease::parse_json(
        &serde_json::to_string(&json!({
            "protocol": CUA_PROVIDER_PROTOCOL,
            "providerId": UU_PROVIDER_ID,
            "endpoint": endpoint,
            "authToken": "wrong_token_000000000000000000000",
            "updatedAtMs": now,
            "ttlMs": 35_000
        }))
        .unwrap(),
        None,
    )
    .unwrap();
    let bad_client = UuRemoteBusClient::from_lease(wrong_lease).unwrap();
    let auth_err = bad_client
        .list_targets(CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(auth_err.code(), "target_unauthorized");
}

#[test]
fn loopback_endpoint_and_bus_dir_resolution_rules() {
    assert_eq!(
        validate_loopback_endpoint("http://127.0.0.1:49992").unwrap(),
        "http://127.0.0.1:49992"
    );
    assert!(validate_loopback_endpoint("https://127.0.0.1:49992").is_err());
    assert!(validate_loopback_endpoint("http://localhost:49992").is_err());
    assert!(validate_loopback_endpoint("http://10.0.0.2:49992").is_err());
    assert!(validate_loopback_endpoint("http://127.0.0.1:49992/v1").is_err());
    assert!(validate_loopback_endpoint("http://user:pass@127.0.0.1:49992").is_err());

    let explicit = resolve_cua_provider_bus_dir_with_env(
        Some("/custom/bus"),
        Some("/kiki/home"),
        Some(Path::new("/home/u")),
    );
    assert_eq!(explicit, Some(PathBuf::from("/custom/bus")));

    let from_kiki_home = resolve_cua_provider_bus_dir_with_env(
        None,
        Some("/kiki/home"),
        Some(Path::new("/home/u")),
    );
    assert_eq!(
        from_kiki_home,
        Some(PathBuf::from("/kiki/home/plugins/data/kiki-cua/providers"))
    );

    let from_user_home =
        resolve_cua_provider_bus_dir_with_env(None, None, Some(Path::new("/home/u")));
    assert_eq!(
        from_user_home,
        Some(PathBuf::from("/home/u/.kiki/plugins/data/kiki-cua/providers"))
    );
}

struct MockUuycExecutor {
    calls: Mutex<Vec<Vec<String>>>,
}

impl MockUuycExecutor {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl UuycCliExecutor for MockUuycExecutor {
    fn run_uuyc<'a>(
        &'a self,
        _cli_path: &'a Path,
        args: &'a [String],
        _timeout: Duration,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<UuycCommandOutput, TargetError>> {
        let args_owned = args.to_vec();
        self.calls.lock().unwrap().push(args_owned.clone());
        Box::pin(async move {
            let stdout = match args_owned.get(1).map(String::as_str) {
                Some("list") => "\u{feff}INFO initializing...\n{\"devices\":[{\"device_id\":\"dev-100\",\"name\":\"工作室台式机\",\"online\":true,\"os\":\"Windows\"},{\"device_id\":\"dev-200\",\"name\":\"家用笔记本\",\"online\":false,\"os\":\"macOS\"}]}".to_owned(),
                Some("status") => "\u{feff}{\"connections\":[{\"device_id\":\"dev-100\",\"status\":\"connected\"}]}".to_owned(),
                Some("connect") => json!({ "ok": true, "action": "connect", "device_id": args_owned[2] }).to_string(),
                Some("disconnect") => json!({ "ok": true, "action": "disconnect", "device_id": args_owned[2] }).to_string(),
                _ => "{}".to_owned(),
            };
            Ok(UuycCommandOutput {
                status_code: Some(0),
                stdout,
                stderr: String::new(),
            })
        })
    }
}

#[tokio::test]
async fn uuyc_cli_json_bom_parsing_and_injection_guard() {
    // Injection & invalid device_id checks
    assert!(validate_uuyc_device_id("").is_err());
    assert!(validate_uuyc_device_id("   ").is_err());
    assert!(validate_uuyc_device_id("--all").is_err());
    assert!(validate_uuyc_device_id("-f").is_err());
    assert!(validate_uuyc_device_id("dev-1\nrm").is_err());
    assert!(validate_uuyc_device_id("dev-1\0bad").is_err());
    assert_eq!(validate_uuyc_device_id("  dev-100  ").unwrap(), "dev-100");

    // BOM + prefix log line JSON parsing
    let parsed = parse_uuyc_json_output("\u{feff}banner line\n{\"ok\":true}").unwrap();
    assert_eq!(parsed["ok"], true);

    // List + status merge + connect/disconnect exact argv arrays
    let exec = MockUuycExecutor::new();
    let cli = Path::new("uuyc-cli.exe");
    let devices = list_uuyc_devices_with_executor(
        &exec,
        cli,
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("list devices");
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0].device_id, "dev-100");
    assert!(devices[0].online);
    assert!(devices[0].connected);
    assert_eq!(devices[1].device_id, "dev-200");
    assert!(!devices[1].online);
    assert!(!devices[1].connected);

    let conn = connect_uuyc_device_with_executor(
        &exec,
        cli,
        "dev-100",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("connect");
    assert_eq!(conn["device_id"], "dev-100");

    let disc = disconnect_uuyc_device_with_executor(
        &exec,
        cli,
        "dev-100",
        Duration::from_secs(2),
        CancellationToken::new(),
    )
    .await
    .expect("disconnect");
    assert_eq!(disc["device_id"], "dev-100");

    // Attempting disconnect with empty or flag-like ID fails BEFORE executing CLI
    let before_calls = exec.calls.lock().unwrap().len();
    assert!(
        disconnect_uuyc_device_with_executor(
            &exec,
            cli,
            "",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .is_err()
    );
    assert!(
        disconnect_uuyc_device_with_executor(
            &exec,
            cli,
            "--all",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .is_err()
    );
    assert_eq!(exec.calls.lock().unwrap().len(), before_calls);
}

#[cfg(unix)]
#[tokio::test]
async fn abandoned_uuyc_query_ends_its_process() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().expect("temp dir");
    let pid_file = dir.path().join("pid");
    let cli = dir.path().join("uuyc-cli");
    std::fs::write(
        &cli,
        format!("#!/bin/sh\necho $$ > '{}'\nexec sleep 60\n", pid_file.display()),
    )
    .expect("write fake cli");
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    let args = vec!["device".to_owned()];
    let query = cua_targets::SystemUuycCliExecutor;
    let run = query.run_uuyc(&cli, &args, Duration::from_secs(60), CancellationToken::new());
    let pid = tokio::select! {
        result = run => panic!("the fake cli never answers: {result:?}"),
        pid = async {
            loop {
                match std::fs::read_to_string(&pid_file) {
                    Ok(pid) if pid.ends_with('\n') => break pid.trim().to_owned(),
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        } => pid,
    };

    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while alive() {
        assert!(std::time::Instant::now() < deadline, "process {pid} was left running");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
