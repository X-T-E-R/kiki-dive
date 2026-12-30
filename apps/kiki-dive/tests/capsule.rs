//! The floating assistant, headless, over a real backend. No window, no sound,
//! no network: the desktop, the overlay and the windows are fakes.

#![allow(clippy::unwrap_used, clippy::panic)]

mod support;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use divekit_contract::{ClientIdentity, CoreAction, CoreIpcRequest, CoreIpcResponse, Envelope, ExecutionMode, GrantOwner, InputDomain, MouseButton, NormPoint, Target};
use kiki_dive_contract::{ArtifactKind, DeliveryMode, DeliverySeverity, EffectiveDelivery, MicMode};
use kiki_dive_runtime::{
    audio::AudioDuplexGate,
    config::{AppConfig, CapsulePosition, CapsuleStyle, DefaultEngine},
    control::{
        ControlConfig, ControlHandle, ControlRuntime, HotkeyMonitorFault, HotkeyMonitorHealth,
        HotkeyMonitorState, desktop_ops::DesktopDirectHostMode, start_control,
    },
    daemon::{
        DaemonIpc, DaemonServer,
        ipc::{IpcRequest, IpcResponse, LocalIpcClient, spawn_ipc_server},
    },
    delivery::{DeliveryStore, RuntimeEventHub, UserMessageDeliveryService},
    desktop::{CaptureRequest, FakeDesktop},
    models::{routing::build_models, tts::TtsSynthesisRequest},
    overlay::{FakeOverlay, NoopOverlay},
    telemetry::JsonlLedger,
};
use kiki_desktop_core::{
    CapsulePlacement, DesktopApp, DesktopEvent, PluginOverlaySpec, SettingsTarget, WindowHost,
    assistant_power::{
        AssistantActualActivity, AssistantEngineKind, AssistantPhase, AssistantPowerState,
        AssistantSnapshot,
    },
    capsule::{
        CapsuleStateEvent, current_state,
        layout::{CapsuleState, HorizontalAnchor, MonitorWorkArea, PhysicalRect},
    },
    commands::{
        self, ActiveEngineChannel, ActiveEngineSession, ControlHealth, DaemonLifecycleDto,
        DaemonLifecycleState, DesktopAppState,
    },
};
use kiki_dive::{Backend, capsule::Asking, store::Store};
use nsh_core::{
    platform::{Environment, Idiom, Os},
    prelude::*,
};
use nsh_engine::EngineConfig;
use nsh_testing::{Headless, windowed_root_with};
use serde_json::json;

const SOON: Duration = Duration::from_secs(15);
/// Long enough for a wrong thing to have happened.
const WHILE: Duration = Duration::from_millis(400);

const INPUT: &str = "label:任务指令";
const BALL: &str = "label:/^悬浮球/";
const BAR: &str = "label:/^悬浮条/";

#[derive(Clone, PartialEq, Props)]
struct DesktopProps {
    backend: Backend,
    /// The window has not been open yet, as when the app starts hidden.
    #[prop(default)]
    unopened: bool,
}

#[component]
fn Desktop(props: DesktopProps) -> impl IntoElement {
    let store = Store::new(props.backend.app());
    provide_context(store);
    if props.unopened {
        provide_context(Asking::follow(store));
    }
    let opened = signal(!props.unopened);
    effect(move || {
        if store.capsule.with(|c| c.visible) {
            opened.set(true);
        }
    });
    when(opened, kiki_dive::capsule::capsule)
}

/// The windows as the backend asks for them.
#[derive(Default)]
struct Windows {
    visible: AtomicBool,
    /// Asked for the keyboard since the test last looked.
    focused: AtomicBool,
    in_screenshots: AtomicBool,
    rect: Mutex<Option<PhysicalRect>>,
    opened: Mutex<Vec<SettingsTarget>>,
}

impl WindowHost for Windows {
    fn monitors(&self) -> Result<(Vec<MonitorWorkArea>, MonitorWorkArea), String> {
        let monitor = MonitorWorkArea::new(PhysicalRect::new(0, 0, 1920, 1040), 1.0);
        Ok((vec![monitor], monitor))
    }
    fn show_capsule(&self, placement: CapsulePlacement) -> Result<(), String> {
        self.visible.store(true, Ordering::SeqCst);
        self.focused.fetch_or(placement.focus, Ordering::SeqCst);
        self.place_capsule(placement.rect)
    }
    fn place_capsule(&self, rect: PhysicalRect) -> Result<(), String> {
        *self.rect.lock().unwrap() = Some(rect);
        Ok(())
    }
    fn hide_capsule(&self) -> Result<(), String> {
        self.visible.store(false, Ordering::SeqCst);
        Ok(())
    }
    fn capsule_visible(&self) -> Result<bool, String> {
        Ok(self.visible.load(Ordering::SeqCst))
    }
    fn capsule_rect(&self) -> Result<Option<PhysicalRect>, String> {
        Ok(*self.rect.lock().unwrap())
    }
    fn capsule_in_screenshots(&self) -> Result<bool, String> {
        Ok(self.in_screenshots.load(Ordering::SeqCst))
    }
    fn open_settings(&self, target: SettingsTarget) -> Result<(), String> {
        self.opened.lock().unwrap().push(target);
        Ok(())
    }
    fn set_plugin_overlays(&self, _: Vec<PluginOverlaySpec>) -> Result<(), String> {
        Ok(())
    }
    fn quit(&self) {}
}

struct Running {
    ui: Headless,
    app: DesktopApp,
    windows: Arc<Windows>,
    dir: tempfile::TempDir,
    // After the UI, which runs commands on it until it is gone.
    runtime: tokio::runtime::Runtime,
}

/// The far end of a running session.
struct Live {
    epoch: u64,
    heard: std::sync::mpsc::Receiver<String>,
    answers: tokio::sync::mpsc::UnboundedSender<Result<(), String>>,
}

/// The conversation engine with a model that cannot be reached.
const CHAT: &str = r#"
[control]
default_engine = "chat"

[routing]
brain = "nowhere"

[providers.nowhere]
kind = "openai-compatible"
endpoint = "http://127.0.0.1:9/v1"
model = "none"
"#;

/// The capsule as `mode`, over `config`, without the local service and with
/// nothing moving.
fn capsule(mode: CapsuleState, config: &str) -> Running {
    capsule_with(mode, config, true)
}

fn capsule_with(mode: CapsuleState, config: &str, reduce_motion: bool) -> Running {
    let (app, windows, dir, runtime) = backend(config);
    runtime
        .block_on(commands::set_capsule_mode(
            &app,
            mode,
            HorizontalAnchor::Center,
        ))
        .unwrap();
    windows.focused.store(false, Ordering::SeqCst);
    let mut ui = shown(&app, reduce_motion, false);
    // The first frame comes after the engine has started.
    let first = match mode {
        CapsuleState::Orb => BALL,
        CapsuleState::Collapsed => BAR,
        CapsuleState::Expanded => INPUT,
    };
    ui.wait_for_within(first, SOON).unwrap();
    Running {
        ui,
        app,
        windows,
        dir,
        runtime,
    }
}

fn backend(
    config: &str,
) -> (
    DesktopApp,
    Arc<Windows>,
    tempfile::TempDir,
    tokio::runtime::Runtime,
) {
    support::watch_failures();
    let dir = tempfile::tempdir().unwrap();
    if !config.is_empty() {
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut state = DesktopAppState::with_config_dir(dir.path().to_owned());
    state.auto_spawn_embedded_daemon = false;
    let app = DesktopApp::new(state, runtime.handle().clone());
    let windows = Arc::new(Windows::default());
    app.connect_windows(windows.clone()).unwrap();
    (app, windows, dir, runtime)
}

fn shown(app: &DesktopApp, reduce_motion: bool, unopened: bool) -> Headless {
    let backend = app.clone();
    let root = windowed_root_with::<Desktop>(move || DesktopProps {
        backend: backend.clone().into(),
        unopened,
    });
    Headless::start(EngineConfig {
        viewport: Size::new(px(420.0), px(536.0)),
        environment: Environment {
            os: Os::Windows,
            idiom: Idiom::Desktop,
            reduce_motion,
            ..Environment::default()
        },
        ..EngineConfig::new(root)
    })
    .unwrap()
}

/// A question that can be answered for a minute.
fn question(id: u32) -> serde_json::Value {
    let now = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    json!({
        "id": format!("00000000-0000-4000-8000-{id:012}"),
        "summary": "右键点击",
        "target": "删除",
        "application": "资源管理器",
        "effect": null,
        "expiresAtMs": now + 60_000,
    })
}

fn turn(change: serde_json::Value) -> serde_json::Value {
    let mut turn = json!({
        "id": "one", "sessionEpoch": 1, "engine": "chat",
        "inputs": [{ "id": "one", "text": "整理邮件", "spoken": false, "error": null }],
        "stage": "thinking", "steps": [], "reply": "", "outcome": null, "warnings": [],
        "startedAtMs": 1, "endedAtMs": null,
    });
    for (key, value) in change.as_object().unwrap() {
        turn[key] = value.clone();
    }
    turn
}

fn step(id: u32, label: &str, status: &str) -> serde_json::Value {
    json!({ "id": id.to_string(), "label": label, "count": 1, "status": status, "error": null })
}

/// A local service over a desktop that only pretends.
struct Service {
    desktop: FakeDesktop,
    control: ControlHandle,
    server: DaemonServer,
}

impl Service {
    /// A program asks for a click, and waits for what becomes of it.
    async fn click(&self, command: &str) -> tokio::task::JoinHandle<CoreIpcResponse> {
        let holder = ClientIdentity::new("remote", GrantOwner::Cli, Some(1));
        let asked = self
            .server
            .core_request(CoreIpcRequest::AcquireLease {
                holder: holder.clone(),
                domain: InputDomain::local_desktop(),
                ttl_ms: None,
            })
            .await;
        let CoreIpcResponse::LeaseGranted(lease) = asked else {
            panic!("{asked:?}");
        };
        let frame = self
            .control
            .observe(CaptureRequest::default())
            .await
            .unwrap();
        let status = self.control.status().await.unwrap();
        let envelope = Envelope {
            session_id: status.session_id,
            generation_id: status.generation_id,
            scene_revision: status.scene_revision,
            seq: status.next_seq,
            command_id: command.into(),
            observation_id: Some(frame.observation_id),
        };
        let server = self.server.clone();
        tokio::spawn(async move {
            let action = CoreAction::Click {
                target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
                button: MouseButton::Right,
                count: 1,
            };
            let lease_id = lease.lease_id;
            let became = server
                .core_request(CoreIpcRequest::Submit {
                    lease,
                    envelope,
                    action,
                })
                .await;
            server
                .core_request(CoreIpcRequest::ReleaseLease { lease_id, holder })
                .await;
            became
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            support::no_failures();
        }
    }
}

impl Running {
    /// Runs the local service over a desktop and an overlay that only pretend.
    fn serve(&self) {
        let config = AppConfig::default();
        let dir = self.dir.path().to_owned();
        let endpoint = self.app.ipc_endpoint.clone();
        self.runtime.block_on(async move {
            let overlay = Arc::new(FakeOverlay::new());
            let control = start_control(
                ControlConfig::default(),
                Arc::new(FakeDesktop::new()),
                overlay.clone(),
                None,
                build_models(&Default::default()).unwrap(),
            )
            .await
            .unwrap();
            let delivery = UserMessageDeliveryService::new(
                DeliveryStore::open(dir.join("delivery.sqlite3")).unwrap(),
                RuntimeEventHub::default(),
                None,
                AudioDuplexGate::new(),
                None,
                None,
                EffectiveDelivery {
                    mode: DeliveryMode::TextOnly,
                    ..EffectiveDelivery::default()
                },
                TtsSynthesisRequest::default(),
            );
            let server = DaemonServer::new(
                control,
                overlay,
                dir.join("config.toml"),
                &config,
                JsonlLedger::new(dir.join("ledger")).unwrap(),
            )
            .unwrap()
            .with_delivery(delivery);
            drop(spawn_ipc_server(endpoint, server).unwrap());
        });
    }

    /// The app hears of what the service does.
    fn connect(&self) {
        self.runtime
            .block_on(commands::start_local_daemon(&self.app))
            .unwrap();
    }

    /// [`Self::serve`] in `mode`, with the app connected to it.
    fn serve_in(&mut self, mode: ExecutionMode) -> Service {
        let dir = self.dir.path().to_owned();
        let app = self.app.clone();
        let service = self.runtime.block_on(async move {
            let desktop = FakeDesktop::new();
            let overlay = Arc::new(NoopOverlay::new());
            let control = ControlHandle::start_with_runtime_and_direct_mode(
                ControlConfig {
                    execution_mode: mode,
                    ..ControlConfig::default()
                },
                Arc::new(desktop.clone()),
                overlay.clone(),
                None,
                build_models(&Default::default()).unwrap(),
                ControlRuntime::default(),
                DesktopDirectHostMode::Backend,
            )
            .await
            .unwrap();
            let server = DaemonServer::new(
                control.clone(),
                overlay,
                dir.join("config.toml"),
                &AppConfig::default(),
                JsonlLedger::new(dir.join("ledger")).unwrap(),
            )
            .unwrap();
            drop(spawn_ipc_server(app.ipc_endpoint.clone(), server.clone()).unwrap());
            commands::start_local_daemon(&app).await.unwrap();
            Service {
                desktop,
                control,
                server,
            }
        });
        self.wait_backend("the app is connected", |app| {
            commands::control_health(app).is_some()
        });
        service
    }

    fn asks(&self, question: Option<serde_json::Value>) {
        let question = question.map(|q| serde_json::from_value(q).unwrap());
        self.app.emit(DesktopEvent::Confirmation(question));
    }

    fn turns(&self, turn: serde_json::Value) {
        let turn = serde_json::from_value(turn).unwrap();
        self.app.emit(DesktopEvent::Turn(Some(turn)));
    }

    /// The assistant is on, with a session that runs.
    fn live(&self) -> Live {
        let epoch = self.turned_on(AssistantEngineKind::Skydive);
        let (text_tx, mut said) = tokio::sync::mpsc::unbounded_channel();
        let (hears, heard) = std::sync::mpsc::channel();
        let (answers, mut answered) = tokio::sync::mpsc::unbounded_channel();
        *self.app.active_engine_session.lock().unwrap() = Some(ActiveEngineSession {
            session_id: "live".to_owned(),
            engine: "skydive".to_owned(),
            session_epoch: epoch,
            cancel: self.app.assistant_power.current_cancel_token().unwrap(),
            channel: ActiveEngineChannel::Skydive {
                text_tx,
                overlay: None,
                audio_gate: None,
                audio_uplink: None,
            },
        });
        self.runtime.spawn(async move {
            while let Some(said) = said.recv().await {
                let _ = hears.send(said.text);
                let Some(answer) = answered.recv().await else {
                    return;
                };
                let _ = said.reply.send(answer);
            }
        });
        Live {
            epoch,
            heard,
            answers,
        }
    }

    /// The running session says `text`.
    fn says(&self, text: &str, severity: DeliverySeverity, continue_work: bool) {
        let client = LocalIpcClient::new(self.app.ipc_endpoint.clone());
        self.runtime.block_on(async {
            let bound = client
                .request(IpcRequest::DeliveryBindSession {
                    session_id: "live".to_owned(),
                    channel: None,
                    is_root_session: true,
                    allow_host_delivery: true,
                })
                .await
                .unwrap();
            assert_eq!(bound, IpcResponse::Accepted);
            let answer = client
                .request(IpcRequest::DeliverySubmit {
                    session_id: "live".to_owned(),
                    task_id: "task".to_owned(),
                    input_segment_id: "segment".to_owned(),
                    call_key: text.to_owned(),
                    text: text.to_owned(),
                    continue_work,
                    severity,
                })
                .await
                .unwrap();
            assert!(
                matches!(answer, IpcResponse::DeliveryAccepted { .. }),
                "{answer:?}"
            );
        });
    }

    fn tell(&self, snapshot: Option<AssistantSnapshot>) {
        let snapshot = snapshot.expect("the assistant is in no state for it");
        self.app.emit(DesktopEvent::Assistant(snapshot));
    }

    /// The assistant is on, as `engine`: its epoch.
    fn turned_on(&self, engine: AssistantEngineKind) -> u64 {
        let power = &self.app.assistant_power;
        let (epoch, _, _) = power.begin_start(engine);
        self.tell(power.mark_started(
            epoch,
            AssistantActualActivity {
                connected: true,
                ..AssistantActualActivity::default()
            },
        ));
        epoch
    }

    fn service(&self, state: DaemonLifecycleState, detail: Option<&str>) {
        self.app
            .emit(DesktopEvent::DaemonLifecycle(DaemonLifecycleDto {
                connected: state == DaemonLifecycleState::Ready,
                ..DaemonLifecycleDto::unconnected(state, true, detail.map(str::to_owned))
            }));
    }

    fn sees(&mut self, selector: &str) {
        if let Err(error) = self.ui.wait_for_within(selector, SOON) {
            panic!("{error}\non screen: {:#?}", self.ui.screen().texts());
        }
    }

    fn no_longer_sees(&mut self, selector: &str) {
        if let Err(error) = self.ui.wait_for_gone(selector, SOON) {
            panic!("{error}\non screen: {:#?}", self.ui.screen().texts());
        }
    }

    fn never_sees(&mut self, selector: &str) {
        self.ui.wait(WHILE).unwrap();
        assert!(
            !self.ui.screen().matches(selector).unwrap(),
            "`{selector}` is on screen: {:#?}",
            self.ui.screen().texts()
        );
    }

    fn press(&mut self, selector: &str) {
        self.sees(selector);
        self.ui.press(selector).unwrap();
    }

    fn enabled(&self, selector: &str) -> bool {
        self.ui.screen().enabled(selector).unwrap()
    }

    fn draft(&self) -> String {
        let text = self.ui.screen().input_text(INPUT).unwrap();
        text.unwrap_or_default().to_owned()
    }

    fn wait_draft(&mut self, text: &str) {
        let want = text.to_owned();
        let shown = self.ui.wait_until("the draft", SOON, |screen| {
            screen.input_text(INPUT).ok().flatten().unwrap_or_default() == want
        });
        if let Err(error) = shown {
            panic!("{error}\nthe draft is `{}`, not `{text}`", self.draft());
        }
    }

    /// Waits for the backend, which nothing on screen may tell.
    fn wait_backend(&mut self, what: &str, holds: impl Fn(&DesktopApp) -> bool) {
        let until = Instant::now() + SOON;
        while !holds(&self.app) {
            assert!(
                Instant::now() < until,
                "never: {what}\non screen: {:#?}",
                self.ui.screen().texts()
            );
            self.ui.wait(Duration::from_millis(20)).unwrap();
        }
    }

    fn mode(&self) -> CapsuleState {
        current_state(&self.app).mode
    }

    fn state(&self) -> CapsuleStateEvent {
        current_state(&self.app)
    }

    fn power(&self) -> AssistantPowerState {
        self.app.assistant_power.snapshot().power
    }
}

// The ball.

#[test]
fn the_ball_has_no_text_and_opens_the_card() {
    let mut on = capsule(CapsuleState::Orb, CHAT);
    on.sees("label:悬浮球（已关闭），点击展开任务卡，拖动移位");
    assert_eq!(on.ui.screen().texts(), Vec::<&str>::new());
    on.press(BALL);
    on.sees(INPUT);
    assert_eq!(on.mode(), CapsuleState::Expanded);
}

#[test]
fn the_ball_turns_the_assistant_off_only_after_the_halves_have_shown() {
    let mut on = capsule(CapsuleState::Orb, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("label:悬浮球（待命），点击展开任务卡，拖动移位");
    on.ui.hover(BALL).unwrap();
    on.sees("label:停止助手");
    // The pointer has not moved since they showed: the press was for the ball.
    on.press("label:停止助手");
    on.sees(INPUT);
    assert_eq!(on.power(), AssistantPowerState::On);

    let mut on = capsule(CapsuleState::Orb, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.ui.hover(BALL).unwrap();
    on.sees("label:停止助手");
    on.ui.hover("label:停止助手").unwrap();
    on.press("label:停止助手");
    on.wait_backend("the assistant is off", |app| {
        app.assistant_power.snapshot().power == AssistantPowerState::Off
    });
    assert_eq!(on.mode(), CapsuleState::Orb);
}

// The bar.

#[test]
fn the_bar_tells_every_state_apart() {
    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    on.sees("已关闭");
    on.sees("label:开启助手");

    let power = on.app.assistant_power.clone();
    let (epoch, _, starting) = power.begin_start(AssistantEngineKind::Chat);
    on.tell(Some(starting));
    on.sees("开启中");
    on.sees("label:取消开启");

    let actual = AssistantActualActivity {
        connected: true,
        ..AssistantActualActivity::default()
    };
    on.tell(power.mark_started(epoch, actual));
    on.sees("待命");
    on.sees("label:停止助手");
    for (phase, name) in [
        (AssistantPhase::Listening, "在听"),
        (AssistantPhase::Thinking, "思考中"),
        (AssistantPhase::Working, "执行中"),
        (AssistantPhase::Speaking, "播报中"),
    ] {
        let mut snapshot = power.snapshot();
        snapshot.phase = phase;
        on.tell(Some(snapshot));
        on.sees(name);
    }
    on.tell(Some(power.apply_takeover(true)));
    on.sees("已接管");
    on.tell(Some(power.apply_takeover(false)));

    let (_, _, stopping) = power.begin_stop();
    on.tell(Some(stopping));
    on.sees("关闭中");
    assert!(!on.enabled("label:正在停止助手"));

    on.tell(Some(power.apply_estop(true, None)));
    on.sees("text:/^已急停，键鼠已松开/");
    on.sees("label:恢复并开启");
    on.tell(Some(power.apply_estop(false, None)));
    on.sees("text:/^已急停，正在确认/");
    on.sees("label:核实助手状态");
}

#[test]
fn a_start_that_fails_says_why_in_every_form() {
    let why = "未连接到本地守护服务，无法开启助手。";
    for form in [
        CapsuleState::Collapsed,
        CapsuleState::Orb,
        CapsuleState::Expanded,
    ] {
        let mut on = capsule(form, CHAT);
        if form == CapsuleState::Orb {
            // Started by a shortcut. The ball has no room for words: they come
            // under the pointer.
            let app = on.app.clone();
            let start = commands::start_assistant_session(&app, Some("chat".to_owned()), None);
            let _ = on.runtime.block_on(start);
            on.ui.hover(BALL).unwrap();
        } else {
            on.press("label:开启助手");
        }
        on.sees(&format!("text:/{why}/"));
        assert_eq!(on.mode(), form);
        assert_eq!(on.power(), AssistantPowerState::Off);
    }
}

#[test]
fn a_start_can_be_cancelled() {
    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    let (_, _, starting) = on
        .app
        .assistant_power
        .begin_start(AssistantEngineKind::Chat);
    on.tell(Some(starting));
    on.press("label:取消开启");
    on.wait_backend("the start is cancelled", |app| {
        app.assistant_power.snapshot().power == AssistantPowerState::Off
    });
    on.no_longer_sees("开启中");
}

#[test]
fn hiding_the_bar_leaves_the_assistant_on() {
    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("待命");
    on.press("label:隐藏悬浮块");
    on.wait_backend("the bar is hidden", |app| !current_state(app).visible);
    assert!(!on.windows.visible.load(Ordering::SeqCst));
    assert_eq!(on.power(), AssistantPowerState::On);
}

#[test]
fn the_microphone_goes_through_its_modes() {
    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    let modes = ["按键", "常开", "闭麦"];
    let selector = |mode: &str| format!("label:切换语音输入模式，当前：{mode}");
    let first = modes
        .iter()
        .position(|mode| on.ui.screen().matches(&selector(mode)).unwrap())
        .unwrap();
    for step in 0..3 {
        on.press(&selector(modes[(first + step) % 3]));
        on.sees(&selector(modes[(first + step + 1) % 3]));
    }
}

#[test]
fn a_right_press_puts_the_bar_back_where_it_docks() {
    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    on.runtime
        .block_on(commands::save_capsule_position(&on.app, 30.0, 40.0))
        .unwrap();
    assert_eq!(
        on.state().position,
        Some(CapsulePosition { x: 30.0, y: 40.0 })
    );
    on.ui.right_click(BAR).unwrap();
    on.wait_backend("the bar is docked", |app| {
        current_state(app).position.is_none()
    });
}

#[test]
fn the_mark_moves_only_while_the_assistant_is_on_and_in_sight() {
    let mut on = capsule_with(CapsuleState::Collapsed, CHAT, false);
    let drawn = |on: &mut Running| {
        on.ui.wait(WHILE).unwrap();
        let before = on.ui.applied();
        on.ui.wait(WHILE).unwrap();
        on.ui.applied() - before
    };
    assert_eq!(drawn(&mut on), 0, "off, it rests");
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("待命");
    // How fast frames come is the machine's: it goes on moving.
    let (before, began) = (on.ui.applied(), Instant::now());
    while on.ui.applied() < before + 10 {
        assert!(began.elapsed() < SOON, "on, it breathes");
        on.ui.wait(WHILE).unwrap();
    }
    on.runtime
        .block_on(commands::set_capsule_visible(&on.app, false, None, None))
        .unwrap();
    assert_eq!(drawn(&mut on), 0, "hidden, it rests");
}

// The card.

#[test]
fn escape_closes_the_menu_then_folds_the_card_and_keeps_the_draft() {
    let mut on = capsule(CapsuleState::Orb, CHAT);
    on.press(BALL);
    on.sees(INPUT);
    on.press("label:更多操作");
    on.sees("打开设置");
    on.ui.type_text(INPUT, "看看邮件").unwrap();
    on.ui.press_key("escape").unwrap();
    on.no_longer_sees("打开设置");
    assert_eq!(on.draft(), "看看邮件");
    // One press: two in a row are the emergency stop.
    on.ui.press_key("escape").unwrap();
    // Back to the form it was opened from.
    on.sees(BALL);
    assert_eq!(on.mode(), CapsuleState::Orb);
    on.press(BALL);
    on.sees(INPUT);
    assert_eq!(on.draft(), "看看邮件");
}

#[test]
fn the_menu_changes_what_the_card_folds_into() {
    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    on.press(BAR);
    on.sees("label:点击收起为悬浮条");
    on.press("label:更多操作");
    on.press("切换为悬浮球");
    on.sees(BALL);
    assert_eq!(on.app.load_config().ui.capsule_style, CapsuleStyle::Orb);
    // Chosen elsewhere, the card folds into that.
    on.press(BALL);
    on.sees("label:点击收起为悬浮球");
    on.runtime
        .block_on(commands::set_capsule_style(&on.app, CapsuleStyle::Bar))
        .unwrap();
    on.press("label:点击收起为悬浮条");
    on.sees(BAR);
}

#[test]
fn return_never_turns_the_assistant_on() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.sees("想让我做什么？写好后点「开启并发送」");
    assert!(!on.enabled("label:开启并发送"));
    on.ui.type_text(INPUT, "打开浏览器").unwrap();
    on.ui.submit(INPUT).unwrap();
    on.ui.wait(WHILE).unwrap();
    assert_eq!(on.draft(), "打开浏览器");
    assert_eq!(on.power(), AssistantPowerState::Off);
    assert_eq!(
        on.app.assistant_power.current_epoch(),
        0,
        "nothing was started"
    );
    assert!(on.enabled("label:开启并发送"));
}

#[test]
fn a_command_waits_in_the_input_when_the_assistant_does_not_start() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.ui.type_text(INPUT, "打开浏览器").unwrap();
    on.press("label:开启并发送");
    on.sees("未连接到本地守护服务，无法开启助手。");
    assert_eq!(on.draft(), "打开浏览器");
}

#[test]
fn a_command_that_is_not_delivered_comes_back() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("想让我做什么？（Enter 发送，Shift+Enter 换行）");
    on.ui.type_text(INPUT, "打开浏览器").unwrap();
    on.ui.submit(INPUT).unwrap();
    on.sees("未连接到本地守护服务，无法发送指令。");
    on.wait_draft("打开浏览器");
    on.never_sees("已完成");
}

#[test]
fn the_arrows_bring_back_what_was_sent() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("想让我做什么？（Enter 发送，Shift+Enter 换行）");
    on.ui.type_text(INPUT, "第一条").unwrap();
    on.press("label:发送指令");
    on.sees("未连接到本地守护服务，无法发送指令。");
    on.wait_draft("第一条");
    on.ui.clear(INPUT).unwrap();
    on.ui.type_text(INPUT, "草稿").unwrap();
    on.ui.press_key("up").unwrap();
    on.wait_draft("第一条");
    on.ui.press_key("down").unwrap();
    on.wait_draft("草稿");
}

#[test]
fn return_while_composing_sends_nothing() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("想让我做什么？（Enter 发送，Shift+Enter 换行）");
    on.ui.type_text(INPUT, "打开").unwrap();
    on.ui.compose(INPUT, "liulanqi").unwrap();
    on.ui.press_key("enter").unwrap();
    on.never_sees("未连接到本地守护服务，无法发送指令。");
    assert_eq!(on.draft(), "打开liulanqi", "it is still in the input");
}

#[test]
fn the_send_button_takes_what_is_being_composed() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("想让我做什么？（Enter 发送，Shift+Enter 换行）");
    on.ui.type_text(INPUT, "打开").unwrap();
    on.ui.compose(INPUT, "浏览器").unwrap();
    on.press("label:发送指令");
    // Not delivered, so all of it comes back.
    on.sees("未连接到本地守护服务，无法发送指令。");
    on.wait_draft("打开浏览器");
}

#[test]
fn a_running_command_takes_another() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    let epoch = on.turned_on(AssistantEngineKind::Chat);
    let power = on.app.assistant_power.clone();
    on.tell(power.update_in_flight(epoch, 1));
    on.turns(turn(json!({})));
    on.sees("整理邮件");
    on.sees("思考中");
    on.ui.type_text(INPUT, "先不要删").unwrap();
    assert!(on.enabled("label:发送指令"));
}

#[test]
fn an_emergency_stop_is_told_apart_from_a_stop() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.press("label:停止助手");
    on.wait_backend("the assistant is off", |app| {
        app.assistant_power.snapshot().power == AssistantPowerState::Off
    });
    on.never_sees("text:/急停/");

    let stopped = on.app.assistant_power.apply_estop(true, None);
    on.tell(Some(stopped));
    on.sees("text:/^已急停，键鼠已松开/");
    on.sees("想让我做什么？写好后点「恢复并发送」");
    assert!(on.enabled("恢复"));
    assert!(!on.enabled("label:人工接管"));
    on.ui.type_text(INPUT, "继续").unwrap();
    on.sees("label:恢复并发送");
    // Nothing on the capsule makes one.
    let made = on.ui.screen().count("label:/^(物理)?急停$/").unwrap();
    assert_eq!(made, 0);

    let unconfirmed = on.app.assistant_power.apply_estop(false, None);
    on.tell(Some(unconfirmed));
    on.sees("已急停，正在确认键鼠已经松开。");
    on.no_longer_sees("text:/^已急停，键鼠已松开/");
    on.press("核实状态");
    // The service is not there to confirm it.
    on.ui.wait(WHILE).unwrap();
    on.sees("text:/^已急停，/");
}

#[test]
fn an_engine_that_is_not_set_up_leads_to_its_setting() {
    let mut on = capsule(
        CapsuleState::Expanded,
        "[control]\ndefault_engine = \"chat\"\n",
    );
    on.sees("通用对话尚未配置首选模型");
    on.press("去设置");
    let windows = on.windows.clone();
    on.wait_backend("the settings are opened", move |_| {
        !windows.opened.lock().unwrap().is_empty()
    });
    assert_eq!(
        *on.windows.opened.lock().unwrap(),
        [SettingsTarget {
            tab: Some("chat".to_owned()),
            field: Some("chat-primary-model".to_owned()),
        }]
    );
}

#[test]
fn another_engine_is_saved_and_takes_over_at_once() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.press("label:更多操作");
    on.press("role:radio[SkyDive]");
    on.wait_backend("the engine is saved", |app| {
        app.load_config().control.default_engine == Some(DefaultEngine::Skydive)
    });
    on.sees("SkyDive 尚未完成登录或中转设置");

    let epoch = on.turned_on(AssistantEngineKind::Skydive);
    on.tell(on.app.assistant_power.update_in_flight(epoch, 1));
    on.wait_backend("a command runs", |app| {
        app.assistant_power.snapshot().actual.in_flight_requests == 1
    });
    on.ui.wait(WHILE).unwrap();
    on.press("role:radio[通用对话]");
    on.wait_backend("the engine is started again", |app| {
        app.assistant_power.current_epoch() > epoch
            && app.load_config().control.default_engine == Some(DefaultEngine::Chat)
    });
}

#[test]
fn a_new_conversation_starts_empty() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.ui.type_text(INPUT, "旧的").unwrap();
    on.press("label:新会话");
    on.wait_draft("");
}

#[test]
fn the_speaker_is_muted_and_heard_again() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.press("label:更多操作");
    on.press("静音播报");
    on.sees("取消播报静音");
    assert!(on.app.assistant_power.snapshot().speaker_muted);
    on.press("取消播报静音");
    on.sees("静音播报");
}

#[test]
fn a_takeover_nobody_heard_did_not_happen() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("label:停止助手");
    on.press("label:人工接管");
    on.sees("未连接到本地守护服务，接管没有生效。");
    on.sees("label:人工接管");
}

#[test]
fn a_broken_service_can_be_connected_again() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.service(DaemonLifecycleState::Starting, None);
    on.sees("服务启动中…");
    on.service(DaemonLifecycleState::Error, Some("端口被占用"));
    on.sees("本机控制服务异常：端口被占用");
    assert!(on.enabled("重试连接"));
    on.service(DaemonLifecycleState::Ready, None);
    on.no_longer_sees("本机控制服务异常：端口被占用");
}

#[test]
fn the_window_follows_the_card_and_then_rests() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    let height = |app: &DesktopApp| {
        current_state(app)
            .metrics
            .map_or(0.0, |m| m.visible_height_dip)
    };
    on.ui.wait(WHILE).unwrap();
    let small = height(&on.app);
    on.press("label:更多操作");
    on.wait_backend("the window grows", |app| height(app) > small + 40.0);
    on.ui.wait(WHILE).unwrap();
    let revision = on.state().layout_revision;
    on.ui.wait(WHILE).unwrap();
    assert_eq!(
        on.state().layout_revision,
        revision,
        "it keeps being resized"
    );
    let card = on.ui.screen().layout("label:任务卡").unwrap().unwrap();
    assert!((f64::from(card.bounds.size.height.0) - height(&on.app)).abs() < 1.0);
    on.press("label:更多操作");
    on.wait_backend("the window shrinks", |app| height(app) < small + 1.0);
}

// With the local service.

#[test]
fn taking_over_and_giving_back() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.serve();
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("label:停止助手");
    on.press("label:人工接管");
    on.sees("label:交还控制");
    on.press("label:交还控制");
    on.sees("label:人工接管");
    on.never_sees("text:/没有生效/");
}

#[test]
fn a_command_reaches_the_running_session() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.serve();
    let live = on.live();
    on.sees("想让我做什么？（Enter 发送，Shift+Enter 换行）");
    on.ui.type_text(INPUT, "先不要删").unwrap();
    on.ui.submit(INPUT).unwrap();
    on.wait_draft("");
    assert_eq!(live.heard.recv_timeout(SOON).unwrap(), "先不要删");
    // Heard by nobody yet.
    on.never_sees("已送达");
    live.answers.send(Ok(())).unwrap();
    on.sees("已送达");
    on.never_sees("已完成");
}

#[test]
fn a_command_stopped_meanwhile_is_neither_done_nor_failed() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.serve();
    let live = on.live();
    on.sees("想让我做什么？（Enter 发送，Shift+Enter 换行）");
    on.ui.type_text(INPUT, "整理桌面").unwrap();
    on.ui.submit(INPUT).unwrap();
    live.heard.recv_timeout(SOON).unwrap();
    on.press("label:停止助手");
    on.sees("label:开启助手");
    live.answers.send(Err("session closed".to_owned())).unwrap();
    on.sees("已停止");
    on.never_sees("text:/session closed|已送达|已完成|没有完成/");
}

#[test]
fn what_the_assistant_says_shows_as_what_it_is() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.serve();
    on.connect();
    on.live();
    on.sees("label:停止助手");
    on.says("正在打开邮件", DeliverySeverity::Normal, true);
    on.says("磁盘快满了", DeliverySeverity::Alert, false);
    on.says("邮件已整理", DeliverySeverity::Normal, false);
    for text in [
        "正在打开邮件",
        "进度",
        "磁盘快满了",
        "告警",
        "邮件已整理",
        "回复",
    ] {
        on.sees(text);
    }
    // Another conversation has none of them.
    on.press("label:新会话");
    on.no_longer_sees("邮件已整理");
}

#[test]
fn speech_can_be_stopped() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.serve();
    let live = on.live();
    let power = on.app.assistant_power.clone();
    on.tell(power.set_speaking(live.epoch, true));
    on.press("停止朗读");
    on.never_sees("text:/停止朗读失败/");
    on.tell(power.set_speaking(live.epoch, false));
    on.no_longer_sees("停止朗读");
}

#[test]
fn a_long_answer_opens_in_full() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.serve();
    on.connect();
    on.live();
    on.sees("label:停止助手");
    on.says("整理好了，详情见附件", DeliverySeverity::Normal, false);
    let client = LocalIpcClient::new(on.app.ipc_endpoint.clone());
    let attached = on
        .runtime
        .block_on(client.request(IpcRequest::DeliverySubmitArtifact {
            session_id: "live".to_owned(),
            task_id: "task".to_owned(),
            input_segment_id: "segment".to_owned(),
            call_key: "attachment".to_owned(),
            title: "邮件清单".to_owned(),
            kind: ArtifactKind::Markdown,
            content: "第一封：发票\n第二封：合同".to_owned(),
            language: None,
        }))
        .unwrap();
    assert!(
        matches!(attached, IpcResponse::DeliveryAccepted { .. }),
        "{attached:?}"
    );
    on.sees("邮件清单");
    on.never_sees("text:/第二封：合同/");
    on.press("查看全文");
    on.sees("text:/第二封：合同/");
    on.press("收起");
    on.no_longer_sees("text:/第二封：合同/");
}

#[test]
fn messages_that_cannot_be_read_say_so() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("未连接到本地守护服务，无法读取消息记录。");
    on.serve();
    on.press("重试");
    on.no_longer_sees("未连接到本地守护服务，无法读取消息记录。");
}

// The question.

#[test]
fn a_question_comes_up_over_every_small_form_and_leaves_it_as_it_was() {
    for (mode, small) in [(CapsuleState::Collapsed, BAR), (CapsuleState::Orb, BALL)] {
        let mut on = capsule(mode, CHAT);
        let settings = on.app.load_config().ui;
        let before = on.state();
        on.asks(Some(question(1)));
        for text in [
            "右键点击",
            "删除",
            "资源管理器",
            "text:/^(60|59|58) 秒后自动拒绝$/",
        ] {
            on.sees(text);
        }
        assert!(on.state().visible);
        assert!(!on.windows.focused.load(Ordering::SeqCst));
        // Nothing but the question: the user did not open the card.
        assert!(!on.ui.screen().matches(INPUT).unwrap());
        let buttons = on.ui.screen().layout("允许").unwrap().unwrap().bounds;
        let card = on
            .ui
            .screen()
            .layout("label:等你允许")
            .unwrap()
            .unwrap()
            .bounds;
        assert!(buttons.bottom() <= card.bottom(), "{buttons:?} in {card:?}");

        on.asks(None);
        on.sees(small);
        let after = on.state();
        assert_eq!(
            (after.visible, after.mode, after.anchor, after.position),
            (before.visible, before.mode, before.anchor, before.position)
        );
        let kept = on.app.load_config().ui;
        assert_eq!(
            (kept.capsule_visible, kept.capsule_style),
            (settings.capsule_visible, settings.capsule_style)
        );
        assert!(!on.windows.focused.load(Ordering::SeqCst));
    }
}

#[test]
fn a_question_shows_a_hidden_capsule_and_hides_it_again() {
    let mut on = capsule(CapsuleState::Orb, CHAT);
    let app = on.app.clone();
    on.runtime
        .block_on(commands::set_capsule_visible(&app, false, None, None))
        .unwrap();
    on.asks(Some(question(1)));
    on.sees("右键点击");
    assert!(on.windows.visible.load(Ordering::SeqCst));
    assert!(!on.windows.focused.load(Ordering::SeqCst));
    assert!(!on.app.load_config().ui.capsule_visible);
    on.asks(None);
    on.wait_backend("it is hidden again", |app| {
        let now = current_state(app);
        !now.visible && now.mode == CapsuleState::Orb
    });
    assert!(!on.windows.visible.load(Ordering::SeqCst));

    // Hidden while it asks, it asks on, and hides afterwards.
    on.runtime
        .block_on(commands::set_capsule_visible(&app, true, None, None))
        .unwrap();
    on.sees(BALL);
    on.asks(Some(question(2)));
    on.sees("右键点击");
    on.runtime
        .block_on(commands::set_capsule_visible(&app, false, None, None))
        .unwrap();
    on.wait_backend("it is back", |app| current_state(app).visible);
    on.sees("右键点击");
    on.asks(None);
    on.wait_backend("it is hidden", |app| !current_state(app).visible);
}

#[test]
fn a_question_opens_a_window_that_was_never_open() {
    let hidden = format!("{CHAT}\n[ui]\ncapsule_visible = false\n");
    let (app, windows, dir, runtime) = backend(&hidden);
    let ui = shown(&app, true, true);
    let mut on = Running {
        ui,
        app,
        windows,
        dir,
        runtime,
    };
    on.never_sees("role:button");
    on.asks(Some(question(1)));
    on.sees("右键点击");
    assert!(on.windows.visible.load(Ordering::SeqCst));
    on.asks(None);
    on.wait_backend("it is hidden again", |app| !current_state(app).visible);
}

#[test]
fn no_key_answers_a_question() {
    // The card is open: what is typed stays, and return sends it.
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.ui.type_text(INPUT, "看看邮件").unwrap();
    on.asks(Some(question(1)));
    on.sees("右键点击");
    assert_eq!(on.draft(), "看看邮件");
    on.ui.wait(Duration::from_secs(1)).unwrap();
    assert!(on.enabled("允许"));
    for key in ["enter", "escape", "space"] {
        on.ui.press_key(key).unwrap();
    }
    // An answer would fail: there is no service.
    on.never_sees("text:/没能把选择告诉本地服务/");
    on.sees("右键点击");
    assert_eq!(on.mode(), CapsuleState::Expanded);
    on.asks(None);
    on.no_longer_sees("右键点击");
    on.sees(INPUT);

    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    on.asks(Some(question(1)));
    on.sees("右键点击");
    on.ui.wait(Duration::from_secs(1)).unwrap();
    for key in ["enter", "escape", "space"] {
        on.ui.press_key(key).unwrap();
    }
    on.never_sees("text:/没能把选择告诉本地服务/");
    on.sees("右键点击");
}

#[test]
fn a_question_is_answered_only_once_it_can_be() {
    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    let mut asked = question(1);
    let expires = asked["expiresAtMs"].take();
    on.asks(Some(asked.clone()));
    on.sees("稍等，马上可以选择");
    on.ui.wait(Duration::from_secs(1)).unwrap();
    assert!(!on.enabled("允许"));
    assert!(!on.enabled("拒绝"));
    asked["expiresAtMs"] = expires;
    on.asks(Some(asked.clone()));
    on.sees("text:/秒后自动拒绝$/");
    assert!(on.enabled("允许"));
    assert!(on.enabled("拒绝"));
    asked["expiresAtMs"] = json!(1);
    on.asks(Some(asked));
    on.sees("已超时，自动拒绝");
    assert!(!on.enabled("允许"));

    // Another one under the pointer does not take the press meant for the last.
    on.asks(Some(question(2)));
    on.sees("text:/秒后自动拒绝$/");
    assert!(!on.enabled("允许"));
}

#[test]
fn every_step_of_a_long_question_leaves_room_for_the_answer() {
    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    let mut asked = question(1);
    let steps: Vec<_> = (1..40).map(|n| format!("{n}. Click: 50%, 50%")).collect();
    asked["effect"] = json!(steps.join("\n"));
    on.asks(Some(asked));
    on.sees("text:/^1. Click/");
    on.ui.wait(WHILE).unwrap();
    let height = on.state().metrics.unwrap().visible_height_dip;
    let screen = on.ui.screen();
    let button = screen.layout("允许").unwrap().unwrap().bounds;
    // The room around it is the shadow's.
    assert!(f64::from(button.bottom().0) < height + 8.0, "{button:?}");
}

#[test]
fn an_answer_that_is_not_heard_stays_until_it_is_seen() {
    let mut on = capsule(CapsuleState::Orb, CHAT);
    on.asks(Some(question(1)));
    on.sees("右键点击");
    on.ui
        .wait_until("the answer can be given", SOON, |screen| {
            screen.enabled("允许").unwrap_or(false)
        })
        .unwrap();
    on.press("允许");
    on.sees("text:/^没能把选择告诉本地服务/");
    on.asks(None);
    on.no_longer_sees("右键点击");
    on.sees("text:/^没能把选择告诉本地服务/");
    on.press("知道了");
    on.sees(BALL);
}

#[test]
fn what_the_user_allows_is_done_and_what_they_refuse_is_not() {
    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    let service = on.serve_in(ExecutionMode::StepConfirm);
    let answer = |on: &mut Running, command: &str, choice: &str| {
        let waits = on.runtime.block_on(service.click(command));
        on.sees("右键点击");
        on.ui
            .wait_until("the answer can be given", SOON, |screen| {
                screen.enabled(choice).unwrap_or(false)
            })
            .unwrap();
        assert!(!waits.is_finished());
        on.press(choice);
        on.sees(BAR);
        on.runtime.block_on(waits).unwrap()
    };
    let refused = answer(&mut on, "one", "拒绝");
    assert!(
        matches!(refused, CoreIpcResponse::Error { .. }),
        "{refused:?}"
    );
    assert!(service.desktop.recorded().is_empty());
    let allowed = answer(&mut on, "two", "允许");
    assert!(
        matches!(allowed, CoreIpcResponse::Submitted { .. }),
        "{allowed:?}"
    );
    assert_eq!(service.desktop.recorded().len(), 1);
    on.never_sees("text:/没能/");
}

#[test]
fn by_default_an_action_runs_and_only_its_progress_shows() {
    let nothing_to_allow = |on: &mut Running| {
        on.never_sees("text:/允许|拒绝|确认/");
        on.never_sees("label:/允许|拒绝|确认/");
    };
    let mode = AppConfig::default().control.execution_mode;
    for (form, small) in [
        (CapsuleState::Collapsed, Some(BAR)),
        (CapsuleState::Orb, Some(BALL)),
        (CapsuleState::Expanded, None),
    ] {
        let mut on = capsule(form, CHAT);
        let service = on.serve_in(mode);
        on.turned_on(AssistantEngineKind::Chat);
        let waits = on.runtime.block_on(service.click("one"));
        let became = on.runtime.block_on(waits).unwrap();
        assert!(
            matches!(became, CoreIpcResponse::Submitted { .. }),
            "{became:?}"
        );
        assert_eq!(service.desktop.recorded().len(), 1);
        for (stage, status) in [
            ("acting", "running"),
            ("awaiting_user", "running"),
            ("thinking", "succeeded"),
        ] {
            let steps = [step(1, "右键点击", status)];
            on.turns(turn(json!({ "stage": stage, "steps": steps })));
            on.ui.wait(WHILE).unwrap();
            nothing_to_allow(&mut on);
        }
        assert_eq!(on.mode(), form);
        if let Some(small) = small {
            on.sees(small);
            on.never_sees(INPUT);
        } else {
            on.sees("右键点击");
        }
        assert!(!on.windows.focused.load(Ordering::SeqCst));
    }
}

// The turn.

#[test]
fn a_turn_shows_what_was_asked_what_is_done_and_what_came_of_it() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    let inputs = json!([
        { "id": "one", "text": "整理邮件", "spoken": false, "error": null },
        { "id": "two", "text": "先别删", "spoken": true, "error": "活动对话会话已中断。" },
    ]);
    on.turns(turn(json!({ "inputs": inputs })));
    for text in [
        "你",
        "整理邮件",
        "你说",
        "先别删",
        "活动对话会话已中断。",
        "思考中",
    ] {
        on.sees(text);
    }
    let mut steps = vec![step(0, "打开邮件", "succeeded")];
    steps.extend((1..7).map(|n| step(n, &format!("点击第 {n} 封"), "succeeded")));
    steps.push(json!({
        "id": "7", "label": "滚动", "count": 3, "status": "failed", "error": "窗口不见了",
    }));
    steps.push(step(8, "输入 5 个字", "running"));
    on.turns(turn(json!({ "stage": "acting", "steps": steps })));
    for text in [
        "操作中",
        "滚动 ×3",
        "窗口不见了",
        "输入 5 个字",
        "点击第 6 封",
    ] {
        on.sees(text);
    }
    on.never_sees("打开邮件");
    on.press("查看全部 9 步");
    on.sees("打开邮件");

    on.turns(turn(json!({ "stage": "replying", "reply": "整理了" })));
    on.sees("回答中");
    on.sees("整理了");
    on.turns(turn(json!({
        "stage": "ended", "reply": "整理了三封", "outcome": { "kind": "answered" },
        "warnings": ["记忆没有写入", "消息没有存下"],
    })));
    for text in ["已完成", "整理了三封", "记忆没有写入", "消息没有存下"] {
        on.sees(text);
    }
    on.never_sees("没有完成");
    on.turns(turn(json!({
        "stage": "ended", "outcome": { "kind": "failed", "message": "模型没有回应" },
    })));
    on.sees("没有完成");
    on.sees("模型没有回应");
    on.turns(turn(
        json!({ "stage": "ended", "outcome": { "kind": "cancelled" } }),
    ));
    on.sees("已停止");
    on.never_sees("text:/没有完成|已完成/");
}

#[test]
fn the_bar_tells_how_a_turn_ended_until_it_is_read() {
    let mut on = capsule(CapsuleState::Collapsed, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("待命");
    let ended = |outcome: serde_json::Value| turn(json!({ "stage": "ended", "outcome": outcome }));
    on.turns(ended(json!({ "kind": "cancelled" })));
    on.sees("已停止");
    on.turns(ended(
        json!({ "kind": "failed", "message": "模型没有回应" }),
    ));
    on.sees("模型没有回应");
    on.turns(ended(json!({ "kind": "answered" })));
    on.sees("已完成");
    on.press(BAR);
    on.sees("整理邮件");
    on.press("label:点击收起为悬浮条");
    on.sees("待命");
}

#[test]
fn a_command_that_fails_in_the_turn_is_told_once() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("想让我做什么？（Enter 发送，Shift+Enter 换行）");
    on.ui.type_text(INPUT, "打开浏览器").unwrap();
    on.ui.submit(INPUT).unwrap();
    on.sees("没有完成");
    on.wait_draft("打开浏览器");
    let told = on
        .ui
        .screen()
        .count("text:/^未连接到本地守护服务，无法发送指令。$/")
        .unwrap();
    assert_eq!(told, 1);
}

// The session.

#[test]
fn the_card_tells_what_is_different_in_this_session() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    let mut snapshot = on.app.assistant_power.snapshot();
    snapshot.actual.notices = vec![
        "默认保存目录用不了，已改用下载目录".to_owned(),
        "屏幕绘制打不开".to_owned(),
    ];
    snapshot.actual.video = serde_json::from_value(json!({
        "width": 1600, "height": 900, "fps": 24, "bitrateBps": null,
    }))
    .unwrap();
    on.tell(Some(snapshot));
    on.sees("默认保存目录用不了，已改用下载目录");
    on.sees("屏幕绘制打不开");
    on.press("label:更多操作");
    on.sees("text:/画面：1600×900，24 帧.秒，码率自动/");
    on.never_sees("text:/会拍到悬浮助手/");
    on.windows.in_screenshots.store(true, Ordering::SeqCst);
    let app = on.app.clone();
    on.runtime.block_on(commands::summon_capsule(&app)).unwrap();
    on.sees("text:/截图：会拍到悬浮助手/");
}

#[test]
fn shortcuts_that_do_not_work_are_told_with_the_way_out() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    let health = |state, fault| {
        DesktopEvent::ControlHealth(Some(ControlHealth {
            hotkeys: HotkeyMonitorHealth {
                state,
                fault,
                detail: None,
                failures: 1,
            },
            ..ControlHealth::default()
        }))
    };
    on.app.emit(health(
        HotkeyMonitorState::Recovering,
        Some(HotkeyMonitorFault::Disconnected),
    ));
    on.sees("text:/^急停和其他快捷键现在不起作用.*请点停止按钮/");
    on.app.emit(health(
        HotkeyMonitorState::Recovering,
        Some(HotkeyMonitorFault::PermissionMissing),
    ));
    on.sees("text:/^急停和其他快捷键都不起作用.*系统设置/");
    on.press("text:打开系统设置");
    on.sees("text:/请自己打开|不需要单独允许/");
    on.app.emit(health(HotkeyMonitorState::Healthy, None));
    on.no_longer_sees("text:/^急停和其他快捷键/");
}

#[test]
fn a_choice_that_is_not_saved_says_so() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    let app = on.app.clone();
    let before = app.assistant_power.snapshot().mic_mode;
    std::fs::write(on.dir.path().join("config.toml"), "ui = [").unwrap();
    let why = on
        .runtime
        .block_on(commands::set_assistant_mic_mode(&app, MicMode::Continuous))
        .unwrap_err();
    assert!(!on.ui.screen().matches(&why).unwrap(), "{why}");
    on.press("label:/^切换语音输入模式/");
    on.sees(&why);
    assert_eq!(app.assistant_power.snapshot().mic_mode, before);

    on.press("label:更多操作");
    on.press("静音播报");
    on.sees("text:/这次已经切换，但没能保存/");
    on.sees("取消播报静音");
}

#[test]
fn an_engine_that_is_not_kept_or_does_not_start_says_so() {
    let mut on = capsule(CapsuleState::Expanded, CHAT);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("label:停止助手");
    std::fs::write(on.dir.path().join("config.toml"), "ui = [").unwrap();
    on.press("label:更多操作");
    on.press("role:radio[SkyDive]");
    on.sees("text:/^默认引擎没有保存：/");
    on.sees("配置文件无法读取或格式无效，请先修复配置。");
}

#[test]
fn less_motion_in_the_settings_stops_the_mark() {
    let config = format!("{CHAT}\n[ui.feedback]\nreduced_motion = true\n");
    let mut on = capsule_with(CapsuleState::Collapsed, &config, false);
    on.turned_on(AssistantEngineKind::Chat);
    on.sees("待命");
    on.ui.wait(WHILE).unwrap();
    let before = on.ui.applied();
    on.ui.wait(WHILE).unwrap();
    assert_eq!(on.ui.applied(), before);
}
