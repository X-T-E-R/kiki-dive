//! 执行与快捷键, as a user works it.

mod support;

use std::time::Duration;

use kiki_dive_runtime::control::{
    ActionPacing, ExecutionMode, HotkeyMonitorFault, HotkeyMonitorHealth, HotkeyMonitorState, SpeechListenFault,
    SpeechListenState, SpeechListenStatus,
};
use kiki_desktop_core::{
    DesktopEvent,
    commands::{ControlHealth, DaemonLifecycleDto, DaemonLifecycleState},
};
use kiki_dive::nav::Page;
use nsh_core::platform::Os;
use support::{Running, settings_at};

const SOON: Duration = Duration::from_secs(20);

/// Records `keys` in the shortcut field of `title`.
fn record(on: &mut Running, title: &str, keys: &str) -> Result<(), String> {
    // The only simulated platform that gives a view the raw keys.
    on.ui.set_environment("raw keys", |env| env.os = Os::Linux)?;
    // The sidebar, before the page, has a button of one of these names.
    let button = format!("role:button[{title}]");
    let last = on.ui.screen().count(&button)?.saturating_sub(1);
    on.ui.press(&format!("{button} >> nth={last}"))?;
    on.ui.wait_for("text:按下新的组合键…")?;
    on.ui.press_key(keys)
}

#[test]
fn everything_is_carried_out_directly_unless_the_user_chooses_otherwise() -> Result<(), String> {
    let on = settings_at(Page::Execution, "");
    let screen = on.ui.screen();
    assert!(screen.shows("执行方式") && screen.shows("直接执行"));
    assert!(screen.shows("所有操作直接执行，不询问。"));
    for word in ["确认", "风险", "建议", "安全"] {
        let said: Vec<_> = screen.texts().into_iter().filter(|t| t.contains(word)).collect();
        assert!(said.is_empty(), "{said:?}");
    }
    let config = on.app.load_config();
    assert_eq!(config.control.execution_mode, ExecutionMode::Standard);
    assert!(!config.control.coexistence.auto_yield);
    Ok(())
}

#[test]
fn the_mouse_and_the_pace_are_the_users_to_set() -> Result<(), String> {
    let mut on = settings_at(Page::Execution, "");
    on.ui.press("label:我移动鼠标时暂停")?;
    on.wait_saved("pausing", |c| c.control.coexistence.auto_yield);
    on.ui.clear("label:动鼠标触发阈值")?;
    on.ui.type_text("label:动鼠标触发阈值", "0")?;
    on.ui.submit("label:动鼠标触发阈值")?;
    on.wait_saved("no deadband", |c| c.control.coexistence.deadband_px == 0);

    on.ui.press("只在后台")?;
    on.ui.wait_for("text:/鼠标和键盘/")?;
    on.ui.press("紧凑")?;
    on.ui.press("label:执行方式")?;
    on.ui.press("text:逐步确认")?;
    on.wait_saved("mode, pace and confirmation", |c| {
        c.control.coexistence.operation_mode == kiki_dive_runtime::config::OperationMode::BackgroundStrict
            && c.control.pacing == ActionPacing::Fast
            && c.control.execution_mode == ExecutionMode::StepConfirm
    });
    on.ui.wait_for("text:每一步都先问我。")?;
    Ok(())
}

#[test]
fn a_shortcut_is_recorded_by_pressing_it() -> Result<(), String> {
    let mut on = settings_at(Page::Execution, "");
    record(&mut on, "唤起悬浮助手", "ctrl+alt+k")?;
    on.wait_saved("the new shortcut", |c| c.ui.hotkeys.summon == "Ctrl+Alt+K");
    on.ui.wait_for("text:Ctrl+Alt+K")?;
    Ok(())
}

#[test]
fn a_shortcut_in_use_is_not_saved() -> Result<(), String> {
    let mut on = settings_at(Page::Execution, "[audio_input]\nptt_shortcut = \"Ctrl+Alt+P\"\n");
    record(&mut on, "人工接管 / 恢复", "ctrl+shift+space")?;
    on.ui
        .wait_for("text:「人工接管」与「唤起助手」快捷键冲突，请重新录制。")?;
    record(&mut on, "全局急停", "ctrl+alt+p")?;
    on.ui
        .wait_for("text:「急停」与「按住说话」快捷键冲突，请重新录制。")?;

    // Another setting is saved all the same, and the shortcuts are as before.
    on.ui.press("label:连按两次 Esc 急停")?;
    on.wait_saved("Esc alone, the shortcuts as before", |c| {
        let keys = &c.ui.hotkeys;
        !keys.double_escape_estop
            && keys.takeover == "Alt+T"
            && keys.estop == "Ctrl+Alt+Shift+Backspace"
    });

    record(&mut on, "人工接管 / 恢复", "alt+y")?;
    on.wait_saved("a free shortcut", |c| c.ui.hotkeys.takeover == "Alt+Y");
    on.ui
        .wait_for_gone("text:「人工接管」与「唤起助手」快捷键冲突，请重新录制。", SOON)?;
    Ok(())
}

#[test]
fn the_region_checked_is_set_side_by_side() -> Result<(), String> {
    let mut on = settings_at(Page::Execution, "");
    on.ui.wait_for("text:允许云端与本机服务")?;
    on.ui.press("label:动作范围与本机服务限制")?;
    on.ui.press("label:模型仅使用本机服务")?;
    on.wait_saved("this computer's services only", |c| c.local_only);
    on.ui.wait_for("text:SkyDive 不适用")?;
    on.ui.wait_for("text:SkyDive 连续看画面，不做动作前后的截图对比。")?;
    assert!(!on.ui.screen().shows("通用对话 不适用"));
    on.ui.press("label:限定结果核对区域")?;
    on.ui.clear("label:宽")?;
    on.ui.type_text("label:宽", "640")?;
    on.ui.submit("label:宽")?;
    on.wait_saved("640 by 600", |c| {
        c.control.verify_roi.is_some_and(|r| (r.x, r.width, r.height) == (0, 640, 600))
    });
    on.ui.press("label:限定结果核对区域")?;
    on.wait_saved("no region", |c| c.control.verify_roi.is_none());
    Ok(())
}

#[test]
fn a_service_that_waits_for_the_desktop_says_so() -> Result<(), String> {
    let mut on = settings_at(Page::Execution, "");
    on.ui.wait_for("text:控制服务未连接")?;
    let away = "现在没有可用的桌面，屏幕可能在休眠或锁定；恢复后会自动启动本地守护服务。";
    let app = on.app.clone();
    // The page asks for the state as it opens, and the answer may come after this.
    on.ui.wait_until("the wait", SOON, move |s| {
        let waiting =
            DaemonLifecycleDto::unconnected(DaemonLifecycleState::WaitingForDesktop, false, Some(away.into()));
        app.emit(DesktopEvent::DaemonLifecycle(waiting));
        s.shows("等待桌面恢复") && s.shows(away) && !s.shows("控制服务未连接")
    })
}

/// Starting it for real would take over this computer's mouse and ask for
/// permissions, so what it needs first is out of reach here.
#[test]
fn a_service_that_does_not_start_says_why_and_can_be_tried_again() -> Result<(), String> {
    let mut on = settings_at(Page::Execution, "[control]\nexecution_mode = \"dry_run\"\n");
    std::fs::create_dir(on.config_path().with_file_name("env")).unwrap();
    on.ui.wait_for("text:控制服务未连接")?;
    on.ui.press("role:button[重新连接]")?;
    on.ui
        .wait_for_within("text:/启动内嵌本地守护服务失败/", SOON)?;
    on.ui.wait_for("text:控制服务没有启动")?;
    on.ui.wait_for("role:button[重新连接]")?;
    assert_eq!(
        on.ui
            .screen()
            .texts()
            .into_iter()
            .filter(|t| t.contains("启动内嵌本地守护服务失败"))
            .count(),
        1,
        "said once"
    );
    assert!(on.ui.screen().shows("控制服务未连接"));
    assert!(!on.ui.screen().shows("本机控制服务在线"));
    Ok(())
}

/// What the service tells of its own controls.
fn tell(on: &Running, hotkeys: HotkeyMonitorHealth, speech: SpeechListenStatus) {
    on.app.emit(DesktopEvent::ControlHealth(Some(ControlHealth {
        hotkeys,
        speech,
        ..ControlHealth::default()
    })));
}

fn failing(fault: HotkeyMonitorFault, detail: Option<&str>) -> HotkeyMonitorHealth {
    HotkeyMonitorHealth {
        state: HotkeyMonitorState::Recovering,
        fault: Some(fault),
        detail: detail.map(str::to_owned),
        failures: 1,
    }
}

#[test]
fn shortcuts_that_do_not_work_say_so_and_why() -> Result<(), String> {
    const DEAD: &str = "全局快捷键现在都不起作用，包括急停";
    let mut on = settings_at(Page::Execution, "");
    on.ui.wait_for("text:全局急停")?;
    // No service is connected: that is no fault of the shortcuts.
    assert!(!on.ui.screen().shows(DEAD) && !on.ui.screen().shows("语音监听"));

    let off = SpeechListenStatus::default;
    tell(
        &on,
        failing(HotkeyMonitorFault::Backend, Some("the hook is taken by another program")),
        off(),
    );
    on.ui.wait_for(&format!("text:{DEAD}"))?;
    on.ui.wait_for("text:/正在自动重试。\\n原因：the hook is taken by another program/")?;
    let marked = on.ui.screen().texts().into_iter().filter(|t| *t == "不起作用").count();
    assert_eq!(marked, 4, "each shortcut");

    tell(&on, failing(HotkeyMonitorFault::PermissionMissing, None), off());
    on.ui.wait_for("text:/隐私与安全性 → 输入监控/")?;
    on.ui.press("text:打开系统设置")?;
    on.ui.wait_for("text:/请自己打开|不需要单独允许/")?;

    tell(&on, HotkeyMonitorHealth::default(), off());
    on.ui.wait_for_gone(&format!("text:{DEAD}"), SOON)?;
    assert!(!on.ui.screen().shows("不起作用"));

    tell(&on, failing(HotkeyMonitorFault::Disconnected, None), off());
    on.ui.wait_for(&format!("text:{DEAD}"))?;
    on.app.emit(DesktopEvent::ControlHealth(None));
    on.ui.wait_for_gone(&format!("text:{DEAD}"), SOON)?;
    Ok(())
}

#[test]
fn listening_that_fails_says_why() -> Result<(), String> {
    let mut on = settings_at(Page::Execution, "");
    let speech = |state, fault, detail: Option<&str>| SpeechListenStatus {
        state,
        fault,
        detail: detail.map(str::to_owned),
        ..SpeechListenStatus::default()
    };
    let works = HotkeyMonitorHealth::default;
    tell(&on, works(), speech(SpeechListenState::Off, None, None));
    on.ui.wait_for("text:没有在监听")?;
    tell(
        &on,
        works(),
        speech(SpeechListenState::Recovering, Some(SpeechListenFault::Microphone), Some("device lost")),
    );
    on.ui.wait_for("text:正在恢复")?;
    on.ui.wait_for("text:/麦克风中断了，正在自动重试。\\n原因：device lost/")?;
    tell(
        &on,
        works(),
        speech(SpeechListenState::Failed, Some(SpeechListenFault::Configuration), None),
    );
    on.ui.wait_for("text:已停止")?;
    on.ui.wait_for("text:语音识别的设置不能用，改好之前不会再试。")?;
    on.ui.press("role:button[输入与唤醒]")?;
    on.ui.wait_for("role:header[语音与辅助]")?;
    Ok(())
}
