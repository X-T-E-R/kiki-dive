use std::io::Write;

use divekit_contract::{FeedbackAnchor, KeystrokeAnimation, KeystrokeMode};
use kiki_dive_contract::{RuntimeEvent, RuntimeEventPayload};
use serde_json::{Value, json};

use super::*;
use crate::{
    commands::{change_config, list_plugins_and_packs, toggle_plugin},
    test_support::{TestDaemon, offline_pipe, test_app},
};

const ID: &str = "community.keys";

fn example() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/mech-keyhud")
}

fn manifest() -> Value {
    json!({
        "schemaVersion": 1,
        "id": ID,
        "name": "键帽",
        "version": "1.0.0",
        "tier": "style-pack",
        "slots": ["runtime-overlay"],
        "entry": { "runtime-overlay": "overlay.json" },
        "subscribe": ["key.down", "hotkey", "text"],
        "replacesNativeFeedback": ["keystrokes", "text_input", "pointer_clicks"],
        "settingsSchema": [
            { "key": "holdMs", "type": "slider", "label": "停留", "min": 1000, "max": 6000, "step": 250, "default": 2000 },
            { "key": "caption", "type": "text", "label": "标注", "default": "" },
        ],
    })
}

fn web_page() -> Value {
    let mut page = manifest();
    page["tier"] = json!("web-plugin");
    page["entry"] = json!({ "runtime-overlay": "dist/overlay.html" });
    page
}

/// A package in a folder of its own.
fn package(manifest: &Value, overlay: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(MANIFEST), manifest.to_string()).unwrap();
    fs::write(dir.path().join("overlay.json"), overlay).unwrap();
    dir
}

const PLAIN: &str = r#"{ "kind": "key-hints" }"#;

struct Host {
    host: PluginHost,
    dir: TempDir,
}

fn host() -> Host {
    let dir = tempfile::tempdir().unwrap();
    Host {
        host: PluginHost::new(dir.path().join("cfg")),
        dir,
    }
}

impl Host {
    /// Puts a plugin in place by hand, as an earlier version left it.
    fn place(&self, folder: &str, manifest: &Value) {
        let dir = self.host.plugins_dir().join(folder);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(MANIFEST), manifest.to_string()).unwrap();
        fs::write(dir.join("overlay.json"), PLAIN).unwrap();
    }

    fn folders(&self) -> Vec<String> {
        let mut found: Vec<_> = fs::read_dir(self.host.plugins_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        found.sort();
        found
    }
}

fn enabled(ids: &[&str]) -> PluginSettings {
    PluginSettings {
        enabled_plugins: ids.iter().map(ToString::to_string).collect(),
        ..PluginSettings::default()
    }
}

#[test]
fn the_example_plugin_runs_and_takes_over_what_it_draws() {
    let on = host();
    let installed = on.host.install_from_path(&example()).unwrap().manifest;
    let mut settings = enabled(&[&installed.id]);
    let feedback = InputFeedbackConfig::default();

    let listed = &on.host.inventory(&settings).plugins[0];
    assert_eq!((listed.enabled, &listed.problem), (true, &None));
    assert_eq!(listed.replaces, ["keystrokes", "text_input"]);

    let left = on.host.effective_native_hud_config(&feedback, &settings);
    assert!(!left.keystrokes && !left.text_input && left.pointer_cursor);
    let spec = &on.host.overlays(&settings)[0];
    assert_eq!(spec.placement.anchor, FeedbackAnchor::BottomLeft);

    let content = on.host.overlay_contents(&settings, &feedback);
    assert_eq!(content[&installed.id].draws, listed.replaces);
    let look = &content[&installed.id].look;
    assert_eq!((look.max_visible, look.hold_ms), (3, 2500));
    assert_eq!(look.animation, KeystrokeAnimation::Float);

    settings.plugin_configs.insert(
        installed.id.clone(),
        BTreeMap::from([
            ("holdMs".to_owned(), json!(4000.0)),
            ("modifierContrast".to_owned(), json!(false)),
            ("animation".to_owned(), json!("spin")),
        ]),
    );
    let content = on.host.overlay_contents(&settings, &feedback);
    let look = &content[&installed.id].look;
    assert_eq!((look.hold_ms, look.modifier_contrast), (4000, false));
    assert_eq!(look.animation, KeystrokeAnimation::Float, "no such option");

    settings.enabled_plugins.clear();
    let left = on.host.effective_native_hud_config(&feedback, &settings);
    assert_eq!(left, feedback);
    assert!(on.host.overlays(&settings).is_empty());
}

#[test]
fn a_web_page_is_neither_installed_nor_enabled_nor_given_the_hints() {
    let on = host();
    let page = package(&web_page(), PLAIN);
    let refused = on.host.install_from_path(page.path()).unwrap_err();
    assert!(refused.starts_with("此版本不支持网页插件"), "{refused}");
    assert!(on.folders().is_empty());

    // Installed and enabled by a version that had a web engine.
    on.place(ID, &web_page());
    let settings = enabled(&[ID]);
    let listed = &on.host.inventory(&settings).plugins[0];
    assert!(!listed.enabled);
    assert!(matches!(
        &listed.problem,
        Some(PluginProblem::Unsupported { what, why })
            if *what == "此版本不支持网页插件" && why.contains("dist/overlay.html")
    ));
    let feedback = InputFeedbackConfig::default();
    assert_eq!(on.host.effective_native_hud_config(&feedback, &settings), feedback);
    assert!(on.host.overlays(&settings).is_empty());
    assert!(on.host.overlay_contents(&settings, &feedback).is_empty());
}

#[test]
fn what_no_overlay_can_show_is_unsupported() {
    let of = |change: &dyn Fn(&mut Value)| {
        let mut manifest = manifest();
        change(&mut manifest);
        let on = host();
        on.place(ID, &manifest);
        let problem = on.host.inventory(&enabled(&[ID])).plugins.remove(0).problem;
        problem.map(|p| p.to_string()).unwrap_or_default()
    };
    assert!(of(&|m| m["tier"] = json!("external-ws")).starts_with("此版本不支持外部渲染器插件"));
    assert!(
        of(&|m| m["slots"] = json!(["runtime-overlay", "assistant-panel"])).starts_with("此版本不支持助手面板插件")
    );
    assert!(of(&|m| m["slots"] = json!(["settings-section"])).contains("没有可以显示的悬浮层"));
    assert!(of(&|m| m["subscribe"] = json!(["pointer.button"])).contains("没有可以显示的悬浮层"));
    assert!(of(&|m| m["entry"] = json!({ "runtime-overlay": "gone.json" })).contains("缺少 gone.json"));
}

#[test]
fn only_hints_drawn_in_full_are_taken_over() {
    let on = host();
    let mut manifest = manifest();
    manifest["subscribe"] = json!(["hotkey", "text"]);
    on.place(ID, &manifest);
    let left = on
        .host
        .effective_native_hud_config(&InputFeedbackConfig::default(), &enabled(&[ID]));
    assert!(left.keystrokes, "single keys would show nowhere");
    assert!(!left.text_input);
    assert!(left.pointer_clicks);
}

#[test]
fn what_a_plugin_leaves_out_follows_the_users_own_hints() {
    let on = host();
    on.place(ID, &manifest());
    let feedback = InputFeedbackConfig {
        max_visible_pills: 5,
        hold_ms: 9000,
        fade_ms: 0,
        scale: 2.0,
        keystroke_animation: KeystrokeAnimation::None,
        ..InputFeedbackConfig::default()
    };
    let look = on.host.overlay_contents(&enabled(&[ID]), &feedback)[ID].look.clone();
    assert_eq!((look.max_visible, look.fade_ms, look.scale), (5, 350, 2.0));
    assert_eq!(look.animation, KeystrokeAnimation::None);
    assert_eq!(look.hold_ms, 2000, "the plugin's own setting");
}

#[test]
fn a_description_that_cannot_be_drawn_is_refused_with_its_reason() {
    let refused = |manifest: &Value, overlay: &str| {
        host()
            .host
            .install_from_path(package(manifest, overlay).path())
            .unwrap_err()
    };
    let plain = manifest();
    assert!(refused(&plain, "<html>").contains("悬浮层说明无法读取"));
    assert!(refused(&plain, "{}").contains("缺少 kind"));
    assert!(refused(&plain, r#"{ "kind": "canvas" }"#).contains("canvas"));
    assert!(refused(&plain, r#"{ "kind": "key-hints", "script": "x" }"#).contains("script"));
    assert!(refused(&plain, r#"{ "kind": "key-hints", "keyColor": "red" }"#).contains("red"));
    assert!(refused(&plain, r#"{ "kind": "key-hints", "maxVisible": 0 }"#).contains("maxVisible"));

    let with = |field: Value| {
        let mut manifest = manifest();
        manifest["settingsSchema"] = json!([field]);
        refused(&manifest, PLAIN)
    };
    // A setting has to do something, everywhere in its range.
    assert!(
        with(json!({ "key": "ttlMs", "type": "slider", "label": "时长", "min": 1, "max": 9, "default": 5 }))
            .contains("ttlMs")
    );
    assert!(
        with(json!({ "key": "scale", "type": "slider", "label": "缩放", "min": 1, "max": 9, "default": 1 }))
            .contains("scale")
    );
    assert!(with(json!({ "key": "animation", "type": "select", "label": "动效", "options": ["fade", "spin"], "default": "fade" })).contains("spin"));
    assert!(with(json!({ "key": "keyColor", "type": "color", "label": "键帽", "default": "blue" })).contains("blue"));
}

#[test]
fn archives_install_and_unsafe_ones_leave_nothing() {
    let on = host();
    let zip = |name: &str, files: &[(&str, &str)]| {
        let path = on.dir.path().join(name);
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        for (name, text) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    };
    let manifest = manifest().to_string();
    let good = zip("keys.cua-plugin", &[(MANIFEST, &manifest), ("overlay.json", PLAIN)]);
    let quoted = format!("\"{}\"", good.display());
    let Installation { manifest: of, replaced } = on.host.install_from_path(Path::new(&quoted)).unwrap();
    assert_eq!(
        (of.name.as_str(), of.version.as_str(), replaced),
        ("键帽", "1.0.0", None)
    );
    assert_eq!(on.folders(), [ID]);

    let escaping = zip("bad.zip", &[("../../out.txt", "x"), (MANIFEST, &manifest)]);
    assert!(on.host.install_from_path(&escaping).unwrap_err().contains("外部"));
    assert!(!on.dir.path().join("out.txt").exists());
    let empty = zip("empty.zip", &[("readme.txt", "x")]);
    assert!(
        on.host
            .install_from_path(&empty)
            .unwrap_err()
            .contains("缺少 manifest.json")
    );
    assert!(
        on.host
            .install_from_path(Path::new("/no/such/place"))
            .unwrap_err()
            .contains("没有找到")
    );
    let text = on.dir.path().join("a.txt");
    fs::write(&text, "x").unwrap();
    assert!(on.host.install_from_path(&text).unwrap_err().contains(".cua-plugin"));
    assert_eq!(on.folders(), [ID]);
}

#[test]
fn a_failed_update_keeps_the_installed_version() {
    let on = host();
    on.host.install_from_path(package(&manifest(), PLAIN).path()).unwrap();
    let mut newer = manifest();
    newer["version"] = json!("2.0.0");
    on.host.install_from_path(package(&newer, "{}").path()).unwrap_err();
    let version = |on: &Host| on.host.inventory(&enabled(&[])).plugins[0].version.clone();
    assert_eq!(version(&on).as_deref(), Some("1.0.0"));

    let package = package(&newer, PLAIN);
    let updated = on.host.install_from_path(package.path()).unwrap();
    assert_eq!(updated.replaced.as_deref(), Some("1.0.0"));
    assert_eq!(version(&on).as_deref(), Some("2.0.0"));
    // From its own folder, which it is about to replace.
    let own = on.host.plugins_dir().join(ID);
    on.host.install_from_path(&own).unwrap();
    assert_eq!(
        (version(&on).as_deref(), on.folders()),
        (Some("2.0.0"), vec![ID.to_owned()])
    );
}

#[test]
fn broken_folders_are_listed_and_can_be_removed() {
    let on = host();
    fs::create_dir_all(on.host.plugins_dir().join("leftover")).unwrap();
    on.place("renamed", &manifest());
    let listed = on.host.inventory(&enabled(&["leftover", "renamed", ID])).plugins;
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .all(|p| !p.enabled && matches!(p.problem, Some(PluginProblem::Broken(_))))
    );
    for plugin in listed {
        on.host.uninstall(&plugin.id).unwrap();
    }
    assert!(on.folders().is_empty());
    on.host.uninstall(ID).unwrap();
    assert!(on.host.uninstall("..").is_err());
    assert!(on.host.uninstall("a/b").is_err());
}

#[test]
fn only_looks_that_can_be_drawn_are_offered() {
    let on = host();
    let put = |id: &str, manifest: &str| {
        let dir = on.dir.path().join("cfg/ui-packs").join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.json"), manifest).unwrap();
    };
    put(
        "night",
        r##"{"schemaVersion":1,"id":"night","name":"Night","version":"1","accentHex":"#203040"}"##,
    );
    put("broken", "{");
    let offered = on.host.inventory(&enabled(&[])).ui_packs;
    assert_eq!(
        offered,
        [UiPack {
            id: "night".into(),
            name: "Night".into(),
        }]
    );
}

fn event(payload: RuntimeEventPayload) -> RuntimeEvent {
    RuntimeEvent {
        seq: 1,
        ts_ms: 0,
        session_id: "s".into(),
        monitor_id: None,
        payload,
    }
}

#[test]
fn plugins_see_no_more_than_the_built_in_hints_show() {
    let cfg = InputFeedbackConfig::default();
    let down = |key: &str, app: Option<&str>| {
        event(RuntimeEventPayload::KeyDown {
            key: key.into(),
            repeat: 1,
            app_name: app.map(Into::into),
        })
    };
    assert!(matches!(
        key_hint(&down("a", None), &cfg),
        Some(KeyHint::Keys { keys, held: true, .. }) if keys == ["a"]
    ));
    assert_eq!(key_hint(&down("a", Some("KeePassXC")), &cfg), None);
    let hotkeys_only = InputFeedbackConfig {
        keystroke_mode: KeystrokeMode::HotkeysOnly,
        ..cfg.clone()
    };
    assert_eq!(key_hint(&down("a", None), &hotkeys_only), None);
    let off = InputFeedbackConfig {
        keystrokes: false,
        ..cfg.clone()
    };
    assert_eq!(key_hint(&down("Enter", None), &off), None);
    let hidden = event(RuntimeEventPayload::Text {
        preview: None,
        char_count: 8,
        masked: true,
        anchor_norm: None,
        app_name: None,
    });
    assert!(matches!(key_hint(&hidden, &cfg), Some(KeyHint::Text(text)) if text.contains("已隐藏")));
}

#[tokio::test]
async fn overlays_mount_with_the_settings_and_report_what_they_show() {
    let dir = tempfile::tempdir().unwrap();
    let (app, windows) = test_app(dir.path());
    PluginHost::new(app.config_dir.clone())
        .install_from_path(&example())
        .unwrap();
    toggle_plugin(&app, "community.mech-keyhud", true).await.unwrap();
    assert_eq!(windows.with(|w| w.overlays.len()), 1);
    assert!(list_plugins_and_packs(&app).await.unwrap().plugins[0].enabled);

    change_config(&app, |c| {
        c.ui.feedback.fade_ms = 700;
        Ok(())
    })
    .await
    .unwrap();
    let shown = running_overlays(&app).await.unwrap();
    assert_eq!(shown["community.mech-keyhud"].look.fade_ms, 700);
}

#[tokio::test]
async fn events_arrive_from_a_service_that_starts_later() {
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let daemon = TestDaemon::start(true).await;
    let mut state = crate::commands::DesktopAppState::with_config_dir(dir.path().to_owned());
    let endpoint = offline_pipe("overlay-events");
    state.ipc_endpoint = endpoint.clone();
    let app = DesktopApp::new(state, tokio::runtime::Handle::current());
    let mut events = follow_events(&app, vec![RuntimeEventTopic::Hotkey], Vec::new());
    // Long enough to find nobody there.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let service = kiki_dive_runtime::daemon::spawn_ipc_server(endpoint, daemon.server.clone()).unwrap();

    let hub = daemon
        .server
        .delivery()
        .expect("a delivery service")
        .event_hub()
        .clone();
    let press = |chord: &str| RuntimeEventPayload::Hotkey {
        chord: vec![chord.into()],
        repeat: 1,
        anchor_norm: None,
        hold_ms: None,
        app_name: None,
    };
    // Until the subscription is there, nobody hears.
    let heard = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            hub.publish("s", None, RuntimeEventPayload::KeyUp { key: "x".into() });
            hub.publish("s", None, press("Enter"));
            if let Ok(event) = tokio::time::timeout(Duration::from_millis(50), events.recv()).await {
                return event;
            }
        }
    })
    .await
    .expect("an event in time");
    assert_eq!(heard.map(|e| e.payload), Some(press("Enter")));
    daemon.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), service).await;
}
