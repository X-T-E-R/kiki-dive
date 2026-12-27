//! Compatibility shim for the legacy `deskdive` binary.
//!
//! `apps/rust-cua` is the canonical W2 Form B single-binary entrypoint
//! (`rust-cua`). This binary stays buildable until `WU-0.1` removes
//! `[[bin]] deskdive` from the root `Cargo.toml` during W2 merge.
//!
//! Local launch and attach both route strictly through the single E1 service
//! on `default_ipc_endpoint()`: a client command either attaches to the running
//! daemon or starts it first. The legacy branch that claimed a writable
//! desktop directly from `run`/`mcp`/`bench` has been removed.

use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use deskdive::{
    audio, bench,
    cli::{
        Cli, Command, DaemonCommand, DaemonProcess, ExitStatusCode, bare_command, dispatch_config,
        dispatch_credentials, dispatch_management, dispatch_provider, dispatch_record,
        dispatch_session, dispatch_uplink, ipc_error_exit, ipc_output, machine_error,
        print_result_localized,
    },
    config::{
        AppConfig, CredentialsStore, EnvFileStore, MemoryStore, default_config_dir,
        load_app_config_announced,
    },
    control::{self, ControlHandle, ControlRuntime, DesktopClaim, ExecutionMode},
    daemon::{
        DaemonIpc, DaemonServer, IpcRequest, IpcResponse, LocalIpcClient, default_ipc_endpoint,
        watch::Watcher,
    },
    desktop,
    host::{HostError, IpcHost},
    i18n::{I18nCatalog, Locale, MsgKey},
    mcp,
    models::{
        BrainPlan, Catalog, DecisionPlan, ModelBundle, ModelError, RoutePlan, SessionMeter,
        routing::RoutingConfig,
    },
    overlay::{self, Overlay},
    recording,
    telemetry::JsonlLedger,
    tui,
};
use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};

mod doctor;
#[expect(
    dead_code,
    reason = "legacy local ControlHandle loop retired; the binary attaches to E1"
)]
mod interactive;

type Error = Box<dyn std::error::Error + Send + Sync>;

fn default_toml_path() -> Result<PathBuf, Error> {
    Ok(default_config_dir()
        .ok_or("Home directory unavailable")?
        .join("deskdive.toml"))
}

#[cfg(any(target_os = "macos", test))]
fn needs_appkit(cli: &Cli) -> bool {
    match &cli.command {
        Some(Command::Mcp {
            print_config,
            headless,
        }) => !print_config && !headless,
        Some(Command::Run { headless, .. }) => !headless,
        Some(Command::Doctor { .. })
        | Some(Command::SelfCheck)
        | Some(Command::Daemon(deskdive::cli::DaemonCommand::Run)) => true,
        Some(Command::Bench { gui, .. }) => *gui,
        _ => false,
    }
}

fn cli_routes(cli: &Cli) -> Result<RoutingConfig, Error> {
    let text_only = matches!(
        cli.command,
        Some(Command::Run {
            text_only: true,
            ..
        })
    );
    let mut config = match &cli.config {
        Some(file) => RoutingConfig::from_file(file)?,
        None if matches!(
            cli.command,
            Some(Command::Run { .. } | Command::Doctor { .. } | Command::Daemon(DaemonCommand::Run))
        ) =>
        {
            RoutingConfig::interactive(text_only)
        }
        None => RoutingConfig::default(),
    };
    if text_only {
        config.routing.speech = "disabled".into();
    }
    Ok(config)
}

/// Broken entries run on defaults. Each is named on stderr, which is also the
/// daemon log, so that a dropped setting never goes unnoticed.
fn load_settings(path: &std::path::Path) -> Result<AppConfig, Error> {
    Ok(load_app_config_announced(path)?.config)
}

/// Writes log events without the credentials they may quote.
struct Redacted<W>(W);

impl<W: io::Write> io::Write for Redacted<W> {
    // The formatter hands over one complete event per call.
    fn write(&mut self, event: &[u8]) -> io::Result<usize> {
        self.0
            .write_all(redacted(&String::from_utf8_lossy(event)).as_bytes())?;
        Ok(event.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn redacted(text: &str) -> String {
    cua_contract::sanitize_preserving_whitespace(text, true)
}

fn cli_app_config(cli: &Cli) -> Result<AppConfig, Error> {
    let text_only = matches!(
        cli.command,
        Some(Command::Run {
            text_only: true,
            ..
        })
    );
    let mut config = if let Some(file) = &cli.config {
        load_settings(file)?
    } else if let Ok(default_file) = default_toml_path()
        && default_file.exists()
    {
        load_settings(&default_file)?
    } else {
        deskdive::config::legacy::normalize_v03(&cli_routes(cli)?)?
    };
    if text_only || matches!(cli.command, Some(Command::Bench { .. })) {
        config.routing.speech = deskdive::config::RoleRoute::Named("disabled".into());
    }
    Ok(config)
}

fn management_app_config(cli: &Cli) -> Result<(PathBuf, AppConfig), Error> {
    if let Some(file) = &cli.config {
        let abs = std::path::absolute(file)?;
        return Ok((abs.clone(), load_settings(&abs)?));
    }
    let path = default_toml_path()?;
    let app = if path.exists() {
        load_settings(&path)?
    } else {
        AppConfig::default()
    };
    Ok((path, app))
}

fn run_dir() -> io::Result<PathBuf> {
    Ok(default_config_dir()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "run directory"))?
        .join("run"))
}

fn sanitized_id(value: &str) -> String {
    let mut out: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.:".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || !out.as_bytes()[0].is_ascii_alphanumeric() {
        out.insert(0, 'x');
    }
    out.truncate(96);
    out
}

fn desktop_claim(app: &AppConfig) -> Result<Option<DesktopClaim>, Error> {
    if app.control.execution_mode >= ExecutionMode::DryRun {
        return Ok(None);
    }
    let legacy_runtime = deskdive::config::default_config_dir().map(|dir| dir.join("run"));
    Ok(Some(DesktopClaim::try_acquire_domain_with_legacy(
        &deskdive::control::InputDomain::local_desktop(),
        legacy_runtime.as_deref(),
    )?))
}

/// A tool server has no speech or Brain turns. The resident host can also
/// supervise local work while an optional cloud route is unconfigured.
fn configure_host_roles(
    app: &mut AppConfig,
    store: &EnvFileStore,
    mcp: bool,
) -> Result<(), ModelError> {
    if mcp {
        app.routing.speech = "disabled".into();
        app.routing.brain = "disabled".into();
    }
    let mut routing = app.routing.clone();
    for (role, route, fallback) in [
        ("brain", &mut routing.brain, "disabled"),
        ("speech", &mut routing.speech, "disabled"),
        ("decide", &mut routing.decide, "local"),
        ("motor", &mut routing.motor, "direct"),
        ("verify", &mut routing.verify, "os"),
    ] {
        let Some(provider) = app.active_provider(role, route)? else {
            continue;
        };
        match store.resolve(&provider) {
            Ok(_) => continue,
            Err(ModelError::MissingEnv { .. }) => {
                tracing::warn!(
                    role,
                    fallback,
                    "Missing credential, using built-in route for this session"
                );
                *route = fallback.into();
            }
            Err(error) => return Err(error),
        }
    }
    app.routing = routing;
    if app.routing.brain.provider() == "disabled" && app.routing.speech.provider() == "passthrough"
    {
        app.routing.speech = "disabled".into();
    }
    Ok(())
}

fn bind_runtime(
    app: &AppConfig,
    store: &EnvFileStore,
    ledger: Arc<JsonlLedger>,
) -> Result<(ModelBundle, ControlRuntime, DecisionPlan), ModelError> {
    let plan = RoutePlan::resolve(app, &Catalog::builtin())?;
    let meter = SessionMeter::new(app.control.max_session_micro_usd);
    meter.set_usage_sink(deskdive::telemetry::usage::auxiliary_usage_sink(
        ledger.clone(),
    ));
    let mut models = plan.bind(app, store, Some(meter.clone()))?;
    models.speech =
        deskdive::models::speech::with_eot(models.speech, app.control.speech_eot.as_ref())?;
    let (provider, model, tariff) = match &plan.brain {
        BrainPlan::Remote(route) => (
            route.engine.as_str(),
            route.model.as_deref().unwrap_or("unknown"),
            route.tariff,
        ),
        BrainPlan::Disabled => ("disabled", "unknown", None),
    };
    let runtime = ControlRuntime {
        pricing: Some(Arc::new(move |usage| {
            tariff.map(|rate| rate.quote_micro_usd(&usage))
        })),
        session_meter: Some(meter),
        telemetry: Some((ledger, sanitized_id(provider), sanitized_id(model))),
        ..Default::default()
    };
    Ok((models, runtime, plan.decide))
}

/// Start the single E1 service. Only `deskdive daemon run` reaches this path.
async fn launch_daemon(
    app: AppConfig,
    hud: overlay::HudOptions,
    config_path: PathBuf,
) -> Result<DaemonServer, Error> {
    let claim = desktop_claim(&app)?;
    let root = default_config_dir().ok_or("Home directory unavailable")?;
    let store = EnvFileStore::new(root.join("env"));
    let mut app = app;
    configure_host_roles(&mut app, &store, false)?;
    #[cfg(target_os = "linux")]
    if let Some(gap_ms) = app.control.x11_repeat_key_gap_ms {
        deskdive::desktop::X11Desktop::set_repeat_key_gap_ms(gap_ms);
    }
    let desktop = desktop::platform_desktop()?;
    let ledger = Arc::new(JsonlLedger::new(root.join("telemetry"))?);
    let (models, runtime, decision) = bind_runtime(&app, &store, ledger.clone())?;
    let overlay_backend: Arc<dyn Overlay> = overlay::platform_overlay_with_options(hud.clone())?;
    let audio_tap = audio::AudioTap::new();
    let audio_device = if models.capabilities.speech_input || models.capabilities.brain_audio_output
    {
        match audio::platform_audio_with_tap(Some(audio_tap.clone())) {
            Ok(device) => Some(device),
            Err(error) => {
                tracing::warn!("Daemon audio unavailable: {error}");
                None
            }
        }
    } else {
        None
    };
    let recording_controller = recording::RecordingController::new(
        app.recording.clone(),
        app.control.monitor_id.clone(),
        Some(audio_tap),
    );
    let build_watcher = {
        let meter = runtime
            .session_meter
            .clone()
            .unwrap_or_else(|| SessionMeter::new(app.control.max_session_micro_usd));
        let (decider, desktop, overlay) = (
            models.decider.clone(),
            desktop.clone(),
            overlay_backend.clone(),
        );
        move |app: &AppConfig| {
            app.watch.enabled.then(|| {
                Watcher::new(
                    app,
                    decision.clone(),
                    meter.clone(),
                    decider.clone(),
                    desktop.clone(),
                    overlay.clone(),
                )
            })
        }
    };
    let watcher = build_watcher(&app);
    let control_handle = ControlHandle::start_with_runtime(
        control::ControlConfig::from(&app),
        desktop.clone(),
        overlay_backend.clone(),
        audio_device.clone(),
        models.clone(),
        runtime,
    )
    .await?;
    let mut server = DaemonServer::new_with_options(
        control_handle,
        overlay_backend,
        config_path,
        &app,
        ledger,
        Some(&hud),
        Some(deskdive::tray::platform_tray()),
        claim,
        Some(desktop),
    )?;
    server = server
        .with_recording(recording_controller)
        .with_watcher_factory(move |app| Ok(build_watcher(app)));
    if let Some(watcher) = watcher {
        server = server.with_watcher(watcher);
    }
    if let Some(audio_device) = audio_device {
        server = server.with_voice_device(audio_device);
    }
    Ok(server)
}

fn read_daemon_logs() -> io::Result<Vec<String>> {
    let log_path = run_dir()?.join("daemon.log");
    let file = match std::fs::File::open(log_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut lines = VecDeque::with_capacity(200);
    for line in io::BufReader::new(file).lines() {
        // Lines may predate the redacting writer.
        let line = redacted(&line?);
        if lines.len() == 200 {
            lines.pop_front();
        }
        lines.push_back(line);
    }
    Ok(lines.into_iter().collect())
}

struct LocalDaemonProcess {
    config: Option<PathBuf>,
    locale: Option<deskdive::i18n::Locale>,
    hud_anchor: Option<deskdive::config::HudAnchor>,
    hud_style: Option<deskdive::config::HudStyle>,
    skin: Option<deskdive::config::SkinId>,
    hud_top_offset: u32,
    hud_scale: Option<f32>,
    #[cfg(target_os = "linux")]
    session: Option<deskdive::session::Session>,
    hud: overlay::HudOptions,
    app: AppConfig,
    config_path: PathBuf,
}

impl LocalDaemonProcess {
    fn from_cli(cli: &Cli, app: AppConfig, config_path: PathBuf) -> Self {
        Self {
            config: cli.config.clone(),
            locale: cli.locale,
            hud_anchor: cli.hud_anchor,
            hud_style: cli.hud_style,
            skin: cli.skin.clone(),
            hud_top_offset: cli.hud_top_offset,
            hud_scale: cli.hud_scale,
            #[cfg(target_os = "linux")]
            session: cli.session,
            hud: cli.hud_options(&app),
            app,
            config_path,
        }
    }

    async fn run_until_signal(&self) -> Result<Option<ExitStatusCode>, Error> {
        let server = launch_daemon(
            self.app.clone(),
            self.hud.clone(),
            self.config_path.clone(),
        )
        .await?;
        let signal = deskdive::daemon::run_server_until_signal(default_ipc_endpoint(), server)
            .await?;
        Ok(signal.map(|sig| match sig {
            deskdive::daemon::ShutdownSignal::SigInt => ExitStatusCode::SigInt,
            deskdive::daemon::ShutdownSignal::SigTerm => ExitStatusCode::SigTerm,
        }))
    }
}

impl DaemonProcess for LocalDaemonProcess {
    fn run(&self) -> futures::future::BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            self.run_until_signal().await.map_err(io::Error::other)?;
            Ok(())
        })
    }

    fn start(&self) -> io::Result<u32> {
        let exe = std::env::current_exe()?;
        let dir = run_dir()?;
        fs_ensure_private_dir(&dir)?;
        let log_path = dir.join("daemon.log");
        let log_out = open_private_log(&log_path)?;
        let log_err = log_out.try_clone()?;
        let log_start = log_out.metadata()?.len();
        let mut cmd = std::process::Command::new(exe);
        if let Some(cfg) = &self.config {
            cmd.args(["--config"]).arg(cfg);
        }
        if let Some(locale) = self.locale {
            cmd.args(["--locale", locale.tag()]);
        }
        if let Some(anchor) = self.hud_anchor
            && let Ok(value) = serde_json::to_value(anchor)
            && let Some(text) = value.as_str()
        {
            cmd.args(["--hud-anchor", text]);
        }
        if let Some(style) = self.hud_style
            && let Ok(value) = serde_json::to_value(style)
            && let Some(text) = value.as_str()
        {
            cmd.args(["--hud-style", text]);
        }
        if let Some(skin) = &self.skin {
            cmd.args(["--skin", skin.as_str()]);
        }
        if self.hud_top_offset != overlay::DEFAULT_TOP_OFFSET {
            cmd.args(["--hud-top-offset", &self.hud_top_offset.to_string()]);
        }
        if let Some(scale) = self.hud_scale {
            cmd.args(["--hud-scale", &scale.to_string()]);
        }
        #[cfg(target_os = "linux")]
        if let Some(session) = self.session {
            cmd.args(["--session", session.id()]);
        }
        cmd.args(["daemon", "run"])
            .stdin(std::process::Stdio::null())
            .stdout(log_out)
            .stderr(log_err);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::Foundation::{
                HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
            };

            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
            }

            // Inheriting the launcher's pipe writers keeps the UI waiting for EOF.
            for stream in [-10i32, -11, -12] {
                // SAFETY: GetStdHandle only reads the process standard handle table.
                let handle = unsafe { GetStdHandle(stream as u32) };
                if !handle.is_null()
                    && handle != INVALID_HANDLE_VALUE
                    // SAFETY: handle came from GetStdHandle. Clearing the inherit
                    // flag keeps a spawned service from holding the caller's pipes.
                    && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            cmd.creation_flags(0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        }
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let probe = std::thread::spawn(move || -> io::Result<()> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let client = LocalIpcClient::connect_default();
            while std::time::Instant::now() < deadline {
                if let Some(status) = child.try_wait()? {
                    return Err(deskdive::cli::early_exit(status, &log_path, log_start));
                }
                if let Ok(IpcResponse::Status(status)) =
                    rt.block_on(client.request(IpcRequest::Status))
                    && status.instance.as_ref().is_some_and(|meta| {
                        meta.pid == pid
                            && meta.protocol_version == deskdive::host::IPC_PROTOCOL_VERSION
                    })
                {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            child.kill()?;
            child.wait()?;
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "daemon did not become ready",
            ))
        });
        probe
            .join()
            .map_err(|_| io::Error::other("probe panicked"))??;
        Ok(pid)
    }

    fn logs(&self) -> io::Result<Vec<String>> {
        read_daemon_logs()
    }
}

fn fs_ensure_private_dir(dir: &std::path::Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn open_private_log(path: &std::path::Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Attach to the resident E1 service, starting it on demand when absent.
async fn ensure_e1_host(
    cli: &Cli,
    app: &AppConfig,
    config_path: PathBuf,
) -> Result<IpcHost, Error> {
    if let Some(host) = IpcHost::attach(Arc::new(LocalIpcClient::connect_default())).await? {
        return Ok(host);
    }
    let process = LocalDaemonProcess::from_cli(cli, app.clone(), config_path);
    process.start()?;
    IpcHost::attach(Arc::new(LocalIpcClient::connect_default()))
        .await?
        .ok_or_else(|| {
            "The local service started but did not answer. Check `deskdive daemon logs`.".into()
        })
}

#[derive(Debug)]
struct ExitCodeError {
    code: ExitStatusCode,
    announce: bool,
}

impl std::fmt::Display for ExitCodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&deskdive::cli::machine_error(self.code))
    }
}

impl std::error::Error for ExitCodeError {}

// IPC and onboarding commands must keep working without a readable configuration.
fn output_locale(cli: &Cli) -> Locale {
    if cli.json {
        return Locale::En;
    }
    cli.locale.unwrap_or_else(|| {
        management_app_config(cli)
            .map(|(_, app)| cli.hud_options(&app).locale)
            .unwrap_or_else(|_| Locale::detect_system())
    })
}

fn record_error(cli: &Cli, code: &str, message: &str) -> Result<(), Error> {
    if cli.json {
        let value = serde_json::json!({"ok":false, "error":code, "detail":message});
        print_result_localized(&value, true, Locale::En)?;
    } else {
        let key = match code {
            "no_ffmpeg" => MsgKey::RecNoFfmpeg,
            "clean_unsupported" => MsgKey::RecCleanUnsupported,
            "disk_full" => MsgKey::RecDiskFull,
            "not_active" => MsgKey::RecOff,
            "already_active" => MsgKey::CliBlocked,
            "permission_denied" => MsgKey::TuiPermissionDenied,
            "unavailable" => MsgKey::RecUnavailable,
            _ => MsgKey::RecNoticeFailed,
        };
        eprintln!(
            "{} ({code})",
            I18nCatalog::new(output_locale(cli)).text(key)
        );
    }
    Err(Box::new(ExitCodeError {
        code: ipc_error_exit(code),
        announce: false,
    }))
}

fn interrupted() -> Error {
    Box::new(ExitCodeError {
        code: ExitStatusCode::SigInt,
        announce: true,
    })
}

async fn execute(mut cli: Cli) -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    let requested_session = cli.session.map(|s| match s {
        deskdive::session::Session::X11 => "x11".to_owned(),
        deskdive::session::Session::Wayland => "wayland".to_owned(),
    });
    #[cfg(not(target_os = "linux"))]
    let requested_session: Option<String> = None;
    #[cfg(target_os = "linux")]
    {
        if cli.forget_session {
            match deskdive::session::forget()? {
                true => eprintln!("Forgot the saved display server choice."),
                false => eprintln!("No saved display server choice to forget."),
            }
        }
        if let Some(session) = cli.session {
            deskdive::session::set_requested(session);
        }
    }
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    if let Some(Command::Register { overwrite }) = &cli.command {
        let path = deskdive::desktop::kwin::register_current(*overwrite)?;
        print_result_localized(
            &serde_json::json!({"registered":path}),
            cli.json,
            output_locale(&cli),
        )?;
        return Ok(());
    }
    // These commands must work before onboarding and never start a desktop.
    match cli.command.take() {
        Some(Command::Credential(action)) => {
            let store = EnvFileStore::new(
                default_config_dir()
                    .ok_or("Home directory unavailable")?
                    .join("env"),
            );
            print_result_localized(
                &dispatch_credentials(&store, action)?,
                cli.json,
                output_locale(&cli),
            )?;
            return Ok(());
        }
        Some(Command::Config(action)) => {
            let hud_locale = output_locale(&cli);
            let path = cli.config.map_or_else(default_toml_path, Ok)?;
            let value = dispatch_config(&path, action)?;
            if !cli.json
                && let Some(diff) = value["diff"].as_str()
            {
                print!("{diff}");
            } else {
                print_result_localized(&value, cli.json, hud_locale)?;
            }
            return Ok(());
        }
        Some(Command::Provider(action)) => {
            let hud_locale = output_locale(&cli);
            let path = cli.config.map_or_else(default_toml_path, Ok)?;
            print_result_localized(
                &dispatch_provider(&path, action).await?,
                cli.json,
                hud_locale,
            )?;
            return Ok(());
        }
        command => cli.command = command,
    }
    if let Some(Command::Doctor { auth, all_routes }) = cli.command {
        let app = cli_app_config(&cli)?;
        let hud = cli.hud_options(&app);
        return doctor::run(&app, all_routes, auth, cli.json, hud).await;
    }
    if matches!(cli.command, Some(Command::Ui)) {
        let (config_path, app) = management_app_config(&cli)?;
        let config_root = default_config_dir().ok_or("Home directory unavailable")?;
        let ledger = JsonlLedger::new(config_root.join("telemetry"))?;
        let ipc = LocalIpcClient::connect_default();
        let hud = cli.hud_options(&app);
        return tui::run_with_session(&config_path, hud, requested_session, &ipc, &ledger).await;
    }
    match cli.command {
        Some(Command::Daemon(DaemonCommand::Logs)) => {
            let logs = read_daemon_logs().map_err(|_| ExitCodeError {
                code: ExitStatusCode::Runtime,
                announce: true,
            })?;
            print_result_localized(
                &serde_json::json!({"logs": logs}),
                cli.json,
                output_locale(&cli),
            )?;
            return Ok(());
        }
        Some(
            Command::Daemon(DaemonCommand::Status | DaemonCommand::Stop)
            | Command::Session(_)
            | Command::Uplink { .. }
            | Command::Record { .. },
        ) => {
            let ipc = LocalIpcClient::connect_default();
            let result = match cli.command.take() {
                Some(Command::Daemon(DaemonCommand::Status)) => {
                    ipc.request(IpcRequest::Status).await
                }
                Some(Command::Daemon(DaemonCommand::Stop)) => {
                    ipc.request(IpcRequest::Shutdown).await
                }
                Some(Command::Session(action)) => dispatch_session(&ipc, action).await,
                Some(Command::Record { action }) => match dispatch_record(&ipc, action).await {
                    Ok(IpcResponse::Error { code, message }) => {
                        return record_error(&cli, &code, &message);
                    }
                    reply => reply,
                },
                Some(Command::Uplink { action }) => {
                    dispatch_uplink(&ipc, action.unwrap_or_default()).await
                }
                _ => unreachable!(),
            };
            let value = ipc_output(result).map_err(|code| ExitCodeError {
                code,
                announce: true,
            })?;
            print_result_localized(&value, cli.json, output_locale(&cli))?;
            return Ok(());
        }
        _ => {}
    }
    if matches!(
        cli.command,
        Some(
            Command::Daemon(_)
                | Command::Memory { .. }
                | Command::Connect { .. }
                | Command::Disconnect { .. }
                | Command::Usage { .. }
                | Command::History { .. }
                | Command::SelfCheck
        )
    ) {
        let (config_path, app) = if matches!(cli.command, Some(Command::Daemon(DaemonCommand::Run)))
        {
            let path = match &cli.config {
                Some(path) => std::path::absolute(path)?,
                None => default_toml_path()?,
            };
            (path, cli_app_config(&cli)?)
        } else {
            management_app_config(&cli)?
        };
        let config_root = default_config_dir().ok_or("Home directory unavailable")?;
        let ledger = JsonlLedger::new(config_root.join("telemetry"))?;
        let memory_store = MemoryStore::new(&config_root, &app.memory.profile)?;
        let ipc = LocalIpcClient::connect_default();
        let process = LocalDaemonProcess::from_cli(&cli, app.clone(), config_path);
        let hud_locale = process.hud.locale;
        if matches!(cli.command, Some(Command::Daemon(DaemonCommand::Run))) {
            match process.run_until_signal().await {
                Ok(Some(code)) => {
                    return Err(Box::new(ExitCodeError {
                        code,
                        announce: false,
                    }));
                }
                Ok(None) => {
                    print_result_localized(
                        &serde_json::json!({"state":"stopped"}),
                        cli.json,
                        hud_locale,
                    )?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        match dispatch_management(&mut cli, &app, &ipc, &process, &ledger, &memory_store).await {
            Ok(Some(value)) => {
                print_result_localized(&value, cli.json, hud_locale)?;
                return Ok(());
            }
            Ok(None) => {}
            Err(err) => {
                let announce = err.json.is_none();
                if let Some(json) = err.json {
                    print_result_localized(&json, true, hud_locale)?;
                    eprintln!("{}", machine_error(err.code));
                } else if !cli.json
                    && let Some(detail) = err.detail
                {
                    eprintln!("{detail}");
                }
                return Err(Box::new(ExitCodeError {
                    code: err.code,
                    announce,
                }));
            }
        }
    }
    let app = cli_app_config(&cli)?;
    let command = cli.command.take().ok_or("Missing command")?;
    let config_path = match &cli.config {
        Some(path) => std::path::absolute(path)?,
        None => default_toml_path()?,
    };
    match command {
        Command::Run { prompt, .. } => {
            let host = ensure_e1_host(&cli, &app, config_path).await?;
            tracing::info!("Attached to the resident daemon IPC");
            let work = interactive::attached(&host, prompt);
            tokio::select! {
                result = work => result,
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    Err(interrupted())
                }
            }
        }
        Command::Mcp { .. } => {
            let host = ensure_e1_host(&cli, &app, config_path).await?;
            tracing::info!("MCP ready over resident daemon IPC");
            let work = async { Ok::<(), Error>(mcp::serve_stdio_over_ipc(&host).await?) };
            tokio::select! {
                result = work => result,
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    Err(interrupted())
                }
            }
        }
        Command::Bench { output, gui, .. } => {
            // Fails first if another process has the desktop.
            let attached = if gui {
                Some(ensure_e1_host(&cli, &app, config_path).await?)
            } else {
                None
            };
            let root = default_config_dir().ok_or("Home directory unavailable")?;
            let store = EnvFileStore::new(root.join("env"));
            let desktop = desktop::platform_desktop()?;
            let models = deskdive::models::routing::build_models_for_app(&app, &store)?;
            let capture = control::ControlConfig::from(&app).capture;
            let session = match &attached {
                Some(host) => bench::BenchSession::Attached(host, capture),
                None => bench::BenchSession::Observe(capture),
            };
            bench::run_benchmarks(&output, &*desktop, &models, Some(session)).await?;
            if cli.json {
                let mut report = std::fs::File::open(output.join(bench::SUMMARY_JSON))?;
                let mut stdout = io::stdout().lock();
                io::copy(&mut report, &mut stdout)?;
                writeln!(stdout)?;
            } else {
                print_result_localized(
                    &serde_json::json!({"path":output}),
                    false,
                    cli.hud_options(&app).locale,
                )?;
            }
            Ok(())
        }
        _ => Err("Unsupported command".into()),
    }
}

fn start(cli: Cli) -> Result<(), Error> {
    let runtime = tokio::runtime::Runtime::new()?;
    let owns_shutdown = matches!(
        cli.command,
        Some(
            Command::Daemon(DaemonCommand::Run)
                | Command::Run { .. }
                | Command::Mcp { .. }
                | Command::Bench { .. }
        )
    );
    let result = runtime.block_on(async move {
        tokio::select! {
            result = execute(cli) => result,
            signal = tokio::signal::ctrl_c(), if !owns_shutdown => {
                signal?;
                Err(interrupted())
            }
        }
    });
    // Tokio stdin may still have a blocking read in progress after SIGINT.
    runtime.shutdown_background();
    result
}

fn dispatch(mut cli: Cli) -> Result<(), Error> {
    if cli.command.is_none() {
        cli.command = Some(bare_command().map_err(|code| -> Error {
            Box::new(ExitCodeError {
                code,
                announce: false,
            })
        })?);
    }
    // Printing a config must not start AppKit, initialize a desktop, or read credentials.
    if let Some(Command::Mcp {
        print_config: true,
        headless,
    }) = cli.command
    {
        #[cfg(target_os = "linux")]
        if cli.forget_session {
            // Printing changes nothing, so forgetting would silently not happen.
            return Err(
                "--forget-session cannot be combined with `mcp --print-config`, \
                 which only prints. Run `deskdive run --forget-session` on its own first."
                    .into(),
            );
        }
        let mut command = vec![
            std::env::current_exe()?.canonicalize()?,
            PathBuf::from("mcp"),
        ];
        if headless {
            command.push(PathBuf::from("--headless"));
        }
        // The MCP client starts the server later, with its own environment. A
        // session chosen here must travel with the command, or a mixed desktop
        // would quietly fall back to XWayland. An explicit flag wins over the
        // environment, matching session detection precedence.
        #[cfg(target_os = "linux")]
        if let Some(session) = cli
            .session
            .or_else(|| std::env::var("DESKDIVE_SESSION").ok()?.parse().ok())
        {
            command.extend([PathBuf::from("--session"), PathBuf::from(session.id())]);
        }
        if let Some(file) = cli.config {
            command.extend([PathBuf::from("--config"), std::path::absolute(file)?]);
        }
        if cli.hud_top_offset != overlay::DEFAULT_TOP_OFFSET {
            command.extend([
                PathBuf::from("--hud-top-offset"),
                PathBuf::from(cli.hud_top_offset.to_string()),
            ]);
        }
        if let Some(scale) = cli.hud_scale {
            command.extend([
                PathBuf::from("--hud-scale"),
                PathBuf::from(scale.to_string()),
            ]);
        }
        let config = serde_json::json!({"mcp":{"servers":{"deskdive":{
            "type":"local", "command":serde_json::to_value(command)?
        }}}});
        let mut stdout = io::stdout().lock();
        serde_json::to_writer_pretty(&mut stdout, &config)?;
        writeln!(stdout)?;
        return Ok(());
    }
    // Keep both the JSON-RPC channel and third-party protocol payloads out of logs.
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")))
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(|| Redacted(io::stderr()))
                .with_ansi(false)
                .without_time()
                .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                    meta.target().starts_with("deskdive")
                })),
        )
        .init();
    #[cfg(target_os = "macos")]
    if needs_appkit(&cli) {
        return deskdive::overlay::run_with_appkit(move || start(cli))?;
    }
    start(cli)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    match dispatch(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let status = e.downcast_ref::<ExitCodeError>();
            let code = if let Some(status) = status {
                status.code
            } else {
                match e.downcast_ref::<ModelError>() {
                    Some(ModelError::Config(_) | ModelError::MissingEnv { .. }) => {
                        ExitStatusCode::Config
                    }
                    Some(ModelError::Unavailable(_) | ModelError::ConfigFile { .. }) => {
                        ExitStatusCode::Unavailable
                    }
                    _ if matches!(
                        e.downcast_ref::<control::ClaimError>(),
                        Some(control::ClaimError::Busy(_))
                    ) || matches!(
                        e.downcast_ref::<HostError>(),
                        Some(HostError::Blocked(_) | HostError::Busy(_))
                    ) || e
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::ResourceBusy) =>
                    {
                        ExitStatusCode::Blocked
                    }
                    _ if e.is::<HostError>() => ExitStatusCode::Unavailable,
                    _ => ExitStatusCode::Runtime,
                }
            };
            if status.is_none_or(|s| s.announce) {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"ok":false,"error":code.name(),"detail":e.to_string()})
                    );
                }
                eprintln!("DeskDive: {e}");
            }
            code.into()
        }
    }
}

#[test]
fn appkit_only_starts_for_commands_that_use_the_hud() {
    let check = |args: &[&str]| {
        needs_appkit(&Cli::try_parse_from(args).expect("valid deskdive command line"))
    };
    assert!(check(&["deskdive", "mcp"]));
    assert!(!check(&["deskdive", "mcp", "--headless"]));
    assert!(!check(&["deskdive", "mcp", "--print-config"]));
    assert!(!check(&["deskdive", "run", "--headless"]));
    assert!(check(&["deskdive", "doctor"]));
    assert!(check(&["deskdive", "self-check"]));
    assert!(check(&["deskdive", "daemon", "run"]));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_keeps_a_bare_vllm_route_without_cloud_credentials() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = EnvFileStore::new(dir.path().join("env"));
        let mut app = AppConfig::from_toml_str(
            "version=1\n[routing]\nbrain='peer'\n[providers.peer]\nkind='vllm'",
        )
        .expect("valid config");
        configure_host_roles(&mut app, &store, false).expect("host roles");
        assert_eq!(app.routing.brain.provider(), "peer");
        deskdive::models::routing::build_models_for_app(&app, &store).expect("models");
    }

    #[test]
    fn log_events_lose_credentials_but_keep_their_text() {
        let secret = "sk-abcdefghijklmnopqrstuvwxyz123456";
        let mut out = Redacted(Vec::new());
        writeln!(out, "WARN deskdive: upstream said: bad key {secret}").expect("write");
        let text = String::from_utf8(out.0).expect("utf-8");
        assert!(!text.contains(secret), "{text}");
        assert!(text.starts_with("WARN deskdive: upstream said:") && text.ends_with('\n'));
    }

    #[test]
    fn one_broken_setting_does_not_stop_the_command_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("deskdive.toml");
        std::fs::write(
            &path,
            "version = 1\n[control]\npacing = \"warp\"\n[chat]\nauto_compact_tokens = 9\n",
        )
        .expect("write");
        let cli = Cli::try_parse_from([
            "deskdive",
            "--config",
            path.to_str().expect("utf-8"),
            "daemon",
            "run",
        ])
        .expect("cli");
        assert_eq!(cli_app_config(&cli).expect("daemon").chat.auto_compact_tokens, 9);
        std::fs::write(&path, "version = [broken").expect("write");
        assert!(cli_app_config(&cli).is_err(), "never start on defaults");
    }
}
