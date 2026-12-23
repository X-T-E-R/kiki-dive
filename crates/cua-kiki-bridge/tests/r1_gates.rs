//! R1 gate-regression tests for the Form A Kiki bridge using the real
//! `EmbeddedBackend` owner plus a recording `DesktopBackend` receiver.
//!
//! Covers:
//! - W12-01: unified write/focus gate, `background_strict` denial with zero
//!   driver I/O, verified human-panel input under a terminated lock without
//!   unlocking the agent session or advancing its counters, and policy
//!   round-tripping;
//! - W12-03: multi-slot in-flight lease pairing by domain, holder and exact id;
//! - W12-04: failed/nack actions surface JSON-RPC errors without a fabricated
//!   cursor and stop before sending later steps;
//! - W12-05B: preview/enumeration/cursor calls never advance `observation_id`
//!   or swap the execution observation frame;
//! - W12-06: honest capture capability disclosure and a closed
//!   read -> write -> readback -> reject -> resume loop.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use cua_contract::{
    ClientIdentity, ControlStatus, ExecutionEpoch, GrantOwner, IPC_PROTOCOL_VERSION, InputDomain, InstanceMetadata,
    ServiceCapabilities, SessionState,
};
use cua_kiki_bridge::backend::{
    BackendMode, BoxFuture, BridgeBackend, BridgeError, DEFAULT_COEXISTENCE, EmbeddedBackend, EmbeddedOptions,
    ObservationFrame, StatusSnapshot, SubmitOutcome, WindowEntry,
};
use cua_kiki_bridge::protocol::{ProtocolError, kiki_capabilities_for, serve_kiki, serve_mcp};
use deskdive::desktop::{
    Capabilities, CaptureRequest, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate, InputEvent, Observation,
    Primitive, Receipt,
};
use futures::future::BoxFuture as DesktopFuture;
use futures::stream::BoxStream;
use image::RgbaImage;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio_util::sync::CancellationToken;

const EXPECTED_CAPABILITIES: [&str; 13] = [
    "screenshot",
    "zoom",
    "grid",
    "click",
    "move",
    "drag",
    "scroll",
    "type",
    "key",
    "takeover",
    "windows_list",
    "windows_focus",
    "executeBatch",
];

#[derive(Clone, Default)]
struct DesktopLogs {
    attempts: Arc<Mutex<Vec<(u64, Primitive)>>>,
    applied: Arc<Mutex<Vec<(u64, Primitive)>>>,
    focus_calls: Arc<Mutex<Vec<String>>>,
    observes: Arc<AtomicUsize>,
    passive_observes: Arc<AtomicUsize>,
    stall_observes: Arc<AtomicBool>,
    fail_clicks: Arc<AtomicBool>,
    fail_moves: Arc<AtomicBool>,
    fail_enter: Arc<AtomicBool>,
    fail_text: Arc<Mutex<Option<String>>>,
}

#[derive(Clone)]
struct RecordingDesktop {
    inner: FakeDesktop,
    logs: DesktopLogs,
    gate_observes: Arc<AtomicBool>,
}

impl RecordingDesktop {
    fn new(inner: FakeDesktop) -> Self {
        Self {
            inner,
            logs: DesktopLogs::default(),
            gate_observes: Arc::new(AtomicBool::new(false)),
        }
    }

    fn gate_observes(&self, value: bool) {
        self.gate_observes.store(value, Ordering::SeqCst);
    }

    fn release_observes(&self) {
        self.gate_observes.store(false, Ordering::SeqCst);
    }

    fn attempts(&self) -> Vec<(u64, Primitive)> {
        self.logs.attempts.lock().expect("attempts lock").clone()
    }

    fn applied(&self) -> Vec<(u64, Primitive)> {
        self.logs.applied.lock().expect("applied lock").clone()
    }

    fn focus_calls(&self) -> Vec<String> {
        self.logs.focus_calls.lock().expect("focus lock").clone()
    }

    fn observe_count(&self) -> usize {
        self.logs.observes.load(Ordering::SeqCst)
    }

    fn passive_observe_count(&self) -> usize {
        self.logs.passive_observes.load(Ordering::SeqCst)
    }

    fn stall_observes(&self, value: bool) {
        self.logs.stall_observes.store(value, Ordering::SeqCst);
    }

    fn fail_clicks(&self, value: bool) {
        self.logs.fail_clicks.store(value, Ordering::SeqCst);
    }

    fn fail_moves(&self, value: bool) {
        self.logs.fail_moves.store(value, Ordering::SeqCst);
    }

    fn fail_enter(&self, value: bool) {
        self.logs.fail_enter.store(value, Ordering::SeqCst);
    }

    fn fail_text(&self, text: Option<&str>) {
        *self.logs.fail_text.lock().expect("fail_text lock") = text.map(str::to_owned);
    }
}

impl DesktopBackend for RecordingDesktop {
    fn observe(&self, request: CaptureRequest) -> DesktopFuture<'_, Result<Observation, DesktopError>> {
        self.logs.observes.fetch_add(1, Ordering::SeqCst);
        if self.logs.stall_observes.load(Ordering::SeqCst) {
            return Box::pin(std::future::pending());
        }
        let gate_flag = Arc::clone(&self.gate_observes);
        let inner = self.inner.clone();
        Box::pin(async move {
            while gate_flag.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            inner.observe(request).await
        })
    }

    fn observe_passive(&self, request: CaptureRequest) -> DesktopFuture<'_, Result<Observation, DesktopError>> {
        self.logs.passive_observes.fetch_add(1, Ordering::SeqCst);
        let inner = self.inner.clone();
        Box::pin(async move { inner.observe_passive(request).await })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> DesktopFuture<'_, Result<Receipt, DesktopError>> {
        self.logs
            .attempts
            .lock()
            .expect("attempts lock")
            .push((observation_id, primitive.clone()));
        let fail_click = self.logs.fail_clicks.load(Ordering::SeqCst) && matches!(&primitive, Primitive::Click { .. });
        let fail_move = self.logs.fail_moves.load(Ordering::SeqCst) && matches!(&primitive, Primitive::Move { .. });
        let fail_text = match &primitive {
            Primitive::Text(text) => {
                self.logs.fail_text.lock().expect("fail_text lock").as_deref() == Some(text.as_str())
            }
            _ => false,
        };
        let fail_enter = match &primitive {
            Primitive::Key { chord } => {
                self.logs.fail_enter.load(Ordering::SeqCst) && chord.len() == 1 && chord[0] == "Enter"
            }
            _ => false,
        };
        if fail_click || fail_move || fail_text || fail_enter {
            return Box::pin(async { Err(DesktopError::Backend("injected desktop failure".into())) });
        }
        let inner = self.inner.clone();
        let applied = Arc::clone(&self.logs.applied);
        Box::pin(async move {
            let receipt = inner.apply(observation_id, primitive.clone(), cancellation_token).await?;
            applied
                .lock()
                .expect("applied lock")
                .push((observation_id, primitive));
            Ok(receipt)
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn release_all_inputs(&self) -> DesktopFuture<'_, Result<(), DesktopError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.release_all_inputs().await })
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn list_windows(&self) -> DesktopFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.list_windows().await })
    }

    fn focus_window_by_id(&self, id: &str) -> DesktopFuture<'_, Result<bool, DesktopError>> {
        self.logs.focus_calls.lock().expect("focus lock").push(id.to_owned());
        let inner = self.inner.clone();
        let id = id.to_owned();
        Box::pin(async move { inner.focus_window_by_id(&id).await })
    }

    fn source_frame_pool(&self) -> Option<Arc<deskdive::frame::SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn held_inputs(&self) -> cua_contract::HeldInputs {
        self.inner.held_inputs()
    }

    fn accessibility_summary(
        &self,
        window_id: Option<&str>,
        max_nodes: u32,
    ) -> DesktopFuture<'_, cua_contract::AxSummary> {
        let inner = self.inner.clone();
        let window_id = window_id.map(str::to_owned);
        Box::pin(async move { inner.accessibility_summary(window_id.as_deref(), max_nodes).await })
    }
}

struct KikiHarness {
    input: DuplexStream,
    output: BufReader<DuplexStream>,
    next_id: u64,
}

impl KikiHarness {
    async fn start(backend: Arc<dyn BridgeBackend>) -> (Self, Value) {
        let (client_writer, server_reader) = tokio::io::duplex(1 << 20);
        let (server_writer, client_reader) = tokio::io::duplex(1 << 20);
        let task = tokio::spawn(serve_kiki(backend, BufReader::new(server_reader), server_writer));
        let mut harness = Self {
            input: client_writer,
            output: BufReader::new(client_reader),
            next_id: 0,
        };
        let ready = harness.read_line().await.expect("ready line");
        drop(task);
        (harness, ready)
    }

    async fn read_line(&mut self) -> Option<Value> {
        let mut line = String::new();
        let read = self.output.read_line(&mut line).await.expect("read reply");
        if read == 0 {
            return None;
        }
        Some(serde_json::from_str(&line).expect("pure JSON reply"))
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let mut encoded = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .expect("encode request");
        encoded.push(b'\n');
        self.input.write_all(&encoded).await.expect("write request");
        self.input.flush().await.expect("flush request");
        let reply = self.read_line().await.expect("bridge reply");
        assert_eq!(reply["id"], id, "reply id mismatch for {method}: {reply}");
        reply
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let reply = self.request(method, params).await;
        assert!(reply.get("error").is_none(), "{method} failed: {reply}");
        reply["result"].clone()
    }

    async fn error(&mut self, method: &str, params: Value) -> Value {
        let reply = self.request(method, params).await;
        assert!(reply.get("error").is_some(), "{method} unexpectedly succeeded: {reply}");
        reply["error"].clone()
    }
}

async fn start_embedded() -> (KikiHarness, FakeDesktop, RecordingDesktop, Value) {
    let inner = FakeDesktop::new();
    inner.set_windows(Some(vec![
        FocusCandidate {
            id: "0x1001".into(),
            title: "Notes - Editor".into(),
            class: Some("EditorClass".into()),
            app: Some("editor.exe".into()),
        },
        FocusCandidate {
            id: "0x2002".into(),
            title: "Terminal".into(),
            class: Some("ConsoleWindowClass".into()),
            app: Some("cmd.exe".into()),
        },
    ]));
    let desktop = RecordingDesktop::new(inner.clone());
    let backend = EmbeddedBackend::start_with_desktop(Arc::new(desktop.clone()), EmbeddedOptions::default())
        .await
        .expect("start embedded owner");
    let (harness, ready) = KikiHarness::start(Arc::new(backend)).await;
    (harness, inner, desktop, ready)
}

struct McpHarness {
    input: WriteHalf<DuplexStream>,
    output: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
    task: tokio::task::JoinHandle<Result<(), ProtocolError>>,
}

impl McpHarness {
    fn start(backend: Arc<dyn BridgeBackend>) -> Self {
        let (client, server) = tokio::io::duplex(1 << 20);
        let (server_reader, server_writer) = tokio::io::split(server);
        let task = tokio::spawn(serve_mcp(backend, BufReader::new(server_reader), server_writer));
        let (client_reader, input) = tokio::io::split(client);
        Self {
            input,
            output: BufReader::new(client_reader).lines(),
            task,
        }
    }

    async fn send(&mut self, value: &Value) {
        let mut encoded = serde_json::to_vec(value).expect("encode request");
        encoded.push(b'\n');
        self.input.write_all(&encoded).await.expect("write request");
        self.input.flush().await.expect("flush request");
    }

    async fn read(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(1), self.output.next_line())
            .await
            .expect("reply must arrive within 1s")
            .expect("stdout read")
            .expect("stdout closed before expected reply");
        serde_json::from_str(&line).expect("stdout must contain only JSON-RPC")
    }

    async fn finish(self) {
        drop(self.output);
        drop(self.input);
        tokio::time::timeout(Duration::from_secs(1), self.task)
            .await
            .expect("serve_mcp must finish after stdin closes")
            .expect("serve_mcp task")
            .expect("serve_mcp result");
    }
}

fn assert_no_image_frame(frame: &Value) {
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

async fn fill_mcp_overflow(mcp: &mut McpHarness, active: Value) {
    mcp.send(&active).await;
    for id in 1..=32i64 {
        mcp.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": "session_status", "arguments": {}},
        }))
        .await;
    }
    for id in 33..=35i64 {
        mcp.send(&json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}))
            .await;
    }
    for id in 33..=35i64 {
        let reply = mcp.read().await;
        assert_eq!(reply["id"], id);
        assert_eq!(reply["error"]["code"], -32003);
    }
}

async fn wait_for_observe(desktop: &RecordingDesktop, expected: usize) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while desktop.observe_count() < expected {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the stalled capture must start before cancellation");
}

fn pixel_of(point: &deskdive::desktop::NormPoint) -> (i32, i32) {
    (
        (point.x * 1279.0).round() as i32,
        (point.y * 719.0).round() as i32,
    )
}

fn lease_id_of(lease: &Value) -> u64 {
    lease["lease_id"]
        .as_u64()
        .or_else(|| lease["lease_id"]["0"].as_u64())
        .expect("lease token carries a numeric id")
}

fn assert_capabilities(value: &Value) {
    assert_eq!(value, &json!(EXPECTED_CAPABILITIES));
    assert_eq!(
        value,
        &json!(kiki_capabilities_for(
            BackendMode::Embedded,
            &ServiceCapabilities {
                ego_v1: false,
                desktop_batch: true,
                observe_view: true,
            },
        ))
    );
    for unsupported in ["som", "clipboard", "window_capture", "windows_restore"] {
        assert!(!value.as_array().expect("array").iter().any(|entry| entry == unsupported));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn policy_and_lock_gate_shared_writes_with_zero_driver_io() {
    let (mut bridge, _fake, desktop, ready) = start_embedded().await;
    assert_capabilities(&ready["params"]["capabilities"]);
    let token = ready["params"]["humanPanelToken"]
        .as_str()
        .expect("ready panel token")
        .to_owned();
    let pong = bridge.result("ping", json!({})).await;
    assert!(!pong.to_string().contains(&token));
    let status = bridge.result("status", json!({})).await;
    assert_capabilities(&status["capabilities"]);
    assert!(!status.to_string().contains(&token));

    // background_strict policy round-trips exactly and denies every shared
    // foreground mutation before any backend/desktop call.
    let strict = json!({"operation_mode": "background_strict", "auto_yield": true, "deadband_px": 77});
    let applied = bridge.result("setCoexistence", strict.clone()).await;
    assert_eq!(applied["coexistence"], strict);
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["coexistence"], strict);

    let denied: [(&str, Value); 9] = [
        ("focusWindow", json!({"hwnd": "0x1001"})),
        ("restoreWindow", json!({"hwnd": "0x1001"})),
        ("mouseMove", json!({"screenX": 10, "screenY": 20})),
        (
            "mouseClick",
            json!({"screenX": 10, "screenY": 20, "button": "left", "count": 1}),
        ),
        (
            "mouseDrag",
            json!({"startX": 1, "startY": 2, "endX": 3, "endY": 4, "button": "left"}),
        ),
        ("mouseScroll", json!({"screenX": 10, "screenY": 20, "deltaY": 1})),
        ("keyChord", json!({"keys": ["Ctrl", "S"]})),
        ("typeText", json!({"text": "hi", "submit": true})),
        ("clipboardSet", json!({"text": "x"})),
    ];
    for (method, params) in &denied {
        let error = bridge.error(method, params.clone()).await;
        assert_eq!(error["code"], -32005, "{method}: {error}");
        assert_eq!(error["data"]["code"], "background_strict_denied", "{method}: {error}");
    }
    assert!(desktop.attempts().is_empty(), "background_strict must not reach the desktop");
    assert!(desktop.focus_calls().is_empty(), "background_strict focus must not reach the desktop");

    // Read-only enumeration and preview frames remain available.
    let windows = bridge.result("listWindows", json!({})).await;
    assert_eq!(windows["windows"].as_array().map(Vec::len), Some(2));
    let frame = bridge.result("capture", json!({"preview": true})).await;
    assert!(frame["imageBase64"].is_string());

    // Exact preferred/false/0 round-trip.
    let relaxed = json!({"operation_mode": "preferred", "auto_yield": false, "deadband_px": 0});
    let applied = bridge.result("setCoexistence", relaxed.clone()).await;
    assert_eq!(applied["coexistence"], relaxed);
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["coexistence"], relaxed);

    // Unsupported window restore / clipboard still report -32004 when allowed.
    for (method, params) in [
        ("restoreWindow", json!({"hwnd": "0x1001"})),
        ("clipboardSet", json!({"text": "x"})),
    ] {
        let error = bridge.error(method, params).await;
        assert_eq!(error["code"], -32004, "{method}: {error}");
        assert_eq!(error["data"]["code"], "unsupported", "{method}: {error}");
    }

    // Locked session blocks every write path with zero driver I/O.
    let stopped = bridge.result("stop", json!({})).await;
    assert_eq!(stopped["state"], "terminated");
    let blocked: [(&str, Value); 7] = [
        ("focusWindow", json!({"hwnd": "0x1001"})),
        ("restoreWindow", json!({"hwnd": "0x1001"})),
        ("clipboardSet", json!({"text": "x"})),
        ("mouseMove", json!({"screenX": 5, "screenY": 5})),
        (
            "mouseClick",
            json!({"screenX": 5, "screenY": 5, "button": "left", "count": 1}),
        ),
        ("keyChord", json!({"keys": ["Ctrl", "S"]})),
        ("typeText", json!({"text": "x"})),
    ];
    for (method, params) in &blocked {
        let error = bridge.error(method, params.clone()).await;
        assert_eq!(error["code"], -32001, "{method}: {error}");
        assert_eq!(error["data"]["state"], "terminated", "{method}: {error}");
    }
    assert!(desktop.attempts().is_empty());
    assert!(desktop.focus_calls().is_empty());

    let denied_resume = bridge.error("resume", json!({})).await;
    assert_eq!(denied_resume["code"], -32001);
    assert_eq!(denied_resume["data"]["state"], "terminated");
    let wrong_resume = bridge
        .error("resume", json!({"humanPanelToken": "deadbeef"}))
        .await;
    assert_eq!(wrong_resume["code"], -32001);
    assert_eq!(wrong_resume["data"]["state"], "terminated");
    let still_locked = bridge.result("status", json!({})).await;
    assert_eq!(still_locked["session"]["state"], "terminated");
    assert!(desktop.attempts().is_empty());
    assert!(desktop.focus_calls().is_empty());

    let resumed = bridge
        .result("resume", json!({"humanPanelToken": token}))
        .await;
    assert_eq!(resumed["state"], "ready");
}

#[tokio::test(flavor = "multi_thread")]
async fn verified_human_panel_bypasses_lock_without_unlocking_agent_or_advancing_counters() {
    let (mut bridge, _fake, desktop, ready) = start_embedded().await;
    let token = ready["params"]["humanPanelToken"]
        .as_str()
        .expect("ready panel token")
        .to_owned();

    // Publish one execution observation before locking.
    let shot = bridge.result("capture", json!({"preview": false})).await;
    assert!(shot["imageBase64"].is_string());
    // Emergency stop invalidates pre-stop observations (W01-07) so stale frames
    // cannot be reused across an emergency stop boundary.
    let stopped = bridge.result("stop", json!({})).await;
    assert_eq!(stopped["state"], "terminated");
    let locked = bridge.result("status", json!({})).await;
    assert_eq!(locked["session"]["state"], "terminated");
    assert_eq!(locked["session"]["observation_id"], Value::Null);
    let next_seq = locked["session"]["next_seq"].clone();

    // Wrong or missing tokens remain ordinary agent requests and stay blocked.
    let wrong = bridge
        .error(
            "mouseClick",
            json!({"screenX": 10, "screenY": 10, "humanPanelToken": "deadbeef"}),
        )
        .await;
    assert_eq!(wrong["code"], -32001);
    assert_eq!(wrong["data"]["state"], "terminated");
    let normal_focus = bridge.error("focusWindow", json!({"hwnd": "0x1001"})).await;
    assert_eq!(normal_focus["code"], -32001);
    assert!(desktop.attempts().is_empty());
    assert!(desktop.focus_calls().is_empty());

    // Verified panel input reaches the desktop while the agent stays locked.
    let clicked = bridge
        .result(
            "mouseClick",
            json!({"screenX": 640, "screenY": 360, "button": "left", "count": 1, "humanPanelToken": token}),
        )
        .await;
    assert_eq!(clicked["ok"], true);
    assert_eq!(clicked["humanPanel"], true);
    assert_eq!(clicked["requestedPoint"], json!({"x": 640, "y": 360}));
    assert!(clicked.get("cursor").is_none());
    let attempts = desktop.attempts();
    assert_eq!(attempts.len(), 1);
    match &attempts[0].1 {
        Primitive::Click { point, button, count } => {
            assert_eq!(*button, cua_contract::MouseButton::Left);
            assert_eq!(*count, 1);
            assert_eq!(pixel_of(point), (640, 360));
        }
        other => panic!("expected panel click, got {other:?}"),
    }

    let focused = bridge
        .result("focusWindow", json!({"hwnd": "0x1001", "humanPanelToken": token}))
        .await;
    assert_eq!(focused["hwnd"], "0x1001");
    assert_eq!(focused["humanPanel"], true);
    assert_eq!(desktop.focus_calls(), vec!["0x1001".to_owned()]);

    let moved = bridge
        .result("mouseMove", json!({"screenX": 77, "screenY": 88, "humanPanelToken": token}))
        .await;
    assert_eq!(moved["ok"], true);
    assert_eq!(moved["humanPanel"], true);
    let attempts = desktop.attempts();
    match &attempts.last().expect("move attempt").1 {
        Primitive::Move { point } => assert_eq!(pixel_of(point), (77, 88)),
        other => panic!("expected panel move, got {other:?}"),
    }

    let typed = bridge
        .result(
            "typeText",
            json!({"text": "panel", "submit": true, "humanPanelToken": token}),
        )
        .await;
    assert_eq!(typed["ok"], true);
    assert_eq!(typed["humanPanel"], true);
    let attempts = desktop.attempts();
    let tail = &attempts[attempts.len() - 2..];
    assert!(matches!(&tail[0].1, Primitive::Text(text) if text == "panel"));
    assert!(matches!(&tail[1].1, Primitive::Key { chord } if chord == &vec!["Enter".to_owned()]));

    let chord = bridge
        .result("keyChord", json!({"keys": ["Ctrl", "A"], "humanPanelToken": token}))
        .await;
    assert_eq!(chord["ok"], true);
    let attempts = desktop.attempts();
    assert!(matches!(
        &attempts.last().expect("chord attempt").1,
        Primitive::Key { chord } if chord == &vec!["Ctrl".to_owned(), "A".to_owned()]
    ));

    // Agent session lock and counters are unchanged by panel input (observation_id
    // stays null instead of leaking panel driver captures into agent state).
    let after_panel = bridge.result("status", json!({})).await;
    assert_eq!(after_panel["session"]["state"], "terminated");
    assert_eq!(after_panel["session"]["observation_id"], Value::Null);
    assert_eq!(after_panel["session"]["next_seq"], next_seq);
    let attempts_before = desktop.attempts().len();
    let still_blocked = bridge
        .error("mouseClick", json!({"screenX": 10, "screenY": 10}))
        .await;
    assert_eq!(still_blocked["code"], -32001);
    assert_eq!(desktop.attempts().len(), attempts_before);

    let denied_resume = bridge.error("resume", json!({})).await;
    assert_eq!(denied_resume["code"], -32001);
    assert_eq!(denied_resume["data"]["state"], "terminated");
    let wrong_resume = bridge
        .error("resume", json!({"humanPanelToken": "deadbeef"}))
        .await;
    assert_eq!(wrong_resume["code"], -32001);
    let still_locked = bridge.result("status", json!({})).await;
    assert_eq!(still_locked["session"]["state"], "terminated");
    assert_eq!(still_locked["session"]["observation_id"], Value::Null);

    // Handing control back restores ordinary agent input; because stop cleared
    // the pre-stop observation (W01-07), the post-resume action captures a fresh
    // execution observation rather than reusing the invalidated pre-stop frame.
    let resumed = bridge
        .result("resume", json!({"humanPanelToken": token}))
        .await;
    assert_eq!(resumed["state"], "ready");
    let clicked = bridge
        .result(
            "mouseClick",
            json!({"screenX": 321, "screenY": 123, "button": "left", "count": 1}),
        )
        .await;
    assert_eq!(clicked["ok"], true);
    assert_eq!(clicked["requestedPoint"], json!({"x": 321, "y": 123}));
    assert!(clicked.get("cursor").is_none());
    let after_resume = bridge.result("status", json!({})).await;
    let attempts = desktop.attempts();
    let (observation_id, primitive) = attempts.last().expect("agent click after resume");
    assert!(*observation_id > 1, "post-stop agent action must use a fresh post-stop observation");
    assert_eq!(after_resume["session"]["observation_id"], *observation_id);
    match primitive {
        Primitive::Click { point, .. } => assert_eq!(pixel_of(point), (321, 123)),
        other => panic!("expected click after resume, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_observations_never_advance_execution_observation_id_or_swap_action_frame() {
    let (mut bridge, fake, desktop, ready) = start_embedded().await;
    let token = ready["params"]["humanPanelToken"]
        .as_str()
        .expect("ready panel token")
        .to_owned();
    let status = bridge.result("status", json!({})).await;
    assert!(
        status["session"].get("observation_id").is_none_or(Value::is_null),
        "fresh session must not have an execution observation: {status}"
    );

    // Passive previews, monitor enumeration and cursor probes publish nothing.
    bridge.result("listMonitors", json!({})).await;
    bridge.result("getCursorPos", json!({})).await;
    let preview = bridge.result("capture", json!({"preview": true})).await;
    assert!(preview["imageBase64"].is_string());
    let status = bridge.result("status", json!({})).await;
    assert!(status["session"]["observation_id"].is_null());
    assert_eq!(desktop.observe_count(), 0);
    assert!(desktop.passive_observe_count() >= 3);
    assert!(fake.observations().is_empty(), "passive frames must not enter the driver pool");
    assert!(desktop.attempts().is_empty());

    // A non-preview capture publishes exactly one execution observation.
    let shot = bridge
        .result("capture", json!({"preview": false, "maxWidth": 320, "maxHeight": 240}))
        .await;
    assert_eq!(shot["imageSize"], json!({"width": 320, "height": 180}));
    let status = bridge.result("status", json!({})).await;
    let observation_id = status["session"]["observation_id"]
        .as_u64()
        .expect("non-preview capture publishes an observation");
    assert_eq!(desktop.observe_count(), 1);
    assert_eq!(fake.observations().len(), 1);

    // Previews after publication leave observation_id and the published frame intact.
    bridge.result("listMonitors", json!({})).await;
    bridge.result("getCursorPos", json!({})).await;
    bridge.result("capture", json!({"preview": true})).await;
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], observation_id);
    assert_eq!(desktop.observe_count(), 1);
    assert_eq!(fake.observations().len(), 1);
    assert!(desktop.attempts().is_empty());

    // The next action resolves against the published execution observation.
    let clicked = bridge
        .result(
            "mouseClick",
            json!({"screenX": 400, "screenY": 300, "button": "left", "count": 1}),
        )
        .await;
    assert_eq!(clicked["ok"], true);
    let attempts = desktop.attempts();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].0, observation_id);
    match &attempts[0].1 {
        Primitive::Click { point, .. } => assert_eq!(pixel_of(point), (400, 300)),
        other => panic!("expected click against published observation, got {other:?}"),
    }
    assert!(matches!(
        &desktop.applied()[0].1,
        Primitive::Click { .. }
    ));
    assert!(matches!(
        fake.recorded().last(),
        Some(Primitive::Click { point, .. }) if pixel_of(point) == (400, 300)
    ));

    // Independent readback after the authorized write.
    let readback = bridge.result("capture", json!({"preview": true})).await;
    assert!(readback["imageBase64"].is_string());
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], observation_id);

    // Locked session: stop invalidates pre-stop observation (W01-07), while
    // previews, monitors and windows stay readable without advancing observe_count.
    bridge.result("stop", json!({})).await;
    let locked_frame = bridge.result("capture", json!({"preview": true})).await;
    assert!(locked_frame["imageBase64"].is_string());
    bridge.result("listMonitors", json!({})).await;
    bridge.result("listWindows", json!({})).await;
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["state"], "terminated");
    assert_eq!(status["session"]["observation_id"], Value::Null);
    assert_eq!(desktop.observe_count(), 1);
    let denied_capture = bridge.error("capture", json!({"preview": false})).await;
    assert_eq!(denied_capture["code"], -32001);
    assert_eq!(denied_capture["data"]["state"], "terminated");
    let denied_click = bridge
        .error(
            "mouseClick",
            json!({"screenX": 10, "screenY": 10, "button": "left", "count": 1}),
        )
        .await;
    assert_eq!(denied_click["code"], -32001);
    assert_eq!(desktop.attempts().len(), 1);

    // Resume restores the ordinary write path with a fresh post-stop observation.
    let resumed = bridge
        .result("resume", json!({"humanPanelToken": token}))
        .await;
    assert_eq!(resumed["state"], "ready");
    let clicked = bridge
        .result(
            "mouseClick",
            json!({"screenX": 12, "screenY": 34, "button": "left", "count": 1}),
        )
        .await;
    assert_eq!(clicked["ok"], true);
    let attempts = desktop.attempts();
    let (action_observation, primitive) = attempts.last().expect("click after resume");
    assert_eq!(*action_observation, 2);
    match primitive {
        Primitive::Click { point, .. } => assert_eq!(pixel_of(point), (12, 34)),
        other => panic!("expected click after resume, got {other:?}"),
    }

    // Once resumed, a fresh execution capture publishes the next observation.
    let refreshed = bridge.result("capture", json!({"preview": false})).await;
    assert!(refreshed["imageBase64"].is_string());
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], 3);
    assert_eq!(desktop.observe_count(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_leases_are_matched_by_domain_holder_and_exact_id() {
    let lock_root = std::env::temp_dir().join(format!("cua-kiki-remote-leases-{}", uuid::Uuid::new_v4()));
    let inner = FakeDesktop::new();
    let desktop = RecordingDesktop::new(inner);
    let backend = EmbeddedBackend::start_with_desktop(Arc::new(desktop.clone()), EmbeddedOptions::default())
        .await
        .expect("start embedded owner")
        .with_lock_root(lock_root.clone());
    let (mut bridge, _ready) = KikiHarness::start(Arc::new(backend)).await;

    let lease_a = bridge
        .result(
            "acquireRemoteLease",
            json!({"clientId": "client-a", "targetId": "local:monitor-0", "ttl_ms": 20_000}),
        )
        .await;
    assert_eq!(lease_a["ok"], true);
    let id_a = lease_id_of(&lease_a["lease"]);
    assert_eq!(lease_a["lease"]["domain"], "local:desktop");
    assert_eq!(lease_a["lease"]["holder"]["client_id"], "client-a");
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["grant_owner"], "mcp");

    // Same domain: rejected as busy without touching the first lease.
    let busy = bridge
        .error(
            "acquireRemoteLease",
            json!({"clientId": "client-b", "targetId": "local:primary", "ttl_ms": 20_000}),
        )
        .await;
    assert_eq!(busy["code"], -32002);
    assert_eq!(busy["data"]["code"], "busy");
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["grant_owner"], "mcp", "first lease must stay active");

    // Different domain: allowed in parallel and paired with its real domain.
    let lease_b = bridge
        .result(
            "acquireRemoteLease",
            json!({"clientId": "client-b", "targetId": "pve:vm-7", "ttl_ms": 20_000}),
        )
        .await;
    assert_eq!(lease_b["ok"], true);
    let id_b = lease_id_of(&lease_b["lease"]);
    assert_ne!(id_a, id_b);
    assert_eq!(lease_b["lease"]["domain"], "pve:vm-7");
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["grant_owner"], "mcp", "local grant remains held");

    // Missing leaseId is a protocol error; unknown ids are no-ops.
    let missing = bridge.error("releaseRemoteLease", json!({})).await;
    assert_eq!(missing["code"], -32602);
    assert!(
        missing["message"]
            .as_str()
            .expect("message")
            .contains("releaseRemoteLease requires leaseId")
    );
    let unknown = bridge
        .result("releaseRemoteLease", json!({"leaseId": 9_999_999u64}))
        .await;
    assert_eq!(unknown["ok"], true);
    assert_eq!(unknown["released"], false);

    // Wrong client cannot release another holder's lease.
    let wrong_holder = bridge
        .result(
            "releaseRemoteLease",
            json!({"leaseId": id_a, "clientId": "client-b"}),
        )
        .await;
    assert_eq!(wrong_holder["released"], false);
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["grant_owner"], "mcp");

    // Exact id releases only that lease.
    let released_a = bridge
        .result("releaseRemoteLease", json!({"leaseId": id_a}))
        .await;
    assert_eq!(released_a["released"], true);
    let status = bridge.result("status", json!({})).await;
    assert!(
        status["session"].get("grant_owner").is_none_or(Value::is_null),
        "released local lease must clear the grant: {status}"
    );
    // A late duplicate release of A must not touch the still-held B.
    let stale = bridge
        .result("releaseRemoteLease", json!({"leaseId": id_a}))
        .await;
    assert_eq!(stale["released"], false);
    let released_b = bridge
        .result(
            "releaseRemoteLease",
            json!({"leaseId": id_b, "clientId": "client-b"}),
        )
        .await;
    assert_eq!(released_b["released"], true);

    // Re-acquiring after an exact release yields a fresh lease id.
    let lease_c = bridge
        .result(
            "acquireRemoteLease",
            json!({"clientId": "client-a", "targetId": "local:primary", "ttl_ms": 20_000}),
        )
        .await;
    let id_c = lease_id_of(&lease_c["lease"]);
    assert_ne!(id_c, id_a);
    let released_c = bridge
        .result("releaseRemoteLease", json!({"leaseId": id_c}))
        .await;
    assert_eq!(released_c["released"], true);

    // A remote-domain permit is never borrowed for local input: with only a
    // remote lease held, an ordinary local action still succeeds through the
    // ephemeral owner path and the remote lease remains independently releasable.
    let remote_only = bridge
        .result(
            "acquireRemoteLease",
            json!({"clientId": "remote-only", "targetId": "pve:vm-9", "ttl_ms": 20_000}),
        )
        .await;
    let id_remote = lease_id_of(&remote_only["lease"]);
    let moved = bridge.result("mouseMove", json!({"screenX": 5, "screenY": 6})).await;
    assert_eq!(moved["ok"], true);
    let released_remote = bridge
        .result("releaseRemoteLease", json!({"leaseId": id_remote}))
        .await;
    assert_eq!(released_remote["released"], true);
    drop(bridge);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = std::fs::remove_dir_all(&lock_root);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_actions_surface_jsonrpc_errors_without_fake_cursor() {
    let (mut bridge, _fake, desktop, _ready) = start_embedded().await;
    desktop.fail_clicks(true);
    desktop.fail_moves(true);
    desktop.fail_text(Some("boom"));

    // Driver failure on click: JSON-RPC error, no result and no fake cursor.
    let reply = bridge
        .request(
            "mouseClick",
            json!({"screenX": 100, "screenY": 120, "button": "left", "count": 1}),
        )
        .await;
    assert!(reply.get("result").is_none(), "failed click must not return a result: {reply}");
    let error = &reply["error"];
    assert_eq!(error["code"], -32006, "{error}");
    assert_eq!(error["data"]["code"], "action_failed", "{error}");
    assert_eq!(error["data"]["outcome"]["status"], "failed", "{error}");
    assert!(
        error["data"]["reason"]
            .as_str()
            .expect("reason")
            .contains("injected desktop failure"),
        "{error}"
    );
    assert!(error.get("cursor").is_none() && error["data"].get("cursor").is_none());
    let attempts = desktop.attempts();
    assert_eq!(attempts.len(), 1, "a failed click is attempted once");
    assert!(matches!(&attempts[0].1, Primitive::Click { point, .. } if pixel_of(point) == (100, 120)));
    assert!(desktop.applied().is_empty());

    let reply = bridge
        .request("mouseMove", json!({"screenX": 10, "screenY": 20}))
        .await;
    assert!(reply.get("result").is_none());
    assert_eq!(reply["error"]["code"], -32006);
    assert_eq!(reply["error"]["data"]["code"], "action_failed");
    assert!(
        reply["error"]["data"]["reason"]
            .as_str()
            .expect("reason")
            .contains("injected desktop failure")
    );

    // First step of typeText(submit) fails: no Enter key is ever attempted.
    let reply = bridge
        .request("typeText", json!({"text": "boom", "submit": true}))
        .await;
    assert!(reply.get("result").is_none());
    assert_eq!(reply["error"]["code"], -32006);
    assert_eq!(reply["error"]["data"]["code"], "action_failed");
    let attempts = desktop.attempts();
    assert!(
        matches!(&attempts.last().expect("text attempt").1, Primitive::Text(text) if text == "boom"),
        "last attempt must be the failed text: {attempts:?}"
    );
    assert!(
        !attempts
            .iter()
            .any(|(_, primitive)| matches!(primitive, Primitive::Key { .. })),
        "failed first step must not send Enter: {attempts:?}"
    );
    assert!(desktop.applied().is_empty());

    // Second step (Enter) fails: the text prefix was genuinely delivered and
    // the Enter failure is surfaced as an error.
    desktop.fail_text(None);
    desktop.fail_enter(true);
    let reply = bridge
        .request("typeText", json!({"text": "ok", "submit": true}))
        .await;
    assert!(reply.get("result").is_none());
    assert_eq!(reply["error"]["code"], -32006);
    assert_eq!(reply["error"]["data"]["code"], "action_failed");
    assert_eq!(reply["error"]["data"]["outcome"]["status"], "failed");
    let attempts = desktop.attempts();
    let tail = &attempts[attempts.len() - 2..];
    assert!(matches!(&tail[0].1, Primitive::Text(text) if text == "ok"));
    assert!(matches!(&tail[1].1, Primitive::Key { chord } if chord == &vec!["Enter".to_owned()]));
    let applied = desktop.applied();
    assert!(
        applied
            .iter()
            .any(|(_, primitive)| matches!(primitive, Primitive::Text(text) if text == "ok")),
        "first step prefix must be preserved as actually applied: {applied:?}"
    );
    assert!(
        !applied
            .iter()
            .any(|(_, primitive)| matches!(primitive, Primitive::Key { .. })),
        "failed Enter must not be recorded as applied: {applied:?}"
    );

    // Recovery: once the driver accepts input again, actions succeed without
    // fabricating a received cursor.
    desktop.fail_clicks(false);
    desktop.fail_moves(false);
    desktop.fail_enter(false);
    let moved = bridge.result("mouseMove", json!({"screenX": 33, "screenY": 44})).await;
    assert_eq!(moved["ok"], true);
    assert_eq!(moved["requestedPoint"], json!({"x": 33, "y": 44}));
    assert!(moved.get("cursor").is_none());
}

struct NackBackend;

impl NackBackend {
    fn snapshot(&self) -> StatusSnapshot {
        StatusSnapshot {
            session: ControlStatus {
                state: SessionState::Ready,
                session_id: "nack-session".into(),
                generation_id: 1,
                scene_revision: 0,
                observation_id: Some(1),
                next_seq: 1,
                review_id: None,
                execution_epoch: ExecutionEpoch(1),
                grant_owner: None,
            },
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
        }
    }
}

impl BridgeBackend for NackBackend {
    fn mode(&self) -> BackendMode {
        BackendMode::Embedded
    }

    fn status(&self) -> BoxFuture<'_, Result<StatusSnapshot, BridgeError>> {
        Box::pin(async move { Ok(self.snapshot()) })
    }

    fn observe(&self, _request: CaptureRequest) -> BoxFuture<'_, Result<ObservationFrame, BridgeError>> {
        Box::pin(async move {
            Ok(ObservationFrame {
                observation_id: 1,
                bounds: cua_contract::Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
                frame: Arc::new(RgbaImage::new(2, 2)),
                monitors: Vec::new(),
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
    ) -> BoxFuture<'_, Result<cua_contract::LeaseToken, BridgeError>> {
        Box::pin(async { Err(BridgeError::Unsupported("lease unused in nack test".into())) })
    }

    fn release_lease(&self, _lease: cua_contract::LeaseToken) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async { Ok(()) })
    }

    fn submit(
        &self,
        _lease: Option<cua_contract::LeaseToken>,
        _envelope: cua_contract::Envelope,
        _action: cua_contract::CoreAction,
    ) -> BoxFuture<'_, Result<SubmitOutcome, BridgeError>> {
        Box::pin(async move {
            Ok(SubmitOutcome::Nack {
                reason: "stale session or generation".into(),
                current_generation: 2,
                current_revision: 3,
            })
        })
    }

    fn update_coexistence(
        &self,
        _policy: cua_contract::CoexistencePolicy,
    ) -> BoxFuture<'_, Result<cua_contract::CoexistencePolicy, BridgeError>> {
        Box::pin(async move { Ok(DEFAULT_COEXISTENCE) })
    }

    fn stop(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move { Ok(self.snapshot().session) })
    }

    fn pause(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move { Ok(self.snapshot().session) })
    }

    fn resume(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async move { Ok(self.snapshot().session) })
    }

    fn list_windows(&self, _query: String) -> BoxFuture<'_, Result<Vec<WindowEntry>, BridgeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn focus_window(&self, id: String) -> BoxFuture<'_, Result<WindowEntry, BridgeError>> {
        Box::pin(async move { Err(BridgeError::Unsupported(format!("focus unused ({id})"))) })
    }

    fn restore_window(&self, id: String) -> BoxFuture<'_, Result<WindowEntry, BridgeError>> {
        Box::pin(async move { Err(BridgeError::Unsupported(format!("restore unused ({id})"))) })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async { Ok(()) })
    }

    fn clipboard_get(&self) -> BoxFuture<'_, Result<String, BridgeError>> {
        Box::pin(async { Err(BridgeError::Unsupported("clipboard unused".into())) })
    }

    fn clipboard_set(&self, _text: String) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async { Err(BridgeError::Unsupported("clipboard unused".into())) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nack_actions_surface_action_nack_without_fake_cursor() {
    let (mut bridge, _ready) = KikiHarness::start(Arc::new(NackBackend)).await;
    for (method, params) in [
        (
            "mouseClick",
            json!({"screenX": 20, "screenY": 30, "button": "left", "count": 1}),
        ),
        ("mouseMove", json!({"screenX": 20, "screenY": 30})),
    ] {
        let reply = bridge.request(method, params).await;
        assert!(reply.get("result").is_none(), "{method}: {reply}");
        let error = &reply["error"];
        assert_eq!(error["code"], -32006, "{method}: {error}");
        assert_eq!(error["data"]["code"], "action_nack", "{method}: {error}");
        assert_eq!(error["data"]["reason"], "stale session or generation", "{method}: {error}");
        assert_eq!(error["data"]["outcome"]["status"], "nack", "{method}: {error}");
        assert_eq!(error["data"]["outcome"]["current_generation"], 2, "{method}: {error}");
        assert_eq!(error["data"]["outcome"]["current_revision"], 3, "{method}: {error}");
        assert!(error.get("cursor").is_none(), "{method}: {error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_declares_window_and_som_unsupported_and_wires_accessibility_envelope() {
    let (mut bridge, _fake, desktop, ready) = start_embedded().await;
    assert_capabilities(&ready["params"]["capabilities"]);
    let token = ready["params"]["humanPanelToken"]
        .as_str()
        .expect("panel token")
        .to_owned();
    let status = bridge.result("status", json!({})).await;
    assert_capabilities(&status["capabilities"]);
    assert!(!status.to_string().contains(&token));
    let pong = bridge.result("ping", json!({})).await;
    assert!(!pong.to_string().contains(&token));

    let hwnd = bridge.error("capture", json!({"hwnd": "0x123"})).await;
    assert_eq!(hwnd["code"], -32004);
    assert_eq!(hwnd["data"]["code"], "unsupported");
    assert!(
        hwnd["message"]
            .as_str()
            .expect("message")
            .contains("window-targeted capture")
    );

    let som = bridge.error("capture", json!({"overlay": "som"})).await;
    assert_eq!(som["code"], -32004);
    assert_eq!(som["data"]["code"], "unsupported");
    assert_eq!(
        som["message"],
        "unsupported: som overlay is not supported by cua-kiki-bridge without a perception/a11y backend"
    );

    // Accessibility capture is wired through the desktop backend now; the
    // preview path still returns the bounded envelope shape.
    let accessibility = bridge
        .result("capture", json!({"includeAccessibility": true, "preview": true}))
        .await;
    assert!(accessibility["accessibility"].is_array());
    assert!(accessibility.get("accessibilitySummary").is_some());
    assert!(accessibility.get("observationId").is_some());
    assert_eq!(accessibility["derivedFromSource"], false);

    // Explicit false / supported overlays still capture normally and previews
    // never publish an execution observation.
    let plain = bridge
        .result("capture", json!({"includeAccessibility": false, "preview": true}))
        .await;
    assert!(plain["imageBase64"].is_string());
    let grid = bridge
        .result("capture", json!({"overlay": "grid", "format": "jpeg", "preview": true}))
        .await;
    assert_eq!(grid["mimeType"], "image/jpeg");
    let status = bridge.result("status", json!({})).await;
    assert!(status["session"]["observation_id"].is_null());
    assert!(desktop.attempts().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn bridge_mcp_cancelled_notification_drops_stalled_embedded_capture() {
    let inner = FakeDesktop::new();
    let desktop = RecordingDesktop::new(inner);
    desktop.stall_observes(true);
    let backend: Arc<dyn BridgeBackend> = Arc::new(
        EmbeddedBackend::start_with_desktop(Arc::new(desktop.clone()), EmbeddedOptions::default())
            .await
            .expect("start embedded owner"),
    );
    let mut mcp = McpHarness::start(Arc::clone(&backend));
    fill_mcp_overflow(
        &mut mcp,
        json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "tools/call",
            "params": {"name": "desktop_observe", "arguments": {}},
        }),
    )
    .await;
    wait_for_observe(&desktop, 1).await;
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {"requestId": 0},
    }))
    .await;

    let outcome = tokio::time::timeout(Duration::from_secs(1), async {
        let active = mcp.read().await;
        assert_eq!(active["id"], 0);
        assert_eq!(active["error"]["code"], -32001);
        assert_eq!(active["error"]["data"]["state"], "terminated");
        assert!(active.get("result").is_none(), "preempted observe must not return a result");
        assert_no_image_frame(&active);
        for id in 1..=32i64 {
            let reply = mcp.read().await;
            assert_eq!(reply["id"], id, "queued status order: {reply}");
            assert_eq!(reply["result"]["isError"], false);
            assert_eq!(reply["result"]["structuredContent"]["state"], "terminated");
            let observation_id = reply["result"]["structuredContent"]
                .get("observation_id")
                .cloned()
                .unwrap_or(Value::Null);
            assert!(
                observation_id.is_null(),
                "cancelled capture must not publish an observation: {reply}"
            );
            assert_no_image_frame(&reply);
        }
    })
    .await;
    assert!(outcome.is_ok(), "cancel must preempt a stalled embedded capture within 1s");

    let status = backend.status().await.expect("status after cancel");
    assert_eq!(status.session.state, SessionState::Terminated);
    assert!(
        status.session.observation_id.is_none(),
        "cancelled capture must not publish an observation: {status:?}"
    );
    assert_eq!(desktop.observe_count(), 1, "the capture was actually attempted");
    assert!(desktop.attempts().is_empty());
    mcp.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bridge_mcp_session_stop_drops_stalled_embedded_capture_and_orders_stop_last() {
    let inner = FakeDesktop::new();
    let desktop = RecordingDesktop::new(inner);
    desktop.stall_observes(true);
    let backend: Arc<dyn BridgeBackend> = Arc::new(
        EmbeddedBackend::start_with_desktop(Arc::new(desktop.clone()), EmbeddedOptions::default())
            .await
            .expect("start embedded owner"),
    );
    let mut mcp = McpHarness::start(Arc::clone(&backend));
    fill_mcp_overflow(
        &mut mcp,
        json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "tools/call",
            "params": {"name": "desktop_observe", "arguments": {}},
        }),
    )
    .await;
    wait_for_observe(&desktop, 1).await;
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 40,
        "method": "tools/call",
        "params": {"name": "session_stop", "arguments": {}},
    }))
    .await;

    let outcome = tokio::time::timeout(Duration::from_secs(1), async {
        let active = mcp.read().await;
        assert_eq!(active["id"], 0);
        assert_eq!(active["error"]["code"], -32001);
        assert_eq!(active["error"]["data"]["state"], "terminated");
        assert!(active.get("result").is_none(), "preempted observe must not return a result");
        assert_no_image_frame(&active);
        for id in 1..=32i64 {
            let reply = mcp.read().await;
            assert_eq!(reply["id"], id, "queued status order: {reply}");
            assert_eq!(reply["result"]["isError"], false);
            assert_eq!(reply["result"]["structuredContent"]["state"], "terminated");
            assert_no_image_frame(&reply);
        }
        let stop_reply = mcp.read().await;
        assert_eq!(stop_reply["id"], 40, "stop reply must be serialized last");
        assert_eq!(stop_reply["result"]["isError"], false);
        assert_eq!(stop_reply["result"]["structuredContent"]["state"], "terminated");
        let observation_id = stop_reply["result"]["structuredContent"]
            .get("observation_id")
            .cloned()
            .unwrap_or(Value::Null);
        assert!(
            observation_id.is_null(),
            "stopped capture must not publish an observation: {stop_reply}"
        );
        assert_no_image_frame(&stop_reply);
    })
    .await;
    assert!(outcome.is_ok(), "session_stop must preempt a stalled embedded capture within 1s");

    let status = backend.status().await.expect("status after stop");
    assert_eq!(status.session.state, SessionState::Terminated);
    assert!(
        status.session.observation_id.is_none(),
        "stopped capture must not publish an observation: {status:?}"
    );
    assert_eq!(desktop.observe_count(), 1, "the capture was actually attempted");
    assert!(desktop.attempts().is_empty());
    mcp.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_expected_generation_and_epoch_are_rejected_without_resign() {
    let (mut bridge, _fake, desktop, ready) = start_embedded().await;
    let token = ready["params"]["humanPanelToken"]
        .as_str()
        .expect("panel token")
        .to_owned();
    let initial = bridge.result("status", json!({})).await;
    assert_eq!(initial["session"]["state"], "ready");
    let gen1 = initial["session"]["generation_id"]
        .as_u64()
        .expect("initial generation id");
    let epoch1 = initial["session"]["execution_epoch"]
        .as_u64()
        .expect("initial execution epoch");

    let stale_gen = gen1 + 7;
    let stale_epoch = epoch1 + 7;
    let stale = bridge
        .error(
            "mouseClick",
            json!({
                "screenX": 10,
                "screenY": 20,
                "button": "left",
                "count": 1,
                "expectedGenerationId": stale_gen,
                "expectedExecutionEpoch": stale_epoch,
            }),
        )
        .await;
    assert_eq!(stale["code"], -32006, "{stale}");
    assert_eq!(stale["data"]["code"], "action_nack", "{stale}");
    assert_eq!(stale["data"]["reason"], "stale generation or execution epoch", "{stale}");
    assert_eq!(stale["data"]["outcome"]["status"], "nack", "{stale}");
    assert_eq!(
        stale["data"]["outcome"]["reason"],
        "stale generation or execution epoch",
        "{stale}"
    );
    assert_eq!(stale["data"]["outcome"]["current_generation"], gen1, "{stale}");
    assert!(desktop.attempts().is_empty(), "stale click must not reach the driver");

    // snake_case spellings and non-action mutations share the same fence.
    for (method, params) in [
        (
            "mouseMove",
            json!({"screenX": 12, "screenY": 14, "expected_generation_id": stale_gen}),
        ),
        (
            "keyChord",
            json!({"keys": ["Control", "c"], "expected_execution_epoch": stale_epoch}),
        ),
        ("focusWindow", json!({"hwnd": "0x1001", "expectedGenerationId": stale_gen})),
        (
            "restoreWindow",
            json!({"hwnd": "0x1001", "expectedExecutionEpoch": stale_epoch}),
        ),
        (
            "clipboardSet",
            json!({"text": "must-not-write", "expectedGenerationId": stale_gen}),
        ),
        (
            "executeBatch",
            json!({
                "sourceObservationId": 1,
                "coordinateMode": "target_pixels",
                "steps": [{"kind": "move", "x": 10, "y": 10}],
                "expected_execution_epoch": stale_epoch,
            }),
        ),
    ] {
        let error = bridge.error(method, params).await;
        assert_eq!(error["code"], -32006, "{method}: {error}");
        assert_eq!(error["data"]["code"], "action_nack", "{method}: {error}");
        assert_eq!(
            error["data"]["reason"],
            "stale generation or execution epoch",
            "{method}: {error}"
        );
        assert_eq!(error["data"]["outcome"]["current_generation"], gen1, "{method}: {error}");
    }
    assert!(desktop.attempts().is_empty(), "stale mutations must do zero driver I/O");
    assert!(desktop.focus_calls().is_empty(), "stale focus must do zero driver I/O");

    // A verified human-panel caller carrying a stale fence is rejected too.
    let stale_human = bridge
        .error(
            "mouseClick",
            json!({
                "screenX": 10,
                "screenY": 20,
                "button": "left",
                "count": 1,
                "humanPanelToken": token.clone(),
                "expectedGenerationId": stale_gen,
            }),
        )
        .await;
    assert_eq!(stale_human["code"], -32006, "{stale_human}");
    assert_eq!(stale_human["data"]["code"], "action_nack", "{stale_human}");
    assert!(desktop.attempts().is_empty(), "stale human click must not reach the driver");
    assert_eq!(desktop.observe_count(), 0);

    // Matching fence succeeds.
    let first = bridge
        .result(
            "mouseClick",
            json!({
                "screenX": 10,
                "screenY": 20,
                "button": "left",
                "count": 1,
                "expectedGenerationId": gen1,
                "expectedExecutionEpoch": epoch1,
            }),
        )
        .await;
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(desktop.attempts().len(), 1);

    // Out-of-band stop -> human-panel resume is a real takeover boundary: old
    // fences from before the resume are rejected instead of re-signed.
    let stopped = bridge.result("stop", json!({})).await;
    assert_eq!(stopped["state"], "terminated", "{stopped}");
    let resumed = bridge.result("resume", json!({"humanPanelToken": token})).await;
    assert_eq!(resumed["state"], "ready", "{resumed}");
    let after = bridge.result("status", json!({})).await;
    let gen2 = after["session"]["generation_id"]
        .as_u64()
        .expect("post-resume generation id");
    let epoch2 = after["session"]["execution_epoch"]
        .as_u64()
        .expect("post-resume execution epoch");
    assert!(gen2 > gen1, "resume must advance generation: {after}");
    assert!(epoch2 > epoch1, "resume must advance execution epoch: {after}");

    let stale_after = bridge
        .error(
            "mouseClick",
            json!({
                "screenX": 10,
                "screenY": 20,
                "button": "left",
                "count": 1,
                "expectedGenerationId": gen1,
                "expectedExecutionEpoch": epoch1,
            }),
        )
        .await;
    assert_eq!(stale_after["code"], -32006, "{stale_after}");
    assert_eq!(stale_after["data"]["code"], "action_nack", "{stale_after}");
    assert_eq!(
        stale_after["data"]["outcome"]["current_generation"], gen2,
        "{stale_after}"
    );
    assert_eq!(
        desktop.attempts().len(),
        1,
        "stale post-resume batch must not touch the driver"
    );

    let second = bridge
        .result(
            "mouseClick",
            json!({
                "screenX": 10,
                "screenY": 20,
                "button": "left",
                "count": 1,
                "expectedGenerationId": gen2,
                "expectedExecutionEpoch": epoch2,
            }),
        )
        .await;
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(desktop.attempts().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn cross_process_domain_lock_serializes_local_and_remote_leases() {
    let root = std::env::temp_dir().join(format!("cua-kiki-domain-lock-{}", uuid::Uuid::new_v4()));
    let backend_a = EmbeddedBackend::start_with_desktop(
        Arc::new(RecordingDesktop::new(FakeDesktop::new())),
        EmbeddedOptions::default(),
    )
    .await
    .expect("start embedded owner A")
    .with_lock_root(root.clone());
    let backend_b = EmbeddedBackend::start_with_desktop(
        Arc::new(RecordingDesktop::new(FakeDesktop::new())),
        EmbeddedOptions::default(),
    )
    .await
    .expect("start embedded owner B")
    .with_lock_root(root.clone());
    let holder = |id: &str| ClientIdentity::new(id, GrantOwner::Mcp, None);

    // Local desktop domain: two independent embedded instances cannot both hold it.
    let local = InputDomain::local_desktop();
    let lease_local_a = backend_a
        .acquire_lease(holder("client-a"), Some(20_000), Some(local.clone()))
        .await
        .expect("first local lease");
    assert_eq!(lease_local_a.domain, local);
    let busy_local = backend_b
        .acquire_lease(holder("client-b"), Some(20_000), Some(local.clone()))
        .await
        .expect_err("second independent instance must be denied the same local domain");
    assert!(
        matches!(busy_local, BridgeError::Busy(GrantOwner::Mcp)),
        "unexpected: {busy_local:?}"
    );
    backend_a
        .release_lease(lease_local_a)
        .await
        .expect("release local lease A");
    let lease_local_b = backend_b
        .acquire_lease(holder("client-b"), Some(20_000), Some(local.clone()))
        .await
        .expect("second instance may acquire after release");
    backend_b
        .release_lease(lease_local_b)
        .await
        .expect("release local lease B");

    // Remote domain: serialized across instances, concurrent across domains.
    let isolated = InputDomain::new("remote:r2-isolated");
    let other = InputDomain::new("remote:r2-other");
    let lease_remote_a = backend_a
        .acquire_lease(holder("client-a"), Some(20_000), Some(isolated.clone()))
        .await
        .expect("first remote lease");
    assert_eq!(lease_remote_a.domain, isolated);
    let busy_remote = backend_b
        .acquire_lease(holder("client-b"), Some(20_000), Some(isolated.clone()))
        .await
        .expect_err("second instance must be denied the same remote domain");
    assert!(
        matches!(busy_remote, BridgeError::Busy(GrantOwner::Mcp)),
        "unexpected: {busy_remote:?}"
    );
    let lease_other_b = backend_b
        .acquire_lease(holder("client-b"), Some(20_000), Some(other.clone()))
        .await
        .expect("different remote domain may be held concurrently");
    assert_eq!(lease_other_b.domain, other);

    // A stale/foreign release from the wrong instance or holder never drops
    // another instance's lock: A's token shares the fake lease-id sequence slot
    // with B's other-domain lease, yet B must keep holding its own domain.
    let wrong_release = backend_b.release_lease(lease_remote_a.clone()).await;
    assert!(
        wrong_release.is_ok(),
        "foreign token release is a harmless no-op: {wrong_release:?}"
    );
    let third = EmbeddedBackend::start_with_desktop(
        Arc::new(RecordingDesktop::new(FakeDesktop::new())),
        EmbeddedOptions::default(),
    )
    .await
    .expect("start embedded owner C")
    .with_lock_root(root.clone());
    let busy_other = third
        .acquire_lease(holder("client-c"), Some(20_000), Some(other.clone()))
        .await
        .expect_err("B must still hold its other-domain lock after a foreign release attempt");
    assert!(
        matches!(busy_other, BridgeError::Busy(GrantOwner::Mcp)),
        "unexpected: {busy_other:?}"
    );

    backend_a
        .release_lease(lease_remote_a)
        .await
        .expect("release remote lease A");
    let lease_remote_b = backend_b
        .acquire_lease(holder("client-b"), Some(20_000), Some(isolated.clone()))
        .await
        .expect("second instance may acquire the remote domain after release");
    assert_ne!(lease_remote_b.lease_id, lease_other_b.lease_id);
    let busy_again = backend_a
        .acquire_lease(holder("client-a"), Some(20_000), Some(isolated.clone()))
        .await
        .expect_err("first instance must be denied while the second holds the remote domain");
    assert!(
        matches!(busy_again, BridgeError::Busy(GrantOwner::Mcp)),
        "unexpected: {busy_again:?}"
    );

    // Terminated session refuses every new lease, including remote domains never held.
    let stopped = backend_a.stop().await.expect("stop embedded owner A");
    assert_eq!(stopped.state, SessionState::Terminated);
    let after_stop = InputDomain::new("remote:r2-after-stop");
    let blocked = backend_a
        .acquire_lease(holder("client-a"), Some(20_000), Some(after_stop.clone()))
        .await
        .expect_err("terminated core must refuse new remote leases");
    assert!(
        matches!(blocked, BridgeError::Blocked(SessionState::Terminated)),
        "unexpected: {blocked:?}"
    );
    backend_b.stop().await.expect("stop embedded owner B");
    let blocked_b = backend_b
        .acquire_lease(holder("client-b"), Some(20_000), Some(after_stop))
        .await
        .expect_err("terminated core B must refuse new remote leases");
    assert!(matches!(blocked_b, BridgeError::Blocked(_)), "unexpected: {blocked_b:?}");

    // Dropping an instance without explicit release must still drop its OS locks.
    drop(backend_b);
    drop(third);
    let survivor = EmbeddedBackend::start_with_desktop(
        Arc::new(RecordingDesktop::new(FakeDesktop::new())),
        EmbeddedOptions::default(),
    )
    .await
    .expect("start embedded owner D")
    .with_lock_root(root.clone());
    let lease_survivor = survivor
        .acquire_lease(holder("client-d"), Some(20_000), Some(isolated.clone()))
        .await
        .expect("dropped instance must release its domain lock");
    survivor
        .release_lease(lease_survivor)
        .await
        .expect("release survivor lease");
    drop(survivor);
    drop(backend_a);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_queued_observe_is_dropped_without_capture_or_observation() {
    let desktop = RecordingDesktop::new(FakeDesktop::new());
    desktop.gate_observes(true);
    let backend: Arc<dyn BridgeBackend> = Arc::new(
        EmbeddedBackend::start_with_desktop(Arc::new(desktop.clone()), EmbeddedOptions::default())
            .await
            .expect("start embedded owner"),
    );
    let mut mcp = McpHarness::start(Arc::clone(&backend));

    // Warm-up so the batch runs against a known ready session.
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/call",
        "params": {"name": "session_status", "arguments": {}},
    }))
    .await;
    let warmup = mcp.read().await;
    assert_eq!(warmup["id"], 99, "{warmup}");
    assert_eq!(warmup["result"]["isError"], false, "{warmup}");
    assert_eq!(warmup["result"]["structuredContent"]["state"], "ready", "{warmup}");

    // One batch: id0 observe is active (gated), id1 observe queues, cancel
    // requestId=1 removes id1 in place before execution, id3 status + 31 pings
    // fill the 32 pending slots, and overflow ping id100 synchronizes the read.
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "tools/call",
        "params": {"name": "desktop_observe", "arguments": {}},
    }))
    .await;
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "desktop_observe", "arguments": {}},
    }))
    .await;
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {"requestId": 1},
    }))
    .await;
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "session_status", "arguments": {}},
    }))
    .await;
    for id in 4..=34i64 {
        mcp.send(&json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}))
            .await;
    }
    mcp.send(&json!({"jsonrpc": "2.0", "id": 100, "method": "ping", "params": {}}))
        .await;

    // id100 overload is written while active id0 is still gated: reading it
    // proves the cancellation was already ingested by the read branch.
    let overload = mcp.read().await;
    assert_eq!(overload["id"], 100, "{overload}");
    assert_eq!(overload["error"]["code"], -32003, "{overload}");
    wait_for_observe(&desktop, 1).await;
    assert_eq!(
        desktop.observe_count(),
        1,
        "only the active observe may reach the desktop before release"
    );
    desktop.release_observes();

    // FIFO: active id0 result first, then the in-place cancelled id1 error,
    // then id3 status, then the 31 queued pings.
    let active = mcp.read().await;
    assert_eq!(active["id"], 0, "{active}");
    assert_eq!(active["result"]["isError"], false, "{active}");
    let content = active["result"]["content"]
        .as_array()
        .expect("observe content array");
    assert_eq!(content.len(), 2, "{active}");
    assert_eq!(content[0]["type"], "text", "{active}");
    let meta: Value = serde_json::from_str(content[0]["text"].as_str().expect("observe meta text"))
        .expect("observe meta json");
    assert_eq!(meta["observation_id"], 1, "{meta}");
    assert_eq!(content[1]["type"], "image", "{active}");
    assert_eq!(content[1]["mimeType"], "image/jpeg", "{active}");
    assert!(
        content[1]["data"].as_str().is_some_and(|data| !data.is_empty()),
        "active observe must carry its image"
    );

    let cancelled = mcp.read().await;
    assert_eq!(cancelled["id"], 1, "{cancelled}");
    assert_eq!(cancelled["error"]["code"], -32001, "{cancelled}");
    assert_eq!(cancelled["error"]["data"]["state"], "cancelled", "{cancelled}");
    assert!(cancelled.get("result").is_none(), "{cancelled}");
    assert_no_image_frame(&cancelled);

    let status = mcp.read().await;
    assert_eq!(status["id"], 3, "{status}");
    assert_eq!(status["result"]["isError"], false, "{status}");
    assert_eq!(status["result"]["structuredContent"]["state"], "ready", "{status}");
    assert_eq!(status["result"]["structuredContent"]["observation_id"], 1, "{status}");
    assert_no_image_frame(&status);

    for id in 4..=34i64 {
        let reply = mcp.read().await;
        assert_eq!(reply["id"], id, "queued ping order: {reply}");
        assert_eq!(reply["result"], json!({}), "{reply}");
    }

    assert_eq!(
        desktop.observe_count(),
        1,
        "the cancelled queued observe must never touch the desktop"
    );
    assert!(desktop.attempts().is_empty());
    let final_status = backend.status().await.expect("status after queued cancel");
    assert_eq!(
        final_status.session.state,
        SessionState::Ready,
        "a queued-request cancel must not stop the active session"
    );
    assert_eq!(final_status.session.observation_id, Some(1));
    mcp.finish().await;
}
