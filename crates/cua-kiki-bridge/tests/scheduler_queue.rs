//! Scheduling guarantees of the Form A bridge entry points, exercised through
//! the real `serve_kiki` and `serve_mcp` loops with a backend whose action
//! blocks until `stop` preempts it (mirroring `CoreControlHandle::stop`).
//!
//! Covers:
//! - the Kiki bridge keeps reading stdin while an ordinary request is active,
//!   rejects overflow with -32003 instead of stalling, and executes `stop`
//!   out of band within the 1 s budget;
//! - keyless `--mode mcp` applies the same 32-entry queue and out-of-band
//!   `session_stop` preemption with pure JSON-RPC stdout lines;
//! - `notifications/cancelled` runs `stop` immediately and emits no reply.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use cua_contract::{
    ClientIdentity, CoexistencePolicy, ControlStatus, CoreAction, Envelope, ExecutionEpoch, IPC_PROTOCOL_VERSION,
    InputDomain, InstanceMetadata, LeaseToken, MonitorInfo, Rect, ServiceCapabilities, SessionState,
};
use cua_kiki_bridge::backend::{
    BackendMode, BoxFuture, BridgeBackend, BridgeError, DEFAULT_COEXISTENCE, ObservationFrame, StatusSnapshot,
    SubmitOutcome, WindowEntry, blocked,
};
use cua_kiki_bridge::protocol::{
    MAX_ORDINARY_QUEUE, OVERLOAD_CODE, OVERLOAD_MESSAGE, ProtocolError, serve_kiki, serve_mcp,
};
use image::RgbaImage;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

struct BlockingBackend {
    state: Mutex<SessionState>,
    stop_calls: AtomicUsize,
    submit_calls: AtomicUsize,
    observe_calls: AtomicUsize,
    stall_observe: AtomicBool,
    stopped: tokio::sync::Notify,
}

impl BlockingBackend {
    fn new() -> Self {
        Self {
            state: Mutex::new(SessionState::Ready),
            stop_calls: AtomicUsize::new(0),
            submit_calls: AtomicUsize::new(0),
            observe_calls: AtomicUsize::new(0),
            stall_observe: AtomicBool::new(false),
            stopped: tokio::sync::Notify::new(),
        }
    }

    fn state(&self) -> SessionState {
        *self.state.lock().expect("state lock")
    }

    fn set_state(&self, next: SessionState) {
        *self.state.lock().expect("state lock") = next;
    }

    fn status(&self) -> ControlStatus {
        ControlStatus {
            state: self.state(),
            session_id: "blocking-session".into(),
            generation_id: 1,
            scene_revision: 0,
            observation_id: Some(1),
            next_seq: 1,
            review_id: None,
            execution_epoch: ExecutionEpoch(1),
            grant_owner: None,
        }
    }
}

impl BridgeBackend for BlockingBackend {
    fn mode(&self) -> BackendMode {
        BackendMode::Embedded
    }

    fn status(&self) -> BoxFuture<'_, Result<StatusSnapshot, BridgeError>> {
        Box::pin(async move {
            Ok(StatusSnapshot {
                session: self.status(),
                coexistence: DEFAULT_COEXISTENCE,
                instance: InstanceMetadata {
                    pid: std::process::id(),
                    nonce: uuid::Uuid::nil(),
                    protocol_version: IPC_PROTOCOL_VERSION,
                },
                capabilities: ServiceCapabilities {
                    ego_v1: false,
                    desktop_batch: true,
                    observe_view: true,
                },
            })
        })
    }

    fn observe(&self, _request: cua_contract::CaptureRequest) -> BoxFuture<'_, Result<ObservationFrame, BridgeError>> {
        Box::pin(async move {
            self.observe_calls.fetch_add(1, Ordering::SeqCst);
            if self.stall_observe.load(Ordering::SeqCst) {
                // Simulate a slow capture that never completes before the
                // out-of-band stop/cancel drops the active future.
                std::future::pending::<()>().await;
            }
            Ok(ObservationFrame {
                observation_id: 1,
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                frame: Arc::new(RgbaImage::new(100, 100)),
                monitors: vec![MonitorInfo {
                    id: "monitor-0".into(),
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 100,
                        height: 100,
                    },
                    scale_factor: 1.0,
                    primary: true,
                    work_area: None,
                }],
                active_window: None,
                pointer: None,
            })
        })
    }

    fn acquire_lease(
        &self,
        _holder: ClientIdentity,
        _ttl_ms: Option<u64>,
        _domain: Option<InputDomain>,
    ) -> BoxFuture<'_, Result<LeaseToken, BridgeError>> {
        Box::pin(async move { Err(BridgeError::Unsupported("lease unused in test".into())) })
    }

    fn release_lease(&self, _lease: LeaseToken) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move { Ok(()) })
    }

    fn submit(
        &self,
        _lease: Option<LeaseToken>,
        _envelope: Envelope,
        action: CoreAction,
    ) -> BoxFuture<'_, Result<SubmitOutcome, BridgeError>> {
        Box::pin(async move {
            let state = self.state();
            if blocked(state) {
                return Err(BridgeError::Blocked(state));
            }
            self.submit_calls.fetch_add(1, Ordering::SeqCst);
            if matches!(&action, CoreAction::Text(text) if text == "hold") {
                // Hold until an out-of-band stop terminates the session.
                loop {
                    let notified = self.stopped.notified();
                    let state = self.state();
                    if blocked(state) {
                        return Err(BridgeError::Blocked(state));
                    }
                    notified.await;
                }
            }
            Ok(SubmitOutcome::Executed {
                observation_id: 1,
                queued_ms: 0,
                execution_ms: 1,
            })
        })
    }

    fn update_coexistence(&self, policy: CoexistencePolicy) -> BoxFuture<'_, Result<CoexistencePolicy, BridgeError>> {
        Box::pin(async move { Ok(policy) })
    }

    fn stop(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            self.set_state(SessionState::Terminated);
            self.stopped.notify_waiters();
            Ok(self.status())
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move {
            self.set_state(SessionState::Paused);
            Ok(self.status())
        })
    }

    fn resume(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move {
            self.set_state(SessionState::Ready);
            self.stopped.notify_waiters();
            Ok(self.status())
        })
    }

    fn list_windows(&self, _query: String) -> BoxFuture<'_, Result<Vec<WindowEntry>, BridgeError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn focus_window(&self, id: String) -> BoxFuture<'_, Result<WindowEntry, BridgeError>> {
        Box::pin(async move { Err(BridgeError::Unsupported(format!("window focus unused in test ({id})"))) })
    }

    fn restore_window(&self, id: String) -> BoxFuture<'_, Result<WindowEntry, BridgeError>> {
        Box::pin(async move {
            Err(BridgeError::Unsupported(format!(
                "window restore unused in test ({id})"
            )))
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move { Ok(()) })
    }

    fn clipboard_get(&self) -> BoxFuture<'_, Result<String, BridgeError>> {
        Box::pin(async move { Err(BridgeError::Unsupported("clipboard unused".into())) })
    }

    fn clipboard_set(&self, _text: String) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move { Err(BridgeError::Unsupported("clipboard unused".into())) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async move { Ok(()) })
    }
}

struct Client {
    input: DuplexStream,
    output: BufReader<DuplexStream>,
    _task: tokio::task::JoinHandle<Result<(), ProtocolError>>,
}

impl Client {
    async fn start_kiki(backend: Arc<BlockingBackend>) -> (Self, Value) {
        let (client_writer, server_reader) = tokio::io::duplex(1 << 20);
        let (server_writer, client_reader) = tokio::io::duplex(1 << 20);
        let task = tokio::spawn(serve_kiki(
            backend as Arc<dyn BridgeBackend>,
            BufReader::new(server_reader),
            server_writer,
        ));
        let mut client = Self {
            input: client_writer,
            output: BufReader::new(client_reader),
            _task: task,
        };
        let ready = client.read().await.expect("ready line");
        (client, ready)
    }

    async fn start_mcp(backend: Arc<BlockingBackend>) -> Self {
        let (client_writer, server_reader) = tokio::io::duplex(1 << 20);
        let (server_writer, client_reader) = tokio::io::duplex(1 << 20);
        let task = tokio::spawn(serve_mcp(
            backend as Arc<dyn BridgeBackend>,
            BufReader::new(server_reader),
            server_writer,
        ));
        Self {
            input: client_writer,
            output: BufReader::new(client_reader),
            _task: task,
        }
    }

    async fn send(&mut self, value: &Value) {
        let mut encoded = serde_json::to_vec(value).expect("encode request");
        encoded.push(b'\n');
        self.input.write_all(&encoded).await.expect("write request");
        self.input.flush().await.expect("flush request");
    }

    async fn read(&mut self) -> Option<Value> {
        let mut line = String::new();
        let read = self.output.read_line(&mut line).await.expect("read reply");
        if read == 0 {
            return None;
        }
        assert!(
            line.ends_with('\n'),
            "every stdout line must be newline-terminated JSON: {line:?}"
        );
        Some(serde_json::from_str(&line).expect("stdout lines must be pure JSON-RPC"))
    }
}

fn ordinary_kiki(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "mouseMove",
        "params": {"screenX": 10, "screenY": 10},
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn kiki_overflow_rejects_immediately_and_stop_preempts_within_budget() {
    let backend = Arc::new(BlockingBackend::new());
    let (mut client, ready) = Client::start_kiki(Arc::clone(&backend)).await;
    assert_eq!(ready["method"], "ready");

    // Active ordinary request blocked inside submit.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": "active",
            "method": "typeText",
            "params": {"text": "hold"},
        }))
        .await;
    // Fill the ordinary queue to its 32-entry cap.
    for id in 1..=MAX_ORDINARY_QUEUE as u64 {
        client.send(&ordinary_kiki(id)).await;
    }
    // Two further ordinary requests must be rejected at once, never queued.
    client.send(&ordinary_kiki(101)).await;
    client.send(&ordinary_kiki(102)).await;

    let outcome = tokio::time::timeout(Duration::from_secs(1), async {
        let first = client.read().await.expect("overload reply 101");
        let second = client.read().await.expect("overload reply 102");
        assert_eq!(first["id"], 101);
        assert_eq!(second["id"], 102);
        for reply in [&first, &second] {
            assert_eq!(reply["error"]["code"], OVERLOAD_CODE);
            assert_eq!(reply["error"]["message"], OVERLOAD_MESSAGE);
        }

        // The out-of-band stop is read while the active action is still blocked.
        client
            .send(&json!({"jsonrpc": "2.0", "id": "stop", "method": "stop"}))
            .await;
        let stop_reply = client.read().await.expect("stop reply");
        assert_eq!(stop_reply["id"], "stop");
        assert_eq!(stop_reply["result"]["stopped"], true);
        assert_eq!(stop_reply["result"]["state"], "terminated");

        // Active request and the 32 queued requests drain as blocked errors.
        let mut seen = Vec::new();
        for _ in 0..(MAX_ORDINARY_QUEUE + 1) {
            let reply = client.read().await.expect("drained reply");
            assert_eq!(reply["error"]["code"], -32001, "unexpected reply: {reply}");
            assert_eq!(reply["error"]["data"]["state"], "terminated");
            seen.push(reply["id"].clone());
        }
        assert_eq!(seen.first(), Some(&json!("active")));
        assert_eq!(seen.len(), MAX_ORDINARY_QUEUE + 1);
    })
    .await;
    assert!(outcome.is_ok(), "stop must preempt blocked action within 1s");

    assert_eq!(backend.stop_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.submit_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.state(), SessionState::Terminated);
}

#[tokio::test(flavor = "multi_thread")]
async fn kiki_notification_cancelled_stops_out_of_band_without_reply() {
    let backend = Arc::new(BlockingBackend::new());
    let (mut client, _ready) = Client::start_kiki(Arc::clone(&backend)).await;

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "typeText",
            "params": {"text": "hold"},
        }))
        .await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": 7},
        }))
        .await;

    let outcome = tokio::time::timeout(Duration::from_secs(1), async {
        let reply = client.read().await.expect("cancelled active reply");
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["code"], -32001);
        assert_eq!(reply["error"]["data"]["state"], "terminated");
    })
    .await;
    assert!(outcome.is_ok(), "cancelled notification must preempt active request");
    assert_eq!(backend.stop_calls.load(Ordering::SeqCst), 1);

    // The notification itself has no reply: the next line is the ping pong.
    client
        .send(&json!({"jsonrpc": "2.0", "id": 8, "method": "ping", "params": {}}))
        .await;
    let pong = client.read().await.expect("ping reply");
    assert_eq!(pong["id"], 8);
    assert_eq!(pong["result"]["ok"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_overflow_and_out_of_band_session_stop_preempt_blocked_action() {
    let backend = Arc::new(BlockingBackend::new());
    let mut client = Client::start_mcp(Arc::clone(&backend)).await;

    // Active desktop_act blocked inside submit.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "desktop_act", "arguments": {"action": {"text": "hold"}}},
        }))
        .await;
    // First queued request is another action; the rest are cheap pings.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "desktop_act", "arguments": {"action": {"text": "later"}}},
        }))
        .await;
    for id in 3..=(MAX_ORDINARY_QUEUE as u64 + 1) {
        client
            .send(&json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}))
            .await;
    }
    // Queue now holds 32 pending (ids 2..=33).
    for id in 34..=36u64 {
        client
            .send(&json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}))
            .await;
    }

    let outcome = tokio::time::timeout(Duration::from_secs(1), async {
        for id in 34..=36u64 {
            let reply = client.read().await.expect("overload reply");
            assert_eq!(reply["id"], id);
            assert_eq!(reply["error"]["code"], OVERLOAD_CODE);
            assert_eq!(reply["error"]["message"], OVERLOAD_MESSAGE);
        }

        // Out-of-band session_stop is read while the first action is blocked.
        client
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 37,
                "method": "tools/call",
                "params": {"name": "session_stop", "arguments": {}},
            }))
            .await;

        let mut replies = Vec::new();
        for _ in 0..(MAX_ORDINARY_QUEUE + 2) {
            replies.push(client.read().await.expect("ordered reply"));
        }
        // Active blocked action reports the terminal state.
        let active = &replies[0];
        assert_eq!(active["id"], 1);
        assert_eq!(active["error"]["code"], -32001);
        assert_eq!(active["error"]["data"]["state"], "terminated");
        // Queued second action is rejected now that the session is stopped.
        let second = &replies[1];
        assert_eq!(second["id"], 2);
        assert_eq!(second["error"]["code"], -32001);
        assert_eq!(second["error"]["data"]["state"], "terminated");
        // Remaining queued pings succeed in FIFO order.
        for (offset, reply) in replies.iter().enumerate().skip(2).take(MAX_ORDINARY_QUEUE - 1) {
            let expected_id = offset as u64 + 1;
            assert_eq!(reply["id"], expected_id, "queued ping order broken: {reply}");
            assert!(reply.get("result").is_some(), "queued ping must succeed: {reply}");
        }
        // The stop reply is serialized last to keep FIFO order on the pipe.
        let stop_reply = replies.last().expect("stop reply");
        assert_eq!(stop_reply["id"], 37);
        assert_eq!(stop_reply["result"]["isError"], false);
        assert_eq!(stop_reply["result"]["structuredContent"]["state"], "terminated");
        assert_eq!(replies.len(), MAX_ORDINARY_QUEUE + 2);
    })
    .await;
    assert!(outcome.is_ok(), "session_stop must preempt blocked action within 1s");

    assert_eq!(backend.stop_calls.load(Ordering::SeqCst), 1);
    // Only the active action reached submit; the queued one was rejected early.
    assert_eq!(backend.submit_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_notification_cancelled_and_keyless_tools_smoke() {
    let backend = Arc::new(BlockingBackend::new());
    let mut client = Client::start_mcp(Arc::clone(&backend)).await;

    client
        .send(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}))
        .await;
    let init = client.read().await.expect("initialize reply");
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "cua-kiki-bridge");

    client
        .send(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}))
        .await;
    let list = client.read().await.expect("tools/list reply");
    let tools: Vec<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        tools,
        vec![
            "desktop_observe",
            "desktop_act",
            "session_status",
            "session_resume",
            "session_stop"
        ]
    );

    client
        .send(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "session_status", "arguments": {}}}))
        .await;
    let status = client.read().await.expect("session_status reply");
    assert_eq!(status["result"]["isError"], false);
    assert_eq!(status["result"]["structuredContent"]["state"], "ready");

    // Blocked action then notifications/cancelled: stop runs, no notification reply.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "desktop_act", "arguments": {"action": {"text": "hold"}}},
        }))
        .await;
    client
        .send(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 4}}))
        .await;
    let outcome = tokio::time::timeout(Duration::from_secs(1), async {
        let reply = client.read().await.expect("cancelled action reply");
        assert_eq!(reply["id"], 4);
        assert_eq!(reply["error"]["code"], -32001);
        assert_eq!(reply["error"]["data"]["state"], "terminated");
    })
    .await;
    assert!(outcome.is_ok(), "cancelled notification must preempt within 1s");
    assert_eq!(backend.stop_calls.load(Ordering::SeqCst), 1);

    // No extra line was emitted for the notification; the next reply is for id 5.
    client
        .send(&json!({"jsonrpc": "2.0", "id": 5, "method": "ping", "params": {}}))
        .await;
    let pong = client.read().await.expect("ping reply");
    assert_eq!(pong["id"], 5);
    assert_eq!(pong["result"], json!({}));
}

fn assert_no_image(frame: &Value) {
    let encoded = frame.to_string();
    assert!(!encoded.contains("\"image\""), "frame leaked an image block: {encoded}");
    assert!(
        !encoded.contains("\"imageBase64\""),
        "frame leaked imageBase64: {encoded}"
    );
    assert!(
        encoded.len() < 1024,
        "preempted frame must stay a minimal error ({len} bytes)",
        len = encoded.len()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_cancelled_notification_drops_in_flight_observe_without_an_image() {
    let backend = Arc::new(BlockingBackend::new());
    backend.stall_observe.store(true, Ordering::SeqCst);
    let mut client = Client::start_mcp(Arc::clone(&backend)).await;

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "tools/call",
            "params": {"name": "desktop_observe", "arguments": {}},
        }))
        .await;
    for id in 1..=(MAX_ORDINARY_QUEUE as u64) {
        client
            .send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": "session_status", "arguments": {}},
            }))
            .await;
    }
    for id in 33..=35u64 {
        client
            .send(&json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}))
            .await;
    }

    let outcome = tokio::time::timeout(Duration::from_secs(1), async {
        for id in 33..=35u64 {
            let reply = client.read().await.expect("overload reply");
            assert_eq!(reply["id"], id);
            assert_eq!(reply["error"]["code"], OVERLOAD_CODE);
            assert_eq!(reply["error"]["message"], OVERLOAD_MESSAGE);
        }
        client
            .send(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": 0},
            }))
            .await;

        let active = client.read().await.expect("cancelled observe reply");
        assert_eq!(active["id"], 0);
        assert_eq!(active["error"]["code"], -32001);
        assert_eq!(active["error"]["data"]["state"], "terminated");
        assert!(active.get("result").is_none());
        assert_no_image(&active);

        for id in 1..=(MAX_ORDINARY_QUEUE as u64) {
            let reply = client.read().await.expect("queued status reply");
            assert_eq!(reply["id"], id, "queued reply order: {reply}");
            assert_eq!(reply["result"]["isError"], false);
            assert_eq!(reply["result"]["structuredContent"]["state"], "terminated");
            assert_no_image(&reply);
        }
    })
    .await;
    assert!(outcome.is_ok(), "cancel must drop the stalled observe within 1s");
    assert_eq!(backend.stop_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_session_stop_drops_in_flight_observe_and_orders_stop_last() {
    let backend = Arc::new(BlockingBackend::new());
    backend.stall_observe.store(true, Ordering::SeqCst);
    let mut client = Client::start_mcp(Arc::clone(&backend)).await;

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "tools/call",
            "params": {"name": "desktop_observe", "arguments": {}},
        }))
        .await;
    for id in 1..=(MAX_ORDINARY_QUEUE as u64) {
        client
            .send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": "session_status", "arguments": {}},
            }))
            .await;
    }
    for id in 33..=35u64 {
        client
            .send(&json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}))
            .await;
    }

    let outcome = tokio::time::timeout(Duration::from_secs(1), async {
        for id in 33..=35u64 {
            let reply = client.read().await.expect("overload reply");
            assert_eq!(reply["id"], id);
            assert_eq!(reply["error"]["code"], OVERLOAD_CODE);
            assert_eq!(reply["error"]["message"], OVERLOAD_MESSAGE);
        }
        client
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 40,
                "method": "tools/call",
                "params": {"name": "session_stop", "arguments": {}},
            }))
            .await;

        let active = client.read().await.expect("preempted observe reply");
        assert_eq!(active["id"], 0);
        assert_eq!(active["error"]["code"], -32001);
        assert_eq!(active["error"]["data"]["state"], "terminated");
        assert!(active.get("result").is_none());
        assert_no_image(&active);

        for id in 1..=(MAX_ORDINARY_QUEUE as u64) {
            let reply = client.read().await.expect("queued status reply");
            assert_eq!(reply["id"], id, "queued reply order: {reply}");
            assert_eq!(reply["result"]["isError"], false);
            assert_eq!(reply["result"]["structuredContent"]["state"], "terminated");
            assert_no_image(&reply);
        }
        let stop_reply = client.read().await.expect("stop reply");
        assert_eq!(stop_reply["id"], 40);
        assert_eq!(stop_reply["result"]["isError"], false);
        assert_eq!(stop_reply["result"]["structuredContent"]["state"], "terminated");
        assert_no_image(&stop_reply);
    })
    .await;
    assert!(outcome.is_ok(), "session_stop must drop the stalled observe within 1s");
    assert_eq!(backend.stop_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_cancelled_queued_observe_is_removed_in_place_without_capture() {
    let backend = Arc::new(BlockingBackend::new());
    backend.stall_observe.store(true, Ordering::SeqCst);
    let mut client = Client::start_mcp(Arc::clone(&backend)).await;

    // Active id0 observe stays stalled; queued id1 observe is cancelled before
    // execution, id3 status + 31 pings fill the 32 pending slots, and id100
    // overflow reports immediately so the read branch has ingested the cancel.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "tools/call",
            "params": {"name": "desktop_observe", "arguments": {}},
        }))
        .await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "desktop_observe", "arguments": {}},
        }))
        .await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": 1},
        }))
        .await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "session_status", "arguments": {}},
        }))
        .await;
    for id in 4..=34u64 {
        client
            .send(&json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}))
            .await;
    }
    client
        .send(&json!({"jsonrpc": "2.0", "id": 100, "method": "ping", "params": {}}))
        .await;

    let outcome = tokio::time::timeout(Duration::from_secs(1), async {
        let overload = client.read().await.expect("overload reply");
        assert_eq!(overload["id"], 100);
        assert_eq!(overload["error"]["code"], OVERLOAD_CODE);
        assert_eq!(overload["error"]["message"], OVERLOAD_MESSAGE);
        assert_eq!(
            backend.observe_calls.load(Ordering::SeqCst),
            1,
            "only the active observe reached the backend before the queued cancel"
        );

        client
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 40,
                "method": "tools/call",
                "params": {"name": "session_stop", "arguments": {}},
            }))
            .await;

        let active = client.read().await.expect("preempted observe reply");
        assert_eq!(active["id"], 0);
        assert_eq!(active["error"]["code"], -32001);
        assert_eq!(active["error"]["data"]["state"], "terminated");
        assert!(active.get("result").is_none());
        assert_no_image(&active);

        // The cancelled queued observe is emitted in its original FIFO slot as a
        // minimal cancelled error, never captured and never carrying an image.
        let cancelled = client.read().await.expect("cancelled queued observe reply");
        assert_eq!(cancelled["id"], 1);
        assert_eq!(cancelled["error"]["code"], -32001);
        assert_eq!(cancelled["error"]["data"]["state"], "cancelled");
        assert!(cancelled.get("result").is_none());
        assert_no_image(&cancelled);

        let status = client.read().await.expect("queued status reply");
        assert_eq!(status["id"], 3);
        assert_eq!(status["result"]["isError"], false);
        assert_eq!(status["result"]["structuredContent"]["state"], "terminated");
        assert_no_image(&status);

        for id in 4..=34u64 {
            let reply = client.read().await.expect("queued ping reply");
            assert_eq!(reply["id"], id, "queued reply order: {reply}");
            assert_eq!(reply["result"], json!({}));
        }
        let stop_reply = client.read().await.expect("stop reply");
        assert_eq!(stop_reply["id"], 40);
        assert_eq!(stop_reply["result"]["isError"], false);
        assert_eq!(stop_reply["result"]["structuredContent"]["state"], "terminated");
        assert_no_image(&stop_reply);
    })
    .await;
    assert!(outcome.is_ok(), "queued cancel must stay non-blocking and FIFO within 1s");
    assert_eq!(backend.stop_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.observe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.submit_calls.load(Ordering::SeqCst), 0);
}
