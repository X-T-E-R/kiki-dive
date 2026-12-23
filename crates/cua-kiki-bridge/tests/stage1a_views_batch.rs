//! Stage 1A integration tests: `ObserveView` (same-frame zoom + bounded
//! accessibility) and `CoreAction::Batch` over the real embedded core owner.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, AtomicUsize, Ordering},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use cua_contract::{
    AxNodeSummary, AxStatus, AxSummary, CaptureRequest, CoordMapper, HeldInputs, MonitorInfo, NormPoint, Rect,
    WindowInfo,
};
use cua_kiki_bridge::backend::{BridgeBackend, EmbeddedBackend, EmbeddedOptions};
use cua_kiki_bridge::protocol::{ProtocolError, serve_kiki};
use deskdive::control::ActionPacing;
use deskdive::desktop::{
    Capabilities, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate, InputEvent, Observation, Primitive,
    Receipt,
};
use deskdive::frame::SharedSourceFramePool;
use futures::future::BoxFuture as DesktopFuture;
use futures::stream::BoxStream;
use image::{Rgba, RgbaImage};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct TestDesktop {
    inner: FakeDesktop,
    ax: Arc<Mutex<Option<AxSummary>>>,
    ax_calls: Arc<AtomicUsize>,
    ax_max_nodes: Arc<AtomicU32>,
    ax_window_id: Arc<Mutex<Option<String>>>,
    apply_calls: Arc<AtomicUsize>,
    fail_apply_at: Arc<AtomicUsize>,
}

impl TestDesktop {
    fn new(inner: FakeDesktop) -> Self {
        Self {
            inner,
            ax: Arc::new(Mutex::new(None)),
            ax_calls: Arc::new(AtomicUsize::new(0)),
            ax_max_nodes: Arc::new(AtomicU32::new(0)),
            ax_window_id: Arc::new(Mutex::new(None)),
            apply_calls: Arc::new(AtomicUsize::new(0)),
            fail_apply_at: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn set_accessibility(&self, summary: Option<AxSummary>) {
        *self.ax.lock().expect("ax lock") = summary;
    }

    fn fail_apply_at(&self, call: usize) {
        self.fail_apply_at.store(call, Ordering::SeqCst);
    }

    fn apply_gate(&self) -> Result<(), DesktopError> {
        let call = self.apply_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let fail_at = self.fail_apply_at.load(Ordering::SeqCst);
        if fail_at > 0 && call == fail_at {
            return Err(DesktopError::Backend("injected batch failure".into()));
        }
        Ok(())
    }
}

impl DesktopBackend for TestDesktop {
    fn observe(&self, request: CaptureRequest) -> DesktopFuture<'_, Result<Observation, DesktopError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.observe(request).await })
    }

    fn observe_passive(&self, request: CaptureRequest) -> DesktopFuture<'_, Result<Observation, DesktopError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.observe_passive(request).await })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> DesktopFuture<'_, Result<Receipt, DesktopError>> {
        if let Err(error) = self.apply_gate() {
            return Box::pin(async move { Err(error) });
        }
        let inner = self.inner.clone();
        Box::pin(async move { inner.apply(observation_id, primitive, cancellation_token).await })
    }

    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: ActionPacing,
        cancellation_token: CancellationToken,
    ) -> DesktopFuture<'_, Result<Receipt, DesktopError>> {
        if let Err(error) = self.apply_gate() {
            return Box::pin(async move { Err(error) });
        }
        let inner = self.inner.clone();
        Box::pin(async move {
            inner
                .apply_paced(observation_id, primitive, pacing, cancellation_token)
                .await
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
        let inner = self.inner.clone();
        let id = id.to_owned();
        Box::pin(async move { inner.focus_window_by_id(&id).await })
    }

    fn source_frame_pool(&self) -> Option<Arc<SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn held_inputs(&self) -> HeldInputs {
        self.inner.held_inputs()
    }

    fn accessibility_summary(&self, window_id: Option<&str>, max_nodes: u32) -> DesktopFuture<'_, AxSummary> {
        self.ax_calls.fetch_add(1, Ordering::SeqCst);
        self.ax_max_nodes.store(max_nodes, Ordering::SeqCst);
        *self.ax_window_id.lock().expect("ax window lock") = window_id.map(str::to_owned);
        let mut summary = self.ax.lock().expect("ax lock").clone().unwrap_or_else(|| AxSummary {
            status: AxStatus::Unavailable,
            detail: Some("no test accessibility tree configured".into()),
            ..Default::default()
        });
        if summary.window_id.is_none() {
            summary.window_id = window_id.map(str::to_owned);
        }
        Box::pin(async move { summary })
    }
}

struct KikiHarness {
    input: DuplexStream,
    output: BufReader<DuplexStream>,
    task: tokio::task::JoinHandle<Result<(), ProtocolError>>,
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
            task,
            next_id: 0,
        };
        let ready = harness.read_line().await.expect("bridge must announce readiness first");
        (harness, ready)
    }

    async fn read_line(&mut self) -> Option<Value> {
        let mut line = String::new();
        let read = self.output.read_line(&mut line).await.expect("read reply");
        if read == 0 {
            return None;
        }
        Some(serde_json::from_str(&line).expect("reply must be pure JSON"))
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
        let reply = self.read_line().await.expect("bridge closed unexpectedly");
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

fn patterned_frame(width: u32, height: u32) -> RgbaImage {
    let mut frame = RgbaImage::new(width, height);
    for (x, y, pixel) in frame.enumerate_pixels_mut() {
        *pixel = Rgba([
            (x % 251) as u8,
            (y % 241) as u8,
            ((x * 3 + y * 5) % 239) as u8,
            255,
        ]);
    }
    frame
}

fn active_window() -> WindowInfo {
    WindowInfo {
        id: "0x1001".into(),
        title: "Notes - Editor".into(),
        app: Some("editor.exe".into()),
        editable: Some(true),
        bounds: Some(Rect {
            x: 10,
            y: 20,
            width: 300,
            height: 150,
        }),
    }
}

fn monitor(id: &str, bounds: Rect) -> MonitorInfo {
    MonitorInfo {
        id: id.into(),
        bounds,
        scale_factor: 1.0,
        primary: true,
        work_area: None,
    }
}

async fn start_desktop(desktop: TestDesktop) -> (KikiHarness, TestDesktop, Value) {
    let backend = EmbeddedBackend::start_with_desktop(Arc::new(desktop.clone()), EmbeddedOptions::default())
        .await
        .expect("start embedded owner")
        .with_lock_root(std::env::temp_dir().join(format!("cua-kiki-stage1a-{}", uuid::Uuid::new_v4())));
    let (harness, ready) = KikiHarness::start(Arc::new(backend)).await;
    (harness, desktop, ready)
}

fn standard_desktop(width: u32, height: u32) -> TestDesktop {
    let fake = FakeDesktop::with_monitors(vec![monitor(
        "primary",
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
    )])
    .expect("fake desktop");
    fake.set_frame(patterned_frame(width, height)).expect("set frame");
    fake.set_active_window(Some(active_window()));
    TestDesktop::new(fake)
}

#[tokio::test(flavor = "multi_thread")]
async fn same_frame_zoom_derives_from_source_without_advancing_observation_id() {
    let desktop = standard_desktop(320, 180);
    let (mut bridge, desktop, _ready) = start_desktop(desktop).await;

    let first = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "maxWidth": 320, "maxHeight": 180, "overlay": "none", "format": "png",
            }),
        )
        .await;
    assert_eq!(first["observationId"], 1);
    assert_eq!(first["derivedFromSource"], false);
    assert_eq!(first["sameFrameZoomAvailable"], true);
    assert_eq!(first["imageSize"], json!({"width": 320, "height": 180}));
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], 1);
    assert_eq!(desktop.inner.observations().len(), 1);

    // Same-frame derived view at 1:1 native resolution; the observation id
    // stays pinned to the source and no new pool slot is published.
    let zoomed = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "hasCrop": true, "cropX": 40, "cropY": 30, "cropW": 120, "cropH": 80,
                "maxWidth": 1280, "maxHeight": 900, "overlay": "none", "format": "png",
                "sourceObservationId": first["observationId"],
            }),
        )
        .await;
    assert_eq!(zoomed["observationId"], 1);
    assert_eq!(zoomed["derivedFromSource"], true);
    assert_eq!(zoomed["sameFrameZoomAvailable"], true);
    assert_eq!(zoomed["imageSize"], json!({"width": 120, "height": 80}));
    assert_eq!(
        zoomed["cropBounds"],
        json!({"x": 40, "y": 30, "width": 120, "height": 80})
    );
    let png = STANDARD
        .decode(zoomed["imageBase64"].as_str().expect("base64 payload"))
        .expect("decode base64 png");
    let decoded = image::load_from_memory(&png).expect("decode derived png").to_rgba8();
    assert_eq!(decoded.dimensions(), (120, 80));
    let source = patterned_frame(320, 180);
    assert_eq!(decoded.get_pixel(0, 0), source.get_pixel(40, 30));
    assert_eq!(decoded.get_pixel(119, 79), source.get_pixel(159, 109));

    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], 1, "derived view must not advance observation_id");
    assert_eq!(desktop.inner.observations().len(), 1, "derived view must not capture a new frame");

    // Unknown observation ids surface as stale_binding (-32005).
    let unknown = bridge
        .error(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "hasCrop": true, "cropX": 0, "cropY": 0, "cropW": 64, "cropH": 64,
                "sourceObservationId": 999,
            }),
        )
        .await;
    assert_eq!(unknown["code"], -32005, "unexpected stale error: {unknown}");
    assert_eq!(unknown["data"]["code"], "stale_binding");
    assert_eq!(unknown["data"]["ipc_code"], "stale_binding");
}

#[tokio::test(flavor = "multi_thread")]
async fn evicted_source_observation_id_reports_stale_binding() {
    let desktop = standard_desktop(64, 48);
    let (mut bridge, _desktop, _ready) = start_desktop(desktop).await;

    let full = json!({
        "hwnd": "", "originX": 0, "originY": 0, "targetW": 64, "targetH": 48,
        "maxWidth": 64, "maxHeight": 48, "overlay": "none", "format": "png",
    });
    let first = bridge.result("capture", full.clone()).await;
    assert_eq!(first["observationId"], 1);
    assert_eq!(first["sameFrameZoomAvailable"], true);
    // Fill the 16-slot source pool so observation 1 is evicted while still
    // valid in the session's observation ledger.
    for expected in 2..=17u64 {
        let shot = bridge.result("capture", full.clone()).await;
        assert_eq!(shot["observationId"], expected);
    }
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], 17);

    let evicted = bridge
        .error(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 64, "targetH": 48,
                "hasCrop": true, "cropX": 0, "cropY": 0, "cropW": 32, "cropH": 32,
                "sourceObservationId": 1,
            }),
        )
        .await;
    assert_eq!(evicted["code"], -32005, "unexpected evicted error: {evicted}");
    assert_eq!(evicted["data"]["code"], "stale_binding");
    assert_eq!(evicted["data"]["ipc_code"], "stale_binding");
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], 17);
}

#[tokio::test(flavor = "multi_thread")]
async fn include_accessibility_returns_real_ax_nodes_and_password_redaction() {
    let desktop = standard_desktop(320, 180);
    desktop.set_accessibility(Some(AxSummary {
        status: AxStatus::Ok,
        window_id: None,
        window_title: Some("Notes - Editor".into()),
        sampled_at_ms: 777,
        detail: None,
        nodes: vec![
            AxNodeSummary {
                node_ref: "n1".into(),
                role: "Button".into(),
                label: Some("Save".into()),
                value: None,
                states: vec!["focusable".into()],
                bounds: Some(Rect {
                    x: 10,
                    y: 20,
                    width: 80,
                    height: 24,
                }),
                is_password: false,
            },
            AxNodeSummary {
                node_ref: "n2".into(),
                role: "Edit".into(),
                label: Some("Password".into()),
                value: None,
                states: vec![],
                bounds: Some(Rect {
                    x: 10,
                    y: 60,
                    width: 120,
                    height: 24,
                }),
                is_password: true,
            },
        ],
    }));
    let (mut bridge, desktop, _ready) = start_desktop(desktop).await;

    let shot = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "maxWidth": 320, "maxHeight": 180, "overlay": "none", "format": "png",
                "includeAccessibility": true, "maxAccessibilityNodes": 12,
            }),
        )
        .await;
    assert_eq!(shot["observationId"], 1);
    assert_eq!(desktop.ax_calls.load(Ordering::SeqCst), 1);
    assert_eq!(desktop.ax_max_nodes.load(Ordering::SeqCst), 12);
    assert_eq!(
        desktop.ax_window_id.lock().expect("ax window lock").as_deref(),
        Some("0x1001")
    );
    let nodes = shot["accessibility"].as_array().expect("accessibility array");
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[0]["node_ref"], "n1");
    assert_eq!(nodes[0]["role"], "Button");
    assert_eq!(nodes[0]["label"], "Save");
    assert_eq!(nodes[1]["node_ref"], "n2");
    assert_eq!(nodes[1]["is_password"], true);
    assert!(
        nodes[1].get("value").is_none(),
        "password node must not carry a raw value: {}",
        nodes[1]
    );
    assert_eq!(shot["accessibilitySummary"]["status"], "ok");
    assert_eq!(shot["accessibilitySummary"]["window_id"], "0x1001");
    assert_eq!(shot["accessibilitySummary"]["sampled_at_ms"], 777);
    assert_eq!(shot["foregroundWindow"]["hwnd"], "0x1001");

    // A capture without includeAccessibility must not query the host a11y
    // provider and reports an empty array.
    let plain = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "maxWidth": 320, "maxHeight": 180, "overlay": "none", "format": "png",
            }),
        )
        .await;
    assert_eq!(plain["accessibility"], json!([]));
    assert_eq!(plain["accessibilitySummary"], Value::Null);
    assert_eq!(desktop.ax_calls.load(Ordering::SeqCst), 1);

    // Derived same-frame view also uses the forwarded accessibility provider.
    let derived = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "hasCrop": true, "cropX": 0, "cropY": 0, "cropW": 160, "cropH": 90,
                "maxWidth": 320, "maxHeight": 180, "overlay": "none", "format": "png",
                "sourceObservationId": 1, "includeAccessibility": true,
            }),
        )
        .await;
    assert_eq!(derived["observationId"], 1);
    assert_eq!(derived["derivedFromSource"], true);
    assert_eq!(derived["accessibility"].as_array().map(Vec::len), Some(2));
    assert_eq!(desktop.ax_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_batch_submits_single_batch_with_ordered_primitives_and_receipt() {
    let desktop = standard_desktop(320, 180);
    let (mut bridge, desktop, _ready) = start_desktop(desktop).await;
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 320,
        height: 180,
    };
    let first = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "maxWidth": 320, "maxHeight": 180, "overlay": "none", "format": "png",
            }),
        )
        .await;
    assert_eq!(first["observationId"], 1);
    assert_eq!(
        first["geometry"]["source_bounds"],
        json!({"x": 0, "y": 0, "width": 320, "height": 180})
    );
    assert_eq!(desktop.inner.observations().len(), 1);

    let receipt = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "target_pixels",
                "viewGeometry": first["geometry"],
                "steps": [
                    {"kind": "click", "x": 100, "y": 50, "button": "left", "count": 1},
                    {"kind": "move", "x": 150, "y": 60},
                    {"kind": "drag", "startX": 10, "startY": 20, "endX": 80, "endY": 90, "button": "left"},
                    {"kind": "scroll", "x": 120, "y": 70, "deltaY": 2},
                    {"kind": "type", "text": "hi!", "mode": "auto"},
                    {"kind": "key", "keys": ["Ctrl", "S"]},
                    {"kind": "wait", "durationMs": 5},
                    {"kind": "mouse_down", "x": 160, "y": 80, "button": "left"},
                ],
            }),
        )
        .await;
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["sourceObservationId"], 1);
    assert_eq!(receipt["executed"], 8);
    assert_eq!(receipt["cleanup"]["attempted"], false);
    assert_eq!(receipt["held"]["buttons"], json!(["left"]));
    assert_eq!(receipt["held"]["keys"], json!([]));
    let items = receipt["items"].as_array().expect("items array");
    assert_eq!(items.len(), 8);
    for (index, item) in items.iter().enumerate() {
        assert_eq!(item["index"], index);
        assert_eq!(item["outcome"], "executed", "unexpected item {index}: {item}");
        assert_eq!(item["receipt"]["observation_id"], 1);
        assert!(item["receipt"]["execution_ms"].is_u64());
    }
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], 1);
    assert_eq!(
        desktop.inner.observations().len(),
        1,
        "executeBatch must bind to the prior capture and never auto-capture"
    );

    let recorded = desktop.inner.recorded();
    // Wait produces no desktop primitive; mouse_down with a target point glides
    // then presses, so the eight steps emit eight recorded primitives.
    assert_eq!(recorded.len(), 8, "unexpected primitive sequence: {recorded:?}");
    let click_point = NormPoint::from_pixel(bounds, 100, 50).expect("click norm");
    match &recorded[0] {
        Primitive::Click { point, button, count } => {
            assert_eq!(*point, click_point);
            assert_eq!(*button, cua_contract::MouseButton::Left);
            assert_eq!(*count, 1);
        }
        other => panic!("expected Click, got {other:?}"),
    }
    assert!(matches!(
        &recorded[1],
        Primitive::Move { point } if *point == NormPoint::from_pixel(bounds, 150, 60).unwrap()
    ));
    assert!(matches!(
        &recorded[2],
        Primitive::Drag { from, to, .. }
            if *from == NormPoint::from_pixel(bounds, 10, 20).unwrap()
                && *to == NormPoint::from_pixel(bounds, 80, 90).unwrap()
    ));
    assert!(matches!(&recorded[3], Primitive::Scroll { delta: -2, .. }));
    assert!(matches!(&recorded[4], Primitive::Text(text) if text == "hi!"));
    assert!(matches!(
        &recorded[5],
        Primitive::Key { chord } if chord == &vec!["Ctrl".to_owned(), "S".to_owned()]
    ));
    assert!(matches!(
        &recorded[6],
        Primitive::Move { point } if *point == NormPoint::from_pixel(bounds, 160, 80).unwrap()
    ));
    assert!(matches!(
        &recorded[7],
        Primitive::Press {
            button: cua_contract::MouseButton::Left
        }
    ));

    // release_all inside a batch clears the previously held left button plus a
    // newly held key, and reports an empty held readback.
    let release = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "target_pixels",
                "steps": [
                    {"kind": "key_down", "key": "Shift"},
                    {"kind": "release_all"},
                ],
            }),
        )
        .await;
    assert_eq!(release["executed"], 2, "unexpected release receipt: {release}");
    for (index, item) in release["items"].as_array().expect("release items").iter().enumerate() {
        assert_eq!(item["index"], index);
        assert_eq!(item["outcome"], "executed", "unexpected release item {index}: {item}");
    }
    assert_eq!(release["held"]["buttons"], json!([]));
    assert_eq!(release["held"]["keys"], json!([]));
    assert!(desktop.inner.held_buttons().is_empty());
    assert!(desktop.inner.held_keys().is_empty());

    // mouse_up and key_up are accepted as standalone batch steps; omitted
    // viewGeometry resolves from the bridge's cached source observation geometry.
    let pair = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "target_pixels",
                "steps": [
                    {"kind": "mouse_up", "x": 160, "y": 80, "button": "left"},
                    {"kind": "key_up", "key": "Shift"},
                ],
            }),
        )
        .await;
    assert_eq!(pair["executed"], 2, "unexpected key_up/mouse_up receipt: {pair}");
    for (index, item) in pair["items"].as_array().expect("pair items").iter().enumerate() {
        assert_eq!(item["outcome"], "executed", "unexpected pair item {index}: {item}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_batch_fail_fast_marks_tail_skipped_and_reports_cleanup() {
    let desktop = standard_desktop(320, 180);
    let (mut bridge, desktop, ready) = start_desktop(desktop).await;
    let panel_token = ready["params"]["humanPanelToken"]
        .as_str()
        .expect("ready panel token")
        .to_owned();
    let first = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "maxWidth": 320, "maxHeight": 180, "overlay": "none", "format": "png",
            }),
        )
        .await;
    let source_id = first["observationId"].clone();

    // Second applied primitive fails: step 0 executes, step 1 fails with
    // cleanup, and step 2 is marked Skipped with the fail-fast tail code.
    desktop.fail_apply_at(2);
    let receipt = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": source_id,
                "coordinateMode": "target_pixels",
                "viewGeometry": first["geometry"],
                "steps": [
                    {"kind": "move", "x": 10, "y": 10},
                    {"kind": "click", "x": 20, "y": 20, "button": "left", "count": 1},
                    {"kind": "move", "x": 30, "y": 30},
                ],
            }),
        )
        .await;
    assert_eq!(receipt["sourceObservationId"], 1);
    assert_eq!(receipt["executed"], 1);
    let items = receipt["items"].as_array().expect("items");
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["outcome"], "executed");
    assert_eq!(items[1]["outcome"], "failed");
    assert_eq!(items[1]["code"], "backend_error");
    assert!(
        items[1]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("injected batch failure")),
        "missing failure detail: {}",
        items[1]
    );
    assert_eq!(items[2]["outcome"], "skipped");
    assert_eq!(items[2]["code"], "batch_aborted");
    assert_eq!(items[2]["detail"], "Skipped after step 1 (backend_error)");
    assert_eq!(receipt["cleanup"]["attempted"], true);
    assert_eq!(receipt["cleanup"]["confirmed"], true);
    assert_eq!(receipt["held"]["buttons"], json!([]));
    assert_eq!(desktop.inner.recorded().len(), 1);

    // Up-front validation failure marks the invalid step Failed and every
    // other item Skipped without touching the desktop.
    desktop.fail_apply_at(0);
    let applied_before = desktop.inner.recorded().len();
    let invalid = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": source_id,
                "coordinateMode": "target_pixels",
                "viewGeometry": first["geometry"],
                "steps": [
                    {"kind": "move", "x": 40, "y": 40},
                    {"kind": "scroll", "x": 40, "y": 40, "deltaY": -50},
                    {"kind": "move", "x": 50, "y": 50},
                ],
            }),
        )
        .await;
    assert_eq!(invalid["executed"], 0);
    let invalid_items = invalid["items"].as_array().expect("invalid items");
    assert_eq!(invalid_items.len(), 3);
    assert_eq!(invalid_items[0]["outcome"], "skipped");
    assert_eq!(invalid_items[0]["code"], "batch_validation_failed");
    assert_eq!(invalid_items[1]["outcome"], "failed");
    assert_eq!(invalid_items[1]["code"], "invalid_step");
    assert_eq!(invalid_items[2]["outcome"], "skipped");
    assert_eq!(invalid_items[2]["code"], "batch_validation_failed");
    assert_eq!(desktop.inner.recorded().len(), applied_before);

    // The verified human panel channel accepts single input actions only.
    let panel_batch = bridge
        .error(
            "executeBatch",
            json!({
                "humanPanelToken": panel_token,
                "steps": [{"kind": "move", "x": 10, "y": 10}],
            }),
        )
        .await;
    assert_eq!(panel_batch["code"], -32004, "unexpected panel batch error: {panel_batch}");

    // Missing or zero sourceObservationId is rejected explicitly and never
    // substitutes the current session observation or auto-captures.
    let observations_before = desktop.inner.observations().len();
    for params in [
        json!({"steps": [{"kind": "move", "x": 10, "y": 10}]}),
        json!({"sourceObservationId": 0, "steps": [{"kind": "move", "x": 10, "y": 10}]}),
    ] {
        let missing = bridge.error("executeBatch", params).await;
        assert_eq!(missing["code"], -32602, "{missing}");
        assert_eq!(missing["data"]["code"], "invalid_params", "{missing}");
        assert!(
            missing["message"]
                .as_str()
                .is_some_and(|message| message.contains("sourceObservationId")),
            "missing sourceObservationId error must name the required field: {missing}"
        );
    }
    assert_eq!(desktop.inner.observations().len(), observations_before);
    assert_eq!(desktop.inner.recorded().len(), applied_before);

    // Unknown source observation without viewGeometry surfaces stale_binding.
    let unknown_source = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": 999,
                "coordinateMode": "target_pixels",
                "steps": [{"kind": "move", "x": 10, "y": 10}],
            }),
        )
        .await;
    assert_eq!(unknown_source["code"], -32005, "{unknown_source}");
    assert_eq!(unknown_source["data"]["code"], "stale_binding", "{unknown_source}");

    // Malformed steps fail before any input is submitted.
    let malformed = bridge
        .error("executeBatch", json!({"sourceObservationId": source_id, "steps": []}))
        .await;
    assert_eq!(malformed["code"], -32602);
    let unknown_kind = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": source_id,
                "steps": [{"kind": "teleport"}],
            }),
        )
        .await;
    assert_eq!(unknown_kind["code"], -32602);
    let modifiers = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": source_id,
                "steps": [{"kind": "click", "x": 10, "y": 10, "modifiers": ["Ctrl"]}],
            }),
        )
        .await;
    assert_eq!(modifiers["code"], -32004);
    let _ = bridge.result("shutdown", json!({})).await;
    let _ = bridge.task.await;
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_batch_requires_prior_observation_without_auto_capture() {
    let desktop = standard_desktop(64, 48);
    let (mut bridge, desktop, _ready) = start_desktop(desktop).await;
    for params in [
        json!({"steps": [{"kind": "move", "x": 10, "y": 10}]}),
        json!({"sourceObservationId": 0, "steps": [{"kind": "move", "x": 10, "y": 10}]}),
    ] {
        let error = bridge.error("executeBatch", params).await;
        assert_eq!(error["code"], -32602, "{error}");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains("sourceObservationId")),
            "{error}"
        );
    }
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], Value::Null);
    assert!(
        desktop.inner.observations().is_empty(),
        "executeBatch must never auto-observe a frame"
    );
    assert!(desktop.inner.recorded().is_empty());

    // Preview captures cannot claim a source observation binding either.
    let preview_source = bridge
        .error("capture", json!({"preview": true, "sourceObservationId": 1}))
        .await;
    assert_eq!(preview_source["code"], -32602, "{preview_source}");
    assert!(desktop.inner.observations().is_empty());
    let _ = bridge.result("shutdown", json!({})).await;
    let _ = bridge.task.await;
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_batch_image_pixels_rejects_out_of_domain_without_clamping() {
    let desktop = standard_desktop(1280, 720);
    let (mut bridge, desktop, _ready) = start_desktop(desktop).await;
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
    };
    let first = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 1280, "targetH": 720,
                "maxWidth": 1280, "maxHeight": 720, "overlay": "none", "format": "png",
            }),
        )
        .await;
    assert_eq!(first["observationId"], 1);
    assert_eq!(first["imageSize"], json!({"width": 1280, "height": 720}));
    assert_eq!(first["geometry"]["image_width"], 1280);
    assert_eq!(first["geometry"]["image_height"], 720);

    // Pixel 1280 is the exclusive endpoint of a 1280-wide delivered image:
    // reject it before submitting anything, proving no JS/bridge clamping.
    let rejected = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "image_pixels",
                "viewGeometry": first["geometry"],
                "steps": [
                    {"kind": "move", "x": 10, "y": 10},
                    {"kind": "click", "x": 1280, "y": 719, "button": "left", "count": 1},
                ],
            }),
        )
        .await;
    assert_eq!(rejected["code"], -32602, "{rejected}");
    assert_eq!(rejected["data"]["code"], "invalid_params", "{rejected}");
    assert!(
        desktop.inner.recorded().is_empty(),
        "an invalid batch step must apply zero primitives"
    );
    assert_eq!(desktop.inner.observations().len(), 1);

    // The last inclusive pixel (1279, 719) succeeds and maps to that pixel.
    let receipt = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "image_pixels",
                "viewGeometry": first["geometry"],
                "steps": [
                    {"kind": "move", "x": 10, "y": 10},
                    {"kind": "click", "x": 1279, "y": 719, "button": "left", "count": 1},
                ],
            }),
        )
        .await;
    assert_eq!(receipt["executed"], 2, "{receipt}");
    let recorded = desktop.inner.recorded();
    assert_eq!(recorded.len(), 2);
    let mapper = CoordMapper::for_bounds(bounds).expect("mapper");
    let expected_move = mapper.image_pixel_to_source_norm(10.0, 10.0).expect("move norm");
    let expected_click = mapper
        .image_pixel_to_source_norm(1279.0, 719.0)
        .expect("click norm");
    assert_eq!(expected_click, NormPoint::from_pixel(bounds, 1279, 719).expect("corner norm"));
    assert!(matches!(&recorded[0], Primitive::Move { point } if *point == expected_move));
    assert!(matches!(
        &recorded[1],
        Primitive::Click { point, button: cua_contract::MouseButton::Left, count: 1 }
            if *point == expected_click
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_batch_negative_origin_image_pixels_map_to_source_bounds() {
    let bounds = Rect {
        x: -3840,
        y: 0,
        width: 3840,
        height: 2160,
    };
    let fake = FakeDesktop::with_monitors(vec![monitor("4k-primary", bounds)]).expect("fake desktop");
    fake.set_frame(RgbaImage::new(3840, 2160)).expect("set frame");
    let desktop = TestDesktop::new(fake);
    let (mut bridge, desktop, _ready) = start_desktop(desktop).await;

    let first = bridge
        .result(
            "capture",
            json!({
                "monitorId": "4k-primary", "hwnd": "",
                "originX": -3840, "originY": 0, "targetW": 3840, "targetH": 2160,
                "maxWidth": 1280, "maxHeight": 720, "overlay": "none", "format": "png",
            }),
        )
        .await;
    assert_eq!(first["observationId"], 1);
    assert_eq!(first["imageSize"], json!({"width": 1280, "height": 720}));
    assert_eq!(
        first["geometry"]["source_bounds"],
        json!({"x": -3840, "y": 0, "width": 3840, "height": 2160})
    );
    assert_eq!(
        first["geometry"]["roi"],
        json!({"x": -3840, "y": 0, "width": 3840, "height": 2160})
    );

    let rejected = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "image_pixels",
                "viewGeometry": first["geometry"],
                "steps": [{"kind": "click", "x": 1280, "y": 719, "button": "left", "count": 1}],
            }),
        )
        .await;
    assert_eq!(rejected["code"], -32602, "{rejected}");
    assert!(desktop.inner.recorded().is_empty());

    let receipt = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "image_pixels",
                "steps": [{"kind": "move", "x": 1279, "y": 719}],
            }),
        )
        .await;
    assert_eq!(receipt["executed"], 1, "{receipt}");
    let recorded = desktop.inner.recorded();
    assert_eq!(recorded.len(), 1);
    let mapper = CoordMapper::new(bounds, bounds, (1280, 720), None).expect("mapper");
    let expected = mapper
        .image_pixel_to_source_norm(1279.0, 719.0)
        .expect("corner norm");
    assert_eq!(
        expected,
        NormPoint::from_pixel(bounds, -1, 2159).expect("negative-origin corner norm")
    );
    assert!(matches!(&recorded[0], Primitive::Move { point } if *point == expected));
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_batch_zoom_relative_maps_through_zoomed_roi() {
    let desktop = standard_desktop(320, 180);
    let (mut bridge, desktop, _ready) = start_desktop(desktop).await;
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 320,
        height: 180,
    };
    let first = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "maxWidth": 320, "maxHeight": 180, "overlay": "none", "format": "png",
            }),
        )
        .await;
    assert_eq!(first["observationId"], 1);
    // zoomRelative=true before any zoom must be rejected under the original contract.
    let no_zoom_err = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "image_pixels",
                "zoomRelative": true,
                "viewGeometry": first["geometry"],
                "steps": [{"kind": "move", "x": 0, "y": 0}],
            }),
        )
        .await;
    assert_eq!(no_zoom_err["code"], -32602, "{no_zoom_err}");
    assert!(
        no_zoom_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("zoomRelative=true"),
        "{no_zoom_err}"
    );
    assert!(desktop.inner.recorded().is_empty());

    let zoomed = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "hasCrop": true, "cropX": 80, "cropY": 40, "cropW": 160, "cropH": 90,
                "maxWidth": 160, "maxHeight": 90, "overlay": "none", "format": "png",
                "sourceObservationId": first["observationId"],
            }),
        )
        .await;
    assert_eq!(zoomed["observationId"], 1);
    assert_eq!(zoomed["imageSize"], json!({"width": 160, "height": 90}));
    assert_eq!(
        zoomed["geometry"]["roi"],
        json!({"x": 80, "y": 40, "width": 160, "height": 90})
    );
    let roi = Rect {
        x: 80,
        y: 40,
        width: 160,
        height: 90,
    };
    let zoomed_mapper = CoordMapper::new(bounds, roi, (160, 90), None).expect("zoomed mapper");

    // target_pixels + zoomRelative=true resolves target offsets inside the ROI.
    let target_receipt = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "target_pixels",
                "zoomRelative": true,
                "viewGeometry": zoomed["geometry"],
                "steps": [{"kind": "click", "x": 40, "y": 20, "button": "left", "count": 1}],
            }),
        )
        .await;
    assert_eq!(target_receipt["executed"], 1, "{target_receipt}");
    let recorded = desktop.inner.recorded();
    assert_eq!(recorded.len(), 1);
    let expected_click = zoomed_mapper
        .target_pixel_to_source_norm(40, 20)
        .expect("zoom target norm");
    assert_eq!(
        expected_click,
        NormPoint::from_pixel(bounds, 120, 60).expect("roi-offset norm")
    );
    assert!(matches!(
        &recorded[0],
        Primitive::Click { point, button: cua_contract::MouseButton::Left, count: 1 }
            if *point == expected_click
    ));

    // normalized_1000 + zoomRelative=true also resolves against the ROI.
    let normalized_receipt = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "normalized_1000",
                "zoomRelative": true,
                "steps": [{"kind": "move", "x": 500, "y": 500}],
            }),
        )
        .await;
    assert_eq!(normalized_receipt["executed"], 1, "{normalized_receipt}");
    let expected_norm = zoomed_mapper
        .norm1000_to_source_norm(500.0, 500.0)
        .expect("zoom normalized norm");
    assert!(matches!(
        &desktop.inner.recorded()[1],
        Primitive::Move { point } if *point == expected_norm
    ));

    // zoomRelative=false keeps target_pixels relative to the full source.
    let non_zoom_receipt = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "target_pixels",
                "zoomRelative": false,
                "steps": [{"kind": "move", "x": 300, "y": 170}],
            }),
        )
        .await;
    assert_eq!(non_zoom_receipt["executed"], 1, "{non_zoom_receipt}");
    let expected_full = CoordMapper::for_bounds(bounds)
        .expect("full mapper")
        .target_pixel_to_source_norm(300, 170)
        .expect("full target norm");
    assert!(matches!(
        &desktop.inner.recorded()[2],
        Primitive::Move { point } if *point == expected_full
    ));

    // The same target coordinates exceed the zoomed ROI when zoomRelative=true.
    let out_of_roi = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "target_pixels",
                "zoomRelative": true,
                "steps": [{"kind": "move", "x": 300, "y": 170}],
            }),
        )
        .await;
    assert_eq!(out_of_roi["code"], -32602, "{out_of_roi}");
    assert_eq!(desktop.inner.recorded().len(), 3);

    // A supplied viewGeometry whose source_bounds contradicts the cached
    // observation geometry is rejected rather than silently remapping.
    let mut forged = zoomed["geometry"].clone();
    forged["source_bounds"]["x"] = json!(5);
    let forged_error = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "target_pixels",
                "viewGeometry": forged,
                "steps": [{"kind": "move", "x": 10, "y": 10}],
            }),
        )
        .await;
    assert_eq!(forged_error["code"], -32602, "{forged_error}");
    assert_eq!(desktop.inner.recorded().len(), 3);

    // image_pixels + zoomRelative=true maps (0,0) and (159,89) to the zoomed ROI endpoints
    // (80,40) and (239,129), rejecting (160,89).
    let img_zoom_true = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "image_pixels",
                "zoomRelative": true,
                "viewGeometry": zoomed["geometry"],
                "steps": [
                    {"kind": "move", "x": 0, "y": 0},
                    {"kind": "move", "x": 159, "y": 89}
                ],
            }),
        )
        .await;
    assert_eq!(img_zoom_true["executed"], 2, "{img_zoom_true}");
    let rec = desktop.inner.recorded();
    assert_eq!(rec.len(), 5);
    assert!(matches!(
        &rec[3],
        Primitive::Move { point } if *point == NormPoint::from_pixel(bounds, 80, 40).expect("roi origin")
    ));
    assert!(matches!(
        &rec[4],
        Primitive::Move { point } if *point == NormPoint::from_pixel(bounds, 239, 129).expect("roi end")
    ));
    let img_zoom_true_oob = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "image_pixels",
                "zoomRelative": true,
                "viewGeometry": zoomed["geometry"],
                "steps": [{"kind": "move", "x": 160, "y": 89}],
            }),
        )
        .await;
    assert_eq!(img_zoom_true_oob["code"], -32602, "{img_zoom_true_oob}");
    assert_eq!(desktop.inner.recorded().len(), 5);

    // Same zoomed ROI with zoomRelative=false maps image_pixels across full source_bounds:
    // (0,0) lands at (0,0) (NOT ROI offset (80,40)) and (319,179) lands at (319,179); (320,179) rejects.
    let img_zoom_false = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "image_pixels",
                "zoomRelative": false,
                "viewGeometry": zoomed["geometry"],
                "steps": [
                    {"kind": "move", "x": 0, "y": 0},
                    {"kind": "move", "x": 319, "y": 179}
                ],
            }),
        )
        .await;
    assert_eq!(img_zoom_false["executed"], 2, "{img_zoom_false}");
    let rec = desktop.inner.recorded();
    assert_eq!(rec.len(), 7);
    assert!(matches!(
        &rec[5],
        Primitive::Move { point } if *point == NormPoint::from_pixel(bounds, 0, 0).expect("full origin")
    ));
    assert!(matches!(
        &rec[6],
        Primitive::Move { point } if *point == NormPoint::from_pixel(bounds, 319, 179).expect("full end")
    ));
    let img_zoom_false_oob = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "image_pixels",
                "zoomRelative": false,
                "viewGeometry": zoomed["geometry"],
                "steps": [{"kind": "move", "x": 320, "y": 179}],
            }),
        )
        .await;
    assert_eq!(img_zoom_false_oob["code"], -32602, "{img_zoom_false_oob}");
    assert_eq!(desktop.inner.recorded().len(), 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn execute_batch_rejects_stale_source_observation_after_newer_capture() {
    let desktop = standard_desktop(320, 180);
    let (mut bridge, desktop, _ready) = start_desktop(desktop).await;
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 320,
        height: 180,
    };
    let capture = json!({
        "hwnd": "", "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
        "maxWidth": 320, "maxHeight": 180, "overlay": "none", "format": "png",
    });
    let f7 = bridge.result("capture", capture.clone()).await;
    assert_eq!(f7["observationId"], 1);
    let f8 = bridge.result("capture", capture).await;
    assert_eq!(f8["observationId"], 2);
    assert_eq!(desktop.inner.observations().len(), 2);
    assert!(desktop.inner.recorded().is_empty());

    // Binding a batch to superseded observation 1 after observation 2 exists
    // must be rejected with zero input and zero re-capture.
    let stale = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": f7["observationId"],
                "coordinateMode": "target_pixels",
                "viewGeometry": f7["geometry"],
                "steps": [{"kind": "move", "x": 100, "y": 50}],
            }),
        )
        .await;
    assert_eq!(stale["code"], -32006, "{stale}");
    assert_eq!(stale["data"]["code"], "action_nack", "{stale}");
    assert_eq!(stale["data"]["outcome"]["status"], "nack", "{stale}");
    assert!(
        desktop.inner.recorded().is_empty(),
        "stale batch must apply zero input"
    );
    assert_eq!(
        desktop.inner.observations().len(),
        2,
        "stale batch rejection must not re-capture"
    );
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], 2);

    // Re-observing and binding to observation 2 succeeds without re-capturing.
    let fresh = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": f8["observationId"],
                "coordinateMode": "target_pixels",
                "viewGeometry": f8["geometry"],
                "steps": [{"kind": "move", "x": 100, "y": 50}],
            }),
        )
        .await;
    assert_eq!(fresh["sourceObservationId"], 2, "{fresh}");
    assert_eq!(fresh["executed"], 1, "{fresh}");
    let recorded = desktop.inner.recorded();
    assert_eq!(recorded.len(), 1);
    let expected = NormPoint::from_pixel(bounds, 100, 50).expect("norm");
    assert!(matches!(&recorded[0], Primitive::Move { point } if *point == expected));
    assert_eq!(desktop.inner.observations().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn monitor_capture_uses_os_monitor_id_for_same_frame_zooms() {
    // Total virtual desktop is 8960x2160 (77.4 MB native RGBA) > 64 MiB pool
    // budget, so only a monitor-scoped capture (3840x2160 = 33.2 MB) can be
    // retained for same-frame zoom. Ignoring monitorId would fail the pool
    // insert and report sameFrameZoomAvailable=false.
    let monitors = vec![
        monitor(
            "4k-primary",
            Rect {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
            },
        ),
        MonitorInfo {
            id: "4k-right".into(),
            bounds: Rect {
                x: 3840,
                y: 0,
                width: 3840,
                height: 2160,
            },
            scale_factor: 1.0,
            primary: false,
            work_area: None,
        },
        MonitorInfo {
            id: "small-left".into(),
            bounds: Rect {
                x: 7680,
                y: 0,
                width: 1280,
                height: 1080,
            },
            scale_factor: 1.0,
            primary: false,
            work_area: None,
        },
    ];
    let fake = FakeDesktop::with_monitors(monitors).expect("fake desktop");
    let mut frame = RgbaImage::new(8960, 2160);
    frame.put_pixel(100, 50, Rgba([11, 22, 33, 255]));
    frame.put_pixel(200, 150, Rgba([44, 55, 66, 255]));
    fake.set_frame(frame).expect("set frame");
    let desktop = TestDesktop::new(fake);
    let (mut bridge, desktop, _ready) = start_desktop(desktop).await;

    let first = bridge
        .result(
            "capture",
            json!({
                "monitorId": "4k-primary", "hwnd": "",
                "originX": 0, "originY": 0, "targetW": 3840, "targetH": 2160,
                "maxWidth": 3840, "maxHeight": 2160, "overlay": "none", "format": "png",
            }),
        )
        .await;
    assert_eq!(first["observationId"], 1);
    assert_eq!(first["derivedFromSource"], false);
    assert_eq!(
        first["sameFrameZoomAvailable"], true,
        "monitor-scoped native frame must fit the source pool: {first}"
    );
    assert_eq!(first["imageSize"], json!({"width": 3840, "height": 2160}));
    assert_eq!(
        first["geometry"]["source_bounds"],
        json!({"x": 0, "y": 0, "width": 3840, "height": 2160})
    );

    let zoom = |crop_x: i32, crop_y: i32, crop_w: i32, crop_h: i32| {
        json!({
            "monitorId": "4k-primary", "hwnd": "",
            "originX": 0, "originY": 0, "targetW": 3840, "targetH": 2160,
            "hasCrop": true, "cropX": crop_x, "cropY": crop_y, "cropW": crop_w, "cropH": crop_h,
            "maxWidth": crop_w, "maxHeight": crop_h, "overlay": "none", "format": "png",
            "sourceObservationId": first["observationId"],
        })
    };
    let zoom_one = bridge.result("capture", zoom(100, 50, 200, 100)).await;
    assert_eq!(zoom_one["observationId"], 1);
    assert_eq!(zoom_one["derivedFromSource"], true);
    assert_eq!(zoom_one["sameFrameZoomAvailable"], true);
    assert_eq!(zoom_one["imageSize"], json!({"width": 200, "height": 100}));
    assert_eq!(
        zoom_one["geometry"]["roi"],
        json!({"x": 100, "y": 50, "width": 200, "height": 100})
    );
    let decoded_one = image::load_from_memory(
        &STANDARD
            .decode(zoom_one["imageBase64"].as_str().expect("zoom one base64"))
            .expect("decode zoom one base64"),
    )
    .expect("decode zoom one png")
    .to_rgba8();
    assert_eq!(decoded_one.dimensions(), (200, 100));
    assert_eq!(decoded_one.get_pixel(0, 0), &Rgba([11, 22, 33, 255]));

    let zoom_two = bridge.result("capture", zoom(200, 150, 100, 50)).await;
    assert_eq!(zoom_two["observationId"], 1, "derived zoom reuses source observation id");
    assert_eq!(zoom_two["derivedFromSource"], true);
    assert_eq!(zoom_two["sameFrameZoomAvailable"], true);
    assert_eq!(zoom_two["imageSize"], json!({"width": 100, "height": 50}));
    assert_eq!(
        zoom_two["geometry"]["roi"],
        json!({"x": 200, "y": 150, "width": 100, "height": 50})
    );
    let decoded_two = image::load_from_memory(
        &STANDARD
            .decode(zoom_two["imageBase64"].as_str().expect("zoom two base64"))
            .expect("decode zoom two base64"),
    )
    .expect("decode zoom two png")
    .to_rgba8();
    assert_eq!(decoded_two.dimensions(), (100, 50));
    assert_eq!(decoded_two.get_pixel(0, 0), &Rgba([44, 55, 66, 255]));
    assert_eq!(desktop.inner.observations().len(), 1);
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["observation_id"], 1);

    // Landing point from the second zoom's delivered image pixels resolves
    // through the zoomed ROI into full-source coordinates.
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 3840,
        height: 2160,
    };
    let receipt = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": first["observationId"],
                "coordinateMode": "image_pixels",
                "zoomRelative": true,
                "viewGeometry": zoom_two["geometry"],
                "steps": [{"kind": "click", "x": 50, "y": 25, "button": "left", "count": 1}],
            }),
        )
        .await;
    assert_eq!(receipt["executed"], 1, "{receipt}");
    let roi = Rect {
        x: 200,
        y: 150,
        width: 100,
        height: 50,
    };
    let expected = CoordMapper::new(bounds, roi, (100, 50), None)
        .expect("zoom mapper")
        .image_pixel_to_source_norm(50.0, 25.0)
        .expect("zoom landing point");
    assert_eq!(
        expected,
        NormPoint::from_pixel(bounds, 250, 175).expect("expected landing norm")
    );
    let recorded = desktop.inner.recorded();
    assert_eq!(recorded.len(), 1);
    assert!(matches!(
        &recorded[0],
        Primitive::Click { point, button: cua_contract::MouseButton::Left, count: 1 }
            if *point == expected
    ));
    assert_eq!(desktop.inner.observations().len(), 1);
}
