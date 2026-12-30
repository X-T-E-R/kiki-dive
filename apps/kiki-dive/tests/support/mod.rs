//! The settings window, headless on a desktop, over a backend with a
//! configuration of its own. Nothing on screen, no daemon.
#![allow(dead_code)] // Each test takes what it needs.

use std::{
    fs::{self, File},
    path::PathBuf,
    sync::{Mutex, Once, PoisonError},
    time::Duration,
};

use kiki_dive_runtime::config::AppConfig;
use kiki_desktop_core::{DesktopApp, commands::DesktopAppState};
use kiki_dive::{Backend, nav::Page, settings, store::Store};
use nsh_core::{
    platform::{Environment, Idiom, Os},
    prelude::*,
};
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;

#[derive(Clone, PartialEq, Props)]
struct SettingsProps {
    backend: Backend,
    #[prop(default)]
    page: SharedString,
}

#[component]
fn Settings(props: SettingsProps) -> impl IntoElement {
    let store = Store::new(props.backend.app());
    provide_context(store);
    if let Some(page) = Page::named(&props.page) {
        store.nav.go(page);
    }
    store.nav.open.set(true);
    settings::settings_window(store)
}

/// What failed while the UI ran. A part that panics is left out of the page and
/// everything else goes on, so a test that does not look for it would pass.
static FAILED: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Failures;

impl log::Log for Failures {
    fn enabled(&self, about: &log::Metadata) -> bool {
        about.level() == log::Level::Error && about.target() == "js"
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            FAILED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

/// Notes every failure from here on.
/// Also keeps what a test presses from opening a browser or the system settings.
pub fn watch_failures() {
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        log::set_logger(&Failures).expect("no other logger in a test");
        log::set_max_level(log::LevelFilter::Error);
        // SAFETY: every test waits here before it starts a thread of its own.
        unsafe { std::env::set_var("RUSTCUA_NO_BROWSER", "1") };
    });
}

/// Fails the test if a part of the UI did, its own or that of a test beside it.
pub fn no_failures() {
    let failed = std::mem::take(&mut *FAILED.lock().unwrap_or_else(PoisonError::into_inner));
    assert!(failed.is_empty(), "parts of the UI failed: {failed:#?}");
}

pub struct Running {
    pub ui: Headless,
    pub app: DesktopApp,
    pub dir: tempfile::TempDir,
    // After the UI, which runs commands on it until it is gone.
    _runtime: tokio::runtime::Runtime,
}

/// The desktop the app is for.
pub fn desktop() -> Environment {
    Environment {
        os: if cfg!(target_os = "macos") { Os::MacOs } else { Os::Windows },
        idiom: Idiom::Desktop,
        // A test waits for what is shown, not for how it comes in.
        reduce_motion: true,
        ..Environment::default()
    }
}

/// The settings open at `page`, with `config` on disk.
pub fn settings_at(page: Page, config: &str) -> Running {
    let dir = tempfile::tempdir().unwrap();
    if !config.is_empty() {
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
    }
    settings_in(dir, page)
}

/// The settings open at `page`, over what is in `dir`.
pub fn settings_in(dir: tempfile::TempDir, page: Page) -> Running {
    watch_failures();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut state = DesktopAppState::with_config_dir(dir.path().to_owned());
    state.auto_spawn_embedded_daemon = false;
    let app = DesktopApp::new(state, runtime.handle().clone());
    let backend = app.clone();
    let root = Root::new::<Settings>(move || SettingsProps {
        backend: backend.clone().into(),
        page: page.id().into(),
    })
    .capabilities(kiki_dive::capabilities());
    let mut ui = Headless::start(EngineConfig {
        viewport: Size::new(px(980.0), px(680.0)),
        environment: desktop(),
        ..EngineConfig::new(root)
    })
    .unwrap();
    // The first frame comes after the engine has started.
    ui.wait_until("the settings", Duration::from_secs(20), |screen| {
        !screen.texts().is_empty()
    })
    .unwrap();
    Running {
        ui,
        app,
        dir,
        _runtime: runtime,
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            no_failures();
        }
    }
}

impl Running {
    pub fn config_path(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }

    /// Keeps the settings (`config.toml`), or the keys and what is stored with
    /// them (`env`), from being written until dropped.
    pub fn hold(&self, file: &str) -> File {
        let lock = File::create(self.dir.path().join(format!("{file}.lock"))).unwrap();
        lock.lock().unwrap();
        lock
    }

    /// Leaves the page for one where nothing is under way.
    pub fn leave(&mut self) -> Result<(), String> {
        self.ui.press("role:button[外观与提示]")?;
        self.ui.wait_for("role:header[外观与提示]")
    }

    /// Whether the keys, and what is stored with them, can be written at all.
    pub fn keys_work(&self, work: bool) {
        let env = self.dir.path().join("env");
        if work {
            fs::remove_dir(env).unwrap();
        } else {
            let _ = fs::remove_file(&env);
            fs::create_dir(env).unwrap();
        }
    }

    /// Waits until what is saved on disk passes `check`.
    pub fn wait_saved(&self, what: &str, check: impl Fn(&AppConfig) -> bool) {
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < until {
            // The backend reads the file each time.
            if self.config_path().exists() && check(&self.app.load_config()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "never saved: {what}\non disk:\n{}\non screen:\n{:#?}",
            std::fs::read_to_string(self.config_path()).unwrap_or_default(),
            self.ui.screen().texts()
        );
    }
}
