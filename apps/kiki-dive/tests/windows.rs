//! The windows the backend asks for, on the headless desktop. What only the real
//! window system does (pixels, see-through, focus) is checked on a real one.

mod support;

use std::time::Duration;

use kiki_desktop_core::{DesktopApp, commands::DesktopAppState};
use kiki_dive::{App, AppProps};
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;

#[test]
fn the_app_opens_its_settings_and_the_capsule() -> Result<(), String> {
    support::watch_failures();
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut state = DesktopAppState::with_config_dir(dir.path().to_owned());
    state.auto_spawn_embedded_daemon = false;
    let app = DesktopApp::new(state, runtime.handle().clone());
    let backend = app.clone();
    let root = Root::new::<App>(move || AppProps {
        backend: backend.clone().into(),
    })
    .capabilities(kiki_dive::capabilities());
    let mut config = EngineConfig::new(root);
    config.environment = support::desktop();
    let mut ui = Headless::start(config).map_err(|err| err.to_string())?;
    let mut opened = |id: &str| {
        for _ in 0..250 {
            if ui.window_state(id)?.is_some() {
                return Ok(());
            }
            ui.wait(Duration::from_millis(20))?;
        }
        Err(format!("the window `{id}` never opened: {:?}", ui.window_ids()?))
    };
    opened("settings")?;
    // Shown at the start, as the settings say by default.
    assert!(app.load_config().ui.capsule_visible);
    opened("capsule")?;
    support::no_failures();
    Ok(())
}
