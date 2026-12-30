//! Integration tests verifying that `mount_configured_targets` and
//! `mount_uu_remote_from_bus_dir` auto-discover live `kiki.cua.provider.v1`
//! (UU Remote / PVE / VNC) targets and mount them into `DiveToolCatalog`
//! cleanly alongside Android ADB, without a manual allowlist gate and without
//! fatal errors when offline.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use cua_brain::catalog::{DiveToolCatalog, ToolChannel, ViewFilter};
use cua_brain::key_ref::EnvAndFileKeyStore;
use cua_brain::turn_engine::{CallInvocationMeta, ToolHost};
use divekit_contract::ExecutionEpoch;
use cua_targets::{
    CUA_PROVIDER_PROTOCOL, REMOTE_ACTION_TOOL, REMOTE_INSPECT_TOOL, REMOTE_OBSERVE_TOOL,
    REMOTE_TAKEOVER_TOOL, REMOTE_TARGETS_TOOL, UU_PROVIDER_ID, now_unix_ms,
};
use kiki_dive_cli::tool_wiring::{
    FrozenViewZenpiCatalog, HostInvocationConfig, all_tool_capabilities, host_target_channels,
    mount_configured_targets, mount_uu_remote_from_bus_dir,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

struct MockBus {
    token: String,
    takeover: Mutex<bool>,
    actions: Mutex<Vec<Value>>,
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {token}"))
}

async fn health(State(s): State<Arc<MockBus>>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &s.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({
        "ok": true,
        "providerId": UU_PROVIDER_ID,
        "pid": 9001,
        "updatedAtMs": now_unix_ms()
    }))
    .into_response()
}

async fn targets(State(s): State<Arc<MockBus>>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &s.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let tk = *s.takeover.lock().unwrap();
    Json(json!({
        "ok": true,
        "targets": [
            {
                "id": "uu:1516862",
                "providerId": UU_PROVIDER_ID,
                "provider": "uu-remote",
                "transport": "uu-win32",
                "kind": "remote-desktop",
                "label": "dlp工控机",
                "platform": "desktop",
                "online": true,
                "state": "active",
                "takeoverActive": tk,
                "controlledBy": if tk { "human" } else { "agent" },
                "dimensions": { "width": 2043, "height": 1150, "scaleFactor": 1 },
                "capabilities": ["screenshot", "click", "type", "key", "clipboard", "takeover"]
            },
            {
                "id": "pve:pve-lab:103",
                "providerId": UU_PROVIDER_ID,
                "provider": "pve-qmp",
                "transport": "pve-rfb",
                "kind": "remote-desktop",
                "label": "demo-vm-xp",
                "platform": "desktop",
                "online": true,
                "state": "active",
                "takeoverActive": false,
                "controlledBy": "agent",
                "dimensions": { "width": 1024, "height": 768, "scaleFactor": 1 },
                "capabilities": ["screenshot", "click", "type", "key", "takeover"]
            }
        ]
    }))
    .into_response()
}

async fn observe(
    State(s): State<Arc<MockBus>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&headers, &s.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({
        "ok": true,
        "targetId": body["targetId"].as_str().unwrap_or("uu:1516862"),
        "screenshotId": "shot-wiring-1",
        "mimeType": "image/png",
        "imageBase64": "iVBORw0KGgo="
    }))
    .into_response()
}

async fn act(
    State(s): State<Arc<MockBus>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&headers, &s.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if body["targetId"].as_str() == Some("uu:1516862") && *s.takeover.lock().unwrap() {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "code": "human_takeover_active",
                "targetId": "uu:1516862",
                "takeoverActive": true,
                "controlledBy": "human",
                "message": "Human takeover active"
            })),
        )
            .into_response();
    }
    s.actions.lock().unwrap().push(body.clone());
    Json(json!({ "ok": true, "executed": 1 })).into_response()
}

async fn takeover(
    State(s): State<Arc<MockBus>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&headers, &s.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let active = body["active"].as_bool().unwrap_or(true);
    *s.takeover.lock().unwrap() = active;
    Json(json!({
        "ok": true,
        "targetId": body["targetId"].as_str().unwrap_or("uu:1516862"),
        "takeoverActive": active,
        "controlledBy": if active { "human" } else { "agent" }
    }))
    .into_response()
}

#[tokio::test]
async fn mount_configured_targets_auto_discovers_uu_remote_bus_and_invokes_through_catalog() {
    let token = "wiring_test_bearer_token_abcdef0123456789";
    let bus_state = Arc::new(MockBus {
        token: token.to_owned(),
        takeover: Mutex::new(false),
        actions: Mutex::new(Vec::new()),
    });
    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/targets", get(targets))
        .route("/v1/observe", post(observe))
        .route("/v1/act", post(act))
        .route("/v1/takeover", post(takeover))
        .with_state(Arc::clone(&bus_state));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let bus_dir = tempfile::tempdir().unwrap();
    let now = now_unix_ms();
    std::fs::write(
        bus_dir.path().join("kiki-uu-remote.json"),
        serde_json::to_string_pretty(&json!({
            "protocol": CUA_PROVIDER_PROTOCOL,
            "providerId": UU_PROVIDER_ID,
            "displayName": "NetEase UU Remote",
            "pid": 9001,
            "endpoint": format!("http://127.0.0.1:{port}"),
            "authToken": token,
            "startedAtMs": now.saturating_sub(5000),
            "updatedAtMs": now,
            "ttlMs": 35_000,
            "capabilities": ["targets", "observe", "act", "takeover"]
        }))
        .unwrap(),
    )
    .unwrap();

    // 1. Mount via mount_configured_targets using KIKI_CUA_BUS_DIR (isolating
    //    KIKI_DIVE_DEVICE_RUNTIME_FILE so a live host daemon on the developer machine
    //    does not inject real host devices into this v1-only wiring test).
    let prev_bus_dir = std::env::var_os("KIKI_CUA_BUS_DIR");
    let prev_rt_file = std::env::var_os("KIKI_DIVE_DEVICE_RUNTIME_FILE");
    // SAFETY: single integration test binary; restored immediately after mount.
    unsafe {
        std::env::set_var("KIKI_CUA_BUS_DIR", bus_dir.path());
        std::env::set_var(
            "KIKI_DIVE_DEVICE_RUNTIME_FILE",
            bus_dir.path().join("device-ipc.runtime.json"),
        );
    }
    let cfg = kiki_dive_runtime::config::AppConfig::default();
    let key_store = EnvAndFileKeyStore::new(bus_dir.path().join("creds.toml"));
    let mut catalog = DiveToolCatalog::new();
    let mounted = mount_configured_targets(
        &mut catalog,
        &cfg.targets,
        &cfg.tools,
        "skydive",
        &key_store,
        bus_dir.path(),
    )
    .await
    .expect("mount configured targets");
    match prev_bus_dir {
        Some(prev) => unsafe { std::env::set_var("KIKI_CUA_BUS_DIR", prev) },
        None => unsafe { std::env::remove_var("KIKI_CUA_BUS_DIR") },
    }
    match prev_rt_file {
        Some(prev) => unsafe { std::env::set_var("KIKI_DIVE_DEVICE_RUNTIME_FILE", prev) },
        None => unsafe { std::env::remove_var("KIKI_DIVE_DEVICE_RUNTIME_FILE") },
    }

    assert_eq!(
        mounted.uu_remote_targets,
        vec![
            "uu:1516862".to_owned(),
            "pve:pve-lab:103".to_owned()
        ]
    );

    let caps = all_tool_capabilities();
    let view = Arc::new(catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps,
        is_root_session: true,
    }));
    let zenpi_catalog = FrozenViewZenpiCatalog::new(
        view,
        HostInvocationConfig::new("sess-uu", "task-uu", ExecutionEpoch(1)),
    );
    let names: Vec<String> = zenpi_catalog
        .tools()
        .into_iter()
        .map(|t| t.definition.name)
        .collect();
    for expected in [
        REMOTE_TARGETS_TOOL,
        REMOTE_INSPECT_TOOL,
        REMOTE_OBSERVE_TOOL,
        REMOTE_ACTION_TOOL,
        REMOTE_TAKEOVER_TOOL,
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing {expected} in mounted catalog: {names:?}"
        );
    }

    let meta = |id: &str| {
        Some(CallInvocationMeta {
            session_id: "sess-uu".to_owned(),
            turn_id: "turn-uu".to_owned(),
            call_id: id.to_owned(),
            input_segment: 1,
            delivery_conclude_eligible: false,
        })
    };

    // Invoke remote_observe & remote_action through the real catalog projection
    let obs = zenpi_catalog
        .invoke(
            REMOTE_OBSERVE_TOOL,
            meta("call-obs"),
            json!({ "target_id": "uu:1516862" }),
        )
        .await
        .expect("remote_observe via catalog");
    assert_eq!(obs.output["screenshotId"], "shot-wiring-1");

    let act_out = zenpi_catalog
        .invoke(
            REMOTE_ACTION_TOOL,
            meta("call-act"),
            json!({ "target_id": "uu:1516862", "action": "click", "x": 120, "y": 240 }),
        )
        .await
        .expect("remote_action via catalog");
    assert_eq!(act_out.output["ok"], true);
    {
        let recorded = bus_state.actions.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0]["targetId"], "uu:1516862");
        assert_eq!(recorded[0]["actions"][0]["kind"], "click");
        assert_eq!(recorded[0]["actions"][0]["x"], 120);
        assert_eq!(recorded[0]["actions"][0]["y"], 240);
    }

    // Misspelled field on the same mounted catalog must fail pre-dispatch with 0 extra receiver hits
    let misspelled = zenpi_catalog
        .invoke(
            REMOTE_ACTION_TOOL,
            meta("call-act-typo"),
            json!({ "targetId": "uu:1516862", "action": "click", "x": 10, "y": 20 }),
        )
        .await
        .expect_err("misspelled targetId must fail closed");
    assert!(
        format!("{misspelled:?}").contains("InvalidArguments")
            || format!("{misspelled:?}").contains("invalid_arguments"),
        "expected InvalidArguments on misspelled field, got {misspelled:?}"
    );
    assert_eq!(
        bus_state.actions.lock().unwrap().len(),
        1,
        "misspelled remote_action must produce 0 extra receiver hits"
    );

    // Engage takeover via remote_takeover and confirm next remote_action fails closed
    let tk_out = zenpi_catalog
        .invoke(
            REMOTE_TAKEOVER_TOOL,
            meta("call-tk"),
            json!({ "target_id": "uu:1516862", "active": true }),
        )
        .await
        .expect("remote_takeover via catalog");
    assert_eq!(tk_out.output["takeoverActive"], true);

    let denied = zenpi_catalog
        .invoke(
            REMOTE_ACTION_TOOL,
            meta("call-act-2"),
            json!({ "target_id": "uu:1516862", "action": "key_press", "key": "Enter" }),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{denied:?}").contains("PolicyDenied"),
        "expected PolicyDenied on human takeover, got {denied:?}"
    );
    assert_eq!(
        bus_state.actions.lock().unwrap().len(),
        1,
        "takeover-blocked remote_action must produce 0 extra receiver hits"
    );

    // 2. Empty/missing bus dir is non-fatal
    let empty_dir = tempfile::tempdir().unwrap();
    let mut empty_catalog = DiveToolCatalog::new();
    let empty_mounted =
        mount_uu_remote_from_bus_dir(&mut empty_catalog, empty_dir.path(), host_target_channels())
            .await
            .expect("empty bus dir must not fail");
    assert!(empty_mounted.is_empty());
}
