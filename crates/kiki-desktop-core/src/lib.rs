//! The Kiki Dive desktop backend, without any UI.
//!
//! State, commands, settings, the embedded service and voice models live here.
//! A UI creates a [`DesktopApp`], connects its windows ([`WindowHost`]),
//! follows [`DesktopEvent`]s and calls the functions in [`commands`],
//! [`voice_commands`] and [`session_trace`].

pub mod assistant_power;
pub mod capsule;
pub mod commands;
pub mod host;
pub mod mic_test;
pub mod plugins;
pub mod session_trace;
pub mod skydive_oauth;
#[cfg(test)]
mod test_support;
pub mod tray;
pub mod voice_commands;
pub mod voice_models;

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub use host::{
    CapsulePlacement, DesktopApp, DesktopEvent, DesktopEvents, PluginOverlaySpec, Received,
    SettingsTarget, WindowHost,
};

use crate::plugins::PluginHost;

/// At this size `run/desktop.log` starts over; the one before stays as `desktop.log.1`.
pub const DESKTOP_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

struct RotatingLogFile {
    path: PathBuf,
    max_bytes: u64,
    inner: Mutex<Option<File>>,
}

impl RotatingLogFile {
    fn new(path: PathBuf, max_bytes: u64) -> Self {
        let file = open_log_append(&path).ok();
        Self {
            path,
            max_bytes,
            inner: Mutex::new(file),
        }
    }

    fn write_bytes(&self, buf: &[u8]) -> io::Result<usize> {
        let sanitized: std::borrow::Cow<'_, [u8]> = match std::str::from_utf8(buf) {
            Ok(text) => {
                let redacted = rust_cua::redact::redact_text(text);
                if redacted == text {
                    std::borrow::Cow::Borrowed(buf)
                } else {
                    std::borrow::Cow::Owned(redacted.into_bytes())
                }
            }
            Err(_) => {
                let lossy = String::from_utf8_lossy(buf);
                std::borrow::Cow::Owned(rust_cua::redact::redact_text(&lossy).into_bytes())
            }
        };
        let payload = sanitized.as_ref();
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("log mutex poisoned"))?;
        let needs_rotate = guard
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .is_some_and(|meta| meta.len().saturating_add(payload.len() as u64) > self.max_bytes);
        if needs_rotate {
            *guard = None;
            let rotated = rotated_log_path(&self.path);
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(&self.path, &rotated);
        }
        if guard.is_none() {
            *guard = open_log_append(&self.path).ok();
        }
        if let Some(file) = guard.as_mut() {
            file.write_all(payload)?;
            let _ = file.flush();
            Ok(buf.len())
        } else {
            Ok(buf.len())
        }
    }
}

fn rotated_log_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

fn open_log_append(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

#[derive(Clone)]
struct DesktopLogMakeWriter(Arc<RotatingLogFile>);

struct DesktopLogWriter(Arc<RotatingLogFile>);

impl Write for DesktopLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_bytes(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for DesktopLogMakeWriter {
    type Writer = DesktopLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        DesktopLogWriter(Arc::clone(&self.0))
    }
}

fn build_desktop_log_subscriber(log_path: PathBuf, max_bytes: u64) -> impl tracing::Subscriber + Send + Sync {
    let writer = DesktopLogMakeWriter(Arc::new(RotatingLogFile::new(log_path, max_bytes)));
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(false)
        .with_target(true)
        .with_writer(writer)
        .finish()
}

/// Sends everything the app logs to `run/desktop.log`: its own events, what its
/// libraries write through `log` (the UI toolkit among them), and panics, which
/// an app without a console would otherwise take with it.
pub fn init_desktop_logging(config_dir: &Path) -> PathBuf {
    use tracing_subscriber::util::SubscriberInitExt;

    rust_cua::redact::sync_redacted_secrets_from_dir(config_dir);
    let log_path = config_dir.join("run").join("desktop.log");
    let _ = build_desktop_log_subscriber(log_path.clone(), DESKTOP_LOG_MAX_BYTES).try_init();
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        tracing::error!(
            thread = std::thread::current().name().unwrap_or("unnamed"),
            "panic: {panic}"
        );
        report(panic);
    }));
    log_path
}

/// Runs as a helper process of the app when `args` ask for one: SkyDive starts
/// its media worker from the app's own executable. `None`: this is the app.
#[must_use]
pub fn run_as_worker(args: &[String]) -> Option<std::process::ExitCode> {
    if !args
        .get(1)
        .is_some_and(|arg| rust_cua::skydive_cli::is_worker_bootstrap_arg(arg))
    {
        return None;
    }
    let worked = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())
        .and_then(|runtime| {
            runtime
                .block_on(rust_cua::skydive_cli::run_worker_main(&args[1..]))
                .map_err(|err| err.to_string())
        });
    Some(match worked {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("skydive rtc worker error: {err}");
            std::process::ExitCode::FAILURE
        }
    })
}

/// Starts what runs behind the windows. Call once, after
/// [`DesktopApp::connect_windows`].
///
/// The service starts alongside, so windows never wait for it. What fails is
/// logged and shown on the assistant; the app stays usable.
pub async fn start(app: &DesktopApp) {
    let (cfg, legacy_fallback, load_error) = app.load_config_checked();
    if !app.config_path().exists() && !legacy_fallback && load_error.is_none() {
        if let Err(err) = app.save_config(&cfg) {
            tracing::warn!("initial configuration was not written: {err}");
        }
    }

    let service = app.clone();
    app.spawn(async move {
        if let Err(err) = service.ensure_embedded_daemon(Some(&service)).await {
            tracing::warn!("embedded local daemon startup warning: {err}");
        }
    });

    commands::emit_assistant_snapshot(app, app, &app.assistant_power.snapshot());
    if cfg.ui.capsule_visible {
        let state = capsule::current_state(app);
        if let Err(err) = capsule::show(app, state.mode, state.anchor, None, state.position, false) {
            commands::surface_action_error(app, &format!("悬浮块未能显示：{err}"));
        }
    }
    if let Err(err) =
        PluginHost::new(app.config_dir.clone()).sync_overlay_windows(app, &cfg.ui.plugins)
    {
        tracing::warn!("plugin overlays were not mounted: {err}");
    }

    if load_error.is_none() {
        session_trace::spawn_auto_session_cleanup(app);
    }
}

#[cfg(test)]
mod logging_tests {
    use super::*;

    #[test]
    fn rotating_log_file_rotates_when_exceeding_max_bytes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let log_path = tmp.path().join("run").join("desktop.log");
        let writer = RotatingLogFile::new(log_path.clone(), 64);
        writer.write_bytes(b"first-line-0123456789012345678901234567890123456789\n").unwrap();
        writer.write_bytes(b"second-line-triggers-rotation-01234567890123456789\n").unwrap();

        let rotated = rotated_log_path(&log_path);
        assert!(rotated.exists(), "expected rotated .1 file");
        assert!(
            fs::read_to_string(&rotated)
                .unwrap()
                .contains("first-line-")
        );
        assert!(
            fs::read_to_string(&log_path)
                .unwrap()
                .contains("second-line-triggers-rotation-")
        );
    }
}
