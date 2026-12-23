//! Directed P0-1 / P0-2 / P0-4 performance regression contracts for the
//! Form A Kiki bridge:
//! - `listMonitors` / `getCursorPos` / `ensure_bounds` / monitor lookup use the
//!   pixel-free `BridgeBackend::list_monitors` path (zero captures) and a
//!   changed display topology hash invalidates cached view geometry;
//! - `IpcBackend` falls back to the passive preview observation when an older
//!   resident daemon rejects `CoreIpcRequest::ListMonitors`;
//! - lossless PNG views carrying `ObservationMeta::sampled_pixel_hash` pass
//!   through without a second decode, while grid overlays, JPEG views and old
//!   daemons without the hash keep the decode/re-encode/hash path;
//! - resolved media options from `ConfigResolver` reach `ObserveViewRequest`;
//! - `cua-service.mjs` parses cleanly and keeps wait duration semantics.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use cua_contract::{
    CaptureRequest, CoexistencePolicy, ControlStatus, CoreIpcRequest, CoreIpcResponse, DisplayTopology,
    ExecutionEpoch, ImageFormat, InputDomain, InstanceMetadata, IPC_PROTOCOL_VERSION, IpcErrorCode, JpegSubsampling,
    MonitorInfo, NormPoint, ObservationMeta, ObserveViewRequest, PngCompression, PngFilter, PointerState, Rect,
    ResizeFilter, ServiceCapabilities, SessionState, ViewGeometry,
};
use cua_kiki_bridge::backend::{
    BackendMode, BoxFuture, BridgeBackend, BridgeError, EmbeddedBackend, EmbeddedOptions, IpcBackend, ObservationFrame,
    StatusSnapshot, SubmitOutcome, default_holder,
};
use cua_kiki_bridge::protocol::{ProtocolError, serve_kiki};
use deskdive::daemon::CoreLocalIpcClient;
use deskdive::desktop::{
    Capabilities, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate, InputEvent, InputKind, Observation,
    Primitive, Receipt,
};
use deskdive::frame::{encode_jpeg_rgba, encode_png_rgba, sampled_pixel_hash, topology_hash};
use futures::future::BoxFuture as DesktopFuture;
use futures::stream::BoxStream;
use image::{Rgba, RgbaImage};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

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
        let ready = harness.read_line().await.expect("bridge ready line");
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

    async fn shutdown(mut self) {
        let _ = self.result("shutdown", json!({})).await;
        assert_eq!(self.read_line().await, None);
        assert!(self.task.await.expect("bridge task").is_ok());
    }
}

fn monitor(id: &str, bounds: Rect, scale_factor: f64, primary: bool) -> MonitorInfo {
    MonitorInfo {
        id: id.into(),
        bounds,
        scale_factor,
        primary,
        work_area: None,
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

fn decode_base64(result: &Value) -> Vec<u8> {
    STANDARD
        .decode(result["imageBase64"].as_str().expect("imageBase64 payload"))
        .expect("valid base64 payload")
}

// ---------------------------------------------------------------------------
// P0-1: EmbeddedBackend::list_monitors uses native topology (zero captures)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CountingDesktop {
    inner: FakeDesktop,
    captures: Arc<AtomicUsize>,
    topology_calls: Arc<AtomicUsize>,
}

impl CountingDesktop {
    fn new(inner: FakeDesktop) -> Self {
        Self {
            inner,
            captures: Arc::new(AtomicUsize::new(0)),
            topology_calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn capture_count(&self) -> usize {
        self.captures.load(Ordering::SeqCst)
    }

    fn topology_count(&self) -> usize {
        self.topology_calls.load(Ordering::SeqCst)
    }
}

impl DesktopBackend for CountingDesktop {
    fn observe(&self, request: CaptureRequest) -> DesktopFuture<'_, Result<Observation, DesktopError>> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        let inner = self.inner.clone();
        Box::pin(async move { inner.observe(request).await })
    }

    fn observe_passive(&self, request: CaptureRequest) -> DesktopFuture<'_, Result<Observation, DesktopError>> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        let inner = self.inner.clone();
        Box::pin(async move { inner.observe_passive(request).await })
    }

    fn display_topology(&self) -> DesktopFuture<'_, Result<DisplayTopology, DesktopError>> {
        self.topology_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.display_topology()
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> DesktopFuture<'_, Result<Receipt, DesktopError>> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.apply(observation_id, primitive, cancellation_token).await })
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

    fn source_frame_pool(&self) -> Option<Arc<deskdive::frame::SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn held_inputs(&self) -> cua_contract::HeldInputs {
        self.inner.held_inputs()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn p0_1_list_monitors_uses_native_topology_and_hotplug_invalidates_cached_geometry() {
    let fake = FakeDesktop::new();
    fake.set_frame(patterned_frame(1280, 720)).expect("set fake frame");
    let desktop = CountingDesktop::new(fake.clone());
    let backend = EmbeddedBackend::start_with_desktop(Arc::new(desktop.clone()), EmbeddedOptions::default())
        .await
        .expect("start embedded owner")
        .with_lock_root(std::env::temp_dir().join(format!("cua-kiki-p0-{}", uuid::Uuid::new_v4())));
    let (mut bridge, _ready) = KikiHarness::start(Arc::new(backend)).await;

    // Move the pointer physically so getCursorPos proves it reads topology.pointer.
    fake.inject_physical(InputKind::Motion { dx: 320.0, dy: 180.0 });

    let monitors = bridge.result("listMonitors", json!({})).await;
    assert_eq!(monitors["virtualScreen"], json!({"x": 0, "y": 0, "width": 1280, "height": 720}));
    assert_eq!(monitors["monitors"][0]["id"], "primary");
    assert_eq!(monitors["monitors"][0]["primary"], true);
    assert_eq!(monitors["monitors"][0]["dpiX"], 96);
    assert_eq!(monitors["monitors"][0]["scaleFactor"], 1.0);
    assert_eq!(monitors["cursor"], json!({"x": 320, "y": 180}));
    assert_eq!(monitors["selfElevated"], false);
    assert_eq!(desktop.capture_count(), 0, "listMonitors must not capture pixels");
    assert_eq!(desktop.topology_count(), 1);

    let cursor = bridge.result("getCursorPos", json!({})).await;
    assert_eq!(cursor, json!({"x": 320, "y": 180}));
    assert_eq!(desktop.capture_count(), 0, "getCursorPos must not capture pixels");
    assert_eq!(desktop.topology_count(), 2);

    // A non-preview capture publishes observation 1 and caches its view geometry.
    let capture = bridge
        .result(
            "capture",
            json!({"format": "png", "overlay": "none", "maxWidth": 320, "maxHeight": 180}),
        )
        .await;
    let observation_id = capture["observationId"].as_u64().expect("observation id");
    assert!(observation_id > 0);
    assert_eq!(capture["imageSize"], json!({"width": 320, "height": 180}));
    assert_eq!(capture["mimeType"], "image/png");
    // PNG without overlay carries the daemon's sampled hash; the delivered PNG must decode.
    let hash = capture["pixelHash"].as_str().expect("pixel hash");
    assert_eq!(hash.len(), 16);
    let png = decode_base64(&capture);
    let decoded = image::load_from_memory(&png).expect("decode png").to_rgba8();
    assert_eq!(decoded.dimensions(), (320, 180));
    assert_eq!(sampled_pixel_hash(&decoded), hash);

    // Same topology hash keeps the cached view geometry usable for a batch without viewGeometry.
    let _ = bridge.result("listMonitors", json!({})).await;
    let batch = bridge
        .result(
            "executeBatch",
            json!({
                "sourceObservationId": observation_id,
                "coordinateMode": "normalized_1000",
                "steps": [{"kind": "move", "x": 500, "y": 500}],
            }),
        )
        .await;
    assert_eq!(batch["ok"], true, "same-topology batch: {batch}");
    assert_eq!(batch["executed"], 1, "same-topology batch: {batch}");

    // Hot-plug + DPI change yields a new topology hash and clears cached geometry immediately.
    fake.set_monitors(vec![monitor(
        "primary",
        Rect {
            x: 0,
            y: 0,
            width: 1600,
            height: 900,
        },
        1.25,
        true,
    )])
    .expect("hotplug monitors");
    let monitors = bridge.result("listMonitors", json!({})).await;
    assert_eq!(
        monitors["virtualScreen"],
        json!({"x": 0, "y": 0, "width": 1600, "height": 900})
    );
    assert_eq!(monitors["monitors"][0]["scaleFactor"], 1.25);
    assert_eq!(monitors["monitors"][0]["dpiX"], 120);

    let stale = bridge
        .error(
            "executeBatch",
            json!({
                "sourceObservationId": observation_id,
                "coordinateMode": "normalized_1000",
                "steps": [{"kind": "move", "x": 500, "y": 500}],
            }),
        )
        .await;
    assert_eq!(stale["code"], -32005, "stale topology geometry: {stale}");
    assert_eq!(stale["data"]["code"], "stale_binding", "stale topology geometry: {stale}");

    bridge.shutdown().await;
}

// ---------------------------------------------------------------------------
// P0-1 + P0-2: protocol layer uses BridgeBackend::list_monitors and resolves
// media config into ObserveViewRequest
// ---------------------------------------------------------------------------

struct StubState {
    topology: Mutex<DisplayTopology>,
    preview_calls: AtomicUsize,
    list_monitor_calls: AtomicUsize,
    observe_view_calls: AtomicUsize,
    submit_calls: AtomicUsize,
    last_view_request: Mutex<Option<ObserveViewRequest>>,
    view_response: Mutex<Option<(ObservationMeta, Vec<u8>)>>,
}

struct StubBackend {
    state: Arc<StubState>,
}

impl StubBackend {
    fn new(topology: DisplayTopology) -> Self {
        Self {
            state: Arc::new(StubState {
                topology: Mutex::new(topology),
                preview_calls: AtomicUsize::new(0),
                list_monitor_calls: AtomicUsize::new(0),
                observe_view_calls: AtomicUsize::new(0),
                submit_calls: AtomicUsize::new(0),
                last_view_request: Mutex::new(None),
                view_response: Mutex::new(None),
            }),
        }
    }

    fn state(&self) -> &StubState {
        &self.state
    }

    fn set_view_response(&self, meta: ObservationMeta, bytes: Vec<u8>) {
        *self.state.view_response.lock().expect("view response") = Some((meta, bytes));
    }

    fn last_view_request(&self) -> Option<ObserveViewRequest> {
        self.state.last_view_request.lock().expect("view request").clone()
    }
}

fn stub_status() -> StatusSnapshot {
    StatusSnapshot {
        session: ControlStatus {
            state: SessionState::Ready,
            session_id: "stub-session".into(),
            generation_id: 1,
            scene_revision: 2,
            observation_id: Some(1),
            next_seq: 3,
            review_id: None,
            execution_epoch: ExecutionEpoch(1),
            grant_owner: None,
        },
        coexistence: CoexistencePolicy::default(),
        instance: InstanceMetadata {
            pid: 4242,
            nonce: uuid::Uuid::from_u128(9),
            protocol_version: IPC_PROTOCOL_VERSION,
        },
        capabilities: ServiceCapabilities {
            ego_v1: false,
            desktop_batch: true,
            observe_view: true,
        },
    }
}

fn stub_observation_meta(
    bounds: Rect,
    format: ImageFormat,
    image_width: u32,
    image_height: u32,
    sampled_pixel_hash: Option<&str>,
) -> ObservationMeta {
    ObservationMeta {
        observation_id: 1,
        session_id: "stub-session".into(),
        generation_id: 1,
        execution_epoch: ExecutionEpoch(1),
        scene_revision: 2,
        monitor_id: None,
        topology_hash: 0xfeed,
        geometry: ViewGeometry {
            source_bounds: bounds,
            roi: bounds,
            image_width,
            image_height,
            content_rect: None,
        },
        format,
        monitors: vec![monitor("primary", bounds, 1.0, true)],
        active_window: None,
        pointer: Some(PointerState {
            point: NormPoint { x: 0.25, y: 0.5 },
            left: false,
            right: false,
            scroll: 0,
        }),
        source_digest: None,
        same_frame_zoom_available: false,
        derived_from_source: false,
        accessibility: None,
        sampled_pixel_hash: sampled_pixel_hash.map(str::to_owned),
    }
}

impl BridgeBackend for StubBackend {
    fn mode(&self) -> BackendMode {
        BackendMode::Embedded
    }

    fn status(&self) -> BoxFuture<'_, Result<StatusSnapshot, BridgeError>> {
        Box::pin(async { Ok(stub_status()) })
    }

    fn observe(&self, _request: CaptureRequest) -> BoxFuture<'_, Result<ObservationFrame, BridgeError>> {
        Box::pin(async move {
            self.state.preview_calls.fetch_add(1, Ordering::SeqCst);
            let topology = self.state.topology.lock().expect("topology").clone();
            Ok(ObservationFrame {
                observation_id: 0,
                bounds: topology.bounds,
                frame: Arc::new(RgbaImage::new(4, 4)),
                monitors: topology.monitors,
                active_window: None,
                pointer: topology.pointer,
            })
        })
    }

    fn observe_preview(&self, request: CaptureRequest) -> BoxFuture<'_, Result<ObservationFrame, BridgeError>> {
        self.observe(request)
    }

    fn list_monitors(&self) -> BoxFuture<'_, Result<DisplayTopology, BridgeError>> {
        Box::pin(async move {
            self.state.list_monitor_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.state.topology.lock().expect("topology").clone())
        })
    }

    fn observe_view(
        &self,
        request: ObserveViewRequest,
    ) -> BoxFuture<'_, Result<(ObservationMeta, Vec<u8>), BridgeError>> {
        Box::pin(async move {
            self.state.observe_view_calls.fetch_add(1, Ordering::SeqCst);
            *self.state.last_view_request.lock().expect("view request") = Some(request);
            self.state
                .view_response
                .lock()
                .expect("view response")
                .clone()
                .ok_or_else(|| BridgeError::Unsupported("no stub observe_view response configured".into()))
        })
    }

    fn acquire_lease(
        &self,
        _holder: cua_contract::ClientIdentity,
        _ttl_ms: Option<u64>,
        _domain: Option<InputDomain>,
    ) -> BoxFuture<'_, Result<cua_contract::LeaseToken, BridgeError>> {
        Box::pin(async { Err(BridgeError::Unsupported("stub backend issues no leases".into())) })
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
            self.state.submit_calls.fetch_add(1, Ordering::SeqCst);
            Ok(SubmitOutcome::Executed {
                observation_id: 1,
                queued_ms: 0,
                execution_ms: 0,
            })
        })
    }

    fn update_coexistence(
        &self,
        policy: CoexistencePolicy,
    ) -> BoxFuture<'_, Result<CoexistencePolicy, BridgeError>> {
        Box::pin(async move { Ok(policy) })
    }

    fn stop(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async { Ok(stub_status().session) })
    }

    fn pause(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async { Ok(stub_status().session) })
    }

    fn resume(&self) -> BoxFuture<'_, Result<ControlStatus, BridgeError>> {
        Box::pin(async { Ok(stub_status().session) })
    }

    fn list_windows(&self, _query: String) -> BoxFuture<'_, Result<Vec<cua_kiki_bridge::backend::WindowEntry>, BridgeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn focus_window(&self, id: String) -> BoxFuture<'_, Result<cua_kiki_bridge::backend::WindowEntry, BridgeError>> {
        Box::pin(async move { Err(BridgeError::Unsupported(format!("stub cannot focus {id}"))) })
    }

    fn restore_window(&self, id: String) -> BoxFuture<'_, Result<cua_kiki_bridge::backend::WindowEntry, BridgeError>> {
        Box::pin(async move { Err(BridgeError::Unsupported(format!("stub cannot restore {id}"))) })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async { Ok(()) })
    }

    fn clipboard_get(&self) -> BoxFuture<'_, Result<String, BridgeError>> {
        Box::pin(async { Ok(String::new()) })
    }

    fn clipboard_set(&self, _text: String) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), BridgeError>> {
        Box::pin(async { Ok(()) })
    }
}

fn stub_topology() -> DisplayTopology {
    let primary_bounds = Rect {
        x: 0,
        y: 0,
        width: 1280,
        height: 720,
    };
    let secondary_bounds = Rect {
        x: -1920,
        y: 0,
        width: 1920,
        height: 1080,
    };
    DisplayTopology {
        bounds: Rect {
            x: -1920,
            y: 0,
            width: 3200,
            height: 1080,
        },
        monitors: vec![
            monitor("secondary", secondary_bounds, 1.5, false),
            monitor("primary", primary_bounds, 1.0, true),
        ],
        pointer: Some(PointerState {
            point: NormPoint { x: 0.4, y: 0.6 },
            left: false,
            right: false,
            scroll: 0,
        }),
        topology_hash: 0x1234_5678_9abc_def0,
    }
}

static BRIDGE_ENV_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

#[tokio::test(flavor = "multi_thread")]
async fn p0_1_1_protocol_topology_queries_avoid_any_capture_and_resolved_media_reaches_observe_view() {
    let _env_guard = BRIDGE_ENV_LOCK.lock().await;
    let topology = stub_topology();
    let backend = Arc::new(StubBackend::new(topology.clone()));
    let (mut bridge, _ready) = KikiHarness::start(backend.clone()).await;

    let pointer = topology.pointer.expect("pointer");
    let (px, py) = pointer.point.to_pixel(topology.bounds).expect("pointer pixel");
    let expected_cursor = json!({"x": px, "y": py});

    // listMonitors: native topology only, sorted primary-first JSON contract intact.
    let monitors = bridge.result("listMonitors", json!({})).await;
    assert_eq!(monitors["virtualScreen"], json!(topology.bounds));
    assert_eq!(monitors["cursor"], expected_cursor);
    assert_eq!(monitors["selfElevated"], false);
    let list = monitors["monitors"].as_array().expect("monitors array");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["id"], "primary");
    assert_eq!(list[0]["index"], 0);
    assert_eq!(list[0]["deviceName"], "primary");
    assert_eq!(list[0]["primary"], true);
    assert_eq!(list[0]["dpiX"], 96);
    assert_eq!(list[0]["workArea"], json!(topology.monitors[1].bounds));
    assert_eq!(list[1]["id"], "secondary");
    assert_eq!(list[1]["primary"], false);
    assert_eq!(list[1]["dpiX"], 144);
    assert_eq!(list[1]["dpiY"], 144);
    assert_eq!(list[1]["scaleFactor"], 1.5);
    assert_eq!(backend.state().preview_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.state().list_monitor_calls.load(Ordering::SeqCst), 1);

    // getCursorPos: same topology query, no preview capture.
    let cursor = bridge.result("getCursorPos", json!({})).await;
    assert_eq!(cursor, expected_cursor);
    assert_eq!(backend.state().preview_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.state().list_monitor_calls.load(Ordering::SeqCst), 2);

    // ensure_bounds (through mouseMove) also uses topology without any preview capture.
    let moved = bridge.result("mouseMove", json!({"screenX": 100, "screenY": 200})).await;
    assert_eq!(moved["ok"], true);
    assert_eq!(moved["requestedPoint"], json!({"x": 100, "y": 200}));
    assert_eq!(backend.state().preview_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.state().list_monitor_calls.load(Ordering::SeqCst), 3);
    assert_eq!(backend.state().submit_calls.load(Ordering::SeqCst), 1);

    // Unknown monitor id errors cleanly without falling back to a capture.
    let unknown = bridge
        .error("capture", json!({"monitorId": "ghost", "format": "png"}))
        .await;
    assert_eq!(unknown["code"], -32602, "unknown monitor: {unknown}");
    assert_eq!(unknown["data"]["code"], "invalid_params");
    assert_eq!(backend.state().preview_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.state().observe_view_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.state().list_monitor_calls.load(Ordering::SeqCst), 4);

    // Monitor-targeted capture resolves bounds from topology then calls observe_view once.
    let secondary_bounds = topology.monitors[0].bounds;
    backend.set_view_response(
        stub_observation_meta(secondary_bounds, ImageFormat::Png, 1280, 720, Some("0123456789abcdef")),
        b"placeholder-not-a-png".to_vec(),
    );
    let captured = bridge
        .result("capture", json!({"monitorId": "secondary", "format": "png", "overlay": "none"}))
        .await;
    assert_eq!(captured["pixelHash"], "0123456789abcdef");
    assert_eq!(captured["imageSize"], json!({"width": 1280, "height": 720}));
    assert_eq!(captured["logicalSize"], json!({"width": 1920, "height": 1080}));
    assert_eq!(captured["targetOrigin"], json!({"x": -1920, "y": 0}));
    assert_eq!(captured["geometry"]["source_bounds"], json!(secondary_bounds));
    assert_eq!(decode_base64(&captured), b"placeholder-not-a-png".to_vec());
    assert_eq!(backend.state().preview_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.state().observe_view_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.state().list_monitor_calls.load(Ordering::SeqCst), 5);
    let recorded = backend.last_view_request().expect("observe_view request");
    assert_eq!(recorded.capture.monitor_id.as_deref(), Some("secondary"));
    assert_eq!(recorded.roi, Some(secondary_bounds));
    // Bridge channel defaults remain 1280x900 / quality 80 with shared defaults.
    assert_eq!(recorded.capture.max_size, Some((1280, 900)));
    assert_eq!(recorded.format, ImageFormat::Png);
    assert_eq!(recorded.quality, Some(80));
    assert_eq!(recorded.resize_filter, Some(ResizeFilter::FastBilinear));
    assert_eq!(recorded.png_compression, Some(PngCompression::Fast));
    assert_eq!(recorded.png_filter, Some(PngFilter::Sub));
    assert_eq!(recorded.jpeg_subsampling, Some(JpegSubsampling::S444));
    assert!(!recorded.include_accessibility);
    assert_eq!(recorded.max_accessibility_nodes, None);
    assert_eq!(recorded.max_accessibility_depth, None);

    // Per-call params override max size, quality and every encoder/filter option.
    let explicit_bounds = Rect {
        x: 0,
        y: 0,
        width: 320,
        height: 180,
    };
    let jpeg_image = patterned_frame(320, 180);
    let jpeg_bytes = encode_jpeg_rgba(&jpeg_image, 80, JpegSubsampling::S444).expect("encode jpeg");
    backend.set_view_response(
        stub_observation_meta(explicit_bounds, ImageFormat::Jpeg, 320, 180, None),
        jpeg_bytes,
    );
    let overridden = bridge
        .result(
            "capture",
            json!({
                "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "maxWidth": 640, "maxHeight": 360, "quality": 91,
                "resizeFilter": "lanczos3", "pngCompression": "best",
                "pngFilter": "adaptive", "jpegSubsampling": "s420",
                "format": "jpeg", "overlay": "none",
            }),
        )
        .await;
    assert_eq!(overridden["mimeType"], "image/jpeg");
    assert_eq!(overridden["imageSize"], json!({"width": 320, "height": 180}));
    let recorded = backend.last_view_request().expect("overridden view request");
    assert_eq!(recorded.capture.max_size, Some((640, 360)));
    assert_eq!(recorded.quality, Some(91));
    assert_eq!(recorded.resize_filter, Some(ResizeFilter::Lanczos3));
    assert_eq!(recorded.png_compression, Some(PngCompression::Best));
    assert_eq!(recorded.png_filter, Some(PngFilter::Adaptive));
    assert_eq!(recorded.jpeg_subsampling, Some(JpegSubsampling::S420));
    assert_eq!(recorded.format, ImageFormat::Jpeg);
    assert_eq!(
        recorded.roi,
        Some(Rect {
            x: 0,
            y: 0,
            width: 320,
            height: 180,
        })
    );

    // Invalid enum overrides are rejected before any backend call.
    let invalid = bridge
        .error("capture", json!({"resizeFilter": "nearest", "format": "png"}))
        .await;
    assert_eq!(invalid["code"], -32602, "invalid filter: {invalid}");
    assert_eq!(invalid["data"]["code"], "invalid_params");

    assert_eq!(backend.state().preview_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.state().observe_view_calls.load(Ordering::SeqCst), 2);

    bridge.shutdown().await;
}

// ---------------------------------------------------------------------------
// P0-2: PNG no-grid sampled_pixel_hash passthrough skips decoding; grid and
// JPEG keep the decoding/re-encoding path
// ---------------------------------------------------------------------------

fn explicit_capture_params(width: u32, height: u32, format: &str, overlay: &str) -> Value {
    json!({
        "originX": 0, "originY": 0, "targetW": width, "targetH": height,
        "format": format, "overlay": overlay,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn p0_2_png_sampled_hash_bypasses_decode_while_grid_jpeg_and_legacy_decode() {
    let topology = stub_topology();
    let backend = Arc::new(StubBackend::new(topology));
    let (mut bridge, _ready) = KikiHarness::start(backend.clone()).await;

    // (a) PNG without overlay + meta.sampled_pixel_hash: invalid PNG placeholder
    // bytes pass straight through, proving zero decode and zero re-hash.
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 240,
        height: 160,
    };
    let placeholder = b"not-a-png-and-never-decoded".to_vec();
    backend.set_view_response(
        stub_observation_meta(bounds, ImageFormat::Png, 240, 160, Some("feedface01234567")),
        placeholder.clone(),
    );
    let fast = bridge
        .result("capture", explicit_capture_params(240, 160, "png", "none"))
        .await;
    assert_eq!(fast["pixelHash"], "feedface01234567");
    assert_eq!(fast["imageSize"], json!({"width": 240, "height": 160}));
    assert_eq!(fast["byteLength"], placeholder.len());
    assert_eq!(decode_base64(&fast), placeholder);

    // (b) PNG without overlay + real PNG bytes still passthrough the daemon hash
    // verbatim instead of recomputing it.
    let plain = patterned_frame(64, 48);
    let plain_png = encode_png_rgba(&plain, PngCompression::Fast, PngFilter::Sub).expect("encode png");
    let true_plain_hash = sampled_pixel_hash(&plain);
    let sentinel = "00000000deadbeef";
    assert_ne!(true_plain_hash, sentinel);
    let plain_bounds = Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 48,
    };
    backend.set_view_response(
        stub_observation_meta(plain_bounds, ImageFormat::Png, 64, 48, Some(sentinel)),
        plain_png.clone(),
    );
    let passthrough = bridge
        .result("capture", explicit_capture_params(64, 48, "png", "none"))
        .await;
    assert_eq!(passthrough["pixelHash"], sentinel);
    assert_eq!(passthrough["imageSize"], json!({"width": 64, "height": 48}));
    assert_eq!(decode_base64(&passthrough), plain_png);

    // (c) Old daemon compatibility: PNG without sampled_pixel_hash decodes and
    // computes the sampled digest on the delivered raster (matching the encoder).
    backend.set_view_response(
        stub_observation_meta(plain_bounds, ImageFormat::Png, 64, 48, None),
        plain_png.clone(),
    );
    let legacy = bridge
        .result("capture", explicit_capture_params(64, 48, "png", "none"))
        .await;
    assert_eq!(legacy["pixelHash"], true_plain_hash);
    assert_eq!(legacy["imageSize"], json!({"width": 64, "height": 48}));
    assert_eq!(decode_base64(&legacy), plain_png);

    // (d) PNG + grid overlay: decodes, draws the grid, re-encodes lossless PNG and
    // hashes the overlaid raster instead of trusting the pre-overlay hash.
    let mut base = RgbaImage::new(240, 160);
    for pixel in base.pixels_mut() {
        *pixel = Rgba([10, 20, 30, 255]);
    }
    let base_png = encode_png_rgba(&base, PngCompression::Fast, PngFilter::Sub).expect("encode base png");
    backend.set_view_response(
        stub_observation_meta(bounds, ImageFormat::Png, 240, 160, Some("ffffffffffffffff")),
        base_png.clone(),
    );
    let gridded = bridge
        .result("capture", explicit_capture_params(240, 160, "png", "grid"))
        .await;
    let gridded_png = decode_base64(&gridded);
    assert_ne!(gridded_png, base_png, "grid overlay must re-encode the PNG");
    let gridded_image = image::load_from_memory(&gridded_png)
        .expect("decode gridded png")
        .to_rgba8();
    assert_eq!(gridded_image.dimensions(), (240, 160));
    // Major (500/1000) grid line is drawn at x=120 in exact major color.
    assert_eq!(gridded_image.get_pixel(120, 150).0, [44, 94, 79, 230]);
    assert_ne!(gridded_image.get_pixel(120, 150).0, [10, 20, 30, 255]);
    let gridded_hash = sampled_pixel_hash(&gridded_image);
    assert_eq!(gridded["pixelHash"], gridded_hash);
    assert_ne!(gridded["pixelHash"], "ffffffffffffffff");
    assert_eq!(gridded["imageSize"], json!({"width": 240, "height": 160}));

    // (e) JPEG never takes the PNG passthrough even if a peer sets sampled_pixel_hash:
    // bridge decodes and computes the hash on the decoded raster, delivering raw bytes
    // unchanged when no overlay is requested.
    let jpeg_src = patterned_frame(64, 48);
    let raw_jpeg = encode_jpeg_rgba(&jpeg_src, 80, JpegSubsampling::S444).expect("encode jpeg");
    let decoded_jpeg = image::load_from_memory(&raw_jpeg).expect("decode raw jpeg").to_rgba8();
    let decoded_jpeg_hash = sampled_pixel_hash(&decoded_jpeg);
    backend.set_view_response(
        stub_observation_meta(plain_bounds, ImageFormat::Jpeg, 64, 48, Some("ffffffffffffffff")),
        raw_jpeg.clone(),
    );
    let jpeg = bridge
        .result("capture", explicit_capture_params(64, 48, "jpeg", "none"))
        .await;
    assert_eq!(jpeg["mimeType"], "image/jpeg");
    assert_eq!(jpeg["imageSize"], json!({"width": 64, "height": 48}));
    assert_eq!(decode_base64(&jpeg), raw_jpeg, "non-grid JPEG must not re-encode");
    assert_eq!(jpeg["pixelHash"], decoded_jpeg_hash);
    assert_ne!(jpeg["pixelHash"], "ffffffffffffffff");

    // (f) JPEG + grid overlay: decode, draw grid, re-encode JPEG and hash the
    // overlaid raster; bytes differ from the source JPEG and remain decodable.
    backend.set_view_response(
        stub_observation_meta(plain_bounds, ImageFormat::Jpeg, 64, 48, Some("ffffffffffffffff")),
        raw_jpeg.clone(),
    );
    let jpeg_grid = bridge
        .result("capture", explicit_capture_params(64, 48, "jpeg", "grid"))
        .await;
    let jpeg_grid_bytes = decode_base64(&jpeg_grid);
    assert_ne!(jpeg_grid_bytes, raw_jpeg, "grid overlay must re-encode JPEG");
    let jpeg_grid_image = image::load_from_memory(&jpeg_grid_bytes)
        .expect("decode gridded jpeg")
        .to_rgba8();
    assert_eq!(jpeg_grid_image.dimensions(), (64, 48));
    // The sampled hash is computed on the overlaid RGBA raster before lossy JPEG
    // encoding (same semantics as the legacy path), never taken from sampled_pixel_hash.
    let jpeg_grid_hash = jpeg_grid["pixelHash"].as_str().expect("gridded jpeg hash");
    assert_eq!(jpeg_grid_hash.len(), 16);
    assert!(jpeg_grid_hash.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert_ne!(jpeg_grid_hash, "ffffffffffffffff");
    assert_ne!(jpeg_grid_hash, decoded_jpeg_hash.as_str());

    bridge.shutdown().await;
}

// ---------------------------------------------------------------------------
// P0-1: IpcBackend falls back when an old resident daemon cannot serve
// ListMonitors
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct MockWireEnvelope {
    protocol_version: u32,
    request: CoreIpcRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListMonitorsMode {
    ProtocolMismatchError,
    InvalidRequestError,
    Disconnect,
    Supported,
}

struct MockIpcState {
    mode: ListMonitorsMode,
    request_log: Mutex<Vec<&'static str>>,
}

impl MockIpcState {
    fn new(mode: ListMonitorsMode) -> Arc<Self> {
        Arc::new(Self {
            mode,
            request_log: Mutex::new(Vec::new()),
        })
    }
}

fn request_label(request: &CoreIpcRequest) -> &'static str {
    match request {
        CoreIpcRequest::Status => "status",
        CoreIpcRequest::ListMonitors => "list_monitors",
        CoreIpcRequest::Observe(_) => "observe",
        CoreIpcRequest::ObservePassive(_) => "observe_passive",
        _ => "other",
    }
}

fn mock_topology() -> DisplayTopology {
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 48,
    };
    DisplayTopology {
        bounds,
        monitors: vec![monitor("primary", bounds, 1.0, true)],
        pointer: Some(PointerState {
            point: NormPoint { x: 0.5, y: 0.5 },
            left: false,
            right: false,
            scroll: 0,
        }),
        topology_hash: 0x1122_3344_5566_7788,
    }
}

fn mock_png_frame(width: u32, height: u32) -> Vec<u8> {
    encode_png_rgba(
        &RgbaImage::from_pixel(width, height, Rgba([10, 20, 30, 255])),
        PngCompression::Fast,
        PngFilter::Sub,
    )
    .expect("encode mock png frame")
}

fn mock_status_response() -> CoreIpcResponse {
    CoreIpcResponse::Status {
        session: ControlStatus {
            state: SessionState::Ready,
            session_id: "mock-ipc-session".into(),
            generation_id: 1,
            scene_revision: 1,
            observation_id: None,
            next_seq: 1,
            review_id: None,
            execution_epoch: ExecutionEpoch(1),
            grant_owner: None,
        },
        coexistence: CoexistencePolicy::default(),
        instance: InstanceMetadata {
            pid: 1234,
            nonce: uuid::Uuid::from_u128(7),
            protocol_version: IPC_PROTOCOL_VERSION,
        },
        capabilities: ServiceCapabilities {
            ego_v1: false,
            desktop_batch: true,
            observe_view: true,
        },
        route: None,
    }
}

fn mock_observation_response() -> CoreIpcResponse {
    let topology = mock_topology();
    CoreIpcResponse::Observation {
        observation_id: 0,
        bounds: topology.bounds,
        image: mock_png_frame(topology.bounds.width, topology.bounds.height),
        monitors: topology.monitors,
        active_window: None,
        pointer: topology.pointer,
    }
}

async fn serve_mock_connection<S>(stream: &mut S, state: &MockIpcState)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut length = [0u8; 4];
    if stream.read_exact(&mut length).await.is_err() {
        return;
    }
    let size = u32::from_be_bytes(length) as usize;
    let mut body = vec![0u8; size];
    if stream.read_exact(&mut body).await.is_err() {
        return;
    }
    let Ok(envelope) = rmp_serde::from_slice::<MockWireEnvelope>(&body) else {
        return;
    };
    state
        .request_log
        .lock()
        .expect("request log")
        .push(request_label(&envelope.request));
    if envelope.protocol_version != IPC_PROTOCOL_VERSION {
        return;
    }
    let response = match &envelope.request {
        CoreIpcRequest::Status => mock_status_response(),
        CoreIpcRequest::ListMonitors => match state.mode {
            ListMonitorsMode::Supported => CoreIpcResponse::Monitors(mock_topology()),
            ListMonitorsMode::ProtocolMismatchError => CoreIpcResponse::Error {
                code: IpcErrorCode::ProtocolMismatch,
                message: "Incompatible or legacy IPC protocol frame".into(),
            },
            ListMonitorsMode::InvalidRequestError => CoreIpcResponse::Error {
                code: IpcErrorCode::InvalidRequest,
                message: "unsupported request".into(),
            },
            // Simulate an older daemon closing the one-request stream when it
            // cannot decode the ListMonitors variant.
            ListMonitorsMode::Disconnect => return,
        },
        CoreIpcRequest::Observe(_) | CoreIpcRequest::ObservePassive(_) => mock_observation_response(),
        _ => CoreIpcResponse::Error {
            code: IpcErrorCode::InvalidRequest,
            message: "unexpected request in P0 mock peer".into(),
        },
    };
    let Ok(encoded) = rmp_serde::to_vec_named(&response) else {
        return;
    };
    let mut frame = Vec::with_capacity(4 + encoded.len());
    frame.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
    frame.extend_from_slice(&encoded);
    let _ = stream.write_all(&frame).await;
    let _ = stream.flush().await;
}

#[cfg(unix)]
fn spawn_mock_endpoint(endpoint: PathBuf, state: Arc<MockIpcState>) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(&endpoint).expect("bind mock unix socket");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                serve_mock_connection(&mut stream, &state).await;
            });
        }
    })
}

#[cfg(windows)]
fn spawn_mock_endpoint(endpoint: PathBuf, state: Arc<MockIpcState>) -> tokio::task::JoinHandle<()> {
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&endpoint)
        .expect("create mock named pipe");
    tokio::spawn(async move {
        loop {
            if server.connect().await.is_err() {
                break;
            }
            let Ok(next) = ServerOptions::new().create(&endpoint) else {
                break;
            };
            let mut connected = std::mem::replace(&mut server, next);
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                serve_mock_connection(&mut connected, &state).await;
            });
        }
    })
}

fn mock_endpoint(name: &str) -> PathBuf {
    let unique = uuid::Uuid::new_v4().simple().to_string();
    if cfg!(windows) {
        return PathBuf::from(format!(r"\\.\pipe\cua-kiki-bridge-p0-{name}-{unique}"));
    }
    // In a directory of its own, which the service makes private. A socket's path is
    // limited to about 100 bytes, most of which the temporary directory takes on macOS.
    let dir = std::env::temp_dir().join(format!("kiki-{}", &unique[..12]));
    std::fs::create_dir(&dir).expect("a directory for the socket");
    dir.join("s.sock")
}

#[cfg(unix)]
fn cleanup_mock_endpoint(endpoint: &Path) {
    let _ = std::fs::remove_file(endpoint);
    let _ = std::fs::remove_dir(endpoint.parent().expect("the socket's directory"));
}

#[cfg(windows)]
fn cleanup_mock_endpoint(_endpoint: &Path) {}

#[tokio::test(flavor = "multi_thread")]
async fn p0_1_2_ipc_backend_falls_back_when_legacy_daemon_rejects_list_monitors() {
    for (name, mode) in [
        ("proto-mismatch", ListMonitorsMode::ProtocolMismatchError),
        ("invalid-request", ListMonitorsMode::InvalidRequestError),
        ("eof", ListMonitorsMode::Disconnect),
        ("supported", ListMonitorsMode::Supported),
    ] {
        let endpoint = mock_endpoint(name);
        let state = MockIpcState::new(mode);
        let server = spawn_mock_endpoint(endpoint.clone(), Arc::clone(&state));
        let backend = IpcBackend::new(
            CoreLocalIpcClient::new(endpoint.clone()).with_timeout(Duration::from_secs(2)),
            default_holder(),
            InputDomain::local_desktop(),
        );

        let first = backend.list_monitors().await.unwrap_or_else(|error| panic!("{name}: {error}"));
        let expected = mock_topology();
        assert_eq!(first.bounds, expected.bounds, "{name}");
        assert_eq!(first.monitors, expected.monitors, "{name}");
        assert_eq!(first.pointer, expected.pointer, "{name}");
        assert_ne!(first.topology_hash, 0, "{name}");
        if mode == ListMonitorsMode::Supported {
            assert_eq!(first, expected, "{name}");
        } else {
            // Fallback derives topology from the passive observation frame.
            let derived_hash = topology_hash(
                &first.monitors,
                (first.bounds.width, first.bounds.height),
                (first.bounds.width, first.bounds.height),
            );
            assert_eq!(first.topology_hash, derived_hash, "{name}");
            assert_eq!(first.bounds.width, 64, "{name}");
            assert_eq!(first.bounds.height, 48, "{name}");
        }

        let second = backend.list_monitors().await.unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(second.bounds, first.bounds, "{name}");
        assert_eq!(second.monitors, first.monitors, "{name}");
        assert_eq!(second.topology_hash, first.topology_hash, "{name}");

        let log = state.request_log.lock().expect("request log").clone();
        if mode == ListMonitorsMode::Supported {
            assert_eq!(log, vec!["list_monitors", "list_monitors"], "{name}");
        } else {
            assert_eq!(
                log,
                vec!["list_monitors", "observe_passive", "observe_passive"],
                "{name}: legacy fallback probes ListMonitors once then stays on passive preview"
            );
            assert_eq!(
                log.iter().filter(|label| **label == "list_monitors").count(),
                1,
                "{name}"
            );
        }
        server.abort();
        cleanup_mock_endpoint(&endpoint);
    }
}

// ---------------------------------------------------------------------------
// P0-4: Node cua-service.mjs syntax contract
// ---------------------------------------------------------------------------

#[test]
fn p0_4_cua_service_mjs_passes_node_syntax_check() {
    let service_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("integrations")
        .join("kiki-cua")
        .join("lib")
        .join("cua-service.mjs");
    assert!(service_path.is_file(), "missing {}", service_path.display());
    let output = std::process::Command::new("node")
        .arg("--check")
        .arg(&service_path)
        .output()
        .expect("node must be available to syntax-check cua-service.mjs");
    assert!(
        output.status.success(),
        "node --check failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------
// R1 BP-S1: Form A JS driver boundary omits unset media params + bridge
// ConfigResolver inherits -> per-call overrides -> restores inheritance
// ---------------------------------------------------------------------------

#[test]
fn bp_s1_cua_service_omits_unset_media_params_at_driver_boundary() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..");
    let service_path = repo_root
        .join("integrations")
        .join("kiki-cua")
        .join("lib")
        .join("cua-service.mjs");
    let definitions_path = repo_root
        .join("integrations")
        .join("kiki-cua")
        .join("lib")
        .join("definitions.mjs");
    let manifest_path = repo_root
        .join("integrations")
        .join("kiki-cua")
        .join("kimi.plugin.json");
    let script = r#"
import fs from 'node:fs';
import { pathToFileURL } from 'node:url';
const svcMod = await import(pathToFileURL(process.argv[1]).href);
const defMod = await import(pathToFileURL(process.argv[2]).href);
const manifest = JSON.parse(fs.readFileSync(process.argv[3], 'utf8'));

// Verify Form A strictly keeps 4 tools and both definitions.mjs and kimi.plugin.json match.
const expectedTools = ['cua_targets', 'cua_observe', 'cua_act', 'cua_windows'];
const defTools = defMod.definitions.map((t) => t.name);
const manifestTools = manifest['x-kiki'].tools.map((t) => t.name);
if (JSON.stringify(defTools) !== JSON.stringify(expectedTools)) {
  throw new Error('definitions.mjs tool set drifted: ' + JSON.stringify(defTools));
}
if (JSON.stringify(manifestTools) !== JSON.stringify(expectedTools)) {
  throw new Error('kimi.plugin.json tool set drifted: ' + JSON.stringify(manifestTools));
}

const defObserveSchema = defMod.definitions.find((t) => t.name === 'cua_observe').parameters;
const manifestObserveSchema = manifest['x-kiki'].tools.find((t) => t.name === 'cua_observe').parameters;

function validateAgainstSchema(schema, args, label) {
  if (typeof args !== 'object' || args === null || Array.isArray(args)) {
    throw new Error(`${label}: args must be object`);
  }
  const props = schema.properties || {};
  for (const [k, v] of Object.entries(args)) {
    if (!(k in props)) {
      if (schema.additionalProperties === false) {
        throw new Error(`${label}: unknown property '${k}' rejected by additionalProperties=false`);
      }
      continue;
    }
    const prop = props[k];
    if (prop.type === 'integer') {
      if (!Number.isInteger(v)) throw new Error(`${label}: '${k}' must be integer`);
      if (prop.minimum !== undefined && v < prop.minimum) throw new Error(`${label}: '${k}' < ${prop.minimum}`);
      if (prop.maximum !== undefined && v > prop.maximum) throw new Error(`${label}: '${k}' > ${prop.maximum}`);
    } else if (prop.type === 'string') {
      if (typeof v !== 'string') throw new Error(`${label}: '${k}' must be string`);
      if (prop.enum && !prop.enum.includes(v)) throw new Error(`${label}: '${k}' not in enum`);
    } else if (prop.type === 'boolean') {
      if (typeof v !== 'boolean') throw new Error(`${label}: '${k}' must be boolean`);
    }
  }
}

// Negative check: unknown parameter must be rejected by both registered schemas.
for (const [label, schema] of [['definitions.mjs', defObserveSchema], ['kimi.plugin.json', manifestObserveSchema]]) {
  let rejected = false;
  try {
    validateAgainstSchema(schema, { bogusParam: 1 }, label);
  } catch {
    rejected = true;
  }
  if (!rejected) throw new Error(`${label}: schema failed to reject unknown property`);
}

const calls = [];
const fakePng = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==';
const driver = {
  async listMonitors() {
    return { monitors: [{ id: 'mon-0', name: 'Primary', primary: true, bounds: { x: 0, y: 0, width: 1920, height: 1080 }, scaleFactor: 1 }] };
  },
  async capture(params) {
    calls.push({ ...params });
    return {
      mimeType: params.format === 'jpeg' ? 'image/jpeg' : 'image/png',
      imageBase64: fakePng,
      imageSize: { width: 1, height: 1 },
      logicalSize: { width: 1920, height: 1080 },
      targetOrigin: { x: 0, y: 0 },
      observationId: calls.length,
    };
  },
  async status() { return { state: 'idle' }; },
  async dispose() {},
};
const svc = svcMod.createCuaService({ localDriver: driver });

const call1 = {};
const call2 = {
  maxWidth: 800,
  maxHeight: 600,
  format: 'jpeg',
  quality: 100,
  includeAccessibility: true,
  maxAccessibilityNodes: 8,
  maxAccessibilityDepth: 4,
};
const call3 = {};
for (const args of [call1, call2, call3]) {
  validateAgainstSchema(defObserveSchema, args, 'definitions.mjs');
  validateAgainstSchema(manifestObserveSchema, args, 'kimi.plugin.json');
}

const r1 = await svc.executeTool('cua_observe', call1);
if (r1?.isError) throw new Error('first cua_observe failed: ' + JSON.stringify(r1));
const r2 = await svc.executeTool('cua_observe', call2);
if (r2?.isError) throw new Error('second cua_observe failed: ' + JSON.stringify(r2));
const r3 = await svc.executeTool('cua_observe', call3);
if (r3?.isError) throw new Error('third cua_observe failed: ' + JSON.stringify(r3));
if (calls.length !== 3) throw new Error('expected 3 driver capture calls, got ' + calls.length);
const [first, second, third] = calls;
if ('maxWidth' in first || 'maxHeight' in first || 'quality' in first || 'format' in first || 'maxAccessibilityNodes' in first || 'maxAccessibilityDepth' in first) {
  throw new Error('omitted cua_observe must not hardcode media/ax params: ' + JSON.stringify(first));
}
if (second.maxWidth !== 800 || second.maxHeight !== 600 || second.quality !== 100 || second.format !== 'jpeg' || second.maxAccessibilityNodes !== 8 || second.maxAccessibilityDepth !== 4) {
  throw new Error('explicit cua_observe override not forwarded: ' + JSON.stringify(second));
}
if ('maxWidth' in third || 'maxHeight' in third || 'quality' in third || 'format' in third || 'maxAccessibilityNodes' in third || 'maxAccessibilityDepth' in third) {
  throw new Error('subsequent omitted cua_observe must restore inheritance: ' + JSON.stringify(third));
}
await svc.dispose();
"#;
    let output = std::process::Command::new("node")
        .arg("--input-type=module")
        .arg("-e")
        .arg(script)
        .arg(&service_path)
        .arg(&definitions_path)
        .arg(&manifest_path)
        .output()
        .expect("run node cua-service BP-S1 schema + driver boundary check");
    assert!(
        output.status.success(),
        "node BP-S1 check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn bp_s1_bridge_inherits_global_env_overrides_per_call_and_restores_inheritance() {
    let _guard = BRIDGE_ENV_LOCK.lock().await;

    struct EnvReset(Vec<(&'static str, Option<String>)>);
    impl Drop for EnvReset {
        fn drop(&mut self) {
            for (k, prev) in self.0.drain(..) {
                // SAFETY: guarded by process-wide BRIDGE_ENV_LOCK in this test binary.
                unsafe {
                    match prev {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }

    let overrides = [
        ("CUA_MEDIA_MAX_WIDTH", "1600"),
        ("CUA_MEDIA_MAX_HEIGHT", "900"),
        ("CUA_MEDIA_JPEG_QUALITY", "92"),
        ("CUA_MEDIA_FORMAT", "jpeg"),
        ("CUA_A11Y_MAX_DEPTH", "5"),
        ("CUA_A11Y_MAX_NODES", "22"),
        ("CUA_A11Y_TEXT_CAP_CHARS", "40"),
        ("CUA_A11Y_TIMEOUT_MS", "700"),
    ];
    let mut prev = Vec::new();
    for (k, v) in overrides {
        prev.push((k, std::env::var(k).ok()));
        // SAFETY: guarded by BRIDGE_ENV_LOCK.
        unsafe { std::env::set_var(k, v) };
    }
    let _reset = EnvReset(prev);

    let backend = Arc::new(StubBackend::new(stub_topology()));
    let jpeg_bytes = encode_jpeg_rgba(&patterned_frame(320, 180), 92, JpegSubsampling::S444).expect("jpeg");
    let png_bytes = encode_png_rgba(&patterned_frame(320, 180), PngCompression::Fast, PngFilter::Sub).expect("png");
    let view_bounds = Rect {
        x: 0,
        y: 0,
        width: 320,
        height: 180,
    };
    backend.set_view_response(
        stub_observation_meta(view_bounds, ImageFormat::Jpeg, 320, 180, None),
        jpeg_bytes.clone(),
    );

    let (mut bridge, _ready) = KikiHarness::start(backend.clone()).await;

    // 1. Omitted media & a11y params inherit the Global env layer.
    let inherited = bridge
        .result(
            "capture",
            json!({
                "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "includeAccessibility": true, "overlay": "none",
            }),
        )
        .await;
    assert_eq!(inherited["mimeType"], "image/jpeg");
    let req1 = backend.last_view_request().expect("inherited request");
    assert_eq!(req1.capture.max_size, Some((1600, 900)));
    assert_eq!(req1.format, ImageFormat::Jpeg);
    assert_eq!(req1.quality, Some(92));
    assert_eq!(req1.max_accessibility_depth, Some(5));
    assert_eq!(req1.max_accessibility_nodes, Some(22));
    assert_eq!(req1.accessibility_text_cap_chars, Some(40));
    assert_eq!(req1.accessibility_timeout_ms, Some(700));

    // 2. Explicit per-call params override the Global env layer.
    backend.set_view_response(
        stub_observation_meta(view_bounds, ImageFormat::Png, 320, 180, None),
        png_bytes,
    );
    let overridden = bridge
        .result(
            "capture",
            json!({
                "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "maxWidth": 640, "maxHeight": 360, "format": "png", "quality": 70,
                "includeAccessibility": true,
                "maxAccessibilityDepth": 3, "maxAccessibilityNodes": 11,
                "overlay": "none",
            }),
        )
        .await;
    assert_eq!(overridden["mimeType"], "image/png");
    let req2 = backend.last_view_request().expect("overridden request");
    assert_eq!(req2.capture.max_size, Some((640, 360)));
    assert_eq!(req2.format, ImageFormat::Png);
    assert_eq!(req2.quality, Some(70));
    assert_eq!(req2.max_accessibility_depth, Some(3));
    assert_eq!(req2.max_accessibility_nodes, Some(11));
    assert_eq!(req2.accessibility_text_cap_chars, Some(40));
    assert_eq!(req2.accessibility_timeout_ms, Some(700));

    // 3. Subsequent omitted call restores inheritance from Global env.
    backend.set_view_response(
        stub_observation_meta(view_bounds, ImageFormat::Jpeg, 320, 180, None),
        jpeg_bytes,
    );
    let restored = bridge
        .result(
            "capture",
            json!({
                "originX": 0, "originY": 0, "targetW": 320, "targetH": 180,
                "includeAccessibility": true, "overlay": "none",
            }),
        )
        .await;
    assert_eq!(restored["mimeType"], "image/jpeg");
    let req3 = backend.last_view_request().expect("restored request");
    assert_eq!(req3.capture.max_size, Some((1600, 900)));
    assert_eq!(req3.format, ImageFormat::Jpeg);
    assert_eq!(req3.quality, Some(92));
    assert_eq!(req3.max_accessibility_depth, Some(5));
    assert_eq!(req3.max_accessibility_nodes, Some(22));

    bridge.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bp_s1_single_axis_request_preserves_untouched_default_axis_and_honors_explicit_clear() {
    let _guard = BRIDGE_ENV_LOCK.lock().await;

    struct EnvReset(Vec<(&'static str, Option<String>)>);
    impl Drop for EnvReset {
        fn drop(&mut self) {
            for (k, prev) in self.0.drain(..) {
                // SAFETY: guarded by BRIDGE_ENV_LOCK.
                unsafe {
                    match prev {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }

    let keys = [
        "CUA_BRIDGE_CONFIG_JSON",
        "CUA_MEDIA_MAX_WIDTH",
        "CUA_MEDIA_MAX_HEIGHT",
        "CUA_MEDIA_MAX_EDGE",
        "CUA_MEDIA_FORMAT",
        "CUA_MEDIA_JPEG_QUALITY",
    ];
    let mut prev = Vec::new();
    for k in keys {
        prev.push((k, std::env::var(k).ok()));
        // SAFETY: guarded by BRIDGE_ENV_LOCK.
        unsafe { std::env::remove_var(k) };
    }
    let _reset = EnvReset(prev);

    let backend = Arc::new(StubBackend::new(stub_topology()));
    let png_bytes = encode_png_rgba(&patterned_frame(320, 180), PngCompression::Fast, PngFilter::Sub).expect("png");
    let view_bounds = Rect {
        x: 0,
        y: 0,
        width: 3840,
        height: 2160,
    };
    backend.set_view_response(
        stub_observation_meta(view_bounds, ImageFormat::Png, 320, 180, None),
        png_bytes,
    );
    let (mut bridge, _ready) = KikiHarness::start(backend.clone()).await;

    // 1. Only maxHeight=1080 -> maxWidth retains Form A default 1280 (4K -> 1280x720).
    let _ = bridge
        .result(
            "capture",
            json!({
                "originX": 0, "originY": 0, "targetW": 3840, "targetH": 2160,
                "maxHeight": 1080, "overlay": "none",
            }),
        )
        .await;
    let req_h = backend.last_view_request().expect("maxHeight-only request");
    assert_eq!(req_h.capture.max_size, Some((1280, 1080)));

    // 2. Only maxWidth=1920 -> maxHeight retains Form A default 900 (4K -> 1600x900).
    let _ = bridge
        .result(
            "capture",
            json!({
                "originX": 0, "originY": 0, "targetW": 3840, "targetH": 2160,
                "maxWidth": 1920, "overlay": "none",
            }),
        )
        .await;
    let req_w = backend.last_view_request().expect("maxWidth-only request");
    assert_eq!(req_w.capture.max_size, Some((1920, 900)));

    // 3. Explicit clear maxWidth=0 + maxHeight=1080 -> unbounds width (u32::MAX, 1080).
    let _ = bridge
        .result(
            "capture",
            json!({
                "originX": 0, "originY": 0, "targetW": 3840, "targetH": 2160,
                "maxWidth": 0, "maxHeight": 1080, "overlay": "none",
            }),
        )
        .await;
    let req_clear = backend.last_view_request().expect("explicit clear request");
    assert_eq!(req_clear.capture.max_size, Some((u32::MAX, 1080)));

    // 4. Explicit maxEdge=1920 -> overrides default 1280x900 box with (1920, 1920).
    let _ = bridge
        .result(
            "capture",
            json!({
                "originX": 0, "originY": 0, "targetW": 3840, "targetH": 2160,
                "maxEdge": 1920, "overlay": "none",
            }),
        )
        .await;
    let req_edge = backend.last_view_request().expect("maxEdge request");
    assert_eq!(req_edge.capture.max_size, Some((1920, 1920)));

    bridge.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bp_l3_mcp_desktop_observe_reports_true_mime_type_for_png_and_jpeg() {
    use base64::Engine as _;
    use cua_kiki_bridge::backend::{EmbeddedBackend, EmbeddedOptions};
    use cua_kiki_bridge::protocol::serve_mcp;
    use deskdive::control::ExecutionMode;
    use deskdive::desktop::FakeDesktop;

    let _guard = BRIDGE_ENV_LOCK.lock().await;

    struct EnvReset(Option<String>);
    impl Drop for EnvReset {
        fn drop(&mut self) {
            // SAFETY: guarded by BRIDGE_ENV_LOCK.
            unsafe {
                match self.0.take() {
                    Some(v) => std::env::set_var("CUA_MEDIA_FORMAT", v),
                    None => std::env::remove_var("CUA_MEDIA_FORMAT"),
                }
            }
        }
    }
    let _reset = EnvReset(std::env::var("CUA_MEDIA_FORMAT").ok());

    let desktop = Arc::new(FakeDesktop::new());
    desktop.set_frame(patterned_frame(1280, 720)).expect("set frame");
    let backend: Arc<dyn BridgeBackend> = Arc::new(
        EmbeddedBackend::start_with_desktop(
            desktop,
            EmbeddedOptions {
                execution_mode: ExecutionMode::DryRun,
                coexistence: CoexistencePolicy::default(),
                domain: InputDomain::local_desktop(),
            },
        )
        .await
        .expect("start embedded backend"),
    );

    let (mut client_writer, server_reader) = tokio::io::duplex(1 << 20);
    let (server_writer, client_reader) = tokio::io::duplex(1 << 20);
    let server = tokio::spawn(serve_mcp(
        backend,
        BufReader::new(server_reader),
        server_writer,
    ));
    let mut reader = BufReader::new(client_reader);

    async fn mcp_call(
        writer: &mut DuplexStream,
        reader: &mut BufReader<DuplexStream>,
        id: u64,
        method: &str,
        params: Value,
    ) -> Value {
        let mut req = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap();
        req.push(b'\n');
        writer.write_all(&req).await.unwrap();
        writer.flush().await.unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    let _ = mcp_call(
        &mut client_writer,
        &mut reader,
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
    )
    .await;

    // 1. CUA_MEDIA_FORMAT=png -> PNG magic header + mimeType == "image/png"
    // SAFETY: guarded by BRIDGE_ENV_LOCK.
    unsafe { std::env::set_var("CUA_MEDIA_FORMAT", "png") };
    let png_reply = mcp_call(
        &mut client_writer,
        &mut reader,
        2,
        "tools/call",
        json!({"name": "desktop_observe", "arguments": {}}),
    )
    .await;
    let png_img = &png_reply["result"]["content"][1];
    assert_eq!(png_img["mimeType"], "image/png");
    let png_raw = base64::engine::general_purpose::STANDARD
        .decode(png_img["data"].as_str().expect("png base64"))
        .expect("decode png base64");
    assert!(
        png_raw.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]),
        "PNG response must start with PNG magic bytes"
    );

    // 2. CUA_MEDIA_FORMAT=jpeg -> JPEG magic header + mimeType == "image/jpeg"
    // SAFETY: guarded by BRIDGE_ENV_LOCK.
    unsafe { std::env::set_var("CUA_MEDIA_FORMAT", "jpeg") };
    let jpg_reply = mcp_call(
        &mut client_writer,
        &mut reader,
        3,
        "tools/call",
        json!({"name": "desktop_observe", "arguments": {}}),
    )
    .await;
    let jpg_img = &jpg_reply["result"]["content"][1];
    assert_eq!(jpg_img["mimeType"], "image/jpeg");
    let jpg_raw = base64::engine::general_purpose::STANDARD
        .decode(jpg_img["data"].as_str().expect("jpeg base64"))
        .expect("decode jpeg base64");
    assert!(
        jpg_raw.starts_with(&[0xFF, 0xD8, 0xFF]),
        "JPEG response must start with JPEG magic bytes"
    );

    drop(client_writer);
    let _ = server.await;
}

// ---------------------------------------------------------------------------
// R1 BP-S3: Real native Win32 EmbeddedBackend Stop never commits pool/history
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
#[tokio::test(flavor = "multi_thread")]
async fn bp_s3_embedded_native_win32_stop_never_commits_pool_or_history() {
    use cua_kiki_bridge::backend::{EmbeddedBackend, EmbeddedOptions};
    use deskdive::control::ExecutionMode;

    let desktop = deskdive::desktop::platform_desktop().expect("native Win32 desktop");
    assert!(
        desktop.supports_staged_observe(),
        "native Win32 desktop must support staged observe"
    );
    let pool = desktop
        .source_frame_pool()
        .expect("native Win32 source frame pool");
    assert_eq!(pool.len(), 0);

    let backend = Arc::new(
        EmbeddedBackend::start_with_desktop(
            desktop.clone(),
            EmbeddedOptions {
                execution_mode: ExecutionMode::DryRun,
                coexistence: CoexistencePolicy::default(),
                domain: InputDomain::local_desktop(),
            },
        )
        .await
        .expect("start EmbeddedBackend with native Win32 desktop"),
    );

    let topo = backend.list_monitors().await.expect("list_monitors");
    assert!(!topo.monitors.is_empty());
    assert_eq!(pool.len(), 0, "list_monitors must never populate source frame pool");
    let primary_id = topo
        .monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| topo.monitors.first())
        .map(|m| m.id.clone());

    let obs_backend = Arc::clone(&backend);
    let obs_task = tokio::spawn(async move {
        obs_backend
            .observe_view(ObserveViewRequest {
                capture: CaptureRequest {
                    monitor_id: primary_id,
                    max_size: Some((1280, 720)),
                },
                format: ImageFormat::Png,
                ..Default::default()
            })
            .await
    });

    tokio::time::sleep(Duration::from_millis(12)).await;
    let stop_status = backend.stop().await.expect("stop embedded backend");
    assert_eq!(stop_status.state, SessionState::Terminated);
    assert_eq!(stop_status.observation_id, None);
    assert_eq!(
        pool.len(),
        0,
        "source frame pool must remain empty immediately after Stop"
    );

    let obs_result = obs_task.await.expect("observe task join");
    assert!(
        obs_result.is_err(),
        "cancelled observe_view must not deliver a frame after Stop"
    );

    // Wait well past any in-flight native Win32 spawn_blocking completion and
    // verify the stopped observation STILL never committed into the pool or owner.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let status_after = backend.status().await.expect("status after wait");
    assert_eq!(status_after.session.state, SessionState::Terminated);
    assert_eq!(status_after.session.observation_id, None);
    assert_eq!(
        pool.len(),
        0,
        "late native capture completion must never commit to source frame pool after Stop"
    );
    assert!(!pool.contains(1));
}
