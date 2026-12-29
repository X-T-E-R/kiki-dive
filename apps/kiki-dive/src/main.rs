//! Kiki Dive's desktop executable.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "macos")]
use nsh_platform_macos as platform;
#[cfg(target_os = "windows")]
use nsh_platform_windows as platform;

use std::{process::ExitCode, time::Duration};

use kiki_desktop_core::{DesktopApp, commands::DesktopAppState, init_desktop_logging};

/// How long background work may take to stop once the windows are gone.
const STOP_WITHIN: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    // SkyDive runs its media worker as this executable.
    if let Some(done) = kiki_desktop_core::run_as_worker(&args) {
        return done;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("Kiki Dive could not start: {err}");
            return ExitCode::FAILURE;
        }
    };
    let state = DesktopAppState::new();
    let log = init_desktop_logging(&state.config_dir);
    tracing::info!(
        config_dir = %state.config_dir.display(),
        ipc_endpoint = %state.ipc_endpoint.display(),
        log = %log.display(),
        "desktop_boot_start"
    );
    let appearance = kiki_dive::appearance(state.load_config().ui.theme);
    let data_dir = state.config_dir.join("ui");
    let app = DesktopApp::new(state, runtime.handle().clone());

    let backend = app.clone();
    let root = platform::Root::new::<kiki_dive::App>(move || kiki_dive::AppProps {
        backend: backend.clone().into(),
    })
    .capabilities(kiki_dive::capabilities());
    let exit_code = platform::run_app(
        platform::AppSource::Rust(root),
        platform::AppOptions {
            title: "Kiki Dive".to_owned(),
            app_id: "dev.kikidive.desktop".to_owned(),
            size: (980, 680),
            appearance,
            data_dir: Some(data_dir),
            #[cfg(target_os = "windows")]
            single_instance: true,
            ..Default::default()
        },
    );

    runtime.block_on(app.shutdown_embedded_daemon_async());
    runtime.shutdown_timeout(STOP_WITHIN);
    tracing::info!(?exit_code, "desktop_exit");
    exit_code
}
