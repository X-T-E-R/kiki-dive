//! End-to-end tests of the Kiki driver stdio bridge over the embedded
//! model-free owner and a `FakeDesktop`.
//!
//! Exercises the real `serve_kiki` entry point: ready line, preview-only
//! captures (PNG/JPEG/crop/grid) without a write lease, full input action
//! mapping onto `Primitive`s, remote lease acquire/release, stop/resume,
//! coexistence updates, window listing/focus and unsupported-method errors.

use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use cua_contract::{GrantOwner, MouseButton};
use cua_kiki_bridge::backend::{BridgeBackend, EmbeddedBackend, EmbeddedOptions};
use cua_kiki_bridge::protocol::{ProtocolError, kiki_capabilities_for, serve_kiki};
use deskdive::desktop::{FakeDesktop, FocusCandidate, Primitive};
use image::{Rgba, RgbaImage};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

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
        assert!(line.ends_with('\n'), "reply must be newline framed: {line:?}");
        Some(serde_json::from_str(&line).expect("reply must be pure JSON"))
    }

    async fn send_raw(&mut self, request: &Value) {
        let mut encoded = serde_json::to_vec(request).expect("encode request");
        encoded.push(b'\n');
        self.input.write_all(&encoded).await.expect("write request");
        self.input.flush().await.expect("flush request");
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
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

fn test_frame() -> RgbaImage {
    let mut frame = RgbaImage::new(1280, 720);
    for (x, y, pixel) in frame.enumerate_pixels_mut() {
        *pixel = Rgba([(x % 251) as u8, (y % 241) as u8, ((x + y) % 229) as u8, 255]);
    }
    frame
}

async fn embedded_harness() -> (KikiHarness, FakeDesktop, Value) {
    let fake = FakeDesktop::new();
    fake.set_frame(test_frame()).expect("set fake frame");
    fake.set_windows(Some(vec![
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
    let backend = EmbeddedBackend::start_with_desktop(Arc::new(fake.clone()), EmbeddedOptions::default())
        .await
        .expect("start embedded owner")
        .with_lock_root(
            std::env::temp_dir().join(format!("cua-kiki-bridge-test-{}", uuid::Uuid::new_v4())),
        );
    let (harness, ready) = KikiHarness::start(Arc::new(backend)).await;
    (harness, fake, ready)
}

#[tokio::test(flavor = "multi_thread")]
async fn embedded_kiki_bridge_end_to_end() {
    let (mut bridge, fake, ready) = embedded_harness().await;

    // Startup ready line matches integrations/kiki-cua/lib/win32-bridge.mjs.
    assert_eq!(ready["jsonrpc"], "2.0");
    assert_eq!(ready["method"], "ready");
    assert!(ready.get("id").is_none());
    assert_eq!(ready["params"]["backend"], "cua-kiki-bridge");
    assert_eq!(ready["params"]["version"], "0.1.0");
    assert_eq!(ready["params"]["protocol"], "rust-cua-bridge-v1");
    assert_eq!(
        ready["params"]["capabilities"],
        json!(kiki_capabilities_for(
            cua_kiki_bridge::backend::BackendMode::Embedded,
            &cua_contract::ServiceCapabilities {
                ego_v1: false,
                desktop_batch: true,
                observe_view: true,
            },
        ))
    );
    let panel_token = ready["params"]["humanPanelToken"]
        .as_str()
        .expect("ready must carry a per-session humanPanelToken")
        .to_owned();
    assert!(panel_token.len() >= 32, "panel token must be 16+ random bytes in hex");

    // ping / status (the panel token must never leak into either)
    let pong = bridge.result("ping", json!({})).await;
    assert_eq!(pong["ok"], true);
    assert_eq!(pong["pid"], std::process::id());
    assert!(!pong.to_string().contains(&panel_token));
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["ok"], true);
    assert_eq!(status["mode"], "embedded");
    assert_eq!(status["protocol"], "rust-cua-bridge-v1");
    assert_eq!(
        status["capabilities"],
        json!(kiki_capabilities_for(
            cua_kiki_bridge::backend::BackendMode::Embedded,
            &cua_contract::ServiceCapabilities {
                ego_v1: false,
                desktop_batch: true,
                observe_view: true,
            },
        ))
    );
    assert!(!status.to_string().contains(&panel_token));
    assert_eq!(
        status["coexistence"],
        json!({"operation_mode": "preferred", "auto_yield": false, "deadband_px": 6})
    );
    let initial_state = status["session"]["state"].as_str().expect("session state");
    assert!(
        matches!(initial_state, "ready" | "listening" | "running"),
        "unexpected initial state {initial_state}"
    );

    // listMonitors / getCursorPos
    let monitors = bridge.result("listMonitors", json!({})).await;
    assert_eq!(monitors["monitors"][0]["id"], "primary");
    assert_eq!(monitors["monitors"][0]["primary"], true);
    assert_eq!(monitors["monitors"][0]["bounds"]["width"], 1280);
    assert_eq!(monitors["monitors"][0]["bounds"]["height"], 720);
    assert_eq!(monitors["monitors"][0]["dpiX"], 96);
    assert_eq!(
        monitors["virtualScreen"],
        json!({"x": 0, "y": 0, "width": 1280, "height": 720})
    );
    assert_eq!(monitors["cursor"], json!({"x": 0, "y": 0}));
    assert_eq!(monitors["selfElevated"], false);
    let cursor = bridge.result("getCursorPos", json!({})).await;
    assert_eq!(cursor, json!({"x": 0, "y": 0}));

    // Preview capture (PNG scaled) must not take a write lease.
    let capture = bridge
        .result(
            "capture",
            json!({
                "hwnd": "",
                "originX": 0, "originY": 0, "targetW": 1280, "targetH": 720,
                "maxWidth": 640, "maxHeight": 480, "overlay": "none", "format": "png",
            }),
        )
        .await;
    assert_eq!(capture["mimeType"], "image/png");
    assert_eq!(capture["imageSize"], json!({"width": 640, "height": 360}));
    assert_eq!(capture["logicalSize"], json!({"width": 1280, "height": 720}));
    assert_eq!(capture["targetOrigin"], json!({"x": 0, "y": 0}));
    assert!(capture["cropBounds"].is_null());
    let png = STANDARD
        .decode(capture["imageBase64"].as_str().expect("base64 payload"))
        .expect("decode base64 png");
    assert_eq!(capture["byteLength"], png.len());
    let decoded = image::load_from_memory(&png).expect("decode png");
    assert_eq!((decoded.width(), decoded.height()), (640, 360));
    let hash = capture["pixelHash"].as_str().expect("pixel hash");
    assert_eq!(hash.len(), 16);
    assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(capture["foregroundWindow"], Value::Null);
    assert_eq!(capture["accessibility"], json!([]));

    let status = bridge.result("status", json!({})).await;
    assert!(
        status["session"].get("grant_owner").is_none() || status["session"]["grant_owner"].is_null(),
        "preview capture must not acquire a write lease: {status}"
    );
    assert_eq!(fake.recorded(), Vec::<Primitive>::new());

    // Cropped JPEG + grid overlay.
    let cropped = bridge
        .result(
            "capture",
            json!({
                "hwnd": "", "originX": 0, "originY": 0, "targetW": 1280, "targetH": 720,
                "hasCrop": true, "cropX": 100, "cropY": 50, "cropW": 200, "cropH": 100,
                "maxWidth": 1280, "maxHeight": 900, "overlay": "grid", "format": "jpeg", "quality": 70,
            }),
        )
        .await;
    assert_eq!(cropped["mimeType"], "image/jpeg");
    assert_eq!(cropped["imageSize"], json!({"width": 200, "height": 100}));
    assert_eq!(
        cropped["cropBounds"],
        json!({"x": 100, "y": 50, "width": 200, "height": 100})
    );
    let jpeg = STANDARD
        .decode(cropped["imageBase64"].as_str().expect("base64 payload"))
        .expect("decode base64 jpeg");
    assert_eq!(cropped["byteLength"], jpeg.len());
    let decoded = image::load_from_memory(&jpeg).expect("decode jpeg");
    assert_eq!((decoded.width(), decoded.height()), (200, 100));

    // Window-targeted capture is an explicit unsupported error.
    let error = bridge.error("capture", json!({"hwnd": "0x1001"})).await;
    assert_eq!(error["code"], -32004);
    assert_eq!(error["data"]["code"], "unsupported");

    // Actions through the embedded core owner reach the desktop driver.
    let moved = bridge
        .result("mouseMove", json!({"screenX": 640, "screenY": 360}))
        .await;
    assert_eq!(moved["ok"], true);
    assert_eq!(moved["requestedPoint"], json!({"x": 640, "y": 360}));
    assert!(moved.get("cursor").is_none(), "requested point must not be reported as real cursor");
    let clicked = bridge
        .result(
            "mouseClick",
            json!({"screenX": 640, "screenY": 360, "button": "left", "count": 2}),
        )
        .await;
    assert_eq!(clicked["ok"], true);
    assert_eq!(clicked["blocked"], false);
    let chorded = bridge.result("keyChord", json!({"keys": ["Ctrl", "S"]})).await;
    assert_eq!(chorded["ok"], true);
    let scrolled = bridge
        .result("mouseScroll", json!({"screenX": 640, "screenY": 360, "deltaY": 2}))
        .await;
    assert_eq!(scrolled["ok"], true);
    let dragged = bridge
        .result(
            "mouseDrag",
            json!({"startX": 10, "startY": 20, "endX": 300, "endY": 200, "button": "left"}),
        )
        .await;
    assert_eq!(dragged["ok"], true);
    let typed = bridge.result("typeText", json!({"text": "hi!", "submit": true})).await;
    assert_eq!(typed["ok"], true);

    let recorded = fake.recorded();
    assert!(
        recorded.iter().any(|p| matches!(p, Primitive::Move { .. })),
        "missing move primitive: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|p| matches!(
            p,
            Primitive::Click {
                button: MouseButton::Left,
                count: 2,
                ..
            }
        )),
        "missing double click primitive: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|p| matches!(p, Primitive::Key { chord } if chord == &vec!["Ctrl".to_owned(), "S".to_owned()])),
        "missing key chord primitive: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|p| matches!(p, Primitive::Scroll { delta: -2, .. })),
        "missing scroll primitive with inverted wheel notches: {recorded:?}"
    );
    assert!(
        recorded.iter().any(|p| matches!(p, Primitive::Drag { .. })),
        "missing drag primitive: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|p| matches!(p, Primitive::Text(text) if text == "hi!")),
        "missing text primitive: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|p| matches!(p, Primitive::Key { chord } if chord == &vec!["Enter".to_owned()])),
        "typeText submit must append an Enter key: {recorded:?}"
    );

    // Explicit remote lease acquire / use / release.
    let lease_reply = bridge.result("acquireRemoteLease", json!({"ttl_ms": 30_000})).await;
    assert_eq!(lease_reply["ok"], true);
    let lease = lease_reply["lease"].clone();
    let lease_id = lease["lease_id"]
        .as_u64()
        .or_else(|| lease["lease_id"]["0"].as_u64())
        .unwrap_or_else(|| panic!("lease id shape: {lease}"));
    assert_eq!(lease["holder"]["owner"], json!(GrantOwner::Mcp));
    let status = bridge.result("status", json!({})).await;
    assert_eq!(status["session"]["grant_owner"], "mcp");
    let leased_move = bridge
        .result("mouseMove", json!({"screenX": 100, "screenY": 100}))
        .await;
    assert_eq!(leased_move["ok"], true);
    let missing_lease_id = bridge.error("releaseRemoteLease", json!({})).await;
    assert_eq!(missing_lease_id["code"], -32602);
    assert!(
        missing_lease_id["message"]
            .as_str()
            .expect("message")
            .contains("releaseRemoteLease requires leaseId")
    );
    let released = bridge.result("releaseRemoteLease", json!({"leaseId": lease_id})).await;
    assert_eq!(released["ok"], true);
    assert_eq!(released["released"], true);
    let status = bridge.result("status", json!({})).await;
    assert!(status["session"].get("grant_owner").is_none() || status["session"]["grant_owner"].is_null());

    // Coexistence updates merge onto the current policy.
    let coexistence = bridge
        .result("setCoexistence", json!({"operation_mode": "foreground"}))
        .await;
    assert_eq!(coexistence["ok"], true);
    assert_eq!(
        coexistence["coexistence"],
        json!({
            "operation_mode": "foreground",
            "auto_yield": false,
            "deadband_px": 6,
        })
    );
    let coexistence = bridge.result("setCoexistence", json!({"deadband_px": 12})).await;
    assert_eq!(
        coexistence["coexistence"],
        json!({
            "operation_mode": "foreground",
            "auto_yield": false,
            "deadband_px": 12,
        })
    );
    let bad = bridge.error("setCoexistence", json!({"bogus": 1})).await;
    assert_eq!(bad["code"], -32602);

    // Window listing and focus.
    let windows = bridge.result("listWindows", json!({"query": "notes"})).await;
    assert_eq!(windows["windows"].as_array().map(Vec::len), Some(1));
    assert_eq!(windows["windows"][0]["hwnd"], "0x1001");
    assert_eq!(windows["windows"][0]["title"], "Notes - Editor");
    let all_windows = bridge.result("listWindows", json!({})).await;
    assert_eq!(all_windows["windows"].as_array().map(Vec::len), Some(2));
    let focused = bridge.result("focusWindow", json!({"hwnd": "0x2002"})).await;
    assert_eq!(focused["hwnd"], "0x2002");
    assert_eq!(focused["title"], "Terminal");
    let missing = bridge.error("focusWindow", json!({"hwnd": "0xdead"})).await;
    assert_eq!(missing["code"], -32000);

    // Unsupported methods surface structured errors instead of faking success.
    for (method, params) in [
        ("clipboardGet", json!({})),
        ("clipboardSet", json!({"text": "x"})),
        ("restoreWindow", json!({"hwnd": "0x1001"})),
        ("mouseDown", json!({"screenX": 1, "screenY": 1, "button": "left"})),
        ("mouseUp", json!({"screenX": 1, "screenY": 1, "button": "left"})),
        ("holdKey", json!({"key": "Shift", "durationMs": 100})),
        (
            "mouseScroll",
            json!({"screenX": 1, "screenY": 1, "deltaX": 1, "deltaY": 0}),
        ),
        ("typeText", json!({"text": "x", "mode": "clipboard"})),
    ] {
        let error = bridge.error(method, params).await;
        assert_eq!(error["code"], -32004, "{method}: {error}");
        assert_eq!(error["data"]["code"], "unsupported", "{method}: {error}");
    }
    let released_all = bridge.result("releaseAll", json!({})).await;
    assert_eq!(released_all["ok"], true);

    // Out-of-band stop blocks further actions until resume.
    let stopped = bridge.result("stop", json!({})).await;
    assert_eq!(stopped["stopped"], true);
    assert_eq!(stopped["state"], "terminated");
    let blocked = bridge.error("mouseMove", json!({"screenX": 5, "screenY": 5})).await;
    assert_eq!(blocked["code"], -32001);
    assert_eq!(blocked["data"]["state"], "terminated");
    let denied_resume = bridge.error("resume", json!({})).await;
    assert_eq!(denied_resume["code"], -32001);
    assert_eq!(denied_resume["data"]["state"], "terminated");
    let wrong_resume = bridge
        .error("resume", json!({"humanPanelToken": "not-the-panel-token"}))
        .await;
    assert_eq!(wrong_resume["code"], -32001);
    let resumed = bridge
        .result("resume", json!({"humanPanelToken": panel_token}))
        .await;
    assert_eq!(resumed["ok"], true);
    assert!(matches!(
        resumed["state"].as_str(),
        Some("ready" | "listening" | "running" | "paused")
    ));
    let moved_after = bridge.result("mouseMove", json!({"screenX": 5, "screenY": 5})).await;
    assert_eq!(moved_after["ok"], true);

    // Shutdown replies then terminates the stream.
    let shutdown = bridge.result("shutdown", json!({})).await;
    assert_eq!(shutdown["ok"], true);
    assert_eq!(shutdown["shutdown"], true);
    assert_eq!(bridge.read_line().await, None);
    assert!(bridge.task.await.expect("bridge task").is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn embedded_kiki_request_validation_and_framing() {
    let (mut bridge, _fake, _ready) = embedded_harness().await;

    // Malformed JSON keeps the JSON-RPC parse error code and null id.
    bridge.input.write_all(b"{not json\n").await.expect("write");
    bridge.input.flush().await.expect("flush");
    let reply = bridge.read_line().await.expect("parse error reply");
    assert_eq!(reply["id"], Value::Null);
    assert_eq!(reply["error"]["code"], -32700);

    // Notifications without id are ignored.
    bridge.send_raw(&json!({"jsonrpc": "2.0", "method": "heartbeat"})).await;
    let pong = bridge.result("ping", json!({})).await;
    assert_eq!(pong["ok"], true);

    // Unknown method is a structured invalid-params error, not a hang.
    let unknown = bridge.error("teleportMouse", json!({})).await;
    assert_eq!(unknown["code"], -32602);

    // Out-of-bounds coordinates reject before any action is submitted.
    let out_of_bounds = bridge
        .error(
            "mouseClick",
            json!({"screenX": 5000, "screenY": 5000, "button": "left"}),
        )
        .await;
    assert_eq!(out_of_bounds["code"], -32602);

    // Right-button drag and non-empty click modifiers are explicitly unsupported.
    let right_drag = bridge
        .error(
            "mouseDrag",
            json!({"startX": 1, "startY": 1, "endX": 2, "endY": 2, "button": "right"}),
        )
        .await;
    assert_eq!(right_drag["code"], -32004);
    let modified = bridge
        .error(
            "mouseClick",
            json!({"screenX": 1, "screenY": 1, "button": "left", "modifiers": ["Ctrl"]}),
        )
        .await;
    assert_eq!(modified["code"], -32004);
    assert_eq!(modified["data"]["code"], "unsupported");

    // takeover is the Kiki driver's out-of-band stop alias.
    let takeover = bridge.result("takeover", json!({})).await;
    assert_eq!(takeover["stopped"], true);
    assert_eq!(takeover["state"], "terminated");
    let blocked = bridge.error("mouseMove", json!({"screenX": 1, "screenY": 1})).await;
    assert_eq!(blocked["code"], -32001);
    assert_eq!(blocked["data"]["state"], "terminated");
}
