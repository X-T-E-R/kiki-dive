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
    if args.get(1).is_some_and(|arg| arg == "--cli") {
        #[cfg(windows)]
        attach_cli_console();
        return kiki_dive_cli::cli_entry::run_desktop_cli("kikidive", &args[2..]);
    }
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

#[cfg(windows)]
fn attach_cli_console() {
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType},
        System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE,
            STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        },
    };

    // SAFETY: At startup, before threads or stdio are initialized, retain the inherited
    // non-console handles (including NUL) across AttachConsole's std handle replacement.
    unsafe {
        let redirected = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|stream| {
            let handle = GetStdHandle(stream);
            let mut mode = 0;
            (!handle.is_null()
                && handle != INVALID_HANDLE_VALUE
                && GetFileType(handle) != FILE_TYPE_UNKNOWN
                && GetConsoleMode(handle, &mut mode) == 0)
                .then_some((stream, handle))
        });
        if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            for (stream, handle) in redirected.into_iter().flatten() {
                SetStdHandle(stream, handle);
            }
        }
    }
}
