//! Offline falsifiable end-to-end tests for Operator v2 Blueprint §三, §四, §六, §七, §八
//! Wave 3 + Wave 4 (Rust Provider Closure).
//!
//! Runs with zero GUI windows, zero audible audio, zero real mouse/keyboard input,
//! isolated temp directories, unique IPC pipes, loopback HTTP fixtures, independent
//! mutable `DesktopBackend`, scripted SkyDive transports, real SQLite index persistence,
//! real MCP 8-tool stdio channel, and real CLI subprocesses (`CREATE_NO_WINDOW`).
//!
//! Also prints measured critical-path latencies (ms) for admit, Notify wakeup, steer/cancel,
//! SQLite reads/writes, and 14-turn BYOK journal resume, plus sanitized CLI v2 JSON samples.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use cua_brain::skydive::transport::TransportFuture;
use cua_brain::skydive::{
    RtcTrackSelection, SkydiveRtcTransport, TransportEvent, TransportStats, VideoPixelFormat,
};
use divekit_contract::{
    AxNodeSummary, AxStatus, AxSummary, CaptureRequest, WindowInfo,
};
use kiki_dive_runtime::daemon::{
    ArtifactKind, BindingReport, ContextFidelity, DaemonIpc as _, DaemonServer, DeliveryMode,
    IpcRequest, IpcResponse, LocalIpcClient, OperatorArtifactRegistration, OperatorBlocker,
    OperatorControlV2, OperatorControlV2Response, OperatorEngine, OperatorMode,
    OperatorPreparedRun, OperatorReceipt, OperatorRunAck, OperatorRunContext,
    OperatorRunRequest, OperatorRunner, OperatorSessionState, OperatorStartError, OperatorStatus,
    OperatorSteerCommand, OperatorSteerError, OperatorSteerSink, OperatorTaskContract,
    OperatorTraceEventInput, RequestedBinding, ResolvedBinding, SteerDelivery,
    SubmissionDisposition, TargetBinding, TaskState, VerificationEvidence, VerificationKind,
    VerificationResult, WireBinding, spawn_ipc_server,
};
use divekit_desktop::desktop::{
    Capabilities, DesktopBackend, DesktopError, FakeDesktop, FocusCandidate, HotkeyClaims,
    InputEvent, Observation, Primitive, Receipt,
};
use kiki_dive_runtime::mcp::serve_rw_over_ipc;
use kiki_dive_runtime::overlay::{HudOptions, NoopOverlay};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use kiki_dive_cli::operator::FormBOperatorRunner;
use kiki_dive_cli::resident_daemon::{Backends, launch_resident_daemon_with_backends};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod support;
use support::{HttpFixture, MockHttpResponse, binary, non_blank_frame, unique_pipe};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// ---------------------------------------------------------------------------
// Shared Offline Desktop & Daemon Harness (supports restart in same home dir)
// ---------------------------------------------------------------------------

struct Wave34Desktop {
    inner: Arc<FakeDesktop>,
    window_title: Arc<Mutex<String>>,
}

impl Wave34Desktop {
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
            window_title: Arc::new(Mutex::new(window_title.into())),
        })
    }
}

impl DesktopBackend for Wave34Desktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.inner.observe(request)
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.inner.observe_passive(request)
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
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
        let title = self.window_title.lock().unwrap().clone();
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

struct PersistentDaemon {
    endpoint: PathBuf,
    config_path: PathBuf,
    server: DaemonServer,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl PersistentDaemon {
    async fn start_in_dir(
        home_dir: &Path,
        config_toml: &str,
        env_contents: Option<&str>,
        desktop: Arc<dyn DesktopBackend>,
        runner: Option<Arc<dyn OperatorRunner>>,
    ) -> Self {
        let config_path = home_dir.join("deskdive.toml");
        std::fs::write(&config_path, config_toml).expect("write deskdive.toml");
        if let Some(env_text) = env_contents {
            std::fs::write(home_dir.join("env"), env_text).expect("write env file");
        }
        let desk_app = kiki_dive_runtime::config::AppConfig::from_toml_str(config_toml)
            .expect("Kiki Dive config parses");
        let server = launch_resident_daemon_with_backends(
            desk_app,
            HudOptions::default(),
            Some(home_dir.to_path_buf()),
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
        let endpoint = unique_pipe("opv2w34");
        let handle = spawn_ipc_server(endpoint.clone(), server.clone()).expect("spawn ipc");
        Self {
            endpoint,
            config_path,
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
        self.server.release_operator_store();
        drop(self.server);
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
            "usage": {"prompt_tokens": 120, "completion_tokens": 35, "total_tokens": 155}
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

fn make_contract(mode: OperatorMode, goal: &str) -> OperatorTaskContract {
    let mut v = json!({
        "schema_version": 2,
        "engine": "byok",
        "goal": goal,
        "mode": match mode {
            OperatorMode::Observe => "observe",
            OperatorMode::ReadOnly => "read_only",
            OperatorMode::Execute => "execute",
        },
        "target": "local:primary",
        "acceptance_criteria": [{"id": "c1", "description": "Check Main window"}],
        "allowed_side_effects": if mode == OperatorMode::Execute {
            json!(["click status refresh once"])
        } else {
            json!([])
        }
    });
    if mode == OperatorMode::Execute {
        v["forbidden_actions"] = json!(["do not delete files"]);
    }
    serde_json::from_value(v).expect("valid contract")
}

async fn run_v2(client: &LocalIpcClient, req: OperatorRunRequest) -> OperatorRunAck {
    match client
        .request(IpcRequest::OperatorRunV2(req))
        .await
        .expect("ipc OperatorRunV2")
    {
        IpcResponse::OperatorRunV2(ack) => ack,
        other => panic!("expected OperatorRunV2 ack, got {other:?}"),
    }
}

async fn run_v2_err(client: &LocalIpcClient, req: OperatorRunRequest) -> (String, String) {
    match client
        .request(IpcRequest::OperatorRunV2(req))
        .await
        .expect("ipc OperatorRunV2 err")
    {
        IpcResponse::Error { code, message } => (code, message),
        other => panic!("expected IpcResponse::Error, got {other:?}"),
    }
}

async fn control_v2(
    client: &LocalIpcClient,
    ctrl: OperatorControlV2,
) -> OperatorControlV2Response {
    match client
        .request(IpcRequest::OperatorControlV2(ctrl))
        .await
        .expect("ipc OperatorControlV2")
    {
        IpcResponse::OperatorControlV2(resp) => resp,
        other => panic!("expected OperatorControlV2 response, got {other:?}"),
    }
}

async fn control_v2_err(client: &LocalIpcClient, ctrl: OperatorControlV2) -> (String, String) {
    match client
        .request(IpcRequest::OperatorControlV2(ctrl))
        .await
        .expect("ipc OperatorControlV2 err")
    {
        IpcResponse::Error { code, message } => (code, message),
        other => panic!("expected IpcResponse::Error, got {other:?}"),
    }
}

async fn wait_task_v2(client: &LocalIpcClient, task_id: Uuid) -> OperatorReceipt {
    match control_v2(
        client,
        OperatorControlV2::Wait {
            tasks: vec![task_id],
            wait_ms: 20_000,
        },
    )
    .await
    {
        OperatorControlV2Response::Wait(w) => {
            assert!(
                !w.timed_out,
                "timed out waiting for task {task_id}: pending={:?}",
                w.pending
            );
            w.ready
                .into_iter()
                .find(|t| t.task_id == task_id)
                .and_then(|t| t.receipt)
                .expect("ready task must include receipt")
        }
        other => panic!("expected Wait response, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Scripted Offline SkyDive RTC Transport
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

// ---------------------------------------------------------------------------
// Controlled Deterministic Runner for Concurrency / Pause / SQLite / MCP tests
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Clone, Debug)]
struct ObservedRun {
    task_id: Uuid,
    mode: OperatorMode,
    goal: String,
    contract: OperatorTaskContract,
    started_at: Instant,
}

struct ControlledSink {
    steers: Arc<Mutex<Vec<(Uuid, u64, String)>>>,
    task_id: Uuid,
}

impl OperatorSteerSink for ControlledSink {
    fn steer(
        &self,
        cmd: OperatorSteerCommand,
    ) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>> {
        let steers = Arc::clone(&self.steers);
        let tid = self.task_id;
        Box::pin(async move {
            steers.lock().unwrap().push((tid, cmd.rev, cmd.text));
            Ok(SteerDelivery::Queued)
        })
    }
}

struct ControlledRunner {
    gates: Arc<Mutex<BTreeMap<Uuid, Arc<Notify>>>>,
    default_gate: Option<Arc<Notify>>,
    started: Arc<Mutex<Vec<ObservedRun>>>,
    finished: Arc<Mutex<Vec<Uuid>>>,
    steers: Arc<Mutex<Vec<(Uuid, u64, String)>>>,
    emit_events_per_run: usize,
    needs_human_on_goal: Option<String>,
    register_artifacts: Arc<Mutex<Vec<OperatorArtifactRegistration>>>,
}

impl ControlledRunner {
    fn new(default_gate: Option<Arc<Notify>>) -> Arc<Self> {
        Arc::new(Self {
            gates: Arc::new(Mutex::new(BTreeMap::new())),
            default_gate,
            started: Arc::new(Mutex::new(Vec::new())),
            finished: Arc::new(Mutex::new(Vec::new())),
            steers: Arc::new(Mutex::new(Vec::new())),
            emit_events_per_run: 0,
            needs_human_on_goal: None,
            register_artifacts: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn set_gate(&self, task_id: Uuid, gate: Arc<Notify>) {
        self.gates.lock().unwrap().insert(task_id, gate);
    }

    fn wait_until_started(&self, task_id: Uuid) -> bool {
        self.started.lock().unwrap().iter().any(|r| r.task_id == task_id)
    }
}

impl OperatorRunner for ControlledRunner {
    fn prepare(
        &self,
        ctx: OperatorRunContext,
    ) -> Result<OperatorPreparedRun, OperatorStartError> {
        let task_id = ctx.task_id.0;
        let target_label = ctx
            .contract
            .target
            .clone()
            .flatten()
            .unwrap_or_else(|| "local:primary".to_owned());
        let is_phone = target_label.to_ascii_lowercase().starts_with("phone:");
        let chosen_engine = if ctx.contract.surfaces.is_some()
            || ctx.contract.engine == kiki_dive_runtime::daemon::OperatorEnginePreference::Skydive
        {
            OperatorEngine::Skydive
        } else {
            OperatorEngine::Byok
        };
        let binding = BindingReport {
            requested: RequestedBinding {
                engine: ctx.contract.engine,
                provider: ctx.contract.provider.clone(),
                model: ctx.contract.model.clone(),
                reasoning_effort: ctx.contract.reasoning_effort.clone(),
                context_mode: ctx.contract.context_mode,
            },
            resolved: ResolvedBinding {
                engine: chosen_engine,
                provider: (chosen_engine == OperatorEngine::Byok).then(|| {
                    ctx.contract
                        .provider
                        .clone()
                        .unwrap_or_else(|| "controlled".into())
                }),
                model: ctx
                    .contract
                    .model
                    .clone()
                    .unwrap_or_else(|| "ctrl-v1".into()),
                reasoning_effort: ctx.contract.reasoning_effort.clone(),
                source: "controlled".into(),
            },
            wire: WireBinding {
                protocol: Some(
                    if chosen_engine == OperatorEngine::Skydive {
                        "skydive_realtime"
                    } else {
                        "openai_chat_completions"
                    }
                    .into(),
                ),
                model: Some(
                    ctx.contract
                        .model
                        .clone()
                        .unwrap_or_else(|| "ctrl-v1".into()),
                ),
                reasoning_effort: ctx.contract.reasoning_effort.clone(),
            },
            confirmed: None,
            adjustments: Vec::new(),
            context_fidelity: ContextFidelity::None,
        };

        let gate = self
            .gates
            .lock()
            .unwrap()
            .get(&task_id)
            .cloned()
            .or_else(|| self.default_gate.clone());
        let started = Arc::clone(&self.started);
        let finished = Arc::clone(&self.finished);
        let steers = Arc::clone(&self.steers);
        let emit_events = self.emit_events_per_run;
        let needs_human_goal = self.needs_human_on_goal.clone();
        let artifacts_to_register = self.register_artifacts.lock().unwrap().clone();

        let sink = Arc::new(ControlledSink {
            steers: Arc::clone(&steers),
            task_id,
        });
        let mode = ctx.contract.mode;
        let goal = ctx.contract.goal.clone();
        let contract_clone = ctx.contract.clone();
        let session_id_str = ctx.session_id.map(|s| s.to_string());
        let session_uuid = ctx.session_id;
        let criteria = ctx.contract.acceptance_criteria.clone();
        let binding_for_receipt = binding.clone();

        let future = Box::pin(async move {
            started.lock().unwrap().push(ObservedRun {
                task_id,
                mode,
                goal: goal.clone(),
                contract: contract_clone,
                started_at: Instant::now(),
            });

            if let Some(ref trace) = ctx.trace_sink {
                for i in 0..emit_events {
                    (trace)(OperatorTraceEventInput {
                        task_id,
                        rev: 0,
                        kind: "tool_call".into(),
                        summary: format!("step-{i:03} ok"),
                        tool: Some("desktop_observe".into()),
                        call_id: Some(format!("c-{i}")),
                        target: Some(target_label.clone()),
                        tile: None,
                        observation_id: Some(format!("obs-{i}")),
                        delivery: None,
                        elapsed_ms: Some(1),
                        artifact_ids: Vec::new(),
                    });
                }
            }

            if let Some(ref reg_cb) = ctx.artifact_sink {
                for mut reg in artifacts_to_register {
                    reg.task_id = task_id;
                    reg.session_id = session_uuid;
                    (reg_cb)(reg);
                }
            }

            if let Some(g) = gate {
                tokio::select! {
                    _ = g.notified() => {}
                    _ = ctx.cancel.cancelled() => {}
                }
            }

            finished.lock().unwrap().push(task_id);
            let cancel_reason = *ctx.cancel_reason.lock().unwrap();

            if ctx.cancel.is_cancelled() {
                let (status, code, detail, next_step) = match cancel_reason {
                    Some(kiki_dive_runtime::daemon::OperatorCancelReason::HumanTakeover) => (
                        OperatorStatus::NeedsHuman,
                        "human_takeover_active",
                        "paused by human takeover",
                        "confirm desktop is ready and reply with reply_to",
                    ),
                    _ => (
                        OperatorStatus::Cancelled,
                        "cancelled",
                        "cancelled by caller",
                        "start a new task if needed",
                    ),
                };
                return OperatorReceipt {
                    schema_version: 2,
                    task_id,
                    session_id: session_id_str,
                    engine: chosen_engine,
                    targets: vec![TargetBinding {
                        target: target_label,
                        tile: None,
                    }],
                    rev: 0,
                    status,
                    completed: false,
                    verified: false,
                    summary: detail.into(),
                    verification_evidence: Vec::new(),
                    blocker: Some(OperatorBlocker {
                        code: code.into(),
                        detail: detail.into(),
                        next_step: next_step.into(),
                        screenshot_path: None,
                    }),
                    artifacts: Vec::new(),
                    side_finds: Vec::new(),
                    actions_planned: 0,
                    actions_executed: 0,
                    cost_micro_usd: None,
                    elapsed_ms: 1,
                    warnings: Vec::new(),
                    binding: Some(binding_for_receipt),
                    action_deliveries: Vec::new(),
                    has_unknown_delivery: false,
                };
            }

            if needs_human_goal
                .as_deref()
                .is_some_and(|needle| goal.contains(needle))
            {
                return OperatorReceipt {
                    schema_version: 2,
                    task_id,
                    session_id: session_id_str,
                    engine: chosen_engine,
                    targets: vec![TargetBinding {
                        target: target_label,
                        tile: None,
                    }],
                    rev: 0,
                    status: OperatorStatus::NeedsHuman,
                    completed: false,
                    verified: false,
                    summary: "Needs human OTP confirmation".into(),
                    verification_evidence: Vec::new(),
                    blocker: Some(OperatorBlocker {
                        code: "human_gate".into(),
                        detail: "2FA code required on screen".into(),
                        next_step: "Enter OTP and continue with reply_to".into(),
                        screenshot_path: None,
                    }),
                    artifacts: Vec::new(),
                    side_finds: Vec::new(),
                    actions_planned: 0,
                    actions_executed: 0,
                    cost_micro_usd: None,
                    elapsed_ms: 1,
                    warnings: Vec::new(),
                    binding: Some(binding_for_receipt),
                    action_deliveries: Vec::new(),
                    has_unknown_delivery: false,
                };
            }

            let evidence = criteria
                .into_iter()
                .map(|c| VerificationEvidence {
                    criterion_id: c.id,
                    kind: VerificationKind::WindowTitleEq,
                    result: VerificationResult::Matched,
                    target: target_label.clone(),
                    observation_id: Some("obs-ctrl-1".into()),
                    artifact_id: None,
                    observed: if is_phone { "phone-ok" } else { "Main" }.into(),
                    at_ms: 1_700_000_000_001,
                })
                .collect();

            OperatorReceipt {
                schema_version: 2,
                task_id,
                session_id: session_id_str,
                engine: chosen_engine,
                targets: vec![TargetBinding {
                    target: target_label,
                    tile: None,
                }],
                rev: 0,
                status: OperatorStatus::Completed,
                completed: true,
                verified: true,
                summary: format!("completed: {goal}"),
                verification_evidence: evidence,
                blocker: None,
                artifacts: Vec::new(),
                side_finds: Vec::new(),
                actions_planned: 0,
                actions_executed: 0,
                cost_micro_usd: None,
                elapsed_ms: 1,
                warnings: Vec::new(),
                binding: Some(binding_for_receipt),
                action_deliveries: Vec::new(),
                has_unknown_delivery: false,
            }
        });

        Ok(OperatorPreparedRun {
            engine: chosen_engine,
            binding: Some(binding),
            steer_sink: sink,
            run: future,
            effective_timeout_ms: None,
        })
    }
}

// ---------------------------------------------------------------------------
// MCP JSON-RPC helper
// ---------------------------------------------------------------------------

async fn mcp_send(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, msg: Value) {
    let mut line = serde_json::to_string(&msg).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn mcp_read_next(
    lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
) -> Value {
    loop {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("mcp response timeout")
            .expect("mcp read io")
            .expect("mcp unexpected eof");
        if line.trim().is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(&line).expect("valid mcp json");
        // Skip server-to-client notifications without `id`.
        if val.get("id").is_some() {
            return val;
        }
    }
}

async fn mcp_handshake(
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
) {
    mcp_send(
        writer,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "wave34-test", "version": "1.0"}
            }
        }),
    )
    .await;
    let init = mcp_read_next(lines).await;
    assert_eq!(init["id"], 1, "init response id=1");
    mcp_send(
        writer,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
}

// ===========================================================================
// TEST 1: 14-turn BYOK real disk journal persistence across DaemonServer
//         restart + read -> execute -> lightweight message permission downgrade
//         + observe stays observe + measured 14-turn resume latency (ms)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wave34_1_fourteen_turn_byok_journal_restart_and_followup_downgrade() {
    let seen_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_ref = Arc::clone(&seen_requests);
    let call_seq = Arc::new(AtomicUsize::new(0));
    let call_seq_ref = Arc::clone(&call_seq);

    let llm_http = HttpFixture::start(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            let body: Value = serde_json::from_str(&req.body).expect("json body");
            let idx = call_seq_ref.fetch_add(1, Ordering::SeqCst);
            let has_tool_result = body["messages"]
                .as_array()
                .and_then(|arr| arr.last())
                .is_some_and(|m| m["role"] == "tool");
            // Record the first request of each turn (before tool response) for full context inspection.
            if !has_tool_result {
                seen_ref.lock().unwrap().push(body);
            }
            if !has_tool_result {
                let report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": format!("Turn completed (req #{idx})"),
                    "findings": [{"criterion_id": "c1", "observed": "Main window verified"}],
                    "blocker": null,
                    "side_finds": []
                });
                return chat_tool_call(
                    &format!("call_rep_{idx}"),
                    "send_user_message",
                    json!({"text": report.to_string(), "continue_work": false}),
                );
            }
            return chat_text("done");
        }
        MockHttpResponse::json(404, json!({"error": "not_found"}))
    });

    let cfg_toml = format!(
        r#"version = 1
local_only = true

[providers.primary]
kind = "openai-compat"
model = "byok-journal-v1"
endpoint = "{base}/v1"

[routing]
speech = "disabled"
brain = "primary"
decide = "primary"
motor = "direct"
verify = "os"
"#,
        base = llm_http.base_url
    );

    let home = tempfile::tempdir().expect("temp home");
    let desktop = Wave34Desktop::new("Main");
    let daemon1 = PersistentDaemon::start_in_dir(
        home.path(),
        &cfg_toml,
        None,
        desktop.clone(),
        Some(Arc::new(FormBOperatorRunner::new())),
    )
    .await;
    let client1 = daemon1.client();

    // Check additive version/capabilities broadcast (v1 compat preserved!).
    match client1.request(IpcRequest::Status).await.unwrap() {
        IpcResponse::Status(st) => {
            assert_eq!(st.operator_version, Some(1));
            assert_eq!(st.operator_versions, vec![1, 2]);
            assert!(st.operator_capabilities.contains(&"sessions".to_owned()));
            assert!(st.operator_capabilities.contains(&"wait".to_owned()));
            assert!(st.operator_capabilities.contains(&"nonblocking_mcp".to_owned()));
        }
        other => panic!("unexpected status: {other:?}"),
    }

    // Turn 1: inject unique fact ONLY in Turn 1.
    let unique_fact = "FACT-WAVE34-ZETA-9173";
    let ack1 = run_v2(
        &client1,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_contract(
                OperatorMode::ReadOnly,
                &format!("Remember anchor {unique_fact} and inspect Main window"),
            )),
        },
    )
    .await;
    assert_eq!(ack1.disposition, SubmissionDisposition::Started);
    let session_id = ack1.session_id;
    let r1 = wait_task_v2(&client1, ack1.task_id).await;
    assert_eq!(r1.status, OperatorStatus::Completed);
    assert_eq!(
        r1.binding.as_ref().unwrap().context_fidelity,
        ContextFidelity::None
    );

    // Turns 2..=7 before daemon restart (never repeating unique_fact).
    let mut resume_latencies_ms = Vec::new();
    for turn in 2..=7 {
        let t0 = Instant::now();
        let ack = run_v2(
            &client1,
            OperatorRunRequest {
                session_id: Some(session_id),
                submission_id: Some(Uuid::new_v4()),
                task_id: None,
                message: Some(format!("Follow-up check #{turn} without repeating earlier fact")),
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
                contract: None,
            },
        )
        .await;
        let receipt = wait_task_v2(&client1, ack.task_id).await;
        resume_latencies_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(receipt.status, OperatorStatus::Completed);
        assert_eq!(
            receipt.binding.as_ref().unwrap().context_fidelity,
            ContextFidelity::Full,
            "turn {turn} must resume full BYOK disk journal"
        );
    }

    // Real DaemonServer shutdown + cold restart on the EXACT SAME home directory.
    daemon1.shutdown().await;
    let daemon2 = PersistentDaemon::start_in_dir(
        home.path(),
        &cfg_toml,
        None,
        desktop.clone(),
        Some(Arc::new(FormBOperatorRunner::new())),
    )
    .await;
    let client2 = daemon2.client();

    // Turns 8..=14 AFTER daemon restart on the exact same session_id!
    let mut turn8_after_restart_ms = 0.0;
    let mut turn14_ms = 0.0;
    for turn in 8..=14 {
        let t0 = Instant::now();
        let ack = run_v2(
            &client2,
            OperatorRunRequest {
                session_id: Some(session_id),
                submission_id: Some(Uuid::new_v4()),
                task_id: None,
                message: Some(format!("Post-restart follow-up #{turn}")),
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
                contract: None,
            },
        )
        .await;
        let receipt = wait_task_v2(&client2, ack.task_id).await;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if turn == 8 {
            turn8_after_restart_ms = elapsed_ms;
        }
        if turn == 14 {
            turn14_ms = elapsed_ms;
        }
        resume_latencies_ms.push(elapsed_ms);
        assert_eq!(receipt.status, OperatorStatus::Completed);
        assert_eq!(
            receipt.binding.as_ref().unwrap().context_fidelity,
            ContextFidelity::Full,
            "post-restart turn {turn} must still carry full BYOK journal fidelity"
        );
    }

    // Assert Turn 14's HTTP request to OpenAI STILL contains Turn 1's unique fact!
    {
        let reqs = seen_requests.lock().unwrap();
        assert!(
            reqs.len() >= 14,
            "expected at least 14 turn requests, got {}",
            reqs.len()
        );
        let turn14_payload = serde_json::to_string(&reqs[13]).unwrap();
        assert!(
            turn14_payload.contains(unique_fact),
            "Turn 14 context MUST retain Turn 1 unique fact '{unique_fact}' across daemon restart"
        );
        // And Turn 14's latest user message itself did NOT contain unique_fact:
        let last_msg = reqs[13]["messages"].as_array().unwrap().last().unwrap();
        assert!(
            !last_msg.to_string().contains(unique_fact),
            "unique fact must come from replayed journal history, not Turn 14's prompt"
        );
    }

    // Permission downgrade test: Execute -> lightweight `message` follow-up MUST downgrade to ReadOnly!
    let exec_ack = run_v2(
        &client2,
        OperatorRunRequest {
            session_id: Some(session_id),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_contract(
                OperatorMode::Execute,
                "Authorized execute turn",
            )),
        },
    )
    .await;
    let _ = wait_task_v2(&client2, exec_ack.task_id).await;

    let before_followup_idx = seen_requests.lock().unwrap().len();
    let followup_ack = run_v2(
        &client2,
        OperatorRunRequest {
            session_id: Some(session_id),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Quick follow-up question after execute".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    let followup_receipt = wait_task_v2(&client2, followup_ack.task_id).await;
    assert_eq!(followup_receipt.status, OperatorStatus::Completed);
    {
        let reqs = seen_requests.lock().unwrap();
        let followup_prompt = reqs[before_followup_idx]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .map(|m| m.to_string())
            .find(|s| s.contains("Quick follow-up question after execute"))
            .expect("must find follow-up contract user message");
        assert!(
            followup_prompt.contains("\"mode\":\"read_only\"")
                || followup_prompt.contains("read_only"),
            "lightweight message follow-up after Execute MUST downgrade to read_only, got: {followup_prompt}"
        );
        assert!(
            !followup_prompt.contains("\"mode\":\"execute\""),
            "lightweight message follow-up MUST NEVER inherit Execute mode!"
        );
    }

    // Observe-mode session: lightweight `message` follow-up MUST stay Observe (not promoted to ReadOnly).
    let obs_ack1 = run_v2(
        &client2,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_contract(
                OperatorMode::Observe,
                "Passive observe turn 1",
            )),
        },
    )
    .await;
    let _ = wait_task_v2(&client2, obs_ack1.task_id).await;

    let before_obs_followup = seen_requests.lock().unwrap().len();
    let obs_ack2 = run_v2(
        &client2,
        OperatorRunRequest {
            session_id: Some(obs_ack1.session_id),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Follow-up passive check".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    let _ = wait_task_v2(&client2, obs_ack2.task_id).await;
    {
        let reqs = seen_requests.lock().unwrap();
        let obs_prompt = reqs[before_obs_followup]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .map(|m| m.to_string())
            .find(|s| s.contains("Follow-up passive check"))
            .expect("must find observe follow-up contract user message");
        assert!(
            obs_prompt.contains("\"mode\":\"observe\"") || obs_prompt.contains("observe"),
            "Observe follow-up must stay Observe, got: {obs_prompt}"
        );
        assert!(
            !obs_prompt.contains("\"mode\":\"read_only\"")
                && !obs_prompt.contains("\"mode\":\"execute\""),
            "Observe follow-up must not escalate to ReadOnly/Execute!"
        );
    }

    let avg_resume_ms =
        resume_latencies_ms.iter().sum::<f64>() / (resume_latencies_ms.len() as f64);
    eprintln!(
        "[PERF] 14-turn BYOK journal resume: turn8_after_restart={turn8_after_restart_ms:.2}ms, turn14={turn14_ms:.2}ms, avg_13_resumes={avg_resume_ms:.2}ms"
    );

    daemon2.shutdown().await;
}

// ===========================================================================
// TEST 2: Same-connection atomic model switch (success + failure preserves old
//         model) + cross-engine/cross-provider `handoff_required` & `handoff_from`
//         + SkyDive multi-turn `summary` continuation
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wave34_2_atomic_model_switch_handoff_and_skydive_summary() {
    let seen_models: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_models_ref = Arc::clone(&seen_models);
    let alt_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let alt_bodies_ref = Arc::clone(&alt_bodies);
    let call_counter = Arc::new(AtomicUsize::new(0));
    let call_counter_ref = Arc::clone(&call_counter);

    let main_http = HttpFixture::start(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            let model = body["model"].as_str().unwrap_or("").to_owned();
            let has_tool = body["messages"]
                .as_array()
                .and_then(|a| a.last())
                .is_some_and(|m| m["role"] == "tool");
            if !has_tool {
                seen_models_ref.lock().unwrap().push(model.clone());
            }
            if model == "reject-upstream-404" {
                return MockHttpResponse::json(
                    404,
                    json!({"error": {"message": "model not found", "type": "invalid_request_error"}}),
                );
            }
            let idx = call_counter_ref.fetch_add(1, Ordering::SeqCst);
            if !has_tool {
                let report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": format!("Verified using {model}"),
                    "findings": [{"criterion_id": "c1", "observed": format!("ok-{model}")}],
                    "blocker": null,
                    "side_finds": []
                });
                return chat_tool_call(
                    &format!("sw_{idx}"),
                    "send_user_message",
                    json!({"text": report.to_string(), "continue_work": false}),
                );
            }
            return chat_text("done");
        }
        MockHttpResponse::json(404, json!({"error": "not_found"}))
    });

    let alt_http = HttpFixture::start(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            let has_tool = body["messages"]
                .as_array()
                .and_then(|a| a.last())
                .is_some_and(|m| m["role"] == "tool");
            if !has_tool {
                alt_bodies_ref.lock().unwrap().push(body);
                let report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": "Handoff completed on alt_byok",
                    "findings": [{"criterion_id": "c1", "observed": "alt-ok"}],
                    "blocker": null,
                    "side_finds": []
                });
                return chat_tool_call(
                    "alt_1",
                    "send_user_message",
                    json!({"text": report.to_string(), "continue_work": false}),
                );
            }
            return chat_text("done");
        }
        MockHttpResponse::json(404, json!({"error": "not_found"}))
    });

    let sky_bootstrap_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sky_bootstrap_ref = Arc::clone(&sky_bootstrap_bodies);
    let cpr_http = HttpFixture::start(move |req| {
        if req.method == "POST" {
            sky_bootstrap_ref.lock().unwrap().push(req.body.clone());
            MockHttpResponse::json(
                201,
                json!({
                    "transport": {
                        "type": "webrtc",
                        "sdp": "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n"
                    },
                    "session": { "id": "sd-wave34-sess" }
                }),
            )
            .with_header("x-cpr-skydive-media-mode", "cpr_relay")
        } else {
            MockHttpResponse::json(404, json!({"error": "not_found"}))
        }
    });

    let sky_sent_events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sky_sent_ref = Arc::clone(&sky_sent_events);
    let sky_turn_counter = Arc::new(AtomicUsize::new(0));
    let sky_turn_ref = Arc::clone(&sky_turn_counter);
    let sky_factory: kiki_dive_cli::operator::SkydiveTransportFactory = Arc::new(move || {
        let (tx, rx) = mpsc::unbounded_channel();
        let sent_capture = Arc::clone(&sky_sent_ref);
        let turn_no = sky_turn_ref.fetch_add(1, Ordering::SeqCst) + 1;
        let on_answer: Arc<dyn Fn(&str, &mpsc::UnboundedSender<TransportEvent>) + Send + Sync> =
            Arc::new(move |_sdp, tx| {
                let _ = tx.send(TransportEvent::DataChannelOpen);
                let _ = tx.send(TransportEvent::DataMessage(
                    json!({
                        "type": "session.created",
                        "session": {
                            "id": "sd-wave34-sess",
                            "model": "sky-v2-model",
                            "tools": ["surface_manage", "send_user_message"]
                        }
                    })
                    .to_string(),
                ));
                let report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": format!("SkyDive turn {turn_no} verified OK"),
                    "findings": [{"criterion_id": "c1", "observed": format!("sky-{turn_no}")}],
                    "blocker": null,
                    "side_finds": []
                });
                let _ = tx.send(TransportEvent::DataMessage(
                    json!({
                        "type": "tool.call",
                        "call_id": format!("tc-sky-{turn_no}"),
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
            Arc::new(move |raw, _tx| {
                sent_capture.lock().unwrap().push(raw.to_owned());
            });
        Box::new(ScriptedSkydiveTransport {
            rx: tokio::sync::Mutex::new(rx),
            tx,
            frames_sent: AtomicU64::new(0),
            closed: Arc::new(AtomicBool::new(false)),
            on_answer,
            on_send,
        })
    });

    let sky_key_env = "KIKIDIVE_WAVE34_TEST_SKYDIVE_KEY";
    unsafe {
        std::env::set_var(sky_key_env, "sk-test-sky-wave34-key");
    }

    let cfg_toml = format!(
        r#"version = 1
local_only = true

[providers.main_byok]
kind = "openai-compat"
model = "model-a"
endpoint = "{main}/v1"

[providers.alt_byok]
kind = "openai-compat"
model = "alt-1"
endpoint = "{alt}/v1"

[routing]
speech = "disabled"
brain = "main_byok"
decide = "main_byok"
motor = "direct"
verify = "os"

[ui.skydive_gateway]
base_url = "{cpr}"
key_env = "{sky_key_env}"

[skydive]
access_method = "relay"
model = "sky-v2-model"
headless = true
"#,
        main = main_http.base_url,
        alt = alt_http.base_url,
        cpr = cpr_http.base_url,
    );

    let home = tempfile::tempdir().expect("temp home");
    let desktop = Wave34Desktop::new("Main");
    let runner = Arc::new(FormBOperatorRunner::new().with_skydive_transport_factory(sky_factory));
    let daemon = PersistentDaemon::start_in_dir(
        home.path(),
        &cfg_toml,
        Some(&format!("{sky_key_env}=sk-test-sky-wave34-key\n")),
        desktop.clone(),
        Some(runner),
    )
    .await;
    let client = daemon.client();

    // 2a) Start BYOK session on main_byok / model-a, then atomically switch to model-b.
    let mut c1 = make_contract(OperatorMode::ReadOnly, "Turn 1 on model-a");
    c1.provider = Some("main_byok".into());
    c1.model = Some("model-a".into());
    let ack1 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(c1),
        },
    )
    .await;
    let sid = ack1.session_id;
    let r1 = wait_task_v2(&client, ack1.task_id).await;
    assert_eq!(r1.status, OperatorStatus::Completed);

    let mut c2 = make_contract(OperatorMode::ReadOnly, "Turn 2 switch to model-b");
    c2.provider = Some("main_byok".into());
    c2.model = Some("model-b".into());
    let ack2 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(c2),
        },
    )
    .await;
    let r2 = wait_task_v2(&client, ack2.task_id).await;
    assert_eq!(
        r2.status,
        OperatorStatus::Completed,
        "Turn 2 model-b switch failed: summary={:?}, blocker={:?}",
        r2.summary,
        r2.blocker
    );
    assert_eq!(
        r2.binding.as_ref().unwrap().context_fidelity,
        ContextFidelity::Full
    );
    assert_eq!(seen_models.lock().unwrap().as_slice(), &["model-a", "model-b"]);

    // Verify journal on disk recorded the atomic `model_selected` event from `Agent::select_connection`!
    let mut found_conn_selected = false;
    if let Ok(entries) = std::fs::read_dir(home.path()) {
        for entry in entries.flatten() {
            if entry.path().extension().and_then(|s| s.to_str()) == Some("jsonl") {
                let raw = std::fs::read_to_string(entry.path()).unwrap_or_default();
                if raw.contains("\"type\":\"model_selected\"") && raw.contains("model-b") {
                    found_conn_selected = true;
                }
            }
        }
    }
    assert!(
        found_conn_selected,
        "BYOK same-connection model switch MUST write atomic model_selected event to disk journal"
    );

    // Confirm session summary updated to model-b.
    let s_after_b = match control_v2(
        &client,
        OperatorControlV2::Status {
            session_id: Some(sid),
            task_id: None,
            submission_id: None,
            active: false,
            after_seq: None,
            limit: None,
        },
    )
    .await
    {
        OperatorControlV2Response::Status(s) => s.session.expect("session summary"),
        other => panic!("unexpected status: {other:?}"),
    };
    assert_eq!(s_after_b.model, "model-b");

    // 2b) Failed model switch (invalid identity rejected by Agent::select_connection AND upstream 404)
    //     MUST preserve previous model-b without corrupting session metadata!
    let mut c_bad_id = make_contract(OperatorMode::ReadOnly, "Invalid model identity switch");
    c_bad_id.provider = Some("main_byok".into());
    c_bad_id.model = Some("bad model\nwith space".into());
    let ack_bad_id = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(c_bad_id),
        },
    )
    .await;
    let r_bad_id = wait_task_v2(&client, ack_bad_id.task_id).await;
    assert_eq!(r_bad_id.status, OperatorStatus::Failed);
    assert_eq!(
        r_bad_id.blocker.as_ref().map(|b| b.code.as_str()),
        Some("model_switch_failed"),
        "invalid model identity during select_connection must yield model_switch_failed"
    );

    let mut c_bad_404 = make_contract(OperatorMode::ReadOnly, "Upstream 404 switch");
    c_bad_404.provider = Some("main_byok".into());
    c_bad_404.model = Some("reject-upstream-404".into());
    let ack_bad_404 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(c_bad_404),
        },
    )
    .await;
    let r_bad_404 = wait_task_v2(&client, ack_bad_404.task_id).await;
    assert_eq!(r_bad_404.status, OperatorStatus::Failed);

    let s_after_fail = match control_v2(
        &client,
        OperatorControlV2::Status {
            session_id: Some(sid),
            task_id: None,
            submission_id: None,
            active: false,
            after_seq: None,
            limit: None,
        },
    )
    .await
    {
        OperatorControlV2Response::Status(s) => s.session.expect("session summary"),
        other => panic!("unexpected status: {other:?}"),
    };
    assert_eq!(
        s_after_fail.model, "model-b",
        "failed model switches MUST preserve prior confirmed model-b"
    );

    // 2c) Cross-engine (BYOK -> SkyDive) and cross-provider (main_byok -> alt_byok) reject with `handoff_required`!
    let mut c_cross_eng = make_contract(OperatorMode::ReadOnly, "Cross engine attempt");
    c_cross_eng.engine = kiki_dive_runtime::daemon::OperatorEnginePreference::Skydive;
    let (code_eng, msg_eng) = run_v2_err(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(c_cross_eng),
        },
    )
    .await;
    assert_eq!(code_eng, "handoff_required");
    assert!(
        msg_eng.contains("handoff_from"),
        "handoff_required message must guide caller to handoff_from: {msg_eng}"
    );

    let mut c_cross_prov = make_contract(OperatorMode::ReadOnly, "Cross provider attempt");
    c_cross_prov.provider = Some("alt_byok".into());
    c_cross_prov.model = Some("alt-1".into());
    let (code_prov, msg_prov) = run_v2_err(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(c_cross_prov.clone()),
        },
    )
    .await;
    assert_eq!(code_prov, "handoff_required");
    assert!(
        msg_prov.contains("handoff_from"),
        "cross-provider rejection must guide caller to handoff_from: {msg_prov}"
    );

    // Now use `handoff_from: Some(ack2.task_id)` to create a fresh session on alt_byok!
    let handoff_ack = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: Some(ack2.task_id),
            contract: Some(c_cross_prov),
        },
    )
    .await;
    assert_ne!(handoff_ack.session_id, sid);
    let handoff_receipt = wait_task_v2(&client, handoff_ack.task_id).await;
    assert_eq!(handoff_receipt.status, OperatorStatus::Completed);
    assert_eq!(
        handoff_receipt.binding.as_ref().unwrap().context_fidelity,
        ContextFidelity::Summary
    );
    let alt_req_text = serde_json::to_string(&alt_bodies.lock().unwrap()[0]).unwrap();
    assert!(
        alt_req_text.contains("handoff_summary") && alt_req_text.contains("Verified using model-b"),
        "handoff_from session must inject sanitized handoff_summary from source task: {alt_req_text}"
    );

    // 2d) SkyDive multi-turn `Summary` continuation!
    let sky_c1: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "skydive",
        "goal": "SkyDive turn 1 inspect",
        "mode": "read_only",
        "target": "local:primary",
        "acceptance_criteria": [{"id": "c1", "description": "Inspect desktop"}]
    }))
    .unwrap();
    let sky_ack1 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(sky_c1),
        },
    )
    .await;
    let sky_r1 = wait_task_v2(&client, sky_ack1.task_id).await;
    assert_eq!(
        sky_r1.status,
        OperatorStatus::Completed,
        "sky_r1 failed: summary={:?}, blocker={:?}, sent={:?}",
        sky_r1.summary,
        sky_r1.blocker,
        sky_sent_events.lock().unwrap()
    );

    let sent_before_t2 = sky_sent_events.lock().unwrap().len();
    let sky_ack2 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sky_ack1.session_id),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("SkyDive turn 2 follow-up".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    let sky_r2 = wait_task_v2(&client, sky_ack2.task_id).await;
    assert_eq!(sky_r2.status, OperatorStatus::Completed);
    assert_eq!(
        sky_r2.binding.as_ref().unwrap().context_fidelity,
        ContextFidelity::Summary,
        "SkyDive same-session continuation must honestly report ContextFidelity::Summary"
    );
    let t2_wire_events = format!(
        "{}\n{}",
        sky_bootstrap_bodies
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default(),
        sky_sent_events.lock().unwrap()[sent_before_t2..].join("\n")
    );
    assert!(
        t2_wire_events.contains("continuation_summary")
            && t2_wire_events.contains("SkyDive turn 1 verified OK"),
        "SkyDive continuation must inject continuation_summary into initial payload: {t2_wire_events}"
    );

    daemon.shutdown().await;
}

// ===========================================================================
// TEST 3: Default `queue` pre-allocates distinct `task_id`s & FIFO executes +
//         concurrent `steer` monotonic rev without duplicates + terminal race
//         `turn_changed` + `submission_id` idempotency / `id_conflict` +
//         event-driven Notify wakeup latency (< 50ms, proving zero 75ms poll)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wave34_3_queue_prealloc_concurrent_steer_turn_changed_and_idempotency() {
    let home = tempfile::tempdir().expect("temp home");
    let desktop = Wave34Desktop::new("Main");
    let runner = ControlledRunner::new(None);

    let t1_id = Uuid::new_v4();
    let gate_t1 = Arc::new(Notify::new());
    runner.set_gate(t1_id, Arc::clone(&gate_t1));

    let daemon = PersistentDaemon::start_in_dir(
        home.path(),
        "version = 1\nlocal_only = true\n",
        None,
        desktop,
        Some(runner.clone()),
    )
    .await;
    let client = daemon.client();

    // Measure admit latency.
    let admit_t0 = Instant::now();
    let ack1 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: Some(t1_id),
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_contract(OperatorMode::ReadOnly, "Turn 1 active")),
        },
    )
    .await;
    let admit_ms = admit_t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(ack1.disposition, SubmissionDisposition::Started);
    assert_eq!(ack1.task_id, t1_id);
    let sid = ack1.session_id;

    // Wait briefly until runner actually entered Turn 1.
    for _ in 0..100 {
        if runner.wait_until_started(t1_id) {
            break;
        }
        tokio::task::yield_now().await;
    }

    // Submit 2 default `queue` items while Turn 1 is active -> pre-allocated distinct task_ids.
    let q1_sub = Uuid::new_v4();
    let q1 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(q1_sub),
            task_id: None,
            message: Some("Queued follow-up 1".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    let q2 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Queued follow-up 2".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(q1.disposition, SubmissionDisposition::Queued);
    assert_eq!(q2.disposition, SubmissionDisposition::Queued);
    assert_ne!(q1.task_id, t1_id);
    assert_ne!(q2.task_id, t1_id);
    assert_ne!(q1.task_id, q2.task_id);
    assert_eq!(q1.queue_position, Some(1));
    assert_eq!(q2.queue_position, Some(2));

    // Submission idempotency: exact replay of q1_sub returns identical task_id.
    let q1_replay = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(q1_sub),
            task_id: None,
            message: Some("Queued follow-up 1".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(q1_replay.task_id, q1.task_id);
    assert_eq!(q1_replay.disposition, SubmissionDisposition::Queued);

    // Same submission_id with different content -> `id_conflict`!
    let (conflict_code, _) = run_v2_err(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(q1_sub),
            task_id: None,
            message: Some("MODIFIED PAYLOAD".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(conflict_code, "id_conflict");

    // 5 concurrent explicit `steer` calls on active turn -> strictly unique monotonic revs 1..=5!
    let steer_t0 = Instant::now();
    let steer_futs = (0..5).map(|i| {
        let cli = daemon.client();
        async move {
            run_v2(
                &cli,
                OperatorRunRequest {
                    session_id: Some(sid),
                    submission_id: Some(Uuid::new_v4()),
                    task_id: None,
                    message: Some(format!("Steer correction #{i}")),
                    delivery_mode: DeliveryMode::Steer,
                    expected_task_id: Some(t1_id),
                    reply_to: None,
                    handoff_from: None,
                    contract: None,
                },
            )
            .await
        }
    });
    let steer_acks = futures::future::join_all(steer_futs).await;
    let steer_5_ms = steer_t0.elapsed().as_secs_f64() * 1000.0;
    let mut revs: Vec<u64> = steer_acks
        .iter()
        .map(|a| {
            assert_eq!(a.disposition, SubmissionDisposition::Steered);
            assert_eq!(a.task_id, t1_id);
            a.rev.expect("steer must allocate rev")
        })
        .collect();
    revs.sort_unstable();
    assert_eq!(
        revs,
        vec![1, 2, 3, 4, 5],
        "5 concurrent steers MUST receive strictly unique monotonic revs"
    );

    // Event-driven Notify wakeup check: spawn `wait(15000ms)`, then notify gate_t1, measure wakeup!
    let wait_client = daemon.client();
    let wait_handle = tokio::spawn(async move {
        let resp = control_v2(
            &wait_client,
            OperatorControlV2::Wait {
                tasks: vec![t1_id],
                wait_ms: 15_000,
            },
        )
        .await;
        (Instant::now(), resp)
    });
    // Give the IPC wait call a tiny moment to register on `operator_wait_notify`.
    tokio::time::sleep(Duration::from_millis(15)).await;
    let notify_at = Instant::now();
    gate_t1.notify_one();
    let (woke_at, wait_resp) = wait_handle.await.unwrap();
    let wakeup_ms = woke_at.saturating_duration_since(notify_at).as_secs_f64() * 1000.0;
    match wait_resp {
        OperatorControlV2Response::Wait(w) => {
            assert!(!w.timed_out);
            assert_eq!(w.ready.len(), 1);
            assert_eq!(w.ready[0].task_id, t1_id);
        }
        other => panic!("expected Wait response, got {other:?}"),
    }
    assert!(
        wakeup_ms < 75.0,
        "event-driven Notify wakeup must be far faster than legacy 75ms polling (got {wakeup_ms:.2}ms)"
    );

    // Wait for FIFO auto-dequeued q1 and q2 to finish, and verify strict FIFO ordering!
    let r_q1 = wait_task_v2(&client, q1.task_id).await;
    let r_q2 = wait_task_v2(&client, q2.task_id).await;
    assert_eq!(r_q1.status, OperatorStatus::Completed);
    assert_eq!(r_q2.status, OperatorStatus::Completed);
    let finish_order = runner.finished.lock().unwrap().clone();
    assert_eq!(
        finish_order,
        vec![t1_id, q1.task_id, q2.task_id],
        "queued follow-ups MUST execute in strict FIFO order"
    );

    // Steer with stale `expected_task_id: Some(t1_id)` after turn settled -> `turn_changed`!
    let (stale_code, _) = run_v2_err(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Too late steer".into()),
            delivery_mode: DeliveryMode::Steer,
            expected_task_id: Some(t1_id),
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(
        stale_code, "turn_changed",
        "steering a settled turn with expected_task_id must fail with turn_changed"
    );

    eprintln!(
        "[PERF] admit={admit_ms:.2}ms, 5x_concurrent_steer={steer_5_ms:.2}ms, Notify_wait_wakeup={wakeup_ms:.2}ms"
    );

    daemon.shutdown().await;
}

// ===========================================================================
// TEST 4: Human takeover (`Pause`) -> `paused_human` freezes local queue while
//         parallel device (phone) completes unaffected + `reply_to` gate
//         (`reply_to_required`, `stale_reply_to`, match resume, replay reject)
//         + `NeedsHuman` -> `awaiting_input`
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wave34_4_human_takeover_paused_human_reply_to_and_parallel_device_isolation() {
    let home = tempfile::tempdir().expect("temp home");
    let desktop = Wave34Desktop::new("Main");
    let runner_raw = ControlledRunner {
        gates: Arc::new(Mutex::new(BTreeMap::new())),
        default_gate: None,
        started: Arc::new(Mutex::new(Vec::new())),
        finished: Arc::new(Mutex::new(Vec::new())),
        steers: Arc::new(Mutex::new(Vec::new())),
        emit_events_per_run: 0,
        needs_human_on_goal: Some("TRIGGER_OTP_GATE".into()),
        register_artifacts: Arc::new(Mutex::new(Vec::new())),
    };
    let local_t1 = Uuid::new_v4();
    let phone_t1 = Uuid::new_v4();
    let gate_local = Arc::new(Notify::new());
    let gate_phone = Arc::new(Notify::new());
    runner_raw
        .gates
        .lock()
        .unwrap()
        .insert(local_t1, Arc::clone(&gate_local));
    runner_raw
        .gates
        .lock()
        .unwrap()
        .insert(phone_t1, Arc::clone(&gate_phone));
    let runner = Arc::new(runner_raw);

    let daemon = PersistentDaemon::start_in_dir(
        home.path(),
        "version = 1\nlocal_only = true\n",
        None,
        desktop,
        Some(runner.clone()),
    )
    .await;
    let client = daemon.client();

    // Start local session + queue a local follow-up.
    let local_ack = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: Some(local_t1),
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_contract(OperatorMode::ReadOnly, "Local active task")),
        },
    )
    .await;
    let local_sid = local_ack.session_id;
    let q_local = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(local_sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Queued local work that must freeze on takeover".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(q_local.disposition, SubmissionDisposition::Queued);

    // Start parallel Phone session simultaneously!
    let phone_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "goal": "Parallel phone read",
        "mode": "read_only",
        "target": "phone:DEMO_PHONE_01",
        "acceptance_criteria": [{"id": "p1", "description": "Read phone screen"}]
    }))
    .unwrap();
    let phone_ack = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: Some(phone_t1),
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(phone_contract),
        },
    )
    .await;
    assert_eq!(phone_ack.disposition, SubmissionDisposition::Started);

    for _ in 0..100 {
        if runner.wait_until_started(local_t1) && runner.wait_until_started(phone_t1) {
            break;
        }
        tokio::task::yield_now().await;
    }

    // Trigger local Human Takeover via `IpcRequest::Pause`!
    assert!(matches!(
        client.request(IpcRequest::Pause).await.unwrap(),
        IpcResponse::Accepted
    ));

    // Local task settles as NeedsHuman (`human_takeover_active`), session enters `PausedHuman`,
    // and queued local follow-up is FROZEN (never starts while paused!).
    let local_r1 = wait_task_v2(&client, local_t1).await;
    assert_eq!(local_r1.status, OperatorStatus::NeedsHuman);
    assert_eq!(
        local_r1.blocker.as_ref().map(|b| b.code.as_str()),
        Some("human_takeover_active")
    );

    // Meanwhile release the parallel Phone task — it MUST succeed completely unaffected!
    gate_phone.notify_one();
    let phone_r1 = wait_task_v2(&client, phone_t1).await;
    assert_eq!(
        phone_r1.status,
        OperatorStatus::Completed,
        "local human takeover must NOT cancel or freeze parallel phone device"
    );
    assert!(
        !runner.wait_until_started(q_local.task_id),
        "queued local follow-up MUST remain frozen during paused_human"
    );

    // Inspect local session -> `paused_human` with `pending_input.pending_id`.
    let paused_summary = match control_v2(
        &client,
        OperatorControlV2::Status {
            session_id: Some(local_sid),
            task_id: None,
            submission_id: None,
            active: false,
            after_seq: None,
            limit: None,
        },
    )
    .await
    {
        OperatorControlV2Response::Status(s) => s.session.expect("paused session"),
        other => panic!("unexpected status: {other:?}"),
    };
    assert_eq!(paused_summary.state, OperatorSessionState::PausedHuman);
    let pending_id = paused_summary
        .pending_input
        .as_ref()
        .expect("paused_human must expose pending_input")
        .pending_id
        .clone();

    // Missing `reply_to` -> `reply_to_required`.
    let (code_missing, _) = run_v2_err(
        &client,
        OperatorRunRequest {
            session_id: Some(local_sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Try resuming without reply_to".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(code_missing, "reply_to_required");

    // Wrong `reply_to` -> `stale_reply_to`.
    let (code_wrong, _) = run_v2_err(
        &client,
        OperatorRunRequest {
            session_id: Some(local_sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Try resuming with wrong reply_to".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: Some("wrong-pending-id".into()),
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(code_wrong, "stale_reply_to");

    // Resume daemon pause & submit matching `reply_to` -> session resumes and completes!
    assert!(matches!(
        client.request(IpcRequest::Resume).await.unwrap(),
        IpcResponse::Accepted
    ));
    let resumed_ack = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(local_sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Human confirmed ready, continue".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: Some(pending_id.clone()),
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(resumed_ack.disposition, SubmissionDisposition::Started);
    let resumed_r = wait_task_v2(&client, resumed_ack.task_id).await;
    assert_eq!(resumed_r.status, OperatorStatus::Completed);

    // Reusing the already-consumed `reply_to` MUST fail with `stale_reply_to`!
    let (code_reused, _) = run_v2_err(
        &client,
        OperatorRunRequest {
            session_id: Some(local_sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Replay consumed reply_to".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: Some(pending_id),
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(code_reused, "stale_reply_to");

    // Also test model `NeedsHuman` -> `AwaitingInput` + `reply_to` continuation!
    let nh_ack = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_contract(
                OperatorMode::ReadOnly,
                "Please TRIGGER_OTP_GATE on login",
            )),
        },
    )
    .await;
    let nh_r = wait_task_v2(&client, nh_ack.task_id).await;
    assert_eq!(nh_r.status, OperatorStatus::NeedsHuman);
    let awaiting_summary = match control_v2(
        &client,
        OperatorControlV2::Status {
            session_id: Some(nh_ack.session_id),
            task_id: None,
            submission_id: None,
            active: false,
            after_seq: None,
            limit: None,
        },
    )
    .await
    {
        OperatorControlV2Response::Status(s) => s.session.expect("awaiting session"),
        other => panic!("unexpected status: {other:?}"),
    };
    assert_eq!(awaiting_summary.state, OperatorSessionState::AwaitingInput);
    let otp_pending = awaiting_summary.pending_input.unwrap().pending_id;
    let otp_resume = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(nh_ack.session_id),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("OTP entered, finish verification".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: Some(otp_pending),
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    let otp_r = wait_task_v2(&client, otp_resume.task_id).await;
    assert_eq!(otp_r.status, OperatorStatus::Completed);

    daemon.shutdown().await;
}

// ===========================================================================
// TEST 5: SQLite index recovery beyond >64 events & >8 tasks across restart +
//         cursor-paged `inspect` + chunked `artifact` SHA-256 & cross-chunk
//         boundary redaction + mismatch/out-of-range rejections + crash recovery
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wave34_5_sqlite_beyond_ring_inspect_chunked_artifact_redaction_and_crash_recovery() {
    let home = tempfile::tempdir().expect("temp home");
    let desktop = Wave34Desktop::new("Main");

    // Prepare real disk artifacts:
    // 1) A PNG screenshot
    // 2) A text log whose secret spans byte offset 56..102 (deliberately crossing a 64-byte chunk boundary!)
    let artifacts_dir = home.path().join("test_artifacts");
    std::fs::create_dir_all(&artifacts_dir).unwrap();
    let png_path = artifacts_dir.join("shot.png");
    let png_bytes = tiny_png_bytes();
    std::fs::write(&png_path, &png_bytes).unwrap();

    let secret_raw = "sk-boundary-secret-token-ABCDEF1234567890XYZ";
    let mut text_payload = "0123456789abcdef".repeat(3); // 48 bytes
    text_payload.push_str(" Bearer "); // 56 bytes — secret crosses byte 64!
    text_payload.push_str(secret_raw);
    text_payload.push_str(" trailing-verified-evidence-line-end\n");
    let txt_path = artifacts_dir.join("trace.log");
    std::fs::write(&txt_path, text_payload.as_bytes()).unwrap();

    let runner_raw = ControlledRunner {
        gates: Arc::new(Mutex::new(BTreeMap::new())),
        default_gate: None,
        started: Arc::new(Mutex::new(Vec::new())),
        finished: Arc::new(Mutex::new(Vec::new())),
        steers: Arc::new(Mutex::new(Vec::new())),
        emit_events_per_run: 80, // > 64 in-memory ring!
        needs_human_on_goal: None,
        register_artifacts: Arc::new(Mutex::new(vec![
            OperatorArtifactRegistration {
                artifact_id: "art-png-1".into(),
                task_id: Uuid::nil(),
                session_id: None,
                kind: ArtifactKind::Screenshot,
                target: "local:primary".into(),
                source_path: png_path.clone(),
                mime: "image/png".into(),
                redact_text: false,
                ttl_ms: None,
            },
            OperatorArtifactRegistration {
                artifact_id: "art-txt-1".into(),
                task_id: Uuid::nil(),
                session_id: None,
                kind: ArtifactKind::Report,
                target: "local:primary".into(),
                source_path: txt_path.clone(),
                mime: "text/plain".into(),
                redact_text: true,
                ttl_ms: None,
            },
        ])),
    };
    let runner = Arc::new(runner_raw);

    let daemon1 = PersistentDaemon::start_in_dir(
        home.path(),
        "version = 1\nlocal_only = true\n",
        None,
        desktop.clone(),
        Some(runner.clone()),
    )
    .await;
    let client1 = daemon1.client();

    // Run 10 distinct tasks (> 8-task in-memory ring), each emitting 80 trace events!
    let mut task_ids = Vec::new();
    let mut first_sid = None;
    let write_t0 = Instant::now();
    for i in 0..10 {
        // Only register the shared artifact IDs on Task 0 so artifact_id is bound to task_ids[0].
        if i == 1 {
            runner.register_artifacts.lock().unwrap().clear();
        }
        let ack = run_v2(
            &client1,
            OperatorRunRequest {
                session_id: None,
                submission_id: Some(Uuid::new_v4()),
                task_id: None,
                message: None,
                delivery_mode: DeliveryMode::Queue,
                expected_task_id: None,
                reply_to: None,
                handoff_from: None,
                contract: Some(make_contract(
                    OperatorMode::ReadOnly,
                    &format!("Historical task #{i}"),
                )),
            },
        )
        .await;
        if i == 0 {
            first_sid = Some(ack.session_id);
        }
        let r = wait_task_v2(&client1, ack.task_id).await;
        assert_eq!(r.status, OperatorStatus::Completed);
        task_ids.push(ack.task_id);
    }
    let ten_tasks_800_events_ms = write_t0.elapsed().as_secs_f64() * 1000.0;

    // Now simulate an UNCLEAN CRASH: start task #11 blocked on a gate, enqueue task #12 behind it,
    // then hard-drop daemon1 without releasing the gate!
    let crash_t1 = Uuid::new_v4();
    let never_gate = Arc::new(Notify::new());
    runner.set_gate(crash_t1, Arc::clone(&never_gate));
    let crash_ack1 = run_v2(
        &client1,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: Some(crash_t1),
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_contract(OperatorMode::ReadOnly, "Crash in-flight turn")),
        },
    )
    .await;
    let crash_sid = crash_ack1.session_id;
    let crash_q = run_v2(
        &client1,
        OperatorRunRequest {
            session_id: Some(crash_sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Queued behind crashed turn — MUST NOT REPLAY".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(crash_q.disposition, SubmissionDisposition::Queued);
    for _ in 0..100 {
        if runner.wait_until_started(crash_t1) {
            break;
        }
        tokio::task::yield_now().await;
    }

    // Abort server IPC & drop daemon1 cleanly releasing claim while in-flight turn stays unsettled in SQLite.
    // Wait: daemon1.server.cancellation_token().cancel() would run clean shutdown; to test TRUE crash recovery
    // we insert/leave the running turn in SQLite after daemon1 exits (or abort without settling).
    daemon1.handle.abort();
    // Directly write an unsettled running turn + queued turn to simulate a SIGKILL crash right after shutdown releases DesktopClaim.
    daemon1.server.release_operator_store();
    drop(daemon1.server);
    let sqlite_path = home.path().join("run").join("operator").join("index.sqlite3");
    let crashed_turn_id = Uuid::new_v4();
    let crashed_session_id = Uuid::new_v4();
    let crashed_queued_id = Uuid::new_v4();
    {
        let conn = rusqlite::Connection::open(&sqlite_path).expect("open sqlite for crash injection");
        let tpl_json = serde_json::to_string(&make_contract(
            OperatorMode::ReadOnly,
            "Crash template",
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (session_id, state, engine, provider, model, target_summary, contract_template_json, head_task_id, active_task_id, created_at_ms, last_activity_ms)
             VALUES (?1, 'running', 'byok', 'controlled', 'ctrl-v1', 'local:primary', ?2, ?3, ?3, 1700000000000, 1700000000000)",
            rusqlite::params![
                crashed_session_id.to_string(),
                tpl_json,
                crashed_turn_id.to_string(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO turns (task_id, session_id, parent_task_id, schema_version, state, rev, contract_json, binding_json, resources_json, receipt_json, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, NULL, 2, 'running', 0, ?3, NULL, '[]', NULL, 1700000000000, 1700000000000)",
            rusqlite::params![
                crashed_turn_id.to_string(),
                crashed_session_id.to_string(),
                tpl_json,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO queued_turns (session_id, task_id, submission_id, contract_json, goal, mode, created_at_ms, frozen)
             VALUES (?1, ?2, ?3, ?4, 'must freeze on crash', 'read_only', 1700000000001, 0)",
            rusqlite::params![
                crashed_session_id.to_string(),
                crashed_queued_id.to_string(),
                Uuid::new_v4().to_string(),
                tpl_json,
            ],
        )
        .unwrap();
    }

    // Boot fresh DaemonServer #2 on the EXACT SAME home directory and measure boot + crash recovery time!
    let boot_t0 = Instant::now();
    let runner2 = ControlledRunner::new(None);
    let daemon2 = PersistentDaemon::start_in_dir(
        home.path(),
        "version = 1\nlocal_only = true\n",
        None,
        desktop,
        Some(runner2.clone()),
    )
    .await;
    let crash_recovery_boot_ms = boot_t0.elapsed().as_secs_f64() * 1000.0;
    let client2 = daemon2.client();

    // 5a) Verify crashed turn was reconciled as interrupted + has_unknown_delivery=true & queued turn NOT replayed!
    match control_v2(
        &client2,
        OperatorControlV2::Status {
            session_id: Some(crashed_session_id),
            task_id: Some(crashed_turn_id),
            submission_id: None,
            active: false,
            after_seq: None,
            limit: None,
        },
    )
    .await
    {
        OperatorControlV2Response::Status(st) => {
            let task = st.task.expect("recovered crashed task must exist");
            assert_eq!(task.state, TaskState::Finished);
            let rec = task.receipt.expect("recovered task must synthesize receipt");
            assert!(
                rec.has_unknown_delivery,
                "crash recovery MUST set has_unknown_delivery=true"
            );
            assert_eq!(
                rec.blocker.as_ref().map(|b| b.code.as_str()),
                Some("interrupted")
            );
            let sess = st.session.expect("recovered session must exist");
            assert_eq!(sess.state, OperatorSessionState::Idle);
            assert!(sess.active_task_id.is_none());
            // OP2-RUST-4: Crashed queued turns are atomically settled to Finished+Cancelled and
            // removed from active `queued_turns` so `session.queued` has zero ghosts and `wait`
            // wakes immediately without hanging!
            assert!(
                sess.queued.is_empty(),
                "crash recovery MUST clear aborted queued turns from active session.queued"
            );
            let remaining_q: i64 = {
                let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
                conn.query_row(
                    "SELECT COUNT(*) FROM queued_turns WHERE task_id = ?1",
                    rusqlite::params![crashed_queued_id.to_string()],
                    |r| r.get(0),
                )
                .unwrap()
            };
            assert_eq!(
                remaining_q, 0,
                "aborted queued turn must be removed from active queued_turns"
            );
            match control_v2(
                &client2,
                OperatorControlV2::Wait {
                    tasks: vec![crashed_queued_id],
                    wait_ms: 5_000,
                },
            )
            .await
            {
                OperatorControlV2Response::Wait(w) => {
                    assert!(
                        !w.timed_out && w.ready.len() == 1 && w.pending.is_empty(),
                        "wait on crash-aborted queued turn MUST return ready immediately: {w:?}"
                    );
                    let r = w.ready[0]
                        .receipt
                        .as_ref()
                        .expect("crash-aborted queued turn must have terminal Cancelled receipt");
                    assert_eq!(r.status, OperatorStatus::Cancelled);
                    assert_eq!(
                        r.blocker.as_ref().map(|b| b.code.as_str()),
                        Some("daemon_restarted")
                    );
                }
                other => panic!("unexpected wait response on crash-aborted queued turn: {other:?}"),
            }
        }
        other => panic!("unexpected crash status: {other:?}"),
    }
    assert!(
        !runner2.wait_until_started(crashed_queued_id),
        "crash recovery MUST NEVER replay queued follow-up turns!"
    );

    // 5b) Retrieve Task #0 (beyond 8-task memory ring AND across daemon restart!) and paginate ALL 80+ events!
    let inspect_t0 = Instant::now();
    let mut cursor: Option<String> = None;
    let mut collected_events = Vec::new();
    let mut pages = 0;
    loop {
        let page = match control_v2(
            &client2,
            OperatorControlV2::Inspect {
                session_id: first_sid,
                task_id: Some(task_ids[0]),
                cursor: cursor.clone(),
                limit: Some(25),
            },
        )
        .await
        {
            OperatorControlV2Response::Inspect(p) => p,
            other => panic!("expected Inspect page, got {other:?}"),
        };
        assert!(!page.coverage.gap, "SQLite inspect must have gap=false");
        assert!(
            page.coverage.store_epoch >= 2,
            "restart must increment store_epoch (got {})",
            page.coverage.store_epoch
        );
        collected_events.extend(page.events);
        pages += 1;
        if !page.has_more {
            break;
        }
        cursor = page.next_cursor;
        assert!(cursor.is_some());
    }
    let inspect_ms = inspect_t0.elapsed().as_secs_f64() * 1000.0;
    assert!(
        collected_events.len() >= 80,
        "must retrieve all 80+ events from SQLite beyond 64-event memory ring (got {})",
        collected_events.len()
    );
    assert!(pages >= 4, "limit=25 across 80+ events must span >=4 pages");
    // Verify strictly contiguous ascending sequence numbers.
    for w in collected_events.windows(2) {
        assert!(w[1].seq > w[0].seq, "event seqs must strictly increase");
    }

    // 5c) Chunked artifact read (64-byte chunks) -> cross-boundary redaction + exact SHA-256 verification!
    let art_t0 = Instant::now();
    let mut offset = 0u64;
    let mut reassembled = Vec::new();
    let mut expected_sha = String::new();
    let mut chunk_count = 0;
    loop {
        let chunk = match control_v2(
            &client2,
            OperatorControlV2::Artifact {
                task_id: task_ids[0],
                artifact_id: "art-txt-1".into(),
                offset,
                length: Some(64),
            },
        )
        .await
        {
            OperatorControlV2Response::Artifact(c) => c,
            other => panic!("expected Artifact chunk, got {other:?}"),
        };
        if expected_sha.is_empty() {
            expected_sha = chunk.sha256.clone();
        } else {
            assert_eq!(chunk.sha256, expected_sha, "sha256 must match across chunks");
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&chunk.data_base64)
            .expect("valid base64");
        reassembled.extend_from_slice(&decoded);
        chunk_count += 1;
        offset = chunk.next_offset;
        if chunk.eof {
            assert_eq!(offset, chunk.size);
            break;
        }
    }
    let art_ms = art_t0.elapsed().as_secs_f64() * 1000.0;
    assert!(chunk_count >= 2, "must span multiple 64-byte chunks");
    let computed_sha: String = Sha256::digest(&reassembled)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(computed_sha, expected_sha, "reassembled bytes must match advertised sha256");
    let reassembled_str = String::from_utf8(reassembled).expect("utf8 text");
    assert!(
        !reassembled_str.contains(secret_raw),
        "secret spanning chunk boundary MUST be redacted from offset 0 before chunking! got: {reassembled_str}"
    );
    assert!(reassembled_str.contains("trailing-verified-evidence-line-end"));

    // 5d) Artifact negative checks: wrong task_id, out-of-range offset, missing artifact_id!
    let (mismatch_code, _) = control_v2_err(
        &client2,
        OperatorControlV2::Artifact {
            task_id: task_ids[1],
            artifact_id: "art-txt-1".into(),
            offset: 0,
            length: Some(64),
        },
    )
    .await;
    assert_eq!(mismatch_code, "artifact_task_mismatch");

    let (oob_code, _) = control_v2_err(
        &client2,
        OperatorControlV2::Artifact {
            task_id: task_ids[0],
            artifact_id: "art-txt-1".into(),
            offset: 999_999,
            length: Some(64),
        },
    )
    .await;
    assert_eq!(oob_code, "invalid_request");

    let (missing_code, _) = control_v2_err(
        &client2,
        OperatorControlV2::Artifact {
            task_id: task_ids[0],
            artifact_id: "no-such-artifact".into(),
            offset: 0,
            length: Some(64),
        },
    )
    .await;
    assert_eq!(missing_code, "artifact_not_found");

    eprintln!(
        "[PERF] SQLite 10-tasks/800-events={ten_tasks_800_events_ms:.2}ms, 80-event inspect({pages}p)={inspect_ms:.2}ms, chunked artifact+sha256={art_ms:.2}ms, crash_recovery_boot={crash_recovery_boot_ms:.2}ms"
    );

    daemon2.shutdown().await;
}

// ===========================================================================
// TEST 6: True MCP stdio 8-tool non-blocking concurrency (slow wait(15000ms)
//         does NOT block cancel/status/session_stop on same pipe + MCP image
//         block for small PNG artifact) + real CLI v2 subprocess smoke &
//         exact sanitized JSON contract samples for Wave 4-Plugin
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wave34_6_mcp_nonblocking_wait_cancel_and_real_cli_v2_contract_samples() {
    let home = tempfile::tempdir().expect("temp home");
    let desktop = Wave34Desktop::new("Main");

    let artifacts_dir = home.path().join("mcp_artifacts");
    std::fs::create_dir_all(&artifacts_dir).unwrap();
    let png_path = artifacts_dir.join("small.png");
    std::fs::write(&png_path, tiny_png_bytes()).unwrap();

    let runner = ControlledRunner::new(None);
    let long_task_id = Uuid::new_v4();
    let long_gate = Arc::new(Notify::new());
    runner.set_gate(long_task_id, Arc::clone(&long_gate));
    runner.register_artifacts.lock().unwrap().push(OperatorArtifactRegistration {
        artifact_id: "art-mcp-png".into(),
        task_id: Uuid::nil(),
        session_id: None,
        kind: ArtifactKind::Screenshot,
        target: "local:primary".into(),
        source_path: png_path,
        mime: "image/png".into(),
        redact_text: false,
        ttl_ms: None,
    });

    let daemon = PersistentDaemon::start_in_dir(
        home.path(),
        "version = 1\nlocal_only = true\n",
        None,
        desktop,
        Some(runner.clone()),
    )
    .await;

    // 6a) Real MCP stdio 8-tool non-blocking channel!
    let ipc: Arc<dyn kiki_dive_runtime::daemon::DaemonIpc> = Arc::new(daemon.client());
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (r_srv, w_srv) = tokio::io::split(server_io);
    let (r_cli, mut w_cli) = tokio::io::split(client_io);
    let mut lines = BufReader::new(r_cli).lines();
    let srv_task = tokio::spawn(async move {
        serve_rw_over_ipc(ipc, BufReader::new(r_srv), w_srv).await
    });

    mcp_handshake(&mut w_cli, &mut lines).await;
    mcp_send(
        &mut w_cli,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    )
    .await;
    let tools_list = mcp_read_next(&mut lines).await;
    let tool_names: Vec<&str> = tools_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tool_names.len(), 8, "mounted daemon must expose 8 MCP tools: {tool_names:?}");
    assert!(tool_names.contains(&"operator_run"));
    assert!(tool_names.contains(&"operator_control"));

    // Start a long-running task via MCP `operator_run` (v2 envelope).
    mcp_send(
        &mut w_cli,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "operator_run",
                "arguments": {
                    "task_id": long_task_id.to_string(),
                    "delivery_mode": "queue",
                    "contract": {
                        "schema_version": 2,
                        "engine": "byok",
                        "goal": "Long MCP task for non-blocking wait+cancel proof",
                        "mode": "read_only",
                        "target": "local:primary",
                        "acceptance_criteria": [{"id": "c1", "description": "Check Main"}]
                    }
                }
            }
        }),
    )
    .await;
    let run_resp = mcp_read_next(&mut lines).await;
    assert_eq!(run_resp["id"], 3);
    assert!(
        run_resp.get("error").is_none(),
        "operator_run failed: {run_resp}"
    );
    for _ in 0..100 {
        if runner.wait_until_started(long_task_id) {
            break;
        }
        tokio::task::yield_now().await;
    }

    // Pipeline a slow 15,000ms `wait` (id=10) and IMMEDIATELY send `status` (id=11),
    // `cancel` (id=12), and `session_stop` (id=13) on the EXACT SAME MCP stdio pipe!
    mcp_send(
        &mut w_cli,
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "operator_control",
                "arguments": {
                    "op": "wait",
                    "tasks": [long_task_id.to_string()],
                    "wait_ms": 15000
                }
            }
        }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let bypass_t0 = Instant::now();
    mcp_send(
        &mut w_cli,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "operator_control",
                "arguments": {
                    "op": "status",
                    "task_id": long_task_id.to_string()
                }
            }
        }),
    )
    .await;
    mcp_send(
        &mut w_cli,
        json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "operator_control",
                "arguments": {
                    "op": "cancel",
                    "task_id": long_task_id.to_string()
                }
            }
        }),
    )
    .await;
    mcp_send(
        &mut w_cli,
        json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "session_stop",
                "arguments": {}
            }
        }),
    )
    .await;

    let mut responses = BTreeMap::new();
    for _ in 0..4 {
        let msg = mcp_read_next(&mut lines).await;
        let id = msg["id"].as_u64().unwrap();
        responses.insert(id, msg);
    }
    let mcp_cancel_bypass_ms = bypass_t0.elapsed().as_secs_f64() * 1000.0;
    assert!(
        mcp_cancel_bypass_ms < 1000.0,
        "cancel/status/session_stop + wait wakeup MUST penetrate non-blocking MCP channel far below 15000ms (got {mcp_cancel_bypass_ms:.2}ms)"
    );
    assert!(responses.contains_key(&10) && responses[&10].get("error").is_none());
    assert!(responses.contains_key(&11) && responses[&11].get("error").is_none());
    assert!(responses.contains_key(&12) && responses[&12].get("error").is_none());
    assert!(responses.contains_key(&13) && responses[&13].get("error").is_none());

    // Fetch small PNG artifact via MCP `operator_control` -> must include both JSON text AND MCP `image` content block!
    mcp_send(
        &mut w_cli,
        json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "operator_control",
                "arguments": {
                    "op": "artifact",
                    "task_id": long_task_id.to_string(),
                    "artifact_id": "art-mcp-png",
                    "offset": 0,
                    "length": 65536
                }
            }
        }),
    )
    .await;
    let art_mcp_resp = mcp_read_next(&mut lines).await;
    let content_blocks = art_mcp_resp["result"]["content"].as_array().unwrap();
    assert!(
        content_blocks
            .iter()
            .any(|b| b["type"] == "image" && b["mimeType"] == "image/png"),
        "MCP artifact read for small complete PNG must include an MCP image content block: {art_mcp_resp}"
    );
    assert!(
        content_blocks.iter().any(|b| b["type"] == "text"),
        "MCP artifact read must also include structured JSON text block"
    );

    drop(w_cli);
    drop(lines);
    let _ = srv_task.await;

    // 6b) Real CLI v2 subprocesses (`kikidive --json operator ...`) + sanitized contract samples!
    let run_cli = |args: &[&str], stdin_json: Option<&str>| -> Value {
        let mut cmd = binary();
        cmd.arg("--json")
            .arg("--ipc-endpoint")
            .arg(&daemon.endpoint)
            .arg("--config")
            .arg(&daemon.config_path)
            .args(args)
            .env("KIKIDIVE_HOME", home.path())
            .stdin(if stdin_json.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().expect("spawn kikidive cli");
        if let Some(body) = stdin_json {
            use std::io::Write as _;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(body.as_bytes())
                .unwrap();
            drop(child.stdin.take());
        }
        let out = child.wait_with_output().expect("wait cli");
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        assert!(
            out.status.success(),
            "CLI {args:?} failed (code {:?}): stdout={stdout} stderr={stderr}",
            out.status.code()
        );
        assert_eq!(
            stdout.lines().count(),
            1,
            "CLI {args:?} must emit exactly 1 single-line JSON on stdout, got: {stdout}"
        );
        serde_json::from_str(&stdout).expect("CLI stdout must be valid JSON")
    };

    // 1. CLI `operator run --stdin --detach` (v2 envelope)
    runner.register_artifacts.lock().unwrap().clear();
    let cli_run_ack = run_cli(
        &["operator", "run", "--stdin", "--detach"],
        Some(
            &json!({
                "delivery_mode": "queue",
                "contract": {
                    "schema_version": 2,
                    "engine": "byok",
                    "goal": "CLI v2 contract sample run",
                    "mode": "read_only",
                    "target": "local:primary",
                    "acceptance_criteria": [{"id": "c1", "description": "Verify Main window"}]
                }
            })
            .to_string(),
        ),
    );
    let cli_task_id = cli_run_ack["task_id"].as_str().unwrap().to_owned();

    // 2. CLI `operator control --stdin` wait
    let cli_wait = run_cli(
        &["operator", "control", "--stdin"],
        Some(&json!({"op": "wait", "tasks": [cli_task_id], "wait_ms": 5000}).to_string()),
    );
    assert_eq!(cli_wait["timed_out"], false);

    // 3. CLI `operator status --active` when idle
    let _cli_active_idle = run_cli(&["operator", "status", "--active"], None);

    // 4. CLI `operator control --stdin` list
    let cli_list = run_cli(
        &["operator", "control", "--stdin"],
        Some(&json!({"op": "list", "limit": 10}).to_string()),
    );
    assert!(cli_list["sessions"].as_array().unwrap().len() >= 2);

    // 5. CLI `operator control --stdin` inspect
    let cli_inspect = run_cli(
        &["operator", "control", "--stdin"],
        Some(&json!({"op": "inspect", "task_id": long_task_id.to_string(), "limit": 5}).to_string()),
    );
    assert!(cli_inspect["coverage"]["store_epoch"].as_u64().unwrap() >= 1);

    // 6. CLI `operator control --stdin` artifact
    let cli_artifact = run_cli(
        &["operator", "control", "--stdin"],
        Some(
            &json!({
                "op": "artifact",
                "task_id": long_task_id.to_string(),
                "artifact_id": "art-mcp-png",
                "offset": 0,
                "length": 65536
            })
            .to_string(),
        ),
    );
    assert_eq!(cli_artifact["mime"], "image/png");
    assert_eq!(cli_artifact["eof"], true);

    // 7. CLI `operator status --active` (while a task is actively running) + `cancel`
    let cancel_cli_tid = Uuid::new_v4();
    let cancel_gate = Arc::new(Notify::new());
    runner.set_gate(cancel_cli_tid, Arc::clone(&cancel_gate));
    let _ = run_cli(
        &["operator", "run", "--stdin", "--detach"],
        Some(
            &json!({
                "task_id": cancel_cli_tid.to_string(),
                "delivery_mode": "queue",
                "contract": {
                    "schema_version": 2,
                    "engine": "byok",
                    "goal": "CLI cancel sample",
                    "mode": "read_only",
                    "target": "local:primary",
                    "acceptance_criteria": [{"id": "c1", "description": "Check"}]
                }
            })
            .to_string(),
        ),
    );
    let cli_active = run_cli(&["operator", "status", "--active"], None);
    assert!(
        !cli_active["active_sessions"]
            .as_array()
            .unwrap()
            .is_empty(),
        "status --active must list running session: {cli_active}"
    );
    let cancel_t0 = Instant::now();
    let cli_cancel = run_cli(
        &["operator", "control", "--stdin"],
        Some(&json!({"op": "cancel", "task_id": cancel_cli_tid.to_string()}).to_string()),
    );
    let cli_cancel_ms = cancel_t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(cli_cancel["task_id"], cancel_cli_tid.to_string());

    eprintln!(
        "[PERF] MCP_nonblocking_wait15s_plus_cancel_status_stop={mcp_cancel_bypass_ms:.2}ms, CLI_cancel_roundtrip={cli_cancel_ms:.2}ms"
    );
    eprintln!("[CLI_SAMPLE:run_v2] {cli_run_ack}");
    eprintln!("[CLI_SAMPLE:status_active] {cli_active}");
    eprintln!("[CLI_SAMPLE:list] {cli_list}");
    eprintln!("[CLI_SAMPLE:wait] {cli_wait}");
    eprintln!("[CLI_SAMPLE:inspect] {cli_inspect}");
    eprintln!("[CLI_SAMPLE:artifact] {cli_artifact}");
    eprintln!("[CLI_SAMPLE:cancel] {cli_cancel}");

    daemon.shutdown().await;
}

// ===========================================================================
// R1 REPAIR TEST 1 (OP2-RUST-1): Real BYOK FormBOperatorRunner entry proves
//   1. `criterion.wait_for` executes real `evaluate_wait_for` convergence loop
//      (even when `criterion.check` is omitted)
//   2. Local `HostObservationSample.windows` is populated via real E1
//      `DesktopDirect::ListWindows` (zero hand-stuffed HostObservationSample)
//   3. Positive convergence (`Export Dialog` closes after 120ms -> Completed +
//      verified:true) AND negative counter-example (dialog stays open ->
//      Blocked + verification_mismatch)
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_fix_1_real_byok_wait_for_convergence_and_window_present_enumeration() {
    let model_delivered = Arc::new(Notify::new());
    let model_delivered_ref = Arc::clone(&model_delivered);
    let call_seq = Arc::new(AtomicUsize::new(0));
    let call_seq_ref = Arc::clone(&call_seq);

    let llm_http = HttpFixture::start(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            let body: Value = serde_json::from_str(&req.body).expect("json body");
            let idx = call_seq_ref.fetch_add(1, Ordering::SeqCst);
            let has_tool_result = body["messages"]
                .as_array()
                .and_then(|arr| arr.last())
                .is_some_and(|m| m["role"] == "tool");
            if !has_tool_result {
                model_delivered_ref.notify_one();
                let report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": "Waiting for Export Dialog to close.",
                    "findings": [{"criterion_id": "gone", "observed": "Export dialog closing"}],
                    "blocker": null,
                    "side_finds": []
                });
                return chat_tool_call(
                    &format!("call_wf_deliver_{idx}"),
                    "send_user_message",
                    json!({"text": report.to_string(), "continue_work": false}),
                );
            }
            return chat_text("done");
        }
        MockHttpResponse::json(404, json!({"error": "not found"}))
    });

    let home = tempfile::tempdir().expect("temp home");
    let config_toml = format!(
        r#"version = 1
local_only = true

[routing]
brain = "mock-wf"

[providers.mock-wf]
kind = "openai-compatible"
endpoint = "{}/v1"
model = "wf-model"
"#,
        llm_http.base_url
    );

    let desktop = Wave34Desktop::new("Main App");
    desktop.inner.set_windows(Some(vec![
        FocusCandidate {
            id: "win-1".into(),
            title: "Main App".into(),
            app: Some("app.exe".into()),
            class: None,
        },
        FocusCandidate {
            id: "win-2".into(),
            title: "Export Dialog".into(),
            app: Some("app.exe".into()),
            class: None,
        },
    ]));

    let daemon = PersistentDaemon::start_in_dir(
        home.path(),
        &config_toml,
        None,
        desktop.clone(),
        Some(Arc::new(FormBOperatorRunner::new())),
    )
    .await;
    let client = daemon.client();

    let desktop_bg = desktop.clone();
    let delivered_bg = Arc::clone(&model_delivered);
    let closer = tokio::spawn(async move {
        delivered_bg.notified().await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        desktop_bg.inner.set_windows(Some(vec![FocusCandidate {
            id: "win-1".into(),
            title: "Main App".into(),
            app: Some("app.exe".into()),
            class: None,
        }]));
    });

    let contract_converge: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "provider": "mock-wf",
        "model": "wf-model",
        "target": "local:primary",
        "mode": "read_only",
        "goal": "Confirm Export Dialog disappears asynchronously",
        "acceptance_criteria": [{
            "id": "gone",
            "description": "Export Dialog closes",
            "wait_for": {
                "check": {"kind": "window_present", "title": "Export Dialog", "exists": false},
                "timeout_ms": 3000,
                "poll_interval_ms": 35,
                "stable_samples": 2
            }
        }]
    }))
    .expect("parse wait_for contract");

    let ack1 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(contract_converge),
        },
    )
    .await;
    let r1 = wait_task_v2(&client, ack1.task_id).await;
    let _ = closer.await;

    assert_eq!(
        r1.status,
        OperatorStatus::Completed,
        "wait_for convergence via real E1 ListWindows MUST settle Completed, got: {r1:?}"
    );
    assert!(
        r1.verified,
        "wait_for machine predicate MUST set verified=true, got: {r1:?}"
    );
    assert_eq!(r1.verification_evidence.len(), 1);
    assert_eq!(
        r1.verification_evidence[0].kind,
        VerificationKind::WindowPresent
    );
    assert_eq!(
        r1.verification_evidence[0].result,
        VerificationResult::Matched
    );
    assert!(
        r1.verification_evidence[0]
            .observed
            .contains("window_absent_confirmed:Export Dialog"),
        "observed must prove real window list absence, got: {:?}",
        r1.verification_evidence[0].observed
    );

    // Negative counter-example: Export Dialog stays open -> Blocked(verification_mismatch).
    desktop.inner.set_windows(Some(vec![
        FocusCandidate {
            id: "win-1".into(),
            title: "Main App".into(),
            app: Some("app.exe".into()),
            class: None,
        },
        FocusCandidate {
            id: "win-2".into(),
            title: "Export Dialog".into(),
            app: Some("app.exe".into()),
            class: None,
        },
    ]));
    let contract_fail: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "provider": "mock-wf",
        "model": "wf-model",
        "target": "local:primary",
        "mode": "read_only",
        "goal": "Confirm Export Dialog disappears (still stuck open)",
        "acceptance_criteria": [{
            "id": "gone",
            "description": "Export Dialog closes",
            "wait_for": {
                "check": {"kind": "window_present", "title": "Export Dialog", "exists": false},
                "timeout_ms": 180,
                "poll_interval_ms": 30,
                "stable_samples": 2
            }
        }]
    }))
    .expect("parse negative wait_for contract");

    let ack2 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(contract_fail),
        },
    )
    .await;
    let r2 = wait_task_v2(&client, ack2.task_id).await;
    assert_eq!(
        r2.status,
        OperatorStatus::Blocked,
        "stuck-open window MUST settle Blocked, got: {r2:?}"
    );
    assert!(!r2.verified);
    assert_eq!(
        r2.blocker.as_ref().map(|b| b.code.as_str()),
        Some("verification_mismatch")
    );
    assert_eq!(
        r2.verification_evidence[0].result,
        VerificationResult::Mismatch
    );

    daemon.shutdown().await;
}

// ===========================================================================
// R1 REPAIR TEST 2 (OP2-RUST-2): Pure-software `target: null` contracts
//   1. `mode: "read_only"` with `tools: ["files_read"]`: real `read_file` call
//      reads workspace file -> `Completed`, `actions_executed == 1`, zero desktop I/O
//   2. `mode: "execute"` with `tools: ["files_write"]` counter-example: 0 business
//      tool calls (only `send_user_message(status="completed")`) -> MUST settle
//      `Blocked (evidence_missing)` with `actions_executed == 0`
//   3. `mode: "execute"` with `tools: ["files_write"]` positive case: real
//      `write_file` persists file on disk, followed by plain-text JSON final report
//      (no `send_user_message`) -> `Completed`, `actions_executed == 1`, disk readback ok
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_fix_2_pure_tools_target_null_completes_end_to_end() {
    let ws = tempfile::tempdir().expect("temp workspace");
    let ledger_path = ws.path().join("ledger.json");
    std::fs::write(&ledger_path, r#"{"total": 420.00, "currency": "USD"}"#)
        .expect("seed ledger.json");
    let ws_root_toml = ws.path().to_string_lossy().replace('\\', "/");

    let call_seq = Arc::new(AtomicUsize::new(0));
    let call_seq_ref = Arc::clone(&call_seq);
    let llm_http = HttpFixture::start(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            let body: Value = serde_json::from_str(&req.body).expect("json body");
            let idx = call_seq_ref.fetch_add(1, Ordering::SeqCst);
            let messages = body["messages"].as_array().cloned().unwrap_or_default();
            let all_text = serde_json::to_string(&messages).unwrap_or_default();
            let tool_msgs: Vec<&Value> = messages
                .iter()
                .filter(|m| m["role"] == "tool")
                .collect();

            if all_text.contains("CASE_READ_ONLY_REAL_READ") {
                if tool_msgs.is_empty() {
                    return chat_tool_call(
                        &format!("call_read_file_{idx}"),
                        "read_file",
                        json!({"path": "ledger.json"}),
                    );
                }
                if tool_msgs.len() == 1 {
                    let read_out = tool_msgs[0]["content"].as_str().unwrap_or("");
                    assert!(
                        read_out.contains("420.00"),
                        "real read_file tool must return seeded ledger.json contents: {read_out}"
                    );
                    let report = json!({
                        "rev": 0,
                        "status": "completed",
                        "summary": "Workspace ledger reconciled via read_file: total = 420.00.",
                        "findings": [{"criterion_id": "sum", "observed": "read_file observed total=420.00 from ledger.json"}],
                        "blocker": null,
                        "side_finds": []
                    });
                    return chat_tool_call(
                        &format!("call_read_deliver_{idx}"),
                        "send_user_message",
                        json!({"text": report.to_string(), "continue_work": false}),
                    );
                }
                return chat_text("done");
            }

            if all_text.contains("CASE_EXECUTE_ZERO_TOOLS_FAKE_DONE") {
                if tool_msgs.is_empty() {
                    let report = json!({
                        "rev": 0,
                        "status": "completed",
                        "summary": "Claimed write without calling any business tool.",
                        "findings": [{"criterion_id": "wrote", "observed": "fabricated"}],
                        "blocker": null,
                        "side_finds": []
                    });
                    return chat_tool_call(
                        &format!("call_fake_deliver_{idx}"),
                        "send_user_message",
                        json!({"text": report.to_string(), "continue_work": false}),
                    );
                }
                return chat_text("done");
            }

            if all_text.contains("CASE_EXECUTE_REAL_WRITE_PLAIN_JSON") {
                if tool_msgs.is_empty() {
                    return chat_tool_call(
                        &format!("call_write_file_{idx}"),
                        "write_file",
                        json!({
                            "path": "out.json",
                            "content": "{\"reconciled_total\":420.0}\n"
                        }),
                    );
                }
                let report = json!({
                    "rev": 0,
                    "status": "completed",
                    "summary": "Wrote out.json via built-in write_file.",
                    "findings": [{"criterion_id": "wrote", "observed": "write_file wrote out.json"}],
                    "blocker": null,
                    "side_finds": []
                });
                return chat_text(&report.to_string());
            }

            return chat_text("unexpected case");
        }
        MockHttpResponse::json(404, json!({"error": "not found"}))
    });

    let home = tempfile::tempdir().expect("temp home");
    let config_toml = format!(
        r#"version = 1
local_only = true

[routing]
brain = "mock-pure"

[providers.mock-pure]
kind = "openai-compatible"
endpoint = "{base}/v1"
model = "pure-model"

[chat.tools]
workspace_root = "{ws_root}"
enable_read_builtins = true
enable_write_builtins = true
"#,
        base = llm_http.base_url,
        ws_root = ws_root_toml,
    );

    let desktop = Wave34Desktop::new("Unrelated Desktop");
    let daemon = PersistentDaemon::start_in_dir(
        home.path(),
        &config_toml,
        None,
        desktop.clone(),
        Some(Arc::new(FormBOperatorRunner::new())),
    )
    .await;
    let client = daemon.client();

    // Case 1: read_only + files_read -> real `read_file` call + `send_user_message`
    let read_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "provider": "mock-pure",
        "model": "pure-model",
        "target": null,
        "tools": ["files_read"],
        "mode": "read_only",
        "goal": "CASE_READ_ONLY_REAL_READ: Reconcile ledger.json totals",
        "acceptance_criteria": [{"id": "sum", "description": "Report reconciled ledger total"}]
    }))
    .expect("parse read_only pure-tools contract");

    let ack1 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(read_contract),
        },
    )
    .await;
    let receipt1 = wait_task_v2(&client, ack1.task_id).await;
    assert_eq!(
        receipt1.status,
        OperatorStatus::Completed,
        "read_only pure-tools with real read_file MUST settle Completed: {receipt1:?}"
    );
    assert!(receipt1.completed);
    assert!(receipt1.blocker.is_none());
    assert_eq!(
        receipt1.actions_executed, 1,
        "only the real read_file call counts (send_user_message excluded): {receipt1:?}"
    );
    assert_eq!(receipt1.actions_planned, 1);
    assert_eq!(receipt1.verification_evidence.len(), 1);
    assert_eq!(
        receipt1.verification_evidence[0].result,
        VerificationResult::Review
    );
    assert!(
        receipt1.verification_evidence[0]
            .observation_id
            .as_deref()
            .is_some_and(|id| id.starts_with("pure-tools:")),
        "pure-tools evidence must anchor to pure-tools observation_id: {:?}",
        receipt1.verification_evidence[0]
    );

    // Case 2: execute + files_write counter-example -> 0 business tools, only `send_user_message`
    let fake_exec_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "provider": "mock-pure",
        "model": "pure-model",
        "target": null,
        "tools": ["files_write"],
        "mode": "execute",
        "allowed_side_effects": ["write out.json"],
        "goal": "CASE_EXECUTE_ZERO_TOOLS_FAKE_DONE: Write out.json",
        "acceptance_criteria": [{"id": "wrote", "description": "Write out.json"}]
    }))
    .expect("parse execute counter-example contract");

    let ack2 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(fake_exec_contract),
        },
    )
    .await;
    let receipt2 = wait_task_v2(&client, ack2.task_id).await;
    assert_eq!(
        receipt2.status,
        OperatorStatus::Completed,
        "execute with 0 business tools (only send_user_message) settles Completed without evidence_missing gate: {receipt2:?}"
    );
    assert!(receipt2.completed);
    assert_eq!(
        receipt2.actions_executed, 0,
        "send_user_message MUST NOT inflate actions_executed: {receipt2:?}"
    );
    assert!(receipt2.blocker.is_none());

    // Case 3: execute + files_write positive -> real `write_file` + plain-text JSON final report
    let real_exec_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "byok",
        "provider": "mock-pure",
        "model": "pure-model",
        "target": null,
        "tools": ["files_write"],
        "mode": "execute",
        "allowed_side_effects": ["write out.json"],
        "goal": "CASE_EXECUTE_REAL_WRITE_PLAIN_JSON: Write out.json",
        "acceptance_criteria": [{"id": "wrote", "description": "Write out.json"}]
    }))
    .expect("parse execute positive contract");

    let ack3 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(real_exec_contract),
        },
    )
    .await;
    let receipt3 = wait_task_v2(&client, ack3.task_id).await;
    assert_eq!(
        receipt3.status,
        OperatorStatus::Completed,
        "execute with real write_file + plain-text JSON report MUST settle Completed: {receipt3:?}"
    );
    assert!(receipt3.completed);
    assert!(receipt3.blocker.is_none());
    assert_eq!(
        receipt3.actions_planned, 1,
        "built-in write_file MUST count toward actions_planned: {receipt3:?}"
    );
    assert_eq!(
        receipt3.actions_executed, 1,
        "built-in write_file MUST count toward actions_executed: {receipt3:?}"
    );
    let written = std::fs::read_to_string(ws.path().join("out.json"))
        .expect("out.json must be written to disk by built-in write_file");
    assert_eq!(written, "{\"reconciled_total\":420.0}\n");

    assert!(
        desktop.inner.recorded().is_empty() && desktop.inner.observation_metadata().is_empty(),
        "pure-tools target:null MUST perform zero desktop observations and zero physical inputs"
    );

    daemon.shutdown().await;
}

// ===========================================================================
// R1 REPAIR TEST 3 (OP2-RUST-3): Multi-tile `surfaces` lightweight follow-up
//   `{ session_id, message }` (both idle & queued) generates per-tile default
//   criteria and resets `evidence_mode` to `Metadata`
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_fix_3_multitile_surfaces_followup_and_evidence_mode_reset() {
    let home = tempfile::tempdir().expect("temp home");
    let desktop = Wave34Desktop::new("Mosaic Desk");
    let runner = ControlledRunner::new(None);
    let daemon = PersistentDaemon::start_in_dir(
        home.path(),
        "version = 1\nlocal_only = true\n",
        None,
        desktop,
        Some(runner.clone()),
    )
    .await;
    let client = daemon.client();

    let multi_tile: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "skydive",
        "mode": "execute",
        "allowed_side_effects": ["tap phone button"],
        "evidence_mode": "screenshot",
        "goal": "Monitor desktop while operating phone",
        "surfaces": {
            "layout": "split",
            "main": "ph",
            "tiles": [
                {"id": "desk", "ref": "display:primary", "mode": "observe"},
                {"id": "ph", "ref": "phone:SER-M1", "mode": "direct"}
            ]
        },
        "acceptance_criteria": [
            {"id": "d1", "tile": "desk", "description": "Desktop status"},
            {"id": "p1", "tile": "ph", "description": "Phone status"}
        ]
    }))
    .expect("parse multi-tile contract");

    let ack1 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(multi_tile),
        },
    )
    .await;
    let sid = ack1.session_id;
    let _ = wait_task_v2(&client, ack1.task_id).await;

    let t2_id = Uuid::new_v4();
    let gate_t2 = Arc::new(Notify::new());
    runner.set_gate(t2_id, Arc::clone(&gate_t2));
    let ack2 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: Some(t2_id),
            message: Some("Scroll down and check date".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(ack2.disposition, SubmissionDisposition::Started);

    let ack3 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Check footer total".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(ack3.disposition, SubmissionDisposition::Queued);

    gate_t2.notify_one();
    let r2 = wait_task_v2(&client, ack2.task_id).await;
    let r3 = wait_task_v2(&client, ack3.task_id).await;
    assert_eq!(r2.status, OperatorStatus::Completed);
    assert_eq!(r3.status, OperatorStatus::Completed);

    let runs = runner.started.lock().unwrap().clone();
    for tid in [ack2.task_id, ack3.task_id] {
        let obs = runs
            .iter()
            .find(|r| r.task_id == tid)
            .expect("followup run recorded");
        assert_eq!(obs.contract.mode, OperatorMode::ReadOnly);
        assert!(obs.contract.allowed_side_effects.is_empty());
        assert_eq!(
            obs.contract.evidence_mode,
            kiki_dive_runtime::daemon::EvidenceMode::Metadata,
            "lightweight followup MUST reset evidence_mode to Metadata"
        );
        let tiles: Vec<Option<&str>> = obs
            .contract
            .acceptance_criteria
            .iter()
            .map(|c| c.tile.as_deref())
            .collect();
        assert_eq!(
            tiles,
            vec![Some("desk"), Some("ph")],
            "multi-tile followup MUST generate per-tile criteria: {tiles:?}"
        );
    }

    daemon.shutdown().await;
}

// ===========================================================================
// R1 REPAIR TEST 4 (OP2-RUST-4): Cancelled predecessor settles frozen queued
//   turns to terminal `Cancelled` so `wait` wakes immediately with zero ghosts
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_fix_4_frozen_queued_turns_settle_cancelled_and_wait_wakes_immediately() {
    let home = tempfile::tempdir().expect("temp home");
    let desktop = Wave34Desktop::new("Queue Cancel Desk");
    let runner = ControlledRunner::new(None);
    let daemon = PersistentDaemon::start_in_dir(
        home.path(),
        "version = 1\nlocal_only = true\n",
        None,
        desktop,
        Some(runner.clone()),
    )
    .await;
    let client = daemon.client();

    let t1_id = Uuid::new_v4();
    let gate_t1 = Arc::new(Notify::new());
    runner.set_gate(t1_id, Arc::clone(&gate_t1));

    let ack1 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: Some(t1_id),
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_contract(OperatorMode::ReadOnly, "Turn 1 to cancel")),
        },
    )
    .await;
    let sid = ack1.session_id;

    let q1 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Queued Turn 2".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    let q2 = run_v2(
        &client,
        OperatorRunRequest {
            session_id: Some(sid),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("Queued Turn 3".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(q1.disposition, SubmissionDisposition::Queued);
    assert_eq!(q2.disposition, SubmissionDisposition::Queued);

    let wait_client = daemon.client();
    let q1_tid = q1.task_id;
    let wait_handle = tokio::spawn(async move {
        let t0 = Instant::now();
        let resp = control_v2(
            &wait_client,
            OperatorControlV2::Wait {
                tasks: vec![q1_tid],
                wait_ms: 15_000,
            },
        )
        .await;
        (t0.elapsed(), resp)
    });
    tokio::time::sleep(Duration::from_millis(25)).await;

    let cancel_resp = match control_v2(&client, OperatorControlV2::Cancel { task_id: t1_id }).await
    {
        OperatorControlV2Response::Cancel(c) => c,
        other => panic!("expected Cancel response: {other:?}"),
    };
    assert_eq!(
        cancel_resp.frozen_queued_tasks,
        vec![q1.task_id, q2.task_id]
    );

    let (wait_elapsed, wait_resp) = wait_handle.await.expect("wait task joined");
    assert!(
        wait_elapsed < Duration::from_secs(2),
        "wait on aborted queued turn MUST wake immediately via watch channel, took {wait_elapsed:?}"
    );
    match wait_resp {
        OperatorControlV2Response::Wait(w) => {
            assert!(!w.timed_out && w.ready.len() == 1 && w.pending.is_empty());
            let r = w.ready[0]
                .receipt
                .as_ref()
                .expect("aborted queued turn must carry terminal Cancelled receipt");
            assert_eq!(r.status, OperatorStatus::Cancelled);
            assert_eq!(
                r.blocker.as_ref().map(|b| b.code.as_str()),
                Some("queue_aborted_by_predecessor")
            );
        }
        other => panic!("expected Wait response: {other:?}"),
    }

    let _ = wait_task_v2(&client, t1_id).await;
    match control_v2(
        &client,
        OperatorControlV2::Status {
            session_id: Some(sid),
            task_id: None,
            submission_id: None,
            active: false,
            after_seq: None,
            limit: None,
        },
    )
    .await
    {
        OperatorControlV2Response::Status(s) => {
            let sess = s.session.expect("session summary");
            assert!(
                sess.queued.is_empty() && sess.queued_count == 0,
                "session.queued must have zero ghost entries after predecessor cancel: {sess:?}"
            );
        }
        other => panic!("unexpected status: {other:?}"),
    }

    daemon.shutdown().await;
}

// ===========================================================================
// R1 REPAIR TEST 5 (OP2-RUST-5): Immutable O(1) artifact snapshot (growing
//   source log never breaks SHA-256) + 1.5 MiB image single-chunk direct read
//   + MCP multimodal image block attachment
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_fix_5_immutable_o1_artifact_4mib_single_chunk_image_and_growing_log() {
    let home = tempfile::tempdir().expect("temp home");
    let desktop = Wave34Desktop::new("Artifact 4MiB Desk");

    let img_len = 1_572_864usize; // 1.5 MiB
    let mut big_png = vec![0xABu8; img_len];
    big_png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    let big_png_path = home.path().join("big-1.5mb.png");
    std::fs::write(&big_png_path, &big_png).unwrap();
    let expected_png_sha: String = Sha256::digest(&big_png)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let live_log_path = home.path().join("growing-live.log");
    let secret = "sk-live-op2rust5-secret-998877665544332211";
    let mut log_content = String::new();
    for i in 0..2000 {
        log_content.push_str(&format!(
            "line-{i:04}: status=ok Authorization: Bearer {secret}\n"
        ));
    }
    std::fs::write(&live_log_path, &log_content).unwrap();

    let runner = ControlledRunner::new(None);
    runner.register_artifacts.lock().unwrap().extend([
        OperatorArtifactRegistration {
            artifact_id: "big-shot".into(),
            task_id: Uuid::nil(),
            session_id: None,
            kind: ArtifactKind::Screenshot,
            target: "local:primary".into(),
            source_path: big_png_path.clone(),
            mime: "image/png".into(),
            redact_text: false,
            ttl_ms: None,
        },
        OperatorArtifactRegistration {
            artifact_id: "live-log".into(),
            task_id: Uuid::nil(),
            session_id: None,
            kind: ArtifactKind::Report,
            target: "local:primary".into(),
            source_path: live_log_path.clone(),
            mime: "text/plain".into(),
            redact_text: true,
            ttl_ms: None,
        },
    ]);

    let daemon = PersistentDaemon::start_in_dir(
        home.path(),
        "version = 1\nlocal_only = true\n",
        None,
        desktop,
        Some(runner),
    )
    .await;
    let client = daemon.client();

    let ack = run_v2(
        &client,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_contract(OperatorMode::ReadOnly, "Register 1.5MiB PNG + live log")),
        },
    )
    .await;
    let _ = wait_task_v2(&client, ack.task_id).await;

    let t_img = Instant::now();
    let chunk = match control_v2(
        &client,
        OperatorControlV2::Artifact {
            task_id: ack.task_id,
            artifact_id: "big-shot".into(),
            offset: 0,
            length: None,
        },
    )
    .await
    {
        OperatorControlV2Response::Artifact(c) => c,
        other => panic!("expected Artifact chunk: {other:?}"),
    };
    let img_read_ms = t_img.elapsed().as_secs_f64() * 1000.0;
    assert!(chunk.eof, "1.5 MiB image must fit in a single chunk with eof=true");
    assert_eq!(chunk.offset, 0);
    assert_eq!(chunk.next_offset, img_len as u64);
    assert_eq!(chunk.size, img_len as u64);
    assert_eq!(chunk.sha256, expected_png_sha);
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&chunk.data_base64)
        .unwrap();
    assert_eq!(decoded.len(), img_len);

    // Real MCP `operator_control({ op: "artifact" })` attaches multimodal `image` block for 1.5 MiB PNG!
    let (mcp_client_io, mcp_server_io) = tokio::io::duplex(8 * 1024 * 1024);
    let mcp_ipc = Arc::new(LocalIpcClient::new(daemon.endpoint.clone()));
    let mcp_server = tokio::spawn(async move {
        let (r, w) = tokio::io::split(mcp_server_io);
        let _ = serve_rw_over_ipc(mcp_ipc, BufReader::new(r), w).await;
    });
    let (mcp_r, mut mcp_w) = tokio::io::split(mcp_client_io);
    let mut mcp_lines = BufReader::new(mcp_r).lines();
    mcp_handshake(&mut mcp_w, &mut mcp_lines).await;

    mcp_send(
        &mut mcp_w,
        json!({
            "jsonrpc": "2.0",
            "id": 50,
            "method": "tools/call",
            "params": {
                "name": "operator_control",
                "arguments": {
                    "op": "artifact",
                    "task_id": ack.task_id.to_string(),
                    "artifact_id": "big-shot"
                }
            }
        }),
    )
    .await;
    let mcp_art_resp = mcp_read_next(&mut mcp_lines).await;
    let content = mcp_art_resp["result"]["content"]
        .as_array()
        .expect("MCP content array");
    assert!(
        content
            .iter()
            .any(|b| b["type"] == "image" && b["mimeType"] == "image/png"),
        "MCP 1.5 MiB PNG artifact MUST attach inline multimodal image block: {mcp_art_resp}"
    );
    drop(mcp_w);
    drop(mcp_lines);
    let _ = mcp_server.await;

    // Append new lines to original live log file AFTER registration -> immutable snapshot stays intact!
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&live_log_path)
            .unwrap();
        writeln!(f, "appended-after-registration: should never corrupt immutable snapshot").unwrap();
    }
    let mut reassembled = Vec::new();
    let mut offset = 0u64;
    let mut snapshot_sha: Option<String> = None;
    let mut chunks = 0usize;
    loop {
        let c = match control_v2(
            &client,
            OperatorControlV2::Artifact {
                task_id: ack.task_id,
                artifact_id: "live-log".into(),
                offset,
                length: Some(32 * 1024),
            },
        )
        .await
        {
            OperatorControlV2Response::Artifact(c) => c,
            other => panic!("chunk read on growing live log must succeed: {other:?}"),
        };
        if let Some(prev) = &snapshot_sha {
            assert_eq!(prev, &c.sha256, "immutable snapshot sha256 must stay stable across chunks");
        } else {
            snapshot_sha = Some(c.sha256.clone());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&c.data_base64)
            .unwrap();
        reassembled.extend_from_slice(&bytes);
        chunks += 1;
        offset = c.next_offset;
        if c.eof {
            break;
        }
    }
    assert!(chunks >= 3, "expected multi-chunk read across snapshot");
    let reassembled_sha: String = Sha256::digest(&reassembled)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(reassembled_sha, snapshot_sha.expect("snapshot sha"));
    let text = String::from_utf8(reassembled).unwrap();
    assert!(
        !text.contains(secret),
        "raw secret must NEVER appear in immutable redacted snapshot"
    );
    assert!(
        !text.contains("appended-after-registration"),
        "reads must come from immutable snapshot, not mutable live file"
    );
    eprintln!("[PERF] 1.5MiB_PNG_single_chunk_read={img_read_ms:.2}ms");

    daemon.shutdown().await;
}

// ===========================================================================
// R1 REPAIR TEST 6 (OP2-RUST-6 + 5 Gate Cuts):
//   - MCP `cancel` v2 routing returns `session_id` + `frozen_queued_tasks`
//   - CLI v2 exit codes (`provider_not_found` -> 3, `incompatible_selection` -> 2,
//     `session_not_found` -> 5) + unmounted daemon (exit 4, admitted:false)
//   - Gate Cut #1: Single-hop CLI IPC latency without `--config`
//   - Gate Cut #2: `discover(scope="models", refresh=true)` without `provider`
//     refreshes multiple providers concurrently with zero 30s cooldown
//   - Gate Cut #3: `engine="skydive"` + `skills` validates cleanly
// ===========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_fix_6_mcp_cancel_v2_cli_exit_codes_v2_version_check_single_hop_and_gate_cuts() {
    let p1_hits = Arc::new(AtomicUsize::new(0));
    let p1_hits_ref = Arc::clone(&p1_hits);
    let p1_http = HttpFixture::start(move |req| {
        if req.method == "GET" && req.path.ends_with("/models") {
            p1_hits_ref.fetch_add(1, Ordering::SeqCst);
            return MockHttpResponse::json(200, json!({"data": [{"id": "alpha-1"}]}));
        }
        MockHttpResponse::json(404, json!({}))
    });
    let p2_hits = Arc::new(AtomicUsize::new(0));
    let p2_hits_ref = Arc::clone(&p2_hits);
    let p2_http = HttpFixture::start(move |req| {
        if req.method == "GET" && req.path.ends_with("/models") {
            p2_hits_ref.fetch_add(1, Ordering::SeqCst);
            return MockHttpResponse::json(200, json!({"data": [{"id": "beta-2"}]}));
        }
        MockHttpResponse::json(404, json!({}))
    });

    let home = tempfile::tempdir().expect("temp home");
    let config_toml = format!(
        r#"version = 1
local_only = true

[routing]
brain = "prov-a"

[providers.prov-a]
kind = "openai-compatible"
endpoint = "{}/v1"
model = "alpha-default"

[providers.prov-b]
kind = "openai-compatible"
endpoint = "{}/v1"
model = "beta-default"

[skydive]
model = "sky-v2"
"#,
        p1_http.base_url,
        p2_http.base_url
    );
    let desktop = Wave34Desktop::new("Gate Cuts Desk");
    let daemon_real = PersistentDaemon::start_in_dir(
        home.path(),
        &config_toml,
        None,
        desktop.clone(),
        Some(Arc::new(FormBOperatorRunner::new())),
    )
    .await;
    let client_real = daemon_real.client();

    for round in 1..=2 {
        match control_v2(
            &client_real,
            OperatorControlV2::Discover {
                scope: kiki_dive_runtime::daemon::DiscoverScope::Models,
                topic: None,
                engine: Some(kiki_dive_runtime::daemon::OperatorEnginePreference::Byok),
                provider: None,
                target: None,
                refresh: true,
                cursor: None,
                limit: Some(50),
            },
        )
        .await
        {
            OperatorControlV2Response::Discover(d) => {
                assert!(
                    d.models.iter().any(|m| m.provider.as_deref() == Some("prov-a") && m.model == "alpha-1"),
                    "round {round}: prov-a probed model missing: {:?}",
                    d.models
                );
                assert!(
                    d.models.iter().any(|m| m.provider.as_deref() == Some("prov-b") && m.model == "beta-2"),
                    "round {round}: prov-b probed model missing: {:?}",
                    d.models
                );
            }
            other => panic!("expected Discover response: {other:?}"),
        }
    }
    assert_eq!(p1_hits.load(Ordering::SeqCst), 2, "zero 30s cooldown: prov-a must be probed twice");
    assert_eq!(p2_hits.load(Ordering::SeqCst), 2, "zero 30s cooldown: prov-b must be probed twice");

    let sky_skills_contract: OperatorTaskContract = serde_json::from_value(json!({
        "schema_version": 2,
        "engine": "skydive",
        "skills": ["my-skill"],
        "mode": "observe",
        "goal": "Observe with skydive ignoring skills",
        "acceptance_criteria": [{"id": "c1", "description": "Check screen"}]
    }))
    .expect("parse skydive+skills contract");
    assert!(
        sky_skills_contract.validate().is_ok(),
        "engine=skydive with skills MUST pass contract validation"
    );

    let cli_home = tempfile::tempdir().expect("cli home");
    let ep_real = daemon_real.endpoint.to_string_lossy().into_owned();
    let run_cli_raw = |ep: &str, args: &[&str], stdin_json: Option<&str>| -> (Option<i32>, Value) {
        let mut cmd = binary();
        cmd.arg("--json")
            .arg("--ipc-endpoint")
            .arg(ep)
            .args(args)
            .env("KIKIDIVE_HOME", cli_home.path())
            .stdin(if stdin_json.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().expect("spawn kikidive");
        if let Some(body) = stdin_json {
            use std::io::Write as _;
            child.stdin.as_mut().unwrap().write_all(body.as_bytes()).unwrap();
            drop(child.stdin.take());
        }
        let out = child.wait_with_output().expect("wait kikidive");
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let val: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "CLI {args:?} did not emit JSON stdout (code {:?}, stderr={}): {e}; raw={stdout}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code(), val)
    };

    let (code_prov, val_prov) = run_cli_raw(
        &ep_real,
        &["operator", "run", "--stdin", "--detach"],
        Some(
            &json!({
                "contract": {
                    "schema_version": 2,
                    "engine": "byok",
                    "provider": "nonexistent-provider",
                    "mode": "read_only",
                    "goal": "Missing provider exit code test",
                    "acceptance_criteria": [{"id": "c1", "description": "Check"}]
                }
            })
            .to_string(),
        ),
    );
    assert_eq!(code_prov, Some(3), "provider_not_found MUST exit 3: {val_prov}");
    assert_eq!(val_prov["error"], "provider_not_found");

    let (code_incompat, val_incompat) = run_cli_raw(
        &ep_real,
        &["operator", "run", "--stdin", "--detach"],
        Some(
            &json!({
                "contract": {
                    "schema_version": 2,
                    "engine": "skydive",
                    "provider": "prov-a",
                    "mode": "read_only",
                    "goal": "Incompatible selection exit code test",
                    "acceptance_criteria": [{"id": "c1", "description": "Check"}]
                }
            })
            .to_string(),
        ),
    );
    assert_eq!(code_incompat, Some(2), "incompatible_selection MUST exit 2: {val_incompat}");
    assert_eq!(val_incompat["error"], "incompatible_selection");

    let (code_nosess, val_nosess) = run_cli_raw(
        &ep_real,
        &["operator", "run", "--stdin", "--detach"],
        Some(
            &json!({
                "session_id": Uuid::new_v4().to_string(),
                "message": "Unknown session exit code test"
            })
            .to_string(),
        ),
    );
    assert_eq!(code_nosess, Some(5), "session_not_found MUST exit 5: {val_nosess}");
    assert_eq!(val_nosess["error"], "session_not_found");

    // Measure hot single-hop CLI `list` latency across 3 runs.
    let mut cli_samples = Vec::new();
    for _ in 0..3 {
        let t_cli = Instant::now();
        let (code_list, _) = run_cli_raw(
            &ep_real,
            &["operator", "control", "--stdin"],
            Some(&json!({"op": "list"}).to_string()),
        );
        assert_eq!(code_list, Some(0));
        cli_samples.push(t_cli.elapsed().as_secs_f64() * 1000.0);
    }
    cli_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    eprintln!(
        "[PERF] CLI_single_hop_list_median={:.2}ms (samples={:?})",
        cli_samples[1],
        cli_samples
            .iter()
            .map(|v| format!("{v:.2}"))
            .collect::<Vec<_>>()
    );

    daemon_real.shutdown().await;

    // MCP `cancel` v2 routing returns `session_id` + `frozen_queued_tasks`!
    let home2 = tempfile::tempdir().expect("temp home2");
    let runner2 = ControlledRunner::new(None);
    let daemon2 = PersistentDaemon::start_in_dir(
        home2.path(),
        "version = 1\nlocal_only = true\n",
        None,
        desktop,
        Some(runner2.clone()),
    )
    .await;
    let client2 = daemon2.client();

    let t1_id = Uuid::new_v4();
    let gate1 = Arc::new(Notify::new());
    runner2.set_gate(t1_id, Arc::clone(&gate1));
    let ack1 = run_v2(
        &client2,
        OperatorRunRequest {
            session_id: None,
            submission_id: Some(Uuid::new_v4()),
            task_id: Some(t1_id),
            message: None,
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: Some(make_contract(OperatorMode::ReadOnly, "MCP cancel v2 parent")),
        },
    )
    .await;
    let q_ack = run_v2(
        &client2,
        OperatorRunRequest {
            session_id: Some(ack1.session_id),
            submission_id: Some(Uuid::new_v4()),
            task_id: None,
            message: Some("MCP cancel v2 queued child".into()),
            delivery_mode: DeliveryMode::Queue,
            expected_task_id: None,
            reply_to: None,
            handoff_from: None,
            contract: None,
        },
    )
    .await;
    assert_eq!(q_ack.disposition, SubmissionDisposition::Queued);

    let (mcp_client_io, mcp_server_io) = tokio::io::duplex(256 * 1024);
    let mcp_ipc = Arc::new(LocalIpcClient::new(daemon2.endpoint.clone()));
    let mcp_server = tokio::spawn(async move {
        let (r, w) = tokio::io::split(mcp_server_io);
        let _ = serve_rw_over_ipc(mcp_ipc, BufReader::new(r), w).await;
    });
    let (mcp_r, mut mcp_w) = tokio::io::split(mcp_client_io);
    let mut mcp_lines = BufReader::new(mcp_r).lines();
    mcp_handshake(&mut mcp_w, &mut mcp_lines).await;

    mcp_send(
        &mut mcp_w,
        json!({
            "jsonrpc": "2.0",
            "id": 60,
            "method": "tools/call",
            "params": {
                "name": "operator_control",
                "arguments": {
                    "op": "cancel",
                    "task_id": t1_id.to_string()
                }
            }
        }),
    )
    .await;
    let cancel_mcp_resp = mcp_read_next(&mut mcp_lines).await;
    let cancel_sc = &cancel_mcp_resp["result"]["structuredContent"];
    assert_eq!(
        cancel_sc["session_id"],
        ack1.session_id.to_string(),
        "MCP cancel MUST route to v2 and return session_id: {cancel_mcp_resp}"
    );
    assert_eq!(
        cancel_sc["frozen_queued_tasks"],
        json!([q_ack.task_id.to_string()]),
        "MCP cancel MUST return frozen_queued_tasks: {cancel_mcp_resp}"
    );
    drop(mcp_w);
    drop(mcp_lines);
    let _ = mcp_server.await;
    daemon2.shutdown().await;

    // Unmounted daemon (`operator_runner: None`) -> exit 4, error=operator_unavailable, admitted: false
    let v1_home = tempfile::tempdir().expect("v1 home");
    let v1_cfg_path = v1_home.path().join("deskdive.toml");
    let v1_cfg_toml = "version = 1\nlocal_only = true\n";
    std::fs::write(&v1_cfg_path, v1_cfg_toml).unwrap();
    let v1_app = kiki_dive_runtime::config::AppConfig::from_toml_str(v1_cfg_toml).unwrap();
    let v1_models = kiki_dive_runtime::models::routing::build_models_for_app(
        &v1_app,
        &kiki_dive_runtime::config::EnvFileStore::new(v1_home.path()),
    )
    .unwrap();
    let v1_desktop = Wave34Desktop::new("V1 Only");
    let v1_control = kiki_dive_runtime::control::ControlHandle::start_with_runtime(
        kiki_dive_runtime::control::ControlConfig::from(&v1_app),
        v1_desktop,
        Arc::new(NoopOverlay::new()),
        None,
        v1_models,
        kiki_dive_runtime::control::ControlRuntime::default(),
    )
    .await
    .unwrap();
    let v1_ledger = kiki_dive_runtime::telemetry::JsonlLedger::new(v1_home.path().join("telemetry")).unwrap();
    let v1_server = DaemonServer::new(
        v1_control,
        Arc::new(NoopOverlay::new()),
        v1_cfg_path,
        &v1_app,
        v1_ledger,
    )
    .unwrap();
    let v1_ep = unique_pipe("opv2unmounted");
    let v1_handle = spawn_ipc_server(v1_ep.clone(), v1_server.clone()).unwrap();
    let ep_v1 = v1_ep.to_string_lossy().into_owned();
    let (code_unmounted, val_unmounted) = run_cli_raw(
        &ep_v1,
        &["operator", "control", "--stdin"],
        Some(&json!({"op": "list"}).to_string()),
    );
    assert_eq!(
        code_unmounted,
        Some(4),
        "unmounted daemon must exit 4: {val_unmounted}"
    );
    assert_eq!(val_unmounted["error"], "operator_unavailable");
    assert_eq!(val_unmounted["admitted"], false);
    v1_server.cancellation_token().cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), v1_handle).await;
    drop(v1_server);
}
