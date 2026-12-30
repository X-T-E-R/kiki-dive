//! The plugins page and the overlays of running plugins, as a user meets them.

mod service;
mod support;

use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use kiki_dive_contract::RuntimeEventPayload;
use kiki_dive_runtime::config::AppConfig;
use kiki_desktop_core::{DesktopApp, commands, commands::DesktopAppState};
use kiki_dive::{Backend, nav::Page, overlays, settings, store::Store, windows};
use nsh_core::{
    MountItem,
    animation::{self, AnimationOp, AnimationProp},
    prelude::*,
};
use nsh_engine::{EngineConfig, Root};
use nsh_testing::{DragOptions, Headless};
use serde_json::{Value, json};
use service::Service;
use support::{Running, settings_at};
use tokio::sync::Notify;

const EXAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/plugins/mech-keyhud");
const EXAMPLE_ID: &str = "community.mech-keyhud";
const SOON: Duration = Duration::from_secs(10);

/// Puts a plugin where installed ones are.
fn place(config_dir: &Path, manifest: &Value) {
    let dir = config_dir.join("plugins").join(manifest["id"].as_str().unwrap());
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    fs::write(dir.join("overlay.json"), r#"{ "kind": "key-hints" }"#).unwrap();
}

fn manifest(id: &str, name: &str) -> Value {
    json!({
        "schemaVersion": 1,
        "id": id,
        "name": name,
        "version": "1.0.0",
        "tier": "style-pack",
        "slots": ["runtime-overlay"],
        "entry": { "runtime-overlay": "overlay.json" },
        "subscribe": ["key.down", "hotkey"],
        "replacesNativeFeedback": ["keystrokes"],
    })
}

/// The plugins page with `plugins` installed and `config` saved.
fn page_with(plugins: &[Value], config: &str) -> Result<Running, String> {
    let mut on = settings_at(Page::Appearance, config);
    for plugin in plugins {
        place(&on.app.config_dir, plugin);
    }
    on.ui.press("role:button[插件]")?;
    on.ui.wait_for("role:header[插件]")?;
    Ok(on)
}

/// Presses what an answer of the backend brings up.
fn press(on: &mut Running, selector: &str) -> Result<(), String> {
    on.ui.wait_for(selector)?;
    on.ui.press(selector)
}

fn drag(on: &mut Running, thumb: &str, x: f32, y: f32) -> Result<(), String> {
    on.ui.wait_for(thumb)?;
    on.ui.drag(thumb, point(px(x), px(y)), DragOptions::default())
}

#[test]
fn a_package_is_installed_and_enabled_at_once() -> Result<(), String> {
    const INSTALL: &str = "role:button[安装]";
    let mut on = settings_at(Page::Plugins, "");
    on.ui.wait_for("暂未安装本地插件")?;
    on.ui.press(INSTALL)?;
    on.ui.wait_for("请输入本地插件目录、.zip 或 .cua-plugin 文件路径。")?;

    on.ui.type_text("label:本地插件路径", "/no/such/plugin")?;
    on.ui.press(INSTALL)?;
    on.ui.wait_for("text:/没有找到这个路径/")?;
    assert!(on.ui.shows("暂未安装本地插件"));

    on.ui.clear("label:本地插件路径")?;
    on.ui.type_text("label:本地插件路径", EXAMPLE)?;
    assert!(!on.ui.shows("text:/没有找到这个路径/"), "it is about another path");
    on.ui.press(INSTALL)?;
    on.ui.wait_for("已安装并启用「机械键帽按键气泡」2.0.0")?;
    on.wait_saved("the plugin enabled", |c| c.ui.plugins.enabled_plugins == [EXAMPLE_ID]);
    on.ui.wait_for("已启用")?;
    on.ui.wait_for("已接管内置提示：按键提示、文本输入提示")?;
    assert!(
        on.app
            .config_dir
            .join("plugins")
            .join(EXAMPLE_ID)
            .join("overlay.json")
            .exists()
    );
    Ok(())
}

#[test]
fn a_plugin_that_was_not_enabled_is_told_after_the_page_was_left() -> Result<(), String> {
    let mut on = settings_at(Page::Plugins, "");
    on.ui.wait_for("暂未安装本地插件")?;
    on.ui.type_text("label:本地插件路径", EXAMPLE)?;
    let held = on.hold("config.toml");
    on.ui.press("role:button[安装]")?;
    on.leave()?;
    fs::write(on.config_path(), "[ui\n").unwrap();
    drop(held);
    on.ui.wait_for("text:/^安装插件时出错：插件已安装，但没能启用：/")?;
    Ok(())
}

#[test]
fn installing_again_updates_what_is_there() -> Result<(), String> {
    let mut on = page_with(
        &[manifest("a.keys", "甲")],
        "[ui.plugins]\nenabled_plugins = [\"a.keys\"]\n",
    )?;
    on.ui.wait_for("1.0.0")?;
    let mut newer = manifest("a.keys", "甲");
    newer["version"] = json!("1.1.0");
    let downloads = tempfile::tempdir().unwrap();
    place(downloads.path(), &newer);
    let source = downloads.path().join("plugins").join("a.keys");
    on.ui.type_text("label:本地插件路径", source.to_str().unwrap())?;
    on.ui.press("role:button[安装]")?;
    on.ui.wait_for("「甲」已从 1.0.0 更新到 1.1.0")?;
    on.ui.wait_for("1.1.0")?;
    assert!(on.ui.shows("已启用"));
    Ok(())
}

#[test]
fn a_web_page_says_why_it_cannot_run_and_takes_nothing_over() -> Result<(), String> {
    let mut web = manifest("community.web", "网页气泡");
    web["tier"] = json!("web-plugin");
    web["entry"] = json!({ "runtime-overlay": "dist/overlay.html" });
    let mut on = page_with(&[web], "[ui.plugins]\nenabled_plugins = [\"community.web\"]\n")?;
    on.ui.wait_for("此版本不支持网页插件")?;
    on.ui.wait_for("text:/dist\\/overlay.html/")?;
    assert!(!on.ui.shows("已启用"));
    assert!(!on.ui.shows("恢复内置提示"), "nothing was taken over");
    assert!(!on.ui.shows("插件设置"));
    let snapshot = commands::build_config_snapshot(&on.app).unwrap();
    assert!(snapshot.effective_native_feedback.keystrokes);

    press(&mut on, "label:卸载「网页气泡」")?;
    press(&mut on, "删除插件")?;
    on.ui.wait_for("暂未安装本地插件")?;
    on.wait_saved("the plugin gone", |c| c.ui.plugins.enabled_plugins.is_empty());
    Ok(())
}

#[test]
fn a_plugin_that_cannot_be_read_is_listed_with_its_fault() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    let dir = on.app.config_dir.join("plugins/half");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.json"), "{").unwrap();
    on.ui.press("role:button[插件]")?;
    on.ui.wait_for("未能加载")?;
    on.ui.wait_for("text:/manifest.json 无效/")?;
    Ok(())
}

#[test]
fn switching_restoring_and_removing_do_what_they_say() -> Result<(), String> {
    let mut on = page_with(
        &[manifest("a.keys", "甲"), manifest("b.keys", "乙")],
        "[ui.plugins.plugin_configs.\"a.keys\"]\nscale = 2.0\n",
    )?;
    press(&mut on, "label:启用「甲」")?;
    on.wait_saved("甲 on", |c| c.ui.plugins.enabled_plugins == ["a.keys"]);
    press(&mut on, "label:启用「乙」")?;
    on.wait_saved("both on", |c| c.ui.plugins.enabled_plugins.len() == 2);
    press(&mut on, "label:启用「甲」")?;
    on.wait_saved("甲 off", |c| c.ui.plugins.enabled_plugins == ["b.keys"]);

    on.ui.wait_for("恢复内置提示")?;
    on.ui.hover("恢复内置提示")?;
    on.ui.wait_for("停用全部插件和外观包，文件和设置都保留")?;
    on.ui.press("恢复内置提示")?;
    on.wait_saved("all off", |c| {
        c.ui.plugins.enabled_plugins.is_empty() && c.ui.plugins.plugin_configs.contains_key("a.keys")
    });
    on.ui.wait_for_gone("恢复内置提示", SOON)?;

    press(&mut on, "label:卸载「甲」")?;
    on.ui.wait_for("卸载将删除插件「甲」的文件及其已保存偏好。")?;
    on.ui.press("取消")?;
    on.ui.wait_for_gone("删除插件", SOON)?;
    assert!(on.app.config_dir.join("plugins/a.keys").exists());
    press(&mut on, "label:卸载「甲」")?;
    press(&mut on, "删除插件")?;
    on.ui.wait_for_gone("label:启用「甲」", SOON)?;
    on.ui.wait_for("label:启用「乙」")?;
    assert!(!on.app.config_dir.join("plugins/a.keys").exists());
    on.wait_saved("甲's settings gone", |c| c.ui.plugins.plugin_configs.is_empty());
    Ok(())
}

#[test]
fn every_kind_of_setting_saves_and_goes_back_to_its_default() -> Result<(), String> {
    let mut plugin = manifest("a.keys", "甲");
    plugin["settingsSchema"] = json!([
        { "key": "modifierContrast", "type": "boolean", "label": "分色", "default": true },
        { "key": "maxVisible", "type": "slider", "label": "条数", "min": 1, "max": 9, "default": 3 },
        { "key": "animation", "type": "select", "label": "动效", "options": ["fade", "float"], "default": "float" },
        { "key": "keyColor", "type": "color", "label": "键帽", "default": "#ffffff" },
        { "key": "caption", "type": "text", "label": "标注", "description": "显示在按键之前", "default": "" },
    ]);
    let mut on = page_with(&[plugin], "")?;
    let saved = |c: &AppConfig, key: &str| {
        c.ui.plugins
            .plugin_configs
            .get("a.keys")
            .and_then(|v| v.get(key))
            .cloned()
    };
    press(&mut on, "插件设置")?;
    on.ui.wait_for("显示在按键之前")?;
    assert!(!on.ui.shows("label:恢复单项默认：分色"));

    on.ui.press("label:分色")?;
    on.wait_saved("no contrast", |c| saved(c, "modifierContrast") == Some(json!(false)));
    on.ui.press("label:动效")?;
    press(&mut on, "渐隐")?;
    on.wait_saved("fade", |c| saved(c, "animation") == Some(json!("fade")));
    on.ui.type_text("label:标注", "Kiki")?;
    on.wait_saved("the caption", |c| saved(c, "caption") == Some(json!("Kiki")));

    drag(&mut on, "label:条数", 80.0, 0.0)?;
    on.wait_saved("more pills", |c| {
        saved(c, "maxVisible").and_then(|v| v.as_i64()).is_some_and(|v| v > 3)
    });

    on.ui.press("label:选取键帽")?;
    // From white: more of the color, less of the light.
    drag(&mut on, "label:饱和度与亮度", 80.0, 40.0)?;
    on.wait_saved("a picked color", |c| {
        saved(c, "keyColor").is_some_and(|v| v.as_str().is_some_and(|v| v.len() == 7 && v != "#ffffff"))
    });
    on.ui.press_key("escape")?;
    on.ui.wait_for_gone("label:饱和度与亮度", SOON)?;

    on.ui.clear("label:键帽的颜色值")?;
    on.ui.type_text("label:键帽的颜色值", "red")?;
    on.ui.wait_for("「red」不是 #rrggbb 或 #rrggbbaa 颜色。")?;
    on.ui.clear("label:键帽的颜色值")?;
    on.ui.type_text("label:键帽的颜色值", "#FF8800")?;
    on.wait_saved("the color", |c| saved(c, "keyColor") == Some(json!("#ff8800")));
    on.ui.wait_for_gone("「red」不是 #rrggbb 或 #rrggbbaa 颜色。", SOON)?;

    press(&mut on, "label:恢复单项默认：分色")?;
    on.wait_saved("contrast again", |c| {
        saved(c, "modifierContrast").is_none() && saved(c, "animation") == Some(json!("fade"))
    });
    on.ui.wait_for_gone("label:恢复单项默认：分色", SOON)?;
    Ok(())
}

#[derive(Clone, PartialEq, Props)]
struct OverlaysProps {
    backend: Backend,
}

#[component]
fn Overlays(props: OverlaysProps) -> impl IntoElement {
    let store = Store::new(props.backend.app());
    provide_context(store);
    let windows = windows::connect(store).unwrap();
    view().flex_1().child(overlays::plugin_overlays(store, windows))
}

static CLOSED: Notify = Notify::const_new();

/// The plugins page while the system shows an overlay in screenshots, until
/// that overlay closes.
#[component]
fn Seen(props: OverlaysProps) -> impl IntoElement {
    let store = Store::new(props.backend.app());
    provide_context(store);
    let seen = store.overlays_in_screenshots;
    seen.set([EXAMPLE_ID.to_owned()].into());
    store.nav.go(Page::Plugins);
    store.nav.open.set(true);
    spawn(async move {
        CLOSED.notified().await;
        seen.set([].into());
    });
    settings::settings_window(store)
}

#[test]
fn an_overlay_that_screenshots_show_is_told() -> Result<(), String> {
    const TOLD: &str = "插件悬浮层会出现在截图里";
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut state = DesktopAppState::with_config_dir(dir.path().to_owned());
    state.auto_spawn_embedded_daemon = false;
    let app = DesktopApp::new(state, runtime.handle().clone());
    let root = Root::new::<Seen>(move || OverlaysProps {
        backend: app.clone().into(),
    });
    let mut ui = Headless::start(EngineConfig {
        environment: support::desktop(),
        ..EngineConfig::new(root)
    })
    .unwrap();
    ui.wait_for(TOLD)?;
    CLOSED.notify_one();
    ui.wait_for_gone(TOLD, SOON)
}

/// The overlays of an app whose service runs, and the example plugin.
struct Playing {
    ui: Headless,
    app: DesktopApp,
    service: Service,
    // After the UI, which runs commands on it until it is gone.
    _runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

/// Opens the overlays with `config` saved, in an environment that moves things.
fn playing(config: &str) -> Playing {
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    fs::write(dir.path().join("config.toml"), config).unwrap();
    let mut state = DesktopAppState::with_config_dir(dir.path().to_owned());
    state.auto_spawn_embedded_daemon = false;
    let app = DesktopApp::new(state, runtime.handle().clone());
    let service = Service::start(&app);
    let backend = app.clone();
    let root = Root::new::<Overlays>(move || OverlaysProps {
        backend: backend.clone().into(),
    });
    let ui = Headless::start(EngineConfig {
        viewport: Size::new(px(800.0), px(600.0)),
        ..EngineConfig::new(root)
    })
    .unwrap();
    Playing {
        ui,
        app,
        service,
        _runtime: runtime,
        _dir: dir,
    }
}

impl Playing {
    fn install(&self, source: &str) {
        let (app, source) = (self.app.clone(), source.to_owned());
        self.app
            .spawn(async move { commands::install_plugin_from_path(&app, source).await });
    }

    fn tell(&self, payload: RuntimeEventPayload) {
        self.service.events().publish("s", None, payload);
    }

    /// Has the assistant press Ctrl+S until the overlay shows it: it follows a
    /// moment after it opened.
    fn press_until_shown(&mut self) -> Result<(), String> {
        let listening = std::time::Instant::now() + SOON;
        while !self.ui.shows("Ctrl") {
            assert!(std::time::Instant::now() < listening, "{:#?}", self.ui.screen().texts());
            self.tell(RuntimeEventPayload::Hotkey {
                chord: vec!["Ctrl".into(), "S".into()],
                repeat: 1,
                anchor_norm: None,
                hold_ms: Some(30_000),
                app_name: None,
            });
            self.ui.wait(Duration::from_millis(100))?;
        }
        self.ui.wait_for("S")
    }
}

#[test]
fn a_running_plugin_shows_what_the_assistant_presses() -> Result<(), String> {
    let mut on = playing("");
    on.install(EXAMPLE);
    on.press_until_shown()?;

    on.tell(RuntimeEventPayload::KeyDown {
        key: "Shift".into(),
        repeat: 1,
        app_name: None,
    });
    on.ui.wait_for("Shift")?;
    on.tell(RuntimeEventPayload::Text {
        preview: Some("hunter2".into()),
        char_count: 7,
        masked: true,
        anchor_norm: None,
        app_name: None,
    });
    on.ui.wait_for("text:/已隐藏敏感输入/")?;
    assert!(!on.ui.shows("hunter2"));
    // Released, it goes; the chord asked for longer.
    on.tell(RuntimeEventPayload::KeyUp { key: "Shift".into() });
    on.ui.wait_for_gone("Shift", SOON)?;
    on.ui.wait_for("Ctrl")?;

    let stopping = on.app.clone();
    on.app
        .spawn(async move { commands::toggle_plugin(&stopping, EXAMPLE_ID, false).await });
    on.ui.wait_for_gone("Ctrl", SOON)
}

/// Whether a hint starts anywhere but in its place, at its size.
fn hints_move(config: &str) -> Result<bool, String> {
    #[derive(Default)]
    struct Drawn {
        starts: Vec<(animation::NodeId, f32)>,
        placing: Vec<animation::NodeId>,
    }
    let mut on = playing(config);
    let drawn = Arc::new(Mutex::new(Drawn::default()));
    let seen = drawn.clone();
    on.ui.observe(move |_, batch| {
        let mut seen = seen.lock().unwrap();
        for item in &batch.items {
            match item {
                MountItem::Animation(AnimationOp::CreateValue { node, value }) => seen.starts.push((*node, *value)),
                MountItem::AnimationBindings { bindings, .. } => {
                    let placing = bindings
                        .iter()
                        .filter(|(of, _)| matches!(of, AnimationProp::Transform(_)));
                    seen.placing.extend(placing.map(|(_, node)| *node));
                }
                _ => {}
            }
        }
    });
    let source = tempfile::tempdir().unwrap();
    place(source.path(), &manifest("a.keys", "甲"));
    on.install(source.path().join("plugins/a.keys").to_str().unwrap());
    on.press_until_shown()?;
    let drawn = drawn.lock().unwrap();
    assert!(!drawn.placing.is_empty(), "the hint is not seen to be placed");
    Ok(drawn
        .starts
        .iter()
        .any(|(node, start)| drawn.placing.contains(node) && *start != 0.0 && *start != 1.0))
}

#[test]
fn hints_stay_in_place_for_who_asked_for_less_motion() -> Result<(), String> {
    const ZOOM: &str = "[ui.feedback]\nkeystroke_animation = \"zoom\"\n";
    assert!(hints_move(ZOOM)?);
    assert!(!hints_move(&format!("{ZOOM}reduced_motion = true\n"))?);
    Ok(())
}

/// Puts a UI pack where the HUD looks for one.
fn pack(config_dir: &Path, id: &str, name: &str) {
    let dir = config_dir.join("ui-packs").join(id);
    fs::create_dir_all(&dir).unwrap();
    let look = json!({ "schemaVersion": 1, "id": id, "name": name, "version": "1.0.0", "accentHex": "#22c55e" });
    fs::write(dir.join("manifest.json"), look.to_string()).unwrap();
}

#[test]
fn a_ui_pack_is_chosen_for_the_hud_and_given_up() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    pack(&on.app.config_dir, "aurora", "极光");
    let service = Service::start(&on.app);
    on.ui.press("role:button[插件]")?;
    press(&mut on, "label:外观包")?;
    press(&mut on, "极光")?;
    on.wait_saved("the pack", |c| c.ui.plugins.active_ui_pack.as_deref() == Some("aurora"));

    let told = |pack: Option<&str>| {
        let last = (on.app.config_dir.clone(), pack.map(str::to_owned));
        let until = std::time::Instant::now() + SOON;
        while service.hud.packs.lock().unwrap().last() != Some(&last) {
            assert!(
                std::time::Instant::now() < until,
                "{:?}",
                service.hud.packs.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    told(Some("aurora"));

    // It goes with the plugins.
    on.ui.wait_for("恢复内置提示")?;
    on.ui.press("恢复内置提示")?;
    on.wait_saved("no pack", |c| c.ui.plugins.active_ui_pack.is_none());
    told(None);
    Ok(())
}

#[test]
fn a_ui_pack_the_hud_cannot_use_is_told() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    pack(&on.app.config_dir, "aurora", "极光");
    let service = Service::start(&on.app);
    *service.hud.no_pack.lock().unwrap() = Some("它的文件有误，正在用默认外观".into());
    on.ui.press("role:button[插件]")?;
    press(&mut on, "label:外观包")?;
    press(&mut on, "极光")?;
    on.ui.wait_for("text:/外观包：它的文件有误，正在用默认外观/")
}

#[test]
fn a_ui_pack_that_is_gone_is_told_and_can_be_left() -> Result<(), String> {
    const GONE: &str = "已选的外观包不可用，正在用默认外观";
    let mut on = settings_at(Page::Plugins, "[ui.plugins]\nactive_ui_pack = \"gone\"\n");
    on.ui.wait_for(GONE)?;
    assert!(!on.ui.shows("外观包"), "there is none to choose");
    on.ui.press("改用默认外观")?;
    on.wait_saved("no pack", |c| c.ui.plugins.active_ui_pack.is_none());
    on.ui.wait_for_gone(GONE, SOON)
}
