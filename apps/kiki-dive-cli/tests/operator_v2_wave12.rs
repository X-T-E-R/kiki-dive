//! Offline falsifiable end-to-end tests for Operator v2 Blueprint §八 Wave 1 + Wave 2.
//!
//! Runs with zero GUI windows, zero audible audio, zero real mouse/keyboard input,
//! isolated temp directories, unique IPC pipes, loopback HTTP fixtures (LLM, `/v1/models`,
//! SkyDive CPR bootstrap, `kiki.cua.provider.v1` remote bus, Streamable HTTP MCP),
//! independent mutable `DesktopBackend`, and scripted SkyDive transports.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use cua_brain::key_ref::EnvAndFileKeyStore;
use cua_brain::skydive::transport::TransportFuture;
use cua_brain::skydive::{
    RtcTrackSelection, SkydiveRtcTransport, TransportEvent, TransportStats, VideoPixelFormat,
};
use cua_brain::tool_catalog::DiveToolCatalog;
use cua_brain::turn_engine::{VisionFrameSlot, attach_tool_result_image_to_vision_slot};
use divekit_contract::{
    AxNodeSummary, AxStatus, AxSummary, BatchReceipt, CaptureRequest, ClientIdentity, CoreAction,
    Envelope, GrantOwner, InputDomain, MouseButton, ObserveViewRequest, StepOutcome, StepReceipt,
    Target, WindowInfo,
};
use cua_targets::{
    AndroidPhoneAdapter, McpConnectionState, TargetError, TargetToolRunner as _,
    UuRemoteFleetRunner,
};
use kiki_dive_runtime::config::{McpServerEntryConfig, McpTransportKind, TargetsSettings, ToolsSettings};
use kiki_dive_runtime::daemon::{
    AcceptanceCriterion, ActionDeliveryStatus, ActionRetrySafety, CriterionCheck, CriterionWhen,
    DaemonIpc as _, DaemonServer, DiscoverScope, IpcRequest, IpcResponse, JobRef, LocalIpcClient,
    ModelAvailabilityStatus, OperatorControl, OperatorEngine, OperatorEnginePreference,
    OperatorMode, OperatorPreparedRun, OperatorReceipt, OperatorResourceKey, OperatorRunContext,
    OperatorRunner, OperatorStartError, OperatorStatus, OperatorSteerCommand, OperatorSteerError,
    OperatorSteerSink, OperatorTaskContract, ResourceAccess, ResourceReservation, SteerDelivery,
    TargetBinding, TaskState, VerificationResult, WaitForSpec, spawn_ipc_server,
};
use divekit_desktop::desktop::{
    Capabilities, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate, HotkeyClaims,
    InputEvent, Observation, Primitive, Receipt,
};
use kiki_dive_runtime::overlay::{HudOptions, NoopOverlay};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use kiki_dive_cli::e1_client::E1Client;
use kiki_dive_cli::mcp_runtime::{mcp_connection_reports, test_mcp_connection};
use kiki_dive_cli::operator::FormBOperatorRunner;
use kiki_dive_cli::operator::delivery::{
    AcceptedOperatorReport, ModelFinding, ModelReportPayload, ModelReportStatus,
};
use kiki_dive_cli::operator::evidence::{
    HostObservationSample, SettlementInput, evaluate_check_on_sample, evaluate_wait_for,
    settle_operator_receipt,
};
use kiki_dive_cli::resident_daemon::{Backends, launch_resident_daemon_with_backends};
use kiki_dive_cli::tool_wiring::{
    MountTargetScope, OperatorActionDeliveryTracker, mount_configured_targets_scoped,
};
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod support;
use support::{HttpFixture, MockHttpResponse, binary, isolated_home, non_blank_frame, unique_pipe};

// ---------------------------------------------------------------------------
// Independent mutable AX DesktopBackend observer (counts every local touch)
// ---------------------------------------------------------------------------

struct CountingDesktopState {
    window_title: String,
    observe_count: usize,
    passive_observe_count: usize,
    apply_count: usize,
}

struct CountingAxDesktop {
    inner: Arc<FakeDesktop>,
    state: Arc<Mutex<CountingDesktopState>>,
}

impl CountingAxDesktop {
    fn new(window_title: &str) -> Arc<Self> {
        let inner = Arc::new(FakeDesktop::new());
        inner
            .set_frame(non_blank_frame())
            .expect("seed non-blank frame");
        inner.set_active_window(Some(WindowInfo {
            id: "win-1".into(),
            title: window_title.into(),
            app: Some("app.exe".into()),
            bounds: Some(divekit_contract::Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            }),
            editable: Some(true),
        }));
        Arc::new(Self {
            inner,
            state: Arc::new(Mutex::new(CountingDesktopState {
                window_title: window_title.into(),
                observe_count: 0,
                passive_observe_count: 0,
                apply_count: 0,
            })),
        })
    }

    fn observe_count(&self) -> usize {
        self.state.lock().unwrap().observe_count
    }

    fn passive_observe_count(&self) -> usize {
        self.state.lock().unwrap().passive_observe_count
    }

    fn apply_count(&self) -> usize {
        self.state.lock().unwrap().apply_count
    }
}

impl DesktopBackend for CountingAxDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.state.lock().unwrap().observe_count += 1;
        self.inner.observe(request)
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.state.lock().unwrap().passive_observe_count += 1;
        self.inner.observe_passive(request)
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.state.lock().unwrap().apply_count += 1;
        self.inner.apply(observation_id, primitive, cancellation_token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn events_claiming(
        &self,
        hotkeys: Arc<HotkeyClaims>,
    ) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events_claiming(hotkeys)
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.inner.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn list_windows(&self) -> BoxFuture<'_, Result<Option<Vec<FocusCandidate>>, DesktopError>> {
        self.inner.list_windows()
    }

    fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
        self.inner.focus_window_by_id(id)
    }

    fn source_frame_pool(&self) -> Option<Arc<divekit_frame::SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn accessibility_summary(
        &self,
        _window_id: Option<&str>,
        _max_nodes: u32,
    ) -> BoxFuture<'_, AxSummary> {
        let title = self.state.lock().unwrap().window_title.clone();
        Box::pin(async move {
            AxSummary {
                status: AxStatus::Ok,
                detail: None,
                window_id: Some("win-1".into()),
                window_title: Some(title),
                sampled_at_ms: 1_700_000_000_001,
                nodes: vec![AxNodeSummary {
                    node_ref: "ax-1".into(),
                    role: "TextField".into(),
                    label: Some("Status".into()),
                    value: Some("ready".into()),
                    states: vec!["enabled".into()],
                    bounds: Some(divekit_contract::Rect {
                        x: 10,
                        y: 10,
                        width: 200,
                        height: 30,
                    }),
                    is_password: false,
                }],
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Live daemon harness with isolated config dir & env file
// ---------------------------------------------------------------------------

struct WaveDaemon {
    endpoint: PathBuf,
    config_path: PathBuf,
    home: tempfile::TempDir,
    server: DaemonServer,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl WaveDaemon {
    async fn start_with_files(
        config_toml: &str,
        env_contents: Option<&str>,
        skills: &[(&str, &str)],
        desktop: Arc<dyn DesktopBackend>,
        runner: Option<Arc<dyn OperatorRunner>>,
    ) -> Self {
        let home = tempfile::tempdir().expect("temp home");
        let config_path = home.path().join("deskdive.toml");
        std::fs::write(&config_path, config_toml).expect("write deskdive.toml");
        if let Some(env_text) = env_contents {
            std::fs::write(home.path().join("env"), env_text).expect("write env file");
        }
        for (skill_name, skill_md) in skills {
            let dir = home.path().join("skills").join(skill_name);
            std::fs::create_dir_all(&dir).expect("create skill dir");
            std::fs::write(dir.join("SKILL.md"), skill_md).expect("write SKILL.md");
        }
        let desk_app = kiki_dive_runtime::config::AppConfig::from_toml_str(config_toml)
            .expect("Kiki Dive config parses");
        let server = launch_resident_daemon_with_backends(
            desk_app,
            HudOptions::default(),
            Some(home.path().to_path_buf()),
            config_path.clone(),
            true,
            false,
            Backends {
                audio: None,
                overlay: Some(Arc::new(NoopOverlay::new())),
                desktop: Some(desktop),
                operator_runner: runner,
            },
        )
        .await
        .expect("launch resident daemon");
        let endpoint = unique_pipe("opv2");
        let handle = spawn_ipc_server(endpoint.clone(), server.clone()).expect("spawn ipc");
        Self {
            endpoint,
            config_path,
            home,
            server,
            handle,
        }
    }

    fn client(&self) -> LocalIpcClient {
        LocalIpcClient::new(self.endpoint.clone())
    }

    async fn shutdown(self) {
        self.server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.handle).await;
    }
}

fn chat_tool_call(call_id: &str, name: &str, arguments: Value) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": format!("chatcmpl-{call_id}"),
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": call_id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": arguments.to_string()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130}
        }),
    )
}

fn chat_text(content: &str) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": "chatcmpl-text",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 80, "completion_tokens": 20, "total_tokens": 100}
        }),
    )
}

fn tiny_png_bytes() -> Vec<u8> {
    let img = image::RgbaImage::from_fn(16, 16, |x, y| {
        image::Rgba([(x * 16) as u8, (y * 16) as u8, 200, 255])
    });
    let mut cursor = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode png");
    cursor.into_inner()
}

async fn start_operator(client: &LocalIpcClient, contract: OperatorTaskContract) -> JobRef {
    let task_id = JobRef(Uuid::new_v4());
    match client
        .request(IpcRequest::OperatorStart { task_id, contract })
        .await
        .expect("operator start ipc")
    {
        IpcResponse::OperatorTask(view) => {
            assert_eq!(view.task_id, task_id.0);
            task_id
        }
        other => panic!("expected OperatorTask on start, got {other:?}"),
    }
}

async fn wait_for_receipt(client: &LocalIpcClient, task_id: JobRef) -> OperatorReceipt {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        match client
            .request(IpcRequest::OperatorControl(OperatorControl::Status {
                task_id: task_id.0,
                after_seq: None,
                limit: None,
            }))
            .await
            .expect("status ipc")
        {
            IpcResponse::OperatorTask(view) if view.state == TaskState::Finished => {
                return view.receipt.expect("terminal task must carry receipt");
            }
            IpcResponse::OperatorTask(_) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for operator task {task_id:?}"
                );
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            other => panic!("unexpected OperatorControl::Status response: {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Scripted offline SkyDive RTC transport (matches operator_protocol.rs)
// ---------------------------------------------------------------------------

struct ScriptedSkydiveTransport {
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<TransportEvent>>,
    tx: mpsc::UnboundedSender<TransportEvent>,
    frames_sent: AtomicU64,
    closed: Arc<AtomicBool>,
    on_answer: Arc<dyn Fn(&str, &mpsc::UnboundedSender<TransportEvent>) + Send + Sync>,
    on_send: Arc<dyn Fn(&str, &mpsc::UnboundedSender<TransportEvent>) + Send + Sync>,
}

impl SkydiveRtcTransport for ScriptedSkydiveTransport {
    fn selection(&self) -> RtcTrackSelection {
        RtcTrackSelection::NativeRust
    }

    fn create_offer(&self) -> TransportFuture<'_, String> {
        Box::pin(async { Ok("v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n".into()) })
    }

    fn set_answer(&self, sdp: String) -> TransportFuture<'_, ()> {
        (self.on_answer)(&sdp, &self.tx);
        Box::pin(async { Ok(()) })
    }

    fn send_event(&self, json: String) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            (self.on_send)(&json, &self.tx);
            Ok(())
        })
    }

    fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
        Box::pin(async move { Ok(self.rx.lock().await.recv().await) })
    }

    fn push_video_rgb_or_i420(
        &self,
        _f: VideoPixelFormat,
        _w: u32,
        _h: u32,
        _d: Vec<u8>,
    ) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let n = self.frames_sent.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = self
                .tx
                .send(TransportEvent::VideoDelivered { frames_sent: n });
            Ok(())
        })
    }

    fn push_audio_pcm16(&self, _s: Vec<i16>) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn request_keyframe(&self) -> TransportFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn stats(&self) -> TransportFuture<'_, TransportStats> {
        Box::pin(async { Ok(TransportStats::default()) })
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        self.closed.store(true, Ordering::Release);
        let _ = self.tx.send(TransportEvent::Closed("closed".into()));
        Box::pin(async { Ok(()) })
    }
}

// ===========================================================================
// Test 1: Wave 1 Discover — summary/models/targets/tools/schema pagination,
//         broken unrelated provider isolation, live single-provider refresh,
//         fallback retention on error, zero secret/URL/path leak, CLI smoke
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wave1_discover_drilldown_refresh_isolation_and_zero_leak() {
    let secret_token = "sk-super-secret-discover-leak-check-99999";
    let fail_refresh = Arc::new(AtomicBool::new(false));
    let fail_flag = Arc::clone(&fail_refresh);
    let probe_hits = Arc::new(AtomicUsize::new(0));
    let probe_hits_ref = Arc::clone(&probe_hits);

    let vision_http = HttpFixture::start(move |req| {
        if req.method == "GET" && req.path == "/v1/models" {
            probe_hits_ref.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                req.header("authorization"),
                Some(format!("Bearer {secret_token}").as_str()),
                "refresh probe must forward configured provider credential"
            );
            if fail_flag.load(Ordering::Acquire) {
                return MockHttpResponse::raw(
                    500,
                    "text/plain",
                    format!(
                        "upstream exploded for {secret_token} at http://127.0.0.1:9999/v1/models file C:\\Users\\leak\\deskdive.toml"
                    ),
                );
            }
            return MockHttpResponse::json(
                200,
                json!({
                    "data": [
                        {"id": "reader-v2"},
                        {"id": "probed-ultra-9"}
                    ]
                }),
            );
        }
        MockHttpResponse::json(404, json!({"error": "not_found"}))
    });

    let primary_http = HttpFixture::start(|_req| MockHttpResponse::json(200, json!({"data": []})));

    let cfg_toml = format!(
        r#"version = 1
local_only = true

[providers.primary]
kind = "openai-compat"
model = "alpha-default"
endpoint = "{primary}/v1"

[providers.vision_lab]
kind = "openai-compat"
model = "reader-v2"
endpoint = "{vision}/v1"
api_key_env = "VISION_LAB_DISCOVER_API_KEY"

[providers.broken_unrelated]
kind = "openai-compat"
model = "blocked-remote-model"
endpoint = "https://remote.invalid/v1"

[routing]
speech = "disabled"
brain = "primary"
decide = "primary"
motor = "direct"
verify = "os"

[targets.devices.demo_remote]
kind = "remote"
label = "Demo Remote"
resource_id = "uu:demo-1"

[tools.mcp.servers.mcp_alpha]
name = "Alpha MCP"
enabled = true
transport = "http"
url = "http://127.0.0.1:19999/mcp"
"#,
        primary = primary_http.base_url,
        vision = vision_http.base_url,
    );

    let env_text = format!("VISION_LAB_DISCOVER_API_KEY={secret_token}\n");
    let skill_md =
        "---\nname: audit-receipt\ndescription: Audit receipt numbers\n---\nAlways check receipt ID.\n";
    let desktop = CountingAxDesktop::new("Main");
    let daemon = WaveDaemon::start_with_files(
        &cfg_toml,
        Some(&env_text),
        &[("audit-receipt", skill_md)],
        desktop.clone(),
        None,
    )
    .await;
    let client = daemon.client();

    // 1. DaemonStatus preserves operator_version=Some(1) and advertises v2 capabilities.
    match client.request(IpcRequest::Status).await.expect("status") {
        IpcResponse::Status(st) => {
            assert_eq!(st.operator_version, Some(1));
            assert_eq!(st.operator_versions, vec![1, 2]);
            for cap in [
                "discover",
                "concurrent_resources",
                "byok_cross_target",
                "v2_predicates",
            ] {
                assert!(
                    st.operator_capabilities.iter().any(|c| c == cap),
                    "missing capability {cap} in {:?}",
                    st.operator_capabilities
                );
            }
        }
        other => panic!("expected Status, got {other:?}"),
    }

    // 2. Summary discover does NOT call HTTP models probe, keeps healthy BYOK despite broken_unrelated,
    //    and reports model_list_complete=false for SkyDive.
    let summary = match client
        .request(IpcRequest::OperatorControl(OperatorControl::Discover {
            scope: DiscoverScope::Summary,
            topic: None,
            engine: None,
            provider: None,
            target: None,
            refresh: false,
            cursor: None,
            limit: None,
        }))
        .await
        .expect("discover summary")
    {
        IpcResponse::OperatorDiscover(resp) => resp,
        other => panic!("expected OperatorDiscover, got {other:?}"),
    };
    assert_eq!(probe_hits.load(Ordering::SeqCst), 0);
    assert_eq!(summary.protocol_version, 1);
    assert_eq!(summary.supported_versions, vec![1, 2]);
    let byok_eng = summary
        .engines
        .iter()
        .find(|e| e.engine == OperatorEngine::Byok)
        .expect("byok summary");
    assert!(byok_eng.available);
    assert_eq!(byok_eng.default_provider.as_deref(), Some("primary"));
    assert_eq!(byok_eng.default_model.as_deref(), Some("alpha-default"));
    assert!(byok_eng.model_list_complete);
    let sky_eng = summary
        .engines
        .iter()
        .find(|e| e.engine == OperatorEngine::Skydive)
        .expect("skydive summary");
    assert!(!sky_eng.model_list_complete);
    assert!(
        summary
            .unavailable_reasons
            .iter()
            .any(|r| r.contains("broken_unrelated")),
        "broken provider should be reported in unavailable_reasons without dropping healthy ones: {:?}",
        summary.unavailable_reasons
    );

    // 3. Paginated models drill-down (limit=1, cursor).
    let page1 = match client
        .request(IpcRequest::OperatorControl(OperatorControl::Discover {
            scope: DiscoverScope::Models,
            topic: None,
            engine: Some(OperatorEnginePreference::Byok),
            provider: None,
            target: None,
            refresh: false,
            cursor: None,
            limit: Some(1),
        }))
        .await
        .expect("models page1")
    {
        IpcResponse::OperatorDiscover(r) => r,
        other => panic!("expected OperatorDiscover, got {other:?}"),
    };
    assert_eq!(page1.models.len(), 1);
    assert!(page1.has_more);
    let cursor = page1.next_cursor.clone().expect("next_cursor");
    let page2 = match client
        .request(IpcRequest::OperatorControl(OperatorControl::Discover {
            scope: DiscoverScope::Models,
            topic: None,
            engine: Some(OperatorEnginePreference::Byok),
            provider: None,
            target: None,
            refresh: false,
            cursor: Some(cursor),
            limit: Some(1),
        }))
        .await
        .expect("models page2")
    {
        IpcResponse::OperatorDiscover(r) => r,
        other => panic!("expected OperatorDiscover, got {other:?}"),
    };
    assert_eq!(page2.models.len(), 1);
    assert_ne!(page1.models[0].model, page2.models[0].model);

    // 4. Live single-provider refresh hits loopback /v1/models and merges probed models as Listed.
    let refreshed = match client
        .request(IpcRequest::OperatorControl(OperatorControl::Discover {
            scope: DiscoverScope::Models,
            topic: None,
            engine: Some(OperatorEnginePreference::Byok),
            provider: Some("vision_lab".into()),
            target: None,
            refresh: true,
            cursor: None,
            limit: None,
        }))
        .await
        .expect("refresh ok")
    {
        IpcResponse::OperatorDiscover(r) => r,
        other => panic!("expected OperatorDiscover, got {other:?}"),
    };
    assert_eq!(probe_hits.load(Ordering::SeqCst), 1);
    let probed = refreshed
        .models
        .iter()
        .find(|m| m.model == "probed-ultra-9")
        .expect("probed model must appear");
    assert_eq!(probed.status, ModelAvailabilityStatus::Listed);
    assert_eq!(probed.provider.as_deref(), Some("vision_lab"));

    // 5. Failed refresh preserves local configured model AND leaks ZERO secrets/URLs/paths/env names.
    fail_refresh.store(true, Ordering::Release);
    let failed_refresh = match client
        .request(IpcRequest::OperatorControl(OperatorControl::Discover {
            scope: DiscoverScope::Models,
            topic: None,
            engine: Some(OperatorEnginePreference::Byok),
            provider: Some("vision_lab".into()),
            target: None,
            refresh: true,
            cursor: None,
            limit: None,
        }))
        .await
        .expect("refresh error fallback")
    {
        IpcResponse::OperatorDiscover(r) => r,
        other => panic!("expected OperatorDiscover, got {other:?}"),
    };
    assert!(
        failed_refresh
            .models
            .iter()
            .any(|m| m.provider.as_deref() == Some("vision_lab") && m.model == "reader-v2"),
        "failed refresh must preserve configured local models"
    );
    let serialized = serde_json::to_string(&failed_refresh).expect("serialize");
    for forbidden in [
        secret_token,
        "http://127.0.0.1",
        "deskdive.toml",
        "VISION_LAB_DISCOVER_API_KEY",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "discover output leaked forbidden token '{forbidden}': {serialized}"
        );
    }

    // 6. Targets vs Tools separation: ego is strictly in tools, never in targets; skill & mcp in tools.
    let targets = match client
        .request(IpcRequest::OperatorControl(OperatorControl::Discover {
            scope: DiscoverScope::Targets,
            topic: None,
            engine: None,
            provider: None,
            target: None,
            refresh: false,
            cursor: None,
            limit: None,
        }))
        .await
        .expect("targets")
    {
        IpcResponse::OperatorDiscover(r) => r,
        other => panic!("expected OperatorDiscover, got {other:?}"),
    };
    assert!(targets.targets.iter().any(|t| t.id == "local:desktop"));
    assert!(
        targets
            .targets
            .iter()
            .any(|t| t.id == "uu:demo-1" || t.id == "remote:uu:demo-1")
    );
    assert!(
        !targets.targets.iter().any(|t| t.id.contains("ego")),
        "browser ego must never masquerade as a device target: {:?}",
        targets.targets
    );

    let tools = match client
        .request(IpcRequest::OperatorControl(OperatorControl::Discover {
            scope: DiscoverScope::Tools,
            topic: None,
            engine: None,
            provider: None,
            target: None,
            refresh: false,
            cursor: None,
            limit: None,
        }))
        .await
        .expect("tools")
    {
        IpcResponse::OperatorDiscover(r) => r,
        other => panic!("expected OperatorDiscover, got {other:?}"),
    };
    assert!(
        tools
            .tools
            .iter()
            .any(|t| t.id == "ego" && t.group == "browser")
    );
    assert!(
        tools
            .tools
            .iter()
            .any(|t| t.id == "mcp:mcp_alpha" && t.group == "mcp")
    );
    assert!(
        tools
            .tools
            .iter()
            .any(|t| t.id == "skill:audit-receipt" && t.group == "skills")
    );

    // 7. Schema topic drill-down + CLI smoke check.
    let schema = match client
        .request(IpcRequest::OperatorControl(OperatorControl::Discover {
            scope: DiscoverScope::Schema,
            topic: Some("criteria".into()),
            engine: None,
            provider: None,
            target: None,
            refresh: false,
            cursor: None,
            limit: None,
        }))
        .await
        .expect("schema")
    {
        IpcResponse::OperatorDiscover(r) => r,
        other => panic!("expected OperatorDiscover, got {other:?}"),
    };
    let schema_str = schema.schema.expect("schema payload").to_string();
    assert!(schema_str.contains("window_present"));
    assert!(schema_str.contains("ax_present"));
    assert!(schema_str.contains("text_contains"));
    assert!(schema_str.contains("wait_for"));

    let ep = daemon.endpoint.to_string_lossy().into_owned();
    let cli_home = tempfile::tempdir().expect("cli home");
    let cli_out = tokio::task::spawn_blocking({
        let home = cli_home.path().to_path_buf();
        move || {
            let mut cmd = binary();
            isolated_home(&mut cmd, &home);
            cmd.args([
                "--json",
                "--ipc-endpoint",
                &ep,
                "operator",
                "discover",
                "--scope",
                "summary",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run operator discover cli")
        }
    })
    .await
    .unwrap();
    assert!(
        cli_out.status.success(),
        "cli operator discover failed: {}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_json: Value =
        serde_json::from_str(String::from_utf8_lossy(&cli_out.stdout).trim()).expect("cli json");
    assert_eq!(cli_json["protocol_version"], 1);
    assert_eq!(cli_json["supported_versions"], json!([1, 2]));

    daemon.shutdown().await;
}

// ===========================================================================
// Test 2: Wave 1 Binding wire-through (BYOK & SkyDive) + config immutability
//         + explicit selection disables silent fallback + all counter-examples
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wave1_binding_wire_through_byok_skydive_and_counterexamples() {
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let fallback_hits = Arc::new(AtomicUsize::new(0));
    let secondary_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let secondary_fail_503 = Arc::new(AtomicBool::new(false));

    let p_hits = Arc::clone(&primary_hits);
    let primary_http = HttpFixture::start(move |_req| {
        p_hits.fetch_add(1, Ordering::SeqCst);
        chat_text("primary-should-not-be-called")
    });

    let f_hits = Arc::clone(&fallback_hits);
    let fallback_http = HttpFixture::start(move |_req| {
        f_hits.fetch_add(1, Ordering::SeqCst);
        chat_text("fallback-should-not-be-called")
    });

    let sec_bodies = Arc::clone(&secondary_bodies);
    let sec_fail = Arc::clone(&secondary_fail_503);
    let secondary_calls = Arc::new(AtomicUsize::new(0));
    let sec_calls = Arc::clone(&secondary_calls);
    let secondary_http = HttpFixture::start(move |req| {
        if let Ok(v) = serde_json::from_str::<Value>(&req.body) {
            sec_bodies.lock().unwrap().push(v);
        }
        if sec_fail.load(Ordering::Acquire) {
            return MockHttpResponse::json(503, json!({"error": "upstream_unavailable"}));
        }
        let n = sec_calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            let report = json!({
                "rev": 0,
                "status": "completed",
                "summary": "Secondary model verified.",
                "findings": [{"criterion_id": "c1", "observed": "Main"}],
                "blocker": null,
                "side_finds": []
            });
            chat_tool_call(
                "call_rep_1",
                "send_user_message",
                json!({"text": report.to_string(), "continue_work": false}),
            )
        } else {
            chat_text("done")
        }
    });

    // SkyDive CPR bootstrap receiver capturing exact wire session.model & reasoning_effort.
    let sky_bootstrap_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sky_bodies_ref = Arc::clone(&sky_bootstrap_bodies);
    let cpr_http = HttpFixture::start(move |req| {
        if req.method == "POST" {
            if let Ok(v) = serde_json::from_str::<Value>(&req.body) {
                sky_bodies_ref.lock().unwrap().push(v);
            }
            MockHttpResponse::json(
                201,
                json!({
                    "transport": {
                        "type": "webrtc",
                        "sdp": "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n"
                    },
                    "session": { "id": "sd-wave1-sess" }
                }),
            )
            .with_header("x-cpr-skydive-media-mode", "cpr_relay")
        } else {
            MockHttpResponse::json(404, json!({"error": "not_found"}))
        }
    });

    let sky_key_env = "KIKIDIVE_WAVE1_TEST_SKYDIVE_KEY";
    unsafe {
        std::env::set_var(sky_key_env, "sk-test-sky-wave1-key-12345");
    }
    let sky_factory: kiki_dive_cli::operator::SkydiveTransportFactory = Arc::new(move || {
        let (tx, rx) = mpsc::unbounded_channel();
        let on_answer: Arc<dyn Fn(&str, &mpsc::UnboundedSender<TransportEvent>) + Send + Sync> =
            Arc::new(move |_sdp, tx| {
                let _ = tx.send(TransportEvent::DataChannelOpen);
                let _ = tx.send(TransportEvent::DataMessage(
                    json!({
                        "type": "session.created",
                        "session": {
                            "id": "sd-wave1-sess",
                            "model": "sky-custom-v9",
                            "tools": ["surface_manage", "send_user_message"]
                        }
                    })
                    .to_string(),
                ));
                let report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": "SkyDive custom model verified.",
                    "findings": [{"criterion_id": "s1", "observed": "ok"}],
                    "blocker": null,
                    "side_finds": []
                });
                let _ = tx.send(TransportEvent::DataMessage(
                    json!({
                        "type": "tool.call",
                        "call_id": "tc-sky-1",
                        "name": "send_user_message",
                        "arguments": {
                            "text": report.to_string(),
                            "continue_work": false
                        }
                    })
                    .to_string(),
                ));
            });
        let on_send: Arc<dyn Fn(&str, &mpsc::UnboundedSender<TransportEvent>) + Send + Sync> =
            Arc::new(|_raw, _tx| {});
        Box::new(ScriptedSkydiveTransport {
            rx: tokio::sync::Mutex::new(rx),
            tx,
            frames_sent: AtomicU64::new(0),
            closed: Arc::new(AtomicBool::new(false)),
            on_answer,
            on_send,
        })
    });

    let cfg_toml = format!(
        r#"version = 1
local_only = true

[providers.primary]
kind = "openai-compat"
model = "shared-model-x"
endpoint = "{primary}/v1"

[providers.vision_lab]
kind = "openai-compat"
model = "shared-model-x"
endpoint = "{secondary}/v1"

[providers.fallback_prov]
kind = "openai-compat"
model = "fallback-model"
endpoint = "{fallback}/v1"

[providers.missing_key_prov]
kind = "openai-compat"
model = "secret-only-model"
endpoint = "{secondary}/v1"
api_key_env = "KIKIDIVE_UNSET_SECRET_FOR_TEST_999"

[routing]
speech = "disabled"
brain = "primary"
brain_fallbacks = ["fallback_prov"]
decide = "primary"
motor = "direct"
verify = "os"

[ui.skydive_gateway]
base_url = "{cpr}"
key_env = "{sky_key_env}"

[skydive]
access_method = "relay"
model = "sky-default-model"
headless = true

[tools.permissions.chat]
remote_desktop = false
"#,
        primary = primary_http.base_url,
        secondary = secondary_http.base_url,
        fallback = fallback_http.base_url,
        cpr = cpr_http.base_url,
    );

    let env_text = format!("{sky_key_env}=sk-test-sky-wave1-key-12345\n");
    let desktop = CountingAxDesktop::new("Main");
    let runner = Arc::new(FormBOperatorRunner::new().with_skydive_transport_factory(sky_factory));
    let daemon = WaveDaemon::start_with_files(
        &cfg_toml,
        Some(&env_text),
        &[],
        desktop.clone(),
        Some(runner),
    )
    .await;
    let client = daemon.client();
    let toml_before = std::fs::read(&daemon.config_path).expect("read toml before");

    // 1. BYOK non-default provider + custom model + reasoning_effort wire-through.
    let byok_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "provider": "vision_lab",
        "model": "reader-custom-override",
        "reasoning_effort": "high",
        "mode": "observe",
        "goal": "Check window title using non-default provider and model.",
        "acceptance_criteria": [{
            "id": "c1",
            "description": "Window title is Main",
            "check": { "kind": "window_title_eq", "title": "Main" }
        }]
    }))
    .expect("v2 byok contract");

    let byok_job = start_operator(&client, byok_contract.clone()).await;
    let byok_receipt = wait_for_receipt(&client, byok_job).await;
    assert_eq!(byok_receipt.status, OperatorStatus::Completed);
    assert!(byok_receipt.verified);
    assert_eq!(primary_hits.load(Ordering::SeqCst), 0);
    assert_eq!(fallback_hits.load(Ordering::SeqCst), 0);
    {
        let bodies = secondary_bodies.lock().unwrap();
        assert!(!bodies.is_empty(), "vision_lab fixture must receive request");
        assert_eq!(bodies[0]["model"], "reader-custom-override");
    }
    let binding = byok_receipt.binding.expect("v2 receipt must carry binding");
    assert_eq!(binding.resolved.engine, OperatorEngine::Byok);
    assert_eq!(binding.resolved.provider.as_deref(), Some("vision_lab"));
    assert_eq!(binding.resolved.model, "reader-custom-override");
    assert_eq!(binding.wire.reasoning_effort.as_deref(), Some("high"));
    // deskdive.toml must remain bit-for-bit untouched!
    assert_eq!(
        std::fs::read(&daemon.config_path).expect("read toml after"),
        toml_before
    );

    // 2. Explicit BYOK selection facing 503 MUST NOT silently fall back to brain_fallbacks!
    secondary_fail_503.store(true, Ordering::Release);
    let fail_job = start_operator(&client, byok_contract).await;
    let fail_receipt = wait_for_receipt(&client, fail_job).await;
    assert_ne!(fail_receipt.status, OperatorStatus::Completed);
    assert_eq!(
        fallback_hits.load(Ordering::SeqCst),
        0,
        "explicit provider/model must NEVER silently fall back to brain_fallbacks"
    );

    // 3. SkyDive non-default model + `minimal -> xlow` effort wire-through.
    let sky_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "skydive",
        "model": "sky-custom-v9",
        "reasoning_effort": "minimal",
        "target": "local:primary",
        "mode": "observe",
        "goal": "Verify SkyDive custom model and effort wire-through.",
        "acceptance_criteria": [{
            "id": "s1",
            "description": "Observe desktop"
        }]
    }))
    .expect("v2 skydive contract");
    let sky_job = start_operator(&client, sky_contract).await;
    let sky_receipt = wait_for_receipt(&client, sky_job).await;
    assert_eq!(
        sky_receipt.status,
        OperatorStatus::Completed,
        "sky_receipt unexpected status: {sky_receipt:?}"
    );
    {
        let bodies = sky_bootstrap_bodies.lock().unwrap();
        assert!(!bodies.is_empty(), "CPR bootstrap must receive POST");
        assert_eq!(bodies[0]["session"]["model"], "sky-custom-v9");
        assert_eq!(bodies[0]["session"]["computer"]["reasoning_effort"], "xlow");
    }
    let sky_binding = sky_receipt.binding.expect("skydive binding");
    assert_eq!(sky_binding.resolved.engine, OperatorEngine::Skydive);
    assert_eq!(sky_binding.resolved.model, "sky-custom-v9");
    assert_eq!(sky_binding.wire.reasoning_effort.as_deref(), Some("xlow"));
    assert!(
        sky_binding
            .adjustments
            .iter()
            .any(|a| a.contains("minimal->xlow")),
        "missing minimal->xlow adjustment: {:?}",
        sky_binding.adjustments
    );
    assert_eq!(
        sky_binding
            .confirmed
            .as_ref()
            .and_then(|c| c.session_id.as_deref()),
        Some("sd-wave1-sess")
    );

    // 4. All Wave 1 binding counter-examples at the real OperatorStart boundary:
    let cases: Vec<(&str, Value)> = vec![
        (
            "ambiguous_model",
            json!({
                "schema_version": 2,
                "engine": "auto",
                "model": "shared-model-x",
                "mode": "observe",
                "goal": "Ambiguous model without provider",
                "acceptance_criteria": [{"id": "a", "description": "x"}]
            }),
        ),
        (
            "model_not_found",
            json!({
                "schema_version": 2,
                "engine": "auto",
                "model": "totally-unknown-model-999",
                "mode": "observe",
                "goal": "Unknown model without engine/provider",
                "acceptance_criteria": [{"id": "a", "description": "x"}]
            }),
        ),
        (
            "incompatible_selection",
            json!({
                "schema_version": 2,
                "engine": "skydive",
                "provider": "vision_lab",
                "mode": "observe",
                "goal": "SkyDive cannot take BYOK provider",
                "acceptance_criteria": [{"id": "a", "description": "x"}]
            }),
        ),
        (
            "missing_credential",
            json!({
                "schema_version": 2,
                "engine": "byok",
                "provider": "missing_key_prov",
                "mode": "observe",
                "goal": "Missing credential provider",
                "acceptance_criteria": [{"id": "a", "description": "x"}]
            }),
        ),
        (
            "capability_disabled",
            json!({
                "schema_version": 2,
                "engine": "byok",
                "provider": "primary",
                "target": "remote:uu:demo-1",
                "mode": "observe",
                "goal": "Remote desktop disabled for chat/byok",
                "acceptance_criteria": [{"id": "a", "description": "x"}]
            }),
        ),
        (
            "budget_unsupported",
            json!({
                "schema_version": 2,
                "engine": "byok",
                "provider": "primary",
                "mode": "observe",
                "goal": "Cost cap without tariff",
                "budget": { "max_cost_micro_usd": 1000 },
                "acceptance_criteria": [{"id": "a", "description": "x"}]
            }),
        ),
    ];

    for (expected_code, raw_contract) in cases {
        let contract: OperatorTaskContract =
            serde_json::from_value(raw_contract).expect("parse counter-example contract");
        match client
            .request(IpcRequest::OperatorStart {
                task_id: JobRef(Uuid::new_v4()),
                contract,
            })
            .await
            .expect("ipc")
        {
            IpcResponse::Error { code, message } => {
                assert_eq!(
                    code, expected_code,
                    "expected error code '{expected_code}', got '{code}' ({message})"
                );
            }
            other => panic!("expected Error({expected_code}), got {other:?}"),
        }
    }

    daemon.shutdown().await;
}

// ===========================================================================
// Test 3: Wave 2A — BYOK cross-target remote (`kiki.cua.provider.v1`),
//         zero local desktop touch + symmetric local positive control,
//         real Skills loading + missing skill error, remote vision bridge,
//         and non-destructive MCP pool borrow (other server stays Connected)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wave2a_byok_cross_target_remote_skills_vision_bridge_and_mcp_pool_borrow() {
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(tiny_png_bytes());

    // 1. Direct verification of remote `imageBase64` + `logicalSize` vision bridge.
    let slot = VisionFrameSlot::new();
    let mut remote_tool_output = json!({
        "ok": true,
        "targetId": "uu:demo-host",
        "screenshotId": "rem-shot-77",
        "mimeType": "image/png",
        "logicalSize": { "width": 1920, "height": 1080 },
        "imageBase64": png_b64,
    });
    assert!(
        attach_tool_result_image_to_vision_slot(
            "remote_observe",
            "call_rem_obs_1",
            &mut remote_tool_output,
            &slot,
        ),
        "remote_observe imageBase64 payload must attach to VisionFrameSlot"
    );
    assert!(remote_tool_output.get("imageBase64").is_none());
    assert_eq!(remote_tool_output["vision_attached"], true);
    assert_eq!(remote_tool_output["image_omitted_from_json"], true);
    let pending_frame = slot.take().expect("vision slot must contain decoded frame");
    assert_eq!(pending_frame.mime_type, "image/png");
    assert_eq!(pending_frame.width, 1920);
    assert_eq!(pending_frame.height, 1080);

    // 2. Real loopback `kiki.cua.provider.v1` remote bus server.
    let bus_auth_token = "tok-wave2a-bus-auth-secret-9988776655";
    let remote_observe_hits = Arc::new(AtomicUsize::new(0));
    let rem_obs_hits = Arc::clone(&remote_observe_hits);
    let png_for_bus = png_b64.clone();
    let remote_bus = HttpFixture::start(move |req| {
        assert_eq!(
            req.header("authorization"),
            Some(format!("Bearer {bus_auth_token}").as_str())
        );
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/v1/health") => MockHttpResponse::json(
                200,
                json!({
                    "ok": true,
                    "providerId": "kiki-uu-remote",
                    "updatedAtMs": cua_targets::uu_remote::now_unix_ms()
                }),
            ),
            ("GET", "/v1/targets") => MockHttpResponse::json(
                200,
                json!({
                    "ok": true,
                    "targets": [{
                        "id": "uu:demo-host",
                        "label": "Demo Remote Box",
                        "transport": "uu",
                        "online": true,
                        "state": "active",
                        "dimensions": { "width": 1280, "height": 720 },
                        "capabilities": ["screenshot", "click", "key", "type"]
                    }]
                }),
            ),
            ("POST", "/v1/observe") => {
                rem_obs_hits.fetch_add(1, Ordering::SeqCst);
                MockHttpResponse::json(
                    200,
                    json!({
                        "ok": true,
                        "targetId": "uu:demo-host",
                        "screenshotId": "rem-shot-42",
                        "mimeType": "image/png",
                        "logicalSize": { "width": 1280, "height": 720 },
                        "imageBase64": png_for_bus,
                    }),
                )
            }
            ("POST", "/v1/act") => MockHttpResponse::json(
                200,
                json!({
                    "ok": true,
                    "targetId": "uu:demo-host",
                    "verified": true
                }),
            ),
            _ => MockHttpResponse::json(404, json!({"error": "not_found"})),
        }
    });

    let bus_dir = tempfile::tempdir().expect("bus dir");
    let now_ms = cua_targets::uu_remote::now_unix_ms();
    let lease_json = json!({
        "protocol": "kiki.cua.provider.v1",
        "providerId": "kiki-uu-remote",
        "displayName": "Test UU Bus",
        "endpoint": remote_bus.base_url,
        "authToken": bus_auth_token,
        "startedAtMs": now_ms,
        "updatedAtMs": now_ms,
        "ttlMs": 120000,
        "capabilities": ["targets", "observe", "act"]
    });
    std::fs::write(
        bus_dir.path().join("kiki-uu-remote.json"),
        lease_json.to_string(),
    )
    .expect("write bus lease");

    // 3. Loopback LLM verifying:
    //    - Remote BYOK run receives real Skill sentinel + remote_observe (NO desktop_*, NO remote_takeover)
    //    - After remote_observe tool result, next LLM request receives the attached vision frame (`data:image/png;base64,`)
    //    - Local BYOK positive control receives desktop_act and mutates CountingAxDesktop
    let phase = Arc::new(AtomicUsize::new(0)); // 0=remote, 1=local
    let phase_ref = Arc::clone(&phase);
    let remote_turn = Arc::new(AtomicUsize::new(0));
    let rem_turn_ref = Arc::clone(&remote_turn);
    let local_turn = Arc::new(AtomicUsize::new(0));
    let loc_turn_ref = Arc::clone(&local_turn);
    let saw_skill_sentinel = Arc::new(AtomicBool::new(false));
    let saw_skill_ref = Arc::clone(&saw_skill_sentinel);
    let saw_remote_vision_frame = Arc::new(AtomicBool::new(false));
    let saw_vision_ref = Arc::clone(&saw_remote_vision_frame);
    let remote_tool_names: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let rem_tools_ref = Arc::clone(&remote_tool_names);

    let llm_http = HttpFixture::start(move |req| {
        if req.method != "POST" || req.path != "/v1/chat/completions" {
            return MockHttpResponse::json(404, json!({"error": "not_found"}));
        }
        let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
        let cur_phase = phase_ref.load(Ordering::Acquire);
        if cur_phase == 0 {
            let t = rem_turn_ref.fetch_add(1, Ordering::SeqCst);
            if t == 0 {
                if req.body.contains("SKILL_SENTINEL_AUDIT_RECEIPT_7741") {
                    saw_skill_ref.store(true, Ordering::Release);
                }
                if let Some(tools) = body.get("tools").and_then(Value::as_array) {
                    let names: Vec<String> = tools
                        .iter()
                        .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
                        .map(str::to_owned)
                        .collect();
                    *rem_tools_ref.lock().unwrap() = names;
                }
                chat_tool_call(
                    "call_rem_obs",
                    "remote_observe",
                    json!({"targetId": "uu:demo-host"}),
                )
            } else if t == 1 {
                if req.body.contains("data:image/png;base64,") {
                    saw_vision_ref.store(true, Ordering::Release);
                }
                let report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": "Remote screen observed cleanly.",
                    "findings": [{"criterion_id": "rem", "observed": "screenshot received"}],
                    "blocker": null,
                    "side_finds": []
                });
                chat_tool_call(
                    "call_rem_done",
                    "send_user_message",
                    json!({"text": report.to_string(), "continue_work": false}),
                )
            } else {
                chat_text("done")
            }
        } else {
            let t = loc_turn_ref.fetch_add(1, Ordering::SeqCst);
            if t == 0 {
                chat_tool_call(
                    "call_loc_act",
                    "desktop_act",
                    json!({"actions": [{"kind": "click", "x": 100, "y": 100}]}),
                )
            } else if t == 1 {
                let report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": "Local desktop clicked.",
                    "findings": [{"criterion_id": "loc", "observed": "Main"}],
                    "blocker": null,
                    "side_finds": []
                });
                chat_tool_call(
                    "call_loc_done",
                    "send_user_message",
                    json!({"text": report.to_string(), "continue_work": false}),
                )
            } else {
                chat_text("done")
            }
        }
    });

    let cfg_toml = format!(
        r#"version = 1
local_only = true

[providers.local]
kind = "openai-compat"
model = "gpt-4o"
endpoint = "{llm}/v1"

[routing]
speech = "disabled"
brain = "local"
decide = "local"
motor = "direct"
verify = "os"
"#,
        llm = llm_http.base_url
    );
    let skill_md = "---\nname: audit-receipt\ndescription: Audit receipt numbers\n---\nSKILL_SENTINEL_AUDIT_RECEIPT_7741\n";

    let desktop = CountingAxDesktop::new("Main");
    let runner = Arc::new(
        FormBOperatorRunner::new().with_remote_bus_dir_override(bus_dir.path().to_path_buf()),
    );
    let daemon = WaveDaemon::start_with_files(
        &cfg_toml,
        None,
        &[("audit-receipt", skill_md)],
        desktop.clone(),
        Some(runner),
    )
    .await;
    let client = daemon.client();

    // Missing skill must fail closed with `skill_not_found`.
    let bad_skill_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "target": "remote:uu:demo-host",
        "mode": "read_only",
        "skills": ["nonexistent-skill-xyz"],
        "goal": "Test missing skill rejection",
        "acceptance_criteria": [{"id": "rem", "description": "x"}]
    }))
    .expect("bad skill contract");
    match client
        .request(IpcRequest::OperatorStart {
            task_id: JobRef(Uuid::new_v4()),
            contract: bad_skill_contract,
        })
        .await
        .expect("ipc")
    {
        IpcResponse::Error { code, .. } => assert_eq!(code, "skill_not_found"),
        other => panic!("expected skill_not_found, got {other:?}"),
    }

    // Run BYOK on remote:uu:demo-host with real skill loaded.
    let remote_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "target": "remote:uu:demo-host",
        "mode": "read_only",
        "skills": ["audit-receipt"],
        "goal": "Inspect the remote host screen.",
        "acceptance_criteria": [{"id": "rem", "description": "Remote frame observed"}]
    }))
    .expect("remote contract");
    let rem_job = start_operator(&client, remote_contract).await;
    let rem_receipt = wait_for_receipt(&client, rem_job).await;
    assert_eq!(
        rem_receipt.status,
        OperatorStatus::Completed,
        "rem_receipt unexpected status: {rem_receipt:?}"
    );
    assert!(
        saw_skill_sentinel.load(Ordering::Acquire),
        "BYOK prompt/context must receive real loaded Skill body"
    );
    assert!(
        remote_observe_hits.load(Ordering::SeqCst) >= 1,
        "remote bus /observe must be called by BYOK"
    );
    assert!(
        saw_remote_vision_frame.load(Ordering::Acquire),
        "remote_observe imageBase64 must arrive in model vision input"
    );
    {
        let names = remote_tool_names.lock().unwrap();
        assert!(
            names.iter().any(|n| n == "remote_observe"),
            "remote_observe must be mounted: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "remote_takeover"),
            "remote_takeover must NEVER be exposed in Operator mode: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("desktop_")),
            "local desktop tools must NEVER be mounted for non-local BYOK: {names:?}"
        );
    }
    assert_eq!(
        desktop.observe_count(),
        0,
        "non-local BYOK MUST NOT observe local desktop"
    );
    assert_eq!(
        desktop.passive_observe_count(),
        0,
        "non-local BYOK MUST NOT passively observe local desktop"
    );
    assert_eq!(
        desktop.apply_count(),
        0,
        "non-local BYOK MUST NOT apply input on local desktop"
    );

    // Symmetric positive control on the SAME daemon: local BYOK DOES observe & apply on CountingAxDesktop.
    phase.store(1, Ordering::Release);
    let local_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "target": "local:desktop",
        "mode": "execute",
        "allowed_side_effects": ["click local target"],
        "goal": "Click local desktop control.",
        "acceptance_criteria": [{
            "id": "loc",
            "description": "Main window active",
            "check": { "kind": "window_title_eq", "title": "Main" }
        }]
    }))
    .expect("local contract");
    let loc_job = start_operator(&client, local_contract).await;
    let loc_receipt = wait_for_receipt(&client, loc_job).await;
    assert_eq!(loc_receipt.status, OperatorStatus::Completed);
    assert!(
        desktop.observe_count() > 0 && desktop.apply_count() > 0,
        "symmetric positive control failed: local desktop observe={}, apply={}",
        desktop.observe_count(),
        desktop.apply_count()
    );

    // 4. Non-destructive MCP pool borrow: two live HTTP MCP servers in pool;
    //    borrowing only `mcp_alpha` registers ONLY alpha tools and keeps `mcp_beta` Connected!
    let make_mcp_fixture = |server_label: &'static str, tool_name: &'static str| {
        HttpFixture::start(move |req| {
            if req.method == "DELETE" {
                return MockHttpResponse::raw(204, "text/plain", "");
            }
            let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let method = body.get("method").and_then(Value::as_str).unwrap_or("");
            let Some(id) = body.get("id").cloned() else {
                return MockHttpResponse::raw(202, "text/plain", "");
            };
            let reply = match method {
                "initialize" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": body.pointer("/params/protocolVersion").and_then(Value::as_str).unwrap_or("2025-03-26"),
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": server_label, "version": "1.0.0" }
                    }
                }),
                "tools/list" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": tool_name,
                            "description": "Test read-only tool",
                            "inputSchema": { "type": "object", "properties": {} },
                            "annotations": { "readOnlyHint": true }
                        }]
                    }
                }),
                "tools/call" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "content": [{ "type": "text", "text": format!("ok:{server_label}") }] }
                }),
                _ => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unknown"}}),
            };
            MockHttpResponse::json(200, reply)
                .with_header("mcp-session-id", &format!("sess-{server_label}"))
        })
    };

    let mcp_alpha = make_mcp_fixture("alpha", "alpha_ping");
    let mcp_beta = make_mcp_fixture("beta", "beta_ping");

    let alpha_entry = McpServerEntryConfig {
        name: "Alpha".into(),
        enabled: true,
        transport: McpTransportKind::Http,
        url: Some(format!("{}/mcp", mcp_alpha.base_url)),
        ..McpServerEntryConfig::default()
    };
    let beta_entry = McpServerEntryConfig {
        name: "Beta".into(),
        enabled: true,
        transport: McpTransportKind::Http,
        url: Some(format!("{}/mcp", mcp_beta.base_url)),
        ..McpServerEntryConfig::default()
    };
    let mut tools_cfg = ToolsSettings::default();
    tools_cfg
        .mcp
        .servers
        .insert("mcp_alpha".into(), alpha_entry.clone());
    tools_cfg
        .mcp
        .servers
        .insert("mcp_beta".into(), beta_entry.clone());

    let key_store = EnvAndFileKeyStore::new(daemon.home.path().join("env"));
    let r_alpha =
        test_mcp_connection("mcp_alpha", &alpha_entry, &key_store, Duration::from_secs(5)).await;
    let r_beta =
        test_mcp_connection("mcp_beta", &beta_entry, &key_store, Duration::from_secs(5)).await;
    assert_eq!(r_alpha.state, McpConnectionState::Connected);
    assert_eq!(r_beta.state, McpConnectionState::Connected);

    let mut selected = BTreeSet::new();
    selected.insert("mcp_alpha".to_owned());
    let scope = MountTargetScope {
        allow_mcp: true,
        selected_mcp_servers: Some(selected),
        ..MountTargetScope::default()
    };
    let mut catalog = DiveToolCatalog::new();
    let mounted = mount_configured_targets_scoped(
        &mut catalog,
        &TargetsSettings::default(),
        &tools_cfg,
        "chat",
        &key_store,
        &daemon.endpoint,
        Some(&scope),
    )
    .await
    .expect("mount scoped mcp");
    assert_eq!(mounted.mcp_servers.len(), 1);

    let exposed = catalog.names();
    assert!(
        exposed.iter().any(|n| n.contains("alpha_ping")),
        "selected mcp_alpha tool must be mounted: {exposed:?}"
    );
    assert!(
        !exposed.iter().any(|n| n.contains("beta_ping")),
        "unselected mcp_beta tool must NOT be mounted: {exposed:?}"
    );

    // Crucially: `mcp_beta` MUST STILL BE CONNECTED in the shared pool (zero POOL.retain teardown!).
    let reports_after = mcp_connection_reports(&tools_cfg, &key_store);
    let beta_after = reports_after
        .iter()
        .find(|r| r.id == "mcp_beta")
        .expect("beta report");
    assert_eq!(
        beta_after.state,
        McpConnectionState::Connected,
        "borrowing mcp_alpha must NOT disconnect mcp_beta used by other tasks"
    );

    daemon.shutdown().await;
}

// ===========================================================================
// Test 4: Wave 2B — Concurrent SkyDive isolation (Barrier(2) real overlap,
//         in-memory state store, zero skydive-session.json), ObserveViewPassive
//         writer observation_id preservation, atomic multi-resource arbitration,
//         and targeted local human takeover without killing unrelated phone task
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wave2b_concurrent_multi_resource_skydive_isolation_and_passive_observe() {
    // Part A: Two overlapping SkyDive runs on disjoint targets in ONE daemon prove
    //         genuine concurrent execution via Barrier(2) and zero skydive-session.json touches.
    let sky_key_env = "KIKIDIVE_WAVE2B_SKYDIVE_KEY";
    unsafe {
        std::env::set_var(sky_key_env, "sk-wave2b-concurrent-sky-key");
    }
    let sess_counter = Arc::new(AtomicUsize::new(0));
    let sess_cnt_http = Arc::clone(&sess_counter);
    let cpr_http = HttpFixture::start(move |req| {
        if req.method == "POST" {
            let n = sess_cnt_http.fetch_add(1, Ordering::SeqCst);
            MockHttpResponse::json(
                201,
                json!({
                    "transport": {
                        "type": "webrtc",
                        "sdp": format!("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=sd-conc-{n}\r\nt=0 0\r\n")
                    },
                    "session": { "id": format!("sd-conc-{n}") }
                }),
            )
            .with_header("x-cpr-skydive-media-mode", "cpr_relay")
        } else {
            MockHttpResponse::json(404, json!({"error": "not_found"}))
        }
    });

    let barrier = Arc::new(Barrier::new(2));
    let both_overlapped = Arc::new(AtomicBool::new(false));
    let factory_idx = Arc::new(AtomicUsize::new(0));
    let factory: kiki_dive_cli::operator::SkydiveTransportFactory = {
        let barrier = Arc::clone(&barrier);
        let overlapped = Arc::clone(&both_overlapped);
        let f_idx = Arc::clone(&factory_idx);
        Arc::new(move || {
            let id = f_idx.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::unbounded_channel();
            let b = Arc::clone(&barrier);
            let ov = Arc::clone(&overlapped);
            let on_answer: Arc<dyn Fn(&str, &mpsc::UnboundedSender<TransportEvent>) + Send + Sync> =
                Arc::new(move |sdp, tx| {
                    let b = Arc::clone(&b);
                    let ov = Arc::clone(&ov);
                    let tx = tx.clone();
                    let sess_id = sdp
                        .lines()
                        .find_map(|l| l.strip_prefix("s="))
                        .unwrap_or("sd-conc-0")
                        .trim()
                        .to_owned();
                    tokio::spawn(async move {
                        let _ = tx.send(TransportEvent::DataChannelOpen);
                        let _ = tx.send(TransportEvent::DataMessage(
                            json!({
                                "type": "session.created",
                                "session": {
                                    "id": sess_id,
                                    "tools": ["surface_manage", "send_user_message"]
                                }
                            })
                            .to_string(),
                        ));
                        // Both SkyDive sessions MUST reach this barrier simultaneously!
                        let waited = tokio::time::timeout(Duration::from_secs(8), b.wait()).await;
                        assert!(
                            waited.is_ok(),
                            "two SkyDive tasks on disjoint targets did not execute concurrently"
                        );
                        ov.store(true, Ordering::Release);
                        let report = json!({
                            "rev": 0,
                            "status": "completed",
                            "summary": format!("Concurrent SkyDive session {id} done."),
                            "findings": [{"criterion_id": "c1", "observed": "overlapped"}],
                            "blocker": null,
                            "side_finds": []
                        });
                        let _ = tx.send(TransportEvent::DataMessage(
                            json!({
                                "type": "tool.call",
                                "call_id": format!("tc-conc-{id}"),
                                "name": "send_user_message",
                                "arguments": {
                                    "text": report.to_string(),
                                    "continue_work": false
                                }
                            })
                            .to_string(),
                        ));
                    });
                });
            let on_send: Arc<dyn Fn(&str, &mpsc::UnboundedSender<TransportEvent>) + Send + Sync> =
                Arc::new(|_raw, _tx| {});
            Box::new(ScriptedSkydiveTransport {
                rx: tokio::sync::Mutex::new(rx),
                tx,
                frames_sent: AtomicU64::new(0),
                closed: Arc::new(AtomicBool::new(false)),
                on_answer,
                on_send,
            })
        })
    };

    let cfg_toml = format!(
        r#"version = 1
local_only = true

[ui.skydive_gateway]
base_url = "{cpr}"
key_env = "{sky_key_env}"

[skydive]
access_method = "relay"
model = "sky-default"
headless = true
"#,
        cpr = cpr_http.base_url
    );
    let env_text = format!("{sky_key_env}=sk-wave2b-concurrent-sky-key\n");
    let desktop = CountingAxDesktop::new("Main");
    let runner = Arc::new(FormBOperatorRunner::new().with_skydive_transport_factory(factory));
    let daemon = WaveDaemon::start_with_files(
        &cfg_toml,
        Some(&env_text),
        &[],
        desktop.clone(),
        Some(runner),
    )
    .await;
    let client = daemon.client();

    let contract_a: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "skydive",
        "surfaces": {
            "layout": "single",
            "main": "C1",
            "tiles": [{"id": "C1", "ref": "camera:test:slot-a", "mode": "observe"}]
        },
        "mode": "observe",
        "goal": "Observe camera slot A",
        "acceptance_criteria": [{"id": "c1", "tile": "C1", "description": "obs A"}]
    }))
    .expect("contract a");
    let contract_b: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "skydive",
        "surfaces": {
            "layout": "single",
            "main": "C2",
            "tiles": [{"id": "C2", "ref": "camera:test:slot-b", "mode": "observe"}]
        },
        "mode": "observe",
        "goal": "Observe camera slot B",
        "acceptance_criteria": [{"id": "c1", "tile": "C2", "description": "obs B"}]
    }))
    .expect("contract b");

    let job_a = start_operator(&client, contract_a).await;
    let job_b = start_operator(&client, contract_b).await;

    let (rec_a, rec_b) = tokio::join!(
        wait_for_receipt(&client, job_a),
        wait_for_receipt(&client, job_b)
    );
    assert!(
        both_overlapped.load(Ordering::Acquire),
        "rec_a={rec_a:?}\nrec_b={rec_b:?}"
    );
    assert_eq!(rec_a.status, OperatorStatus::Completed, "rec_a={rec_a:?}");
    assert_eq!(rec_b.status, OperatorStatus::Completed, "rec_b={rec_b:?}");
    assert!(
        !daemon.home.path().join("skydive-session.json").exists(),
        "Operator SkyDive runs must NEVER write global skydive-session.json"
    );

    // Part B: ObserveViewPassive does NOT invalidate an active writer's observation_id.
    let e1 = E1Client::new(daemon.endpoint.clone());
    let holder = ClientIdentity::new("writer-test", GrantOwner::Cli, None);
    let lease = e1
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), Some(5_000))
        .await
        .expect("acquire lease");
    let st = e1.status_full().await.expect("status_full");
    let obs1 = e1
        .observe(CaptureRequest::default())
        .await
        .expect("active observe");
    let _passive = e1
        .observe_view_passive(ObserveViewRequest::default())
        .await
        .expect("ObserveViewPassive must succeed");
    let env = Envelope {
        session_id: st.session.session_id,
        generation_id: st.session.generation_id,
        seq: 1,
        command_id: "cmd-passive-check".into(),
        observation_id: Some(obs1.observation_id),
        scene_revision: st.session.scene_revision,
    };
    e1.submit(
        lease.clone(),
        env,
        CoreAction::Click {
            target: Target::Point(
                divekit_contract::NormPoint::from_pixel(obs1.bounds, 20, 20).expect("norm point"),
            ),
            button: MouseButton::Left,
            count: 1,
        },
    )
    .await
    .expect("ObserveViewPassive must NOT invalidate writer observation_id");
    let _ = e1.release_lease(&lease).await;
    daemon.shutdown().await;

    // Part C: Atomic multi-resource reservation + targeted local human takeover
    //         (local takeover cancels local task while unrelated phone:dev-B finishes!).
    struct GatedRunner {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    struct NoopSteer;
    impl OperatorSteerSink for NoopSteer {
        fn steer(
            &self,
            _cmd: OperatorSteerCommand,
        ) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>> {
            Box::pin(async { Ok(SteerDelivery::Queued) })
        }
    }

    impl OperatorRunner for GatedRunner {
        fn prepare(
            &self,
            ctx: OperatorRunContext,
        ) -> Result<OperatorPreparedRun, OperatorStartError> {
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            let target_label = ctx
                .contract
                .effective_target_or_default()
                .unwrap_or("local:desktop")
                .to_owned();
            Ok(OperatorPreparedRun {
                engine: OperatorEngine::Byok,
                binding: None,
                steer_sink: Arc::new(NoopSteer),
                effective_timeout_ms: Some(15_000),
                run: Box::pin(async move {
                    started.notify_waiters();
                    let status = tokio::select! {
                        _ = ctx.cancel.cancelled() => OperatorStatus::Cancelled,
                        _ = release.notified() => OperatorStatus::Completed,
                    };
                    let completed = status == OperatorStatus::Completed;
                    OperatorReceipt {
                        schema_version: ctx.contract.schema_version,
                        task_id: ctx.task_id.0,
                        session_id: None,
                        engine: OperatorEngine::Byok,
                        status,
                        completed,
                        verified: completed,
                        rev: 0,
                        targets: vec![TargetBinding {
                            tile: None,
                            target: target_label,
                        }],
                        binding: None,
                        summary: "gated".into(),
                        verification_evidence: Vec::new(),
                        action_deliveries: Vec::new(),
                        has_unknown_delivery: false,
                        blocker: (!completed).then(|| kiki_dive_runtime::daemon::OperatorBlocker {
                            code: "cancelled".into(),
                            detail: "cancelled".into(),
                            next_step: "retry".into(),
                            screenshot_path: None,
                        }),
                        side_finds: Vec::new(),
                        actions_planned: 0,
                        actions_executed: 0,
                        cost_micro_usd: None,
                        elapsed_ms: 1,
                        artifacts: Vec::new(),
                        warnings: Vec::new(),
                    }
                }),
            })
        }
    }

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gated_desktop = CountingAxDesktop::new("Main");
    let gated_daemon = WaveDaemon::start_with_files(
        "version = 1\nlocal_only = true\n",
        None,
        &[],
        gated_desktop.clone(),
        Some(Arc::new(GatedRunner {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        })),
    )
    .await;
    let gc = gated_daemon.client();

    // Start Task 1 holding phone:dev-A.
    let t1_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "target": "phone:dev-A",
        "mode": "read_only",
        "goal": "Hold phone A",
        "acceptance_criteria": [{"id": "a", "description": "a"}]
    }))
    .unwrap();
    let job_1 = start_operator(&gc, t1_contract).await;

    // Task 2 requests BOTH phone:dev-A AND phone:dev-B -> MUST fail atomically with resource_busy
    // AND must NOT retain phone:dev-B!
    let t2_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "surfaces": {
            "layout": "split",
            "main": "A",
            "tiles": [
                {"id": "A", "ref": "phone:dev-A", "mode": "direct"},
                {"id": "B", "ref": "phone:dev-B", "mode": "direct"}
            ]
        },
        "mode": "read_only",
        "goal": "Conflict on A, must not lock B",
        "acceptance_criteria": [{"id": "a", "tile": "A", "description": "a"}]
    }))
    .unwrap();
    match gc
        .request(IpcRequest::OperatorStart {
            task_id: JobRef(Uuid::new_v4()),
            contract: t2_contract,
        })
        .await
        .unwrap()
    {
        IpcResponse::Error { code, .. } => assert_eq!(code, "resource_busy"),
        other => panic!("expected resource_busy, got {other:?}"),
    }

    // Task 3 requesting phone:dev-B succeeds IMMEDIATELY (proves atomic rollback released B).
    let t3_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "target": "phone:dev-B",
        "mode": "read_only",
        "goal": "Independent phone B",
        "acceptance_criteria": [{"id": "b", "description": "b"}]
    }))
    .unwrap();
    let job_3 = start_operator(&gc, t3_contract).await;

    // Task 4 on local:desktop runs concurrently alongside phone:dev-A and phone:dev-B.
    let t4_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "target": "local:desktop",
        "mode": "read_only",
        "goal": "Local desktop task subject to local human takeover",
        "acceptance_criteria": [{"id": "l", "description": "l"}]
    }))
    .unwrap();
    let job_4 = start_operator(&gc, t4_contract).await;

    // Trigger local human takeover (Pause / local takeover path) -> MUST cancel ONLY local task (job_4),
    // leaving phone:dev-A (job_1) and phone:dev-B (job_3) alive!
    tokio::time::sleep(Duration::from_millis(50)).await;
    gc.request(IpcRequest::Pause).await.expect("local pause/takeover");

    let rec_4 = wait_for_receipt(&gc, job_4).await;
    assert_eq!(
        rec_4.status,
        OperatorStatus::Cancelled,
        "local human takeover must cancel local desktop task"
    );

    // Phone B must STILL be running right after local takeover!
    match gc
        .request(IpcRequest::OperatorControl(OperatorControl::Status {
            task_id: job_3.0,
            after_seq: None,
            limit: None,
        }))
        .await
        .unwrap()
    {
        IpcResponse::OperatorTask(v) => {
            assert_eq!(
                v.state,
                TaskState::Running,
                "local human takeover must NOT kill unrelated phone:dev-B task"
            );
        }
        other => panic!("unexpected status: {other:?}"),
    }

    // Release gated tasks 1 and 3 -> both complete cleanly!
    release.notify_waiters();
    let (rec_1, rec_3) = tokio::join!(
        wait_for_receipt(&gc, job_1),
        wait_for_receipt(&gc, job_3)
    );
    assert_eq!(rec_1.status, OperatorStatus::Completed);
    assert_eq!(rec_3.status, OperatorStatus::Completed);

    assert_eq!(
        ResourceReservation {
            key: OperatorResourceKey::Local,
            access: ResourceAccess::Write,
        }
        .key,
        OperatorResourceKey::Local
    );

    gated_daemon.shutdown().await;
}

// ===========================================================================
// Test 5: Wave 2C — Per-action 5-state delivery (5-step step-3 uncertain),
//         has_unknown_delivery blocks verified=true (+ positive control),
//         extended predicates (window_present / ax_present / text_contains),
//         and host-side cancellable evaluate_wait_for
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wave2c_per_action_5state_delivery_extended_predicates_and_wait_for() {
    // 1. 5-step batch with step 3 InFlightUnknown:
    //    [DeliveredVerified, DeliveredVerified, DeliveryUncertain(Unsafe), NotDelivered(Safe), NotDelivered(Safe)]
    let tracker = OperatorActionDeliveryTracker::new();
    let step_receipt = |idx: usize, outcome: StepOutcome| StepReceipt {
        index: idx,
        outcome,
        receipt: None,
        code: None,
        detail: Some(format!("step-{idx}")),
    };
    let batch_uncertain = BatchReceipt {
        source_observation_id: 10,
        items: vec![
            step_receipt(0, StepOutcome::Executed),
            step_receipt(1, StepOutcome::Executed),
            step_receipt(2, StepOutcome::InFlightUnknown),
            step_receipt(3, StepOutcome::Planned),
            step_receipt(4, StepOutcome::Skipped),
        ],
        cleanup: Default::default(),
        held: Default::default(),
    };
    tracker.record_desktop_batch("call-5step", "local:desktop", &batch_uncertain);
    let recs = tracker.records();
    assert_eq!(recs.len(), 5);
    assert_eq!(recs[0].delivery, ActionDeliveryStatus::DeliveredVerified);
    assert_eq!(recs[0].retry, ActionRetrySafety::Unsafe);
    assert_eq!(recs[1].delivery, ActionDeliveryStatus::DeliveredVerified);
    assert_eq!(recs[1].retry, ActionRetrySafety::Unsafe);
    assert_eq!(recs[2].delivery, ActionDeliveryStatus::DeliveryUncertain);
    assert_eq!(recs[2].retry, ActionRetrySafety::Unsafe);
    assert_eq!(recs[3].delivery, ActionDeliveryStatus::NotDelivered);
    assert_eq!(recs[3].retry, ActionRetrySafety::Safe);
    assert_eq!(recs[4].delivery, ActionDeliveryStatus::NotDelivered);
    assert_eq!(recs[4].retry, ActionRetrySafety::Safe);
    assert!(tracker.has_unknown_delivery());

    let matched_sample = HostObservationSample {
        observation_id: "11".into(),
        at_ms: 1000,
        target: "local:desktop".into(),
        tile: None,
        derived_from_source: false,
        is_placeholder: false,
        active_window: Some(WindowInfo {
            id: "w1".into(),
            title: "Main".into(),
            app: Some("app.exe".into()),
            bounds: None,
            editable: Some(true),
        }),
        accessibility: Some(AxSummary {
            status: AxStatus::Ok,
            detail: None,
            window_id: Some("w1".into()),
            window_title: Some("Main".into()),
            sampled_at_ms: 1000,
            nodes: vec![AxNodeSummary {
                node_ref: "n1".into(),
                role: "Button".into(),
                label: Some("Save".into()),
                value: Some("OK".into()),
                states: vec![],
                bounds: None,
                is_password: false,
            }],
        }),
        bound_monitor_id: None,
        observed_monitor_id: None,
        active_window_on_bound_monitor: None,
        ax_text_cap_chars: None,
        artifact_id: None,
        windows: Some(vec!["Main".into()]),
        ax_complete: true,
        observed_text: Some("Invoice OK-99 confirmed".into()),
    };

    let criterion = AcceptanceCriterion {
        id: "c1".into(),
        description: "Main window active".into(),
        tile: None,
        when: CriterionWhen::Final,
        check: Some(CriterionCheck::WindowTitleEq {
            title: "Main".into(),
        }),
        wait_for: None,
    };
    let report = AcceptedOperatorReport {
        report: ModelReportPayload {
            rev: 0,
            status: ModelReportStatus::Completed,
            summary: "Done".into(),
            findings: vec![ModelFinding {
                criterion_id: "c1".into(),
                observed: "Main".into(),
            }],
            blocker: None,
            side_finds: Vec::new(),
        },
        final_sample: Some(matched_sample.clone()),
        accepted_at_ms: 1001,
    };

    // Historical uncertain delivery warns and keeps verified=false without overriding Completed to Blocked!
    let receipt_warned = settle_operator_receipt(SettlementInput {
        schema_version: 2,
        task_id: Uuid::new_v4(),
        session_id: None,
        engine: OperatorEngine::Byok,
        mode: OperatorMode::Execute,
        execution_mode: kiki_dive_runtime::control::ExecutionMode::Standard,
        criteria: vec![criterion.clone()],
        targets: vec![TargetBinding {
            tile: None,
            target: "local:desktop".into(),
        }],
        rev: 0,
        has_pending_steer: false,
        has_unknown_delivery: tracker.has_unknown_delivery(),
        binding: None,
        action_deliveries: recs,
        accepted_report: Some(report.clone()),
        checkpoints: HashMap::new(),
        final_samples: vec![matched_sample.clone()],
        min_fresh_observation_id: None,
        actions_planned: 5,
        actions_executed: 2,
        cost_micro_usd: None,
        elapsed_ms: 10,
        artifacts: Vec::new(),
        warnings: Vec::new(),
        cleanup_confirmed: true,
        cancel_reason: None,
        host_blocker: None,
    });
    assert!(!receipt_warned.verified);
    assert_eq!(receipt_warned.status, OperatorStatus::Completed);
    assert!(receipt_warned.completed);
    assert!(receipt_warned.blocker.is_none());
    assert!(receipt_warned.has_unknown_delivery);
    assert!(
        receipt_warned
            .warnings
            .iter()
            .any(|w| w.contains("delivery_uncertain")),
        "expected delivery_uncertain warning: {:?}",
        receipt_warned.warnings
    );
    assert_eq!(receipt_warned.action_deliveries.len(), 5);

    // Symmetric positive control: all 5 steps Executed -> verified=true, Completed!
    let tracker_ok = OperatorActionDeliveryTracker::new();
    let batch_ok = BatchReceipt {
        source_observation_id: 10,
        items: (0..5)
            .map(|i| step_receipt(i, StepOutcome::Executed))
            .collect(),
        cleanup: Default::default(),
        held: Default::default(),
    };
    tracker_ok.record_desktop_batch("call-5ok", "local:desktop", &batch_ok);
    assert!(!tracker_ok.has_unknown_delivery());
    let receipt_ok = settle_operator_receipt(SettlementInput {
        schema_version: 2,
        task_id: Uuid::new_v4(),
        session_id: None,
        engine: OperatorEngine::Byok,
        mode: OperatorMode::Execute,
        execution_mode: kiki_dive_runtime::control::ExecutionMode::Standard,
        criteria: vec![criterion],
        targets: vec![TargetBinding {
            tile: None,
            target: "local:desktop".into(),
        }],
        rev: 0,
        has_pending_steer: false,
        has_unknown_delivery: tracker_ok.has_unknown_delivery(),
        binding: None,
        action_deliveries: tracker_ok.records(),
        accepted_report: Some(report.clone()),
        checkpoints: HashMap::new(),
        final_samples: vec![matched_sample.clone()],
        min_fresh_observation_id: None,
        actions_planned: 5,
        actions_executed: 5,
        cost_micro_usd: None,
        elapsed_ms: 10,
        artifacts: Vec::new(),
        warnings: Vec::new(),
        cleanup_confirmed: true,
        cancel_reason: None,
        host_blocker: None,
    });
    assert!(receipt_ok.verified);
    assert_eq!(receipt_ok.status, OperatorStatus::Completed);

    // 2. Extended predicates: negative checks (`exists: false`) MUST return Unknown when incomplete!
    let win_gone = CriterionCheck::WindowPresent {
        title: "Spinner".into(),
        exists: false,
    };
    let mut incomplete_windows = matched_sample.clone();
    incomplete_windows.windows = None;
    assert_eq!(
        evaluate_check_on_sample(&win_gone, &incomplete_windows).0,
        VerificationResult::Unknown
    );
    let mut spinner_present = matched_sample.clone();
    spinner_present.windows = Some(vec!["Main".into(), "Spinner".into()]);
    assert_eq!(
        evaluate_check_on_sample(&win_gone, &spinner_present).0,
        VerificationResult::Mismatch
    );
    assert_eq!(
        evaluate_check_on_sample(&win_gone, &matched_sample).0,
        VerificationResult::Matched
    );

    let ax_gone = CriterionCheck::AxPresent {
        window_title: "Main".into(),
        role: "Button".into(),
        label: "Cancel".into(),
        exists: false,
    };
    let mut truncated_ax = matched_sample.clone();
    truncated_ax.ax_complete = false;
    assert_eq!(
        evaluate_check_on_sample(&ax_gone, &truncated_ax).0,
        VerificationResult::Unknown
    );
    let mut no_ax = matched_sample.clone();
    no_ax.accessibility = None;
    assert_eq!(
        evaluate_check_on_sample(&ax_gone, &no_ax).0,
        VerificationResult::Unknown
    );
    assert_eq!(
        evaluate_check_on_sample(&ax_gone, &matched_sample).0,
        VerificationResult::Matched
    );
    let ax_save_gone = CriterionCheck::AxPresent {
        window_title: "Main".into(),
        role: "Button".into(),
        label: "Save".into(),
        exists: false,
    };
    assert_eq!(
        evaluate_check_on_sample(&ax_save_gone, &matched_sample).0,
        VerificationResult::Mismatch
    );

    // VerificationResult::Unknown must downgrade settlement to Blocked(verification_unknown).
    let unknown_settlement = settle_operator_receipt(SettlementInput {
        schema_version: 2,
        task_id: Uuid::new_v4(),
        session_id: None,
        engine: OperatorEngine::Byok,
        mode: OperatorMode::Observe,
        execution_mode: kiki_dive_runtime::control::ExecutionMode::Standard,
        criteria: vec![AcceptanceCriterion {
            id: "c1".into(),
            description: "Cancel button gone".into(),
            tile: None,
            when: CriterionWhen::Final,
            check: Some(ax_gone),
            wait_for: None,
        }],
        targets: vec![TargetBinding {
            tile: None,
            target: "local:desktop".into(),
        }],
        rev: 0,
        has_pending_steer: false,
        has_unknown_delivery: false,
        binding: None,
        action_deliveries: Vec::new(),
        accepted_report: Some(report),
        checkpoints: HashMap::new(),
        final_samples: vec![truncated_ax],
        min_fresh_observation_id: None,
        actions_planned: 0,
        actions_executed: 0,
        cost_micro_usd: None,
        elapsed_ms: 5,
        artifacts: Vec::new(),
        warnings: Vec::new(),
        cleanup_confirmed: true,
        cancel_reason: None,
        host_blocker: None,
    });
    assert!(!unknown_settlement.verified);
    assert_eq!(unknown_settlement.status, OperatorStatus::Blocked);
    assert_eq!(
        unknown_settlement.blocker.as_ref().map(|b| b.code.as_str()),
        Some("verification_unknown")
    );

    // text_contains positive, mismatch, and no-source unknown.
    let txt_check = CriterionCheck::TextContains {
        text: "OK-99".into(),
        window_title: None,
    };
    assert_eq!(
        evaluate_check_on_sample(&txt_check, &matched_sample).0,
        VerificationResult::Matched
    );
    let mut other_txt = matched_sample.clone();
    other_txt.observed_text = Some("Pending".into());
    other_txt.accessibility = None;
    other_txt.active_window = None;
    assert_eq!(
        evaluate_check_on_sample(&txt_check, &other_txt).0,
        VerificationResult::Mismatch
    );
    other_txt.observed_text = None;
    assert_eq!(
        evaluate_check_on_sample(&txt_check, &other_txt).0,
        VerificationResult::Unknown
    );

    // 3. Host-side cancellable evaluate_wait_for: requires 2 consecutive stable samples,
    //    resets streak on flicker, and exits immediately on cancellation.
    let spec = WaitForSpec {
        check: CriterionCheck::WindowPresent {
            title: "Spinner".into(),
            exists: false,
        },
        timeout_ms: Some(2_000),
        poll_interval_ms: Some(5),
        stable_samples: Some(2),
    };
    let sequence = vec![
        spinner_present.clone(), // 1: Mismatch
        matched_sample.clone(),  // 2: Matched (streak=1)
        spinner_present.clone(), // 3: Mismatch (streak reset to 0)
        matched_sample.clone(),  // 4: Matched (streak=1)
        matched_sample.clone(),  // 5: Matched (streak=2 -> done!)
    ];
    let idx = Arc::new(AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let outcome = evaluate_wait_for(&spec, &cancel, || {
        let i = idx.fetch_add(1, Ordering::SeqCst);
        let s = sequence.get(i).cloned();
        async move { s }
    })
    .await;
    assert_eq!(outcome.result, VerificationResult::Matched);
    assert_eq!(outcome.samples_taken, 5);
    assert!(outcome.stable_sample.is_some());

    // Cancellation stops wait_for immediately instead of sleeping until timeout_ms.
    let long_spec = WaitForSpec {
        check: CriterionCheck::WindowPresent {
            title: "Spinner".into(),
            exists: false,
        },
        timeout_ms: Some(10_000),
        poll_interval_ms: Some(1_000),
        stable_samples: Some(2),
    };
    let cancel_fast = CancellationToken::new();
    let cancel_trigger = cancel_fast.clone();
    let sample_for_cancel = spinner_present;
    let cancelled_outcome = evaluate_wait_for(&long_spec, &cancel_fast, || {
        cancel_trigger.cancel();
        let s = sample_for_cancel.clone();
        async move { Some(s) }
    })
    .await;
    assert_eq!(cancelled_outcome.result, VerificationResult::Unknown);
    assert_eq!(cancelled_outcome.observed, "wait_for_cancelled");
    assert!(
        cancelled_outcome.elapsed_ms < 500,
        "wait_for cancellation took {}ms",
        cancelled_outcome.elapsed_ms
    );
}

// ===========================================================================
// Test 6: Wave 2A Target Pinning & Observe-Only Enforcement (Android & Remote)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wave2a_target_pinning_and_observe_only_enforcement() {
    // 1. AndroidPhoneAdapter: empty pinned set strictly means ZERO devices (never "allow all"),
    //    and non-empty pinned set + observe_only strips write tools & blocks unpinned serials.
    struct NoopBridge;
    impl cua_targets::PhoneRuntimeBridge for NoopBridge {
        fn discover_devices<'a>(
            &'a self,
            _cancel: CancellationToken,
        ) -> futures::future::BoxFuture<'a, Result<Vec<cua_targets::AndroidDeviceRecord>, TargetError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn screenshot_png<'a>(
            &'a self,
            _serial: &'a str,
            _cancel: CancellationToken,
        ) -> futures::future::BoxFuture<'a, Result<cua_targets::PhoneScreenshot, TargetError>> {
            Box::pin(async { Err(TargetError::Protocol("noop".to_owned())) })
        }
        fn tap<'a>(
            &'a self,
            _serial: &'a str,
            _x: u32,
            _y: u32,
            _cancel: CancellationToken,
        ) -> futures::future::BoxFuture<'a, Result<cua_targets::PhoneActionReceipt, TargetError>> {
            Box::pin(async { Ok(cua_targets::PhoneActionReceipt::confirmed()) })
        }
        fn swipe<'a>(
            &'a self,
            _serial: &'a str,
            _x1: u32,
            _y1: u32,
            _x2: u32,
            _y2: u32,
            _duration_ms: u32,
            _cancel: CancellationToken,
        ) -> futures::future::BoxFuture<'a, Result<cua_targets::PhoneActionReceipt, TargetError>> {
            Box::pin(async { Ok(cua_targets::PhoneActionReceipt::confirmed()) })
        }
        fn text<'a>(
            &'a self,
            _serial: &'a str,
            _text: &'a str,
            _cancel: CancellationToken,
        ) -> futures::future::BoxFuture<'a, Result<cua_targets::PhoneActionReceipt, TargetError>> {
            Box::pin(async { Ok(cua_targets::PhoneActionReceipt::confirmed()) })
        }
        fn keyevent<'a>(
            &'a self,
            _serial: &'a str,
            _keycode: &'a str,
            _cancel: CancellationToken,
        ) -> futures::future::BoxFuture<'a, Result<cua_targets::PhoneActionReceipt, TargetError>> {
            Box::pin(async { Ok(cua_targets::PhoneActionReceipt::confirmed()) })
        }
    }
    let noop_bridge: Arc<dyn cua_targets::PhoneRuntimeBridge> = Arc::new(NoopBridge);
    let empty_pinned = AndroidPhoneAdapter::from_runtime_bridge(Arc::clone(&noop_bridge))
        .with_pinned_serials(Vec::<String>::new())
        .expect("empty pinned set builds");
    let err = empty_pinned
        .invoke(
            "phone_screenshot",
            json!({"serial": "SER-OTHER"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("empty pinned set must refuse any serial");
    assert!(
        matches!(err, TargetError::Unauthorized { .. }),
        "expected Unauthorized on empty pinned set, got {err:?}"
    );

    let observe_pinned = AndroidPhoneAdapter::from_runtime_bridge(noop_bridge)
        .with_pinned_serials(["SER-A"])
        .expect("pinned set builds")
        .with_observe_only(true);
    let phone_desc_names: Vec<String> = observe_pinned
        .descriptors()
        .into_iter()
        .map(|d| d.name)
        .collect();
    assert!(
        phone_desc_names.iter().any(|n| n == "phone_screenshot"),
        "observe_only phone must retain read-only phone_screenshot: {phone_desc_names:?}"
    );
    assert!(
        !phone_desc_names.iter().any(|n| n == "phone_tap" || n == "phone_swipe" || n == "phone_text"),
        "observe_only phone must exclude mutating tools: {phone_desc_names:?}"
    );
    let tap_err = observe_pinned
        .invoke(
            "phone_tap",
            json!({"serial": "SER-A", "x": 10, "y": 10}),
            CancellationToken::new(),
        )
        .await
        .expect_err("observe_only phone must refuse phone_tap at invoke time");
    assert!(
        matches!(
            tap_err,
            TargetError::ViewOnly { .. }
                | TargetError::Unauthorized { .. }
                | TargetError::ToolNotAllowed { .. }
        ),
        "expected observe-only refusal, got {tap_err:?}"
    );
    let wrong_serial_err = observe_pinned
        .invoke(
            "phone_screenshot",
            json!({"serial": "SER-B"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("pinned phone must refuse unpinned serial SER-B");
    assert!(
        matches!(wrong_serial_err, TargetError::Unauthorized { .. }),
        "expected Unauthorized on unpinned serial, got {wrong_serial_err:?}"
    );

    // 2. UuRemoteFleetRunner: pinned target + expose_takeover(false) + observe_only(true).
    let fleet = UuRemoteFleetRunner::new(Vec::new())
        .with_pinned_target("uu:host-a")
        .with_expose_takeover(false)
        .with_observe_only(true);
    let rem_names: Vec<String> = fleet.descriptors().into_iter().map(|d| d.name).collect();
    assert!(
        rem_names.iter().any(|n| n == "remote_observe"),
        "observe_only remote must retain remote_observe: {rem_names:?}"
    );
    assert!(
        !rem_names.iter().any(|n| n == "remote_takeover" || n == "remote_action"),
        "scoped observe_only remote must exclude remote_takeover & remote_action: {rem_names:?}"
    );
    let takeover_err = fleet
        .invoke(
            "remote_takeover",
            json!({"target_id": "uu:host-a", "active": false}),
            CancellationToken::new(),
        )
        .await
        .expect_err("remote_takeover must be refused when expose_takeover=false");
    assert!(
        matches!(
            takeover_err,
            TargetError::ToolNotAllowed { .. }
                | TargetError::ViewOnly { .. }
                | TargetError::Unauthorized { .. }
        ),
        "expected refusal for remote_takeover, got {takeover_err:?}"
    );
    let wrong_target_err = fleet
        .invoke(
            "remote_observe",
            json!({"target_id": "uu:host-b"}),
            CancellationToken::new(),
        )
        .await
        .expect_err("pinned remote must refuse unpinned target uu:host-b");
    assert!(
        matches!(wrong_target_err, TargetError::Unauthorized { .. }),
        "expected Unauthorized on unpinned remote target, got {wrong_target_err:?}"
    );
}
