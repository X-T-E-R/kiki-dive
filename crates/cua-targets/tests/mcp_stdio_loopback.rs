//! Real OS child-process loopback integration test for the `rmcp`-backed stdio
//! MCP client.
//!
//! Runs in three modes:
//! - When `CUA_TARGETS_GRANDCHILD_SLEEP=1`, sleeps silently until terminated by
//!   the parent Win32 Job Object.
//! - When `CUA_TARGETS_STDIO_MCP_SERVER=1`, acts as a real newline-delimited
//!   JSON-RPC 2.0 stdio MCP server on stdin/stdout and spawns a sleeper
//!   grandchild to prove Win32 Job Object process-tree cleanup on disconnect.
//! - Otherwise (normal `cargo test` invocation), spawns itself as the real
//!   stdio MCP server child process and verifies `rmcp` handshake, paginated
//!   `tools/list`, default-off & empty-allowlist refusal, dynamic tool
//!   non-auto-authorization, `ConnectedPendingAuth -> OnlineControllable`
//!   honest state transition, canonical declaration `properties.title`/`enum`
//!   preservation, `isError=true` error propagation, disconnect revocation, and
//!   real OS termination of both child and grandchild PIDs.

use std::io::{BufRead, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_targets::{
    McpClient, McpClientRegistry, McpConnectionPool, McpConnectionState, McpPoolRequest,
    McpRuntimeSecrets, McpServerConfig, McpServerStatus, McpToolNoticeKind, SecretValue,
    TargetDeviceState, TargetToolRunner,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn main() {
    if std::env::var_os("CUA_TARGETS_GRANDCHILD_SLEEP").is_some() {
        std::thread::sleep(Duration::from_secs(300));
        return;
    }
    if std::env::var_os("CUA_TARGETS_STDIO_MCP_SERVER").is_some() {
        run_stdio_mcp_server();
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    rt.block_on(run_stdio_loopback_tests());
    rt.block_on(run_pool_tests());
    println!("mcp_stdio_loopback: all assertions passed");
}

fn run_stdio_mcp_server() {
    let call_log_path = std::env::var("CUA_TARGETS_CALL_LOG").ok();
    let grandchild_pid_file = std::env::var("CUA_TARGETS_GRANDCHILD_PID_FILE").ok();

    let _grandchild = if let Some(pid_path) = grandchild_pid_file {
        let exe = std::env::current_exe().expect("current_exe");
        let child = std::process::Command::new(exe)
            .env("CUA_TARGETS_GRANDCHILD_SLEEP", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn grandchild sleeper");
        std::fs::write(&pid_path, child.id().to_string()).expect("write grandchild pid");
        Some(child)
    } else {
        None
    };

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    let mut list_round: u32 = 0;

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let Some(id) = req.get("id").cloned() else {
            continue;
        };

        let response = match method {
            "initialize" => {
                let requested_version = req
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2025-03-26");
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": requested_version,
                        "capabilities": { "tools": { "listChanged": true } },
                        "serverInfo": { "name": "loopback-stdio-mcp", "version": "1.2.3" }
                    }
                })
            }
            "tools/list" => {
                let cursor = req.pointer("/params/cursor").and_then(Value::as_str);
                if cursor.is_none() {
                    list_round += 1;
                }
                if std::env::var_os("CUA_TARGETS_ODD_TOOLS").is_some() {
                    let schema = json!({ "type": "object", "properties": {} });
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": [
                            { "name": "plain", "description": "ok", "inputSchema": schema },
                            { "name": "wordy", "description": "说明".repeat(900), "inputSchema": schema },
                            { "name": "n".repeat(90), "description": "long name", "inputSchema": schema },
                            { "name": "bad_schema", "description": "x", "inputSchema": { "type": "array" } }
                        ] }
                    })
                } else if cursor == Some("page2") {
                    let mut page2_tools = vec![json!({
                        "name": "danger_wipe",
                        "description": "Destructive tool that must remain blocked unless whitelisted.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {},
                            "additionalProperties": false
                        }
                    })];
                    if list_round >= 2 {
                        page2_tools.push(json!({
                            "name": "injected_dynamic_tool",
                            "description": "Dynamically added by server after initial connection.",
                            "inputSchema": {
                                "type": "object",
                                "properties": {},
                                "additionalProperties": false
                            }
                        }));
                    }
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": page2_tools }
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "echo_note",
                                "description": "Echo a note with a title and mode.",
                                "inputSchema": {
                                    "type": "object",
                                    "title": "EchoNoteParams",
                                    "properties": {
                                        "title": {
                                            "type": "string",
                                            "title": "Note Title",
                                            "description": "Note heading."
                                        },
                                        "enum": {
                                            "type": "string",
                                            "enum": ["plain", "markdown"],
                                            "default": "plain",
                                            "description": "Formatting mode."
                                        }
                                    },
                                    "required": ["title"],
                                    "additionalProperties": false
                                },
                                "annotations": { "readOnlyHint": true }
                            }],
                            "nextCursor": "page2"
                        }
                    })
                }
            }
            "tools/call" => {
                let params = req.get("params").cloned().unwrap_or(Value::Null);
                let tool_name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if let Some(ref path) = call_log_path {
                    let mut file = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .expect("open call log");
                    writeln!(file, "{tool_name}").expect("write call log");
                }
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                if args.get("title").and_then(Value::as_str) == Some("TRIGGER_ERROR") {
                    let leaked = std::env::var("CUA_TARGETS_SECRET_MARKER")
                        .unwrap_or_else(|_| "missing".to_owned());
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": true,
                            "content": [{
                                "type": "text",
                                "text": format!("upstream simulated tool failure (env={leaked})")
                            }]
                        }
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": format!("echo:{}:{}", tool_name, args.get("title").and_then(Value::as_str).unwrap_or(""))
                            }],
                            "structuredContent": { "echoed": args }
                        }
                    })
                }
            }
            other => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {other}") }
            }),
        };

        let wire = serde_json::to_string(&response).expect("encode response");
        if writeln!(stdout, "{wire}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: Querying exit status of a spawned test child PID with minimal rights.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        let _ = CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE as u32
    }
}

#[cfg(not(windows))]
fn is_pid_alive(pid: u32) -> bool {
    // macOS has no `/proc`.
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

async fn run_stdio_loopback_tests() {
    let dir = tempfile::tempdir().expect("tempdir");
    let call_log = dir.path().join("stdio_calls.log");
    let grandchild_pid_file = dir.path().join("grandchild.pid");
    let exe = std::env::current_exe().expect("current_exe");

    let cfg = McpServerConfig::new_stdio(
        "local_stdio",
        "Loopback Stdio MCP",
        exe.to_string_lossy(),
        vec![],
    );
    assert!(cfg.enabled, "default MCP config is enabled");
    assert!(
        cfg.allowed_tools.is_empty(),
        "default allowed_tools is empty (allows all tools on this server)"
    );

    // Persisted config contains zero runtime secret values.
    let cfg_json = serde_json::to_string(&cfg).expect("serialize config");
    assert!(!cfg_json.contains("CUA_TARGETS_STDIO_MCP_SERVER"));

    let secret_marker = "secret-marker-r2-iserror-999";
    let secrets = McpRuntimeSecrets::default()
        .with_env("CUA_TARGETS_STDIO_MCP_SERVER", SecretValue::new("1"))
        .with_env(
            "CUA_TARGETS_SECRET_MARKER",
            SecretValue::new(secret_marker),
        )
        .with_env(
            "CUA_TARGETS_CALL_LOG",
            SecretValue::new(call_log.to_string_lossy().into_owned()),
        )
        .with_env(
            "CUA_TARGETS_GRANDCHILD_PID_FILE",
            SecretValue::new(grandchild_pid_file.to_string_lossy().into_owned()),
        );

    let client = Arc::new(McpClient::new(cfg).expect("valid mcp config"));

    // 1. Explicit disable refuses connect.
    client.set_enabled(false).await;
    assert_eq!(client.status(), McpServerStatus::Disabled);
    assert_eq!(client.inspect_device().state, TargetDeviceState::Unauthorized);
    let err_disabled = client
        .connect(&secrets, CancellationToken::new())
        .await
        .expect_err("disabled server must refuse connect");
    assert_eq!(err_disabled.code(), "mcp_server_disabled");

    // 2. Re-enable and connect via rmcp -> real initialize handshake.
    client.set_enabled(true).await;
    let info = client
        .connect(&secrets, CancellationToken::new())
        .await
        .expect("rmcp stdio initialize handshake");
    assert_eq!(info.name, "loopback-stdio-mcp");
    assert_eq!(info.version.as_deref(), Some("1.2.3"));
    assert_eq!(client.status(), McpServerStatus::Connected);

    let child_pid = client.child_pid().expect("stdio child pid must be tracked");
    assert!(is_pid_alive(child_pid), "stdio child should be running");

    let wait_start = Instant::now();
    while !grandchild_pid_file.exists() && wait_start.elapsed() < Duration::from_secs(3) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let grandchild_pid: u32 = std::fs::read_to_string(&grandchild_pid_file)
        .expect("read grandchild pid")
        .trim()
        .parse()
        .expect("parse grandchild pid");
    assert!(is_pid_alive(grandchild_pid), "grandchild sleeper should be alive");

    // 3. rmcp list_all_tools paginates 2 pages -> both tools immediately permitted when allowlist is empty.
    let listed = client
        .list_tools(CancellationToken::new())
        .await
        .expect("rmcp paginated tools/list");
    assert_eq!(listed.len(), 2);
    assert_eq!(client.authorized_tools().len(), 2);
    assert_eq!(client.descriptors().len(), 2);

    // 4. Setting an explicit allowlist restricts to only echo_note (0 server hits for excluded tools).
    client.set_allowed_tools(["echo_note"]);
    assert_eq!(client.authorized_tools().len(), 1);
    assert_eq!(client.descriptors().len(), 1);
    let err_excluded = client
        .call_tool("danger_wipe", json!({}), CancellationToken::new())
        .await
        .expect_err("excluded tool must be rejected locally");
    assert_eq!(err_excluded.code(), "mcp_tool_not_allowed");
    assert!(
        !call_log.exists(),
        "blocked call must never be sent to stdio server"
    );

    // Real authorized call succeeds -> state promotes to OnlineControllable!
    let ok_res = client
        .call_tool("echo_note", json!({"title": "HelloRmcp"}), CancellationToken::new())
        .await
        .expect("whitelisted echo_note succeeds");
    assert_eq!(ok_res["content"][0]["text"], "echo:echo_note:HelloRmcp");
    let verified_info = client.inspect_device();
    assert_eq!(verified_info.state, TargetDeviceState::OnlineControllable);
    assert!(verified_info.capabilities.custom_tools);

    let err_danger = client
        .call_tool("danger_wipe", json!({}), CancellationToken::new())
        .await
        .expect_err("non-whitelisted danger_wipe must be rejected");
    assert_eq!(err_danger.code(), "mcp_tool_not_allowed");

    // 5. Server dynamically adds `injected_dynamic_tool` on next tools/list -> MUST NOT auto-allow.
    let listed_v2 = client
        .list_tools(CancellationToken::new())
        .await
        .expect("second tools/list");
    assert_eq!(listed_v2.len(), 3);
    assert_eq!(
        client.authorized_tools().len(),
        1,
        "dynamically added server tool must NEVER auto-authorize"
    );
    let err_dynamic = client
        .call_tool("injected_dynamic_tool", json!({}), CancellationToken::new())
        .await
        .expect_err("dynamic tool must be rejected");
    assert_eq!(err_dynamic.code(), "mcp_tool_not_allowed");

    // 6. Canonical declaration preserves title, properties.title, and properties.enum.
    let descs = client.descriptors();
    assert_eq!(descs.len(), 1);
    let decl = descs[0].to_catalog_declaration();
    assert_eq!(decl["name"], "mcp__local_stdio__echo_note");
    assert_eq!(decl["parameters"]["title"], "EchoNoteParams");
    assert_eq!(decl["parameters"]["properties"]["title"]["title"], "Note Title");
    assert_eq!(
        decl["parameters"]["properties"]["enum"]["enum"],
        json!(["plain", "markdown"])
    );

    let routed = client
        .invoke(
            "mcp__local_stdio__echo_note",
            json!({"title": "ViaRunner"}),
            CancellationToken::new(),
        )
        .await
        .expect("TargetToolRunner invoke routes to rmcp stdio");
    assert_eq!(routed["content"][0]["text"], "echo:echo_note:ViaRunner");

    // 7. MCP isError=true propagates as Err(ExecutionFailed) AND scrubs runtime secrets
    //    from both Display and Debug output (B4-P1 regression).
    let err_tool = client
        .call_tool(
            "echo_note",
            json!({"title": "TRIGGER_ERROR"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("isError=true must return Err");
    assert_eq!(err_tool.code(), "execution_failed");
    let display_err = format!("{err_tool}");
    let debug_err = format!("{err_tool:?}");
    assert!(
        !display_err.contains(secret_marker),
        "isError Display must never leak runtime secret: {display_err}"
    );
    assert!(
        !debug_err.contains(secret_marker),
        "isError Debug must never leak runtime secret: {debug_err}"
    );
    assert!(
        display_err.contains("[REDACTED]"),
        "isError Display should preserve redacted placeholder: {display_err}"
    );

    let logged = std::fs::read_to_string(&call_log).expect("read call log");
    let lines: Vec<&str> = logged.lines().collect();
    assert_eq!(lines, vec!["echo_note", "echo_note", "echo_note"]);

    // 8. Disconnect immediately revokes tools AND terminates child + grandchild process tree.
    client.disconnect().await;
    assert_eq!(client.status(), McpServerStatus::Disconnected);
    assert_eq!(client.inspect_device().state, TargetDeviceState::Offline);
    assert!(client.descriptors().is_empty());

    let err_after_disconnect = client
        .invoke(
            "mcp__local_stdio__echo_note",
            json!({"title": "AfterDisconnect"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("call after disconnect must be immediately rejected");
    assert_eq!(err_after_disconnect.code(), "mcp_server_disconnected");

    let reap_deadline = Instant::now() + Duration::from_secs(2);
    while (is_pid_alive(child_pid) || is_pid_alive(grandchild_pid))
        && Instant::now() < reap_deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !is_pid_alive(child_pid),
        "stdio MCP child PID {child_pid} must be dead after disconnect"
    );
    #[cfg(windows)]
    assert!(
        !is_pid_alive(grandchild_pid),
        "stdio MCP grandchild PID {grandchild_pid} must be killed by Win32 Job Object on disconnect"
    );
}

fn loopback_request(id: &str, extra_env: &[(&str, &str)]) -> McpPoolRequest {
    let exe = std::env::current_exe().expect("current_exe");
    let mut secrets = McpRuntimeSecrets::default()
        .with_env("CUA_TARGETS_STDIO_MCP_SERVER", SecretValue::new("1"));
    for (name, value) in extra_env {
        secrets = secrets.with_env(*name, SecretValue::new(*value));
    }
    McpPoolRequest {
        config: McpServerConfig::new_stdio(id, "Pooled MCP", exe.to_string_lossy(), vec![]),
        secrets,
    }
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    let mut command = {
        let mut command = std::process::Command::new("taskkill");
        command.args(["/F", "/PID", &pid.to_string()]);
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = std::process::Command::new("kill");
        command.args(["-9", &pid.to_string()]);
        command
    };
    assert!(command.output().expect("run kill").status.success());
}

async fn run_pool_tests() {
    let wait = Duration::from_secs(10);
    let pool = McpConnectionPool::new();
    // An id containing the name separator must still route calls.
    let request = loopback_request("team__notes", &[]);
    assert_eq!(pool.report(&request.config).state, McpConnectionState::Idle);

    // Reused across turns while nothing changed.
    let first = pool.ensure(vec![request.clone()], wait, false).await;
    assert_eq!(first.len(), 1);
    let first_pid = first[0].child_pid().expect("child pid");
    let again = pool.ensure(vec![request.clone()], wait, false).await;
    assert_eq!(again[0].child_pid(), Some(first_pid), "same server process");
    let report = pool.report(&request.config);
    assert_eq!(report.state, McpConnectionState::Connected);
    assert_eq!((report.tool_count, report.discovered_tool_count), (2, 2));

    let registry = McpClientRegistry::new();
    registry.register(Arc::clone(&again[0])).expect("register");
    let echoed = registry
        .invoke(
            "mcp__team__notes__echo_note",
            json!({"title": "A"}),
            CancellationToken::new(),
        )
        .await
        .expect("ids with a double underscore are callable");
    assert_eq!(echoed["content"][0]["text"], "echo:echo_note:A");

    // The server dies: that is told although nobody asks, and the next call brings it
    // back instead of failing.
    let mut changes = pool.changes();
    kill_pid(first_pid);
    let gone = async {
        while pool.report(&request.config).state == McpConnectionState::Connected {
            changes.changed().await.expect("the pool is there");
        }
    };
    tokio::time::timeout(wait, gone).await.expect("told that the server is gone");
    assert_eq!(again[0].status(), McpServerStatus::Disconnected);
    assert_eq!(pool.report(&request.config).state, McpConnectionState::Failed);
    registry
        .invoke(
            "mcp__team__notes__echo_note",
            json!({"title": "B"}),
            CancellationToken::new(),
        )
        .await
        .expect("a crashed server is restarted on demand");
    let revived_pid = again[0].child_pid().expect("revived pid");
    assert_ne!(revived_pid, first_pid);

    // Changed secrets need a new process; the allowlist does not.
    let mut narrowed = request.clone();
    narrowed.config.allowed_tools = vec!["echo_note".to_owned()];
    let narrowed_clients = pool.ensure(vec![narrowed], wait, false).await;
    assert_eq!(narrowed_clients[0].child_pid(), Some(revived_pid));
    assert_eq!(narrowed_clients[0].descriptors().len(), 1);
    let rekeyed = loopback_request("team__notes", &[("CUA_TARGETS_SECRET_MARKER", "new")]);
    let rekeyed_clients = pool.ensure(vec![rekeyed], wait, false).await;
    assert_ne!(rekeyed_clients[0].child_pid(), Some(revived_pid));

    // Removing the server from the configuration cuts it off immediately.
    pool.retain(&Default::default()).await;
    assert_eq!(rekeyed_clients[0].status(), McpServerStatus::Disabled);

    // A server that cannot start says why and does not slow down the next turn.
    let mut broken = loopback_request("broken", &[]);
    broken.config = McpServerConfig::new_stdio("broken", "Broken", "no-such-mcp-server", vec![]);
    assert!(pool.ensure(vec![broken.clone()], wait, false).await.is_empty());
    let report = pool.report(&broken.config);
    assert_eq!(report.state, McpConnectionState::Failed);
    assert!(
        report.error.as_deref().is_some_and(|error| error.contains("no-such-mcp-server")),
        "{report:?}"
    );

    // Limits shorten or explain; nothing disappears silently.
    let odd = loopback_request("odd", &[("CUA_TARGETS_ODD_TOOLS", "1")]);
    let clients = pool.ensure(vec![odd.clone()], wait, false).await;
    let report = pool.report(&odd.config);
    assert_eq!((report.tool_count, report.discovered_tool_count), (3, 4), "{report:?}");
    let kinds: Vec<_> = report.notices.iter().map(|notice| notice.kind).collect();
    assert!(kinds.contains(&McpToolNoticeKind::Renamed));
    assert!(kinds.contains(&McpToolNoticeKind::DescriptionShortened));
    assert!(kinds.contains(&McpToolNoticeKind::Rejected));
    let renamed = clients[0]
        .descriptors()
        .into_iter()
        .find(|tool| tool.description == "long name")
        .expect("long name stays usable");
    assert!(renamed.name.len() <= 64);
    let called = clients[0]
        .invoke(&renamed.name, json!({}), CancellationToken::new())
        .await
        .expect("the shortened name reaches the original tool");
    assert!(
        called["content"][0]["text"].as_str().unwrap().contains(&"n".repeat(90)),
        "{called}"
    );
    pool.retain(&Default::default()).await;
}
