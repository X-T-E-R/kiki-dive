//! Shared by the integration tests.

use std::{path::Path, sync::Arc};

use kiki_dive_runtime::{
    audio::AudioBackend, config::AppConfig, daemon::DaemonServer, desktop::FakeDesktop, overlay::HudOptions,
};
use kiki_desktop_core::commands::{DesktopAppState, DesktopConfigSnapshot, change_config_core, change_config_impl};
use kiki_dive_cli::resident_daemon::{Backends, launch_resident_daemon_with_backends};

/// The service as the app (`embedded`) or the command line runs it, on a pretend
/// desktop and without windows.
#[allow(dead_code)]
pub async fn launch_daemon(
    cfg: &AppConfig,
    config_dir: &Path,
    embedded: bool,
    audio: Option<Arc<dyn AudioBackend>>,
) -> DaemonServer {
    launch_resident_daemon_with_backends(
        cfg.clone(),
        HudOptions::default(),
        Some(config_dir.to_path_buf()),
        config_dir.join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME),
        true,
        embedded,
        Backends {
            audio,
            desktop: Some(Arc::new(FakeDesktop::new())),
            ..Backends::default()
        },
    )
    .await
    .expect("launch the service")
}

/// Runs the test `name` of the calling file again, in a process of its own that has
/// `vars` set. Set in this one, they would be so for every test running beside it.
#[allow(dead_code)]
pub fn run_alone(name: &str, vars: &[(&str, &std::ffi::OsStr)]) {
    let mut test = std::process::Command::new(std::env::current_exe().expect("this test"));
    test.args(["--exact", name, "--nocapture"]).envs(vars.iter().copied());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut test, 0x0800_0000);
    let output = test.output().expect("run it again");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && said.contains("1 passed"),
        "{said}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Replaces the whole saved configuration. The app never does this; tests use it
/// to put a configuration in place.
#[allow(dead_code)]
pub fn save_app_config_core(
    state: &DesktopAppState,
    cfg: &AppConfig,
) -> Result<DesktopConfigSnapshot, String> {
    let cfg = cfg.clone();
    change_config_core(state, |current| {
        *current = cfg;
        Ok(())
    })
}

/// [`save_app_config_core`], then has the running service take it all. A part
/// the service did not take is an error.
#[allow(dead_code)]
pub async fn save_app_config_and_notify(
    state: &DesktopAppState,
    cfg: &AppConfig,
) -> Result<DesktopConfigSnapshot, String> {
    let cfg = cfg.clone();
    let receipt = change_config_impl(state, None, |current| {
        *current = cfg;
        Ok(())
    })
    .await?;
    if receipt.not_applied.is_empty() {
        Ok(receipt.snapshot)
    } else {
        Err(receipt.not_applied.join("；"))
    }
}
