//! The settings window's shell and its first page, as a user works them.

mod support;

use std::{
    path::Path,
    time::{Duration, Instant},
};

use kiki_desktop_core::{DesktopApp, commands::DesktopAppState};
use kiki_dive::{
    Backend,
    nav::{GROUPS, Page},
    settings,
    store::{Problem, Store},
    ui::button,
};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use support::settings_at;
use tokio::{runtime::Runtime, sync::Notify};

#[test]
fn every_page_opens_from_the_sidebar() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    for page in GROUPS.iter().flat_map(|(_, pages)| pages.iter()) {
        on.ui.press(&format!("role:button[{}]", page.label()))?;
        on.ui.wait_for(&format!("role:header[{}]", page.label()))?;
        if *page == Page::Sessions {
            // The conversations take the window; the next page is not in reach.
            break;
        }
    }
    Ok(())
}

#[test]
fn a_switch_saves_what_it_shows() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    on.ui.press("鼠标")?;
    on.ui.press("label:显示操作指针")?;
    on.wait_saved("the pointer hidden", |c| !c.ui.feedback.pointer_cursor);
    on.ui.press("label:显示操作指针")?;
    on.wait_saved("the pointer shown", |c| c.ui.feedback.pointer_cursor);
    Ok(())
}

#[test]
fn a_number_saves_once_typing_ends() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    on.ui.press("鼠标")?;
    on.ui.clear("label:指针尺寸")?;
    on.ui.type_text("label:指针尺寸", "40")?;
    on.ui.submit("label:指针尺寸")?;
    on.wait_saved("40 px", |c| c.ui.feedback.cursor_size_px == 40);
    Ok(())
}

#[test]
fn the_arrows_step_a_number() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    on.ui.press("鼠标")?;
    on.ui.clear("label:指针尺寸")?;
    on.ui.type_text("label:指针尺寸", "40")?;
    on.ui.press_key("up")?;
    on.wait_saved("more than 40 px", |c| c.ui.feedback.cursor_size_px > 40);
    on.ui.press_key("down")?;
    on.wait_saved("40 px again", |c| c.ui.feedback.cursor_size_px == 40);
    Ok(())
}

#[test]
fn a_number_typed_just_before_leaving_the_page_is_saved() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    on.ui.press("鼠标")?;
    on.ui.clear("label:指针尺寸")?;
    on.ui.type_text("label:指针尺寸", "40")?;
    on.ui.press(&format!("role:button[{}]", Page::Execution.label()))?;
    on.wait_saved("40 px", |c| c.ui.feedback.cursor_size_px == 40);
    Ok(())
}

static AWAY: Notify = Notify::const_new();

#[derive(Clone, PartialEq, Props)]
struct LedProps {
    backend: Backend,
    page: SharedString,
}

/// The settings at `page`, until something else than the user leads away.
#[component]
fn Led(props: LedProps) -> impl IntoElement {
    let store = Store::new(props.backend.app());
    provide_context(store);
    store.nav.go(Page::named(&props.page).unwrap());
    store.nav.open.set(true);
    spawn(async move {
        AWAY.notified().await;
        store.nav.go(Page::Execution);
    });
    settings::settings_window(store)
}

#[test]
fn what_is_still_being_typed_is_saved_when_its_field_goes() -> Result<(), String> {
    support::watch_failures();
    let number = (Page::Appearance, "label:指针尺寸", "40");
    let text = (Page::Devices, "label:工作目录", "my-work");
    for ((page, field, typed), closed) in [(number, false), (text, false), (number, true), (text, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (app, _runtime) = backend(dir.path());
        let root = {
            let app = app.clone();
            Root::new::<Led>(move || LedProps {
                backend: app.clone().into(),
                page: page.id().into(),
            })
        };
        let mut ui = Headless::start(EngineConfig {
            viewport: Size::new(px(980.0), px(680.0)),
            environment: support::desktop(),
            ..EngineConfig::new(root)
        })
        .unwrap();
        ui.wait_for(&format!("role:header[{}]", page.label()))?;
        if page == Page::Appearance {
            ui.press("鼠标")?;
        }
        ui.clear(field)?;
        ui.type_text(field, typed)?;
        if closed {
            ui.press_window_close("settings")?;
        } else {
            AWAY.notify_one();
            ui.wait_for(&format!("role:header[{}]", Page::Execution.label()))?;
        }
        let saved = || {
            let config = app.load_config();
            match page {
                Page::Appearance => config.ui.feedback.cursor_size_px.to_string() == typed,
                _ => config.chat.tools.workspace_root.as_deref() == Some(typed),
            }
        };
        let until = Instant::now() + Duration::from_secs(5);
        while !saved() {
            assert!(Instant::now() < until, "{field}: `{typed}` was lost, closed: {closed}");
            ui.wait(Duration::from_millis(20))?;
        }
    }
    support::no_failures();
    Ok(())
}

#[test]
fn what_was_not_saved_is_told_once_where_the_user_is() -> Result<(), String> {
    const OVER_THE_PAGE: &str = "text:/^设置未保存/";
    let mut on = settings_at(Page::Devices, "");
    on.ui.type_text("label:工作目录", "sk-notapath")?;
    on.ui.submit("label:工作目录")?;
    on.ui.wait_for("text:/workspace_root/")?;
    assert!(!on.ui.screen().matches(OVER_THE_PAGE)?, "its row says why");

    // Gone before the answer, the row can no longer say it.
    on.ui.clear("label:工作目录")?;
    on.ui.type_text("label:工作目录", "sk-notapath-either")?;
    on.ui.press(&format!("role:button[{}]", Page::Appearance.label()))?;
    on.ui.wait_for(OVER_THE_PAGE)?;
    Ok(())
}

#[test]
fn one_bad_value_elsewhere_keeps_no_page_from_saving() -> Result<(), String> {
    // A value this version cannot run with, from an older one or another hand.
    let mut on = settings_at(Page::Appearance, "[routing]\nbrain = \"gone\"\n");
    on.ui.press("深色")?;
    on.wait_saved("the dark theme", |c| {
        c.ui.theme == kiki_dive_runtime::config::UiTheme::Dark
    });
    // Nobody changed it: it stays in the file as it was written.
    let saved = std::fs::read_to_string(on.config_path()).unwrap();
    assert!(saved.contains("brain = \"gone\""), "{saved}");
    Ok(())
}

#[test]
fn a_bad_entry_is_named_and_can_be_set_to_its_default() -> Result<(), String> {
    const TOLD: &str = "配置文件里有 1 项不能用，这些设置正按默认值运行";
    let mut on = settings_at(
        Page::Appearance,
        "version = 1\n\n[ui]\ntheme = \"neon\"\n\n[ui.feedback]\ncursor_size_px = 40\n",
    );
    on.ui.wait_for(TOLD)?;
    on.ui.wait_for("text:/^ui.theme：.*neon/")?;

    on.ui.press("改为默认值")?;
    on.ui.wait_for_gone(TOLD, Duration::from_secs(5))?;
    let saved = std::fs::read_to_string(on.config_path()).unwrap();
    assert!(!saved.contains("neon"), "{saved}");
    assert!(saved.contains("cursor_size_px = 40"), "{saved}");
    Ok(())
}

#[test]
fn a_change_that_could_not_be_written_waits_to_be_saved() -> Result<(), String> {
    use kiki_dive_runtime::config::UiTheme;

    const TOLD: &str = "有 1 项修改没能写入配置文件";
    let mut on = settings_at(Page::Appearance, "version = 1\n\n[ui]\ntheme = \"dark\"\n");
    let path = on.config_path();
    let held = self::held(&path);
    on.ui.press("浅色")?;
    on.ui.wait_for(TOLD)?;
    drop(held);
    on.ui.press("重试保存")?;
    on.wait_saved("the light theme", |c| c.ui.theme == UiTheme::Light);
    on.ui.wait_for_gone(TOLD, Duration::from_secs(5))?;

    let held = self::held(&path);
    on.ui.press("深色")?;
    on.ui.wait_for(TOLD)?;
    // Under it, the retry told that a test has no windows for the plugins.
    on.ui.press("role:alert >> label:关闭提示 >> nth=0")?;
    on.ui.wait_for_gone(TOLD, Duration::from_secs(5))?;
    drop(held);
    let saved = std::fs::read_to_string(on.config_path()).unwrap();
    assert!(saved.contains("theme = \"light\""), "{saved}");

    // A command that saves something is no different.
    let held = self::held(&path);
    let app = on.app.clone();
    on.app.spawn(async move {
        kiki_desktop_core::commands::change_config(&app, |c| {
            c.ui.theme = UiTheme::Dark;
            Ok(())
        })
        .await
    });
    on.ui.wait_for(TOLD)?;
    drop(held);
    on.ui.press("重试保存")?;
    on.wait_saved("the dark theme", |c| c.ui.theme == UiTheme::Dark);
    Ok(())
}

/// Keeps the file at `path` from being written until dropped.
#[cfg(windows)]
fn held(path: &std::path::Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;

    // Another program has it open and lets nobody replace it.
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .unwrap()
}

/// Keeps the file at `path` from being written until dropped.
#[cfg(unix)]
fn held(path: &std::path::Path) -> Held {
    Held::set(path.parent().unwrap(), 0o500);
    Held(path.parent().unwrap().to_owned())
}

#[cfg(unix)]
struct Held(std::path::PathBuf);

#[cfg(unix)]
impl Held {
    fn set(dir: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[cfg(unix)]
impl Drop for Held {
    fn drop(&mut self) {
        Self::set(&self.0, 0o700);
    }
}

#[test]
fn an_unreadable_file_is_kept_until_the_user_resets_it() -> Result<(), String> {
    const BROKEN: &str = "[ui\ntheme = \"dark\"\n# mine\n";
    let mut on = settings_at(Page::Appearance, BROKEN);
    on.ui
        .wait_for("配置文件读取失败，已锁定写入以保护原文件")?;
    on.ui.press("浅色")?;
    on.ui.wait_for("text:/已锁定写入。请先/")?;
    assert_eq!(std::fs::read_to_string(on.config_path()).unwrap(), BROKEN);

    on.ui.press("保留原件备份并重置配置")?;
    on.ui.wait_for_gone(
        "配置文件读取失败，已锁定写入以保护原文件",
        Duration::from_secs(5),
    )?;
    let backups: Vec<_> = std::fs::read_dir(on.config_path().parent().unwrap())
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.unwrap().path()).ok())
        .filter(|text| text == BROKEN)
        .collect();
    assert_eq!(backups.len(), 1, "the user's file is kept as a backup");
    on.ui.press("浅色")?;
    on.wait_saved("the light theme", |c| {
        c.ui.theme == kiki_dive_runtime::config::UiTheme::Light
    });

    // It can happen again.
    std::fs::write(on.config_path(), BROKEN).unwrap();
    let app = on.app.clone();
    on.app.spawn(async move {
        let now = kiki_desktop_core::commands::get_config_snapshot(&app).await.unwrap();
        app.emit(kiki_desktop_core::DesktopEvent::ConfigChanged(std::sync::Arc::new(now)));
    });
    on.ui.wait_for("保留原件备份并重置配置")?;
    on.ui.press("保留原件备份并重置配置")?;
    on.ui.wait_for_gone(
        "配置文件读取失败，已锁定写入以保护原文件",
        Duration::from_secs(5),
    )?;
    Ok(())
}

#[test]
fn the_search_opens_a_setting() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "");
    on.ui.type_text("label:搜索设置", "界面外观")?;
    on.ui.submit("label:搜索设置")?;
    on.ui.wait_for("role:header[外观与提示]")?;
    on.ui.type_text("label:搜索设置", "没有这一项")?;
    on.ui.wait_for("未找到匹配的设置项")?;
    Ok(())
}

#[test]
fn the_effort_is_named_beside_its_slider() -> Result<(), String> {
    let mut on = settings_at(Page::SkyDive, "[skydive]\nreasoning_effort = \"high\"\n");
    on.ui.wait_for("text:/ · high$/")
}

#[test]
fn the_sidebar_names_the_engine_new_tasks_use() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "[control]\ndefault_engine = \"chat\"\n");
    on.ui.wait_for("label:新任务默认使用 >> text:通用对话")
}

/// A backend of its own over what is in `dir`, and what it runs on.
fn backend(dir: &Path) -> (DesktopApp, Runtime) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut state = DesktopAppState::with_config_dir(dir.to_owned());
    state.auto_spawn_embedded_daemon = false;
    (DesktopApp::new(state, runtime.handle().clone()), runtime)
}

static ANSWER: Notify = Notify::const_new();

#[derive(Clone, PartialEq, Props)]
struct OnceProps {
    backend: Backend,
}

/// A button that is gone once it is pressed, and what is told over the page.
#[component]
fn Once(props: OnceProps) -> impl IntoElement {
    let store = Store::new(props.backend.app());
    provide_context(store);
    let there = signal(true);
    view()
        .child(when(there, move || {
            button().label("重启").on_press(move || {
                store.run(|_| async {
                    ANSWER.notified().await;
                    Err::<(), _>("没能重启".to_owned())
                });
                there.set(false);
            })
        }))
        .child(text(move || match store.problem.get() {
            Some(Problem::Failed(why)) => why,
            _ => SharedString::default(),
        }))
}

#[test]
fn a_failure_is_told_though_its_button_is_gone() -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let (app, _runtime) = backend(dir.path());
    let root = Root::new::<Once>(move || OnceProps {
        backend: app.clone().into(),
    });
    let mut ui = Headless::start(EngineConfig::new(root)).unwrap();
    ui.wait_for("重启")?;
    ui.press("重启")?;
    ui.wait_for_gone("重启", Duration::from_secs(10))?;
    ANSWER.notify_one();
    ui.wait_for("没能重启")
}
