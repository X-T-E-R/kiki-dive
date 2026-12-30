use std::{path::PathBuf, time::Duration};

use divekit_contract::{CoreIpcRequest, CoreIpcResponse};
use kiki_dive_contract::{DeliverySeverity, RuntimeEvent, RuntimeEventPayload, RuntimeEventTopic, UserMessageWindow};
use kiki_dive_runtime::daemon::{
    CoreLocalIpcClient, DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient, RuntimeSettingsPatch,
};
use futures::StreamExt;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    time::{sleep, timeout},
};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

fn unique_pipe(label: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(format!(
            r"\\.\pipe\kikidive-b1-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ))
    }
    #[cfg(unix)]
    {
        // A socket's path has 104 bytes at most, and the temporary folder takes half.
        let unique = uuid::Uuid::new_v4().simple().to_string();
        std::env::temp_dir().join(format!("b1-{label}-{}.sock", &unique[..12]))
    }
}

#[tokio::test]
async fn b1_live_daemon_and_console_verify_l1_l2_s03_l8_and_restart_recovery() {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_kikidive"));
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cfg = root.join("app.toml");
    let lock = root.join("run");
    std::fs::create_dir_all(&lock).unwrap();

    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http.local_addr().unwrap();

    std::fs::write(
        &cfg,
        format!(
            r#"version = 1
local_only = true

[control]
execution_mode = "dry_run"

[routing]
speech = "disabled"
brain = "disabled"
decide = "disabled"
motor = "direct"
verify = "os"

[delivery]
mode = "sync_with_audio"

[delivery.tts]
backend = "openai_compatible"
profile = "offline"

[tts_profiles.offline]
endpoint = "http://{http_addr}/v1"
format = "pcm"
verified_pcm_24k_stream = true
"#
        ),
    )
    .unwrap();

    let pipe = unique_pipe("live");
    let spawn_daemon = || {
        let mut cmd = Command::new(&exe);
        cmd.current_dir(root)
            .env("RUSTCUA_LOCK_DIR", &lock)
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("NO_PROXY", "127.0.0.1")
            .arg("--config")
            .arg(&cfg)
            .arg("--ipc-endpoint")
            .arg(&pipe)
            .args(["--json", "daemon", "run", "--headless"])
            .kill_on_drop(true);
        cmd.spawn().unwrap()
    };

    let client = LocalIpcClient::new(&pipe).with_timeout(Duration::from_secs(5));
    let core = CoreLocalIpcClient::new(&pipe).with_timeout(Duration::from_secs(5));

    // --- Pass 0: live daemon + live console ---
    let mut daemon = spawn_daemon();
    let init = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(status) = daemon.try_wait().unwrap() {
                panic!("daemon exited unexpectedly: {status:?}");
            }
            if let Ok(reply) = client
                .request(IpcRequest::DeliveryWindow {
                    session_id: "r1-isolated".into(),
                })
                .await
            {
                break reply;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("daemon IPC became reachable");
    assert!(matches!(init, IpcResponse::DeliveryWindow(ref w) if w.items.is_empty()));
    assert!(root.join(".kikidive/run/delivery.sqlite3").is_file());

    // 1a. S0-2: Unbound session MUST fail closed with `not_authorized` before host binding.
    let unbound = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "r1-isolated".into(),
            task_id: "r1".into(),
            input_segment_id: "i0".into(),
            call_key: "k-unbound".into(),
            text: "unbound must fail".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap();
    assert!(
        matches!(unbound, IpcResponse::Error { ref code, .. } if code == "not_authorized"),
        "S0-2 violation: unbound session submit must return not_authorized, got {unbound:?}"
    );
    assert_eq!(
        client
            .request(IpcRequest::DeliveryBindSession {
                session_id: "r1-isolated".into(),
                channel: Some("zenpi".into()),
                is_root_session: true,
                allow_host_delivery: true,
            })
            .await
            .unwrap(),
        IpcResponse::Accepted
    );

    // 1. L2: Submit unmuted message with URL query string -> outbound HTTP POST MUST strip `?mode=r1-only`!
    let r1 = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "r1-isolated".into(),
            task_id: "r1".into(),
            input_segment_id: "i1".into(),
            call_key: "k-unmuted".into(),
            text: "R1 synthetic unmuted https://example.invalid/test?mode=r1-only".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap();
    assert!(matches!(r1, IpcResponse::DeliveryAccepted { ref id, .. } if id == "1"));

    let (mut sock, _) = timeout(Duration::from_secs(3), http.accept())
        .await
        .expect("expected outbound TTS HTTP request for unmuted message")
        .unwrap();
    let mut buf = vec![0u8; 4096];
    let n = timeout(Duration::from_secs(2), sock.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let req_text = String::from_utf8_lossy(&buf[..n]);
    assert!(
        req_text.starts_with("POST /v1/audio/speech "),
        "expected POST /v1/audio/speech, got: {req_text}"
    );
    assert!(
        !req_text.contains("r1-only") && !req_text.contains("?mode="),
        "L2 violation: outbound TTS request leaked URL query string: {req_text}"
    );
    // Reply 503 so delivery cleanly degrades protected Final to visible text.
    sock.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    drop(sock);

    // Wait briefly for protected Final #1 to become visible in daemon window.
    let win_after_1 = timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(IpcResponse::DeliveryWindow(w)) = client
                .request(IpcRequest::DeliveryWindow {
                    session_id: "r1-isolated".into(),
                })
                .await
                && !w.items.is_empty()
            {
                break w;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("protected message #1 became visible after 503 TTS failure");
    assert_eq!(win_after_1.items.len(), 1);

    // 2. S0-3 + L8: Spawn real `kikidive.exe console` process, issue read-only session token via
    //    host-guarded HTTP API, connect native WS client, verify snapshot + revocation Close + 401 reconnect!
    let mut console_cmd = Command::new(&exe);
    console_cmd
        .current_dir(root)
        .env("RUSTCUA_LOCK_DIR", &lock)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("NO_PROXY", "127.0.0.1")
        .arg("--config")
        .arg(&cfg)
        .arg("--ipc-endpoint")
        .arg(&pipe)
        .args(["--json", "console", "--port", "0"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut console_child = console_cmd.spawn().unwrap();
    let console_stdout = console_child.stdout.take().unwrap();
    let mut stdout_reader = BufReader::new(console_stdout);
    let mut json_buf = String::new();
    let announcement: serde_json::Value = timeout(Duration::from_secs(10), async {
        loop {
            let mut line = String::new();
            let read = stdout_reader.read_line(&mut line).await.unwrap();
            assert!(read > 0, "console stdout closed before JSON announcement");
            json_buf.push_str(&line);
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&json_buf) {
                break val;
            }
        }
    })
    .await
    .expect("console printed JSON announcement");

    let console_url = announcement["url"].as_str().unwrap().to_owned();
    let ws_url = announcement["runtime_ws_url"].as_str().unwrap().to_owned();
    let control_token = announcement["token"].as_str().unwrap().to_owned();

    // Give console relay_task a moment to connect to daemon and receive the cached window.
    sleep(Duration::from_millis(250)).await;

    let http_client = reqwest::Client::new();
    let issue_resp = http_client
        .post(format!("{console_url}/v1/events/runtime/sessions"))
        .header("origin", &console_url)
        .header("authorization", format!("Bearer {control_token}"))
        .json(&serde_json::json!({ "session_id": "r1-isolated", "ttl_secs": 60 }))
        .send()
        .await
        .unwrap();
    assert_eq!(issue_resp.status(), reqwest::StatusCode::OK);
    let ro_token = issue_resp.json::<serde_json::Value>().await.unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut ws_req = format!("{ws_url}?topics=user.message")
        .into_client_request()
        .unwrap();
    ws_req
        .headers_mut()
        .insert("x-dive-session-token", ro_token.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();

    // Expect live user.message frame carrying item #1 (either initial snapshot or relayed update).
    let mut saw_item_1 = false;
    for _ in 0..5 {
        let frame = timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let evt: RuntimeEvent = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(evt.topic(), RuntimeEventTopic::UserMessage);
        if let RuntimeEventPayload::UserMessage(w) = evt.payload
            && w.items.iter().any(|item| item.id() == "1")
        {
            saw_item_1 = true;
            break;
        }
    }
    assert!(saw_item_1, "console WS did not deliver relayed user.message #1");

    // Revoke session via host HTTP DELETE -> WS receives empty clear window + Close frame + 401 on reconnect!
    let revoke_resp = http_client
        .delete(format!("{console_url}/v1/events/runtime/sessions/r1-isolated"))
        .header("origin", &console_url)
        .header("authorization", format!("Bearer {control_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(revoke_resp.status(), reqwest::StatusCode::OK);

    let clear_msg = timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let clear_evt: RuntimeEvent = serde_json::from_str(clear_msg.to_text().unwrap()).unwrap();
    assert_eq!(
        clear_evt.payload,
        RuntimeEventPayload::UserMessage(UserMessageWindow { items: vec![] })
    );
    let close_msg = timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(close_msg, tokio_tungstenite::tungstenite::Message::Close(_)),
        "expected Close frame after revocation, got {close_msg:?}"
    );
    let mut stale_req = format!("{ws_url}?topics=user.message")
        .into_client_request()
        .unwrap();
    stale_req
        .headers_mut()
        .insert("x-dive-session-token", ro_token.parse().unwrap());
    let reconnect_err = tokio_tungstenite::connect_async(stale_req)
        .await
        .expect_err("revoked session token must not reconnect");
    assert!(reconnect_err.to_string().contains("401"));

    // 2b. S0-3: Issue a SECOND readonly WS token and keep console + WS live while issuing
    //     an EXTERNAL `CoreIpcRequest::Stop` (bypassing console HTTP POST /api/stop).
    //     The live WS MUST immediately receive an empty clear window + Close(4001) and reject reconnect with 401!
    let issue_resp2 = http_client
        .post(format!("{console_url}/v1/events/runtime/sessions"))
        .header("origin", &console_url)
        .header("authorization", format!("Bearer {control_token}"))
        .json(&serde_json::json!({ "session_id": "r1-isolated", "ttl_secs": 60 }))
        .send()
        .await
        .unwrap();
    assert_eq!(issue_resp2.status(), reqwest::StatusCode::OK);
    let ro_token2 = issue_resp2.json::<serde_json::Value>().await.unwrap()["session_token"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut ws_req2 = format!("{ws_url}?topics=user.message")
        .into_client_request()
        .unwrap();
    ws_req2
        .headers_mut()
        .insert("x-dive-session-token", ro_token2.parse().unwrap());
    let (mut ws2, _) = tokio_tungstenite::connect_async(ws_req2).await.unwrap();
    // Consume initial snapshot for ws2.
    let _init2 = timeout(Duration::from_secs(3), ws2.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // 3. L2: Runtime mute (`UpdateSettings { muted: Some(true) }`) stops TTS completely!
    let mute = client
        .request(IpcRequest::UpdateSettings(RuntimeSettingsPatch {
            muted: Some(true),
            ..Default::default()
        }))
        .await
        .unwrap();
    assert!(matches!(mute, IpcResponse::Settings(ref s) if s.muted));

    let r2 = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "r1-isolated".into(),
            task_id: "r1".into(),
            input_segment_id: "i2".into(),
            call_key: "k-muted".into(),
            text: "R1 muted message".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap();
    assert!(matches!(r2, IpcResponse::DeliveryAccepted { ref id, .. } if id == "2"));
    assert!(
        timeout(Duration::from_millis(500), http.accept())
            .await
            .is_err(),
        "L2 violation: muted daemon must NOT issue any TTS HTTP request"
    );

    // 4. L1 + S0-3: External `CoreIpcRequest::Stop` revokes BOTH daemon delivery authority
    //    AND the live console readonly WS session (empty window + Close 4001 + 401 reconnect)!
    let stop_resp = core.request(CoreIpcRequest::Stop).await.unwrap();
    assert!(matches!(
        stop_resp,
        CoreIpcResponse::Stopped(ref rep) if rep.cleanup_confirmed
    ));

    // Read from ws2 until we observe the empty clear window and Close(4001) pushed by external Core Stop.
    let mut saw_empty_clear = false;
    let mut saw_close_4001 = false;
    for _ in 0..8 {
        let frame = timeout(Duration::from_secs(3), ws2.next())
            .await
            .expect("external Core Stop must promptly revoke live console WS")
            .unwrap()
            .unwrap();
        match frame {
            tokio_tungstenite::tungstenite::Message::Text(txt) => {
                if let Ok(evt) = serde_json::from_str::<RuntimeEvent>(&txt)
                    && evt.payload == RuntimeEventPayload::UserMessage(UserMessageWindow { items: vec![] })
                {
                    saw_empty_clear = true;
                }
            }
            tokio_tungstenite::tungstenite::Message::Close(frame_opt) => {
                if let Some(cf) = frame_opt {
                    assert_eq!(u16::from(cf.code), 4001);
                }
                saw_close_4001 = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_empty_clear, "S0-3 violation: external Core Stop did not push empty window to WS");
    assert!(saw_close_4001, "S0-3 violation: external Core Stop did not send Close(4001) to WS");

    let mut stale_req2 = format!("{ws_url}?topics=user.message")
        .into_client_request()
        .unwrap();
    stale_req2
        .headers_mut()
        .insert("x-dive-session-token", ro_token2.parse().unwrap());
    let reconnect_err2 = tokio_tungstenite::connect_async(stale_req2)
        .await
        .expect_err("token revoked by external Core Stop must not reconnect");
    assert!(reconnect_err2.to_string().contains("401"));

    let _ = console_child.kill().await;
    let post_stop = client
        .request(IpcRequest::DeliverySubmit {
            session_id: "r1-isolated".into(),
            task_id: "r1".into(),
            input_segment_id: "i3".into(),
            call_key: "k-after-stop".into(),
            text: "R1 post stop must be rejected".into(),
            continue_work: false,
            severity: DeliverySeverity::Normal,
        })
        .await
        .unwrap();
    assert!(
        matches!(post_stop, IpcResponse::Error { ref code, .. } if code == "closed"),
        "L1 violation: expected closed after Core Stop, got {post_stop:?}"
    );
    assert!(
        timeout(Duration::from_millis(400), http.accept())
            .await
            .is_err(),
        "L1 violation: post-stop submission must NOT issue any TTS HTTP request"
    );

    // Clean shutdown of pass 0 daemon.
    assert_eq!(
        client.request(IpcRequest::Shutdown).await.unwrap(),
        IpcResponse::Accepted
    );
    let status0 = timeout(Duration::from_secs(5), daemon.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status0.success());

    // --- Pass 1: fresh daemon restart recovers both persisted messages without TTS replay ---
    let mut daemon2 = spawn_daemon();
    let recovered = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(status) = daemon2.try_wait().unwrap() {
                panic!("pass 1 daemon exited unexpectedly: {status:?}");
            }
            if let Ok(reply) = client
                .request(IpcRequest::DeliveryWindow {
                    session_id: "r1-isolated".into(),
                })
                .await
            {
                break reply;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("pass 1 daemon reachable");
    match recovered {
        IpcResponse::DeliveryWindow(win) => {
            assert_eq!(win.items.len(), 2, "restart must recover both persisted messages");
        }
        other => panic!("unexpected pass 1 response: {other:?}"),
    }
    assert!(
        timeout(Duration::from_millis(400), http.accept())
            .await
            .is_err(),
        "restart recovery must NOT replay old TTS audio"
    );

    assert_eq!(
        client.request(IpcRequest::Shutdown).await.unwrap(),
        IpcResponse::Accepted
    );
    let status1 = timeout(Duration::from_secs(5), daemon2.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status1.success());
}
