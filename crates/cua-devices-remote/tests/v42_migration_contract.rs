#![cfg(feature = "v42-cli")]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use cua_devices_remote::migration::{
    ExistingTarget, ExistingTargetCatalog, MigrationSources, MigrationSourceKind,
};
use cua_devices_remote::types::{ConnectionPhase, ControlHolder, RemoteTargetKey};
use cua_devices_remote::v42::cli::{
    build_global_args, build_list_computers_args, build_resources_args, candidate_v42_paths,
    list_computers, list_computers_with_runner, parse_computer_list_json,
    parse_computer_list_json_with_context, parse_help_outputs, parse_version_output,
    V42BinaryKind, V42CliInfo, V42CommandOutput, V42ComputerCatalog, V42GlobalOptions,
    V42Namespace, DEFAULT_V42_COMMAND_TIMEOUT_MS,
};
use cua_devices_remote::v42::control::{
    build_control_args, sanitize_control_op, V42ControlConfig, V42ControlSession,
    ALLOWED_CONTROL_OPS, DEFAULT_CONTROL_COMMAND_TIMEOUT_MS, DEFAULT_CONTROL_OPEN_TIMEOUT_MS,
};
use cua_devices_remote::v42::stream::{
    apply_stream_stderr_event, build_stream_args, derive_avc_codec_from_sps, is_idr_nal,
    is_pps_nal, is_sps_nal, pack_v42_binary_frame, split_annex_b_nal_units,
    unpack_v42_binary_frame, AnnexBParser, V42BinaryFrame, V42DesktopStream, V42StreamCaptureRect,
    V42StreamConfig, V42StreamStatus, V42_PACKET_H264, V42_PACKET_JPEG, V42_STREAM_MAGIC_0,
    V42_STREAM_MAGIC_1,
};
use cua_devices_remote::RemoteDriverError;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Mutex};

fn normalized(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[test]
fn v42_binary_kind_classifies_native_node_and_shell_wrappers() {
    assert_eq!(
        V42BinaryKind::from_extension_and_header(Some("exe"), b"MZ\x90\x00"),
        V42BinaryKind::NativeExecutable
    );
    assert_eq!(
        V42BinaryKind::from_extension_and_header(None, b"\x7fELF\x02\x01\x01"),
        V42BinaryKind::NativeExecutable
    );
    assert_eq!(
        V42BinaryKind::from_extension_and_header(Some("bin"), &[0xcf, 0xfa, 0xed, 0xfe, 0x00]),
        V42BinaryKind::NativeExecutable
    );
    assert_eq!(
        V42BinaryKind::from_extension_and_header(None, &[0xfe, 0xed, 0xfa, 0xce]),
        V42BinaryKind::NativeExecutable
    );
    assert_eq!(
        V42BinaryKind::from_extension_and_header(None, &[0xfe, 0xed, 0xfa, 0xcf]),
        V42BinaryKind::NativeExecutable
    );
    assert_eq!(
        V42BinaryKind::from_extension_and_header(None, &[0xca, 0xfe, 0xba, 0xbe]),
        V42BinaryKind::NativeExecutable
    );

    assert_eq!(
        V42BinaryKind::from_extension_and_header(Some("mjs"), b""),
        V42BinaryKind::NodeScript
    );
    assert_eq!(
        V42BinaryKind::from_extension_and_header(Some("cjs"), b""),
        V42BinaryKind::NodeScript
    );
    assert_eq!(
        V42BinaryKind::from_extension_and_header(None, b"#!/usr/bin/env node\nconsole.log(1)\n"),
        V42BinaryKind::NodeScript
    );
    // A Node shebang inside an `.exe`-named wrapper must never be classified as native.
    assert_eq!(
        V42BinaryKind::from_extension_and_header(Some("exe"), b"#!/usr/local/bin/node\n"),
        V42BinaryKind::NodeScript
    );

    for ext in ["cmd", "bat", "sh", "ps1"] {
        assert_eq!(
            V42BinaryKind::from_extension_and_header(Some(ext), b""),
            V42BinaryKind::ShellWrapper,
            "extension .{ext} must be a shell wrapper"
        );
    }
    assert_eq!(
        V42BinaryKind::from_extension_and_header(Some("exe"), b"#!/bin/sh\nexec v42\n"),
        V42BinaryKind::ShellWrapper
    );
    assert_eq!(
        V42BinaryKind::from_extension_and_header(None, b"#!/usr/bin/env bash\n"),
        V42BinaryKind::ShellWrapper
    );
    assert_eq!(
        V42BinaryKind::from_extension_and_header(
            None,
            b"@echo off\r\nnode \"%~dp0v42.mjs\" %*\r\n"
        ),
        V42BinaryKind::ShellWrapper
    );
    assert_eq!(
        V42BinaryKind::from_extension_and_header(None, &[0x01, 0x02, 0x03, 0x04]),
        V42BinaryKind::Unknown
    );
}

#[test]
fn v42_computer_list_keeps_same_label_computers_distinct() {
    let namespace = V42Namespace::default();
    assert_eq!(namespace.namespace_key(), "");

    let raw = r#"{
        "ok": true,
        "data": {
            "computers": [
                {"id": "m1-mbp", "name": "m1-mbp", "online": true, "featureset": ["desktop.v1"]},
                {"id": "i-b06e9bf7950f4e68d25d735312e5b6be", "name": "m1-mbp", "online": true, "featureset": ["core.terminal", "desktop.v1"]}
            ]
        }
    }"#;
    let records =
        parse_computer_list_json(raw, &namespace).expect("parse computer list JSON envelope");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].label, "m1-mbp");
    assert_eq!(records[1].label, "m1-mbp");
    assert_ne!(
        records[0].target_id(),
        records[1].target_id(),
        "same display label must never collapse distinct computer IDs"
    );
    assert_eq!(records[0].target_id(), "v42:m1-mbp:desktop");
    assert_eq!(
        records[1].target_id(),
        "v42:i-b06e9bf7950f4e68d25d735312e5b6be:desktop"
    );
    assert!(records[0].same_identity(&records[0]));
    assert!(!records[0].same_identity(&records[1]));
    assert_eq!(
        records[0].target_key(),
        RemoteTargetKey::V42Desktop {
            namespace: String::new(),
            computer_id: "m1-mbp".to_owned(),
        }
    );

    let catalog = V42ComputerCatalog::from_records(records);
    assert_eq!(
        catalog.len(),
        2,
        "catalog must keep both same-label computers"
    );
    let resolved = catalog
        .resolve_unique("", "i-b06e9bf7950f4e68d25d735312e5b6be")
        .expect("exact computer_id lookup");
    assert_eq!(resolved.computer_id, "i-b06e9bf7950f4e68d25d735312e5b6be");

    // Direct array and `resources` fallback shapes.
    let direct =
        parse_computer_list_json(r#"[{"id":"a","name":"Shared","online":true}]"#, &namespace)
            .expect("direct array");
    assert_eq!(direct.len(), 1);
    assert!(direct[0].has_desktop, "absent featureset implies desktop capable");

    let resources = parse_computer_list_json(
        r#"{"ok":true,"data":{"computers":[{"id":"b","name":"Shared","online":false,"featureset":["core.terminal"]}],"workspaces":[{"id":"w"}],"terminals":[]}}"#,
        &namespace,
    )
    .expect("resources fallback");
    assert_eq!(resources.len(), 1);
    assert!(!resources[0].has_desktop);

    let plain = parse_computer_list_json(r#"{"computers":[{"id":"c","name":"Plain"}]}"#, &namespace)
        .expect("plain computers object");
    assert_eq!(plain[0].label, "Plain");

    // An ambiguous label must be rejected, never merged or guessed.
    let ambiguous = V42ComputerCatalog::from_records(
        parse_computer_list_json(
            r#"[{"id":"host-a","name":"Shared"},{"id":"host-b","name":"Shared"}]"#,
            &namespace,
        )
        .expect("ambiguous computers"),
    );
    let ambiguous_result = ambiguous.resolve_unique("", "Shared");
    assert!(
        matches!(ambiguous_result, Err(RemoteDriverError::InvalidArguments(_))),
        "ambiguous label must not resolve to an arbitrary computer"
    );

    // Error envelope surfaces cleanly.
    let err =
        parse_computer_list_json(r#"{"ok":false,"error":{"code":"not_logged_in","message":"sign in"}}"#, &namespace)
            .expect_err("error envelope");
    assert!(matches!(err, RemoteDriverError::AuthRequired { .. }), "got {err:?}");
}

#[test]
fn v42_namespace_global_options_and_discovery_paths() {
    let default_ns = V42Namespace {
        profile: "default".into(),
        team_id: None,
        companion_root: None,
    };
    assert_eq!(default_ns.namespace_key(), "");

    let work_ns = V42Namespace {
        profile: "work".into(),
        team_id: Some("team-1".into()),
        companion_root: Some("C:\\Vibe42\\".into()),
    };
    assert_eq!(
        work_ns.namespace_key(),
        "profile:work|team:team-1|companion:C:/Vibe42"
    );
    assert_ne!(work_ns.namespace_key(), default_ns.namespace_key());
    let namespaced_key = RemoteTargetKey::V42Desktop {
        namespace: work_ns.namespace_key(),
        computer_id: "m1-mbp".into(),
    };
    assert_eq!(
        namespaced_key.canonical_id(),
        "v42:profile:work|team:team-1|companion:C:/Vibe42/m1-mbp:desktop"
    );

    assert_eq!(
        build_global_args(&V42GlobalOptions::default()),
        vec!["--format", "json", "--agent-name", "kiki"]
    );
    let options = V42GlobalOptions {
        agent_name: "diver".into(),
        companion_root: Some("C:/Vibe42".into()),
        profile: Some("work".into()),
        team_id: Some("team-1".into()),
        data_dir: Some("C:/tmp/data".into()),
    };
    assert_eq!(
        build_global_args(&options),
        vec![
            "--format",
            "json",
            "--agent-name",
            "diver",
            "--companion-root",
            "C:/Vibe42",
            "--profile",
            "work",
            "--team",
            "team-1",
            "--data-dir",
            "C:/tmp/data"
        ]
    );

    let candidates = candidate_v42_paths(
        Some(Path::new("C:/Users/me/AppData/Local")),
        Some(Path::new("C:/Users/me")),
        "C:\\tools;C:\\Users\\me\\AppData\\Local\\ai.vibecafe.v42.companion\\bin",
        true,
    );
    assert_eq!(
        normalized(&candidates[0]),
        "C:/Users/me/AppData/Local/ai.vibecafe.v42.companion/bin/v42.exe"
    );
    assert!(candidates.iter().any(|path| {
        normalized(path) == "C:/Users/me/AppData/Local/Vibe42/bin/v42.exe"
    }));
    assert!(candidates
        .iter()
        .any(|path| normalized(path) == "C:/tools/v42.exe"));
    let companion_count = candidates
        .iter()
        .filter(|path| {
            normalized(path)
                == "C:/Users/me/AppData/Local/ai.vibecafe.v42.companion/bin/v42.exe"
        })
        .count();
    assert_eq!(companion_count, 1, "duplicate candidate paths must be deduped");
}

#[test]
fn v42_help_and_version_parsing() {
    let global_help = "Vibe42 Agent CLI\nUsage: v42.exe [OPTIONS] <COMMAND>\n\nCommands:\n  computer      List and manage Computers in the current Team\n  desktop       See and control a Computer's desktop\n\nGlobal Options:\n      --companion-root <COMPANION_ROOT>\n";
    let desktop_help = "See and control a Computer's desktop\n\nCommands:\n  screenshot  Save PNG\n  stream      Write the raw Annex B H.264 video\n  control     Keep one session open and run commands given as JSON lines\n";
    let caps = parse_help_outputs(global_help, desktop_help);
    assert!(caps.has_desktop_control);
    assert!(caps.has_desktop_stream);
    assert!(caps.has_computer_list);
    assert!(caps.has_companion_root_flag);

    let old = parse_help_outputs("Commands:\n  desktop\n", "Commands:\n  screenshot\n");
    assert!(!old.has_desktop_control);
    assert!(!old.has_desktop_stream);
    assert!(!old.has_computer_list);
    assert!(!old.has_companion_root_flag);

    assert_eq!(
        parse_version_output("v42 0.18.34\n"),
        Some("v42 0.18.34".to_owned())
    );
    assert_eq!(parse_version_output("\n"), None);
}

#[test]
fn v42_control_args_and_op_allowlist() {
    let mut config = V42ControlConfig::new("m1-mbp");
    config.display_id = Some(1);
    config.max_width = 1920;
    config.max_height = 1080;
    let args = build_control_args(&config);
    assert_eq!(
        args,
        vec![
            "--format",
            "json",
            "--agent-name",
            "kiki",
            "desktop",
            "control",
            "--quality",
            "high",
            "--display",
            "1",
            "--max-width",
            "1920",
            "--max-height",
            "1080",
            "m1-mbp"
        ]
    );
    assert_eq!(config.target_id(), "v42:m1-mbp:desktop");

    let mut namespaced = V42ControlConfig::new("m1-mbp");
    namespaced.context = V42GlobalOptions {
        profile: Some("work".into()),
        ..V42GlobalOptions::default()
    };
    assert_eq!(
        namespaced.target_id(),
        "v42:profile:work/m1-mbp:desktop"
    );

    assert_eq!(ALLOWED_CONTROL_OPS.len(), 14);
    let clean = sanitize_control_op(
        "click",
        &json!({"x": 1, "y": 2, "button": "left", "count": 2, "password": "leak", "id": 9999}),
    )
    .expect("sanitize click");
    assert_eq!(clean.get("op").and_then(Value::as_str), Some("click"));
    assert_eq!(clean.get("x").and_then(Value::as_i64), Some(1));
    assert_eq!(clean.get("count").and_then(Value::as_i64), Some(2));
    assert!(!clean.contains_key("password"));
    assert!(!clean.contains_key("id"));

    let scroll_single = sanitize_control_op("scroll", &json!({"x": 10, "dy": 5}));
    assert!(
        matches!(scroll_single, Err(RemoteDriverError::InvalidArguments(_))),
        "lone scroll x must be rejected, not silently dropped: {scroll_single:?}"
    );
    let scroll_single_y = sanitize_control_op("scroll", &json!({"y": 10, "dx": 5}));
    assert!(matches!(scroll_single_y, Err(RemoteDriverError::InvalidArguments(_))));
    let scroll_float = sanitize_control_op("scroll", &json!({"dx": 0.0, "dy": 120.0}));
    assert!(
        matches!(scroll_float, Err(RemoteDriverError::InvalidArguments(_))),
        "non-integer scroll deltas must be rejected: {scroll_float:?}"
    );

    let scroll_both = sanitize_control_op("scroll", &json!({"x": 10, "y": 20, "dy": 5}))
        .expect("sanitize scroll with both coordinates");
    assert!(scroll_both.contains_key("x") && scroll_both.contains_key("y"));

    let unlock = sanitize_control_op("unlock", &json!({"password": "pw"}))
        .expect("sanitize unlock");
    assert_eq!(unlock.get("password").and_then(Value::as_str), Some("pw"));

    let unsupported = sanitize_control_op("exec", &json!({"cmd": "whoami"}));
    assert!(matches!(unsupported, Err(RemoteDriverError::Unsupported(_))));
}

#[tokio::test]
async fn v42_control_handshake_correlation_allowlist_human_lock_and_disconnect() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let received_peer = Arc::clone(&received);
    let (close_tx, close_rx) = oneshot::channel::<()>();

    let peer = tokio::spawn(async move {
        let status_line =
            "{\"event\":\"status\",\"display\":{\"width\":1920,\"height\":1080},\"control\":true}\n";
        server_write
            .write_all(status_line.as_bytes())
            .await
            .expect("write startup status");
        server_write.flush().await.expect("flush startup status");
        let mut close_tx = Some(close_tx);
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader
                .read_line(&mut line)
                .await
                .expect("read request line");
            if read == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let request: Value = serde_json::from_str(trimmed).expect("request json");
            received_peer.lock().await.push(request.clone());
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            let op = request.get("op").and_then(Value::as_str).unwrap_or("");
            match op {
                "status" => {
                    let resp = json!({"id": id, "ok": true, "data": {"alive": true}});
                    server_write
                        .write_all(format!("{resp}\n").as_bytes())
                        .await
                        .expect("write status response");
                }
                "click" => {
                    let resp = json!({
                        "id": id,
                        "ok": true,
                        "data": {"applied": true, "x": request["x"], "y": request["y"]}
                    });
                    server_write
                        .write_all(format!("{resp}\n").as_bytes())
                        .await
                        .expect("write click response");
                }
                "clipboard_watch" => {
                    server_write
                        .write_all(b"{\"event\":\"clipboard\",\"text\":\"hello-clip\"}\n")
                        .await
                        .expect("write clipboard event");
                    let resp = json!({"id": id, "ok": true, "data": {"watching": true}});
                    server_write
                        .write_all(format!("{resp}\n").as_bytes())
                        .await
                        .expect("write clipboard response");
                }
                "unlock" => {
                    let password = request
                        .get("password")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let resp = json!({
                        "id": id,
                        "ok": false,
                        "error": {
                            "code": "invalid_argument",
                            "message": format!("unlock rejected for password={password}")
                        }
                    });
                    server_write
                        .write_all(format!("{resp}\n").as_bytes())
                        .await
                        .expect("write unlock error");
                }
                "move" => {
                    if request.get("x").and_then(Value::as_f64) == Some(409.0) {
                        let resp = json!({
                            "id": id,
                            "ok": false,
                            "error": {
                                "code": "human_controlling",
                                "message": "Target is under active human control in Vibe42 Workbench",
                                "details": {
                                    "status": 409,
                                    "controlledBy": "human",
                                    "takeoverActive": true
                                }
                            }
                        });
                        server_write
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .expect("write lock error");
                    } else {
                        let resp = json!({"id": id, "ok": true, "data": {"moved": true}});
                        server_write
                            .write_all(format!("{resp}\n").as_bytes())
                            .await
                            .expect("write move response");
                    }
                }
                "drag" => {
                    let resp = json!({
                        "id": id,
                        "ok": false,
                        "error": {
                            "code": "conflict",
                            "message": "external lock",
                            "details": {"status": 409}
                        }
                    });
                    server_write
                        .write_all(format!("{resp}\n").as_bytes())
                        .await
                        .expect("write drag conflict");
                }
                "close" => {
                    if let Some(tx) = close_tx.take() {
                        let _ = tx.send(());
                    }
                    let resp = json!({"id": id, "ok": true, "data": {"closing": true}});
                    let _ = server_write
                        .write_all(format!("{resp}\n").as_bytes())
                        .await;
                }
                _ => {
                    let resp = json!({"id": id, "ok": true, "data": {"echo": op}});
                    server_write
                        .write_all(format!("{resp}\n").as_bytes())
                        .await
                        .expect("write default response");
                }
            }
            server_write.flush().await.expect("flush response");
        }
    });

    let session =
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake completes after startup status event");
    assert_eq!(session.computer_id(), "m1-mbp");
    assert_eq!(session.target_id(), "v42:m1-mbp:desktop");
    let status = session.last_status().await.expect("last_status recorded");
    assert_eq!(status.get("event").and_then(Value::as_str), Some("status"));
    assert_eq!(
        status.pointer("/display/width").and_then(Value::as_u64),
        Some(1920)
    );

    let status_resp = session.status().await.expect("status op");
    assert_eq!(status_resp.get("alive").and_then(Value::as_bool), Some(true));

    let click_resp = session.click(100.0, 200.0).await.expect("click op");
    assert_eq!(click_resp.get("applied").and_then(Value::as_bool), Some(true));

    // Unsupported op is rejected locally and never reaches the wire.
    let before = received.lock().await.len();
    let unsupported = session
        .command("delete_seat", json!({"seat": "x"}))
        .await
        .expect_err("unsupported op rejected");
    assert!(matches!(unsupported, RemoteDriverError::Unsupported(_)));
    assert_eq!(
        received.lock().await.len(),
        before,
        "unsupported op must not be written to the wire"
    );

    // Clipboard event updates last_clipboard in order before the response.
    let clip_resp = session.clipboard_watch().await.expect("clipboard watch");
    assert_eq!(
        clip_resp.get("watching").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(session.last_clipboard().await.as_deref(), Some("hello-clip"));

    // Unlock password is redacted from any error.
    let unlock_err = session
        .unlock("super-secret-pw-999")
        .await
        .expect_err("unlock rejected");
    let rendered = format!("{unlock_err} {unlock_err:?}");
    assert!(
        !rendered.contains("super-secret-pw-999"),
        "unlock password leaked in error: {rendered}"
    );
    assert!(
        rendered.contains("[REDACTED]"),
        "expected redaction marker: {rendered}"
    );

    // External human lock via 409 / human_controlling surfaces external=true.
    let lock_err = session
        .move_pointer(409.0, 10.0)
        .await
        .expect_err("human lock");
    match lock_err {
        RemoteDriverError::HumanTakeoverActive {
            target_id,
            external,
            reason,
        } => {
            assert_eq!(target_id, "v42:m1-mbp:desktop");
            assert!(external, "external human lock must be marked external");
            assert!(
                reason.contains("human control"),
                "unexpected reason: {reason}"
            );
        }
        other => panic!("expected HumanTakeoverActive, got {other:?}"),
    }
    // Session remains usable and never emitted a lock-clearing command.
    let after_lock = session.status().await.expect("status still works");
    assert_eq!(after_lock.get("alive").and_then(Value::as_bool), Some(true));
    // Details-only 409 also maps to HumanTakeoverActive.
    let details_lock = session
        .drag(1.0, 1.0, 2.0, 2.0, "left", 4)
        .await
        .expect_err("details 409");
    assert!(matches!(
        details_lock,
        RemoteDriverError::HumanTakeoverActive {
            external: true,
            ..
        }
    ));

    // Disconnect closes the local stream only and emits the `close` op.
    session.disconnect().await.expect("disconnect");
    assert!(session.is_closed().await);
    tokio::time::timeout(Duration::from_secs(2), close_rx)
        .await
        .expect("peer observed close within 2s")
        .expect("close signal sent");
    let after_disconnect = session
        .status()
        .await
        .expect_err("closed session rejects commands");
    assert!(
        after_disconnect.is_not_dispatched(),
        "closed session must reject before writing: {after_disconnect:?}"
    );
    assert!(!after_disconnect.is_unknown_delivery());
    peer.abort();

    let requests = received.lock().await;
    let ids: Vec<u64> = requests
        .iter()
        .filter_map(|request| request.get("id").and_then(Value::as_u64))
        .collect();
    assert_eq!(ids.len(), requests.len(), "every request must carry u64 id");
    assert!(
        ids.windows(2).all(|pair| pair[0] < pair[1]),
        "request ids must be strictly monotonic: {ids:?}"
    );
    for request in requests.iter() {
        let op = request.get("op").and_then(Value::as_str).expect("op field");
        assert!(
            ALLOWED_CONTROL_OPS.contains(&op),
            "unexpected op on wire: {op}"
        );
        assert!(
            !op.contains("seat") && !op.contains("agent") && !op.contains("forward"),
            "remote seat/agent/forward command must never be emitted: {op}"
        );
    }
    let last = requests.last().expect("at least one request");
    assert_eq!(last.get("op").and_then(Value::as_str), Some("close"));
    let last_keys: Vec<&str> = last
        .as_object()
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(last_keys.len(), 2, "close op carries only id+op: {last_keys:?}");
    assert!(last_keys.contains(&"id") && last_keys.contains(&"op"));

    let click_request = requests
        .iter()
        .find(|request| request.get("op").and_then(Value::as_str) == Some("click"))
        .expect("click request recorded");
    let click_keys: Vec<&str> = click_request
        .as_object()
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(click_keys.len(), 4, "click carries only id/op/x/y: {click_keys:?}");
}

#[tokio::test]
async fn v42_control_handshake_times_out_without_startup_status() {
    let (client, mut server) = tokio::io::duplex(4096);
    let (client_read, client_write) = tokio::io::split(client);
    let peer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = server.write_all(b"{\"event\":\"status\"}\n").await;
    });
    let result = V42ControlSession::from_stdio_with_timeout(
        "m1-mbp",
        "v42:m1-mbp:desktop",
        client_read,
        client_write,
        40,
        1_000,
    )
    .await;
    match result {
        Ok(_) => panic!("session must not become ready without a startup status event"),
        Err(RemoteDriverError::Timeout {
            operation,
            timeout_ms,
        }) => {
            assert!(operation.contains("v42_desktop_control_open"));
            assert_eq!(timeout_ms, 40);
        }
        Err(other) => panic!("expected handshake timeout, got {other:?}"),
    }
    peer.abort();
}

#[tokio::test]
async fn v42_control_requires_desktop_control_capability() {
    let info = V42CliInfo {
        path: "C:/missing/v42.exe".to_owned(),
        version: None,
        binary_kind: V42BinaryKind::Unknown,
        independent_of_node: false,
        has_desktop_control: false,
        has_desktop_stream: true,
        has_computer_list: true,
        has_companion_root_flag: true,
    };
    match V42ControlSession::connect(&info, &V42ControlConfig::new("m1-mbp")).await {
        Err(RemoteDriverError::CliUpgradeRequired { bin_path, message }) => {
            assert_eq!(bin_path.as_deref(), Some("C:/missing/v42.exe"));
            assert!(message.contains("desktop control"));
        }
        Err(other) => panic!("expected CliUpgradeRequired, got {other:?}"),
        Ok(_) => panic!("must not spawn when desktop control is unsupported"),
    }
}

#[test]
fn v42_stream_args_annexb_and_frames() {
    let mut config = V42StreamConfig::new("m1-mbp");
    let args = build_stream_args(&config);
    assert_eq!(
        args,
        vec![
            "--format",
            "json",
            "--agent-name",
            "kiki",
            "desktop",
            "stream",
            "-o",
            "-",
            "--codec",
            "h264",
            "--quality",
            "balanced",
            "m1-mbp"
        ]
    );
    assert!(
        args.iter()
            .all(|arg| !arg.to_ascii_lowercase().contains("ffmpeg")),
        "H.264 Annex B path must never require ffmpeg"
    );
    config.display_id = Some(2);
    config.quality = "high".into();
    let args_display = build_stream_args(&config);
    assert_eq!(
        args_display,
        vec![
            "--format",
            "json",
            "--agent-name",
            "kiki",
            "desktop",
            "stream",
            "-o",
            "-",
            "--codec",
            "h264",
            "--quality",
            "high",
            "--display",
            "2",
            "m1-mbp"
        ]
    );
    assert_eq!(config.target_id(), "v42:m1-mbp:desktop");

    let annex_b = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xe0, 0x1f, 0xab, 0x00, 0x00, 0x00, 0x01, 0x68, 0xce,
        0x3c, 0x80, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84,
    ];
    let (nals, rest) = split_annex_b_nal_units(&annex_b, true);
    assert!(rest.is_empty());
    assert_eq!(nals.len(), 3);
    assert!(is_sps_nal(&nals[0]) && is_pps_nal(&nals[1]) && is_idr_nal(&nals[2]));
    assert_eq!(derive_avc_codec_from_sps(&nals[0]).as_deref(), Some("avc1.42E01F"));
    assert_eq!(derive_avc_codec_from_sps(&[0x67]), None);
    assert_eq!(derive_avc_codec_from_sps(&[]), None);
    assert_eq!(AnnexBParser::new().avc_codec(), None);

    // Chunked multi-slice IDR reassembly matching desktop-stream.mjs test vector.
    let multi_slice_stream: Vec<u8> = vec![
        0x00, 0x00, 0x00, 0x01, 0x09, 0x10, 0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1f, 0xab,
        0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x11,
        0x00, 0x00, 0x00, 0x01, 0x65, 0x00, 0x22, 0x00, 0x00, 0x00, 0x01, 0x65, 0x00, 0x33, 0x00,
        0x00, 0x00, 0x01, 0x65, 0x00, 0x44,
    ];
    let mut parser = AnnexBParser::new();
    let mut aus = Vec::new();
    for chunk in multi_slice_stream.chunks(3) {
        aus.extend(parser.push(chunk));
    }
    aus.extend(parser.flush_boundary());
    assert_eq!(aus.len(), 1);
    assert!(aus[0].keyframe && aus[0].has_sps && aus[0].has_pps && aus[0].has_idr);
    assert_eq!(aus[0].codec.as_deref(), Some("avc1.64001F"));
    assert_eq!(parser.avc_codec(), Some("avc1.64001F"));
    let (au_nals, _) = split_annex_b_nal_units(&aus[0].annex_b, true);
    assert_eq!(
        au_nals.len(),
        7,
        "AU must include AUD + SPS + PPS + 4 IDR slices"
    );
    assert!(parser.has_cached_sps() && parser.has_cached_pps());

    // A later single-slice IDR without in-band SPS/PPS prepends cached parameter sets.
    let single_idr = [0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x22];
    assert!(parser.push(&single_idr).is_empty());
    let second = parser.flush_boundary();
    assert_eq!(second.len(), 1);
    assert!(second[0].keyframe);
    let (second_nals, _) = split_annex_b_nal_units(&second[0].annex_b, true);
    assert_eq!(second_nals.len(), 3);
    assert!(is_sps_nal(&second_nals[0]) && is_pps_nal(&second_nals[1]) && is_idr_nal(&second_nals[2]));

    // Non-IDR P-slice is not a keyframe.
    let p_frame = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x11];
    assert!(parser.push(&p_frame).is_empty());
    let p_aus = parser.flush_boundary();
    assert_eq!(p_aus.len(), 1);
    assert!(!p_aus[0].keyframe && !p_aus[0].has_idr);
    // A P-frame before any SPS never fabricates a codec string.
    let mut fresh = AnnexBParser::new();
    assert_eq!(fresh.avc_codec(), None);
    assert!(fresh.push(&p_frame).is_empty());
    let fresh_aus = fresh.flush_boundary();
    assert_eq!(fresh_aus[0].codec, None);

    // V4 binary frame round-trip (desktop-stream.mjs Gate 19 vector).
    let sample_h264 = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x99, 0xaa];
    let frame = V42BinaryFrame {
        kind: V42_PACKET_H264,
        key: true,
        width: 2560,
        height: 1440,
        seq: 42,
        computer: "host-alpha".to_owned(),
        codec: "avc1.640032".to_owned(),
        payload: sample_h264.clone(),
    };
    let packed = pack_v42_binary_frame(&frame);
    assert_eq!(packed[0], V42_STREAM_MAGIC_0);
    assert_eq!(packed[1], V42_STREAM_MAGIC_1);
    assert_eq!(packed[2], V42_PACKET_H264);
    assert_eq!(packed[3], 0x01);
    assert_eq!(u16::from_be_bytes([packed[4], packed[5]]), 2560);
    assert_eq!(u16::from_be_bytes([packed[6], packed[7]]), 1440);
    assert_eq!(
        u32::from_be_bytes([packed[8], packed[9], packed[10], packed[11]]),
        42
    );
    assert_eq!(packed[12], 10);
    assert_eq!(packed[13], 11);
    assert_eq!(unpack_v42_binary_frame(&packed), Some(frame));

    let jpeg_frame = V42BinaryFrame {
        kind: V42_PACKET_JPEG,
        key: true,
        width: 1280,
        height: 720,
        seq: 7,
        computer: "host-beta".into(),
        codec: "jpeg".into(),
        payload: vec![0xff, 0xd8, 0x11, 0x22, 0xff, 0xd9],
    };
    assert_eq!(
        unpack_v42_binary_frame(&pack_v42_binary_frame(&jpeg_frame)),
        Some(jpeg_frame)
    );

    assert!(unpack_v42_binary_frame(&[]).is_none());
    assert!(unpack_v42_binary_frame(&packed[..13]).is_none());
    let mut bad_magic = packed.clone();
    bad_magic[0] = 0x00;
    assert!(unpack_v42_binary_frame(&bad_magic).is_none());
    let mut truncated = packed.clone();
    truncated.truncate(20);
    assert!(unpack_v42_binary_frame(&truncated).is_none());

    // Long computer/codec strings truncate to 255 UTF-8 bytes cleanly.
    let long_frame = V42BinaryFrame {
        computer: "c".repeat(300),
        codec: "d".repeat(300),
        payload: vec![1, 2, 3],
        ..V42BinaryFrame::default()
    };
    let long_unpacked =
        unpack_v42_binary_frame(&pack_v42_binary_frame(&long_frame)).expect("long frame unpack");
    assert_eq!(long_unpacked.computer.len(), 255);
    assert_eq!(long_unpacked.codec.len(), 255);
    assert_eq!(long_unpacked.payload, vec![1, 2, 3]);

    // Stream capability gate.
    let info = V42CliInfo {
        path: "C:/missing/v42.exe".to_owned(),
        version: None,
        binary_kind: V42BinaryKind::NativeExecutable,
        independent_of_node: true,
        has_desktop_control: true,
        has_desktop_stream: false,
        has_computer_list: true,
        has_companion_root_flag: true,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    let spawn_result =
        runtime.block_on(V42DesktopStream::spawn(&info, &V42StreamConfig::new("m1-mbp")));
    match spawn_result {
        Err(RemoteDriverError::CliUpgradeRequired { bin_path, .. }) => {
            assert_eq!(bin_path.as_deref(), Some("C:/missing/v42.exe"));
        }
        Err(other) => panic!("expected CliUpgradeRequired, got {other:?}"),
        Ok(_) => panic!("must not spawn when desktop stream is unsupported"),
    }
}

#[test]
fn migration_vnc_strips_secrets_and_isolates_corrupt_records() {
    let sources = MigrationSources::from_json(
        Some(r#"{
            "version": 1,
            "targets": [
                {"id": "pve:host-a:103", "sshHost": "host-a", "vmid": 103, "label": null, "vmName": "vm-103", "width": 1024, "height": 768, "password": "pve-secret-000", "ticket": "KIKI_PVE_TICKET:deadbeef", "connected": true, "connectionPhase": "ready"},
                {"sshHost": "host-b", "vmid": 204, "label": "Derived Id VM", "width": -5, "height": "bad"},
                {"id": "pve:bad:0", "vmid": 0},
                "corrupt-pve-entry"
            ],
            "updatedAtMs": 123
        }"#),
        Some(r#"{
            "version": 1,
            "targets": [
                {"id": "vnc:10.0.0.5:5900", "host": "10.0.0.5", "port": 5900, "label": "Lab VNC", "desktopName": "lab-desktop", "width": 1280, "height": 720, "vncPassword": "super-secret-123", "password": "another-secret-456", "secret": "hidden-secret-789", "token": "tok-xyz-000"},
                {"host": 12345, "port": "bad"},
                "corrupt-vnc-entry",
                {"host": "tunnel-host", "port": 5901, "sshHost": "bastion", "label": "Tunnel", "width": 1920, "height": 1080, "vncPassword": "tunnel-secret-000"}
            ],
            "updatedAtMs": 456
        }"#),
        None,
        None,
    );
    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(dry.added.len(), 4, "2 valid PVE + 2 valid VNC records");
    assert!(dry.conflicts.is_empty());
    assert!(dry.merged.is_empty());
    assert!(
        dry.added
            .iter()
            .all(|record| record.connection_phase == ConnectionPhase::Detached),
        "migration must never revive a live connection"
    );
    assert!(dry.added.iter().all(|record| record.control_holder == ControlHolder::Free));

    let pve_a = dry
        .added
        .iter()
        .find(|record| record.target_id == "pve:host-a:103")
        .expect("pve a");
    assert_eq!(pve_a.vm_name.as_deref(), Some("vm-103"));
    assert_eq!(pve_a.width, Some(1024));
    assert_eq!(pve_a.height, Some(768));
    assert_eq!(pve_a.label, None);

    let pve_b = dry
        .added
        .iter()
        .find(|record| record.target_id == "pve:host-b:204")
        .expect("pve b");
    assert_eq!(pve_b.label.as_deref(), Some("Derived Id VM"));
    assert_eq!(pve_b.width, None);
    assert_eq!(pve_b.height, None);

    let vnc_direct = dry
        .added
        .iter()
        .find(|record| record.target_id == "vnc:10.0.0.5:5900")
        .expect("vnc direct");
    assert_eq!(vnc_direct.desktop_name.as_deref(), Some("lab-desktop"));

    let vnc_tunnel = dry
        .added
        .iter()
        .find(|record| record.target_id == "vnc:tunnel-host:5901@ssh:bastion")
        .expect("vnc tunneled route key");
    assert_eq!(vnc_tunnel.ssh_host.as_deref(), Some("bastion"));

    // Corrupt individual records isolated with clear reasons.
    let vnc_corrupt: Vec<_> = dry
        .skipped
        .iter()
        .filter(|item| item.source == MigrationSourceKind::VncTargets)
        .collect();
    assert_eq!(vnc_corrupt.len(), 2);
    assert!(vnc_corrupt.iter().any(|item| item.reason == "invalid_vnc_port"));
    assert!(
        vnc_corrupt
            .iter()
            .any(|item| item.reason == "invalid_record_not_object")
    );
    let pve_skipped: Vec<_> = dry
        .skipped
        .iter()
        .filter(|item| item.source == MigrationSourceKind::PveTargets)
        .collect();
    assert_eq!(pve_skipped.len(), 2);
    assert!(pve_skipped
        .iter()
        .any(|item| item.reason == "invalid_record_not_object"));
    assert!(pve_skipped
        .iter()
        .any(|item| item.reason == "missing_or_invalid_pve_identity"));

    // ZERO secrets anywhere in migrated output, Debug, or JSON.
    let json = serde_json::to_string(&dry).expect("serialize dry run");
    let debug_dry = format!("{dry:?}");
    let debug_sources = format!("{sources:?}");
    for haystack in [&json, &debug_dry, &debug_sources] {
        for secret in [
            "super-secret-123",
            "another-secret-456",
            "hidden-secret-789",
            "tok-xyz-000",
            "tunnel-secret-000",
            "pve-secret-000",
            "KIKI_PVE_TICKET",
            "vncPassword",
        ] {
            assert!(
                !haystack.contains(secret),
                "secret leak `{secret}` found in output: {haystack}"
            );
        }
    }
}

#[test]
fn migration_v42_keeps_connected_by_kiki_and_ignores_non_desktop_sections() {
    let sources = MigrationSources::from_json(
        None,
        None,
        None,
        Some(r#"{
            "schemaVersion": 1,
            "desktops": {
                "comp-keep": {"computerId": "comp-keep", "pinned": false, "connectedByKiki": true, "width": 1920, "height": 1080},
                "comp-pin": {"computerId": "comp-pin", "pinned": true, "connectedByKiki": false, "width": 2560, "height": 1440, "computerName": "Pinned Box"},
                "comp-drop": {"computerId": "comp-drop", "pinned": false, "connectedByKiki": false, "width": 800, "height": 600},
                "comp-corrupt": "not-an-object",
                "": {"pinned": true, "connectedByKiki": true}
            },
            "takeovers": {
                "desktop:comp-keep": {"targetKey": "desktop:comp-keep", "active": true, "holder": "human", "reason": "manual hold", "updatedAtMs": 10},
                "seat:comp-keep:@1": {"targetKey": "seat:comp-keep:@1", "active": true, "holder": "human", "reason": "human_composer"}
            },
            "seats": {"comp-keep:@1212": {"seatRef": "comp-keep:@1212", "pinned": true, "createdByKiki": true, "title": "secret-seat-title"}},
            "mobiles": {"comp-keep:dev-1": {"pinned": true, "connectedByKiki": true}},
            "forwards": {"comp-keep:5194": {"pinned": true, "active": true, "localPort": 5194}},
            "tokens": {"accessToken": "tok-abc-987"}
        }"#),
    );
    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(
        dry.added.len(),
        2,
        "only pinned or connectedByKiki desktops migrate"
    );

    let keep = dry
        .added
        .iter()
        .find(|record| record.target_id == "v42:comp-keep:desktop")
        .expect("comp-keep desktop");
    assert!(!keep.pinned, "pinned=false must be preserved");
    assert_eq!(
        keep.connected_by_kiki,
        Some(true),
        "connectedByKiki=true must never be dropped"
    );
    assert_eq!(keep.width, Some(1920));
    assert_eq!(keep.height, Some(1080));
    assert_eq!(keep.control_holder, ControlHolder::Human);
    assert_eq!(keep.control_reason.as_deref(), Some("manual hold"));
    assert_eq!(keep.connection_phase, ConnectionPhase::Detached);
    assert_eq!(
        keep.key,
        RemoteTargetKey::V42Desktop {
            namespace: String::new(),
            computer_id: "comp-keep".into(),
        }
    );

    let pin = dry
        .added
        .iter()
        .find(|record| record.target_id == "v42:comp-pin:desktop")
        .expect("comp-pin desktop");
    assert!(pin.pinned);
    assert_eq!(pin.connected_by_kiki, Some(false));
    assert_eq!(pin.label.as_deref(), Some("Pinned Box"));
    assert_eq!(pin.control_holder, ControlHolder::Free);
    assert_eq!(pin.connection_phase, ConnectionPhase::Detached);

    assert!(dry.added.iter().all(|record| {
        !record.target_id.contains("seat")
            && !record.target_id.contains("mobile")
            && !record.target_id.contains("forward")
    }));
    let skipped_v42: Vec<_> = dry
        .skipped
        .iter()
        .filter(|item| item.source == MigrationSourceKind::V42State)
        .collect();
    assert!(skipped_v42
        .iter()
        .any(|item| item.record_id == "comp-drop" && item.reason == "not_managed_desktop"));
    assert!(skipped_v42
        .iter()
        .any(|item| item.record_id == "comp-corrupt" && item.reason == "invalid_desktop_record"));
    assert!(skipped_v42
        .iter()
        .any(|item| item.reason == "missing_computer_id"));
    for section in ["seats", "mobiles", "forwards", "tokens"] {
        assert!(skipped_v42.iter().any(|item| {
            item.record_id == format!("section:{section}")
                && item.reason.starts_with("non_desktop_section_ignored")
        }));
    }

    let json = serde_json::to_string(&dry).expect("serialize dry run");
    for forbidden in [
        "tok-abc-987",
        "secret-seat-title",
        "human_composer",
        "comp-keep:@1212",
        "comp-keep:5194",
        "seatRef",
    ] {
        assert!(
            !json.contains(forbidden),
            "non-desktop or secret material `{forbidden}` leaked: {json}"
        );
    }
}

#[test]
fn migration_existing_catalog_priority_and_idempotent_rerun() {
    let sources = MigrationSources::from_json(
        Some(r#"{"targets":[{"id":"pve:host:103","sshHost":"host","vmid":103,"label":"Incoming Label","vmName":"incoming-vm","width":1024,"height":768}]}"#),
        Some(r#"{"targets":[{"id":"vnc:10.0.0.5:5900","host":"10.0.0.5","port":5900,"label":"Incoming VNC","width":1280,"height":720}]}"#),
        None,
        Some(r#"{"desktops":{"comp-1":{"computerId":"comp-1","pinned":false,"connectedByKiki":true,"width":1920,"height":1080}}}"#),
    );
    let first = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(first.added.len(), 3);
    assert!(first.conflicts.is_empty());
    assert!(first.merged.is_empty());

    // Idempotent rerun against the already-migrated catalog -> zero delta.
    let migrated_catalog = first.to_existing_catalog();
    let rerun = sources.dry_run(&migrated_catalog);
    assert!(
        rerun.added.is_empty(),
        "rerun must not re-add migrated targets: {:?}",
        rerun.added
    );
    assert!(
        rerun.conflicts.is_empty(),
        "rerun must not report conflicts: {:?}",
        rerun.conflicts
    );
    assert!(
        rerun.merged.is_empty(),
        "rerun must not report merges: {:?}",
        rerun.merged
    );
    assert!(rerun.is_zero_delta());
    assert_eq!(
        rerun
            .skipped
            .iter()
            .filter(|item| item.reason == "already_present")
            .count(),
        3
    );

    // Existing priority: explicit destination values win; conflicts reported.
    let mut catalog = ExistingTargetCatalog::new();
    catalog.insert(ExistingTarget {
        target_id: "pve:host:103".into(),
        ssh_host: Some("host".into()),
        vmid: Some(103),
        host: None,
        port: None,
        label: Some("Saved Label".into()),
        vm_name: Some("saved-vm".into()),
        desktop_name: None,
        width: Some(1280),
        height: None,
        pinned: None,
        connected_by_kiki: None,
        control_holder: None,
        control_reason: None,
    });
    catalog.insert(ExistingTarget {
        target_id: "v42:comp-1:desktop".into(),
        ssh_host: None,
        vmid: None,
        host: None,
        port: None,
        label: None,
        vm_name: None,
        desktop_name: None,
        width: Some(2560),
        height: None,
        pinned: Some(true),
        connected_by_kiki: None,
        control_holder: None,
        control_reason: None,
    });
    let prioritized = sources.dry_run(&catalog);
    assert_eq!(prioritized.added.len(), 1, "only the new VNC target is added");
    assert_eq!(prioritized.added[0].target_id, "vnc:10.0.0.5:5900");
    let pve_fields: Vec<String> = prioritized
        .conflicts
        .iter()
        .filter(|conflict| conflict.target_id == "pve:host:103")
        .map(|conflict| conflict.field.clone())
        .collect();
    assert!(pve_fields.contains(&"width".to_owned()));
    assert!(pve_fields.contains(&"vmName".to_owned()));
    assert!(pve_fields.contains(&"label".to_owned()));
    assert!(prioritized.conflicts.iter().all(|conflict| conflict.kept_existing));
    let width_conflict = prioritized
        .conflicts
        .iter()
        .find(|conflict| conflict.target_id == "pve:host:103" && conflict.field == "width")
        .expect("width conflict");
    assert_eq!(width_conflict.existing_value, "1280");
    assert_eq!(width_conflict.incoming_value, "1024");
    let pve_merge = prioritized
        .merged
        .iter()
        .find(|item| item.target_id == "pve:host:103")
        .expect("pve merge record");
    assert_eq!(pve_merge.conflict_count, 3);
    assert!(pve_merge.filled_fields.contains(&"height".to_owned()));
    assert!(pve_merge.preserved_fields.contains(&"width".to_owned()));

    let v42_fields: Vec<String> = prioritized
        .conflicts
        .iter()
        .filter(|conflict| conflict.target_id == "v42:comp-1:desktop")
        .map(|conflict| conflict.field.clone())
        .collect();
    assert!(v42_fields.contains(&"pinned".to_owned()));
    assert!(v42_fields.contains(&"width".to_owned()));
    let pinned_conflict = prioritized
        .conflicts
        .iter()
        .find(|conflict| conflict.target_id == "v42:comp-1:desktop" && conflict.field == "pinned")
        .expect("pinned conflict");
    assert_eq!(pinned_conflict.existing_value, "true");
    assert_eq!(pinned_conflict.incoming_value, "false");
    let v42_merge = prioritized
        .merged
        .iter()
        .find(|item| item.target_id == "v42:comp-1:desktop")
        .expect("v42 merge record");
    assert!(v42_merge
        .filled_fields
        .contains(&"connectedByKiki".to_owned()));
    assert!(v42_merge.filled_fields.contains(&"height".to_owned()));
    assert!(!v42_merge.filled_fields.contains(&"width".to_owned()));
}

#[test]
fn migration_runtime_state_locks_and_historical_selection() {
    let sources = MigrationSources::from_json(
        Some(r#"{"targets":[{"id":"pve:host:103","sshHost":"host","vmid":103}]}"#),
        Some(r#"{"targets":[{"host":"10.0.0.5","port":5900,"sshHost":"bastion"}]}"#),
        Some(r#"{
            "selectedSessionId": "pve:host:103",
            "takeover": {
                "uu:12345": {"active": true, "controlledBy": "human", "reason": "Physical cursor moved 48px (threshold 48px)", "updatedAtMs": 111},
                "pve:host:103": {"active": true, "controlledBy": "human", "reason": "Manual panel lock", "updatedAtMs": 222},
                "vnc:10.0.0.5:5900@ssh:bastion": {"active": true, "controlledBy": "human", "reason": "VNC lock", "updatedAtMs": 333},
                "uu:999": {"active": false, "controlledBy": "agent", "reason": "", "updatedAtMs": 444},
                "seat:foo:@1": {"active": true, "controlledBy": "human", "reason": "human_composer", "updatedAtMs": 555}
            },
            "updatedAtMs": 666
        }"#),
        None,
    );
    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(dry.added.len(), 2);
    assert_eq!(dry.historical_selections.len(), 1);
    assert_eq!(
        dry.historical_selections[0].source,
        MigrationSourceKind::UuRuntimeState
    );
    assert_eq!(dry.historical_selections[0].target_id, "pve:host:103");

    assert_eq!(
        dry.pending_verification_locks.len(),
        1,
        "only active bare uu:<hwnd> locks are quarantined"
    );
    let pending = &dry.pending_verification_locks[0];
    assert_eq!(pending.lock_key, "uu:12345");
    assert!(
        pending.requires_instance_verification,
        "bare uu:<hwnd> lock must require instance verification"
    );
    assert_eq!(pending.holder, ControlHolder::Human);
    assert_eq!(
        pending.reason.as_deref(),
        Some("Physical cursor moved 48px (threshold 48px)")
    );
    assert_eq!(pending.updated_at_ms, Some(111));

    let pve = dry
        .added
        .iter()
        .find(|record| record.target_id == "pve:host:103")
        .expect("pve record");
    assert_eq!(pve.control_holder, ControlHolder::Human);
    assert_eq!(pve.control_reason.as_deref(), Some("Manual panel lock"));
    assert_eq!(pve.connection_phase, ConnectionPhase::Detached);

    let vnc = dry
        .added
        .iter()
        .find(|record| record.target_id == "vnc:10.0.0.5:5900@ssh:bastion")
        .expect("vnc record");
    assert_eq!(vnc.control_holder, ControlHolder::Human);
    assert_eq!(vnc.control_reason.as_deref(), Some("VNC lock"));
    assert_eq!(vnc.connection_phase, ConnectionPhase::Detached);

    assert!(dry
        .skipped
        .iter()
        .any(|item| item.record_id == "seat:foo:@1" && item.reason == "unsupported_lock_key"));
    assert!(
        !dry.skipped.iter().any(|item| item.record_id == "uu:999"),
        "inactive takeover entries are not active locks"
    );
}

#[test]
fn migration_corrupt_source_document_isolated() {
    let sources = MigrationSources::from_json(
        Some("{ not json".into()),
        Some(r#"{"targets":[{"host":"10.0.0.9","port":5900}]}"#.into()),
        Some("[]".into()),
        Some("null".into()),
    );
    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(dry.added.len(), 1);
    assert_eq!(dry.added[0].target_id, "vnc:10.0.0.9:5900");
    assert!(dry
        .skipped
        .iter()
        .any(|item| item.source == MigrationSourceKind::PveTargets
            && item.reason.starts_with("invalid_json")));
    assert!(dry
        .skipped
        .iter()
        .any(|item| item.source == MigrationSourceKind::UuRuntimeState
            && item.reason == "invalid_root_type"));
    assert!(dry
        .skipped
        .iter()
        .any(|item| item.source == MigrationSourceKind::V42State
            && item.reason == "invalid_root_type"));
}

#[test]
fn migration_missing_optional_files_load_as_none() {
    let base = std::env::temp_dir().join("cua-devices-remote-nonexistent-migration-dir");
    let sources = MigrationSources::load_from_paths(
        base.join("pve-targets.json"),
        base.join("vnc-targets.json"),
        base.join("runtime-state.json"),
        base.join("kiki-v42-state.json"),
    )
    .expect("missing files load cleanly as None");
    assert!(!sources.has_pve_targets());
    assert!(!sources.has_vnc_targets());
    assert!(!sources.has_runtime_state());
    assert!(!sources.has_v42_state());
    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert!(dry.added.is_empty());
    assert!(dry.conflicts.is_empty());
    assert!(dry.pending_verification_locks.is_empty());
    assert!(dry.historical_selections.is_empty());
}

#[test]
#[ignore = "live local legacy ledger probe"]
fn migration_live_local_ledgers_readonly_dry_run() {
    let plugins_data = std::env::var_os("KIKI_PLUGINS_DATA_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("C:/Users/demo/.kiki/plugins/data"));
    let pve = plugins_data.join("kiki-uu-remote/pve-targets.json");
    let runtime = plugins_data.join("kiki-uu-remote/runtime-state.json");
    let v42 = plugins_data.join("kiki-v42/state.json");
    if !(pve.exists() && runtime.exists() && v42.exists()) {
        return;
    }
    let sources = MigrationSources::load_from_paths(
        &pve,
        plugins_data.join("kiki-uu-remote/vnc-targets.json"),
        &runtime,
        &v42,
    )
    .expect("load live ledgers read-only");
    assert!(
        !sources.has_vnc_targets(),
        "vnc-targets.json is absent on this machine"
    );

    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(dry.added.len(), 8, "1 PVE VM + 7 V42 desktops");
    assert_eq!(dry.conflicts.len(), 0);
    assert_eq!(dry.merged.len(), 0);

    let pve_records: Vec<_> = dry
        .added
        .iter()
        .filter(|record| matches!(record.key, RemoteTargetKey::PveVm { .. }))
        .collect();
    assert_eq!(pve_records.len(), 1);
    assert_eq!(pve_records[0].target_id, "pve:pve-lab:103");
    assert_eq!(pve_records[0].vm_name.as_deref(), Some("demo-vm-xp"));
    assert_eq!(pve_records[0].width, Some(1024));
    assert_eq!(pve_records[0].height, Some(768));
    assert_eq!(pve_records[0].connection_phase, ConnectionPhase::Detached);

    let v42_records: Vec<_> = dry
        .added
        .iter()
        .filter(|record| matches!(record.key, RemoteTargetKey::V42Desktop { .. }))
        .collect();
    assert_eq!(v42_records.len(), 7);
    assert!(v42_records
        .iter()
        .all(|record| !record.pinned && record.connected_by_kiki == Some(true)));
    assert!(v42_records
        .iter()
        .all(|record| record.connection_phase == ConnectionPhase::Detached));
    assert!(v42_records
        .iter()
        .all(|record| record.control_holder == ControlHolder::Free));
    let m1 = v42_records
        .iter()
        .find(|record| record.target_id == "v42:m1-mbp:desktop")
        .expect("m1-mbp desktop");
    assert_eq!(m1.width, Some(3600));
    assert_eq!(m1.height, Some(2338));

    assert_eq!(
        dry.pending_verification_locks.len(),
        5,
        "5 historical uu:<hwnd> locks quarantined"
    );
    assert!(dry
        .pending_verification_locks
        .iter()
        .all(|lock| lock.requires_instance_verification && lock.lock_key.starts_with("uu:")));
    assert!(dry
        .pending_verification_locks
        .iter()
        .any(|lock| lock.lock_key == "uu:5900566"));
    assert_eq!(dry.historical_selections.len(), 1);
    assert_eq!(
        dry.historical_selections[0].target_id,
        "pve:pve-lab:103"
    );

    // Zero seats/mobiles/forwards migrated: all added targets are PVE VM or V42 desktop.
    assert!(dry.added.iter().all(|record| matches!(
        record.key,
        RemoteTargetKey::PveVm { .. } | RemoteTargetKey::V42Desktop { .. }
    )));
    let json = serde_json::to_string(&dry).expect("serialize live dry run");
    for forbidden in [
        "seatRef",
        "human_composer",
        "5194",
        "vncPassword",
        "password",
        "accessToken",
    ] {
        assert!(
            !json.contains(forbidden),
            "non-desktop or secret material `{forbidden}` leaked into migration output"
        );
    }

    // Idempotent rerun against the migrated catalog -> zero delta.
    let catalog = dry.to_existing_catalog();
    let rerun = sources.dry_run(&catalog);
    assert!(rerun.added.is_empty(), "rerun added: {:?}", rerun.added);
    assert!(
        rerun.conflicts.is_empty(),
        "rerun conflicts: {:?}",
        rerun.conflicts
    );
    assert!(rerun.merged.is_empty(), "rerun merged: {:?}", rerun.merged);
}

// ---------------------------------------------------------------------------
// R1 review regressions: V1–V4 and M1
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn write_shell_script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(format!("{name}.cmd"));
    std::fs::write(&path, body).expect("write cmd script");
    path
}

#[cfg(not(windows))]
fn write_shell_script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(format!("{name}.sh"));
    std::fs::write(&path, body).expect("write sh script");
    let mut permissions = std::fs::metadata(&path)
        .expect("script metadata")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).expect("chmod script");
    path
}

async fn poll_file_text(path: &Path, timeout: Duration) -> String {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.trim().is_empty() {
                return text;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {}", path.display());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn test_v42_info(path: &Path) -> V42CliInfo {
    V42CliInfo {
        path: path.to_string_lossy().into_owned(),
        version: Some("v42 0.18.34".to_owned()),
        binary_kind: V42BinaryKind::ShellWrapper,
        independent_of_node: true,
        has_desktop_control: true,
        has_desktop_stream: true,
        has_computer_list: true,
        has_companion_root_flag: true,
    }
}

#[tokio::test]
async fn v1_single_context_derives_key_domain_discovery_and_both_argvs() {
    let ctx = V42GlobalOptions::default()
        .with_profile("work")
        .with_team_id("team-1")
        .with_companion_root("C:\\Vibe42\\")
        .with_data_dir("C:/tmp/data");
    let expected_namespace = "profile:work|team:team-1|companion:C:/Vibe42|data_dir:C:/tmp/data";
    assert_eq!(ctx.namespace_key(), expected_namespace);
    assert!(!ctx.is_default_namespace());
    let expected_target_id = format!("v42:{expected_namespace}/m1-mbp:desktop");
    let expected_key = RemoteTargetKey::V42Desktop {
        namespace: expected_namespace.to_owned(),
        computer_id: "m1-mbp".to_owned(),
    };
    assert_eq!(expected_key.canonical_id(), expected_target_id);
    assert_eq!(ctx.target_id("m1-mbp"), expected_target_id);
    assert_eq!(ctx.input_domain("m1-mbp").0, format!("remote:{expected_target_id}"));

    let mut control_cfg = V42ControlConfig::new("m1-mbp");
    control_cfg.context = ctx.clone();
    assert_eq!(control_cfg.target_id(), expected_target_id);
    assert_eq!(control_cfg.target_key(), expected_key);
    assert_eq!(control_cfg.input_domain(), ctx.input_domain("m1-mbp"));
    assert_eq!(
        control_cfg.input_domain_requirement().domains,
        vec![ctx.input_domain("m1-mbp")]
    );
    let control_args = build_control_args(&control_cfg);
    assert!(control_args.starts_with(&ctx.to_cli_args()), "{control_args:?}");
    for pair in [
        ("--companion-root", "C:\\Vibe42\\"),
        ("--profile", "work"),
        ("--team", "team-1"),
        ("--data-dir", "C:/tmp/data"),
    ] {
        assert!(
            control_args.windows(2).any(|w| w[0] == pair.0 && w[1] == pair.1),
            "control argv missing {pair:?}: {control_args:?}"
        );
    }

    let mut stream_cfg = V42StreamConfig::new("m1-mbp");
    stream_cfg.context = ctx.clone();
    assert_eq!(stream_cfg.target_id(), expected_target_id);
    assert_eq!(stream_cfg.target_key(), expected_key);
    assert_eq!(stream_cfg.input_domain(), ctx.input_domain("m1-mbp"));
    let stream_args = build_stream_args(&stream_cfg);
    assert!(stream_args.starts_with(&ctx.to_cli_args()), "{stream_args:?}");
    for pair in [
        ("--companion-root", "C:\\Vibe42\\"),
        ("--profile", "work"),
        ("--team", "team-1"),
        ("--data-dir", "C:/tmp/data"),
    ] {
        assert!(
            stream_args.windows(2).any(|w| w[0] == pair.0 && w[1] == pair.1),
            "stream argv missing {pair:?}: {stream_args:?}"
        );
    }

    // Discovery records preserve the exact same context / target id / input domain.
    let records = parse_computer_list_json_with_context(
        r#"{"ok":true,"data":{"computers":[{"id":"m1-mbp","name":"MacBook","online":true,"featureset":["desktop.v1"]}]}}"#,
        &ctx,
    )
    .expect("parse with context");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].context, ctx);
    assert_eq!(records[0].namespace_key(), expected_namespace);
    assert_eq!(records[0].target_key(), expected_key);
    assert_eq!(records[0].target_id(), control_cfg.target_id());
    assert_eq!(records[0].input_domain(), control_cfg.input_domain());

    // Real spawned CLI argv capture (mock shell wrappers record actual `%*` / `$@`).
    let temp = tempfile::tempdir().expect("tempdir");
    let control_body = if cfg!(windows) {
        "@echo off\r\n>\"%~dp0argv_control.log\" echo %*\r\necho {\"event\":\"status\",\"control\":true}\r\n:loop\r\nset /p LINE=\r\nif errorlevel 1 goto :eof\r\necho %LINE%| findstr /C:\"close\" >nul\r\nif not errorlevel 1 goto :eof\r\ngoto :loop\r\n"
    } else {
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/argv_control.log\"\nprintf '%s\\n' '{\"event\":\"status\",\"control\":true}'\nwhile IFS= read -r line; do\n  case \"$line\" in *close*) exit 0;; esac\ndone\n"
    };
    let control_script = write_shell_script(temp.path(), "v42-control", control_body);
    let control_info = test_v42_info(&control_script);
    let session = V42ControlSession::connect(&control_info, &control_cfg)
        .await
        .expect("control connect via mock wrapper");
    assert_eq!(session.computer_id(), "m1-mbp");
    assert_eq!(session.target_id(), expected_target_id);
    let captured_control = poll_file_text(&temp.path().join("argv_control.log"), Duration::from_secs(3)).await;
    for token in [
        "--format",
        "json",
        "--agent-name",
        "kiki",
        "--companion-root",
        "C:\\Vibe42\\",
        "--profile",
        "work",
        "--team",
        "team-1",
        "--data-dir",
        "C:/tmp/data",
        "desktop",
        "control",
        "m1-mbp",
    ] {
        assert!(
            captured_control.contains(token),
            "spawned control argv missing `{token}`: {captured_control}"
        );
    }
    session.disconnect().await.expect("control disconnect");

    let stream_body = if cfg!(windows) {
        "@echo off\r\n>\"%~dp0argv_stream.log\" echo %*\r\nping -n 4 127.0.0.1 >nul\r\n"
    } else {
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/argv_stream.log\"\nsleep 3\n"
    };
    let stream_script = write_shell_script(temp.path(), "v42-stream", stream_body);
    let stream_info = test_v42_info(&stream_script);
    let mut stream = V42DesktopStream::spawn(&stream_info, &stream_cfg)
        .await
        .expect("stream spawn via mock wrapper");
    assert_eq!(stream.target_id(), expected_target_id);
    assert_eq!(stream.computer_id(), "m1-mbp");
    let captured_stream = poll_file_text(&temp.path().join("argv_stream.log"), Duration::from_secs(3)).await;
    for token in [
        "--companion-root",
        "C:\\Vibe42\\",
        "--profile",
        "work",
        "--team",
        "team-1",
        "--data-dir",
        "C:/tmp/data",
        "desktop",
        "stream",
        "-o",
        "-",
        "--codec",
        "h264",
        "m1-mbp",
    ] {
        assert!(
            captured_stream.contains(token),
            "spawned stream argv missing `{token}`: {captured_stream}"
        );
    }
    stream.disconnect().await;
}

#[tokio::test]
async fn v2_post_write_eof_after_click_returns_unknown_delivery() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let observed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_peer = Arc::clone(&observed);
    let peer = tokio::spawn(async move {
        server_write
            .write_all(b"{\"event\":\"status\",\"control\":true}\n")
            .await
            .expect("startup status");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.expect("read click line");
        assert!(read > 0, "peer must receive the click request line");
        let request: Value = serde_json::from_str(line.trim()).expect("click json");
        observed_peer.lock().await.push(request);
        // Drop the stream immediately after the full click line was received.
    });
    let session =
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake");
    let err = session
        .click(10.0, 20.0)
        .await
        .expect_err("post-write EOF must not pretend the click was not dispatched");
    assert!(err.is_unknown_delivery(), "expected UnknownDelivery, got {err:?}");
    assert!(!err.is_not_dispatched());
    match err {
        RemoteDriverError::UnknownDelivery {
            replay_suppressed,
            completed_steps,
            ..
        } => {
            assert!(replay_suppressed);
            assert_eq!(completed_steps, 1);
        }
        other => panic!("expected UnknownDelivery, got {other:?}"),
    }
    peer.await.expect("peer task");
    let observed = observed.lock().await;
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].get("op").and_then(Value::as_str), Some("click"));
    assert_eq!(observed[0].get("x").and_then(Value::as_f64), Some(10.0));
    assert_eq!(observed[0].get("y").and_then(Value::as_f64), Some(20.0));
}

#[tokio::test]
async fn v2_post_write_bye_returns_unknown_delivery() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let peer = tokio::spawn(async move {
        server_write
            .write_all(b"{\"event\":\"status\",\"control\":true}\n")
            .await
            .expect("startup status");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.expect("read click line");
        assert!(read > 0);
        let request: Value = serde_json::from_str(line.trim()).expect("click json");
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let bye = json!({
            "event": "bye",
            "code": "desktop_disabled",
            "message": format!("bye shut id={id}")
        });
        server_write
            .write_all(format!("{bye}\n").as_bytes())
            .await
            .expect("write bye");
        server_write.flush().await.expect("flush bye");
    });
    let session =
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake");
    let err = session
        .click(5.0, 6.0)
        .await
        .expect_err("bye after write must be UnknownDelivery");
    assert!(err.is_unknown_delivery(), "got {err:?}");
    assert!(!err.is_not_dispatched());
    assert_eq!(session.closed_code().await.as_deref(), Some("desktop_disabled"));
    let reason = session.closed_reason().await.expect("closed reason recorded");
    assert!(reason.contains("bye shut"), "reason: {reason}");
    assert!(session.is_closed().await);
    peer.await.expect("peer task");
}

#[tokio::test]
async fn v2_pre_write_closed_session_returns_not_dispatched() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let received_peer = Arc::clone(&received);
    let (close_tx, close_rx) = oneshot::channel::<()>();
    let peer = tokio::spawn(async move {
        server_write
            .write_all(b"{\"event\":\"status\",\"control\":true}\n")
            .await
            .expect("startup status");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        let mut close_tx = Some(close_tx);
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line).await.expect("peer read");
            if read == 0 {
                break;
            }
            let request: Value = serde_json::from_str(line.trim()).expect("request json");
            let is_close = request.get("op").and_then(Value::as_str) == Some("close");
            received_peer.lock().await.push(request);
            if is_close {
                if let Some(tx) = close_tx.take() {
                    let _ = tx.send(());
                }
                break;
            }
        }
    });
    let session =
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake");
    session.disconnect().await.expect("disconnect");
    let err = session
        .click(1.0, 2.0)
        .await
        .expect_err("closed session rejects before writing");
    assert!(err.is_not_dispatched(), "expected pre-write rejection, got {err:?}");
    assert!(!err.is_unknown_delivery());
    assert!(matches!(err, RemoteDriverError::TargetStopped { .. }), "got {err:?}");
    tokio::time::timeout(Duration::from_secs(2), close_rx)
        .await
        .expect("peer observed close")
        .expect("close signal");
    peer.await.expect("peer task");
    let received = received.lock().await;
    assert_eq!(received.len(), 1, "only the local close op reached the wire");
    assert_eq!(received[0].get("op").and_then(Value::as_str), Some("close"));
}

#[tokio::test]
async fn v2_local_disconnect_with_inflight_click_returns_unknown_delivery() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let (click_seen_tx, click_seen_rx) = oneshot::channel::<()>();
    let peer = tokio::spawn(async move {
        server_write
            .write_all(b"{\"event\":\"status\",\"control\":true}\n")
            .await
            .expect("startup status");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.expect("read click line");
        assert!(read > 0);
        let request: Value = serde_json::from_str(line.trim()).expect("click json");
        assert_eq!(request.get("op").and_then(Value::as_str), Some("click"));
        let _ = click_seen_tx.send(());
        // Intentionally never reply; client disconnects locally while click is in flight.
        let mut rest = String::new();
        while reader.read_line(&mut rest).await.unwrap_or(0) > 0 {
            rest.clear();
        }
    });
    let session = Arc::new(
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake"),
    );
    let click_session = Arc::clone(&session);
    let click_task = tokio::spawn(async move { click_session.click(12.0, 34.0).await });
    tokio::time::timeout(Duration::from_secs(2), click_seen_rx)
        .await
        .expect("peer saw click")
        .expect("click seen signal");
    session.disconnect().await.expect("local disconnect");
    let err = click_task
        .await
        .expect("click task join")
        .expect_err("in-flight click must not be silently dropped");
    assert!(err.is_unknown_delivery(), "got {err:?}");
    assert!(!err.is_not_dispatched());
    assert!(matches!(
        err,
        RemoteDriverError::UnknownDelivery {
            replay_suppressed: true,
            ..
        }
    ));
    peer.await.expect("peer task");
}

#[tokio::test]
async fn v2_timeout_after_write_returns_unknown_delivery() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let (close_seen_tx, close_seen_rx) = oneshot::channel::<()>();
    let peer = tokio::spawn(async move {
        server_write
            .write_all(b"{\"event\":\"status\",\"control\":true}\n")
            .await
            .expect("startup status");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.expect("read click line");
        assert!(read > 0);
        let request: Value = serde_json::from_str(line.trim()).expect("click json");
        assert_eq!(request.get("op").and_then(Value::as_str), Some("click"));
        // Never reply to click; wait for the client's local close op.
        line.clear();
        let read = reader.read_line(&mut line).await.expect("read close line");
        assert!(read > 0);
        let close: Value = serde_json::from_str(line.trim()).expect("close json");
        assert_eq!(close.get("op").and_then(Value::as_str), Some("close"));
        let _ = close_seen_tx.send(());
    });
    let session =
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake");
    let err = session
        .command_with_timeout("click", json!({"x": 1, "y": 2}), 40)
        .await
        .expect_err("timeout after write must not be reported as safe Timeout");
    assert!(err.is_unknown_delivery(), "got {err:?}");
    assert!(matches!(
        err,
        RemoteDriverError::UnknownDelivery {
            replay_suppressed: true,
            ..
        }
    ));
    tokio::time::timeout(Duration::from_secs(2), close_seen_rx)
        .await
        .expect("peer observed local close")
        .expect("close signal");
    peer.await.expect("peer task");
}

#[tokio::test]
async fn v2_explicit_peer_error_not_unknown_delivery() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let peer = tokio::spawn(async move {
        server_write
            .write_all(b"{\"event\":\"status\",\"control\":true}\n")
            .await
            .expect("startup status");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.expect("read click line");
        assert!(read > 0);
        let request: Value = serde_json::from_str(line.trim()).expect("click json");
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let err = json!({
            "id": id,
            "ok": false,
            "error": {"code": "invalid_argument", "message": "bad click point"}
        });
        server_write
            .write_all(format!("{err}\n").as_bytes())
            .await
            .expect("write error reply");
        server_write.flush().await.expect("flush error reply");
        // Keep reading until local close arrives so the session stays usable until test checks it.
        let mut rest = String::new();
        while reader.read_line(&mut rest).await.unwrap_or(0) > 0 {
            rest.clear();
        }
    });
    let session =
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake");
    let err = session.click(1.0, 2.0).await.expect_err("explicit peer error");
    assert!(matches!(err, RemoteDriverError::InvalidArguments(_)), "got {err:?}");
    assert!(err.is_not_dispatched());
    assert!(!err.is_unknown_delivery());
    assert!(!session.is_closed().await, "explicit error reply keeps session alive");
    session.disconnect().await.expect("disconnect");
    peer.await.expect("peer task");
}

#[tokio::test]
async fn v3_unlock_password_redacted_from_stderr_errors_and_all_accessors() {
    let secret = "SENTINEL_V3_SECRET_999";
    let temp = tempfile::tempdir().expect("tempdir");
    let body = if cfg!(windows) {
        "@echo off\r\necho {\"event\":\"status\",\"control\":true}\r\nset /p LINE=\r\n>&2 echo fatal: unlock failed password=SENTINEL_V3_SECRET_999\r\nexit /b 1\r\n"
    } else {
        "#!/bin/sh\nprintf '%s\\n' '{\"event\":\"status\",\"control\":true}'\nIFS= read -r line\nprintf '%s\\n' 'fatal: unlock failed password=SENTINEL_V3_SECRET_999' >&2\nexit 1\n"
    };
    let script = write_shell_script(temp.path(), "v42-unlock-leak", body);
    let info = test_v42_info(&script);
    let config = V42ControlConfig::new("m1-mbp");
    let session = V42ControlSession::connect(&info, &config)
        .await
        .expect("connect mock unlock session");
    let unlock_err = session
        .unlock(secret)
        .await
        .expect_err("mock unlock prints password and exits without reply");
    let unlock_rendered = format!("{unlock_err} {unlock_err:?}");
    assert!(
        !unlock_rendered.contains(secret),
        "unlock password leaked in error: {unlock_rendered}"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let tail = loop {
        let current = session.stderr_tail().await;
        if !current.trim().is_empty() {
            break current;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for redacted stderr tail");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(
        tail.contains("[REDACTED]"),
        "stderr tail should carry redaction marker: {tail}"
    );
    assert!(!tail.contains(secret), "stderr tail leaked secret: {tail}");

    // Also exercise status() after closure and every diagnostic accessor.
    let status_err = session.status().await.expect_err("closed session status fails");
    let closed_reason = session.closed_reason().await.unwrap_or_default();
    let closed_code = session.closed_code().await.unwrap_or_default();
    let last_status = format!("{:?}", session.last_status().await);
    let last_clipboard = format!("{:?}", session.last_clipboard().await);
    let surfaces = [
        unlock_rendered,
        status_err.to_string(),
        format!("{status_err:?}"),
        tail.clone(),
        closed_reason.clone(),
        closed_code.clone(),
        last_status,
        last_clipboard,
    ];
    for surface in &surfaces {
        assert!(
            !surface.contains(secret),
            "sentinel secret leaked in surface: {surface}"
        );
    }
    assert!(session.is_closed().await);
    // Second accessor pass must stay redacted too.
    assert!(!session.stderr_tail().await.contains(secret));
    assert!(!session
        .closed_reason()
        .await
        .unwrap_or_default()
        .contains(secret));
}

#[tokio::test]
async fn v4_scroll_i32_wire_and_paired_xy_sanitization() {
    for bad in [
        json!({"x": 10, "dy": 5}),
        json!({"y": 10, "dx": 5}),
        json!({"dx": 0.0, "dy": 120.0}),
        json!({"dx": 1.5, "dy": 1}),
    ] {
        let result = sanitize_control_op("scroll", &bad);
        assert!(
            matches!(result, Err(RemoteDriverError::InvalidArguments(_))),
            "expected InvalidArguments for {bad}: {result:?}"
        );
    }

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let lines_peer = Arc::clone(&lines);
    let peer = tokio::spawn(async move {
        server_write
            .write_all(b"{\"event\":\"status\",\"control\":true}\n")
            .await
            .expect("startup status");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        for _ in 0..2 {
            let mut line = String::new();
            let read = reader.read_line(&mut line).await.expect("read scroll line");
            assert!(read > 0);
            let request: Value = serde_json::from_str(line.trim()).expect("scroll json");
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            lines_peer.lock().await.push(line.trim().to_owned());
            let resp = json!({"id": id, "ok": true, "data": {"applied": true}});
            server_write
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .expect("write scroll response");
            server_write.flush().await.expect("flush scroll response");
        }
        let mut rest = String::new();
        while reader.read_line(&mut rest).await.unwrap_or(0) > 0 {
            rest.clear();
        }
    });
    let session =
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake");
    let with_coords = session
        .scroll(-120, 240, Some((100.0, 200.0)))
        .await
        .expect("scroll with coordinates");
    assert_eq!(with_coords.get("applied").and_then(Value::as_bool), Some(true));
    session
        .scroll(5, -7, None)
        .await
        .expect("scroll without coordinates");
    let captured = lines.lock().await.clone();
    assert_eq!(captured.len(), 2);
    let first_raw = &captured[0];
    assert!(first_raw.contains("\"dx\":-120"), "{first_raw}");
    assert!(first_raw.contains("\"dy\":240"), "{first_raw}");
    assert!(!first_raw.contains("-120.0") && !first_raw.contains("240.0"), "{first_raw}");
    let first: Value = serde_json::from_str(first_raw).expect("scroll json");
    assert_eq!(first.get("op").and_then(Value::as_str), Some("scroll"));
    assert_eq!(
        serde_json::from_value::<i32>(first.get("dx").cloned().expect("dx")).expect("dx i32"),
        -120
    );
    assert_eq!(
        serde_json::from_value::<i32>(first.get("dy").cloned().expect("dy")).expect("dy i32"),
        240
    );
    assert_eq!(first.get("x").and_then(Value::as_f64), Some(100.0));
    assert_eq!(first.get("y").and_then(Value::as_f64), Some(200.0));

    let second: Value = serde_json::from_str(&captured[1]).expect("scroll json");
    assert_eq!(
        serde_json::from_value::<i32>(second.get("dx").cloned().expect("dx")).expect("dx i32"),
        5
    );
    assert_eq!(
        serde_json::from_value::<i32>(second.get("dy").cloned().expect("dy")).expect("dy i32"),
        -7
    );
    assert!(second.get("x").is_none() && second.get("y").is_none());
    session.disconnect().await.expect("disconnect");
    peer.await.expect("peer task");
}

#[tokio::test]
async fn v4_status_control_false_and_bye_event_preserved() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let peer = tokio::spawn(async move {
        server_write
            .write_all(
                b"{\"event\":\"status\",\"display\":{\"width\":1280,\"height\":800},\"control\":false,\"clipboard\":{\"enabled\":true}}\n",
            )
            .await
            .expect("startup status control=false");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.expect("read click line");
        assert!(read > 0);
        let request: Value = serde_json::from_str(line.trim()).expect("click json");
        assert_eq!(request.get("op").and_then(Value::as_str), Some("click"));
        let bye = json!({
            "event": "bye",
            "code": "desktop_closed",
            "message": "token=SUPERSECRET_BYE"
        });
        server_write
            .write_all(format!("{bye}\n").as_bytes())
            .await
            .expect("write bye");
        server_write.flush().await.expect("flush bye");
    });
    let session =
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake");
    assert_eq!(session.is_control_enabled().await, Some(false));
    let status = session.last_status().await.expect("status recorded");
    assert_eq!(status.get("control").and_then(Value::as_bool), Some(false));
    assert_eq!(
        status.pointer("/clipboard/enabled").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        status.pointer("/display/width").and_then(Value::as_u64),
        Some(1280)
    );
    let err = session
        .click(3.0, 4.0)
        .await
        .expect_err("bye after click write must return UnknownDelivery");
    assert!(matches!(
        err,
        RemoteDriverError::UnknownDelivery {
            replay_suppressed: true,
            ..
        }
    ));
    assert_eq!(session.closed_code().await.as_deref(), Some("desktop_closed"));
    let reason = session.closed_reason().await.expect("closed reason");
    assert!(reason.contains("token=[REDACTED]"), "reason: {reason}");
    assert!(!reason.contains("SUPERSECRET_BYE"), "reason leaked: {reason}");
    let status_after = session.status().await.expect_err("closed session status fails");
    assert!(matches!(status_after, RemoteDriverError::TargetStopped { .. }));
    peer.await.expect("peer task");
}

#[tokio::test]
async fn v4_control_timeouts_default_45s_and_zero_not_1ms() {
    assert_eq!(DEFAULT_CONTROL_OPEN_TIMEOUT_MS, 45_000);
    assert_eq!(DEFAULT_CONTROL_COMMAND_TIMEOUT_MS, 45_000);
    assert_eq!(DEFAULT_V42_COMMAND_TIMEOUT_MS, 45_000);
    let mut config = V42ControlConfig::new("m1-mbp");
    config.open_timeout_ms = 0;
    config.command_timeout_ms = 0;
    assert_eq!(config.effective_open_timeout_ms(), 45_000);
    assert_eq!(config.effective_command_timeout_ms(), 45_000);

    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let peer = tokio::spawn(async move {
        // Sleep 60ms (> 1ms, well below 45s) before the startup status event.
        tokio::time::sleep(Duration::from_millis(60)).await;
        server_write
            .write_all(b"{\"event\":\"status\",\"control\":true}\n")
            .await
            .expect("startup status");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.expect("read status line");
        assert!(read > 0);
        let request: Value = serde_json::from_str(line.trim()).expect("status json");
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        // Reply also after 60ms to prove `timeout_ms = 0` is not clamped to 1ms.
        tokio::time::sleep(Duration::from_millis(60)).await;
        let resp = json!({"id": id, "ok": true, "data": {"alive": true}});
        server_write
            .write_all(format!("{resp}\n").as_bytes())
            .await
            .expect("write status response");
        server_write.flush().await.expect("flush status response");
        let mut rest = String::new();
        while reader.read_line(&mut rest).await.unwrap_or(0) > 0 {
            rest.clear();
        }
    });
    let session = V42ControlSession::from_stdio_with_timeout(
        "m1-mbp",
        "v42:m1-mbp:desktop",
        client_read,
        client_write,
        0,
        0,
    )
    .await
    .expect("zero open timeout must select the 45s default, not 1ms");
    let resp = tokio::time::timeout(
        Duration::from_secs(3),
        session.command_with_timeout("status", json!({}), 0),
    )
    .await
    .expect("zero command timeout must not fire after 1ms")
    .expect("status reply after 60ms");
    assert_eq!(resp.get("alive").and_then(Value::as_bool), Some(true));
    session.disconnect().await.expect("disconnect");
    peer.await.expect("peer task");
}

#[tokio::test]
async fn v4_stream_window_args_events_and_no_hardcoded_geometry() {
    let mut window_cfg = V42StreamConfig::new("m1-mbp");
    window_cfg.window = Some(77);
    window_cfg.validate().expect("window-only config is valid");
    let window_args = build_stream_args(&window_cfg);
    assert!(
        window_args
            .windows(2)
            .any(|pair| pair[0] == "--window" && pair[1] == "77"),
        "{window_args:?}"
    );
    assert!(!window_args.iter().any(|arg| arg == "--display"), "{window_args:?}");

    let mut display_cfg = V42StreamConfig::new("m1-mbp");
    display_cfg.display_id = Some(2);
    display_cfg.validate().expect("display-only config is valid");
    let display_args = build_stream_args(&display_cfg);
    assert!(
        display_args
            .windows(2)
            .any(|pair| pair[0] == "--display" && pair[1] == "2"),
        "{display_args:?}"
    );
    assert!(!display_args.iter().any(|arg| arg == "--window"), "{display_args:?}");

    let mut conflicting = V42StreamConfig::new("m1-mbp");
    conflicting.window = Some(77);
    conflicting.display_id = Some(2);
    assert!(matches!(conflicting.validate(), Err(RemoteDriverError::InvalidArguments(_))));
    let mut info = test_v42_info(Path::new("C:/missing/v42.exe"));
    info.binary_kind = V42BinaryKind::NativeExecutable;
    let spawn_err = match V42DesktopStream::spawn(&info, &conflicting).await {
        Err(err) => err,
        Ok(_) => panic!("window+display conflict must fail before spawn"),
    };
    assert!(matches!(spawn_err, RemoteDriverError::InvalidArguments(_)), "got {spawn_err:?}");

    let default_status = V42StreamStatus::default();
    assert_eq!(default_status.width, None);
    assert_eq!(default_status.height, None);
    assert_eq!(default_status.display_id, None);
    assert_eq!(default_status.codec, None);
    assert!(default_status.window.is_none());
    assert!(!default_status.geometry_valid);
    assert!(!default_status.geometry_invalidated);
    assert!(!default_status.companion_unavailable);
    assert!(default_status.closed_reason.is_none());

    let mut status = V42StreamStatus::default();
    apply_stream_stderr_event(
        r#"{"event":"config","codec":"h264","width":2560,"height":1440,"display_id":2}"#,
        &mut status,
        Some(77),
    );
    assert_eq!(status.width, Some(2560));
    assert_eq!(status.height, Some(1440));
    assert_eq!(status.display_id, Some(2));
    assert_eq!(status.codec.as_deref(), Some("h264"));
    assert!(status.geometry_valid && !status.geometry_invalidated);
    apply_stream_stderr_event(
        r#"{"event":"window","window":{"id":77,"title":"Editor","app_name":"Code","width":800,"height":600}}"#,
        &mut status,
        Some(77),
    );
    let matched_window = status.window.clone().expect("matching window recorded");
    assert_eq!(matched_window.id, Some(77));
    assert_eq!(matched_window.title.as_deref(), Some("Editor"));
    assert_eq!(matched_window.app_name.as_deref(), Some("Code"));
    assert_eq!(matched_window.width, Some(800));
    assert_eq!(matched_window.height, Some(600));
    assert!(status.geometry_valid && !status.geometry_invalidated);
    assert!(status.closed_reason.is_none());

    // Requested window closed: even a replacement window id must invalidate geometry.
    let mut changed = status.clone();
    apply_stream_stderr_event(
        r#"{"event":"window","window":{"id":78,"title":"Other","width":1280,"height":720}}"#,
        &mut changed,
        Some(77),
    );
    assert_eq!(changed.width, None);
    assert_eq!(changed.height, None);
    assert_eq!(changed.codec, None);
    assert_eq!(changed.display_id, None);
    assert!(!changed.geometry_valid);
    assert!(changed.geometry_invalidated);
    assert_eq!(changed.closed_reason.as_deref(), Some("window_closed"));

    // Requested window vanished (`null`): never keep stale geometry.
    let mut vanished = status.clone();
    apply_stream_stderr_event(r#"{"event":"window","window":null}"#, &mut vanished, Some(77));
    assert!(vanished.window.is_none());
    assert_eq!(vanished.width, None);
    assert_eq!(vanished.height, None);
    assert_eq!(vanished.codec, None);
    assert_eq!(vanished.display_id, None);
    assert!(!vanished.geometry_valid);
    assert!(vanished.geometry_invalidated);
    assert_eq!(vanished.closed_reason.as_deref(), Some("window_closed"));

    let mut errored = V42StreamStatus::default();
    apply_stream_stderr_event(
        r#"{"ok":false,"error":{"code":"companion_unavailable","message":"password=leak-secret"}}"#,
        &mut errored,
        None,
    );
    assert!(errored.companion_unavailable);
    let closed = errored.closed_reason.expect("closed reason recorded");
    assert!(closed.contains("companion_unavailable"), "{closed}");
    assert!(closed.contains("[REDACTED]"), "{closed}");
    assert!(!closed.contains("leak-secret"), "{closed}");
}

#[tokio::test]
async fn v4_list_computers_production_entry_and_classification() {
    assert_eq!(DEFAULT_V42_COMMAND_TIMEOUT_MS, 45_000);
    let ctx = V42GlobalOptions::default()
        .with_profile("work")
        .with_team_id("team-1");
    let calls: Arc<Mutex<Vec<(std::path::PathBuf, Vec<String>, u64)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let responses: Arc<
        Mutex<std::collections::VecDeque<Result<V42CommandOutput, RemoteDriverError>>>,
    > = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let runner = {
        let calls = Arc::clone(&calls);
        let responses = Arc::clone(&responses);
        move |path: std::path::PathBuf, argv: Vec<String>, timeout_ms: u64| {
            let calls = Arc::clone(&calls);
            let responses = Arc::clone(&responses);
            async move {
                calls.lock().await.push((path, argv, timeout_ms));
                responses.lock().await.pop_front().unwrap_or_else(|| {
                    Err(RemoteDriverError::NotFound("no scripted runner response".to_owned()))
                })
            }
        }
    };
    let bin = Path::new("C:/v42/v42.exe");

    // 1. Primary `computer list` success.
    responses.lock().await.push_back(Ok(V42CommandOutput {
        exit_code: Some(0),
        success: true,
        stdout: r#"{"ok":true,"data":{"computers":[{"id":"c1","name":"C1","online":true,"featureset":["desktop.v1"]}]}}"#.to_owned(),
        stderr: String::new(),
    }));
    let records = list_computers_with_runner(bin, &ctx, 0, runner.clone())
        .await
        .expect("primary computer list");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].computer_id, "c1");
    assert_eq!(records[0].context, ctx);
    assert_eq!(records[0].target_id(), ctx.target_id("c1"));
    assert_eq!(records[0].input_domain(), ctx.input_domain("c1"));
    {
        let calls = calls.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, bin.to_path_buf());
        assert_eq!(calls[0].1, build_list_computers_args(&ctx));
        assert!(calls[0].1.windows(2).any(|w| w[0] == "--profile" && w[1] == "work"));
        assert_eq!(calls[0].1.last().map(String::as_str), Some("list"));
        assert_eq!(calls[0].2, DEFAULT_V42_COMMAND_TIMEOUT_MS);
    }
    calls.lock().await.clear();

    // 2. Unsupported `computer` subcommand falls back to `resources`.
    responses.lock().await.push_back(Ok(V42CommandOutput {
        exit_code: Some(2),
        success: false,
        stdout: String::new(),
        stderr: "error: unrecognized subcommand 'computer'".to_owned(),
    }));
    responses.lock().await.push_back(Ok(V42CommandOutput {
        exit_code: Some(0),
        success: true,
        stdout: r#"{"ok":true,"data":{"computers":[{"id":"c2","name":"C2","online":true}],"workspaces":[]}}"#.to_owned(),
        stderr: String::new(),
    }));
    let fallback_records = list_computers_with_runner(bin, &ctx, 0, runner.clone())
        .await
        .expect("resources fallback");
    assert_eq!(fallback_records.len(), 1);
    assert_eq!(fallback_records[0].computer_id, "c2");
    {
        let calls = calls.lock().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, build_list_computers_args(&ctx));
        assert_eq!(calls[1].1, build_resources_args(&ctx));
        assert_eq!(calls[1].1.last().map(String::as_str), Some("resources"));
    }
    calls.lock().await.clear();

    // 3. Normal empty computer list succeeds with no fallback.
    responses.lock().await.push_back(Ok(V42CommandOutput {
        exit_code: Some(0),
        success: true,
        stdout: r#"{"ok":true,"data":{"computers":[]}}"#.to_owned(),
        stderr: String::new(),
    }));
    let empty = list_computers_with_runner(bin, &ctx, 0, runner.clone())
        .await
        .expect("empty computer list");
    assert!(empty.is_empty());
    assert_eq!(calls.lock().await.len(), 1);
    calls.lock().await.clear();

    // 4. NotFound returns immediately (single call, no fallback).
    responses
        .lock()
        .await
        .push_back(Err(RemoteDriverError::NotFound("v42 binary missing".to_owned())));
    let not_found = list_computers_with_runner(bin, &ctx, 0, runner.clone())
        .await
        .expect_err("NotFound surfaces");
    assert!(matches!(not_found, RemoteDriverError::NotFound(_)), "got {not_found:?}");
    assert_eq!(calls.lock().await.len(), 1);
    calls.lock().await.clear();

    // 5. AuthRequired envelope returns AuthRequired, redacted, no fallback.
    responses.lock().await.push_back(Ok(V42CommandOutput {
        exit_code: Some(1),
        success: false,
        stdout: r#"{"ok":false,"error":{"code":"not_logged_in","message":"sign in password=T0PSECRET"}}"#.to_owned(),
        stderr: String::new(),
    }));
    let auth_err = list_computers_with_runner(bin, &ctx, 0, runner.clone())
        .await
        .expect_err("not_logged_in surfaces AuthRequired");
    let rendered = format!("{auth_err} {auth_err:?}");
    assert!(matches!(auth_err, RemoteDriverError::AuthRequired { .. }), "got {auth_err:?}");
    assert!(!rendered.contains("T0PSECRET"), "auth error leaked secret: {rendered}");
    assert_eq!(calls.lock().await.len(), 1);
    calls.lock().await.clear();

    // 6. Transport error envelope returns Transport, no fallback.
    responses.lock().await.push_back(Ok(V42CommandOutput {
        exit_code: Some(1),
        success: false,
        stdout: r#"{"ok":false,"error":{"code":"companion_unavailable","message":"daemon down"}}"#.to_owned(),
        stderr: String::new(),
    }));
    let transport_err = list_computers_with_runner(bin, &ctx, 0, runner.clone())
        .await
        .expect_err("companion_unavailable surfaces Transport");
    assert!(matches!(transport_err, RemoteDriverError::Transport(_)), "got {transport_err:?}");
    assert_eq!(calls.lock().await.len(), 1);
    calls.lock().await.clear();

    // 7. Real production entrypoint with a missing binary returns NotFound without spawning.
    let missing = tempfile::tempdir()
        .expect("tempdir")
        .path()
        .join("definitely-missing-v42-binary.exe");
    let real_err = list_computers(&missing, &ctx, 0)
        .await
        .expect_err("missing binary must fail cleanly");
    assert!(matches!(real_err, RemoteDriverError::NotFound(_)), "got {real_err:?}");
}

#[test]
fn m1_legacy_vnc_short_lock_merges_to_unique_tunnel_and_never_becomes_free() {
    let sources = MigrationSources::from_json(
        None,
        Some(r#"{"targets":[{"id":"vnc:localhost:5900","host":"localhost","port":5900,"sshHost":"host-a","label":"Lab","vncPassword":"vnc-secret-value"}]}"#),
        Some(r#"{"takeover":{"vnc:localhost:5900":{"active":true,"controlledBy":"human","reason":"manual lock","updatedAtMs":1}}}"#),
        None,
    );
    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(dry.added.len(), 1);
    assert!(dry.conflicts.is_empty());
    assert!(dry.pending_verification_locks.is_empty(), "unique short lock must resolve");
    let added = &dry.added[0];
    assert_eq!(added.target_id, "vnc:localhost:5900@ssh:host-a");
    assert_eq!(added.control_holder, ControlHolder::Human);
    assert_eq!(added.control_reason.as_deref(), Some("manual lock"));
    assert_eq!(added.connection_phase, ConnectionPhase::Detached);
    let json = serde_json::to_string(&dry).expect("serialize");
    assert!(!json.contains("vnc-secret-value") && !json.contains("vncPassword"));

    // Existing destination target missing fields (control/label/desktopName/dims):
    // dry-run reports structured non-secret patches; applying them then re-running
    // yields zero delta and preserves the human lock.
    let mut catalog = ExistingTargetCatalog::new();
    catalog.insert(ExistingTarget {
        target_id: "vnc:localhost:5900@ssh:host-a".into(),
        ssh_host: Some("host-a".into()),
        vmid: None,
        host: Some("localhost".into()),
        port: Some(5900),
        label: None,
        vm_name: None,
        desktop_name: None,
        width: None,
        height: None,
        pinned: None,
        connected_by_kiki: None,
        control_holder: None,
        control_reason: None,
    });
    let merge_dry = sources.dry_run(&catalog);
    assert!(merge_dry.added.is_empty());
    assert!(merge_dry.conflicts.is_empty(), "no explicit destination conflict: {:?}", merge_dry.conflicts);
    assert_eq!(merge_dry.merged.len(), 1, "record + lock patches combined into one merge");
    let merge = &merge_dry.merged[0];
    assert_eq!(merge.target_id, "vnc:localhost:5900@ssh:host-a");
    assert_eq!(merge.field_patches.get("label"), Some(&json!("Lab")));
    assert_eq!(merge.field_patches.get("controlHolder"), Some(&json!("human")));
    assert_eq!(merge.field_patches.get("controlReason"), Some(&json!("manual lock")));
    assert!(merge_dry.pending_verification_locks.is_empty());

    let applied = catalog.apply_dry_run(&merge_dry).expect("apply merge patches");
    assert!(applied >= 3);
    let updated = catalog
        .get("vnc:localhost:5900@ssh:host-a")
        .expect("target present");
    assert_eq!(updated.label.as_deref(), Some("Lab"));
    assert_eq!(updated.control_holder, Some(ControlHolder::Human));
    assert_eq!(updated.control_reason.as_deref(), Some("manual lock"));

    let rerun = sources.dry_run(&catalog);
    assert!(rerun.is_zero_delta(), "rerun after applying patches must be zero delta: {rerun:?}");
    assert_eq!(rerun.pending_verification_locks.len(), 0);
    assert!(rerun
        .skipped
        .iter()
        .any(|item| item.record_id == "vnc:localhost:5900@ssh:host-a" && item.reason == "already_present"));
    assert_eq!(
        catalog
            .get("vnc:localhost:5900@ssh:host-a")
            .and_then(|target| target.control_holder),
        Some(ControlHolder::Human),
        "lock must never degrade to Free"
    );
}

#[test]
fn m1_ambiguous_vnc_short_lock_stays_pending_verification() {
    let sources = MigrationSources::from_json(
        None,
        Some(
            r#"{"targets":[
                {"id":"vnc:localhost:5900@ssh:host-a","host":"localhost","port":5900,"sshHost":"host-a","label":"A"},
                {"id":"vnc:localhost:5900@ssh:host-b","host":"localhost","port":5900,"sshHost":"host-b","label":"B"}
            ]}"#,
        ),
        Some(r#"{"takeover":{"vnc:localhost:5900":{"active":true,"controlledBy":"human","reason":"shared lock","updatedAtMs":7}}}"#),
        None,
    );
    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(dry.added.len(), 2);
    assert!(dry.conflicts.is_empty());
    assert_eq!(dry.added[0].control_holder, ControlHolder::Free);
    assert_eq!(dry.added[1].control_holder, ControlHolder::Free);
    assert_eq!(dry.pending_verification_locks.len(), 1);
    let pending = &dry.pending_verification_locks[0];
    assert_eq!(pending.lock_key, "vnc:localhost:5900");
    assert_eq!(pending.holder, ControlHolder::Human);
    assert_eq!(pending.reason.as_deref(), Some("shared lock"));
    assert_eq!(pending.updated_at_ms, Some(7));
    assert!(pending.requires_instance_verification);
    assert_eq!(pending.candidate_targets.len(), 2);
    assert!(pending
        .candidate_targets
        .contains(&"vnc:localhost:5900@ssh:host-a".to_owned()));
    assert!(pending
        .candidate_targets
        .contains(&"vnc:localhost:5900@ssh:host-b".to_owned()));
    assert!(!dry
        .skipped
        .iter()
        .any(|item| item.reason == "lock_target_not_found"));

    // Even with both targets already present, the ambiguous lock stays pending
    // verification and never silently flips targets to Free.
    let catalog = dry.to_existing_catalog();
    let rerun = sources.dry_run(&catalog);
    assert!(rerun.is_zero_delta());
    assert_eq!(rerun.pending_verification_locks.len(), 1);
    assert!(rerun.added.iter().all(|record| record.control_holder == ControlHolder::Free));
    assert!(catalog
        .targets
        .iter()
        .all(|target| target.control_holder == Some(ControlHolder::Free)));
}

#[test]
fn m1_v42_active_lock_without_holder_is_human_not_free() {
    let sources = MigrationSources::from_json(
        None,
        None,
        None,
        Some(
            r#"{
            "desktops": {
                "comp-x": {"computerId":"comp-x","pinned":true,"width":1280,"height":720},
                "comp-y": {"computerId":"comp-y","pinned":true},
                "comp-z": {"computerId":"comp-z","pinned":true},
                "comp-w": {"computerId":"comp-w","pinned":true},
                "comp-top": {"computerId":"comp-top","pinned":true,"takeoverActive":true,"reason":"top hold"},
                "comp-control": {"computerId":"comp-control","pinned":true,"control":{"active":true,"reason":"control hold"}}
            },
            "takeovers": {
                "desktop:comp-x": {"active":true,"reason":"panel hold"},
                "desktop:comp-y": {"active":true,"holder":"agent"},
                "desktop:comp-z": {"active":true,"holder":"something"},
                "desktop:comp-w": {"active":false,"holder":"human"}
            }
        }"#,
        ),
    );
    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(dry.added.len(), 6);
    assert!(dry.conflicts.is_empty());
    let find = |id: &str| {
        dry.added
            .iter()
            .find(|record| record.target_id == format!("v42:{id}:desktop"))
            .unwrap_or_else(|| panic!("missing desktop {id}"))
    };
    let comp_x = find("comp-x");
    assert_eq!(comp_x.control_holder, ControlHolder::Human);
    assert_eq!(comp_x.control_reason.as_deref(), Some("panel hold"));
    let comp_y = find("comp-y");
    assert_eq!(comp_y.control_holder, ControlHolder::Agent);
    let comp_z = find("comp-z");
    assert_eq!(comp_z.control_holder, ControlHolder::Human);
    let comp_w = find("comp-w");
    assert_eq!(comp_w.control_holder, ControlHolder::Free);
    assert!(comp_w.control_reason.is_none());
    let comp_top = find("comp-top");
    assert_eq!(comp_top.control_holder, ControlHolder::Human);
    assert_eq!(comp_top.control_reason.as_deref(), Some("top hold"));
    let comp_control = find("comp-control");
    assert_eq!(comp_control.control_holder, ControlHolder::Human);
    assert_eq!(comp_control.control_reason.as_deref(), Some("control hold"));
    assert!(dry.added.iter().all(|record| record.connection_phase == ConnectionPhase::Detached));

    let catalog = dry.to_existing_catalog();
    let rerun = sources.dry_run(&catalog);
    assert!(rerun.is_zero_delta(), "rerun after to_existing_catalog: {rerun:?}");
}

#[test]
fn m1_field_patches_applied_to_existing_catalog_zero_delta_rerun() {
    let sources = MigrationSources::from_json(
        Some(r#"{"targets":[{"id":"pve:host:103","sshHost":"host","vmid":103,"label":"Lab VM","vmName":"vm-103","width":1024,"height":768}]}"#),
        Some(r#"{"targets":[{"id":"vnc:10.0.0.5:5900@ssh:bastion","host":"10.0.0.5","port":5900,"sshHost":"bastion","label":"Lab VNC","desktopName":"lab-desktop","width":1280,"height":720}]}"#),
        None,
        Some(r#"{"desktops":{"comp-1":{"computerId":"comp-1","pinned":false,"connectedByKiki":true,"width":1920,"height":1080,"computerName":"Desk One"}}}"#),
    );
    let mut catalog = ExistingTargetCatalog::new();
    catalog.insert(ExistingTarget {
        target_id: "pve:host:103".into(),
        ssh_host: Some("host".into()),
        vmid: Some(103),
        host: None,
        port: None,
        label: None,
        vm_name: None,
        desktop_name: None,
        width: None,
        height: None,
        pinned: None,
        connected_by_kiki: None,
        control_holder: None,
        control_reason: None,
    });
    catalog.insert(ExistingTarget {
        target_id: "vnc:10.0.0.5:5900@ssh:bastion".into(),
        ssh_host: None,
        vmid: None,
        host: None,
        port: None,
        label: None,
        vm_name: None,
        desktop_name: None,
        width: None,
        height: None,
        pinned: None,
        connected_by_kiki: None,
        control_holder: None,
        control_reason: None,
    });
    catalog.insert(ExistingTarget {
        target_id: "v42:comp-1:desktop".into(),
        ssh_host: None,
        vmid: None,
        host: None,
        port: None,
        label: None,
        vm_name: None,
        desktop_name: None,
        width: None,
        height: None,
        pinned: None,
        connected_by_kiki: None,
        control_holder: None,
        control_reason: None,
    });

    let dry = sources.dry_run(&catalog);
    assert!(dry.added.is_empty(), "all targets already exist: {:?}", dry.added);
    assert!(dry.conflicts.is_empty(), "no explicit destination conflicts: {:?}", dry.conflicts);
    assert_eq!(dry.merged.len(), 3);

    let pve_merge = dry
        .merged
        .iter()
        .find(|merge| merge.target_id == "pve:host:103")
        .expect("pve merge");
    assert_eq!(pve_merge.field_patches.get("label"), Some(&json!("Lab VM")));
    assert_eq!(pve_merge.field_patches.get("vmName"), Some(&json!("vm-103")));
    assert_eq!(pve_merge.field_patches.get("width"), Some(&json!(1024)));
    assert_eq!(pve_merge.field_patches.get("height"), Some(&json!(768)));
    assert!(!pve_merge.field_patches.contains_key("sshHost"));
    assert!(!pve_merge.field_patches.contains_key("vmid"));

    let vnc_merge = dry
        .merged
        .iter()
        .find(|merge| merge.target_id == "vnc:10.0.0.5:5900@ssh:bastion")
        .expect("vnc merge");
    assert_eq!(vnc_merge.field_patches.get("host"), Some(&json!("10.0.0.5")));
    assert_eq!(vnc_merge.field_patches.get("port"), Some(&json!(5900)));
    assert_eq!(vnc_merge.field_patches.get("sshHost"), Some(&json!("bastion")));
    assert_eq!(vnc_merge.field_patches.get("label"), Some(&json!("Lab VNC")));
    assert_eq!(
        vnc_merge.field_patches.get("desktopName"),
        Some(&json!("lab-desktop"))
    );
    assert_eq!(vnc_merge.field_patches.get("width"), Some(&json!(1280)));
    assert_eq!(vnc_merge.field_patches.get("height"), Some(&json!(720)));

    let v42_merge = dry
        .merged
        .iter()
        .find(|merge| merge.target_id == "v42:comp-1:desktop")
        .expect("v42 merge");
    assert_eq!(v42_merge.field_patches.get("label"), Some(&json!("Desk One")));
    assert_eq!(v42_merge.field_patches.get("width"), Some(&json!(1920)));
    assert_eq!(v42_merge.field_patches.get("height"), Some(&json!(1080)));
    assert_eq!(v42_merge.field_patches.get("pinned"), Some(&json!(false)));
    assert_eq!(
        v42_merge.field_patches.get("connectedByKiki"),
        Some(&json!(true))
    );

    let applied = catalog.apply_dry_run(&dry).expect("apply dry-run");
    assert!(applied > 0);
    let pve_saved = catalog.get("pve:host:103").expect("pve saved");
    assert_eq!(pve_saved.label.as_deref(), Some("Lab VM"));
    assert_eq!(pve_saved.vm_name.as_deref(), Some("vm-103"));
    assert_eq!(pve_saved.width, Some(1024));
    assert_eq!(pve_saved.height, Some(768));
    let vnc_saved = catalog
        .get("vnc:10.0.0.5:5900@ssh:bastion")
        .expect("vnc saved");
    assert_eq!(vnc_saved.host.as_deref(), Some("10.0.0.5"));
    assert_eq!(vnc_saved.port, Some(5900));
    assert_eq!(vnc_saved.ssh_host.as_deref(), Some("bastion"));
    assert_eq!(vnc_saved.label.as_deref(), Some("Lab VNC"));
    assert_eq!(vnc_saved.desktop_name.as_deref(), Some("lab-desktop"));
    let v42_saved = catalog.get("v42:comp-1:desktop").expect("v42 saved");
    assert_eq!(v42_saved.label.as_deref(), Some("Desk One"));
    assert_eq!(v42_saved.width, Some(1920));
    assert_eq!(v42_saved.height, Some(1080));
    assert_eq!(v42_saved.pinned, Some(false));
    assert_eq!(v42_saved.connected_by_kiki, Some(true));

    let rerun = sources.dry_run(&catalog);
    assert!(rerun.is_zero_delta(), "rerun must be zero delta: {rerun:?}");
    assert!(rerun.merged.is_empty());
    assert_eq!(
        rerun
            .skipped
            .iter()
            .filter(|item| item.reason == "already_present")
            .count(),
        3
    );

    // Secret / unknown patch fields are rejected and never mutate the target.
    let added_probe = sources
        .dry_run(&ExistingTargetCatalog::new())
        .added
        .into_iter()
        .next()
        .expect("at least one added record");
    let mut probe = ExistingTarget::from_record(&added_probe);
    let before = probe.clone();
    for (field, value) in [
        ("vncPassword", json!("secret")),
        ("password", json!("secret")),
        ("token", json!("tok")),
        ("secret", json!("value")),
        ("connectionPhase", json!("ready")),
        ("unknownField", json!("x")),
    ] {
        let err = probe
            .apply_field_patch(field, &value)
            .expect_err("secret/unknown patch field rejected");
        assert!(matches!(err, RemoteDriverError::InvalidArguments(_)), "field {field}: {err:?}");
        assert_eq!(probe, before, "rejected patch must not mutate target");
    }
    let type_err = probe
        .apply_field_patch("width", &json!("not-a-number"))
        .expect_err("invalid type rejected");
    assert!(matches!(type_err, RemoteDriverError::InvalidArguments(_)));
}

#[test]
fn m1_isolated_tempdir_synthetic_high_fidelity_ledgers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let uu_dir = temp.path().join("kiki-uu-remote");
    let v42_dir = temp.path().join("kiki-v42");
    std::fs::create_dir_all(&uu_dir).expect("create uu dir");
    std::fs::create_dir_all(&v42_dir).expect("create v42 dir");

    std::fs::write(
        uu_dir.join("pve-targets.json"),
        r#"{
            "version": 1,
            "targets": [
                {"id":"pve:pve-lab:103","sshHost":"pve-lab","vmid":103,"label":"Campus PDM","vmName":"demo-vm-xp","width":1024,"height":768,"password":"pve-secret-000","ticket":"KIKI_PVE_TICKET:deadbeef"}
            ],
            "updatedAtMs": 111
        }"#,
    )
    .expect("write pve targets");
    std::fs::write(
        uu_dir.join("runtime-state.json"),
        r#"{
            "selectedSessionId": "pve:pve-lab:103",
            "takeover": {
                "uu:84220690": {"active": true, "controlledBy": "human", "reason": "cursor 48px", "updatedAtMs": 1},
                "uu:116595356": {"active": true, "controlledBy": "human", "reason": "cursor 48px", "updatedAtMs": 2},
                "uu:1516862": {"active": true, "controlledBy": "human", "reason": "cursor 48px", "updatedAtMs": 3},
                "uu:133764152": {"active": true, "controlledBy": "human", "reason": "cursor 48px", "updatedAtMs": 4},
                "uu:5900566": {"active": true, "controlledBy": "human", "reason": "cursor 48px", "updatedAtMs": 5},
                "uu:999": {"active": false, "controlledBy": "human", "reason": "inactive", "updatedAtMs": 6}
            },
            "updatedAtMs": 222
        }"#,
    )
    .expect("write runtime state");
    std::fs::write(
        v42_dir.join("state.json"),
        r#"{
            "schemaVersion": 1,
            "desktops": {
                "m1-mbp": {"computerId":"m1-mbp","pinned":false,"connectedByKiki":true,"width":3600,"height":2338,"computerName":"m1-mbp"},
                "i-61b2c856df932625439514b14f8935e9": {"computerId":"i-61b2c856df932625439514b14f8935e9","pinned":false,"connectedByKiki":true,"width":1280,"height":800,"computerName":"Jump Desktop"},
                "comp-3": {"computerId":"comp-3","pinned":false,"connectedByKiki":true,"width":1920,"height":1080},
                "comp-4": {"computerId":"comp-4","pinned":false,"connectedByKiki":true,"width":1920,"height":1080},
                "comp-5": {"computerId":"comp-5","pinned":false,"connectedByKiki":true,"width":1920,"height":1080},
                "comp-6": {"computerId":"comp-6","pinned":false,"connectedByKiki":true,"width":1920,"height":1080},
                "comp-7": {"computerId":"comp-7","pinned":false,"connectedByKiki":true,"width":1920,"height":1080}
            },
            "takeovers": {
                "desktop:comp-3": {"active": true, "holder": "human", "reason": "manual hold", "updatedAtMs": 10},
                "seat:comp-keep:@1": {"active": true, "holder": "human", "reason": "human_composer"}
            },
            "seats": {"comp-keep:@1212": {"seatRef":"comp-keep:@1212","pinned":true,"title":"secret-seat-title"}},
            "mobiles": {"comp-keep:dev-1": {"pinned":true,"connectedByKiki":true}},
            "forwards": {"comp-keep:5194": {"pinned":true,"active":true,"localPort":5194}},
            "tokens": {"accessToken":"tok-abc-987"}
        }"#,
    )
    .expect("write v42 state");

    let sources = MigrationSources::load_legacy_plugins_data_dir(temp.path())
        .expect("load isolated synthetic ledgers");
    assert!(sources.has_pve_targets());
    assert!(!sources.has_vnc_targets(), "no vnc-targets.json in isolated fixture");
    assert!(sources.has_runtime_state());
    assert!(sources.has_v42_state());

    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(dry.added.len(), 8, "1 PVE VM + 7 V42 desktops");
    assert!(dry.conflicts.is_empty());
    assert!(dry.merged.is_empty());
    assert!(dry.added.iter().all(|record| record.connection_phase == ConnectionPhase::Detached));
    assert!(dry.added.iter().all(|record| matches!(
        record.key,
        RemoteTargetKey::PveVm { .. } | RemoteTargetKey::V42Desktop { .. }
    )));

    let pve = dry
        .added
        .iter()
        .find(|record| record.target_id == "pve:pve-lab:103")
        .expect("pve record");
    assert_eq!(pve.vm_name.as_deref(), Some("demo-vm-xp"));
    assert_eq!(pve.width, Some(1024));
    assert_eq!(pve.height, Some(768));
    assert_eq!(pve.control_holder, ControlHolder::Free);

    let v42_records: Vec<_> = dry
        .added
        .iter()
        .filter(|record| matches!(record.key, RemoteTargetKey::V42Desktop { .. }))
        .collect();
    assert_eq!(v42_records.len(), 7);
    assert!(v42_records
        .iter()
        .all(|record| !record.pinned && record.connected_by_kiki == Some(true)));
    let m1 = dry
        .added
        .iter()
        .find(|record| record.target_id == "v42:m1-mbp:desktop")
        .expect("m1-mbp desktop");
    assert_eq!(m1.width, Some(3600));
    assert_eq!(m1.height, Some(2338));
    let comp3 = dry
        .added
        .iter()
        .find(|record| record.target_id == "v42:comp-3:desktop")
        .expect("comp-3 desktop");
    assert_eq!(comp3.control_holder, ControlHolder::Human);
    assert_eq!(comp3.control_reason.as_deref(), Some("manual hold"));

    assert_eq!(dry.pending_verification_locks.len(), 5);
    assert!(dry
        .pending_verification_locks
        .iter()
        .all(|lock| lock.requires_instance_verification && lock.lock_key.starts_with("uu:")));
    assert!(dry
        .pending_verification_locks
        .iter()
        .any(|lock| lock.lock_key == "uu:5900566"));
    assert!(!dry.pending_verification_locks.iter().any(|lock| lock.lock_key == "uu:999"));
    assert_eq!(dry.historical_selections.len(), 1);
    assert_eq!(
        dry.historical_selections[0].target_id,
        "pve:pve-lab:103"
    );

    let json = serde_json::to_string(&dry).expect("serialize dry run");
    let debug_dry = format!("{dry:?}");
    let debug_sources = format!("{sources:?}");
    for haystack in [&json, &debug_dry, &debug_sources] {
        for forbidden in [
            "password",
            "vncPassword",
            "accessToken",
            "seatRef",
            "human_composer",
            "5194",
            "tok-abc-987",
            "secret-seat-title",
            "pve-secret-000",
            "KIKI_PVE_TICKET",
        ] {
            assert!(
                !haystack.contains(forbidden),
                "sensitive or non-desktop material `{forbidden}` leaked: {haystack}"
            );
        }
    }

    let catalog = dry.to_existing_catalog();
    let rerun = sources.dry_run(&catalog);
    assert!(rerun.added.is_empty(), "rerun added: {:?}", rerun.added);
    assert!(rerun.conflicts.is_empty(), "rerun conflicts: {:?}", rerun.conflicts);
    assert!(rerun.merged.is_empty(), "rerun merged: {:?}", rerun.merged);
    assert!(rerun.is_zero_delta());
    assert_eq!(rerun.pending_verification_locks.len(), 5);
    assert_eq!(rerun.historical_selections.len(), 1);
    assert_eq!(
        rerun
            .skipped
            .iter()
            .filter(|item| item.reason == "already_present")
            .count(),
        8
    );
}

// ---------------------------------------------------------------------------
// R2 review regressions: V1, V2, V3, V4 window fields, M1
// ---------------------------------------------------------------------------

fn joined_argv_text(captured: &str) -> String {
    captured.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn capture_control_argv_for_context(
    temp: &Path,
    tag: &str,
    ctx: &V42GlobalOptions,
) -> String {
    let log_name = format!("argv_control_{tag}.log");
    let body = if cfg!(windows) {
        format!(
            "@echo off\r\n>\"%~dp0{log_name}\" echo %*\r\necho {{\"event\":\"status\",\"control\":true}}\r\n:loop\r\nset /p LINE=\r\nif errorlevel 1 goto :eof\r\necho %LINE%| findstr /C:\"close\" >nul\r\nif not errorlevel 1 goto :eof\r\ngoto :loop\r\n"
        )
    } else {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/{log_name}\"\nprintf '%s\\n' '{{\"event\":\"status\",\"control\":true}}'\nwhile IFS= read -r line; do\n  case \"$line\" in *close*) exit 0;; esac\ndone\n"
        )
    };
    let script = write_shell_script(temp, &format!("v42-control-{tag}"), &body);
    let info = test_v42_info(&script);
    let mut config = V42ControlConfig::new("m1-mbp");
    config.context = ctx.clone();
    let session = V42ControlSession::connect(&info, &config)
        .await
        .expect("control connect through mock wrapper");
    let captured = poll_file_text(&temp.join(&log_name), Duration::from_secs(3)).await;
    session.disconnect().await.expect("control disconnect");
    captured
}

async fn capture_stream_argv_for_context(
    temp: &Path,
    tag: &str,
    ctx: &V42GlobalOptions,
) -> String {
    let log_name = format!("argv_stream_{tag}.log");
    let body = if cfg!(windows) {
        format!("@echo off\r\n>\"%~dp0{log_name}\" echo %*\r\n")
    } else {
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/{log_name}\"\n")
    };
    let script = write_shell_script(temp, &format!("v42-stream-{tag}"), &body);
    let info = test_v42_info(&script);
    let mut config = V42StreamConfig::new("m1-mbp");
    config.context = ctx.clone();
    let mut stream = V42DesktopStream::spawn(&info, &config)
        .await
        .expect("stream spawn through mock wrapper");
    let captured = poll_file_text(&temp.join(&log_name), Duration::from_secs(3)).await;
    stream.disconnect().await;
    captured
}

#[tokio::test]
async fn v1_effective_context_includes_data_dir_and_env_overrides() {
    let fake_env = |key: &str| -> Option<String> {
        match key {
            "V42_PROFILE" => Some("work".to_owned()),
            "V42_DATA_DIR" => Some("/tmp/root-a".to_owned()),
            _ => None,
        }
    };

    // (a) Unset fields inherit V42_PROFILE/V42_DATA_DIR into canonical key, input
    // domain, discovery record, list argv, and both spawned child argvs.
    let inherited = V42GlobalOptions::default().resolve_effective_with_env(fake_env);
    assert_eq!(inherited.profile.as_deref(), Some("work"));
    assert_eq!(inherited.data_dir.as_deref(), Some("/tmp/root-a"));
    let inherited_ns = "profile:work|data_dir:/tmp/root-a";
    assert_eq!(inherited.namespace_key(), inherited_ns);
    let inherited_target_id = format!("v42:{inherited_ns}/m1-mbp:desktop");
    assert_eq!(inherited.target_id("m1-mbp"), inherited_target_id);
    assert_eq!(
        inherited.input_domain("m1-mbp").0,
        format!("remote:{inherited_target_id}")
    );
    assert_eq!(
        inherited.canonical_target_key("m1-mbp"),
        RemoteTargetKey::V42Desktop {
            namespace: inherited_ns.to_owned(),
            computer_id: "m1-mbp".to_owned(),
        }
    );
    let list_argv = build_list_computers_args(&inherited);
    let resources_argv = build_resources_args(&inherited);
    for argv in [&list_argv, &resources_argv] {
        assert!(
            argv.windows(2).any(|w| w[0] == "--profile" && w[1] == "work"),
            "{argv:?}"
        );
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "--data-dir" && w[1] == "/tmp/root-a"),
            "{argv:?}"
        );
    }
    let records = parse_computer_list_json_with_context(
        r#"{"ok":true,"data":{"computers":[{"id":"m1-mbp","name":"mbp","online":true,"featureset":["desktop.v1"]}]}}"#,
        &inherited,
    )
    .expect("parse discovery with inherited context");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].context.profile.as_deref(), Some("work"));
    assert_eq!(records[0].context.data_dir.as_deref(), Some("/tmp/root-a"));
    assert_eq!(records[0].namespace_key(), inherited_ns);
    assert_eq!(records[0].target_id(), inherited_target_id);
    assert_eq!(records[0].input_domain(), inherited.input_domain("m1-mbp"));

    let temp = tempfile::tempdir().expect("tempdir");
    let captured_control =
        capture_control_argv_for_context(temp.path(), "inherited", &inherited).await;
    let captured_stream =
        capture_stream_argv_for_context(temp.path(), "inherited", &inherited).await;
    for captured in [&captured_control, &captured_stream] {
        let joined = joined_argv_text(captured);
        assert!(
            joined.contains("--profile work"),
            "missing inherited --profile work: {joined}"
        );
        assert!(
            joined.contains("--data-dir /tmp/root-a"),
            "missing inherited --data-dir /tmp/root-a: {joined}"
        );
    }

    // (b) Explicit --profile default overrides inherited V42_PROFILE and yields a
    // distinct key while argv explicitly carries `--profile default`.
    let explicit_default = V42GlobalOptions::default()
        .with_profile("default")
        .resolve_effective_with_env(fake_env);
    assert_eq!(explicit_default.profile.as_deref(), Some("default"));
    assert_eq!(explicit_default.data_dir.as_deref(), Some("/tmp/root-a"));
    let default_ns = explicit_default.namespace_key();
    assert_eq!(default_ns, "data_dir:/tmp/root-a");
    assert_ne!(
        default_ns, inherited_ns,
        "explicit default must not collide with env-inherited profile:work"
    );
    let default_target_id = explicit_default.target_id("m1-mbp");
    assert_ne!(default_target_id, inherited_target_id);
    let default_args = explicit_default.to_cli_args();
    assert!(
        default_args
            .windows(2)
            .any(|w| w[0] == "--profile" && w[1] == "default"),
        "{default_args:?}"
    );
    assert!(
        default_args
            .windows(2)
            .any(|w| w[0] == "--data-dir" && w[1] == "/tmp/root-a"),
        "{default_args:?}"
    );
    let captured_default_control =
        capture_control_argv_for_context(temp.path(), "default", &explicit_default).await;
    let captured_default_stream =
        capture_stream_argv_for_context(temp.path(), "default", &explicit_default).await;
    for captured in [&captured_default_control, &captured_default_stream] {
        let joined = joined_argv_text(captured);
        assert!(
            joined.contains("--profile default"),
            "explicit --profile default missing: {joined}"
        );
    }

    // (c) Two distinct --data-dir roots produce distinct namespace keys and input
    // domains, and both child argvs carry their own exact --data-dir.
    let root_a = V42GlobalOptions::default()
        .with_data_dir("/tmp/root-a")
        .resolve_effective_with_env(fake_env);
    let root_b = V42GlobalOptions::default()
        .with_data_dir("/tmp/root-b")
        .resolve_effective_with_env(fake_env);
    assert_eq!(root_a.namespace_key(), inherited_ns);
    assert_eq!(root_b.namespace_key(), "profile:work|data_dir:/tmp/root-b");
    assert_ne!(root_a.namespace_key(), root_b.namespace_key());
    assert_ne!(
        root_a.input_domain("m1-mbp"),
        root_b.input_domain("m1-mbp")
    );
    let control_a = capture_control_argv_for_context(temp.path(), "root-a", &root_a).await;
    let stream_a = capture_stream_argv_for_context(temp.path(), "root-a-stream", &root_a).await;
    let control_b = capture_control_argv_for_context(temp.path(), "root-b", &root_b).await;
    let stream_b = capture_stream_argv_for_context(temp.path(), "root-b-stream", &root_b).await;
    for captured in [&control_a, &stream_a] {
        let joined = joined_argv_text(captured);
        assert!(joined.contains("--data-dir /tmp/root-a"), "{joined}");
        assert!(!joined.contains("/tmp/root-b"), "{joined}");
    }
    for captured in [&control_b, &stream_b] {
        let joined = joined_argv_text(captured);
        assert!(joined.contains("--data-dir /tmp/root-b"), "{joined}");
        assert!(!joined.contains("/tmp/root-a"), "{joined}");
    }
}

#[tokio::test]
async fn v2_post_write_desktop_session_ended_wire_error_returns_unknown_delivery() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let peer = tokio::spawn(async move {
        server_write
            .write_all(b"{\"event\":\"status\",\"control\":true}\n")
            .await
            .expect("startup status");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.expect("read click line");
        assert!(read > 0, "peer must receive the click request");
        let request: Value = serde_json::from_str(line.trim()).expect("click json");
        assert_eq!(request.get("op").and_then(Value::as_str), Some("click"));
        assert_eq!(request.get("x").and_then(Value::as_f64), Some(42.0));
        assert_eq!(request.get("y").and_then(Value::as_f64), Some(45.0));
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        // Official `desktop_cmd.rs:1369-1379`: write the failed reply line first,
        // then exit / close the pipe because the remote desktop session ended.
        let reply = json!({
            "id": id,
            "ok": false,
            "error": {
                "code": "desktop_session_ended",
                "message": "the remote desktop session ended unexpectedly"
            }
        });
        server_write
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .expect("write desktop_session_ended reply");
        server_write.flush().await.expect("flush reply");
        drop(server_write);
        drop(reader);
    });

    let session =
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake");
    let err = session
        .click(42.0, 45.0)
        .await
        .expect_err("post-write desktop_session_ended must not be treated as not dispatched");
    assert!(
        err.is_unknown_delivery(),
        "expected UnknownDelivery, got {err:?}"
    );
    assert!(
        !err.is_not_dispatched(),
        "post-write session end must suppress replay: {err:?}"
    );
    assert!(
        matches!(
            err,
            RemoteDriverError::UnknownDelivery {
                completed_steps: 1,
                replay_suppressed: true,
                ..
            }
        ),
        "got {err:?}"
    );
    peer.await.expect("peer task");

    // Symmetric read-only contrast: a non-side-effect op receiving the same
    // wire error keeps its exact `TargetStopped` classification.
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (server_read, mut server_write) = tokio::io::split(server);
    let peer = tokio::spawn(async move {
        server_write
            .write_all(b"{\"event\":\"status\",\"control\":true}\n")
            .await
            .expect("startup status");
        server_write.flush().await.expect("flush status");
        let mut reader = BufReader::new(server_read);
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.expect("read status line");
        assert!(read > 0);
        let request: Value = serde_json::from_str(line.trim()).expect("status json");
        assert_eq!(request.get("op").and_then(Value::as_str), Some("status"));
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let reply = json!({
            "id": id,
            "ok": false,
            "error": {
                "code": "desktop_session_ended",
                "message": "the remote desktop session ended unexpectedly"
            }
        });
        server_write
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .expect("write status error reply");
        server_write.flush().await.expect("flush reply");
        let mut rest = String::new();
        while reader.read_line(&mut rest).await.unwrap_or(0) > 0 {
            rest.clear();
        }
    });
    let session =
        V42ControlSession::from_stdio("m1-mbp", "v42:m1-mbp:desktop", client_read, client_write)
            .await
            .expect("handshake");
    let status_err = session.status().await.expect_err("read-only session ended error");
    assert!(
        matches!(status_err, RemoteDriverError::TargetStopped { .. }),
        "read-only op keeps TargetStopped: {status_err:?}"
    );
    assert!(status_err.is_not_dispatched());
    assert!(!status_err.is_unknown_delivery());
    session.disconnect().await.expect("disconnect");
    peer.await.expect("peer task");
}

#[tokio::test]
async fn v3_stream_and_control_redact_bearer_and_compound_tokens() {
    const SENTINELS: [&str; 4] = ["PROBE777", "PROBE888", "PROBE999", "PROBE666"];
    let leaky_json = r#"{"ok":false,"error":{"code":"upstream_error","message":"401 Authorization: Bearer PROBE777; 500 access_token=PROBE888; refresh_token=PROBE999; api_key=PROBE666"}}"#;

    // Stream stderr parser: upstream 401/500 JSON error must redact every form.
    let mut status = V42StreamStatus::default();
    apply_stream_stderr_event(leaky_json, &mut status, None);
    let closed = status.closed_reason.clone().expect("stream error closed_reason");
    assert!(
        closed.contains("[REDACTED]"),
        "stream closed_reason must keep redaction marker: {closed}"
    );
    for sentinel in SENTINELS {
        assert!(
            !closed.contains(sentinel),
            "stream closed_reason leaked {sentinel}: {closed}"
        );
    }

    // Actual stream child stderr drain: tail + status closed_reason stay redacted.
    let temp = tempfile::tempdir().expect("tempdir");
    let stream_body = if cfg!(windows) {
        "@echo off\r\n>&2 echo {\"ok\":false,\"error\":{\"code\":\"upstream_error\",\"message\":\"401 Authorization: Bearer PROBE777; 500 access_token=PROBE888; refresh_token=PROBE999; api_key=PROBE666\"}}\r\nexit /b 1\r\n".to_owned()
    } else {
        "#!/bin/sh\nprintf '%s\\n' '{\"ok\":false,\"error\":{\"code\":\"upstream_error\",\"message\":\"401 Authorization: Bearer PROBE777; 500 access_token=PROBE888; refresh_token=PROBE999; api_key=PROBE666\"}}' >&2\nexit 1\n".to_owned()
    };
    let stream_script = write_shell_script(temp.path(), "v42-stream-leak", &stream_body);
    let stream_info = test_v42_info(&stream_script);
    let mut stream = V42DesktopStream::spawn(&stream_info, &V42StreamConfig::new("m1-mbp"))
        .await
        .expect("spawn stream leak mock");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let stream_closed = loop {
        let current = stream.status().await;
        if let Some(reason) = current.closed_reason.clone() {
            break reason;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for stream error event");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let stream_tail = stream.stderr_tail().await;
    for surface in [&stream_closed, &stream_tail] {
        assert!(
            surface.contains("[REDACTED]"),
            "stream diagnostic missing redaction marker: {surface}"
        );
        for sentinel in SENTINELS {
            assert!(
                !surface.contains(sentinel),
                "stream diagnostic leaked {sentinel}: {surface}"
            );
        }
    }
    stream.disconnect().await;

    // Control child process: error reply, stderr tail, closed reason/code and all
    // public diagnostic accessors must redact Authorization: Bearer and compound tokens.
    let control_body = if cfg!(windows) {
        "@echo off\r\necho {\"event\":\"status\",\"control\":true}\r\n>&2 echo 401 Authorization: Bearer PROBE777\r\n>&2 echo 500 access_token=PROBE888 refresh_token=PROBE999 api_key=PROBE666\r\nset /p LINE=\r\necho {\"id\":1,\"ok\":false,\"error\":{\"code\":\"upstream_error\",\"message\":\"401 Authorization: Bearer PROBE777; 500 access_token=PROBE888; refresh_token=PROBE999; api_key=PROBE666\"}}\r\nping -n 3 127.0.0.1 >nul\r\nexit /b 1\r\n".to_owned()
    } else {
        "#!/bin/sh\nprintf '%s\\n' '{\"event\":\"status\",\"control\":true}'\nprintf '%s\\n' '401 Authorization: Bearer PROBE777' >&2\nprintf '%s\\n' '500 access_token=PROBE888 refresh_token=PROBE999 api_key=PROBE666' >&2\nIFS= read -r line\nprintf '%s\\n' '{\"id\":1,\"ok\":false,\"error\":{\"code\":\"upstream_error\",\"message\":\"401 Authorization: Bearer PROBE777; 500 access_token=PROBE888; refresh_token=PROBE999; api_key=PROBE666\"}}'\nsleep 1\nexit 1\n".to_owned()
    };
    let control_script = write_shell_script(temp.path(), "v42-control-leak", &control_body);
    let control_info = test_v42_info(&control_script);
    let session = V42ControlSession::connect(&control_info, &V42ControlConfig::new("m1-mbp"))
        .await
        .expect("connect control leak mock");
    let err = session
        .click(1.0, 2.0)
        .await
        .expect_err("upstream error reply must surface as an error");
    let err_rendered = format!("{err} {err:?}");
    assert!(
        err_rendered.contains("[REDACTED]"),
        "control error missing redaction marker: {err_rendered}"
    );
    let tail_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let control_tail = loop {
        let current = session.stderr_tail().await;
        if !current.trim().is_empty() {
            break current;
        }
        if tokio::time::Instant::now() >= tail_deadline {
            panic!("timed out waiting for control stderr tail");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let close_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let closed_reason = loop {
        if let Some(reason) = session.closed_reason().await {
            break reason;
        }
        if tokio::time::Instant::now() >= close_deadline {
            panic!("timed out waiting for control session close");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let closed_code = session.closed_code().await.unwrap_or_default();
    let last_status = format!("{:?}", session.last_status().await);
    let last_clipboard = format!("{:?}", session.last_clipboard().await);
    for surface in [&control_tail, &closed_reason] {
        assert!(
            surface.contains("[REDACTED]"),
            "control diagnostic missing redaction marker: {surface}"
        );
    }
    for surface in [
        err_rendered,
        control_tail,
        closed_reason,
        closed_code,
        last_status,
        last_clipboard,
    ] {
        for sentinel in SENTINELS {
            assert!(
                !surface.contains(sentinel),
                "control diagnostic surface leaked {sentinel}: {surface}"
            );
        }
    }
}

#[test]
fn v4_stream_window_projects_all_nine_official_fields() {
    let mut status = V42StreamStatus::default();
    let official_style = r#"{"event":"window","window":{"id":77,"title":"Editor","app_name":"Code","bundle_id":"com.microsoft.VSCode","display_id":2,"capture":{"x":-10,"y":20,"width":800,"height":600},"scale_percent":200,"width":1600,"height":1200}}"#;
    apply_stream_stderr_event(official_style, &mut status, Some(77));
    let window = status.window.clone().expect("window event recorded");
    assert_eq!(window.id, Some(77));
    assert_eq!(window.title.as_deref(), Some("Editor"));
    assert_eq!(window.app_name.as_deref(), Some("Code"));
    assert_eq!(window.bundle_id.as_deref(), Some("com.microsoft.VSCode"));
    assert_eq!(window.display_id, Some(2));
    assert_eq!(
        window.capture,
        Some(V42StreamCaptureRect {
            x: -10,
            y: 20,
            width: 800,
            height: 600,
        })
    );
    assert_eq!(window.scale_percent, Some(200));
    assert_eq!(window.width, Some(1600));
    assert_eq!(window.height, Some(1200));
    assert!(!status.geometry_invalidated);
    assert!(status.closed_reason.is_none());

    // Missing optional fields stay None (no invented defaults).
    let mut partial = V42StreamStatus::default();
    apply_stream_stderr_event(
        r#"{"event":"window","window":{"id":77,"title":"Editor","display_id":2,"width":800,"height":600}}"#,
        &mut partial,
        None,
    );
    let window = partial.window.clone().expect("partial window recorded");
    assert_eq!(window.bundle_id, None);
    assert_eq!(window.capture, None);
    assert_eq!(window.scale_percent, None);
}

#[test]
fn m1_v42_active_without_holder_but_controlled_by_agent_is_still_human() {
    let sources = MigrationSources::from_json(
        None,
        None,
        None,
        Some(
            r#"{
            "desktops": {
                "zz": {"computerId":"zz","pinned":true,"takeoverActive":true},
                "aa": {"computerId":"aa","pinned":true,"takeoverActive":true},
                "cc": {"computerId":"cc","pinned":true,"takeoverActive":true},
                "dd": {"computerId":"dd","pinned":true,"takeoverActive":true}
            },
            "takeovers": {
                "desktop:zz": {"active":true,"controlledBy":"agent"},
                "desktop:aa": {"active":true,"holder":"agent"},
                "desktop:cc": {"active":true,"holder":"Agent"},
                "desktop:dd": {"active":true,"controlledBy":"agent","holder":"human"}
            }
        }"#,
        ),
    );
    let dry = sources.dry_run(&ExistingTargetCatalog::new());
    assert_eq!(dry.added.len(), 4);
    assert!(dry.conflicts.is_empty());
    let find = |id: &str| {
        dry.added
            .iter()
            .find(|record| record.target_id == format!("v42:{id}:desktop"))
            .unwrap_or_else(|| panic!("missing desktop {id}"))
    };
    assert_eq!(
        find("zz").control_holder,
        ControlHolder::Human,
        "missing holder with legacy controlledBy:agent must match lease-store.mjs:372 (Human)"
    );
    assert_eq!(
        find("aa").control_holder,
        ControlHolder::Agent,
        "exact holder === 'agent' is Agent"
    );
    assert_eq!(
        find("cc").control_holder,
        ControlHolder::Human,
        "holder match is exact case ('Agent' is not 'agent')"
    );
    assert_eq!(
        find("dd").control_holder,
        ControlHolder::Human,
        "explicit holder:'human' wins over legacy controlledBy:'agent'"
    );
    assert!(dry
        .added
        .iter()
        .all(|record| record.connection_phase == ConnectionPhase::Detached));
}

#[tokio::test]
async fn v3_json_message_leading_credential_redacted_in_stderr_tail_and_bye_code() {
    const SENTINELS: [&str; 5] = ["PROBE771", "PROBE772", "PROBE773", "PROBE774", "PROBE775"];
    let temp = tempfile::tempdir().expect("tempdir");

    // 1) V42DesktopStream: JSON stderr lines whose `message` starts directly at
    //    byte 0 with `access_token=` / `refresh_token=` / `api_key=` (no leading
    //    space) must leave zero plaintext sentinels in `stderr_tail()` and `closed_reason`.
    let stream_body = if cfg!(windows) {
        concat!(
            "@echo off\r\n",
            ">&2 echo {\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"access_token=PROBE771\"}}\r\n",
            ">&2 echo {\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"refresh_token=PROBE772\"}}\r\n",
            ">&2 echo {\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"api_key=PROBE773\"}}\r\n",
            "exit /b 1\r\n"
        )
        .to_owned()
    } else {
        concat!(
            "#!/bin/sh\n",
            "printf '%s\\n' '{\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"access_token=PROBE771\"}}' >&2\n",
            "printf '%s\\n' '{\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"refresh_token=PROBE772\"}}' >&2\n",
            "printf '%s\\n' '{\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"api_key=PROBE773\"}}' >&2\n",
            "exit 1\n"
        )
        .to_owned()
    };
    let stream_script = write_shell_script(temp.path(), "v42-stream-leading-cred", &stream_body);
    let stream_info = test_v42_info(&stream_script);
    let mut stream = V42DesktopStream::spawn(&stream_info, &V42StreamConfig::new("m1-mbp"))
        .await
        .expect("spawn stream");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let stream_tail = loop {
        let tail = stream.stderr_tail().await;
        if tail.lines().count() >= 3 {
            break tail;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for 3 stream stderr lines, got: {tail:?}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let stream_closed = stream.status().await.closed_reason.unwrap_or_default();
    assert!(
        stream_tail.contains("[REDACTED]"),
        "stream stderr_tail must contain redaction marker: {stream_tail}"
    );
    for surface in [&stream_tail, &stream_closed] {
        for sentinel in SENTINELS {
            assert!(
                !surface.contains(sentinel),
                "stream diagnostic leaked {sentinel}: {surface}"
            );
        }
    }
    stream.disconnect().await;

    // 2) V42ControlSession: JSON stderr lines with leading-word credentials AND
    //    an explicit `bye` event carrying credentials in BOTH `code` and `message`
    //    must redact `stderr_tail()`, `closed_code()`, and `closed_reason()`.
    let control_body = if cfg!(windows) {
        concat!(
            "@echo off\r\n",
            "echo {\"event\":\"status\",\"control\":true}\r\n",
            ">&2 echo {\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"access_token=PROBE771\"}}\r\n",
            ">&2 echo {\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"refresh_token=PROBE772\"}}\r\n",
            ">&2 echo {\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"api_key=PROBE773\"}}\r\n",
            "echo {\"event\":\"bye\",\"code\":\"access_token=PROBE774\",\"message\":\"401 Authorization: Bearer PROBE775\"}\r\n",
            "ping -n 2 127.0.0.1 >nul\r\n",
            "exit /b 0\r\n"
        )
        .to_owned()
    } else {
        concat!(
            "#!/bin/sh\n",
            "printf '%s\\n' '{\"event\":\"status\",\"control\":true}'\n",
            "printf '%s\\n' '{\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"access_token=PROBE771\"}}' >&2\n",
            "printf '%s\\n' '{\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"refresh_token=PROBE772\"}}' >&2\n",
            "printf '%s\\n' '{\"ok\":false,\"error\":{\"code\":\"failed\",\"message\":\"api_key=PROBE773\"}}' >&2\n",
            "printf '%s\\n' '{\"event\":\"bye\",\"code\":\"access_token=PROBE774\",\"message\":\"401 Authorization: Bearer PROBE775\"}'\n",
            "sleep 1\n",
            "exit 0\n"
        )
        .to_owned()
    };
    let control_script = write_shell_script(temp.path(), "v42-control-leading-cred", &control_body);
    let control_info = test_v42_info(&control_script);
    let session = V42ControlSession::connect(&control_info, &V42ControlConfig::new("m1-mbp"))
        .await
        .expect("connect control");
    let close_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let (closed_code, closed_reason, control_tail) = loop {
        let code = session.closed_code().await;
        let reason = session.closed_reason().await;
        let tail = session.stderr_tail().await;
        if let (Some(c), Some(r)) = (code, reason)
            && tail.lines().count() >= 3
        {
            break (c, r, tail);
        }
        if tokio::time::Instant::now() >= close_deadline {
            panic!(
                "timed out waiting for control bye + stderr_tail: code={:?} reason={:?} tail={:?}",
                session.closed_code().await,
                session.closed_reason().await,
                session.stderr_tail().await
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(
        closed_code.contains("[REDACTED]"),
        "closed_code must redact sentinel in bye.code: {closed_code}"
    );
    assert!(
        closed_reason.contains("[REDACTED]"),
        "closed_reason must redact sentinel in bye.message: {closed_reason}"
    );
    assert!(
        control_tail.contains("[REDACTED]"),
        "control stderr_tail must redact leading JSON message credentials: {control_tail}"
    );
    for surface in [&closed_code, &closed_reason, &control_tail] {
        for sentinel in SENTINELS {
            assert!(
                !surface.contains(sentinel),
                "control diagnostic leaked {sentinel}: {surface}"
            );
        }
    }
}
