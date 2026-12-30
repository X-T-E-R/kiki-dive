//! 诊断与日志 as a user works it. No window. A service these tests start is
//! inside the test, without windows, sound or hotkeys of its own.

mod support;

use std::{path::PathBuf, sync::{Arc, Once}, time::Duration};

use kiki_dive_runtime::{
    config::{AppConfig, EnvFileStore},
    control::{
        ControlConfig, ControlHandle, ControlRuntime, HotkeyMonitorFault, HotkeyMonitorState,
        SpeechListenFault, SpeechListenState,
    },
    daemon::{DaemonServer, spawn_ipc_server},
    desktop::{DesktopBackend, FakeDesktop},
    overlay::{NoopOverlay, Overlay},
    telemetry::JsonlLedger,
};
use kiki_desktop_core::{
    DesktopEvent,
    commands::{ControlHealth, DaemonLifecycleDto, DaemonLifecycleState},
};
use kiki_dive::nav::Page;
use support::{Running, settings_at};

const SOON: Duration = Duration::from_secs(15);

fn diagnostics(config: &str) -> Running {
    static QUIET: Once = Once::new();
    // SAFETY: every test waits here before it starts a thread of its own.
    QUIET.call_once(|| unsafe { std::env::set_var("RUSTCUA_NO_BROWSER", "1") });
    settings_at(Page::Diagnostics, config)
}

fn run_dir(on: &Running) -> PathBuf {
    on.config_path().with_file_name("run")
}

fn write_log(on: &Running, text: &str) {
    std::fs::create_dir_all(run_dir(on)).unwrap();
    std::fs::write(run_dir(on).join("desktop.log"), text).unwrap();
}

fn service(state: DaemonLifecycleState, connected: bool, detail: &str) -> DesktopEvent {
    DesktopEvent::DaemonLifecycle(DaemonLifecycleDto {
        connected,
        ..DaemonLifecycleDto::unconnected(state, connected, Some(detail.into()))
    })
}

/// A request that is being worked on, or that ended with `outcome`.
fn turn(outcome: Option<&str>) -> DesktopEvent {
    let turn = serde_json::json!({
        "id": "t1", "sessionEpoch": 1, "engine": "chat", "inputs": [], "steps": [], "reply": "",
        "stage": if outcome.is_some() { "ended" } else { "acting" },
        "outcome": outcome.map(|kind| serde_json::json!({ "kind": kind })),
        "warnings": [], "startedAtMs": 1, "endedAtMs": null,
    });
    DesktopEvent::Turn(Some(serde_json::from_value(turn).unwrap()))
}

#[test]
fn a_service_that_is_off_says_so() -> Result<(), String> {
    let mut on = diagnostics("");
    on.ui.wait_for("本机控制服务尚未就绪")?;
    let screen = on.ui.screen();
    for shown in ["未连接", "阻断", "重连控制服务"] {
        assert!(screen.shows(shown), "{shown}: {:#?}", screen.texts());
    }
    assert!(!screen.shows("当前没有影响任务的异常记录。"));
    assert!(!screen.shows("重启服务"));
    Ok(())
}

#[test]
fn the_page_follows_the_service() -> Result<(), String> {
    let mut on = diagnostics("");
    on.ui.wait_for("本机控制服务尚未就绪")?;
    on.app.emit(service(DaemonLifecycleState::Starting, false, "正在启动本地守护服务…"));
    on.ui.wait_for("正在启动")?;
    assert!(!on.ui.screen().shows("阻断"));
    let away = "现在没有可用的桌面，屏幕可能在休眠或锁定；恢复后会自动启动本地守护服务。";
    on.app.emit(service(DaemonLifecycleState::WaitingForDesktop, false, away));
    on.ui.wait_for("等待桌面恢复")?;
    assert!(!on.ui.screen().shows("阻断") && on.ui.screen().shows(away));
    let broken = "启动内嵌本地守护服务失败：端口被占用";
    on.app.emit(service(DaemonLifecycleState::Error, false, broken));
    on.ui.wait_for("启动失败")?;
    assert!(on.ui.screen().shows("阻断") && on.ui.screen().shows(broken));
    on.app.emit(service(DaemonLifecycleState::Ready, true, "已连接到内嵌本地守护服务。"));
    on.ui.wait_for("运行中")?;
    on.ui.wait_for("当前没有影响任务的异常记录。")?;
    on.app.emit(service(DaemonLifecycleState::Terminated, true, "已急停。"));
    on.ui.wait_for("本机控制服务已急停")?;
    Ok(())
}

#[test]
fn a_restart_shows_what_came_of_it() -> Result<(), String> {
    let mut on = diagnostics("");
    on.ui.wait_for("本机控制服务尚未就绪")?;
    on.app.emit(service(DaemonLifecycleState::Ready, true, "已连接到内嵌本地守护服务。"));
    on.ui.wait_for("重启服务")?;
    on.app.emit(turn(None));
    on.ui.wait_for("text:/重启或停止会中断正在执行的指令。$/")?;
    on.app.emit(turn(Some("answered")));
    on.ui.wait_for_gone("text:/重启或停止会中断正在执行的指令。/", SOON)?;
    on.ui.press("重启服务")?;
    // Whether it can start is up to the machine; the page says what happened.
    let app = on.app.clone();
    on.ui.wait_until("the outcome", Duration::from_secs(60), move |s| {
        let outcome = match app.current_lifecycle() {
            DaemonLifecycleState::Ready => "运行中",
            DaemonLifecycleState::WaitingForDesktop => "等待桌面恢复",
            DaemonLifecycleState::Error => "启动失败",
            _ => return false,
        };
        s.shows(outcome) && s.enabled("label:重新探测") == Ok(true)
    })?;
    let screen = on.ui.screen();
    let reasons = ["启动内嵌本地守护服务失败", "现在没有可用的桌面"];
    let why = screen.texts().iter().filter(|t| reasons.iter().any(|r| t.contains(r))).count();
    assert_eq!(why, usize::from(!screen.shows("运行中")), "{:#?}", screen.texts());
    Ok(())
}

/// A service on a pretend desktop, as if another program had started it, where
/// the app looks for its own. It could not draw on the screen because of `why`.
struct Elsewhere {
    server: DaemonServer,
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

impl Elsewhere {
    fn start(on: &Running, why: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let config = AppConfig::default();
        let keys = EnvFileStore::new(dir.path().join("env"));
        let models = kiki_dive_runtime::models::routing::build_models_for_app(&config, &keys).unwrap();
        let desktop: Arc<dyn DesktopBackend> = Arc::new(FakeDesktop::new());
        let overlay: Arc<dyn Overlay> = Arc::new(NoopOverlay::new());
        let server = runtime.block_on(async {
            let control = ControlHandle::start_with_runtime(
                ControlConfig::from(&config),
                desktop.clone(),
                overlay.clone(),
                None,
                models,
                ControlRuntime::default(),
            )
            .await
            .unwrap();
            let ledger = Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap());
            let file = dir.path().join("config.toml");
            let server = DaemonServer::new_with_options(
                control, overlay, file, &config, ledger, None, None, None, Some(desktop),
            )
            .unwrap()
            .with_hud_outcome(Err(why.to_owned()));
            spawn_ipc_server(on.app.ipc_endpoint.clone(), server.clone()).unwrap();
            server
        });
        Self { server, runtime, _dir: dir }
    }

    fn end(self) {
        self.server.cancellation_token().cancel();
        self.runtime.shutdown_timeout(Duration::from_secs(5));
    }
}

#[test]
fn the_service_of_another_program_is_shown_and_left_alone() -> Result<(), String> {
    let mut on = diagnostics("");
    on.ui.wait_for("本机控制服务尚未就绪")?;
    let other = Elsewhere::start(&on, "没有可用的显示器");
    on.ui.press("重新探测")?;
    on.ui.wait_for("运行中")?;
    on.ui.wait_for("打不开")?;
    assert!(on.ui.screen().shows("没有可用的显示器"));
    on.ui.wait_for("屏幕提示打不开，AI 操作时看不到提示")?;

    for act in ["重启服务", "停止服务"] {
        on.ui.press(act)?;
        on.ui.wait_for("这个本地服务由另一个程序启动，请在那个程序里停止或重启它。")?;
        on.ui.wait_until("the buttons back", SOON, |s| s.enabled("label:重启服务") == Ok(true))?;
        assert!(on.ui.screen().shows("运行中"));
    }
    other.end();
    on.ui.press("重新探测")?;
    on.ui.wait_for("本机控制服务尚未就绪")?;
    on.ui.wait_for_gone("打不开", SOON)
}

#[test]
fn a_dead_emergency_stop_stands_out() -> Result<(), String> {
    const DEAD: &str = "快捷键现在都不起作用，急停键也不行";
    let mut on = diagnostics("");
    on.ui.wait_for("本机控制服务尚未就绪")?;
    on.app.emit(service(DaemonLifecycleState::Ready, true, "已连接到内嵌本地守护服务。"));
    let mut health = ControlHealth::default();
    health.hotkeys.state = HotkeyMonitorState::Recovering;
    health.hotkeys.fault = Some(HotkeyMonitorFault::PermissionMissing);
    health.speech.state = SpeechListenState::Failed;
    health.speech.fault = Some(SpeechListenFault::Configuration);
    on.app.emit(DesktopEvent::ControlHealth(Some(health)));
    on.ui.wait_for(DEAD)?;
    let screen = on.ui.screen();
    assert!(screen.shows("注意") && screen.shows("不起作用"), "{:#?}", screen.texts());
    assert!(screen.matches("text:/输入监控/")?);
    assert!(screen.shows("语音识别的设置不能用，改好之前不会再试。"));

    on.app.emit(DesktopEvent::ControlHealth(Some(ControlHealth::default())));
    on.ui.wait_for_gone(DEAD, SOON)?;
    on.ui.wait_for("正常")?;
    on.ui.wait_for("当前没有影响任务的异常记录。")?;
    // Of a service that is gone nothing is known.
    on.app.emit(service(DaemonLifecycleState::Stopped, false, "未连接到本地守护服务。"));
    on.ui.wait_for_gone("快捷键与急停", SOON)
}

#[test]
fn bad_entries_of_the_file_are_listed_and_replaced_one_by_one() -> Result<(), String> {
    const TITLE: &str = "配置文件里有一项不能用，正按默认值运行";
    let mut on = diagnostics("[ui]\ntheme = \"neon\"\n[tools.ego]\ntimeout_ms = \"soon\"\n");
    let listed = |n: usize| move |s: &nsh_testing::Screen| s.count(TITLE) == Ok(n);
    on.ui.wait_until("both entries", SOON, listed(2))?;
    assert!(on.ui.screen().matches("text:/^ui.theme：.*neon/")?, "{:#?}", on.ui.screen().texts());

    // The first is the banner's, for all of them.
    on.ui.press("label:改为默认值 >> nth=1")?;
    on.ui.wait_until("the other entry", SOON, listed(1))?;
    let file = std::fs::read_to_string(on.config_path()).unwrap();
    assert!(file.contains("neon") != file.contains("soon"), "{file}");
    Ok(())
}

#[test]
#[ignore = "starts the service, which needs a desktop session"]
fn the_service_starts_and_restarts() -> Result<(), String> {
    let started = Duration::from_secs(60);
    let mut on = diagnostics("");
    on.ui.wait_for("本机控制服务尚未就绪")?;
    on.ui.press("label:重连控制服务 >> nth=0")?;
    on.ui.wait_until("a running service", started, |s| {
        s.shows("运行中") && s.shows("当前没有影响任务的异常记录。")
    })?;

    on.ui.press("重启服务")?;
    on.ui.wait_until("the old one going", started, |s| !s.shows("运行中"))?;
    on.ui.wait_until("the new one", started, |s| {
        s.shows("运行中") && s.enabled("label:重启服务") == Ok(true)
    })?;

    on.ui.press("重新探测")?;
    on.ui.wait_until("an answer", SOON, |s| s.matches("text:/最近一次检查用时/") == Ok(true))
}

#[test]
fn an_unreadable_file_and_a_setting_not_saved_are_listed() -> Result<(), String> {
    let mut on = diagnostics("[ui\n");
    on.ui.wait_for("读取本机配置时遇到问题，已锁定写入以保护原文件。")?;
    drop(on);

    let mut on = settings_at(Page::Devices, "");
    on.ui.type_text("label:工作目录", "sk-notapath")?;
    on.ui.submit("label:工作目录")?;
    on.ui.wait_for("text:/workspace_root/")?;
    on.ui.press("role:button[诊断与日志]")?;
    on.ui.wait_for("有一项设置未能保存")?;
    on.ui.press("前往设置")?;
    on.ui.wait_for("role:header[设备与工具]")?;
    on.ui.press("role:button[诊断与日志]")?;
    on.ui.press("消除")?;
    on.ui.wait_for_gone("有一项设置未能保存", SOON)
}

#[test]
fn the_bundle_is_shown_copied_and_saved_without_secrets() -> Result<(), String> {
    const KEY: &str = "sk-live-diagnostics-0123456789";
    let mut on = diagnostics("");
    std::fs::write(on.config_path().with_file_name("env"), format!("CPR_SKYDIVE_CLIENT_KEY={KEY}\n")).unwrap();
    on.ui.press("复制摘要")?;
    on.ui.wait_for("已复制脱敏诊断摘要到剪贴板。")?;
    let copied = on.ui.screen().clipboard().unwrap_or_default().to_owned();
    assert!(copied.contains("kiki-dive.diagnostics.v1"), "{copied}");
    assert!(!copied.contains(KEY));

    on.ui.press("预览范围")?;
    on.ui.wait_for("text:/kiki-dive.diagnostics.v1/")?;
    on.ui.press("收起预览")?;
    on.ui.wait_for_gone("text:/kiki-dive.diagnostics.v1/", SOON)?;

    on.ui.press("导出诊断文件")?;
    on.ui.wait_for("text:/^已导出诊断文件：/")?;
    let screen = on.ui.screen();
    let path = screen.texts().into_iter().find_map(|t| t.strip_prefix("已导出诊断文件：")).unwrap();
    let saved = std::fs::read_to_string(path).unwrap();
    assert!(saved.contains("kiki-dive.diagnostics.v1") && !saved.contains(KEY));
    Ok(())
}

#[test]
fn a_bundle_that_cannot_be_written_is_not_called_saved() -> Result<(), String> {
    let mut on = diagnostics("");
    // Where the folder for them would go.
    std::fs::write(on.config_path().with_file_name("diagnostics"), "").unwrap();
    on.ui.press("导出诊断文件")?;
    on.ui.wait_until("the button back", SOON, |s| s.enabled("label:导出诊断文件") == Ok(true))?;
    let screen = on.ui.screen();
    assert!(!screen.matches("text:/^已导出/")?);
    assert_eq!(screen.count("role:alert")?, 1, "{:#?}", screen.texts());
    Ok(())
}

#[test]
fn the_log_shows_its_end_and_what_came_since() -> Result<(), String> {
    let mut on = diagnostics("");
    on.ui.wait_for("当前日志文件暂无输出。")?;
    let many: String = (0..900).map(|n| format!("line {n}\n")).collect();
    write_log(&on, &format!("{many}Authorization: Bearer abcdefghijklmnop0123456789\n"));
    on.ui.press("刷新日志")?;
    on.ui.wait_for("line 899")?;
    let screen = on.ui.screen();
    assert!(!screen.shows("line 400"), "only the lines in view exist");
    assert!(!screen.texts().iter().any(|t| t.contains("abcdefghijklmnop0123456789")));

    write_log(&on, "the only line\n");
    on.ui.press("label:日志显示行数")?;
    on.ui.press("全部日志")?;
    on.ui.wait_for("the only line")?;
    assert!(!on.ui.screen().shows("line 899"));
    Ok(())
}

#[test]
fn a_log_that_cannot_be_read_says_why() -> Result<(), String> {
    let mut on = diagnostics("");
    on.ui.wait_for("当前日志文件暂无输出。")?;
    std::fs::create_dir_all(run_dir(&on).join("desktop.log")).unwrap();
    on.ui.press("刷新日志")?;
    on.ui.wait_for("text:/桌面日志.*失败|无法读取桌面日志/")?;
    std::fs::remove_dir(run_dir(&on).join("desktop.log")).unwrap();
    write_log(&on, "back again\n");
    on.ui.press("刷新日志")?;
    on.ui.wait_for("back again")?;
    on.ui.wait_for_gone("text:/桌面日志.*失败|无法读取桌面日志/", SOON)
}

#[test]
fn a_folder_that_does_not_open_says_so_and_the_sessions_open() -> Result<(), String> {
    let mut on = diagnostics("");
    on.ui.press("打开日志目录")?;
    on.ui.wait_for("text:/禁用打开外部目录/")?;
    assert!(run_dir(&on).is_dir());
    on.ui.press("打开会话记录")?;
    on.ui.wait_for_gone("本地运行日志（desktop.log）", SOON)
}
